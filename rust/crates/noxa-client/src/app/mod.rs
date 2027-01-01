//! Headless client application coordinator, lifecycle/close handshake,
//! multi-server tabs, chat/conversations/discussions/tools, file transfers,
//! chunked assets, admin/roles/moderation/invites/shield, social/polls/webhooks,
//! link previews, log export, crash logs, and misc bindings
//! (Phase 7 Wave 7D-2a — port of all 50 remaining headless `client/*.go` files).

pub mod admin_roles;
pub mod assets;
pub mod chat;
pub mod chat_attachments;
pub mod chat_tools;
mod contact_trust;
pub mod conversations;
mod disappearing;
pub mod files;
pub mod previews;
mod secure_recovery;
pub mod social_polls;
pub mod tabs;

use std::collections::{HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread::ThreadId;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use cap_std::ambient_authority;
use cap_std::fs::Dir;
use noxa_connectionbenchmark::BenchmarkResult;
use noxa_netproto::{
    AvatarData, ChatSend, ClientInfoQuery, ClientInfoResponse, DEVICE_ACTION_LIST,
    DEVICE_ACTION_REVOKE, DeviceEvent, DeviceInfo, DeviceRequest, DeviceResult, IceCandidate,
    IceServer, JoinChannel, LINK_STATE_APPROVED, MSG_AVATAR_SET, MSG_CLIENT_INFO_QUERY,
    MSG_CLIENT_INFO_RESPONSE, MSG_DEVICE_REQUEST, MSG_DEVICE_RESULT, MSG_ICE_CANDIDATE,
    MSG_PRIORITY_SPEAKER, MSG_SCREEN_SHARE, MSG_SERVER_RULES_ACCEPT, MSG_VIDEO_QUALITY,
    MSG_WEBRTC_ANSWER, MSG_WEBRTC_OFFER, MSG_WHISPER_SET, MediaControlSaved, MediaLimits,
    MoveClient, ServerRulesAccept, WebRTCAnswer, WebRTCOffer, WireDecode as _, decode,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use time::OffsetDateTime;
use time::macros::format_description;
use tokio::sync::oneshot;
use zeroize::Zeroizing;

use crate::e2ee::{
    DeviceEventView, DeviceLinkState, DeviceLinkView, DeviceView, DeviceWarning,
    DmHistoryContextGuard, DmPendingChanges, DmTrustedDevice, E2eeDiagnostics,
    ERR_DEVICES_UNSUPPORTED, ERR_LINK_RESULT_UNKNOWN, build_cancel_device_link_request,
    build_confirm_device_request, build_create_link_request, build_decide_device_link_request,
    build_device_link_view, build_list_devices_request, build_rename_device_request,
    build_signed_revoke_request, device_key_number, hidden_key_revoke_error, listed_keys,
    mark_trusted_devices, mark_unconfirmed_devices, own_device_listed, process_device_event,
    shared_key_revoke_error,
};
use crate::fs_util::{create_dir_all_mode, write_private_file_atomic};
use crate::identity::{
    Identity, IdentityEntry, IdentityManager, decode_identity, ensure_distinct_export_path,
    load_identity_at_strict, open_identity_backup, seal_identity_backup, stamp_identity_exported,
};
use crate::identity_local_data::DeletionFence;
use crate::ratchet::{ConversationSendResult, RatchetConsumer, ratchet_binding_for};
use crate::runtime::media_control::media_control;
use crate::runtime::session_control::{join_channel_acknowledged, move_client_acknowledged};
use crate::runtime::{
    BoxFuture, ConnError, ConnManager, ConnectionBenchmarkManager, EventSink, QuicDialer,
    connection_security,
};
use crate::security::log_redaction::redact_log_secrets;
use crate::security::logrotate::DailyLogCache;
use crate::security::srv::{SrvLookupFn, server_address};
use crate::settings::{Settings, default_settings, format_auto_away_message};
use crate::tofu::{KnownServers, normalize_fingerprint};

use self::tabs::{PublishSequencer, TabsState};

// --- Constants (`app.go`, `app_close.go`, `meta.go`, `misc.go`) --------------

/// Fallback deadline for the close goodbye handshake (`closeNotificationTimeout`).
pub const CLOSE_NOTIFICATION_TIMEOUT: Duration = Duration::from_millis(6500);

/// Audio setup headroom above the goodbye clip (`closeAudioSetupAllowance`).
pub const CLOSE_AUDIO_SETUP_ALLOWANCE: Duration = Duration::from_millis(1500);

/// Clock skew tolerance for advisory certificate validity warnings
/// (`certificateClockSkewTolerance`).
pub const CERTIFICATE_CLOCK_SKEW_TOLERANCE: Duration = Duration::from_secs(10 * 60);

/// Maximum byte length of a single remote-controlled chat log line (`maxChatLogLine`, 8 KiB).
pub const MAX_CHAT_LOG_LINE: usize = 8 << 10;

/// Crash log filename inside the log directory (`crashLogName`).
pub const CRASH_LOG_NAME: &str = "crash.log";

/// Maximum tail bytes returned by [`App::last_crash`].
pub const MAX_CRASH_TAIL_BYTES: usize = 4000;

/// Panics that repeat must not fill the disk.
const MAX_CRASH_LOG_BYTES: u64 = 1 << 20;

/// Appends one crash record to `crash.log` in `dir`. Usable from a panic hook:
/// it takes no lock and does not go through the log.
pub fn write_crash_log(dir: &Path, context: &str, message: &str) -> Result<(), String> {
    let ts = OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_else(|_| "1970-01-01T00:00:00Z".to_owned());
    let line = format!("\n=== {ts}: panic in {context}: {message}\n");
    let mut opts = OpenOptions::new();
    opts.append(true).create(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = opts
        .open(dir.join(CRASH_LOG_NAME))
        .map_err(|e| e.to_string())?;
    if f.metadata()
        .is_ok_and(|meta| meta.len() > MAX_CRASH_LOG_BYTES)
    {
        return Ok(());
    }
    let mut record = redact_log_secrets(line.as_bytes());
    // No more than is ever shown, and the start says what happened.
    record.truncate(MAX_CRASH_TAIL_BYTES);
    f.write_all(&record).map_err(|e| e.to_string())
}

/// Bundled offline what's-new notes (`whatsNewNotes`).
pub const WHATS_NEW_NOTES_0_4: &str = "Wave 6-8 highlights:\n\
• Permission Manager, group management, audit log viewer\n\
• File browser with folders, versions, dedup, download links\n\
• Multi-server tabs, tray icon, themes, hotkey profiles\n\
• Presence status, pokes, contacts, debug console";

// --- Headless Platform Hooks -------------------------------------------------

/// Platform callbacks for tray/window/hotkeys/update state so the headless
/// `App` stays 100% free of Wails/WebView2 dependencies.
pub trait DesktopHooks: Send + Sync {
    fn set_tray_connected(&self, _connected: bool) {}
    fn add_tray_mention(&self) {}
    fn clear_tray_mentions(&self) {}
    fn flash_window(&self) {}
    fn apply_hotkey_profile(&self, _profile: &str) {}
    fn hide_window_to_tray(&self) {}
    fn quit_application(&self) {}
    fn set_window_opacity(&self, _pct: i32) -> Result<(), String> {
        Ok(())
    }
    fn set_always_on_top(&self, _on: bool) {}
    fn open_local_folder(&self, _dir: &Path) -> Result<(), String> {
        Ok(())
    }
    fn update_startup_pending(&self) -> bool {
        false
    }
    fn handover_settled(&self) -> bool {
        true
    }
}

/// Default no-op [`DesktopHooks`] implementation for headless/test execution.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopDesktopHooks;

impl DesktopHooks for NoopDesktopHooks {}

/// Optional hook delegating Double Ratchet operations (Wave 7C-1) from `App`.
pub trait RatchetAppHook: Send + Sync {
    fn is_configured(&self, _cm: &ConnManager) -> bool {
        false
    }
    fn is_ready<'a>(&'a self, _cm: &'a ConnManager) -> BoxFuture<'a, bool> {
        Box::pin(async { false })
    }
    fn blocked_reason<'a>(&'a self, _cm: &'a ConnManager) -> BoxFuture<'a, String> {
        Box::pin(async { String::new() })
    }
    fn send_direct<'a>(
        &'a self,
        _cm: &'a ConnManager,
        _pinned_epoch: Option<u64>,
        _operation_id: &'a str,
        _target: &'a str,
        _text: &'a str,
        _ttl: i64,
    ) -> BoxFuture<'a, Result<(), (String, bool)>> {
        Box::pin(async { Err(("ratchet not configured".to_owned(), false)) })
    }
    fn send_group<'a>(
        &'a self,
        _cm: &'a ConnManager,
        _group_id: &'a str,
        _reference: &'a str,
        _text: &'a str,
    ) -> BoxFuture<'a, Result<ConversationSendResult, String>> {
        Box::pin(async { Err("ratchet not configured".to_owned()) })
    }
    fn check_outbox_cancelable<'a>(
        &'a self,
        _cm: &'a ConnManager,
        _entry: &'a ChatOutboxEntry,
    ) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async { Ok(()) })
    }
    /// Erases archived ratchet message text for `peer` on `cm` after a local DM
    /// history clear (`eraseClearedArchive` in `client/ratchet_session.go`).
    fn erase_cleared_archive(
        &self,
        _cm: &ConnManager,
        _peer: &str,
        _store: &crate::e2ee::DmHistoryStore,
    ) {
    }
    /// Handles an `"olm_pending"` server doorbell by waking or running a drain
    /// pass to fetch and decrypt pending Olm envelopes for `cm`.
    fn on_olm_pending(&self, _cm: &Arc<ConnManager>) {}
    /// Initializes or rebinds the ratchet session when an Olm-capable tab
    /// authenticates or reconnects.
    fn on_authenticated(&self, _cm: &Arc<ConnManager>) {}
    /// The running ratchet session of `cm`, if there is one.
    fn consumer(&self, _cm: &ConnManager) -> Option<Arc<RatchetConsumer>> {
        None
    }
    /// Records a locally revoked device in persistent own-revocations storage
    /// and any active ratchet consumer for `cm`.
    fn on_device_revoked(
        &self,
        _cm: &ConnManager,
        _principal: &str,
        _device_id: &str,
        _signing_key: Option<&[u8; 32]>,
    ) -> Result<(), String> {
        Ok(())
    }
}

/// Optional hook delegating legacy DM E2EE peer key/device lookups (Wave 7C-2)
/// from `App`.
pub trait E2eeAppHook: Send + Sync {
    fn encrypt_legacy_dm<'a>(
        &'a self,
        _cm: &'a ConnManager,
        _target: &'a str,
        _text: &'a str,
    ) -> BoxFuture<'a, Result<ChatSend, String>> {
        Box::pin(async { Err("E2EE DM encryption hook not configured".to_owned()) })
    }
    fn lookup_peer_pub_key<'a>(
        &'a self,
        _cm: &'a ConnManager,
        _uid: &'a str,
    ) -> BoxFuture<'a, Option<[u8; 32]>> {
        Box::pin(async { None })
    }
    /// [`Self::lookup_peer_pub_key`] on the connection `epoch` only: after
    /// another login no server learns who was looked up.
    fn lookup_peer_pub_key_on<'a>(
        &'a self,
        _cm: &'a ConnManager,
        _epoch: u64,
        _uid: &'a str,
    ) -> BoxFuture<'a, Option<[u8; 32]>> {
        Box::pin(async { None })
    }
    fn is_trusted_sender_device<'a>(
        &'a self,
        _cm: &'a ConnManager,
        _uid: &'a str,
        _device_id: &'a str,
        _key: [u8; 32],
        _own_pub: [u8; 32],
    ) -> BoxFuture<'a, bool> {
        Box::pin(async { false })
    }
    fn dm_device_list<'a>(
        &'a self,
        _cm: &'a ConnManager,
        _uid: &'a str,
        _force: bool,
    ) -> BoxFuture<'a, Result<Vec<DmTrustedDevice>, String>> {
        Box::pin(async { Err(crate::e2ee::ERR_DM_DEVICES_UNVERIFIED.to_owned()) })
    }
    /// [`Self::dm_device_list`] on the connection `epoch` only.
    fn dm_device_list_on<'a>(
        &'a self,
        _cm: &'a ConnManager,
        _epoch: u64,
        _uid: &'a str,
        _force: bool,
    ) -> BoxFuture<'a, Result<Vec<DmTrustedDevice>, String>> {
        Box::pin(async { Err(crate::e2ee::ERR_DM_DEVICES_UNVERIFIED.to_owned()) })
    }
    /// Keeps devices of an account for good: an own one before it is signed, or
    /// those of a contact that the user was told about.
    fn remember_devices(
        &self,
        _cm: &ConnManager,
        _uid: &str,
        _devices: &[DmTrustedDevice],
    ) -> Result<(), String> {
        Ok(())
    }
    /// The own devices once verified here that the server does not list as it
    /// should (`trusted`: the checked directory, if it could be loaded). An
    /// error: nobody can tell.
    fn hidden_own_devices(
        &self,
        _cm: &ConnManager,
        _principal: &str,
        _listed: &[DeviceInfo],
        _trusted: Option<&[DmTrustedDevice]>,
    ) -> Result<Vec<(DmTrustedDevice, DeviceWarning)>, String> {
        Ok(Vec::new())
    }
    /// `0` leaves the time to live of the message to [`RatchetAppHook::send_direct`].
    fn dm_disappearing_ttl(&self, _cm: &ConnManager, _peer: &str) -> i64 {
        0
    }
    /// The encryption state of `cm` and the safety number with `peer`.
    fn diagnostics<'a>(
        &'a self,
        _cm: &'a ConnManager,
        _peer: &'a str,
    ) -> BoxFuture<'a, Result<E2eeDiagnostics, String>> {
        Box::pin(async { Err("secure messaging is not active on this connection".to_owned()) })
    }
    fn forget_peer_pub_key(&self, _cm: &ConnManager, _uid: &str, _rejected: [u8; 32]) {}
    fn forget_dm_devices(&self, _cm: &ConnManager, _peer_uid: &str, _own_uid: &str) {}
    fn dm_devices_active(&self, cm: &ConnManager) -> bool {
        cm.capabilities().dm_devices
    }
}

/// Test/runtime seam overriding attachment ciphertext fetching
/// (`chatAttachmentFetch` in `client/app.go`).
pub type ChatAttachmentFetchFn = Arc<
    dyn Fn(&Arc<ConnManager>, i64, &str, &str) -> BoxFuture<'static, Result<Vec<u8>, String>>
        + Send
        + Sync,
>;

/// Configuration for building a headless [`App`].
pub struct AppConfig {
    pub settings: Settings,
    pub settings_path: Option<PathBuf>,
    pub config_dir: Option<PathBuf>,
    pub known_servers: Option<Arc<KnownServers>>,
    pub identity_manager: Option<IdentityManager>,
    pub event_sink: Option<Arc<dyn EventSink>>,
    pub desktop_hooks: Arc<dyn DesktopHooks>,
    pub ft_dialer: Arc<dyn FtDialer>,
    pub upload_retry_delay: fn(usize) -> Duration,
    pub chat_attachment_fetch: Option<ChatAttachmentFetchFn>,
    pub ratchet_hook: Option<Arc<dyn RatchetAppHook>>,
    pub e2ee_hook: Option<Arc<dyn E2eeAppHook>>,
    pub quic_dialer: Option<Arc<dyn QuicDialer>>,
    pub srv_lookup: Option<SrvLookupFn>,
    pub close_timeout: Duration,
    pub benchmarks: ConnectionBenchmarkManager,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            settings: default_settings(),
            settings_path: None,
            config_dir: None,
            known_servers: None,
            identity_manager: None,
            event_sink: None,
            desktop_hooks: Arc::new(NoopDesktopHooks),
            ft_dialer: Arc::new(DefaultFtDialer),
            upload_retry_delay: default_upload_retry_delay,
            chat_attachment_fetch: None,
            ratchet_hook: None,
            e2ee_hook: None,
            quic_dialer: None,
            srv_lookup: None,
            close_timeout: CLOSE_NOTIFICATION_TIMEOUT,
            benchmarks: ConnectionBenchmarkManager::default(),
        }
    }
}

/// Security settings identity summary (`identityInfo` in `client/misc.go`).
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IdentityInfo {
    pub unique_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub created_at: String,
    pub path: String,
}

/// Summary of a live control-plane RTT benchmark against a connected server tab.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ControlBenchmarkReport {
    pub samples_ms: Vec<u32>,
    pub attempted: usize,
    pub security: String,
}

struct OutboxSubscription {
    manager: std::sync::Weak<ConnManager>,
    epoch: u64,
    at: tokio::time::Instant,
    times: u32,
}

#[derive(Default)]
pub(crate) struct OutboxRuntimeState {
    pub(crate) sending: HashSet<String>,
    /// On which connection a channel was subscribed to for a waiting message,
    /// when last and how often.
    asked: HashMap<(String, i64), OutboxSubscription>,
    /// Until when nothing leaves an outbox, as the server had too much at once,
    /// or one of its channels (`<path>|<id>`), as that is in slow mode.
    pub(crate) paused: HashMap<String, tokio::time::Instant>,
}

enum CloseTimerCancel {
    Tokio(oneshot::Sender<()>),
    Sync(std::sync::mpsc::Sender<()>),
}

impl CloseTimerCancel {
    fn cancel(self) {
        match self {
            Self::Tokio(tx) => {
                let _ = tx.send(());
            }
            Self::Sync(tx) => {
                let _ = tx.send(());
            }
        }
    }
}

#[derive(Default)]
struct CloseState {
    notifications_ready: bool,
    pending: bool,
    timer_cancel: Option<CloseTimerCancel>,
}

#[derive(Default)]
struct DesktopSettingsSequencer {
    owner: Mutex<Option<ThreadId>>,
    cvar: Condvar,
}

impl DesktopSettingsSequencer {
    fn serialize<R>(&self, f: impl FnOnce() -> R) -> R {
        let me = std::thread::current().id();
        let reentrant = {
            let mut owner = self.owner.lock().unwrap_or_else(PoisonError::into_inner);
            while let Some(cur) = *owner {
                if cur == me {
                    break;
                }
                owner = self
                    .cvar
                    .wait(owner)
                    .unwrap_or_else(PoisonError::into_inner);
            }
            if *owner == Some(me) {
                true
            } else {
                *owner = Some(me);
                false
            }
        };
        if reentrant {
            return f();
        }
        struct OwnerGuard<'a>(&'a DesktopSettingsSequencer);
        impl Drop for OwnerGuard<'_> {
            fn drop(&mut self) {
                let mut owner = self.0.owner.lock().unwrap_or_else(PoisonError::into_inner);
                *owner = None;
                self.0.cvar.notify_all();
            }
        }
        let _guard = OwnerGuard(self);
        f()
    }
}

/// The account's devices as the server lists them, and what this device knows
/// about itself.
#[derive(Debug, Clone)]
pub struct DeviceList {
    pub devices: Vec<DeviceView>,
    /// The number of this device's own key, never taken from the server.
    pub own_number: String,
    /// The server does not list this device with that key.
    pub own_key_differs: bool,
    /// The record of confirmed devices cannot be read, so a hidden device would
    /// not show.
    pub hidden_unknown: bool,
}

/// Headless client application coordinator (`App` in `client/app.go`).
pub struct App {
    pub(crate) file_grants: FileGrantStore,
    pub(crate) known_servers: Option<Arc<KnownServers>>,
    pub(crate) desktop_hooks: Arc<dyn DesktopHooks>,
    event_sink: Option<Arc<dyn EventSink>>,
    ft_dialer: Arc<dyn FtDialer>,
    upload_retry_delay: fn(usize) -> Duration,
    chat_attachment_fetch: Option<ChatAttachmentFetchFn>,
    ratchet_hook: Option<Arc<dyn RatchetAppHook>>,
    e2ee_hook: Option<Arc<dyn E2eeAppHook>>,
    pub(crate) quic_dialer: Option<Arc<dyn QuicDialer>>,
    pub(crate) srv_lookup: Option<SrvLookupFn>,
    close_timeout: Duration,
    benchmarks: ConnectionBenchmarkManager,

    active_cm: Mutex<Option<Arc<ConnManager>>>,
    pub(crate) tabs_mu: Mutex<TabsState>,
    pub(crate) publish_seq: PublishSequencer,
    tab_seq: AtomicU64,

    desktop_settings_seq: DesktopSettingsSequencer,
    settings_save_mu: Mutex<()>,
    settings_mu: Mutex<Settings>,
    settings_path: Option<PathBuf>,
    config_dir: Option<PathBuf>,

    identity_mu: Mutex<()>,
    identity_manager: Option<IdentityManager>,
    identity_generation: AtomicU64,
    pub(crate) deletion_fence: Arc<DeletionFence>,

    pub(crate) dm_guard: DmHistoryContextGuard,
    pub(crate) dm_pending: Mutex<DmPendingChanges>,
    disappearing: disappearing::Disappearing,
    pub(crate) outbox_mu: Mutex<OutboxRuntimeState>,
    pub(crate) chat_tab_layout_mu: Mutex<()>,
    /// Account, server and keys of phones this desktop approved without hearing
    /// whether the server took it.
    unanswered_approvals: Mutex<Vec<(String, String, DeviceInfo)>>,
    pub(crate) saved_messages_mu: Mutex<()>,

    quitting: AtomicBool,
    close_mu: Mutex<CloseState>,
    daily_logs: DailyLogCache,
}

impl App {
    /// Creates an [`App`] with default configuration (`NewApp`).
    #[must_use]
    pub fn new() -> Arc<Self> {
        Self::with_config(AppConfig::default())
    }

    /// Creates an [`App`] with explicit headless configuration.
    #[must_use]
    pub fn with_config(cfg: AppConfig) -> Arc<Self> {
        if let Some(ref mgr) = cfg.identity_manager {
            let saved_active = cfg.settings.active_identity.trim();
            if !saved_active.is_empty() && mgr.active_identity_id() != saved_active {
                let _ = mgr.switch_identity(saved_active);
            }
        }
        let fence = cfg.identity_manager.as_ref().map_or_else(
            || Arc::new(DeletionFence::new()),
            IdentityManager::deletion_fence,
        );
        let dm_guard = DmHistoryContextGuard::new(Arc::clone(&fence));
        Arc::new(Self {
            file_grants: FileGrantStore::new(),
            known_servers: cfg.known_servers,
            desktop_hooks: cfg.desktop_hooks,
            event_sink: cfg.event_sink,
            ft_dialer: cfg.ft_dialer,
            upload_retry_delay: cfg.upload_retry_delay,
            chat_attachment_fetch: cfg.chat_attachment_fetch,
            ratchet_hook: cfg.ratchet_hook,
            e2ee_hook: cfg.e2ee_hook,
            quic_dialer: cfg.quic_dialer,
            srv_lookup: cfg.srv_lookup,
            close_timeout: cfg.close_timeout,
            benchmarks: cfg.benchmarks,
            active_cm: Mutex::new(None),
            tabs_mu: Mutex::new(TabsState::default()),
            publish_seq: PublishSequencer::default(),
            tab_seq: AtomicU64::new(0),
            desktop_settings_seq: DesktopSettingsSequencer::default(),
            settings_save_mu: Mutex::new(()),
            settings_mu: Mutex::new(cfg.settings),
            settings_path: cfg.settings_path,
            config_dir: cfg.config_dir,
            identity_mu: Mutex::new(()),
            identity_manager: cfg.identity_manager,
            identity_generation: AtomicU64::new(0),
            deletion_fence: fence,
            dm_guard,
            dm_pending: Mutex::new(DmPendingChanges::default()),
            disappearing: Default::default(),
            outbox_mu: Mutex::new(OutboxRuntimeState::default()),
            chat_tab_layout_mu: Mutex::new(()),
            unanswered_approvals: Mutex::default(),
            saved_messages_mu: Mutex::new(()),
            quitting: AtomicBool::new(false),
            close_mu: Mutex::new(CloseState::default()),
            daily_logs: DailyLogCache::new(),
        })
    }

    /// Returns the native file-picker grant store.
    #[must_use]
    pub fn file_grants(&self) -> &FileGrantStore {
        &self.file_grants
    }

    /// Returns the in-process identity deletion fence.
    #[must_use]
    pub fn deletion_fence(&self) -> &Arc<DeletionFence> {
        &self.deletion_fence
    }

    /// Bumps the identity generation counter (invalidating previously captured
    /// [`crate::e2ee::DmHistoryContext`] tokens).
    pub fn bump_identity_generation(&self) -> u64 {
        self.identity_generation.fetch_add(1, Ordering::SeqCst) + 1
    }

    /// Returns the current identity generation counter.
    #[must_use]
    pub fn identity_generation(&self) -> u64 {
        self.identity_generation.load(Ordering::SeqCst)
    }

    pub(crate) fn next_tab_seq(&self) -> u64 {
        self.tab_seq.fetch_add(1, Ordering::SeqCst) + 1
    }

    pub(crate) fn bump_tab_seq_at_least(&self, min_val: u64) {
        self.tab_seq.fetch_max(min_val, Ordering::SeqCst);
    }

    pub(crate) fn ft_dialer(&self) -> &dyn FtDialer {
        self.ft_dialer.as_ref()
    }

    pub(crate) fn upload_retry_delay_fn(&self) -> fn(usize) -> Duration {
        self.upload_retry_delay
    }

    pub(crate) fn chat_attachment_fetch(&self) -> Option<&ChatAttachmentFetchFn> {
        self.chat_attachment_fetch.as_ref()
    }

    /// Returns a cloned snapshot of current settings (`GetSettings`).
    #[must_use]
    pub fn get_settings(&self) -> Settings {
        self.settings_mu
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Mutates in-memory settings (and persists if `settings_path` is set).
    /// Serializes concurrent writers across mutation and disk persistence so an
    /// older snapshot can never overwrite a newer one, and only commits in-memory
    /// state after disk persistence succeeds.
    pub fn update_settings<F>(&self, f: F) -> Result<Settings, String>
    where
        F: FnOnce(&mut Settings),
    {
        let _save_guard = self
            .settings_save_mu
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mut next = self
            .settings_mu
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        f(&mut next);
        if let Some(ref path) = self.settings_path {
            crate::settings::save_settings_at(path, &next).map_err(|e| e.to_string())?;
        }
        *self
            .settings_mu
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = next.clone();
        Ok(next)
    }

    /// Whether the user blocked `uid`. This is the only check the client uses
    /// to hide somebody; an empty ID is never blocked.
    #[must_use]
    pub fn is_blocked(&self, uid: &str) -> bool {
        !uid.is_empty()
            && self
                .settings_mu
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .blocked_users
                .iter()
                .any(|b| b == uid)
    }

    /// The IDs of all blocked people, in the order they were blocked.
    #[must_use]
    pub fn blocked_users(&self) -> Vec<String> {
        self.settings_mu
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .blocked_users
            .clone()
    }

    /// Returns the configured settings file path, or an error when headless
    /// local storage is disabled.
    pub fn settings_file_path(&self) -> Result<PathBuf, String> {
        if let Some(ref path) = self.settings_path {
            return Ok(path.clone());
        }
        if let Some(ref dir) = self.config_dir {
            return Ok(dir.join("settings.json"));
        }
        Err("no local storage path configured".to_owned())
    }

    /// Returns the client config/log directory, creating it if needed (`configDir` / `logDir`).
    pub fn config_dir(&self) -> Result<PathBuf, String> {
        let dir = if let Some(ref d) = self.config_dir {
            d.clone()
        } else if let Some(ref p) = self.settings_path {
            p.parent()
                .ok_or_else(|| "invalid settings path".to_owned())?
                .to_path_buf()
        } else {
            return Err("no config directory configured".to_owned());
        };
        create_dir_all_mode(&dir, 0o750).map_err(|e| e.to_string())?;
        Ok(dir)
    }

    /// Returns the configured auto-away message (`autoAwayMessage`).
    #[must_use]
    pub fn auto_away_message(&self) -> String {
        format_auto_away_message(&self.get_settings().auto_away_message)
    }

    /// Emits a plain App-level event to the configured [`EventSink`] (`emitPlain`).
    pub fn emit_plain(&self, name: &str, payload: Value) {
        if let Some(ref sink) = self.event_sink {
            sink.emit(name, payload);
        }
    }

    /// Loads the currently active tab's [`ConnManager`] (`cmLoad`).
    #[must_use]
    pub fn cm_load(&self) -> Option<Arc<ConnManager>> {
        self.active_cm
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Captures the active [`ConnManager`] or returns `"not connected"` (`requireCM`).
    pub fn require_cm(&self) -> Result<Arc<ConnManager>, String> {
        self.cm_load().ok_or_else(|| "not connected".to_owned())
    }

    /// Stores the active [`ConnManager`] (`cmStore`).
    pub fn cm_store(&self, cm: Option<Arc<ConnManager>>) {
        *self
            .active_cm
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = cm;
    }

    // --- Hook delegation helpers ---

    pub(crate) fn is_ratchet_configured(&self, cm: &ConnManager) -> bool {
        self.ratchet_hook
            .as_ref()
            .is_some_and(|h| h.is_configured(cm))
    }

    pub(crate) async fn is_ratchet_ready(&self, cm: &ConnManager) -> bool {
        match &self.ratchet_hook {
            Some(h) => h.is_ready(cm).await,
            None => false,
        }
    }

    pub(crate) async fn ratchet_blocked_reason(&self, cm: &ConnManager) -> String {
        match &self.ratchet_hook {
            Some(h) => h.blocked_reason(cm).await,
            None => String::new(),
        }
    }

    pub(crate) async fn send_ratchet_direct(
        &self,
        cm: &ConnManager,
        pinned_epoch: Option<u64>,
        operation_id: &str,
        target: &str,
        text: &str,
        ttl: i64,
    ) -> Result<(), (String, bool)> {
        match &self.ratchet_hook {
            Some(h) => {
                h.send_direct(cm, pinned_epoch, operation_id, target, text, ttl)
                    .await
            }
            None => Err(("ratchet not configured".to_owned(), false)),
        }
    }

    pub(crate) async fn send_ratchet_group(
        &self,
        cm: &ConnManager,
        group_id: &str,
        reference: &str,
        text: &str,
    ) -> Result<ConversationSendResult, String> {
        match &self.ratchet_hook {
            Some(h) => h.send_group(cm, group_id, reference, text).await,
            None => Err("ratchet not configured".to_owned()),
        }
    }

    pub(crate) async fn check_ratchet_outbox_cancelable(
        &self,
        cm: &ConnManager,
        entry: &ChatOutboxEntry,
    ) -> Result<(), String> {
        match &self.ratchet_hook {
            Some(h) => h.check_outbox_cancelable(cm, entry).await,
            None => Ok(()),
        }
    }

    pub(crate) async fn encrypt_legacy_dm(
        &self,
        cm: &ConnManager,
        target: &str,
        text: &str,
    ) -> Result<ChatSend, String> {
        match &self.e2ee_hook {
            Some(h) => h.encrypt_legacy_dm(cm, target, text).await,
            None => Err("E2EE DM encryption hook not configured".to_owned()),
        }
    }

    pub(crate) async fn lookup_peer_pub_key(
        &self,
        cm: &ConnManager,
        uid: &str,
    ) -> Option<[u8; 32]> {
        match &self.e2ee_hook {
            Some(h) => h.lookup_peer_pub_key(cm, uid).await,
            None => None,
        }
    }

    pub(crate) async fn is_trusted_sender_device(
        &self,
        cm: &ConnManager,
        uid: &str,
        device_id: &str,
        key: [u8; 32],
        own_pub: [u8; 32],
    ) -> bool {
        match &self.e2ee_hook {
            Some(h) => {
                h.is_trusted_sender_device(cm, uid, device_id, key, own_pub)
                    .await
            }
            None => false,
        }
    }

    pub(crate) async fn lookup_dm_device_list(
        &self,
        cm: &ConnManager,
        uid: &str,
        force: bool,
    ) -> Result<Vec<DmTrustedDevice>, String> {
        match &self.e2ee_hook {
            Some(h) => h.dm_device_list(cm, uid, force).await,
            None => Err(crate::e2ee::ERR_DM_DEVICES_UNVERIFIED.to_owned()),
        }
    }

    pub(crate) fn dm_disappearing_ttl(&self, cm: &ConnManager, peer: &str) -> i64 {
        self.e2ee_hook
            .as_ref()
            .map_or(0, |h| h.dm_disappearing_ttl(cm, peer))
    }

    pub(crate) fn forget_peer_pub_key(&self, cm: &ConnManager, uid: &str, rejected: [u8; 32]) {
        if let Some(ref h) = self.e2ee_hook {
            h.forget_peer_pub_key(cm, uid, rejected);
        }
    }

    pub(crate) fn forget_dm_devices(&self, cm: &ConnManager, peer_uid: &str, own_uid: &str) {
        if let Some(ref h) = self.e2ee_hook {
            h.forget_dm_devices(cm, peer_uid, own_uid);
        }
    }

    pub(crate) fn dm_devices_active(&self, cm: &ConnManager) -> bool {
        self.e2ee_hook
            .as_ref()
            .map_or_else(|| cm.capabilities().dm_devices, |h| h.dm_devices_active(cm))
    }

    /// Notifies the configured [`RatchetAppHook`] that an `"olm_pending"`
    /// doorbell arrived for `cm`.
    pub fn notify_olm_pending(&self, cm: &Arc<ConnManager>) {
        if let Some(ref h) = self.ratchet_hook {
            h.on_olm_pending(cm);
        }
    }

    /// Notifies the configured [`RatchetAppHook`] that `cm` authenticated so
    /// an Olm-capable session initializes immediately (before any inbox
    /// doorbell arrives).
    pub fn notify_authenticated(self: &Arc<Self>, cm: &Arc<ConnManager>) {
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            tracing::warn!("devices: a new device cannot register outside the async runtime");
            if let Some(ref h) = self.ratchet_hook {
                h.on_authenticated(cm);
            }
            return;
        };
        let (app, cm) = (Arc::clone(self), Arc::clone(cm));
        runtime.spawn(async move {
            app.register_device(&cm).await;
            if let Some(ref h) = app.ratchet_hook {
                h.on_authenticated(&cm);
            }
        });
    }

    /// Registers a device the server does not know yet; secure messaging
    /// needs its id (`ensureDeviceRegistered`). Asks again until it has one or
    /// the connection ends.
    async fn register_device(&self, cm: &ConnManager) {
        let snap = cm.session_snapshot();
        if snap.keyless || !cm.capabilities().devices {
            return;
        }
        let missing =
            || cm.is_epoch_active(snap.epoch) && cm.session_snapshot().device_id.is_empty();
        let mut wait = Duration::from_secs(1);
        while missing() {
            // Listing the devices is what registers this one.
            if let Err(err) = self.device_list(cm).await {
                tracing::warn!(error = %err, "devices: registering this device failed");
            }
            if missing() {
                tokio::time::sleep(wait).await;
                wait = (wait * 2).min(Duration::from_secs(60));
            }
        }
    }

    /// Looks up a peer's verified 32-byte X25519 public key on `tab_id` via
    /// the configured [`E2eeAppHook`].
    pub async fn lookup_peer_pub_key_for_tab(&self, tab_id: &str, uid: &str) -> Option<[u8; 32]> {
        let cm = self.require_tab_cm(tab_id).ok()?;
        self.lookup_peer_pub_key(&cm, uid).await
    }

    /// Lists linked devices for the authenticated account on `tab_id`
    /// (`DevicesForTab`), marking the ones this device verified itself and the
    /// ones it could confirm.
    pub async fn list_devices_for_tab(&self, tab_id: &str) -> Result<DeviceList, String> {
        let cm = self.require_tab_cm(tab_id)?;
        let identity = cm.identity()?;
        let own_key = &identity.public_key;
        let infos = self.device_list(&cm).await?;
        // After the request: the first one registers this device and gives it its ID.
        let snap = cm.session_snapshot();
        self.record_answered_approvals(&cm, &infos);
        // Before the views take the signed keys over the listed ones.
        let own_key_differs =
            !own_device_listed(&infos, &snap.device_id, own_key, &identity.x25519_public()?);
        let mut views: Vec<DeviceView> = infos
            .iter()
            .cloned()
            .map(|info| DeviceView {
                number: device_key_number(&info.ed25519_public),
                info,
                ..Default::default()
            })
            .collect();
        let mut trusted = None;
        if self.dm_devices_active(&cm) {
            // Without a verified list nothing is marked: every device then
            // shows as unverified.
            trusted = self
                .lookup_dm_device_list(&cm, &snap.unique_id, true)
                .await
                .ok();
            if let Some(list) = &trusted {
                mark_trusted_devices(&mut views, list);
                mark_unconfirmed_devices(&mut views, &snap.device_id, list);
            }
        }
        let hidden = match &self.e2ee_hook {
            Some(h) => h.hidden_own_devices(&cm, &snap.unique_id, &infos, trusted.as_deref()),
            None => Ok(Vec::new()),
        };
        let hidden_unknown = hidden.is_err();
        for (device, warning) in hidden.unwrap_or_default() {
            views.push(DeviceView::hidden(&device, warning));
        }
        Ok(DeviceList {
            own_key_differs,
            hidden_unknown,
            own_number: device_key_number(own_key),
            devices: views,
        })
    }

    /// Confirms one of the account's devices by signing its keys
    /// (`ConfirmDeviceForTab`). `ed25519_public` and `x25519_public` are the
    /// keys the user reviewed; a device whose keys changed since is refused.
    pub async fn confirm_device_for_tab(
        &self,
        tab_id: &str,
        device_id: &str,
        ed25519_public: &str,
        x25519_public: &str,
    ) -> Result<DeviceInfo, String> {
        let cm = self.require_tab_cm(tab_id)?;
        let identity = cm.identity()?;
        let devices = self.device_list(&cm).await?;
        let snap = cm.session_snapshot();
        if !own_device_listed(
            &devices,
            &snap.device_id,
            &identity.public_key,
            &identity.x25519_public()?,
        ) {
            return Err(
                "the server lists a wrong key for this device; nothing was confirmed".to_owned(),
            );
        }
        let req = build_confirm_device_request(
            &snap.unique_id,
            &snap.device_id,
            device_id,
            ed25519_public,
            x25519_public,
            &devices,
            &identity,
        )?;
        if !req.valid() {
            return Err("invalid device request".to_owned());
        }
        let frame = cm
            .request(
                MSG_DEVICE_REQUEST,
                MSG_DEVICE_RESULT,
                &req,
                Duration::from_secs(10),
            )
            .await;
        // Only a plain refusal says that the signature is not in use. Without an
        // answer the server may have taken it and hide the device.
        if !matches!(frame, Err(ConnError::Server(_))) {
            self.remember_signed_device(
                &cm,
                &snap.unique_id,
                &DeviceInfo {
                    device_id: device_id.to_owned(),
                    ed25519_public: ed25519_public.to_owned(),
                    x25519_public: x25519_public.to_owned(),
                    ..Default::default()
                },
            );
        }
        self.forget_dm_devices(&cm, &snap.unique_id, &snap.unique_id);
        let frame = frame.map_err(|e| e.to_string())?;
        let res = decode::<DeviceResult>(Some(&frame)).map_err(|e| e.to_string())?;
        if res.action != req.action {
            return Err("invalid device response".to_owned());
        }
        res.device
            .ok_or_else(|| "invalid device response".to_owned())
    }

    /// Records the phones whose approval had no answer, once the server lists
    /// one with the approved keys.
    fn record_answered_approvals(&self, cm: &ConnManager, listed: &[DeviceInfo]) {
        let snap = cm.session_snapshot();
        let mut waiting = self
            .unanswered_approvals
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        waiting.retain(|(uid, addr, approved)| {
            if *uid != snap.unique_id || *addr != snap.addr {
                return true;
            }
            let found = listed.iter().find(|d| {
                d.revoked_at == 0
                    && !d.device_id.is_empty()
                    && listed_keys(d).is_some_and(|keys| Some(keys) == listed_keys(approved))
            });
            if let Some(device) = found {
                self.remember_signed_device(cm, uid, device);
            }
            found.is_none()
        });
    }

    /// Keeps a device this account just signed, so that the server cannot hide it.
    fn remember_signed_device(&self, cm: &ConnManager, principal: &str, device: &DeviceInfo) {
        let (Some(h), Some((signing, x25519))) = (&self.e2ee_hook, listed_keys(device)) else {
            return;
        };
        let signed = DmTrustedDevice {
            device_id: device.device_id.clone(),
            kind: device.kind.clone(),
            x25519,
            signing,
            first: false,
        };
        if let Err(err) = h.remember_devices(cm, principal, &[signed]) {
            // Kept in memory and written with the next lookup.
            tracing::warn!(error = %err, "devices: recording a signed device failed");
        }
    }

    /// Renames one of the account's devices (`RenameDeviceForTab`) and returns
    /// the name the server keeps.
    pub async fn rename_device_for_tab(
        &self,
        tab_id: &str,
        device_id: &str,
        name: &str,
    ) -> Result<String, String> {
        let cm = self.require_tab_cm(tab_id)?;
        let req = build_rename_device_request(device_id, name)?;
        self.device_request(&cm, &req)
            .await
            .map_err(|e| e.to_string())?
            .device
            .filter(|d| d.device_id == req.device_id)
            .map(|d| d.name)
            .ok_or_else(|| "invalid device response".to_owned())
    }

    async fn device_request(
        &self,
        cm: &ConnManager,
        req: &DeviceRequest,
    ) -> Result<DeviceResult, ConnError> {
        if !cm.capabilities().devices {
            return Err(ConnError::Protocol(ERR_DEVICES_UNSUPPORTED.to_owned()));
        }
        let wait = Duration::from_secs(10);
        let frame = cm
            .request(MSG_DEVICE_REQUEST, MSG_DEVICE_RESULT, req, wait)
            .await?;
        let res =
            decode::<DeviceResult>(Some(&frame)).map_err(|e| ConnError::Protocol(e.to_string()))?;
        if res.action != req.action {
            return Err(ConnError::Protocol("invalid device response".to_owned()));
        }
        Ok(res)
    }

    /// Starts "PWA / Mobile login" on `tab_id` (`CreateDeviceLinkForTab`).
    /// `links` keeps what later proves which device claimed the link.
    pub async fn create_device_link_for_tab(
        &self,
        tab_id: &str,
        links: &DeviceLinkState,
    ) -> Result<DeviceLinkView, String> {
        let cm = self.require_tab_cm(tab_id)?;
        let identity = cm.identity()?;
        let res = self
            .device_request(&cm, &build_create_link_request())
            .await
            .map_err(|e| e.to_string())?;
        build_device_link_view(&res, &identity, &cm.session_snapshot().addr, links)
    }

    /// Withdraws a link that waits (`CancelDeviceLinkForTab`).
    pub async fn cancel_device_link_for_tab(
        &self,
        tab_id: &str,
        link_id: &str,
    ) -> Result<(), String> {
        let cm = self.require_tab_cm(tab_id)?;
        let req = build_cancel_device_link_request(link_id);
        let res = self.device_request(&cm, &req).await;
        res.map(drop).map_err(|e| e.to_string())
    }

    /// Approves or denies the device of `claim` (`DecideDeviceLinkForTab`).
    /// `number` is the one the user saw; an approval signs only its key.
    pub async fn decide_device_link_for_tab(
        &self,
        tab_id: &str,
        links: &DeviceLinkState,
        claim: &DeviceEvent,
        approve: bool,
        number: &str,
    ) -> Result<DeviceResult, String> {
        let cm = self.require_tab_cm(tab_id)?;
        let identity = cm.identity()?;
        let snap = cm.session_snapshot();
        // The pinned certificate of this server; the new device has no other
        // source for it.
        let binding = ratchet_binding_for(&snap.fingerprint, "").ok();
        let req = build_decide_device_link_request(
            links,
            &snap.unique_id,
            &snap.device_id,
            &claim.link_id,
            approve,
            &claim.ed25519_public_key,
            &claim.x25519_public_key,
            number,
            &identity,
            binding.as_deref(),
        )?;
        let res = self.device_request(&cm, &req).await;
        links.remove(&claim.link_id);
        // The server gives the device its ID only now. The keys are the signed
        // ones, whatever the answer says.
        if let Ok(DeviceResult {
            state,
            device: Some(device),
            ..
        }) = &res
            && state == LINK_STATE_APPROVED
            && !device.device_id.is_empty()
        {
            self.remember_signed_device(
                &cm,
                &snap.unique_id,
                &DeviceInfo {
                    ed25519_public: claim.ed25519_public_key.clone(),
                    x25519_public: claim.x25519_public_key.clone(),
                    ..device.clone()
                },
            );
        }
        if approve {
            self.forget_dm_devices(&cm, &snap.unique_id, &snap.unique_id);
        }
        let res = res.map_err(|e| match e {
            // The approval went out: only an answer can say that it did not work.
            ConnError::Timeout(_)
            | ConnError::Closed
            | ConnError::Io(_)
            | ConnError::Tls(_)
            | ConnError::Transport(_)
            | ConnError::Protocol(_)
                if approve =>
            {
                ERR_LINK_RESULT_UNKNOWN.to_owned()
            }
            e => e.to_string(),
        });
        if res.as_ref().is_err_and(|e| e == ERR_LINK_RESULT_UNKNOWN) {
            let approved = DeviceInfo {
                ed25519_public: claim.ed25519_public_key.clone(),
                x25519_public: claim.x25519_public_key.clone(),
                ..DeviceInfo::default()
            };
            self.unanswered_approvals
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push((snap.unique_id, snap.addr, approved));
        }
        res
    }

    /// Checks a device event of `tab_id` against `links` (`handleDeviceEvent`).
    /// `None` for a claim that proves nothing or belongs to no open link.
    pub fn device_event_for_tab(
        &self,
        tab_id: &str,
        payload: &[u8],
        links: &DeviceLinkState,
    ) -> Option<DeviceEventView> {
        let mut event = DeviceEvent::default();
        event.wire_decode(payload).ok()?;
        let processed = process_device_event(event, links)?;
        if processed.forget_own_devices
            && let Ok(cm) = self.require_tab_cm(tab_id)
        {
            let own = cm.session_snapshot().unique_id;
            self.forget_dm_devices(&cm, &own, &own);
        }
        Some(processed.view)
    }

    /// Takes the new `devices` of the contact `uid`, which the user was told
    /// about, as known.
    pub fn acknowledge_contact_devices_for_tab(
        &self,
        tab_id: &str,
        uid: &str,
        devices: &[DmTrustedDevice],
    ) -> Result<(), String> {
        let cm = self.require_tab_cm(tab_id)?;
        match self.e2ee_hook {
            Some(ref h) => h.remember_devices(&cm, uid, devices),
            None => Ok(()),
        }
    }

    async fn device_list(&self, cm: &ConnManager) -> Result<Vec<DeviceInfo>, String> {
        if !cm.capabilities().devices {
            return Err(ERR_DEVICES_UNSUPPORTED.to_owned());
        }
        let req = build_list_devices_request();
        let epoch = cm.current_epoch();
        let frame = cm
            .request_on(
                epoch,
                MSG_DEVICE_REQUEST,
                MSG_DEVICE_RESULT,
                &req,
                Duration::from_secs(10),
            )
            .await
            .map_err(|e| e.to_string())?;
        let mut res = decode::<DeviceResult>(Some(&frame)).map_err(|e| e.to_string())?;
        if res.action != DEVICE_ACTION_LIST {
            return Err("invalid device list response".to_owned());
        }
        cm.remember_current_device(epoch, &res.devices);
        // Which one is this device is known from the session, not from a flag
        // that every list can set anew.
        let own_id = cm.session_snapshot().device_id;
        for device in &mut res.devices {
            device.current = !own_id.is_empty() && device.device_id == own_id;
        }
        Ok(res.devices)
    }

    /// Revokes a linked device for the authenticated account on the active tab.
    pub async fn revoke_device(&self, device_id: &str) -> Result<(), String> {
        let cm = self.require_cm()?;
        self.revoke_device_on(&cm, device_id, None).await
    }

    /// Revokes a linked device for the authenticated account on `tab_id`,
    /// sending a signed `DEVICE_ACTION_REVOKE` request when possible and
    /// returning `Ok(())` only after server confirmation. `shown` is the device
    /// as the user saw it: if its keys changed since, nothing is signed. A device
    /// the server hides is revoked with the keys it was confirmed with.
    pub async fn revoke_device_for_tab(
        &self,
        tab_id: &str,
        device_id: &str,
        shown: Option<&DeviceView>,
    ) -> Result<(), String> {
        let cm = self.require_tab_cm(tab_id)?;
        self.revoke_device_on(&cm, device_id, shown).await
    }

    async fn revoke_device_on(
        &self,
        cm: &Arc<ConnManager>,
        device_id: &str,
        shown: Option<&DeviceView>,
    ) -> Result<(), String> {
        let device_id = device_id.trim();
        if device_id.is_empty() {
            return Err("device ID is required".to_owned());
        }
        if !cm.capabilities().devices {
            return Err(ERR_DEVICES_UNSUPPORTED.to_owned());
        }
        let identity = cm.identity()?;
        let snap = cm.session_snapshot();
        let principal = if !snap.unique_id.is_empty() {
            snap.unique_id
        } else {
            identity.unique_id().unwrap_or_default()
        };

        let list_req = build_list_devices_request();
        let list_frame = cm
            .request(
                MSG_DEVICE_REQUEST,
                MSG_DEVICE_RESULT,
                &list_req,
                Duration::from_secs(10),
            )
            .await
            .map_err(|e| e.to_string())?;
        let list_res = decode::<DeviceResult>(Some(&list_frame)).map_err(|e| e.to_string())?;
        if list_res.action != DEVICE_ACTION_LIST {
            return Err("invalid device list response".to_owned());
        }

        let self_device = if !snap.device_id.is_empty() {
            snap.device_id
        } else {
            list_res
                .devices
                .iter()
                .find(|d| d.current)
                .map(|d| d.device_id.clone())
                .unwrap_or_default()
        };

        if !self_device.is_empty() && device_id == self_device {
            return Err("cannot revoke the current active device".to_owned());
        }

        let now_unix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs() as i64);
        let root = noxa_auth::load_public_key(&identity.public_key).ok();
        let hidden = shown.filter(|v| v.is_hidden());
        let verified = if let Some(view) = hidden {
            listed_keys(&view.info).map(|(signing, x25519)| DmTrustedDevice {
                device_id: device_id.to_owned(),
                kind: view.info.kind.clone(),
                x25519,
                signing,
                first: false,
            })
        } else if !principal.is_empty() {
            self.lookup_dm_device_list(cm, &principal, true)
                .await
                .ok()
                .and_then(|devices| devices.into_iter().find(|d| d.device_id == device_id))
        } else {
            None
        };
        let listed = list_res.devices.iter().find(|d| d.device_id == device_id);
        let now = match &verified {
            Some(d) => Some((d.signing, d.x25519)),
            None => listed.and_then(listed_keys),
        };
        if shown.is_some_and(|shown| now != listed_keys(&shown.info)) {
            return Err(
                "the device's keys changed since the list was shown; nothing was revoked. \
                 Open the list again and compare its number once more"
                    .to_owned(),
            );
        }
        // The account's computers share this key: only the ID can be revoked.
        let shared = root.is_some() && now.map(|(signing, _)| signing) == root;
        let (req, differs) = build_signed_revoke_request(
            &principal,
            &self_device,
            device_id,
            Some(&list_res.devices),
            verified.as_ref(),
            &identity,
            now_unix,
        )?;
        let signing = verified.filter(|_| !shared).map(|d| d.signing);
        if !req.valid() {
            return Err("invalid device revocation request".to_owned());
        }

        let record = || {
            if principal.is_empty() {
                return Ok(());
            }
            self.forget_dm_devices(cm, &principal, &principal);
            match self.ratchet_hook {
                Some(ref h) => h.on_device_revoked(cm, &principal, device_id, signing.as_ref()),
                None => Ok(()),
            }
        };
        // A server that hides the signed key refuses: this desktop stops sending
        // to it first, whatever the answer is.
        let hides = differs && !shared;
        if hides {
            record()?;
        }
        let answer = cm
            .request(
                MSG_DEVICE_REQUEST,
                MSG_DEVICE_RESULT,
                &req,
                Duration::from_secs(10),
            )
            .await
            .map_err(|e| e.to_string())
            .and_then(|frame| decode::<DeviceResult>(Some(&frame)).map_err(|e| e.to_string()))
            .and_then(|res| {
                (res.action == DEVICE_ACTION_REVOKE)
                    .then_some(())
                    .ok_or_else(|| "invalid device revocation response".to_owned())
            });
        match answer {
            Ok(()) if hides => Ok(()),
            Ok(()) => record(),
            Err(err) if shared => Err(shared_key_revoke_error(&err)),
            Err(err) if hides => Err(hidden_key_revoke_error(&err)),
            Err(err) => Err(err),
        }
    }

    pub(crate) fn is_quitting(&self) -> bool {
        self.quitting.load(Ordering::SeqCst)
    }

    // --- Close Handshake (`client/app_close.go`) ---

    /// Enables the graceful goodbye close handshake (`ReadyForCloseNotifications`).
    pub fn ready_for_close_notifications(&self) {
        let mut st = self.close_mu.lock().unwrap_or_else(PoisonError::into_inner);
        st.notifications_ready = true;
    }

    /// Evaluates a close request; returns `true` when the window must stay open
    /// (hidden to tray or awaiting goodbye acknowledgement) (`requestClose`).
    pub fn request_close(self: &Arc<Self>, explicit: bool) -> bool {
        let mut st = self.close_mu.lock().unwrap_or_else(PoisonError::into_inner);
        if self.quitting.load(Ordering::SeqCst) {
            return false;
        }
        if st.pending {
            return true;
        }
        if !explicit && self.get_settings().close_to_tray {
            drop(st);
            self.desktop_hooks.hide_window_to_tray();
            return true;
        }
        if !st.notifications_ready {
            return false;
        }
        st.pending = true;
        let timeout = self.close_timeout;
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let (tx, rx) = oneshot::channel();
            st.timer_cancel = Some(CloseTimerCancel::Tokio(tx));
            drop(st);
            let app = Arc::clone(self);
            handle.spawn(async move {
                tokio::select! {
                    _ = tokio::time::sleep(timeout) => {
                        app.complete_close();
                    }
                    _ = rx => {}
                }
            });
        } else {
            let (tx, rx) = std::sync::mpsc::channel();
            st.timer_cancel = Some(CloseTimerCancel::Sync(tx));
            drop(st);
            let app = Arc::clone(self);
            if std::thread::Builder::new()
                .name("noxa-close-timer".to_owned())
                .spawn(move || {
                    if matches!(
                        rx.recv_timeout(timeout),
                        Err(std::sync::mpsc::RecvTimeoutError::Timeout)
                    ) {
                        app.complete_close();
                    }
                })
                .is_err()
            {
                let mut st = self.close_mu.lock().unwrap_or_else(PoisonError::into_inner);
                st.pending = false;
                st.timer_cancel = None;
                return false;
            }
        }
        self.emit_plain("app_closing", Value::Null);
        true
    }

    /// Completes a pending close handshake once (`CompleteClose`).
    pub fn complete_close(&self) {
        let already_quitting = {
            let mut st = self.close_mu.lock().unwrap_or_else(PoisonError::into_inner);
            if !st.pending {
                return;
            }
            st.pending = false;
            if let Some(cancel) = st.timer_cancel.take() {
                cancel.cancel();
            }
            self.quitting.swap(true, Ordering::SeqCst)
        };
        if !already_quitting {
            self.desktop_hooks.quit_application();
        }
    }

    /// Cancels any pending close timer during shutdown (`cancelCloseNotification`).
    pub fn cancel_close_notification(&self) {
        let mut st = self.close_mu.lock().unwrap_or_else(PoisonError::into_inner);
        self.quitting.store(true, Ordering::SeqCst);
        st.pending = false;
        if let Some(cancel) = st.timer_cancel.take() {
            cancel.cancel();
        }
    }

    /// Explicit quit bypassing close-to-tray (`Quit`).
    pub fn quit(self: &Arc<Self>) {
        if !self.request_close(true) && !self.quitting.swap(true, Ordering::SeqCst) {
            self.desktop_hooks.quit_application();
        }
    }

    /// Tears down all tabs (including pending reconnect replacements), cancels
    /// close timers, blocks new connections, and flushes daily logs (`shutdown`).
    pub async fn shutdown(&self) {
        self.cancel_close_notification();
        self.benchmarks.cancel_all();
        let managers = {
            let mut st = self.tabs_mu.lock().unwrap_or_else(PoisonError::into_inner);
            let mut list = Vec::with_capacity(st.tabs.len());
            for (_, ts) in st.tabs.drain() {
                list.push(ts.cm);
                if let Some(rep) = ts.replacement {
                    list.push(rep.cm);
                }
            }
            st.order.clear();
            st.active_id.clear();
            st.activation_generation = st.activation_generation.wrapping_add(1);
            self.cm_store(None);
            list
        };
        for cm in managers {
            cm.disconnect().await;
        }
        self.daily_logs.close_all();
    }

    // --- Core Connection / Session Bindings (`client/app.go`) ---

    /// Disconnects the active tab (`Disconnect`).
    pub async fn disconnect(&self) {
        let active_id = {
            let st = self.tabs_mu.lock().unwrap_or_else(PoisonError::into_inner);
            st.active_id.clone()
        };
        if !active_id.is_empty() {
            self.disconnect_tab(&active_id).await;
        }
    }

    /// Reports whether the active tab is connected (`Connected`).
    #[must_use]
    pub fn connected(&self) -> bool {
        self.cm_load().is_some_and(|cm| cm.connected())
    }

    /// Reports whether the active tab is an anonymous guest session (`IsGuest`).
    #[must_use]
    pub fn is_guest(&self) -> bool {
        self.cm_load().is_some_and(|cm| cm.is_guest_snapshot())
    }

    /// Returns the server-assigned client ID of the active tab (`ClientID`).
    #[must_use]
    pub fn client_id(&self) -> String {
        self.cm_load()
            .map(|cm| cm.client_id_snapshot())
            .unwrap_or_default()
    }

    /// Joins a channel on the active tab (`JoinChannel`).
    pub async fn join_channel(&self, channel_id: i64) -> Result<(), String> {
        let cm = self.require_cm()?;
        join_channel_acknowledged(
            &cm,
            JoinChannel {
                channel_id,
                ..Default::default()
            },
        )
        .await
    }

    /// Joins a channel on `tab_id` (`JoinChannelForTab`).
    pub async fn join_channel_for_tab(&self, tab_id: &str, channel_id: i64) -> Result<(), String> {
        self.join_channel_with_password_for_tab(tab_id, channel_id, "")
            .await
    }

    /// Joins a channel on `tab_id` that may ask for a password.
    pub async fn join_channel_with_password_for_tab(
        &self,
        tab_id: &str,
        channel_id: i64,
        password: &str,
    ) -> Result<(), String> {
        let cm = self.require_tab_cm(tab_id)?;
        join_channel_acknowledged(
            &cm,
            JoinChannel {
                channel_id,
                password: password.to_owned(),
                ..Default::default()
            },
        )
        .await
    }

    /// Moves a client into a channel on the active tab (`MoveClient`).
    pub async fn move_client(&self, client_id: &str, channel_id: i64) -> Result<(), String> {
        let cm = self.require_cm()?;
        move_client_acknowledged(
            &cm,
            MoveClient {
                client_id: client_id.to_owned(),
                channel_id,
                ..Default::default()
            },
        )
        .await
    }

    /// Moves a client into a channel on `tab_id` (`MoveClientForTab`).
    pub async fn move_client_for_tab(
        &self,
        tab_id: &str,
        client_id: &str,
        channel_id: i64,
    ) -> Result<(), String> {
        let cm = self.require_tab_cm(tab_id)?;
        move_client_acknowledged(
            &cm,
            MoveClient {
                client_id: client_id.to_owned(),
                channel_id,
                ..Default::default()
            },
        )
        .await
    }

    /// Returns ICE servers advertised by the active tab (`GetICEServers`).
    #[must_use]
    pub fn get_ice_servers(&self) -> Vec<IceServer> {
        self.cm_load()
            .map(|cm| cm.ice_servers_snapshot())
            .unwrap_or_default()
    }

    /// Returns publishing media limits advertised by the active tab (`GetMediaLimits`).
    #[must_use]
    pub fn get_media_limits(&self) -> MediaLimits {
        self.cm_load()
            .map(|cm| cm.media_limits_snapshot())
            .unwrap_or_default()
    }

    /// Returns the SHA-256 TLS fingerprint of the active tab (`ServerFingerprint`).
    #[must_use]
    pub fn server_fingerprint(&self) -> String {
        self.cm_load()
            .map(|cm| cm.security_snapshot().fingerprint)
            .unwrap_or_default()
    }

    /// Returns an advisory warning if the local clock is outside the peer
    /// certificate's validity window (`CertificateClockWarning`).
    #[must_use]
    pub fn certificate_clock_warning(&self) -> String {
        let Some(cm) = self.cm_load() else {
            return String::new();
        };
        if !cm.connected() {
            return String::new();
        }
        let cert = cm.certificate_validity_snapshot();
        if !cert.trusted {
            return String::new();
        }
        match (cert.not_before, cert.not_after) {
            (Some(nb), Some(na)) => certificate_clock_warning(SystemTime::now(), nb, na),
            _ => String::new(),
        }
    }

    /// Explicitly pins `fp` for `addr` in the shared TOFU store
    /// (`TrustServerFingerprint`).
    pub fn trust_server_fingerprint(&self, addr: &str, fp: &str) -> Result<(), String> {
        let ks = self
            .known_servers
            .clone()
            .or_else(|| self.cm_load().and_then(|cm| cm.known_servers().cloned()))
            .ok_or_else(|| "trust store unavailable".to_owned())?;
        if addr.is_empty() || fp.is_empty() {
            return Err("address and fingerprint are required".to_owned());
        }
        let normalized =
            normalize_fingerprint(fp).map_err(|e| format!("invalid fingerprint: {e}"))?;
        let (trust_addr, _) = server_address(addr)?;
        ks.trust(&trust_addr, &normalized)
            .map_err(|e| e.to_string())
    }

    /// Describes the active tab's transport security (`ConnectionSecurity`).
    #[must_use]
    pub fn connection_security(&self) -> String {
        let Some(cm) = self.cm_load() else {
            return "offline".to_owned();
        };
        if !cm.connected() {
            return "offline".to_owned();
        }
        let sec = cm.security_snapshot();
        connection_security(sec.tls_used, &sec.fingerprint, sec.new_server)
    }

    /// Describes `tab_id`'s transport security, falling back to the active tab
    /// when `tab_id` is empty.
    #[must_use]
    pub fn connection_security_for_tab(&self, tab_id: &str) -> String {
        let cm = if tab_id.is_empty() {
            self.cm_load()
        } else {
            self.require_tab_cm(tab_id).ok()
        };
        let Some(cm) = cm else {
            return "offline".to_owned();
        };
        if !cm.connected() {
            return "offline".to_owned();
        }
        let sec = cm.security_snapshot();
        connection_security(sec.tls_used, &sec.fingerprint, sec.new_server)
    }

    /// Runs `count` (clamped to `1..=10`) sequential read-only control-plane
    /// round-trip probes (`MSG_SERVER_INFO_QUERY`) against `tab_id` (or the
    /// active tab when `tab_id` is empty) and returns measured RTT samples in ms.
    pub async fn probe_tab_rtt_samples(
        &self,
        tab_id: &str,
        count: usize,
    ) -> Result<ControlBenchmarkReport, String> {
        let cm = if tab_id.is_empty() {
            self.require_cm()?
        } else {
            self.require_tab_cm(tab_id)?
        };
        if !cm.connected() {
            return Err("not connected".to_owned());
        }
        let sec = cm.security_snapshot();
        let security = connection_security(sec.tls_used, &sec.fingerprint, sec.new_server);
        let attempted = count.clamp(1, 10);
        let mut samples_ms = Vec::with_capacity(attempted);
        let mut last_err: Option<String> = None;
        for idx in 0..attempted {
            if idx > 0 {
                tokio::time::sleep(Duration::from_millis(40)).await;
            }
            let started = Instant::now();
            match server_info_on(&cm).await {
                Ok(_) => {
                    let ms = started.elapsed().as_millis().clamp(1, u32::MAX as u128) as u32;
                    samples_ms.push(ms);
                }
                Err(err) => {
                    last_err = Some(err);
                }
            }
        }
        if samples_ms.is_empty() {
            return Err(last_err.unwrap_or_else(|| "all benchmark probes failed".to_owned()));
        }
        Ok(ControlBenchmarkReport {
            samples_ms,
            attempted,
            security,
        })
    }

    /// Measures the control connection of `tab_id`, then the voice path of the
    /// same connection.
    pub async fn run_connection_benchmark(
        &self,
        tab_id: &str,
        count: usize,
    ) -> Result<(ControlBenchmarkReport, Result<BenchmarkResult, String>), String> {
        let cm = self.require_tab_cm(tab_id)?;
        let epoch = cm.current_epoch();
        let report = self.probe_tab_rtt_samples(tab_id, count).await?;
        let voice = self.run_voice_benchmark(tab_id, cm, epoch).await;
        Ok((report, voice))
    }

    /// Sends test sound to the server's echo channel for 20 seconds. A separate
    /// guest session does it, so the user's channel and microphone stay as they
    /// are. Fails with [`ERR_CONNECTION_BENCHMARK_E2EE_RUNTIME`] when the server
    /// takes encrypted voice only.
    async fn run_voice_benchmark(
        &self,
        tab_id: &str,
        cm: Arc<ConnManager>,
        epoch: u64,
    ) -> Result<BenchmarkResult, String> {
        let same = self
            .require_tab_cm(tab_id)
            .is_ok_and(|now| Arc::ptr_eq(&now, &cm));
        if !same || !cm.is_epoch_active(epoch) {
            return Err("not tested, because the connection changed during the test".to_owned());
        }
        let password = {
            let st = self.tabs_mu.lock().unwrap_or_else(|e| e.into_inner());
            let tab = st.tabs.get(tab_id).filter(|t| Arc::ptr_eq(&t.cm, &cm));
            tab.and_then(|t| t.login_passwords.as_ref())
                .map(|p| p.server_password.clone())
                .unwrap_or_default()
        };
        self.benchmarks
            .run(tab_id, cm, Zeroizing::new(password))
            .await
    }

    /// Returns the active tab's MOTD (`MOTD`).
    #[must_use]
    pub fn motd(&self) -> String {
        self.cm_load()
            .map(|cm| cm.motd_snapshot())
            .unwrap_or_default()
    }

    /// Returns `tab_id`'s MOTD (`MOTDForTab`).
    pub fn motd_for_tab(&self, tab_id: &str) -> Result<String, String> {
        let cm = self.require_tab_cm(tab_id)?;
        Ok(cm.motd_snapshot())
    }

    /// Accepts server rules on the active tab (`AcceptServerRules`).
    pub async fn accept_server_rules(&self, hash: &str) -> Result<(), String> {
        if hash.is_empty() {
            return Err("rules hash is required".to_owned());
        }
        let cm = self.require_cm()?;
        cm.write(
            MSG_SERVER_RULES_ACCEPT,
            &ServerRulesAccept {
                hash: hash.to_owned(),
            },
        )
        .await
        .map_err(|e| e.to_string())
    }

    /// Accepts server rules on `tab_id` (`AcceptServerRulesForTab`).
    pub async fn accept_server_rules_for_tab(
        &self,
        tab_id: &str,
        hash: &str,
    ) -> Result<(), String> {
        if hash.is_empty() {
            return Err("rules hash is required".to_owned());
        }
        let cm = self.require_tab_cm(tab_id)?;
        cm.write(
            MSG_SERVER_RULES_ACCEPT,
            &ServerRulesAccept {
                hash: hash.to_owned(),
            },
        )
        .await
        .map_err(|e| e.to_string())
    }

    /// Toggles priority speaker on the active tab (`SetPrioritySpeaker`).
    pub async fn set_priority_speaker(&self, active: bool) -> Result<(), String> {
        let cm = self.require_cm()?;
        media_control(
            &cm,
            MediaControlSaved {
                operation: MSG_PRIORITY_SPEAKER,
                active,
                ..Default::default()
            },
        )
        .await
    }

    /// Configures whisper targets on the active tab (`WhisperSet`).
    pub async fn whisper_set(
        &self,
        unique_ids: Vec<String>,
        channel_ids: Vec<i64>,
        active: bool,
    ) -> Result<(), String> {
        let cm = self.require_cm()?;
        media_control(
            &cm,
            MediaControlSaved {
                operation: MSG_WHISPER_SET,
                unique_ids,
                channel_ids,
                active,
                ..Default::default()
            },
        )
        .await
    }

    /// Sends a WebRTC offer on `cm` and returns the answer SDP (`webRTCOfferWith`).
    pub async fn webrtc_offer_with(
        cm: &ConnManager,
        offer: &WebRTCOffer,
    ) -> Result<String, String> {
        let frame = cm
            .request(
                MSG_WEBRTC_OFFER,
                MSG_WEBRTC_ANSWER,
                offer,
                Duration::from_secs(10),
            )
            .await
            .map_err(|e| e.to_string())?;
        let answer = decode::<WebRTCAnswer>(Some(&frame)).map_err(|e| e.to_string())?;
        Ok(answer.sdp)
    }

    /// Forwards a WebRTC renegotiation answer on the active tab (`WebRTCAnswer`).
    pub async fn webrtc_answer(&self, sdp: &str) {
        if let Ok(cm) = self.require_cm() {
            let _ = cm
                .write(
                    MSG_WEBRTC_ANSWER,
                    &WebRTCAnswer {
                        sdp: sdp.to_owned(),
                        peer: String::new(),
                    },
                )
                .await;
        }
    }

    /// Forwards an ICE candidate on the active tab (`SendICECandidate`).
    pub async fn send_ice_candidate(&self, candidate: &str, sdp_mid: &str, sdp_mline_index: u16) {
        if let Ok(cm) = self.require_cm() {
            let _ = cm
                .write(
                    MSG_ICE_CANDIDATE,
                    &IceCandidate {
                        candidate: candidate.to_owned(),
                        sdp_mid: sdp_mid.to_owned(),
                        sdp_mline_index,
                        peer: String::new(),
                    },
                )
                .await;
        }
    }

    /// Declares screen-share state on the active tab (`SetScreenShare`).
    pub async fn set_screen_share(&self, active: bool) -> Result<(), String> {
        self.set_screen_share_quality(active, 0).await
    }

    /// Declares screen-share state + requested max height (`SetScreenShareQuality`).
    pub async fn set_screen_share_quality(
        &self,
        active: bool,
        max_height: i64,
    ) -> Result<(), String> {
        let cm = self.require_cm()?;
        media_control(
            &cm,
            MediaControlSaved {
                operation: MSG_SCREEN_SHARE,
                active,
                max_height,
                ..Default::default()
            },
        )
        .await
    }

    /// Requests a simulcast layer on the active tab (`SetVideoQuality`).
    pub async fn set_video_quality(&self, quality: &str) -> Result<(), String> {
        let cm = self.require_cm()?;
        media_control(
            &cm,
            MediaControlSaved {
                operation: MSG_VIDEO_QUALITY,
                quality: quality.to_owned(),
                ..Default::default()
            },
        )
        .await
    }

    /// Emits local mute state on the active tab (`SetMuted`).
    pub fn set_muted(&self, muted: bool) {
        if let Some(cm) = self.cm_load() {
            cm.emit("muted", Value::Bool(muted));
        }
    }

    /// Emits local push-to-talk state on the active tab (`SetPTT`).
    pub fn set_ptt(&self, active: bool) {
        if let Some(cm) = self.cm_load() {
            cm.emit("ptt", Value::Bool(active));
        }
    }

    /// Uploads an avatar image on the active tab (`SetAvatar`).
    pub async fn set_avatar(&self, data_base64: &str) -> Result<(), String> {
        let cm = self.require_cm()?;
        mutate_asset_on(&cm, MSG_AVATAR_SET, "", "", data_base64).await
    }

    /// Uploads an avatar image on `tab_id` (`SetAvatarForTab`).
    pub async fn set_avatar_for_tab(&self, tab_id: &str, data_base64: &str) -> Result<(), String> {
        let cm = self.require_tab_cm(tab_id)?;
        mutate_asset_on(&cm, MSG_AVATAR_SET, "", "", data_base64).await
    }

    /// Fetches a user's avatar on the active tab (`GetAvatar`).
    pub async fn get_avatar(&self, unique_id: &str) -> Result<AvatarData, String> {
        let cm = self.require_cm()?;
        get_avatar_on(&cm, unique_id).await
    }

    /// Fetches a user's avatar on `tab_id` (`GetAvatarForTab`).
    pub async fn get_avatar_for_tab(
        &self,
        tab_id: &str,
        unique_id: &str,
    ) -> Result<AvatarData, String> {
        let cm = self.require_tab_cm(tab_id)?;
        get_avatar_on(&cm, unique_id).await
    }

    /// Fetches connection info of an online client on the active tab (`GetClientInfo`).
    pub async fn get_client_info(&self, client_id: &str) -> Result<ClientInfoResponse, String> {
        let cm = self.require_cm()?;
        get_client_info_on(&cm, client_id).await
    }

    /// Fetches connection info of an online client on `tab_id` (`GetClientInfoForTab`).
    pub async fn get_client_info_for_tab(
        &self,
        tab_id: &str,
        client_id: &str,
    ) -> Result<ClientInfoResponse, String> {
        let cm = self.require_tab_cm(tab_id)?;
        get_client_info_on(&cm, client_id).await
    }

    /// Clamps window opacity to `20..=100`, persists it, and invokes the
    /// desktop opacity hook (`SetWindowOpacity`).
    pub fn set_window_opacity(&self, pct: i32) -> Result<(), String> {
        let clamped = pct.clamp(20, 100);
        self.desktop_settings_seq.serialize(|| {
            self.update_settings(|s| {
                s.window_opacity = clamped;
            })?;
            self.desktop_hooks.set_window_opacity(clamped)
        })
    }

    /// Toggles always-on-top, persists it, and notifies desktop hooks (`SetAlwaysOnTop`).
    pub fn set_always_on_top(&self, on: bool) -> Result<(), String> {
        self.desktop_settings_seq.serialize(|| {
            self.update_settings(|s| {
                s.always_on_top = on;
            })?;
            self.desktop_hooks.set_always_on_top(on);
            Ok(())
        })
    }

    /// Scaffold smoke greeting (`Greet`).
    #[must_use]
    pub fn greet(&self, name: &str) -> String {
        format!("Hello {name}, welcome to noXa!")
    }

    /// Returns the full embedded version string (`ClientVersion`).
    #[must_use]
    pub fn client_version(&self) -> String {
        noxa_version::string()
    }

    /// Returns the short canonical build identity (`ClientVersionShort`).
    #[must_use]
    pub fn client_version_short(&self) -> String {
        noxa_version::short()
    }

    // --- Identity helpers (`client/app.go` & `client/misc.go`) ---

    /// Resolves the active local identity.
    pub fn active_identity(&self) -> Result<Identity, String> {
        let _guard = self
            .identity_mu
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mgr = self
            .identity_manager
            .as_ref()
            .ok_or_else(|| "identity manager not configured".to_owned())?;
        let (id, _) = mgr.active_identity()?;
        Ok(id)
    }

    /// Returns the unique ID of the active local identity (`IdentityUID`).
    #[must_use]
    pub fn identity_uid(&self) -> String {
        self.active_identity()
            .and_then(|id| id.unique_id())
            .unwrap_or_default()
    }

    /// Returns the active identity's metadata for the Security settings page
    /// (`IdentityInfo`).
    #[must_use]
    pub fn identity_info(&self) -> IdentityInfo {
        let _guard = self
            .identity_mu
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let Some(ref mgr) = self.identity_manager else {
            return IdentityInfo::default();
        };
        let Ok((id, path)) = mgr.active_identity() else {
            return IdentityInfo::default();
        };
        let created_at = fs::metadata(&path)
            .ok()
            .and_then(|m| m.modified().ok())
            .and_then(format_system_time_local_like)
            .unwrap_or_default();
        let unique_id = id.unique_id().unwrap_or_default();
        IdentityInfo {
            unique_id,
            created_at,
            path: path.to_string_lossy().into_owned(),
        }
    }

    /// Lists all local identities managed by this app (`ListIdentities`).
    #[must_use]
    pub fn list_identities(&self) -> Vec<IdentityEntry> {
        let _guard = self
            .identity_mu
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let Some(ref mgr) = self.identity_manager else {
            return Vec::new();
        };
        mgr.list_identities()
    }

    /// Creates a new local identity labelled `name` without switching to it (`CreateIdentity`).
    pub fn create_identity(&self, name: &str) -> Result<String, String> {
        let _guard = self
            .identity_mu
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mgr = self
            .identity_manager
            .as_ref()
            .ok_or_else(|| "identity manager not configured".to_owned())?;
        mgr.create_identity(name)
    }

    /// Switches the active local identity to `id` and persists `active_identity` (`SwitchIdentity`).
    pub fn switch_identity(&self, id: &str) -> Result<(), String> {
        let _guard = self
            .identity_mu
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mgr = self
            .identity_manager
            .as_ref()
            .ok_or_else(|| "identity manager not configured".to_owned())?;
        let prev_active = mgr.active_identity_id();
        mgr.switch_identity(id)?;
        if let Err(err) = self.update_settings(|s| {
            s.active_identity = id.to_owned();
        }) {
            mgr.set_active_identity_id(prev_active);
            return Err(err);
        }
        self.bump_identity_generation();
        Ok(())
    }

    /// Renames a local identity's display label without changing its key (`RenameIdentity`).
    pub fn rename_identity(&self, id: &str, name: &str) -> Result<(), String> {
        let _guard = self
            .identity_mu
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mgr = self
            .identity_manager
            .as_ref()
            .ok_or_else(|| "identity manager not configured".to_owned())?;
        mgr.rename_identity(id, name)
    }

    /// Deletes a local identity (requiring `confirm_unexported` if never backed up)
    /// and keeps `settings.active_identity` aligned (`DeleteIdentity`).
    pub fn delete_identity(&self, id: &str, confirm_unexported: bool) -> Result<(), String> {
        let _guard = self
            .identity_mu
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mgr = self
            .identity_manager
            .as_ref()
            .ok_or_else(|| "identity manager not configured".to_owned())?;
        let prev_active = mgr.active_identity_id();
        mgr.delete_identity(id, confirm_unexported)?;
        let next_active = mgr.active_identity_id();
        if next_active != prev_active {
            self.bump_identity_generation();
            if let Err(err) = self.update_settings(|s| {
                s.active_identity = next_active.clone();
            }) {
                // Keep in-memory settings aligned with the live active identity so
                // UI/bridge never reflect the deleted key while still surfacing the
                // disk persistence failure to the caller.
                self.settings_mu
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .active_identity = next_active.clone();
                return Err(format!(
                    "identity deleted, but failed to persist replacement active identity '{next_active}': {err}"
                ));
            }
        }
        Ok(())
    }

    /// Updates the local identity protection mode (`""` / `"auto"` / `"off"`) and
    /// immediately rewrites existing local identity files when the platform key
    /// protector is available (`ApplyIdentityProtection`).
    pub fn apply_identity_protection_mode(&self, mode: &str) -> Result<(), String> {
        let _guard = self
            .identity_mu
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let Some(ref mgr) = self.identity_manager else {
            return Ok(());
        };
        let normalized = if mode.eq_ignore_ascii_case("off") {
            "off"
        } else {
            "auto"
        };
        mgr.set_protection_mode(normalized);
        if mgr.protection_wanted() && !mgr.protector().available() {
            return Ok(());
        }
        mgr.apply_identity_protection()
    }

    /// Reports whether any readable local identity on disk disagrees with the
    /// requested protection mode (`""` / `"auto"` vs `"off"`) across both its
    /// signing and X25519 private keys when OS key protection is available, so a
    /// previously failed or partial rewrite is retried on the next save even
    /// after an application restart.
    pub fn identity_protection_needs_apply(&self, mode: &str) -> bool {
        let _guard = self
            .identity_mu
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let Some(ref mgr) = self.identity_manager else {
            return false;
        };
        let want_protected = !mode.eq_ignore_ascii_case("off");
        mgr.protection_needs_apply(want_protected)
    }

    /// Seals and atomically writes an Argon2id + XSalsa20-Poly1305 encrypted
    /// backup of `id` (or the active identity when empty) to `dest` (`0600`
    /// permissions), stamping `exported_at` on the source file. Never writes
    /// plaintext private key bytes to disk, never overwrites the active
    /// identity file, and runs Argon2id key derivation outside `identity_mu`.
    pub fn export_identity_encrypted(
        &self,
        id: &str,
        dest: &Path,
        passphrase: &str,
    ) -> Result<PathBuf, String> {
        if passphrase.trim().is_empty() {
            return Err("backup passphrase is required".to_owned());
        }
        let (src, loaded) = {
            let _guard = self
                .identity_mu
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let mgr = self
                .identity_manager
                .as_ref()
                .ok_or_else(|| "identity manager not configured".to_owned())?;
            let id_name = if id.is_empty() {
                mgr.resolve_active().0
            } else {
                id.to_owned()
            };
            let src = mgr.identity_path_for(&id_name)?;
            ensure_distinct_export_path(dest, &src)?;
            for managed in mgr.managed_identity_paths() {
                ensure_distinct_export_path(dest, &managed)?;
            }
            let loaded = load_identity_at_strict(&src, mgr.protector())?;
            (src, loaded)
        };
        let exported_at = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs() as i64);
        let mut portable = loaded.clone();
        portable.protection.clear();
        portable.exported_at = exported_at;
        let blob = seal_identity_backup(&portable, passphrase)?;
        let _guard = self
            .identity_mu
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mgr = self
            .identity_manager
            .as_ref()
            .ok_or_else(|| "identity manager not configured".to_owned())?;
        // Re-check all managed identity paths under `identity_mu` right before
        // writing so a concurrent import/restore cannot be overwritten, and
        // create the destination exclusively (`create_new`) so an existing
        // backup file for another identity can never be silently replaced.
        ensure_distinct_export_path(dest, &src)?;
        for managed in mgr.managed_identity_paths() {
            ensure_distinct_export_path(dest, &managed)?;
        }
        if let Some(parent) = dest.parent()
            && !parent.as_os_str().is_empty()
        {
            create_dir_all_mode(parent, 0o700).map_err(|e| e.to_string())?;
        }
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts.open(dest).map_err(|e| {
            if e.kind() == io::ErrorKind::AlreadyExists {
                format!(
                    "refusing to overwrite existing backup file {} — choose a new file name",
                    dest.display()
                )
            } else {
                e.to_string()
            }
        })?;
        if let Err(err) = file.write_all(&blob).and_then(|()| file.sync_all()) {
            drop(file);
            let _ = fs::remove_file(dest);
            return Err(err.to_string());
        }
        drop(file);
        stamp_identity_exported(
            &src,
            &loaded,
            exported_at,
            mgr.protector(),
            mgr.protection_wanted(),
        )?;
        Ok(dest.to_path_buf())
    }

    /// Decrypts an Argon2id + XSalsa20-Poly1305 encrypted identity backup at
    /// `path` using `passphrase` (outside `identity_mu`) and adopts it as a
    /// new active identity without overwriting existing keys.
    pub fn restore_identity_encrypted_from(
        &self,
        path: &Path,
        passphrase: &str,
    ) -> Result<String, String> {
        if passphrase.trim().is_empty() {
            return Err("backup passphrase is required".to_owned());
        }
        let data = fs::read(path).map_err(|e| e.to_string())?;
        let loaded = open_identity_backup(&data, passphrase)?;
        let mgr = self
            .identity_manager
            .as_ref()
            .ok_or_else(|| "identity manager not configured".to_owned())?;
        let _guard = self
            .identity_mu
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let prev_active = {
            let cur = mgr.active_identity_id();
            if !cur.is_empty() {
                cur
            } else {
                let (resolved, active_path) = mgr.resolve_active();
                if active_path.exists() {
                    resolved
                } else {
                    String::new()
                }
            }
        };
        let raw_name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("imported");
        let base_name = raw_name.strip_suffix(".noxaid").unwrap_or(raw_name);
        let adopted_id = mgr.adopt_imported_identity(loaded, base_name)?;
        if let Err(err) = self.update_settings(|s| {
            s.active_identity = adopted_id.clone();
        }) {
            mgr.set_active_identity_id(prev_active);
            return Err(err);
        }
        self.bump_identity_generation();
        Ok(adopted_id)
    }

    /// Exports a portable (unprotected) backup of `id` (or the active identity
    /// when empty) to `dest` and stamps the source file's `exported_at`
    /// (`BackupIdentity` / `ExportIdentity`).
    pub fn backup_identity_to(&self, id: &str, dest: &Path) -> Result<(), String> {
        let (src, loaded) = {
            let _guard = self
                .identity_mu
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let mgr = self
                .identity_manager
                .as_ref()
                .ok_or_else(|| "identity manager not configured".to_owned())?;
            let id_name = if id.is_empty() {
                mgr.resolve_active().0
            } else {
                id.to_owned()
            };
            let src = mgr.identity_path_for(&id_name)?;
            let loaded = load_identity_at_strict(&src, mgr.protector())?;
            (src, loaded)
        };
        let mut portable = loaded.clone();
        portable.protection.clear();
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs() as i64);
        portable.exported_at = now;
        let raw = Zeroizing::new(serde_json::to_vec_pretty(&portable).map_err(|e| e.to_string())?);
        write_private_file_atomic(dest, &raw).map_err(|e| e.to_string())?;
        let _guard = self
            .identity_mu
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mgr = self
            .identity_manager
            .as_ref()
            .ok_or_else(|| "identity manager not configured".to_owned())?;
        stamp_identity_exported(&src, &loaded, now, mgr.protector(), mgr.protection_wanted())
    }

    /// Imports an identity JSON file from `src` as a new active identity without
    /// overwriting existing keys (`RestoreIdentity` / `ImportIdentity`).
    pub fn restore_identity_from(&self, src: &Path) -> Result<String, String> {
        let data = Zeroizing::new(fs::read(src).map_err(|e| e.to_string())?);
        let mgr = self
            .identity_manager
            .as_ref()
            .ok_or_else(|| "identity manager not configured".to_owned())?;
        let loaded = decode_identity(&data, mgr.protector())?;
        let _guard = self
            .identity_mu
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let prev_active = {
            let cur = mgr.active_identity_id();
            if !cur.is_empty() {
                cur
            } else {
                let (resolved, path) = mgr.resolve_active();
                if path.exists() {
                    resolved
                } else {
                    String::new()
                }
            }
        };
        let base_name = src
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("imported.json");
        let adopted_id = mgr.adopt_imported_identity(loaded, base_name)?;
        if let Err(err) = self.update_settings(|s| {
            s.active_identity = adopted_id.clone();
        }) {
            mgr.set_active_identity_id(prev_active);
            return Err(err);
        }
        self.bump_identity_generation();
        Ok(adopted_id)
    }

    // --- Meta & Misc (`client/meta.go`, `client/misc.go`) ---

    /// Exports all `.log` files in the config/log directory into a standard
    /// PKZIP archive at `dest` (`ExportLogs` / `exportLogsTo`).
    pub fn export_logs_to(&self, dest: &Path) -> Result<(), String> {
        let dir = self.config_dir()?;
        export_logs_from_dir(&dir, dest)
    }

    /// Toggles the debug-console frame tee on the active tab (`SetDebugFrames`).
    pub fn set_debug_frames(&self, on: bool) {
        if let Some(cm) = self.cm_load() {
            cm.set_debug_frames(on);
        }
    }

    /// Appends a timestamped crash record to `crash.log` (`guardCrash` disk half).
    pub fn record_crash_log(&self, context: &str, message: &str) -> Result<(), String> {
        write_crash_log(&self.config_dir()?, context, message)
    }

    /// Reads the tail (up to 4000 bytes) of `crash.log` and removes it so it is
    /// reported once (`LastCrash`).
    #[must_use]
    pub fn last_crash(&self) -> String {
        let Ok(dir) = self.config_dir() else {
            return String::new();
        };
        let Ok(root) = Dir::open_ambient_dir(&dir, ambient_authority()) else {
            return String::new();
        };
        let Ok(raw) = root.read(CRASH_LOG_NAME) else {
            return String::new();
        };
        if raw.is_empty() {
            return String::new();
        }
        let _ = root.remove_file(CRASH_LOG_NAME);
        let tail = if raw.len() > MAX_CRASH_TAIL_BYTES {
            &raw[raw.len() - MAX_CRASH_TAIL_BYTES..]
        } else {
            &raw[..]
        };
        String::from_utf8_lossy(tail).into_owned()
    }

    /// Returns bundled release notes if the client version changed since
    /// `last_seen_version` (and updates the marker) (`WhatsNew`).
    #[must_use]
    pub fn whats_new(&self) -> String {
        self.whats_new_for_version(&noxa_version::short())
    }

    /// Version-injectable [`Self::whats_new`] for deterministic testing.
    #[must_use]
    pub fn whats_new_for_version(&self, current: &str) -> String {
        if self.get_settings().last_seen_version == current {
            return String::new();
        }
        let _ = self.update_settings(|s| {
            s.last_seen_version = current.to_owned();
        });
        WHATS_NEW_NOTES_0_4.to_owned()
    }

    /// Appends one escaped, bounded line to `chat.log` (`LogChat`).
    pub fn log_chat(&self, line: &str) {
        let Ok(dir) = self.config_dir() else {
            return;
        };
        let fmt = format_description!("[year]-[month]-[day] [hour]:[minute]:[second]");
        let ts = OffsetDateTime::now_utc()
            .format(&fmt)
            .unwrap_or_else(|_| "1970-01-01 00:00:00".to_owned());
        let record = format!("[{ts}] {}\n", escape_log_record(&clamp_log_line(line)));
        self.daily_logs.append(&dir, "chat.log", &record);
    }

    /// Opens the config/log directory via desktop hooks (`OpenLogFolder`).
    pub fn open_log_folder(&self) -> Result<(), String> {
        let dir = self.config_dir()?;
        self.desktop_hooks.open_local_folder(&dir)
    }
}

async fn get_client_info_on(
    cm: &ConnManager,
    client_id: &str,
) -> Result<ClientInfoResponse, String> {
    let frame = cm
        .request(
            MSG_CLIENT_INFO_QUERY,
            MSG_CLIENT_INFO_RESPONSE,
            &ClientInfoQuery {
                client_id: client_id.to_owned(),
            },
            Duration::from_secs(5),
        )
        .await
        .map_err(|e| e.to_string())?;
    decode::<ClientInfoResponse>(Some(&frame)).map_err(|e| e.to_string())
}

// --- Pure Helpers (`app.go`, `meta.go`, `misc.go`) ---------------------------

/// Computes the advisory clock-skew warning when `now` is more than
/// [`CERTIFICATE_CLOCK_SKEW_TOLERANCE`] outside `[not_before, not_after]`
/// (`certificateClockWarning` in `client/app.go`).
#[must_use]
pub fn certificate_clock_warning(
    now: SystemTime,
    not_before: SystemTime,
    not_after: SystemTime,
) -> String {
    const TRUST_CONTEXT: &str =
        "noXa connected using fingerprint pinning; certificate dates did not decide trust. ";
    if not_after <= not_before {
        return format!(
            "{TRUST_CONTEXT}The server certificate has an invalid validity window; \
             certificate-validity checks are unreliable"
        );
    }
    if let Some(early_bound) = not_before.checked_sub(CERTIFICATE_CLOCK_SKEW_TOLERANCE)
        && now < early_bound
    {
        return format!(
            "{TRUST_CONTEXT}The local system clock may be inaccurate, or the server certificate dates may be unusual: \
             certificate validity starts at {}; check date, time, and time zone before relying on certificate validity",
            format_rfc3339_utc(not_before)
        );
    }
    if let Some(late_bound) = not_after.checked_add(CERTIFICATE_CLOCK_SKEW_TOLERANCE)
        && now > late_bound
    {
        return format!(
            "{TRUST_CONTEXT}The local system clock may be inaccurate, or the server certificate may be expired: \
             certificate validity ended at {}; check date, time, and time zone before relying on certificate validity",
            format_rfc3339_utc(not_after)
        );
    }
    String::new()
}

fn format_rfc3339_utc(st: SystemTime) -> String {
    let dt = system_time_to_utc(st);
    let fmt = format_description!("[year]-[month]-[day]T[hour]:[minute]:[second]Z");
    dt.format(&fmt)
        .unwrap_or_else(|_| "1970-01-01T00:00:00Z".to_owned())
}

fn format_system_time_local_like(st: SystemTime) -> Option<String> {
    let dt = system_time_to_utc(st);
    let fmt = format_description!("[year]-[month]-[day] [hour]:[minute]:[second]");
    dt.format(&fmt).ok()
}

fn system_time_to_utc(st: SystemTime) -> OffsetDateTime {
    match st.duration_since(UNIX_EPOCH) {
        Ok(d) => OffsetDateTime::from_unix_timestamp(d.as_secs() as i64)
            .unwrap_or(OffsetDateTime::UNIX_EPOCH),
        Err(err) => OffsetDateTime::from_unix_timestamp(-(err.duration().as_secs() as i64))
            .unwrap_or(OffsetDateTime::UNIX_EPOCH),
    }
}

/// Cuts an oversized chat log line on a UTF-8 char boundary at
/// [`MAX_CHAT_LOG_LINE`] and appends `" [truncated]"` (`clampLogLine`).
#[must_use]
pub fn clamp_log_line(line: &str) -> String {
    if line.len() <= MAX_CHAT_LOG_LINE {
        return line.to_owned();
    }
    let mut cut = MAX_CHAT_LOG_LINE;
    while cut > 0 && !line.is_char_boundary(cut) {
        cut -= 1;
    }
    format!("{} [truncated]", &line[..cut])
}

/// Escapes backslashes, newlines, tabs, control characters, and Unicode line
/// separators (`U+2028`, `U+2029`) so one remote message always stays on one
/// physical log line (`escapeLogRecord` in `client/misc.go`).
#[must_use]
pub fn escape_log_record(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() || c == '\u{2028}' || c == '\u{2029}' => {
                use std::fmt::Write as _;
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out
}

// --- Pure-Rust PKZIP (STORE mode) Log Exporter (`client/meta.go`) ------------

/// Packs all `.log` files from `log_dir` (confined with `cap-std::fs::Dir`)
/// into a standard PKZIP archive at `dest` (`exportLogsTo`).
pub fn export_logs_from_dir(log_dir: &Path, dest: &Path) -> Result<(), String> {
    let root = Dir::open_ambient_dir(log_dir, ambient_authority()).map_err(|e| e.to_string())?;
    let mut entries: Vec<(String, Vec<u8>)> = Vec::new();
    for entry_res in root
        .entries()
        .map_err(|e| format!("list log directory: {e}"))?
    {
        let entry = entry_res.map_err(|e| format!("list log directory: {e}"))?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let meta = match root.symlink_metadata(&name) {
            Ok(m) => m,
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            Err(err) => return Err(format!("read log {name:?}: {err}")),
        };
        if meta.is_symlink() || !meta.is_file() || !name.ends_with(".log") {
            continue;
        }
        let raw = match root.read(&name) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            Err(err) => return Err(format!("read log {name:?}: {err}")),
        };
        entries.push((name, raw));
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0));

    let mut archive = Vec::new();
    write_zip_store(&mut archive, &entries).map_err(|e| e.to_string())?;
    write_private_file_atomic(dest, &archive).map_err(|e| e.to_string())
}

/// Writes a valid PKZIP STORE-mode archive with standard IEEE CRC-32 checksums.
pub fn write_zip_store<W: io::Write>(out: &mut W, entries: &[(String, Vec<u8>)]) -> io::Result<()> {
    struct CentralDirEntry {
        name: Vec<u8>,
        crc32: u32,
        size: u32,
        local_offset: u32,
    }
    let mut central = Vec::with_capacity(entries.len());
    let mut offset: u32 = 0;

    for (name, data) in entries {
        let name_bytes = name.as_bytes();
        let name_len = u16::try_from(name_bytes.len())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "zip entry name too long"))?;
        let size = u32::try_from(data.len())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "zip entry exceeds 4 GiB"))?;
        let crc = crc32_ieee(data);
        let local_offset = offset;

        // Local file header (30 bytes + name)
        out.write_all(&0x0403_4b50_u32.to_le_bytes())?; // signature
        out.write_all(&20_u16.to_le_bytes())?; // version needed (2.0)
        out.write_all(&0x0800_u16.to_le_bytes())?; // UTF-8 flag
        out.write_all(&0_u16.to_le_bytes())?; // method: STORE
        out.write_all(&0_u16.to_le_bytes())?; // mod time
        out.write_all(&0_u16.to_le_bytes())?; // mod date
        out.write_all(&crc.to_le_bytes())?;
        out.write_all(&size.to_le_bytes())?; // compressed size
        out.write_all(&size.to_le_bytes())?; // uncompressed size
        out.write_all(&name_len.to_le_bytes())?;
        out.write_all(&0_u16.to_le_bytes())?; // extra len
        out.write_all(name_bytes)?;
        out.write_all(data)?;

        offset = offset
            .checked_add(30)
            .and_then(|v| v.checked_add(u32::from(name_len)))
            .and_then(|v| v.checked_add(size))
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "zip archive overflow"))?;

        central.push(CentralDirEntry {
            name: name_bytes.to_vec(),
            crc32: crc,
            size,
            local_offset,
        });
    }

    let cd_offset = offset;
    let mut cd_size: u32 = 0;
    for entry in &central {
        let name_len = entry.name.len() as u16;
        // Central directory header (46 bytes + name)
        out.write_all(&0x0201_4b50_u32.to_le_bytes())?; // signature
        out.write_all(&20_u16.to_le_bytes())?; // version made by
        out.write_all(&20_u16.to_le_bytes())?; // version needed
        out.write_all(&0x0800_u16.to_le_bytes())?; // UTF-8 flag
        out.write_all(&0_u16.to_le_bytes())?; // method: STORE
        out.write_all(&0_u16.to_le_bytes())?; // mod time
        out.write_all(&0_u16.to_le_bytes())?; // mod date
        out.write_all(&entry.crc32.to_le_bytes())?;
        out.write_all(&entry.size.to_le_bytes())?;
        out.write_all(&entry.size.to_le_bytes())?;
        out.write_all(&name_len.to_le_bytes())?;
        out.write_all(&0_u16.to_le_bytes())?; // extra len
        out.write_all(&0_u16.to_le_bytes())?; // comment len
        out.write_all(&0_u16.to_le_bytes())?; // disk start
        out.write_all(&0_u16.to_le_bytes())?; // internal attrs
        out.write_all(&0_u32.to_le_bytes())?; // external attrs
        out.write_all(&entry.local_offset.to_le_bytes())?;
        out.write_all(&entry.name)?;
        cd_size = cd_size
            .checked_add(46)
            .and_then(|v| v.checked_add(u32::from(name_len)))
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "zip cd overflow"))?;
    }

    let count = u16::try_from(central.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "too many zip entries"))?;
    // End of central directory record (22 bytes)
    out.write_all(&0x0605_4b50_u32.to_le_bytes())?;
    out.write_all(&0_u16.to_le_bytes())?; // disk number
    out.write_all(&0_u16.to_le_bytes())?; // cd start disk
    out.write_all(&count.to_le_bytes())?;
    out.write_all(&count.to_le_bytes())?;
    out.write_all(&cd_size.to_le_bytes())?;
    out.write_all(&cd_offset.to_le_bytes())?;
    out.write_all(&0_u16.to_le_bytes())?; // comment len
    Ok(())
}

fn crc32_ieee(bytes: &[u8]) -> u32 {
    let mut crc: u32 = 0xffff_ffff;
    for &b in bytes {
        crc ^= u32::from(b);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xedb8_8320 & mask);
        }
    }
    !crc
}

// --- Public Re-exports -------------------------------------------------------

pub use admin_roles::{set_role_channel_icon_on, validate_channel_invite_result};
pub use assets::{
    MAX_CHUNKED_ASSET, apply_avatar_override_on, asset_acknowledged_on, avatar_set_acknowledged_on,
    channel_icon_get_on, channel_icon_set_on, fetch_chunked, get_avatar_on, mutate_asset_on,
    server_banner_get_on, server_icon_get_on,
};
pub use chat::{
    CHAT_EXPORT_DEFAULT_MAX, CHAT_SEARCH_DEFAULT_MAX, CHAT_SEARCH_PAGE, ChatScanProgress,
    ChatSearchResult, ERR_DEVICE_UNCONFIRMED, EXPORT_ARGON_MEMORY_KIB, EXPORT_ARGON_THREADS,
    EXPORT_ARGON_TIME, EXPORT_MAGIC, EXPORT_SALT_LEN, chat_history_request, chat_history_with,
    chat_scan_with, install_page_keys, open_chat_entry, open_export, seal_export,
    send_chat_acknowledged_on, text_export_path, valid_operation_id, write_chat_mutation,
    write_text_export,
};
pub use chat_attachments::{
    ATTACHMENT_META_VERSION, AttachmentLocation, AttachmentMeta, ERR_ATTACHMENT_CONTENT_MISMATCH,
    ERR_CHAT_ATTACHMENT_DESTINATION_EXISTS, ERR_CHAT_ATTACHMENT_PREVIEW_TOO_LARGE,
    MAX_ATTACHMENT_META_DURATION, MAX_ATTACHMENT_META_SEGMENT, MAX_ATTACHMENT_META_SIZE,
    MAX_CHAT_ATTACHMENT_BYTES, MAX_INLINE_ATTACHMENT_BASE64_BYTES, UPLOAD_STAGE_PREFIX,
    UploadStage, attachment_storage_name, chat_attachment_destination,
    chat_attachment_link_unsupported, format_file_ref, inline_chat_attachment,
    is_content_derived_storage_name, max_sealed_chat_attachment_bytes, parse_attachment_meta,
    parse_file_ref, parse_file_ref_parts, safe_attachment_filename, safe_display_name,
    split_file_ref, stage_upload_error, upload_chat_attachment_using, upload_error_stage,
    verify_attachment_storage_name, write_chat_attachment_atomically,
    write_chat_attachment_exclusive,
};
pub use chat_tools::{
    CHAT_TAB_LAYOUT_MAX_BYTES, ChatOutboxEntry, ChatOutboxRequest, ChatOutboxResult,
    ChatOutboxStore, ChatTabLayout, HistorySearchFilter, HistorySearchPage,
    MAX_SAVED_MESSAGE_REFERENCES, MAX_SAVED_MESSAGES_BYTES, OUTBOX_MAX_BYTES, OUTBOX_REGULAR_CAP,
    OUTBOX_STAY_QUEUED, OUTBOX_UNCERTAIN_CAP, SavedMessageReference, SavedMessageRequest,
    SavedMessageResult, valid_chat_tab_key, valid_outbox_message,
};
pub use contact_trust::ContactVerification;
pub use conversations::{
    CONVERSATION_ATTACHMENT_ROOT, ConversationPlaintext, MAX_CONVERSATION_TEXT_BYTES,
    conversation_attachment_location, conversation_request_on, open_conversation,
    trusted_historical_conversation_sender,
};
pub use files::{
    DefaultFtDialer, DownloadDestination, ERR_FILE_DIGEST_MISMATCH, ERR_FILE_TRANSFER_REJECTED,
    ERR_NATIVE_FILE_SELECTION, ERR_TRANSFER_CANCELED, FILE_GRANT_LIFETIME,
    FILE_TRANSFER_DIAL_TIMEOUT, FILE_TRANSFER_IDLE_TIMEOUT, FT_CHUNK, FT_DIGEST, FT_INIT,
    FT_STATUS, FileGrant, FileGrantStore, FileTransferError, FileUploadSource, FtDialer,
    FtEndpoint, FtProgress, MAX_FILE_GRANTS, MAX_LEGACY_TRANSFER_BYTES, UPLOAD_RESUME_RETRIES,
    UploadRequest, UploadSource, canonical_file_path, default_upload_retry_delay,
    ft_download_approved, ft_download_stream, ft_emit, ft_get_bytes_in_folder_with_limit,
    ft_put_bytes_in_folder, init_upload_on, mark_downloaded, mutate_file_on, pinned_ft_tls_config,
    resolve_ft_target, sha256_of_source, upload_with_resume,
};
pub use previews::{
    LINK_PREVIEW_TIMEOUT, MAX_PREVIEW_THUMBNAIL_BYTES, PREVIEW_THUMBNAIL_PREFIX,
    VideoPortalPreview, XPostPreview, YouTubePreview, sanitize_preview_thumbnail,
};
pub use social_polls::{
    poke_on, server_info_on, set_status_on, validate_poll_state, validate_webhook_result,
};
pub use tabs::{
    ConnectTabResult, ERR_SERVER_TAB_CHANGED, ERR_TAB_CLOSED_WHILE_CONNECTING, JOURNAL_BYTE_CAP,
    JOURNAL_CAP, JournalEntry, RECENT_TRANSFER_COUNT, TabInfo, TabShutdownHint, contains_mention,
    remember_reconnect_channel, shutdown_hint, tab_reconnect_suppressed, trim_journal,
};
