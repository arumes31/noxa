//! Bidirectional bridge between `noxa-client::App` (plus desktop controllers
//! and `noxa-client-updater`) and `noxa-ui::NoxaUiShell` / `UiState` / `UiAction`.

use std::collections::HashMap;
use std::fmt;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use noxa_authorization::{Capability, Role, RoleChange, RoleChangeKind};
use noxa_client::app::{App, AppConfig, ConnectTabResult, DesktopHooks, TabInfo};
use noxa_client::desktop::{
    DisplayCapturePower, GamingOverlayController, GamingOverlaySnapshot, GamingOverlaySpeaker,
    HotkeyEvent, HotkeyManager, NativeToastActivation, NativeToastManager, NativeToastRequest,
    NoopTaskbarBackend, TrayBackend, TrayController, TrayIconKey, TrayMenuState,
    UnsupportedDisplayCapturePower, UnsupportedGamingOverlayBackend, UnsupportedHotkeyBackend,
    UnsupportedToastBackend,
};
use noxa_client::e2ee::{
    DECRYPT_FAILED_TEXT, MISSING_KEY_TEXT, open_scope, signed_e2e_key_record, unseal_channel_key,
};
use noxa_client::runtime::{EventSink, set_audio_state, set_screen_share, set_video_quality};
use noxa_client::security::external_url::external_url;
use noxa_client::settings::{RecentServer, Settings, default_settings};
use noxa_client::tofu::{KnownServers, TrustStatus, normalize_fingerprint, normalize_server_addr};
use noxa_client_updater::{
    CancelToken, ReconnectCoordinator, RestartHooks, UpdateInfo, UpdatePhase, UpdaterEngine,
};
use noxa_netproto::{
    ChannelInviteRequest, ChannelKey, ChatKeyBundle, KeyPublish, MSG_KEY_PUBLISH, PollRequest,
    WebhookRequest,
};
use noxa_ui::{
    ActiveCallState, CenterViewMode, ChannelKind, ChannelTreeItem, ChatMessageItem, ComposerScope,
    DialogState, DmConversationItem, E2eeBadgeState, MemberEntry, NoxaUiShell, PresenceStatus,
    ReactionChip, ReplyPreview, RulesPrompt, ServerTabState, SettingsDraft, SettingsTab,
    SpeechLocale, StreamQuality, Theme, ToastTone, TofuPrompt, UiAction, UiState, UpdaterPhase,
    sanitize_display_text,
};
use serde::Deserialize;
use serde_json::Value;
use tokio::sync::mpsc;
use zeroize::{Zeroize as _, Zeroizing};

use crate::audio_cues::{AudioCueResolver, AudioPlaybackBackend, NullAudioPlayback};
use crate::cli::parse_protocol_url;
use crate::host::DesktopWindowHost;

/// Bounded capacity of the bridge event queue (`App`, desktop controllers, and
/// async worker completions) and maximum events drained per frame.
pub const BRIDGE_EVENT_CHANNEL_CAPACITY: usize = 4096;

/// Events queued from `noxa-client`, desktop controllers, and async worker tasks
/// into [`ClientUiBridge`].
pub enum BridgeEvent {
    /// Raw event emitted by `noxa-client::App` / `ConnManager` via `EventSink`.
    AppEvent { name: String, payload: Value },
    /// Global hotkey event from [`HotkeyManager`].
    Hotkey(HotkeyEvent),
    /// Native OS toast notification activation from [`NativeToastManager`].
    ToastActivation(NativeToastActivation),
    /// System tray menu command from [`BridgeTrayBackend`].
    TrayCommand {
        event: String,
        payload: Option<String>,
    },
    /// Completion of an async action dispatched by [`ClientUiBridge`].
    AsyncOutcome(BridgeAsyncOutcome),
}

impl fmt::Debug for BridgeEvent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AppEvent { name, .. } => f
                .debug_struct("AppEvent")
                .field("name", name)
                .finish_non_exhaustive(),
            Self::Hotkey(ev) => f.debug_tuple("Hotkey").field(ev).finish(),
            Self::ToastActivation(act) => f.debug_tuple("ToastActivation").field(act).finish(),
            Self::TrayCommand { event, payload } => f
                .debug_struct("TrayCommand")
                .field("event", event)
                .field("payload", payload)
                .finish(),
            Self::AsyncOutcome(out) => f.debug_tuple("AsyncOutcome").field(out).finish(),
        }
    }
}

/// Async task completions routed back onto the UI thread.
#[derive(Debug)]
pub enum BridgeAsyncOutcome {
    ConnectCompleted {
        addr: String,
        nickname: String,
        result: ConnectTabResult,
    },
    SendMessageFailed {
        tab_id: String,
        send_seq: u64,
        text: String,
        reply_to: Option<ReplyPreview>,
        error: String,
    },
    SendMessageSucceeded {
        tab_id: String,
        send_seq: u64,
    },
    JoinVoiceSucceeded {
        tab_id: String,
        channel_id: i64,
        voice_seq: u64,
    },
    JoinVoiceFailed {
        tab_id: String,
        channel_id: i64,
        prev_voice_channel_id: i64,
        prev_active_call: Option<ActiveCallState>,
        voice_seq: u64,
        error: String,
    },
    RulesAcceptResult {
        result: Result<(), String>,
    },
    MutationNotice {
        title: String,
        result: Result<String, String>,
    },
    UpdateCheckCompleted {
        result: Result<UpdateInfo, String>,
    },
    UpdateDownloadProgress {
        downloaded: u64,
        total: u64,
        speed_bps: u64,
        phase: UpdaterPhase,
    },
    UpdateDownloadCompleted {
        result: Result<(), String>,
    },
    UpdateApplyFailed {
        error: String,
    },
    BenchmarkCompleted {
        summary: String,
    },
}

/// `noxa_client::runtime::EventSink` forwarding every `App` / `ConnManager` event
/// into the bridge's bounded `mpsc` queue.
pub struct BridgeEventSink {
    tx: mpsc::Sender<BridgeEvent>,
}

impl BridgeEventSink {
    #[must_use]
    pub fn new(tx: mpsc::Sender<BridgeEvent>) -> Self {
        Self { tx }
    }
}

impl EventSink for BridgeEventSink {
    fn emit(&self, name: &str, payload: Value) {
        let _ = self.tx.try_send(BridgeEvent::AppEvent {
            name: name.to_owned(),
            payload,
        });
    }
}

/// Snapshot of the last tray presentation pushed to [`BridgeTrayBackend`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TraySnapshot {
    pub icon_key: Option<TrayIconKey>,
    pub title: String,
    pub tooltip: String,
    pub menu: Option<TrayMenuState>,
}

/// Safe `TrayBackend` implementation bridging [`TrayController`] to
/// [`DesktopWindowHost`] and [`ClientUiBridge`].
pub struct BridgeTrayBackend {
    host: Arc<dyn DesktopWindowHost>,
    tx: mpsc::Sender<BridgeEvent>,
    state: Mutex<TraySnapshot>,
}

impl BridgeTrayBackend {
    #[must_use]
    pub fn new(host: Arc<dyn DesktopWindowHost>, tx: mpsc::Sender<BridgeEvent>) -> Arc<Self> {
        Arc::new(Self {
            host,
            tx,
            state: Mutex::new(TraySnapshot::default()),
        })
    }

    #[must_use]
    pub fn snapshot(&self) -> TraySnapshot {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

impl TrayBackend for BridgeTrayBackend {
    fn set_icon(&self, key: TrayIconKey, _icon_bytes: &[u8]) {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .icon_key = Some(key);
    }

    fn set_title(&self, title: &str) {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).title = title.to_owned();
    }

    fn set_tooltip(&self, tooltip: &str) {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).tooltip = tooltip.to_owned();
    }

    fn update_menu(&self, menu: &TrayMenuState) {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).menu = Some(menu.clone());
    }

    fn show_window(&self) {
        self.host.show_from_tray();
    }

    fn hide_window(&self) {
        self.host.hide_to_tray();
    }

    fn emit_event(&self, event: &str, payload: Option<&str>) {
        let _ = self.tx.try_send(BridgeEvent::TrayCommand {
            event: event.to_owned(),
            payload: payload.map(str::to_owned),
        });
    }
}

/// `noxa_client::app::DesktopHooks` implementation wiring `App` callbacks into
/// [`TrayController`], [`HotkeyManager`], and [`DesktopWindowHost`].
pub struct BridgeDesktopHooks {
    host: Arc<dyn DesktopWindowHost>,
    tray: Arc<TrayController>,
    hotkeys: Arc<HotkeyManager>,
    settings_snapshot: Arc<Mutex<Settings>>,
}

impl BridgeDesktopHooks {
    #[must_use]
    pub fn new(
        host: Arc<dyn DesktopWindowHost>,
        tray: Arc<TrayController>,
        hotkeys: Arc<HotkeyManager>,
        settings_snapshot: Arc<Mutex<Settings>>,
    ) -> Arc<Self> {
        Arc::new(Self {
            host,
            tray,
            hotkeys,
            settings_snapshot,
        })
    }
}

impl DesktopHooks for BridgeDesktopHooks {
    fn set_tray_connected(&self, connected: bool) {
        self.tray.set_connected(connected);
    }

    fn add_tray_mention(&self) {
        self.tray.add_mention();
    }

    fn clear_tray_mentions(&self) {
        self.tray.clear_mentions();
    }

    fn flash_window(&self) {
        self.host.flash();
    }

    fn apply_hotkey_profile(&self, profile: &str) {
        let settings = self
            .settings_snapshot
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let _ = self.hotkeys.apply_hotkey_profile(profile, &settings);
    }

    fn hide_window_to_tray(&self) {
        self.host.hide_to_tray();
        self.tray.mark_hidden();
    }

    fn quit_application(&self) {
        self.host.close();
    }

    fn set_window_opacity(&self, pct: i32) -> Result<(), String> {
        self.host.set_opacity(pct)
    }

    fn set_always_on_top(&self, on: bool) {
        self.host.set_always_on_top(on);
    }

    fn open_local_folder(&self, dir: &Path) -> Result<(), String> {
        self.host.open_local_folder(dir)
    }
}

/// Optional dependency overrides for constructing a [`ClientUiBridge`].
pub struct BridgeConfig {
    pub app_config: AppConfig,
    pub host: Arc<dyn DesktopWindowHost>,
    pub audio_cues: AudioCueResolver,
    pub audio_playback: Arc<dyn AudioPlaybackBackend>,
    pub updater: Option<Arc<UpdaterEngine>>,
    pub launch_hidden: bool,
    pub initial_server_addr: Option<String>,
    pub deep_link_url: Option<String>,
    pub gaming_overlay: Option<Arc<GamingOverlayController>>,
    pub display_power: Option<Arc<DisplayCapturePower>>,
    pub hotkeys_backend: Option<Arc<dyn noxa_client::desktop::HotkeyBackend>>,
    pub toast_backend: Option<Arc<dyn noxa_client::desktop::ToastBackend>>,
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
            launch_hidden: false,
            initial_server_addr: None,
            deep_link_url: None,
            gaming_overlay: None,
            display_power: None,
            hotkeys_backend: None,
            toast_backend: None,
        }
    }
}

/// Credentials retained strictly in memory (zeroized on drop) only while a TOFU
/// confirmation dialog is awaiting the user's trust decision.
struct PendingConnectContext {
    addr: String,
    nickname: String,
    display_name: String,
    password: Zeroizing<String>,
    guest_mode: bool,
}

/// Message history isolation key scoped to a single server tab and channel/DM.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum ChatScope {
    Channel(i64),
    Dm(String),
}

struct BridgeRestartHooks {
    app: Arc<App>,
}

impl RestartHooks for BridgeRestartHooks {
    fn quit(&self) {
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
    hotkeys: Arc<HotkeyManager>,
    toasts: Arc<NativeToastManager>,
    gaming_overlay: Arc<GamingOverlayController>,
    display_power: Arc<DisplayCapturePower>,
    audio_cues: AudioCueResolver,
    audio_playback: Arc<dyn AudioPlaybackBackend>,
    updater: Option<Arc<UpdaterEngine>>,
    reconnect_coordinator: Arc<ReconnectCoordinator>,
    last_update_info: Option<UpdateInfo>,
    settings_snapshot: Arc<Mutex<Settings>>,
    event_tx: mpsc::Sender<BridgeEvent>,
    event_rx: mpsc::Receiver<BridgeEvent>,
    next_toast_id: AtomicU64,
    next_msg_id: AtomicU64,
    next_native_toast_seq: AtomicU64,
    next_send_seq: AtomicU64,
    next_voice_seq: AtomicU64,
    latest_send_seq_by_tab: HashMap<String, u64>,
    voice_seq_by_tab: HashMap<String, u64>,
    committed_voice: HashMap<String, (i64, Option<ActiveCallState>)>,
    scoped_messages: HashMap<(String, ChatScope), Vec<ChatMessageItem>>,
    pending_connect: Option<PendingConnectContext>,
    active_capture_lease: Option<(String, String)>,
    clipboard_last_copied: Option<String>,
    in_flight_tasks: Vec<tokio::task::JoinHandle<()>>,
}

impl Drop for ClientUiBridge {
    fn drop(&mut self) {
        for handle in self.in_flight_tasks.drain(..) {
            handle.abort();
        }
        if let Some((_, lease)) = self.active_capture_lease.take() {
            let _ = self.display_power.release(&lease);
        }
        self.pending_connect = None;
        self.ui_state.login.password.zeroize();
    }
}

impl ClientUiBridge {
    /// Builds a fully wired [`ClientUiBridge`] connecting `App`, `NoxaUiShell`,
    /// `TrayController`, `HotkeyManager`, `NativeToastManager`,
    /// `GamingOverlayController`, `DisplayCapturePower`, and `AudioCueResolver`.
    #[must_use]
    pub fn new(mut cfg: BridgeConfig) -> Self {
        let (event_tx, event_rx) = mpsc::channel(BRIDGE_EVENT_CHANNEL_CAPACITY);

        let tray_backend = BridgeTrayBackend::new(Arc::clone(&cfg.host), event_tx.clone());
        let tray = Arc::new(TrayController::new(
            Arc::clone(&tray_backend) as Arc<dyn TrayBackend>,
            Arc::new(NoopTaskbarBackend),
            cfg.launch_hidden,
            cfg!(target_os = "windows"),
        ));
        tray.set_window_ready(true);

        let hk_tx = event_tx.clone();
        let hk_backend = cfg
            .hotkeys_backend
            .take()
            .unwrap_or_else(|| Arc::new(UnsupportedHotkeyBackend));
        let hotkeys = HotkeyManager::new(
            hk_backend,
            Arc::new(move |ev| {
                let _ = hk_tx.try_send(BridgeEvent::Hotkey(ev));
            }),
        );

        let toast_tx = event_tx.clone();
        let toast_host = Arc::clone(&cfg.host);
        let toast_backend = cfg
            .toast_backend
            .take()
            .unwrap_or_else(|| Arc::new(UnsupportedToastBackend));
        let toasts = NativeToastManager::new(
            toast_backend,
            Arc::new(move |act| {
                let _ = toast_tx.try_send(BridgeEvent::ToastActivation(act));
            }),
            Arc::new(move || {
                toast_host.show_from_tray();
                toast_host.focus();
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

        let initial_settings = cfg.app_config.settings.clone();
        let settings_snapshot = Arc::new(Mutex::new(initial_settings.clone()));
        let known_servers = cfg.app_config.known_servers.clone();

        let event_sink = Arc::new(BridgeEventSink::new(event_tx.clone()));
        let desktop_hooks = BridgeDesktopHooks::new(
            Arc::clone(&cfg.host),
            Arc::clone(&tray),
            Arc::clone(&hotkeys),
            Arc::clone(&settings_snapshot),
        );

        cfg.app_config.event_sink = Some(event_sink);
        cfg.app_config.desktop_hooks = desktop_hooks;

        let app = App::with_config(cfg.app_config);
        hotkeys.apply_settings_hotkeys(&initial_settings);

        let mut ui_state = UiState {
            settings_draft: SettingsDraft::from_settings(initial_settings.clone()),
            ..UiState::default()
        };
        let uid = app.identity_uid();
        ui_state.settings_draft.identity_uid = uid.clone();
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
            if !recent.addr.is_empty() && ui_state.login.addr.is_empty() {
                ui_state.login.addr = recent.addr.clone();
            }
        }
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

        Self {
            app,
            known_servers,
            shell,
            ui_state,
            host: cfg.host,
            tray,
            tray_backend,
            hotkeys,
            toasts,
            gaming_overlay,
            display_power,
            audio_cues: cfg.audio_cues,
            audio_playback: cfg.audio_playback,
            updater: cfg.updater,
            reconnect_coordinator: Arc::new(ReconnectCoordinator::new(None, false)),
            last_update_info: None,
            settings_snapshot,
            event_tx,
            event_rx,
            next_toast_id: AtomicU64::new(2),
            next_msg_id: AtomicU64::new(1),
            next_native_toast_seq: AtomicU64::new(1),
            next_send_seq: AtomicU64::new(1),
            next_voice_seq: AtomicU64::new(1),
            latest_send_seq_by_tab: HashMap::new(),
            voice_seq_by_tab: HashMap::new(),
            committed_voice: HashMap::new(),
            scoped_messages: HashMap::new(),
            pending_connect: None,
            active_capture_lease: None,
            clipboard_last_copied: None,
            in_flight_tasks: Vec::new(),
        }
    }

    // --- Accessors -----------------------------------------------------------

    #[must_use]
    pub fn app(&self) -> &Arc<App> {
        &self.app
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
    pub fn audio_cues(&self) -> &AudioCueResolver {
        &self.audio_cues
    }

    #[must_use]
    pub fn event_sender(&self) -> mpsc::Sender<BridgeEvent> {
        self.event_tx.clone()
    }

    #[must_use]
    pub fn last_copied_text(&self) -> Option<&str> {
        self.clipboard_last_copied.as_deref()
    }

    /// Renders one UI frame via `NoxaUiShell::render_ui` and returns all emitted
    /// `UiAction`s.
    pub fn render_ui(&mut self, ui: &mut egui::Ui, dt_secs: f32) -> Vec<UiAction> {
        self.shell.render_ui(ui, &mut self.ui_state, dt_secs)
    }

    /// Drains up to [`BRIDGE_EVENT_CHANNEL_CAPACITY`] pending [`BridgeEvent`]s
    /// without blocking and applies them to `UiState` and desktop controllers.
    /// Returns the number of processed events.
    pub fn drain_events(&mut self) -> usize {
        self.in_flight_tasks.retain(|h| !h.is_finished());
        let mut count = 0usize;
        while count < BRIDGE_EVENT_CHANNEL_CAPACITY {
            let Ok(ev) = self.event_rx.try_recv() else {
                break;
            };
            count += 1;
            match ev {
                BridgeEvent::AppEvent { name, payload } => self.apply_app_event(&name, &payload),
                BridgeEvent::Hotkey(hk) => self.apply_hotkey_event(hk),
                BridgeEvent::ToastActivation(act) => self.apply_toast_activation(act),
                BridgeEvent::TrayCommand { event, payload } => {
                    self.apply_tray_command(&event, payload.as_deref());
                }
                BridgeEvent::AsyncOutcome(outcome) => self.apply_async_outcome(outcome),
            }
        }
        count
    }

    /// Cleanly shuts down the underlying `App`, desktop controllers, and in-flight
    /// worker tasks.
    pub async fn shutdown(&mut self) {
        for handle in self.in_flight_tasks.drain(..) {
            handle.abort();
        }
        if let Some((_, lease)) = self.active_capture_lease.take() {
            let _ = self.display_power.release(&lease);
        }
        self.pending_connect = None;
        self.ui_state.login.password.zeroize();
        let _ = self.display_power.shutdown();
        self.hotkeys.close();
        self.gaming_overlay.close();
        self.audio_playback.stop_all();
        self.app.shutdown().await;
    }

    // --- Event Projection (`App` -> `UiState` + desktop controllers) ---------

    /// Projects a single `App` / `ConnManager` event into `UiState`,
    /// `TrayController`, `GamingOverlayController`, `NativeToastManager`, and
    /// audio cues.
    pub fn apply_app_event(&mut self, name: &str, payload: &Value) {
        match name {
            "snapshot" => self.project_snapshot(payload),
            "event" => self.project_wrapped_server_event(payload),
            "channel_key" => self.install_channel_key_event(payload),
            "chat_key_bundle" => self.install_chat_key_bundle_event(payload),
            "auth_ok" => {
                self.ui_state.login.connecting = false;
                self.ui_state.login.error = None;
                self.ui_state.login.error_category = None;
                self.ui_state.login.tofu_prompt = None;
                if self.ui_state.login.rules_prompt.is_none()
                    && self.ui_state.login.tofu_prompt.is_none()
                {
                    self.ui_state.show_login = false;
                }
                self.pending_connect = None;
                self.tray.set_connected(true);
                self.play_sound_cue("connection_connected");
            }
            "auth_error" | "servererror" => {
                let msg = extract_message_text(payload);
                self.ui_state.login.connecting = false;
                self.pending_connect = None;
                self.ui_state.login.error = Some(msg.clone());
                self.ui_state.login.error_category = Some(name.to_owned());
                self.push_toast("Server error", &msg, ToastTone::Error);
                self.play_sound_cue(if name == "auth_error" {
                    "connection_failed"
                } else {
                    "server_error"
                });
            }
            "tofu_mismatch" => self.project_tofu_prompt(payload, TrustStatus::Mismatch),
            "tofu_first_use" => self.project_tofu_prompt(payload, TrustStatus::Unknown),
            "server_rules" => self.project_server_rules(payload),
            "chat_message" => self.project_chat_message(payload, false),
            "dm_message" => self.project_chat_message(payload, true),
            "channel_joined" => self.project_channel_joined(payload),
            "user_joined" => self.project_user_joined(payload),
            "user_left" => self.project_user_left(payload),
            "user_moved" => self.project_user_moved(payload),
            "speaking" | "speaking_changed" => self.project_speaking_changed(payload),
            "audio_state" | "audio_state_changed" => self.project_audio_state_changed(payload),
            "muted" => {
                let muted = payload.as_bool().unwrap_or(false);
                if let Some(srv) = self.ui_state.active_server_mut()
                    && let Some(call) = srv.active_call.as_mut()
                {
                    call.mic_muted = muted;
                }
                self.sync_voice_controllers();
                self.play_sound_cue(if muted { "mute_on" } else { "mute_off" });
            }
            "ptt" => {
                let active = payload.as_bool().unwrap_or(false);
                if let Some(srv) = self.ui_state.active_server_mut()
                    && let Some(call) = srv.active_call.as_mut()
                {
                    call.ptt_active = active;
                }
                self.play_sound_cue(if active { "ptt_start" } else { "ptt_stop" });
            }
            "tab_update" => self.project_tab_update(payload),
            "tab_activated" => {
                if let Some(tab_id) = payload
                    .as_str()
                    .or_else(|| payload.get("tab_id").and_then(Value::as_str))
                    && let Some(idx) = self
                        .ui_state
                        .servers
                        .iter()
                        .position(|s| s.tab_id == tab_id)
                {
                    self.ui_state.active_server_idx = idx;
                    if self.ui_state.login.rules_prompt.is_none()
                        && self.ui_state.login.tofu_prompt.is_none()
                    {
                        self.ui_state.show_login = false;
                    }
                    if let Some(srv) = self.ui_state.servers.get_mut(idx) {
                        srv.unread_count = 0;
                        srv.has_mention = false;
                    }
                    self.sync_unread_tray();
                    self.sync_voice_controllers();
                }
            }
            "tab_closed" => {
                if let Some(tab_id) = payload.as_str()
                    && let Some(idx) = self
                        .ui_state
                        .servers
                        .iter()
                        .position(|s| s.tab_id == tab_id)
                {
                    let _ = self.remove_server_tab(idx);
                    self.sync_unread_tray();
                    self.sync_voice_controllers();
                }
            }
            "tab_reset" => {
                self.ui_state.login.rules_prompt = None;
                if let Some(tab_id) = payload.as_str()
                    && !tab_id.is_empty()
                {
                    if let Some(idx) = self
                        .ui_state
                        .servers
                        .iter()
                        .position(|s| s.tab_id == tab_id)
                    {
                        self.ui_state.active_server_idx = idx;
                    } else {
                        let label = if !self.ui_state.login.addr.is_empty() {
                            sanitize_display_text(&self.ui_state.login.addr)
                        } else {
                            "noXa".to_owned()
                        };
                        self.ui_state.servers.push(ServerTabState {
                            tab_id: tab_id.to_owned(),
                            label,
                            addr: self.ui_state.login.addr.clone(),
                            nickname: self.ui_state.login.nickname.clone(),
                            connected: true,
                            ..Default::default()
                        });
                        self.ui_state.active_server_idx = self.ui_state.servers.len() - 1;
                    }
                }
            }
            "tab_identity" => {
                if let Some(uid) = payload.get("identity_uid").and_then(Value::as_str) {
                    self.ui_state.settings_draft.identity_uid = uid.to_owned();
                    self.ui_state.login.identity_uid_short = shorten_uid(uid);
                }
            }
            "disconnected" | "tab_disconnected" => {
                let target_tab = payload.as_str().filter(|s| !s.is_empty());
                let disconnected_tab_id = if let Some(tid) = target_tab {
                    if let Some(srv) = self.ui_state.servers.iter_mut().find(|s| s.tab_id == tid) {
                        srv.connected = false;
                        srv.active_call = None;
                        srv.voice_channel_id = 0;
                    }
                    Some(tid.to_owned())
                } else if let Some(srv) = self.ui_state.active_server_mut() {
                    let tid = srv.tab_id.clone();
                    srv.connected = false;
                    srv.active_call = None;
                    srv.voice_channel_id = 0;
                    Some(tid)
                } else {
                    None
                };
                if let Some(tid) = disconnected_tab_id {
                    self.release_capture_lease_for_tab(&tid);
                    self.record_committed_voice(&tid, 0, None);
                }
                self.sync_voice_controllers();
                self.play_sound_cue(if name == "tab_disconnected" {
                    "connection_lost"
                } else {
                    "connection_disconnected"
                });
            }
            "update_available" => self.project_update_available(payload),
            "toast" => {
                let title = payload
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or("Notification");
                let body = payload
                    .get("body")
                    .or_else(|| payload.get("message"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let tone = match payload.get("tone").and_then(Value::as_str) {
                    Some("success") => ToastTone::Success,
                    Some("warn" | "warning") => ToastTone::Warn,
                    Some("error") => ToastTone::Error,
                    _ => ToastTone::Info,
                };
                self.push_toast(title, body, tone);
                self.maybe_show_native_toast("general", title, body, false);
            }
            "ft_progress" => self.project_ft_progress(payload),
            "app_closing" => {
                self.app.complete_close();
                self.host.close();
            }
            _ => {
                // Other informational events (`tab_reset`, `tab_replay_done`, `subscriptions`,
                // `ft_snapshot`, `offer`, `ice`, `avatar`, `olm_pending`, `debug_frame`, etc.)
                // are intentionally ignored by the pure UI projection layer.
            }
        }
    }

    fn project_wrapped_server_event(&mut self, payload: &Value) {
        let obj = parse_json_payload(payload);
        let Some(kind) = obj.get("type").and_then(Value::as_str) else {
            return;
        };
        let data = obj.get("data").unwrap_or(&Value::Null);
        match kind {
            "chat" => {
                let is_dm = data.get("direct").and_then(Value::as_bool).unwrap_or(false)
                    || data
                        .get("to_unique_id")
                        .and_then(Value::as_str)
                        .is_some_and(|s| !s.is_empty());
                self.project_chat_message(data, is_dm);
            }
            "chat_edited" => {
                let msg_id = json_u64(data.get("message_id").or_else(|| data.get("id")));
                let new_text = data
                    .get("new_text")
                    .or_else(|| data.get("text"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if msg_id > 0
                    && let Some(tab_id) = self.ui_state.active_server().map(|s| s.tab_id.clone())
                {
                    self.mutate_tab_message(&tab_id, msg_id, |m| {
                        m.text = new_text.to_owned();
                        m.edited = true;
                    });
                }
            }
            "chat_deleted" => {
                let msg_id = json_u64(data.get("message_id").or_else(|| data.get("id")));
                if msg_id > 0
                    && let Some(tab_id) = self.ui_state.active_server().map(|s| s.tab_id.clone())
                {
                    self.delete_tab_message(&tab_id, msg_id);
                }
            }
            "chat_pinned" => {
                let msg_id = json_u64(data.get("message_id").or_else(|| data.get("id")));
                let pinned = data.get("pinned").and_then(Value::as_bool).unwrap_or(true);
                if msg_id > 0
                    && let Some(tab_id) = self.ui_state.active_server().map(|s| s.tab_id.clone())
                {
                    self.mutate_tab_message(&tab_id, msg_id, |m| {
                        m.pinned = pinned;
                    });
                }
            }
            "chat_reaction" => {
                let msg_id = json_u64(data.get("message_id"));
                let emoji = data.get("emoji").and_then(Value::as_str).unwrap_or("");
                let explicit_count = data
                    .get("count")
                    .and_then(Value::as_u64)
                    .map(|c| u32::try_from(c).unwrap_or(u32::MAX));
                if msg_id > 0
                    && !emoji.is_empty()
                    && let Some(tab_id) = self.ui_state.active_server().map(|s| s.tab_id.clone())
                {
                    self.mutate_tab_message(&tab_id, msg_id, |m| {
                        if let Some(chip) = m.reactions.iter_mut().find(|r| r.emoji == emoji) {
                            if let Some(c) = explicit_count {
                                chip.count = c;
                            } else {
                                chip.count = chip.count.saturating_add(1);
                            }
                        } else {
                            m.reactions.push(ReactionChip {
                                emoji: emoji.to_owned(),
                                count: explicit_count.unwrap_or(1),
                                reacted_by_self: false,
                            });
                        }
                        m.reactions.retain(|r| r.count > 0);
                    });
                }
            }
            "user_joined" => self.project_user_joined(data),
            "user_left" => self.project_user_left(data),
            "user_moved" => self.project_user_moved(data),
            "speaking" | "speaking_changed" => self.project_speaking_changed(data),
            "audio_state" | "audio_state_changed" => self.project_audio_state_changed(data),
            "channel_created" | "channel_updated" => {
                let id = data
                    .get("id")
                    .or_else(|| data.get("channel_id"))
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                let name = data.get("name").and_then(Value::as_str).unwrap_or("");
                if id > 0
                    && !name.is_empty()
                    && let Some(srv) = self.ui_state.active_server_mut()
                {
                    if let Some(ch) = srv.channels.iter_mut().find(|c| c.id == id) {
                        ch.name = sanitize_display_text(name);
                        if let Some(topic) = data.get("topic").and_then(Value::as_str) {
                            ch.topic = topic.to_owned();
                        }
                    } else {
                        srv.channels.push(ChannelTreeItem {
                            id,
                            parent_id: data.get("parent_id").and_then(Value::as_i64).unwrap_or(0),
                            name: sanitize_display_text(name),
                            topic: data
                                .get("topic")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_owned(),
                            kind: ChannelKind::Voice,
                            ..Default::default()
                        });
                    }
                }
            }
            "channel_deleted" => {
                let id = data
                    .get("channel_id")
                    .or_else(|| data.get("id"))
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                if id > 0
                    && let Some(srv) = self.ui_state.active_server_mut()
                {
                    srv.channels.retain(|c| c.id != id);
                    if srv.active_channel_id == id {
                        srv.active_channel_id = srv.channels.first().map_or(0, |c| c.id);
                    }
                }
            }
            "kicked" => {
                let reason = data
                    .get("reason")
                    .and_then(Value::as_str)
                    .unwrap_or("Removed from channel or server");
                let self_cid = self.app.client_id();
                let target_cid = data.get("client_id").and_then(Value::as_str).unwrap_or("");
                if !self_cid.is_empty() && target_cid == self_cid {
                    let tab_id = if let Some(srv) = self.ui_state.active_server_mut() {
                        srv.voice_channel_id = 0;
                        srv.active_call = None;
                        Some(srv.tab_id.clone())
                    } else {
                        None
                    };
                    if let Some(tid) = tab_id {
                        self.release_capture_lease_for_tab(&tid);
                        self.record_committed_voice(&tid, 0, None);
                    }
                    self.sync_voice_controllers();
                    self.push_toast("Kicked", reason, ToastTone::Warn);
                    self.play_sound_cue("ban");
                }
            }
            "server_shutdown_scheduled" => {
                let secs = data.get("seconds").and_then(Value::as_i64).unwrap_or(0);
                self.push_toast(
                    "Server maintenance",
                    &format!("Server restarting in {secs}s"),
                    ToastTone::Warn,
                );
            }
            _ => {}
        }
    }

    fn install_channel_key_event(&self, payload: &Value) {
        let obj = parse_json_payload(payload);
        let Some(cm) = self.app.cm_load() else {
            return;
        };
        let Ok(id) = cm.identity() else {
            return;
        };
        let Ok((own_pub, own_priv)) = id.x25519() else {
            return;
        };
        let own_priv = Zeroizing::new(own_priv);
        let Some(key_id) = obj
            .get("key_id")
            .and_then(Value::as_u64)
            .and_then(|v| u32::try_from(v).ok())
        else {
            return;
        };
        let ck = ChannelKey {
            channel_id: obj.get("channel_id").and_then(Value::as_i64).unwrap_or(0),
            key_id,
            sealed_key: obj
                .get("sealed_key")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
        };
        if !ck.sealed_key.is_empty()
            && let Some(raw) = unseal_channel_key(&ck, &own_pub, &own_priv)
        {
            cm.scope_keys().put(ck.channel_id, ck.key_id, *raw);
        }
    }

    fn install_chat_key_bundle_event(&self, payload: &Value) {
        let obj = parse_json_payload(payload);
        let Some(cm) = self.app.cm_load() else {
            return;
        };
        #[derive(Deserialize)]
        struct RawBundle {
            #[serde(default)]
            channel_id: i64,
            #[serde(default)]
            keys: Vec<RawChannelKey>,
            #[serde(default)]
            refused: Vec<u32>,
        }
        #[derive(Deserialize)]
        struct RawChannelKey {
            #[serde(default)]
            channel_id: i64,
            #[serde(default)]
            key_id: u32,
            #[serde(default)]
            sealed_key: String,
        }
        let Ok(raw) = serde_json::from_value::<RawBundle>(obj) else {
            return;
        };
        let bundle = ChatKeyBundle {
            channel_id: raw.channel_id,
            keys: raw
                .keys
                .into_iter()
                .map(|k| ChannelKey {
                    channel_id: if k.channel_id != 0 {
                        k.channel_id
                    } else {
                        raw.channel_id
                    },
                    key_id: k.key_id,
                    sealed_key: k.sealed_key,
                })
                .collect(),
            refused: raw.refused,
            truncated: false,
        };
        cm.install_archival_keys(bundle.channel_id, &bundle.keys);
        cm.scope_keys()
            .mark_refused(bundle.channel_id, &bundle.refused);
    }

    fn project_snapshot(&mut self, payload: &Value) {
        fn null_default<'de, D, T>(d: D) -> Result<T, D::Error>
        where
            D: serde::Deserializer<'de>,
            T: Default + Deserialize<'de>,
        {
            Ok(Option::<T>::deserialize(d)?.unwrap_or_default())
        }

        let obj = parse_json_payload(payload);
        #[derive(Deserialize, Default)]
        struct SnapChannel {
            #[serde(default, alias = "ChannelID", alias = "channel_id")]
            id: i64,
            #[serde(default, alias = "ParentID")]
            parent_id: i64,
            #[serde(default, alias = "Name")]
            name: String,
            #[serde(default, alias = "Topic")]
            topic: String,
            #[serde(default, alias = "HasPassword")]
            has_password: bool,
            #[serde(default, alias = "TextOnly")]
            text_only: bool,
            #[serde(default, alias = "MaxClients")]
            max_clients: i64,
            #[serde(default, deserialize_with = "null_default")]
            clients: Vec<SnapClient>,
            #[serde(default, deserialize_with = "null_default")]
            children: Vec<SnapChannel>,
        }
        #[derive(Deserialize, Default)]
        struct SnapClient {
            #[serde(default)]
            client_id: String,
            #[serde(default)]
            unique_id: String,
            #[serde(default)]
            nickname: String,
            #[serde(default)]
            channel_id: i64,
            #[serde(default)]
            muted: bool,
            #[serde(default)]
            self_muted: bool,
            #[serde(default)]
            server_muted: bool,
            #[serde(default)]
            deafened: bool,
            #[serde(default)]
            self_deafened: bool,
            #[serde(default)]
            server_deafened: bool,
            #[serde(default, alias = "is_speaking")]
            speaking: bool,
            #[serde(default)]
            sharing: bool,
            #[serde(default)]
            connecting: bool,
            #[serde(default)]
            status: String,
        }
        #[derive(Deserialize, Default)]
        struct Snap {
            #[serde(default)]
            server_name: String,
            #[serde(default)]
            server_version: String,
            #[serde(default, deserialize_with = "null_default")]
            root_channels: Vec<SnapChannel>,
            #[serde(default, deserialize_with = "null_default")]
            unassigned_clients: Vec<SnapClient>,
        }

        let Ok(snap) = serde_json::from_value::<Snap>(obj) else {
            return;
        };

        let self_cid = self.app.client_id();
        let self_uid = self.app.identity_uid();
        let srv = self.ensure_active_server_mut();
        srv.connected = true;
        if !snap.server_name.is_empty() {
            srv.label = sanitize_display_text(&snap.server_name);
        }
        if !snap.server_version.is_empty() {
            srv.server_version = sanitize_display_text(&snap.server_version);
        }

        let mut flat_channels = Vec::new();
        let mut flat_members = Vec::new();
        let mut self_voice_channel = 0i64;
        let mut self_muted = false;
        let mut self_deafened = false;

        #[allow(clippy::too_many_arguments)]
        fn walk(
            nodes: &[SnapChannel],
            depth: u8,
            self_cid: &str,
            self_uid: &str,
            channels: &mut Vec<ChannelTreeItem>,
            members: &mut Vec<MemberEntry>,
            self_voice_channel: &mut i64,
            self_muted: &mut bool,
            self_deafened: &mut bool,
        ) {
            for ch in nodes {
                let mut is_current_voice = false;
                for m in &ch.clients {
                    let is_self = (!self_cid.is_empty() && m.client_id == self_cid)
                        || (!self_uid.is_empty() && m.unique_id == self_uid);
                    let cid_or_uid = if !m.unique_id.is_empty() {
                        m.unique_id.clone()
                    } else {
                        m.client_id.clone()
                    };
                    let eff_muted = m.muted || m.self_muted || m.server_muted;
                    let eff_deafened = m.deafened || m.self_deafened || m.server_deafened;
                    if is_self {
                        is_current_voice = true;
                        *self_voice_channel = if m.channel_id > 0 {
                            m.channel_id
                        } else {
                            ch.id
                        };
                        *self_muted = eff_muted;
                        *self_deafened = eff_deafened;
                    }
                    members.push(MemberEntry {
                        unique_id: cid_or_uid,
                        nickname: sanitize_display_text(&m.nickname),
                        avatar_initials: initials_of(&m.nickname),
                        presence: presence_from_str(&m.status),
                        voice_channel_id: if m.channel_id > 0 {
                            m.channel_id
                        } else {
                            ch.id
                        },
                        muted: eff_muted,
                        deafened: eff_deafened,
                        speaking: m.speaking,
                        streaming: m.sharing,
                        connecting: m.connecting,
                        is_self,
                        ..Default::default()
                    });
                }
                channels.push(ChannelTreeItem {
                    id: ch.id,
                    parent_id: ch.parent_id,
                    name: sanitize_display_text(&ch.name),
                    topic: ch.topic.clone(),
                    kind: if ch.text_only {
                        ChannelKind::Text
                    } else {
                        ChannelKind::Voice
                    },
                    depth,
                    password_protected: ch.has_password,
                    user_limit: u32::try_from(ch.max_clients.max(0)).unwrap_or(0),
                    is_current_voice,
                    ..Default::default()
                });
                walk(
                    &ch.children,
                    depth.saturating_add(1),
                    self_cid,
                    self_uid,
                    channels,
                    members,
                    self_voice_channel,
                    self_muted,
                    self_deafened,
                );
            }
        }

        walk(
            &snap.root_channels,
            0,
            &self_cid,
            &self_uid,
            &mut flat_channels,
            &mut flat_members,
            &mut self_voice_channel,
            &mut self_muted,
            &mut self_deafened,
        );

        for m in &snap.unassigned_clients {
            let is_self = (!self_cid.is_empty() && m.client_id == self_cid)
                || (!self_uid.is_empty() && m.unique_id == self_uid);
            let uid = if !m.unique_id.is_empty() {
                m.unique_id.clone()
            } else {
                m.client_id.clone()
            };
            flat_members.push(MemberEntry {
                unique_id: uid,
                nickname: sanitize_display_text(&m.nickname),
                avatar_initials: initials_of(&m.nickname),
                presence: presence_from_str(&m.status),
                voice_channel_id: 0,
                muted: m.muted || m.self_muted || m.server_muted,
                deafened: m.deafened || m.self_deafened || m.server_deafened,
                speaking: m.speaking,
                streaming: m.sharing,
                connecting: m.connecting,
                is_self,
                ..Default::default()
            });
        }

        let prev_active_channel = srv.active_channel_id;
        if srv.active_channel_id == 0 {
            srv.active_channel_id = if self_voice_channel > 0 {
                self_voice_channel
            } else {
                flat_channels.first().map_or(0, |c| c.id)
            };
        }
        let active_channel_changed = srv.active_channel_id != prev_active_channel;
        srv.channels = flat_channels;
        srv.members = flat_members;
        srv.voice_channel_id = self_voice_channel;
        let mut cleared_channel_call = false;
        if self_voice_channel > 0 {
            let ch_label = srv
                .channels
                .iter()
                .find(|c| c.id == self_voice_channel)
                .map(|c| c.name.clone())
                .unwrap_or_else(|| format!("Channel #{self_voice_channel}"));
            let call = srv.active_call.get_or_insert_with(ActiveCallState::default);
            call.label = ch_label;
            call.mic_muted = self_muted;
            call.deafened = self_deafened;
        } else if srv.active_call.as_ref().is_some_and(|c| !c.is_private_call) {
            srv.active_call = None;
            cleared_channel_call = true;
        }
        let tab_id = srv.tab_id.clone();
        let committed_call = srv.active_call.clone();
        if cleared_channel_call {
            self.release_capture_lease_for_tab(&tab_id);
        }
        self.record_committed_voice(&tab_id, self_voice_channel, committed_call);
        if active_channel_changed {
            self.refresh_active_server_messages();
        }
        if self.ui_state.login.rules_prompt.is_none() && self.ui_state.login.tofu_prompt.is_none() {
            self.ui_state.show_login = false;
        }
        self.sync_voice_controllers();
    }

    fn project_tofu_prompt(&mut self, payload: &Value, trust_status: TrustStatus) {
        let obj = parse_json_payload(payload);
        let server_addr = obj
            .get("server_addr")
            .or_else(|| obj.get("addr"))
            .and_then(Value::as_str)
            .unwrap_or(&self.ui_state.login.addr)
            .to_owned();
        let fingerprint = obj
            .get("fingerprint")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let previous_fingerprint = obj
            .get("previous_fingerprint")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .or_else(|| self.lookup_previous_fingerprint(&server_addr));
        self.ui_state.login.connecting = false;
        self.ui_state.login.tofu_prompt = Some(TofuPrompt {
            server_addr,
            fingerprint,
            previous_fingerprint,
            trust_status,
        });
        self.ui_state.show_login = true;
    }

    fn project_server_rules(&mut self, payload: &Value) {
        let obj = parse_json_payload(payload);
        let accepted = obj
            .get("accepted")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let text = obj
            .get("text")
            .or_else(|| obj.get("rules_text"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let version = obj
            .get("hash")
            .or_else(|| obj.get("version"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        if accepted || text.is_empty() {
            let had_rules = self.ui_state.login.rules_prompt.take().is_some();
            if had_rules
                && !self.ui_state.servers.is_empty()
                && self.ui_state.login.tofu_prompt.is_none()
            {
                self.ui_state.show_login = false;
            }
            return;
        }
        let server_name = self
            .ui_state
            .active_server()
            .map(|s| s.label.clone())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| self.ui_state.login.addr.clone());
        self.ui_state.login.rules_prompt = Some(RulesPrompt {
            server_name,
            version,
            rules_text: text.to_owned(),
            accepted_checked: false,
        });
        self.ui_state.show_login = true;
    }

    fn project_chat_message(&mut self, payload: &Value, force_dm: bool) {
        let obj = parse_json_payload(payload);
        let raw_text = obj
            .get("text")
            .or_else(|| obj.get("body"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let is_dm = force_dm
            || obj.get("direct").and_then(Value::as_bool).unwrap_or(false)
            || obj
                .get("to_unique_id")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.is_empty());

        let channel_id: i64 = obj
            .get("channel_id")
            .and_then(|v| {
                v.as_i64()
                    .or_else(|| v.as_str().and_then(|s| s.parse::<i64>().ok()))
            })
            .unwrap_or(0);
        let enc = obj.get("enc").and_then(Value::as_bool).unwrap_or(false);
        let key_id_opt = obj
            .get("key_id")
            .and_then(Value::as_u64)
            .and_then(|v| u32::try_from(v).ok());
        let claims_e2e = obj.get("e2e").and_then(Value::as_bool).unwrap_or(false);

        // Only mark E2eeBadgeState::Encrypted when local cryptographic decryption
        // actually succeeds. Never trust a server-supplied `e2e: true` flag and
        // never render undecrypted ciphertext as message text.
        let (text, e2ee_state) = if enc {
            if !is_dm
                && let Some(key_id) = key_id_opt.filter(|&k| k > 0)
                && let Some(cm) = self.app.cm_load()
                && let Some(key) = cm.scope_keys().get(channel_id, key_id)
            {
                match open_scope(raw_text, &key) {
                    Ok(plain) => (plain, E2eeBadgeState::Encrypted),
                    Err(_) => (DECRYPT_FAILED_TEXT.to_owned(), E2eeBadgeState::Warning),
                }
            } else {
                (MISSING_KEY_TEXT.to_owned(), E2eeBadgeState::Warning)
            }
        } else if claims_e2e {
            (MISSING_KEY_TEXT.to_owned(), E2eeBadgeState::Warning)
        } else {
            (raw_text.to_owned(), E2eeBadgeState::None)
        };

        let author_name = obj
            .get("from")
            .or_else(|| obj.get("author_name"))
            .and_then(Value::as_str)
            .unwrap_or("Unknown");
        let author_uid = obj
            .get("from_unique_id")
            .or_else(|| obj.get("author_uid"))
            .or_else(|| obj.get("from_client_id"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let self_uid = self.app.identity_uid();
        let self_cid = self.app.client_id();
        let is_self = (!self_uid.is_empty() && author_uid == self_uid)
            || (!self_cid.is_empty()
                && obj.get("from_client_id").and_then(Value::as_str) == Some(self_cid.as_str()));

        let id = {
            let wire_id = json_u64(obj.get("id").or_else(|| obj.get("message_id")));
            if wire_id > 0 {
                wire_id
            } else {
                self.next_msg_id.fetch_add(1, Ordering::Relaxed)
            }
        };
        let timestamp = obj
            .get("timestamp")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();

        let item = ChatMessageItem {
            id,
            author_uid: author_uid.to_owned(),
            author_name: sanitize_display_text(author_name),
            author_initials: initials_of(author_name),
            timestamp: timestamp.clone(),
            text: text.clone(),
            is_self,
            e2ee_state,
            ..Default::default()
        };

        let peer_uid = if is_self {
            obj.get("to_unique_id")
                .and_then(Value::as_str)
                .unwrap_or(author_uid)
        } else {
            author_uid
        };
        let dm_id_opt = is_dm.then(|| {
            obj.get("dm_id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(if !peer_uid.is_empty() {
                    peer_uid
                } else {
                    author_name
                })
                .to_owned()
        });
        let msg_scope = match &dm_id_opt {
            Some(dm_id) => ChatScope::Dm(dm_id.clone()),
            None => ChatScope::Channel(channel_id),
        };

        let (tab_id, view_matches) = {
            let srv = self.ensure_active_server_mut();
            let matches = current_view_scope(srv).as_ref() == Some(&msg_scope);
            if matches && !srv.messages.iter().any(|m| m.id == item.id) {
                srv.messages.push(item.clone());
            }
            (srv.tab_id.clone(), matches)
        };
        let cache = self.scoped_messages.entry((tab_id, msg_scope)).or_default();
        if !cache.iter().any(|m| m.id == item.id) {
            cache.push(item);
        }

        if let Some(dm_id) = dm_id_opt {
            let srv = self.ensure_active_server_mut();
            if let Some(dm) = srv.dm_conversations.iter_mut().find(|d| d.id == dm_id) {
                dm.last_preview = text.clone();
                dm.last_timestamp = timestamp;
                if !is_self && !view_matches {
                    dm.unread_count = dm.unread_count.saturating_add(1);
                }
            } else {
                srv.dm_conversations.push(DmConversationItem {
                    id: dm_id.clone(),
                    peer_uid: peer_uid.to_owned(),
                    title: sanitize_display_text(author_name),
                    last_preview: text.clone(),
                    last_timestamp: timestamp,
                    unread_count: u32::from(!is_self && !view_matches),
                    e2ee_state,
                    ..Default::default()
                });
            }
            if !is_self {
                if !view_matches {
                    srv.unread_count = srv.unread_count.saturating_add(1);
                }
                self.ui_state.unread_notifications =
                    self.ui_state.unread_notifications.saturating_add(1);
                let title = sanitize_display_text(author_name);
                self.push_toast(&title, &text, ToastTone::Info);
                self.maybe_show_native_toast(&dm_id, &title, &text, true);
                self.play_sound_cue("dm");
            }
        } else if !is_self {
            let srv = self.ensure_active_server_mut();
            if channel_id != 0 && !view_matches {
                if let Some(ch) = srv.channels.iter_mut().find(|c| c.id == channel_id) {
                    ch.unread_count = ch.unread_count.saturating_add(1);
                }
                srv.unread_count = srv.unread_count.saturating_add(1);
            }
            self.play_sound_cue("channel_message");
        }
        self.sync_unread_tray();
    }

    fn project_channel_joined(&mut self, payload: &Value) {
        let obj = parse_json_payload(payload);
        let channel_id = obj.get("channel_id").and_then(Value::as_i64).unwrap_or(0);
        let (tab_id, committed_call, active_changed) = {
            let srv = self.ensure_active_server_mut();
            let prev_active = srv.active_channel_id;
            if channel_id > 0 {
                srv.active_channel_id = channel_id;
                srv.voice_channel_id = channel_id;
                let mut label = format!("Channel #{channel_id}");
                for ch in &mut srv.channels {
                    ch.is_current_voice = ch.id == channel_id;
                    if ch.id == channel_id {
                        label = ch.name.clone();
                    }
                }
                let call = srv.active_call.get_or_insert_with(ActiveCallState::default);
                call.label = label;
            } else {
                srv.voice_channel_id = 0;
                srv.active_call = None;
                for ch in &mut srv.channels {
                    ch.is_current_voice = false;
                }
            }
            (
                srv.tab_id.clone(),
                srv.active_call.clone(),
                srv.active_channel_id != prev_active,
            )
        };
        if channel_id == 0 {
            self.release_capture_lease_for_tab(&tab_id);
        }
        self.record_committed_voice(&tab_id, channel_id, committed_call);
        if active_changed {
            self.refresh_active_server_messages();
        }
        self.play_sound_cue(if channel_id > 0 {
            "own_channel_join"
        } else {
            "own_channel_leave"
        });
        self.sync_voice_controllers();
    }

    fn project_user_joined(&mut self, payload: &Value) {
        let obj = parse_json_payload(payload);
        let uid = obj
            .get("unique_id")
            .or_else(|| obj.get("client_id"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        if uid.is_empty() {
            return;
        }
        let nickname =
            sanitize_display_text(obj.get("nickname").and_then(Value::as_str).unwrap_or(&uid));
        let channel_id = obj.get("channel_id").and_then(Value::as_i64).unwrap_or(0);
        let self_uid = self.app.identity_uid();
        let self_cid = self.app.client_id();
        let is_self =
            (!self_uid.is_empty() && uid == self_uid) || (!self_cid.is_empty() && uid == self_cid);

        let srv = self.ensure_active_server_mut();
        if let Some(m) = srv.members.iter_mut().find(|m| m.unique_id == uid) {
            m.nickname = nickname;
            m.voice_channel_id = channel_id;
            m.presence = PresenceStatus::Online;
        } else {
            let initials = initials_of(&nickname);
            srv.members.push(MemberEntry {
                unique_id: uid,
                nickname,
                avatar_initials: initials,
                presence: PresenceStatus::Online,
                voice_channel_id: channel_id,
                is_self,
                ..Default::default()
            });
        }
        if !is_self {
            self.play_sound_cue("user_join");
        }
        self.sync_voice_controllers();
    }

    fn project_user_left(&mut self, payload: &Value) {
        let obj = parse_json_payload(payload);
        let uid = obj
            .get("unique_id")
            .or_else(|| obj.get("client_id"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if uid.is_empty() {
            return;
        }
        if let Some(srv) = self.ui_state.active_server_mut() {
            srv.members.retain(|m| m.unique_id != uid);
        }
        self.play_sound_cue("user_leave");
        self.sync_voice_controllers();
    }

    fn project_user_moved(&mut self, payload: &Value) {
        let obj = parse_json_payload(payload);
        let uid = obj
            .get("unique_id")
            .or_else(|| obj.get("client_id"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let channel_id = obj.get("channel_id").and_then(Value::as_i64).unwrap_or(0);
        let self_uid = self.app.identity_uid();
        let self_cid = self.app.client_id();
        let is_self =
            (!self_uid.is_empty() && uid == self_uid) || (!self_cid.is_empty() && uid == self_cid);

        let self_moved = if let Some(srv) = self.ui_state.active_server_mut() {
            if let Some(m) = srv.members.iter_mut().find(|m| m.unique_id == uid) {
                m.voice_channel_id = channel_id;
            }
            if is_self {
                srv.voice_channel_id = channel_id;
                for ch in &mut srv.channels {
                    ch.is_current_voice = ch.id == channel_id && channel_id > 0;
                }
                if channel_id > 0 {
                    let label = srv
                        .channels
                        .iter()
                        .find(|c| c.id == channel_id)
                        .map(|c| c.name.clone())
                        .unwrap_or_else(|| format!("Channel #{channel_id}"));
                    srv.active_call
                        .get_or_insert_with(ActiveCallState::default)
                        .label = label;
                } else {
                    srv.active_call = None;
                }
                Some((srv.tab_id.clone(), srv.active_call.clone()))
            } else {
                None
            }
        } else {
            None
        };
        if let Some((tab_id, committed_call)) = self_moved {
            if channel_id == 0 {
                self.release_capture_lease_for_tab(&tab_id);
            }
            self.record_committed_voice(&tab_id, channel_id, committed_call);
        }
        self.play_sound_cue(if is_self {
            "own_channel_switch"
        } else {
            "user_move"
        });
        self.sync_voice_controllers();
    }

    fn project_speaking_changed(&mut self, payload: &Value) {
        let obj = parse_json_payload(payload);
        let uid = obj
            .get("unique_id")
            .or_else(|| obj.get("client_id"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let speaking = obj
            .get("speaking")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if let Some(srv) = self.ui_state.active_server_mut()
            && let Some(m) = srv.members.iter_mut().find(|m| m.unique_id == uid)
        {
            m.speaking = speaking;
        }
        self.sync_voice_controllers();
    }

    fn project_audio_state_changed(&mut self, payload: &Value) {
        let obj = parse_json_payload(payload);
        let uid = obj
            .get("unique_id")
            .or_else(|| obj.get("client_id"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let muted = obj.get("muted").and_then(Value::as_bool);
        let deafened = obj.get("deafened").and_then(Value::as_bool);
        let self_uid = self.app.identity_uid();
        let self_cid = self.app.client_id();
        let is_self = uid.is_empty()
            || (!self_uid.is_empty() && uid == self_uid)
            || (!self_cid.is_empty() && uid == self_cid);

        if let Some(srv) = self.ui_state.active_server_mut() {
            if !uid.is_empty()
                && let Some(m) = srv.members.iter_mut().find(|m| m.unique_id == uid)
            {
                if let Some(v) = muted {
                    m.muted = v;
                }
                if let Some(v) = deafened {
                    m.deafened = v;
                }
            }
            if is_self && let Some(call) = srv.active_call.as_mut() {
                if let Some(v) = muted {
                    call.mic_muted = v;
                }
                if let Some(v) = deafened {
                    call.deafened = v;
                }
            }
        }
        self.sync_voice_controllers();
    }

    fn project_tab_update(&mut self, payload: &Value) {
        let Ok(tabs) = serde_json::from_value::<Vec<TabInfo>>(payload.clone()) else {
            return;
        };
        let mut next_servers = Vec::with_capacity(tabs.len());
        let mut active_idx = 0usize;
        for (i, t) in tabs.into_iter().enumerate() {
            if t.active {
                active_idx = i;
            }
            let existing = self
                .ui_state
                .servers
                .iter()
                .find(|s| s.tab_id == t.id)
                .cloned();
            let mut srv = existing.unwrap_or_else(|| ServerTabState {
                tab_id: t.id.clone(),
                label: if !t.display_name.is_empty() {
                    sanitize_display_text(&t.display_name)
                } else {
                    sanitize_display_text(&t.addr)
                },
                addr: t.addr.clone(),
                nickname: t.nickname.clone(),
                ..Default::default()
            });
            srv.addr = t.addr;
            srv.nickname = t.nickname;
            srv.connected = t.connected;
            srv.unread_count = u32::try_from(t.unread).unwrap_or(u32::MAX);
            srv.has_mention = t.mentions > 0;
            next_servers.push(srv);
        }
        self.ui_state.servers = next_servers;
        if self.ui_state.servers.is_empty() {
            self.ui_state.active_server_idx = 0;
            self.ui_state.show_login = true;
        } else {
            self.ui_state.active_server_idx = active_idx.min(self.ui_state.servers.len() - 1);
        }
        self.sync_unread_tray();
    }

    fn project_update_available(&mut self, payload: &Value) {
        let obj = parse_json_payload(payload);
        let version = obj
            .get("version")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let notes = obj
            .get("release_notes")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let size = obj.get("size").and_then(Value::as_u64).unwrap_or(0);
        self.ui_state.updater.visible = true;
        self.ui_state.updater.phase = UpdaterPhase::Available;
        self.ui_state.updater.target_version = version;
        self.ui_state.updater.total_bytes = size;
        self.ui_state.updater.release_notes = notes;
        self.ui_state.updater.error_message = None;
    }

    fn project_ft_progress(&mut self, payload: &Value) {
        let Some(id) = payload.get("id").and_then(Value::as_str) else {
            return;
        };
        let done = payload.get("done").and_then(Value::as_f64).unwrap_or(0.0);
        let total = payload.get("total").and_then(Value::as_f64).unwrap_or(0.0);
        let pct = if total > 0.0 {
            Some((done / total).clamp(0.0, 1.0) as f32)
        } else {
            None
        };
        let direction = payload
            .get("direction")
            .and_then(Value::as_str)
            .unwrap_or("upload");
        if let Some(tab_id) = self.ui_state.active_server().map(|s| s.tab_id.clone()) {
            let update_att = |msg: &mut ChatMessageItem| {
                for att in &mut msg.attachments {
                    if att.id == id {
                        if direction == "download" {
                            att.download_progress = pct;
                        } else {
                            att.upload_progress = pct;
                        }
                    }
                }
            };
            if let Some(srv) = self.ui_state.active_server_mut() {
                for msg in &mut srv.messages {
                    update_att(msg);
                }
            }
            for ((tid, _), msgs) in &mut self.scoped_messages {
                if tid == &tab_id {
                    for msg in msgs {
                        update_att(msg);
                    }
                }
            }
        }
    }

    // --- Secondary event handlers (Hotkeys, Tray, Toasts, Async outcomes) ----

    fn apply_hotkey_event(&mut self, event: HotkeyEvent) {
        if let HotkeyEvent::Triggered(action) = event {
            match action.as_str() {
                "ptt_down" => self.dispatch_ui_action(UiAction::SetPttActive(true)),
                "ptt_up" => self.dispatch_ui_action(UiAction::SetPttActive(false)),
                "mute_toggle" => self.dispatch_ui_action(UiAction::ToggleMicMute),
                "deafen_toggle" => self.dispatch_ui_action(UiAction::ToggleDeafen),
                _ => {}
            }
        }
    }

    fn apply_toast_activation(&mut self, activation: NativeToastActivation) {
        if !activation.conversation.is_empty()
            && let Some(srv) = self.ui_state.active_server_mut()
        {
            srv.center_mode = CenterViewMode::DirectMessages;
            srv.composer_scope = ComposerScope::Direct;
            srv.active_dm_id = Some(activation.conversation.clone());
            self.refresh_active_server_messages();
        }
        if activation.action == "reply" && !activation.reply.trim().is_empty() {
            self.dispatch_ui_action(UiAction::SendMessage {
                channel_id: 0,
                dm_id: Some(activation.conversation),
                scope: ComposerScope::Direct,
                text: activation.reply,
                reply_to_id: None,
            });
        }
    }

    fn apply_tray_command(&mut self, event: &str, _payload: Option<&str>) {
        match event {
            "tray_disconnect" => {
                if !self.ui_state.servers.is_empty() {
                    let idx = self.ui_state.active_server_idx;
                    self.dispatch_ui_action(UiAction::CloseServerTab(idx));
                }
            }
            "tray_reconnect" => {
                if let Some(srv) = self.ui_state.active_server() {
                    let tab_id = srv.tab_id.clone();
                    let app = Arc::clone(&self.app);
                    let tx = self.event_tx.clone();
                    if !self.spawn_task(async move {
                        let res = app
                            .reconnect_tab(&tab_id, String::new(), String::new())
                            .await;
                        if !res.error.is_empty() {
                            let _ = tx
                                .send(BridgeEvent::AsyncOutcome(
                                    BridgeAsyncOutcome::MutationNotice {
                                        title: "Reconnect failed".to_owned(),
                                        result: Err(res.error),
                                    },
                                ))
                                .await;
                        }
                    }) {
                        self.push_toast(
                            "Reconnect failed",
                            "Async runtime is unavailable.",
                            ToastTone::Error,
                        );
                    }
                }
            }
            "tray_mute" => self.dispatch_ui_action(UiAction::ToggleMicMute),
            "tray_deafen" => self.dispatch_ui_action(UiAction::ToggleDeafen),
            _ => {}
        }
    }

    fn apply_async_outcome(&mut self, outcome: BridgeAsyncOutcome) {
        match outcome {
            BridgeAsyncOutcome::ConnectCompleted {
                addr,
                nickname,
                result,
            } => {
                self.ui_state.login.connecting = false;
                if result.error.is_empty() {
                    self.ui_state.login.error = None;
                    self.ui_state.login.error_category = None;
                    self.ui_state.login.tofu_prompt = None;
                    if self.ui_state.login.rules_prompt.is_none()
                        && self.ui_state.login.tofu_prompt.is_none()
                    {
                        self.ui_state.show_login = false;
                    }
                    self.pending_connect = None;
                    if !self
                        .ui_state
                        .servers
                        .iter()
                        .any(|s| s.tab_id == result.tab_id)
                    {
                        self.ui_state.servers.push(ServerTabState {
                            tab_id: result.tab_id.clone(),
                            label: sanitize_display_text(&addr),
                            addr: addr.clone(),
                            nickname: nickname.clone(),
                            connected: true,
                            ..Default::default()
                        });
                        self.ui_state.active_server_idx = self.ui_state.servers.len() - 1;
                    }
                    self.tray.set_connected(true);
                    self.play_sound_cue("connection_connected");
                    // Ensure the global chat scope key (0) is delivered after the
                    // tab is activated, closing the race where an unsolicited
                    // MSG_CHANNEL_KEY arrives before `App::activate` completes.
                    if let Some(cm) = self
                        .app
                        .tab_cm_by_id(&result.tab_id)
                        .or_else(|| self.app.cm_load())
                        && cm.scope_keys().current(0).is_none()
                    {
                        let _ = self.spawn_task(async move {
                            let snap = cm.session_snapshot();
                            if !snap.unique_id.is_empty()
                                && let Ok(id) = cm.identity()
                                && let Ok(record) = signed_e2e_key_record(&id, &snap.unique_id)
                            {
                                let _ = cm
                                    .write(MSG_KEY_PUBLISH, &KeyPublish { public_key: record })
                                    .await;
                            }
                        });
                    }
                    let _ = self.app.update_settings(|s| {
                        s.recents.retain(|r| r.addr != addr);
                        s.recents.insert(
                            0,
                            RecentServer {
                                addr,
                                nickname,
                                ..Default::default()
                            },
                        );
                        s.recents.truncate(10);
                    });
                } else if let Some(fp) = extract_presented_fingerprint(&result.error) {
                    let previous_fingerprint = self.lookup_previous_fingerprint(&addr);
                    self.ui_state.login.error = Some(result.error);
                    self.ui_state.login.tofu_prompt = Some(TofuPrompt {
                        server_addr: addr,
                        fingerprint: fp,
                        previous_fingerprint,
                        trust_status: TrustStatus::Mismatch,
                    });
                    self.ui_state.show_login = true;
                    self.play_sound_cue("connection_failed");
                } else {
                    self.pending_connect = None;
                    self.ui_state.login.error = Some(result.error.clone());
                    self.push_toast("Connection failed", &result.error, ToastTone::Error);
                    self.play_sound_cue("connection_failed");
                }
            }
            BridgeAsyncOutcome::SendMessageFailed {
                tab_id,
                send_seq,
                text,
                reply_to,
                error,
            } => {
                let Some(srv) = self
                    .ui_state
                    .servers
                    .iter_mut()
                    .find(|s| s.tab_id == tab_id)
                else {
                    return;
                };
                srv.send_error = Some(error.clone());
                if self.latest_send_seq_by_tab.get(&tab_id) == Some(&send_seq) {
                    srv.last_submitted_draft = None;
                }
                srv.restore_failed_send(text, reply_to);
                self.push_toast("Message not sent", &error, ToastTone::Error);
                self.play_sound_cue("server_error");
            }
            BridgeAsyncOutcome::SendMessageSucceeded { tab_id, send_seq } => {
                let Some(srv) = self
                    .ui_state
                    .servers
                    .iter_mut()
                    .find(|s| s.tab_id == tab_id)
                else {
                    return;
                };
                if self.latest_send_seq_by_tab.get(&tab_id) == Some(&send_seq) {
                    srv.send_error = None;
                    srv.last_submitted_draft = None;
                }
            }
            BridgeAsyncOutcome::JoinVoiceSucceeded {
                tab_id,
                channel_id,
                voice_seq,
            } => {
                if self.voice_seq_by_tab.get(&tab_id) == Some(&voice_seq)
                    && let Some(srv) = self.ui_state.servers.iter().find(|s| s.tab_id == tab_id)
                {
                    self.committed_voice
                        .insert(tab_id, (channel_id, srv.active_call.clone()));
                }
            }
            BridgeAsyncOutcome::JoinVoiceFailed {
                tab_id,
                channel_id,
                prev_voice_channel_id,
                prev_active_call,
                voice_seq,
                error,
            } => {
                if self.voice_seq_by_tab.get(&tab_id) == Some(&voice_seq)
                    && let Some(srv) = self
                        .ui_state
                        .servers
                        .iter_mut()
                        .find(|s| s.tab_id == tab_id)
                {
                    srv.voice_channel_id = prev_voice_channel_id;
                    srv.active_call = prev_active_call.clone();
                    for ch in &mut srv.channels {
                        ch.is_current_voice =
                            prev_voice_channel_id > 0 && ch.id == prev_voice_channel_id;
                    }
                    self.committed_voice
                        .insert(tab_id, (prev_voice_channel_id, prev_active_call));
                    self.sync_voice_controllers();
                }
                self.push_toast(
                    &format!("Cannot join channel #{channel_id}"),
                    &error,
                    ToastTone::Error,
                );
                self.play_sound_cue("server_error");
            }
            BridgeAsyncOutcome::RulesAcceptResult { result } => match result {
                Ok(()) => {
                    self.ui_state.login.rules_prompt = None;
                    if !self.ui_state.servers.is_empty()
                        && self.ui_state.login.tofu_prompt.is_none()
                    {
                        self.ui_state.show_login = false;
                    }
                    self.push_toast("Server rules", "Accepted server rules.", ToastTone::Success);
                }
                Err(err) => {
                    self.push_toast("Server rules", &err, ToastTone::Error);
                }
            },
            BridgeAsyncOutcome::MutationNotice { title, result } => match result {
                Ok(msg) => {
                    self.ui_state.admin_panel.status_message = Some(msg.clone());
                    self.push_toast(&title, &msg, ToastTone::Success);
                }
                Err(err) => {
                    self.ui_state.admin_panel.status_message = Some(err.clone());
                    self.push_toast(&title, &err, ToastTone::Error);
                }
            },
            BridgeAsyncOutcome::UpdateCheckCompleted { result } => match result {
                Ok(info) if info.available => {
                    self.ui_state.updater.visible = true;
                    self.ui_state.updater.phase = UpdaterPhase::Available;
                    self.ui_state.updater.target_version = info.version.clone();
                    self.ui_state.updater.total_bytes =
                        u64::try_from(info.size.max(0)).unwrap_or(0);
                    self.ui_state.updater.error_message = None;
                    self.last_update_info = Some(info);
                }
                Ok(_) => {
                    self.last_update_info = None;
                    self.ui_state.updater.phase = UpdaterPhase::Idle;
                    self.ui_state.updater.error_message = None;
                    self.push_toast("Updates", "noXa is up to date.", ToastTone::Info);
                }
                Err(err) => {
                    self.last_update_info = None;
                    self.ui_state.updater.phase = UpdaterPhase::Error;
                    self.ui_state.updater.error_message = Some(err.clone());
                    self.push_toast("Update check failed", &err, ToastTone::Error);
                }
            },
            BridgeAsyncOutcome::UpdateDownloadProgress {
                downloaded,
                total,
                speed_bps,
                phase,
            } => {
                self.ui_state.updater.phase = phase;
                self.ui_state.updater.downloaded_bytes = downloaded;
                if total > 0 {
                    self.ui_state.updater.total_bytes = total;
                    self.ui_state.updater.progress_pct =
                        ((downloaded as f64) / (total as f64)).clamp(0.0, 1.0) as f32;
                }
                self.ui_state.updater.speed_bps = speed_bps;
            }
            BridgeAsyncOutcome::UpdateDownloadCompleted { result } => match result {
                Ok(()) => {
                    self.ui_state.updater.phase = UpdaterPhase::ReadyToRestart;
                    self.ui_state.updater.progress_pct = 1.0;
                    self.ui_state.updater.error_message = None;
                    self.push_toast(
                        "Update ready",
                        "Verified update staged; restart to apply.",
                        ToastTone::Success,
                    );
                }
                Err(err) => {
                    self.ui_state.updater.phase = UpdaterPhase::Error;
                    self.ui_state.updater.error_message = Some(err.clone());
                    self.push_toast("Update download failed", &err, ToastTone::Error);
                }
            },
            BridgeAsyncOutcome::UpdateApplyFailed { error } => {
                self.ui_state.updater.phase = UpdaterPhase::Error;
                self.ui_state.updater.error_message = Some(error.clone());
                self.push_toast("Update restart failed", &error, ToastTone::Error);
            }
            BridgeAsyncOutcome::BenchmarkCompleted { summary } => {
                self.push_toast("Connection benchmark", &summary, ToastTone::Info);
            }
        }
    }

    // --- Action Dispatch (`UiAction` -> `App` / controllers / host) ----------

    /// Exhaustively dispatches every `noxa_ui::UiAction` variant from external
    /// callers (hotkeys, tray menu, tests) where local UI toggle booleans have
    /// not yet been flipped by `NoxaUiShell::render_ui`.
    pub fn dispatch_ui_action(&mut self, action: UiAction) {
        self.dispatch_action_inner(action, false);
    }

    /// Exhaustively dispatches a `noxa_ui::UiAction` emitted by
    /// `NoxaUiShell::render_ui`, where optimistic toggle booleans on `UiState`
    /// were already flipped during rendering.
    pub fn dispatch_rendered_ui_action(&mut self, action: UiAction) {
        self.dispatch_action_inner(action, true);
    }

    fn dispatch_action_inner(&mut self, action: UiAction, already_toggled: bool) {
        match action {
            // Window chrome (ADR-001)
            UiAction::WindowMinimize => {
                self.host.minimize();
            }
            UiAction::WindowToggleMaximize => {
                let maximized = self.host.toggle_maximize();
                self.ui_state.window_maximized = maximized;
            }
            UiAction::WindowClose => {
                let kept_open = self.app.request_close(false);
                if !kept_open {
                    self.host.close();
                }
            }
            UiAction::WindowStartDrag => {
                self.host.start_drag();
            }

            // Server tabs & navigation
            UiAction::SelectServerTab(idx) => {
                if let Some(srv) = self.ui_state.servers.get_mut(idx) {
                    let tab_id = srv.tab_id.clone();
                    srv.unread_count = 0;
                    srv.has_mention = false;
                    self.ui_state.active_server_idx = idx;
                    self.pending_connect = None;
                    self.ui_state.login.password.zeroize();
                    self.ui_state.login.tofu_prompt = None;
                    self.ui_state.login.rules_prompt = None;
                    self.ui_state.show_login = false;
                    self.app.set_active_tab(&tab_id);
                    self.sync_unread_tray();
                    self.sync_voice_controllers();
                }
            }
            UiAction::CloseServerTab(idx) => {
                if let Some(removed) = self.remove_server_tab(idx) {
                    let app = Arc::clone(&self.app);
                    let tab_id = removed.tab_id;
                    let _ = self.spawn_task(async move {
                        app.disconnect_tab(&tab_id).await;
                    });
                    self.sync_unread_tray();
                    self.sync_voice_controllers();
                }
            }
            UiAction::OpenAddServer => {
                self.pending_connect = None;
                self.ui_state.login.password.zeroize();
                self.ui_state.show_login = true;
                self.ui_state.login.error = None;
                self.ui_state.login.tofu_prompt = None;
            }
            UiAction::OpenNotifications => {
                self.ui_state.unread_notifications = 0;
                self.tray.clear_mentions();
                self.sync_unread_tray();
            }
            UiAction::OpenQuickSwitcher => {
                self.ui_state.dialog = DialogState::QuickSwitcher {
                    query: String::new(),
                };
            }
            UiAction::OpenUnifiedSearch => {
                self.ui_state.dialog = DialogState::UnifiedSearch;
            }
            UiAction::OpenSettings(tab) => {
                self.ui_state.settings_draft.begin_edit();
                self.ui_state.settings_draft.active_tab = tab;
                self.ui_state.dialog = DialogState::Settings;
            }
            UiAction::OpenAdminPanel(tab) => {
                self.ui_state.admin_panel.active_tab = tab;
                self.ui_state.dialog = DialogState::Admin;
            }
            UiAction::OpenUpdaterModal => {
                self.ui_state.dialog = DialogState::Updater;
            }
            UiAction::OpenAbout => {
                self.ui_state.dialog = DialogState::About;
            }
            UiAction::CloseDialog => {
                if self.ui_state.dialog == DialogState::Settings {
                    self.ui_state.settings_draft.cancel_edit();
                }
                self.ui_state.dialog = DialogState::None;
            }

            // Login, TOFU & Rules
            UiAction::ConnectSubmit {
                addr,
                nickname,
                display_name,
                password,
                remember_password: _,
                guest_mode,
            } => {
                // Zeroize raw password from LoginFormState immediately after submission.
                self.ui_state.login.password.zeroize();
                self.start_connect(
                    addr,
                    nickname,
                    display_name,
                    Zeroizing::new(password),
                    guest_mode,
                );
            }
            UiAction::SelectBookmark(idx) => {
                if let Some(bm) = self.ui_state.login.bookmarks.get(idx).cloned() {
                    self.pending_connect = None;
                    self.ui_state.login.password.zeroize();
                    self.ui_state.login.addr = bm.addr;
                    if !bm.nickname.is_empty() {
                        self.ui_state.login.nickname = bm.nickname;
                    }
                    self.ui_state.login.error = None;
                }
            }
            UiAction::SelectRecentServer(idx) => {
                if let Some(rec) = self.ui_state.login.recents.get(idx).cloned() {
                    self.pending_connect = None;
                    self.ui_state.login.password.zeroize();
                    self.ui_state.login.addr = rec.addr;
                    if !rec.nickname.is_empty() {
                        self.ui_state.login.nickname = rec.nickname;
                    }
                    self.ui_state.login.error = None;
                }
            }
            UiAction::TriggerPasskeyAuth => {
                self.pending_connect = None;
                self.ui_state.login.password.zeroize();
                self.ui_state.login.passkey_prompt =
                    Some("Waiting for passkey / security key verification...".to_owned());
            }
            UiAction::TofuAccept {
                server_addr,
                fingerprint,
            } => {
                match self
                    .app
                    .trust_server_fingerprint(&server_addr, &fingerprint)
                {
                    Ok(()) => {
                        self.ui_state.login.tofu_prompt = None;
                        self.ui_state.login.error = None;
                        self.push_toast(
                            "Certificate trusted",
                            &format!("Pinned TLS fingerprint for {server_addr}"),
                            ToastTone::Success,
                        );
                        if let Some(pending) = self.pending_connect.take()
                            && pending.addr == server_addr
                        {
                            self.start_connect(
                                pending.addr,
                                pending.nickname,
                                pending.display_name,
                                pending.password,
                                pending.guest_mode,
                            );
                        }
                    }
                    Err(err) => {
                        self.pending_connect = None;
                        self.ui_state.login.error = Some(err.clone());
                        self.push_toast("Trust failed", &err, ToastTone::Error);
                    }
                }
            }
            UiAction::TofuReject { server_addr } => {
                self.pending_connect = None;
                self.ui_state.login.password.zeroize();
                self.ui_state.login.tofu_prompt = None;
                self.ui_state.login.connecting = false;
                self.ui_state.login.error = Some(format!(
                    "Connection aborted: certificate for {server_addr} was not trusted."
                ));
            }
            UiAction::AcceptServerRules { version } => {
                let app = Arc::clone(&self.app);
                let tx = self.event_tx.clone();
                let tab_id = self
                    .ui_state
                    .active_server()
                    .map(|s| s.tab_id.clone())
                    .unwrap_or_default();
                if self.app.connected() {
                    if !self.spawn_task(async move {
                        let result = if !tab_id.is_empty() {
                            app.accept_server_rules_for_tab(&tab_id, &version).await
                        } else {
                            app.accept_server_rules(&version).await
                        };
                        let _ = tx
                            .send(BridgeEvent::AsyncOutcome(
                                BridgeAsyncOutcome::RulesAcceptResult { result },
                            ))
                            .await;
                    }) {
                        self.push_toast(
                            "Server rules",
                            "Cannot accept rules: async runtime is unavailable.",
                            ToastTone::Error,
                        );
                    }
                } else {
                    // Offline/unit-test state transition clears prompt locally.
                    self.ui_state.login.rules_prompt = None;
                    if !self.ui_state.servers.is_empty()
                        && self.ui_state.login.tofu_prompt.is_none()
                    {
                        self.ui_state.show_login = false;
                    }
                }
            }
            UiAction::DeclineServerRules => {
                self.pending_connect = None;
                self.ui_state.login.password.zeroize();
                self.ui_state.login.rules_prompt = None;
                self.ui_state.show_login = true;
                let tab_id = self
                    .ui_state
                    .active_server()
                    .map(|s| s.tab_id.clone())
                    .unwrap_or_default();
                let app = Arc::clone(&self.app);
                let _ = self.spawn_task(async move {
                    if !tab_id.is_empty() {
                        app.disconnect_tab(&tab_id).await;
                    } else {
                        app.disconnect().await;
                    }
                });
            }

            // Channels & DMs
            UiAction::SelectChannel(channel_id) => {
                if let Some(srv) = self.ui_state.active_server_mut() {
                    srv.active_channel_id = channel_id;
                    srv.center_mode = CenterViewMode::ChannelChat;
                    srv.composer_scope = ComposerScope::Channel;
                    if let Some(ch) = srv.channels.iter_mut().find(|c| c.id == channel_id) {
                        srv.unread_count = srv.unread_count.saturating_sub(ch.unread_count);
                        ch.unread_count = 0;
                        ch.mention_count = 0;
                    }
                }
                self.refresh_active_server_messages();
                self.sync_unread_tray();
            }
            UiAction::JoinVoiceChannel(channel_id) => {
                let Some(tab_id) = self.ui_state.active_server().map(|s| s.tab_id.clone()) else {
                    return;
                };
                let (prev_voice_channel_id, prev_active_call) = self
                    .committed_voice
                    .get(&tab_id)
                    .cloned()
                    .unwrap_or_else(|| {
                        if already_toggled {
                            (
                                0,
                                self.ui_state
                                    .active_server()
                                    .and_then(|s| s.active_call.clone()),
                            )
                        } else {
                            self.ui_state
                                .active_server()
                                .map(|s| (s.voice_channel_id, s.active_call.clone()))
                                .unwrap_or((0, None))
                        }
                    });
                let voice_seq = self.next_voice_seq.fetch_add(1, Ordering::Relaxed);
                self.voice_seq_by_tab.insert(tab_id.clone(), voice_seq);

                let new_call = if let Some(srv) = self.ui_state.active_server_mut() {
                    srv.voice_channel_id = channel_id;
                    let mut label = format!("Channel #{channel_id}");
                    for ch in &mut srv.channels {
                        ch.is_current_voice = ch.id == channel_id && channel_id > 0;
                        if ch.id == channel_id {
                            label = ch.name.clone();
                        }
                    }
                    if channel_id > 0 {
                        let call = srv.active_call.get_or_insert_with(ActiveCallState::default);
                        call.label = label;
                    } else {
                        srv.active_call = None;
                    }
                    srv.active_call.clone()
                } else {
                    None
                };
                self.sync_voice_controllers();
                self.play_sound_cue("own_channel_join");
                if self.app.connected() {
                    let app = Arc::clone(&self.app);
                    let tx = self.event_tx.clone();
                    let tid = tab_id.clone();
                    let prev_call_for_task = prev_active_call.clone();
                    if !self.spawn_task(async move {
                        let res = if !tid.is_empty() {
                            app.join_channel_for_tab(&tid, channel_id).await
                        } else {
                            app.join_channel(channel_id).await
                        };
                        match res {
                            Ok(()) => {
                                let _ = tx
                                    .send(BridgeEvent::AsyncOutcome(
                                        BridgeAsyncOutcome::JoinVoiceSucceeded {
                                            tab_id: tid,
                                            channel_id,
                                            voice_seq,
                                        },
                                    ))
                                    .await;
                            }
                            Err(error) => {
                                let _ = tx
                                    .send(BridgeEvent::AsyncOutcome(
                                        BridgeAsyncOutcome::JoinVoiceFailed {
                                            tab_id: tid,
                                            channel_id,
                                            prev_voice_channel_id,
                                            prev_active_call: prev_call_for_task,
                                            voice_seq,
                                            error,
                                        },
                                    ))
                                    .await;
                            }
                        }
                    }) {
                        // Roll back immediately when no Tokio runtime is available.
                        if let Some(srv) = self.ui_state.active_server_mut() {
                            srv.voice_channel_id = prev_voice_channel_id;
                            srv.active_call = prev_active_call;
                            for ch in &mut srv.channels {
                                ch.is_current_voice =
                                    prev_voice_channel_id > 0 && ch.id == prev_voice_channel_id;
                            }
                        }
                        self.sync_voice_controllers();
                        self.push_toast(
                            &format!("Cannot join channel #{channel_id}"),
                            "Async runtime is unavailable.",
                            ToastTone::Error,
                        );
                    }
                } else {
                    self.committed_voice.insert(tab_id, (channel_id, new_call));
                }
            }
            UiAction::ToggleChannelCollapse(channel_id) => {
                if !already_toggled
                    && let Some(srv) = self.ui_state.active_server_mut()
                    && let Some(ch) = srv.channels.iter_mut().find(|c| c.id == channel_id)
                {
                    ch.collapsed = !ch.collapsed;
                }
            }
            UiAction::CreateChannelPrompt => {
                self.ui_state.admin_panel.active_tab = noxa_ui::AdminTab::Roles;
                self.ui_state.dialog = DialogState::Admin;
            }
            UiAction::OpenDirectMessages => {
                if let Some(srv) = self.ui_state.active_server_mut() {
                    srv.center_mode = CenterViewMode::DirectMessages;
                    srv.composer_scope = ComposerScope::Direct;
                    if srv.active_dm_id.is_none()
                        && let Some(first) = srv.dm_conversations.first()
                    {
                        srv.active_dm_id = Some(first.id.clone());
                    }
                }
                self.refresh_active_server_messages();
            }
            UiAction::SelectDmConversation(dm_id) => {
                if let Some(srv) = self.ui_state.active_server_mut() {
                    srv.center_mode = CenterViewMode::DirectMessages;
                    srv.composer_scope = ComposerScope::Direct;
                    srv.active_dm_id = Some(dm_id.clone());
                    if let Some(dm) = srv.dm_conversations.iter_mut().find(|d| d.id == dm_id) {
                        srv.unread_count = srv.unread_count.saturating_sub(dm.unread_count);
                        dm.unread_count = 0;
                    }
                }
                self.refresh_active_server_messages();
                self.toasts.clear(&dm_id);
                self.sync_unread_tray();
            }
            UiAction::StartNewDm => {
                self.ui_state.dialog = DialogState::QuickSwitcher {
                    query: String::new(),
                };
            }
            UiAction::ToggleDetailsPanel => {
                if !already_toggled && let Some(srv) = self.ui_state.active_server_mut() {
                    srv.details_open = !srv.details_open;
                }
            }

            // Voice & Stage controls
            UiAction::ToggleMicMute => {
                let mut now_muted = false;
                let mut now_deafened = false;
                let mut tab_id = String::new();
                if let Some(srv) = self.ui_state.active_server_mut() {
                    tab_id = srv.tab_id.clone();
                    let existed = srv.active_call.is_some();
                    let call = srv.active_call.get_or_insert_with(ActiveCallState::default);
                    if !already_toggled || !existed {
                        call.mic_muted = !call.mic_muted;
                    }
                    now_muted = call.mic_muted;
                    now_deafened = call.deafened;
                    if let Some(me) = srv.members.iter_mut().find(|m| m.is_self) {
                        me.muted = now_muted;
                    }
                }
                self.app.set_muted(now_muted);
                if let Some(cm) = self.tab_or_active_cm(&tab_id) {
                    let _ = self.spawn_task(async move {
                        let _ = set_audio_state(&cm, now_muted, now_deafened).await;
                    });
                }
                self.sync_voice_controllers();
                self.play_sound_cue(if now_muted { "mute_on" } else { "mute_off" });
            }
            UiAction::ToggleDeafen => {
                let mut now_deafened = false;
                let mut now_muted = false;
                let mut tab_id = String::new();
                if let Some(srv) = self.ui_state.active_server_mut() {
                    tab_id = srv.tab_id.clone();
                    let existed = srv.active_call.is_some();
                    let call = srv.active_call.get_or_insert_with(ActiveCallState::default);
                    if !already_toggled || !existed {
                        call.deafened = !call.deafened;
                    }
                    now_deafened = call.deafened;
                    if now_deafened {
                        call.mic_muted = true;
                    }
                    now_muted = call.mic_muted;
                    if let Some(me) = srv.members.iter_mut().find(|m| m.is_self) {
                        me.deafened = now_deafened;
                        if now_deafened {
                            me.muted = true;
                        }
                    }
                }
                if now_deafened {
                    self.app.set_muted(true);
                    // Stop any in-progress local audio cues immediately when deafened.
                    // shortcut: headless host has no native WebRTC audio output device, wire receive-track playback mute when native audio output backend is attached
                    self.audio_playback.stop_all();
                }
                if let Some(cm) = self.tab_or_active_cm(&tab_id) {
                    let _ = self.spawn_task(async move {
                        let _ = set_audio_state(&cm, now_muted, now_deafened).await;
                    });
                }
                self.sync_voice_controllers();
                self.play_sound_cue_force(if now_deafened {
                    "deafen_on"
                } else {
                    "deafen_off"
                });
            }
            UiAction::SetPttActive(active) => {
                if let Some(srv) = self.ui_state.active_server_mut() {
                    if let Some(call) = srv.active_call.as_mut() {
                        call.ptt_active = active;
                    }
                    if let Some(me) = srv.members.iter_mut().find(|m| m.is_self) {
                        me.speaking = active;
                    }
                }
                self.app.set_ptt(active);
                self.sync_voice_controllers();
                self.play_sound_cue(if active { "ptt_start" } else { "ptt_stop" });
            }
            UiAction::ToggleCamera => {
                if !already_toggled
                    && let Some(srv) = self.ui_state.active_server_mut()
                    && let Some(call) = srv.active_call.as_mut()
                {
                    call.camera_on = !call.camera_on;
                }
            }
            UiAction::ToggleScreenShare => {
                let mut now_sharing = false;
                let mut tab_id = String::new();
                if let Some(srv) = self.ui_state.active_server_mut()
                    && let Some(call) = srv.active_call.as_mut()
                {
                    tab_id = srv.tab_id.clone();
                    if !already_toggled {
                        call.screen_sharing = !call.screen_sharing;
                    }
                    now_sharing = call.screen_sharing;
                }
                if now_sharing {
                    if self.active_capture_lease.is_none()
                        && let Ok(lease) = self.display_power.acquire()
                    {
                        self.active_capture_lease = Some((tab_id.clone(), lease));
                    }
                } else {
                    self.release_capture_lease_for_tab(&tab_id);
                }
                if let Some(cm) = self.tab_or_active_cm(&tab_id) {
                    let _ = self.spawn_task(async move {
                        let _ = set_screen_share(&cm, now_sharing).await;
                    });
                }
            }
            UiAction::ToggleLowBandwidth => {
                let mut low = false;
                let mut tab_id = String::new();
                if let Some(srv) = self.ui_state.active_server_mut()
                    && let Some(call) = srv.active_call.as_mut()
                {
                    tab_id = srv.tab_id.clone();
                    if !already_toggled {
                        call.low_bandwidth = !call.low_bandwidth;
                    }
                    low = call.low_bandwidth;
                }
                if let Some(cm) = self.tab_or_active_cm(&tab_id) {
                    let q = if low { "low" } else { "auto" };
                    let _ = self.spawn_task(async move {
                        let _ = set_video_quality(&cm, q).await;
                    });
                }
            }
            UiAction::DisconnectVoice => {
                let tab_id = if let Some(srv) = self.ui_state.active_server_mut() {
                    let tid = srv.tab_id.clone();
                    srv.voice_channel_id = 0;
                    srv.active_call = None;
                    for ch in &mut srv.channels {
                        ch.is_current_voice = false;
                    }
                    if let Some(me) = srv.members.iter_mut().find(|m| m.is_self) {
                        me.voice_channel_id = 0;
                        me.speaking = false;
                    }
                    Some(tid)
                } else {
                    None
                };
                if let Some(ref tid) = tab_id {
                    self.release_capture_lease_for_tab(tid);
                    self.record_committed_voice(tid, 0, None);
                }
                self.sync_voice_controllers();
                self.play_sound_cue("own_channel_leave");
                if self.app.connected() {
                    let app = Arc::clone(&self.app);
                    let tid = tab_id.unwrap_or_default();
                    let _ = self.spawn_task(async move {
                        if !tid.is_empty() {
                            let _ = app.join_channel_for_tab(&tid, 0).await;
                        } else {
                            let _ = app.join_channel(0).await;
                        }
                    });
                }
            }
            UiAction::OpenVoiceDiagnostics => {
                self.ui_state.settings_draft.begin_edit();
                self.ui_state.settings_draft.active_tab = SettingsTab::NetworkDiagnostics;
                self.ui_state.dialog = DialogState::Settings;
            }
            UiAction::AcceptPrivateCall(call_id) => {
                if let Some(srv) = self.ui_state.active_server_mut()
                    && let Some(call) = srv.active_call.as_mut()
                    && call.call_id == call_id
                {
                    call.incoming_ringing = false;
                }
                self.sync_voice_controllers();
            }
            UiAction::DeclinePrivateCall(call_id) => {
                if let Some(srv) = self.ui_state.active_server_mut()
                    && srv
                        .active_call
                        .as_ref()
                        .is_some_and(|c| c.call_id == call_id)
                {
                    srv.active_call = None;
                }
                self.sync_voice_controllers();
            }
            UiAction::SetStageLayout(layout) => {
                if let Some(srv) = self.ui_state.active_server_mut() {
                    srv.stage_layout = layout;
                }
            }
            UiAction::ToggleStageFullscreen => {
                if !already_toggled && let Some(srv) = self.ui_state.active_server_mut() {
                    srv.stage_fullscreen = !srv.stage_fullscreen;
                }
            }
            UiAction::FocusVideoTile(tile_id) => {
                if let Some(srv) = self.ui_state.active_server_mut() {
                    for tile in &mut srv.video_tiles {
                        tile.focused = tile.id == tile_id;
                    }
                }
            }
            UiAction::SetVideoTileQuality { tile_id, quality } => {
                let mut tab_id = String::new();
                if let Some(srv) = self.ui_state.active_server_mut() {
                    tab_id = srv.tab_id.clone();
                    if let Some(tile) = srv.video_tiles.iter_mut().find(|t| t.id == tile_id) {
                        tile.quality = quality;
                    }
                }
                if let Some(cm) = self.tab_or_active_cm(&tab_id) {
                    let q = match quality {
                        StreamQuality::Auto => "auto",
                        StreamQuality::High1080p60 => "high",
                        StreamQuality::Medium720p60 => "medium",
                        StreamQuality::Low480p30 | StreamQuality::LowBandwidth => "low",
                    };
                    let _ = self.spawn_task(async move {
                        let _ = set_video_quality(&cm, q).await;
                    });
                }
            }
            UiAction::SelectStageAudioSource(tile_id) => {
                if let Some(srv) = self.ui_state.active_server_mut() {
                    for tile in &mut srv.video_tiles {
                        tile.audio_source = tile.id == tile_id;
                    }
                }
            }
            UiAction::VerifyCallSafetyNumber => {
                if let Some(srv) = self.ui_state.active_server_mut()
                    && let Some(call) = srv.active_call.as_mut()
                {
                    call.e2ee_verified = true;
                }
                self.push_toast(
                    "Safety number verified",
                    "Peer call encryption key marked verified.",
                    ToastTone::Success,
                );
            }

            // Chat & messages
            UiAction::SendMessage {
                channel_id,
                dm_id,
                scope,
                text,
                reply_to_id,
            } => {
                let trimmed = text.trim();
                if trimmed.is_empty() {
                    return;
                }
                let mut scope_changed = false;
                let (tab_id, reply_preview) = if let Some(srv) = self.ui_state.active_server_mut() {
                    if scope == ComposerScope::Server && srv.composer_scope != ComposerScope::Server
                    {
                        srv.composer_scope = ComposerScope::Server;
                        scope_changed = true;
                    }
                    let taken_reply =
                        srv.last_submitted_draft
                            .take()
                            .and_then(|(_, r)| r)
                            .or_else(|| {
                                reply_to_id.and_then(|rid| {
                                    srv.messages.iter().find(|m| m.id == rid).map(|m| {
                                        ReplyPreview {
                                            message_id: m.id,
                                            author_name: m.author_name.clone(),
                                            excerpt: m.text.chars().take(120).collect(),
                                        }
                                    })
                                })
                            });
                    (srv.tab_id.clone(), taken_reply)
                } else {
                    (String::new(), None)
                };
                if scope_changed {
                    self.refresh_active_server_messages();
                }

                let send_seq = self.next_send_seq.fetch_add(1, Ordering::Relaxed);
                if !tab_id.is_empty() {
                    self.latest_send_seq_by_tab.insert(tab_id.clone(), send_seq);
                }

                let (wire_scope, target) = match scope {
                    ComposerScope::Server => ("global", String::new()),
                    ComposerScope::Direct => {
                        let peer = dm_id
                            .or_else(|| {
                                self.ui_state
                                    .active_server()
                                    .and_then(|s| s.active_dm())
                                    .map(|d| {
                                        if !d.peer_uid.is_empty() {
                                            d.peer_uid.clone()
                                        } else {
                                            d.id.clone()
                                        }
                                    })
                            })
                            .unwrap_or_default();
                        ("direct", peer)
                    }
                    ComposerScope::Channel => {
                        let ch = if channel_id > 0 {
                            channel_id
                        } else {
                            self.ui_state
                                .active_server()
                                .map_or(0, |s| s.active_channel_id)
                        };
                        if ch > 0 {
                            ("channel", ch.to_string())
                        } else {
                            ("global", String::new())
                        }
                    }
                };

                let app = Arc::clone(&self.app);
                let tx = self.event_tx.clone();
                let body = text.clone();
                let reply_i64 = reply_to_id.and_then(|v| i64::try_from(v).ok()).unwrap_or(0);
                let scope_str = wire_scope.to_owned();
                let tab_for_task = tab_id.clone();
                let reply_for_task = reply_preview.clone();
                if !self.spawn_task(async move {
                    let res = if !tab_for_task.is_empty() {
                        app.send_chat_reply_for_tab(
                            &tab_for_task,
                            &scope_str,
                            &target,
                            &body,
                            reply_i64,
                        )
                        .await
                    } else {
                        app.send_chat_reply(&scope_str, &target, &body, reply_i64)
                            .await
                    };
                    match res {
                        Ok(()) => {
                            let _ = tx
                                .send(BridgeEvent::AsyncOutcome(
                                    BridgeAsyncOutcome::SendMessageSucceeded {
                                        tab_id: tab_for_task,
                                        send_seq,
                                    },
                                ))
                                .await;
                        }
                        Err(error) => {
                            let _ = tx
                                .send(BridgeEvent::AsyncOutcome(
                                    BridgeAsyncOutcome::SendMessageFailed {
                                        tab_id: tab_for_task,
                                        send_seq,
                                        text: body,
                                        reply_to: reply_for_task,
                                        error,
                                    },
                                ))
                                .await;
                        }
                    }
                }) {
                    let err = "Cannot send message: async runtime is unavailable.".to_owned();
                    if let Some(srv) = self
                        .ui_state
                        .servers
                        .iter_mut()
                        .find(|s| s.tab_id == tab_id)
                    {
                        srv.send_error = Some(err.clone());
                        srv.restore_failed_send(text, reply_preview);
                    }
                    self.push_toast("Message not sent", &err, ToastTone::Error);
                }
            }
            UiAction::CopyMessageText(msg_id) => {
                if let Some(srv) = self.ui_state.active_server()
                    && let Some(msg) = srv.messages.iter().find(|m| m.id == msg_id)
                {
                    self.clipboard_last_copied = Some(msg.text.clone());
                }
            }
            UiAction::ReplyToMessage(msg_id) => {
                if let Some(srv) = self.ui_state.active_server_mut()
                    && let Some(msg) = srv.messages.iter().find(|m| m.id == msg_id).cloned()
                {
                    srv.reply_to = Some(ReplyPreview {
                        message_id: msg.id,
                        author_name: msg.author_name,
                        excerpt: msg.text.chars().take(120).collect(),
                    });
                }
            }
            UiAction::ToggleReaction { message_id, emoji } => {
                let tab_id = self
                    .ui_state
                    .active_server()
                    .map(|s| s.tab_id.clone())
                    .unwrap_or_default();
                if !tab_id.is_empty() {
                    self.mutate_tab_message(&tab_id, message_id, |msg| {
                        if let Some(chip) = msg.reactions.iter_mut().find(|r| r.emoji == emoji) {
                            if chip.reacted_by_self {
                                chip.reacted_by_self = false;
                                chip.count = chip.count.saturating_sub(1);
                            } else {
                                chip.reacted_by_self = true;
                                chip.count = chip.count.saturating_add(1);
                            }
                        } else {
                            msg.reactions.push(ReactionChip {
                                emoji: emoji.clone(),
                                count: 1,
                                reacted_by_self: true,
                            });
                        }
                        msg.reactions.retain(|r| r.count > 0);
                    });
                }
                if self.app.connected()
                    && let Ok(id_i64) = i64::try_from(message_id)
                {
                    let app = Arc::clone(&self.app);
                    let _ = self.spawn_task(async move {
                        if !tab_id.is_empty() {
                            let _ = app.chat_react_for_tab(&tab_id, id_i64, &emoji).await;
                        } else {
                            let _ = app.chat_react(id_i64, &emoji).await;
                        }
                    });
                }
            }
            UiAction::OpenThread(msg_id) => {
                self.push_toast(
                    "Thread",
                    &format!("Opened discussion thread for message #{msg_id}"),
                    ToastTone::Info,
                );
            }
            UiAction::TogglePinMessage(msg_id) => {
                let mut now_pinned = true;
                let (tab_id, channel_id) = self
                    .ui_state
                    .active_server()
                    .map(|s| (s.tab_id.clone(), s.active_channel_id))
                    .unwrap_or_default();
                if !tab_id.is_empty() {
                    self.mutate_tab_message(&tab_id, msg_id, |msg| {
                        msg.pinned = !msg.pinned;
                        now_pinned = msg.pinned;
                    });
                }
                if self.app.connected()
                    && let Ok(id_i64) = i64::try_from(msg_id)
                {
                    let app = Arc::clone(&self.app);
                    let _ = self.spawn_task(async move {
                        if !tab_id.is_empty() {
                            let _ = app
                                .chat_pin_message_for_tab(&tab_id, channel_id, id_i64, now_pinned)
                                .await;
                        } else {
                            let _ = app.chat_pin_message(channel_id, id_i64, now_pinned).await;
                        }
                    });
                }
            }
            UiAction::ToggleSaveMessage(msg_id) => {
                if let Some(tab_id) = self.ui_state.active_server().map(|s| s.tab_id.clone()) {
                    self.mutate_tab_message(&tab_id, msg_id, |msg| {
                        msg.saved = !msg.saved;
                    });
                }
            }
            UiAction::VotePoll { poll_id, option_id } => {
                if let (Ok(msg_id), Ok(choice)) = (poll_id.parse::<i64>(), option_id.parse::<i64>())
                    && let Some(tab_id) = self.ui_state.active_server().map(|s| s.tab_id.clone())
                    && self.app.connected()
                {
                    let app = Arc::clone(&self.app);
                    let _ = self.spawn_task(async move {
                        let _ = app
                            .poll_for_tab(
                                &tab_id,
                                PollRequest {
                                    message_id: msg_id,
                                    action: "vote".to_owned(),
                                    choices: vec![choice],
                                },
                            )
                            .await;
                    });
                }
            }
            UiAction::OpenAttachment(att_id) => {
                self.push_toast(
                    "Attachment",
                    &format!("Requested attachment {att_id}"),
                    ToastTone::Info,
                );
            }
            UiAction::TriggerAttachFiles => {
                self.push_toast(
                    "Attach files",
                    "File picker requires a native desktop file dialog backend.",
                    ToastTone::Info,
                );
            }
            UiAction::TriggerVoiceNote => {
                self.push_toast(
                    "Voice note",
                    "Voice-note recording requires a live audio capture device.",
                    ToastTone::Info,
                );
            }
            UiAction::OpenCreatePoll => {
                self.push_toast("Create poll", "Poll composer opened.", ToastTone::Info);
            }
            UiAction::OpenEmojiPicker => {
                self.push_toast("Emoji", "Emoji picker opened.", ToastTone::Info);
            }
            UiAction::OpenLinkUrl(raw_url) => match external_url(&raw_url) {
                Some(validated) => {
                    if let Err(err) = self.host.open_external_url(&validated) {
                        self.push_toast("Open link failed", &err, ToastTone::Error);
                    }
                }
                None => {
                    self.push_toast(
                        "Blocked unsafe URL",
                        "Only http:// and https:// URLs may be opened externally.",
                        ToastTone::Warn,
                    );
                }
            },
            UiAction::JumpToSearchHit {
                channel_id,
                message_id: _,
            } => {
                self.ui_state.dialog = DialogState::None;
                if let Some(srv) = self.ui_state.active_server_mut() {
                    srv.active_channel_id = channel_id;
                    srv.center_mode = CenterViewMode::ChannelChat;
                    srv.composer_scope = ComposerScope::Channel;
                }
                self.refresh_active_server_messages();
            }

            // Settings
            UiAction::ApplyTheme(theme_id) => {
                self.ui_state.settings_draft.settings.theme = theme_id.as_str().to_owned();
                self.ui_state.settings_draft.dirty = true;
            }
            UiAction::SaveSettings(boxed) => {
                let next = *boxed;
                match self.app.update_settings(|s| {
                    *s = next.clone();
                }) {
                    Ok(saved) => {
                        *self
                            .settings_snapshot
                            .lock()
                            .unwrap_or_else(|e| e.into_inner()) = saved.clone();
                        self.hotkeys.apply_settings_hotkeys(&saved);
                        let _ = self.app.set_window_opacity(saved.window_opacity);
                        let _ = self.app.set_always_on_top(saved.always_on_top);
                        self.ui_state.settings_draft.settings = saved.clone();
                        self.ui_state.settings_draft.speech_locale =
                            SpeechLocale::from_code(&saved.speech_language);
                        self.ui_state.settings_draft.commit_edit();
                        self.ui_state.settings_draft.save_status = Some("Saved".to_owned());
                        self.sync_voice_controllers();
                        self.push_toast("Settings", "Settings saved.", ToastTone::Success);
                    }
                    Err(err) => {
                        let committed = self.app.get_settings();
                        self.ui_state.settings_draft.settings = committed.clone();
                        self.ui_state.settings_draft.speech_locale =
                            SpeechLocale::from_code(&committed.speech_language);
                        self.ui_state.settings_draft.dirty = false;
                        self.ui_state.settings_draft.save_status = Some(err.clone());
                        self.push_toast("Settings error", &err, ToastTone::Error);
                    }
                }
            }
            UiAction::ResetSettingsDefaults => {
                let defaults = default_settings();
                self.dispatch_ui_action(UiAction::SaveSettings(Box::new(defaults)));
            }
            UiAction::RunConnectionBenchmark => {
                let sec = self.app.connection_security();
                let _ = self.event_tx.try_send(BridgeEvent::AsyncOutcome(
                    BridgeAsyncOutcome::BenchmarkCompleted {
                        summary: format!("Transport security: {sec}"),
                    },
                ));
            }
            UiAction::ExportIdentity => {
                // Never silently write an unprotected plaintext identity key file
                // when the UI promises an encrypted backup.
                self.push_toast(
                    "Identity export unavailable",
                    "Encrypted identity export requires choosing a destination path and passphrase via a native file dialog.",
                    ToastTone::Error,
                );
            }
            UiAction::RevokeDevice(_device_id) => {
                // Do not fake local revocation or mutate linked_devices until
                // App exposes signed device-revocation requests.
                self.push_toast(
                    "Device revocation unavailable",
                    "Linked-device revocation is not yet wired to the client E2EE backend.",
                    ToastTone::Error,
                );
            }

            // Admin
            UiAction::SaveRolePermissions {
                role_id,
                capabilities,
            } => {
                if let Some(role) = self
                    .ui_state
                    .admin_panel
                    .roles
                    .iter_mut()
                    .find(|r| r.id == role_id)
                {
                    role.capabilities = capabilities.clone();
                }
                if self.app.connected()
                    && let Ok(parsed_id) = role_id.parse::<i64>()
                {
                    let caps: Vec<Capability> = capabilities
                        .into_iter()
                        .filter_map(|(name, enabled)| enabled.then_some(Capability::from(name)))
                        .collect();
                    let change = RoleChange {
                        kind: RoleChangeKind::ROLE_UPDATE,
                        role_id: parsed_id,
                        role: Role {
                            id: parsed_id,
                            permissions: caps,
                            ..Default::default()
                        },
                        ..Default::default()
                    };
                    let tab_id = self
                        .ui_state
                        .active_server()
                        .map(|s| s.tab_id.clone())
                        .unwrap_or_default();
                    let app = Arc::clone(&self.app);
                    let tx = self.event_tx.clone();
                    let _ = self.spawn_task(async move {
                        let result = if !tab_id.is_empty() {
                            app.role_change_for_tab(&tab_id, &change).await
                        } else {
                            app.role_change(&change).await
                        }
                        .map(|_| "Role permissions updated".to_owned());
                        let _ = tx
                            .send(BridgeEvent::AsyncOutcome(
                                BridgeAsyncOutcome::MutationNotice {
                                    title: "Roles".to_owned(),
                                    result,
                                },
                            ))
                            .await;
                    });
                }
            }
            UiAction::RevokeBan(ban_id) => {
                self.ui_state.admin_panel.bans.retain(|b| b.id != ban_id);
                if self.app.connected()
                    && let Ok(parsed_id) = ban_id.parse::<i64>()
                    && let Some(tab_id) = self.ui_state.active_server().map(|s| s.tab_id.clone())
                {
                    let app = Arc::clone(&self.app);
                    let tx = self.event_tx.clone();
                    let _ = self.spawn_task(async move {
                        let result = app
                            .remove_role_ban_for_tab(&tab_id, parsed_id)
                            .await
                            .map(|_| format!("Revoked ban #{parsed_id}"));
                        let _ = tx
                            .send(BridgeEvent::AsyncOutcome(
                                BridgeAsyncOutcome::MutationNotice {
                                    title: "Moderation".to_owned(),
                                    result,
                                },
                            ))
                            .await;
                    });
                }
            }
            UiAction::CreateWebhook { name } => {
                let channel_id = self
                    .ui_state
                    .active_server()
                    .map_or(1, |s| s.active_channel_id.max(1));
                if self.app.connected()
                    && let Some(tab_id) = self.ui_state.active_server().map(|s| s.tab_id.clone())
                {
                    let app = Arc::clone(&self.app);
                    let tx = self.event_tx.clone();
                    let _ = self.spawn_task(async move {
                        let result = app
                            .webhook_for_tab(
                                &tab_id,
                                WebhookRequest {
                                    action: "create".to_owned(),
                                    channel_id,
                                    id: 0,
                                    name: name.clone(),
                                },
                            )
                            .await
                            .map(|_| format!("Created webhook {name}"));
                        let _ = tx
                            .send(BridgeEvent::AsyncOutcome(
                                BridgeAsyncOutcome::MutationNotice {
                                    title: "Webhooks".to_owned(),
                                    result,
                                },
                            ))
                            .await;
                    });
                }
            }
            UiAction::RegenerateChannelInvite {
                channel_id,
                access_kind,
            } => {
                if self.app.connected()
                    && let Some(tab_id) = self.ui_state.active_server().map(|s| s.tab_id.clone())
                {
                    let app = Arc::clone(&self.app);
                    let tx = self.event_tx.clone();
                    let _ = self.spawn_task(async move {
                        let result = app
                            .channel_invite_for_tab(
                                &tab_id,
                                ChannelInviteRequest {
                                    action: "create".to_owned(),
                                    channel_id,
                                    access: access_kind,
                                    token: String::new(),
                                },
                            )
                            .await
                            .map(|res| format!("Invite token ready: {}", res.token));
                        let _ = tx
                            .send(BridgeEvent::AsyncOutcome(
                                BridgeAsyncOutcome::MutationNotice {
                                    title: "Channel invite".to_owned(),
                                    result,
                                },
                            ))
                            .await;
                    });
                }
            }
            UiAction::RevokeChannelInvite { channel_id } => {
                self.ui_state.admin_panel.invite_url.clear();
                if self.app.connected()
                    && let Some(tab_id) = self.ui_state.active_server().map(|s| s.tab_id.clone())
                {
                    let app = Arc::clone(&self.app);
                    let tx = self.event_tx.clone();
                    let _ = self.spawn_task(async move {
                        let result = app
                            .channel_invite_for_tab(
                                &tab_id,
                                ChannelInviteRequest {
                                    action: "revoke".to_owned(),
                                    channel_id,
                                    access: String::new(),
                                    token: String::new(),
                                },
                            )
                            .await
                            .map(|_| "Channel invite revoked".to_owned());
                        let _ = tx
                            .send(BridgeEvent::AsyncOutcome(
                                BridgeAsyncOutcome::MutationNotice {
                                    title: "Channel invite".to_owned(),
                                    result,
                                },
                            ))
                            .await;
                    });
                }
            }

            // Updater
            UiAction::CheckForUpdates => {
                if let Some(updater) = self.updater.clone() {
                    self.ui_state.updater.phase = UpdaterPhase::Checking;
                    self.ui_state.updater.error_message = None;
                    let tx = self.event_tx.clone();
                    if !self.spawn_task(async move {
                        let cancel = CancelToken::new();
                        let result = updater
                            .check_for_update(&cancel)
                            .await
                            .map_err(|e| e.to_string());
                        let _ = tx
                            .send(BridgeEvent::AsyncOutcome(
                                BridgeAsyncOutcome::UpdateCheckCompleted { result },
                            ))
                            .await;
                    }) {
                        self.ui_state.updater.phase = UpdaterPhase::Error;
                        let err = "Cannot check for updates: async runtime is unavailable.";
                        self.ui_state.updater.error_message = Some(err.to_owned());
                        self.push_toast("Update check failed", err, ToastTone::Error);
                    }
                } else {
                    self.ui_state.updater.phase = UpdaterPhase::Idle;
                    self.push_toast(
                        "Updates",
                        "Auto-updater is not configured for this build.",
                        ToastTone::Info,
                    );
                }
            }
            UiAction::StartUpdateDownload => {
                let Some(updater) = self.updater.clone() else {
                    let err = "Auto-updater is not configured for this build.";
                    self.ui_state.updater.phase = UpdaterPhase::Error;
                    self.ui_state.updater.error_message = Some(err.to_owned());
                    self.push_toast("Update download failed", err, ToastTone::Error);
                    return;
                };
                let Some(info) = self
                    .last_update_info
                    .clone()
                    .filter(|i| i.available && !i.url.is_empty())
                else {
                    let err = "No verified update metadata is loaded; run Check for Updates first.";
                    self.ui_state.updater.phase = UpdaterPhase::Error;
                    self.ui_state.updater.error_message = Some(err.to_owned());
                    self.push_toast("Update download failed", err, ToastTone::Error);
                    return;
                };
                self.ui_state.updater.phase = UpdaterPhase::Downloading;
                self.ui_state.updater.error_message = None;
                self.ui_state.updater.downloaded_bytes = 0;
                self.ui_state.updater.progress_pct = 0.0;
                let tx = self.event_tx.clone();
                if !self.spawn_task(async move {
                    let progress_tx = tx.clone();
                    let updater_for_phase = Arc::clone(&updater);
                    let res = updater
                        .download_and_apply(&info, move |progress| {
                            let phase = match updater_for_phase.phase() {
                                UpdatePhase::Verifying | UpdatePhase::Installing => {
                                    UpdaterPhase::Verifying
                                }
                                UpdatePhase::Ready => UpdaterPhase::ReadyToRestart,
                                _ => UpdaterPhase::Downloading,
                            };
                            let speed_bps = if progress.bytes_per_second.is_finite()
                                && progress.bytes_per_second > 0.0
                            {
                                progress.bytes_per_second.round() as u64
                            } else {
                                0
                            };
                            let _ = progress_tx.try_send(BridgeEvent::AsyncOutcome(
                                BridgeAsyncOutcome::UpdateDownloadProgress {
                                    downloaded: u64::try_from(progress.downloaded_bytes.max(0))
                                        .unwrap_or(0),
                                    total: u64::try_from(progress.total_bytes.max(0)).unwrap_or(0),
                                    speed_bps,
                                    phase,
                                },
                            ));
                        })
                        .await
                        .map_err(|e| e.to_string());
                    let _ = tx
                        .send(BridgeEvent::AsyncOutcome(
                            BridgeAsyncOutcome::UpdateDownloadCompleted { result: res },
                        ))
                        .await;
                }) {
                    let err = "Cannot download update: async runtime is unavailable.";
                    self.ui_state.updater.phase = UpdaterPhase::Error;
                    self.ui_state.updater.error_message = Some(err.to_owned());
                    self.push_toast("Update download failed", err, ToastTone::Error);
                }
            }
            UiAction::RestartToApplyUpdate => {
                let Some(updater) = self.updater.clone() else {
                    let err = "Auto-updater is not configured for this build.";
                    self.ui_state.updater.phase = UpdaterPhase::Error;
                    self.ui_state.updater.error_message = Some(err.to_owned());
                    self.push_toast("Update restart failed", err, ToastTone::Error);
                    return;
                };
                if updater.recovery().pending().is_none() || updater.phase() != UpdatePhase::Ready {
                    let err = "No staged update is ready to apply; download an update first.";
                    self.ui_state.updater.phase = UpdaterPhase::Error;
                    self.ui_state.updater.error_message = Some(err.to_owned());
                    self.push_toast("Update restart failed", err, ToastTone::Error);
                    return;
                }
                let reconnect = Arc::clone(&self.reconnect_coordinator);
                let hooks = BridgeRestartHooks {
                    app: Arc::clone(&self.app),
                };
                let tx = self.event_tx.clone();
                if !self.spawn_task(async move {
                    if let Err(err) = updater.apply_and_restart(&reconnect, &hooks).await {
                        let _ = tx
                            .send(BridgeEvent::AsyncOutcome(
                                BridgeAsyncOutcome::UpdateApplyFailed {
                                    error: err.to_string(),
                                },
                            ))
                            .await;
                    }
                }) {
                    let err = "Cannot apply update: async runtime is unavailable.";
                    self.ui_state.updater.phase = UpdaterPhase::Error;
                    self.ui_state.updater.error_message = Some(err.to_owned());
                    self.push_toast("Update restart failed", err, ToastTone::Error);
                }
            }
            UiAction::DismissUpdater => {
                self.ui_state.updater.visible = false;
                if self.ui_state.dialog == DialogState::Updater {
                    self.ui_state.dialog = DialogState::None;
                }
            }

            // Dialogs & toasts
            UiAction::ConfirmDialogResult {
                id: _,
                confirmed: _,
            } => {
                self.ui_state.dialog = DialogState::None;
            }
            UiAction::DismissToast(id) => {
                self.ui_state.toasts.retain(|t| t.id != id);
            }
        }
    }

    // --- Internal helpers ----------------------------------------------------

    fn start_connect(
        &mut self,
        addr: String,
        nickname: String,
        display_name: String,
        password: Zeroizing<String>,
        guest_mode: bool,
    ) {
        self.ui_state.login.connecting = true;
        self.ui_state.login.error = None;
        self.ui_state.login.tofu_prompt = None;
        self.pending_connect = Some(PendingConnectContext {
            addr: addr.clone(),
            nickname: nickname.clone(),
            display_name: display_name.clone(),
            password: password.clone(),
            guest_mode,
        });

        let app = Arc::clone(&self.app);
        let tx = self.event_tx.clone();
        if !self.spawn_task(async move {
            let result = if guest_mode {
                app.connect_guest_bookmark_tab_with_id("", &addr, &nickname)
                    .await
            } else {
                app.connect_named_bookmark_tab_with_id(
                    "",
                    &addr,
                    &nickname,
                    &display_name,
                    password.as_str(),
                    "",
                )
                .await
            };
            let _ = tx
                .send(BridgeEvent::AsyncOutcome(
                    BridgeAsyncOutcome::ConnectCompleted {
                        addr,
                        nickname,
                        result,
                    },
                ))
                .await;
        }) {
            self.ui_state.login.connecting = false;
            self.pending_connect = None;
            let err = "Cannot connect: async runtime is unavailable.".to_owned();
            self.ui_state.login.error = Some(err.clone());
            self.push_toast("Connection failed", &err, ToastTone::Error);
        }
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

    fn tab_or_active_cm(&self, tab_id: &str) -> Option<Arc<noxa_client::ConnManager>> {
        if !tab_id.is_empty() {
            self.app.tab_cm_by_id(tab_id).or_else(|| self.app.cm_load())
        } else {
            self.app.cm_load()
        }
    }

    fn remove_server_tab(&mut self, idx: usize) -> Option<ServerTabState> {
        if idx >= self.ui_state.servers.len() {
            return None;
        }
        let removed = self.ui_state.servers.remove(idx);
        self.scoped_messages
            .retain(|(tid, _), _| tid != &removed.tab_id);
        self.committed_voice.remove(&removed.tab_id);
        self.voice_seq_by_tab.remove(&removed.tab_id);
        self.latest_send_seq_by_tab.remove(&removed.tab_id);
        self.release_capture_lease_for_tab(&removed.tab_id);

        if self.ui_state.servers.is_empty() {
            self.ui_state.active_server_idx = 0;
            self.ui_state.show_login = true;
            self.tray.set_connected(false);
        } else if idx < self.ui_state.active_server_idx {
            self.ui_state.active_server_idx -= 1;
        } else if self.ui_state.active_server_idx >= self.ui_state.servers.len() {
            self.ui_state.active_server_idx = self.ui_state.servers.len() - 1;
        }
        if let Some(active) = self.ui_state.active_server() {
            self.app.set_active_tab(&active.tab_id);
        }
        Some(removed)
    }

    fn release_capture_lease_for_tab(&mut self, tab_id: &str) {
        if self
            .active_capture_lease
            .as_ref()
            .is_some_and(|(owner, _)| owner == tab_id)
            && let Some((_, lease)) = self.active_capture_lease.take()
        {
            let _ = self.display_power.release(&lease);
        }
    }

    fn record_committed_voice(
        &mut self,
        tab_id: &str,
        voice_channel_id: i64,
        active_call: Option<ActiveCallState>,
    ) {
        let seq = self.next_voice_seq.fetch_add(1, Ordering::Relaxed);
        self.voice_seq_by_tab.insert(tab_id.to_owned(), seq);
        self.committed_voice
            .insert(tab_id.to_owned(), (voice_channel_id, active_call));
    }

    fn refresh_active_server_messages(&mut self) {
        let Some((tab_id, scope)) = self
            .ui_state
            .active_server()
            .and_then(|srv| current_view_scope(srv).map(|sc| (srv.tab_id.clone(), sc)))
        else {
            if let Some(srv) = self.ui_state.active_server_mut() {
                srv.messages.clear();
            }
            return;
        };
        let cached = self
            .scoped_messages
            .get(&(tab_id, scope))
            .cloned()
            .unwrap_or_default();
        if let Some(srv) = self.ui_state.active_server_mut() {
            srv.messages = cached;
        }
    }

    fn mutate_tab_message<F>(&mut self, tab_id: &str, msg_id: u64, mut f: F)
    where
        F: FnMut(&mut ChatMessageItem),
    {
        if let Some(srv) = self
            .ui_state
            .servers
            .iter_mut()
            .find(|s| s.tab_id == tab_id)
            && let Some(m) = srv.messages.iter_mut().find(|m| m.id == msg_id)
        {
            f(m);
        }
        for ((tid, _), msgs) in &mut self.scoped_messages {
            if tid == tab_id
                && let Some(m) = msgs.iter_mut().find(|m| m.id == msg_id)
            {
                f(m);
            }
        }
    }

    fn delete_tab_message(&mut self, tab_id: &str, msg_id: u64) {
        if let Some(srv) = self
            .ui_state
            .servers
            .iter_mut()
            .find(|s| s.tab_id == tab_id)
        {
            srv.messages.retain(|m| m.id != msg_id);
        }
        for ((tid, _), msgs) in &mut self.scoped_messages {
            if tid == tab_id {
                msgs.retain(|m| m.id != msg_id);
            }
        }
    }

    fn lookup_previous_fingerprint(&self, addr: &str) -> Option<String> {
        let ks = self.known_servers.as_ref()?;
        let canonical = normalize_server_addr(addr).ok()?;
        ks.servers().get(&canonical).cloned()
    }

    fn ensure_active_server_mut(&mut self) -> &mut ServerTabState {
        if self.ui_state.servers.is_empty() {
            let tab_id = self
                .app
                .list_tabs()
                .into_iter()
                .find(|t| t.active)
                .map(|t| t.id)
                .unwrap_or_else(|| "tab-1".to_owned());
            let label = if !self.ui_state.login.addr.is_empty() {
                sanitize_display_text(&self.ui_state.login.addr)
            } else {
                "noXa".to_owned()
            };
            self.ui_state.servers.push(ServerTabState {
                tab_id,
                label,
                addr: self.ui_state.login.addr.clone(),
                nickname: self.ui_state.login.nickname.clone(),
                connected: true,
                ..Default::default()
            });
            self.ui_state.active_server_idx = 0;
        }
        let idx = self
            .ui_state
            .active_server_idx
            .min(self.ui_state.servers.len() - 1);
        &mut self.ui_state.servers[idx]
    }

    fn push_toast(&mut self, title: &str, body: &str, tone: ToastTone) {
        let id = self.next_toast_id.fetch_add(1, Ordering::Relaxed);
        self.ui_state.push_toast(id, title, body, tone);
    }

    fn maybe_show_native_toast(
        &self,
        conversation: &str,
        title: &str,
        body: &str,
        replyable: bool,
    ) {
        if !self.toasts.available() {
            return;
        }
        let seq = self.next_native_toast_seq.fetch_add(1, Ordering::Relaxed);
        let token = generate_toast_token(seq);
        let req = NativeToastRequest {
            token,
            conversation: conversation.to_owned(),
            title: title.to_owned(),
            body: body.to_owned(),
            replyable,
            placeholder: if replyable {
                "Reply...".to_owned()
            } else {
                String::new()
            },
            reply_label: if replyable {
                "Send".to_owned()
            } else {
                String::new()
            },
            read_label: "Mark read".to_owned(),
        };
        let _ = self.toasts.show(&req, Instant::now());
    }

    fn play_sound_cue(&self, key: &str) {
        if self
            .ui_state
            .active_server()
            .and_then(|s| s.active_call.as_ref())
            .is_some_and(|c| c.deafened)
        {
            return;
        }
        self.play_sound_cue_force(key);
    }

    fn play_sound_cue_force(&self, key: &str) {
        let settings = self.app.get_settings();
        if !settings.play_sounds {
            return;
        }
        if let Some(cue) = self.audio_cues.resolve_sound(key) {
            let vol = (settings.sound_volume.clamp(0, 200) as f32) / 100.0;
            let _ = self.audio_playback.play_cue(&cue, cue.gain * vol);
        }
    }

    fn sync_unread_tray(&self) {
        let total: u32 = self
            .ui_state
            .servers
            .iter()
            .map(|s| s.unread_count)
            .fold(0u32, u32::saturating_add);
        let clamped = i32::try_from(total).unwrap_or(i32::MAX);
        self.tray.set_unread(clamped);
    }

    fn sync_voice_controllers(&self) {
        let (connected, in_channel, speaking, muted, deafened, speakers, channel_name) =
            if let Some(srv) = self.ui_state.active_server() {
                let in_ch = srv.voice_channel_id > 0 || srv.active_call.is_some();
                let muted = srv.active_call.as_ref().is_some_and(|c| c.mic_muted);
                let deafened = srv.active_call.as_ref().is_some_and(|c| c.deafened);
                let self_speaking = srv.members.iter().any(|m| m.is_self && m.speaking)
                    || srv.active_call.as_ref().is_some_and(|c| c.ptt_active);
                let channel_name = srv
                    .active_call
                    .as_ref()
                    .map(|c| c.label.clone())
                    .unwrap_or_default();
                let speakers: Vec<GamingOverlaySpeaker> = srv
                    .members
                    .iter()
                    .filter(|m| {
                        m.speaking
                            || (srv.voice_channel_id > 0
                                && m.voice_channel_id == srv.voice_channel_id)
                    })
                    .map(|m| GamingOverlaySpeaker {
                        id: m.unique_id.clone(),
                        name: m.nickname.clone(),
                        speaking: m.speaking,
                        muted: m.muted,
                        ..Default::default()
                    })
                    .collect();
                (
                    srv.connected,
                    in_ch,
                    self_speaking,
                    muted,
                    deafened,
                    speakers,
                    channel_name,
                )
            } else {
                (false, false, false, false, false, Vec::new(), String::new())
            };

        self.tray.set_connected(connected);
        self.tray
            .set_voice_state(speaking, muted, deafened, in_channel);

        let settings = self.app.get_settings();
        let snap = GamingOverlaySnapshot {
            active: in_channel,
            title: channel_name,
            speakers,
            ..Default::default()
        };
        let _ = self.gaming_overlay.update(snap, &settings);
    }
}

/// Checks whether `addr` already has a pinned certificate in `known_servers`.
pub fn known_server_status(
    known_servers: &KnownServers,
    addr: &str,
    fingerprint: &str,
) -> Result<TrustStatus, String> {
    known_servers
        .verify(addr, fingerprint)
        .map_err(|e| e.to_string())
}

// --- Pure Helpers ------------------------------------------------------------

fn parse_json_payload(payload: &Value) -> Value {
    match payload {
        Value::String(s) => serde_json::from_str::<Value>(s).unwrap_or_else(|_| payload.clone()),
        other => other.clone(),
    }
}

fn extract_message_text(payload: &Value) -> String {
    match payload {
        Value::String(s) => s.clone(),
        Value::Object(map) => map
            .get("message")
            .or_else(|| map.get("error"))
            .and_then(Value::as_str)
            .unwrap_or("unknown error")
            .to_owned(),
        other => other.to_string(),
    }
}

fn current_view_scope(srv: &ServerTabState) -> Option<ChatScope> {
    match srv.center_mode {
        CenterViewMode::DirectMessages => srv
            .active_dm_id
            .as_ref()
            .map(|id| ChatScope::Dm(id.clone())),
        CenterViewMode::ChannelChat | CenterViewMode::ChannelFiles | CenterViewMode::Stage => {
            if srv.composer_scope == ComposerScope::Server {
                Some(ChatScope::Channel(0))
            } else {
                Some(ChatScope::Channel(srv.active_channel_id))
            }
        }
    }
}

fn redact_deep_link_target(raw: &str) -> String {
    if let Ok(parsed) = parse_protocol_url(raw) {
        return parsed.server_addr;
    }
    raw.split(['#', '?']).next().unwrap_or("").to_owned()
}

fn extract_presented_fingerprint(error: &str) -> Option<String> {
    if !error
        .to_ascii_lowercase()
        .contains("tls fingerprint mismatch")
    {
        return None;
    }
    let marker = "(presented: ";
    let start = error.find(marker)? + marker.len();
    let rest = &error[start..];
    let end = rest.find(')')?;
    let fp = rest[..end].trim();
    normalize_fingerprint(fp).ok()
}

fn json_u64(v: Option<&Value>) -> u64 {
    match v {
        Some(Value::Number(n)) => n.as_u64().unwrap_or(0),
        Some(Value::String(s)) => s.parse::<u64>().unwrap_or(0),
        _ => 0,
    }
}

fn presence_from_str(status: &str) -> PresenceStatus {
    match status.to_ascii_lowercase().as_str() {
        "away" => PresenceStatus::Away,
        "busy" | "dnd" => PresenceStatus::Busy,
        "offline" | "invisible" => PresenceStatus::Offline,
        _ => PresenceStatus::Online,
    }
}

fn initials_of(name: &str) -> String {
    let mut out = String::new();
    for word in name.split_whitespace().take(2) {
        if let Some(ch) = word.chars().next() {
            for upper in ch.to_uppercase() {
                out.push(upper);
            }
        }
    }
    if out.is_empty() { "?".to_owned() } else { out }
}

fn generate_toast_token(seq: u64) -> String {
    use std::collections::hash_map::RandomState;
    use std::hash::BuildHasher as _;
    let h1 = RandomState::new().hash_one((seq, std::process::id(), 1u8));
    let h2 = RandomState::new().hash_one((seq, std::process::id(), 2u8));
    format!("{h1:016x}{h2:016x}")
}

fn shorten_uid(uid: &str) -> String {
    let mut chars = uid.chars();
    let prefix: String = chars.by_ref().take(12).collect();
    if chars.next().is_some() {
        format!("{prefix}…")
    } else {
        prefix
    }
}
