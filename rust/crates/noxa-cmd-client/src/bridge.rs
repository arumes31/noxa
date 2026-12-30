//! Bidirectional bridge between `noxa-client::App` (plus desktop controllers
//! and `noxa-client-updater`) and `noxa-ui::NoxaUiShell` / `UiState` / `UiAction`.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Instant;

use noxa_authorization::{Capability, ChannelChangeKind, Role, RoleChange, RoleChangeKind};
use noxa_client::app::chat_attachments::split_file_ref;
use noxa_client::app::{App, AppConfig, ConnectTabResult, DesktopHooks, TabInfo};
use noxa_client::desktop::{
    BalloonNotifier, CaptureBoost, CpuSampler, DesktopIntegrationBackend, DisplayCapturePower,
    GamingOverlayController, GamingOverlaySnapshot, GamingOverlaySpeaker, HotkeyEvent,
    HotkeyManager, NativeCaptureBackend, NativeToastActivation, NativeToastManager,
    NativeToastRequest, NoopDesktopIntegrationBackend, NoopTaskbarBackend, Source, TaskbarBackend,
    TrayBackend, TrayController, TrayIconKey, TrayMenuState, UnsupportedDisplayCapturePower,
    UnsupportedGamingOverlayBackend, UnsupportedHotkeyBackend, UnsupportedNativeCaptureBackend,
    UnsupportedToastBackend,
};
use noxa_client::e2ee::{
    DECRYPT_FAILED_TEXT, DmEntry, DmPeer, MISSING_KEY_TEXT, open_scope, signed_e2e_key_record,
    unseal_channel_key,
};
use noxa_client::login_passwords::{LoginPasswordStore, LoginPasswords};
use noxa_client::ratchet::{
    RATCHET_PROTOCOL, RatchetRecord, new_client_msg_id, ratchet_body_text, ratchet_semantic_key,
};
use noxa_client::runtime::{EventSink, set_audio_state, set_screen_share, set_video_quality};
use noxa_client::security::external_url::external_url;
use noxa_client::security::srv::canonical_server_destination;
use noxa_client::settings::{RecentServer, Settings, is_in_dnd_quiet_hours};
use noxa_client::tofu::{KnownServers, TrustStatus, normalize_fingerprint};
use noxa_client_updater::{
    CancelToken, ReconnectCoordinator, RestartHooks, UpdateInfo, UpdatePhase, UpdaterEngine,
};
use noxa_netproto::{
    AuditLogResponse, BanListResponse, ChannelInviteRequest, ChannelInviteResult, ChannelKey,
    ChatBroadcast, ChatHistoryEntry, ChatHistoryResponse, ChatKeyBundle, ConversationMessage,
    ConversationRequest, ConversationResult, DeviceInfo, KeyPublish, MSG_KEY_PUBLISH,
    MemberVoiceSet, PollRequest, RoleChannelChange, RoleState, WebhookRequest, WebhookResult,
};
use noxa_ui::{
    ActiveCallState, AdminRoleEntry, AdminTab, AttachmentItem, AuditLogEntry, BanEntry,
    CallConnectionPhase, CenterViewMode, ChannelKind, ChannelTreeItem, ChatMessageItem,
    ComposerScope, ConfirmDialogState, ConnectSplashState, ConnectionOverlayState, DialogState,
    DmConversationItem, E2eeBadgeState, LinkedDeviceEntry, MemberEntry, NotificationEntry,
    NoxaUiShell, PresenceStatus, ReactionChip, ReplyPreview, RulesPrompt, ScreenShareSourceItem,
    ServerTabState, SettingsDraft, SettingsTab, SpeechLocale, StreamQuality, Theme, ToastTone,
    TofuPrompt, UiAction, UiState, UpdaterPhase, WebhookEntry, sanitize_display_text,
};
use serde::Deserialize;
use serde_json::Value;
use tokio::sync::mpsc;
use zeroize::{Zeroize as _, Zeroizing};

use crate::audio_cues::{AudioCueResolver, AudioPlaybackBackend, NullAudioPlayback};
use crate::cli::parse_protocol_url;
use crate::e2ee_hooks::{DmDecryptOutcome, HostE2eeHooks, HostRatchetHook};
use crate::host::DesktopWindowHost;

/// High-bit namespace base for locally decrypted Olm ratchet messages so their
/// UI IDs never collide with positive 63-bit server channel message IDs.
pub const LOCAL_RATCHET_MSG_ID_BASE: u64 = 1u64 << 63;

/// Disjoint high-bit namespace base for persisted `.vcxdm` DM history messages
/// so their UI IDs never collide with server IDs or live Olm ratchet IDs.
const LOCAL_DM_HISTORY_MSG_ID_BASE: u64 = LOCAL_RATCHET_MSG_ID_BASE | (1u64 << 62);

/// 62-bit sequence mask shared by `LOCAL_RATCHET_MSG_ID_BASE` and
/// `LOCAL_DM_HISTORY_MSG_ID_BASE`.
const LOCAL_MSG_ID_SEQ_MASK: u64 = (1u64 << 62) - 1;

/// Bounded capacity of the bridge event queue (`App`, desktop controllers, and
/// async worker completions) and maximum events drained per frame.
pub const BRIDGE_EVENT_CHANNEL_CAPACITY: usize = 4096;

/// Locally decrypted Olm Double Ratchet event delivered over the dedicated
/// lossless in-process channel from [`HostE2eeHooks`] to [`ClientUiBridge`].
#[derive(Debug)]
pub struct LocalRatchetBridgeEvent {
    pub tab_id: String,
    pub record: Box<RatchetRecord>,
    pub is_new: bool,
}

/// Events queued from `noxa-client`, desktop controllers, and async worker tasks
/// into [`ClientUiBridge`].
pub enum BridgeEvent {
    /// Raw event emitted by `noxa-client::App` / `ConnManager` via `EventSink`,
    /// tagged with the originating `tab_id` captured at emit time.
    AppEvent {
        origin_tab_id: Option<String>,
        name: String,
        payload: Value,
    },
    /// Global hotkey event from [`HotkeyManager`].
    Hotkey(HotkeyEvent),
    /// Native OS toast notification activation from [`NativeToastManager`].
    ToastActivation(NativeToastActivation),
    /// System tray menu command from [`BridgeTrayBackend`].
    TrayCommand {
        event: String,
        payload: Option<String>,
    },
    /// Locally decrypted Olm Double Ratchet record emitted directly from
    /// [`HostE2eeHooks`] over the trusted in-process channel (never from
    /// untrusted server `MSG_EVENT` frames).
    LocalRatchetMessage {
        tab_id: String,
        record: Box<RatchetRecord>,
        is_new: bool,
    },
    /// Completion of an async action dispatched by [`ClientUiBridge`].
    AsyncOutcome(BridgeAsyncOutcome),
}

impl fmt::Debug for BridgeEvent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AppEvent {
                origin_tab_id,
                name,
                ..
            } => f
                .debug_struct("AppEvent")
                .field("origin_tab_id", origin_tab_id)
                .field("name", name)
                .finish_non_exhaustive(),
            Self::Hotkey(ev) => f.debug_tuple("Hotkey").field(ev).finish(),
            Self::ToastActivation(act) => f.debug_tuple("ToastActivation").field(act).finish(),
            Self::TrayCommand { event, payload } => f
                .debug_struct("TrayCommand")
                .field("event", event)
                .field("payload", payload)
                .finish(),
            Self::LocalRatchetMessage {
                tab_id,
                record,
                is_new,
            } => f
                .debug_struct("LocalRatchetMessage")
                .field("tab_id", tab_id)
                .field("key", &record.key)
                .field("is_new", is_new)
                .finish_non_exhaustive(),
            Self::AsyncOutcome(out) => f.debug_tuple("AsyncOutcome").field(out).finish(),
        }
    }
}

/// Async task completions routed back onto the UI thread.
#[derive(Debug)]
pub enum BridgeAsyncOutcome {
    ConnectCompleted {
        attempt_id: u64,
        reconnect_tab_id: Option<String>,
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
        tab_id: String,
        version: String,
        result: Result<(), String>,
    },
    RoleStateLoaded {
        tab_id: String,
        result: Result<RoleState, String>,
    },
    RoleUpdateCompleted {
        tab_id: String,
        role_id: String,
        updated_role: Role,
        previous_capabilities: Vec<(String, bool)>,
        result: Result<i64, String>,
    },
    MutationNotice {
        title: String,
        result: Result<String, String>,
    },
    UpdateCheckCompleted {
        seq: u64,
        result: Result<UpdateInfo, String>,
        quiet: bool,
    },
    UpdateDownloadProgress {
        downloaded: u64,
        total: u64,
        speed_bps: u64,
        phase: UpdaterPhase,
    },
    UpdatePhaseChanged {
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
    DevicesLoaded {
        tab_id: String,
        result: Result<Vec<DeviceInfo>, String>,
    },
    DeviceRevokeCompleted {
        tab_id: String,
        device_id: String,
        result: Result<(), String>,
    },
    IdentityExportCompleted {
        result: Result<PathBuf, String>,
    },
    MultiDeviceDmDecrypted {
        tab_id: String,
        payload: Value,
        result: Result<String, String>,
    },
    ChannelHistoryLoaded {
        tab_id: String,
        channel_id: i64,
        before_id: i64,
        result: Result<ChatHistoryResponse, String>,
    },
    LocalDmHistoryLoaded {
        tab_id: String,
        result: Result<Vec<(DmPeer, Vec<DmEntry>)>, String>,
    },
    ConversationsLoaded {
        tab_id: String,
        result: Result<ConversationResult, String>,
    },
    ConversationHistoryLoaded {
        tab_id: String,
        conversation_id: String,
        result: Result<ConversationResult, String>,
    },
    ScreenShareSourcesLoaded {
        scan_gen: u64,
        sources: Vec<ScreenShareSourceItem>,
        error: Option<String>,
    },
    ReconnectTimerFired {
        tab_id: String,
        attempt: u32,
    },
    BansLoaded {
        tab_id: String,
        result: Result<BanListResponse, String>,
    },
    AuditLogLoaded {
        tab_id: String,
        result: Result<AuditLogResponse, String>,
    },
    WebhooksLoaded {
        tab_id: String,
        channel_id: i64,
        result: Result<WebhookResult, String>,
    },
    ChannelInviteLoaded {
        tab_id: String,
        channel_id: i64,
        notify_on_success: bool,
        result: Result<ChannelInviteResult, String>,
    },
    WebhookRevoked {
        tab_id: String,
        hook_id: String,
        result: Result<String, String>,
    },
    ChannelDeleted {
        tab_id: String,
        new_revision: Option<i64>,
        result: Result<String, String>,
    },
}

#[derive(Debug, Clone)]
enum PendingConfirmAction {
    KickFromServer {
        tab_id: String,
        client_id: String,
        nickname: String,
    },
    DeleteChannel {
        tab_id: String,
        channel_id: i64,
        channel_name: String,
    },
    DeleteMessage {
        tab_id: String,
        msg_id: i64,
    },
}

/// `noxa_client::runtime::EventSink` forwarding every `App` / `ConnManager` event
/// into the bridge's bounded `mpsc` queue, capturing originating tab identity,
/// waking any attached `egui::Context` repaint loop, and flagging queue overflows
/// for authoritative UI resync.
pub struct BridgeEventSink {
    tx: mpsc::Sender<BridgeEvent>,
    overflowed: Arc<AtomicBool>,
    app: Mutex<Weak<App>>,
    repaint_ctx: Arc<Mutex<Option<egui::Context>>>,
}

impl BridgeEventSink {
    #[must_use]
    pub fn new(tx: mpsc::Sender<BridgeEvent>) -> Self {
        Self::with_overflow_flag(tx, Arc::new(AtomicBool::new(false)))
    }

    #[must_use]
    pub fn with_overflow_flag(tx: mpsc::Sender<BridgeEvent>, overflowed: Arc<AtomicBool>) -> Self {
        Self::with_overflow_and_waker(tx, overflowed, Arc::new(Mutex::new(None)))
    }

    #[must_use]
    pub fn with_overflow_and_waker(
        tx: mpsc::Sender<BridgeEvent>,
        overflowed: Arc<AtomicBool>,
        repaint_ctx: Arc<Mutex<Option<egui::Context>>>,
    ) -> Self {
        Self {
            tx,
            overflowed,
            app: Mutex::new(Weak::new()),
            repaint_ctx,
        }
    }

    /// Binds `app` so [`EventSink::emit`] captures the active tab's identity at
    /// emit time even when an event payload does not carry `tab_id`.
    pub fn bind_app(&self, app: &Arc<App>) {
        *self.app.lock().unwrap_or_else(|e| e.into_inner()) = Arc::downgrade(app);
    }

    /// Returns the shared overflow indicator flag set whenever `try_send`
    /// encounters a full bounded queue.
    #[must_use]
    pub fn overflow_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.overflowed)
    }

    fn resolve_origin_tab_id(&self, payload: &Value) -> Option<String> {
        if let Some(tid) = extract_payload_tab_id(payload) {
            return Some(tid);
        }
        let app = self
            .app
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .upgrade()?;
        if let Some(cm) = app.cm_load() {
            let tid = cm.tab_id();
            if !tid.is_empty() {
                return Some(tid.to_owned());
            }
        }
        app.list_tabs().into_iter().find(|t| t.active).map(|t| t.id)
    }
}

impl EventSink for BridgeEventSink {
    fn emit(&self, name: &str, payload: Value) {
        let origin_tab_id = self.resolve_origin_tab_id(&payload);
        match self.tx.try_send(BridgeEvent::AppEvent {
            origin_tab_id,
            name: name.to_owned(),
            payload,
        }) {
            Ok(()) => wake_repaint(&self.repaint_ctx),
            Err(mpsc::error::TrySendError::Closed(_)) => {}
            Err(mpsc::error::TrySendError::Full(_)) => {
                self.overflowed.store(true, Ordering::Release);
                wake_repaint(&self.repaint_ctx);
            }
        }
    }
}

fn wake_repaint(repaint_ctx: &Mutex<Option<egui::Context>>) {
    if let Some(ctx) = repaint_ctx
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
    {
        ctx.request_repaint();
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
/// [`DesktopWindowHost`], [`ClientUiBridge`], and an optional native OS tray
/// delegate (such as `Win32TrayBackend` on Windows).
pub struct BridgeTrayBackend {
    host: Arc<dyn DesktopWindowHost>,
    tx: mpsc::Sender<BridgeEvent>,
    delegate: Option<Arc<dyn TrayBackend>>,
    state: Mutex<TraySnapshot>,
}

impl BridgeTrayBackend {
    #[must_use]
    pub fn new(host: Arc<dyn DesktopWindowHost>, tx: mpsc::Sender<BridgeEvent>) -> Arc<Self> {
        Self::with_delegate(host, tx, None)
    }

    #[must_use]
    pub fn with_delegate(
        host: Arc<dyn DesktopWindowHost>,
        tx: mpsc::Sender<BridgeEvent>,
        delegate: Option<Arc<dyn TrayBackend>>,
    ) -> Arc<Self> {
        Arc::new(Self {
            host,
            tx,
            delegate,
            state: Mutex::new(TraySnapshot::default()),
        })
    }

    #[must_use]
    pub fn snapshot(&self) -> TraySnapshot {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Reports whether a live native OS tray backend delegate is attached.
    #[must_use]
    pub fn has_os_tray_delegate(&self) -> bool {
        self.delegate.is_some()
    }
}

impl TrayBackend for BridgeTrayBackend {
    fn set_icon(&self, key: TrayIconKey, icon_bytes: &[u8]) {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .icon_key = Some(key);
        if let Some(ref delegate) = self.delegate {
            delegate.set_icon(key, icon_bytes);
        }
    }

    fn set_title(&self, title: &str) {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).title = title.to_owned();
        if let Some(ref delegate) = self.delegate {
            delegate.set_title(title);
        }
    }

    fn set_tooltip(&self, tooltip: &str) {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).tooltip = tooltip.to_owned();
        if let Some(ref delegate) = self.delegate {
            delegate.set_tooltip(tooltip);
        }
    }

    fn update_menu(&self, menu: &TrayMenuState) {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).menu = Some(menu.clone());
        if let Some(ref delegate) = self.delegate {
            delegate.update_menu(menu);
        }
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

/// Factory constructing a native OS [`TrayBackend`] wired to the bridge's
/// tray callbacks (show/hide window + command emission).
pub type OsTrayBackendFactory =
    Box<dyn FnOnce(noxa_client_win32::Win32TrayCallbacks) -> Option<Arc<dyn TrayBackend>>>;

/// Optional dependency overrides for constructing a [`ClientUiBridge`].
pub struct BridgeConfig {
    pub app_config: AppConfig,
    pub host: Arc<dyn DesktopWindowHost>,
    pub audio_cues: AudioCueResolver,
    pub audio_playback: Arc<dyn AudioPlaybackBackend>,
    pub updater: Option<Arc<UpdaterEngine>>,
    pub update_restored: bool,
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
    pub priority_boost: Option<Arc<CaptureBoost>>,
    pub cpu_sampler: Option<Arc<CpuSampler>>,
    pub balloon_notifier: Option<Arc<BalloonNotifier>>,
    pub login_password_store: Option<LoginPasswordStore>,
    pub native_capture_backend: Option<Arc<dyn NativeCaptureBackend>>,
    pub e2ee_hooks: Option<Arc<HostE2eeHooks>>,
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
            priority_boost: None,
            cpu_sampler: None,
            balloon_notifier: None,
            login_password_store: None,
            native_capture_backend: None,
            e2ee_hooks: None,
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
    desktop_integration: Arc<dyn DesktopIntegrationBackend>,
    priority_boost: Arc<CaptureBoost>,
    cpu_sampler: Arc<CpuSampler>,
    balloon_notifier: Arc<BalloonNotifier>,
    login_password_store: Option<LoginPasswordStore>,
    native_capture: Arc<dyn NativeCaptureBackend>,
    audio_cues: AudioCueResolver,
    audio_playback: Arc<dyn AudioPlaybackBackend>,
    updater: Option<Arc<UpdaterEngine>>,
    update_restored: bool,
    reconnect_coordinator: Arc<ReconnectCoordinator>,
    last_update_info: Option<UpdateInfo>,
    startup_update_checked: bool,
    quiet_update_check_in_flight: bool,
    update_check_seq: u64,
    auto_install_download_active: bool,
    periodic_update_hours: Option<i32>,
    next_periodic_update_check: Option<std::time::Instant>,
    settings_snapshot: Arc<Mutex<Settings>>,
    e2ee_hooks: Option<Arc<HostE2eeHooks>>,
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
    latest_send_seq_by_tab: HashMap<String, u64>,
    voice_seq_by_tab: HashMap<String, u64>,
    committed_voice: HashMap<String, (i64, Option<ActiveCallState>)>,
    pre_deafen_muted: HashMap<String, bool>,
    tab_muted_fallback: HashMap<String, (bool, bool)>,
    scoped_messages: HashMap<(String, ChatScope), Vec<ChatMessageItem>>,
    channel_history_loaded: HashSet<(String, i64)>,
    channel_history_in_flight: HashSet<(String, i64)>,
    dm_history_loaded_tabs: HashSet<String>,
    conversations_loaded_tabs: HashSet<String>,
    conversation_history_loaded: HashSet<(String, String)>,
    replaying_tabs: HashSet<String>,
    seen_ratchet_keys: HashMap<String, HashSet<String>>,
    ratchet_msg_lookup: HashMap<(String, String), (ChatScope, u64)>,
    pending_ratchet_changes: HashMap<(String, String), Vec<RatchetRecord>>,
    client_id_to_uid: HashMap<String, HashMap<String, String>>,
    toast_origins: HashMap<String, (String, String)>,
    toast_origin_order: VecDeque<String>,
    closed_tab_ids: HashSet<String>,
    closed_tab_order: VecDeque<String>,
    rules_prompt_tab_id: Option<String>,
    role_policy_revision: HashMap<String, i64>,
    server_roles_by_tab: HashMap<String, HashMap<i64, Role>>,
    admin_roles_tab_id: Option<String>,
    admin_panel_tab_id: Option<String>,
    webhooks_channel_id: i64,
    webhook_channel_by_id: HashMap<String, i64>,
    invite_url_cache: HashMap<(String, i64), String>,
    reconnect_attempt_by_tab: HashMap<String, u32>,
    reconnect_tasks_by_tab: HashMap<String, tokio::task::JoinHandle<()>>,
    reconnect_disabled_tabs: HashSet<String>,
    in_flight_reconnect_creds: HashMap<String, PendingReconnectTofu>,
    pending_reconnect_tofu: Option<PendingReconnectTofu>,
    shutdown_jitter_by_tab: HashMap<String, u64>,
    pending_confirm: Option<(String, PendingConfirmAction)>,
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
        for (_, handle) in self.reconnect_tasks_by_tab.drain() {
            handle.abort();
        }
        if let Some((_, lease)) = self.active_capture_lease.take() {
            let _ = self.display_power.release(&lease);
            self.priority_boost.set("capture", false);
        }
        self.pending_connect = None;
        self.pending_reconnect_tofu = None;
        self.in_flight_reconnect_creds.clear();
        self.ui_state.login.password.zeroize();
        self.ui_state.login.server_password.zeroize();
        self.ui_state.settings_draft.export_passphrase.zeroize();
        if let Some(ref hooks) = self.e2ee_hooks {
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

        let hk_tx = event_tx.clone();
        let hk_repaint = Arc::clone(&repaint_ctx);
        let hk_backend = cfg
            .hotkeys_backend
            .take()
            .unwrap_or_else(|| Arc::new(UnsupportedHotkeyBackend));
        let hotkeys = HotkeyManager::new(
            hk_backend,
            Arc::new(move |ev| {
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
        let priority_boost = cfg
            .priority_boost
            .take()
            .unwrap_or_else(|| Arc::new(CaptureBoost::noop()));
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
        let desktop_hooks = BridgeDesktopHooks::new(
            Arc::clone(&cfg.host),
            Arc::clone(&tray),
            Arc::clone(&hotkeys),
            Arc::clone(&settings_snapshot),
        );

        cfg.app_config.event_sink = Some(Arc::clone(&event_sink) as Arc<dyn EventSink>);
        cfg.app_config.desktop_hooks = desktop_hooks;

        let app = App::with_config(cfg.app_config);
        event_sink.bind_app(&app);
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
            hotkeys,
            toasts,
            gaming_overlay,
            display_power,
            desktop_integration,
            priority_boost,
            cpu_sampler,
            balloon_notifier,
            login_password_store,
            native_capture,
            audio_cues: cfg.audio_cues,
            audio_playback: cfg.audio_playback,
            updater: cfg.updater,
            update_restored: cfg.update_restored,
            reconnect_coordinator: Arc::new(ReconnectCoordinator::new(None, false)),
            last_update_info: None,
            startup_update_checked: false,
            quiet_update_check_in_flight: false,
            update_check_seq: 0,
            auto_install_download_active: false,
            periodic_update_hours: None,
            next_periodic_update_check: None,
            settings_snapshot,
            e2ee_hooks,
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
            latest_send_seq_by_tab: HashMap::new(),
            voice_seq_by_tab: HashMap::new(),
            committed_voice: HashMap::new(),
            pre_deafen_muted: HashMap::new(),
            tab_muted_fallback: HashMap::new(),
            scoped_messages: HashMap::new(),
            channel_history_loaded: HashSet::new(),
            channel_history_in_flight: HashSet::new(),
            dm_history_loaded_tabs: HashSet::new(),
            conversations_loaded_tabs: HashSet::new(),
            conversation_history_loaded: HashSet::new(),
            replaying_tabs: HashSet::new(),
            seen_ratchet_keys: HashMap::new(),
            ratchet_msg_lookup: HashMap::new(),
            pending_ratchet_changes: HashMap::new(),
            client_id_to_uid: HashMap::new(),
            toast_origins: HashMap::new(),
            toast_origin_order: VecDeque::new(),
            closed_tab_ids: HashSet::new(),
            closed_tab_order: VecDeque::new(),
            rules_prompt_tab_id: None,
            role_policy_revision: HashMap::new(),
            server_roles_by_tab: HashMap::new(),
            admin_roles_tab_id: None,
            admin_panel_tab_id: None,
            webhooks_channel_id: 0,
            webhook_channel_by_id: HashMap::new(),
            invite_url_cache: HashMap::new(),
            reconnect_attempt_by_tab: HashMap::new(),
            reconnect_tasks_by_tab: HashMap::new(),
            reconnect_disabled_tabs: HashSet::new(),
            in_flight_reconnect_creds: HashMap::new(),
            pending_reconnect_tofu: None,
            shutdown_jitter_by_tab: HashMap::new(),
            pending_confirm: None,
            pending_connect: None,
            active_capture_lease: None,
            clipboard_last_copied: None,
            in_flight_tasks: Vec::new(),
        };
        let initial_addr = bridge.ui_state.login.addr.clone();
        let initial_nick = bridge.ui_state.login.nickname.clone();
        if !initial_addr.is_empty() {
            bridge.sync_saved_password_hint(&initial_addr, &initial_nick);
        }
        if bridge.update_restored {
            bridge.push_toast(
                "Update rolled back",
                "Previous version was restored after the update failed to start cleanly.",
                ToastTone::Warn,
            );
        }
        bridge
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
    pub fn desktop_integration(&self) -> &Arc<dyn DesktopIntegrationBackend> {
        &self.desktop_integration
    }

    #[must_use]
    pub fn priority_boost(&self) -> &Arc<CaptureBoost> {
        &self.priority_boost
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

    /// Exports an Argon2id + XSalsa20-Poly1305 encrypted backup of the active
    /// identity to `dest` (`0600` atomic write). Never writes plaintext private
    /// keys; fails closed if `passphrase` is empty or whitespace-only.
    pub fn export_identity_encrypted(
        &mut self,
        dest: &Path,
        passphrase: &str,
    ) -> Result<PathBuf, String> {
        let saved = self.app.export_identity_encrypted("", dest, passphrase)?;
        let msg = format!("Encrypted identity backup saved to {}", saved.display());
        self.ui_state.settings_draft.save_status = Some(msg.clone());
        self.push_toast("Identity exported", &msg, ToastTone::Success);
        Ok(saved)
    }

    #[must_use]
    pub fn event_overflow_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.event_overflowed)
    }

    /// Triggers a one-time quiet background update check on desktop startup
    /// when `updates_auto_check` or `updates_auto_install` is enabled.
    ///
    /// Returns `true` when the background check task was spawned.
    pub fn trigger_startup_update_check(&mut self) -> bool {
        if self.startup_update_checked {
            return false;
        }
        let settings = self.app.get_settings();
        if !settings.updates_auto_check && !settings.updates_auto_install {
            self.startup_update_checked = true;
            return false;
        }
        let spawned = self.trigger_quiet_update_check();
        if spawned || self.updater.is_none() {
            self.startup_update_checked = true;
        }
        spawned
    }

    /// Monotonic sequence number of spawned update checks (manual or quiet).
    #[must_use]
    pub fn update_check_seq(&self) -> u64 {
        self.update_check_seq
    }

    /// Triggers a quiet background update check (used on startup, reconnect
    /// after server restart, server-recommended update notice, and periodic
    /// polling). Skips silently when no updater is configured, the Updater
    /// modal is already open, or a check/download/install is already active.
    pub fn trigger_quiet_update_check(&mut self) -> bool {
        if self.quiet_update_check_in_flight
            || self.ui_state.dialog == DialogState::Updater
            || matches!(
                self.ui_state.updater.phase,
                UpdaterPhase::Checking
                    | UpdaterPhase::Downloading
                    | UpdaterPhase::Verifying
                    | UpdaterPhase::Installing
                    | UpdaterPhase::ReadyToRestart
            )
        {
            return false;
        }
        let Some(updater) = self.updater.clone() else {
            return false;
        };
        let next_seq = self.update_check_seq.wrapping_add(1);
        let tx = self.event_tx.clone();
        let spawned = self.spawn_task(async move {
            let cancel = CancelToken::new();
            let result = updater
                .check_for_update(&cancel)
                .await
                .map_err(|e| e.to_string());
            let _ = tx
                .send(BridgeEvent::AsyncOutcome(
                    BridgeAsyncOutcome::UpdateCheckCompleted {
                        seq: next_seq,
                        result,
                        quiet: true,
                    },
                ))
                .await;
        });
        if spawned {
            self.update_check_seq = next_seq;
            self.quiet_update_check_in_flight = true;
        }
        spawned
    }

    fn poll_periodic_update_check(&mut self) {
        if self.updater.is_none() {
            return;
        }
        let settings = self.app.get_settings();
        let configured = if settings.updates_check_periodically {
            let hours = settings.updates_check_interval_hours;
            Some(if matches!(hours, 1 | 2 | 4 | 8 | 24) {
                hours
            } else {
                2
            })
        } else {
            None
        };
        let now = std::time::Instant::now();
        if self.periodic_update_hours != configured {
            self.periodic_update_hours = configured;
            self.next_periodic_update_check = configured.map(|h| {
                now + std::time::Duration::from_secs(u64::try_from(h).unwrap_or(2) * 3600)
            });
            return;
        }
        let (Some(hours), Some(deadline)) = (configured, self.next_periodic_update_check) else {
            return;
        };
        if now >= deadline {
            // Single check per missed interval (never a burst after sleep).
            self.next_periodic_update_check = Some(
                now + std::time::Duration::from_secs(u64::try_from(hours).unwrap_or(2) * 3600),
            );
            let _ = self.trigger_quiet_update_check();
        }
    }

    /// Renders one UI frame via `NoxaUiShell::render_ui` and returns all emitted
    /// `UiAction`s.
    pub fn render_ui(&mut self, ui: &mut egui::Ui, dt_secs: f32) -> Vec<UiAction> {
        let auto_install_armed = self.ui_state.dialog == DialogState::Updater
            && self.ui_state.updater.phase == UpdaterPhase::Available
            && self
                .ui_state
                .updater
                .auto_install_secs
                .is_some_and(|s| s.is_finite() && s > 0.0);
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
        self.poll_periodic_update_check();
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
        self.sync_admin_panel_active_tab();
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
        for handle in self.in_flight_tasks.drain(..) {
            handle.abort();
        }
        if let Some((_, lease)) = self.active_capture_lease.take() {
            let _ = self.display_power.release(&lease);
            self.priority_boost.set("capture", false);
        }
        self.pending_connect = None;
        self.pending_reconnect_tofu = None;
        self.in_flight_reconnect_creds.clear();
        self.ui_state.login.password.zeroize();
        self.ui_state.login.server_password.zeroize();
        self.ui_state.settings_draft.export_passphrase.zeroize();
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

    // --- Event Projection (`App` -> `UiState` + desktop controllers) ---------

    /// Projects a single `App` / `ConnManager` event into `UiState`,
    /// `TrayController`, `GamingOverlayController`, `NativeToastManager`, and
    /// audio cues using the active server tab.
    pub fn apply_app_event(&mut self, name: &str, payload: &Value) {
        self.apply_app_event_for_tab(None, name, payload);
    }

    /// Projects a single `App` / `ConnManager` event explicitly scoped to
    /// `origin_tab_id` (when `Some`), preventing tab switches between emit and
    /// drain from projecting one tab's event into another tab.
    pub fn apply_app_event_for_tab(
        &mut self,
        origin_tab_id: Option<&str>,
        name: &str,
        payload: &Value,
    ) {
        match name {
            "snapshot" => self.project_snapshot(origin_tab_id, payload),
            "event" => self.project_wrapped_server_event(origin_tab_id, payload),
            "local_ratchet_message" => {
                let obj = parse_json_payload(payload);
                if let Some(rec_val) = obj.get("record")
                    && let Ok(rec) = serde_json::from_value::<RatchetRecord>(rec_val.clone())
                {
                    let is_new = obj.get("is_new").and_then(Value::as_bool).unwrap_or(true);
                    self.project_local_ratchet_message(origin_tab_id, rec, is_new);
                } else if let Ok(rec) = serde_json::from_value::<RatchetRecord>(obj) {
                    self.project_local_ratchet_message(origin_tab_id, rec, true);
                }
            }
            "channel_key" => self.install_channel_key_event(origin_tab_id, payload),
            "chat_key_bundle" => self.install_chat_key_bundle_event(origin_tab_id, payload),
            "role_state" | "roles" => self.project_role_state_event(origin_tab_id, payload),
            "auth_ok" => {
                self.ui_state.login.connecting = false;
                self.ui_state.login.error = None;
                self.ui_state.login.error_category = None;
                self.ui_state.login.error_field = None;
                self.ui_state.login.tofu_prompt = None;
                if let Some(splash) = self.ui_state.connect_splash.as_mut() {
                    splash.settle();
                }
                let mut was_reconnecting = false;
                if let Some(idx) = self.resolve_target_tab_idx(origin_tab_id) {
                    let srv = &mut self.ui_state.servers[idx];
                    was_reconnecting =
                        srv.reconnecting || (!srv.connected && srv.connection_overlay.is_some());
                    srv.connected = true;
                    srv.reconnecting = false;
                    srv.connection_overlay = None;
                }
                if self.ui_state.login.rules_prompt.is_none()
                    && self.ui_state.login.tofu_prompt.is_none()
                {
                    self.ui_state.show_login = false;
                }
                self.pending_connect = None;
                let mut server_recommends_update = false;
                if let Some(cm) = self.cm_for_origin(origin_tab_id) {
                    self.app.notify_authenticated(&cm);
                    let snap = cm.session_snapshot();
                    server_recommends_update = !noxa_client::runtime::recommended_update(
                        &snap.recommended_version,
                        &noxa_version::string(),
                    )
                    .is_empty();
                }
                self.tray.set_connected(true);
                self.play_sound_cue("connection_connected");
                let settings = self.app.get_settings();
                if (was_reconnecting && settings.updates_check_on_reconnect)
                    || (server_recommends_update
                        && settings.updates_auto_install
                        && !self.update_restored)
                {
                    let _ = self.trigger_quiet_update_check();
                }
            }
            "auth_error" | "servererror" => {
                let msg = extract_message_text(payload);
                self.ui_state.login.connecting = false;
                self.ui_state.connect_splash = None;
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
            "server_rules" => self.project_server_rules(origin_tab_id, payload),
            "chat_message" => self.project_chat_message(origin_tab_id, payload, false),
            "dm_message" => self.project_chat_message(origin_tab_id, payload, true),
            "channel_joined" => self.project_channel_joined(origin_tab_id, payload),
            "user_joined" => self.project_user_joined(origin_tab_id, payload),
            "user_left" => self.project_user_left(origin_tab_id, payload),
            "user_moved" => self.project_user_moved(origin_tab_id, payload),
            "speaking" | "speaking_changed" => {
                self.project_speaking_changed(origin_tab_id, payload);
            }
            "audio_state" | "audio_state_changed" => {
                self.project_audio_state_changed(origin_tab_id, payload);
            }
            "muted" => {
                let muted = payload.as_bool().unwrap_or(false);
                if let Some(idx) = self.resolve_target_tab_idx(origin_tab_id)
                    && let Some(srv) = self.ui_state.servers.get_mut(idx)
                    && let Some(call) = srv.active_call.as_mut()
                {
                    call.mic_muted = muted;
                }
                self.sync_voice_controllers();
            }
            "ptt" => {
                let active = payload.as_bool().unwrap_or(false);
                if let Some(idx) = self.resolve_target_tab_idx(origin_tab_id)
                    && let Some(srv) = self.ui_state.servers.get_mut(idx)
                    && let Some(call) = srv.active_call.as_mut()
                {
                    call.ptt_active = active;
                }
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
                    if self.ui_state.active_server_idx != idx {
                        self.ui_state.settings_draft.linked_devices.clear();
                    }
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
                if let Some(tab_id) = payload.as_str() {
                    self.record_closed_tab(tab_id);
                    if let Some(ref hooks) = self.e2ee_hooks {
                        hooks.close_tab_nonblocking(tab_id);
                    }
                    self.seen_ratchet_keys.remove(tab_id);
                    self.ratchet_msg_lookup.retain(|(tid, _), _| tid != tab_id);
                    self.pending_ratchet_changes
                        .retain(|(tid, _), _| tid != tab_id);
                    if let Some(idx) = self
                        .ui_state
                        .servers
                        .iter()
                        .position(|s| s.tab_id == tab_id)
                    {
                        let _ = self.remove_server_tab(idx);
                        self.sync_unread_tray();
                        self.sync_voice_controllers();
                    } else {
                        self.ui_state.settings_draft.linked_devices.clear();
                    }
                }
            }
            "tab_reset" => {
                self.ui_state.login.rules_prompt = None;
                self.rules_prompt_tab_id = None;
                if let Some(tid) = payload.as_str().filter(|s| !s.is_empty()).or(origin_tab_id) {
                    self.replaying_tabs.insert(tid.to_owned());
                }
                if let Some(tab_id) = payload.as_str()
                    && !tab_id.is_empty()
                    && !self.closed_tab_ids.contains(tab_id)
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
            "tab_replay_done" => {
                if let Some(tid) = payload.as_str().filter(|s| !s.is_empty()).or(origin_tab_id) {
                    self.replaying_tabs.remove(tid);
                } else {
                    self.replaying_tabs.clear();
                }
            }
            "intentional_disconnect" => {
                if let Some(tid) = payload.as_str().filter(|s| !s.is_empty()).or(origin_tab_id) {
                    self.cancel_tab_reconnect(tid);
                }
                self.play_sound_cue("connection_disconnected");
            }
            "tab_reconnect_disabled" => {
                let target_tab = payload
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .or_else(|| payload.get("tab_id").and_then(Value::as_str))
                    .or(origin_tab_id);
                let reason = payload
                    .get("reason")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                if let Some(tid) = target_tab.map(str::to_owned) {
                    self.reconnect_disabled_tabs.insert(tid.clone());
                    self.cancel_tab_reconnect(&tid);
                    self.in_flight_reconnect_creds.remove(&tid);
                    if let Some(srv) = self.ui_state.servers.iter_mut().find(|s| s.tab_id == tid) {
                        srv.reconnecting = false;
                        if !srv.connected {
                            srv.connection_overlay =
                                Some(ConnectionOverlayState::Disconnected { reason });
                        }
                    }
                }
            }
            "tab_shutdown_hint" => {
                let obj = parse_json_payload(payload);
                let tid = obj
                    .get("tab_id")
                    .and_then(Value::as_str)
                    .or(origin_tab_id)
                    .unwrap_or("")
                    .to_owned();
                let jitter = obj
                    .get("reconnect_jitter")
                    .and_then(Value::as_i64)
                    .unwrap_or(0)
                    .clamp(0, 60) as u64;
                if !tid.is_empty() && jitter > 0 {
                    self.shutdown_jitter_by_tab.insert(tid, jitter);
                }
            }
            "latency" => {
                let obj = parse_json_payload(payload);
                if let Some(ms) = obj.get("rtt_ms").and_then(Value::as_u64) {
                    let ms_u32 = u32::try_from(ms).unwrap_or(u32::MAX);
                    if let Some(idx) = self.resolve_target_tab_idx(origin_tab_id) {
                        let srv = &mut self.ui_state.servers[idx];
                        srv.latency_ms = Some(ms_u32);
                        if let Some(call) = srv.active_call.as_mut() {
                            call.diagnostics.rtt_ms = ms_u32;
                        }
                    }
                }
            }
            "screenshare_changed" => {
                let obj = parse_json_payload(payload);
                let cid = obj
                    .get("client_id")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let uid = obj
                    .get("unique_id")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let sharing = obj
                    .get("sharing")
                    .or_else(|| obj.get("active"))
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                if let Some(idx) = self.resolve_target_tab_idx(origin_tab_id) {
                    let tid = self.ui_state.servers[idx].tab_id.clone();
                    let resolved_uid = if !uid.is_empty() {
                        Some(uid.to_owned())
                    } else if !cid.is_empty() {
                        self.client_id_to_uid
                            .get(&tid)
                            .and_then(|m| m.get(cid))
                            .cloned()
                    } else {
                        None
                    };
                    if let Some(target_uid) = resolved_uid
                        && let Some(m) = self.ui_state.servers[idx].members.iter_mut().find(|m| {
                            m.unique_id == target_uid || (!cid.is_empty() && m.client_id == cid)
                        })
                    {
                        m.streaming = sharing;
                    }
                }
            }
            "disconnected" | "tab_disconnected" => {
                let target_tab = payload.as_str().filter(|s| !s.is_empty()).or(origin_tab_id);
                let reason = payload
                    .get("reason")
                    .or_else(|| payload.get("error"))
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                let auto_reconnect =
                    name == "tab_disconnected" && self.app.get_settings().reconnect_on_loss;
                let disconnected_tab_id = if let Some(idx) = self.resolve_target_tab_idx(target_tab)
                {
                    let srv = &mut self.ui_state.servers[idx];
                    let tid = srv.tab_id.clone();
                    srv.connected = false;
                    srv.latency_ms = None;
                    srv.active_call = None;
                    srv.voice_channel_id = 0;
                    if auto_reconnect {
                        srv.reconnecting = true;
                        srv.connection_overlay = Some(ConnectionOverlayState::Reconnecting {
                            attempt: 1,
                            next_retry_secs: Some(5.0),
                        });
                    } else {
                        srv.connection_overlay = Some(if srv.reconnecting {
                            ConnectionOverlayState::Reconnecting {
                                attempt: 1,
                                next_retry_secs: Some(5.0),
                            }
                        } else {
                            ConnectionOverlayState::Disconnected { reason }
                        });
                    }
                    Some(tid)
                } else {
                    None
                };
                if let Some(ref tid) = disconnected_tab_id {
                    self.release_capture_lease_for_tab(tid);
                    self.record_committed_voice(tid, 0, None);
                    self.channel_history_loaded.retain(|(t, _)| t != tid);
                    self.conversation_history_loaded.retain(|(t, _)| t != tid);
                    self.conversations_loaded_tabs.remove(tid);
                    if auto_reconnect {
                        self.schedule_tab_reconnect(tid.clone(), 1);
                    }
                }
                self.sync_voice_controllers();
                // `tabs.rs` emits both `tab_disconnected` and `disconnected` for the active
                // tab; play `connection_lost` once on `tab_disconnected` to avoid double audio.
                if name == "tab_disconnected" {
                    self.play_sound_cue("connection_lost");
                }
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
                let tab_id = self.target_tab_id(origin_tab_id).unwrap_or_default();
                self.maybe_show_native_toast(&tab_id, "general", title, body, false);
            }
            "ft_progress" => self.project_ft_progress(origin_tab_id, payload),
            "app_closing" => {
                self.app.complete_close();
                self.host.close();
            }
            "olm_pending" => {
                let tab_id = self.target_tab_id(origin_tab_id).unwrap_or_default();
                if let Some(cm) = self.cm_for_tab(&tab_id, origin_tab_id) {
                    self.app.notify_olm_pending(&cm);
                }
            }
            _ => {
                // Other informational events (`tab_replay_done`, `subscriptions`,
                // `ft_snapshot`, `offer`, `ice`, `avatar`, `debug_frame`, etc.)
                // are intentionally ignored by the pure UI projection layer.
            }
        }
    }

    fn project_wrapped_server_event(&mut self, origin_tab_id: Option<&str>, payload: &Value) {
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
                self.project_chat_message(origin_tab_id, data, is_dm);
            }
            "ratchet_message" => {
                // Reject server-forged `"ratchet_message"` events arriving on the
                // untrusted `"event"` stream; only locally decrypted records
                // emitted over `BridgeEvent::LocalRatchetMessage` / `"local_ratchet_message"`
                // may render as `E2eeBadgeState::Encrypted`.
            }
            "chat_edited" => {
                let msg_id = json_u64(data.get("message_id").or_else(|| data.get("id")));
                if msg_id == 0 || msg_id >= LOCAL_RATCHET_MSG_ID_BASE {
                    return;
                }
                let Some(tab_id) = self.target_tab_id(origin_tab_id) else {
                    return;
                };
                // Reject unauthenticated server mutations against authenticated
                // E2EE messages (especially legacy/multi-device DMs that retain
                // lower-range server IDs). Authenticated ratchet edits flow
                // through `project_local_ratchet_message`.
                if self.message_is_encrypted_dm(&tab_id, msg_id) {
                    return;
                }
                let is_existing_encrypted = self.message_is_encrypted(&tab_id, msg_id);
                let enc = data.get("enc").and_then(Value::as_bool).unwrap_or(false);
                if is_existing_encrypted && !enc {
                    return;
                }
                // `App` writes decrypted edited text into `body` (removing `enc` & `key_id`).
                let raw_body = data
                    .get("body")
                    .or_else(|| data.get("new_text"))
                    .or_else(|| data.get("text"))
                    .and_then(Value::as_str);
                let (resolved_text, decrypted_ok): (Option<String>, bool) = if enc {
                    let channel_id = data.get("channel_id").and_then(Value::as_i64).unwrap_or(0);
                    let key_id_opt = data
                        .get("key_id")
                        .and_then(Value::as_u64)
                        .and_then(|v| u32::try_from(v).ok());
                    if let Some(raw) = raw_body
                        && let Some(key_id) = key_id_opt.filter(|&k| k > 0)
                        && let Some(cm) = self.cm_for_tab(&tab_id, origin_tab_id)
                        && let Some(key) = cm.scope_keys().get(channel_id, key_id)
                    {
                        match open_scope(raw, &key) {
                            Ok(plain) => (Some(plain), true),
                            Err(_) => (Some(DECRYPT_FAILED_TEXT.to_owned()), false),
                        }
                    } else {
                        (Some(MISSING_KEY_TEXT.to_owned()), false)
                    }
                } else {
                    (raw_body.map(str::to_owned), false)
                };
                if is_existing_encrypted && !decrypted_ok {
                    return;
                }
                if msg_id > 0
                    && let Some(new_text) = resolved_text
                {
                    let (clean_text, attachments) = extract_file_attachments(&new_text);
                    self.mutate_tab_message(&tab_id, msg_id, |m| {
                        m.text = clean_text.clone();
                        m.attachments = attachments.clone();
                        m.edited = true;
                    });
                }
            }
            "chat_deleted" => {
                let msg_id = json_u64(data.get("message_id").or_else(|| data.get("id")));
                if msg_id > 0
                    && msg_id < LOCAL_RATCHET_MSG_ID_BASE
                    && let Some(tab_id) = self.target_tab_id(origin_tab_id)
                {
                    // Never allow untrusted server `chat_deleted` to delete an
                    // authenticated E2EE DM; ratchet deletes travel over the
                    // authenticated local ratchet channel. Encrypted channel
                    // and server-wide messages still delete via `chat_deleted`.
                    if self.message_is_encrypted_dm(&tab_id, msg_id) {
                        return;
                    }
                    self.delete_tab_message(&tab_id, msg_id);
                }
            }
            "chat_pinned" | "chat_unpinned" => {
                let msg_id = json_u64(data.get("message_id").or_else(|| data.get("id")));
                let pinned = if kind == "chat_unpinned" {
                    false
                } else {
                    data.get("pinned").and_then(Value::as_bool).unwrap_or(true)
                };
                if msg_id > 0
                    && msg_id < LOCAL_RATCHET_MSG_ID_BASE
                    && let Some(tab_id) = self.target_tab_id(origin_tab_id)
                {
                    self.mutate_tab_message(&tab_id, msg_id, |m| {
                        m.pinned = pinned;
                    });
                }
            }
            "chat_reaction" => {
                let msg_id = json_u64(data.get("message_id"));
                if msg_id == 0 || msg_id >= LOCAL_RATCHET_MSG_ID_BASE {
                    return;
                }
                let Some(tab_id) = self.target_tab_id(origin_tab_id) else {
                    return;
                };
                let emoji = data.get("emoji").and_then(Value::as_str).unwrap_or("");
                let added = data.get("added").and_then(Value::as_bool);
                let by = data.get("by").and_then(Value::as_str).unwrap_or("");
                let (self_cid, self_uid) = self.self_ids_for_tab(&tab_id, origin_tab_id);
                let by_self = !by.is_empty()
                    && ((!self_uid.is_empty() && by == self_uid)
                        || (!self_cid.is_empty() && by == self_cid));
                let reactions_map = data.get("reactions").and_then(Value::as_object);

                if reactions_map.is_none() && emoji.is_empty() {
                    return;
                }

                self.mutate_tab_message(&tab_id, msg_id, |m| {
                    if let Some(map) = reactions_map {
                        // Sync every reaction chip to the server's authoritative emoji->count map.
                        for chip in &mut m.reactions {
                            chip.count = map
                                .get(&chip.emoji)
                                .and_then(Value::as_u64)
                                .map(|c| u32::try_from(c).unwrap_or(u32::MAX))
                                .unwrap_or(0);
                        }
                        for (em, val) in map {
                            let cnt = val
                                .as_u64()
                                .map(|c| u32::try_from(c).unwrap_or(u32::MAX))
                                .unwrap_or(0);
                            if cnt > 0 && !m.reactions.iter().any(|r| r.emoji == *em) {
                                m.reactions.push(ReactionChip {
                                    emoji: em.clone(),
                                    count: cnt,
                                    reacted_by_self: false,
                                });
                            }
                        }
                        if !emoji.is_empty()
                            && by_self
                            && let Some(is_added) = added
                            && let Some(chip) = m.reactions.iter_mut().find(|r| r.emoji == emoji)
                        {
                            chip.reacted_by_self = is_added;
                        }
                    } else if !emoji.is_empty() {
                        let is_added = added.unwrap_or(true);
                        if let Some(chip) = m.reactions.iter_mut().find(|r| r.emoji == emoji) {
                            if is_added {
                                chip.count = chip.count.saturating_add(1);
                            } else {
                                chip.count = chip.count.saturating_sub(1);
                            }
                            if by_self {
                                chip.reacted_by_self = is_added;
                            }
                        } else if is_added {
                            m.reactions.push(ReactionChip {
                                emoji: emoji.to_owned(),
                                count: 1,
                                reacted_by_self: by_self,
                            });
                        }
                    }
                    m.reactions.retain(|r| r.count > 0);
                });
            }
            "role_state" | "roles" => self.project_role_state_event(origin_tab_id, data),
            "user_joined" => self.project_user_joined(origin_tab_id, data),
            "user_left" => self.project_user_left(origin_tab_id, data),
            "user_moved" => self.project_user_moved(origin_tab_id, data),
            "speaking" | "speaking_changed" => self.project_speaking_changed(origin_tab_id, data),
            "audio_state" | "audio_state_changed" => {
                self.project_audio_state_changed(origin_tab_id, data);
            }
            "channel_created" | "channel_updated" => {
                let id = data
                    .get("id")
                    .or_else(|| data.get("channel_id"))
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                let name = data.get("name").and_then(Value::as_str).unwrap_or("");
                if id > 0
                    && !name.is_empty()
                    && let Some(idx) = self.resolve_target_tab_idx(origin_tab_id)
                {
                    let srv = &mut self.ui_state.servers[idx];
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
                    && let Some(idx) = self.resolve_target_tab_idx(origin_tab_id)
                {
                    let srv = &mut self.ui_state.servers[idx];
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
                let Some(idx) = self.resolve_target_tab_idx(origin_tab_id) else {
                    return;
                };
                let tab_id = self.ui_state.servers[idx].tab_id.clone();
                let (self_cid, _) = self.self_ids_for_tab(&tab_id, origin_tab_id);
                let target_cid = data.get("client_id").and_then(Value::as_str).unwrap_or("");
                if !self_cid.is_empty() && target_cid == self_cid {
                    let srv = &mut self.ui_state.servers[idx];
                    srv.voice_channel_id = 0;
                    srv.active_call = None;
                    self.release_capture_lease_for_tab(&tab_id);
                    self.record_committed_voice(&tab_id, 0, None);
                    self.sync_voice_controllers();
                    self.push_toast("Kicked", reason, ToastTone::Warn);
                    self.play_sound_cue("ban");
                }
            }
            "screenshare_changed" => {
                let Some(idx) = self.resolve_target_tab_idx(origin_tab_id) else {
                    return;
                };
                let tab_id = self.ui_state.servers[idx].tab_id.clone();
                let sharing = data
                    .get("active")
                    .or_else(|| data.get("sharing"))
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let cid = data.get("client_id").and_then(Value::as_str).unwrap_or("");
                let uid = data
                    .get("unique_id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .or_else(|| {
                        self.client_id_to_uid
                            .get(&tab_id)
                            .and_then(|m| m.get(cid))
                            .cloned()
                    })
                    .unwrap_or_else(|| cid.to_owned());
                if (!uid.is_empty() || !cid.is_empty())
                    && let Some(m) = self.ui_state.servers[idx].members.iter_mut().find(|m| {
                        (!uid.is_empty() && m.unique_id == uid)
                            || (!cid.is_empty() && m.client_id == cid)
                    })
                {
                    m.streaming = sharing;
                }
            }
            "server_shutdown_scheduled" => {
                let secs = data.get("seconds").and_then(Value::as_i64).unwrap_or(0);
                let jitter = data
                    .get("reconnect_jitter")
                    .and_then(Value::as_i64)
                    .unwrap_or(0)
                    .clamp(0, 60) as u64;
                if jitter > 0
                    && let Some(tid) = self.target_tab_id(origin_tab_id)
                {
                    self.shutdown_jitter_by_tab.insert(tid, jitter);
                }
                self.push_toast(
                    "Server maintenance",
                    &format!("Server restarting in {secs}s"),
                    ToastTone::Warn,
                );
                self.play_speech_cue("server_shutdown");
            }
            _ => {}
        }
    }

    fn install_channel_key_event(&self, origin_tab_id: Option<&str>, payload: &Value) {
        let obj = parse_json_payload(payload);
        let Some(cm) = self.cm_for_origin(origin_tab_id) else {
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

    fn install_chat_key_bundle_event(&self, origin_tab_id: Option<&str>, payload: &Value) {
        let obj = parse_json_payload(payload);
        let Some(cm) = self.cm_for_origin(origin_tab_id) else {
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

    /// Applies a loaded [`RoleState`] for `tab_id`, caching its policy revision
    /// and existing [`Role`] records so subsequent role updates preserve all
    /// server fields and send the current `expected_revision`.
    pub fn apply_role_state(&mut self, tab_id: &str, state: &RoleState) {
        if tab_id.is_empty() {
            return;
        }
        self.role_policy_revision
            .insert(tab_id.to_owned(), state.policy.revision);
        let mut by_id = HashMap::with_capacity(state.policy.roles.len());
        let mut entries = Vec::with_capacity(state.policy.roles.len());
        for role in &state.policy.roles {
            by_id.insert(role.id, role.clone());
            let mut caps: Vec<(String, bool)> = state
                .capabilities
                .iter()
                .map(|ci| {
                    let enabled = role.permissions.iter().any(|p| p == &ci.key);
                    (ci.key.as_str().to_owned(), enabled)
                })
                .collect();
            if caps.is_empty() {
                caps = role
                    .permissions
                    .iter()
                    .map(|p| (p.as_str().to_owned(), true))
                    .collect();
            }
            entries.push(AdminRoleEntry {
                id: role.id.to_string(),
                name: sanitize_display_text(&role.name),
                color_hex: role.color.clone(),
                member_count: u32::try_from(
                    state
                        .policy
                        .members
                        .iter()
                        .filter(|m| m.role_ids.contains(&role.id))
                        .count(),
                )
                .unwrap_or(u32::MAX),
                capabilities: caps,
            });
        }
        self.server_roles_by_tab.insert(tab_id.to_owned(), by_id);
        if self
            .ui_state
            .active_server()
            .is_some_and(|s| s.tab_id == tab_id)
        {
            self.admin_roles_tab_id = Some(tab_id.to_owned());
            self.ui_state.admin_panel.roles = entries;
        }
    }

    fn project_role_state_event(&mut self, origin_tab_id: Option<&str>, payload: &Value) {
        let obj = parse_json_payload(payload);
        let Some(tab_id) = self.target_tab_id(origin_tab_id) else {
            return;
        };
        let Ok(raw_bytes) = serde_json::to_vec(&obj) else {
            return;
        };
        let mut state = RoleState::default();
        if noxa_netproto::WireDecode::wire_decode(&mut state, &raw_bytes).is_ok()
            && (state.policy.revision != 0 || !state.policy.roles.is_empty())
        {
            self.apply_role_state(&tab_id, &state);
        }
    }

    fn project_snapshot(&mut self, origin_tab_id: Option<&str>, payload: &Value) {
        fn null_default<'de, D, T>(d: D) -> Result<T, D::Error>
        where
            D: serde::Deserializer<'de>,
            T: Default + Deserialize<'de>,
        {
            Ok(Option::<T>::deserialize(d)?.unwrap_or_default())
        }

        let obj = parse_json_payload(payload);
        #[derive(Deserialize, Default)]
        struct SnapChannelAccess {
            #[serde(default)]
            restricted: bool,
            #[serde(default = "default_can_connect")]
            can_connect: bool,
        }
        fn default_can_connect() -> bool {
            true
        }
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
            #[serde(default, alias = "Recording")]
            recording: bool,
            #[serde(default, alias = "SystemKind")]
            system_kind: String,
            #[serde(default, alias = "SlowModeSeconds", alias = "slow_mode_secs")]
            slow_mode_seconds: i64,
            #[serde(default)]
            access: Option<SnapChannelAccess>,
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

        let target_idx = if let Some(tid) = origin_tab_id.filter(|s| !s.is_empty()) {
            if self.closed_tab_ids.contains(tid) {
                return;
            }
            if let Some(pos) = self.ui_state.servers.iter().position(|s| s.tab_id == tid) {
                pos
            } else {
                let label = if !snap.server_name.is_empty() {
                    sanitize_display_text(&snap.server_name)
                } else if !self.ui_state.login.addr.is_empty() {
                    sanitize_display_text(&self.ui_state.login.addr)
                } else {
                    "noXa".to_owned()
                };
                self.ui_state.servers.push(ServerTabState {
                    tab_id: tid.to_owned(),
                    label,
                    addr: self.ui_state.login.addr.clone(),
                    nickname: self.ui_state.login.nickname.clone(),
                    connected: true,
                    ..Default::default()
                });
                self.ui_state.servers.len() - 1
            }
        } else {
            let _ = self.ensure_active_server_mut();
            self.ui_state
                .active_server_idx
                .min(self.ui_state.servers.len() - 1)
        };

        let tab_id = self.ui_state.servers[target_idx].tab_id.clone();
        let (self_cid, self_uid) = self.self_ids_for_tab(&tab_id, origin_tab_id);
        let is_active_tab = target_idx == self.ui_state.active_server_idx;

        let mut flat_channels = Vec::new();
        let mut flat_members = Vec::new();
        let mut client_map: HashMap<String, String> = HashMap::new();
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
            client_map: &mut HashMap<String, String>,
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
                    if !m.client_id.is_empty() && !cid_or_uid.is_empty() {
                        client_map.insert(m.client_id.clone(), cid_or_uid.clone());
                    }
                    if !m.unique_id.is_empty() {
                        client_map.insert(m.unique_id.clone(), cid_or_uid.clone());
                    }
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
                        client_id: m.client_id.clone(),
                        nickname: sanitize_display_text(&m.nickname),
                        avatar_initials: initials_of(&m.nickname),
                        presence: presence_from_str(&m.status),
                        voice_channel_id: if m.channel_id > 0 {
                            m.channel_id
                        } else {
                            ch.id
                        },
                        muted: eff_muted,
                        server_muted: m.server_muted,
                        deafened: eff_deafened,
                        speaking: m.speaking,
                        streaming: m.sharing,
                        connecting: m.connecting,
                        is_self,
                        ..Default::default()
                    });
                }
                let locked = ch.access.as_ref().is_some_and(|a| a.restricted);
                let access_denied = ch.access.as_ref().is_some_and(|a| !a.can_connect);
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
                    locked,
                    password_protected: ch.has_password,
                    recording: ch.recording,
                    user_limit: u32::try_from(ch.max_clients.max(0)).unwrap_or(0),
                    is_current_voice,
                    access_denied,
                    slow_mode_secs: u32::try_from(ch.slow_mode_seconds.max(0)).unwrap_or(0),
                    system_kind: ch.system_kind.clone(),
                    ..Default::default()
                });
                walk(
                    &ch.children,
                    depth.saturating_add(1),
                    self_cid,
                    self_uid,
                    channels,
                    members,
                    client_map,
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
            &mut client_map,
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
            if !m.client_id.is_empty() && !uid.is_empty() {
                client_map.insert(m.client_id.clone(), uid.clone());
            }
            if !m.unique_id.is_empty() {
                client_map.insert(m.unique_id.clone(), uid.clone());
            }
            flat_members.push(MemberEntry {
                unique_id: uid,
                client_id: m.client_id.clone(),
                nickname: sanitize_display_text(&m.nickname),
                avatar_initials: initials_of(&m.nickname),
                presence: presence_from_str(&m.status),
                voice_channel_id: 0,
                muted: m.muted || m.self_muted || m.server_muted,
                server_muted: m.server_muted,
                deafened: m.deafened || m.self_deafened || m.server_deafened,
                speaking: m.speaking,
                streaming: m.sharing,
                connecting: m.connecting,
                is_self,
                ..Default::default()
            });
        }

        self.client_id_to_uid.insert(tab_id.clone(), client_map);

        let srv = &mut self.ui_state.servers[target_idx];
        srv.connected = true;
        srv.reconnecting = false;
        srv.connection_overlay = None;
        if !snap.server_name.is_empty() {
            srv.label = sanitize_display_text(&snap.server_name);
        }
        if !snap.server_version.is_empty() {
            srv.server_version = sanitize_display_text(&snap.server_version);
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
        let active_channel_id = srv.active_channel_id;
        for ch in &mut flat_channels {
            if let Some(old) = srv.channels.iter().find(|o| o.id == ch.id) {
                ch.collapsed = old.collapsed;
                ch.unread_count = old.unread_count;
                ch.mention_count = old.mention_count;
            }
        }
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
            call.connection_phase = CallConnectionPhase::Connected;
        } else if srv.active_call.as_ref().is_some_and(|c| !c.is_private_call) {
            srv.active_call = None;
            cleared_channel_call = true;
        }
        let committed_call = srv.active_call.clone();
        self.tab_muted_fallback
            .insert(tab_id.clone(), (self_muted, self_deafened));
        if cleared_channel_call {
            self.release_capture_lease_for_tab(&tab_id);
        }
        self.record_committed_voice(&tab_id, self_voice_channel, committed_call);
        if active_channel_changed && is_active_tab {
            self.refresh_active_server_messages();
        }
        if is_active_tab
            && self.ui_state.login.rules_prompt.is_none()
            && self.ui_state.login.tofu_prompt.is_none()
        {
            self.ui_state.show_login = false;
        }
        self.sync_voice_controllers();
        if !tab_id.is_empty() && self.app.connected() {
            if active_channel_id > 0 {
                self.ensure_channel_history_loaded(&tab_id, active_channel_id);
            }
            self.ensure_dm_and_conversations_loaded(&tab_id);
        }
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
        self.ui_state.connect_splash = None;
        self.ui_state.login.tofu_prompt = Some(TofuPrompt {
            server_addr,
            fingerprint,
            previous_fingerprint,
            trust_status,
        });
        self.ui_state.show_login = true;
    }

    fn project_server_rules(&mut self, origin_tab_id: Option<&str>, payload: &Value) {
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
        let target_tab_id = origin_tab_id
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .or_else(|| self.ui_state.active_server().map(|s| s.tab_id.clone()));
        if accepted || text.is_empty() {
            let tab_matches = match (&self.rules_prompt_tab_id, &target_tab_id) {
                (Some(cur), Some(tgt)) => cur == tgt,
                _ => true,
            };
            if tab_matches {
                let had_rules = self.ui_state.login.rules_prompt.take().is_some();
                self.rules_prompt_tab_id = None;
                if had_rules
                    && !self.ui_state.servers.is_empty()
                    && self.ui_state.login.tofu_prompt.is_none()
                {
                    self.ui_state.show_login = false;
                }
            }
            return;
        }
        let server_name = target_tab_id
            .as_deref()
            .and_then(|tid| self.ui_state.servers.iter().find(|s| s.tab_id == tid))
            .or_else(|| self.ui_state.active_server())
            .map(|s| s.label.clone())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| self.ui_state.login.addr.clone());
        self.rules_prompt_tab_id = target_tab_id;
        self.ui_state.connect_splash = None;
        self.ui_state.login.rules_prompt = Some(RulesPrompt {
            server_name,
            version,
            rules_text: text.to_owned(),
            accepted_checked: false,
        });
        self.ui_state.show_login = true;
    }

    fn project_chat_message(
        &mut self,
        origin_tab_id: Option<&str>,
        payload: &Value,
        force_dm: bool,
    ) {
        let obj = parse_json_payload(payload);
        let target_idx = if let Some(tid) = origin_tab_id.filter(|s| !s.is_empty()) {
            let Some(pos) = self.ui_state.servers.iter().position(|s| s.tab_id == tid) else {
                return;
            };
            pos
        } else {
            let _ = self.ensure_active_server_mut();
            self.ui_state
                .active_server_idx
                .min(self.ui_state.servers.len() - 1)
        };
        let tab_id = self.ui_state.servers[target_idx].tab_id.clone();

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
        let to_uid = obj
            .get("to_unique_id")
            .and_then(Value::as_str)
            .unwrap_or("");
        let sender_pub_key = obj
            .get("sender_public_key")
            .and_then(Value::as_str)
            .unwrap_or("");
        let recipient_pub_key = obj
            .get("recipient_public_key")
            .and_then(Value::as_str)
            .unwrap_or("");
        let recipient_device_id = obj
            .get("recipient_device_id")
            .and_then(Value::as_str)
            .unwrap_or("");
        let sender_device_id = obj
            .get("sender_device_id")
            .and_then(Value::as_str)
            .unwrap_or("");
        let sender_device_key = obj
            .get("sender_device_key")
            .and_then(Value::as_str)
            .unwrap_or("");
        let dm_action = obj.get("dm_action").and_then(Value::as_str).unwrap_or("");
        let (self_cid, self_uid) = self.self_ids_for_tab(&tab_id, origin_tab_id);
        let is_self = (!self_uid.is_empty() && author_uid == self_uid)
            || (!self_cid.is_empty()
                && obj.get("from_client_id").and_then(Value::as_str) == Some(self_cid.as_str()));

        // Only mark E2eeBadgeState::Encrypted when local cryptographic decryption
        // actually succeeds. Never trust a server-supplied `e2e: true` flag and
        // never render undecrypted ciphertext as message text.
        let (text, e2ee_state) = if enc {
            if !is_dm
                && let Some(key_id) = key_id_opt.filter(|&k| k > 0)
                && let Some(cm) = self.cm_for_tab(&tab_id, origin_tab_id)
                && let Some(key) = cm.scope_keys().get(channel_id, key_id)
            {
                match open_scope(raw_text, &key) {
                    Ok(plain) => (plain, E2eeBadgeState::Encrypted),
                    Err(_) => (DECRYPT_FAILED_TEXT.to_owned(), E2eeBadgeState::Warning),
                }
            } else if is_dm
                && let Some(hooks) = self.e2ee_hooks.as_ref().cloned()
                && let Some(cm) = self.cm_for_tab(&tab_id, origin_tab_id)
            {
                let chat = ChatBroadcast {
                    from_unique_id: author_uid.to_owned(),
                    to_unique_id: to_uid.to_owned(),
                    sender_public_key: sender_pub_key.to_owned(),
                    recipient_public_key: recipient_pub_key.to_owned(),
                    recipient_device_id: recipient_device_id.to_owned(),
                    sender_device_id: sender_device_id.to_owned(),
                    sender_device_key: sender_device_key.to_owned(),
                    dm_action: dm_action.to_owned(),
                    text: raw_text.to_owned(),
                    direct: true,
                    enc: true,
                    ..Default::default()
                };
                match hooks.decrypt_incoming_dm_broadcast(&cm, &chat) {
                    Ok(DmDecryptOutcome::Plaintext(plain)) => (plain, E2eeBadgeState::Encrypted),
                    Ok(DmDecryptOutcome::Replay) => {
                        // Silently drop replayed legacy DM ciphertexts.
                        return;
                    }
                    Ok(DmDecryptOutcome::NeedAsyncDeviceLookup) => {
                        let tx = self.event_tx.clone();
                        let repaint_ctx = Arc::clone(&self.repaint_ctx);
                        let tab_for_task = tab_id.clone();
                        let payload_for_task = obj.clone();
                        if self.spawn_task(async move {
                            let result = hooks.decrypt_incoming_dm_async(&cm, &chat).await;
                            let _ = tx
                                .send(BridgeEvent::AsyncOutcome(
                                    BridgeAsyncOutcome::MultiDeviceDmDecrypted {
                                        tab_id: tab_for_task,
                                        payload: payload_for_task,
                                        result,
                                    },
                                ))
                                .await;
                            wake_repaint(&repaint_ctx);
                        }) {
                            return;
                        }
                        (MISSING_KEY_TEXT.to_owned(), E2eeBadgeState::Warning)
                    }
                    Err(err) if err.contains("unavailable") => {
                        (MISSING_KEY_TEXT.to_owned(), E2eeBadgeState::Warning)
                    }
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

        let id =
            self.allocate_server_msg_id(json_u64(obj.get("id").or_else(|| obj.get("message_id"))));
        let raw_sent_at = obj.get("sent_at").and_then(Value::as_i64).unwrap_or(0);
        let sent_at_ms = normalize_unix_ms(raw_sent_at).unwrap_or_else(current_unix_ms);
        let explicit_ts = obj
            .get("timestamp")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        let timestamp = explicit_ts
            .map(str::to_owned)
            .unwrap_or_else(|| format_unix_ms_timestamp(sent_at_ms));
        let reply_to_id = json_u64(obj.get("reply_to_id"));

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

        let reply_to = if reply_to_id > 0 {
            let parent = self
                .scoped_messages
                .get(&(tab_id.clone(), msg_scope.clone()))
                .and_then(|msgs| msgs.iter().find(|m| m.id == reply_to_id))
                .or_else(|| {
                    self.ui_state.servers[target_idx]
                        .messages
                        .iter()
                        .find(|m| m.id == reply_to_id)
                });
            let (parent_author, parent_excerpt) = match parent {
                Some(p) => (
                    p.author_name.clone(),
                    sanitize_display_text(&p.text).chars().take(80).collect(),
                ),
                None => ("Message".to_owned(), format!("Reply to #{reply_to_id}")),
            };
            Some(ReplyPreview {
                message_id: reply_to_id,
                author_name: parent_author,
                excerpt: parent_excerpt,
            })
        } else {
            None
        };

        let (clean_text, attachments) = extract_file_attachments(&text);
        let item = ChatMessageItem {
            id,
            author_uid: author_uid.to_owned(),
            author_name: sanitize_display_text(author_name),
            author_initials: initials_of(author_name),
            timestamp: timestamp.clone(),
            sent_at_ms,
            text: clean_text.clone(),
            is_self,
            e2ee_state,
            reply_to,
            attachments,
            ..Default::default()
        };

        let already_seen = self
            .scoped_messages
            .get(&(tab_id.clone(), msg_scope.clone()))
            .is_some_and(|msgs| msgs.iter().any(|m| m.id == item.id));

        let is_active_tab = target_idx == self.ui_state.active_server_idx;
        let view_matches = {
            let srv = &mut self.ui_state.servers[target_idx];
            let matches = current_view_scope(srv).as_ref() == Some(&msg_scope);
            if matches && !srv.messages.iter().any(|m| m.id == item.id) {
                srv.messages.push(item.clone());
                if reply_to_id > 0 {
                    recompute_thread_counts(&mut srv.messages);
                }
            }
            matches && is_active_tab
        };

        // Replayed / duplicate messages (e.g. tab-switch journal replay) must not
        // re-increment unread counters, show duplicate toasts, or replay sound cues.
        if already_seen {
            return;
        }
        let scoped = self
            .scoped_messages
            .entry((tab_id.clone(), msg_scope))
            .or_default();
        scoped.push(item);
        if reply_to_id > 0 {
            recompute_thread_counts(scoped);
        }

        if let Some(dm_id) = dm_id_opt {
            let srv = &mut self.ui_state.servers[target_idx];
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
                let title = sanitize_display_text(author_name);
                let ts_label = srv
                    .dm_conversations
                    .iter()
                    .find(|d| d.id == dm_id)
                    .map(|d| d.last_timestamp.clone())
                    .unwrap_or_default();
                self.push_notification(&title, &text, &ts_label);
                self.push_toast(&title, &text, ToastTone::Info);
                self.maybe_show_native_toast(&tab_id, &dm_id, &title, &text, true);
                self.play_sound_cue("dm");
            }
        } else if !is_self {
            let srv = &mut self.ui_state.servers[target_idx];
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

    fn project_local_ratchet_message(
        &mut self,
        origin_tab_id: Option<&str>,
        rec: RatchetRecord,
        is_new: bool,
    ) {
        if rec.protocol != RATCHET_PROTOCOL {
            return;
        }
        let target_idx = if let Some(tid) = origin_tab_id.filter(|s| !s.is_empty()) {
            let Some(pos) = self.ui_state.servers.iter().position(|s| s.tab_id == tid) else {
                return;
            };
            pos
        } else {
            let _ = self.ensure_active_server_mut();
            self.ui_state
                .active_server_idx
                .min(self.ui_state.servers.len() - 1)
        };
        let tab_id = self.ui_state.servers[target_idx].tab_id.clone();

        if rec.purpose == "edit" || rec.purpose == "delete" {
            // Skip unaccepted (`pending`/`rejected`/`aborted`) outbound self
            // mutations before marking `rec.key` seen, matching
            // `apply_ratchet_record` in `noxa-client/src/ratchet/session.rs`.
            if rec.is_self && !rec.status.is_empty() && rec.status != "accepted" {
                return;
            }
            if !rec.key.is_empty() {
                let seen = self.seen_ratchet_keys.entry(tab_id.clone()).or_default();
                if !seen.insert(rec.key.clone()) {
                    return;
                }
            }
            let target_lookup = if !rec.reference_key.is_empty() {
                self.ratchet_msg_lookup
                    .get(&(tab_id.clone(), rec.reference_key.clone()))
                    .cloned()
            } else if !rec.reference.is_empty() {
                let sem = ratchet_semantic_key(&rec.sender, &rec.reference);
                self.ratchet_msg_lookup
                    .get(&(tab_id.clone(), sem))
                    .or_else(|| {
                        self.ratchet_msg_lookup
                            .get(&(tab_id.clone(), rec.reference.clone()))
                    })
                    .cloned()
            } else {
                None
            };
            let Some((scope, msg_id)) = target_lookup else {
                // Out-of-order replay (e.g. sender clock skew where delete/edit
                // sorts before the original chat message): retain the change
                // until the target message is projected.
                let queue_key = if !rec.reference_key.is_empty() {
                    Some(rec.reference_key.clone())
                } else if !rec.reference.is_empty() {
                    Some(ratchet_semantic_key(&rec.sender, &rec.reference))
                } else {
                    None
                };
                if let Some(ref_key) = queue_key
                    && (self.pending_ratchet_changes.len() < 1024
                        || self
                            .pending_ratchet_changes
                            .contains_key(&(tab_id.clone(), ref_key.clone())))
                {
                    let list = self
                        .pending_ratchet_changes
                        .entry((tab_id, ref_key))
                        .or_default();
                    if list.len() < 64 {
                        list.push(rec);
                    }
                }
                return;
            };
            self.apply_ratchet_change_to_target(target_idx, &tab_id, &scope, msg_id, &rec);
            return;
        }

        if rec.purpose != "chat" {
            return;
        }
        let plain = ratchet_body_text(&rec.body);
        let is_group = rec.scope == "group";
        let dm_id = if is_group {
            if !rec.conversation.is_empty() {
                rec.conversation.clone()
            } else if !rec.peer.is_empty() {
                rec.peer.clone()
            } else {
                rec.sender.clone()
            }
        } else if !rec.peer.is_empty() {
            rec.peer.clone()
        } else if !rec.conversation.is_empty() {
            rec.conversation.clone()
        } else {
            rec.sender.clone()
        };
        if !rec.key.is_empty() {
            let seen = self.seen_ratchet_keys.entry(tab_id.clone()).or_default();
            if !seen.insert(rec.key.clone()) {
                return;
            }
        }
        let (_, local_uid) = self.self_ids_for_tab(&tab_id, origin_tab_id);
        let author_name = self.ui_state.servers[target_idx]
            .members
            .iter()
            .find(|m| m.unique_id == rec.sender)
            .map(|m| m.nickname.clone())
            .unwrap_or_else(|| shorten_uid(&rec.sender));
        let local_seq = self
            .next_local_ratchet_msg_id
            .fetch_add(1, Ordering::Relaxed);
        let id = LOCAL_RATCHET_MSG_ID_BASE | (local_seq & LOCAL_MSG_ID_SEQ_MASK);
        let sent_at_ms =
            normalize_unix_ms(rec.sent_at.round() as i64).unwrap_or_else(current_unix_ms);
        let timestamp = format_unix_ms_timestamp(sent_at_ms);
        let (clean_text, attachments) = extract_file_attachments(&plain);
        let item = ChatMessageItem {
            id,
            author_uid: rec.sender.clone(),
            author_name: sanitize_display_text(&author_name),
            author_initials: initials_of(&author_name),
            timestamp,
            sent_at_ms,
            text: clean_text,
            is_self: rec.is_self,
            e2ee_state: E2eeBadgeState::Encrypted,
            attachments,
            ..Default::default()
        };
        let msg_scope = ChatScope::Dm(dm_id.clone());
        if !rec.key.is_empty() {
            self.ratchet_msg_lookup
                .insert((tab_id.clone(), rec.key.clone()), (msg_scope.clone(), id));
        }
        if !rec.logical_id.is_empty() {
            let sem = ratchet_semantic_key(&rec.sender, &rec.logical_id);
            self.ratchet_msg_lookup
                .entry((tab_id.clone(), sem))
                .or_insert_with(|| (msg_scope.clone(), id));
            self.ratchet_msg_lookup
                .entry((tab_id.clone(), rec.logical_id.clone()))
                .or_insert_with(|| (msg_scope.clone(), id));
        }
        let is_active_tab = target_idx == self.ui_state.active_server_idx;
        let view_matches = {
            let srv = &mut self.ui_state.servers[target_idx];
            let matches = current_view_scope(srv).as_ref() == Some(&msg_scope);
            if matches {
                srv.messages.push(item.clone());
            }
            matches && is_active_tab
        };
        self.scoped_messages
            .entry((tab_id.clone(), msg_scope))
            .or_default()
            .push(item);

        let srv = &mut self.ui_state.servers[target_idx];
        if let Some(dm) = srv.dm_conversations.iter_mut().find(|d| d.id == dm_id) {
            dm.last_preview = plain.clone();
            dm.e2ee_state = E2eeBadgeState::Encrypted;
            if is_group {
                dm.is_group = true;
                dm.peer_uid.clear();
            }
            if is_new && !rec.is_self && !view_matches {
                dm.unread_count = dm.unread_count.saturating_add(1);
            }
        } else {
            let conv_title = if is_group
                || rec.is_self
                || rec.sender.is_empty()
                || (!local_uid.is_empty() && rec.sender == local_uid)
            {
                dm_id.clone()
            } else {
                author_name.clone()
            };
            srv.dm_conversations.push(DmConversationItem {
                id: dm_id.clone(),
                peer_uid: if is_group {
                    String::new()
                } else {
                    dm_id.clone()
                },
                title: sanitize_display_text(&conv_title),
                is_group,
                last_preview: plain.clone(),
                last_timestamp: String::new(),
                unread_count: u32::from(is_new && !rec.is_self && !view_matches),
                e2ee_state: E2eeBadgeState::Encrypted,
                ..Default::default()
            });
        }
        if is_new && !rec.is_self {
            if !view_matches {
                srv.unread_count = srv.unread_count.saturating_add(1);
            }
            let title = sanitize_display_text(&author_name);
            self.push_notification(&title, &plain, "");
            self.push_toast(&title, &plain, ToastTone::Info);
            self.maybe_show_native_toast(&tab_id, &dm_id, &title, &plain, true);
            self.play_sound_cue("dm");
        }
        if is_new {
            self.sync_unread_tray();
        }
        // Apply any authenticated edit/delete records that arrived before this
        // target chat message (e.g. due to clock skew during history replay).
        let mut pending = Vec::new();
        if !rec.key.is_empty()
            && let Some(mut list) = self
                .pending_ratchet_changes
                .remove(&(tab_id.clone(), rec.key.clone()))
        {
            pending.append(&mut list);
        }
        if !rec.logical_id.is_empty() {
            let sem = ratchet_semantic_key(&rec.sender, &rec.logical_id);
            if let Some(mut list) = self.pending_ratchet_changes.remove(&(tab_id.clone(), sem)) {
                pending.append(&mut list);
            }
            if let Some(mut list) = self
                .pending_ratchet_changes
                .remove(&(tab_id.clone(), rec.logical_id.clone()))
            {
                pending.append(&mut list);
            }
        }
        let target_scope = ChatScope::Dm(dm_id);
        for change in pending {
            self.apply_ratchet_change_to_target(target_idx, &tab_id, &target_scope, id, &change);
        }
    }

    fn apply_ratchet_change_to_target(
        &mut self,
        target_idx: usize,
        tab_id: &str,
        scope: &ChatScope,
        msg_id: u64,
        rec: &RatchetRecord,
    ) {
        // Verify sender ownership so only the original author can mutate
        // their ratchet message.
        if !rec.sender.is_empty() {
            let sender_matches = self
                .scoped_messages
                .get(&(tab_id.to_owned(), scope.clone()))
                .and_then(|msgs| msgs.iter().find(|m| m.id == msg_id))
                .is_some_and(|m| m.author_uid.is_empty() || m.author_uid == rec.sender);
            if !sender_matches {
                return;
            }
        }
        if rec.purpose == "edit" {
            let new_text = ratchet_body_text(&rec.body);
            if new_text.trim().is_empty() {
                return;
            }
            let (clean_text, attachments) = extract_file_attachments(&new_text);
            if let Some(msgs) = self
                .scoped_messages
                .get_mut(&(tab_id.to_owned(), scope.clone()))
                && let Some(m) = msgs.iter_mut().find(|m| m.id == msg_id)
            {
                m.text = clean_text.clone();
                m.attachments = attachments.clone();
                m.edited = true;
            }
            let srv = &mut self.ui_state.servers[target_idx];
            if let Some(m) = srv.messages.iter_mut().find(|m| m.id == msg_id) {
                m.text = clean_text;
                m.attachments = attachments;
                m.edited = true;
            }
            if let ChatScope::Dm(ref dm_id) = *scope {
                let preview = self
                    .scoped_messages
                    .get(&(tab_id.to_owned(), scope.clone()))
                    .and_then(|msgs| msgs.last())
                    .map(|m| m.text.clone())
                    .unwrap_or_default();
                if let Some(dm) = srv.dm_conversations.iter_mut().find(|d| &d.id == dm_id) {
                    dm.last_preview = preview;
                }
            }
        } else {
            if let Some(msgs) = self
                .scoped_messages
                .get_mut(&(tab_id.to_owned(), scope.clone()))
            {
                msgs.retain(|m| m.id != msg_id);
            }
            let srv = &mut self.ui_state.servers[target_idx];
            srv.messages.retain(|m| m.id != msg_id);
            self.ratchet_msg_lookup
                .retain(|(tid, _), (_, id)| !(tid == tab_id && *id == msg_id));
            if let ChatScope::Dm(ref dm_id) = *scope {
                let preview = self
                    .scoped_messages
                    .get(&(tab_id.to_owned(), scope.clone()))
                    .and_then(|msgs| msgs.last())
                    .map(|m| m.text.clone())
                    .unwrap_or_default();
                if let Some(dm) = srv.dm_conversations.iter_mut().find(|d| &d.id == dm_id) {
                    dm.last_preview = preview;
                }
            }
        }
    }

    fn project_decrypted_multidevice_dm(
        &mut self,
        tab_id: &str,
        obj: &Value,
        result: Result<String, String>,
    ) {
        let Some(target_idx) = self
            .ui_state
            .servers
            .iter()
            .position(|s| s.tab_id == tab_id)
        else {
            return;
        };
        let (text, e2ee_state) = match result {
            Ok(plain) => (plain, E2eeBadgeState::Encrypted),
            Err(err) if err.contains("unavailable") || err.contains("untrusted") => {
                (MISSING_KEY_TEXT.to_owned(), E2eeBadgeState::Warning)
            }
            Err(_) => (DECRYPT_FAILED_TEXT.to_owned(), E2eeBadgeState::Warning),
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
        let (self_cid, self_uid) = self.self_ids_for_tab(tab_id, Some(tab_id));
        let is_self = (!self_uid.is_empty() && author_uid == self_uid)
            || (!self_cid.is_empty()
                && obj.get("from_client_id").and_then(Value::as_str) == Some(self_cid.as_str()));
        let id =
            self.allocate_server_msg_id(json_u64(obj.get("id").or_else(|| obj.get("message_id"))));
        let timestamp = obj
            .get("timestamp")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let peer_uid = if is_self {
            obj.get("to_unique_id")
                .and_then(Value::as_str)
                .unwrap_or(author_uid)
        } else {
            author_uid
        };
        let dm_id = obj
            .get("dm_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(if !peer_uid.is_empty() {
                peer_uid
            } else {
                author_name
            })
            .to_owned();
        let msg_scope = ChatScope::Dm(dm_id.clone());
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
        let already_seen = self
            .scoped_messages
            .get(&(tab_id.to_owned(), msg_scope.clone()))
            .is_some_and(|msgs| msgs.iter().any(|m| m.id == item.id));
        let is_active_tab = target_idx == self.ui_state.active_server_idx;
        let view_matches = {
            let srv = &mut self.ui_state.servers[target_idx];
            let matches = current_view_scope(srv).as_ref() == Some(&msg_scope);
            if matches && !srv.messages.iter().any(|m| m.id == item.id) {
                srv.messages.push(item.clone());
            }
            matches && is_active_tab
        };
        if already_seen {
            return;
        }
        self.scoped_messages
            .entry((tab_id.to_owned(), msg_scope))
            .or_default()
            .push(item);
        let srv = &mut self.ui_state.servers[target_idx];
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
            let title = sanitize_display_text(author_name);
            let ts_label = srv
                .dm_conversations
                .iter()
                .find(|d| d.id == dm_id)
                .map(|d| d.last_timestamp.clone())
                .unwrap_or_default();
            self.push_notification(&title, &text, &ts_label);
            self.push_toast(&title, &text, ToastTone::Info);
            self.maybe_show_native_toast(tab_id, &dm_id, &title, &text, true);
            self.play_sound_cue("dm");
        }
        self.sync_unread_tray();
    }

    fn project_channel_joined(&mut self, origin_tab_id: Option<&str>, payload: &Value) {
        let obj = parse_json_payload(payload);
        let channel_id = obj.get("channel_id").and_then(Value::as_i64).unwrap_or(0);
        let target_idx = if let Some(tid) = origin_tab_id.filter(|s| !s.is_empty()) {
            let Some(pos) = self.ui_state.servers.iter().position(|s| s.tab_id == tid) else {
                return;
            };
            pos
        } else {
            let _ = self.ensure_active_server_mut();
            self.ui_state
                .active_server_idx
                .min(self.ui_state.servers.len() - 1)
        };
        let is_active_tab = target_idx == self.ui_state.active_server_idx;
        let (tab_id, committed_call, active_changed) = {
            let srv = &mut self.ui_state.servers[target_idx];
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
        if active_changed && is_active_tab {
            self.refresh_active_server_messages();
        }
        if channel_id > 0 && !tab_id.is_empty() && self.app.connected() {
            self.ensure_channel_history_loaded(&tab_id, channel_id);
        }
        self.play_sound_cue(if channel_id > 0 {
            "own_channel_join"
        } else {
            "own_channel_leave"
        });
        self.sync_voice_controllers();
    }

    fn project_user_joined(&mut self, origin_tab_id: Option<&str>, payload: &Value) {
        let obj = parse_json_payload(payload);
        let raw_uid = obj
            .get("unique_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        let raw_cid = obj
            .get("client_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        let Some(uid) = raw_uid.or(raw_cid).map(str::to_owned) else {
            return;
        };
        let target_idx = if let Some(tid) = origin_tab_id.filter(|s| !s.is_empty()) {
            let Some(pos) = self.ui_state.servers.iter().position(|s| s.tab_id == tid) else {
                return;
            };
            pos
        } else {
            let _ = self.ensure_active_server_mut();
            self.ui_state
                .active_server_idx
                .min(self.ui_state.servers.len() - 1)
        };
        let tab_id = self.ui_state.servers[target_idx].tab_id.clone();
        {
            let map = self.client_id_to_uid.entry(tab_id.clone()).or_default();
            if let Some(cid) = raw_cid {
                map.insert(cid.to_owned(), uid.clone());
            }
            if let Some(u) = raw_uid {
                map.insert(u.to_owned(), uid.clone());
            }
        }
        let nickname =
            sanitize_display_text(obj.get("nickname").and_then(Value::as_str).unwrap_or(&uid));
        let channel_id = obj.get("channel_id").and_then(Value::as_i64).unwrap_or(0);
        let (self_cid, self_uid) = self.self_ids_for_tab(&tab_id, origin_tab_id);
        let is_self = (!self_uid.is_empty()
            && (uid == self_uid || raw_uid == Some(self_uid.as_str())))
            || (!self_cid.is_empty() && (uid == self_cid || raw_cid == Some(self_cid.as_str())));

        let srv = &mut self.ui_state.servers[target_idx];
        if let Some(m) = srv.members.iter_mut().find(|m| m.unique_id == uid) {
            if let Some(cid) = raw_cid {
                m.client_id = cid.to_owned();
            }
            m.nickname = nickname;
            m.voice_channel_id = channel_id;
            m.presence = PresenceStatus::Online;
        } else {
            let initials = initials_of(&nickname);
            srv.members.push(MemberEntry {
                unique_id: uid,
                client_id: raw_cid.unwrap_or_default().to_owned(),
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

    fn project_user_left(&mut self, origin_tab_id: Option<&str>, payload: &Value) {
        let obj = parse_json_payload(payload);
        let Some(idx) = self.resolve_target_tab_idx(origin_tab_id) else {
            return;
        };
        let tab_id = self.ui_state.servers[idx].tab_id.clone();
        let raw_uid = obj
            .get("unique_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        let raw_cid = obj
            .get("client_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        let uid = self.resolve_member_uid(&tab_id, raw_uid, raw_cid);
        if uid.is_empty() {
            return;
        }
        self.ui_state.servers[idx]
            .members
            .retain(|m| m.unique_id != uid);
        if let Some(map) = self.client_id_to_uid.get_mut(&tab_id) {
            if let Some(cid) = raw_cid {
                map.remove(cid);
            }
            map.retain(|_, v| v != &uid);
        }
        self.play_sound_cue("user_leave");
        self.sync_voice_controllers();
    }

    fn project_user_moved(&mut self, origin_tab_id: Option<&str>, payload: &Value) {
        let obj = parse_json_payload(payload);
        let Some(idx) = self.resolve_target_tab_idx(origin_tab_id) else {
            return;
        };
        let tab_id = self.ui_state.servers[idx].tab_id.clone();
        let raw_uid = obj
            .get("unique_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        let raw_cid = obj
            .get("client_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        let uid = self.resolve_member_uid(&tab_id, raw_uid, raw_cid);
        let channel_id = obj.get("channel_id").and_then(Value::as_i64).unwrap_or(0);
        let (self_cid, self_uid) = self.self_ids_for_tab(&tab_id, origin_tab_id);
        let is_self = (!self_uid.is_empty()
            && (uid == self_uid || raw_uid == Some(self_uid.as_str())))
            || (!self_cid.is_empty() && (uid == self_cid || raw_cid == Some(self_cid.as_str())));

        let seeded_audio = self
            .tab_muted_fallback
            .get(&tab_id)
            .copied()
            .unwrap_or((false, false));
        let mut prev_member_ch = 0i64;
        let self_moved = {
            let srv = &mut self.ui_state.servers[idx];
            if let Some(m) = srv.members.iter_mut().find(|m| m.unique_id == uid) {
                prev_member_ch = m.voice_channel_id;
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
                    let call = srv.active_call.get_or_insert_with(|| ActiveCallState {
                        mic_muted: seeded_audio.0,
                        deafened: seeded_audio.1,
                        ..Default::default()
                    });
                    call.label = label;
                } else {
                    srv.active_call = None;
                }
                Some((srv.tab_id.clone(), srv.active_call.clone()))
            } else {
                None
            }
        };
        if let Some((tid, committed_call)) = self_moved {
            if channel_id == 0 {
                self.release_capture_lease_for_tab(&tid);
            }
            self.record_committed_voice(&tid, channel_id, committed_call);
        }
        let my_voice_ch = self.ui_state.servers[idx].voice_channel_id;
        if is_self {
            self.play_sound_cue("own_channel_switch");
        } else if my_voice_ch > 0 && channel_id == my_voice_ch && prev_member_ch != my_voice_ch {
            self.play_sound_cue("user_move_in");
        } else if my_voice_ch > 0 && prev_member_ch == my_voice_ch && channel_id != my_voice_ch {
            self.play_sound_cue("user_move_out");
        }
        self.sync_voice_controllers();
    }

    fn project_speaking_changed(&mut self, origin_tab_id: Option<&str>, payload: &Value) {
        let obj = parse_json_payload(payload);
        let Some(idx) = self.resolve_target_tab_idx(origin_tab_id) else {
            return;
        };
        let tab_id = self.ui_state.servers[idx].tab_id.clone();
        let raw_uid = obj
            .get("unique_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        let raw_cid = obj
            .get("client_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        let uid = self.resolve_member_uid(&tab_id, raw_uid, raw_cid);
        let speaking = obj
            .get("speaking")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if !uid.is_empty()
            && let Some(m) = self.ui_state.servers[idx]
                .members
                .iter_mut()
                .find(|m| m.unique_id == uid)
        {
            m.speaking = speaking;
        }
        self.sync_voice_controllers();
    }

    fn project_audio_state_changed(&mut self, origin_tab_id: Option<&str>, payload: &Value) {
        let obj = parse_json_payload(payload);
        let Some(idx) = self.resolve_target_tab_idx(origin_tab_id) else {
            return;
        };
        let tab_id = self.ui_state.servers[idx].tab_id.clone();
        let raw_uid = obj
            .get("unique_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        let raw_cid = obj
            .get("client_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        let uid = self.resolve_member_uid(&tab_id, raw_uid, raw_cid);
        let muted = obj.get("muted").and_then(Value::as_bool);
        let server_muted = obj.get("server_muted").and_then(Value::as_bool);
        let deafened = obj.get("deafened").and_then(Value::as_bool);
        let (self_cid, self_uid) = self.self_ids_for_tab(&tab_id, origin_tab_id);
        let is_self = uid.is_empty()
            || (!self_uid.is_empty() && (uid == self_uid || raw_uid == Some(self_uid.as_str())))
            || (!self_cid.is_empty() && (uid == self_cid || raw_cid == Some(self_cid.as_str())));

        let srv = &mut self.ui_state.servers[idx];
        if !uid.is_empty()
            && let Some(m) = srv.members.iter_mut().find(|m| m.unique_id == uid)
        {
            if let Some(v) = muted {
                m.muted = v;
            }
            if let Some(v) = server_muted {
                m.server_muted = v;
            }
            if let Some(v) = deafened {
                m.deafened = v;
            }
        }
        if is_self {
            let entry = self
                .tab_muted_fallback
                .entry(tab_id.clone())
                .or_insert((false, false));
            if let Some(v) = muted {
                entry.0 = v;
            }
            if let Some(v) = deafened {
                entry.1 = v;
            }
            if let Some(call) = srv.active_call.as_mut() {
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

    fn project_ft_progress(&mut self, origin_tab_id: Option<&str>, payload: &Value) {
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
        if let Some(idx) = self.resolve_target_tab_idx(origin_tab_id) {
            let tab_id = self.ui_state.servers[idx].tab_id.clone();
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
            for msg in &mut self.ui_state.servers[idx].messages {
                update_att(msg);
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
        let Some((origin_tab_id, origin_conv)) = self.toast_origins.remove(&activation.token)
        else {
            self.push_toast(
                "Notification expired",
                "Could not match notification to an active server tab.",
                ToastTone::Error,
            );
            return;
        };
        let Some(tab_idx) = self
            .ui_state
            .servers
            .iter()
            .position(|s| s.tab_id == origin_tab_id)
        else {
            self.push_toast(
                "Notification expired",
                "The originating server tab is no longer open; notification action ignored.",
                ToastTone::Error,
            );
            return;
        };

        let conv = if !origin_conv.is_empty() {
            origin_conv
        } else {
            activation.conversation
        };

        if activation.action == "read" {
            if !conv.is_empty()
                && let Some(srv) = self.ui_state.servers.get_mut(tab_idx)
                && let Some(dm) = srv.dm_conversations.iter_mut().find(|d| d.id == conv)
            {
                srv.unread_count = srv.unread_count.saturating_sub(dm.unread_count);
                dm.unread_count = 0;
            }
            self.sync_unread_tray();
            return;
        }

        if activation.action == "reply" && !activation.reply.trim().is_empty() {
            if !self.dm_e2ee_supported {
                let err = "E2EE direct-message encryption hooks are not configured in this headless host build.";
                if let Some(srv) = self.ui_state.servers.get_mut(tab_idx) {
                    srv.send_error = Some(err.to_owned());
                }
                self.push_toast("Direct messages unavailable", err, ToastTone::Error);
                return;
            }
            self.ui_state.active_server_idx = tab_idx;
            self.app.set_active_tab(&origin_tab_id);
            if !conv.is_empty()
                && let Some(srv) = self.ui_state.servers.get_mut(tab_idx)
            {
                srv.center_mode = CenterViewMode::DirectMessages;
                srv.composer_scope = ComposerScope::Direct;
                srv.active_dm_id = Some(conv.clone());
                if let Some(dm) = srv.dm_conversations.iter_mut().find(|d| d.id == conv) {
                    srv.unread_count = srv.unread_count.saturating_sub(dm.unread_count);
                    dm.unread_count = 0;
                }
            }
            self.refresh_active_server_messages();
            self.sync_unread_tray();
            self.send_message_for_tab(
                origin_tab_id,
                0,
                Some(conv),
                ComposerScope::Direct,
                activation.reply,
                None,
            );
            return;
        }

        self.ui_state.active_server_idx = tab_idx;
        self.app.set_active_tab(&origin_tab_id);
        if !conv.is_empty()
            && conv != "general"
            && let Some(srv) = self.ui_state.servers.get_mut(tab_idx)
        {
            srv.center_mode = CenterViewMode::DirectMessages;
            if self.dm_e2ee_supported {
                srv.composer_scope = ComposerScope::Direct;
            }
            srv.active_dm_id = Some(conv.clone());
            if let Some(dm) = srv.dm_conversations.iter_mut().find(|d| d.id == conv) {
                srv.unread_count = srv.unread_count.saturating_sub(dm.unread_count);
                dm.unread_count = 0;
            }
            self.refresh_active_server_messages();
            self.sync_unread_tray();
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
                if self.ui_state.active_server().is_some() {
                    self.dispatch_ui_action(UiAction::RetryTabConnection);
                } else if !self.ui_state.login.connecting {
                    let recent = self.app.get_settings().recents.first().cloned();
                    if let Some(rec) = recent {
                        self.dispatch_ui_action(UiAction::ConnectSubmit {
                            addr: rec.addr,
                            nickname: rec.nickname,
                            display_name: rec.display_name,
                            password: String::new(),
                            server_password: String::new(),
                            remember_password: true,
                            guest_mode: false,
                        });
                    } else {
                        self.ui_state.show_login = true;
                        self.host.show_from_tray();
                        self.host.focus();
                    }
                }
            }
            "tray_mute" => self.dispatch_ui_action(UiAction::ToggleMicMute),
            "tray_deafen" => self.dispatch_ui_action(UiAction::ToggleDeafen),
            "tray_show_window" => {
                self.tray.mark_shown();
                self.host.show_from_tray();
                self.host.focus();
            }
            "tray_toggle_window" => self.tray.toggle_window(),
            "tray_registration_lost" => {
                self.host.set_os_tray(false);
                if self.host.is_hidden() {
                    self.tray.mark_shown();
                    self.host.show_from_tray();
                    self.host.focus();
                }
            }
            "tray_registration_restored" => {
                self.host.set_os_tray(true);
            }
            "tray_quit" => self.host.close(),
            _ => {}
        }
    }

    fn apply_async_outcome(&mut self, outcome: BridgeAsyncOutcome) {
        match outcome {
            BridgeAsyncOutcome::ConnectCompleted {
                attempt_id,
                reconnect_tab_id,
                addr,
                nickname,
                result,
            } => {
                let matches_pending = self
                    .pending_connect
                    .as_ref()
                    .is_some_and(|p| p.attempt_id == attempt_id);
                let owns_login_form = matches_pending
                    || (reconnect_tab_id.is_none() && self.pending_connect.is_none());
                if owns_login_form {
                    self.ui_state.login.connecting = false;
                }
                let reconnect_creds = reconnect_tab_id
                    .as_ref()
                    .and_then(|rt| self.in_flight_reconnect_creds.remove(rt));
                if result.error.is_empty() {
                    let completed_pending = if matches_pending {
                        self.pending_connect.take()
                    } else {
                        None
                    };
                    let completed_display_name =
                        completed_pending.as_ref().map(|p| p.display_name.clone());
                    if !result.tab_id.is_empty() && self.closed_tab_ids.contains(&result.tab_id) {
                        if matches_pending {
                            self.ui_state.connect_splash = None;
                        }
                        // Stale connect completion for a tab already closed by the user:
                        // drop it cleanly instead of resurrecting a ghost tab.
                        if self.app.tab_cm_by_id(&result.tab_id).is_some() {
                            let app = Arc::clone(&self.app);
                            let stale_tab = result.tab_id;
                            let _ = self.spawn_task(async move {
                                app.disconnect_tab(&stale_tab).await;
                            });
                        }
                        return;
                    }
                    let reconnected_tab_id = reconnect_tab_id.or_else(|| {
                        completed_pending
                            .as_ref()
                            .and_then(|p| p.reconnect_tab_id.clone())
                    });
                    if let Some(pending) = completed_pending
                        && !pending.guest_mode
                        && pending.remember_password
                        && (!pending.password.is_empty() || !pending.server_password.is_empty())
                        && pending.addr == addr
                        && pending.nickname == nickname
                        && let Some(ref store) = self.login_password_store
                        && store.is_available()
                    {
                        let creds = LoginPasswords {
                            password: (*pending.password).clone(),
                            server_password: (*pending.server_password).clone(),
                        };
                        let save_err = store.save(&addr, &nickname, &creds).err();
                        if let Some(err) = save_err {
                            self.push_toast(
                                "Saved password",
                                &format!("Could not save password: {err}"),
                                ToastTone::Warn,
                            );
                        }
                    }
                    if owns_login_form {
                        self.ui_state.login.error = None;
                        self.ui_state.login.error_category = None;
                        self.ui_state.login.error_field = None;
                        self.ui_state.login.error_technical_details = None;
                        self.ui_state.login.tofu_prompt = None;
                        if matches_pending {
                            if self.ui_state.login.rules_prompt.is_some() {
                                self.ui_state.connect_splash = None;
                            } else if let Some(splash) = self.ui_state.connect_splash.as_mut() {
                                splash.settle();
                            }
                        }
                        if self.ui_state.login.rules_prompt.is_none()
                            && self.ui_state.login.tofu_prompt.is_none()
                        {
                            self.ui_state.show_login = false;
                        }
                    }
                    let existing_tab = self.ui_state.servers.iter_mut().find(|s| {
                        s.tab_id == result.tab_id
                            || reconnected_tab_id
                                .as_deref()
                                .is_some_and(|rt| s.tab_id == rt)
                    });
                    // `App::reconnect_tab` emits `snapshot` (which clears `srv.reconnecting`)
                    // before returning `ConnectCompleted`, so include `reconnected_tab_id`.
                    let mut was_reconnecting = reconnected_tab_id.is_some();
                    if let Some(existing) = existing_tab {
                        was_reconnecting = was_reconnecting
                            || existing.reconnecting
                            || (!existing.connected && existing.connection_overlay.is_some());
                        if !result.tab_id.is_empty() {
                            existing.tab_id = result.tab_id.clone();
                        }
                        existing.connected = true;
                        existing.reconnecting = false;
                        existing.connection_overlay = None;
                    } else {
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
                    self.cancel_tab_reconnect(&result.tab_id);
                    self.reconnect_disabled_tabs.remove(&result.tab_id);
                    if let Some(ref rtid) = reconnected_tab_id {
                        self.reconnect_disabled_tabs.remove(rtid);
                    }
                    self.play_sound_cue(if was_reconnecting {
                        "connection_reconnected"
                    } else {
                        "connection_connected"
                    });
                    // Ensure the Olm ratchet session initializes on authenticated
                    // Olm-capable tabs (even before any inbox doorbell arrives)
                    // and that the global chat scope key (0) is published.
                    let mut server_recommends_update = false;
                    if let Some(cm) = self
                        .app
                        .tab_cm_by_id(&result.tab_id)
                        .or_else(|| self.app.cm_load())
                    {
                        self.app.notify_authenticated(&cm);
                        let snap = cm.session_snapshot();
                        server_recommends_update = !noxa_client::runtime::recommended_update(
                            &snap.recommended_version,
                            &noxa_version::string(),
                        )
                        .is_empty();
                        if cm.scope_keys().current(0).is_none() {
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
                    }
                    let update_settings = self.app.get_settings();
                    if (was_reconnecting && update_settings.updates_check_on_reconnect)
                        || (server_recommends_update
                            && update_settings.updates_auto_install
                            && !self.update_restored)
                    {
                        let _ = self.trigger_quiet_update_check();
                    }
                    if !result.tab_id.is_empty() {
                        if was_reconnecting {
                            self.channel_history_loaded
                                .retain(|(t, _)| t != &result.tab_id);
                            self.conversation_history_loaded
                                .retain(|(t, _)| t != &result.tab_id);
                            self.conversations_loaded_tabs.remove(&result.tab_id);
                        }
                        if let Some(ch_id) = self
                            .ui_state
                            .servers
                            .iter()
                            .find(|s| s.tab_id == result.tab_id)
                            .map(|s| s.active_channel_id)
                            && ch_id > 0
                        {
                            self.ensure_channel_history_loaded(&result.tab_id, ch_id);
                        }
                        self.ensure_dm_and_conversations_loaded(&result.tab_id);
                    }
                    let now_sec = current_unix_ms().div_euclid(1000);
                    if let Ok(updated) = self.app.update_settings(|s| {
                        let recent_display_name =
                            completed_display_name.clone().unwrap_or_else(|| {
                                s.recents
                                    .iter()
                                    .find(|r| r.addr == addr && r.nickname == nickname)
                                    .map(|r| r.display_name.clone())
                                    .unwrap_or_default()
                            });
                        s.recents
                            .retain(|r| !(r.addr == addr && r.nickname == nickname));
                        s.recents.insert(
                            0,
                            RecentServer {
                                addr: addr.clone(),
                                nickname: nickname.clone(),
                                display_name: recent_display_name,
                                last_used: now_sec,
                            },
                        );
                        s.recents.truncate(10);
                    }) {
                        *self
                            .settings_snapshot
                            .lock()
                            .unwrap_or_else(|e| e.into_inner()) = updated.clone();
                        self.ui_state.login.recents = updated.recents.clone();
                        self.ui_state.settings_draft.settings.recents = updated.recents.clone();
                        if let Some(ref mut committed) =
                            self.ui_state.settings_draft.committed_snapshot
                        {
                            committed.recents = updated.recents;
                        }
                    }
                } else if let Some(fp) = extract_presented_fingerprint(&result.error) {
                    let previous_fingerprint = self.lookup_previous_fingerprint(&addr);
                    if matches_pending {
                        self.ui_state.connect_splash = None;
                    }
                    if owns_login_form
                        || (self.pending_connect.is_none()
                            && self.ui_state.login.tofu_prompt.is_none())
                    {
                        if let Some(creds) = reconnect_creds {
                            self.pending_reconnect_tofu = Some(creds);
                        }
                        self.ui_state.login.error = Some(result.error);
                        self.ui_state.login.tofu_prompt = Some(TofuPrompt {
                            server_addr: addr,
                            fingerprint: fp,
                            previous_fingerprint,
                            trust_status: TrustStatus::Mismatch,
                        });
                        self.ui_state.show_login = true;
                    } else if let Some(rtab) = reconnect_tab_id {
                        if let Some(srv) =
                            self.ui_state.servers.iter_mut().find(|s| s.tab_id == rtab)
                        {
                            srv.connected = false;
                            srv.reconnecting = false;
                            srv.connection_overlay = Some(ConnectionOverlayState::Disconnected {
                                reason: Some(result.error.clone()),
                            });
                        }
                        self.push_toast("Certificate changed", &result.error, ToastTone::Error);
                    }
                    self.play_sound_cue("connection_failed");
                } else {
                    let pending_reconnect = if matches_pending {
                        self.ui_state.connect_splash = None;
                        self.pending_connect.take().and_then(|p| p.reconnect_tab_id)
                    } else {
                        None
                    };
                    let failed_reconnect_tab = reconnect_tab_id.or(pending_reconnect);
                    if let Some(rtab) = failed_reconnect_tab {
                        let should_retry = !result.terminal
                            && !self.reconnect_disabled_tabs.contains(&rtab)
                            && self.app.get_settings().reconnect_on_loss
                            && self
                                .ui_state
                                .servers
                                .iter()
                                .any(|s| s.tab_id == rtab && !s.connected && s.reconnecting);
                        if should_retry {
                            let next_attempt = self
                                .reconnect_attempt_by_tab
                                .get(&rtab)
                                .copied()
                                .unwrap_or(1)
                                .saturating_add(1);
                            self.schedule_tab_reconnect(rtab, next_attempt);
                        } else if let Some(srv) =
                            self.ui_state.servers.iter_mut().find(|s| s.tab_id == rtab)
                        {
                            srv.connected = false;
                            srv.reconnecting = false;
                            srv.connection_overlay = Some(ConnectionOverlayState::Disconnected {
                                reason: Some(result.error.clone()),
                            });
                        }
                    } else {
                        self.ui_state.login.error = Some(result.error.clone());
                    }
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
                    && let Some(srv) = self
                        .ui_state
                        .servers
                        .iter_mut()
                        .find(|s| s.tab_id == tab_id)
                {
                    if let Some(call) = srv.active_call.as_mut()
                        && call.connection_phase == CallConnectionPhase::Connecting
                    {
                        call.connection_phase = CallConnectionPhase::Connected;
                    }
                    let call_clone = srv.active_call.clone();
                    self.committed_voice
                        .insert(tab_id, (channel_id, call_clone));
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
            BridgeAsyncOutcome::RulesAcceptResult {
                tab_id,
                version,
                result,
            } => {
                let matches_prompt = self
                    .ui_state
                    .login
                    .rules_prompt
                    .as_ref()
                    .is_some_and(|p| p.version == version)
                    && self.rules_prompt_tab_id.as_deref().unwrap_or("") == tab_id;
                if !matches_prompt {
                    return;
                }
                match result {
                    Ok(()) => {
                        self.ui_state.login.rules_prompt = None;
                        self.rules_prompt_tab_id = None;
                        if !self.ui_state.servers.is_empty()
                            && self.ui_state.login.tofu_prompt.is_none()
                        {
                            self.ui_state.show_login = false;
                        }
                        self.push_toast(
                            "Server rules",
                            "Accepted server rules.",
                            ToastTone::Success,
                        );
                    }
                    Err(err) => {
                        self.push_toast("Server rules", &err, ToastTone::Error);
                    }
                }
            }
            BridgeAsyncOutcome::RoleStateLoaded { tab_id, result } => match result {
                Ok(state) => {
                    if self.ui_state.servers.iter().any(|s| s.tab_id == tab_id) {
                        self.apply_role_state(&tab_id, &state);
                    }
                }
                Err(err) => {
                    self.ui_state.admin_panel.status_message = Some(err.clone());
                    self.push_toast("Roles", &err, ToastTone::Error);
                }
            },
            BridgeAsyncOutcome::RoleUpdateCompleted {
                tab_id,
                role_id,
                updated_role,
                previous_capabilities,
                result,
            } => match result {
                Ok(new_revision) => {
                    if self.ui_state.servers.iter().any(|s| s.tab_id == tab_id) {
                        self.role_policy_revision
                            .insert(tab_id.clone(), new_revision);
                        self.server_roles_by_tab
                            .entry(tab_id)
                            .or_default()
                            .insert(updated_role.id, updated_role);
                    }
                    let msg = "Role permissions updated".to_owned();
                    self.ui_state.admin_panel.status_message = Some(msg.clone());
                    self.push_toast("Roles", &msg, ToastTone::Success);
                }
                Err(err) => {
                    if self
                        .ui_state
                        .active_server()
                        .is_some_and(|s| s.tab_id == tab_id)
                        && let Some(role) = self
                            .ui_state
                            .admin_panel
                            .roles
                            .iter_mut()
                            .find(|r| r.id == role_id)
                    {
                        role.capabilities = previous_capabilities;
                    }
                    self.ui_state.admin_panel.status_message = Some(err.clone());
                    self.push_toast("Roles", &err, ToastTone::Error);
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
            BridgeAsyncOutcome::UpdateCheckCompleted { seq, result, quiet } => {
                if seq == self.update_check_seq {
                    self.quiet_update_check_in_flight = false;
                }
                if seq != self.update_check_seq
                    || (quiet && self.ui_state.dialog == DialogState::Updater)
                    || matches!(
                        self.ui_state.updater.phase,
                        UpdaterPhase::Downloading
                            | UpdaterPhase::Verifying
                            | UpdaterPhase::Installing
                            | UpdaterPhase::ReadyToRestart
                    )
                {
                    return;
                }
                match result {
                    Ok(info) if info.available => {
                        self.ui_state.updater.visible = true;
                        self.ui_state.updater.phase = UpdaterPhase::Available;
                        self.ui_state.updater.cancelling = false;
                        self.ui_state.updater.shown_progress_ratio = None;
                        self.ui_state.updater.tween_target_ratio = None;
                        self.ui_state.updater.current_version = noxa_version::string();
                        self.ui_state.updater.target_version = info.version.clone();
                        self.ui_state.updater.is_patch = !info.patch_url.is_empty();
                        self.ui_state.updater.total_bytes =
                            u64::try_from(info.size.max(0)).unwrap_or(0);
                        self.ui_state.updater.error_message = None;
                        let clear_for_auto_popup = self.ui_state.dialog == DialogState::None
                            && self.ui_state.login.tofu_prompt.is_none()
                            && self.ui_state.login.rules_prompt.is_none()
                            && self
                                .ui_state
                                .connect_splash
                                .as_ref()
                                .is_none_or(|s| s.settled)
                            && self.ui_state.update_intro.is_none()
                            && !self.ui_state.update_transition_blocking;
                        if quiet && clear_for_auto_popup {
                            self.ui_state.dialog = DialogState::Updater;
                            if self.app.get_settings().updates_auto_install && !self.update_restored
                            {
                                self.ui_state.updater.auto_install_secs = Some(5.0);
                            }
                        } else if !quiet {
                            self.ui_state.updater.auto_install_secs = None;
                        }
                        self.last_update_info = Some(info);
                    }
                    Ok(_) => {
                        self.last_update_info = None;
                        self.ui_state.updater.phase = UpdaterPhase::Idle;
                        self.ui_state.updater.cancelling = false;
                        self.ui_state.updater.auto_install_secs = None;
                        self.ui_state.updater.error_message = None;
                        if !quiet {
                            self.push_toast("Updates", "noXa is up to date.", ToastTone::Info);
                        }
                    }
                    Err(err) => {
                        self.last_update_info = None;
                        self.ui_state.updater.cancelling = false;
                        self.ui_state.updater.auto_install_secs = None;
                        if quiet {
                            self.ui_state.updater.phase = UpdaterPhase::Idle;
                            self.ui_state.updater.error_message = None;
                            tracing::debug!(error = %err, "startup quiet update check failed");
                        } else {
                            self.ui_state.updater.phase = UpdaterPhase::Error;
                            self.ui_state.updater.error_message = Some(err.clone());
                            self.push_toast("Update check failed", &err, ToastTone::Error);
                        }
                    }
                }
            }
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
                        (((downloaded as f64) / (total as f64)).clamp(0.0, 1.0) * 100.0) as f32;
                }
                self.ui_state.updater.speed_bps = speed_bps;
            }
            BridgeAsyncOutcome::UpdatePhaseChanged { phase } => {
                self.ui_state.updater.phase = phase;
                if matches!(
                    phase,
                    UpdaterPhase::Verifying
                        | UpdaterPhase::Installing
                        | UpdaterPhase::ReadyToRestart
                ) {
                    self.ui_state.updater.progress_pct = 100.0;
                    if self.ui_state.updater.total_bytes > 0 {
                        self.ui_state.updater.downloaded_bytes = self.ui_state.updater.total_bytes;
                    }
                }
            }
            BridgeAsyncOutcome::UpdateDownloadCompleted { result } => match result {
                Ok(()) => {
                    self.ui_state.updater.phase = UpdaterPhase::ReadyToRestart;
                    self.ui_state.updater.cancelling = false;
                    self.ui_state.updater.progress_pct = 100.0;
                    if self.ui_state.updater.total_bytes > 0 {
                        self.ui_state.updater.downloaded_bytes = self.ui_state.updater.total_bytes;
                    }
                    self.ui_state.updater.error_message = None;
                    let should_auto_restart =
                        std::mem::take(&mut self.auto_install_download_active)
                            && self.app.get_settings().updates_auto_install
                            && !self.update_restored;
                    if should_auto_restart {
                        self.dispatch_ui_action(UiAction::RestartToApplyUpdate);
                    } else {
                        self.push_toast(
                            "Update ready",
                            "Verified update staged; restart to apply.",
                            ToastTone::Success,
                        );
                    }
                }
                Err(err) => {
                    self.auto_install_download_active = false;
                    self.ui_state.updater.phase = UpdaterPhase::Error;
                    self.ui_state.updater.cancelling = false;
                    self.ui_state.updater.error_message = Some(err.clone());
                    self.push_toast("Update download failed", &err, ToastTone::Error);
                }
            },
            BridgeAsyncOutcome::UpdateApplyFailed { error } => {
                self.ui_state.updater.phase = UpdaterPhase::Error;
                self.ui_state.updater.cancelling = false;
                self.ui_state.updater.error_message = Some(error.clone());
                self.push_toast("Update restart failed", &error, ToastTone::Error);
            }
            BridgeAsyncOutcome::BenchmarkCompleted { summary } => {
                self.push_toast("Connection benchmark", &summary, ToastTone::Info);
            }
            BridgeAsyncOutcome::DevicesLoaded { tab_id, result } => {
                let is_active = self
                    .ui_state
                    .active_server()
                    .is_some_and(|s| s.tab_id == tab_id);
                if !is_active {
                    return;
                }
                match result {
                    Ok(devices) => {
                        self.ui_state.settings_draft.linked_devices = devices
                            .into_iter()
                            .map(|d| LinkedDeviceEntry {
                                device_id: d.device_id,
                                label: if d.name.is_empty() { d.kind } else { d.name },
                                fingerprint: shorten_uid(&d.ed25519_public),
                                last_seen: if d.last_seen_at > 0 {
                                    d.last_seen_at.to_string()
                                } else {
                                    String::new()
                                },
                                is_current: d.current,
                                verified: d.confirmed || d.first_device,
                            })
                            .collect();
                    }
                    Err(err) => {
                        self.push_toast("Linked devices", &err, ToastTone::Warn);
                    }
                }
            }
            BridgeAsyncOutcome::DeviceRevokeCompleted {
                tab_id,
                device_id,
                result,
            } => match result {
                Ok(()) => {
                    if self
                        .ui_state
                        .active_server()
                        .is_some_and(|s| s.tab_id == tab_id)
                    {
                        self.ui_state
                            .settings_draft
                            .linked_devices
                            .retain(|d| d.device_id != device_id);
                    }
                    self.push_toast(
                        "Device revoked",
                        &format!("Revoked linked device {device_id}"),
                        ToastTone::Success,
                    );
                }
                Err(err) => {
                    self.push_toast("Device revocation failed", &err, ToastTone::Error);
                }
            },
            BridgeAsyncOutcome::IdentityExportCompleted { result } => match result {
                Ok(saved) => {
                    let msg = format!("Encrypted identity backup saved to {}", saved.display());
                    self.ui_state.settings_draft.save_status = Some(msg.clone());
                    self.push_toast("Identity exported", &msg, ToastTone::Success);
                }
                Err(err) => {
                    self.ui_state.settings_draft.save_status = Some(err.clone());
                    self.push_toast("Identity export failed", &err, ToastTone::Error);
                }
            },
            BridgeAsyncOutcome::MultiDeviceDmDecrypted {
                tab_id,
                payload,
                result,
            } => {
                self.project_decrypted_multidevice_dm(&tab_id, &payload, result);
            }
            BridgeAsyncOutcome::ChannelHistoryLoaded {
                tab_id,
                channel_id,
                before_id: _,
                result,
            } => {
                self.channel_history_in_flight
                    .remove(&(tab_id.clone(), channel_id));
                if !self.ui_state.servers.iter().any(|s| s.tab_id == tab_id) {
                    return;
                }
                match result {
                    Ok(resp) => {
                        self.channel_history_loaded
                            .insert((tab_id.clone(), channel_id));
                        self.merge_channel_history(&tab_id, channel_id, resp.messages);
                    }
                    Err(err) => {
                        tracing::warn!(
                            tab_id = %tab_id,
                            channel_id,
                            error = %err,
                            "loading channel chat history failed"
                        );
                    }
                }
            }
            BridgeAsyncOutcome::LocalDmHistoryLoaded { tab_id, result } => match result {
                Ok(peers) => {
                    self.merge_local_dm_history(&tab_id, peers);
                }
                Err(err) => {
                    self.dm_history_loaded_tabs.remove(&tab_id);
                    tracing::debug!(
                        tab_id = %tab_id,
                        error = %err,
                        "local DM history context changed before load finished"
                    );
                }
            },
            BridgeAsyncOutcome::ConversationsLoaded { tab_id, result } => match result {
                Ok(res) => {
                    self.merge_conversations_list(&tab_id, res.conversations);
                }
                Err(err) => {
                    self.conversations_loaded_tabs.remove(&tab_id);
                    tracing::debug!(
                        tab_id = %tab_id,
                        error = %err,
                        "loading private conversations failed"
                    );
                }
            },
            BridgeAsyncOutcome::ConversationHistoryLoaded {
                tab_id,
                conversation_id,
                result,
            } => {
                if !self.ui_state.servers.iter().any(|s| s.tab_id == tab_id) {
                    return;
                }
                match result {
                    Ok(res) => {
                        self.conversation_history_loaded
                            .insert((tab_id.clone(), conversation_id.clone()));
                        self.merge_conversation_history(&tab_id, &conversation_id, res.messages);
                    }
                    Err(err) => {
                        tracing::warn!(
                            tab_id = %tab_id,
                            conversation_id = %conversation_id,
                            error = %err,
                            "loading private group history failed"
                        );
                    }
                }
            }
            BridgeAsyncOutcome::ScreenShareSourcesLoaded {
                scan_gen,
                sources,
                error,
            } => {
                let picker = &mut self.ui_state.screen_share_picker;
                if picker.scan_gen != scan_gen {
                    return;
                }
                picker.loading = false;
                picker.error = error;
                picker.sources = sources;
                picker.scan_gen = picker.scan_gen.wrapping_add(1);
                if picker
                    .selected_source_id
                    .as_ref()
                    .is_none_or(|sel| !picker.sources.iter().any(|s| &s.id == sel))
                {
                    picker.selected_source_id = picker
                        .sources
                        .iter()
                        .find(|s| s.is_display && s.primary)
                        .or_else(|| picker.sources.first())
                        .map(|s| s.id.clone());
                }
            }
            BridgeAsyncOutcome::ReconnectTimerFired { tab_id, attempt } => {
                self.reconnect_tasks_by_tab.remove(&tab_id);
                if !self.app.get_settings().reconnect_on_loss {
                    return;
                }
                let target = self
                    .ui_state
                    .servers
                    .iter_mut()
                    .find(|s| s.tab_id == tab_id && !s.connected && s.reconnecting)
                    .map(|srv| {
                        srv.connection_overlay = Some(ConnectionOverlayState::Reconnecting {
                            attempt,
                            next_retry_secs: None,
                        });
                        (srv.addr.clone(), srv.nickname.clone())
                    });
                if let Some((addr, nick)) = target {
                    self.play_sound_cue("connection_reconnecting");
                    let (pwd, server_pwd) = self
                        .login_password_store
                        .as_ref()
                        .filter(|s| s.is_available())
                        .and_then(|s| s.load(&addr, &nick).ok())
                        .map(|p| {
                            (
                                Zeroizing::new(p.password.clone()),
                                Zeroizing::new(p.server_password.clone()),
                            )
                        })
                        .unwrap_or_else(|| {
                            (Zeroizing::new(String::new()), Zeroizing::new(String::new()))
                        });
                    self.start_reconnect_tab(tab_id, addr, nick, pwd, server_pwd);
                }
            }
            BridgeAsyncOutcome::BansLoaded { tab_id, result } => {
                if !self
                    .ui_state
                    .active_server()
                    .is_some_and(|s| s.tab_id == tab_id)
                {
                    return;
                }
                match result {
                    Ok(resp) => {
                        self.ui_state.admin_panel.bans = resp
                            .bans
                            .into_iter()
                            .map(|b| BanEntry {
                                id: b.id.to_string(),
                                target_name: sanitize_display_text(&b.value),
                                reason: sanitize_display_text(&b.reason),
                                expires_at: if b.expires_at > 0 {
                                    format_unix_ms_timestamp(
                                        normalize_unix_ms(b.expires_at).unwrap_or(0),
                                    )
                                } else {
                                    "Permanent".to_owned()
                                },
                            })
                            .collect();
                    }
                    Err(err) => {
                        self.ui_state.admin_panel.status_message = Some(err);
                    }
                }
            }
            BridgeAsyncOutcome::AuditLogLoaded { tab_id, result } => {
                if !self
                    .ui_state
                    .active_server()
                    .is_some_and(|s| s.tab_id == tab_id)
                {
                    return;
                }
                match result {
                    Ok(resp) => {
                        self.ui_state.admin_panel.audit_entries = resp
                            .entries
                            .into_iter()
                            .map(|e| AuditLogEntry {
                                timestamp: if e.created_at > 0 {
                                    format_unix_ms_timestamp(
                                        normalize_unix_ms(e.created_at).unwrap_or(0),
                                    )
                                } else {
                                    String::new()
                                },
                                actor: sanitize_display_text(&e.actor),
                                action: sanitize_display_text(&e.action),
                                detail: if e.target.is_empty() {
                                    sanitize_display_text(&e.detail)
                                } else if e.detail.is_empty() {
                                    sanitize_display_text(&e.target)
                                } else {
                                    format!(
                                        "{} — {}",
                                        sanitize_display_text(&e.target),
                                        sanitize_display_text(&e.detail)
                                    )
                                },
                            })
                            .collect();
                    }
                    Err(err) => {
                        self.ui_state.admin_panel.status_message = Some(err);
                    }
                }
            }
            BridgeAsyncOutcome::WebhooksLoaded {
                tab_id,
                channel_id,
                result,
            } => {
                self.sync_admin_panel_active_tab();
                if !self
                    .ui_state
                    .active_server()
                    .is_some_and(|s| s.tab_id == tab_id && s.active_channel_id == channel_id)
                    || self.webhooks_channel_id != channel_id
                {
                    return;
                }
                match result {
                    Ok(resp) => {
                        let ch_names: HashMap<i64, String> = self
                            .ui_state
                            .active_server()
                            .map(|s| s.channels.iter().map(|c| (c.id, c.name.clone())).collect())
                            .unwrap_or_default();
                        self.webhook_channel_by_id.clear();
                        self.ui_state.admin_panel.webhooks = resp
                            .hooks
                            .into_iter()
                            .map(|h| {
                                let id_str = h.id.to_string();
                                self.webhook_channel_by_id
                                    .insert(id_str.clone(), h.channel_id);
                                WebhookEntry {
                                    id: id_str,
                                    name: sanitize_display_text(&h.name),
                                    channel_name: ch_names
                                        .get(&h.channel_id)
                                        .cloned()
                                        .unwrap_or_else(|| format!("channel-{}", h.channel_id)),
                                    enabled: true,
                                }
                            })
                            .collect();
                    }
                    Err(err) => {
                        self.webhook_channel_by_id.clear();
                        self.ui_state.admin_panel.webhooks.clear();
                        self.ui_state.admin_panel.status_message = Some(err);
                    }
                }
            }
            BridgeAsyncOutcome::ChannelInviteLoaded {
                tab_id,
                channel_id,
                notify_on_success,
                result,
            } => {
                self.sync_admin_panel_active_tab();
                match result {
                    Ok(res) => {
                        // Cache regenerated invite URL keyed by (tab_id, channel_id) even if the
                        // user switched tabs or channels while the request was in flight, because
                        // subsequent `get` responses cannot recover the plaintext token.
                        if !res.token.is_empty() {
                            let host = self
                                .ui_state
                                .servers
                                .iter()
                                .find(|s| s.tab_id == tab_id)
                                .map(|s| s.addr.as_str())
                                .unwrap_or("");
                            let url = format!("noxa://{host}/invite/{channel_id}#{}", res.token);
                            self.invite_url_cache
                                .insert((tab_id.clone(), channel_id), url);
                        } else if !res.active {
                            self.invite_url_cache.remove(&(tab_id.clone(), channel_id));
                        }
                        if self
                            .ui_state
                            .active_server()
                            .is_some_and(|s| s.tab_id == tab_id)
                            && self.ui_state.admin_panel.invite_channel_id == channel_id
                        {
                            if !res.access.is_empty() {
                                self.ui_state.admin_panel.invite_access_kind = res.access;
                            }
                            self.ui_state.admin_panel.invite_active =
                                res.active || !res.token.is_empty();
                            if self.ui_state.admin_panel.invite_active {
                                self.ui_state.admin_panel.invite_url = self
                                    .invite_url_cache
                                    .get(&(tab_id, channel_id))
                                    .cloned()
                                    .unwrap_or_default();
                            } else {
                                self.ui_state.admin_panel.invite_url.clear();
                            }
                        }
                        if notify_on_success {
                            self.push_toast(
                                "Channel invite",
                                "Channel invite link regenerated.",
                                ToastTone::Success,
                            );
                        }
                    }
                    Err(err) => {
                        if !notify_on_success
                            && self
                                .ui_state
                                .active_server()
                                .is_some_and(|s| s.tab_id == tab_id)
                            && self.ui_state.admin_panel.invite_channel_id == channel_id
                        {
                            self.ui_state.admin_panel.invite_url.clear();
                            self.ui_state.admin_panel.invite_active = false;
                            self.ui_state.admin_panel.status_message = Some(err.clone());
                        }
                        if notify_on_success {
                            let clean_err = sanitize_display_text(&err);
                            self.push_toast("Channel invite", &clean_err, ToastTone::Error);
                        }
                    }
                }
            }
            BridgeAsyncOutcome::WebhookRevoked {
                tab_id,
                hook_id,
                result,
            } => match result {
                Ok(msg) => {
                    if self
                        .ui_state
                        .active_server()
                        .is_some_and(|s| s.tab_id == tab_id)
                    {
                        self.ui_state
                            .admin_panel
                            .webhooks
                            .retain(|h| h.id != hook_id);
                        self.webhook_channel_by_id.remove(&hook_id);
                    }
                    self.push_toast("Webhooks", &msg, ToastTone::Success);
                }
                Err(err) => {
                    self.push_toast("Webhooks", &err, ToastTone::Error);
                }
            },
            BridgeAsyncOutcome::ChannelDeleted {
                tab_id,
                new_revision,
                result,
            } => {
                if let Some(rev) = new_revision
                    && rev > 0
                {
                    self.role_policy_revision.insert(tab_id, rev);
                }
                match result {
                    Ok(msg) => self.push_toast("Channels", &msg, ToastTone::Success),
                    Err(err) => self.push_toast("Channels", &err, ToastTone::Error),
                }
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
        self.sync_admin_panel_active_tab();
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
            UiAction::Quit => {
                self.app.complete_close();
                self.host.close();
            }
            UiAction::WindowStartDrag => {
                self.host.start_drag();
            }

            // Server tabs & navigation
            UiAction::SelectServerTab(idx) => {
                if let Some(srv) = self.ui_state.servers.get_mut(idx) {
                    let tab_id = srv.tab_id.clone();
                    let active_ch = srv.active_channel_id;
                    srv.unread_count = 0;
                    srv.has_mention = false;
                    self.ui_state.active_server_idx = idx;
                    self.ui_state.settings_draft.linked_devices.clear();
                    self.clear_admin_panel_tab_data();
                    self.pending_connect = None;
                    self.ui_state.login.password.zeroize();
                    self.ui_state.login.tofu_prompt = None;
                    self.ui_state.login.rules_prompt = None;
                    self.rules_prompt_tab_id = None;
                    self.ui_state.show_login = false;
                    self.app.set_active_tab(&tab_id);
                    self.sync_unread_tray();
                    self.sync_voice_controllers();
                    if self.app.connected() && !tab_id.is_empty() {
                        if active_ch > 0 {
                            self.ensure_channel_history_loaded(&tab_id, active_ch);
                        }
                        self.ensure_dm_and_conversations_loaded(&tab_id);
                    }
                }
            }
            UiAction::CloseServerTab(idx) => {
                if let Some((removed, detached_mgr)) = self.remove_server_tab_detached(idx) {
                    let tab_id = removed.tab_id;
                    self.record_closed_tab(&tab_id);
                    let app = Arc::clone(&self.app);
                    if let Ok(handle) = tokio::runtime::Handle::try_current() {
                        self.in_flight_tasks.push(handle.spawn(async move {
                            app.disconnect_tab(&tab_id).await;
                            if let Some(mgr) = detached_mgr {
                                let _ = tokio::task::spawn_blocking(move || mgr.close()).await;
                            }
                        }));
                    } else if let Some(mgr) = detached_mgr {
                        mgr.close();
                    }
                    self.sync_unread_tray();
                    self.sync_voice_controllers();
                }
            }
            UiAction::OpenAddServer => {
                self.pending_connect = None;
                self.ui_state.login.password.zeroize();
                self.ui_state.login.server_password.zeroize();
                self.ui_state.show_login = true;
                self.ui_state.login.error = None;
                self.ui_state.login.error_field = None;
                self.ui_state.login.tofu_prompt = None;
                self.ui_state.login.rules_prompt = None;
            }
            UiAction::OpenNotifications => {
                self.ui_state.unread_notifications = 0;
                self.ui_state.dialog = DialogState::Notifications;
                self.tray.clear_mentions();
                self.sync_unread_tray();
            }
            UiAction::ClearNotifications => {
                self.ui_state.notifications.clear();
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
                if !self.ui_state.settings_draft.dirty {
                    let committed = self.app.get_settings();
                    self.ui_state.settings_draft.settings = committed.clone();
                    self.ui_state.settings_draft.speech_locale =
                        SpeechLocale::from_code(&committed.speech_language);
                }
                self.ui_state.settings_draft.begin_edit();
                self.ui_state.settings_draft.active_tab = tab;
                self.ui_state.dialog = DialogState::Settings;
                if tab == SettingsTab::DevicesE2eeTrust
                    && self.app.connected()
                    && let Some(tab_id) = self.ui_state.active_server().map(|s| s.tab_id.clone())
                {
                    let app = Arc::clone(&self.app);
                    let tx = self.event_tx.clone();
                    let repaint_ctx = Arc::clone(&self.repaint_ctx);
                    let tid = tab_id.clone();
                    let _ = self.spawn_task(async move {
                        let result = app.list_devices_for_tab(&tid).await;
                        let _ = tx
                            .send(BridgeEvent::AsyncOutcome(
                                BridgeAsyncOutcome::DevicesLoaded {
                                    tab_id: tid,
                                    result,
                                },
                            ))
                            .await;
                        wake_repaint(&repaint_ctx);
                    });
                }
            }
            UiAction::OpenAdminPanel(tab) => {
                self.sync_admin_panel_active_tab();
                if tab == AdminTab::ChannelInvites
                    && let Some((tab_id, ch_id)) = self
                        .ui_state
                        .active_server()
                        .map(|s| (s.tab_id.clone(), s.active_channel_id))
                        .filter(|(_, id)| *id > 0)
                    && self.ui_state.admin_panel.invite_channel_id != ch_id
                {
                    self.ui_state.admin_panel.invite_channel_id = ch_id;
                    self.ui_state.admin_panel.invite_url = self
                        .invite_url_cache
                        .get(&(tab_id, ch_id))
                        .cloned()
                        .unwrap_or_default();
                    self.ui_state.admin_panel.invite_active =
                        !self.ui_state.admin_panel.invite_url.is_empty();
                    self.ui_state.admin_panel.invite_access_kind.clear();
                }
                self.ui_state.admin_panel.active_tab = tab;
                self.ui_state.dialog = DialogState::Admin;
                self.load_admin_tab_data(tab);
                if tab != AdminTab::Roles
                    && self.app.connected()
                    && let Some(tab_id) = self.ui_state.active_server().map(|s| s.tab_id.clone())
                    && (!self.role_policy_revision.contains_key(&tab_id)
                        || self.admin_roles_tab_id.as_deref() != Some(tab_id.as_str()))
                {
                    self.fetch_role_state_for_tab(&tab_id);
                }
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
                } else if self.ui_state.dialog == DialogState::Notifications {
                    for n in &mut self.ui_state.notifications {
                        n.unread = false;
                    }
                } else if self.ui_state.dialog == DialogState::ScreenSharePicker {
                    self.ui_state.screen_share_picker.sources.clear();
                    self.ui_state.screen_share_picker.scan_gen =
                        self.ui_state.screen_share_picker.scan_gen.wrapping_add(1);
                }
                // `noxa-ui` may clear `dialog` before emitting `CloseDialog` (Escape/backdrop),
                // so always disarm any pending auto-install countdown here.
                self.ui_state.updater.auto_install_secs = None;
                self.auto_install_download_active = false;
                self.ui_state.dialog = DialogState::None;
            }

            // Login, TOFU & Rules
            UiAction::ConnectSubmit {
                addr,
                nickname,
                display_name,
                password,
                server_password,
                remember_password,
                guest_mode,
            } => {
                // Zeroize raw passwords from LoginFormState immediately after submission.
                self.ui_state.login.password.zeroize();
                self.ui_state.login.server_password.zeroize();
                let mut effective_password = Zeroizing::new(password);
                let mut effective_server_password = Zeroizing::new(server_password);
                if !guest_mode {
                    let remove_err = if let Some(ref store) = self.login_password_store {
                        if !remember_password {
                            store.remove(&addr, &nickname).err()
                        } else {
                            if store.is_available()
                                && (effective_password.is_empty()
                                    || effective_server_password.is_empty())
                                && let Ok(saved) = store.load(&addr, &nickname)
                            {
                                if effective_password.is_empty() && !saved.password.is_empty() {
                                    effective_password = Zeroizing::new(saved.password.clone());
                                }
                                if effective_server_password.is_empty()
                                    && !saved.server_password.is_empty()
                                {
                                    effective_server_password =
                                        Zeroizing::new(saved.server_password.clone());
                                }
                            }
                            None
                        }
                    } else {
                        None
                    };
                    if let Some(err) = remove_err {
                        self.push_toast(
                            "Saved password",
                            &format!("Could not remove saved password: {err}"),
                            ToastTone::Warn,
                        );
                    }
                }
                self.start_connect(
                    addr,
                    nickname,
                    display_name,
                    effective_password,
                    effective_server_password,
                    remember_password,
                    guest_mode,
                );
            }
            UiAction::SelectBookmark(idx) => {
                if let Some(bm) = self.ui_state.login.bookmarks.get(idx).cloned() {
                    self.pending_connect = None;
                    self.ui_state.login.password.zeroize();
                    self.ui_state.login.server_password.zeroize();
                    self.ui_state.login.addr = bm.addr.clone();
                    if !bm.nickname.is_empty() {
                        self.ui_state.login.nickname = bm.nickname.clone();
                    }
                    self.ui_state.login.display_name = bm.nickname_override.clone();
                    self.sync_saved_password_hint(&bm.addr, &self.ui_state.login.nickname.clone());
                    self.ui_state.login.error = None;
                    self.ui_state.login.error_field = None;
                    self.ui_state.login.tofu_prompt = None;
                    self.ui_state.login.rules_prompt = None;
                }
            }
            UiAction::SelectRecentServer(idx) => {
                if let Some(rec) = self.ui_state.login.recents.get(idx).cloned() {
                    self.pending_connect = None;
                    self.ui_state.login.password.zeroize();
                    self.ui_state.login.server_password.zeroize();
                    self.ui_state.login.addr = rec.addr.clone();
                    if !rec.nickname.is_empty() {
                        self.ui_state.login.nickname = rec.nickname.clone();
                    }
                    self.ui_state.login.display_name = rec.display_name.clone();
                    self.sync_saved_password_hint(&rec.addr, &self.ui_state.login.nickname.clone());
                    self.ui_state.login.error = None;
                    self.ui_state.login.error_field = None;
                }
            }
            UiAction::ToggleBookmark { addr, nickname } => {
                let addr_norm = addr.trim().to_ascii_lowercase();
                let nick_trim = nickname.trim().to_owned();
                if let Ok(updated) = self.app.update_settings(|s| {
                    let existing = s.bookmarks.iter().position(|b| {
                        b.addr.trim().to_ascii_lowercase() == addr_norm
                            && b.nickname.trim() == nick_trim
                    });
                    if let Some(pos) = existing {
                        s.bookmarks.remove(pos);
                    } else {
                        s.bookmarks.insert(
                            0,
                            noxa_client::Bookmark {
                                name: addr.clone(),
                                addr: addr.clone(),
                                nickname: nick_trim.clone(),
                                ..Default::default()
                            },
                        );
                    }
                }) {
                    *self
                        .settings_snapshot
                        .lock()
                        .unwrap_or_else(|e| e.into_inner()) = updated.clone();
                    self.ui_state.login.bookmarks = updated.bookmarks.clone();
                    self.ui_state.settings_draft.settings.bookmarks = updated.bookmarks.clone();
                    if let Some(ref mut committed) = self.ui_state.settings_draft.committed_snapshot
                    {
                        committed.bookmarks = updated.bookmarks;
                    }
                }
            }
            UiAction::RefreshSavedPasswordHint { addr, nickname } => {
                self.sync_saved_password_hint(&addr, &nickname);
            }
            UiAction::TriggerPasskeyAuth => {
                self.pending_connect = None;
                self.ui_state.login.password.zeroize();
                self.ui_state.login.server_password.zeroize();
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
                            self.pending_reconnect_tofu = None;
                            self.start_connect(
                                pending.addr,
                                pending.nickname,
                                pending.display_name,
                                pending.password,
                                pending.server_password,
                                pending.remember_password,
                                pending.guest_mode,
                            );
                        } else if let Some(cont) = self.pending_reconnect_tofu.take()
                            && cont.addr == server_addr
                        {
                            if let Some(srv) = self
                                .ui_state
                                .servers
                                .iter_mut()
                                .find(|s| s.tab_id == cont.tab_id)
                            {
                                srv.reconnecting = true;
                                srv.connection_overlay = Some(ConnectionOverlayState::Checking);
                            }
                            self.ui_state.show_login = false;
                            self.start_reconnect_tab(
                                cont.tab_id,
                                cont.addr,
                                cont.nickname,
                                cont.password,
                                cont.server_password,
                            );
                        }
                    }
                    Err(err) => {
                        self.pending_connect = None;
                        self.pending_reconnect_tofu = None;
                        self.ui_state.login.error = Some(err.clone());
                        self.push_toast("Trust failed", &err, ToastTone::Error);
                    }
                }
            }
            UiAction::TofuReject { server_addr } => {
                self.pending_connect = None;
                self.pending_reconnect_tofu = None;
                self.ui_state.login.password.zeroize();
                self.ui_state.login.server_password.zeroize();
                self.ui_state.login.tofu_prompt = None;
                self.ui_state.login.connecting = false;
                self.ui_state.connect_splash = None;
                self.ui_state.login.error = Some(format!(
                    "Connection aborted: certificate for {server_addr} was not trusted."
                ));
            }
            UiAction::RetryTabConnection => {
                if let Some((tab_id, addr, nick)) = self.ui_state.active_server_mut().map(|srv| {
                    srv.reconnecting = true;
                    srv.connection_overlay = Some(ConnectionOverlayState::Checking);
                    (srv.tab_id.clone(), srv.addr.clone(), srv.nickname.clone())
                }) {
                    self.reconnect_disabled_tabs.remove(&tab_id);
                    let (pwd, server_pwd) = self
                        .login_password_store
                        .as_ref()
                        .filter(|s| s.is_available())
                        .and_then(|s| s.load(&addr, &nick).ok())
                        .map(|p| {
                            (
                                Zeroizing::new(p.password.clone()),
                                Zeroizing::new(p.server_password.clone()),
                            )
                        })
                        .unwrap_or_else(|| {
                            (Zeroizing::new(String::new()), Zeroizing::new(String::new()))
                        });
                    self.start_reconnect_tab(tab_id, addr, nick, pwd, server_pwd);
                }
            }
            UiAction::StopTabReconnect => {
                let tab_id = self.ui_state.active_server().map(|s| s.tab_id.clone());
                if let Some(tid) = tab_id {
                    self.cancel_tab_reconnect(&tid);
                }
                if let Some(srv) = self.ui_state.active_server_mut() {
                    srv.reconnecting = false;
                    srv.connection_overlay = Some(ConnectionOverlayState::Disconnected {
                        reason: Some("Automatic reconnect stopped.".to_owned()),
                    });
                }
            }
            UiAction::OpenTabConnectionSettings => {
                self.pending_connect = None;
                self.ui_state.login.password.zeroize();
                self.ui_state.login.server_password.zeroize();
                self.ui_state.show_login = true;
                if let Some((addr, nick)) = self
                    .ui_state
                    .active_server()
                    .map(|srv| (srv.addr.clone(), srv.nickname.clone()))
                {
                    self.ui_state.login.addr = addr.clone();
                    self.ui_state.login.nickname = nick.clone();
                    self.sync_saved_password_hint(&addr, &nick);
                    self.ui_state.login.focus_addr_requested = true;
                }
            }
            UiAction::AcceptServerRules { version } => {
                let app = Arc::clone(&self.app);
                let tx = self.event_tx.clone();
                let tab_id = self
                    .rules_prompt_tab_id
                    .clone()
                    .or_else(|| self.ui_state.active_server().map(|s| s.tab_id.clone()))
                    .unwrap_or_default();
                if self.app.connected() {
                    let req_tab_id = tab_id.clone();
                    let req_version = version.clone();
                    if !self.spawn_task(async move {
                        let result = if !req_tab_id.is_empty() {
                            app.accept_server_rules_for_tab(&req_tab_id, &req_version)
                                .await
                        } else {
                            app.accept_server_rules(&req_version).await
                        };
                        let _ = tx
                            .send(BridgeEvent::AsyncOutcome(
                                BridgeAsyncOutcome::RulesAcceptResult {
                                    tab_id: req_tab_id,
                                    version: req_version,
                                    result,
                                },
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
                    self.rules_prompt_tab_id = None;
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
                self.rules_prompt_tab_id = None;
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
                let mut selected_tab = String::new();
                if let Some(srv) = self.ui_state.active_server_mut() {
                    selected_tab = srv.tab_id.clone();
                    srv.active_channel_id = channel_id;
                    srv.selected_member_uid = None;
                    srv.active_thread_msg_id = None;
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
                if !selected_tab.is_empty() && channel_id > 0 && self.app.connected() {
                    self.ensure_channel_history_loaded(&selected_tab, channel_id);
                }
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

                let seeded_audio = self
                    .tab_muted_fallback
                    .get(&tab_id)
                    .copied()
                    .unwrap_or((false, false));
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
                        let call = srv.active_call.get_or_insert_with(|| ActiveCallState {
                            mic_muted: seeded_audio.0,
                            deafened: seeded_audio.1,
                            ..Default::default()
                        });
                        call.label = label;
                        call.connection_phase = CallConnectionPhase::Connecting;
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
                if !self.dm_e2ee_supported {
                    let msg = "E2EE direct-message encryption hooks are not configured in this headless host build.";
                    if let Some(srv) = self.ui_state.active_server_mut() {
                        srv.send_error = Some(msg.to_owned());
                    }
                    self.push_toast("Direct messages unavailable", msg, ToastTone::Error);
                    return;
                }
                let mut opened_tab = String::new();
                let mut selected_group_id: Option<String> = None;
                if let Some(srv) = self.ui_state.active_server_mut() {
                    opened_tab = srv.tab_id.clone();
                    srv.center_mode = CenterViewMode::DirectMessages;
                    srv.composer_scope = ComposerScope::Direct;
                    if srv.active_dm_id.is_none()
                        && let Some(first) = srv.dm_conversations.first()
                    {
                        srv.active_dm_id = Some(first.id.clone());
                    }
                    if let Some(ref active_id) = srv.active_dm_id
                        && srv
                            .dm_conversations
                            .iter()
                            .any(|d| &d.id == active_id && d.is_group)
                    {
                        selected_group_id = Some(active_id.clone());
                    }
                }
                self.refresh_active_server_messages();
                if !opened_tab.is_empty() {
                    self.ensure_dm_and_conversations_loaded(&opened_tab);
                    if let Some(gid) = selected_group_id {
                        self.ensure_conversation_history_loaded(&opened_tab, &gid);
                    }
                }
            }
            UiAction::SelectDmConversation(dm_id) => {
                let dm_supported = self.dm_e2ee_supported;
                let mut selected_tab = String::new();
                let mut is_group = false;
                if let Some(srv) = self.ui_state.active_server_mut() {
                    selected_tab = srv.tab_id.clone();
                    srv.center_mode = CenterViewMode::DirectMessages;
                    srv.active_thread_msg_id = None;
                    if dm_supported {
                        srv.composer_scope = ComposerScope::Direct;
                    } else {
                        srv.send_error = Some(
                            "E2EE direct-message encryption hooks are not configured in this headless host build."
                                .to_owned(),
                        );
                    }
                    srv.active_dm_id = Some(dm_id.clone());
                    if let Some(dm) = srv.dm_conversations.iter_mut().find(|d| d.id == dm_id) {
                        srv.unread_count = srv.unread_count.saturating_sub(dm.unread_count);
                        dm.unread_count = 0;
                        is_group = dm.is_group;
                    }
                }
                self.refresh_active_server_messages();
                self.toasts.clear(&dm_id);
                self.sync_unread_tray();
                if !selected_tab.is_empty() && is_group && self.app.connected() {
                    self.ensure_conversation_history_loaded(&selected_tab, &dm_id);
                }
                if !dm_supported {
                    self.push_toast(
                        "Direct messages read-only",
                        "E2EE direct-message encryption hooks are not configured in this headless host build.",
                        ToastTone::Warn,
                    );
                }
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
            UiAction::CollapseAllChannels(collapsed) => {
                if let Some(srv) = self.ui_state.active_server_mut() {
                    for ch in &mut srv.channels {
                        ch.collapsed = collapsed;
                    }
                }
            }
            UiAction::SelectMember(uid) => {
                if let Some(srv) = self.ui_state.active_server_mut() {
                    srv.selected_member_uid = uid;
                    if srv.selected_member_uid.is_some() {
                        srv.details_open = true;
                    }
                }
            }
            UiAction::OpenMemberDm(peer_uid) => {
                let raw_title = self
                    .ui_state
                    .active_server()
                    .and_then(|s| s.members.iter().find(|m| m.unique_id == peer_uid))
                    .map(|m| m.nickname.clone())
                    .filter(|n| !n.is_empty())
                    .unwrap_or_else(|| peer_uid.clone());
                let title = noxa_ui::sanitize_display_text(&raw_title);
                let mut dm_id = None;
                if let Some(srv) = self.ui_state.active_server_mut() {
                    if let Some(existing) = srv
                        .dm_conversations
                        .iter()
                        .find(|d| !d.is_group && (d.peer_uid == peer_uid || d.id == peer_uid))
                    {
                        dm_id = Some(existing.id.clone());
                    } else {
                        srv.dm_conversations.insert(
                            0,
                            DmConversationItem {
                                id: peer_uid.clone(),
                                peer_uid: peer_uid.clone(),
                                title,
                                ..Default::default()
                            },
                        );
                        dm_id = Some(peer_uid);
                    }
                }
                if let Some(id) = dm_id {
                    self.dispatch_ui_action(UiAction::SelectDmConversation(id));
                }
            }
            UiAction::PokeMember {
                client_id,
                nickname,
            } => {
                if let Some(tab_id) = self.ui_state.active_server().map(|s| s.tab_id.clone())
                    && !client_id.is_empty()
                    && self.app.connected()
                {
                    let app = Arc::clone(&self.app);
                    let tx = self.event_tx.clone();
                    let repaint = Arc::clone(&self.repaint_ctx);
                    let _ = self.spawn_task(async move {
                        let result = app
                            .poke_for_tab(&tab_id, &client_id, "Poke!")
                            .await
                            .map(|_| format!("Poked {nickname}"));
                        let _ = tx
                            .send(BridgeEvent::AsyncOutcome(
                                BridgeAsyncOutcome::MutationNotice {
                                    title: "Poke".to_owned(),
                                    result,
                                },
                            ))
                            .await;
                        wake_repaint(&repaint);
                    });
                }
            }
            UiAction::MoveMemberToMyChannel { client_id } => {
                if let Some((tab_id, ch_id)) = self
                    .ui_state
                    .active_server()
                    .map(|s| (s.tab_id.clone(), s.voice_channel_id))
                    && ch_id > 0
                    && !client_id.is_empty()
                    && self.app.connected()
                {
                    let app = Arc::clone(&self.app);
                    let tx = self.event_tx.clone();
                    let repaint = Arc::clone(&self.repaint_ctx);
                    let _ = self.spawn_task(async move {
                        let result = app
                            .move_client_for_tab(&tab_id, &client_id, ch_id)
                            .await
                            .map(|_| "Moved user to your channel".to_owned());
                        let _ = tx
                            .send(BridgeEvent::AsyncOutcome(
                                BridgeAsyncOutcome::MutationNotice {
                                    title: "Move user".to_owned(),
                                    result,
                                },
                            ))
                            .await;
                        wake_repaint(&repaint);
                    });
                }
            }
            UiAction::KickMemberFromChannel { client_id } => {
                if let Some((tab_id, target_ch)) = self.ui_state.active_server().map(|s| {
                    let ch = s
                        .members
                        .iter()
                        .find(|m| m.client_id == client_id)
                        .map_or(0, |m| m.voice_channel_id);
                    (s.tab_id.clone(), ch)
                }) && !client_id.is_empty()
                    && self.app.connected()
                {
                    let app = Arc::clone(&self.app);
                    let tx = self.event_tx.clone();
                    let repaint = Arc::clone(&self.repaint_ctx);
                    let _ = self.spawn_task(async move {
                        let result = app
                            .disconnect_member_for_tab(&tab_id, &client_id, target_ch, "")
                            .await
                            .map(|_| "Kicked user from channel".to_owned());
                        let _ = tx
                            .send(BridgeEvent::AsyncOutcome(
                                BridgeAsyncOutcome::MutationNotice {
                                    title: "Moderation".to_owned(),
                                    result,
                                },
                            ))
                            .await;
                        wake_repaint(&repaint);
                    });
                }
            }
            UiAction::KickMemberFromServer {
                client_id,
                nickname,
            } => {
                if let Some(tab_id) = self.ui_state.active_server().map(|s| s.tab_id.clone())
                    && !client_id.is_empty()
                {
                    let cid = format!("kick-srv-{client_id}");
                    self.pending_confirm = Some((
                        cid.clone(),
                        PendingConfirmAction::KickFromServer {
                            tab_id,
                            client_id,
                            nickname: nickname.clone(),
                        },
                    ));
                    self.ui_state.dialog = DialogState::Confirm(ConfirmDialogState {
                        id: cid,
                        title: "Kick from server".to_owned(),
                        body: format!("Kick {nickname} from this server?"),
                        confirm_label: "Kick".to_owned(),
                        danger: true,
                    });
                }
            }
            UiAction::ToggleServerMuteMember { client_id, muted } => {
                if let Some((tab_id, target_ch)) = self.ui_state.active_server().map(|s| {
                    let ch = s
                        .members
                        .iter()
                        .find(|m| m.client_id == client_id)
                        .map_or(0, |m| m.voice_channel_id);
                    (s.tab_id.clone(), ch)
                }) && !client_id.is_empty()
                    && self.app.connected()
                {
                    let app = Arc::clone(&self.app);
                    let tx = self.event_tx.clone();
                    let repaint = Arc::clone(&self.repaint_ctx);
                    let _ = self.spawn_task(async move {
                        let change = MemberVoiceSet {
                            client_id,
                            channel_id: target_ch,
                            muted: Some(muted),
                            deafened: None,
                        };
                        let result =
                            app.set_member_voice_for_tab(&tab_id, &change)
                                .await
                                .map(|_| {
                                    if muted {
                                        "Server muted user".to_owned()
                                    } else {
                                        "Server unmuted user".to_owned()
                                    }
                                });
                        let _ = tx
                            .send(BridgeEvent::AsyncOutcome(
                                BridgeAsyncOutcome::MutationNotice {
                                    title: "Voice moderation".to_owned(),
                                    result,
                                },
                            ))
                            .await;
                        wake_repaint(&repaint);
                    });
                }
            }
            UiAction::DeleteChannelPrompt {
                channel_id,
                channel_name,
            } => {
                if let Some(tab_id) = self.ui_state.active_server().map(|s| s.tab_id.clone())
                    && channel_id > 0
                {
                    let cid = format!("delete-ch-{channel_id}");
                    self.pending_confirm = Some((
                        cid.clone(),
                        PendingConfirmAction::DeleteChannel {
                            tab_id,
                            channel_id,
                            channel_name: channel_name.clone(),
                        },
                    ));
                    self.ui_state.dialog = DialogState::Confirm(ConfirmDialogState {
                        id: cid,
                        title: "Delete channel".to_owned(),
                        body: format!("Delete channel \"{channel_name}\"? This cannot be undone."),
                        confirm_label: "Delete".to_owned(),
                        danger: true,
                    });
                }
            }
            UiAction::CopyText(text) => {
                if let Ok(guard) = self.repaint_ctx.lock()
                    && let Some(ctx) = guard.as_ref()
                {
                    ctx.copy_text(text.clone());
                }
                self.clipboard_last_copied = Some(text);
                self.push_toast("Copied", "Copied to clipboard.", ToastTone::Info);
            }
            UiAction::ToggleCompactMode => {
                if !already_toggled {
                    self.ui_state.compact_mode = !self.ui_state.compact_mode;
                }
                let next = self.ui_state.compact_mode;
                if let Ok(updated) = self.app.update_settings(|s| {
                    s.compact_mode = next;
                }) {
                    *self
                        .settings_snapshot
                        .lock()
                        .unwrap_or_else(|e| e.into_inner()) = updated.clone();
                    self.ui_state.settings_draft.settings.compact_mode = updated.compact_mode;
                    if let Some(ref mut committed) = self.ui_state.settings_draft.committed_snapshot
                    {
                        committed.compact_mode = updated.compact_mode;
                    }
                }
            }
            UiAction::ToggleDnd => {
                let next = !self.ui_state.settings_draft.settings.dnd_enabled;
                match self.app.update_settings(|s| {
                    s.dnd_enabled = next;
                }) {
                    Ok(updated) => {
                        *self
                            .settings_snapshot
                            .lock()
                            .unwrap_or_else(|e| e.into_inner()) = updated.clone();
                        self.ui_state.settings_draft.settings.dnd_enabled = updated.dnd_enabled;
                        if let Some(ref mut committed) =
                            self.ui_state.settings_draft.committed_snapshot
                        {
                            committed.dnd_enabled = updated.dnd_enabled;
                        }
                        self.push_toast(
                            "Do Not Disturb",
                            if updated.dnd_enabled {
                                "Do Not Disturb enabled."
                            } else {
                                "Do Not Disturb disabled."
                            },
                            ToastTone::Info,
                        );
                    }
                    Err(err) => {
                        self.push_toast(
                            "Do Not Disturb",
                            &format!("Failed to save setting: {err}"),
                            ToastTone::Warn,
                        );
                    }
                }
            }
            UiAction::ToggleAlwaysOnTop => {
                let next = !self.ui_state.settings_draft.settings.always_on_top;
                match self.app.update_settings(|s| {
                    s.always_on_top = next;
                }) {
                    Ok(updated) => {
                        self.host.set_always_on_top(updated.always_on_top);
                        let _ = self.app.set_always_on_top(updated.always_on_top);
                        *self
                            .settings_snapshot
                            .lock()
                            .unwrap_or_else(|e| e.into_inner()) = updated.clone();
                        self.ui_state.settings_draft.settings.always_on_top = updated.always_on_top;
                        if let Some(ref mut committed) =
                            self.ui_state.settings_draft.committed_snapshot
                        {
                            committed.always_on_top = updated.always_on_top;
                        }
                        self.push_toast(
                            "Window",
                            if updated.always_on_top {
                                "Always on top enabled."
                            } else {
                                "Always on top disabled."
                            },
                            ToastTone::Info,
                        );
                    }
                    Err(err) => {
                        self.push_toast(
                            "Window",
                            &format!("Failed to save Always on Top: {err}"),
                            ToastTone::Warn,
                        );
                    }
                }
            }
            UiAction::DisconnectCurrentTab => {
                if !self.ui_state.servers.is_empty() {
                    let idx = self.ui_state.active_server_idx;
                    self.dispatch_ui_action(UiAction::CloseServerTab(idx));
                }
            }

            // Voice & Stage controls
            UiAction::ToggleMicMute => {
                let mut now_muted = false;
                let mut now_deafened = false;
                let mut tab_id = String::new();
                if let Some(srv) = self.ui_state.active_server_mut() {
                    tab_id = srv.tab_id.clone();
                    if let Some(call) = srv.active_call.as_mut() {
                        if !already_toggled {
                            call.mic_muted = !call.mic_muted;
                        }
                        now_muted = call.mic_muted;
                        now_deafened = call.deafened;
                        self.tab_muted_fallback
                            .insert(tab_id.clone(), (now_muted, now_deafened));
                    } else {
                        let entry = self
                            .tab_muted_fallback
                            .entry(tab_id.clone())
                            .or_insert((false, false));
                        entry.0 = !entry.0;
                        now_muted = entry.0;
                        now_deafened = entry.1;
                    }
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
                self.play_sound_cue(if now_muted { "mic_off" } else { "mic_on" });
            }
            UiAction::ToggleDeafen => {
                let mut now_deafened = false;
                let mut now_muted = false;
                let mut tab_id = String::new();
                if let Some(srv) = self.ui_state.active_server_mut() {
                    tab_id = srv.tab_id.clone();
                    if let Some(call) = srv.active_call.as_mut() {
                        let prev_deafened = if already_toggled {
                            !call.deafened
                        } else {
                            call.deafened
                        };
                        if !already_toggled {
                            call.deafened = !call.deafened;
                        }
                        now_deafened = call.deafened;
                        if now_deafened && !prev_deafened {
                            self.pre_deafen_muted.insert(tab_id.clone(), call.mic_muted);
                            call.mic_muted = true;
                        } else if !now_deafened && prev_deafened {
                            call.mic_muted = self.pre_deafen_muted.remove(&tab_id).unwrap_or(false);
                        }
                        now_muted = call.mic_muted;
                        self.tab_muted_fallback
                            .insert(tab_id.clone(), (now_muted, now_deafened));
                    } else {
                        let entry = self
                            .tab_muted_fallback
                            .entry(tab_id.clone())
                            .or_insert((false, false));
                        let prev_deafened = entry.1;
                        entry.1 = !entry.1;
                        now_deafened = entry.1;
                        if now_deafened && !prev_deafened {
                            self.pre_deafen_muted.insert(tab_id.clone(), entry.0);
                            entry.0 = true;
                        } else if !now_deafened && prev_deafened {
                            entry.0 = self.pre_deafen_muted.remove(&tab_id).unwrap_or(false);
                        }
                        now_muted = entry.0;
                    }
                    if let Some(me) = srv.members.iter_mut().find(|m| m.is_self) {
                        me.deafened = now_deafened;
                        me.muted = now_muted;
                    }
                }
                self.app.set_muted(now_muted);
                if now_deafened {
                    // Stop any in-progress local audio cues immediately when deafened.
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
                self.play_sound_cue(if active { "ptt_on" } else { "ptt_off" });
            }
            UiAction::ToggleCamera => {
                if let Some(srv) = self.ui_state.active_server_mut()
                    && let Some(call) = srv.active_call.as_mut()
                {
                    if call.camera_on {
                        call.camera_on = false;
                    } else {
                        self.push_toast(
                            "Camera",
                            "Native camera capture is not connected yet (Wave 3 media engine).",
                            ToastTone::Info,
                        );
                    }
                }
            }
            UiAction::ToggleScreenShare => {
                let already_sharing = self
                    .ui_state
                    .active_server()
                    .and_then(|s| s.active_call.as_ref())
                    .is_some_and(|c| c.screen_sharing);
                if already_sharing {
                    self.dispatch_ui_action(UiAction::StopScreenShare);
                } else {
                    self.ui_state.screen_share_picker.loading = true;
                    self.ui_state.screen_share_picker.error = None;
                    self.ui_state.screen_share_picker.sources.clear();
                    self.ui_state.screen_share_picker.scan_gen =
                        self.ui_state.screen_share_picker.scan_gen.wrapping_add(1);
                    self.ui_state.dialog = DialogState::ScreenSharePicker;
                    self.spawn_screen_share_source_scan();
                }
            }
            UiAction::RefreshScreenShareSources => {
                self.ui_state.screen_share_picker.loading = true;
                self.ui_state.screen_share_picker.error = None;
                self.ui_state.screen_share_picker.sources.clear();
                self.ui_state.screen_share_picker.scan_gen =
                    self.ui_state.screen_share_picker.scan_gen.wrapping_add(1);
                self.spawn_screen_share_source_scan();
            }
            UiAction::StartScreenShare {
                source_id,
                include_audio: _,
                quality,
            } => {
                let label = self
                    .ui_state
                    .screen_share_picker
                    .sources
                    .iter()
                    .find(|s| s.id == source_id)
                    .map(|s| s.title.clone())
                    .unwrap_or_else(|| source_id.clone());
                if !self.native_capture.supported() {
                    self.push_toast(
                        "Screen sharing",
                        "Native screen capture is not available on this platform.",
                        ToastTone::Warn,
                    );
                    return;
                }
                // Do not broadcast a misleading LIVE badge (`set_screen_share(true)`)
                // until Wave 3 wires the native WebRTC video encoder/publisher.
                self.push_toast(
                    "Screen share source selected",
                    &format!(
                        "Selected \"{label}\" ({quality}). Live video streaming will activate once the Wave 3 WebRTC media engine is wired."
                    ),
                    ToastTone::Info,
                );
            }
            UiAction::StopScreenShare => {
                let mut tab_id = String::new();
                if let Some(srv) = self.ui_state.active_server_mut()
                    && let Some(call) = srv.active_call.as_mut()
                {
                    tab_id = srv.tab_id.clone();
                    call.screen_sharing = false;
                }
                self.release_capture_lease_for_tab(&tab_id);
                if let Some(cm) = self.tab_or_active_cm(&tab_id) {
                    let _ = self.spawn_task(async move {
                        let _ = set_screen_share(&cm, false).await;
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
                if !self.ui_state.settings_draft.dirty {
                    let committed = self.app.get_settings();
                    self.ui_state.settings_draft.settings = committed.clone();
                    self.ui_state.settings_draft.speech_locale =
                        SpeechLocale::from_code(&committed.speech_language);
                }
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
            UiAction::StartPrivateCall { peer_uid, video } => {
                let peer_label = self
                    .ui_state
                    .active_server()
                    .and_then(|s| {
                        s.dm_conversations
                            .iter()
                            .find(|d| d.peer_uid == peer_uid || d.id == peer_uid)
                            .map(|d| d.title.clone())
                            .or_else(|| {
                                s.members
                                    .iter()
                                    .find(|m| m.unique_id == peer_uid)
                                    .map(|m| m.nickname.clone())
                            })
                    })
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| peer_uid.clone());
                let safe_label = noxa_ui::sanitize_display_text(&peer_label);
                self.push_toast(
                    if video {
                        "Video call unavailable"
                    } else {
                        "Voice call unavailable"
                    },
                    &format!(
                        "Direct private calls to {safe_label} are not yet supported by the native voice backend; join a voice channel to call."
                    ),
                    ToastTone::Warn,
                );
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
            UiAction::OpenStage => {
                if let Some(srv) = self.ui_state.active_server_mut() {
                    srv.active_thread_msg_id = None;
                    srv.center_mode = CenterViewMode::Stage;
                    srv.composer_scope = ComposerScope::Channel;
                }
                self.refresh_active_server_messages();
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
            UiAction::VerifyDeviceSafetyNumber {
                device_id,
                fingerprint,
            } => {
                for dev in &mut self.ui_state.settings_draft.linked_devices {
                    if dev.device_id == device_id {
                        dev.verified = true;
                    }
                }
                if !device_id.trim().is_empty() && !fingerprint.trim().is_empty() {
                    let _ = self.app.update_settings(|s| {
                        s.e2ee_verified
                            .insert(device_id.clone(), fingerprint.clone());
                    });
                    self.ui_state
                        .settings_draft
                        .settings
                        .e2ee_verified
                        .insert(device_id.clone(), fingerprint.clone());
                    if let Some(ref mut committed) = self.ui_state.settings_draft.committed_snapshot
                    {
                        committed.e2ee_verified.insert(device_id, fingerprint);
                    }
                }
                self.push_toast(
                    "Device verified",
                    "Linked device safety number marked verified.",
                    ToastTone::Success,
                );
            }

            // Chat & messages
            UiAction::SetComposerScope(scope) => {
                let mut fetch_target: Option<(String, i64)> = None;
                if let Some(srv) = self.ui_state.active_server_mut() {
                    srv.composer_scope = scope;
                    if !srv.tab_id.is_empty() {
                        match scope {
                            ComposerScope::Server => {
                                fetch_target = Some((srv.tab_id.clone(), 0));
                            }
                            ComposerScope::Channel if srv.active_channel_id > 0 => {
                                fetch_target = Some((srv.tab_id.clone(), srv.active_channel_id));
                            }
                            _ => {}
                        }
                    }
                }
                self.refresh_active_server_messages();
                if let Some((tab_id, ch_id)) = fetch_target
                    && self.app.connected()
                {
                    self.ensure_channel_history_loaded(&tab_id, ch_id);
                }
            }
            UiAction::LoadOlderMessages {
                channel_id,
                before_id,
            } => {
                if let Some(tab_id) = self.ui_state.active_server().map(|s| s.tab_id.clone())
                    && !tab_id.is_empty()
                    && self.app.connected()
                {
                    self.fetch_channel_history_for_tab(&tab_id, channel_id, before_id);
                }
            }
            UiAction::SendMessage {
                channel_id,
                dm_id,
                scope,
                text,
                reply_to_id,
            } => {
                let tab_id = self
                    .ui_state
                    .active_server()
                    .map(|s| s.tab_id.clone())
                    .unwrap_or_default();
                self.send_message_for_tab(tab_id, channel_id, dm_id, scope, text, reply_to_id);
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
                if let Some(srv) = self.ui_state.active_server_mut() {
                    srv.active_thread_msg_id = Some(msg_id);
                }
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
            UiAction::EditMessage {
                message_id,
                new_text,
            } => {
                if let Some((tab_id, is_dm, ch_id)) = self.ui_state.active_server().map(|s| {
                    let is_dm = s.center_mode == CenterViewMode::DirectMessages;
                    let scope_ch = if s.composer_scope == ComposerScope::Server {
                        0
                    } else {
                        s.active_channel_id
                    };
                    (s.tab_id.clone(), is_dm, scope_ch)
                }) {
                    if is_dm || message_id >= LOCAL_RATCHET_MSG_ID_BASE {
                        self.push_toast(
                            "Edit message",
                            "Editing direct or private group messages is not yet supported.",
                            ToastTone::Info,
                        );
                    } else if let Ok(id_i64) = i64::try_from(message_id)
                        && self.app.connected()
                    {
                        let app = Arc::clone(&self.app);
                        let tx = self.event_tx.clone();
                        let repaint = Arc::clone(&self.repaint_ctx);
                        let _ = self.spawn_task(async move {
                            let result = app
                                .chat_edit_message_for_tab(&tab_id, ch_id, id_i64, &new_text, 0)
                                .await
                                .map(|_| "Message updated".to_owned());
                            let _ = tx
                                .send(BridgeEvent::AsyncOutcome(
                                    BridgeAsyncOutcome::MutationNotice {
                                        title: "Edit message".to_owned(),
                                        result,
                                    },
                                ))
                                .await;
                            wake_repaint(&repaint);
                        });
                    }
                }
            }
            UiAction::DeleteMessage(msg_id) => {
                let is_dm = self
                    .ui_state
                    .active_server()
                    .is_some_and(|s| s.center_mode == CenterViewMode::DirectMessages);
                if is_dm || msg_id >= LOCAL_RATCHET_MSG_ID_BASE {
                    self.push_toast(
                        "Delete message",
                        "Deleting direct or private group messages is not yet supported.",
                        ToastTone::Info,
                    );
                } else if let Some(tab_id) = self.ui_state.active_server().map(|s| s.tab_id.clone())
                    && let Ok(id_i64) = i64::try_from(msg_id)
                    && self.app.connected()
                {
                    let cid = format!("delete-msg-{id_i64}");
                    self.pending_confirm = Some((
                        cid.clone(),
                        PendingConfirmAction::DeleteMessage {
                            tab_id,
                            msg_id: id_i64,
                        },
                    ));
                    self.ui_state.dialog = DialogState::Confirm(ConfirmDialogState {
                        id: cid,
                        title: "Delete message".to_owned(),
                        body: "Delete this message? This cannot be undone.".to_owned(),
                        confirm_label: "Delete".to_owned(),
                        danger: true,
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
                    srv.active_thread_msg_id = None;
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
                self.save_settings_inner(*boxed, true);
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
                let passphrase = Zeroizing::new(std::mem::take(
                    &mut self.ui_state.settings_draft.export_passphrase,
                ));
                if passphrase.trim().is_empty() {
                    self.push_toast(
                        "Export passphrase required",
                        "Enter a backup passphrase before exporting your encrypted identity.",
                        ToastTone::Error,
                    );
                    return;
                }
                let custom_path = self.ui_state.settings_draft.export_path.trim().to_owned();
                let dest = if !custom_path.is_empty() {
                    PathBuf::from(custom_path)
                } else {
                    match self.app.config_dir() {
                        Ok(dir) => dir.join("identity-backup.noxaid"),
                        Err(err) => {
                            self.push_toast("Identity export failed", &err, ToastTone::Error);
                            return;
                        }
                    }
                };
                let app = Arc::clone(&self.app);
                let tx = self.event_tx.clone();
                let repaint_ctx = Arc::clone(&self.repaint_ctx);
                let dest_for_task = dest.clone();
                let pass_for_task = passphrase.clone();
                if self.spawn_task(async move {
                    let result = tokio::task::spawn_blocking(move || {
                        app.export_identity_encrypted("", &dest_for_task, &pass_for_task)
                    })
                    .await
                    .unwrap_or_else(|e| Err(format!("identity export task failed: {e}")));
                    let _ = tx
                        .send(BridgeEvent::AsyncOutcome(
                            BridgeAsyncOutcome::IdentityExportCompleted { result },
                        ))
                        .await;
                    wake_repaint(&repaint_ctx);
                }) {
                    self.ui_state.settings_draft.save_status =
                        Some("Encrypting identity backup...".to_owned());
                } else if let Err(err) = self.export_identity_encrypted(&dest, &passphrase) {
                    self.ui_state.settings_draft.save_status = Some(err.clone());
                    self.push_toast("Identity export failed", &err, ToastTone::Error);
                }
            }
            UiAction::RevokeDevice(device_id) => {
                let tab_id = self
                    .ui_state
                    .active_server()
                    .filter(|s| s.connected)
                    .map(|s| s.tab_id.clone())
                    .unwrap_or_default();
                if tab_id.is_empty() || !self.app.connected() {
                    self.push_toast(
                        "Device revocation failed",
                        "Connect to a server before revoking a linked device.",
                        ToastTone::Error,
                    );
                    return;
                }
                let app = Arc::clone(&self.app);
                let tx = self.event_tx.clone();
                let repaint_ctx = Arc::clone(&self.repaint_ctx);
                let dev_for_task = device_id.clone();
                let tab_for_task = tab_id.clone();
                let _ = self.spawn_task(async move {
                    let result = app
                        .revoke_device_for_tab(&tab_for_task, &dev_for_task)
                        .await;
                    let _ = tx
                        .send(BridgeEvent::AsyncOutcome(
                            BridgeAsyncOutcome::DeviceRevokeCompleted {
                                tab_id: tab_for_task,
                                device_id: dev_for_task,
                                result,
                            },
                        ))
                        .await;
                    wake_repaint(&repaint_ctx);
                });
            }

            // Admin
            UiAction::LoadAdminTab(tab) => {
                self.load_admin_tab_data(tab);
            }
            UiAction::SaveRolePermissions {
                role_id,
                capabilities,
            } => {
                let tab_id = self
                    .ui_state
                    .active_server()
                    .map(|s| s.tab_id.clone())
                    .unwrap_or_default();
                let Ok(parsed_id) = role_id.parse::<i64>() else {
                    let err = format!("Invalid role id: {role_id}");
                    self.ui_state.admin_panel.status_message = Some(err.clone());
                    self.push_toast("Roles", &err, ToastTone::Error);
                    return;
                };

                if self.admin_roles_tab_id.is_some()
                    && self.admin_roles_tab_id.as_deref() != Some(tab_id.as_str())
                {
                    let err = "Role list belongs to a different server tab; refreshing roles before saving.".to_owned();
                    self.ui_state.admin_panel.status_message = Some(err.clone());
                    self.push_toast("Roles", &err, ToastTone::Warn);
                    if self.app.connected() && !tab_id.is_empty() {
                        self.fetch_role_state_for_tab(&tab_id);
                    }
                    return;
                }
                let Some(expected_revision) = self.role_policy_revision.get(&tab_id).copied()
                else {
                    let err = "Role policy has not been loaded for this server yet; refresh the Roles tab before saving.".to_owned();
                    self.ui_state.admin_panel.status_message = Some(err.clone());
                    self.push_toast("Roles", &err, ToastTone::Error);
                    if self.app.connected() && !tab_id.is_empty() {
                        self.fetch_role_state_for_tab(&tab_id);
                    }
                    return;
                };
                let Some(existing_role) = self
                    .server_roles_by_tab
                    .get(&tab_id)
                    .and_then(|roles| roles.get(&parsed_id))
                    .cloned()
                else {
                    let err = format!(
                        "Role #{parsed_id} is not present in the loaded policy; refresh the Roles tab before saving."
                    );
                    self.ui_state.admin_panel.status_message = Some(err.clone());
                    self.push_toast("Roles", &err, ToastTone::Error);
                    if self.app.connected() && !tab_id.is_empty() {
                        self.fetch_role_state_for_tab(&tab_id);
                    }
                    return;
                };

                let previous_capabilities = self
                    .ui_state
                    .admin_panel
                    .roles
                    .iter()
                    .find(|r| r.id == role_id)
                    .map(|r| r.capabilities.clone())
                    .unwrap_or_default();
                if let Some(role) = self
                    .ui_state
                    .admin_panel
                    .roles
                    .iter_mut()
                    .find(|r| r.id == role_id)
                {
                    role.capabilities = capabilities.clone();
                }

                let caps: Vec<Capability> = capabilities
                    .into_iter()
                    .filter_map(|(name, enabled)| enabled.then_some(Capability::from(name)))
                    .collect();
                let mut updated_role = existing_role;
                updated_role.permissions = caps;
                let change = RoleChange {
                    kind: RoleChangeKind::ROLE_UPDATE,
                    expected_revision,
                    role_id: parsed_id,
                    role: updated_role.clone(),
                    ..Default::default()
                };

                if self.app.connected() {
                    let app = Arc::clone(&self.app);
                    let tx = self.event_tx.clone();
                    let req_tab_id = tab_id.clone();
                    let req_role_id = role_id.clone();
                    let req_role = updated_role.clone();
                    let prev_caps = previous_capabilities.clone();
                    if !self.spawn_task(async move {
                        let result = if !req_tab_id.is_empty() {
                            app.role_change_for_tab(&req_tab_id, &change).await
                        } else {
                            app.role_change(&change).await
                        }
                        .map(|res| res.revision);
                        let _ = tx
                            .send(BridgeEvent::AsyncOutcome(
                                BridgeAsyncOutcome::RoleUpdateCompleted {
                                    tab_id: req_tab_id,
                                    role_id: req_role_id,
                                    updated_role: req_role,
                                    previous_capabilities: prev_caps,
                                    result,
                                },
                            ))
                            .await;
                    }) {
                        if let Some(role) = self
                            .ui_state
                            .admin_panel
                            .roles
                            .iter_mut()
                            .find(|r| r.id == role_id)
                        {
                            role.capabilities = previous_capabilities;
                        }
                        let err = "Cannot save role permissions: async runtime is unavailable."
                            .to_owned();
                        self.ui_state.admin_panel.status_message = Some(err.clone());
                        self.push_toast("Roles", &err, ToastTone::Error);
                    }
                } else {
                    self.server_roles_by_tab
                        .entry(tab_id)
                        .or_default()
                        .insert(updated_role.id, updated_role);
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
                            .map(|res| {
                                if res.token.is_empty() {
                                    format!("Created webhook {name}")
                                } else {
                                    format!(
                                        "Created webhook {name} — copy token now (shown once): /hooks/{} token={}",
                                        res.id, res.token
                                    )
                                }
                            });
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
            UiAction::RevokeWebhook(hook_id) => {
                if let Ok(parsed_id) = hook_id.parse::<i64>()
                    && self.app.connected()
                    && let Some((tab_id, active_ch_id)) = self
                        .ui_state
                        .active_server()
                        .map(|s| (s.tab_id.clone(), s.active_channel_id))
                {
                    let channel_id = self
                        .webhook_channel_by_id
                        .get(&hook_id)
                        .copied()
                        .filter(|&id| id > 0)
                        .unwrap_or(active_ch_id);
                    if channel_id <= 0 {
                        self.push_toast(
                            "Webhooks",
                            "Select a channel before revoking a webhook.",
                            ToastTone::Warn,
                        );
                        return;
                    }
                    let app = Arc::clone(&self.app);
                    let tx = self.event_tx.clone();
                    let repaint = Arc::clone(&self.repaint_ctx);
                    let _ = self.spawn_task(async move {
                        let result = app
                            .webhook_for_tab(
                                &tab_id,
                                WebhookRequest {
                                    action: "revoke".to_owned(),
                                    channel_id,
                                    id: parsed_id,
                                    name: String::new(),
                                },
                            )
                            .await
                            .map(|_| format!("Revoked webhook #{parsed_id}"));
                        let _ = tx
                            .send(BridgeEvent::AsyncOutcome(
                                BridgeAsyncOutcome::WebhookRevoked {
                                    tab_id,
                                    hook_id,
                                    result,
                                },
                            ))
                            .await;
                        wake_repaint(&repaint);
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
                    let normalized_access = match access_kind.as_str() {
                        "guest" => "guest".to_owned(),
                        _ => "member".to_owned(),
                    };
                    let app = Arc::clone(&self.app);
                    let tx = self.event_tx.clone();
                    let repaint = Arc::clone(&self.repaint_ctx);
                    let _ = self.spawn_task(async move {
                        let result = app
                            .channel_invite_for_tab(
                                &tab_id,
                                ChannelInviteRequest {
                                    action: "regenerate".to_owned(),
                                    channel_id,
                                    access: normalized_access,
                                    token: String::new(),
                                },
                            )
                            .await;
                        let _ = tx
                            .send(BridgeEvent::AsyncOutcome(
                                BridgeAsyncOutcome::ChannelInviteLoaded {
                                    tab_id,
                                    channel_id,
                                    notify_on_success: true,
                                    result,
                                },
                            ))
                            .await;
                        wake_repaint(&repaint);
                    });
                }
            }
            UiAction::RevokeChannelInvite { channel_id } => {
                self.ui_state.admin_panel.invite_url.clear();
                self.ui_state.admin_panel.invite_active = false;
                if self.app.connected()
                    && let Some(tab_id) = self.ui_state.active_server().map(|s| s.tab_id.clone())
                {
                    self.invite_url_cache.remove(&(tab_id.clone(), channel_id));
                    let app = Arc::clone(&self.app);
                    let tx = self.event_tx.clone();
                    let repaint = Arc::clone(&self.repaint_ctx);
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
                        wake_repaint(&repaint);
                    });
                }
            }

            // Updater
            UiAction::CheckForUpdates => {
                if matches!(
                    self.ui_state.updater.phase,
                    UpdaterPhase::Checking
                        | UpdaterPhase::Downloading
                        | UpdaterPhase::Verifying
                        | UpdaterPhase::Installing
                        | UpdaterPhase::ReadyToRestart
                ) {
                    return;
                }
                if let Some(updater) = self.updater.clone() {
                    let next_seq = self.update_check_seq.wrapping_add(1);
                    self.ui_state.updater.phase = UpdaterPhase::Checking;
                    self.ui_state.updater.auto_install_secs = None;
                    self.auto_install_download_active = false;
                    self.ui_state.updater.error_message = None;
                    let tx = self.event_tx.clone();
                    if self.spawn_task(async move {
                        let cancel = CancelToken::new();
                        let result = updater
                            .check_for_update(&cancel)
                            .await
                            .map_err(|e| e.to_string());
                        let _ = tx
                            .send(BridgeEvent::AsyncOutcome(
                                BridgeAsyncOutcome::UpdateCheckCompleted {
                                    seq: next_seq,
                                    result,
                                    quiet: false,
                                },
                            ))
                            .await;
                    }) {
                        self.update_check_seq = next_seq;
                        self.quiet_update_check_in_flight = false;
                    } else {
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
                    self.auto_install_download_active = false;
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
                    self.auto_install_download_active = false;
                    let err = "No verified update metadata is loaded; run Check for Updates first.";
                    self.ui_state.updater.phase = UpdaterPhase::Error;
                    self.ui_state.updater.error_message = Some(err.to_owned());
                    self.push_toast("Update download failed", err, ToastTone::Error);
                    return;
                };
                self.ui_state.updater.phase = UpdaterPhase::Downloading;
                self.ui_state.updater.cancelling = false;
                self.ui_state.updater.auto_install_secs = None;
                self.ui_state.updater.error_message = None;
                self.ui_state.updater.downloaded_bytes = 0;
                self.ui_state.updater.progress_pct = 0.0;
                let tx = self.event_tx.clone();
                if !self.spawn_task(async move {
                    let progress_tx = tx.clone();
                    let updater_for_phase = Arc::clone(&updater);
                    // Lightweight phase watcher projects Verifying/Installing transitions
                    // that occur after `download_client_asset` finishes calling `on_progress`.
                    let watch_done = Arc::new(AtomicBool::new(false));
                    let watch_done_bg = Arc::clone(&watch_done);
                    let watch_updater = Arc::clone(&updater);
                    let watch_tx = tx.clone();
                    let watcher = tokio::spawn(async move {
                        let mut last = UpdatePhase::Downloading;
                        while !watch_done_bg.load(Ordering::Acquire) {
                            tokio::time::sleep(std::time::Duration::from_millis(80)).await;
                            let cur = watch_updater.phase();
                            if cur != last {
                                last = cur;
                                let mapped = match cur {
                                    UpdatePhase::Verifying => Some(UpdaterPhase::Verifying),
                                    UpdatePhase::Installing => Some(UpdaterPhase::Installing),
                                    UpdatePhase::Ready => Some(UpdaterPhase::ReadyToRestart),
                                    _ => None,
                                };
                                if let Some(phase) = mapped {
                                    let _ = watch_tx.try_send(BridgeEvent::AsyncOutcome(
                                        BridgeAsyncOutcome::UpdatePhaseChanged { phase },
                                    ));
                                }
                            }
                        }
                    });
                    let res = updater
                        .download_and_apply(&info, move |progress| {
                            let phase = match updater_for_phase.phase() {
                                UpdatePhase::Verifying => UpdaterPhase::Verifying,
                                UpdatePhase::Installing => UpdaterPhase::Installing,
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
                    watch_done.store(true, Ordering::Release);
                    watcher.abort();
                    let _ = tx
                        .send(BridgeEvent::AsyncOutcome(
                            BridgeAsyncOutcome::UpdateDownloadCompleted { result: res },
                        ))
                        .await;
                }) {
                    self.auto_install_download_active = false;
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
            UiAction::CancelUpdateDownload => {
                let accepted = self.updater.as_ref().is_some_and(|u| u.cancel_update());
                self.ui_state.updater.cancelling = accepted;
                self.ui_state.updater.auto_install_secs = None;
                self.auto_install_download_active = false;
            }
            UiAction::DismissUpdater => {
                self.ui_state.updater.visible = false;
                self.ui_state.updater.auto_install_secs = None;
                self.auto_install_download_active = false;
                if self.ui_state.dialog == DialogState::Updater {
                    self.ui_state.dialog = DialogState::None;
                }
            }
            UiAction::DismissUpdateIntro => {
                self.ui_state.update_intro = None;
            }

            // Dialogs & toasts
            UiAction::ConfirmDialogResult { id, confirmed } => {
                self.ui_state.dialog = DialogState::None;
                let pending = self.pending_confirm.take();
                if confirmed
                    && let Some((pid, action)) = pending
                    && pid == id
                    && self.app.connected()
                {
                    match action {
                        PendingConfirmAction::KickFromServer {
                            tab_id,
                            client_id,
                            nickname,
                        } => {
                            let app = Arc::clone(&self.app);
                            let tx = self.event_tx.clone();
                            let repaint = Arc::clone(&self.repaint_ctx);
                            let _ = self.spawn_task(async move {
                                let result = app
                                    .kick_client_for_tab(&tab_id, &client_id, true, false, "", 0)
                                    .await
                                    .map(|_| format!("Kicked {nickname} from server"));
                                let _ = tx
                                    .send(BridgeEvent::AsyncOutcome(
                                        BridgeAsyncOutcome::MutationNotice {
                                            title: "Moderation".to_owned(),
                                            result,
                                        },
                                    ))
                                    .await;
                                wake_repaint(&repaint);
                            });
                        }
                        PendingConfirmAction::DeleteChannel {
                            tab_id,
                            channel_id,
                            channel_name,
                        } => {
                            let cached_revision = self.role_policy_revision.get(&tab_id).copied();
                            let app = Arc::clone(&self.app);
                            let tx = self.event_tx.clone();
                            let repaint = Arc::clone(&self.repaint_ctx);
                            let _ = self.spawn_task(async move {
                                let expected_revision = match cached_revision {
                                    Some(rev) if rev > 0 => Ok(rev),
                                    _ => app
                                        .role_state_for_tab(&tab_id, 0)
                                        .await
                                        .map(|state| state.policy.revision),
                                };
                                let (new_revision, result) = match expected_revision {
                                    Ok(rev) => {
                                        let change = RoleChannelChange {
                                            kind: ChannelChangeKind::DELETE,
                                            expected_revision: rev,
                                            channel_id,
                                            ..Default::default()
                                        };
                                        match app
                                            .change_role_channel_for_tab(&tab_id, &change)
                                            .await
                                        {
                                            Ok(res) => (
                                                Some(res.revision),
                                                Ok(format!("Deleted channel \"{channel_name}\"")),
                                            ),
                                            Err(err) => (None, Err(err)),
                                        }
                                    }
                                    Err(err) => (None, Err(err)),
                                };
                                let _ = tx
                                    .send(BridgeEvent::AsyncOutcome(
                                        BridgeAsyncOutcome::ChannelDeleted {
                                            tab_id,
                                            new_revision,
                                            result,
                                        },
                                    ))
                                    .await;
                                wake_repaint(&repaint);
                            });
                        }
                        PendingConfirmAction::DeleteMessage { tab_id, msg_id } => {
                            let app = Arc::clone(&self.app);
                            let tx = self.event_tx.clone();
                            let repaint = Arc::clone(&self.repaint_ctx);
                            let _ = self.spawn_task(async move {
                                let result = app
                                    .chat_delete_message_for_tab(&tab_id, msg_id)
                                    .await
                                    .map(|_| "Message deleted".to_owned());
                                let _ = tx
                                    .send(BridgeEvent::AsyncOutcome(
                                        BridgeAsyncOutcome::MutationNotice {
                                            title: "Delete message".to_owned(),
                                            result,
                                        },
                                    ))
                                    .await;
                                wake_repaint(&repaint);
                            });
                        }
                    }
                }
            }
            UiAction::DismissToast(id) => {
                self.ui_state.toasts.retain(|t| t.id != id);
            }
        }
    }

    // --- Internal helpers ----------------------------------------------------

    fn sync_admin_panel_active_tab(&mut self) {
        let cur_tab = self.ui_state.active_server().map(|s| s.tab_id.clone());
        if self.admin_panel_tab_id != cur_tab {
            self.clear_admin_panel_tab_data();
            self.admin_panel_tab_id = cur_tab;
        }
    }

    fn clear_admin_panel_tab_data(&mut self) {
        self.admin_roles_tab_id = None;
        self.webhooks_channel_id = 0;
        self.webhook_channel_by_id.clear();
        let ap = &mut self.ui_state.admin_panel;
        ap.roles.clear();
        ap.selected_role_id = None;
        ap.bans.clear();
        ap.audit_entries.clear();
        ap.webhooks.clear();
        ap.invite_url.clear();
        ap.invite_active = false;
        ap.invite_access_kind.clear();
        ap.invite_channel_id = 0;
        ap.status_message = None;
    }

    fn load_admin_tab_data(&mut self, tab: AdminTab) {
        self.sync_admin_panel_active_tab();
        let Some(tab_id) = self.ui_state.active_server().map(|s| s.tab_id.clone()) else {
            return;
        };
        if !self.app.connected() || tab_id.is_empty() {
            return;
        }
        match tab {
            AdminTab::Roles => {
                self.fetch_role_state_for_tab(&tab_id);
            }
            AdminTab::Moderation => {
                let app = Arc::clone(&self.app);
                let tx = self.event_tx.clone();
                let repaint = Arc::clone(&self.repaint_ctx);
                let _ = self.spawn_task(async move {
                    let result = app.ban_list_for_tab(&tab_id).await;
                    let _ = tx
                        .send(BridgeEvent::AsyncOutcome(BridgeAsyncOutcome::BansLoaded {
                            tab_id,
                            result,
                        }))
                        .await;
                    wake_repaint(&repaint);
                });
            }
            AdminTab::AuditLog => {
                let app = Arc::clone(&self.app);
                let tx = self.event_tx.clone();
                let repaint = Arc::clone(&self.repaint_ctx);
                let _ = self.spawn_task(async move {
                    let result = app.audit_log_for_tab(&tab_id, 0, 100).await;
                    let _ = tx
                        .send(BridgeEvent::AsyncOutcome(
                            BridgeAsyncOutcome::AuditLogLoaded { tab_id, result },
                        ))
                        .await;
                    wake_repaint(&repaint);
                });
            }
            AdminTab::Webhooks => {
                let ch_id = self
                    .ui_state
                    .active_server()
                    .map_or(0, |s| s.active_channel_id);
                if self.webhooks_channel_id != ch_id {
                    self.ui_state.admin_panel.webhooks.clear();
                    self.webhook_channel_by_id.clear();
                    self.webhooks_channel_id = ch_id;
                }
                if ch_id <= 0 {
                    return;
                }
                let app = Arc::clone(&self.app);
                let tx = self.event_tx.clone();
                let repaint = Arc::clone(&self.repaint_ctx);
                let _ = self.spawn_task(async move {
                    let result = app
                        .webhook_for_tab(
                            &tab_id,
                            WebhookRequest {
                                action: "list".to_owned(),
                                channel_id: ch_id,
                                id: 0,
                                name: String::new(),
                            },
                        )
                        .await;
                    let _ = tx
                        .send(BridgeEvent::AsyncOutcome(
                            BridgeAsyncOutcome::WebhooksLoaded {
                                tab_id,
                                channel_id: ch_id,
                                result,
                            },
                        ))
                        .await;
                    wake_repaint(&repaint);
                });
            }
            AdminTab::ChannelInvites => {
                let ch_id = self
                    .ui_state
                    .active_server()
                    .map_or(0, |s| s.active_channel_id);
                if ch_id > 0 {
                    if self.ui_state.admin_panel.invite_channel_id != ch_id {
                        self.ui_state.admin_panel.invite_channel_id = ch_id;
                        self.ui_state.admin_panel.invite_url = self
                            .invite_url_cache
                            .get(&(tab_id.clone(), ch_id))
                            .cloned()
                            .unwrap_or_default();
                        self.ui_state.admin_panel.invite_active =
                            !self.ui_state.admin_panel.invite_url.is_empty();
                        self.ui_state.admin_panel.invite_access_kind.clear();
                    }
                    let app = Arc::clone(&self.app);
                    let tx = self.event_tx.clone();
                    let repaint = Arc::clone(&self.repaint_ctx);
                    let _ = self.spawn_task(async move {
                        let result = app
                            .channel_invite_for_tab(
                                &tab_id,
                                ChannelInviteRequest {
                                    action: "get".to_owned(),
                                    channel_id: ch_id,
                                    access: String::new(),
                                    token: String::new(),
                                },
                            )
                            .await;
                        let _ = tx
                            .send(BridgeEvent::AsyncOutcome(
                                BridgeAsyncOutcome::ChannelInviteLoaded {
                                    tab_id,
                                    channel_id: ch_id,
                                    notify_on_success: false,
                                    result,
                                },
                            ))
                            .await;
                        wake_repaint(&repaint);
                    });
                }
            }
        }
    }

    fn sync_saved_password_hint(&mut self, addr: &str, nickname: &str) {
        let has_saved = self.login_password_store.as_ref().is_some_and(|store| {
            store.is_available()
                && store
                    .load(addr, nickname)
                    .is_ok_and(|p| !p.password.is_empty() || !p.server_password.is_empty())
        });
        self.ui_state.login.has_saved_password = has_saved;
        self.ui_state.login.remember_password = has_saved;
        self.ui_state.login.password_hint = if has_saved {
            Some("Saved passwords will be used automatically if left blank.".to_owned())
        } else {
            None
        };
    }

    fn start_reconnect_tab(
        &mut self,
        tab_id: String,
        addr: String,
        nickname: String,
        password: Zeroizing<String>,
        server_password: Zeroizing<String>,
    ) {
        let attempt_id = self.next_connect_attempt_id.fetch_add(1, Ordering::Relaxed);
        let app = Arc::clone(&self.app);
        let tx = self.event_tx.clone();
        let reconnect_tid = tab_id.clone();
        self.in_flight_reconnect_creds.insert(
            tab_id.clone(),
            PendingReconnectTofu {
                tab_id: tab_id.clone(),
                addr: addr.clone(),
                nickname: nickname.clone(),
                password: Zeroizing::new((*password).clone()),
                server_password: Zeroizing::new((*server_password).clone()),
            },
        );
        if !self.spawn_task(async move {
            let result = app
                .reconnect_tab(
                    &reconnect_tid,
                    (*password).clone(),
                    (*server_password).clone(),
                )
                .await;
            let _ = tx
                .send(BridgeEvent::AsyncOutcome(
                    BridgeAsyncOutcome::ConnectCompleted {
                        attempt_id,
                        reconnect_tab_id: Some(reconnect_tid),
                        addr,
                        nickname,
                        result,
                    },
                ))
                .await;
        }) {
            self.in_flight_reconnect_creds.remove(&tab_id);
            let err = "Cannot reconnect: async runtime is unavailable.".to_owned();
            if let Some(srv) = self
                .ui_state
                .servers
                .iter_mut()
                .find(|s| s.tab_id == tab_id)
            {
                srv.reconnecting = false;
                srv.connection_overlay = Some(ConnectionOverlayState::Disconnected {
                    reason: Some(err.clone()),
                });
            }
            self.push_toast("Reconnect failed", &err, ToastTone::Error);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn start_connect(
        &mut self,
        addr: String,
        nickname: String,
        display_name: String,
        password: Zeroizing<String>,
        server_password: Zeroizing<String>,
        remember_password: bool,
        guest_mode: bool,
    ) {
        self.ui_state.login.connecting = true;
        self.ui_state.login.error = None;
        self.ui_state.login.error_field = None;
        self.ui_state.login.error_technical_details = None;
        self.ui_state.login.tofu_prompt = None;
        let attempt_id = self.next_connect_attempt_id.fetch_add(1, Ordering::Relaxed);
        let german = self
            .ui_state
            .settings_draft
            .settings
            .speech_language
            .eq_ignore_ascii_case("de");
        self.ui_state.connect_splash = Some(ConnectSplashState::start(&addr, german, attempt_id));
        self.pending_connect = Some(PendingConnectContext {
            attempt_id,
            reconnect_tab_id: None,
            addr: addr.clone(),
            nickname: nickname.clone(),
            display_name: display_name.clone(),
            password: password.clone(),
            server_password: server_password.clone(),
            remember_password,
            guest_mode,
        });

        let app = Arc::clone(&self.app);
        let tx = self.event_tx.clone();
        if !self.spawn_task(async move {
            let result = if guest_mode && server_password.is_empty() {
                app.connect_guest_bookmark_tab_with_id("", &addr, &nickname)
                    .await
            } else if guest_mode {
                // Guest auth uses empty account password while still passing server_password.
                app.connect_named_bookmark_tab_with_id(
                    "",
                    &addr,
                    &nickname,
                    "",
                    "",
                    server_password.as_str(),
                )
                .await
            } else {
                app.connect_named_bookmark_tab_with_id(
                    "",
                    &addr,
                    &nickname,
                    &display_name,
                    password.as_str(),
                    server_password.as_str(),
                )
                .await
            };
            let _ = tx
                .send(BridgeEvent::AsyncOutcome(
                    BridgeAsyncOutcome::ConnectCompleted {
                        attempt_id,
                        reconnect_tab_id: None,
                        addr,
                        nickname,
                        result,
                    },
                ))
                .await;
        }) {
            self.ui_state.login.connecting = false;
            self.ui_state.connect_splash = None;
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

    fn allocate_server_msg_id(&self, wire_id: u64) -> u64 {
        if wire_id > 0 && wire_id < LOCAL_RATCHET_MSG_ID_BASE {
            return wire_id;
        }
        loop {
            let raw = self.next_msg_id.fetch_add(1, Ordering::Relaxed);
            let masked = raw & (LOCAL_RATCHET_MSG_ID_BASE - 1);
            if masked > 0 {
                return masked;
            }
        }
    }

    fn remove_server_tab(&mut self, idx: usize) -> Option<ServerTabState> {
        let (removed, detached_mgr) = self.remove_server_tab_detached(idx)?;
        if let Some(mgr) = detached_mgr {
            if let Ok(rt) = tokio::runtime::Handle::try_current() {
                rt.spawn_blocking(move || mgr.close());
            } else {
                mgr.close();
            }
        }
        Some(removed)
    }

    fn remove_server_tab_detached(
        &mut self,
        idx: usize,
    ) -> Option<(
        ServerTabState,
        Option<Arc<noxa_client::ratchet::RatchetSessionManager>>,
    )> {
        if idx >= self.ui_state.servers.len() {
            return None;
        }
        let removed = self.ui_state.servers.remove(idx);
        let detached_mgr = self
            .e2ee_hooks
            .as_ref()
            .and_then(|hooks| hooks.detach_tab(&removed.tab_id));
        self.scoped_messages
            .retain(|(tid, _), _| tid != &removed.tab_id);
        self.channel_history_loaded
            .retain(|(tid, _)| tid != &removed.tab_id);
        self.channel_history_in_flight
            .retain(|(tid, _)| tid != &removed.tab_id);
        self.dm_history_loaded_tabs.remove(&removed.tab_id);
        self.conversation_history_loaded
            .retain(|(tid, _)| tid != &removed.tab_id);
        self.replaying_tabs.remove(&removed.tab_id);
        self.pre_deafen_muted.remove(&removed.tab_id);
        self.tab_muted_fallback.remove(&removed.tab_id);
        self.cancel_tab_reconnect(&removed.tab_id);
        self.reconnect_disabled_tabs.remove(&removed.tab_id);
        self.in_flight_reconnect_creds.remove(&removed.tab_id);
        if self
            .pending_reconnect_tofu
            .as_ref()
            .is_some_and(|p| p.tab_id == removed.tab_id)
        {
            self.pending_reconnect_tofu = None;
        }
        self.shutdown_jitter_by_tab.remove(&removed.tab_id);
        self.invite_url_cache
            .retain(|(tid, _), _| tid != &removed.tab_id);
        if idx == self.ui_state.active_server_idx
            || self.admin_roles_tab_id.as_deref() == Some(removed.tab_id.as_str())
            || self.admin_panel_tab_id.as_deref() == Some(removed.tab_id.as_str())
        {
            self.clear_admin_panel_tab_data();
            self.admin_panel_tab_id = None;
        }
        self.seen_ratchet_keys.remove(&removed.tab_id);
        self.ratchet_msg_lookup
            .retain(|(tid, _), _| tid != &removed.tab_id);
        self.pending_ratchet_changes
            .retain(|(tid, _), _| tid != &removed.tab_id);
        self.client_id_to_uid.remove(&removed.tab_id);
        self.role_policy_revision.remove(&removed.tab_id);
        self.server_roles_by_tab.remove(&removed.tab_id);
        self.committed_voice.remove(&removed.tab_id);
        self.voice_seq_by_tab.remove(&removed.tab_id);
        self.latest_send_seq_by_tab.remove(&removed.tab_id);
        self.ui_state.settings_draft.linked_devices.clear();
        self.release_capture_lease_for_tab(&removed.tab_id);
        if self.rules_prompt_tab_id.as_deref() == Some(removed.tab_id.as_str()) {
            self.rules_prompt_tab_id = None;
            self.ui_state.login.rules_prompt = None;
        }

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
        Some((removed, detached_mgr))
    }

    fn record_closed_tab(&mut self, tab_id: &str) {
        if tab_id.is_empty() {
            return;
        }
        if self.closed_tab_ids.insert(tab_id.to_owned()) {
            self.closed_tab_order.push_back(tab_id.to_owned());
            while self.closed_tab_order.len() > 256 {
                if let Some(evicted) = self.closed_tab_order.pop_front() {
                    self.closed_tab_ids.remove(&evicted);
                }
            }
        }
    }

    fn resolve_target_tab_idx(&self, origin_tab_id: Option<&str>) -> Option<usize> {
        if let Some(tid) = origin_tab_id.filter(|s| !s.is_empty()) {
            self.ui_state.servers.iter().position(|s| s.tab_id == tid)
        } else if !self.ui_state.servers.is_empty() {
            Some(
                self.ui_state
                    .active_server_idx
                    .min(self.ui_state.servers.len() - 1),
            )
        } else {
            None
        }
    }

    fn target_tab_id(&self, origin_tab_id: Option<&str>) -> Option<String> {
        self.resolve_target_tab_idx(origin_tab_id)
            .and_then(|idx| self.ui_state.servers.get(idx).map(|s| s.tab_id.clone()))
    }

    fn cm_for_origin(&self, origin_tab_id: Option<&str>) -> Option<Arc<noxa_client::ConnManager>> {
        if let Some(tid) = origin_tab_id.filter(|s| !s.is_empty()) {
            self.app.tab_cm_by_id(tid)
        } else {
            self.app.cm_load()
        }
    }

    fn cm_for_tab(
        &self,
        tab_id: &str,
        origin_tab_id: Option<&str>,
    ) -> Option<Arc<noxa_client::ConnManager>> {
        if !tab_id.is_empty() {
            self.app.tab_cm_by_id(tab_id).or_else(|| {
                if origin_tab_id.is_none() {
                    self.app.cm_load()
                } else {
                    None
                }
            })
        } else if origin_tab_id.is_none() {
            self.app.cm_load()
        } else {
            None
        }
    }

    fn self_ids_for_tab(&self, tab_id: &str, origin_tab_id: Option<&str>) -> (String, String) {
        let (cid, mut uid) = if let Some(cm) = self.cm_for_tab(tab_id, origin_tab_id) {
            let snap = cm.session_snapshot();
            let uid = if !snap.unique_id.is_empty() {
                snap.unique_id
            } else {
                self.app.identity_uid()
            };
            (snap.client_id, uid)
        } else {
            (self.app.client_id(), self.app.identity_uid())
        };
        if uid.is_empty() {
            uid = self.ui_state.settings_draft.identity_uid.clone();
        }
        (cid, uid)
    }

    fn resolve_member_uid(
        &self,
        tab_id: &str,
        raw_uid: Option<&str>,
        raw_cid: Option<&str>,
    ) -> String {
        if let Some(u) = raw_uid.filter(|s| !s.is_empty()) {
            return u.to_owned();
        }
        if let Some(c) = raw_cid.filter(|s| !s.is_empty()) {
            if let Some(mapped) = self.client_id_to_uid.get(tab_id).and_then(|map| map.get(c)) {
                return mapped.clone();
            }
            return c.to_owned();
        }
        String::new()
    }

    fn fetch_role_state_for_tab(&mut self, tab_id: &str) {
        if tab_id.is_empty() {
            return;
        }
        let app = Arc::clone(&self.app);
        let tx = self.event_tx.clone();
        let tid = tab_id.to_owned();
        let _ = self.spawn_task(async move {
            let result = app.role_state_for_tab(&tid, 0).await;
            let _ = tx
                .send(BridgeEvent::AsyncOutcome(
                    BridgeAsyncOutcome::RoleStateLoaded {
                        tab_id: tid,
                        result,
                    },
                ))
                .await;
        });
    }

    fn save_settings_inner(&mut self, mut next: Settings, preserve_external_fields: bool) {
        let draft_recents = self
            .ui_state
            .settings_draft
            .committed_snapshot
            .as_ref()
            .map(|c| c.recents.clone())
            .unwrap_or_else(|| self.ui_state.settings_draft.settings.recents.clone());
        match self.app.update_settings(|s| {
            if preserve_external_fields
                && (next.recents == draft_recents
                    || (next.recents.is_empty() && !s.recents.is_empty()))
            {
                next.recents = s.recents.clone();
            }
            *s = next.clone();
        }) {
            Ok(saved) => {
                *self
                    .settings_snapshot
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) = saved.clone();
                self.hotkeys
                    .apply_settings_hotkeys(&supported_hotkey_settings(&saved));
                self.ui_state.compact_mode = saved.compact_mode;
                let _ = self.app.set_window_opacity(saved.window_opacity);
                let _ = self.app.set_always_on_top(saved.always_on_top);
                self.ui_state.login.recents = saved.recents.clone();
                self.ui_state.login.bookmarks = saved.bookmarks.clone();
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

    fn send_message_for_tab(
        &mut self,
        tab_id: String,
        channel_id: i64,
        dm_id: Option<String>,
        scope: ComposerScope,
        text: String,
        reply_to_id: Option<u64>,
    ) {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return;
        }
        let target_idx = self
            .ui_state
            .servers
            .iter()
            .position(|s| s.tab_id == tab_id)
            .or_else(|| {
                (!self.ui_state.servers.is_empty()).then_some(
                    self.ui_state
                        .active_server_idx
                        .min(self.ui_state.servers.len() - 1),
                )
            });
        if scope == ComposerScope::Direct && !self.dm_e2ee_supported {
            let err = "E2EE direct-message encryption hooks are not configured in this headless host build.";
            if let Some(idx) = target_idx {
                self.ui_state.servers[idx].send_error = Some(err.to_owned());
            }
            self.push_toast("Direct messages unavailable", err, ToastTone::Error);
            return;
        }
        let mut scope_changed = false;
        let reply_preview = if let Some(idx) = target_idx {
            let srv = &mut self.ui_state.servers[idx];
            if scope == ComposerScope::Server && srv.composer_scope != ComposerScope::Server {
                srv.composer_scope = ComposerScope::Server;
                scope_changed = true;
            }
            srv.last_submitted_draft
                .take()
                .and_then(|(_, r)| r)
                .or_else(|| {
                    reply_to_id.and_then(|rid| {
                        srv.messages
                            .iter()
                            .find(|m| m.id == rid)
                            .map(|m| ReplyPreview {
                                message_id: m.id,
                                author_name: m.author_name.clone(),
                                excerpt: m.text.chars().take(120).collect(),
                            })
                    })
                })
        } else {
            None
        };
        if scope_changed && target_idx == Some(self.ui_state.active_server_idx) {
            self.refresh_active_server_messages();
        }

        let send_seq = self.next_send_seq.fetch_add(1, Ordering::Relaxed);
        if !tab_id.is_empty() {
            self.latest_send_seq_by_tab.insert(tab_id.clone(), send_seq);
        }

        let (wire_scope, target, is_group_conversation) = match scope {
            ComposerScope::Server => ("global", String::new(), false),
            ComposerScope::Direct => {
                // Privacy guard: never silently fall back to the last opened DM
                // when no explicit recipient was passed by the caller.
                let Some(explicit_dm_id) = dm_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|id| !id.is_empty())
                    .map(str::to_owned)
                else {
                    let err = "Select a direct-message recipient first.";
                    if let Some(idx) = target_idx {
                        self.ui_state.servers[idx].send_error = Some(err.to_owned());
                    }
                    self.push_toast("Direct message recipient required", err, ToastTone::Warn);
                    return;
                };
                let srv_opt = target_idx.and_then(|idx| self.ui_state.servers.get(idx));
                let matched_conv = srv_opt.and_then(|s| {
                    s.dm_conversations.iter().find(|d| {
                        d.id == explicit_dm_id
                            || (!d.peer_uid.is_empty() && d.peer_uid == explicit_dm_id)
                    })
                });
                if let Some(conv) = matched_conv
                    && conv.is_group
                {
                    ("group", conv.id.clone(), true)
                } else {
                    let peer = matched_conv
                        .and_then(|d| (!d.peer_uid.is_empty()).then(|| d.peer_uid.clone()))
                        .unwrap_or(explicit_dm_id);
                    ("direct", peer, false)
                }
            }
            ComposerScope::Channel => {
                let ch = if channel_id > 0 {
                    channel_id
                } else {
                    target_idx
                        .and_then(|idx| self.ui_state.servers.get(idx))
                        .map_or(0, |s| s.active_channel_id)
                };
                if ch > 0 {
                    ("channel", ch.to_string(), false)
                } else {
                    ("global", String::new(), false)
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
            let res = if is_group_conversation {
                let effective_tab = if !tab_for_task.is_empty() {
                    tab_for_task.clone()
                } else {
                    app.list_tabs()
                        .into_iter()
                        .find(|t| t.active)
                        .map(|t| t.id)
                        .unwrap_or_default()
                };
                let reference = new_client_msg_id();
                app.send_conversation_for_tab(&effective_tab, &target, &body, &reference)
                    .await
                    .map(|_| ())
            } else if !tab_for_task.is_empty() {
                app.send_chat_reply_for_tab(&tab_for_task, &scope_str, &target, &body, reply_i64)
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

    fn release_capture_lease_for_tab(&mut self, tab_id: &str) {
        if self
            .active_capture_lease
            .as_ref()
            .is_some_and(|(owner, _)| owner == tab_id)
            && let Some((_, lease)) = self.active_capture_lease.take()
        {
            let _ = self.display_power.release(&lease);
            self.priority_boost.set("capture", false);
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

    fn message_is_encrypted(&self, tab_id: &str, msg_id: u64) -> bool {
        if self
            .ui_state
            .servers
            .iter()
            .find(|s| s.tab_id == tab_id)
            .is_some_and(|srv| {
                srv.messages
                    .iter()
                    .any(|m| m.id == msg_id && m.e2ee_state == E2eeBadgeState::Encrypted)
            })
        {
            return true;
        }
        self.scoped_messages.iter().any(|((tid, _), msgs)| {
            tid == tab_id
                && msgs
                    .iter()
                    .any(|m| m.id == msg_id && m.e2ee_state == E2eeBadgeState::Encrypted)
        })
    }

    fn message_is_encrypted_dm(&self, tab_id: &str, msg_id: u64) -> bool {
        self.scoped_messages.iter().any(|((tid, scope), msgs)| {
            tid == tab_id
                && matches!(scope, ChatScope::Dm(_))
                && msgs
                    .iter()
                    .any(|m| m.id == msg_id && m.e2ee_state == E2eeBadgeState::Encrypted)
        })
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
        let canonical = canonical_server_destination(addr).ok()?;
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

    fn push_notification(&mut self, title: &str, body: &str, timestamp: &str) {
        const MAX_NOTIFICATIONS: usize = 100;
        let id = self.next_toast_id.fetch_add(1, Ordering::Relaxed);
        self.ui_state.unread_notifications = self.ui_state.unread_notifications.saturating_add(1);
        self.ui_state.notifications.insert(
            0,
            NotificationEntry {
                id,
                title: sanitize_display_text(title),
                body: sanitize_display_text(body),
                timestamp: sanitize_display_text(timestamp),
                unread: true,
            },
        );
        if self.ui_state.notifications.len() > MAX_NOTIFICATIONS {
            self.ui_state.notifications.truncate(MAX_NOTIFICATIONS);
        }
    }

    fn push_toast(&mut self, title: &str, body: &str, tone: ToastTone) {
        let id = self.next_toast_id.fetch_add(1, Ordering::Relaxed);
        self.ui_state.push_toast(id, title, body, tone);
    }

    fn maybe_show_native_toast(
        &mut self,
        tab_id: &str,
        conversation: &str,
        title: &str,
        body: &str,
        replyable: bool,
    ) {
        let settings = self.app.get_settings();
        let now_minute = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| ((d.as_secs() / 60) % 1440) as u16)
            .unwrap_or(0);
        if settings.dnd_enabled
            || is_in_dnd_quiet_hours(&settings.dnd_from, &settings.dnd_to, now_minute)
            || settings.windows_notifications == Some(false)
        {
            return;
        }
        let show_previews = settings.native_notification_previews != Some(false);
        let (effective_title, effective_body) = if show_previews {
            (title, body)
        } else {
            ("noXa", "New message")
        };
        if !self.toasts.available() {
            let _ = self
                .balloon_notifier
                .notify(effective_title, effective_body);
            return;
        }
        let seq = self.next_native_toast_seq.fetch_add(1, Ordering::Relaxed);
        let token = generate_toast_token(seq);
        let req = NativeToastRequest {
            token: token.clone(),
            conversation: conversation.to_owned(),
            title: effective_title.to_owned(),
            body: effective_body.to_owned(),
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
        if self.toasts.show(&req, Instant::now()).is_ok() {
            self.toast_origins
                .insert(token.clone(), (tab_id.to_owned(), conversation.to_owned()));
            self.toast_origin_order.push_back(token);
            while self.toast_origin_order.len() > 256 {
                if let Some(evicted) = self.toast_origin_order.pop_front() {
                    self.toast_origins.remove(&evicted);
                }
            }
        } else {
            // Fall back to text-only balloon notification when native toast
            // delivery fails or does not support actionable/replyable toasts.
            let _ = self
                .balloon_notifier
                .notify(effective_title, effective_body);
        }
    }

    fn is_active_server_deafened(&self) -> bool {
        let Some(srv) = self.ui_state.active_server() else {
            return false;
        };
        if let Some(call) = srv.active_call.as_ref() {
            call.deafened
        } else {
            self.tab_muted_fallback
                .get(&srv.tab_id)
                .is_some_and(|(_, deafened)| *deafened)
        }
    }

    fn play_sound_cue(&self, key: &str) {
        if let Some(srv) = self.ui_state.active_server()
            && self.replaying_tabs.contains(&srv.tab_id)
        {
            return;
        }
        if self.is_active_server_deafened() {
            return;
        }
        let settings = self.app.get_settings();
        if settings.dnd_enabled {
            return;
        }
        self.play_sound_cue_force(key);
    }

    fn play_sound_cue_force(&self, key: &str) {
        let settings = self.app.get_settings();
        if !settings.effects_enabled || !settings.play_sounds {
            return;
        }
        if let Some(cue) = self.audio_cues.resolve_sound(key) {
            let vol = (settings.sound_volume.clamp(0, 200) as f32) / 100.0;
            if let Err(err) = self.audio_playback.play_cue(&cue, cue.gain * vol) {
                tracing::warn!(cue = key, error = %err, "sound cue playback failed");
            }
        } else {
            tracing::warn!(cue = key, "unknown sound cue key");
        }
    }

    fn play_speech_cue(&self, key: &str) {
        let settings = self.app.get_settings();
        if !settings.spoken_messages || settings.dnd_enabled || self.is_active_server_deafened() {
            return;
        }
        let locale = SpeechLocale::from_code(&settings.speech_language);
        if let Some(cue) = self.audio_cues.resolve_speech(locale, key) {
            let vol = (settings.speech_volume.clamp(0, 200) as f32) / 100.0;
            if let Err(err) = self.audio_playback.play_cue(&cue, cue.gain * vol) {
                tracing::warn!(cue = key, error = %err, "speech cue playback failed");
            }
        }
    }

    fn cancel_tab_reconnect(&mut self, tab_id: &str) {
        self.reconnect_attempt_by_tab.remove(tab_id);
        if let Some(handle) = self.reconnect_tasks_by_tab.remove(tab_id) {
            handle.abort();
        }
    }

    fn schedule_tab_reconnect(&mut self, tab_id: String, attempt: u32) {
        if let Some(old) = self.reconnect_tasks_by_tab.remove(&tab_id) {
            old.abort();
        }
        self.reconnect_attempt_by_tab
            .insert(tab_id.clone(), attempt);
        // Go's reconnect schedule: 5s first, then min(30s, 10s * 2^min(2, n-2)),
        // plus optional server shutdown jitter on attempt 1.
        let base_secs: u64 = if attempt <= 1 {
            5 + self.shutdown_jitter_by_tab.remove(&tab_id).unwrap_or(0)
        } else {
            let exp = (attempt - 2).min(2);
            (10u64 << exp).min(30)
        };
        if let Some(srv) = self
            .ui_state
            .servers
            .iter_mut()
            .find(|s| s.tab_id == tab_id)
        {
            srv.reconnecting = true;
            srv.connection_overlay = Some(ConnectionOverlayState::Reconnecting {
                attempt,
                next_retry_secs: Some(base_secs as f32),
            });
        }
        let Ok(rt) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let tx = self.event_tx.clone();
        let repaint = Arc::clone(&self.repaint_ctx);
        let tid = tab_id.clone();
        let handle = rt.spawn(async move {
            tokio::time::sleep(std::time::Duration::from_secs(base_secs)).await;
            let _ = tx
                .send(BridgeEvent::AsyncOutcome(
                    BridgeAsyncOutcome::ReconnectTimerFired {
                        tab_id: tid,
                        attempt,
                    },
                ))
                .await;
            wake_repaint(&repaint);
        });
        self.reconnect_tasks_by_tab.insert(tab_id, handle);
    }

    fn ensure_channel_history_loaded(&mut self, tab_id: &str, channel_id: i64) {
        let key = (tab_id.to_owned(), channel_id);
        if self.channel_history_loaded.contains(&key)
            || self.channel_history_in_flight.contains(&key)
        {
            return;
        }
        self.fetch_channel_history_for_tab(tab_id, channel_id, 0);
    }

    fn fetch_channel_history_for_tab(&mut self, tab_id: &str, channel_id: i64, before_id: i64) {
        let key = (tab_id.to_owned(), channel_id);
        if !self.channel_history_in_flight.insert(key.clone()) {
            return;
        }
        let app = Arc::clone(&self.app);
        let tx = self.event_tx.clone();
        let repaint = Arc::clone(&self.repaint_ctx);
        let tid = tab_id.to_owned();
        if !self.spawn_task(async move {
            let result = app
                .chat_history_for_tab(&tid, channel_id, before_id, 50)
                .await;
            let _ = tx
                .send(BridgeEvent::AsyncOutcome(
                    BridgeAsyncOutcome::ChannelHistoryLoaded {
                        tab_id: tid,
                        channel_id,
                        before_id,
                        result,
                    },
                ))
                .await;
            wake_repaint(&repaint);
        }) {
            self.channel_history_in_flight.remove(&key);
        }
    }

    fn ensure_dm_and_conversations_loaded(&mut self, tab_id: &str) {
        // 1. Load persisted local encrypted `.vcxdm` 1:1 DM peers & history strictly
        //    under this tab's captured identity context so multi-tab identities never cross-contaminate.
        if !self.dm_history_loaded_tabs.contains(tab_id)
            && let Ok(dm_ctx) = self.app.dm_history_context_for_tab(tab_id)
            && self.dm_history_loaded_tabs.insert(tab_id.to_owned())
        {
            let app_local = Arc::clone(&self.app);
            let tx_local = self.event_tx.clone();
            let repaint_local = Arc::clone(&self.repaint_ctx);
            let tid_local = tab_id.to_owned();
            if !self.spawn_task(async move {
                let result = tokio::task::spawn_blocking(move || {
                    let peers = app_local.dm_history_peers_for_context(&dm_ctx)?;
                    let mut loaded = Vec::with_capacity(peers.len());
                    for peer in peers {
                        let entries = app_local
                            .dm_history_load_for_context(&dm_ctx, &peer.unique_id)
                            .unwrap_or_default();
                        loaded.push((peer, entries));
                    }
                    Ok::<_, String>(loaded)
                })
                .await
                .unwrap_or_else(|e| Err(e.to_string()));
                let _ = tx_local
                    .send(BridgeEvent::AsyncOutcome(
                        BridgeAsyncOutcome::LocalDmHistoryLoaded {
                            tab_id: tid_local,
                            result,
                        },
                    ))
                    .await;
                wake_repaint(&repaint_local);
            }) {
                self.dm_history_loaded_tabs.remove(tab_id);
            }
        }

        // 2. Fetch server-side private group conversations list when this specific tab is connected.
        if self
            .app
            .tab_cm_by_id(tab_id)
            .is_some_and(|cm| cm.connected())
            && self.conversations_loaded_tabs.insert(tab_id.to_owned())
        {
            let app_srv = Arc::clone(&self.app);
            let tx_srv = self.event_tx.clone();
            let repaint_srv = Arc::clone(&self.repaint_ctx);
            let tid_srv = tab_id.to_owned();
            if !self.spawn_task(async move {
                let result = app_srv
                    .conversation_for_tab(
                        &tid_srv,
                        ConversationRequest {
                            action: "list".to_owned(),
                            ..Default::default()
                        },
                    )
                    .await;
                let _ = tx_srv
                    .send(BridgeEvent::AsyncOutcome(
                        BridgeAsyncOutcome::ConversationsLoaded {
                            tab_id: tid_srv,
                            result,
                        },
                    ))
                    .await;
                wake_repaint(&repaint_srv);
            }) {
                self.conversations_loaded_tabs.remove(tab_id);
            }
        }
    }

    fn ensure_conversation_history_loaded(&mut self, tab_id: &str, conversation_id: &str) {
        let key = (tab_id.to_owned(), conversation_id.to_owned());
        if self.conversation_history_loaded.contains(&key) {
            return;
        }
        let app = Arc::clone(&self.app);
        let tx = self.event_tx.clone();
        let repaint = Arc::clone(&self.repaint_ctx);
        let tid = tab_id.to_owned();
        let cid = conversation_id.to_owned();
        let _ = self.spawn_task(async move {
            let result = app
                .conversation_for_tab(
                    &tid,
                    ConversationRequest {
                        action: "history".to_owned(),
                        id: cid.clone(),
                        ..Default::default()
                    },
                )
                .await;
            let _ = tx
                .send(BridgeEvent::AsyncOutcome(
                    BridgeAsyncOutcome::ConversationHistoryLoaded {
                        tab_id: tid,
                        conversation_id: cid,
                        result,
                    },
                ))
                .await;
            wake_repaint(&repaint);
        });
    }

    fn merge_channel_history(
        &mut self,
        tab_id: &str,
        channel_id: i64,
        entries: Vec<ChatHistoryEntry>,
    ) {
        let (_, self_uid) = self.self_ids_for_tab(tab_id, Some(tab_id));
        let scope = ChatScope::Channel(channel_id);
        let scoped = self
            .scoped_messages
            .entry((tab_id.to_owned(), scope.clone()))
            .or_default();
        for entry in entries {
            let msg_id = u64::try_from(entry.id).unwrap_or(0);
            if msg_id == 0 || scoped.iter().any(|m| m.id == msg_id) {
                continue;
            }
            let sent_at_ms = normalize_unix_ms(entry.sent_at).unwrap_or(0);
            let timestamp = if sent_at_ms > 0 {
                format_unix_ms_timestamp(sent_at_ms)
            } else {
                String::new()
            };
            let raw_body = if entry.deleted {
                "[Message deleted]".to_owned()
            } else {
                entry.body
            };
            let (clean_text, attachments) = extract_file_attachments(&raw_body);
            let author_name = if !entry.from_nickname.is_empty() {
                sanitize_display_text(&entry.from_nickname)
            } else {
                shorten_uid(&entry.from_unique_id)
            };
            let e2ee_state = if entry.deleted {
                E2eeBadgeState::None
            } else if entry.enc_verified {
                E2eeBadgeState::Encrypted
            } else {
                E2eeBadgeState::Warning
            };
            let reactions: Vec<ReactionChip> = entry
                .reactions
                .into_iter()
                .filter(|(_, count)| *count > 0)
                .map(|(emoji, count)| ReactionChip {
                    emoji,
                    count: u32::try_from(count).unwrap_or(u32::MAX),
                    reacted_by_self: false,
                })
                .collect();
            let reply_to = (entry.reply_to_id > 0).then(|| ReplyPreview {
                message_id: u64::try_from(entry.reply_to_id).unwrap_or(0),
                author_name: "Message".to_owned(),
                excerpt: format!("Reply to #{}", entry.reply_to_id),
            });
            scoped.push(ChatMessageItem {
                id: msg_id,
                author_uid: entry.from_unique_id.clone(),
                author_name: author_name.clone(),
                author_initials: initials_of(&author_name),
                timestamp,
                sent_at_ms,
                text: clean_text,
                edited: entry.edited_at > 0,
                is_self: !self_uid.is_empty() && entry.from_unique_id == self_uid,
                e2ee_state,
                reply_to,
                reactions,
                attachments,
                ..Default::default()
            });
        }
        scoped.sort_by_key(|m| (m.sent_at_ms, m.id));
        recompute_thread_counts(scoped);
        self.refresh_active_server_messages();
    }

    fn merge_local_dm_history(&mut self, tab_id: &str, peers: Vec<(DmPeer, Vec<DmEntry>)>) {
        let Some(target_idx) = self
            .ui_state
            .servers
            .iter()
            .position(|s| s.tab_id == tab_id)
        else {
            return;
        };
        for (peer, entries) in peers {
            if peer.unique_id.is_empty() {
                continue;
            }
            let dm_id = peer.unique_id.clone();
            let title = if !peer.nickname.is_empty() {
                sanitize_display_text(&peer.nickname)
            } else {
                self.ui_state.servers[target_idx]
                    .members
                    .iter()
                    .find(|m| m.unique_id == dm_id)
                    .map(|m| m.nickname.clone())
                    .unwrap_or_else(|| shorten_uid(&dm_id))
            };
            let last_preview = peer
                .last
                .as_ref()
                .map(|l| extract_file_attachments(&l.body).0)
                .unwrap_or_default();
            let last_ts = normalize_unix_ms(peer.last_at)
                .map(format_unix_ms_timestamp)
                .unwrap_or_default();
            {
                let srv = &mut self.ui_state.servers[target_idx];
                if let Some(existing) = srv.dm_conversations.iter_mut().find(|d| d.id == dm_id) {
                    if existing.last_preview.is_empty() && !last_preview.is_empty() {
                        existing.last_preview = last_preview;
                        existing.last_timestamp = last_ts;
                    }
                    if existing.title.is_empty() || existing.title == dm_id {
                        existing.title = title.clone();
                    }
                } else {
                    srv.dm_conversations.push(DmConversationItem {
                        id: dm_id.clone(),
                        peer_uid: dm_id.clone(),
                        title: title.clone(),
                        is_group: false,
                        last_preview,
                        last_timestamp: last_ts,
                        e2ee_state: E2eeBadgeState::Encrypted,
                        ..Default::default()
                    });
                }
            }
            let scoped = self
                .scoped_messages
                .entry((tab_id.to_owned(), ChatScope::Dm(dm_id.clone())))
                .or_default();
            for entry in entries {
                let sent_at_ms = normalize_unix_ms(entry.sent_at).unwrap_or(0);
                let timestamp = if sent_at_ms > 0 {
                    format_unix_ms_timestamp(sent_at_ms)
                } else {
                    String::new()
                };
                let raw_body = if entry.deleted || entry.redacted {
                    "[Message deleted]".to_owned()
                } else {
                    entry.body
                };
                let (clean_text, attachments) = extract_file_attachments(&raw_body);
                let author_name = if !entry.from_nickname.is_empty() {
                    sanitize_display_text(&entry.from_nickname)
                } else if entry.is_self {
                    self.ui_state.servers[target_idx].nickname.clone()
                } else {
                    title.clone()
                };
                let msg_id = if entry.seq > 0 {
                    LOCAL_DM_HISTORY_MSG_ID_BASE
                        | (u64::try_from(entry.seq).unwrap_or(1) & LOCAL_MSG_ID_SEQ_MASK)
                } else {
                    let seq = self
                        .next_local_ratchet_msg_id
                        .fetch_add(1, Ordering::Relaxed);
                    LOCAL_DM_HISTORY_MSG_ID_BASE | (seq & LOCAL_MSG_ID_SEQ_MASK)
                };
                if scoped.iter().any(|m| {
                    m.id == msg_id
                        || (sent_at_ms > 0
                            && m.sent_at_ms == sent_at_ms
                            && m.author_uid == entry.from_unique_id
                            && m.text == clean_text)
                }) {
                    continue;
                }
                scoped.push(ChatMessageItem {
                    id: msg_id,
                    author_uid: entry.from_unique_id,
                    author_name: author_name.clone(),
                    author_initials: initials_of(&author_name),
                    timestamp,
                    sent_at_ms,
                    text: clean_text,
                    edited: entry.edited || entry.edited_at > 0,
                    is_self: entry.is_self,
                    e2ee_state: if entry.enc_verified {
                        E2eeBadgeState::Encrypted
                    } else {
                        E2eeBadgeState::None
                    },
                    attachments,
                    ..Default::default()
                });
            }
            scoped.sort_by_key(|m| (m.sent_at_ms, m.id));
        }
        self.refresh_active_server_messages();
    }

    fn merge_conversations_list(
        &mut self,
        tab_id: &str,
        conversations: Vec<noxa_netproto::Conversation>,
    ) {
        let Some(target_idx) = self
            .ui_state
            .servers
            .iter()
            .position(|s| s.tab_id == tab_id)
        else {
            return;
        };
        let srv = &mut self.ui_state.servers[target_idx];
        for conv in conversations {
            if conv.id.is_empty() {
                continue;
            }
            let title = if !conv.name.is_empty() {
                sanitize_display_text(&conv.name)
            } else {
                format!("Group {}", shorten_uid(&conv.id))
            };
            let member_count = u32::try_from(conv.members.len()).unwrap_or(u32::MAX);
            let unread = u32::try_from(conv.unread_count.max(0)).unwrap_or(0);
            if let Some(existing) = srv.dm_conversations.iter_mut().find(|d| d.id == conv.id) {
                existing.title = title;
                existing.is_group = true;
                existing.member_count = member_count;
                existing.unread_count = unread;
                existing.e2ee_state = E2eeBadgeState::Encrypted;
            } else {
                srv.dm_conversations.push(DmConversationItem {
                    id: conv.id,
                    peer_uid: String::new(),
                    title,
                    is_group: true,
                    member_count,
                    unread_count: unread,
                    e2ee_state: E2eeBadgeState::Encrypted,
                    ..Default::default()
                });
            }
        }
    }

    fn merge_conversation_history(
        &mut self,
        tab_id: &str,
        conversation_id: &str,
        messages: Vec<ConversationMessage>,
    ) {
        let (_, self_uid) = self.self_ids_for_tab(tab_id, Some(tab_id));
        let Some(target_idx) = self
            .ui_state
            .servers
            .iter()
            .position(|s| s.tab_id == tab_id)
        else {
            return;
        };
        let member_names: HashMap<String, String> = self.ui_state.servers[target_idx]
            .members
            .iter()
            .map(|m| (m.unique_id.clone(), m.nickname.clone()))
            .collect();
        let scoped = self
            .scoped_messages
            .entry((tab_id.to_owned(), ChatScope::Dm(conversation_id.to_owned())))
            .or_default();
        for msg in messages {
            let msg_id = u64::try_from(msg.id).unwrap_or(0);
            if msg_id == 0 || scoped.iter().any(|m| m.id == msg_id) {
                continue;
            }
            let sent_at_ms = normalize_unix_ms(msg.created_at).unwrap_or(0);
            let timestamp = if sent_at_ms > 0 {
                format_unix_ms_timestamp(sent_at_ms)
            } else {
                String::new()
            };
            let (clean_text, attachments) = extract_file_attachments(&msg.body);
            let author_name = member_names
                .get(&msg.from_unique_id)
                .cloned()
                .unwrap_or_else(|| shorten_uid(&msg.from_unique_id));
            scoped.push(ChatMessageItem {
                id: msg_id,
                author_uid: msg.from_unique_id.clone(),
                author_name: author_name.clone(),
                author_initials: initials_of(&author_name),
                timestamp,
                sent_at_ms,
                text: clean_text,
                is_self: !self_uid.is_empty() && msg.from_unique_id == self_uid,
                e2ee_state: if msg.enc_verified {
                    E2eeBadgeState::Encrypted
                } else {
                    E2eeBadgeState::Warning
                },
                attachments,
                ..Default::default()
            });
        }
        scoped.sort_by_key(|m| (m.sent_at_ms, m.id));
        self.refresh_active_server_messages();
    }

    fn spawn_screen_share_source_scan(&mut self) {
        let scan_gen = self.ui_state.screen_share_picker.scan_gen;
        let capture = Arc::clone(&self.native_capture);
        let tx = self.event_tx.clone();
        let repaint = Arc::clone(&self.repaint_ctx);
        let _ = self.spawn_task(async move {
            let (sources, error) = tokio::task::spawn_blocking(move || {
                if !capture.supported() {
                    return (
                        Vec::new(),
                        Some("Screen capture is not supported on this platform.".to_owned()),
                    );
                }
                let monitors = capture.monitors();
                let windows = capture.windows();
                let mut req_sources = Vec::with_capacity(monitors.len() + windows.len());
                for m in &monitors {
                    req_sources.push(Source {
                        monitor: m.index,
                        ..Default::default()
                    });
                }
                for w in &windows {
                    req_sources.push(Source {
                        window: w.handle,
                        ..Default::default()
                    });
                }
                let thumbs =
                    capture.thumbnails(&req_sources, 320, 180, std::time::Duration::from_secs(2));
                let mut items = Vec::with_capacity(monitors.len() + windows.len());
                for m in monitors {
                    let key = Source {
                        monitor: m.index,
                        ..Default::default()
                    };
                    let rgba = thumbs
                        .get(&key)
                        .and_then(|jpg| noxa_client_win32::decode_thumbnail_jpeg_rgba(jpg));
                    items.push(ScreenShareSourceItem {
                        id: format!("monitor:{}", m.index),
                        title: if m.primary {
                            format!("Display {} (Primary)", m.index + 1)
                        } else {
                            format!("Display {}", m.index + 1)
                        },
                        app_name: String::new(),
                        is_display: true,
                        primary: m.primary,
                        width: u32::try_from(m.width.max(0)).unwrap_or(0),
                        height: u32::try_from(m.height.max(0)).unwrap_or(0),
                        thumbnail_rgba: rgba,
                    });
                }
                for w in windows {
                    let key = Source {
                        window: w.handle,
                        ..Default::default()
                    };
                    let rgba = thumbs
                        .get(&key)
                        .and_then(|jpg| noxa_client_win32::decode_thumbnail_jpeg_rgba(jpg));
                    items.push(ScreenShareSourceItem {
                        id: format!("window:{}", w.handle),
                        title: if w.title.is_empty() {
                            w.exe.clone()
                        } else {
                            w.title
                        },
                        app_name: w.exe,
                        is_display: false,
                        primary: false,
                        width: 0,
                        height: 0,
                        thumbnail_rgba: rgba,
                    });
                }
                (items, None)
            })
            .await
            .unwrap_or_else(|e| {
                (
                    Vec::new(),
                    Some(format!("Failed to list capture sources: {e}")),
                )
            });
            let _ = tx
                .send(BridgeEvent::AsyncOutcome(
                    BridgeAsyncOutcome::ScreenShareSourcesLoaded {
                        scan_gen,
                        sources,
                        error,
                    },
                ))
                .await;
            wake_repaint(&repaint);
        });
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
                let (muted, deafened) = if let Some(call) = srv.active_call.as_ref() {
                    (call.mic_muted, call.deafened)
                } else {
                    self.tab_muted_fallback
                        .get(&srv.tab_id)
                        .copied()
                        .unwrap_or((false, false))
                };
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

fn extract_payload_tab_id(payload: &Value) -> Option<String> {
    let from_obj = |v: &Value| {
        v.get("tab_id")
            .or_else(|| v.get("tabId"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    };
    if let Some(tid) = from_obj(payload) {
        return Some(tid);
    }
    if let Value::String(s) = payload
        && s.starts_with('{')
        && let Ok(parsed) = serde_json::from_str::<Value>(s)
    {
        return from_obj(&parsed);
    }
    None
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
    let clean = noxa_ui::sanitize_display_text(name);
    let mut out = String::new();
    for word in clean.split_whitespace().take(2) {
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

fn recompute_thread_counts(messages: &mut [ChatMessageItem]) {
    let parent_map: HashMap<u64, u64> = messages
        .iter()
        .filter_map(|m| m.reply_to.as_ref().map(|r| (m.id, r.message_id)))
        .collect();
    let mut counts: HashMap<u64, u32> = HashMap::new();
    for msg in messages.iter() {
        let mut cur = msg.id;
        let mut root = None;
        for _ in 0..64 {
            let Some(&parent) = parent_map.get(&cur) else {
                break;
            };
            if parent == 0 || parent == cur {
                break;
            }
            root = Some(parent);
            cur = parent;
        }
        if let Some(r) = root {
            *counts.entry(r).or_insert(0) += 1;
        }
    }
    for msg in messages.iter_mut() {
        msg.thread_count = counts.get(&msg.id).copied().unwrap_or(0);
    }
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

/// Filters out unhandled global hotkeys (`whisper_reply_hotkey`, `hotkey_zen`,
/// `hotkey_compact`) before registering Win32 system-wide hotkeys so noXa never
/// hijacks `Ctrl+R` or `Ctrl+Shift+Z` from other applications.
fn supported_hotkey_settings(settings: &Settings) -> Settings {
    let mut filtered = settings.clone();
    filtered.whisper_reply_hotkey.clear();
    filtered.hotkey_zen.clear();
    filtered.hotkey_compact.clear();
    filtered
}

fn current_unix_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_millis()).unwrap_or(0))
        .unwrap_or(0)
}

/// Normalizes Unix timestamps given in either seconds or milliseconds to
/// milliseconds, returning `None` for non-positive timestamps.
fn normalize_unix_ms(raw: i64) -> Option<i64> {
    if raw <= 0 {
        None
    } else if raw >= 1_000_000_000_000 {
        Some(raw)
    } else {
        raw.checked_mul(1000)
    }
}

/// Formats a Unix millisecond timestamp as `HH:MM` (today UTC) or
/// `YYYY-MM-DD HH:MM` (older days) using Hinnant's civil-from-days algorithm.
fn format_unix_ms_timestamp(ms: i64) -> String {
    let secs = ms.div_euclid(1000);
    let days = secs.div_euclid(86_400);
    let sod = secs.rem_euclid(86_400);
    let hour = sod / 3600;
    let minute = (sod % 3600) / 60;
    let today_days = current_unix_ms().div_euclid(1000).div_euclid(86_400);
    if days == today_days {
        format!("{hour:02}:{minute:02}")
    } else {
        let z = days + 719_468;
        let era = z.div_euclid(146_097);
        let doe = z - era * 146_097;
        let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
        let y = yoe + era * 400;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let d = doy - (153 * mp + 2) / 5 + 1;
        let m = if mp < 10 { mp + 3 } else { mp - 9 };
        let y = if m <= 2 { y + 1 } else { y };
        format!("{y:04}-{m:02}-{d:02} {hour:02}:{minute:02}")
    }
}

/// Parses `[file:storage#keyB64#meta#name]` tokens out of chat text into
/// [`AttachmentItem`] entries so raw file encryption keys never render in chat.
fn extract_file_attachments(body: &str) -> (String, Vec<AttachmentItem>) {
    if !body.contains("[file:") {
        return (body.to_owned(), Vec::new());
    }
    let mut clean = String::with_capacity(body.len());
    let mut attachments = Vec::new();
    let mut rest = body;
    while let Some(start) = rest.find("[file:") {
        clean.push_str(&rest[..start]);
        let after = &rest[start + 6..];
        let Some(end) = after.find(']') else {
            clean.push_str(&rest[start..]);
            rest = "";
            break;
        };
        let capture = &after[..end];
        let (storage, key_b64, name, meta) = split_file_ref(capture);
        if !storage.is_empty() && !name.is_empty() {
            let is_voice = meta.duration_ms > 0;
            attachments.push(AttachmentItem {
                id: storage.to_owned(),
                file_name: sanitize_display_text(name),
                size_bytes: u64::try_from(meta.size.max(0)).unwrap_or(0),
                is_voice_note: is_voice,
                duration_secs: is_voice.then(|| (meta.duration_ms as f32) / 1000.0),
                encrypted: !key_b64.is_empty(),
                ..Default::default()
            });
        } else {
            clean.push_str(&rest[start..start + 6 + end + 1]);
        }
        rest = &after[end + 1..];
    }
    clean.push_str(rest);
    (clean.trim().to_owned(), attachments)
}
