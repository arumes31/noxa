//! Bidirectional bridge between `noxa-client::App` (plus desktop controllers
//! and `noxa-client-updater`) and `noxa-ui::NoxaUiShell` / `UiState` / `UiAction`.

mod account;
mod activity;
mod admin;
mod channel_access;
mod channel_form;
mod channel_notify;
mod channels;
mod chat;
mod chat_tools;
mod connection;
mod cues;
mod deep_link;
mod desktop;
mod device_link;
mod dialogs;
mod direct_messages;
mod disappearing;
mod dispatch;
mod encryption;
mod events;
mod files;
mod groups;
mod helpers;
mod info;
mod invite_links;
#[cfg(test)]
mod live_server_tests;
mod moderation;
mod notifications;
mod outbox;
mod own_status;
mod own_video;
mod pins;
mod polls;
mod presence;
mod previews;
mod privacy;
mod reconnect;
mod roles;
mod saved_messages;
mod search;
mod settings;
mod share_picker;
mod speech;
mod subscriptions;
mod tabs;
mod update_session;
mod updater;
mod voice;
mod voice_call;
mod voice_roster;
mod voice_session;
mod voice_share;
mod voice_video;

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use noxa_authorization::Role;
use noxa_client::app::{App, AppConfig};
use noxa_client::desktop::{
    AwakeCaptureBackend, BalloonNotifier, CpuSampler, DesktopIntegrationBackend,
    DisplayCapturePower, GamingOverlayController, HotkeyEvent, HotkeyManager, NativeCaptureBackend,
    NativeToastManager, NoopDesktopIntegrationBackend, NoopTaskbarBackend, TaskbarBackend,
    TrayBackend, TrayController, UnsupportedDisplayCapturePower, UnsupportedGamingOverlayBackend,
    UnsupportedHotkeyBackend, UnsupportedNativeCaptureBackend, UnsupportedToastBackend,
};
use noxa_client::login_passwords::LoginPasswordStore;
use noxa_client::ratchet::RatchetRecord;
use noxa_client::runtime::EventSink;
use noxa_client::settings::Settings;
use noxa_client::tofu::KnownServers;
use noxa_client_media::Slot;
use noxa_client_updater::{ReconnectCoordinator, RestartHooks, UpdateInfo, UpdaterEngine};
use noxa_client_video::{CameraBackend, CodecBackend};
use noxa_ui::{
    ActiveCallState, ChatMessageItem, ConversationKey, DialogState, NoxaUiShell, OlderMessages,
    SettingsDraft, Theme, ToastTone, UiAction, UiState, UpdaterPhase, sanitize_display_text,
};
use serde_json::Value;
use tokio::sync::mpsc;
use zeroize::{Zeroize as _, Zeroizing};

use crate::audio_cues::{AudioCueResolver, AudioPlaybackBackend, NullAudioPlayback};
use crate::e2ee_hooks::{HostE2eeHooks, HostRatchetHook};
use crate::host::DesktopWindowHost;
use crate::instance::LaunchInbox;

pub use connection::known_server_status;
pub use desktop::{BridgeDesktopHooks, BridgeTrayBackend, OsTrayBackendFactory, TraySnapshot};
pub use events::{
    BRIDGE_EVENT_CHANNEL_CAPACITY, BridgeAsyncOutcome, BridgeEvent, BridgeEventSink,
    LOCAL_RATCHET_MSG_ID_BASE, LocalRatchetBridgeEvent,
};

use events::wake_repaint;
use helpers::{redact_deep_link_target, shorten_uid};
pub use own_video::{OwnVideo, SoundSink, VideoSink};
pub use reconnect::UpdateSession;
use settings::supported_hotkey_settings;
use updater::UpdateRestart;
pub use voice_session::AudioStarter;
use voice_session::{Command as VoiceCommand, VoiceManager, VoiceSetup};

// The names say what the user confirms; it is chance that all of them delete.
#[allow(clippy::enum_variant_names)]
#[derive(Debug, Clone)]
enum PendingConfirmAction {
    DeleteChannel {
        tab_id: String,
        channel_id: i64,
        channel_name: String,
    },
    DeleteMessage {
        tab_id: String,
        msg_id: i64,
    },
    DeleteDirectMessage {
        tab_id: String,
        msg_id: u64,
    },
    /// The owner was captured before the question, so another tab or identity
    /// never loses its history.
    DeleteDmHistory {
        owner: noxa_client::e2ee::DmHistoryContext,
        peer: String,
        name: String,
    },
    OpenInvite(invite_links::Invite),
    /// Leaves the voice channel for a private call.
    StartCall {
        camera: Option<Instant>,
        target: String,
        conversation: String,
    },
    AcceptCall {
        call_id: String,
    },
    /// Ends the own camera or screen while others are there.
    StopVideo {
        slot: Slot,
    },
    TrustContactKey {
        request_id: String,
    },
    SecureRecovery {
        tab_id: String,
        cancel: bool,
    },
    /// Takes a message out of the outbox that may have arrived.
    RemoveUndelivered {
        edit: bool,
        tab_id: String,
        id: String,
    },
    /// Sends a picture whose details could not be removed.
    SendWithDetails {
        upload: String,
    },
}

/// Optional dependency overrides for constructing a [`ClientUiBridge`].
pub struct BridgeConfig {
    pub app_config: AppConfig,
    pub host: Arc<dyn DesktopWindowHost>,
    pub audio_cues: AudioCueResolver,
    pub audio_playback: Arc<dyn AudioPlaybackBackend>,
    pub updater: Option<Arc<UpdaterEngine>>,
    pub update_restored: bool,
    /// Protected session handed over by the previous version.
    pub update_launch_envelope: Option<String>,
    pub launch_inbox: Option<Arc<LaunchInbox>>,
    pub launch_hidden: bool,
    pub initial_server_addr: Option<String>,
    pub deep_link_url: Option<String>,
    pub gaming_overlay: Option<Arc<GamingOverlayController>>,
    pub display_power: Option<Arc<DisplayCapturePower>>,
    pub hotkeys_backend: Option<Arc<dyn noxa_client::desktop::HotkeyBackend>>,
    pub toast_backend: Option<Arc<dyn noxa_client::desktop::ToastBackend>>,
    pub taskbar_backend: Option<Arc<dyn TaskbarBackend>>,
    pub os_tray_factory: Option<OsTrayBackendFactory>,
    pub desktop_integration: Option<Arc<dyn DesktopIntegrationBackend>>,
    pub cpu_sampler: Option<Arc<CpuSampler>>,
    pub balloon_notifier: Option<Arc<BalloonNotifier>>,
    pub login_password_store: Option<LoginPasswordStore>,
    pub native_capture_backend: Option<Arc<dyn NativeCaptureBackend>>,
    pub e2ee_hooks: Option<Arc<HostE2eeHooks>>,
    pub file_dialogs: Option<Arc<dyn noxa_client_win32::FileDialogs>>,
    /// Opens the microphone and speakers; the Windows devices by default.
    pub audio_starter: Option<AudioStarter>,
    /// The Windows cameras by default.
    pub camera_backend: Arc<dyn CameraBackend>,
    /// Encodes and decodes video.
    pub video_codecs: Arc<dyn CodecBackend>,
    /// Voice only through TURN relays.
    pub voice_relay_only: bool,
}

impl BridgeConfig {
    #[must_use]
    pub fn with_host(host: Arc<dyn DesktopWindowHost>) -> Self {
        Self {
            app_config: AppConfig::default(),
            host,
            audio_cues: AudioCueResolver::discover(None),
            audio_playback: Arc::new(NullAudioPlayback),
            updater: None,
            update_restored: false,
            update_launch_envelope: None,
            launch_inbox: None,
            launch_hidden: false,
            initial_server_addr: None,
            deep_link_url: None,
            gaming_overlay: None,
            display_power: None,
            hotkeys_backend: None,
            toast_backend: None,
            taskbar_backend: None,
            os_tray_factory: None,
            desktop_integration: None,
            cpu_sampler: None,
            balloon_notifier: None,
            login_password_store: None,
            native_capture_backend: None,
            e2ee_hooks: None,
            file_dialogs: None,
            audio_starter: None,
            camera_backend: noxa_client_win32::default_camera_backend(),
            video_codecs: noxa_client_win32::default_codec_backend(),
            voice_relay_only: false,
        }
    }

    /// Attaches real E2EE DM + Olm Double Ratchet hooks (`HostE2eeHooks`) to
    /// both `AppConfig` and [`ClientUiBridge`].
    #[must_use]
    pub fn with_e2ee_hooks(mut self, hooks: Arc<HostE2eeHooks>) -> Self {
        let e2ee: Arc<dyn noxa_client::app::E2eeAppHook> =
            Arc::clone(&hooks) as Arc<dyn noxa_client::app::E2eeAppHook>;
        let ratchet: Arc<dyn noxa_client::app::RatchetAppHook> =
            HostRatchetHook::new(Arc::clone(&hooks));
        self.app_config.e2ee_hook = Some(e2ee);
        self.app_config.ratchet_hook = Some(ratchet);
        self.e2ee_hooks = Some(hooks);
        self
    }
}

/// Credentials retained strictly in memory (zeroized on drop) while a connect
/// or TOFU confirmation dialog is in flight.
struct PendingConnectContext {
    attempt_id: u64,
    reconnect_tab_id: Option<String>,
    addr: String,
    nickname: String,
    display_name: String,
    password: Zeroizing<String>,
    server_password: Zeroizing<String>,
    remember_password: bool,
    guest_mode: bool,
}

/// Tab-scoped reconnect credentials retained in memory (zeroized on drop) so
/// accepting a fingerprint mismatch prompt during automatic reconnect resumes
/// that tab cleanly without touching unrelated manual login attempts.
struct PendingReconnectTofu {
    tab_id: String,
    addr: String,
    nickname: String,
    password: Zeroizing<String>,
    server_password: Zeroizing<String>,
}

/// Message history isolation key scoped to a single server tab and channel/DM.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum ChatScope {
    Channel(i64),
    Dm(String),
}

impl ChatScope {
    /// Whether the server's events about a message number may mean this
    /// conversation. Private chats and groups count their messages separately.
    fn is_channel(&self) -> bool {
        matches!(self, Self::Channel(_))
    }
}

/// A text on its way, or one that failed and may have arrived all the same.
struct SentText {
    tab_id: String,
    conversation: ConversationKey,
    body: String,
    reply_to_id: i64,
    /// The server and the recipients drop a second message with this number.
    operation_id: String,
    failed: bool,
    /// Seen in the conversation, before the answer to the request.
    arrived: bool,
}

struct BridgeRestartHooks {
    app: Arc<App>,
}

impl RestartHooks for BridgeRestartHooks {
    fn quit(&self) {
        noxa_client::runtime::set_quit_for_update(true);
        self.app.quit();
    }
}

/// Bidirectional bridge connecting `noxa-client::App`, desktop controllers,
/// `noxa-client-updater`, and `noxa-ui::NoxaUiShell`.
pub struct ClientUiBridge {
    app: Arc<App>,
    known_servers: Option<Arc<KnownServers>>,
    shell: NoxaUiShell,
    ui_state: UiState,
    host: Arc<dyn DesktopWindowHost>,
    tray: Arc<TrayController>,
    tray_backend: Arc<BridgeTrayBackend>,
    #[cfg(test)]
    desktop_hooks: Arc<BridgeDesktopHooks>,
    hotkeys: Arc<HotkeyManager>,
    toasts: Arc<NativeToastManager>,
    gaming_overlay: Arc<GamingOverlayController>,
    display_power: Arc<DisplayCapturePower>,
    desktop_integration: Arc<dyn DesktopIntegrationBackend>,
    cpu_sampler: Arc<CpuSampler>,
    balloon_notifier: Arc<BalloonNotifier>,
    login_password_store: Option<LoginPasswordStore>,
    native_capture: Arc<dyn NativeCaptureBackend>,
    cameras: Arc<dyn CameraBackend>,
    video_codecs: Arc<dyn CodecBackend>,
    /// A video call was asked for; the camera starts once it is answered.
    camera_for_call: Option<Instant>,
    /// What the camera was last started with.
    camera_used: Option<Settings>,
    low_bandwidth_told: bool,
    audio_cues: AudioCueResolver,
    audio_playback: Arc<dyn AudioPlaybackBackend>,
    updater: Option<Arc<UpdaterEngine>>,
    update_restored: bool,
    reconnect_coordinator: Arc<ReconnectCoordinator>,
    update_session: Option<Arc<dyn UpdateSession>>,
    update_session_restored: bool,
    /// Views and drafts of before the update whose sign-in is still to come.
    update_views: Vec<update_session::SavedView>,
    /// The next automatic sign-in of this start.
    waiting_sign_in: Option<tokio::sync::oneshot::Sender<()>>,
    update_restart: UpdateRestart,
    launch_inbox: Option<Arc<LaunchInbox>>,
    waiting_link: Option<deep_link::WaitingLink>,
    last_update_info: Option<UpdateInfo>,
    startup_update_checked: bool,
    quiet_update_check_in_flight: bool,
    update_check_seq: u64,
    auto_install_download_active: bool,
    /// When the countdown before an automatic installation ends.
    auto_install_at: Option<std::time::Instant>,
    /// An automatic installation waits for another dialog until then.
    auto_install_waits_until: Option<std::time::Instant>,
    /// A restart waits for another dialog until then.
    restart_dialog_deadline: Option<std::time::Instant>,
    /// The running check follows a recommendation of the server.
    update_recommended: bool,
    /// The loading or staged update restarts without a countdown.
    update_unattended: bool,
    /// The session could not be captured for a restart in a voice channel.
    update_capture_failed: bool,
    periodic_update_hours: Option<i32>,
    next_periodic_update_check: Option<std::time::Instant>,
    settings_snapshot: Arc<Mutex<Settings>>,
    e2ee_hooks: Option<Arc<HostE2eeHooks>>,
    /// The device list last loaded, with its tab: confirming a device signs
    /// the keys that were shown, not whatever the server lists by then.
    device_views: (String, Vec<noxa_client::e2ee::DeviceView>),
    dm_e2ee_supported: bool,
    event_tx: mpsc::Sender<BridgeEvent>,
    event_rx: mpsc::Receiver<BridgeEvent>,
    local_ratchet_tx: mpsc::UnboundedSender<LocalRatchetBridgeEvent>,
    local_ratchet_rx: mpsc::UnboundedReceiver<LocalRatchetBridgeEvent>,
    event_overflowed: Arc<AtomicBool>,
    repaint_ctx: Arc<Mutex<Option<egui::Context>>>,
    next_toast_id: AtomicU64,
    next_msg_id: AtomicU64,
    next_local_ratchet_msg_id: AtomicU64,
    next_native_toast_seq: AtomicU64,
    next_send_seq: AtomicU64,
    next_voice_seq: AtomicU64,
    next_connect_attempt_id: AtomicU64,
    sent_texts: HashMap<u64, SentText>,
    open_marks: HashMap<(String, u64, chat::Mark), chat::OpenMark>,
    latest_send_seq_by_tab: HashMap<String, u64>,
    voice_seq_by_tab: HashMap<String, u64>,
    committed_voice: HashMap<String, (i64, Option<ActiveCallState>)>,
    pre_deafen_muted: HashMap<String, bool>,
    tab_muted_fallback: HashMap<String, (bool, bool)>,
    scoped_messages: HashMap<(String, ChatScope), Vec<ChatMessageItem>>,
    /// What lies before the loaded messages; 1:1 messages are always complete.
    older_messages: HashMap<(String, ChatScope), OlderMessages>,
    saved: saved_messages::SavedMessages,
    /// Pages the open thread may still load to reach its first message.
    thread_pages: u32,
    /// Number of the running search; an older one stops when it sees another.
    search_run: Arc<AtomicU64>,
    search_owner: Option<(String, String, String, Option<ChatScope>)>,
    /// Pinned messages of each channel whose history is loaded.
    pins: HashMap<(String, i64), HashSet<u64>>,
    channel_history_loaded: HashSet<(String, i64)>,
    subscriptions_asked: HashSet<(String, i64)>,
    message_rights_asked: HashMap<(String, i64), moderation::RightsQuestion>,
    /// What decides about the user's rights in each tab, as the last snapshot had it.
    own_roles: HashMap<String, String>,
    channel_history_in_flight: HashSet<(String, i64)>,
    preview_queues: HashMap<String, previews::PreviewQueue>,
    dm_history_loaded_tabs: HashSet<String>,
    dm_history_revision: u64,
    conversations_loaded_tabs: HashSet<String>,
    conversation_history_loaded: HashSet<(String, String)>,
    replaying_tabs: HashSet<String>,
    cues: cues::Cues,
    activity: activity::Activity,
    /// Running poll requests; `true` asks for another refresh afterwards.
    poll_in_flight: HashMap<(String, u64), bool>,
    seen_ratchet_keys: HashMap<String, HashSet<String>>,
    ratchet_msg_lookup: HashMap<(String, String), (ChatScope, u64)>,
    /// The lines for unreadable messages: what each says, and for how many.
    unreadable_lines: HashMap<(String, u64), (direct_messages::Unreadable, usize)>,
    pending_ratchet_changes: HashMap<(String, String), Vec<RatchetRecord>>,
    disappearing: disappearing::Disappearing,
    client_id_to_uid: HashMap<String, HashMap<String, String>>,
    toast_origins: HashMap<String, notifications::ToastOrigin>,
    toast_origin_order: VecDeque<String>,
    closed_tab_ids: HashSet<String>,
    closed_tab_order: VecDeque<String>,
    rules_prompt_tab_id: Option<String>,
    /// The unanswered prompt behind the form for another server.
    parked_rules: Option<noxa_ui::RulesPrompt>,
    role_policy_revision: HashMap<String, i64>,
    server_roles_by_tab: HashMap<String, HashMap<i64, Role>>,
    admin_roles_tab_id: Option<String>,
    /// Capabilities the local user may give to a role.
    role_grants: Vec<noxa_authorization::Capability>,
    /// Grows with every request of the Roles tab.
    roles_serial: u64,
    admin_panel_tab_id: Option<String>,
    webhooks_channel_id: i64,
    /// Role saves without an answer, as (tab, role).
    role_saves: HashSet<(String, String)>,
    /// Tabs whose server has not answered a webhook creation yet.
    webhook_creations: HashSet<String>,
    webhook_channel_by_id: HashMap<String, i64>,
    invite_url_cache: HashMap<(String, i64), String>,
    reconnect_attempt_by_tab: HashMap<String, u32>,
    reconnect_tasks_by_tab: HashMap<String, tokio::task::JoinHandle<()>>,
    reconnect_disabled_tabs: HashSet<String>,
    in_flight_reconnect_creds: HashMap<String, PendingReconnectTofu>,
    pending_reconnect_tofu: Option<PendingReconnectTofu>,
    shutdown_jitter_by_tab: HashMap<String, u64>,
    pending_confirm: Option<(String, PendingConfirmAction)>,
    channel_form: channel_form::ChannelFormContext,
    channel_access: channel_access::ChannelAccessContext,
    pending_invite: Option<invite_links::PendingInvite>,
    pending_connect: Option<PendingConnectContext>,
    /// Server of the login form and the "remember" value last derived for it.
    remember_hint: (String, bool),
    identity_protection_apply_pending: bool,
    clipboard_last_copied: Option<String>,
    in_flight_tasks: Vec<tokio::task::JoinHandle<()>>,
    chat_tools: chat_tools::ChatTools,
    outbox: outbox::Outbox,
    voice: VoiceManager,
    /// What the running microphone test was started with
    /// `(capture_device_id, playback_device_id, echo_cancellation, noise_suppression)`.
    tested: Option<(String, String, bool, bool)>,
    /// The tab whose `active_call` shows a live private call.
    shown_call: Option<String>,
    /// How loud the shared sounds are, as told to the voice session last.
    stage_gains: HashMap<String, f32>,
    /// The stream shown large, as told to it last.
    stage_focus: Option<voice_video::Key>,
    share_scan: share_picker::PickerScan,
    shared_options: noxa_ui::ScreenSharePickerState,
    /// The channel this user asked to join, in which tab and when.
    join_intent: Option<(String, i64, std::time::Instant)>,
    /// The safety number of the running call while a dialog shows it.
    comparing_call: Option<String>,
    /// The talk button on the screen is held.
    ptt_pointer: bool,
    /// The keyboard writes into a field of this window.
    typing: Arc<AtomicBool>,
    /// Global hotkeys are temporarily suspended while recording a new shortcut.
    hotkeys_suspended: Arc<AtomicBool>,
    /// Push-to-talk chord was still held when hotkey recording ended; suppress
    /// `"ptt_down"` until that chord is actually released (`"ptt_up"` or key up).
    ptt_awaiting_release: Arc<AtomicBool>,
    /// True strictly while the bridge or desktop hook is re-applying hotkey
    /// registrations so a teardown's synthetic `"ptt_up"` does not prematurely
    /// clear `ptt_awaiting_release`.
    hotkeys_reapplying: Arc<AtomicBool>,
    /// Serializes hotkey suspension/restoration on the UI thread with
    /// `BridgeDesktopHooks::apply_hotkey_profile` on `App` worker threads so
    /// neither can clobber `hotkeys_reapplying` or re-register while suspended.
    hotkey_apply_lock: Arc<Mutex<()>>,
    /// Currently suppressed recorded/active PTT chord specs (e.g. `["F8", "Space"]`),
    /// tracked independently of the active hotkey profile so switching profiles
    /// while one or more chords remain physically held still suppresses each until
    /// it is released.
    suppressed_ptt_specs: Arc<Mutex<Vec<String>>>,
    /// Draft PTT spec recorded while still held when exiting the Hotkeys tab
    /// before saving (e.g. recorded `Space` over committed `F8`, switched tabs
    /// or dialog temporarily replaced, then clicked Apply while `Space` remained held).
    recorded_ptt_guard_spec: Option<String>,
    /// Reads the keyboard while a shortcut is recorded and until it is released.
    hotkey_capture: Option<Arc<Mutex<noxa_client::desktop::HotkeyCapture>>>,
    /// Polling & sequence state for `ServerInfo`, `ClientInfo`, and member inspector.
    info_poll: info::InfoPollState,
    /// The link of the open "PWA / Mobile login" window.
    device_link: Option<device_link::OpenDeviceLink>,
    /// Signing key of the device this user approved last.
    approved_device_key: String,
}

impl Drop for ClientUiBridge {
    fn drop(&mut self) {
        for handle in self.in_flight_tasks.drain(..) {
            handle.abort();
        }
        for (_, handle) in self.reconnect_tasks_by_tab.drain() {
            handle.abort();
        }
        self.pending_connect = None;
        self.pending_reconnect_tofu = None;
        self.in_flight_reconnect_creds.clear();
        self.ui_state.login.password.zeroize();
        self.ui_state.login.server_password.zeroize();
        self.ui_state.settings_draft.export_passphrase.zeroize();
        self.ui_state.settings_draft.restore_passphrase.zeroize();
        if let Some(ref hooks) = self.e2ee_hooks {
            hooks.trust_store().confirmations().shut_down();
            let managers = hooks.detach_all();
            if !managers.is_empty() {
                if let Ok(rt) = tokio::runtime::Handle::try_current() {
                    rt.spawn_blocking(move || {
                        for mgr in managers {
                            mgr.close();
                        }
                    });
                } else {
                    for mgr in managers {
                        mgr.close();
                    }
                }
            }
        }
        self.hotkeys.close();
        self.gaming_overlay.close();
        let _ = self.display_power.shutdown();
    }
}

impl ClientUiBridge {
    /// Builds a fully wired [`ClientUiBridge`] connecting `App`, `NoxaUiShell`,
    /// `TrayController`, `HotkeyManager`, `NativeToastManager`,
    /// `GamingOverlayController`, `DisplayCapturePower`, and `AudioCueResolver`.
    #[must_use]
    pub fn new(mut cfg: BridgeConfig) -> Self {
        let (event_tx, event_rx) = mpsc::channel(BRIDGE_EVENT_CHANNEL_CAPACITY);
        let (local_ratchet_tx, local_ratchet_rx) = mpsc::unbounded_channel();
        let repaint_ctx = Arc::new(Mutex::new(None));

        let os_tray_delegate = cfg.os_tray_factory.take().and_then(|factory| {
            let show_tx = event_tx.clone();
            let show_repaint = Arc::clone(&repaint_ctx);
            let hide_host = Arc::clone(&cfg.host);
            let tray_tx = event_tx.clone();
            let tray_repaint = Arc::clone(&repaint_ctx);
            factory(noxa_client_win32::Win32TrayCallbacks {
                show_window: Arc::new(move || {
                    let _ = show_tx.try_send(BridgeEvent::TrayCommand {
                        event: "tray_show_window".to_owned(),
                        payload: None,
                    });
                    wake_repaint(&show_repaint);
                }),
                hide_window: Arc::new(move || {
                    hide_host.hide_to_tray();
                }),
                emit_event: Arc::new(move |event, payload| {
                    let _ = tray_tx.try_send(BridgeEvent::TrayCommand {
                        event: event.to_owned(),
                        payload: payload.map(str::to_owned),
                    });
                    wake_repaint(&tray_repaint);
                }),
            })
        });
        let tray_backend = BridgeTrayBackend::with_delegate(
            Arc::clone(&cfg.host),
            event_tx.clone(),
            os_tray_delegate,
        );
        let taskbar_backend = cfg
            .taskbar_backend
            .take()
            .unwrap_or_else(|| Arc::new(NoopTaskbarBackend));
        let tray = Arc::new(TrayController::new(
            Arc::clone(&tray_backend) as Arc<dyn TrayBackend>,
            taskbar_backend,
            cfg.launch_hidden,
            cfg!(target_os = "windows"),
        ));
        tray.set_window_ready(true);
        tray.set_connected(false);

        let (voice, voice_commands) = VoiceManager::new();
        let hk_voice = voice.clone();
        let typing = Arc::new(AtomicBool::new(false));
        let hk_typing = Arc::clone(&typing);
        let hotkeys_suspended = Arc::new(AtomicBool::new(false));
        let hk_suspended = Arc::clone(&hotkeys_suspended);
        let ptt_awaiting_release = Arc::new(AtomicBool::new(false));
        let hk_ptt_wait = Arc::clone(&ptt_awaiting_release);
        let hotkeys_reapplying = Arc::new(AtomicBool::new(false));
        let hk_reapplying = Arc::clone(&hotkeys_reapplying);
        let hotkey_apply_lock = Arc::new(Mutex::new(()));
        let suppressed_ptt_specs = Arc::new(Mutex::new(Vec::<String>::new()));
        let hk_tx = event_tx.clone();
        let hk_repaint = Arc::clone(&repaint_ctx);
        let hk_backend = cfg
            .hotkeys_backend
            .take()
            .unwrap_or_else(|| Arc::new(UnsupportedHotkeyBackend));
        let hotkeys = HotkeyManager::new(
            hk_backend,
            Arc::new(move |ev| {
                // Push-to-talk must not wait for the next frame.
                if let HotkeyEvent::Triggered(action) = &ev {
                    match action.as_str() {
                        // Typing, recording a shortcut, or waiting for a
                        // still-held recorded chord to release never opens the
                        // microphone; letting go of the key always counts.
                        "ptt_down"
                            if hk_typing.load(Ordering::Relaxed)
                                || hk_suspended.load(Ordering::Acquire)
                                || hk_ptt_wait.load(Ordering::Acquire) =>
                        {
                            return;
                        }
                        "ptt_down" => hk_voice.send(VoiceCommand::PushToTalk(true)),
                        "ptt_up" => {
                            if !hk_reapplying.load(Ordering::Acquire) {
                                hk_ptt_wait.store(false, Ordering::Release);
                            }
                            hk_voice.send(VoiceCommand::PushToTalk(false));
                        }
                        _ => {}
                    }
                }
                let _ = hk_tx.try_send(BridgeEvent::Hotkey(ev));
                wake_repaint(&hk_repaint);
            }),
        );

        let toast_tx = event_tx.clone();
        let toast_show_tx = event_tx.clone();
        let toast_host = Arc::clone(&cfg.host);
        let toast_repaint = Arc::clone(&repaint_ctx);
        let toast_show_repaint = Arc::clone(&repaint_ctx);
        let toast_backend = cfg
            .toast_backend
            .take()
            .unwrap_or_else(|| Arc::new(UnsupportedToastBackend));
        let toasts = NativeToastManager::new(
            toast_backend,
            Arc::new(move |act| {
                let _ = toast_tx.try_send(BridgeEvent::ToastActivation(act));
                wake_repaint(&toast_repaint);
            }),
            Arc::new(move || {
                toast_host.show_from_tray();
                toast_host.focus();
                let _ = toast_show_tx.try_send(BridgeEvent::TrayCommand {
                    event: "tray_show_window".to_owned(),
                    payload: None,
                });
                wake_repaint(&toast_show_repaint);
            }),
        );

        let gaming_overlay = cfg.gaming_overlay.take().unwrap_or_else(|| {
            Arc::new(GamingOverlayController::new(Arc::new(
                UnsupportedGamingOverlayBackend,
            )))
        });

        let display_power = cfg.display_power.take().unwrap_or_else(|| {
            Arc::new(DisplayCapturePower::new(Arc::new(
                UnsupportedDisplayCapturePower,
            )))
        });

        let desktop_integration = cfg
            .desktop_integration
            .take()
            .unwrap_or_else(|| Arc::new(NoopDesktopIntegrationBackend));
        let cpu_sampler = cfg
            .cpu_sampler
            .take()
            .unwrap_or_else(|| Arc::new(CpuSampler::unsupported()));
        let balloon_notifier = cfg
            .balloon_notifier
            .take()
            .unwrap_or_else(|| Arc::new(BalloonNotifier::unsupported()));
        let login_password_store = cfg.login_password_store.take();
        let native_capture = cfg
            .native_capture_backend
            .take()
            .unwrap_or_else(|| Arc::new(UnsupportedNativeCaptureBackend));
        let native_capture = Arc::new(AwakeCaptureBackend::new(
            native_capture,
            Arc::clone(&display_power),
        ));

        let initial_settings = cfg.app_config.settings.clone();
        let settings_snapshot = Arc::new(Mutex::new(initial_settings.clone()));
        let known_servers = cfg.app_config.known_servers.clone();
        let e2ee_hooks = cfg.e2ee_hooks.take();
        if let Some(ref hooks) = e2ee_hooks {
            if cfg.app_config.e2ee_hook.is_none() {
                let e2ee: Arc<dyn noxa_client::app::E2eeAppHook> =
                    Arc::clone(hooks) as Arc<dyn noxa_client::app::E2eeAppHook>;
                cfg.app_config.e2ee_hook = Some(e2ee);
            }
            if cfg.app_config.ratchet_hook.is_none() {
                let ratchet: Arc<dyn noxa_client::app::RatchetAppHook> =
                    HostRatchetHook::new(Arc::clone(hooks));
                cfg.app_config.ratchet_hook = Some(ratchet);
            }
        }
        let dm_e2ee_supported =
            cfg.app_config.ratchet_hook.is_some() || cfg.app_config.e2ee_hook.is_some();
        let event_overflowed = Arc::new(AtomicBool::new(false));

        let event_sink = Arc::new(BridgeEventSink::with_overflow_and_waker(
            event_tx.clone(),
            Arc::clone(&event_overflowed),
            Arc::clone(&repaint_ctx),
        ));
        let desktop_hooks = BridgeDesktopHooks::with_hotkey_guards(
            Arc::clone(&cfg.host),
            Arc::clone(&tray),
            Arc::clone(&hotkeys),
            Arc::clone(&settings_snapshot),
            Arc::clone(&hotkeys_suspended),
            Arc::clone(&ptt_awaiting_release),
            Arc::clone(&hotkeys_reapplying),
            Arc::clone(&hotkey_apply_lock),
            Arc::clone(&suppressed_ptt_specs),
        );

        cfg.app_config.event_sink = Some(Arc::clone(&event_sink) as Arc<dyn EventSink>);
        #[cfg(test)]
        let desktop_hooks_ref = Arc::clone(&desktop_hooks);
        cfg.app_config.desktop_hooks = desktop_hooks;

        let app = App::with_config(cfg.app_config);
        event_sink.bind_app(&app);
        let disappearing = disappearing::Disappearing::start(&app, Arc::clone(&repaint_ctx));
        event_sink.attach_voice(voice.clone());
        voice.run(
            voice_commands,
            &app,
            VoiceSetup {
                hooks: e2ee_hooks.clone(),
                settings: initial_settings.clone(),
                audio: cfg.audio_starter.take(),
                codecs: Arc::clone(&cfg.video_codecs),
                relay_only: cfg.voice_relay_only,
                repaint: Arc::clone(&repaint_ctx),
            },
        );
        if let Some(ref hooks) = e2ee_hooks {
            hooks.bind_app(&app);
            hooks.attach_local_bridge_sink(local_ratchet_tx.clone(), Arc::clone(&repaint_ctx));
        }
        hotkeys.apply_settings_hotkeys(&supported_hotkey_settings(&initial_settings));

        let mut ui_state = UiState {
            compact_mode: initial_settings.compact_mode,
            settings_draft: SettingsDraft::from_settings(initial_settings.clone()),
            ..UiState::default()
        };
        let uid = app.identity_uid();
        ui_state.settings_draft.identity_uid = uid.clone();
        ui_state.settings_draft.identities = app
            .list_identities()
            .into_iter()
            .map(settings::identity_entry_to_ui)
            .collect();
        ui_state.settings_draft.backup_files = app
            .config_dir()
            .map(|dir| settings::list_identity_backup_files(&dir))
            .unwrap_or_default();
        ui_state.login.identity_uid_short = shorten_uid(&uid);
        ui_state.login.client_version = app.client_version_short();
        ui_state.login.bookmarks = initial_settings.bookmarks.clone();
        ui_state.login.recents = initial_settings.recents.clone();
        ui_state.updater.current_version = app.client_version_short();
        if let Some(addr) = cfg.initial_server_addr {
            ui_state.login.addr = sanitize_display_text(&addr);
        }
        if !initial_settings.display_name.is_empty() {
            ui_state.login.display_name = initial_settings.display_name.clone();
        }
        if let Some(recent) = initial_settings.recents.first() {
            if !recent.nickname.is_empty() {
                ui_state.login.nickname = recent.nickname.clone();
            }
            if !recent.display_name.is_empty() {
                ui_state.login.display_name = recent.display_name.clone();
            }
            if !recent.addr.is_empty() && ui_state.login.addr.is_empty() {
                ui_state.login.addr = recent.addr.clone();
            }
        }
        let startup_link = cfg
            .deep_link_url
            .as_deref()
            .and_then(|link| crate::cli::parse_protocol_url(link).ok());
        if let Some(link) = cfg.deep_link_url {
            let safe_target = redact_deep_link_target(&link);
            ui_state.push_toast(
                1,
                "Protocol link received",
                sanitize_display_text(&safe_target),
                ToastTone::Info,
            );
        }

        let theme = Theme::from_settings(&initial_settings);
        let shell = NoxaUiShell::new(theme);

        let mut bridge = Self {
            app,
            known_servers,
            shell,
            ui_state,
            host: cfg.host,
            tray,
            tray_backend,
            #[cfg(test)]
            desktop_hooks: desktop_hooks_ref,
            hotkeys,
            toasts,
            gaming_overlay,
            display_power,
            desktop_integration,
            cpu_sampler,
            balloon_notifier,
            login_password_store,
            native_capture,
            cameras: cfg.camera_backend,
            video_codecs: cfg.video_codecs,
            camera_for_call: None,
            camera_used: None,
            low_bandwidth_told: initial_settings.low_bandwidth,
            audio_cues: cfg.audio_cues,
            audio_playback: cfg.audio_playback,
            updater: cfg.updater,
            update_restored: cfg.update_restored,
            reconnect_coordinator: Arc::new(ReconnectCoordinator::new(
                cfg.update_launch_envelope.clone(),
                cfg.update_launch_envelope.is_some(),
            )),
            update_session: None,
            update_session_restored: false,
            update_views: Vec::new(),
            waiting_sign_in: None,
            update_restart: UpdateRestart::default(),
            launch_inbox: cfg.launch_inbox,
            waiting_link: None,
            last_update_info: None,
            startup_update_checked: false,
            quiet_update_check_in_flight: false,
            update_check_seq: 0,
            auto_install_download_active: false,
            auto_install_at: None,
            auto_install_waits_until: None,
            restart_dialog_deadline: None,
            update_recommended: false,
            update_unattended: false,
            update_capture_failed: false,
            periodic_update_hours: None,
            next_periodic_update_check: None,
            settings_snapshot,
            e2ee_hooks,
            device_views: Default::default(),
            dm_e2ee_supported,
            event_tx,
            event_rx,
            local_ratchet_tx,
            local_ratchet_rx,
            event_overflowed,
            repaint_ctx,
            next_toast_id: AtomicU64::new(2),
            next_msg_id: AtomicU64::new(1),
            next_local_ratchet_msg_id: AtomicU64::new(1),
            next_native_toast_seq: AtomicU64::new(1),
            next_send_seq: AtomicU64::new(1),
            next_voice_seq: AtomicU64::new(1),
            next_connect_attempt_id: AtomicU64::new(1),
            sent_texts: HashMap::new(),
            open_marks: HashMap::new(),
            latest_send_seq_by_tab: HashMap::new(),
            voice_seq_by_tab: HashMap::new(),
            committed_voice: HashMap::new(),
            pre_deafen_muted: HashMap::new(),
            tab_muted_fallback: HashMap::new(),
            scoped_messages: HashMap::new(),
            older_messages: HashMap::new(),
            saved: Default::default(),
            thread_pages: 0,
            search_run: Arc::default(),
            search_owner: None,
            pins: HashMap::new(),
            channel_history_loaded: HashSet::new(),
            subscriptions_asked: HashSet::new(),
            message_rights_asked: HashMap::new(),
            own_roles: HashMap::new(),
            channel_history_in_flight: HashSet::new(),
            preview_queues: HashMap::new(),
            dm_history_loaded_tabs: HashSet::new(),
            dm_history_revision: 0,
            conversations_loaded_tabs: HashSet::new(),
            conversation_history_loaded: HashSet::new(),
            replaying_tabs: HashSet::new(),
            cues: cues::Cues::new(),
            activity: activity::Activity::default(),
            poll_in_flight: HashMap::new(),
            seen_ratchet_keys: HashMap::new(),
            ratchet_msg_lookup: HashMap::new(),
            unreadable_lines: HashMap::new(),
            pending_ratchet_changes: HashMap::new(),
            disappearing,
            client_id_to_uid: HashMap::new(),
            toast_origins: HashMap::new(),
            toast_origin_order: VecDeque::new(),
            closed_tab_ids: HashSet::new(),
            closed_tab_order: VecDeque::new(),
            rules_prompt_tab_id: None,
            parked_rules: None,
            role_policy_revision: HashMap::new(),
            server_roles_by_tab: HashMap::new(),
            admin_roles_tab_id: None,
            role_grants: Vec::new(),
            roles_serial: 0,
            admin_panel_tab_id: None,
            webhooks_channel_id: 0,
            role_saves: HashSet::new(),
            webhook_creations: HashSet::new(),
            webhook_channel_by_id: HashMap::new(),
            invite_url_cache: HashMap::new(),
            reconnect_attempt_by_tab: HashMap::new(),
            reconnect_tasks_by_tab: HashMap::new(),
            reconnect_disabled_tabs: HashSet::new(),
            in_flight_reconnect_creds: HashMap::new(),
            pending_reconnect_tofu: None,
            shutdown_jitter_by_tab: HashMap::new(),
            pending_confirm: None,
            channel_form: channel_form::ChannelFormContext::default(),
            channel_access: channel_access::ChannelAccessContext::default(),
            pending_invite: None,
            pending_connect: None,
            remember_hint: (String::new(), false),
            identity_protection_apply_pending: false,
            clipboard_last_copied: None,
            in_flight_tasks: Vec::new(),
            chat_tools: chat_tools::ChatTools::new(cfg.file_dialogs),
            outbox: outbox::Outbox::default(),
            voice,
            tested: None,
            shown_call: None,
            stage_gains: HashMap::new(),
            stage_focus: None,
            share_scan: share_picker::PickerScan::default(),
            shared_options: Default::default(),
            join_intent: None,
            comparing_call: None,
            ptt_pointer: false,
            typing,
            hotkeys_suspended,
            ptt_awaiting_release,
            hotkeys_reapplying,
            hotkey_apply_lock,
            suppressed_ptt_specs,
            recorded_ptt_guard_spec: None,
            hotkey_capture: None,
            info_poll: info::InfoPollState::default(),
            device_link: None,
            approved_device_key: String::new(),
        };
        let initial_addr = bridge.ui_state.login.addr.clone();
        let initial_nick = bridge.ui_state.login.nickname.clone();
        if !initial_addr.is_empty() {
            bridge.sync_saved_password_hint(&initial_addr, &initial_nick, false);
        }
        if bridge.update_restored {
            bridge.push_toast(
                "Update rolled back",
                "Previous version was restored after the update failed to start cleanly.",
                ToastTone::Warn,
            );
        }
        if let Some(link) = startup_link {
            bridge.open_protocol_link(&link);
        }
        bridge
    }

    // --- Accessors -----------------------------------------------------------

    #[must_use]
    pub fn app(&self) -> &Arc<App> {
        &self.app
    }

    /// To be called, from any thread, when the computer woke up from sleep:
    /// voice then connects anew at once instead of waiting for a timeout.
    pub fn voice_waker(&self) -> impl Fn() + Send + Sync + 'static {
        let voice = self.voice.clone();
        move || voice.send(voice_session::Command::Resumed)
    }

    #[must_use]
    pub fn shell(&self) -> &NoxaUiShell {
        &self.shell
    }

    #[must_use]
    pub fn shell_mut(&mut self) -> &mut NoxaUiShell {
        &mut self.shell
    }

    #[must_use]
    pub fn ui_state(&self) -> &UiState {
        &self.ui_state
    }

    #[must_use]
    pub fn ui_state_mut(&mut self) -> &mut UiState {
        &mut self.ui_state
    }

    #[must_use]
    pub fn tray(&self) -> &Arc<TrayController> {
        &self.tray
    }

    #[must_use]
    pub fn tray_backend(&self) -> &Arc<BridgeTrayBackend> {
        &self.tray_backend
    }

    #[must_use]
    pub fn hotkeys(&self) -> &Arc<HotkeyManager> {
        &self.hotkeys
    }

    #[must_use]
    pub fn toasts(&self) -> &Arc<NativeToastManager> {
        &self.toasts
    }

    #[must_use]
    pub fn gaming_overlay(&self) -> &Arc<GamingOverlayController> {
        &self.gaming_overlay
    }

    #[must_use]
    pub fn display_power(&self) -> &Arc<DisplayCapturePower> {
        &self.display_power
    }

    #[must_use]
    pub fn desktop_integration(&self) -> &Arc<dyn DesktopIntegrationBackend> {
        &self.desktop_integration
    }

    #[must_use]
    pub fn cpu_sampler(&self) -> &Arc<CpuSampler> {
        &self.cpu_sampler
    }

    #[must_use]
    pub fn balloon_notifier(&self) -> &Arc<BalloonNotifier> {
        &self.balloon_notifier
    }

    #[must_use]
    pub fn login_password_store(&self) -> Option<&LoginPasswordStore> {
        self.login_password_store.as_ref()
    }

    #[must_use]
    pub fn native_capture(&self) -> &Arc<dyn NativeCaptureBackend> {
        &self.native_capture
    }

    /// Reports whether a live native OS tray icon backend actually initialized.
    #[must_use]
    pub fn has_os_tray(&self) -> bool {
        self.tray_backend.has_os_tray_delegate()
    }

    #[must_use]
    pub fn audio_cues(&self) -> &AudioCueResolver {
        &self.audio_cues
    }

    #[must_use]
    pub fn event_sender(&self) -> mpsc::Sender<BridgeEvent> {
        self.event_tx.clone()
    }

    /// Returns a clone of the dedicated lossless unbounded sender for locally
    /// decrypted Olm Double Ratchet records.
    #[must_use]
    pub fn local_ratchet_sender(&self) -> mpsc::UnboundedSender<LocalRatchetBridgeEvent> {
        self.local_ratchet_tx.clone()
    }

    #[must_use]
    pub fn last_copied_text(&self) -> Option<&str> {
        self.clipboard_last_copied.as_deref()
    }

    #[must_use]
    pub fn dm_e2ee_supported(&self) -> bool {
        self.dm_e2ee_supported
    }

    #[must_use]
    pub fn e2ee_hooks(&self) -> Option<&Arc<HostE2eeHooks>> {
        self.e2ee_hooks.as_ref()
    }

    /// Attaches the live `egui::Context` so background `EventSink` and local
    /// ratchet events immediately request a repaint instead of waiting for an
    /// idle timer.
    pub fn attach_repaint_context(&self, ctx: egui::Context) {
        *self.repaint_ctx.lock().unwrap_or_else(|e| e.into_inner()) = Some(ctx);
    }

    #[must_use]
    pub fn event_overflow_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.event_overflowed)
    }

    /// Renders one UI frame via `NoxaUiShell::render_ui` and returns all emitted
    /// `UiAction`s.
    pub fn render_ui(&mut self, ui: &mut egui::Ui, dt_secs: f32) -> Vec<UiAction> {
        let used = |e: &egui::Event| {
            !matches!(
                e,
                egui::Event::PointerMoved(_)
                    | egui::Event::MouseMoved(_)
                    | egui::Event::PointerGone
                    | egui::Event::WindowFocused(_)
            )
        };
        if ui.input(|i| i.events.iter().any(used)) {
            self.update_waits_for_used_dialog();
        }
        let auto_install_armed = self.ui_state.dialog == DialogState::Updater
            && self.ui_state.updater.phase == UpdaterPhase::Available
            && self
                .ui_state
                .updater
                .auto_install_secs
                .is_some_and(|s| s.is_finite() && s > 0.0);
        self.comparing_call = self.compared_call_number();
        let mut actions = self.shell.render_ui(ui, &mut self.ui_state, dt_secs);
        if auto_install_armed
            && self.ui_state.dialog == DialogState::Updater
            && self.ui_state.updater.phase == UpdaterPhase::Available
            && self.ui_state.updater.auto_install_secs.is_none()
            && !actions.iter().any(|a| {
                matches!(
                    a,
                    UiAction::StartUpdateDownload
                        | UiAction::DismissUpdater
                        | UiAction::CloseDialog
                )
            })
        {
            self.auto_install_download_active = true;
            actions.push(UiAction::StartUpdateDownload);
        }
        actions
    }

    /// Drains all pending lossless local ratchet records and up to
    /// [`BRIDGE_EVENT_CHANNEL_CAPACITY`] pending [`BridgeEvent`]s without
    /// blocking, applying them to `UiState` and desktop controllers.
    /// Returns the number of processed events.
    pub fn drain_events(&mut self) -> usize {
        self.in_flight_tasks.retain(|h| !h.is_finished());
        self.start_outbox();
        self.poll_periodic_update_check();
        self.poll_update_startup();
        self.poll_forwarded_launches();
        self.restore_parked_rules();
        let mut count = 0usize;
        let mut bounded_drained = 0usize;
        // Drain bounded server/UI events (and resync on overflow) BEFORE local
        // ratchet records so newly created server tabs (`tab_update`) and
        // member rosters (`snapshot`) are populated before ratchet history
        // replay is projected onto those tabs.
        while bounded_drained < BRIDGE_EVENT_CHANNEL_CAPACITY {
            let Ok(ev) = self.event_rx.try_recv() else {
                break;
            };
            bounded_drained += 1;
            count += 1;
            match ev {
                BridgeEvent::AppEvent {
                    origin_tab_id,
                    name,
                    payload,
                } => self.apply_app_event_for_tab(origin_tab_id.as_deref(), &name, &payload),
                BridgeEvent::Hotkey(hk) => self.apply_hotkey_event(hk),
                BridgeEvent::ToastActivation(act) => self.apply_toast_activation(act),
                BridgeEvent::TrayCommand { event, payload } => {
                    self.apply_tray_command(&event, payload.as_deref());
                }
                BridgeEvent::LocalRatchetMessage {
                    tab_id,
                    record,
                    is_new,
                } => {
                    self.project_local_ratchet_message(Some(&tab_id), *record, is_new);
                }
                BridgeEvent::AsyncOutcome(outcome) => self.apply_async_outcome(outcome),
            }
        }
        if self.event_overflowed.swap(false, Ordering::AcqRel) {
            self.resync_after_event_overflow();
        }
        // Drain locally authenticated ratchet records losslessly so remote
        // traffic can never drop local ratchet history replay or live messages.
        while let Ok(ev) = self.local_ratchet_rx.try_recv() {
            count += 1;
            self.project_local_ratchet_message(Some(&ev.tab_id), *ev.record, ev.is_new);
        }
        self.poll_disappearing();
        self.poll_waiting_sign_in();
        // After the events: one of them may be the close or call that stops it.
        self.poll_auto_install();
        self.poll_update_restart();
        self.pump_activity();
        self.pump_cues();
        self.watch_push_to_talk();
        self.poll_voice();
        self.poll_share_picker();
        // After the voice: it says whether a call still rings.
        self.pump_focus();
        self.watch_mic_check();
        self.sync_search_owner();
        self.sync_admin_panel_active_tab();
        self.poll_info_dialogs();
        self.poll_device_link();
        count += self.drain_audio_ends();
        self.forget_new_webhook();
        self.end_left_recording();
        self.sync_hotkey_recording_suspension();
        if count > 0 {
            self.apply_privacy_view();
        }
        self.sync_link_previews();
        self.show_contact_key_change();
        count
    }

    fn resync_after_event_overflow(&mut self) {
        let tabs = self.app.list_tabs();
        if !tabs.is_empty()
            && let Ok(val) = serde_json::to_value(&tabs)
        {
            self.project_tab_update(&val);
        }
        for tab in tabs {
            if let Some(cm) = self.app.tab_cm_by_id(&tab.id) {
                let raw_snap = cm.last_snapshot();
                if !raw_snap.is_empty() {
                    self.project_snapshot(Some(&tab.id), &Value::String(raw_snap));
                }
            }
        }
        self.sync_unread_tray();
        self.sync_voice_controllers();
        self.push_toast(
            "Event queue overflow",
            "Some background events were dropped; UI state was resynced from client.",
            ToastTone::Warn,
        );
    }

    /// Cleanly shuts down the underlying `App`, desktop controllers, and in-flight
    /// worker tasks.
    pub async fn shutdown(&mut self) {
        // The next version already runs with what was captured before its start.
        if self.cues.updating
            && let Err(error) = self.save_update_views()
        {
            tracing::warn!(%error, "the last changes are not handed to the next version");
        }
        if let Some(hooks) = &self.e2ee_hooks {
            hooks.trust_store().confirmations().shut_down();
        }
        self.save_typed_note();
        self.voice.stop().await;
        for handle in self.in_flight_tasks.drain(..) {
            handle.abort();
        }
        self.pending_connect = None;
        self.pending_reconnect_tofu = None;
        self.in_flight_reconnect_creds.clear();
        self.ui_state.login.password.zeroize();
        self.ui_state.login.server_password.zeroize();
        self.ui_state.settings_draft.export_passphrase.zeroize();
        self.ui_state.settings_draft.restore_passphrase.zeroize();
        // Close live connections before stopping ratchet sessions so any
        // in-flight Olm RPC aborts immediately instead of blocking shutdown.
        self.app.shutdown().await;
        if let Some(ref hooks) = self.e2ee_hooks {
            hooks.close_all_async().await;
        }
        let _ = self.display_power.shutdown();
        self.hotkeys.close();
        self.gaming_overlay.close();
        self.audio_playback.stop_all();
    }

    fn spawn_task<F>(&mut self, fut: F) -> bool
    where
        F: std::future::Future<Output = ()> + Send + 'static,
    {
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            self.in_flight_tasks.push(handle.spawn(fut));
            true
        } else {
            false
        }
    }
}
