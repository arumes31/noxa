//! YAML and `NOXA_*` environment variable loading (`internal/config/config.go`).

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use noxa_gocompat_strconv::quote;
use saphyr::{LoadableYamlNode, Scalar, Yaml};

use crate::config::{Config, Error, RecordingConfig, WebRtcConfig};
use crate::duration::{GoDuration, parse_go_duration};
use crate::turn_proxy::TurnConfig;
use crate::web::WebConfig;

/// Loads configuration from `config.yaml` (working directory, then `/etc/noxa`),
/// `NOXA_*` environment variables, and built-in defaults.
pub fn load() -> Result<Config, Error> {
    let cwd = std::env::current_dir().map_err(|e| Error::new(format!("getwd: {e}")))?;
    let env: Vec<(String, String)> = std::env::vars().collect();
    load_from_dir_and_env(&cwd, Some(Path::new("/etc/noxa")), &env)
}

/// Loads configuration from `dir` (and optional `system_dir`) with an explicit
/// environment map. Useful for deterministic tests without mutating process state.
pub fn load_from_dir_and_env(
    dir: &Path,
    system_dir: Option<&Path>,
    env: &[(String, String)],
) -> Result<Config, Error> {
    let yaml_bytes = find_config_file(dir, system_dir)
        .map(|path| fs::read(&path).map_err(|e| Error::new(format!("reading config file: {e}"))))
        .transpose()?;
    decode_yaml_with_env(yaml_bytes.as_deref(), env, &noxa_version::short())
}

fn find_config_file(dir: &Path, system_dir: Option<&Path>) -> Option<std::path::PathBuf> {
    let mut dirs = vec![dir];
    if let Some(sys) = system_dir {
        dirs.push(sys);
    }
    for base in dirs {
        for name in ["config.yaml", "config.yml"] {
            let candidate = base.join(name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

/// Decodes YAML bytes and environment overrides using the running binary's version.
pub fn decode_yaml(yaml: &[u8], env: &[(String, String)]) -> Result<Config, Error> {
    decode_yaml_with_env(Some(yaml), env, &noxa_version::short())
}

/// Decodes optional YAML bytes and environment overrides against an explicit
/// `server_version`.
pub fn decode_yaml_with_env(
    yaml: Option<&[u8]>,
    env: &[(String, String)],
    server_version: &str,
) -> Result<Config, Error> {
    let mut tree = match yaml {
        Some(bytes) => parse_yaml_tree(bytes)?,
        None => BTreeMap::new(),
    };

    let mut obsolete_keys = Vec::new();
    collect_obsolete_yaml_keys("", &tree, &mut obsolete_keys);

    let mut env_map: BTreeMap<String, String> = BTreeMap::new();
    for (k, v) in env {
        if k.starts_with("NOXA_REDIS_") {
            obsolete_keys.push(k.clone());
        }
        env_map.insert(k.clone(), v.clone());
    }
    obsolete_keys.sort();

    apply_env_overrides(&mut tree, &env_map);

    let mut cfg = Config::default();
    decode_root(&tree, &mut cfg)?;
    cfg.obsolete_keys = obsolete_keys;

    cfg.log_level = cfg.log_level.trim().to_lowercase();
    cfg.ingress_shield = cfg.ingress_shield.trim().to_lowercase();
    cfg.chat_legacy_history = cfg.chat_legacy_history.trim().to_lowercase();
    cfg.recording.format = cfg.recording.format.trim().to_lowercase();

    match cfg.chat_legacy_history.as_str() {
        "encrypt" | "purge" => {}
        _ => {
            return Err(Error::new(format!(
                "invalid chat_legacy_history {}: must be \"encrypt\" or \"purge\"",
                quote(cfg.chat_legacy_history.as_bytes())
            )));
        }
    }
    if let Err(err) = cfg.validate_with_server_version(server_version) {
        return Err(Error::new(format!("validating config: {err}")));
    }
    Ok(cfg)
}

#[derive(Debug, Clone)]
enum Node {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(String),
    Seq(Vec<Node>),
    Map(BTreeMap<String, Node>),
}

fn parse_yaml_tree(bytes: &[u8]) -> Result<BTreeMap<String, Node>, Error> {
    let text = std::str::from_utf8(bytes)
        .map_err(|e| Error::new(format!("reading config file: invalid UTF-8: {e}")))?;
    let docs =
        Yaml::load_from_str(text).map_err(|e| Error::new(format!("reading config file: {e}")))?;
    let Some(doc) = docs.first() else {
        return Ok(BTreeMap::new());
    };
    let node = yaml_to_node(doc)?;
    match node {
        Node::Null => Ok(BTreeMap::new()),
        Node::Map(map) => Ok(map),
        _ => Err(Error::new(
            "reading config file: top-level YAML document must be a mapping",
        )),
    }
}

fn yaml_to_node(y: &Yaml<'_>) -> Result<Node, Error> {
    match y {
        Yaml::Value(scalar) => Ok(match scalar {
            Scalar::Null => Node::Null,
            Scalar::Boolean(b) => Node::Bool(*b),
            Scalar::Integer(n) => Node::Int(*n),
            Scalar::FloatingPoint(f) => Node::Float(f.into_inner()),
            Scalar::String(s) => Node::Str(s.to_string()),
        }),
        Yaml::Representation(s, _, _) => Ok(Node::Str(s.to_string())),
        Yaml::Sequence(seq) => {
            let mut out = Vec::with_capacity(seq.len());
            for item in seq {
                out.push(yaml_to_node(item)?);
            }
            Ok(Node::Seq(out))
        }
        Yaml::Mapping(map) => {
            let mut out = BTreeMap::new();
            for (k, v) in map {
                let key = yaml_key_to_string(k)?.to_lowercase();
                let val = yaml_to_node(v)?;
                if out.insert(key.clone(), val).is_some() {
                    return Err(Error::new(format!(
                        "reading config file: duplicate mapping key {}",
                        quote(key.as_bytes())
                    )));
                }
            }
            Ok(Node::Map(out))
        }
        Yaml::Tagged(_, inner) => yaml_to_node(inner),
        Yaml::BadValue | Yaml::Alias(_) => {
            Err(Error::new("reading config file: invalid YAML node"))
        }
    }
}

fn yaml_key_to_string(k: &Yaml<'_>) -> Result<String, Error> {
    match k {
        Yaml::Value(Scalar::String(s)) => Ok(s.to_string()),
        Yaml::Value(Scalar::Integer(n)) => Ok(n.to_string()),
        Yaml::Value(Scalar::Boolean(b)) => Ok(b.to_string()),
        Yaml::Value(Scalar::FloatingPoint(f)) => Ok(f.into_inner().to_string()),
        Yaml::Value(Scalar::Null) => Ok(String::new()),
        Yaml::Representation(s, _, _) => Ok(s.to_string()),
        Yaml::Tagged(_, inner) => yaml_key_to_string(inner),
        _ => Err(Error::new(
            "reading config file: mapping key must be a scalar",
        )),
    }
}

fn collect_obsolete_yaml_keys(prefix: &str, map: &BTreeMap<String, Node>, out: &mut Vec<String>) {
    for (k, v) in map {
        let full = if prefix.is_empty() {
            k.clone()
        } else {
            format!("{prefix}.{k}")
        };
        match v {
            Node::Map(sub) if !sub.is_empty() => collect_obsolete_yaml_keys(&full, sub, out),
            _ => {
                if full.starts_with("redis_") {
                    out.push(full);
                }
            }
        }
    }
}

fn apply_env_overrides(tree: &mut BTreeMap<String, Node>, env: &BTreeMap<String, String>) {
    const TOP_KEYS: &[&str] = &[
        "server_name",
        "server_password",
        "allow_anonymous",
        "client_min_version",
        "client_recommended_version",
        "log_level",
        "dev_mode",
        "tcp_addr",
        "quic_enabled",
        "quic_addr",
        "udp_addr",
        "grpc_addr",
        "health_addr",
        "health_tls_enabled",
        "download_public_origin",
        "health_trusted_proxies",
        "query_addr",
        "query_allow_remote",
        "query_allowed_cidrs",
        "query_ssh_enabled",
        "query_ssh_addr",
        "query_ssh_host_key",
        "file_addr",
        "file_root",
        "file_max_kbps",
        "file_max_connections",
        "file_channel_quota_mb",
        "file_user_quota_mb",
        "file_max_size_mb",
        "speech_names",
        "file_quiet_hours_start",
        "file_quiet_hours_end",
        "file_orphan_cleanup",
        "file_orphan_dry_run",
        "file_orphan_grace",
        "file_orphan_delete_missing_rows",
        "database_url",
        "pii_key_file",
        "metrics_allow_remote",
        "pprof_enabled",
        "shutdown_timeout",
        "shutdown_grace_period",
        "ingress_shield",
        "ingress_shield_arrivals_per_second",
        "ingress_shield_distinct_ips",
        "ingress_shield_difficulty",
        "ingress_shield_hold",
        "audit_partition_retention_months",
        "max_clients",
        "client_timeout_seconds",
        "default_opus_bitrate",
        "default_opus_fec",
        "default_opus_dtx",
        "default_opus_stereo",
        "video_max_bitrate",
        "video_max_width",
        "video_max_height",
        "echo_channel_enabled",
        "echo_channel_name",
        "channel_temp_lifetime_seconds",
        "tls_enabled",
        "tls_dir",
        "tls_cert_file",
        "tls_key_file",
        "chat_allow_plaintext",
        "chat_master_key_file",
        "chat_legacy_history",
        "chat_key_rotate_min_seconds",
        "file_tls_enabled",
        "server_info_motd",
        "chat_max_length",
        "chat_rate_msgs",
        "chat_rate_window_seconds",
        "chat_word_filter",
        "chat_link_blacklist",
        "chat_link_whitelist",
        "db_max_open_conns",
        "db_max_idle_conns",
        "db_conn_max_lifetime",
        "udp_rate_limit_pps",
        "udp_rate_burst",
    ];
    for &key in TOP_KEYS {
        let env_name = format!("NOXA_{}", key.to_ascii_uppercase());
        if let Some(val) = env.get(&env_name)
            && (key == "client_min_version" || !val.is_empty())
        {
            tree.insert(key.to_string(), Node::Str(val.clone()));
        }
    }

    const NESTED_SECTIONS: &[(&str, &[&str])] = &[
        (
            "turn",
            &[
                "tls_proxy_listen_addr",
                "tls_proxy_trusted_ips",
                "managed",
                "listen_addr",
                "public_ip",
                "relay_min_port",
                "relay_max_port",
                "allowed_peers",
                "allow_public_peers",
                "max_allocations",
                "bytes_per_second",
                "secret",
                "realm",
                "uris",
                "credentials_ttl",
            ],
        ),
        (
            "webrtc",
            &[
                "udp_addr",
                "external_ips",
                "allowed_remote_cidrs",
                "ice_servers",
                "enable_av1",
            ],
        ),
        (
            "recording",
            &[
                "enabled",
                "dir",
                "ffmpeg_path",
                "format",
                "video_args",
                "audio_args",
                "max_concurrent",
                "max_seconds",
                "windows_acl_ready",
            ],
        ),
        (
            "web",
            &[
                "enabled",
                "addr",
                "public_url",
                "cert_file",
                "key_file",
                "acme",
                "acme_email",
                "acme_cache_dir",
                "trusted_proxies",
                "allowed_origins",
                "app_dir",
                "max_devices_per_account",
                "ws_connections_per_ip",
                "ws_attempts_per_minute",
                "push_enabled",
                "push_vapid_key_file",
                "push_subject",
            ],
        ),
    ];

    for &(section, keys) in NESTED_SECTIONS {
        for &key in keys {
            let env_name = format!(
                "NOXA_{}_{}",
                section.to_ascii_uppercase(),
                key.to_ascii_uppercase()
            );
            if let Some(val) = env.get(&env_name)
                && !val.is_empty()
            {
                let sub = tree
                    .entry(section.to_string())
                    .or_insert_with(|| Node::Map(BTreeMap::new()));
                if matches!(sub, Node::Null) {
                    *sub = Node::Map(BTreeMap::new());
                }
                if let Node::Map(map) = sub {
                    map.insert(key.to_string(), Node::Str(val.clone()));
                }
            }
        }
    }
}

fn decode_root(map: &BTreeMap<String, Node>, cfg: &mut Config) -> Result<(), Error> {
    decode_str(map, "server_name", &mut cfg.server_name)?;
    decode_str(map, "server_password", &mut cfg.server_password)?;
    decode_bool(map, "allow_anonymous", &mut cfg.allow_anonymous)?;
    decode_str(map, "client_min_version", &mut cfg.client_min_version)?;
    decode_str(
        map,
        "client_recommended_version",
        &mut cfg.client_recommended_version,
    )?;
    decode_str(map, "log_level", &mut cfg.log_level)?;
    decode_bool(map, "dev_mode", &mut cfg.dev_mode)?;
    decode_str(map, "tcp_addr", &mut cfg.tcp_addr)?;
    decode_bool(map, "quic_enabled", &mut cfg.quic_enabled)?;
    decode_str(map, "quic_addr", &mut cfg.quic_addr)?;
    decode_str(map, "udp_addr", &mut cfg.udp_addr)?;
    decode_str(map, "grpc_addr", &mut cfg.grpc_addr)?;
    decode_str(map, "health_addr", &mut cfg.health_addr)?;
    decode_bool(map, "health_tls_enabled", &mut cfg.health_tls_enabled)?;
    decode_str(
        map,
        "download_public_origin",
        &mut cfg.download_public_origin,
    )?;
    decode_str_vec(
        map,
        "health_trusted_proxies",
        &mut cfg.health_trusted_proxies,
    )?;
    decode_str(map, "query_addr", &mut cfg.query_addr)?;
    decode_bool(map, "query_allow_remote", &mut cfg.query_allow_remote)?;
    decode_str_vec(map, "query_allowed_cidrs", &mut cfg.query_allowed_cidrs)?;
    decode_bool(map, "query_ssh_enabled", &mut cfg.query_ssh_enabled)?;
    decode_str(map, "query_ssh_addr", &mut cfg.query_ssh_addr)?;
    decode_str(map, "query_ssh_host_key", &mut cfg.query_ssh_host_key)?;
    decode_str(map, "file_addr", &mut cfg.file_addr)?;
    decode_str(map, "file_root", &mut cfg.file_root)?;
    decode_i64(map, "file_max_kbps", &mut cfg.file_max_kbps)?;
    decode_i64(map, "file_max_connections", &mut cfg.file_max_connections)?;
    decode_i64(map, "file_channel_quota_mb", &mut cfg.file_channel_quota_mb)?;
    decode_i64(map, "file_user_quota_mb", &mut cfg.file_user_quota_mb)?;
    decode_i64(map, "file_max_size_mb", &mut cfg.file_max_size_mb)?;
    decode_bool(map, "speech_names", &mut cfg.speech_names)?;
    decode_i64(
        map,
        "file_quiet_hours_start",
        &mut cfg.file_quiet_hours_start,
    )?;
    decode_i64(map, "file_quiet_hours_end", &mut cfg.file_quiet_hours_end)?;
    decode_bool(map, "file_orphan_cleanup", &mut cfg.file_orphan_cleanup)?;
    decode_bool(map, "file_orphan_dry_run", &mut cfg.file_orphan_dry_run)?;
    decode_duration(map, "file_orphan_grace", &mut cfg.file_orphan_grace)?;
    decode_bool(
        map,
        "file_orphan_delete_missing_rows",
        &mut cfg.file_orphan_delete_missing_rows,
    )?;
    decode_str(map, "database_url", &mut cfg.database_url)?;
    decode_str(map, "pii_key_file", &mut cfg.pii_key_file)?;
    decode_bool(map, "metrics_allow_remote", &mut cfg.metrics_allow_remote)?;
    decode_bool(map, "pprof_enabled", &mut cfg.pprof_enabled)?;
    decode_duration(map, "shutdown_timeout", &mut cfg.shutdown_timeout)?;
    decode_duration(map, "shutdown_grace_period", &mut cfg.shutdown_grace_period)?;
    decode_str(map, "ingress_shield", &mut cfg.ingress_shield)?;
    decode_i64(
        map,
        "ingress_shield_arrivals_per_second",
        &mut cfg.ingress_shield_arrivals,
    )?;
    decode_i64(
        map,
        "ingress_shield_distinct_ips",
        &mut cfg.ingress_shield_distinct_ips,
    )?;
    decode_i64(
        map,
        "ingress_shield_difficulty",
        &mut cfg.ingress_shield_difficulty,
    )?;
    decode_duration(map, "ingress_shield_hold", &mut cfg.ingress_shield_hold)?;
    decode_i64(
        map,
        "audit_partition_retention_months",
        &mut cfg.audit_partition_retention_months,
    )?;
    decode_i64(map, "max_clients", &mut cfg.max_clients)?;
    decode_i64(
        map,
        "client_timeout_seconds",
        &mut cfg.client_timeout_seconds,
    )?;
    decode_i64(map, "default_opus_bitrate", &mut cfg.default_opus_bitrate)?;
    decode_bool(map, "default_opus_fec", &mut cfg.default_opus_fec)?;
    decode_bool(map, "default_opus_dtx", &mut cfg.default_opus_dtx)?;
    decode_bool(map, "default_opus_stereo", &mut cfg.default_opus_stereo)?;
    decode_i64(map, "video_max_bitrate", &mut cfg.video_max_bitrate)?;
    decode_i64(map, "video_max_width", &mut cfg.video_max_width)?;
    decode_i64(map, "video_max_height", &mut cfg.video_max_height)?;
    decode_bool(map, "echo_channel_enabled", &mut cfg.echo_channel_enabled)?;
    decode_str(map, "echo_channel_name", &mut cfg.echo_channel_name)?;
    decode_i64(
        map,
        "channel_temp_lifetime_seconds",
        &mut cfg.channel_temp_lifetime_seconds,
    )?;
    decode_bool(map, "tls_enabled", &mut cfg.tls_enabled)?;
    decode_str(map, "tls_dir", &mut cfg.tls_dir)?;
    decode_str(map, "tls_cert_file", &mut cfg.tls_cert_file)?;
    decode_str(map, "tls_key_file", &mut cfg.tls_key_file)?;
    decode_bool(
        map,
        "chat_allow_plaintext",
        &mut cfg.removed_chat_allow_plaintext,
    )?;
    decode_str(map, "chat_master_key_file", &mut cfg.chat_master_key_file)?;
    decode_str(map, "chat_legacy_history", &mut cfg.chat_legacy_history)?;
    decode_i64(
        map,
        "chat_key_rotate_min_seconds",
        &mut cfg.chat_key_rotate_min_secs,
    )?;
    decode_bool(map, "file_tls_enabled", &mut cfg.file_tls_enabled)?;
    decode_bool(map, "server_info_motd", &mut cfg.server_info_motd)?;
    decode_i64(map, "chat_max_length", &mut cfg.chat_max_length)?;
    decode_i64(map, "chat_rate_msgs", &mut cfg.chat_rate_msgs)?;
    decode_i64(
        map,
        "chat_rate_window_seconds",
        &mut cfg.chat_rate_window_seconds,
    )?;
    decode_str(map, "chat_word_filter", &mut cfg.chat_word_filter)?;
    decode_str(map, "chat_link_blacklist", &mut cfg.chat_link_blacklist)?;
    decode_str(map, "chat_link_whitelist", &mut cfg.chat_link_whitelist)?;
    decode_i64(map, "db_max_open_conns", &mut cfg.db_max_open_conns)?;
    decode_i64(map, "db_max_idle_conns", &mut cfg.db_max_idle_conns)?;
    decode_duration(map, "db_conn_max_lifetime", &mut cfg.db_conn_max_lifetime)?;
    decode_i64(map, "udp_rate_limit_pps", &mut cfg.udp_rate_limit_pps)?;
    decode_i64(map, "udp_rate_burst", &mut cfg.udp_rate_burst)?;

    if let Some(node) = map.get("turn") {
        decode_turn(node, &mut cfg.turn)?;
    }
    if let Some(node) = map.get("webrtc") {
        decode_webrtc(node, &mut cfg.webrtc)?;
    }
    if let Some(node) = map.get("recording") {
        decode_recording(node, &mut cfg.recording)?;
    }
    if let Some(node) = map.get("web") {
        decode_web(node, &mut cfg.web)?;
    }
    Ok(())
}

fn expect_map<'a>(
    section: &str,
    node: &'a Node,
) -> Result<Option<&'a BTreeMap<String, Node>>, Error> {
    match node {
        Node::Null => Ok(None),
        Node::Map(m) => Ok(Some(m)),
        _ => Err(Error::new(format!(
            "unmarshalling config: '{section}' expected a map"
        ))),
    }
}

fn decode_turn(node: &Node, turn: &mut TurnConfig) -> Result<(), Error> {
    let Some(map) = expect_map("turn", node)? else {
        return Ok(());
    };
    decode_str(
        map,
        "tls_proxy_listen_addr",
        &mut turn.tls_proxy_listen_addr,
    )?;
    decode_str_vec(
        map,
        "tls_proxy_trusted_ips",
        &mut turn.tls_proxy_trusted_ips,
    )?;
    decode_bool(map, "managed", &mut turn.managed)?;
    decode_str(map, "listen_addr", &mut turn.listen_addr)?;
    decode_str(map, "public_ip", &mut turn.public_ip)?;
    decode_u16(map, "relay_min_port", &mut turn.relay_min_port)?;
    decode_u16(map, "relay_max_port", &mut turn.relay_max_port)?;
    decode_str_vec(map, "allowed_peers", &mut turn.allowed_peers)?;
    decode_bool(map, "allow_public_peers", &mut turn.allow_public_peers)?;
    decode_i64(map, "max_allocations", &mut turn.max_allocations)?;
    decode_i64(map, "bytes_per_second", &mut turn.bytes_per_second)?;
    decode_str(map, "secret", &mut turn.secret)?;
    decode_str(map, "realm", &mut turn.realm)?;
    decode_str_vec(map, "uris", &mut turn.uris)?;
    decode_duration(map, "credentials_ttl", &mut turn.credentials_ttl)?;
    Ok(())
}

fn decode_webrtc(node: &Node, webrtc: &mut WebRtcConfig) -> Result<(), Error> {
    let Some(map) = expect_map("webrtc", node)? else {
        return Ok(());
    };
    decode_str(map, "udp_addr", &mut webrtc.udp_addr)?;
    decode_str_vec(map, "external_ips", &mut webrtc.external_ips)?;
    decode_str_vec(
        map,
        "allowed_remote_cidrs",
        &mut webrtc.allowed_remote_cidrs,
    )?;
    decode_str_vec(map, "ice_servers", &mut webrtc.ice_servers)?;
    decode_bool(map, "enable_av1", &mut webrtc.enable_av1)?;
    Ok(())
}

fn decode_recording(node: &Node, rec: &mut RecordingConfig) -> Result<(), Error> {
    let Some(map) = expect_map("recording", node)? else {
        return Ok(());
    };
    decode_bool(map, "enabled", &mut rec.enabled)?;
    decode_str(map, "dir", &mut rec.dir)?;
    decode_str(map, "ffmpeg_path", &mut rec.ffmpeg_path)?;
    decode_str(map, "format", &mut rec.format)?;
    decode_str_vec(map, "video_args", &mut rec.video_args)?;
    decode_str_vec(map, "audio_args", &mut rec.audio_args)?;
    decode_i64(map, "max_concurrent", &mut rec.max_concurrent)?;
    decode_i64(map, "max_seconds", &mut rec.max_seconds)?;
    decode_bool(map, "windows_acl_ready", &mut rec.windows_acl_ready)?;
    Ok(())
}

fn decode_web(node: &Node, web: &mut WebConfig) -> Result<(), Error> {
    let Some(map) = expect_map("web", node)? else {
        return Ok(());
    };
    decode_bool(map, "enabled", &mut web.enabled)?;
    decode_str(map, "addr", &mut web.addr)?;
    decode_str(map, "public_url", &mut web.public_url)?;
    decode_str(map, "cert_file", &mut web.cert_file)?;
    decode_str(map, "key_file", &mut web.key_file)?;
    decode_bool(map, "acme", &mut web.acme)?;
    decode_str(map, "acme_email", &mut web.acme_email)?;
    decode_str(map, "acme_cache_dir", &mut web.acme_cache_dir)?;
    decode_str_vec(map, "trusted_proxies", &mut web.trusted_proxies)?;
    decode_str_vec(map, "allowed_origins", &mut web.allowed_origins)?;
    decode_str(map, "app_dir", &mut web.app_dir)?;
    decode_i64(
        map,
        "max_devices_per_account",
        &mut web.max_devices_per_account,
    )?;
    decode_i64(map, "ws_connections_per_ip", &mut web.ws_connections_per_ip)?;
    decode_i64(
        map,
        "ws_attempts_per_minute",
        &mut web.ws_attempts_per_minute,
    )?;
    decode_bool(map, "push_enabled", &mut web.push_enabled)?;
    decode_str(map, "push_vapid_key_file", &mut web.push_vapid_key_file)?;
    decode_str(map, "push_subject", &mut web.push_subject)?;
    Ok(())
}

fn decode_str(map: &BTreeMap<String, Node>, key: &str, dst: &mut String) -> Result<(), Error> {
    let Some(node) = map.get(key) else {
        return Ok(());
    };
    if matches!(node, Node::Null) {
        return Ok(());
    }
    *dst = node_to_string(key, node)?;
    Ok(())
}

fn node_to_string(key: &str, node: &Node) -> Result<String, Error> {
    match node {
        Node::Null => Ok(String::new()),
        Node::Str(s) => Ok(s.clone()),
        Node::Bool(b) => Ok(if *b { "1" } else { "0" }.to_string()),
        Node::Int(n) => Ok(n.to_string()),
        Node::Float(f) => Ok(f.to_string()),
        Node::Seq(_) | Node::Map(_) => Err(Error::new(format!(
            "unmarshalling config: '{key}' expected type 'string'"
        ))),
    }
}

fn decode_bool(map: &BTreeMap<String, Node>, key: &str, dst: &mut bool) -> Result<(), Error> {
    let Some(node) = map.get(key) else {
        return Ok(());
    };
    *dst = match node {
        Node::Null => return Ok(()),
        Node::Bool(b) => *b,
        Node::Int(n) => *n != 0,
        Node::Float(f) => *f != 0.0,
        Node::Str(s) => parse_go_bool(s).ok_or_else(|| {
            Error::new(format!(
                "unmarshalling config: cannot parse '{key}' as bool: {}",
                quote(s.as_bytes())
            ))
        })?,
        Node::Seq(_) | Node::Map(_) => {
            return Err(Error::new(format!(
                "unmarshalling config: '{key}' expected type 'bool'"
            )));
        }
    };
    Ok(())
}

fn parse_go_bool(s: &str) -> Option<bool> {
    match s {
        "1" | "t" | "T" | "TRUE" | "true" | "True" => Some(true),
        "0" | "f" | "F" | "FALSE" | "false" | "False" | "" => Some(false),
        _ => None,
    }
}

fn decode_i64(map: &BTreeMap<String, Node>, key: &str, dst: &mut i64) -> Result<(), Error> {
    let Some(node) = map.get(key) else {
        return Ok(());
    };
    *dst = match node {
        Node::Null => return Ok(()),
        Node::Int(n) => *n,
        Node::Bool(b) => i64::from(*b),
        Node::Float(f) => {
            if !f.is_finite() || *f < (i64::MIN as f64) || *f >= 9_223_372_036_854_775_808.0 {
                return Err(Error::new(format!(
                    "unmarshalling config: cannot parse '{key}' as int: non-finite or out-of-range float"
                )));
            }
            *f as i64
        }
        Node::Str(s) => {
            if s.is_empty() {
                0
            } else {
                parse_go_int(s).ok_or_else(|| {
                    Error::new(format!(
                        "unmarshalling config: cannot parse '{key}' as int: {}",
                        quote(s.as_bytes())
                    ))
                })?
            }
        }
        Node::Seq(_) | Node::Map(_) => {
            return Err(Error::new(format!(
                "unmarshalling config: '{key}' expected type 'int'"
            )));
        }
    };
    Ok(())
}

fn decode_u16(map: &BTreeMap<String, Node>, key: &str, dst: &mut u16) -> Result<(), Error> {
    let Some(node) = map.get(key) else {
        return Ok(());
    };
    let val = match node {
        Node::Null => return Ok(()),
        Node::Int(n) => *n,
        Node::Bool(b) => i64::from(*b),
        Node::Float(f) => {
            if !f.is_finite() || *f < 0.0 || *f > f64::from(u16::MAX) {
                return Err(Error::new(format!(
                    "unmarshalling config: '{key}' value {f} out of range for uint16"
                )));
            }
            *f as i64
        }
        Node::Str(s) => {
            if s.is_empty() {
                0
            } else {
                parse_go_int(s).ok_or_else(|| {
                    Error::new(format!(
                        "unmarshalling config: cannot parse '{key}' as uint16: {}",
                        quote(s.as_bytes())
                    ))
                })?
            }
        }
        Node::Seq(_) | Node::Map(_) => {
            return Err(Error::new(format!(
                "unmarshalling config: '{key}' expected type 'uint16'"
            )));
        }
    };
    *dst = u16::try_from(val).map_err(|_| {
        Error::new(format!(
            "unmarshalling config: '{key}' value {val} out of range for uint16"
        ))
    })?;
    Ok(())
}

fn parse_go_int(s: &str) -> Option<i64> {
    if s.is_empty() {
        return None;
    }
    let (neg, rest) = match s.as_bytes()[0] {
        b'-' => (true, &s[1..]),
        b'+' => (false, &s[1..]),
        _ => (false, s),
    };
    if rest.is_empty() || rest.starts_with(['+', '-']) {
        return None;
    }
    let (radix, digits) =
        if let Some(h) = rest.strip_prefix("0x").or_else(|| rest.strip_prefix("0X")) {
            (16, h)
        } else if let Some(b) = rest.strip_prefix("0b").or_else(|| rest.strip_prefix("0B")) {
            (2, b)
        } else if let Some(o) = rest.strip_prefix("0o").or_else(|| rest.strip_prefix("0O")) {
            (8, o)
        } else if rest.len() > 1 && rest.starts_with('0') {
            (8, &rest[1..])
        } else {
            (10, rest)
        };
    if digits.is_empty() || digits.starts_with(['+', '-']) {
        return None;
    }
    let mag = u64::from_str_radix(digits, radix).ok()?;
    if neg {
        if mag == (i64::MAX as u64) + 1 {
            Some(i64::MIN)
        } else {
            i64::try_from(mag).ok().map(|v| -v)
        }
    } else {
        i64::try_from(mag).ok()
    }
}

fn decode_duration(
    map: &BTreeMap<String, Node>,
    key: &str,
    dst: &mut GoDuration,
) -> Result<(), Error> {
    let Some(node) = map.get(key) else {
        return Ok(());
    };
    *dst = match node {
        Node::Null => return Ok(()),
        Node::Int(n) => GoDuration::from_nanos(*n),
        Node::Str(s) => parse_go_duration(s)
            .map_err(|e| Error::new(format!("unmarshalling config: '{key}': {e}")))?,
        _ => {
            return Err(Error::new(format!(
                "unmarshalling config: '{key}' expected a duration"
            )));
        }
    };
    Ok(())
}

fn decode_str_vec(
    map: &BTreeMap<String, Node>,
    key: &str,
    dst: &mut Vec<String>,
) -> Result<(), Error> {
    let Some(node) = map.get(key) else {
        return Ok(());
    };
    *dst = match node {
        Node::Null => return Ok(()),
        Node::Str(s) => {
            if s.is_empty() {
                Vec::new()
            } else {
                s.split(',').map(String::from).collect()
            }
        }
        Node::Seq(items) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                out.push(node_to_string(key, item)?);
            }
            out
        }
        Node::Bool(_) | Node::Int(_) | Node::Float(_) => vec![node_to_string(key, node)?],
        Node::Map(_) => {
            return Err(Error::new(format!(
                "unmarshalling config: '{key}' expected a list of strings"
            )));
        }
    };
    Ok(())
}
