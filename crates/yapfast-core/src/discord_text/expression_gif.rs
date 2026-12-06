//! Turns Discord artwork into an ordinary GIF attachment.

use std::io::{self, Cursor, Write};

use anyhow::{Context, Result, ensure};
use image::{ImageFormat, ImageReader};
use tokio::sync::Semaphore;
use yapfast_discord::{ready, service::Discord};

use crate::chat::{decode_lottie, decode_picture};

const MAX_INPUT_BYTES: usize = 4 * 1024 * 1024;
const MAX_OUTPUT_BYTES: usize = 8 * 1024 * 1024;
const MAX_SOURCE_SIDE: u32 = 512;
const MAX_FRAMES: usize = 600;
const EMOJI_SIDE: u32 = 128;
const STICKER_SIDE: u32 = 320;
static CONVERSIONS: Semaphore = Semaphore::const_new(2);

/// Artwork chosen from the account's expression picker.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExpressionGifAsset {
    Emoji { id: String, animated: bool },
    Sticker { id: String, format: u64 },
}

impl ExpressionGifAsset {
    fn source(&self) -> Result<(String, u32)> {
        let id = match self {
            Self::Emoji { id, .. } | Self::Sticker { id, .. } => id,
        };
        ensure!(
            id.bytes().all(|byte| byte.is_ascii_digit())
                && id.parse::<u64>().is_ok_and(|value| value != 0),
            "The artwork has an invalid Discord ID."
        );
        match self {
            Self::Emoji { animated, .. } => {
                Ok((ready::custom_emoji(id, *animated, EMOJI_SIDE), EMOJI_SIDE))
            }
            Self::Sticker { format, .. } => {
                ensure!(
                    (1..=4).contains(format),
                    "This sticker format is unsupported."
                );
                Ok((ready::sticker(id, *format), STICKER_SIDE))
            }
        }
    }
}

/// Downloads a picker's artwork and converts it to GIF within the channel's
/// ordinary attachment limit. The caller owns the resulting bytes.
pub async fn expression_gif(
    discord: &Discord,
    asset: &ExpressionGifAsset,
    upload_limit: u64,
) -> Result<Vec<u8>> {
    let (url, side) = asset.source()?;
    let limit = upload_limit.min(MAX_OUTPUT_BYTES as u64) as usize;
    ensure!(limit > 0, "This conversation cannot accept attachments.");
    let permit = CONVERSIONS.acquire().await?;
    let data = discord
        .download_now(&url, MAX_INPUT_BYTES)
        .await
        .context("Could not download the artwork from Discord.")?;
    let lottie = ready::lottie_sticker(&url);
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        convert(data, lottie, side, limit)
    })
    .await
    .context("The GIF converter stopped.")?
}

fn convert(data: Vec<u8>, lottie: bool, side: u32, limit: usize) -> Result<Vec<u8>> {
    let mut original_repeat = None;
    let picture = if lottie {
        decode_lottie(&data, side, side)
    } else {
        let format = image::guess_format(&data).context("The artwork is unreadable.")?;
        ensure!(
            matches!(
                format,
                ImageFormat::Gif | ImageFormat::Png | ImageFormat::WebP | ImageFormat::Jpeg
            ),
            "This artwork format is unsupported."
        );
        let (width, height) = ImageReader::with_format(Cursor::new(&data), format)
            .into_dimensions()
            .context("The artwork is unreadable.")?;
        ensure!(
            (1..=MAX_SOURCE_SIDE).contains(&width) && (1..=MAX_SOURCE_SIDE).contains(&height),
            "The artwork is too large to convert."
        );
        if format == ImageFormat::Gif {
            let repeat = gif_repeat(&data)?;
            if width <= side && height <= side && data.len() <= limit {
                return Ok(data);
            }
            original_repeat = Some(repeat);
        }
        decode_picture(&data, side, side)
    }
    .context("The artwork is unreadable.")?;

    let (width, height) = (picture.width as u16, picture.height as u16);
    let output = GifOutput {
        bytes: Vec::new(),
        limit,
    };
    let mut encoder = gif::Encoder::new(output, width, height, &[])?;
    if let Some(animation) = &picture.animation {
        ensure!(
            animation.delays.len() <= MAX_FRAMES,
            "The animation has too many frames."
        );
        let repeat = original_repeat.unwrap_or_else(|| match animation.plays {
            0 => gif::Repeat::Infinite,
            plays => gif::Repeat::Finite(u16::try_from(plays - 1).unwrap_or(u16::MAX)),
        });
        encoder.set_repeat(repeat)?;
        let mut frames = picture.frames();
        let mut elapsed_ms = 0u64;
        for &delay_ms in &animation.delays {
            let mut pixels = frames
                .next()
                .context("The artwork has a damaged animation frame.")?;
            let before = (elapsed_ms + 5) / 10;
            elapsed_ms += u64::from(delay_ms);
            let delay = ((elapsed_ms + 5) / 10 - before).min(u64::from(u16::MAX)) as u16;
            write_frame(&mut encoder, width, height, &mut pixels, delay)?;
        }
    } else {
        write_frame(&mut encoder, width, height, &mut picture.rgba.to_vec(), 0)?;
    }
    Ok(encoder.into_inner()?.bytes)
}

fn gif_repeat(data: &[u8]) -> Result<gif::Repeat> {
    let mut options = gif::DecodeOptions::new();
    options.check_frame_consistency(true);
    let mut decoder = options.read_info(data).context("The GIF is unreadable.")?;
    let mut count = 0;
    while decoder
        .read_next_frame()
        .context("The GIF has a damaged frame.")?
        .is_some()
    {
        count += 1;
        ensure!(count <= MAX_FRAMES, "The animation has too many frames.");
    }
    ensure!(count != 0, "The GIF has no frames.");
    Ok(decoder.repeat())
}

fn write_frame(
    encoder: &mut gif::Encoder<GifOutput>,
    width: u16,
    height: u16,
    pixels: &mut [u8],
    delay: u16,
) -> Result<()> {
    ensure!(
        pixels.len() == usize::from(width) * usize::from(height) * 4,
        "The artwork has a damaged animation frame."
    );
    let mut frame = gif::Frame::from_rgba_speed(width, height, pixels, 20);
    frame.delay = delay;
    frame.dispose = gif::DisposalMethod::Background;
    encoder.write_frame(&frame)?;
    Ok(())
}

struct GifOutput {
    bytes: Vec<u8>,
    limit: usize,
}

impl Write for GifOutput {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if data.len() > self.limit - self.bytes.len() {
            return Err(io::Error::new(
                io::ErrorKind::FileTooLarge,
                "The GIF exceeds the attachment limit.",
            ));
        }
        self.bytes.extend_from_slice(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use image::{ExtendedColorType, ImageEncoder, codecs::png::PngEncoder};

    use super::*;

    fn still_png() -> Vec<u8> {
        let mut png = Vec::new();
        PngEncoder::new(&mut png)
            .write_image(
                &[0, 100, 200, 255, 0, 0, 0, 0],
                2,
                1,
                ExtendedColorType::Rgba8,
            )
            .unwrap();
        png
    }

    #[test]
    fn makes_a_one_frame_gif_from_static_artwork() {
        let data = convert(still_png(), false, 128, MAX_OUTPUT_BYTES).unwrap();
        let mut options = gif::DecodeOptions::new();
        options.set_color_output(gif::ColorOutput::RGBA);
        let mut decoded = options.read_info(data.as_slice()).unwrap();
        let frame = decoded.read_next_frame().unwrap().unwrap();
        assert_eq!((frame.width, frame.height), (2, 1));
        assert_eq!(frame.buffer[3], 255);
        assert_eq!(frame.buffer[7], 0);
        assert!(decoded.read_next_frame().unwrap().is_none());
    }

    #[test]
    fn keeps_gif_frames_timing_and_repeats_even_when_resized() {
        let mut encoder = gif::Encoder::new(Vec::new(), 4, 4, &[]).unwrap();
        encoder.set_repeat(gif::Repeat::Finite(2)).unwrap();
        for (pixel, delay) in [([255, 0, 0, 255], 5), ([0, 255, 0, 255], 13)] {
            let mut frame = gif::Frame::from_rgba_speed(4, 4, &mut pixel.repeat(16), 20);
            frame.delay = delay;
            encoder.write_frame(&frame).unwrap();
        }
        let original = encoder.into_inner().unwrap();
        assert_eq!(
            convert(original.clone(), false, 4, MAX_OUTPUT_BYTES).unwrap(),
            original
        );

        let resized = convert(original, false, 2, MAX_OUTPUT_BYTES).unwrap();
        let mut decoded = gif::DecodeOptions::new()
            .read_info(resized.as_slice())
            .unwrap();
        assert_eq!((decoded.width(), decoded.height()), (2, 2));
        let first = decoded.read_next_frame().unwrap().unwrap().clone();
        let second = decoded.read_next_frame().unwrap().unwrap();
        assert_eq!((first.delay, second.delay), (5, 13));
        assert_ne!(first.palette, second.palette);
        assert!(decoded.read_next_frame().unwrap().is_none());
        assert_eq!(decoded.repeat(), gif::Repeat::Finite(2));
    }

    #[test]
    fn converts_trusted_lottie_with_motion() {
        let lottie = include_bytes!("../../../../testing/fixtures/sticker.json");
        let data = convert(lottie.to_vec(), true, 96, MAX_OUTPUT_BYTES).unwrap();
        let mut options = gif::DecodeOptions::new();
        options.set_color_output(gif::ColorOutput::RGBA);
        let mut decoded = options.read_info(data.as_slice()).unwrap();
        let first = decoded.read_next_frame().unwrap().unwrap().buffer.clone();
        let mut changed = false;
        while let Some(frame) = decoded.read_next_frame().unwrap() {
            changed |= frame.buffer != first;
        }
        assert!(changed);
    }

    #[test]
    fn rejects_oversize_output_and_non_discord_ids() {
        assert!(convert(still_png(), false, 128, 12).is_err());
        let asset = ExpressionGifAsset::Emoji {
            id: "../file".into(),
            animated: false,
        };
        assert!(asset.source().is_err());
    }
}
