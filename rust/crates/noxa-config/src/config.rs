//! Core runtime configuration struct, validation, warnings, redaction, and
//! summary formatting (`internal/config/config.go`).

use std::fmt;
use std::net::{IpAddr, SocketAddr};

use ipnet::IpNet;
use noxa_gocompat_strconv::quote;

use crate::download_origin::{
    is_4in6, parse_go_atoi, parse_go_prefix, parse_proxy_cidrs, parse_query_allowed_cidrs,
    validate_https_origin,
};
use crate::duration::GoDuration;
use crate::ports::{
    DEFAULT_FILE_ADDR, DEFAULT_GRPC_ADDR, DEFAULT_HEALTH_ADDR, DEFAULT_QUERY_ADDR,
    DEFAULT_QUERY_SSH_ADDR, DEFAULT_TCP_ADDR, DEFAULT_UDP_ADDR,
};
use crate::turn_proxy::TurnConfig;
use crate::url::{GoUrl, encode_query, parse_query};
use crate::web::WebConfig;

pub const MAX_TURN_CREDENTIALS_TTL: GoDuration = GoDuration::from_hours(30 * 24);
pub const MAX_CLIENT_TIMEOUT_SECONDS: i64 = 86_400;
pub const MAX_CHAT_KEY_ROTATE_MIN_SECS: i64 = 3_600;
pub const MAX_CHANNEL_TEMP_LIFETIME_SECONDS: i64 = 365 * 86_400;
pub const MAX_CHAT_RATE_WINDOW_SECONDS: i64 = 86_400;

/// Keeps partition retention from removing audit rows the server's 180-day
/// row retention would still keep.
pub const MIN_AUDIT_PARTITION_RETENTION_MONTHS: i64 = 6;

/// Keeps the orphan sweep from racing uploads in progress.
pub const MIN_FILE_ORPHAN_GRACE: GoDuration = GoDuration::from_hours(1);

/// Ingress shield modes.
pub const INGRESS_SHIELD_OFF: &str = "off";
pub const INGRESS_SHIELD_AUTO: &str = "auto";
pub const INGRESS_SHIELD_ON: &str = "on";

/// Proof-of-work difficulty bounds in leading zero bits.
pub const MIN_INGRESS_SHIELD_DIFFICULTY: i64 = 12;
pub const MAX_INGRESS_SHIELD_DIFFICULTY: i64 = 24;

/// Bounds the pre-shutdown announcement window.
pub const MAX_SHUTDOWN_GRACE_PERIOD: GoDuration = GoDuration::from_mins(10);

const MAX_MB_FOR_I64_BYTES: i64 = i64::MAX / (1024 * 1024);

/// Error returned when loading or validating configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Error(String);

impl Error {
    pub(crate) fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Error {}

fn q(s: &str) -> String {
    quote(s.as_bytes())
}

/// Holds all runtime configuration for the noXa server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    pub server_name: String,
    pub server_password: String,
    pub allow_anonymous: bool,
    pub client_min_version: String,
    pub client_recommended_version: String,
    pub log_level: String,
    pub dev_mode: bool,
    pub tcp_addr: String,
    pub quic_enabled: bool,
    pub quic_addr: String,
    pub udp_addr: String,
    pub grpc_addr: String,
    pub health_addr: String,
    pub health_tls_enabled: bool,
    pub download_public_origin: String,
    pub health_trusted_proxies: Vec<String>,
    pub query_addr: String,
    pub query_allow_remote: bool,
    pub query_allowed_cidrs: Vec<String>,
    pub query_ssh_enabled: bool,
    pub query_ssh_addr: String,
    pub query_ssh_host_key: String,
    pub file_addr: String,
    pub file_root: String,
    pub file_max_kbps: i64,
    pub file_max_connections: i64,
    pub file_channel_quota_mb: i64,
    pub file_user_quota_mb: i64,
    pub file_max_size_mb: i64,
    pub speech_names: bool,
    pub file_quiet_hours_start: i64,
    pub file_quiet_hours_end: i64,
    pub file_orphan_cleanup: bool,
    pub file_orphan_dry_run: bool,
    pub file_orphan_grace: GoDuration,
    pub file_orphan_delete_missing_rows: bool,
    pub database_url: String,
    pub pii_key_file: String,
    pub metrics_allow_remote: bool,
    pub pprof_enabled: bool,
    pub shutdown_timeout: GoDuration,
    pub shutdown_grace_period: GoDuration,
    pub ingress_shield: String,
    pub ingress_shield_arrivals: i64,
    pub ingress_shield_distinct_ips: i64,
    pub ingress_shield_difficulty: i64,
    pub ingress_shield_hold: GoDuration,
    pub audit_partition_retention_months: i64,
    pub max_clients: i64,
    pub client_timeout_seconds: i64,
    pub default_opus_bitrate: i64,
    pub default_opus_fec: bool,
    pub default_opus_dtx: bool,
    pub default_opus_stereo: bool,
    pub video_max_bitrate: i64,
    pub video_max_width: i64,
    pub video_max_height: i64,
    pub echo_channel_enabled: bool,
    pub echo_channel_name: String,
    pub channel_temp_lifetime_seconds: i64,
    pub tls_enabled: bool,
    pub tls_dir: String,
    pub tls_cert_file: String,
    pub tls_key_file: String,
    pub removed_chat_allow_plaintext: bool,
    pub(crate) obsolete_keys: Vec<String>,
    pub chat_master_key_file: String,
    pub chat_legacy_history: String,
    pub chat_key_rotate_min_secs: i64,
    pub file_tls_enabled: bool,
    pub server_info_motd: bool,
    pub chat_max_length: i64,
    pub chat_rate_msgs: i64,
    pub chat_rate_window_seconds: i64,
    pub chat_word_filter: String,
    pub chat_link_blacklist: String,
    pub chat_link_whitelist: String,
    pub turn: TurnConfig,
    pub db_max_open_conns: i64,
    pub db_max_idle_conns: i64,
    pub db_conn_max_lifetime: GoDuration,
    pub webrtc: WebRtcConfig,
    pub udp_rate_limit_pps: i64,
    pub udp_rate_burst: i64,
    pub recording: RecordingConfig,
    pub web: WebConfig,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            server_name: "noXa".to_string(),
            server_password: String::new(),
            allow_anonymous: false,
            client_min_version: "0.0.0".to_string(),
            client_recommended_version: String::new(),
            log_level: "info".to_string(),
            dev_mode: false,
            tcp_addr: DEFAULT_TCP_ADDR.to_string(),
            quic_enabled: true,
            quic_addr: String::new(),
            udp_addr: DEFAULT_UDP_ADDR.to_string(),
            grpc_addr: DEFAULT_GRPC_ADDR.to_string(),
            health_addr: DEFAULT_HEALTH_ADDR.to_string(),
            health_tls_enabled: false,
            download_public_origin: String::new(),
            health_trusted_proxies: Vec::new(),
            query_addr: DEFAULT_QUERY_ADDR.to_string(),
            query_allow_remote: false,
            query_allowed_cidrs: Vec::new(),
            query_ssh_enabled: false,
            query_ssh_addr: DEFAULT_QUERY_SSH_ADDR.to_string(),
            query_ssh_host_key: "./data/keys/query_ssh_host.key".to_string(),
            file_addr: DEFAULT_FILE_ADDR.to_string(),
            file_root: "./data/files".to_string(),
            file_max_kbps: 0,
            file_max_connections: 128,
            file_channel_quota_mb: 0,
            file_user_quota_mb: 0,
            file_max_size_mb: 100,
            speech_names: true,
            file_quiet_hours_start: 0,
            file_quiet_hours_end: 0,
            file_orphan_cleanup: true,
            file_orphan_dry_run: false,
            file_orphan_grace: GoDuration::from_hours(24),
            file_orphan_delete_missing_rows: false,
            database_url: "postgres://noxa:noxa@localhost:5432/noxa?sslmode=disable".to_string(),
            pii_key_file: "./data/keys/pii.key".to_string(),
            metrics_allow_remote: false,
            pprof_enabled: false,
            shutdown_timeout: GoDuration::from_secs(30),
            shutdown_grace_period: GoDuration::ZERO,
            ingress_shield: INGRESS_SHIELD_OFF.to_string(),
            ingress_shield_arrivals: 30,
            ingress_shield_distinct_ips: 10,
            ingress_shield_difficulty: 18,
            ingress_shield_hold: GoDuration::from_mins(5),
            audit_partition_retention_months: 0,
            max_clients: 1024,
            client_timeout_seconds: 90,
            default_opus_bitrate: 32000,
            default_opus_fec: true,
            default_opus_dtx: false,
            default_opus_stereo: false,
            video_max_bitrate: 0,
            video_max_width: 0,
            video_max_height: 0,
            echo_channel_enabled: true,
            echo_channel_name: "Echo Test".to_string(),
            channel_temp_lifetime_seconds: 60,
            tls_enabled: true,
            tls_dir: "./data/tls".to_string(),
            tls_cert_file: String::new(),
            tls_key_file: String::new(),
            removed_chat_allow_plaintext: false,
            obsolete_keys: Vec::new(),
            chat_master_key_file: "./data/keys/chat_master.key".to_string(),
            chat_legacy_history: "encrypt".to_string(),
            chat_key_rotate_min_secs: 60,
            file_tls_enabled: true,
            server_info_motd: false,
            chat_max_length: 4096,
            chat_rate_msgs: 5,
            chat_rate_window_seconds: 3,
            chat_word_filter: String::new(),
            chat_link_blacklist: String::new(),
            chat_link_whitelist: String::new(),
            turn: TurnConfig::default(),
            db_max_open_conns: 25,
            db_max_idle_conns: 5,
            db_conn_max_lifetime: GoDuration::from_mins(30),
            webrtc: WebRtcConfig::default(),
            udp_rate_limit_pps: 200,
            udp_rate_burst: 400,
            recording: RecordingConfig::default(),
            web: WebConfig::default(),
        }
    }
}

/// Configuration for server-side stream recording via an ffmpeg subprocess.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordingConfig {
    pub enabled: bool,
    pub dir: String,
    pub ffmpeg_path: String,
    pub format: String,
    pub video_args: Vec<String>,
    pub audio_args: Vec<String>,
    pub max_concurrent: i64,
    pub max_seconds: i64,
    pub windows_acl_ready: bool,
}

impl Default for RecordingConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            dir: "recordings".to_string(),
            ffmpeg_path: "ffmpeg".to_string(),
            format: "webm".to_string(),
            video_args: vec!["-c:v".to_string(), "copy".to_string()],
            audio_args: vec!["-c:a".to_string(), "copy".to_string()],
            max_concurrent: 16,
            max_seconds: 14400,
            windows_acl_ready: false,
        }
    }
}

/// Configuration for the WebRTC engine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebRtcConfig {
    pub udp_addr: String,
    pub external_ips: Vec<String>,
    pub allowed_remote_cidrs: Vec<String>,
    pub ice_servers: Vec<String>,
    pub enable_av1: bool,
}

impl Default for WebRtcConfig {
    fn default() -> Self {
        Self {
            udp_addr: String::new(),
            external_ips: Vec::new(),
            allowed_remote_cidrs: Vec::new(),
            ice_servers: vec!["stun:stun.l.google.com:19302".to_string()],
            enable_av1: false,
        }
    }
}

/// Effective ingress shield configuration with defaults applied.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IngressShieldSettings {
    pub mode: String,
    pub arrivals: i64,
    pub distinct_ips: i64,
    pub difficulty: i64,
    pub hold: GoDuration,
}

impl Config {
    /// Returns the obsolete `redis_*` / `NOXA_REDIS_*` names detected during loading.
    pub fn obsolete_keys(&self) -> &[String] {
        &self.obsolete_keys
    }

    /// Validates configuration values using the running binary's version.
    pub fn validate(&self) -> Result<(), Error> {
        self.validate_with_server_version(&noxa_version::short())
    }

    /// Validates configuration values against an explicit `server_version`.
    pub fn validate_with_server_version(&self, server_version: &str) -> Result<(), Error> {
        let mut errs: Vec<String> = Vec::new();

        if let Err(err) = noxa_version::ClientMinimum::new(&self.client_min_version, server_version)
        {
            errs.push(err.to_string());
        }
        if let Err(err) =
            noxa_version::client_recommended(&self.client_recommended_version, server_version)
        {
            errs.push(err.to_string());
        }
        if self.server_name.trim().is_empty() {
            errs.push("server_name must not be empty".to_string());
        }
        match self.log_level.trim().to_lowercase().as_str() {
            "debug" | "info" | "warn" | "error" => {}
            _ => errs.push(format!(
                "log_level {} must be debug, info, warn, or error",
                q(&self.log_level)
            )),
        }

        let mut addresses = vec![
            ("tcp_addr", self.tcp_addr.as_str()),
            ("udp_addr", self.udp_addr.as_str()),
            ("grpc_addr", self.grpc_addr.as_str()),
            ("health_addr", self.health_addr.as_str()),
            ("query_addr", self.query_addr.as_str()),
            ("query_ssh_addr", self.query_ssh_addr.as_str()),
            ("file_addr", self.file_addr.as_str()),
        ];
        if !self.quic_addr.is_empty() {
            addresses.push(("quic_addr", self.quic_addr.as_str()));
        }
        for (name, value) in addresses {
            if let Err(err) = validate_address(name, value) {
                errs.push(err);
            }
        }
        if let Err(err) = validate_loopback_address("grpc_addr", &self.grpc_addr) {
            errs.push(format!("{err} because the gRPC listener is plaintext"));
        }
        if !is_loopback_address(&self.query_addr) && !self.query_allow_remote {
            errs.push(
                "query_addr must be loopback-only unless query_allow_remote=true; prefer query_ssh_enabled for remote administration"
                    .to_string(),
            );
        }

        if let Err(err) = validate_database_url(&self.database_url) {
            errs.push(err);
        } else if !self.dev_mode
            && let Err(err) = validate_production_database_url(&self.database_url)
        {
            errs.push(err);
        }

        if self.max_clients <= 0 || self.max_clients > 100_000 {
            errs.push(format!(
                "max_clients {} must be between 1 and 100000",
                self.max_clients
            ));
        }
        if self.client_timeout_seconds <= 0
            || self.client_timeout_seconds > MAX_CLIENT_TIMEOUT_SECONDS
        {
            errs.push(format!(
                "client_timeout_seconds {} must be between 1 and {MAX_CLIENT_TIMEOUT_SECONDS}",
                self.client_timeout_seconds
            ));
        }
        if self.channel_temp_lifetime_seconds > MAX_CHANNEL_TEMP_LIFETIME_SECONDS {
            errs.push(format!(
                "channel_temp_lifetime_seconds {} must not exceed {MAX_CHANNEL_TEMP_LIFETIME_SECONDS}",
                self.channel_temp_lifetime_seconds
            ));
        }
        let n = self.audit_partition_retention_months;
        if n != 0 && !(MIN_AUDIT_PARTITION_RETENTION_MONTHS..=1200).contains(&n) {
            errs.push(format!(
                "audit_partition_retention_months {n} must be 0 (keep everything) or between {MIN_AUDIT_PARTITION_RETENTION_MONTHS} and 1200"
            ));
        }

        match self.ingress_shield.as_str() {
            "" | INGRESS_SHIELD_OFF | INGRESS_SHIELD_AUTO | INGRESS_SHIELD_ON => {}
            _ => errs.push(format!(
                "ingress_shield {} must be off, auto or on",
                q(&self.ingress_shield)
            )),
        }
        let shield = self.ingress_shield_settings();
        if shield.arrivals < 2 || shield.arrivals > 100_000 {
            errs.push(format!(
                "ingress_shield_arrivals_per_second {} must be between 2 and 100000",
                shield.arrivals
            ));
        }
        if shield.distinct_ips < 1 || shield.distinct_ips > shield.arrivals {
            errs.push(format!(
                "ingress_shield_distinct_ips {} must be between 1 and ingress_shield_arrivals_per_second",
                shield.distinct_ips
            ));
        }
        if !(MIN_INGRESS_SHIELD_DIFFICULTY..=MAX_INGRESS_SHIELD_DIFFICULTY)
            .contains(&shield.difficulty)
        {
            errs.push(format!(
                "ingress_shield_difficulty {} must be between {MIN_INGRESS_SHIELD_DIFFICULTY} and {MAX_INGRESS_SHIELD_DIFFICULTY}",
                shield.difficulty
            ));
        }
        if shield.hold < GoDuration::MINUTE || shield.hold > GoDuration::HOUR {
            errs.push(format!(
                "ingress_shield_hold {} must be between 1m and 1h",
                shield.hold
            ));
        }
        if self.shutdown_grace_period < GoDuration::ZERO
            || self.shutdown_grace_period > MAX_SHUTDOWN_GRACE_PERIOD
        {
            errs.push(format!(
                "shutdown_grace_period {} must be between 0 and {MAX_SHUTDOWN_GRACE_PERIOD}",
                self.shutdown_grace_period
            ));
        }
        if self.shutdown_timeout <= GoDuration::ZERO {
            errs.push(format!(
                "shutdown_timeout {} must be positive",
                self.shutdown_timeout
            ));
        }
        if !(6_000..=512_000).contains(&self.default_opus_bitrate) {
            errs.push(format!(
                "default_opus_bitrate {} must be between 6000 and 512000",
                self.default_opus_bitrate
            ));
        }
        if !(0..=100_000_000).contains(&self.video_max_bitrate) {
            errs.push(format!(
                "video_max_bitrate {} must be between 0 and 100000000",
                self.video_max_bitrate
            ));
        }
        if (self.video_max_width != 0 || self.video_max_height != 0)
            && (self.video_max_width < 1
                || self.video_max_height < 1
                || self.video_max_width > 16383
                || self.video_max_height > 16383)
        {
            errs.push(
                "video_max_width and video_max_height must both be zero or between 1 and 16383"
                    .to_string(),
            );
        }

        if self.file_max_kbps < 0 {
            errs.push(format!(
                "file_max_kbps {} must not be negative",
                self.file_max_kbps
            ));
        }
        if !(1..=10_000).contains(&self.file_max_connections) {
            errs.push(format!(
                "file_max_connections {} must be between 1 and 10000",
                self.file_max_connections
            ));
        }
        if self.file_channel_quota_mb < 0 || self.file_channel_quota_mb > MAX_MB_FOR_I64_BYTES {
            errs.push(format!(
                "file_channel_quota_mb {} must fit a nonnegative byte limit",
                self.file_channel_quota_mb
            ));
        }
        if self.file_user_quota_mb < 0 || self.file_user_quota_mb > MAX_MB_FOR_I64_BYTES {
            errs.push(format!(
                "file_user_quota_mb {} must fit a nonnegative byte limit",
                self.file_user_quota_mb
            ));
        }
        if self.file_max_size_mb < 0 || self.file_max_size_mb > MAX_MB_FOR_I64_BYTES {
            errs.push(format!(
                "file_max_size_mb {} must fit a nonnegative byte limit",
                self.file_max_size_mb
            ));
        }
        if self.file_orphan_grace < MIN_FILE_ORPHAN_GRACE {
            errs.push(format!(
                "file_orphan_grace {} must be at least {MIN_FILE_ORPHAN_GRACE}",
                self.file_orphan_grace
            ));
        }
        if !(0..=23).contains(&self.file_quiet_hours_start) {
            errs.push(format!(
                "file_quiet_hours_start {} must be between 0 and 23",
                self.file_quiet_hours_start
            ));
        }
        if !(0..=23).contains(&self.file_quiet_hours_end) {
            errs.push(format!(
                "file_quiet_hours_end {} must be between 0 and 23",
                self.file_quiet_hours_end
            ));
        }
        if self.file_root.trim().is_empty() {
            errs.push("file_root must not be empty".to_string());
        }

        let cert_configured = !self.tls_cert_file.trim().is_empty();
        let key_configured = !self.tls_key_file.trim().is_empty();
        if cert_configured != key_configured {
            errs.push("tls_cert_file and tls_key_file must be set together".to_string());
        }
        if self.tls_enabled && !cert_configured && self.tls_dir.trim().is_empty() {
            errs.push(
                "tls_dir must not be empty when TLS certificate files are not configured"
                    .to_string(),
            );
        }
        if let Err(err) = parse_query_allowed_cidrs(&self.query_allowed_cidrs) {
            errs.push(err);
        }
        if self.query_ssh_enabled && self.query_ssh_host_key.trim().is_empty() {
            errs.push(
                "query_ssh_host_key must not be empty when query_ssh_enabled=true".to_string(),
            );
        }
        if !self.download_public_origin.is_empty() {
            if let Err(err) = validate_https_origin(&self.download_public_origin) {
                errs.push(err);
            }
            if !self.health_tls_enabled && self.health_trusted_proxies.is_empty() {
                errs.push(
                    "download_public_origin without native health TLS requires health_trusted_proxies for the HTTPS proxy"
                        .to_string(),
                );
            }
        }
        if parse_proxy_cidrs(&self.health_trusted_proxies).is_err() {
            errs.push(
                "health_trusted_proxies must contain canonical, specific IPv4/IPv6 CIDRs (not /0 or mapped IPv6)"
                    .to_string(),
            );
        }
        if self.health_tls_enabled && !self.tls_enabled {
            errs.push("health_tls_enabled requires tls_enabled=true".to_string());
        }
        if !self.dev_mode {
            if !self.tls_enabled {
                errs.push("tls_enabled must be true when dev_mode=false".to_string());
            }
            if !self.file_tls_enabled {
                errs.push("file_tls_enabled must be true when dev_mode=false".to_string());
            }
            if self.server_password.trim().is_empty() && !self.allow_anonymous {
                errs.push(
                    "server_password must be set when dev_mode=false; set allow_anonymous=true to run an open server deliberately"
                        .to_string(),
                );
            }
        }

        if self.chat_master_key_file.trim().is_empty() {
            errs.push("chat_master_key_file must not be empty".to_string());
        }
        if self.pii_key_file.trim().is_empty() {
            errs.push("pii_key_file must not be empty".to_string());
        }
        match self.chat_legacy_history.trim().to_lowercase().as_str() {
            "encrypt" | "purge" => {}
            _ => errs.push(format!(
                "chat_legacy_history {} must be encrypt or purge",
                q(&self.chat_legacy_history)
            )),
        }
        if !(0..=MAX_CHAT_KEY_ROTATE_MIN_SECS).contains(&self.chat_key_rotate_min_secs) {
            errs.push(format!(
                "chat_key_rotate_min_seconds {} must be between 0 and {MAX_CHAT_KEY_ROTATE_MIN_SECS}",
                self.chat_key_rotate_min_secs
            ));
        }
        if self.chat_max_length <= 0 {
            errs.push(format!(
                "chat_max_length {} must be positive",
                self.chat_max_length
            ));
        }
        if self.chat_rate_msgs <= 0 {
            errs.push(format!(
                "chat_rate_msgs {} must be positive",
                self.chat_rate_msgs
            ));
        }
        if !(1..=MAX_CHAT_RATE_WINDOW_SECONDS).contains(&self.chat_rate_window_seconds) {
            errs.push(format!(
                "chat_rate_window_seconds {} must be between 1 and {MAX_CHAT_RATE_WINDOW_SECONDS}",
                self.chat_rate_window_seconds
            ));
        }

        if self.db_max_open_conns <= 0 {
            errs.push(format!(
                "db_max_open_conns {} must be positive",
                self.db_max_open_conns
            ));
        }
        if self.db_max_idle_conns <= 0 {
            errs.push(format!(
                "db_max_idle_conns {} must be positive",
                self.db_max_idle_conns
            ));
        }
        if self.db_max_idle_conns > self.db_max_open_conns {
            errs.push(format!(
                "db_max_idle_conns {} must not exceed db_max_open_conns {}",
                self.db_max_idle_conns, self.db_max_open_conns
            ));
        }
        if self.db_conn_max_lifetime < GoDuration::ZERO {
            errs.push(format!(
                "db_conn_max_lifetime {} must not be negative",
                self.db_conn_max_lifetime
            ));
        }

        errs.extend(self.turn.validate_tls_proxy());
        if self.turn.managed {
            if self.webrtc.udp_addr.is_empty() {
                errs.push(
                    "managed TURN requires webrtc.udp_addr for the exact SFU endpoint".to_string(),
                );
            }
            if self.turn.credentials_ttl != GoDuration::HOUR {
                errs.push("managed TURN credentials_ttl must be 1h".to_string());
            }
            for uri in &self.turn.uris {
                if let Ok(parsed) = GoUrl::parse(uri)
                    && parsed.scheme.eq_ignore_ascii_case("turns")
                {
                    if self.turn.tls_proxy_listen_addr.is_empty() {
                        errs.push(
                            "managed turns: requires a configured TLS proxy backend".to_string(),
                        );
                    }
                    let qmap = parsed.query();
                    let transports = qmap.get("transport");
                    if let Some(ts) = transports
                        && (ts.len() > 1 || (ts.len() == 1 && ts[0] != "tcp"))
                    {
                        errs.push("managed turns: requires TCP transport".to_string());
                    }
                }
            }
            if !self.tls_enabled
                || !self.turn.secret.is_empty()
                || self.turn.uris.is_empty()
                || self.turn.realm.is_empty()
            {
                errs.push(
                    "managed TURN requires TLS control, realm and URIs, and excludes REST secrets"
                        .to_string(),
                );
            }
            let valid_pub_ip =
                self.turn
                    .public_ip
                    .parse::<IpAddr>()
                    .ok()
                    .is_some_and(|ip| match ip {
                        IpAddr::V4(v4) => !v4.is_unspecified(),
                        IpAddr::V6(_) => false,
                    });
            if !valid_pub_ip {
                errs.push("managed TURN requires a valid IPv4 public_ip".to_string());
            }
            if let Err(err) = validate_address("turn.listen_addr", &self.turn.listen_addr) {
                errs.push(err);
            }
            if let Ok((host, _)) = split_host_port(&self.turn.listen_addr)
                && !host.is_empty()
                && !matches!(host.parse::<IpAddr>(), Ok(IpAddr::V4(_)))
            {
                errs.push("managed TURN listen_addr must bind a literal IPv4 address".to_string());
            }
            if self.turn.relay_min_port == 0
                || self.turn.relay_min_port > self.turn.relay_max_port
                || self.turn.relay_max_port == 65535
                || self.turn.max_allocations < 1
                || self.turn.max_allocations > 100_000
                || self.turn.bytes_per_second < 65536
                || self.turn.bytes_per_second > (1 << 30)
            {
                errs.push("invalid managed TURN limits".to_string());
            }
            for address in &self.turn.allowed_peers {
                let valid_peer = address
                    .parse::<SocketAddr>()
                    .ok()
                    .is_some_and(|ap| matches!(ap, SocketAddr::V4(v4) if v4.port() != 0));
                if !valid_peer {
                    errs.push("turn.allowed_peers requires exact IPv4:port endpoints".to_string());
                }
            }
        }
        if self.turn.credentials_ttl <= GoDuration::ZERO
            || self.turn.credentials_ttl > MAX_TURN_CREDENTIALS_TTL
        {
            errs.push(format!(
                "turn.credentials_ttl {} must be positive and no greater than {MAX_TURN_CREDENTIALS_TTL}",
                self.turn.credentials_ttl
            ));
        }
        if !self.turn.secret.is_empty() && self.turn.realm.trim().is_empty() {
            errs.push("turn.realm must not be empty when turn.secret is configured".to_string());
        }
        for (i, raw_url) in self.turn.uris.iter().enumerate() {
            if let Err(err) = validate_ice_url(&format!("turn.uris[{i}]"), raw_url, true) {
                errs.push(err);
            }
        }

        if !self.webrtc.udp_addr.is_empty() {
            if let Err(err) = validate_address("webrtc.udp_addr", &self.webrtc.udp_addr) {
                errs.push(err);
            } else if let Ok((host, _)) = split_host_port(&self.webrtc.udp_addr)
                && !host.is_empty()
                && (host.contains(':') || !matches!(host.parse::<IpAddr>(), Ok(IpAddr::V4(_))))
            {
                errs.push(format!(
                    "webrtc.udp_addr must bind an IPv4 address, got {}",
                    q(host)
                ));
            }
        }
        if !self.webrtc.external_ips.is_empty() && self.webrtc.udp_addr.is_empty() {
            errs.push("webrtc.external_ips requires webrtc.udp_addr".to_string());
        }
        for raw in &self.webrtc.allowed_remote_cidrs {
            let valid = parse_go_prefix(raw).is_some_and(|p| !is_4in6(p));
            if !valid {
                errs.push(format!(
                    "webrtc.allowed_remote_cidrs contains invalid CIDR {}",
                    q(raw)
                ));
            }
        }
        for address in &self.webrtc.external_ips {
            let valid = address
                .parse::<IpAddr>()
                .ok()
                .is_some_and(|ip| matches!(ip, IpAddr::V4(v4) if !v4.is_unspecified()));
            if !valid {
                errs.push(format!(
                    "webrtc.external_ips contains invalid IPv4 address {}",
                    q(address)
                ));
            }
        }
        for (i, raw_url) in self.webrtc.ice_servers.iter().enumerate() {
            if let Err(err) = validate_ice_url(&format!("webrtc.ice_servers[{i}]"), raw_url, false)
            {
                errs.push(err);
            }
        }

        match self.recording.format.trim().to_lowercase().as_str() {
            "webm" | "mp4" => {}
            _ => errs.push(format!(
                "recording.format {} must be webm or mp4",
                q(&self.recording.format)
            )),
        }
        if self.recording.max_seconds < 0 {
            errs.push(format!(
                "recording.max_seconds {} must not be negative",
                self.recording.max_seconds
            ));
        }
        if self.recording.enabled {
            if self.recording.dir.trim().is_empty() {
                errs.push("recording.dir must not be empty when recording is enabled".to_string());
            }
            if self.recording.ffmpeg_path.trim().is_empty() {
                errs.push(
                    "recording.ffmpeg_path must not be empty when recording is enabled".to_string(),
                );
            }
            if !(1..=64).contains(&self.recording.max_concurrent) {
                errs.push(format!(
                    "recording.max_concurrent {} must be between 1 and 64",
                    self.recording.max_concurrent
                ));
            }
            if cfg!(windows) && !self.recording.windows_acl_ready {
                errs.push(
                    "recording.windows_acl_ready must be true after provisioning a restricted inheritable NTFS DACL"
                        .to_string(),
                );
            }
        }

        if self.udp_rate_limit_pps < 0 {
            errs.push(format!(
                "udp_rate_limit_pps {} must not be negative",
                self.udp_rate_limit_pps
            ));
        }
        if self.udp_rate_burst < 0 {
            errs.push(format!(
                "udp_rate_burst {} must not be negative",
                self.udp_rate_burst
            ));
        }
        if self.udp_rate_limit_pps > 0 && self.udp_rate_burst <= 0 {
            errs.push(
                "udp_rate_burst must be positive when udp_rate_limit_pps is enabled".to_string(),
            );
        }

        errs.extend(self.web.validate());

        if errs.is_empty() {
            Ok(())
        } else {
            Err(Error::new(errs.join("\n")))
        }
    }

    /// Returns security-relevant configuration choices that need operator attention.
    pub fn warnings(&self) -> Vec<String> {
        let mut warnings = Vec::new();
        if !is_loopback_address(&self.query_addr) && self.query_allow_remote {
            warnings.push(
                "query_allow_remote exposes plaintext ServerQuery; prefer ServerQuery over SSH"
                    .to_string(),
            );
        }
        if self.metrics_allow_remote {
            warnings.push(
                "metrics_allow_remote exposes operational metrics beyond loopback".to_string(),
            );
        }
        if !self.dev_mode && self.server_password.trim().is_empty() {
            warnings.push(
                "server_password is empty in production (allow_anonymous=true); any client, including anonymous guests, may join and receive TURN credentials"
                    .to_string(),
            );
        }
        if !self.tls_enabled {
            warnings.push(
                "tls_enabled=false exposes the control protocol in plaintext and leaves desktops unable to sign in with an identity key"
                    .to_string(),
            );
        }
        if !self.file_tls_enabled || !self.tls_enabled {
            warnings.push(
                "file transfers are plaintext because file TLS is not fully enabled".to_string(),
            );
        }
        if self.removed_chat_allow_plaintext {
            warnings.push(
                "chat_allow_plaintext was removed and is ignored: plaintext chat is always refused"
                    .to_string(),
            );
        }
        if !self.obsolete_keys.is_empty() {
            warnings.push(format!(
                "Redis was removed; these obsolete settings are ignored and can be deleted: {}",
                self.obsolete_keys.join(", ")
            ));
        }
        if !self.turn.secret.is_empty() && self.turn.uris.is_empty() {
            warnings.push(
                "turn.secret is configured but turn.uris is empty; TURN is disabled".to_string(),
            );
        }
        if !self.turn.managed && self.turn.secret.is_empty() && !self.turn.uris.is_empty() {
            warnings.push(
                "turn.uris is configured but turn.secret is empty; TURN is disabled".to_string(),
            );
        }
        if !self.turn.secret.is_empty() && self.turn.secret.len() < 16 {
            warnings.push(
                "turn.secret is shorter than 16 bytes; use a high-entropy coturn static-auth-secret"
                    .to_string(),
            );
        }
        if !is_loopback_address(&self.health_addr) && !self.health_tls_enabled {
            warnings.push(
                "health_addr is reachable beyond loopback over plaintext HTTP; /dl links, /events credentials and /hooks secrets are exposed, set health_tls_enabled=true or place it behind HTTPS"
                    .to_string(),
            );
        }
        warnings
    }

    /// Returns a log-safe database endpoint with credentials and sensitive query
    /// parameters removed.
    pub fn redacted_database_url(&self) -> String {
        redact_url(&self.database_url)
    }

    /// Returns a human-readable one-line startup summary without secrets.
    pub fn summary(&self) -> String {
        format!(
            "name={} dev={} level={} tcp={} udp={} grpc={} health={} query={} db={} shutdown_timeout={} max_clients={} av1={} ice_servers={}",
            q(&self.server_name),
            self.dev_mode,
            self.log_level,
            q(&self.tcp_addr),
            q(&self.udp_addr),
            q(&self.grpc_addr),
            q(&self.health_addr),
            q(&self.query_addr),
            q(&self.redacted_database_url()),
            self.shutdown_timeout,
            self.max_clients,
            self.webrtc.enable_av1,
            self.webrtc.ice_servers.len(),
        )
    }

    /// Returns validated immediate proxy networks for the health listener.
    pub fn health_proxy_networks(&self) -> Vec<IpNet> {
        parse_proxy_cidrs(&self.health_trusted_proxies).unwrap_or_default()
    }

    /// Returns the ingress shield settings with zero-value defaults applied.
    pub fn ingress_shield_settings(&self) -> IngressShieldSettings {
        let mode = if self.ingress_shield.is_empty() {
            INGRESS_SHIELD_OFF.to_string()
        } else {
            self.ingress_shield.clone()
        };
        let arrivals = if self.ingress_shield_arrivals == 0 {
            30
        } else {
            self.ingress_shield_arrivals
        };
        let distinct_ips = if self.ingress_shield_distinct_ips == 0 {
            10.min(arrivals)
        } else {
            self.ingress_shield_distinct_ips
        };
        let difficulty = if self.ingress_shield_difficulty == 0 {
            18
        } else {
            self.ingress_shield_difficulty
        };
        let hold = if self.ingress_shield_hold.is_zero() {
            GoDuration::from_mins(5)
        } else {
            self.ingress_shield_hold
        };
        IngressShieldSettings {
            mode,
            arrivals,
            distinct_ips,
            difficulty,
            hold,
        }
    }
}

pub(crate) fn validate_address(name: &str, address: &str) -> Result<(), String> {
    if address.trim() != address || address.is_empty() {
        return Err(format!(
            "{name} {} must be a non-empty host:port address without surrounding whitespace",
            q(address)
        ));
    }
    let (_, port_text) = split_host_port(address).map_err(|err| {
        format!(
            "{name} {} must be a valid host:port address: {err}",
            q(address)
        )
    })?;
    let port = parse_go_atoi(port_text);
    if !port.is_some_and(|p| (1..=65535).contains(&p)) {
        return Err(format!(
            "{name} {} must use a port between 1 and 65535",
            q(address)
        ));
    }
    Ok(())
}

fn validate_loopback_address(name: &str, address: &str) -> Result<(), String> {
    if is_loopback_address(address) {
        return Ok(());
    }
    Err(format!("{name} {} must be loopback-only", q(address)))
}

pub(crate) fn is_loopback_address(address: &str) -> bool {
    let Ok((host, _)) = split_host_port(address) else {
        return false;
    };
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    match host.parse::<IpAddr>() {
        Ok(IpAddr::V4(v4)) => v4.is_loopback(),
        Ok(IpAddr::V6(v6)) => {
            v6.is_loopback() || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback())
        }
        Err(_) => false,
    }
}

/// Exact Go `net.SplitHostPort`.
pub(crate) fn split_host_port(hostport: &str) -> Result<(&str, &str), String> {
    let Some(i) = hostport.rfind(':') else {
        return Err(format!("address {hostport}: missing port in address"));
    };
    let (host, j, k) = if hostport.starts_with('[') {
        let Some(end) = hostport.find(']') else {
            return Err(format!("address {hostport}: missing ']' in address"));
        };
        if end + 1 == hostport.len() {
            return Err(format!("address {hostport}: missing port in address"));
        }
        if end + 1 != i {
            if hostport.as_bytes()[end + 1] == b':' {
                return Err(format!("address {hostport}: too many colons in address"));
            }
            return Err(format!("address {hostport}: missing port in address"));
        }
        (&hostport[1..end], 1, end + 1)
    } else {
        let host = &hostport[..i];
        if host.contains(':') {
            return Err(format!("address {hostport}: too many colons in address"));
        }
        (host, 0, 0)
    };
    if hostport[j..].contains('[') {
        return Err(format!("address {hostport}: unexpected '[' in address"));
    }
    if hostport[k..].contains(']') {
        return Err(format!("address {hostport}: unexpected ']' in address"));
    }
    Ok((host, &hostport[i + 1..]))
}

const ERR_DATABASE_URL_INVALID: &str = "database_url is invalid (check its syntax; details are withheld because the value may contain a password)";

fn validate_database_url(raw: &str) -> Result<(), String> {
    let parsed = GoUrl::parse(raw).map_err(|_| ERR_DATABASE_URL_INVALID.to_string())?;
    if parsed.scheme != "postgres" && parsed.scheme != "postgresql" {
        return Err(format!(
            "database_url scheme {} must be postgres or postgresql",
            q(&parsed.scheme)
        ));
    }
    if parsed.host.is_empty() {
        return Err("database_url must include a host".to_string());
    }
    Ok(())
}

pub fn validate_production_database_url(raw: &str) -> Result<(), String> {
    let parsed = GoUrl::parse(raw).map_err(|_| ERR_DATABASE_URL_INVALID.to_string())?;
    if let Some((ref user, Some(ref password))) = parsed.user
        && user.eq_ignore_ascii_case("noxa")
        && password == "noxa"
    {
        return Err(
            "database_url must not use the default noxa:noxa credentials when dev_mode=false"
                .to_string(),
        );
    }
    let (query, query_err) = parse_query(&parsed.raw_query);
    if query_err.is_some() {
        return Err("database_url query is malformed".to_string());
    }
    for (key, values) in &query {
        if values.len() != 1 {
            return Err("database_url must not contain repeated query parameters".to_string());
        }
        if matches!(
            key.as_str(),
            "host" | "port" | "user" | "password" | "dbname"
        ) {
            return Err(
                "database_url connection identity must be in the URL authority/path, not query overrides"
                    .to_string(),
            );
        }
    }
    let sslmode = query
        .get("sslmode")
        .and_then(|v| v.first())
        .map(String::as_str)
        .unwrap_or("");
    if sslmode != "verify-full" {
        return Err("database_url sslmode must be verify-full when dev_mode=false".to_string());
    }
    Ok(())
}

fn validate_ice_url(name: &str, raw: &str, turn_only: bool) -> Result<(), String> {
    if raw.trim() != raw || raw.is_empty() {
        return Err(format!(
            "{name} must be a non-empty URL without surrounding whitespace"
        ));
    }
    let parsed = GoUrl::parse(raw).map_err(|err| format!("{name} {} is invalid: {err}", q(raw)))?;
    let scheme = parsed.scheme.to_lowercase();
    let mut valid_scheme = scheme == "turn" || scheme == "turns";
    if !turn_only {
        valid_scheme = valid_scheme || scheme == "stun" || scheme == "stuns";
    }
    if !valid_scheme {
        let allowed = if turn_only {
            "turn or turns"
        } else {
            "stun, stuns, turn, or turns"
        };
        return Err(format!(
            "{name} scheme {} must be {allowed}",
            q(&parsed.scheme)
        ));
    }
    if parsed.host.is_empty() && parsed.opaque.is_empty() {
        return Err(format!("{name} {} must include a server address", q(raw)));
    }
    Ok(())
}

pub(crate) fn redact_url(raw: &str) -> String {
    let Ok(mut parsed) = GoUrl::parse(raw) else {
        return "<redacted>".to_string();
    };
    if parsed.scheme.is_empty() || parsed.host.is_empty() {
        return "<redacted>".to_string();
    }
    parsed.user = None;
    parsed.fragment.clear();
    let mut query = parsed.query();
    query.retain(|key, _| !sensitive_query_key(key));
    parsed.raw_query = encode_query(&query);
    parsed.to_url_string()
}

fn sensitive_query_key(key: &str) -> bool {
    let lower = key.to_lowercase();
    ["credential", "key", "pass", "secret", "token"]
        .iter()
        .any(|marker| lower.contains(marker))
}
