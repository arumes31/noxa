//! Runs the voice session of the active tab: joins the media connection
//! (`noxa-client-media`) with the devices (`noxa-client-audio`).
//!
//! One task owns everything; the UI thread sends [`Command`]s and reads
//! [`Shared`]. Like in the web client only the active tab has sound: changing
//! the tab stops the media, not the membership of the channel.

use std::collections::{HashMap, HashSet};
use std::hash::{BuildHasher as _, RandomState};
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::{Duration, Instant};

use noxa_client::app::App;
use noxa_client::desktop::{CaptureError, NativeAudioSession, NativeCaptureSession};
use noxa_client::e2ee::MediaKeyEvent;
use noxa_client::ratchet::{ERR_RATCHET_GUEST, ERR_RATCHET_SERVER_OUTDATED, RatchetSessionManager};
use noxa_client::runtime::ConnManager;
use noxa_client::runtime::media_control::{
    publish_position, read_positional_input, report_voice_diagnostics, set_audio_state,
    set_priority_speaker,
};
use noxa_client::settings::Settings;
use noxa_client_audio::{
    ActivationMode, AudioEngine, AudioEvent, AudioFlow, CaptureSettings, EncodedPacket,
    LevelQuality, Listener, MicCheck, MicCheckEvent, MicCheckMode, MicState, OpusLibrary,
    PlaybackSettings, Position, SourceInfo, SourceKind, list_audio_devices,
};
use noxa_client_media::call::{CallEvent, CallHandle};
use noxa_client_media::keys::{KeyState, KeyStatus};
use noxa_client_media::link::ConnLink;
use noxa_client_media::quality::Level;
use noxa_client_media::voice::{self, VoiceConfig, VoiceEvent, VoiceHandle};
use noxa_client_media::{
    AudioLevel, Codec, EncodedFrame, LinkState, MediaReason, ReceivedFrame, Slot, TransportStats,
};
use noxa_client_video::CodecBackend;
use noxa_netproto::{
    CallSession, Frame, IceCandidate, MSG_ICE_CANDIDATE, MSG_WEBRTC_OFFER, MessageType,
    PositionUpdate, VideoStreamResult, VoiceIceTransport, VoiceTelemetry, WebRTCOffer, decode,
};
use noxa_ui::{
    AudioDeviceItem, CallConnectionPhase, MicCheckPhase, MicrophoneState, StreamQuality, ToastTone,
    VoiceNetwork, VoiceUiState,
};
use serde_json::Value;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::MissedTickBehavior;

use super::events::wake_repaint;
use super::own_video::OwnVideo;
use super::voice_call::{CallNumber, CallView, Calls};
use super::voice_roster::{VoiceClient, VoiceRoster};
use super::voice_share::{OwnView, Shares};
use super::voice_video::{Key, VideoView, Videos, show_frame};
use crate::e2ee_hooks::HostE2eeHooks;

const TICK: Duration = Duration::from_millis(50);
/// Waiting times before a failed session is tried again.
const RETRY: [u64; 4] = [2, 5, 10, 30];
const POSITION_INTERVAL: Duration = Duration::from_millis(250);
const REPORT_INTERVAL: Duration = Duration::from_secs(5);
/// A longer pause between two ticks means that the computer slept.
const SLEPT: Duration = Duration::from_secs(10);
const MUTED_HINT_PAUSE: Duration = Duration::from_secs(30 * 60);
const EMPTY_HINT_PAUSE: Duration = Duration::from_secs(30);
/// RMS from which a decoded voice counts as speaking, and for how long it
/// still does after a quiet moment.
const HEARD_LEVEL: f32 = 0.004;
const HEARD_HOLD: Duration = Duration::from_millis(250);
/// The name the device lists of the settings use for the default device.
const DEFAULT_DEVICE_NAME: &str = "System Default";

/// Starts the devices, see [`AudioEngine::start`]; tests bring their own.
pub type AudioStarter = Arc<
    dyn Fn(
            CaptureSettings,
            PlaybackSettings,
            Box<dyn FnMut(EncodedPacket) + Send>,
            Box<dyn Fn(AudioEvent) + Send + Sync>,
        ) -> Result<AudioEngine, String>
        + Send
        + Sync,
>;

type CheckStarter = Arc<
    dyn Fn(&mut MicCheck, MicCheckMode, CaptureSettings, &str) -> Result<bool, String>
        + Send
        + Sync,
>;

pub(super) enum Command {
    /// An event of the app, with the tab it belongs to.
    App {
        tab: Option<String>,
        name: String,
        payload: Value,
    },
    MediaKey(String, MediaKeyEvent),
    PushToTalk(bool),
    /// The user's mute and deafen for the channels of a tab.
    Audio {
        tab: String,
        muted: bool,
        deafened: bool,
    },
    Settings(Box<Settings>),
    /// The user left the channel; the server has yet to say so.
    Leave,
    /// Leaving failed.
    StillThere(String),
    /// The user wants to be in a channel (again).
    Stay,
    Retry,
    /// The computer woke up from sleep.
    Resumed,
    PrioritySpeaker(bool),
    RefreshDevices,
    /// With the settings to try, which may not be saved.
    MicCheck(MicCheckCommand, Box<Settings>),
    StartCall {
        camera: Option<Instant>,
        target: String,
        conversation: String,
    },
    AcceptCall(String),
    EndCall(String),
    /// Starts, repeats or stops watching a camera or screen.
    Watch(Key, bool),
    StreamQuality(Key, StreamQuality),
    /// The stream that is shown large.
    StreamFocus(Option<Key>),
    /// How loud the shared sound of each client is, 1 if absent.
    StageGains(HashMap<String, f32>),
    /// The user's own camera or screen; without one it ends.
    ShareVideo(Slot, Option<Arc<dyn OwnVideo>>),
    Stop(oneshot::Sender<()>),
}

#[derive(Clone, Copy)]
pub(super) enum MicCheckCommand {
    Start { mode: MicCheckMode, loopback: bool },
    Loopback(bool),
    Play,
    Stop,
}

/// What the actor's own tasks report. Numbers name the session they are from.
pub(super) enum Note {
    Ratchet(u64, Result<Arc<RatchetSessionManager>, String>),
    Voice(u64, VoiceEvent),
    Call(u64, CallEvent),
    Audio(AudioEvent),
    /// A call this user started here; the number is the login.
    CallStarted(u64, Arc<ConnManager>, Result<CallSession, String>),
    CallState(u64, String, Result<CallSession, String>),
    /// Login and call the number was asked for.
    SafetyNumber(u64, String, CallNumber),
    /// What there is to watch, for this round of [`Videos`].
    Streams(u64, Box<Result<VideoStreamResult, String>>),
    /// The answer to a wish to watch: the round, the stream, its revision.
    /// With the round, the session and the revision of the question.
    Watched(u64, u64, Key, u64, Result<bool, String>),
    Published(u64, Slot, Result<(u64, Codec, bool), String>),
    Capturing(
        u64,
        Slot,
        Result<(Arc<dyn NativeCaptureSession>, Level), CaptureError>,
    ),
    /// The sound of a screen, or why there is none.
    Sounding(
        Slot,
        Arc<std::sync::atomic::AtomicBool>,
        Option<Arc<dyn NativeAudioSession>>,
        Option<&'static str>,
    ),
    Position(Option<(Listener, PositionUpdate)>),
}

/// Something to tell once.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum Notice {
    Toast(&'static str, String, ToastTone),
    IncomingCall {
        id: String,
        caller: String,
        name: String,
    },
    DeviceReplaced(AudioFlow),
}

#[derive(Default, Clone, PartialEq)]
pub(super) struct VoiceStatus {
    pub tab: String,
    /// The channel whose media runs or is being set up, 0 without one.
    pub channel: i64,
    pub phase: CallConnectionPhase,
    pub mic_level: f32,
    pub push_to_talk: bool,
    /// Client IDs that can really be heard; `None` while no media runs.
    pub speaking: Option<HashSet<String>>,
    pub key_epoch: u64,
    pub call: Option<CallView>,
    pub videos: Vec<VideoView>,
    /// The own camera and screen.
    pub own: Vec<OwnView>,
    pub ui: VoiceUiState,
}

#[derive(Default)]
pub(super) struct Shared {
    pub status: VoiceStatus,
    pub notices: Vec<Notice>,
    pub pending_video: HashMap<Slot, usize>,
}

pub(super) fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The UI thread's end. Without a tokio runtime it does nothing.
#[derive(Clone)]
pub(super) struct VoiceManager {
    commands: Option<mpsc::UnboundedSender<Command>>,
    pub shared: Arc<Mutex<Shared>>,
}

pub(super) struct VoiceSetup {
    pub hooks: Option<Arc<HostE2eeHooks>>,
    pub settings: Settings,
    pub audio: Option<AudioStarter>,
    pub codecs: Arc<dyn CodecBackend>,
    pub relay_only: bool,
    pub repaint: Arc<Mutex<Option<egui::Context>>>,
}

#[cfg(test)]
impl VoiceManager {
    /// The commands reach the test instead of an actor.
    pub(super) fn listen(&mut self) -> Commands {
        let (sender, commands) = mpsc::unbounded_channel();
        self.commands = Some(sender);
        commands
    }
}

pub(super) type Commands = mpsc::UnboundedReceiver<Command>;

impl VoiceManager {
    /// The manager and what [`Self::run`] needs once the app exists.
    pub(super) fn new() -> (Self, Option<Commands>) {
        let (sender, commands) = mpsc::unbounded_channel();
        let runs = tokio::runtime::Handle::try_current().is_ok();
        let manager = Self {
            commands: runs.then_some(sender),
            shared: Arc::default(),
        };
        (manager, runs.then_some(commands))
    }

    pub(super) fn run(&self, commands: Option<Commands>, app: &Arc<App>, setup: VoiceSetup) {
        let Some(commands) = commands else {
            return;
        };
        if let (Some(hooks), Some(sender)) = (&setup.hooks, self.commands.clone()) {
            hooks.on_media_key(Arc::new(move |tab, event| {
                let _ = sender.send(Command::MediaKey(tab, event));
            }));
        }
        let (notes, noted) = mpsc::unbounded_channel();
        let shared = Arc::clone(&self.shared);
        let actor = Actor::new(Arc::downgrade(app), setup, shared, notes);
        tokio::spawn(actor.run(commands, noted));
    }

    pub(super) fn active(&self) -> bool {
        self.commands.is_some()
    }

    pub(super) fn send(&self, command: Command) {
        if let Some(commands) = &self.commands {
            if let Command::ShareVideo(slot, _) = &command {
                let slot = *slot;
                let mut shared = lock(&self.shared);
                if commands.send(command).is_ok() {
                    *shared.pending_video.entry(slot).or_default() += 1;
                }
            } else {
                let _ = commands.send(command);
            }
        }
    }

    /// Passes on what matters here.
    pub(super) fn app_event(&self, tab: Option<&str>, name: &str, payload: &Value) {
        if matches!(
            name,
            "snapshot"
                | "event"
                | "offer"
                | "ice"
                | "relay_changed"
                | "media_limits_changed"
                | "tab_reset"
                | "tab_replay_done"
                | "tab_closed"
                | "disconnected"
                | "tab_disconnected"
                | "intentional_disconnect"
                | "app_closing"
        ) {
            self.send(Command::App {
                tab: tab.map(str::to_owned),
                name: name.to_owned(),
                payload: payload.clone(),
            });
        }
    }

    /// Ends all sound and media, and waits until the devices are closed.
    pub(super) async fn stop(&self) {
        let (done, stopped) = oneshot::channel();
        self.send(Command::Stop(done));
        let _ = tokio::time::timeout(Duration::from_secs(2), stopped).await;
    }
}

/// Where the encoded microphone goes; empty while nobody may hear it.
#[derive(Clone)]
pub(super) enum Target {
    Voice(VoiceHandle),
    Call(CallHandle),
    #[cfg(test)]
    Test(mpsc::UnboundedSender<EncodedFrame>),
}

impl Target {
    pub(super) fn send(&self, slot: Slot, frame: EncodedFrame) -> bool {
        match self {
            Self::Voice(handle) => handle.send_frame(slot, frame),
            Self::Call(handle) => handle.send_frame(slot, frame),
            #[cfg(test)]
            Self::Test(sent) => sent.send(frame).is_ok(),
        }
    }

    pub(super) fn request_keyframe(&self, client: &str, slot: Slot) {
        match self {
            Self::Voice(handle) => handle.request_keyframe(client, slot),
            Self::Call(handle) => handle.request_keyframe(client, slot),
            #[cfg(test)]
            Self::Test(_) => {}
        }
    }

    fn close(&self) {
        match self {
            Self::Voice(handle) => handle.close(),
            Self::Call(handle) => handle.close(),
            #[cfg(test)]
            Self::Test(_) => {}
        }
    }

    fn stats(&self) -> Option<TransportStats> {
        match self {
            Self::Voice(handle) => Some(handle.stats().borrow().clone()),
            // The worst of several connections is the one that explains trouble.
            Self::Call(handle) => {
                let all = handle.stats();
                let all = all.borrow();
                let mut worst = all
                    .values()
                    .max_by(|a, b| a.loss_in.total_cmp(&b.loss_in))?
                    .clone();
                let own = all.values().filter_map(|s| s.mic_loss_out);
                worst.mic_loss_out = own.reduce(f64::max);
                Some(worst)
            }
            #[cfg(test)]
            Self::Test(_) => None,
        }
    }

    /// Received microphone tracks of every connection; a group call has one per peer.
    fn mic_tracks(&self) -> Vec<noxa_ui::PeerAudioStats> {
        let all = match self {
            Self::Voice(handle) => vec![handle.stats().borrow().clone()],
            Self::Call(handle) => handle.stats().borrow().values().cloned().collect(),
            #[cfg(test)]
            Self::Test(_) => Vec::new(),
        };
        all.iter()
            .flat_map(|s| s.tracks.iter())
            .filter(|t| !t.client.is_empty() && matches!(t.slot, None | Some(Slot::Mic)))
            .map(|t| noxa_ui::PeerAudioStats {
                client_id: t.client.clone(),
                packets_received: t.packets_received,
                packets_lost: t.packets_lost.max(0) as u64,
                jitter_ms: t.jitter_ms,
                bitrate_bps: t.bitrate,
            })
            .collect()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Place {
    Channel(i64),
    Call(String),
}

/// The media of one channel or private call.
pub(super) struct Session {
    pub place: Place,
    pub target: Option<Target>,
    /// By account in a call; one nameless entry in a channel.
    pub links: HashMap<String, LinkState>,
    keys: Option<KeyStatus>,
    tracks: Vec<(String, Slot)>,
    members: Vec<noxa_client_media::keys::RosterMember>,
    speakers: HashSet<String>,
    error: Option<String>,
    invisible: bool,
    attempt: usize,
    /// Why the last attempt ended.
    closed: Option<MediaReason>,
    retry: Option<Instant>,
    /// Names the session in the diagnostics the server collects.
    id: String,
}

impl Session {
    pub(super) fn new(place: Place) -> Self {
        Self {
            place,
            target: None,
            links: HashMap::new(),
            keys: None,
            tracks: Vec::new(),
            members: Vec::new(),
            speakers: HashSet::new(),
            error: None,
            invisible: false,
            attempt: 0,
            closed: None,
            retry: None,
            id: format!("rust-{:016x}", random()),
        }
    }

    #[cfg(test)]
    pub(super) fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    /// Whether this session only waited for the user to become visible.
    fn became_visible(&mut self, status: &str) -> bool {
        status != "invisible" && self.target.is_none() && std::mem::take(&mut self.invisible)
    }

    pub(super) fn connected(&self) -> bool {
        self.links.values().any(|s| *s == LinkState::Connected)
    }

    fn key_state(&self) -> KeyState {
        self.keys.as_ref().map_or(KeyState::Off, |keys| keys.state)
    }

    fn phase(&self) -> CallConnectionPhase {
        match (self.connected(), self.key_state()) {
            (false, _) => CallConnectionPhase::Connecting,
            (true, KeyState::Encrypted | KeyState::Partial) => CallConnectionPhase::Media,
            (true, _) => CallConnectionPhase::Connected,
        }
    }

    fn line(&self) -> String {
        if let Some(error) = &self.error {
            return error.clone();
        }
        if !self.connected() {
            // One failed attempt is normal right after a login.
            if self.attempt > 1
                && let Some(reason) = self.closed.filter(|r| *r != MediaReason::Closed)
            {
                return format!("{} Trying again…", reason_text(reason));
            }
            let has = |state| self.links.values().any(|s| *s == state);
            let text = if has(LinkState::Unstable) {
                "The connection is unstable. Trying again…"
            } else if has(LinkState::Reconnecting) || self.attempt > 0 {
                "Reconnecting…"
            } else {
                "Connecting…"
            };
            return text.to_owned();
        }
        match self.key_state() {
            KeyState::Off | KeyState::Keying => "Exchanging encryption keys…",
            KeyState::Paused => "Renewing encryption keys, nobody hears you…",
            KeyState::Partial => "End-to-end encrypted · keys still reaching some devices",
            KeyState::Encrypted => "End-to-end encrypted",
        }
        .to_owned()
    }
}

/// Which keys were already taken counts per receiving device.
pub(super) fn connection_name(tab: &str, cm: &ConnManager) -> String {
    format!("{tab}/{}", cm.session_snapshot().device_id)
}

/// Unpredictable, but not for secrets.
fn random() -> u64 {
    RandomState::new().hash_one(0)
}

pub(super) fn reason_text(reason: MediaReason) -> &'static str {
    match reason {
        MediaReason::ServerOutdated => {
            "This server does not support end-to-end encrypted voice yet. The server needs an update."
        }
        MediaReason::ClientOutdated => {
            "Voice on this server is end-to-end encrypted. Update noXa to join."
        }
        MediaReason::KeylessGuest => {
            "Voice is end-to-end encrypted. Guest sessions without a key identity cannot join voice."
        }
        MediaReason::NoDevice => {
            "This session has no secure device yet, so encryption keys cannot be exchanged."
        }
        MediaReason::SecureUnavailable => {
            "Secure messaging is not active on this device, so encryption keys cannot be exchanged."
        }
        MediaReason::Unavailable => {
            "End-to-end encrypted voice is unavailable on this server right now."
        }
        MediaReason::Codec => "This format cannot be end-to-end encrypted yet.",
        MediaReason::Recording => "The server records this channel, which encrypted voice refuses.",
        MediaReason::WhisperUnavailable => {
            "Whisper is unavailable while voice is end-to-end encrypted."
        }
        MediaReason::Preview => "Stream previews are off while media is end-to-end encrypted.",
        MediaReason::Invisible => {
            "Encrypted voice is unavailable while you are invisible. Become visible to join voice."
        }
        MediaReason::ChannelFull => {
            "This encrypted voice channel is full (at most 64 participants)."
        }
        MediaReason::Closed => "The encrypted voice session ended.",
    }
}

/// Decodes the JSON body of a server message.
pub(super) fn message<T: noxa_netproto::WireDecode + Default>(
    kind: MessageType,
    payload: &Value,
) -> Option<T> {
    let payload = match payload {
        Value::String(text) => text.clone().into_bytes(),
        other => serde_json::to_vec(other).ok()?,
    };
    decode::<T>(Some(&Frame::new(kind.0, payload))).ok()
}

/// What the settings keep as a device: an ID, or a name out of the lists.
/// `None` leaves IDs to the audio crate.
fn device_id(saved: &str, flow: AudioFlow) -> Option<String> {
    if saved == DEFAULT_DEVICE_NAME {
        return Some(String::new());
    }
    let browser = saved.len() == 64 && saved.bytes().all(|b| b.is_ascii_hexdigit());
    if browser || !noxa_client_audio::current_device_id(saved).1 {
        return None;
    }
    let devices = list_audio_devices(flow).unwrap_or_default();
    let named = devices.into_iter().find(|device| device.name == saved);
    // An unplugged one keeps its name: it cannot be opened, and that is said.
    Some(named.map_or_else(|| saved.to_owned(), |device| device.id))
}

fn device_items(flow: AudioFlow) -> Vec<AudioDeviceItem> {
    let devices = list_audio_devices(flow).unwrap_or_default();
    let items = devices.into_iter().map(|device| AudioDeviceItem {
        id: device.id,
        name: device.name,
    });
    items.collect()
}

pub(super) struct Actor {
    pub app: Weak<App>,
    pub hooks: Option<Arc<HostE2eeHooks>>,
    pub shared: Arc<Mutex<Shared>>,
    pub notes: mpsc::UnboundedSender<Note>,
    pub settings: Settings,
    pub roster: VoiceRoster,
    pub tab: String,
    pub cm: Option<Arc<ConnManager>>,
    /// Counts the logins and tab changes; older answers are void.
    pub login: u64,
    pub session: Option<Session>,
    pub generation: u64,
    pub calls: Calls,
    /// Where the running engine's sound goes. Every engine has its own, so
    /// that one that is still ending never reaches the next audience.
    pub outlet: Arc<Mutex<Option<Target>>>,
    pub videos: Videos,
    pub shares: Shares,
    pub codecs: Arc<dyn CodecBackend>,
    applied: noxa_client_audio::ChannelAudio,
    start_audio: AudioStarter,
    relay_only: bool,
    pub repaint: Arc<Mutex<Option<egui::Context>>>,
    replaying: bool,
    /// The channel the user left before the server confirmed it.
    leaving: i64,
    audio: HashMap<String, (bool, bool)>,
    publish_audio: watch::Sender<Option<(Arc<ConnManager>, bool, bool)>>,
    push_to_talk: bool,
    engine: Option<Arc<AudioEngine>>,
    mic: Arc<Mutex<MicCheck>>,
    start_check: CheckStarter,
    /// Microphone checks, one after the other: a stop always comes last.
    checks: mpsc::UnboundedSender<Box<dyn FnOnce() + Send>>,
    heard: HashMap<String, Instant>,
    ticked: Instant,
    positioned: Instant,
    reported: Instant,
    muted_hint: Option<Instant>,
    empty_hint: Option<Instant>,
    network: Option<std::net::IpAddr>,
}

impl Actor {
    fn new(
        app: Weak<App>,
        setup: VoiceSetup,
        shared: Arc<Mutex<Shared>>,
        notes: mpsc::UnboundedSender<Note>,
    ) -> Self {
        let (publish_audio, mut wanted) = watch::channel(None::<(Arc<ConnManager>, bool, bool)>);
        let told = (Arc::clone(&shared), Arc::clone(&setup.repaint));
        // One writer, so that the server ends up with the last state.
        tokio::spawn(async move {
            while wanted.changed().await.is_ok() {
                let state = wanted.borrow_and_update().clone();
                if let Some((cm, muted, deafened)) = state
                    && let Err(error) = set_audio_state(&cm, muted || deafened, deafened).await
                {
                    tracing::debug!(%error, "the server did not take the mute state");
                    // A new login tells it again.
                    if cm.session_snapshot().connected && !wanted.has_changed().unwrap_or(false) {
                        let text = format!("Others may see a wrong mute state: {error}");
                        let notice = Notice::Toast("Voice", text, ToastTone::Warn);
                        lock(&told.0).notices.push(notice);
                        wake_repaint(&told.1);
                    }
                }
            }
        });
        let seen = (Arc::clone(&shared), Arc::clone(&setup.repaint));
        let mic = MicCheck::new(move |event| {
            mic_check_event(&mut lock(&seen.0).status.ui, event);
            wake_repaint(&seen.1);
        });
        let (checks, mut queued) = mpsc::unbounded_channel::<Box<dyn FnOnce() + Send>>();
        tokio::spawn(async move {
            while let Some(job) = queued.recv().await {
                // Starting and stopping waits for the audio threads.
                let _ = tokio::task::spawn_blocking(job).await;
            }
        });
        let now = Instant::now();
        Self {
            app,
            hooks: setup.hooks,
            shared,
            notes,
            settings: setup.settings,
            roster: VoiceRoster::default(),
            tab: String::new(),
            cm: None,
            login: 0,
            session: None,
            generation: 0,
            calls: Calls::default(),
            outlet: Arc::default(),
            videos: Videos::default(),
            shares: Shares::default(),
            codecs: setup.codecs,
            applied: noxa_client_audio::ChannelAudio::default(),
            start_audio: setup.audio.unwrap_or_else(|| {
                Arc::new(|capture, playback, on_packet, on_event| {
                    let opus = OpusLibrary::load_default()?;
                    AudioEngine::start(opus, capture, playback, on_packet, on_event)
                })
            }),
            relay_only: setup.relay_only,
            repaint: setup.repaint,
            replaying: false,
            leaving: 0,
            audio: HashMap::new(),
            publish_audio,
            push_to_talk: false,
            engine: None,
            mic: Arc::new(Mutex::new(mic)),
            start_check: Arc::new(MicCheck::start),
            checks,
            heard: HashMap::new(),
            ticked: now,
            positioned: now,
            reported: now,
            muted_hint: None,
            empty_hint: None,
            network: None,
        }
    }

    async fn run(mut self, mut commands: Commands, mut noted: mpsc::UnboundedReceiver<Note>) {
        let mut ticks = tokio::time::interval(TICK);
        ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let done = loop {
            tokio::select! {
                biased;
                command = commands.recv() => match command {
                    Some(Command::Stop(done)) => break Some(done),
                    Some(command) => self.command(command).await,
                    None => break None,
                },
                Some(note) = noted.recv() => self.note(note).await,
                _ = ticks.tick(), if self.session.is_some()
                    || self.calls.busy()
                    || self.shares.waiting() =>
                {
                    self.tick().await;
                }
            }
        };
        self.end_call(true);
        self.end_session();
        let mic = Arc::clone(&self.mic);
        let engine = self.engine.take();
        let (ended, end) = oneshot::channel();
        // Dropping waits for the audio threads.
        let _ = self.checks.send(Box::new(move || {
            lock(&mic).stop();
            drop(engine);
            let _ = ended.send(());
        }));
        let _ = end.await;
        if let Some(done) = done {
            let _ = done.send(());
        }
    }

    async fn command(&mut self, command: Command) {
        match command {
            Command::App { tab, name, payload } => {
                self.app_event(tab.as_deref(), &name, &payload).await;
            }
            Command::MediaKey(tab, event) if tab == self.tab => {
                match self.session.as_ref().and_then(|s| s.target.as_ref()) {
                    Some(Target::Voice(handle)) => handle.media_key(event),
                    Some(Target::Call(handle)) => handle.media_key(event),
                    #[cfg(test)]
                    Some(Target::Test(_)) => {}
                    None => {}
                }
            }
            Command::MediaKey(..) => {}
            Command::PushToTalk(down) => {
                // Pressed before there is anything to talk to, it would open
                // the microphone later, unexpectedly.
                let down = down && self.session.is_some();
                self.push_to_talk = down;
                if let Some(engine) = &self.engine {
                    engine.set_ptt(down);
                }
            }
            Command::Audio {
                tab,
                muted,
                deafened,
            } => {
                self.audio.insert(tab.clone(), (muted, deafened));
                self.sync_audio();
                self.publish(&tab);
            }
            Command::Settings(settings) => {
                self.settings = *settings;
                self.apply_settings().await;
                self.calls_settings_changed();
                self.videos_settings_changed();
                self.shares_limits_changed();
            }
            Command::Retry => {
                if let Some(engine) = &self.engine {
                    engine.retry_microphone();
                }
                if self.session.as_ref().is_some_and(|s| s.target.is_none()) {
                    self.boot();
                }
            }
            // Private calls notice a dead connection by themselves.
            Command::Resumed => {
                let target = self.session.as_ref().and_then(|s| s.target.as_ref());
                if let Some(Target::Voice(handle)) = target {
                    handle.resumed();
                }
            }
            Command::Leave => {
                self.forget_shares();
                self.leaving = self.me().map_or(0, |me| me.channel_id);
                if matches!(
                    self.session.as_ref().map(|s| &s.place),
                    Some(Place::Channel(_))
                ) {
                    self.end_session();
                }
            }
            Command::StillThere(error) => {
                self.tell(
                    "Voice",
                    format!("Leaving failed: {error}"),
                    ToastTone::Error,
                );
                self.leaving = 0;
                self.place().await;
            }
            Command::Stay => {
                self.leaving = 0;
                self.place().await;
            }
            Command::PrioritySpeaker(active) => self.priority_speaker(active),
            Command::RefreshDevices => self.refresh_devices(),
            Command::MicCheck(command, settings) => self.mic_check(command, settings),
            Command::StartCall {
                camera,
                target,
                conversation,
            } => self.start_call(target, conversation, camera),
            Command::AcceptCall(id) => self.accept_call(&id),
            Command::EndCall(id) => {
                if self.calls.id() == Some(id.as_str()) {
                    self.end_call(true);
                }
            }
            Command::Watch(key, active) => self.watch_stream(&key, active),
            Command::StreamQuality(key, quality) => self.stream_quality(key, quality),
            Command::StreamFocus(key) => {
                self.videos.focus = key;
                self.sync_qualities();
            }
            Command::StageGains(gains) => {
                self.videos.gains = gains;
                self.sync_sources();
            }
            Command::ShareVideo(slot, video) => {
                self.share_video(slot, video);
                self.show();
                let mut shared = lock(&self.shared);
                if let Some(count) = shared.pending_video.get_mut(&slot) {
                    *count -= 1;
                    if *count == 0 {
                        shared.pending_video.remove(&slot);
                    }
                }
                drop(shared);
                wake_repaint(&self.repaint);
                return;
            }
            Command::Stop(_) => {}
        }
        self.show();
    }

    async fn app_event(&mut self, tab: Option<&str>, name: &str, payload: &Value) {
        let named = payload
            .as_str()
            .filter(|_| name.starts_with("tab_"))
            .or(tab);
        if name == "tab_reset" {
            self.change_login(named.unwrap_or_default());
            return;
        }
        if name == "app_closing" {
            self.change_login("");
            return;
        }
        if named != Some(self.tab.as_str()) {
            if name == "tab_closed" {
                self.audio.remove(named.unwrap_or_default());
            }
            return;
        }
        match name {
            "tab_closed" => {
                self.audio.remove(&self.tab.clone());
                self.change_login("");
            }
            "disconnected" | "tab_disconnected" | "intentional_disconnect" => {
                if name == "intentional_disconnect" {
                    self.forget_shares();
                } else {
                    self.shares_interrupted();
                }
                self.end_call(false);
                self.end_session();
            }
            "snapshot" => {
                if let Some(json) = payload.as_str() {
                    self.roster.snapshot(json);
                } else {
                    self.roster.snapshot(&payload.to_string());
                }
                self.roster_news().await;
            }
            "tab_replay_done" => {
                self.replaying = false;
                self.publish(&self.tab.clone());
                self.place().await;
            }
            "event" => self.server_event(payload).await,
            _ => self.media_event(name, payload),
        }
    }

    fn media_event(&mut self, name: &str, payload: &Value) {
        if name == "media_limits_changed" {
            self.shares_limits_changed();
        }
        let Some(target) = self.session.as_ref().and_then(|s| s.target.as_ref()) else {
            return;
        };
        match (target, name) {
            (Target::Voice(handle), "offer") => {
                if let Some(offer) = message::<WebRTCOffer>(MSG_WEBRTC_OFFER, payload) {
                    handle.server_offer(offer.sdp);
                }
            }
            (Target::Voice(handle), "ice") => {
                if let Some(candidate) = message::<IceCandidate>(MSG_ICE_CANDIDATE, payload) {
                    handle.server_candidate(candidate);
                }
            }
            (Target::Voice(handle), "relay_changed") => handle.relay_changed(),
            (Target::Voice(handle), "media_limits_changed") => handle.limits_changed(),
            (Target::Call(handle), "relay_changed") => handle.relay_changed(),
            _ => {}
        }
    }

    async fn server_event(&mut self, payload: &Value) {
        let parsed;
        let event = if let Some(text) = payload.as_str() {
            parsed = serde_json::from_str::<Value>(text).unwrap_or_default();
            &parsed
        } else {
            payload
        };
        let kind = event.get("type").and_then(Value::as_str).unwrap_or("");
        let data = event.get("data").unwrap_or(&Value::Null);
        match kind {
            "position" => self.position(data),
            "private_call" if !self.replaying => {
                if let Some(id) = data.get("id").and_then(Value::as_str) {
                    self.fetch_call(id);
                }
            }
            "private_call_signal" if !self.replaying => self.call_signal(data),
            "stream_watch_resume" => self.videos.resume(data),
            "stream_upload_changed" => self.videos.poll_now(),
            _ if self.roster.event(kind, data) => {
                self.roster_news().await;
            }
            _ => {}
        }
    }

    async fn roster_news(&mut self) {
        self.roster_changed();
        if let Some(me) = self.me()
            && let Some(session) = &mut self.session
            && session.became_visible(&me.status)
        {
            self.boot();
        }
        self.place().await;
        if self.channel_audio() != self.applied {
            self.apply_settings().await;
        }
    }

    /// Another login or tab: nothing of the old one may go on.
    fn change_login(&mut self, tab: &str) {
        if tab != self.tab {
            self.forget_shares();
        }
        self.end_call(true);
        self.end_session();
        self.login += 1;
        self.calls = Calls::default();
        self.roster = VoiceRoster::default();
        tab.clone_into(&mut self.tab);
        self.replaying = true;
        self.leaving = 0;
        self.cm = None;
    }

    pub(super) fn cm(&mut self) -> Option<Arc<ConnManager>> {
        let current = self.app.upgrade()?.tab_cm_by_id(&self.tab)?;
        self.cm = Some(Arc::clone(&current));
        Some(current)
    }

    pub(super) fn my_id(&mut self) -> Option<String> {
        Some(self.cm()?.session_snapshot().client_id).filter(|id| !id.is_empty())
    }

    pub(super) fn me(&mut self) -> Option<VoiceClient> {
        let id = self.my_id()?;
        self.roster.get(&id).cloned()
    }

    /// Puts the media where the server says we are.
    async fn place(&mut self) {
        if self.replaying {
            return;
        }
        let mut channel = self.me().map_or(0, |me| me.channel_id);
        if channel == self.leaving {
            channel = 0;
        } else {
            self.leaving = 0;
        }
        let now = match self.session.as_ref().map(|s| &s.place) {
            Some(Place::Channel(now)) => *now,
            Some(Place::Call(_)) if channel == 0 => return,
            _ => 0,
        };
        if now == channel {
            return;
        }
        if channel == 0 {
            self.end_session();
            return;
        }
        // A private call and a channel never share the microphone.
        self.end_call(true);
        let moving = self.session.as_ref().and_then(|s| s.target.clone());
        let Some(Target::Voice(handle)) = moving else {
            self.forget_shares();
            self.end_session();
            self.session = Some(Session::new(Place::Channel(channel)));
            self.boot();
            return;
        };
        // Before anything is sent there: what was said here stays here.
        self.push_to_talk = false;
        if let Some(engine) = &self.engine {
            engine.new_audience();
            engine.clear_sources();
        }
        let members = self.roster.members();
        if let Some(session) = &mut self.session {
            session.place = Place::Channel(channel);
            session.tracks.clear();
            session.speakers.clear();
            session.members.clone_from(&members);
        }
        self.heard.clear();
        // Nobody there chose to be seen here, or to see.
        self.forget_shares();
        self.videos.reset();
        *lock(&self.videos.link) = Some(Target::Voice(handle.clone()));
        handle.move_channel(channel, members);
        self.roster_changed();
        self.apply_settings().await;
    }

    /// Starts the media of [`Self::session`], or starts it again.
    pub(super) fn boot(&mut self) {
        let Some(session) = &mut self.session else {
            return;
        };
        self.generation += 1;
        session.error = None;
        session.invisible = false;
        session.retry = None;
        session.links.clear();
        session.keys = None;
        let generation = self.generation;
        let notes = self.notes.clone();
        let ready = self.hooks.clone().zip(self.cm());
        let Some((hooks, cm)) = ready else {
            let reason = reason_text(MediaReason::SecureUnavailable).to_owned();
            self.fail(reason);
            return;
        };
        tokio::spawn(async move {
            let made = tokio::task::spawn_blocking(move || hooks.ensure_ratchet_manager(&cm));
            let result = made.await.unwrap_or_else(|e| Err(e.to_string()));
            let _ = notes.send(Note::Ratchet(generation, result));
        });
    }

    async fn ratchet_ready(&mut self, ratchet: Result<Arc<RatchetSessionManager>, String>) {
        let ratchet = match ratchet {
            Ok(ratchet) => ratchet,
            Err(error) => {
                tracing::warn!(%error, "secure voice is not ready");
                let reason = match error.as_str() {
                    ERR_RATCHET_GUEST => MediaReason::KeylessGuest,
                    ERR_RATCHET_SERVER_OUTDATED => MediaReason::ServerOutdated,
                    _ => MediaReason::SecureUnavailable,
                };
                self.media_closed(reason);
                return;
            }
        };
        if let Err(error) = self.start_engine().await {
            self.fail(format!("The sound system cannot start: {error}"));
            return;
        }
        let (Some(cm), Some(session)) = (self.cm(), &mut self.session) else {
            return;
        };
        let connection = connection_name(&self.tab, &cm);
        let link = ConnLink::new(cm, ratchet);
        let generation = self.generation;
        let place = session.place.clone();
        let target = match place {
            Place::Channel(channel) => {
                session.members = self.roster.members();
                session.speakers.clear();
                let config = VoiceConfig {
                    channel,
                    connection,
                    roster: session.members.clone(),
                    publish: vec![(Slot::Mic, Codec::Opus)],
                    relay_only: self.relay_only,
                };
                let (handle, outputs) = voice::start(Arc::new(link), config);
                self.pump(outputs.events, outputs.frames, move |event| {
                    Note::Voice(generation, event)
                });
                Some(Target::Voice(handle))
            }
            Place::Call(_) => self.start_call_media(link).map(Target::Call),
        };
        if let Some(session) = &mut self.session {
            session.target.clone_from(&target);
        }
        *lock(&self.videos.link) = target.clone();
        *lock(&self.outlet) = target;
        self.roster_changed();
    }

    /// Plays received frames and passes the events of a session on.
    pub(super) fn pump<E: Send + 'static>(
        &self,
        mut events: mpsc::UnboundedReceiver<E>,
        mut frames: mpsc::Receiver<ReceivedFrame>,
        note: impl Fn(E) -> Note + Send + 'static,
    ) {
        let notes = self.notes.clone();
        tokio::spawn(async move {
            while let Some(event) = events.recv().await {
                if notes.send(note(event)).is_err() {
                    break;
                }
            }
        });
        let Some(engine) = self.engine.as_ref().map(Arc::downgrade) else {
            return;
        };
        let screens = Arc::clone(&self.videos.screens);
        tokio::spawn(async move {
            while let Some(frame) = frames.recv().await {
                if frame.slot.is_video() {
                    show_frame(&screens, frame);
                    continue;
                }
                let Some(engine) = engine.upgrade() else {
                    break;
                };
                let id = source_id(&frame.client, frame.slot);
                engine.push_packet(&id, frame.sequence, frame.rtp_timestamp, &frame.data);
            }
        });
    }

    async fn start_engine(&mut self) -> Result<(), String> {
        if self.engine.is_some() {
            return Ok(());
        }
        let start = Arc::clone(&self.start_audio);
        let (settings, channel) = (self.settings.clone(), self.channel_audio());
        self.applied = channel;
        *lock(&self.outlet) = None;
        self.outlet = Arc::default();
        let outlet = Arc::clone(&self.outlet);
        let offset = random() as u32;
        let on_packet = move |packet: EncodedPacket| {
            // The lock is held while sending: once the outlet is taken away,
            // no frame is on its way any more.
            if let Some(target) = &*lock(&outlet) {
                let frame = EncodedFrame {
                    codec: Codec::Opus,
                    rtp_timestamp: packet.timestamp.wrapping_add(offset),
                    data: packet.payload.into(),
                    keyframe: false,
                    audio_level: Some(AudioLevel {
                        level: packet.level,
                        voice: packet.speaking,
                    }),
                };
                target.send(Slot::Mic, frame);
            }
        };
        let notes = self.notes.clone();
        let on_event = move |event| {
            let _ = notes.send(Note::Audio(event));
        };
        let (muted, deafened, ptt) = (self.mic_muted(), self.wanted_audio().1, self.push_to_talk);
        let engine = tokio::task::spawn_blocking(move || {
            let (capture, playback) = device_settings(&settings, channel);
            let engine = start(capture, playback, Box::new(on_packet), Box::new(on_event))?;
            engine.set_muted(muted);
            engine.set_deafened(deafened);
            engine.set_ptt(ptt);
            Ok::<_, String>(engine)
        });
        self.engine = Some(Arc::new(engine.await.map_err(|e| e.to_string())??));
        Ok(())
    }

    fn channel_audio(&self) -> noxa_client_audio::ChannelAudio {
        match self.session.as_ref().map(|s| &s.place) {
            Some(Place::Channel(channel)) => self.roster.channel_audio(*channel),
            _ => noxa_client_audio::ChannelAudio::default(),
        }
    }

    async fn apply_settings(&mut self) {
        let Some(engine) = self.engine.clone() else {
            return;
        };
        let (settings, channel) = (self.settings.clone(), self.channel_audio());
        self.applied = channel;
        // Looking a device up by its name asks Windows.
        let _ = tokio::task::spawn_blocking(move || {
            let (capture, playback) = device_settings(&settings, channel);
            engine.set_capture(capture);
            engine.set_playback(playback);
        })
        .await;
    }

    /// Ends the media at once; nothing recorded so far is sent any more.
    pub(super) fn end_session(&mut self) {
        *lock(&self.outlet) = None;
        self.end_shares();
        self.videos.reset();
        self.push_to_talk = false;
        self.generation += 1;
        if let Some(target) = self.session.take().and_then(|s| s.target) {
            target.close();
        }
        self.heard.clear();
        if let Some(engine) = self.engine.take() {
            tokio::task::spawn_blocking(move || drop(engine));
        }
    }

    /// Only the user can go on from here. The microphone is closed.
    pub(super) fn fail(&mut self, error: String) {
        // A call that only rings has no session yet.
        let place = self.session.as_ref().map(|s| &s.place);
        if matches!(place, Some(Place::Call(_))) {
            self.call_failed(error);
            return;
        }
        *lock(&self.outlet) = None;
        self.forget_shares();
        self.videos.reset();
        self.generation += 1;
        if let Some(engine) = self.engine.take() {
            tokio::task::spawn_blocking(move || drop(engine));
        }
        if let Some(session) = &mut self.session {
            session.target = None;
            session.links.clear();
            session.keys = None;
            session.error = Some(error.clone());
        }
        self.tell("Voice", error, ToastTone::Error);
    }

    fn media_closed(&mut self, reason: MediaReason) {
        let online = self.cm().is_some_and(|cm| cm.session_snapshot().connected);
        let Some(session) = &mut self.session else {
            return;
        };
        if matches!(session.place, Place::Call(_)) {
            self.call_failed(reason_text(reason).to_owned());
            return;
        }
        // Our own login can outlive the session that says "closed".
        if reason.terminal() && reason != MediaReason::Closed {
            session.invisible = reason == MediaReason::Invisible;
            self.fail(reason_text(reason).to_owned());
            return;
        }
        *lock(&self.outlet) = None;
        self.videos.interrupted();
        session.target = None;
        session.links.clear();
        session.keys = None;
        session.closed = Some(reason);
        if online {
            let wait = RETRY[session.attempt.min(RETRY.len() - 1)];
            session.attempt += 1;
            session.retry = Some(Instant::now() + Duration::from_secs(wait));
        }
        self.shares_interrupted();
    }

    async fn note(&mut self, note: Note) {
        match note {
            Note::Ratchet(generation, ratchet) if generation == self.generation => {
                self.ratchet_ready(ratchet).await;
            }
            Note::Voice(generation, event) if generation == self.generation => {
                self.voice_event(event);
            }
            Note::Call(generation, event) if generation == self.generation => {
                self.call_event(event);
            }
            Note::Ratchet(..) | Note::Voice(..) | Note::Call(..) => return,
            Note::Audio(event) => self.audio_event(event),
            Note::CallStarted(login, cm, call) => self.call_started(login, cm, call),
            Note::CallState(login, id, call) => {
                if login == self.login {
                    self.call_state(&id, call);
                }
            }
            Note::SafetyNumber(login, id, number) => self.safety_number(login, &id, number),
            Note::Streams(round, list) => self.streams_listed(round, *list),
            Note::Watched(round, session, key, revision, result) => {
                self.watched(round, session, &key, revision, result);
            }
            Note::Published(number, slot, result) => self.published(number, slot, result),
            Note::Capturing(number, slot, result) => self.capturing(number, slot, result),
            Note::Sounding(slot, wanted, sound, told) => self.sounding(slot, &wanted, sound, told),
            Note::Position(place) => {
                if let Some(engine) = &self.engine {
                    engine.set_listener(place.as_ref().map(|p| p.0.clone()));
                }
                if let (Some((_, mut update)), Some(cm)) = (place, self.cm())
                    && let Some(Place::Channel(channel)) = self.session.as_ref().map(|s| &s.place)
                {
                    update.channel_id = *channel;
                    tokio::spawn(async move { publish_position(&cm, true, update).await });
                }
            }
        }
        self.show();
    }

    fn voice_event(&mut self, event: VoiceEvent) {
        let Some(session) = &mut self.session else {
            return;
        };
        match event {
            VoiceEvent::State(state) => {
                session.links.insert(String::new(), state);
                if state == LinkState::Connected {
                    session.attempt = 0;
                    session.closed = None;
                }
                self.shares_connected(state);
            }
            VoiceEvent::Tracks(tracks) => {
                session.tracks = tracks;
                // Somebody new may show something.
                self.videos.poll_now();
                self.sync_sources();
            }
            VoiceEvent::Keys(keys) => session.keys = Some(keys),
            VoiceEvent::KeyframeNeeded(slot) => self.keyframe_needed(slot),
            VoiceEvent::TargetBitrate {
                slot,
                bits_per_second,
            } => self.target_bitrate(slot, bits_per_second),
            VoiceEvent::NegotiationFailed(error) => {
                tracing::warn!(%error, "voice negotiation failed");
            }
            VoiceEvent::Closed(reason) => self.media_closed(reason),
        }
    }

    pub(super) fn set_keys(&mut self, keys: KeyStatus) {
        if let Some(session) = &mut self.session {
            session.keys = Some(keys);
        }
    }

    pub(super) fn set_tracks(&mut self, tracks: Vec<(String, Slot)>) {
        if let Some(session) = &mut self.session {
            session.tracks = tracks;
        }
        self.sync_sources();
    }

    /// Gives the mixer a source for every voice and shared sound that can
    /// arrive, and drops the others.
    pub(super) fn sync_sources(&mut self) {
        let (Some(engine), Some(session)) = (&self.engine, &self.session) else {
            return;
        };
        engine.set_stage_gains(self.videos.gains.clone());
        let mut wanted = HashSet::new();
        for (client, slot) in &session.tracks {
            let kind = match slot {
                Slot::Mic => SourceKind::Voice,
                Slot::ScreenAudio => SourceKind::Share,
                Slot::Cam | Slot::Screen => continue,
            };
            // The sound of a screen belongs to its picture.
            if *slot == Slot::ScreenAudio && !self.videos.watches(client, Slot::Screen) {
                continue;
            }
            let user = match &session.place {
                Place::Channel(_) => self.roster.get(client).map(|c| c.unique_id.clone()),
                Place::Call(_) => self.calls.user_of(client),
            };
            let id = source_id(client, *slot);
            let info = SourceInfo {
                kind,
                client_id: client.clone(),
                user_id: user.unwrap_or_default(),
            };
            if let Err(error) = engine.set_source(&id, info) {
                tracing::warn!(%error, "a voice cannot be played");
            }
            wanted.insert(id);
        }
        for (id, _) in engine.source_levels() {
            if !wanted.contains(&id) {
                engine.remove_source(&id);
            }
        }
    }

    fn audio_event(&mut self, event: AudioEvent) {
        match event {
            AudioEvent::Microphone(state) => {
                if let Some(problem) = microphone(state).problem() {
                    self.tell("Microphone", problem, ToastTone::Warn);
                }
            }
            AudioEvent::MicrophoneSwitchFailed(error) => self.tell(
                "Microphone",
                format!("The chosen microphone cannot be opened, the previous one stays: {error}"),
                ToastTone::Warn,
            ),
            AudioEvent::OutputUnavailable(error) => self.tell(
                "Audio output",
                format!("The chosen output cannot be opened: {error}"),
                ToastTone::Warn,
            ),
            AudioEvent::OutputDisconnected { device } => self.tell(
                "Audio output",
                format!("{device} was disconnected. Choose an output in the audio settings."),
                ToastTone::Warn,
            ),
            AudioEvent::SavedDeviceReplaced(flow) => {
                lock(&self.shared)
                    .notices
                    .push(Notice::DeviceReplaced(flow));
            }
            AudioEvent::Speaking(_) => {}
        }
    }

    pub(super) fn tell(&self, title: &'static str, text: String, tone: ToastTone) {
        let notice = Notice::Toast(title, text, tone);
        lock(&self.shared).notices.push(notice);
        wake_repaint(&self.repaint);
    }

    /// Tells the session and the mixer who is there and who speaks.
    fn roster_changed(&mut self) {
        let Some(me) = self.me() else {
            return;
        };
        if let Some(session) = &mut self.session
            && matches!(session.place, Place::Channel(_))
            && let Some(Target::Voice(handle)) = &session.target
        {
            // The order of a map is random, the list must not look changed.
            let mut members = self.roster.members();
            members.sort_by(|a, b| a.client_id.cmp(&b.client_id));
            if members != session.members {
                handle.set_roster(members.clone());
                session.members = members;
            }
            let speakers = self.roster.speakers(&me);
            if speakers != session.speakers {
                handle.set_speakers(speakers.clone());
                session.speakers = speakers;
            }
        }
        if let Some(engine) = &self.engine {
            let (active, exempt) = self.roster.ducking(&me);
            engine.set_ducking(active, exempt);
        }
        self.sync_sources();
        self.sync_audio();
    }

    /// What the user chose in this tab: muted, deafened.
    fn wanted_audio(&self) -> (bool, bool) {
        self.audio.get(&self.tab).copied().unwrap_or_default()
    }

    fn mic_muted(&mut self) -> bool {
        let channel = matches!(
            self.session.as_ref().map(|s| &s.place),
            Some(Place::Channel(_))
        );
        self.wanted_audio().0 || (channel && self.me().is_some_and(|me| me.server_muted))
    }

    /// Deafened by the server is not asked here: the server sends nothing
    /// then, and such a person may still speak.
    fn sync_audio(&mut self) {
        let (muted, deafened) = (self.mic_muted(), self.wanted_audio().1);
        if let Some(engine) = &self.engine {
            engine.set_muted(muted);
            engine.set_deafened(deafened);
        }
    }

    fn publish(&self, tab: &str) {
        let cm = self.app.upgrade().and_then(|app| app.tab_cm_by_id(tab));
        if let (Some(cm), Some((muted, deafened))) = (cm, self.audio.get(tab)) {
            self.publish_audio
                .send_replace(Some((cm, *muted, *deafened)));
        }
    }

    fn priority_speaker(&mut self, active: bool) {
        let Some(cm) = self.cm() else {
            return;
        };
        let shared = Arc::clone(&self.shared);
        tokio::spawn(async move {
            if let Err(error) = set_priority_speaker(&cm, active).await {
                let notice = Notice::Toast("Priority speaker", error, ToastTone::Warn);
                lock(&shared).notices.push(notice);
            }
        });
    }

    fn position(&self, data: &Value) {
        let text = |key: &str| data.get(key).and_then(Value::as_str).unwrap_or_default();
        let number = |key: &str| data.get(key).and_then(Value::as_f64).unwrap_or(f64::NAN);
        let channel = data.get("channel_id").and_then(Value::as_i64);
        let here = match self.session.as_ref().map(|s| &s.place) {
            Some(Place::Channel(channel)) => Some(*channel),
            _ => None,
        };
        if let Some(engine) = &self.engine
            && self.settings.positional_audio
            && here.is_some()
            && channel == here
        {
            let position = Position {
                context: text("context").to_owned(),
                at: [number("x"), number("y"), number("z")],
            };
            engine.set_position(text("client_id"), position);
        }
    }

    fn read_position(&self) {
        let Some(path) = self.app.upgrade().and_then(|a| a.settings_file_path().ok()) else {
            return;
        };
        let notes = self.notes.clone();
        tokio::task::spawn_blocking(move || {
            let place = read_positional_input(true, &path).ok().map(|input| {
                let update = input.position_update();
                let listener = Listener {
                    position: Position {
                        context: input.context.clone(),
                        at: [input.x, input.y, input.z],
                    },
                    forward: input.forward,
                    up: input.up,
                };
                (listener, update)
            });
            let _ = notes.send(Note::Position(place));
        });
    }

    async fn tick(&mut self) {
        let now = Instant::now();
        let slept = now.duration_since(std::mem::replace(&mut self.ticked, now)) > SLEPT;
        self.poll_call(now);
        if self
            .session
            .as_ref()
            .is_some_and(|s| s.retry.is_some_and(|at| at <= now))
        {
            self.boot();
        }
        let target = self.session.as_ref().and_then(|s| s.target.clone());
        if let (true, Some(Target::Voice(handle))) = (slept, &target) {
            handle.resumed();
        }
        if self.settings.positional_audio
            && self.engine.is_some()
            && now.duration_since(self.positioned) >= POSITION_INTERVAL
        {
            self.positioned = now;
            self.read_position();
        }
        if now.duration_since(self.reported) >= REPORT_INTERVAL {
            self.reported = now;
            self.report(target.as_ref());
        }
        self.hints(now);
        self.videos_tick(now);
        self.shares_tick(now);
        self.show();
    }

    fn report(&mut self, target: Option<&Target>) {
        let network = local_address();
        let moved = network.is_some() && self.network.is_some() && network != self.network;
        self.network = network.or(self.network);
        if let (true, Some(Target::Voice(handle))) = (moved, target) {
            handle.network_changed();
        }
        let Some(stats) = target.and_then(Target::stats) else {
            return;
        };
        if let Some(engine) = &self.engine {
            engine.set_packet_loss((stats.loss_out * 100.0).round() as u8);
        }
        let (muted, deafened) = self.wanted_audio();
        let Some(session) = &self.session else {
            return;
        };
        let Place::Channel(channel) = session.place else {
            return;
        };
        let known = |kind: &str| if kind.is_empty() { "unknown" } else { kind }.to_owned();
        let telemetry = VoiceTelemetry {
            session_id: session.id.clone(),
            channel_id: channel,
            connection_state: if session.connected() {
                "connected"
            } else {
                "connecting"
            }
            .to_owned(),
            output_state: "running".to_owned(),
            rtt_ms: stats.rtt_ms,
            muted,
            deafened,
            volume: i64::from(self.settings.volume),
            voice_limiter: self.settings.voice_limiter,
            gain_normalize: self.settings.gain_normalize,
            transport: Some(VoiceIceTransport {
                protocol: "unknown".to_owned(),
                relay_protocol: "unknown".to_owned(),
                local_candidate: known(&stats.local_candidate),
                remote_candidate: known(&stats.remote_candidate),
            }),
            ..VoiceTelemetry::default()
        };
        if let Some(cm) = self.cm() {
            tokio::spawn(async move {
                let version = noxa_version::string();
                if let Err(error) = report_voice_diagnostics(&cm, telemetry, &version).await {
                    tracing::debug!(%error, "voice diagnostics were not sent");
                }
            });
        }
    }

    /// Talking that nobody hears: muted, or alone in the channel.
    fn hints(&mut self, now: Instant) {
        let Some(engine) = &self.engine else {
            return;
        };
        let status = engine.mic_status();
        let due =
            |last: Option<Instant>, pause| last.is_none_or(|at| now.duration_since(at) >= pause);
        if status.talking_while_blocked
            && self.settings.warn_muted_talking
            && due(self.muted_hint, MUTED_HINT_PAUSE)
        {
            self.muted_hint = Some(now);
            let push_to_talk =
                ActivationMode::parse(&self.settings.activation_mode) == ActivationMode::PushToTalk;
            let text = if push_to_talk && !self.mic_muted() {
                "You are talking, but push-to-talk is not pressed."
            } else {
                "You are talking while your microphone is muted."
            };
            self.tell("Microphone", text.to_owned(), ToastTone::Info);
        } else if status.talking
            && self.settings.warn_empty_channel
            && due(self.empty_hint, EMPTY_HINT_PAUSE)
            && matches!(
                self.session.as_ref().map(|s| &s.place),
                Some(Place::Channel(_))
            )
            && self.me().is_some_and(|me| self.roster.alone(&me))
        {
            self.empty_hint = Some(now);
            let text = "Nobody is in your channel.".to_owned();
            self.tell("Voice", text, ToastTone::Info);
        }
    }

    fn refresh_devices(&self) {
        let (shared, repaint) = (Arc::clone(&self.shared), Arc::clone(&self.repaint));
        tokio::task::spawn_blocking(move || {
            let inputs = device_items(AudioFlow::Capture);
            let outputs = device_items(AudioFlow::Render);
            let ui = &mut lock(&shared).status.ui;
            (ui.input_devices, ui.output_devices) = (inputs, outputs);
            wake_repaint(&repaint);
        });
    }

    fn mic_check(&self, command: MicCheckCommand, settings: Box<Settings>) {
        let (mic, shared) = (Arc::clone(&self.mic), Arc::clone(&self.shared));
        let start = Arc::clone(&self.start_check);
        let _ = self.checks.send(Box::new(move || {
            let (capture, playback) = device_settings(&settings, Default::default());
            let mut mic = lock(&mic);
            match command {
                MicCheckCommand::Start { mode, loopback } => {
                    mic.stop();
                    let next_phase = match mode {
                        MicCheckMode::Test => MicCheckPhase::Testing,
                        MicCheckMode::Record => MicCheckPhase::Recording,
                        MicCheckMode::Calibration => MicCheckPhase::CalibratingSilence,
                    };
                    let want_loopback = mode == MicCheckMode::Test && loopback;
                    // Before the start, whose failure may be told at once.
                    {
                        let check = &mut lock(&shared).status.ui.mic_check;
                        check.phase = next_phase;
                        check.error = None;
                        check.loopback = want_loopback;
                        check.device.clear();
                        check.quality.clear();
                        check.level = 0.0;
                        check.level_db = -60.0;
                        check.seconds_left =
                            if matches!(mode, MicCheckMode::Record | MicCheckMode::Calibration) {
                                5
                            } else {
                                0
                            };
                        if mode == MicCheckMode::Calibration {
                            check.suggested_threshold = None;
                        }
                    }
                    match start(&mut mic, mode, capture, &playback.device_id) {
                        Ok(_) => {
                            let loopback_err = if want_loopback {
                                mic.set_loopback(true).err()
                            } else {
                                None
                            };
                            let ui = &mut lock(&shared).status.ui.mic_check;
                            if let Some(err) = loopback_err {
                                ui.loopback = false;
                                ui.error = Some(err);
                            }
                            ui.has_recording = mic.has_recording();
                        }
                        Err(error) => {
                            let ui = &mut lock(&shared).status.ui.mic_check;
                            ui.phase = MicCheckPhase::Idle;
                            ui.loopback = false;
                            ui.seconds_left = 0;
                            ui.error = Some(error);
                            ui.has_recording = mic.has_recording();
                        }
                    }
                }
                MicCheckCommand::Loopback(on) => {
                    {
                        let ui = &mut lock(&shared).status.ui.mic_check;
                        if !mic.running() || ui.phase != MicCheckPhase::Testing {
                            return;
                        }
                        // Publish requested loopback state BEFORE launching the
                        // output worker so an immediate asynchronous `OutputFailed`
                        // event cannot be overwritten by `Ok(())`.
                        ui.loopback = on;
                        ui.error = None;
                    }
                    if let Err(error) = mic.set_loopback(on) {
                        let ui = &mut lock(&shared).status.ui.mic_check;
                        ui.loopback = false;
                        ui.error = Some(error);
                    }
                }
                MicCheckCommand::Play => {
                    // Reject stale playback requests queued behind a newly started
                    // capture so we never reset an active mic check's phase to Idle.
                    if mic.running() {
                        return;
                    }
                    if !mic.has_recording() {
                        let ui = &mut lock(&shared).status.ui.mic_check;
                        ui.has_recording = false;
                        if ui.phase == MicCheckPhase::Playing {
                            ui.phase = MicCheckPhase::Idle;
                        }
                        return;
                    }
                    // Stop any prior playback worker BEFORE publishing `Playing`
                    // so a double-click's previous worker cannot emit
                    // `PlaybackFinished` and reset the new playback's phase to `Idle`,
                    // while publishing `Playing` before spawning the new worker keeps
                    // an immediate `OutputFailed` from being overwritten by `Ok(())`.
                    mic.stop_playback();
                    {
                        let ui = &mut lock(&shared).status.ui.mic_check;
                        ui.phase = MicCheckPhase::Playing;
                        ui.error = None;
                    }
                    match mic.play_recording(&playback.device_id) {
                        Ok(()) => {
                            let ui = &mut lock(&shared).status.ui.mic_check;
                            ui.has_recording = mic.has_recording();
                        }
                        Err(error) => {
                            let ui = &mut lock(&shared).status.ui.mic_check;
                            ui.phase = MicCheckPhase::Idle;
                            ui.error = Some(error);
                            ui.has_recording = mic.has_recording();
                        }
                    }
                }
                MicCheckCommand::Stop => {
                    mic.stop_playback();
                    mic.stop();
                    let ui = &mut lock(&shared).status.ui.mic_check;
                    ui.phase = MicCheckPhase::Idle;
                    ui.loopback = false;
                    ui.quality.clear();
                    ui.level = 0.0;
                    ui.level_db = -60.0;
                    ui.seconds_left = 0;
                    ui.error = None;
                    ui.has_recording = mic.has_recording();
                }
            }
        }));
    }

    /// Publishes the current state to the UI.
    fn show(&mut self) {
        let now = Instant::now();
        let me = self.me();
        let mut status = VoiceStatus {
            tab: self.tab.clone(),
            call: self.call_view(),
            push_to_talk: self.push_to_talk,
            videos: self.videos.views(now),
            own: self.shares.views(),
            ..VoiceStatus::default()
        };
        let ui = &mut status.ui;
        if let Some(me) = &me {
            ui.server_muted = me.server_muted;
            ui.server_deafened = me.server_deafened;
            ui.priority_speaker = me.priority_speaker;
        }
        if let Some(session) = &self.session {
            if let Place::Channel(channel) = session.place {
                status.channel = channel;
            }
            status.phase = session.phase();
            ui.status = session.line();
            if let (Place::Call(_), true) = (&session.place, session.connected()) {
                let missing = self.call_missing(session);
                if !missing.is_empty() {
                    ui.status = format!("Not connected to {}", missing.join(", "));
                }
            }
            ui.error.clone_from(&session.error);
            if let Some(keys) = &session.keys {
                status.key_epoch = keys.epoch;
                ui.key_failures = keys.failed.iter().map(|f| f.principal.clone()).collect();
            }
            if let Some(target) = &session.target {
                if let Some(stats) = target.stats() {
                    ui.network = network(&stats);
                }
                ui.peer_stats = target.mic_tracks();
            }
        }
        if let (Some(engine), Some(session)) = (&self.engine, &self.session) {
            let mic = engine.mic_status();
            let live = session.phase() == CallConnectionPhase::Media;
            ui.microphone = microphone(mic.state);
            ui.transmitting = live && mic.speaking;
            status.mic_level = mic.meter;
            let mut speaking = HashSet::new();
            for (id, level) in engine.source_levels() {
                let Some(client) = id.strip_suffix(":mic") else {
                    continue;
                };
                if level >= HEARD_LEVEL {
                    self.heard.insert(client.to_owned(), now);
                }
                if self
                    .heard
                    .get(client)
                    .is_some_and(|at| now.duration_since(*at) < HEARD_HOLD)
                {
                    speaking.insert(client.to_owned());
                }
                let user = match session.place {
                    Place::Channel(_) => self.roster.get(client).map(|c| c.unique_id.clone()),
                    Place::Call(_) => self.calls.user_of(client),
                };
                if let Some(user) = user {
                    ui.user_levels.insert(user, level);
                }
            }
            if ui.transmitting
                && let Some(me) = me
            {
                speaking.insert(me.client_id);
            }
            if session.connected() {
                status.speaking = Some(speaking);
            }
        }
        let mut shared = lock(&self.shared);
        let old = &mut shared.status;
        // Filled by others.
        status.ui.input_devices.clone_from(&old.ui.input_devices);
        status.ui.output_devices.clone_from(&old.ui.output_devices);
        status.ui.cameras.clone_from(&old.ui.cameras);
        status.ui.mic_check.clone_from(&old.ui.mic_check);
        let changed = *old != status;
        *old = status;
        // With the status that shows the call, or its notification would find
        // nothing that rings.
        shared.notices.extend(self.calls.notice.take());
        let tell = changed || !shared.notices.is_empty();
        drop(shared);
        if tell {
            wake_repaint(&self.repaint);
        }
    }
}

fn source_id(client: &str, slot: Slot) -> String {
    format!("{client}:{}", slot.as_str())
}

fn device_settings(
    settings: &Settings,
    channel: noxa_client_audio::ChannelAudio,
) -> (CaptureSettings, PlaybackSettings) {
    let mut capture = CaptureSettings::from_settings(settings, channel);
    if let Some(id) = device_id(&settings.capture_device_id, AudioFlow::Capture) {
        (capture.device_id, capture.device_replaced) = (id, false);
    }
    let mut playback = PlaybackSettings::from_settings(settings);
    if let Some(id) = device_id(&settings.playback_device_id, AudioFlow::Render) {
        (playback.device_id, playback.device_replaced) = (id, false);
    }
    (capture, playback)
}

/// The address the system would send from; nothing is sent.
fn local_address() -> Option<std::net::IpAddr> {
    let socket = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    socket.connect("192.0.2.1:9").ok()?;
    socket.local_addr().ok().map(|address| address.ip())
}

fn microphone(state: MicState) -> MicrophoneState {
    match state {
        MicState::Starting => MicrophoneState::Starting,
        MicState::Ready { device } => MicrophoneState::Ready { device },
        MicState::Missing => MicrophoneState::Missing,
        MicState::Denied => MicrophoneState::Denied,
        MicState::Disconnected { device } => MicrophoneState::Disconnected { device },
        MicState::Failed(why) => MicrophoneState::Failed(why),
    }
}

fn network(stats: &TransportStats) -> VoiceNetwork {
    let kbps = |bits: Option<u64>| bits.map(|b| u32::try_from(b / 1000).unwrap_or(u32::MAX));
    VoiceNetwork {
        rtt_ms: stats.rtt_ms.map(|ms| ms as f32),
        jitter_ms: stats.jitter_ms as f32,
        loss_in_pct: (stats.loss_in * 100.0) as f32,
        loss_out_pct: (stats.loss_out * 100.0) as f32,
        mic_loss_out_pct: stats.mic_loss_out.map(|loss| (loss * 100.0) as f32),
        kbps_in: kbps(stats.bitrate_in),
        kbps_out: kbps(stats.bitrate_out),
        path: stats.local_candidate.clone(),
        relayed: stats.relayed(),
    }
}

fn mic_check_event(ui: &mut VoiceUiState, event: MicCheckEvent) {
    let check = &mut ui.mic_check;
    match event {
        MicCheckEvent::Started { device } => check.device = device,
        MicCheckEvent::Level(level) => {
            check.level = (level.mean * 5.0).min(1.0);
            check.level_db = level.db;
            check.quality = match level.quality {
                LevelQuality::Clipping => "Clipping",
                LevelQuality::Silent => "Silent",
                LevelQuality::Quiet => "Quiet",
                LevelQuality::Good => "Good",
            }
            .to_owned();
        }
        MicCheckEvent::Countdown { seconds, speech } => {
            check.seconds_left = u32::try_from(seconds).unwrap_or(0);
            if speech {
                check.phase = MicCheckPhase::CalibratingSpeech;
            }
        }
        MicCheckEvent::Calibrated(result) => {
            check.suggested_threshold = result.valid.then_some(result.suggested);
            check.error = (!result.valid).then(|| {
                "Your voice did not stand out from the background. Speak louder or move closer."
                    .to_owned()
            });
        }
        MicCheckEvent::Recorded => check.has_recording = true,
        MicCheckEvent::MicrophoneFailed(error) => {
            check.error = Some(format!("The microphone cannot be opened: {error}"));
        }
        MicCheckEvent::OutputFailed(error) => {
            check.loopback = false;
            if check.phase == MicCheckPhase::Playing {
                check.phase = MicCheckPhase::Idle;
                (check.level, check.seconds_left) = (0.0, 0);
            }
            check.error = Some(format!("The output cannot be opened: {error}"));
        }
        MicCheckEvent::PlaybackFinished | MicCheckEvent::Stopped => {
            check.phase = MicCheckPhase::Idle;
            check.loopback = false;
            check.quality.clear();
            (check.level, check.level_db, check.seconds_left) = (0.0, -60.0, 0);
        }
    }
}

#[cfg(test)]
pub(super) mod tests {
    use noxa_client_audio::pretend::PretendDevices;
    use serde_json::json;

    use super::*;

    type OnPacket = Box<dyn FnMut(EncodedPacket) + Send>;

    /// An actor on pretend devices. The callbacks of its engines are kept
    /// here, so that a test decides when an engine delivers.
    pub(in crate::bridge) fn actor() -> (Actor, Arc<Mutex<Vec<OnPacket>>>) {
        let engines = Arc::new(Mutex::new(Vec::new()));
        let kept = Arc::clone(&engines);
        let audio: AudioStarter = Arc::new(move |capture, playback, on_packet, on_event| {
            lock(&kept).push(on_packet);
            PretendDevices::new(500.0).start(capture, playback, |_| {}, on_event)
        });
        let setup = VoiceSetup {
            hooks: None,
            settings: Settings::default(),
            audio: Some(audio),
            codecs: Arc::new(noxa_client_video::vp8::Vp8Backend),
            relay_only: false,
            repaint: Arc::default(),
        };
        let (notes, _) = mpsc::unbounded_channel();
        (
            Actor::new(Weak::new(), setup, Arc::default(), notes),
            engines,
        )
    }

    #[tokio::test]
    async fn an_engine_that_is_still_ending_never_reaches_the_next_audience() {
        let packet = |level| EncodedPacket {
            payload: vec![level],
            timestamp: 0,
            speaking: true,
            level,
        };
        let (mut actor, engines) = actor();
        actor.session = Some(Session::new(Place::Channel(1)));
        actor.start_engine().await.unwrap();
        let (first, mut first_heard) = mpsc::unbounded_channel();
        *lock(&actor.outlet) = Some(Target::Test(first));
        lock(&engines)[0](packet(1));
        assert_eq!(first_heard.try_recv().unwrap().data.as_ref(), [1]);

        actor.end_session();
        actor.session = Some(Session::new(Place::Channel(2)));
        actor.start_engine().await.unwrap();
        let (second, mut second_heard) = mpsc::unbounded_channel();
        *lock(&actor.outlet) = Some(Target::Test(second));
        // The first engine still has something that was said in channel 1.
        lock(&engines)[0](packet(2));
        lock(&engines)[1](packet(3));
        assert_eq!(second_heard.try_recv().unwrap().data.as_ref(), [3]);
        assert!(second_heard.try_recv().is_err());
        assert!(first_heard.try_recv().is_err());
    }

    #[tokio::test]
    async fn a_stopped_microphone_test_stays_stopped() {
        let (mut actor, _) = actor();
        let devices = PretendDevices::new(500.0);
        devices.open_slowly(Duration::from_millis(150));
        devices.set_microphones(&["microphone", "{0.0.1}.{headset}"]);
        let pretend = devices.clone();
        actor.start_check = Arc::new(move |mic, mode, capture, output| {
            pretend.start_check(mic, mode, capture, output)
        });
        let start = |microphone: &str| {
            let settings = Settings {
                capture_device_id: microphone.to_owned(),
                ..Settings::default()
            };
            actor.mic_check(
                MicCheckCommand::Start {
                    mode: MicCheckMode::Test,
                    loopback: false,
                },
                Box::new(settings),
            );
        };
        // Changed quickly: the last choice is the one that is tested.
        start("");
        start("{0.0.1}.{headset}");
        tokio::time::sleep(Duration::from_millis(600)).await;
        assert!(lock(&actor.mic).running());
        assert_eq!(devices.opened().last().unwrap(), "{0.0.1}.{headset}");
        // Changed and stopped at once, also by leaving the page.
        start("");
        actor.mic_check(MicCheckCommand::Stop, Box::default());
        tokio::time::sleep(Duration::from_millis(800)).await;
        assert!(!lock(&actor.mic).running());
        let phase = lock(&actor.shared).status.ui.mic_check.phase;
        assert_eq!(phase, MicCheckPhase::Idle);
    }

    #[tokio::test]
    async fn mic_check_recovers_from_output_failure_empty_play_and_stale_loopback() {
        let (mut actor, _) = actor();
        // 1. OutputFailed during Playing returns to Idle while keeping Testing running.
        let mut ui = VoiceUiState::default();
        ui.mic_check.phase = MicCheckPhase::Playing;
        ui.mic_check.quality = "Clipping".to_owned();
        mic_check_event(
            &mut ui,
            MicCheckEvent::OutputFailed(noxa_client_win32::wasapi::AudioError::NotFound),
        );
        assert_eq!(ui.mic_check.phase, MicCheckPhase::Idle);
        assert!(ui.mic_check.error.is_some());

        ui.mic_check.phase = MicCheckPhase::Testing;
        ui.mic_check.loopback = true;
        mic_check_event(
            &mut ui,
            MicCheckEvent::OutputFailed(noxa_client_win32::wasapi::AudioError::NotFound),
        );
        assert_eq!(
            ui.mic_check.phase,
            MicCheckPhase::Testing,
            "loopback output failure must keep mic test running"
        );
        assert!(!ui.mic_check.loopback);

        // 2. Stopped clears stale quality and level_db.
        mic_check_event(&mut ui, MicCheckEvent::Stopped);
        assert_eq!(ui.mic_check.phase, MicCheckPhase::Idle);
        assert!(ui.mic_check.quality.is_empty());
        assert_eq!(ui.mic_check.level_db, -60.0);

        // 3. Play on empty recording stays Idle; Loopback after failed Start preserves error.
        actor.start_check = Arc::new(|_, _, _, _| Err("mic failed".to_owned()));
        actor.mic_check(MicCheckCommand::Play, Box::default());
        actor.mic_check(
            MicCheckCommand::Start {
                mode: MicCheckMode::Test,
                loopback: true,
            },
            Box::default(),
        );
        actor.mic_check(MicCheckCommand::Loopback(true), Box::default());
        let (done_tx, done_rx) = oneshot::channel();
        let _ = actor.checks.send(Box::new(move || {
            let _ = done_tx.send(());
        }));
        done_rx.await.expect("mic check worker barrier");
        let check = lock(&actor.shared).status.ui.mic_check.clone();
        assert_eq!(check.phase, MicCheckPhase::Idle);
        assert!(!check.loopback);
        assert_eq!(check.error.as_deref(), Some("mic failed"));

        // 4. Stale Play queued right after starting capture must NOT clobber Testing -> Idle.
        let devices = PretendDevices::new(500.0);
        devices.set_microphones(&["microphone"]);
        let pretend = devices.clone();
        actor.start_check = Arc::new(move |mic, mode, capture, output| {
            pretend.start_check(mic, mode, capture, output)
        });
        actor.mic_check(
            MicCheckCommand::Start {
                mode: MicCheckMode::Test,
                loopback: false,
            },
            Box::default(),
        );
        actor.mic_check(MicCheckCommand::Play, Box::default());
        let (done_tx2, done_rx2) = oneshot::channel();
        let _ = actor.checks.send(Box::new(move || {
            let _ = done_tx2.send(());
        }));
        done_rx2.await.expect("mic check worker barrier 2");
        assert!(lock(&actor.mic).running());
        assert_eq!(
            lock(&actor.shared).status.ui.mic_check.phase,
            MicCheckPhase::Testing,
            "stale Play while capture is active must not reset Testing phase to Idle"
        );
        actor.mic_check(MicCheckCommand::Stop, Box::default());
        let (done_tx3, done_rx3) = oneshot::channel();
        let _ = actor.checks.send(Box::new(move || {
            let _ = done_tx3.send(());
        }));
        done_rx3.await.expect("mic check worker barrier 3");
        assert!(!lock(&actor.mic).running());
    }

    #[test]
    fn becoming_visible_starts_exactly_one_session() {
        let mut session = Session::new(Place::Channel(1));
        assert!(!session.became_visible("online"), "it did not wait");
        session.invisible = true;
        assert!(!session.became_visible("invisible"));
        assert!(session.became_visible("online"));
        assert!(
            !session.became_visible("online"),
            "speaking or muting later"
        );
        // A session that runs is left alone.
        session.invisible = true;
        session.target = Some(Target::Test(mpsc::unbounded_channel().0));
        assert!(!session.became_visible("online"));
    }

    #[tokio::test]
    async fn new_channel_settings_reach_the_running_encoder() {
        let (mut actor, _) = actor();
        actor.session = Some(Session::new(Place::Channel(1)));
        actor.replaying = true;
        actor.start_engine().await.unwrap();
        let before = actor.applied;
        let event = json!({
            "type": "channel_updated",
            "data": { "channel_id": 1, "opus_bitrate": 96_000, "opus_stereo": true },
        });
        actor.server_event(&event).await;
        assert_ne!(actor.applied, before);
        assert_eq!(actor.applied, actor.channel_audio());
        assert!(actor.applied.music);
        assert_eq!(actor.applied.bitrate, 96_000);
    }
}
