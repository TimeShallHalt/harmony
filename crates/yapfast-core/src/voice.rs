//! One persistent voice connection, owned by a native thread rather than the UI.
//! Matrix calls live in `matrix_voice` and Discord calls in `discord_voice`;
//! this module runs whichever one is joined, and lists the devices both use.
use std::{
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
};

use anyhow::{Context, Result};
use livekit::PlatformAudio;
use tokio::sync::{mpsc, watch};
#[cfg(feature = "discord")]
use yapfast_discord::service::Discord;

#[cfg(feature = "matrix")]
use crate::session::SessionLease;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Phase {
    #[default]
    Disconnected,
    Joining,
    Connected,
    Reconnecting,
    Leaving,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Device {
    pub id: String,
    pub name: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Participant {
    pub id: String,
    pub user: String,
    /// Who they are across calls, by Discord user id or Matrix user id, as
    /// [`crate::volume`] remembers them.
    pub person: String,
    pub local: bool,
    pub muted: bool,
    /// Not hearing the call. MatrixRTC doesn't share this, so in Harmony calls
    /// only this account's own shows.
    pub deafened: bool,
    /// Muted or deafened by a Discord server, which shows in red; `muted`
    /// and `deafened` say so too.
    pub server_muted: bool,
    pub server_deafened: bool,
    pub speaking: bool,
    /// False after this participant's media connection disappeared, for
    /// example when their client crashed. Their membership stays listed until
    /// it expires. A participant who never unmuted shows no media connection.
    pub connected: bool,
    /// Why audio may not flow with this participant, if Harmony can tell.
    pub problem: Option<String>,
    /// Sharing their screen.
    pub streaming: bool,
    /// Their camera, while it's on and the call can show it.
    pub video: Option<crate::picture::Feed>,
    /// The address of their avatar; see [`crate::chat::DiscordCommand::Pictures`].
    pub avatar: Option<String>,
}

/// Sharing this account's screen in the call.
#[derive(Clone, Debug)]
pub struct Sharing {
    pub phase: SharePhase,
    /// What's being shared, as the UI previews it.
    pub frames: Arc<crate::frames::Frames>,
    /// Who watches it, by user id, as Discord lists them.
    pub viewers: Vec<String>,
}

/// Watching someone's stream in the call.
#[derive(Clone, Debug)]
pub struct Watching {
    /// Their user id, as in [`Participant::id`].
    pub user: String,
    pub name: String,
    /// Until the first picture shows.
    pub opening: bool,
    /// Their stream's pictures, once the worker has started.
    pub frames: Option<Arc<crate::frames::Frames>>,
    /// Who watches it, this account included, by user id, as Discord lists
    /// them.
    pub viewers: Vec<String>,
}

/// How large a shared screen is sent, as Discord's client offers.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Resolution {
    P720,
    #[default]
    P1080,
    /// The screen's own size, up to 4K.
    Source,
    /// A user-specified bounding box. Capture preserves the source's aspect ratio.
    Custom { width: u32, height: u32 },
}

impl Resolution {
    pub fn bounds(self) -> (u32, u32) {
        match self {
            Self::P720 => (1280, 720),
            Self::P1080 => (1920, 1080),
            Self::Source => (3840, 2160),
            Self::Custom { width, height } => (width, height),
        }
    }
}

/// Whether screen shares may use Nitro's qualities without a Nitro
/// subscription. On unless turned off in Settings.
static UNRESTRICTED_STREAMING: AtomicBool = AtomicBool::new(true);

/// Gives every account Nitro's screen-share ceilings, as YABDP4Nitro's High
/// Quality Screensharing does in Discord's Electron client: it answers the
/// client's premium-type check with Nitro, and the quality options follow.
/// Discord's stream server takes what the sender announces, so no tier is
/// asked of it.
pub fn set_unrestricted_streaming(on: bool) {
    UNRESTRICTED_STREAMING.store(on, Ordering::Relaxed);
}

/// Whether screen shares use Nitro's qualities without Nitro.
pub fn unrestricted_streaming() -> bool {
    UNRESTRICTED_STREAMING.load(Ordering::Relaxed)
}

/// Screen-share ceilings for the connected Discord account and voice channel.
/// Basic permits 60 fps at 720p or 30 fps at 1080p. Boosts and Nitro may
/// increase both. A saved choice is only a preference.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StreamLimits {
    pub resolution: Resolution,
    pub fps_720: u32,
    pub fps_hd: u32,
}

impl Default for StreamLimits {
    fn default() -> Self {
        Self {
            resolution: Resolution::P720,
            fps_720: 30,
            fps_hd: 30,
        }
    }
}

impl StreamLimits {
    /// What a full Nitro account gets: the screen's own resolution up to 4K,
    /// at 60 fps. [`unrestricted_streaming`] gives every account these.
    pub fn nitro() -> Self {
        Self {
            resolution: Resolution::Source,
            fps_720: 60,
            fps_hd: 60,
        }
    }

    pub fn discord(premium: u8, boost: u8) -> Self {
        let resolution = match (premium, boost) {
            (2, _) => Resolution::Source,
            (1 | 3, _) | (_, 2 | 3) => Resolution::P1080,
            _ => Resolution::P720,
        };
        Self {
            resolution,
            fps_720: if matches!(premium, 1..=3) || matches!(boost, 1..=3) {
                60
            } else {
                30
            },
            fps_hd: if matches!(premium, 1 | 2) || matches!(boost, 2 | 3) {
                60
            } else {
                30
            },
        }
    }

    pub fn constrain(self, choice: StreamQuality) -> StreamQuality {
        let resolution = match (choice.resolution, self.resolution) {
            (Resolution::Custom { width, height }, max) => {
                let (max_width, max_height) = max.bounds();
                Resolution::Custom {
                    width: width.clamp(2, max_width) & !1,
                    height: height.clamp(2, max_height) & !1,
                }
            }
            (Resolution::P720, _) | (_, Resolution::P720) => Resolution::P720,
            (Resolution::P1080, _) | (_, Resolution::P1080) => Resolution::P1080,
            _ => Resolution::Source,
        };
        let (width, height) = resolution.bounds();
        let hd = width > 1280 || height > 720;
        let max = if !hd {
            self.fps_720
        } else {
            self.fps_hd
        };
        let fps = choice.fps.clamp(1, max.max(1));
        let bitrate_limit = if hd { 9000 } else { 3500 };
        let bitrate_kbps = if choice.bitrate_kbps == 0 {
            0
        } else {
            choice.bitrate_kbps.clamp(500, bitrate_limit)
        };
        StreamQuality {
            resolution,
            fps,
            bitrate_kbps,
            ..choice
        }
    }
}

/// How a screen is shared: chosen before going live, and remembered.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
pub struct StreamQuality {
    pub resolution: Resolution,
    /// Frames per second, between 1 and the negotiated limit.
    pub fps: u32,
    /// Video bitrate ceiling in kbit/s. Zero keeps adaptive auto.
    #[serde(default)]
    pub bitrate_kbps: u32,
    /// A sharper picture from more of the encoder's work, at about twice
    /// the CPU.
    #[serde(default)]
    pub high_quality: bool,
    #[serde(default = "show_cursor_by_default")]
    pub show_cursor: bool,
}

pub(crate) fn show_cursor_by_default() -> bool {
    true
}

impl Default for StreamQuality {
    fn default() -> Self {
        Self {
            resolution: Resolution::P1080,
            fps: 30,
            bitrate_kbps: 0,
            high_quality: false,
            show_cursor: show_cursor_by_default(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SharePhase {
    /// The system's dialog is asking what to share.
    Choosing,
    /// Captured, while Discord starts the stream and the video connects.
    Starting,
    /// Others in the call can watch.
    Live,
}

/// How the call's connection is doing, as Discord's client shows it: the
/// pings over the last few minutes, oldest first, in milliseconds; the
/// percentage of this account's packets lost on the way; and the voice
/// privacy code, 30 digits, while the call is end-to-end encrypted.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct LinkStats {
    pub pings: Vec<u16>,
    pub loss: Option<f32>,
    pub privacy_code: Option<String>,
    /// The screen this account shares, while it's live.
    pub stream: Option<StreamStats>,
}

/// How this account's shared screen goes out, as its stream worker reports
/// it each second: the encoder ("h264_nvenc", "x264"), the codec Discord
/// chose ("H264"), the size and frame rate sent, the kbit/s aimed for and
/// sent in the last second, and the keyframes viewers asked for and the
/// packets resent to them since the stream started.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
pub struct StreamStats {
    pub engine: String,
    pub codec: String,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub target_kbps: u32,
    pub sent_kbps: u32,
    pub keyframe_requests: u64,
    pub resent: u64,
}

/// Reads the call's [`LinkStats`], which the call measures all along and
/// the UI copies out only while it shows them.
#[derive(Clone)]
pub struct Link(Arc<dyn Fn() -> LinkStats + Send + Sync>);

impl Link {
    pub fn new(read: impl Fn() -> LinkStats + Send + Sync + 'static) -> Self {
        Self(Arc::new(read))
    }

    pub fn read(&self) -> LinkStats {
        (self.0)()
    }
}

impl std::fmt::Debug for Link {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("Link")
    }
}

/// How good the call's connection is, as Discord's client grades it for its
/// signal icon.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Quality {
    #[default]
    Unknown,
    Fine,
    Average,
    Bad,
}

impl Quality {
    /// Bad past 500 ms or 10% of packets lost, average past 250 ms or 5%.
    pub fn of(ping: Option<u16>, loss: Option<f32>) -> Self {
        let loss = loss.unwrap_or(0.0);
        match ping {
            None => Self::Unknown,
            Some(ping) if ping > 500 || loss > 10.0 => Self::Bad,
            Some(ping) if ping > 250 || loss > 5.0 => Self::Average,
            Some(_) => Self::Fine,
        }
    }
}

/// This account's camera in a call.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CameraPhase {
    #[default]
    Off,
    /// Opening the camera, until its first picture.
    Starting,
    /// Filming into the call.
    On,
}

#[derive(Clone, Debug)]
pub struct State {
    pub phase: Phase,
    pub room: Option<String>,
    pub name: String,
    pub muted: bool,
    pub deafened: bool,
    pub participants: Vec<Participant>,
    pub microphones: Vec<Device>,
    pub speakers: Vec<Device>,
    pub cameras: Vec<Device>,
    pub microphone: Option<String>,
    pub speaker: Option<String>,
    /// The chosen camera's id; none for the first one.
    pub camera: Option<String>,
    pub error: Option<String>,
    /// A problem that leaves the call usable, such as a participant who has
    /// not received this device's audio key.
    pub warning: Option<String>,
    pub sharing: Option<Sharing>,
    pub watching: Option<Box<Watching>>,
    /// How the next screen share is sent.
    pub quality: StreamQuality,
    pub stream_limits: StreamLimits,
    /// This account's camera, turned on or starting.
    pub camera_phase: CameraPhase,
    /// The call carries camera video, so the camera can be turned on.
    pub can_film: bool,
    /// The call's connection, while it measures how it's doing, and how
    /// good it is.
    pub link: Option<Link>,
    pub link_quality: Quality,
    /// Media leaves end-to-end encrypted.
    pub end_to_end: bool,
    /// The soundboard's sounds this account may play in the call, in
    /// groups; none where the call has no soundboard, and empty while they
    /// load.
    pub soundboard: Option<Arc<[SoundGroup]>>,
}

/// A join sound the Discord account's settings give.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JoinSound {
    /// The server it plays in; none for every server without its own.
    pub server: Option<String>,
    pub sound: String,
    /// The sound's own server; none for Discord's own.
    pub guild: Option<String>,
}

/// A group of soundboard sounds: the account's favourites, a server's, or
/// Discord's own.
#[derive(Clone, Debug, PartialEq)]
pub struct SoundGroup {
    pub name: String,
    pub sounds: Vec<SoundChoice>,
}

/// A soundboard sound, as the soundboard offers it.
#[derive(Clone, Debug, PartialEq)]
pub struct SoundChoice {
    pub id: String,
    pub name: String,
    /// Its Unicode emoji, or empty.
    pub emoji: String,
    /// Its custom emoji's picture.
    pub picture: Option<String>,
    /// Among the account's favourites.
    pub favorite: bool,
    /// The server it's from; none for Discord's own.
    pub guild: Option<String>,
}

impl Default for State {
    fn default() -> Self {
        Self {
            phase: Phase::Disconnected,
            room: None,
            name: String::new(),
            muted: true,
            deafened: false,
            participants: vec![],
            microphones: vec![],
            speakers: vec![],
            cameras: vec![],
            microphone: None,
            speaker: None,
            camera: None,
            error: None,
            warning: None,
            sharing: None,
            watching: None,
            quality: StreamQuality::default(),
            stream_limits: StreamLimits::default(),
            camera_phase: CameraPhase::Off,
            can_film: false,
            link: None,
            link_quality: Quality::Unknown,
            end_to_end: false,
            soundboard: None,
        }
    }
}

impl State {
    pub fn active(&self) -> bool {
        self.phase != Phase::Disconnected
    }
    fn disconnected(&mut self) {
        self.phase = Phase::Disconnected;
        self.room = None;
        self.participants.clear();
        self.muted = true;
        self.deafened = false;
        self.warning = None;
        self.sharing = None;
        self.watching = None;
        self.camera_phase = CameraPhase::Off;
        self.can_film = false;
        self.link = None;
        self.link_quality = Quality::Unknown;
        self.end_to_end = false;
        self.soundboard = None;
    }
}

#[derive(Clone)]
pub enum Command {
    Join(String),
    Leave,
    Mute(bool),
    Deafen(bool),
    Devices,
    Microphone(String),
    Speaker(String),
    /// Film with the camera with this id from now on.
    Camera(String),
    /// Turn this account's camera on or off in the call.
    Video(bool),
    /// Share a screen or window with Discord's Go Live, at this quality,
    /// which is remembered for next time.
    GoLive(StreamQuality),
    /// Share the screen or window picked last in place of the one shared,
    /// keeping the stream; in a Wayland session, what the system's dialog picks.
    SwitchLive,
    StopLive,
    /// Play the soundboard sound with this id for everyone in the call.
    Soundboard(String),
    /// Play the soundboard sound with this id here only, to hear it first.
    PreviewSound(String),
    /// Add the soundboard sound with this id to the account's favourites,
    /// or take it out.
    FavoriteSound(String, bool),
    /// Watch the participant with this id's stream.
    Watch(String),
    StopWatching,
    /// Remove memberships this device left in voice channels, for example
    /// after Harmony was killed. Ignored during a call.
    LeaveStale,
}

/// The networks whose voice channels can be joined, one call at a time.
pub(crate) struct Calls {
    /// The session lease holds the SDK store lock until native departure finishes.
    #[cfg(feature = "matrix")]
    pub session: SessionLease,
    /// The linked Discord account, which linking or unlinking changes while
    /// Harmony runs.
    #[cfg(feature = "discord")]
    pub discord: watch::Receiver<Option<Discord>>,
}

pub struct Controller {
    commands: Option<mpsc::UnboundedSender<Command>>,
    pub states: watch::Receiver<State>,
    thread: Option<thread::JoinHandle<()>>,
    // What `restart` starts again with.
    #[cfg(feature = "matrix")]
    devices: Option<PathBuf>,
    #[cfg(all(feature = "matrix", feature = "discord"))]
    discord: watch::Receiver<Option<Discord>>,
}

impl Controller {
    #[cfg(all(test, feature = "matrix"))]
    pub(crate) fn start(session: SessionLease) -> Result<Self> {
        let calls = Calls {
            session,
            #[cfg(feature = "discord")]
            discord: watch::channel(None).1,
        };
        Self::start_remembering(calls, None)
    }

    /// Starts with the devices chosen earlier on this machine, and saves each
    /// new choice to `devices`, a file that never leaves it.
    pub(crate) fn start_remembering(calls: Calls, devices: Option<PathBuf>) -> Result<Self> {
        #[cfg(all(feature = "matrix", feature = "discord"))]
        let discord = calls.discord.clone();
        #[cfg(feature = "matrix")]
        let remembered = devices.clone();
        let (commands, receiver) = mpsc::unbounded_channel();
        let mut initial = State::default();
        if let Some(path) = &devices {
            let chosen = Chosen::read(path);
            initial.microphone = chosen.microphone;
            initial.speaker = chosen.speaker;
            initial.camera = chosen.camera;
            initial.quality = chosen.quality;
        }
        let (states, snapshots) = watch::channel(initial.clone());
        let worker = thread::Builder::new()
            .name("yapfast-voice".into())
            .spawn(move || {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build();
                match runtime {
                    Ok(runtime) => runtime.block_on(
                        tokio::task::LocalSet::new()
                            .run_until(worker(calls, receiver, states, initial, devices)),
                    ),
                    Err(_) => {
                        states.send_modify(|state| {
                            state.error =
                                Some("Could not start voice. Restart Harmony and try again.".into())
                        });
                    }
                }
            })
            .context("could not start voice worker")?;
        Ok(Self {
            commands: Some(commands),
            states: snapshots,
            thread: Some(worker),
            #[cfg(feature = "matrix")]
            devices: remembered,
            #[cfg(all(feature = "matrix", feature = "discord"))]
            discord,
        })
    }

    /// Starts the worker again after `stop`, as after a failed sign-out.
    #[cfg(feature = "matrix")]
    pub(crate) fn restart(&mut self, session: SessionLease) {
        let calls = Calls {
            session,
            #[cfg(feature = "discord")]
            discord: self.discord.clone(),
        };
        if let Ok(controller) = Self::start_remembering(calls, self.devices.clone()) {
            *self = controller;
        }
    }

    pub fn command(&self, command: Command) -> bool {
        self.commands
            .as_ref()
            .is_some_and(|sender| sender.send(command).is_ok())
    }

    pub async fn stop(&mut self) {
        self.commands.take();
        if let Some(worker) = self.thread.take() {
            let _ = tokio::task::spawn_blocking(move || worker.join()).await;
        }
    }
}

impl Drop for Controller {
    fn drop(&mut self) {
        self.commands.take();
        // Shutdown is bounded by the join and departure deadlines. Keep the
        // process alive long enough to leave Matrix and release audio devices.
        if let Some(worker) = self.thread.take() {
            let _ = worker.join();
        }
    }
}

async fn worker(
    calls: Calls,
    mut commands: mpsc::UnboundedReceiver<Command>,
    snapshots: watch::Sender<State>,
    mut state: State,
    remembered: Option<PathBuf>,
) {
    while let Some(command) = commands.recv().await {
        match command {
            Command::Join(id) => {
                state.error = None;
                state.room = Some(id.clone());
                state.name.clear();
                state.phase = Phase::Joining;
                state.muted = true;
                state.deafened = false;
                snapshots.send_replace(state.clone());
                let result = join(
                    &calls,
                    id,
                    &mut state,
                    &mut commands,
                    &snapshots,
                    remembered.as_deref(),
                )
                .await;
                if let Err(error) = result {
                    state.error = Some(error.to_string());
                }
                state.disconnected();
                trim_after_call();
            }
            Command::Devices => match devices(&mut state) {
                Ok(()) => state.error = None,
                Err(error) => state.error = Some(error.to_string()),
            },
            Command::Microphone(id) => {
                state.microphone = Some(id);
                Chosen::write(remembered.as_deref(), &state);
            }
            Command::Speaker(id) => {
                state.speaker = Some(id);
                Chosen::write(remembered.as_deref(), &state);
            }
            Command::Camera(id) => {
                state.camera = Some(id);
                Chosen::write(remembered.as_deref(), &state);
            }
            #[cfg(feature = "matrix")]
            Command::LeaveStale => crate::matrix_voice::leave_stale(&calls.session).await,
            _ => {}
        }
        snapshots.send_replace(state.clone());
    }
}

/// glibc keeps the heap a call freed for reuse, 17-20 MiB in a fake Discord
/// call with the microphone on, so Harmony would stay at its size in the call.
/// Return it once the call has finished freeing it: its audio threads and
/// connections close on their own after it ends, and a Discord call had freed
/// everything 2 s after leaving. Turning a camera off frees its picture
/// buffers the same way.
pub(crate) fn trim_after_call() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    tokio::task::spawn_local(async {
        tokio::time::sleep(std::time::Duration::from_secs(3)).await;
        unsafe extern "C" {
            fn malloc_trim(pad: usize) -> std::ffi::c_int;
        }
        // SAFETY: malloc_trim only returns unused allocator pages to the OS.
        unsafe { malloc_trim(0) };
    });
}

/// One call, from joining until leaving, on the network the channel is from.
#[allow(unused_variables)]
async fn join(
    calls: &Calls,
    id: String,
    state: &mut State,
    commands: &mut mpsc::UnboundedReceiver<Command>,
    snapshots: &watch::Sender<State>,
    remembered: Option<&Path>,
) -> Result<()> {
    #[cfg(feature = "discord")]
    if crate::network::Network::of(&id) == crate::network::Network::Discord {
        let discord = calls.discord.borrow().clone();
        return match (discord, crate::discord::parse_room(&id)) {
            (Some(discord), Some((guild, channel))) => {
                crate::discord_voice::call(
                    &discord, guild, channel, state, commands, snapshots, remembered,
                )
                .await
            }
            _ => Err(anyhow::anyhow!("Discord isn't linked on this device.")),
        };
    }
    #[cfg(feature = "matrix")]
    return crate::matrix_voice::call(&calls.session, id, state, commands, snapshots, remembered)
        .await;
    #[cfg(not(feature = "matrix"))]
    Err(anyhow::anyhow!(
        "This build of Harmony has no Matrix voice."
    ))
}

/// The file in Harmony's data folder that remembers the chosen devices.
pub const DEVICES: &str = "devices.json";

/// The devices and stream quality chosen on this machine, kept beside its
/// other local files.
#[derive(Default, serde::Deserialize, serde::Serialize)]
pub(crate) struct Chosen {
    microphone: Option<String>,
    speaker: Option<String>,
    #[serde(default)]
    camera: Option<String>,
    #[serde(default)]
    quality: StreamQuality,
}

impl Chosen {
    pub(crate) fn read(path: &Path) -> Self {
        std::fs::read(path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default()
    }

    pub(crate) fn write(path: Option<&Path>, state: &State) {
        let Some(path) = path else { return };
        let chosen = Self {
            microphone: state.microphone.clone(),
            speaker: state.speaker.clone(),
            camera: state.camera.clone(),
            quality: state.quality,
        };
        let result = serde_json::to_vec_pretty(&chosen)
            .map_err(std::io::Error::other)
            .and_then(|bytes| std::fs::write(path, bytes));
        if let Err(error) = result {
            tracing::warn!(%error, "could not remember the chosen devices and stream quality");
        }
    }
}

/// The system's microphones, speakers and cameras.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Devices {
    pub microphones: Vec<Device>,
    pub speakers: Vec<Device>,
    pub cameras: Vec<Device>,
}

/// The system's devices, listed without opening any of them.
pub fn list_devices() -> Result<Devices> {
    let mut state = State::default();
    devices(&mut state)?;
    Ok(Devices {
        microphones: state.microphones,
        speakers: state.speakers,
        cameras: state.cameras,
    })
}

pub(crate) fn devices(state: &mut State) -> Result<()> {
    state.cameras = crate::camera::list();
    let audio = audio()?;
    collect_devices(&audio, state);
    Ok(())
}

pub(crate) fn audio() -> Result<PlatformAudio> {
    crate::leveling::install();
    PlatformAudio::new().map_err(|_| {
        anyhow::anyhow!(
            "Audio devices are unavailable. Check your system's audio service and permissions."
        )
    })
}

pub(crate) fn collect_devices(audio: &PlatformAudio, state: &mut State) {
    state.microphones = audio
        .recording_devices()
        .map(|device| Device {
            id: device_id(device.id.as_str(), &device.name),
            name: device.name,
        })
        .collect();
    state.speakers = audio
        .playout_devices()
        .map(|device| Device {
            id: device_id(device.id.as_str(), &device.name),
            name: device.name,
        })
        .collect();
}

/// WebRTC's PulseAudio devices have no GUID, and LiveKit selects only by GUID,
/// which would always pick the first device. Those devices go by name instead,
/// as `name:` and the name WebRTC reports.
pub(crate) fn device_id(guid: &str, name: &str) -> String {
    if guid.is_empty() {
        format!("{NAMED}{name}")
    } else {
        guid.into()
    }
}

/// Marks a device id made from the device's name.
pub const NAMED: &str = "name:";

#[cfg(test)]
mod tests {
    #[test]
    fn stream_limits_apply_to_remembered_and_new_choices() {
        use super::{Resolution::*, StreamLimits, StreamQuality};
        let choice = StreamQuality {
            resolution: Source,
            fps: 60,
            bitrate_kbps: 0,
            high_quality: true,
            show_cursor: false,
        };
        for (premium, boost, resolution, fps) in [
            (0, 0, P720, 30),
            (0, 1, P720, 60),
            (0, 2, P1080, 60),
            (0, 3, P1080, 60),
            (1, 0, P1080, 60),
            (2, 0, Source, 60),
            (3, 0, P1080, 30),
            (3, 2, P1080, 60),
            (50, 50, P720, 30),
        ] {
            let output = StreamLimits::discord(premium, boost).constrain(choice);
            assert_eq!(
                output,
                StreamQuality {
                    resolution,
                    fps,
                    ..choice
                }
            );
        }
        let basic = StreamLimits::discord(3, 0);
        assert_eq!(
            basic
                .constrain(StreamQuality {
                    resolution: P720,
                    ..choice
                })
                .fps,
            60
        );
        assert_eq!(basic.constrain(StreamQuality { fps: 15, ..choice }).fps, 15);
        let custom = StreamQuality { fps: 24, bitrate_kbps: 8000, ..choice };
        let limited = StreamLimits::default().constrain(custom);
        assert_eq!((limited.resolution, limited.fps, limited.bitrate_kbps), (P720, 24, 3500));
        let premium = StreamLimits::discord(2, 0).constrain(custom);
        assert_eq!((premium.resolution, premium.fps, premium.bitrate_kbps), (Source, 24, 8000));
        let high = StreamQuality {
            resolution: Custom { width: 2560, height: 1440 },
            fps: 120,
            ..choice
        };
        let supported = StreamLimits::discord(2, 0).constrain(high);
        assert_eq!(supported.resolution, high.resolution);
        assert_eq!(supported.fps, 60);
        assert!(!supported.show_cursor);
        assert_eq!(StreamLimits::default().constrain(high).resolution.bounds(), (1280, 720));
    }
    use super::*;

    #[test]
    fn stream_limits_allow_one_frame_per_second() {
        let limits = StreamLimits::default();
        for fps in [0, 1] {
            let choice = StreamQuality {
                fps,
                ..Default::default()
            };
            assert_eq!(limits.constrain(choice).fps, 1);
        }
    }

    #[test]
    fn nitro_limits_give_every_account_source_resolution_and_60_fps() {
        let choice = StreamQuality {
            resolution: Resolution::P720,
            fps: 30,
            bitrate_kbps: 0,
            high_quality: false,
            show_cursor: true,
        };
        // A free account is held to 720p at 30, as before.
        let free = StreamLimits::default().constrain(StreamQuality {
            resolution: Resolution::Source,
            fps: 60,
            ..choice
        });
        assert_eq!((free.resolution, free.fps), (Resolution::P720, 30));
        // Nitro's ceilings are what the bypass gives: source up to 4K, 60 fps,
        // and the 1080p cap of 9 Mbit/s.
        let nitro = StreamLimits::nitro();
        let high = StreamQuality {
            resolution: Resolution::Source,
            fps: 120,
            bitrate_kbps: 20_000,
            ..choice
        };
        let allowed = nitro.constrain(high);
        assert_eq!(allowed.resolution, Resolution::Source);
        assert_eq!(allowed.resolution.bounds(), (3840, 2160));
        assert_eq!((allowed.fps, allowed.bitrate_kbps), (60, 9000));
        // 720p keeps its own 3.5 Mbit/s cap, as Discord's client does.
        assert_eq!(
            nitro.constrain(StreamQuality { bitrate_kbps: 9000, ..choice }).bitrate_kbps,
            3500
        );
        // A custom size is clamped to 4K rather than refused.
        let custom = nitro.constrain(StreamQuality {
            resolution: Resolution::Custom {
                width: 5120,
                height: 2880,
            },
            ..choice
        });
        assert_eq!(custom.resolution, Resolution::Custom { width: 3840, height: 2160 });
    }

    #[test]
    fn unrestricted_streaming_is_on_until_turned_off() {
        let before = unrestricted_streaming();
        set_unrestricted_streaming(false);
        assert!(!unrestricted_streaming());
        set_unrestricted_streaming(true);
        assert!(unrestricted_streaming());
        set_unrestricted_streaming(before);
    }

    #[test]
    fn devices_without_a_guid_are_known_by_name_and_choices_stay_on_disk() {
        assert_eq!(device_id("", "Null Output"), "name:Null Output");
        assert_eq!(device_id("{0.0.1}", "Speakers"), "{0.0.1}");
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join(DEVICES);
        assert!(Chosen::read(&path).microphone.is_none());
        let state = State {
            microphone: Some("name:USB Microphone".into()),
            speaker: Some("name:Null Output".into()),
            camera: Some("usb-0000:00:14.0-1".into()),
            quality: StreamQuality {
                resolution: Resolution::Source,
                fps: 60,
                bitrate_kbps: 1800,
                high_quality: true,
                show_cursor: false,
            },
            ..Default::default()
        };
        Chosen::write(Some(&path), &state);
        let chosen = Chosen::read(&path);
        assert_eq!(chosen.microphone.as_deref(), Some("name:USB Microphone"));
        assert_eq!(chosen.speaker.as_deref(), Some("name:Null Output"));
        assert_eq!(chosen.camera.as_deref(), Some("usb-0000:00:14.0-1"));
        assert_eq!(chosen.quality, state.quality);
        // Choices saved before there was a quality to choose still load.
        std::fs::write(
            &path,
            br#"{"microphone": null, "speaker": "name:Null Output"}"#,
        )
        .unwrap();
        assert_eq!(Chosen::read(&path).quality, StreamQuality::default());
        std::fs::write(&path, b"not json").unwrap();
        assert!(Chosen::read(&path).speaker.is_none());
    }
}
