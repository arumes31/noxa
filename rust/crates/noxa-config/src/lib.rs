//! Server configuration loading and validation (port of `internal/config`).

mod config;
mod download_origin;
mod duration;
mod ports;
mod turn_proxy;
mod url;
mod web;
mod yaml_loader;

pub use config::{
    Config, Error, INGRESS_SHIELD_AUTO, INGRESS_SHIELD_OFF, INGRESS_SHIELD_ON,
    IngressShieldSettings, MAX_CHANNEL_TEMP_LIFETIME_SECONDS, MAX_CHAT_KEY_ROTATE_MIN_SECS,
    MAX_CHAT_RATE_WINDOW_SECONDS, MAX_CLIENT_TIMEOUT_SECONDS, MAX_INGRESS_SHIELD_DIFFICULTY,
    MAX_SHUTDOWN_GRACE_PERIOD, MAX_TURN_CREDENTIALS_TTL, MIN_AUDIT_PARTITION_RETENTION_MONTHS,
    MIN_FILE_ORPHAN_GRACE, MIN_INGRESS_SHIELD_DIFFICULTY, RecordingConfig, WebRtcConfig,
    validate_production_database_url,
};
pub use download_origin::{parse_query_allowed_cidrs, validate_https_origin};
pub use duration::{GoDuration, parse_go_duration};
pub use ports::{
    DEFAULT_CONTROL_PORT, DEFAULT_FILE_ADDR, DEFAULT_FILE_PORT, DEFAULT_GRPC_ADDR,
    DEFAULT_GRPC_PORT, DEFAULT_HEALTH_ADDR, DEFAULT_HEALTH_PORT, DEFAULT_QUERY_ADDR,
    DEFAULT_QUERY_PORT, DEFAULT_QUERY_SSH_ADDR, DEFAULT_QUERY_SSH_PORT, DEFAULT_TCP_ADDR,
    DEFAULT_TURN_PORT, DEFAULT_TURN_RELAY_MAX, DEFAULT_TURN_RELAY_MIN, DEFAULT_TURN_TLS_PORT,
    DEFAULT_UDP_ADDR, DEFAULT_UDP_PORT,
};
pub use turn_proxy::TurnConfig;
pub use web::{DEFAULT_MAX_DEVICES_PER_ACCOUNT, DEFAULT_WEB_ADDR, WebConfig};
pub use yaml_loader::{decode_yaml, decode_yaml_with_env, load, load_from_dir_and_env};
