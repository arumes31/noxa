//! Repeats every line of rust/golden/config/golden.txt, which the Go
//! original printed (see gen.go there for the format).

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use ipnet::IpNet;
use noxa_config::{
    Config, DEFAULT_CONTROL_PORT, DEFAULT_FILE_ADDR, DEFAULT_FILE_PORT, DEFAULT_GRPC_ADDR,
    DEFAULT_GRPC_PORT, DEFAULT_HEALTH_ADDR, DEFAULT_HEALTH_PORT, DEFAULT_MAX_DEVICES_PER_ACCOUNT,
    DEFAULT_QUERY_ADDR, DEFAULT_QUERY_PORT, DEFAULT_QUERY_SSH_ADDR, DEFAULT_QUERY_SSH_PORT,
    DEFAULT_TCP_ADDR, DEFAULT_TURN_PORT, DEFAULT_TURN_RELAY_MAX, DEFAULT_TURN_RELAY_MIN,
    DEFAULT_TURN_TLS_PORT, DEFAULT_UDP_ADDR, DEFAULT_UDP_PORT, DEFAULT_WEB_ADDR, GoDuration,
    INGRESS_SHIELD_AUTO, WebConfig, load_from_dir_and_env, parse_query_allowed_cidrs,
    validate_https_origin,
};

const GOLDEN: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../golden/config/golden.txt"
);
const REPO_ROOT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../..");

fn text(hex: &str) -> String {
    let bytes = (0..hex.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(&hex[at..at + 2], 16).expect("hex"))
        .collect();
    String::from_utf8(bytes).expect("text")
}

fn h(text: &str) -> String {
    text.bytes().map(|byte| format!("{byte:02x}")).collect()
}

fn join_prefixes(ps: &[IpNet]) -> String {
    ps.iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(",")
}

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("{prefix}-{}-{id}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn dev_base() -> Config {
    let mut c = Config::default();
    c.dev_mode = true;
    c
}

fn make_validate_case(base: &Config, name: &str) -> Config {
    let mut c = base.clone();
    match name {
        "dev-default" => {}
        "prod-valid" => {
            c.dev_mode = false;
            c.server_password = "strong-password".into();
            c.database_url = "postgres://app:secret@db:5432/noxa?sslmode=verify-full".into();
        }
        "prod-anonymous" => {
            c.dev_mode = false;
            c.allow_anonymous = true;
            c.database_url = "postgres://app:secret@db:5432/noxa?sslmode=verify-full".into();
        }
        "prod-missing-password" => {
            c.dev_mode = false;
            c.database_url = "postgres://app:secret@db:5432/noxa?sslmode=verify-full".into();
        }
        "prod-no-tls" => {
            c.dev_mode = false;
            c.server_password = "pw".into();
            c.tls_enabled = false;
            c.file_tls_enabled = false;
            c.database_url = "postgres://app:secret@db:5432/noxa?sslmode=verify-full".into();
        }
        "prod-default-db-creds" => {
            c.dev_mode = false;
            c.server_password = "pw".into();
            c.database_url = "postgres://noxa:noxa@db:5432/noxa?sslmode=verify-full".into();
        }
        "prod-db-ssl-require" => {
            c.dev_mode = false;
            c.server_password = "pw".into();
            c.database_url = "postgres://app:secret@db:5432/noxa?sslmode=require".into();
        }
        "prod-db-repeated-param" => {
            c.dev_mode = false;
            c.server_password = "pw".into();
            c.database_url =
                "postgres://app:secret@db:5432/noxa?sslmode=verify-full&sslmode=disable".into();
        }
        "prod-db-query-override" => {
            c.dev_mode = false;
            c.server_password = "pw".into();
            c.database_url =
                "postgres://app:secret@db:5432/noxa?sslmode=verify-full&password=override".into();
        }
        "prod-db-bad-query" => {
            c.dev_mode = false;
            c.server_password = "pw".into();
            c.database_url =
                "postgres://app:secret@db:5432/noxa?sslmode=verify-full&bad=%xx".into();
        }
        "db-invalid-with-password" => {
            c.database_url = "postgres://app:s3cr3t-pw@db:bad/noxa".into();
        }
        "db-wrong-scheme" => {
            c.database_url = "mysql://app:pw@db:3306/noxa".into();
        }
        "db-missing-host" => {
            c.database_url = "postgres:///noxa".into();
        }
        "empty-server-name" => c.server_name = "   ".into(),
        "bad-log-level" => c.log_level = "verbose".into(),
        "bad-tcp-addr" => c.tcp_addr = "localhost".into(),
        "bad-udp-port" => c.udp_addr = ":70000".into(),
        "bad-quic-addr" => c.quic_addr = " :12333".into(),
        "remote-grpc" => c.grpc_addr = ":12338".into(),
        "remote-query-denied" => c.query_addr = ":12335".into(),
        "remote-query-allowed" => {
            c.query_addr = ":12335".into();
            c.query_allow_remote = true;
        }
        "ipv6-loopback-grpc-query" => {
            c.grpc_addr = "[::1]:12338".into();
            c.query_addr = "[::1]:12335".into();
        }
        "localhost-grpc-query" => {
            c.grpc_addr = "localhost:12338".into();
            c.query_addr = "localhost:12335".into();
        }
        "bad-client-min" => c.client_min_version = "9.9.9.9".into(),
        "sentinel-client-min" => c.client_min_version = "9.9.9".into(),
        "bad-client-recommended" => c.client_recommended_version = "latest".into(),
        "limits-all-bad" => {
            c.max_clients = 0;
            c.client_timeout_seconds = 86_401;
            c.channel_temp_lifetime_seconds = 365 * 86_400 + 1;
            c.audit_partition_retention_months = 3;
            c.ingress_shield = "bogus".into();
            c.ingress_shield_arrivals = 1;
            c.ingress_shield_distinct_ips = 5;
            c.ingress_shield_difficulty = 25;
            c.ingress_shield_hold = GoDuration::from_secs(30);
            c.shutdown_grace_period = GoDuration::from_secs(-1);
            c.shutdown_timeout = GoDuration::ZERO;
            c.default_opus_bitrate = 5000;
            c.video_max_bitrate = -1;
            c.video_max_width = 1280;
            c.video_max_height = 0;
        }
        "file-limits-bad" => {
            c.file_max_kbps = -1;
            c.file_max_connections = 0;
            c.file_channel_quota_mb = 1 << 43;
            c.file_user_quota_mb = -1;
            c.file_max_size_mb = 1 << 43;
            c.file_orphan_grace = GoDuration::from_mins(30);
            c.file_quiet_hours_start = -1;
            c.file_quiet_hours_end = 24;
            c.file_root = " ".into();
        }
        "tls-cert-without-key" => c.tls_cert_file = "cert.pem".into(),
        "tls-empty-dir" => c.tls_dir = String::new(),
        "health-tls-without-control-tls" => {
            c.health_tls_enabled = true;
            c.tls_enabled = false;
        }
        "download-origin-needs-proxy" => c.download_public_origin = "https://files.example".into(),
        "download-origin-with-proxy" => {
            c.download_public_origin = "https://files.example".into();
            c.health_trusted_proxies = vec!["172.18.0.2/32".into(), "2001:db8::2/128".into()];
        }
        "download-origin-bad-proxy" => {
            c.download_public_origin = "https://files.example".into();
            c.health_trusted_proxies = vec!["0.0.0.0/0".into()];
        }
        "query-ssh-empty-hostkey" => {
            c.query_ssh_enabled = true;
            c.query_ssh_host_key = " ".into();
        }
        "chat-and-db-pool-bad" => {
            c.chat_master_key_file = String::new();
            c.pii_key_file = String::new();
            c.chat_legacy_history = "delete".into();
            c.chat_key_rotate_min_secs = -1;
            c.chat_max_length = 0;
            c.chat_rate_msgs = 0;
            c.chat_rate_window_seconds = 0;
            c.db_max_open_conns = 0;
            c.db_max_idle_conns = 1;
            c.db_conn_max_lifetime = GoDuration::from_secs(-1);
        }
        "turn-managed-valid" => {
            c.webrtc.udp_addr = ":12341".into();
            c.turn.managed = true;
            c.turn.credentials_ttl = GoDuration::HOUR;
            c.turn.public_ip = "203.0.113.1".into();
            c.turn.uris = vec![
                "turn:203.0.113.1:12340?transport=udp".into(),
                "turns:turn.example:12341?transport=tcp".into(),
            ];
            c.turn.tls_proxy_listen_addr = "10.12.0.3:12341".into();
            c.turn.tls_proxy_trusted_ips = vec!["10.12.0.2".into()];
            c.turn.allowed_peers = vec!["10.12.0.5:12341".into()];
        }
        "turn-managed-bad" => {
            c.turn.managed = true;
            c.turn.credentials_ttl = GoDuration::from_hours(2);
            c.turn.secret = "secret".into();
            c.turn.public_ip = "0.0.0.0".into();
            c.turn.listen_addr = "[::]:12340".into();
            c.turn.relay_min_port = 0;
            c.turn.uris = vec!["turns:turn.example:12341?transport=udp".into()];
            c.turn.allowed_peers = vec!["10.12.0.5:0".into()];
        }
        "turn-proxy-unmanaged" => {
            c.turn.tls_proxy_listen_addr = "8.8.8.8:12341".into();
            c.turn.tls_proxy_trusted_ips = vec!["8.8.8.8".into()];
        }
        "turn-static-bad" => {
            c.turn.secret = "my-secret".into();
            c.turn.realm = String::new();
            c.turn.credentials_ttl = GoDuration::from_hours(31 * 24);
            c.turn.uris = vec!["stun:stun.example.com".into()];
        }
        "webrtc-bad" => {
            c.webrtc.udp_addr = "[::1]:12341".into();
            c.webrtc.external_ips = vec!["::1".into(), "0.0.0.0".into()];
            c.webrtc.allowed_remote_cidrs = vec!["::ffff:10.0.0.0/104".into(), "not-cidr".into()];
            c.webrtc.ice_servers = vec!["https://ice.example.com".into()];
        }
        "webrtc-external-without-udp" => {
            c.webrtc.external_ips = vec!["203.0.113.10".into()];
        }
        "recording-bad" => {
            c.recording.enabled = true;
            c.recording.format = "mkv".into();
            c.recording.dir = String::new();
            c.recording.ffmpeg_path = String::new();
            c.recording.max_concurrent = 65;
            c.recording.max_seconds = -1;
            c.recording.windows_acl_ready = true;
        }
        "udp-rate-bad" => {
            c.udp_rate_limit_pps = 100;
            c.udp_rate_burst = 0;
        }
        "web-enabled-valid" => {
            c.web.enabled = true;
            c.web.public_url = "https://chat.example".into();
            c.web.trusted_proxies = vec!["10.0.0.0/8".into()];
        }
        "web-enabled-bad" => {
            c.web.enabled = true;
            c.web.public_url = "https://192.0.2.1".into();
            c.web.cert_file = "cert.pem".into();
            c.web.acme = true;
            c.web.acme_cache_dir = String::new();
            c.web.allowed_origins = vec!["http://bad.example".into()];
            c.web.trusted_proxies = vec!["0.0.0.0/0".into()];
            c.web.max_devices_per_account = 101;
            c.web.ws_connections_per_ip = 0;
            c.web.ws_attempts_per_minute = 0;
            c.web.push_enabled = true;
            c.web.push_vapid_key_file = String::new();
            c.web.push_subject = "http://invalid".into();
        }
        _ => panic!("unknown validate case: {name}"),
    }
    c
}

fn make_warnings_case(base: &Config, name: &str) -> Config {
    let mut c = base.clone();
    match name {
        "clean" => {}
        "all-unsafe" => {
            c.dev_mode = false;
            c.server_password = String::new();
            c.query_addr = ":12335".into();
            c.query_allow_remote = true;
            c.metrics_allow_remote = true;
            c.tls_enabled = false;
            c.file_tls_enabled = false;
            c.removed_chat_allow_plaintext = true;
            c.turn.secret = "short-secret".into();
            c.health_addr = "198.51.100.10:12337".into();
        }
        "static-turn-no-secret" => {
            c.turn.uris = vec!["turn:203.0.113.1:12340?transport=udp".into()];
            c.turn.secret = String::new();
            c.turn.managed = false;
        }
        "managed-turn-no-secret" => {
            c.turn.uris = vec!["turn:203.0.113.1:12340?transport=udp".into()];
            c.turn.secret = String::new();
            c.turn.managed = true;
        }
        "health-tls-remote" => {
            c.health_addr = ":12337".into();
            c.health_tls_enabled = true;
        }
        "turn-long-secret" => {
            c.turn.secret = "1234567890123456".into();
            c.turn.uris = vec!["turn:203.0.113.1:12340?transport=udp".into()];
        }
        _ => panic!("unknown warnings case: {name}"),
    }
    c
}

fn make_web_case(name: &str) -> WebConfig {
    let mut zero = WebConfig {
        enabled: false,
        addr: String::new(),
        public_url: String::new(),
        cert_file: String::new(),
        key_file: String::new(),
        acme: false,
        acme_email: String::new(),
        acme_cache_dir: String::new(),
        trusted_proxies: Vec::new(),
        allowed_origins: Vec::new(),
        app_dir: String::new(),
        max_devices_per_account: 0,
        ws_connections_per_ip: 0,
        ws_attempts_per_minute: 0,
        push_enabled: false,
        push_vapid_key_file: String::new(),
        push_subject: String::new(),
    };
    match name {
        "zero" => zero,
        "domain-with-port" => {
            zero.enabled = true;
            zero.addr = DEFAULT_WEB_ADDR.into();
            zero.public_url = "https://Chat.Example:8443".into();
            zero.allowed_origins = vec![
                "https://app.example".into(),
                "http://ignored.example".into(),
            ];
            zero.trusted_proxies = vec!["10.0.0.0/8".into(), "2001:db8::/32".into()];
            zero.max_devices_per_account = 12;
            zero
        }
        "custom-push-subject" => {
            zero.public_url = "https://chat.example".into();
            zero.push_subject = "  mailto:ops@chat.example  ".into();
            zero.trusted_proxies = vec!["0.0.0.0/0".into()];
            zero
        }
        "ip-public-url" => {
            zero.public_url = "https://192.0.2.1".into();
            zero
        }
        "single-label" => {
            zero.public_url = "https://localhost".into();
            zero
        }
        _ => panic!("unknown web case: {name}"),
    }
}

fn run_load_case(name: &str) -> Result<Config, noxa_config::Error> {
    let tmp = TempDir::new("noxa-config-golden-load");
    let mut dir: &Path = &tmp.0;
    let mut env: Vec<(String, String)> = Vec::new();
    let repo_root = PathBuf::from(REPO_ROOT);

    match name {
        "defaults-prod-fails" => {}
        "defaults-dev-ok" => env.push(("NOXA_DEV_MODE".into(), "true".into())),
        "repo-sample" => dir = &repo_root,
        "env-overrides" => {
            for (k, v) in [
                ("NOXA_SERVER_NAME", "env-server"),
                ("NOXA_LOG_LEVEL", "WARN"),
                ("NOXA_DEV_MODE", "false"),
                ("NOXA_SERVER_PASSWORD", "env-pw"),
                ("NOXA_TCP_ADDR", ":11111"),
                ("NOXA_UDP_ADDR", ":22222"),
                ("NOXA_GRPC_ADDR", "127.0.0.1:33333"),
                ("NOXA_QUERY_ADDR", ":44444"),
                ("NOXA_QUERY_ALLOW_REMOTE", "true"),
                ("NOXA_QUERY_ALLOWED_CIDRS", "10.0.0.0/8,2001:db8::/32"),
                ("NOXA_SHUTDOWN_TIMEOUT", "45s"),
                ("NOXA_SHUTDOWN_GRACE_PERIOD", "1m"),
                (
                    "NOXA_DATABASE_URL",
                    "postgres://user:pass@db:5432/x?sslmode=verify-full",
                ),
                ("NOXA_MAX_CLIENTS", "512"),
                ("NOXA_WEBRTC_UDP_ADDR", ":12341"),
                ("NOXA_WEBRTC_EXTERNAL_IPS", "203.0.113.10,100.64.0.10"),
                ("NOXA_RECORDING_MAX_CONCURRENT", "7"),
                ("NOXA_RECORDING_MAX_SECONDS", "600"),
                ("NOXA_RECORDING_WINDOWS_ACL_READY", "true"),
            ] {
                env.push((k.into(), v.into()));
            }
        }
        "yaml-with-anchor" => {
            fs::write(
                tmp.0.join("config.yaml"),
                "dev_mode: true\nshared: &shared\n  format: MP4\nrecording: *shared\nchat_legacy_history: PURGE\n",
            )
            .expect("write");
        }
        "echo-empty-env-keeps-yaml" => {
            fs::write(
                tmp.0.join("config.yaml"),
                "echo_channel_enabled: true\necho_channel_name: Custom Echo\n",
            )
            .expect("write");
            env.push(("NOXA_DEV_MODE".into(), "true".into()));
            env.push(("NOXA_ECHO_CHANNEL_ENABLED".into(), "false".into()));
            env.push(("NOXA_ECHO_CHANNEL_NAME".into(), String::new()));
        }
        "client-min-empty-env-fails" => {
            fs::write(tmp.0.join("config.yaml"), "client_min_version: '0.5.94'\n").expect("write");
            env.push(("NOXA_DEV_MODE".into(), "true".into()));
            env.push(("NOXA_CLIENT_MIN_VERSION".into(), String::new()));
        }
        "client-min-env-optout" => {
            fs::write(tmp.0.join("config.yaml"), "client_min_version: '0.5.94'\n").expect("write");
            env.push(("NOXA_DEV_MODE".into(), "true".into()));
            env.push(("NOXA_CLIENT_MIN_VERSION".into(), "0.0.0".into()));
        }
        "obsolete-redis-yaml-and-env" => {
            fs::write(
                tmp.0.join("config.yaml"),
                "dev_mode: true\nredis_addr: \"redis:6379\"\nredis_enabled: true\nredis_dial_timeout: 0s\n",
            )
            .expect("write");
            env.push(("NOXA_REDIS_ADDR".into(), "redis:6379".into()));
            env.push(("NOXA_REDIS_PASSWORD".into(), "secret".into()));
        }
        "invalid-legacy-history" => {
            fs::write(
                tmp.0.join("config.yaml"),
                "dev_mode: true\nchat_legacy_history: drop\n",
            )
            .expect("write");
        }
        "malformed-yaml" => {
            fs::write(tmp.0.join("config.yaml"), "recording: [\n").expect("write");
        }
        "type-mismatch-yaml" => {
            fs::write(
                tmp.0.join("config.yaml"),
                "dev_mode: true\nturn: [not, a, map]\n",
            )
            .expect("write");
        }
        _ => panic!("unknown load case: {name}"),
    }

    load_from_dir_and_env(dir, None, &env)
}

#[test]
fn every_line_of_the_golden_file() {
    let golden = fs::read_to_string(GOLDEN).expect("golden file");
    let base = dev_base();
    let mut read = 0;

    for (at, line) in golden.lines().enumerate() {
        let line_number = at + 1;
        let (call, want) = line.split_once("\t=>\t").expect("=>");
        let parts: Vec<&str> = call.split('\t').collect();
        let got = match parts.as_slice() {
            ["ports"] => format!(
                "{DEFAULT_CONTROL_PORT}\t{DEFAULT_UDP_PORT}\t{DEFAULT_QUERY_PORT}\t{DEFAULT_FILE_PORT}\t{DEFAULT_HEALTH_PORT}\t{DEFAULT_GRPC_PORT}\t{DEFAULT_QUERY_SSH_PORT}\t{DEFAULT_TURN_PORT}\t{DEFAULT_TURN_TLS_PORT}\t{DEFAULT_TURN_RELAY_MIN}\t{DEFAULT_TURN_RELAY_MAX}\t{}\t{DEFAULT_MAX_DEVICES_PER_ACCOUNT}",
                h(DEFAULT_WEB_ADDR)
            ),
            ["addrs"] => format!(
                "{}\t{}\t{}\t{}\t{}\t{}\t{}",
                h(DEFAULT_TCP_ADDR),
                h(DEFAULT_UDP_ADDR),
                h(DEFAULT_QUERY_ADDR),
                h(DEFAULT_FILE_ADDR),
                h(DEFAULT_HEALTH_ADDR),
                h(DEFAULT_GRPC_ADDR),
                h(DEFAULT_QUERY_SSH_ADDR),
            ),
            ["https_origin", raw_hex] => {
                let raw = text(raw_hex);
                match validate_https_origin(&raw) {
                    Ok(canonical) => format!("ok\t{}", h(&canonical)),
                    Err(err) => format!("error\t{}", h(&err)),
                }
            }
            ["query_cidrs", csv] => {
                let entries: Vec<String> = if *csv == "-" {
                    Vec::new()
                } else {
                    csv.split(',').map(text).collect()
                };
                match parse_query_allowed_cidrs(&entries) {
                    Ok(prefixes) => format!("ok\t{}", h(&join_prefixes(&prefixes))),
                    Err(err) => format!("error\t{}", h(&err)),
                }
            }
            ["web", name_hex] => {
                let w = make_web_case(&text(name_hex));
                let origin_str = match w.public_origin() {
                    Ok(o) => format!("ok:{o}"),
                    Err(e) => format!("err:{e}"),
                };
                format!(
                    "{}\t{}\t{}\t{}\t{}\t{}",
                    h(&origin_str),
                    h(&w.rpid()),
                    h(&w.origins().join(",")),
                    h(&w.push_contact()),
                    w.device_limit(),
                    h(&join_prefixes(&w.proxy_networks())),
                )
            }
            ["validate", name_hex] => {
                let cfg = make_validate_case(&base, &text(name_hex));
                match cfg.validate() {
                    Ok(()) => "ok".to_string(),
                    Err(err) => format!("error\t{}", h(&err.to_string())),
                }
            }
            ["warnings", name_hex] => {
                let cfg = make_warnings_case(&base, &text(name_hex));
                h(&cfg.warnings().join("\n"))
            }
            ["redact", raw_hex] => {
                let mut cfg = base.clone();
                cfg.database_url = text(raw_hex);
                h(&cfg.redacted_database_url())
            }
            ["summary", name_hex] => {
                let name = text(name_hex);
                let cfg = match name.as_str() {
                    "dev-default" => base.clone(),
                    "redacted-sample" => {
                        let mut c = base.clone();
                        c.server_name = "noxa".into();
                        c.database_url =
                            "postgres://db-user:db-password@db:5432/noxa?sslmode=verify-full&token=db-token"
                                .into();
                        c.webrtc.ice_servers =
                            vec!["turn:ice-user:ice-password@turn.example.com:3478".into()];
                        c
                    }
                    _ => panic!("unknown summary case: {name}"),
                };
                h(&cfg.summary())
            }
            ["shield", name_hex] => {
                let name = text(name_hex);
                let mut cfg = Config::default();
                match name.as_str() {
                    "default" => cfg = base.clone(),
                    "zero" => {
                        cfg.ingress_shield = String::new();
                        cfg.ingress_shield_arrivals = 0;
                        cfg.ingress_shield_distinct_ips = 0;
                        cfg.ingress_shield_difficulty = 0;
                        cfg.ingress_shield_hold = GoDuration::ZERO;
                    }
                    "small-arrivals" => {
                        cfg.ingress_shield = String::new();
                        cfg.ingress_shield_arrivals = 4;
                        cfg.ingress_shield_distinct_ips = 0;
                        cfg.ingress_shield_difficulty = 0;
                        cfg.ingress_shield_hold = GoDuration::ZERO;
                    }
                    "explicit" => {
                        cfg.ingress_shield = INGRESS_SHIELD_AUTO.into();
                        cfg.ingress_shield_arrivals = 50;
                        cfg.ingress_shield_distinct_ips = 12;
                        cfg.ingress_shield_difficulty = 20;
                        cfg.ingress_shield_hold = GoDuration::from_mins(10);
                    }
                    _ => panic!("unknown shield case: {name}"),
                }
                let s = cfg.ingress_shield_settings();
                format!(
                    "{}\t{}\t{}\t{}\t{}",
                    h(&s.mode),
                    s.arrivals,
                    s.distinct_ips,
                    s.difficulty,
                    h(&s.hold.to_string()),
                )
            }
            ["load", name_hex] => {
                let name = text(name_hex);
                match run_load_case(&name) {
                    Ok(cfg) => {
                        let fields = format!(
                            "summary={}|echo={}:{}|min={}|hist={}|rec={}:{}:{}:{}|qcidrs={}|ext={}|grace={}|warn={}",
                            cfg.summary(),
                            cfg.echo_channel_enabled,
                            cfg.echo_channel_name,
                            cfg.client_min_version,
                            cfg.chat_legacy_history,
                            cfg.recording.format,
                            cfg.recording.max_concurrent,
                            cfg.recording.max_seconds,
                            cfg.recording.windows_acl_ready,
                            cfg.query_allowed_cidrs.join(","),
                            cfg.webrtc.external_ips.join(","),
                            cfg.shutdown_grace_period,
                            cfg.warnings().join("\n"),
                        );
                        format!("ok\t{}", h(&fields))
                    }
                    Err(err) => {
                        if want == "parse_error" {
                            "parse_error".to_string()
                        } else {
                            format!("error\t{}", h(&err.to_string()))
                        }
                    }
                }
            }
            _ => panic!("line {line_number}: not a line this test knows"),
        };
        assert_eq!(got, want, "line {line_number}: {call}");
        read += 1;
    }
    assert_eq!(read, golden.bytes().filter(|&b| b == b'\n').count());
    println!("golden config: {read} lines");
}
