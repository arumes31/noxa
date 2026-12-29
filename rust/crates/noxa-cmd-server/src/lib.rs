#![forbid(unsafe_code)]

//! Main runnable noXa server binary and composition helpers (port of `cmd/server/`).
//!
//! Composes `noxa-server` (Waves 6A–6E-1: core hub, `ChatContentExtension`,
//! `FilesAssetsExtension`, `MediaExtension`, and `RolesAdminExtension`) with
//! PostgreSQL storage, roles-v1 authorization, WebRTC SFU, managed TURN,
//! file transfers, health/readiness/metrics/diagnostics HTTP, event bus,
//! ServerQuery, gRPC, mobile web PWA listener, retention, and graceful
//! shutdown.

pub mod adapters;
pub mod cli;
pub mod echo;
pub mod lifecycle;
pub mod managed_turn;
pub mod query_roles;
pub mod readiness;
pub mod run;

pub use cli::{dispatch_cli, has_flag, reset_chat_keys, reset_chat_keys_with_io, rewrap_chat_keys};
pub use echo::{EchoChannelStore, ensure_echo_channel};
pub use lifecycle::{
    SHUTDOWN_REMINDERS, ServiceExit, audit_partition_warner, ice_servers_provider,
    join_shutdown_error, mark_channel_icons, recorder_config, register_event_bus_metrics,
    register_pprof_endpoints, run_shutdown_grace, start_service, unexpected_service_exit,
};
pub use managed_turn::{
    discover_local_ipv4_addrs, managed_turn_config, managed_turn_config_with_addrs,
};
pub use query_roles::QueryBackend;
pub use readiness::{
    CachedProbe, READINESS_RETRY_DELAY, ReadinessCheckFn, ReadinessComponent, ReadinessError,
    ReadinessObserver, STORAGE_PROBE_TTL, new_readiness_checker, retry_once,
};
pub use run::{monitor_role_process_lease, normalize_listen_addr, run};
