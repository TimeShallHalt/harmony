//! Prepares expression artwork on the linked backend and stages a normal attachment.

use super::*;
use yapfast_core::discord_text::{ExpressionGifAsset, request_expression_gif};

fn artwork(app: &Application, key: &str, sticker: bool) -> Option<(ExpressionGifAsset, String)> {
    if sticker {
        let stickers = &app.state.stickers;
        let asset = stickers
            .servers
            .iter()
            .flat_map(|server| &server.stickers)
            .chain(stickers.packs.iter().flat_map(|pack| &pack.stickers))
            .find(|asset| asset.id == key)?;
        return Some((
            ExpressionGifAsset::Sticker {
                id: asset.id.clone(),
                format: asset.format,
            },
            asset.name.clone(),
        ));
    }
    let (name, id) = key.split_once(':')?;
    let emoji = app
        .emoji_sets()
        .into_iter()
        .flat_map(|set| set.emoji)
        .find(|asset| asset.id == id && asset.text.trim_matches(':') == name)?;
    Some((
        ExpressionGifAsset::Emoji {
            id: emoji.id,
            animated: emoji.animated,
        },
        name.into(),
    ))
}

fn destination(app: &Application) -> Option<(&str, &str, u64)> {
    let state = &app.state;
    let room = state.selected_room()?;
    app.can_attach_discord_expression().then_some((
        state.discord_user.as_deref()?,
        room.id.as_str(),
        room.upload_limit,
    ))
}

fn failure(a: &mut Adapter, window: &YapfastWindow, notice: String) {
    a.app.state.notice = Some(notice.clone());
    window.set_notice(notice.into());
}

pub(super) fn bind(window: &YapfastWindow, adapter: &Rc<RefCell<Adapter>>) {
    let weak = Rc::downgrade(adapter);
    window.on_attach_expression_gif(move |key, sticker| {
        let Some(adapter) = weak.upgrade() else {
            return;
        };
        let mut a = adapter.borrow_mut();
        let Some(window) = a.window.upgrade() else {
            return;
        };
        if a.expression_gif_pending {
            return;
        }
        let Some((account, room, limit)) = destination(&a.app) else {
            failure(
                &mut a,
                &window,
                "Open a Discord conversation that accepts attachments.".into(),
            );
            return;
        };
        let (account, room) = (account.to_owned(), room.to_owned());
        let Some((asset, label)) = artwork(&a.app, &key, sticker) else {
            failure(&mut a, &window, "This artwork is unavailable.".into());
            return;
        };
        let Some(folder) = a.attachment_temp() else {
            failure(
                &mut a,
                &window,
                "Could not prepare a temporary GIF file.".into(),
            );
            return;
        };
        let (command, mut receiver) = request_expression_gif(account.clone(), asset, limit);
        if !a
            .backend
            .as_ref()
            .is_some_and(|backend| backend.send(command).is_ok())
        {
            failure(
                &mut a,
                &window,
                "Reconnect to Discord before attaching artwork.".into(),
            );
            return;
        }
        a.expression_gif_pending = true;
        window.set_expression_gif_busy(true);
        let runtime = a.runtime.clone();
        let weak = a.weak.clone();
        let task = slint::spawn_local(async move {
            let result = match receiver.recv().await {
                Some(Ok(bytes)) => runtime
                    .spawn_blocking(move || save(&folder, &label, bytes))
                    .await
                    .ok()
                    .and_then(Result::ok)
                    .ok_or_else(|| "Could not save the GIF attachment.".to_owned()),
                Some(Err(error)) => Err(error),
                None => Err("The Discord connection ended while preparing the GIF.".into()),
            };
            let Some(adapter) = weak.upgrade() else {
                return;
            };
            let mut a = adapter.borrow_mut();
            a.expression_gif_pending = false;
            let Some(window) = a.window.upgrade() else {
                return;
            };
            window.set_expression_gif_busy(false);
            if !destination(&a.app)
                .is_some_and(|(user, selected, _)| user == account && selected == room)
            {
                failure(
                    &mut a,
                    &window,
                    "The conversation changed while preparing the GIF.".into(),
                );
                return;
            }
            match result {
                Ok((folder, path)) => {
                    a.action(&window, Action::Stage(vec![path.clone()]));
                    if a.app.state.staged().iter().any(|item| item.path == path) {
                        let _ = folder.keep();
                    }
                }
                Err(error) => failure(&mut a, &window, error),
            }
        });
        if let Err(error) = task {
            tracing::warn!(%error, "could not prepare expression GIF");
            a.expression_gif_pending = false;
            window.set_expression_gif_busy(false);
            failure(
                &mut a,
                &window,
                "Could not prepare the GIF attachment.".into(),
            );
        }
    });
}

fn save(
    parent: &std::path::Path,
    label: &str,
    bytes: Vec<u8>,
) -> Result<(tempfile::TempDir, PathBuf)> {
    let name: String = label
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
        .take(48)
        .collect();
    let filename = if name.is_empty() {
        "expression.gif".into()
    } else {
        format!("expression-{name}.gif")
    };
    let folder = tempfile::tempdir_in(parent)?;
    let path = folder.path().join(filename);
    std::fs::write(&path, bytes)?;
    Ok((folder, path))
}
