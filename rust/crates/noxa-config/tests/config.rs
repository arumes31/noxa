//! Unit tests ported from internal/config/*_test.go:
//! config_test.go, client_minimum_test.go, download_origin_test.go,
//! echo_test.go, lifetime_test.go, ports_test.go, turn_proxy_test.go,
//! web_test.go, webrtc_network_test.go, and config_fuzz_test.go seeds.

use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use noxa_config::{
    Config, DEFAULT_CONTROL_PORT, DEFAULT_FILE_ADDR, DEFAULT_FILE_PORT, DEFAULT_GRPC_ADDR,
    DEFAULT_GRPC_PORT, DEFAULT_HEALTH_ADDR, DEFAULT_HEALTH_PORT, DEFAULT_MAX_DEVICES_PER_ACCOUNT,
    DEFAULT_QUERY_ADDR, DEFAULT_QUERY_PORT, DEFAULT_QUERY_SSH_ADDR, DEFAULT_QUERY_SSH_PORT,
    DEFAULT_TCP_ADDR, DEFAULT_TURN_PORT, DEFAULT_TURN_RELAY_MAX, DEFAULT_TURN_RELAY_MIN,
    DEFAULT_TURN_TLS_PORT, DEFAULT_UDP_ADDR, DEFAULT_UDP_PORT, DEFAULT_WEB_ADDR, GoDuration,
    MAX_SHUTDOWN_GRACE_PERIOD, MIN_AUDIT_PARTITION_RETENTION_MONTHS, TurnConfig, WebConfig,
    decode_yaml_with_env, load_from_dir_and_env, parse_go_duration, parse_query_allowed_cidrs,
    validate_https_origin, validate_production_database_url,
};

const REPO_ROOT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../..");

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

fn dev_default() -> Config {
    let tmp = TempDir::new("noxa-cfg-default");
    load_from_dir_and_env(&tmp.0, None, &[("NOXA_DEV_MODE".into(), "true".into())]).expect("load")
}

#[test]
fn load_from_env() {
    let tmp = TempDir::new("noxa-cfg-env");
    let env: Vec<(String, String)> = [
        ("NOXA_SERVER_NAME", "env-server"),
        ("NOXA_LOG_LEVEL", "warn"),
        ("NOXA_DEV_MODE", "false"),
        ("NOXA_SERVER_PASSWORD", "env-server-password"),
        ("NOXA_TCP_ADDR", ":11111"),
        ("NOXA_UDP_ADDR", ":22222"),
        ("NOXA_GRPC_ADDR", "127.0.0.1:33333"),
        ("NOXA_QUERY_ADDR", ":44444"),
        ("NOXA_QUERY_ALLOW_REMOTE", "true"),
        ("NOXA_METRICS_ALLOW_REMOTE", "true"),
        ("NOXA_PPROF_ENABLED", "true"),
        ("NOXA_SHUTDOWN_TIMEOUT", "45s"),
        (
            "NOXA_DATABASE_URL",
            "postgres://user:pass@db:5432/x?sslmode=verify-full",
        ),
        ("NOXA_MAX_CLIENTS", "512"),
        ("NOXA_VIDEO_MAX_BITRATE", "3000000"),
        ("NOXA_VIDEO_MAX_WIDTH", "1920"),
        ("NOXA_VIDEO_MAX_HEIGHT", "1080"),
        ("NOXA_RECORDING_MAX_CONCURRENT", "7"),
        ("NOXA_RECORDING_MAX_SECONDS", "600"),
        ("NOXA_RECORDING_WINDOWS_ACL_READY", "true"),
    ]
    .into_iter()
    .map(|(k, v)| (k.into(), v.into()))
    .collect();

    let cfg = load_from_dir_and_env(&tmp.0, None, &env).expect("load");
    assert_eq!(cfg.server_name, "env-server");
    assert_eq!(cfg.log_level, "warn");
    assert!(!cfg.dev_mode);
    assert_eq!(cfg.tcp_addr, ":11111");
    assert_eq!(cfg.udp_addr, ":22222");
    assert_eq!(cfg.grpc_addr, "127.0.0.1:33333");
    assert_eq!(cfg.query_addr, ":44444");
    assert!(cfg.query_allow_remote);
    assert!(cfg.metrics_allow_remote);
    assert!(cfg.pprof_enabled);
    assert_eq!(cfg.shutdown_timeout, GoDuration::from_secs(45));
    assert_eq!(
        cfg.database_url,
        "postgres://user:pass@db:5432/x?sslmode=verify-full"
    );
    assert_eq!(cfg.max_clients, 512);
    assert_eq!(cfg.video_max_bitrate, 3_000_000);
    assert_eq!(cfg.video_max_width, 1920);
    assert_eq!(cfg.video_max_height, 1080);
    assert_eq!(cfg.recording.max_concurrent, 7);
    assert_eq!(cfg.recording.max_seconds, 600);
    assert!(cfg.recording.windows_acl_ready);
}

#[test]
fn load_defaults() {
    let tmp = TempDir::new("noxa-cfg-defaults");
    assert!(
        load_from_dir_and_env(&tmp.0, None, &[]).is_err(),
        "implicit production startup accepted development credentials"
    );
    let cfg = dev_default();
    assert_eq!(cfg.server_name, "noXa");
    assert_eq!(cfg.tcp_addr, DEFAULT_TCP_ADDR);
    assert_eq!(cfg.udp_addr, DEFAULT_UDP_ADDR);
    assert_eq!(cfg.grpc_addr, DEFAULT_GRPC_ADDR);
    assert_eq!(cfg.health_addr, DEFAULT_HEALTH_ADDR);
    assert_eq!(cfg.query_addr, DEFAULT_QUERY_ADDR);
    assert_eq!(cfg.query_ssh_addr, DEFAULT_QUERY_SSH_ADDR);
    assert_eq!(cfg.file_addr, DEFAULT_FILE_ADDR);
    assert_eq!(cfg.max_clients, 1024);
    assert!(cfg.echo_channel_enabled);
    assert_eq!(cfg.echo_channel_name, "Echo Test");
    assert_eq!(cfg.file_max_connections, 128);
    assert_eq!(cfg.shutdown_timeout, GoDuration::from_secs(30));
    assert_eq!(cfg.log_level, "info");
    assert!(cfg.dev_mode);
    assert!(!cfg.query_allow_remote && !cfg.metrics_allow_remote && !cfg.pprof_enabled);
    assert!(!cfg.webrtc.ice_servers.is_empty());
    assert_eq!(cfg.recording.max_seconds, 14400);
    assert_eq!(cfg.recording.max_concurrent, 16);
    assert!(!cfg.recording.windows_acl_ready);
    assert_eq!(cfg.channel_temp_lifetime_seconds, 60);
    assert!(!cfg.web.enabled);
    assert_eq!(cfg.web.addr, DEFAULT_WEB_ADDR);
    assert_eq!(cfg.web.max_devices_per_account, 10);
}

#[test]
fn load_rejects_invalid_file_quiet_hours() {
    for (env, val) in [
        ("NOXA_FILE_QUIET_HOURS_START", "-1"),
        ("NOXA_FILE_QUIET_HOURS_START", "24"),
        ("NOXA_FILE_QUIET_HOURS_END", "-1"),
        ("NOXA_FILE_QUIET_HOURS_END", "24"),
    ] {
        let tmp = TempDir::new("noxa-cfg-quiet");
        assert!(
            load_from_dir_and_env(
                &tmp.0,
                None,
                &[
                    ("NOXA_DEV_MODE".into(), "true".into()),
                    (env.into(), val.into())
                ]
            )
            .is_err()
        );
    }
}

#[test]
fn load_from_yaml() {
    let tmp = TempDir::new("noxa-cfg-yaml");
    let yaml = r#"server_name: yaml-server
tcp_addr: ":20011"
udp_addr: ":19987"
max_clients: 256
dev_mode: false
server_password: "yaml-server-password"
log_level: "error"
database_url: "postgres://app:secret@db:5432/noxa?sslmode=verify-full"
webrtc:
  enable_av1: true
  ice_servers:
    - "stun:stun.example.com:19302"
recording:
  max_concurrent: 6
  windows_acl_ready: true
"#;
    fs::write(tmp.0.join("config.yaml"), yaml).expect("write");
    let cfg = load_from_dir_and_env(&tmp.0, None, &[]).expect("load");
    assert_eq!(cfg.server_name, "yaml-server");
    assert_eq!(cfg.tcp_addr, ":20011");
    assert_eq!(cfg.udp_addr, ":19987");
    assert_eq!(cfg.max_clients, 256);
    assert!(!cfg.dev_mode);
    assert_eq!(cfg.log_level, "error");
    assert!(cfg.webrtc.enable_av1);
    assert_eq!(cfg.webrtc.ice_servers, vec!["stun:stun.example.com:19302"]);
    assert_eq!(cfg.recording.max_concurrent, 6);
    assert!(cfg.recording.windows_acl_ready);
}

#[test]
fn repository_sample_config_loads() {
    let repo = PathBuf::from(REPO_ROOT);
    let cfg = load_from_dir_and_env(&repo, None, &[]).expect("load sample config.yaml");
    assert_eq!(cfg.chat_max_length, 4096);
    assert_eq!(cfg.query_addr, DEFAULT_QUERY_ADDR);
    assert!(cfg.file_tls_enabled);
}

#[test]
fn validate_database_url_parse_error_omits_password() {
    for dev in [true, false] {
        let mut cfg = dev_default();
        cfg.dev_mode = dev;
        cfg.database_url = "postgres://app:s3cr3t-pw@db:bad/noxa".into();
        let err = cfg.validate().unwrap_err().to_string();
        assert!(err.contains("database_url is invalid"), "{err}");
        assert!(!err.contains("s3cr3t-pw"), "leaked password: {err}");
    }
}

#[test]
fn validate_production_database_tls_modes_and_ambiguous_options() {
    for mode in ["require", "verify-ca", "verify-full"] {
        let mut cfg = dev_default();
        cfg.dev_mode = false;
        cfg.server_password = "server-password".into();
        cfg.database_url = format!("postgres://app:secret@db:5432/noxa?sslmode={mode}");
        assert_eq!(cfg.validate().is_ok(), mode == "verify-full");
    }
    for query in [
        "sslmode=verify-full&sslmode=disable",
        "sslmode=verify-full&sslmode=verify-full",
        "sslmode=verify-full&password=override",
        "sslmode=verify-full&host=other",
        "sslmode=verify-full&bad=%xx",
        "sslmode=VERIFY-FULL",
        "sslmode=verify-ca",
        "sslmode=require",
    ] {
        assert!(
            validate_production_database_url(&format!("postgres://app:secret@db/noxa?{query}"))
                .is_err(),
            "accepted ambiguous query: {query}"
        );
    }
    validate_production_database_url(
        "postgres://app:secret@db/noxa?sslmode=verify-full&sslrootcert=%2Fcerts%2Fca.pem",
    )
    .expect("valid sslrootcert");
}

#[test]
fn client_minimum_and_recommended_configuration() {
    for min in ["0.0.0", "0.5.94", "9.9.9", "0.5.94-rc.1+build"] {
        let yaml = format!("dev_mode: true\nclient_min_version: '{min}'\n");
        let cfg = decode_yaml_with_env(Some(yaml.as_bytes()), &[], "0.7.1").expect(min);
        assert_eq!(cfg.client_min_version, min);
    }
    for bad in ["", "9.9.9.9", "latest", "0.5", "0.05.94", "0.5.94-01"] {
        let yaml = format!("dev_mode: true\nclient_min_version: '{bad}'\n");
        let err = decode_yaml_with_env(Some(yaml.as_bytes()), &[], "0.7.1")
            .unwrap_err()
            .to_string();
        assert!(err.contains("client_min_version"), "{bad}: {err}");
    }

    // Unknown server fails startup validation for 9.9.9, passes for 0.0.0.
    let err = decode_yaml_with_env(
        Some(b"dev_mode: true\nclient_min_version: '9.9.9'\n"),
        &[],
        "unknown",
    )
    .unwrap_err()
    .to_string();
    assert!(err.contains("client_min_version"));
    decode_yaml_with_env(
        Some(b"dev_mode: true\nclient_min_version: '0.0.0'\n"),
        &[],
        "unknown",
    )
    .expect("0.0.0 ok with unknown server");

    // Empty NOXA_CLIENT_MIN_VERSION overrides strict YAML and fails.
    let tmp = TempDir::new("noxa-cfg-cmin");
    fs::write(tmp.0.join("config.yaml"), "client_min_version: '0.5.94'\n").expect("write");
    let ok = load_from_dir_and_env(
        &tmp.0,
        None,
        &[
            ("NOXA_DEV_MODE".into(), "true".into()),
            ("NOXA_CLIENT_MIN_VERSION".into(), "0.0.0".into()),
        ],
    )
    .expect("opt-out");
    assert_eq!(ok.client_min_version, "0.0.0");
    assert!(
        load_from_dir_and_env(
            &tmp.0,
            None,
            &[
                ("NOXA_DEV_MODE".into(), "true".into()),
                ("NOXA_CLIENT_MIN_VERSION".into(), String::new()),
            ]
        )
        .is_err()
    );

    // Client recommended
    for rec in ["", "none", "0.6.1", "v0.6.1-rc.1"] {
        let yaml = format!("dev_mode: true\nclient_recommended_version: '{rec}'\n");
        let cfg = decode_yaml_with_env(Some(yaml.as_bytes()), &[], "0.7.1").expect(rec);
        assert_eq!(cfg.client_recommended_version, rec);
    }
    assert!(
        decode_yaml_with_env(
            Some(b"dev_mode: true\nclient_recommended_version: latest\n"),
            &[],
            "0.7.1"
        )
        .is_err()
    );
}

#[test]
fn download_origin_and_trusted_proxies() {
    for valid in [
        "https://files.example",
        "https://files.example:8443/",
        "https://[2001:db8::1]:443",
        "https://127.0.0.1:12337",
    ] {
        assert!(validate_https_origin(valid).is_ok(), "{valid}");
    }
    for invalid in [
        "",
        "http://files.example",
        "https://user:secret@files.example",
        "https://files.example/path",
        "https://files.example/%2f",
        "https://files.example?",
        "https://files.example#",
        "https://files.example:0",
        "https://files.example:65536",
        "https://files.example:",
        "https://0.0.0.0",
        "https://[::]",
        "https://[fe80::1%25en0]",
        " https://files.example",
        "https://bad_host.example",
    ] {
        assert!(validate_https_origin(invalid).is_err(), "{invalid}");
    }

    let mut cfg = dev_default();
    cfg.download_public_origin = "https://files.example".into();
    assert!(cfg.validate().is_err());
    cfg.health_trusted_proxies = vec!["172.18.0.2/32".into(), "2001:db8::2/128".into()];
    cfg.validate().expect("trusted proxies valid");
    assert_eq!(cfg.health_proxy_networks().len(), 2);
    for raw in [
        "0.0.0.0/0",
        "::/0",
        "172.18.0.2/24",
        "not-a-network",
        "::ffff:172.18.0.2/128",
    ] {
        cfg.health_trusted_proxies = vec![raw.into()];
        assert!(cfg.validate().is_err(), "{raw}");
        assert!(cfg.health_proxy_networks().is_empty(), "{raw}");
    }
    cfg.health_trusted_proxies.clear();
    cfg.health_tls_enabled = true;
    cfg.validate().expect("health tls valid");
}

#[test]
fn echo_and_lifetime_env() {
    let tmp = TempDir::new("noxa-cfg-echo");
    fs::write(
        tmp.0.join("config.yaml"),
        "echo_channel_enabled: true\necho_channel_name: Custom Echo\n",
    )
    .expect("write");
    let cfg = load_from_dir_and_env(
        &tmp.0,
        None,
        &[
            ("NOXA_DEV_MODE".into(), "true".into()),
            ("NOXA_ECHO_CHANNEL_ENABLED".into(), "false".into()),
            ("NOXA_ECHO_CHANNEL_NAME".into(), String::new()),
        ],
    )
    .expect("load");
    assert!(!cfg.echo_channel_enabled);
    assert_eq!(cfg.echo_channel_name, "Custom Echo");

    for (val, want) in [("5", 5), ("0", 0), ("-1", -1)] {
        let tmp2 = TempDir::new("noxa-cfg-life");
        let cfg = load_from_dir_and_env(
            &tmp2.0,
            None,
            &[
                ("NOXA_DEV_MODE".into(), "true".into()),
                ("NOXA_CHANNEL_TEMP_LIFETIME_SECONDS".into(), val.into()),
            ],
        )
        .expect("load");
        assert_eq!(cfg.channel_temp_lifetime_seconds, want);
    }
}

#[test]
fn default_product_ports_stay_in_custom_range() {
    let ports = [
        ("control", DEFAULT_CONTROL_PORT),
        ("udp", DEFAULT_UDP_PORT),
        ("query", DEFAULT_QUERY_PORT),
        ("file", DEFAULT_FILE_PORT),
        ("health", DEFAULT_HEALTH_PORT),
        ("grpc", DEFAULT_GRPC_PORT),
        ("query ssh", DEFAULT_QUERY_SSH_PORT),
        ("turn", DEFAULT_TURN_PORT),
        ("turn tls", DEFAULT_TURN_TLS_PORT),
    ];
    let mut seen: HashMap<u16, &str> = HashMap::new();
    for (name, port) in ports {
        assert!((12333..=12366).contains(&port), "{name} {port}");
        assert!(seen.insert(port, name).is_none(), "duplicate port {port}");
    }
    const {
        assert!(DEFAULT_TURN_RELAY_MIN >= 12333 && DEFAULT_TURN_RELAY_MAX <= 12366);
        assert!(DEFAULT_TURN_RELAY_MIN <= DEFAULT_TURN_RELAY_MAX);
    }
}

#[test]
fn turn_proxy_configuration() {
    let valid = TurnConfig {
        managed: true,
        listen_addr: "0.0.0.0:12340".into(),
        tls_proxy_listen_addr: "10.12.0.3:12341".into(),
        tls_proxy_trusted_ips: vec!["10.12.0.2".into()],
        ..TurnConfig::default()
    };
    assert!(valid.validate_tls_proxy().is_empty());
    assert!(TurnConfig::default().validate_tls_proxy().is_empty());

    for bind in [
        "",
        ":12341",
        "0.0.0.0:12341",
        "8.8.8.8:12341",
        "proxy:12341",
        "10.12.0.3:0",
        "[::]:12341",
    ] {
        let mut c = valid.clone();
        c.tls_proxy_listen_addr = bind.into();
        assert!(!c.validate_tls_proxy().is_empty(), "accepted bind {bind:?}");
    }
    for peers in [
        vec![],
        vec!["10.12.0.0/24"],
        vec!["0.0.0.0"],
        vec!["8.8.8.8"],
        vec!["localhost"],
        vec!["::ffff:10.12.0.2"],
    ] {
        let mut c = valid.clone();
        c.tls_proxy_trusted_ips = peers.into_iter().map(String::from).collect();
        assert!(!c.validate_tls_proxy().is_empty());
    }
    let mut unmanaged = valid;
    unmanaged.managed = false;
    assert!(!unmanaged.validate_tls_proxy().is_empty());
}

#[test]
fn web_config_validation_and_helpers() {
    let valid = WebConfig {
        enabled: true,
        addr: DEFAULT_WEB_ADDR.into(),
        public_url: "https://chat.example".into(),
        trusted_proxies: vec!["10.0.0.0/8".into()],
        max_devices_per_account: 10,
        ws_connections_per_ip: 8,
        ws_attempts_per_minute: 30,
        push_enabled: false,
        ..WebConfig::default()
    };
    assert!(valid.validate().is_empty());

    let disabled = WebConfig {
        max_devices_per_account: 0,
        ..WebConfig::default()
    };
    assert!(disabled.validate().is_empty());
    assert_eq!(disabled.device_limit(), DEFAULT_MAX_DEVICES_PER_ACCOUNT);

    let mut o = valid;
    o.public_url = "https://Chat.Example:8443".into();
    o.allowed_origins = vec!["https://app.example".into()];
    assert_eq!(o.rpid(), "chat.example");
    assert_eq!(
        o.origins(),
        vec!["https://chat.example:8443", "https://app.example"]
    );
}

#[test]
fn webrtc_network_validation_and_env() {
    let cfg = decode_yaml_with_env(
        Some(b"dev_mode: true\n"),
        &[
            ("NOXA_WEBRTC_UDP_ADDR".into(), ":12341".into()),
            (
                "NOXA_WEBRTC_EXTERNAL_IPS".into(),
                "203.0.113.10,100.64.0.10".into(),
            ),
        ],
        "0.7.1",
    )
    .expect("webrtc env");
    assert_eq!(cfg.webrtc.udp_addr, ":12341");
    assert_eq!(cfg.webrtc.external_ips.len(), 2);

    for (addr, ips) in [
        (":65536", vec![]),
        ("[::1]:12341", vec![]),
        ("[::ffff:127.0.0.1]:12341", vec![]),
        ("localhost:12341", vec![]),
        ("", vec!["203.0.113.10"]),
        (":12341", vec!["example.com"]),
        (":12341", vec!["::1"]),
    ] {
        let mut c = dev_default();
        c.webrtc.udp_addr = addr.into();
        c.webrtc.external_ips = ips.into_iter().map(String::from).collect();
        assert!(c.validate().is_err(), "accepted {addr:?}");
    }
}

#[test]
fn obsolete_redis_and_shutdown_and_audit_and_cidrs() {
    let tmp = TempDir::new("noxa-cfg-redis");
    fs::write(
        tmp.0.join("config.yaml"),
        "dev_mode: true\nredis_addr: \"redis:6379\"\nredis_enabled: true\nredis_dial_timeout: 0s\nredis_tls_server_name: redis.example.test\n",
    )
    .expect("write");
    let cfg = load_from_dir_and_env(
        &tmp.0,
        None,
        &[
            ("NOXA_REDIS_ADDR".into(), "redis:6379".into()),
            ("NOXA_REDIS_PASSWORD".into(), "obsolete-redis-secret".into()),
        ],
    )
    .expect("load");
    let all_warnings = cfg.warnings();
    let redis_warnings: Vec<&String> = all_warnings
        .iter()
        .filter(|w| w.contains("Redis"))
        .collect();
    assert_eq!(redis_warnings.len(), 1);
    for name in [
        "redis_addr",
        "redis_enabled",
        "redis_dial_timeout",
        "redis_tls_server_name",
        "NOXA_REDIS_ADDR",
        "NOXA_REDIS_PASSWORD",
    ] {
        assert!(redis_warnings[0].contains(name), "missing {name}");
    }
    assert!(!redis_warnings[0].contains("obsolete-redis-secret"));

    let mut base = dev_default();
    assert_eq!(base.shutdown_grace_period, GoDuration::ZERO);
    base.shutdown_grace_period = MAX_SHUTDOWN_GRACE_PERIOD;
    base.validate().expect("max grace ok");
    base.shutdown_grace_period = GoDuration::from_nanos(MAX_SHUTDOWN_GRACE_PERIOD.as_nanos() + 1);
    assert!(base.validate().is_err());

    let mut audit = dev_default();
    for m in [-1, 1, MIN_AUDIT_PARTITION_RETENTION_MONTHS - 1, 1201] {
        audit.audit_partition_retention_months = m;
        assert!(audit.validate().is_err());
    }
    for m in [0, MIN_AUDIT_PARTITION_RETENTION_MONTHS, 24] {
        audit.audit_partition_retention_months = m;
        audit.validate().expect("valid months");
    }

    let prefixes =
        parse_query_allowed_cidrs(&["10.0.0.0/8".into(), String::new(), "2001:db8::/32".into()])
            .expect("cidrs");
    assert_eq!(prefixes.len(), 2);
}

#[test]
fn fuzz_seeds_and_duration_formatting() {
    for seed in [
        &b""[..],
        b"dev_mode: true\nlog_level: INFO\nchat_legacy_history: PURGE\n",
        b"log_level: INFO\nchat_legacy_history: PURGE\nrecording:\n  format: WEBM\n",
        b"turn:\n  secret: example\n  realm: noxa\n  uris: [turn:turn.example:3478?transport=udp]\nwebrtc:\n  ice_servers: [stun:stun.example:3478]\n",
        b"recording:\n  enabled: true\n  format: MP4\n  video_args: [-c:v, copy]\n  audio_args: [-c:a, copy]\n",
        b"log_level: [not, a, scalar]\nturn: [not, a, mapping]\n",
        b"shared: &shared\n  format: webm\nrecording: *shared\n",
        b"redis_dial_timeout: 5s\nturn:\n  credentials_ttl: 24h\n",
        b"recording: [\n",
        &[0xff, 0xfe, 0xfd],
    ] {
        let first = decode_yaml_with_env(Some(seed), &[], "0.7.1");
        let second = decode_yaml_with_env(Some(seed), &[], "0.7.1");
        assert_eq!(first, second);
        if let Ok(cfg) = first {
            assert_eq!(cfg.log_level, cfg.log_level.trim().to_lowercase());
            assert_eq!(
                cfg.chat_legacy_history,
                cfg.chat_legacy_history.trim().to_lowercase()
            );
            assert_eq!(
                cfg.recording.format,
                cfg.recording.format.trim().to_lowercase()
            );
            cfg.validate_with_server_version("0.7.1").expect("valid");
        }
    }

    for (raw, fmt) in [
        ("0", "0s"),
        ("30s", "30s"),
        ("5m", "5m0s"),
        ("1h", "1h0m0s"),
        ("24h", "24h0m0s"),
        ("720h", "720h0m0s"),
        ("-1s", "-1s"),
        ("1.5s", "1.5s"),
        ("250ms", "250ms"),
        ("100us", "100µs"),
        ("50ns", "50ns"),
    ] {
        assert_eq!(parse_go_duration(raw).expect(raw).to_string(), fmt);
    }
}

#[test]
fn validate_recording_fails_closed_without_windows_acl_acknowledgement() {
    let mut cfg = dev_default();
    cfg.recording.enabled = true;
    cfg.recording.windows_acl_ready = false;
    let result = cfg.validate();
    if cfg!(windows) {
        let err = result
            .expect_err("Validate() should fail without Windows ACL acknowledgement")
            .to_string();
        assert!(
            err.contains("recording.windows_acl_ready"),
            "Validate() = {err:?}, want Windows ACL acknowledgement error"
        );
    } else {
        result.expect("recording without windows_acl_ready is allowed on non-Windows");
    }
}

#[test]
fn regression_origin_double_brackets_and_empty_ipv6_zone() {
    for invalid in [
        "https://[[2001:db8::1]",
        "https://[[[2001:db8::1]:443",
        "https://[fe80::1%25]",
    ] {
        assert!(
            validate_https_origin(invalid).is_err(),
            "accepted invalid origin {invalid:?}"
        );
    }
}

#[test]
fn regression_partial_query_parsing_and_force_query_redaction() {
    // Managed turns: with UDP transport + malformed extra escape must still be rejected.
    let mut cfg = dev_default();
    cfg.webrtc.udp_addr = ":12341".into();
    cfg.turn.managed = true;
    cfg.turn.credentials_ttl = GoDuration::HOUR;
    cfg.turn.public_ip = "203.0.113.1".into();
    cfg.turn.tls_proxy_listen_addr = "10.12.0.3:12341".into();
    cfg.turn.tls_proxy_trusted_ips = vec!["10.12.0.2".into()];
    cfg.turn.uris = vec!["turns:turn.example:12341?transport=udp&x=%zz".into()];
    let err = cfg
        .validate()
        .expect_err("UDP transport with trailing bad escape must be rejected")
        .to_string();
    assert!(
        err.contains("managed turns: requires TCP transport"),
        "unexpected error: {err}"
    );

    // redact_url keeps valid non-sensitive params when another param has a bad escape.
    let mut r = dev_default();
    r.database_url = "postgres://u:p@db:5432/noxa?sslmode=verify-full&token=secret&bad=%zz".into();
    assert_eq!(
        r.redacted_database_url(),
        "postgres://db:5432/noxa?sslmode=verify-full"
    );

    // redact_url preserves bare trailing '?' (force_query) matching Go's url.URL.String().
    r.database_url = "postgres://u:p@db:5432/noxa?".into();
    assert_eq!(r.redacted_database_url(), "postgres://db:5432/noxa?");
}

#[test]
fn regression_env_override_on_null_yaml_section() {
    let cfg = decode_yaml_with_env(
        Some(b"dev_mode: true\nweb:\n"),
        &[
            ("NOXA_WEB_ENABLED".into(), "true".into()),
            ("NOXA_WEB_PUBLIC_URL".into(), "https://chat.example".into()),
            ("NOXA_WEB_TRUSTED_PROXIES".into(), "10.0.0.0/8".into()),
        ],
        "0.7.1",
    )
    .expect("env overrides on null web section");
    assert!(cfg.web.enabled);
    assert_eq!(cfg.web.public_url, "https://chat.example");
    assert_eq!(cfg.web.trusted_proxies, vec!["10.0.0.0/8"]);
}

#[test]
fn regression_yaml_null_preserves_defaults_while_empty_string_overrides() {
    let yaml = b"dev_mode: true
server_name: null
tls_enabled: null
max_clients: null
shutdown_timeout: null
turn:
  relay_min_port: null
webrtc:
  ice_servers: null
";
    let cfg = decode_yaml_with_env(Some(yaml), &[], "0.7.1").expect("null preserves defaults");
    let defaults = Config::default();
    assert_eq!(cfg.server_name, defaults.server_name);
    assert_eq!(cfg.tls_enabled, defaults.tls_enabled);
    assert_eq!(cfg.max_clients, defaults.max_clients);
    assert_eq!(cfg.shutdown_timeout, defaults.shutdown_timeout);
    assert_eq!(cfg.turn.relay_min_port, defaults.turn.relay_min_port);
    assert_eq!(cfg.webrtc.ice_servers, defaults.webrtc.ice_servers);

    // Explicit empty string still overrides default and fails validation where disallowed.
    let err = decode_yaml_with_env(Some(b"dev_mode: true\nserver_name: \"\"\n"), &[], "0.7.1")
        .expect_err("explicit empty server_name must override default and fail validation")
        .to_string();
    assert!(err.contains("server_name"), "{err}");
}

#[test]
fn regression_duplicate_yaml_keys_and_numeric_coercion() {
    // Exact duplicate keys and case-colliding keys must fail.
    for yaml in [
        &b"dev_mode: true\nmax_clients: 10\nmax_clients: 20\n"[..],
        b"dev_mode: true\nmax_clients: 10\nMax_Clients: 20\n",
    ] {
        assert!(
            decode_yaml_with_env(Some(yaml), &[], "0.7.1").is_err(),
            "accepted duplicate YAML keys"
        );
    }

    // Non-finite floats rejected for i64 and u16.
    for yaml in [
        &b"dev_mode: true\nmax_clients: .inf\n"[..],
        b"dev_mode: true\nmax_clients: -.inf\n",
        b"dev_mode: true\nmax_clients: .nan\n",
        b"dev_mode: true\nturn:\n  relay_min_port: .inf\n",
        b"dev_mode: true\nturn:\n  relay_min_port: .nan\n",
    ] {
        assert!(
            decode_yaml_with_env(Some(yaml), &[], "0.7.1").is_err(),
            "accepted non-finite float"
        );
    }

    // +0x hex and 0... octal strings supported by parse_go_int.
    let cfg = decode_yaml_with_env(
        Some(b"dev_mode: true\n"),
        &[
            ("NOXA_MAX_CLIENTS".into(), "+0x20".into()),
            ("NOXA_FILE_MAX_CONNECTIONS".into(), "010".into()),
        ],
        "0.7.1",
    )
    .expect("hex and octal env ints");
    assert_eq!(cfg.max_clients, 32);
    assert_eq!(cfg.file_max_connections, 8);
}

#[test]
fn regression_non_canonical_cidr_prefixes_rejected() {
    for bad in [
        "10.0.0.0/08",
        "10.0.0.0/+8",
        "2001:db8::/032",
        "2001:db8::/+32",
    ] {
        assert!(
            parse_query_allowed_cidrs(&[bad.into()]).is_err(),
            "query_allowed_cidrs accepted {bad}"
        );

        let mut cfg = dev_default();
        cfg.health_trusted_proxies = vec![bad.into()];
        assert!(
            cfg.validate().is_err(),
            "health_trusted_proxies accepted {bad}"
        );

        let mut cfg = dev_default();
        cfg.webrtc.allowed_remote_cidrs = vec![bad.into()];
        assert!(
            cfg.validate().is_err(),
            "webrtc.allowed_remote_cidrs accepted {bad}"
        );

        let mut cfg = dev_default();
        cfg.web.enabled = true;
        cfg.web.public_url = "https://chat.example".into();
        cfg.web.trusted_proxies = vec![bad.into()];
        assert!(
            cfg.validate().is_err(),
            "web.trusted_proxies accepted {bad}"
        );
    }
}
