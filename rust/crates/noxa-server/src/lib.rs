//! Core foundation of `noxa-server` (Phase 6 Wave 6A — port of `internal/server/`
//! Part 1 of 5):
//! - Hub, dependencies, cancellable concurrency primitives & verified secrets cache
//! - Control TCP + TLS 1.3 (`aws-lc-rs`, zero `ring`) & external stream transport
//! - UDP ping/pong probe listener & per-IP token-bucket rate limiter
//! - Anti-raid ingress shield & proof-of-work pre-auth gate
//! - Pre-authentication admission caps (RAII permits) & per-session request budgets
//! - Authentication handshakes, sessions, resumption & update handover
//! - Presence status, pokes, reconnect/update grace & channel subscriptions
//! - Runtime server configuration, overview snapshots, ban listing, display/spoken
//!   names & scheduled shutdown / terminal events
//! - Modular frame dispatcher with [`ExtensionDispatcher`] hooks for Waves 6B–6E.

pub mod auth_handlers;
pub mod budget;
pub mod client_minimum;
pub mod config_overview;
pub mod deps;
pub mod dispatch;
pub mod hub;
pub mod presence;
pub mod session_resume;
pub mod shield;
pub mod subscriptions;
pub mod sync_utils;
pub mod transport;
pub mod udp;

pub use auth_handlers::{
    AUTH_CHALLENGE_TTL, AuthIdentity, INTEGRATION_ONLY_REASON, dedupe_nickname_against,
    new_guest_unique_id,
};
pub use budget::{
    DEFAULT_GUEST_SESSIONS_PER_ADDRESS, MAX_PREAUTH_AUTH_REQUESTS, MAX_PREAUTH_CONNECTIONS,
    MAX_PREAUTH_PER_IP, PREAUTH_FRAME_LIMIT, PreauthAdmission, PreauthPermit, SessionRequestBudget,
};
pub use client_minimum::{bound_login_rejection, bound_login_rejection_for};
pub use config_overview::{
    EVENT_NICKNAME_CHANGED, EVENT_SHUTDOWN_SCHEDULED, SPEECH_SYNTHESIS_BURST,
    SPEECH_SYNTHESIS_WINDOW, TERMINAL_EVENT_TIMEOUT, ban_value_for, load_persisted_server_config,
    shutdown_seconds,
};
pub use deps::{
    AuditStore, AuthBackend, AuthServiceBackend, AuthorityHandle, BackendError, BanAdminStore,
    ChannelBackend, ChannelManagerBackend, ChatKeySealer, Deps, DeviceProofHook, EventBusHook,
    ExtensionDispatcher, FileTransferBackend, IceServersFn, ObserveSnapshotFn, PgStoreBackend,
    RecorderServiceBackend, RecordingBackend, RoleAuthorityBackend, RulesBackend, ScopeKeyStore,
    ServerSettingsStore, SpeechNamesBackend, SpeechNamesServiceBackend, StaticRoleAuthority,
    TrafficHistoryBackend, TrafficRecorderBackend, VerifyServerPasswordFn, VoiceBackend,
    WebRtcVoiceBackend,
};
pub use dispatch::allowed_while_rules_pending;
pub use hub::{
    COMMITTED_REPLY_TIMEOUT, Client, ClientStats, DispatchError, ERR_CODE_CONFLICT,
    ERR_CODE_MALFORMED, ERR_CODE_NOT_AUTHENTICATED, ERR_CODE_NOT_FOUND, ERR_CODE_PERMISSION_DENIED,
    ERR_CODE_UNAVAILABLE, ERR_CODE_UNKNOWN, EVENT_ANNOUNCEMENT, EVENT_CHANNEL_CREATED,
    EVENT_CHANNEL_DELETED, EVENT_CHANNEL_UPDATED, EVENT_CHAT, EVENT_KICKED, EVENT_USER_JOINED,
    EVENT_USER_LEFT, EVENT_USER_MOVED, GLOBAL_CHAT_SCOPE, METADATA_WRITE_CEILING,
    ROLE_CHANNEL_DELIVERY, ROLE_RESYNC_DELIVERY, ROLE_RESYNC_PAYLOAD, ROLE_WRITE_CEILING, Server,
    TcpServer, UserEvent, event_envelope, ewma_rtt, goodbye_is_update, new_client_id,
    snapshot_recovers, structural_payload, system_time_to_go,
};
pub use presence::{
    EVENT_POKE, EVENT_STATUS_CHANGED, MAX_POKE_ENTRIES, MAX_STATUS_MESSAGE, POKE_COOLDOWN,
    PRESENCE_DEPARTURE_WINDOW, PRESENCE_RECONNECT_WINDOW, PRESENCE_STALE_AFTER,
    PRESENCE_TRACKER_MAX, PRESENCE_UPDATE_WINDOW, PokeTracker, PresenceTracker,
    classify_departure_reason, is_valid_status, updating_ghost,
};
pub use session_resume::{
    DEFAULT_HANDOVER_COMMIT_WINDOW, DEFAULT_HANDOVER_STANDBY_WINDOW, EVENT_STREAM_WATCH_RESUME,
    HandoverStandby, RESUME_GRACE_WINDOW, RESUME_TAKEOVER_WAIT, RESUME_TOKEN_MAX, ResumeEntry,
    ResumeParked, ResumeStore, ResumeWatch, resume_binding,
};
pub use shield::{
    IngressShield, IngressShieldState, POW_CHALLENGE_TTL, PowState, SHIELD_OVERRIDE_NONE,
    SHIELD_OVERRIDE_OFF, SHIELD_OVERRIDE_ON, ShieldTransition, default_shield_settings,
    shield_override_label,
};
pub use subscriptions::{MAX_SUBSCRIBE_TARGETS, MAX_SUBSCRIPTIONS};
pub use sync_utils::{
    ContextMutex, ContextMutexGuard, SlidingRateLimiter, VERIFIED_SECRETS_MAX, VerifiedSecrets,
};
pub use transport::{
    ConnectionRejectedError, ExternalConnInfo, FAST_HEARTBEAT_CHECK, FAST_HEARTBEAT_STALL,
    FAST_SERVER_PING_INTERVAL, PING_WRITE_TIMEOUT, SERVER_PING_INTERVAL, build_tls13_server_config,
    dispatch_close_reason, read_frame_limit_async, write_frame_async,
};
pub use udp::{
    IpRateLimiter, MAX_IP_RATE_BUCKETS, UDP_BUCKET_IDLE_TTL, UDP_INBOUND_CAP, UDP_MTU,
    UDP_SWEEP_INTERVAL, UDP_WORKER_COUNT, UdpServer, UdpStats,
};
