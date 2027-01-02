//! Foundational client core (Phase 7 Wave 7A — port of `client/` core data,
//! identity, TOFU pins, settings & migration, credential storage, bookmark
//! export, and security helpers).

pub mod bookmark_export;
pub mod config_migration;
pub mod fs_util;
pub mod identity;
pub mod identity_local_data;
pub mod keyprotect;
pub mod login_passwords;
pub mod notices;
pub mod ratchet;
pub mod security;
pub mod settings;
pub mod tofu;

pub use bookmark_export::{
    BookmarkExportOutcome, BookmarkExporter, DEFAULT_BOOKMARK_EXPORT_FILENAME,
    MAX_BOOKMARK_EXPORT_BYTES, is_credential_key, prepare_bookmark_export, save_bookmark_export,
    strip_credential_fields,
};
pub use config_migration::migrate_legacy_config;
pub use fs_util::{open_parent_root, user_config_dir, write_private_file_atomic};
pub use identity::{
    DEFAULT_IDENTITY_ID, DPAPI_PREFIX, IDENTITY_EXPORT_MAGIC, IDENTITY_EXPORT_SALT_LEN, Identity,
    IdentityEntry, IdentityLevelResult, IdentityManager, PROTECTION_DPAPI, decode_identity,
    entry_for, export_identity_encrypted_to, export_identity_to, identity_file_location,
    identity_id_from_name, identity_ids, improve_security_level, load_identity_at_strict,
    load_or_create_identity_at, migrate_legacy_identity, migrate_legacy_identity_checked,
    open_identity_backup, read_identity_at, resolve_active_in, save_identity_with_protection,
    seal_identity_backup, security_level, security_level_of, stamp_identity_exported,
    validate_identity_id, write_identity_at,
};
pub use identity_local_data::{
    CHAT_TAB_LAYOUT_LABEL, DeletionFence, DiscoveredTomb, ERR_IDENTITY_DELETED,
    IDENTITY_LOCAL_BASE_NAME, IDENTITY_LOCAL_MANIFEST, LOCAL_KIND_CONTACT_PIN,
    LOCAL_KIND_DM_HISTORY, LOCAL_KIND_OUTBOX, LOCAL_KIND_SAVED, LOCAL_KIND_TAB_LAYOUT, LocalTomb,
    LocalTombEntry, LocalTombManifest, RATCHET_CONFLICT, RATCHET_ERASING, RATCHET_TOMBSTONE,
    ServerScope, TombstoneError, chat_tab_layout_name, collect_server_scopes, dm_pin_owner_tag,
    dm_pin_path_for, erase_committed_tombstone, erasing_name, finish_identity_local_deletion,
    live_ratchet_keys, local_server_owner, local_server_scope, local_tombs, owned_dm_pins,
    ratchet_store_key, read_local_tomb, restore_local_tomb, split_ratchet_tombstone,
    sweep_identity_local_tombs, tombstone_identity_local_data,
};
pub use keyprotect::{KeyProtectError, KeyProtector, NoopKeyProtector, default_key_protector};
pub use login_passwords::{
    LoginCredentialManager, LoginPasswordStatus, LoginPasswordStore, LoginPasswords, LoginRequest,
    PreparedLogin, login_password_key,
};
pub use settings::{
    AUTO_AWAY_SENTINEL, Bookmark, ChannelOverride, Contact, DEFAULT_AUTO_AWAY_MESSAGE,
    HotkeyProfile, MAX_AUTO_AWAY_MESSAGE_BYTES, NotifyChannels, RecentServer, SETTINGS_VERSION,
    Settings, SettingsStore, SharedSource, bounded_emoji_list, clamp_setting, decode_settings_json,
    default_event_sounds, default_settings, format_auto_away_message, is_in_dnd_quiet_hours,
    load_settings_at, merge_go_owned, merge_settings_edit, migrate_event_sound_splits,
    migrate_settings, normalize_overlay_colors, normalize_overlay_style, normalize_panel_width,
    normalize_settings, overlay_blue_color, parse_hhmm_minutes, save_settings_at,
    save_settings_at_with_rename, settings_path, sort_bookmarks, valid_overlay_color,
    validate_camera_background, validate_settings,
};
pub use tofu::{
    KnownServers, TofuError, TrustStatus, decode_known_servers, known_servers_path,
    normalize_fingerprint, normalize_server_addr, secure_equal_fold,
};

pub mod e2ee;
pub use e2ee::{
    CallMediaStateCache, ContactIdentityChange, DeviceEventView, DeviceLinkKeys, DeviceLinkState,
    DeviceLinkView, DeviceRevokedEvent, DeviceView, DmChange, DmChangedEvent, DmDeviceCache,
    DmDisappearState, DmEntry, DmExpiredMessage, DmExpiry, DmHistoryContext, DmHistoryContextGuard,
    DmHistoryHost, DmHistoryStore, DmIdentityPin, DmLog, DmPeer, DmPendingChanges, DmSearchResult,
    DmTrustStore, DmTrustedDevice, E2eeConnectionState, E2eeController, E2eeDiagnostics,
    E2eeTransport, E2eeTransportError, HistoryChunkEnv, HistoryCopyProgress, LegacyDmReplay,
    MediaControlScope, MediaE2eeStatus, MediaKeyDiag, MediaKeyEvent, MediaKeyFailureLimiter,
    MediaKeyRequest, MediaKeyResult, MediaRosterEntry, OwnDeviceRevocations, OwnRevocationsStore,
    PeerConfirmationRegistry, PeerKeyLookup, PubKeyCache, RequestFailure, RevocationNoticeTracker,
    ScopeKeyStore, SignedRevocationPin, SignedRevocationRecord, SignedRevocationsStore,
};

pub mod runtime;
pub use noxa_connectionbenchmark::{BenchmarkResult, Timing as BenchmarkTiming};
pub use runtime::{
    AsyncStream, BoxFuture, CallPeerKeyResolver, CertificateValiditySnapshot, ChallengeSigner,
    ConnCapabilities, ConnConfig, ConnError, ConnManager, ConnectCredentials,
    ConnectionBenchmarkManager, ConnectionBenchmarkRunner, ConnectionBenchmarkStatus,
    DefaultBenchmarkRunner, DialedStream, ERR_CONNECTION_BENCHMARK_E2EE_RUNTIME, EventSink,
    FrameReadErr, FrameSummary, HandoverBeginFn, LobbyPrivacyPrefFn, MediaRoster, NoopQuicDialer,
    OutboxServerBinding, PinnedDialResult, PositionalInput, PrivateCallDescription, QuicDialer,
    QuicDisabledFn, SaveDiagnosticOutcome, SecuritySnapshot, SessionInfo, SessionSnapshot,
    StreamDiagnosticExporter, TofuHandshakeState, TransferTargetSnapshot, TransportKind,
};

pub mod app;
pub use app::{
    App, AppConfig, AttachmentLocation, AttachmentMeta, ChatAttachmentFetchFn, ChatOutboxEntry,
    ChatOutboxRequest, ChatOutboxResult, ChatOutboxStore, ChatScanProgress, ChatSearchResult,
    ChatTabLayout, ConnectTabResult, ConversationPlaintext, DefaultFtDialer, DesktopHooks,
    DownloadDestination, E2eeAppHook, FileGrant, FileGrantStore, FileTransferError,
    FileUploadSource, FtDialer, FtEndpoint, FtProgress, HistorySearchFilter, HistorySearchPage,
    IdentityInfo, JournalEntry, NoopDesktopHooks, RatchetAppHook, SavedMessageReference,
    SavedMessageRequest, SavedMessageResult, TabInfo, TabShutdownHint, UploadRequest, UploadSource,
    UploadStage, VideoPortalPreview, XPostPreview, YouTubePreview,
};

pub mod desktop;
pub use desktop::{
    AudioFramer, AudioMode, AudioPacket, BalloonBackend, BalloonNotifier, CaptureBoost,
    CaptureConfig, CaptureError, CaptureStats, CapturedFrame, CpuSampler, CpuTimeBackend,
    DeepLinkInbox, DesktopIntegrationBackend, DisplayCapturePower, DisplayCapturePowerBackend,
    EncoderCandidate, EncoderInfo, FileSingleInstanceLock, GamingOverlayBackend,
    GamingOverlayController, GamingOverlayMonitor, GamingOverlayPeek, GamingOverlaySnapshot,
    GamingOverlaySpeaker, GamingOverlayWindow, HotkeyBackend, HotkeyBinding, HotkeyEvent,
    HotkeyManager, HotkeyStatus, LaunchState, MotwBackend, MotwPathError, MultiSliceTracker,
    NativeAudioSession, NativeCallFanoutState, NativeCallShareRequest, NativeCaptureBackend,
    NativeCaptureSession, NativeFrameDiag, NativeKeyOp, NativeMediaKeyring, NativeQualityLevel,
    NativeSample, NativeSenderStats, NativeShareEventData, NativeShareKeyStore, NativeShareRequest,
    NativeShareSessionState, NativeShareSnapshot, NativeShareStatus, NativeShareUpdate,
    NativeStallState, NativeStudioScene, NativeToastActivation, NativeToastManager,
    NativeToastRequest, NativeToastState, OpenFolderBackend, OverlayImage, OverlayLabelRasterizer,
    OverlayPresence, OverlayRenderer, OverlayScene, OverlaySurfaceBackend, PassiveChordState,
    PowerTransitionTracker, PriorityBoostBackend, RgbaSurface, SecondInstanceData,
    SenderTraceBackend, SilentBalloonData, StartupMode, StartupPlan, StartupRequest, SystemTimes,
    TaskbarBackend, TaskbarOverlayQueue, TaskbarOverlayState, ToastBackend, TrayBackend,
    TrayController, TrayIconCache, TrayIconKey, TrayIconState, TrayMenuState, TrayPresentation,
    TrayStatus, WinToast, WinToastAppData, WinToastError, WinToastRegistrationPlan,
    WinToastUserData, WindowCandidate, WindowControlBackend, WindowLaunchOptions,
    embedded_brand_logo_rgba,
};
