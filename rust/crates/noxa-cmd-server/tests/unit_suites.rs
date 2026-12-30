#![forbid(unsafe_code)]

//! Complete port of all 8 Go test suites from `cmd/server/*_test.go` plus
//! managed TURN, ICE provider, event-bus metrics, and CLI tests:
//! - `assets_test.go`
//! - `echo_test.go`
//! - `lifecycle_test.go`
//! - `main_test.go`
//! - `pprof_test.go`
//! - `querylist_test.go`
//! - `queryroles_test.go`
//! - `readiness_test.go`
//! - `shutdown_grace_test.go`

use std::collections::HashMap;
use std::net::Ipv4Addr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicI32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use bytes::Bytes;
use http::{HeaderValue, Method, Request, StatusCode};
use noxa_config::{Config, GoDuration, RecordingConfig};
use noxa_eventbus::{Bus, RoleBackend as EventBusRoleBackend};
use noxa_health::{PeerInfo, Server as HealthServer, set_peer_info};
use noxa_metrics::Metrics;
use noxa_query::{
    QueryBackend as QueryBackendTrait, RoleAuditBackend, RoleBanInspectionBackend, RoleBotBackend,
    RoleBroadcastBackend, RoleChannelBackend, RoleComplaintBackend, RoleConfigBackend,
    RoleCustomMetadataBackend, RoleDeviceBackend, RoleEventBackend, RoleFilterBackend,
    RoleIngressShieldBackend, RoleInspectionBackend, RoleIntegrationBackend, RoleManagementBackend,
    RoleMediaLimitsBackend, RoleMemberDisconnectBackend, RoleMemberMoveBackend,
    RoleMemberRemovalBackend, RoleMetadataBackend, RoleRulesBackend, RoleTextBackend,
    RoleVoiceModerationBackend,
};
use noxa_server::{RolesAdminExtension, TcpServer};
use noxa_state::{Channel as StateChannel, Manager as StateManager};
use tokio::sync::{mpsc, watch};

use noxa_cmd_server::{
    CachedProbe, EchoChannelStore, QueryBackend, ReadinessComponent, ReadinessError, ServiceExit,
    dispatch_cli, ensure_echo_channel, has_flag, ice_servers_provider, join_shutdown_error,
    managed_turn_config_with_addrs, mark_channel_icons, new_readiness_checker,
    normalize_listen_addr, recorder_config, register_event_bus_metrics, register_pprof_endpoints,
    retry_once, run_shutdown_grace, start_service, unexpected_service_exit,
};

fn unique_temp_dir(prefix: &str) -> PathBuf {
    static COUNTER: AtomicUsize = AtomicUsize::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "noxa-cmd-server-{prefix}-{}-{n}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

// --- assets_test.go ---

#[test]
fn test_mark_channel_icons_uses_confined_validated_discovery() {
    let root_dir = unique_temp_dir("icons");
    let icon_dir = root_dir.join("icons");
    std::fs::create_dir(&icon_dir).expect("mkdir icons");

    let valid_png = BASE64_STANDARD
        .decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=")
        .expect("decode valid png");
    std::fs::write(icon_dir.join("1.png"), &valid_png).unwrap();
    std::fs::write(icon_dir.join("2.txt"), b"unsupported").unwrap();
    std::fs::create_dir(icon_dir.join("3.png")).unwrap();
    std::fs::write(icon_dir.join("not-a-channel.png"), b"malformed").unwrap();

    let outside_dir = unique_temp_dir("icons-outside");
    let outside = outside_dir.join("outside.png");
    std::fs::write(&outside, b"outside").unwrap();
    #[cfg(unix)]
    let _ = std::os::unix::fs::symlink(&outside, icon_dir.join("4.png"));

    std::fs::write(icon_dir.join("5.png"), &valid_png[..24]).unwrap();
    std::fs::write(icon_dir.join("6.jpg"), &valid_png).unwrap();
    let mut oversized = vec![0u8; 300 * 1024];
    oversized[..valid_png.len()].copy_from_slice(&valid_png);
    std::fs::write(icon_dir.join("7.png"), &oversized).unwrap();

    let manager = StateManager::new();
    for id in 1..=7 {
        manager.add_channel(StateChannel {
            channel_id: id,
            ..Default::default()
        });
    }

    let marked = mark_channel_icons(&root_dir, &manager).expect("mark_channel_icons");
    assert_eq!(marked, 1, "only channel 1 icon should be marked");
    for id in 1..=7 {
        let ch = manager.get_channel(id).expect("channel exists");
        assert_eq!(ch.has_icon, id == 1, "channel {id} has_icon mismatch");
    }

    let _ = std::fs::remove_dir_all(&root_dir);
    let _ = std::fs::remove_dir_all(&outside_dir);
}

// --- echo_test.go ---

struct EchoStoreStub {
    calls: AtomicI32,
    name: Mutex<String>,
    err: Mutex<Option<String>>,
}

impl EchoStoreStub {
    fn new() -> Self {
        Self {
            calls: AtomicI32::new(0),
            name: Mutex::new(String::new()),
            err: Mutex::new(None),
        }
    }
}

#[async_trait]
impl EchoChannelStore for EchoStoreStub {
    async fn ensure_echo_channel(&self, name: &str) -> Result<i64, String> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        *self.name.lock().unwrap() = name.to_owned();
        if let Some(err) = self.err.lock().unwrap().clone() {
            return Err(err);
        }
        Ok(42)
    }
}

#[tokio::test]
async fn test_ensure_echo_channel_startup_switch() {
    let mut c1 = Config::default();
    c1.echo_channel_enabled = false;
    c1.echo_channel_name = "Echo Test".to_owned();
    let mut c2 = Config::default();
    c2.echo_channel_enabled = true;
    c2.echo_channel_name = String::new();
    for cfg in [&c1, &c2] {
        let db = EchoStoreStub::new();
        let id = ensure_echo_channel(&db, cfg).await.expect("disabled ok");
        assert_eq!(id, 0);
        assert_eq!(db.calls.load(Ordering::SeqCst), 0);
    }

    let db = EchoStoreStub::new();
    let mut cfg = Config::default();
    cfg.echo_channel_enabled = true;
    cfg.echo_channel_name = "My echo".to_owned();
    let id = ensure_echo_channel(&db, &cfg).await.expect("enabled ok");
    assert_eq!(id, 42);
    assert_eq!(*db.name.lock().unwrap(), "My echo");

    *db.err.lock().unwrap() = Some("storage unavailable".to_owned());
    let err = ensure_echo_channel(&db, &cfg)
        .await
        .expect_err("must propagate provisioning error");
    assert!(err.contains("storage unavailable"), "unexpected err: {err}");
}

// --- lifecycle_test.go ---

#[tokio::test]
async fn test_start_service_reports_every_exit() {
    let (tx, mut rx) = mpsc::channel(2);
    start_service(tx.clone(), "failed service", async {
        Err("listener failed".to_owned())
    });
    start_service(tx, "clean service", async { Ok(()) });

    let mut got: HashMap<String, Option<String>> = HashMap::new();
    for _ in 0..2 {
        let exit = tokio::time::timeout(Duration::from_secs(1), rx.recv())
            .await
            .expect("timed out")
            .expect("exit");
        got.insert(exit.name, exit.err);
    }
    assert_eq!(
        got.get("failed service").and_then(|e| e.as_deref()),
        Some("listener failed")
    );
    assert!(matches!(got.get("clean service"), Some(None)));
}

#[test]
fn test_unexpected_service_exit_preserves_cause() {
    let err = unexpected_service_exit(ServiceExit {
        name: "TCP".to_owned(),
        err: Some("bind failed".to_owned()),
    });
    assert!(err.contains("TCP exited unexpectedly"));
    assert!(err.contains("bind failed"));

    let err_nil = unexpected_service_exit(ServiceExit {
        name: "health".to_owned(),
        err: None,
    });
    assert_eq!(err_nil, "health exited unexpectedly");
}

#[test]
fn test_join_shutdown_error() {
    let prior = Some("run failed".to_owned());
    let got = join_shutdown_error(prior.clone(), "TCP", Some("closed"), true);
    assert_eq!(got, prior);

    let got = join_shutdown_error(prior, "UDP", Some("close failed"), false).expect("joined");
    assert!(got.contains("run failed"));
    assert!(got.contains("shutting down UDP: close failed"));
}

#[test]
fn test_recorder_config_wiring() {
    let mut input = RecordingConfig {
        enabled: true,
        dir: "recordings-private".to_owned(),
        ffmpeg_path: "ffmpeg-custom".to_owned(),
        format: "mp4".to_owned(),
        video_args: vec!["-c:v".to_owned(), "copy".to_owned()],
        audio_args: vec!["-c:a".to_owned(), "aac".to_owned()],
        max_concurrent: 9,
        max_seconds: 60,
        windows_acl_ready: true,
    };
    let got = recorder_config(&input);
    assert!(got.enabled);
    assert_eq!(got.dir, input.dir);
    assert_eq!(got.ffmpeg_path, input.ffmpeg_path);
    assert_eq!(got.format, input.format);
    assert_eq!(got.max_concurrent, 9);
    assert_eq!(got.max_seconds, 60);
    assert!(got.windows_acl_ready);
    assert_eq!(got.video_args.as_deref(), Some(input.video_args.as_slice()));
    assert_eq!(got.audio_args.as_deref(), Some(input.audio_args.as_slice()));

    input.video_args[1] = "mutated".to_owned();
    input.audio_args[1] = "mutated".to_owned();
    assert_eq!(got.video_args.as_ref().unwrap()[1], "copy");
    assert_eq!(got.audio_args.as_ref().unwrap()[1], "aac");
}

// --- main_test.go (CLI --version / -version & has_flag) ---

#[tokio::test]
async fn test_version_flags_do_not_start_server() {
    for flag in ["--version", "-version"] {
        let mut out = Vec::new();
        let args = vec!["noxa".to_owned(), flag.to_owned()];
        dispatch_cli(&args, &mut out)
            .await
            .expect("version flag must succeed without config or DB");
        let text = String::from_utf8(out).unwrap();
        assert_eq!(text.trim(), noxa_version::string());
    }
    assert!(has_flag(
        &["noxa".to_owned(), "--reset-chat-keys".to_owned()],
        "--reset-chat-keys"
    ));
    assert!(!has_flag(&["noxa".to_owned()], "--reset-chat-keys"));
}

// --- managed_turn.go tests ---

#[test]
fn test_managed_turn_config_appends_sfu_ipv4_endpoints() {
    let mut cfg = Config::default();
    cfg.turn.allowed_peers = vec!["198.51.100.10:3478".to_owned()];
    cfg.webrtc.udp_addr = "0.0.0.0:12341".to_owned();
    cfg.webrtc.external_ips = vec!["203.0.113.5".to_owned(), "2001:db8::1".to_owned()];
    let local = [
        Ipv4Addr::new(10, 0, 0, 5),
        Ipv4Addr::LOCALHOST,
        Ipv4Addr::UNSPECIFIED,
    ];
    let out = managed_turn_config_with_addrs(&cfg, &local);
    assert_eq!(
        out.allowed_peers,
        vec![
            "198.51.100.10:3478",
            "203.0.113.5:12341",
            "10.0.0.5:12341",
            "127.0.0.1:12341",
        ]
    );
    // Input config slice is not mutated.
    assert_eq!(cfg.turn.allowed_peers.len(), 1);

    // Explicit bound IPv4 skips interface scan.
    cfg.webrtc.udp_addr = "10.1.2.3:12341".to_owned();
    cfg.webrtc.external_ips.clear();
    let explicit = managed_turn_config_with_addrs(&cfg, &local);
    assert_eq!(
        explicit.allowed_peers,
        vec!["198.51.100.10:3478", "10.1.2.3:12341"]
    );

    // Invalid port or missing port leaves allowed_peers unchanged.
    cfg.webrtc.udp_addr = "10.1.2.3:0".to_owned();
    let bad_port = managed_turn_config_with_addrs(&cfg, &local);
    assert_eq!(bad_port.allowed_peers, vec!["198.51.100.10:3478"]);
}

// --- ice_servers_provider & register_event_bus_metrics ---

#[test]
fn test_ice_servers_provider_stun_and_turn() {
    let mut cfg = Config::default();
    cfg.webrtc.ice_servers.clear();
    cfg.turn.secret.clear();
    cfg.turn.uris.clear();
    assert!(ice_servers_provider(&cfg).is_none());

    cfg.webrtc.ice_servers = vec![
        "stun:stun.example.com:3478".to_owned(),
        "turn:ignored-without-secret.example.com".to_owned(),
    ];
    cfg.turn.secret = "super-secret-turn-key".to_owned();
    cfg.turn.uris = vec!["turn:turn.example.com:3478?transport=udp".to_owned()];
    cfg.turn.credentials_ttl = GoDuration::from_hours(1);

    let provider = ice_servers_provider(&cfg).expect("provider configured");
    let servers = provider("uid-alice");
    assert_eq!(servers.len(), 2);
    assert_eq!(servers[0].urls, vec!["stun:stun.example.com:3478"]);
    assert!(servers[0].username.is_empty());
    assert_eq!(
        servers[1].urls,
        vec!["turn:turn.example.com:3478?transport=udp"]
    );
    assert!(servers[1].username.ends_with(":uid-alice"));
    assert!(!servers[1].credential.is_empty());
}

#[test]
fn test_register_event_bus_metrics_publishes_counters() {
    let metrics = Metrics::new();
    let bus = Bus::new();
    let _sub = bus.subscribe("bot-1", &[], 16).expect("subscribe");
    bus.publish("user_joined", br#"{"client_id":"c-1"}"#);
    register_event_bus_metrics(&metrics, bus.clone());

    let scrape = metrics.handle_scrape(None);
    assert_eq!(scrape.status, 200);
    assert!(scrape.body.contains("noxa_eventbus_subscribers 1"));
    assert!(scrape.body.contains("noxa_eventbus_published_total 1"));
    assert!(scrape.body.contains("noxa_eventbus_dropped_total 0"));
    assert!(scrape.body.contains("noxa_eventbus_evicted_total 0"));
}

// --- pprof_test.go ---

#[tokio::test]
async fn test_pprof_endpoints_are_opt_in_and_loopback_only() {
    let make_req = |method: Method, uri: &str, remote: &str, headers: &[(&str, &str)]| {
        let mut req = Request::builder()
            .method(method)
            .uri(uri)
            .body(Bytes::new())
            .unwrap();
        for &(k, v) in headers {
            req.headers_mut().insert(
                http::header::HeaderName::from_bytes(k.as_bytes()).unwrap(),
                HeaderValue::from_str(v).unwrap(),
            );
        }
        set_peer_info(
            &mut req,
            PeerInfo {
                remote_addr: remote.to_owned(),
                is_tls: false,
            },
        );
        req
    };

    let disabled = HealthServer::new("127.0.0.1:0", None);
    register_pprof_endpoints(&disabled, false);
    let resp = (disabled.handler())(make_req(
        Method::GET,
        "/debug/pprof/",
        "127.0.0.1:1234",
        &[],
    ))
    .await;
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);

    let enabled = HealthServer::new("127.0.0.1:0", None);
    register_pprof_endpoints(&enabled, true);
    for path in ["/debug/pprof/", "/debug/pprof/cmdline"] {
        let resp = (enabled.handler())(make_req(Method::GET, path, "127.0.0.1:1234", &[])).await;
        assert_eq!(resp.status(), StatusCode::OK, "local GET {path} failed");
    }
    for path in [
        "/debug/pprof/goroutine?debug=1",
        "/debug/pprof/profile",
        "/debug/pprof/trace",
    ] {
        let resp = (enabled.handler())(make_req(Method::GET, path, "127.0.0.1:1234", &[])).await;
        assert_eq!(resp.status(), StatusCode::NOT_IMPLEMENTED, "{path}");
    }

    let remote_resp = (enabled.handler())(make_req(
        Method::GET,
        "/debug/pprof/",
        "192.0.2.10:1234",
        &[
            ("x-forwarded-for", "127.0.0.1"),
            ("forwarded", "for=127.0.0.1"),
        ],
    ))
    .await;
    assert_eq!(remote_resp.status(), StatusCode::FORBIDDEN);

    let post_resp = (enabled.handler())(make_req(
        Method::POST,
        "/debug/pprof/",
        "127.0.0.1:1234",
        &[],
    ))
    .await;
    assert_eq!(post_resp.status(), StatusCode::METHOD_NOT_ALLOWED);
}

// --- querylist_test.go ---

#[test]
fn test_list_channels_total_order() {
    let sm = StateManager::new();
    sm.add_channel(StateChannel {
        channel_id: 1,
        name: "Root".to_owned(),
        order_index: 5,
        ..Default::default()
    });
    sm.add_channel(StateChannel {
        channel_id: 2,
        name: "First".to_owned(),
        order_index: 1,
        ..Default::default()
    });
    for id in [30, 10, 20] {
        sm.add_channel(StateChannel {
            channel_id: id,
            parent_id: 1,
            name: "Child".to_owned(),
            order_index: 0,
            ..Default::default()
        });
    }

    let want = [2i64, 1, 10, 20, 30];
    for _ in 0..20 {
        let got: Vec<i64> = sm
            .channel_tree_ordered()
            .into_iter()
            .map(|c| c.channel_id)
            .collect();
        assert_eq!(got, want);
    }
}

// --- queryroles_test.go ---

#[test]
fn test_query_backend_implements_every_role_feature() {
    fn assert_all_role_traits<T>()
    where
        T: QueryBackendTrait
            + RoleIntegrationBackend
            + RoleAuditBackend
            + RoleBotBackend
            + RoleBanInspectionBackend
            + RoleBroadcastBackend
            + RoleChannelBackend
            + RoleComplaintBackend
            + RoleConfigBackend
            + RoleCustomMetadataBackend
            + RoleDeviceBackend
            + RoleEventBackend
            + RoleFilterBackend
            + RoleIngressShieldBackend
            + RoleInspectionBackend
            + RoleManagementBackend
            + RoleMediaLimitsBackend
            + RoleMetadataBackend
            + RoleVoiceModerationBackend
            + RoleMemberMoveBackend
            + RoleMemberDisconnectBackend
            + RoleMemberRemovalBackend
            + RoleRulesBackend
            + RoleTextBackend
            + EventBusRoleBackend,
    {
    }
    assert_all_role_traits::<QueryBackend>();

    let tcp = TcpServer::new(Config::default(), Default::default());
    let roles = Arc::new(RolesAdminExtension::new());
    let qb = QueryBackend::new(roles.integration_bridge(tcp));
    assert!(qb.role_management().is_some());
    assert!(qb.role_inspection().is_some());
    assert!(qb.role_channels().is_some());
    assert!(qb.role_voice().is_some());
    assert!(qb.role_member_move().is_some());
    assert!(qb.role_member_disconnect().is_some());
    assert!(qb.role_member_removal().is_some());
    assert!(qb.role_bans().is_some());
    assert!(qb.role_devices().is_some());
    assert!(qb.role_audit().is_some());
    assert!(qb.role_complaints().is_some());
    assert!(qb.role_metadata().is_some());
    assert!(qb.role_rules().is_some());
    assert!(qb.role_config().is_some());
    assert!(qb.role_filters().is_some());
    assert!(qb.role_text().is_some());
    assert!(qb.role_broadcast().is_some());
    assert!(qb.role_ingress_shield().is_some());
    assert!(qb.role_media_limits().is_some());
    assert!(qb.role_custom_metadata().is_some());
    assert!(qb.role_bots().is_some());
    assert!(qb.role_events().is_some());
}

// --- readiness_test.go ---

#[tokio::test]
async fn test_retry_once_retries_any_first_error() {
    let (_tx, rx) = watch::channel(false);
    let calls = Arc::new(AtomicI32::new(0));
    let calls_cb = Arc::clone(&calls);
    let res = retry_once(rx, Duration::from_millis(1), move |_| {
        let calls = Arc::clone(&calls_cb);
        async move {
            if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                return Err(ReadinessError::failed("arbitrary first failure"));
            }
            Ok(())
        }
    })
    .await;
    assert!(res.is_ok(), "retry_once failed: {res:?}");
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn test_retry_once_returns_second_failure_and_honors_cancellation() {
    let (_tx, rx) = watch::channel(false);
    let calls = Arc::new(AtomicI32::new(0));
    let calls_cb = Arc::clone(&calls);
    let err = retry_once(rx, Duration::from_millis(1), move |_| {
        let calls = Arc::clone(&calls_cb);
        async move {
            calls.fetch_add(1, Ordering::SeqCst);
            Err(ReadinessError::failed("permanent failure"))
        }
    })
    .await
    .expect_err("must return second failure");
    assert_eq!(err.to_string(), "permanent failure");
    assert_eq!(calls.load(Ordering::SeqCst), 2);

    let (cancel_tx, cancel_rx) = watch::channel(false);
    let _ = cancel_tx.send(true);
    calls.store(0, Ordering::SeqCst);
    let calls_cb = Arc::clone(&calls);
    let err = retry_once(cancel_rx, Duration::from_secs(1), move |_| {
        let calls = Arc::clone(&calls_cb);
        async move {
            calls.fetch_add(1, Ordering::SeqCst);
            Err(ReadinessError::failed("first failure"))
        }
    })
    .await
    .expect_err("cancelled retry must fail");
    assert!(err.is_canceled());
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn test_readiness_checker_runs_all_components() {
    let pg_calls = Arc::new(AtomicI32::new(0));
    let storage_calls = Arc::new(AtomicI32::new(0));
    let order = Arc::new(Mutex::new(Vec::<String>::new()));
    let observations = Arc::new(Mutex::new(HashMap::<String, String>::new()));

    let pg_calls_c = Arc::clone(&pg_calls);
    let order_pg = Arc::clone(&order);
    let storage_calls_c = Arc::clone(&storage_calls);
    let order_st = Arc::clone(&order);
    let obs_c = Arc::clone(&observations);

    let checker = new_readiness_checker(
        vec![
            ReadinessComponent {
                name: "postgres".to_owned(),
                check: Some(Arc::new(move |cancel| {
                    let pg_calls = Arc::clone(&pg_calls_c);
                    let order = Arc::clone(&order_pg);
                    Box::pin(async move {
                        order.lock().unwrap().push("postgres".to_owned());
                        retry_once(cancel, Duration::from_millis(1), move |_| {
                            let pg_calls = Arc::clone(&pg_calls);
                            async move {
                                if pg_calls.fetch_add(1, Ordering::SeqCst) == 0 {
                                    return Err(ReadinessError::failed("first postgres failure"));
                                }
                                Ok(())
                            }
                        })
                        .await
                    })
                })),
            },
            ReadinessComponent {
                name: "storage".to_owned(),
                check: Some(Arc::new(move |_| {
                    let storage_calls = Arc::clone(&storage_calls_c);
                    let order = Arc::clone(&order_st);
                    Box::pin(async move {
                        order.lock().unwrap().push("storage".to_owned());
                        storage_calls.fetch_add(1, Ordering::SeqCst);
                        Ok(())
                    })
                })),
            },
        ],
        Some(Arc::new(move |comp, res, _| {
            obs_c
                .lock()
                .unwrap()
                .insert(comp.to_owned(), res.to_owned());
        })),
    );

    let (_tx, rx) = watch::channel(false);
    checker(rx).await.expect("readiness ok after retry");
    assert_eq!(pg_calls.load(Ordering::SeqCst), 2);
    assert_eq!(storage_calls.load(Ordering::SeqCst), 1);
    assert_eq!(*order.lock().unwrap(), vec!["postgres", "storage"]);
    assert_eq!(observations.lock().unwrap().get("postgres").unwrap(), "ok");
    assert_eq!(observations.lock().unwrap().get("storage").unwrap(), "ok");
}

#[tokio::test]
async fn test_readiness_checker_returns_required_errors_after_all_checks() {
    let storage_calls = Arc::new(AtomicI32::new(0));
    let storage_calls_c = Arc::clone(&storage_calls);
    let checker = new_readiness_checker(
        vec![
            ReadinessComponent {
                name: "postgres".to_owned(),
                check: Some(Arc::new(|_| {
                    Box::pin(async { Err(ReadinessError::failed("postgres down")) })
                })),
            },
            ReadinessComponent {
                name: "storage".to_owned(),
                check: Some(Arc::new(move |_| {
                    let calls = Arc::clone(&storage_calls_c);
                    Box::pin(async move {
                        calls.fetch_add(1, Ordering::SeqCst);
                        Err(ReadinessError::failed("storage down"))
                    })
                })),
            },
        ],
        None,
    );

    let (_tx, rx) = watch::channel(false);
    let err = checker(rx).await.expect_err("must return both failures");
    assert!(err.contains("postgres down"));
    assert!(err.contains("storage down"));
    assert_eq!(storage_calls.load(Ordering::SeqCst), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_cached_probe_caches_outcomes_and_singleflights_expiry() {
    let now = Arc::new(Mutex::new(Instant::now()));
    let now_c = Arc::clone(&now);
    let calls = Arc::new(AtomicI32::new(0));
    let calls_c = Arc::clone(&calls);

    let probe = CachedProbe::new(
        Duration::from_secs(1),
        Some(Arc::new(move || *now_c.lock().unwrap())),
        Some(Arc::new(move || {
            if calls_c.fetch_add(1, Ordering::SeqCst) == 0 {
                return Err("storage unavailable".to_owned());
            }
            Ok(())
        })),
    );

    let (_never_tx, never_rx) = watch::channel(false);
    assert!(probe.check(never_rx.clone()).await.is_err());
    assert!(probe.check(never_rx.clone()).await.is_err());
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    *now.lock().unwrap() += Duration::from_secs(1);
    probe
        .check(never_rx.clone())
        .await
        .expect("expired probe recovers");
    assert_eq!(calls.load(Ordering::SeqCst), 2);

    // Single-flight concurrent expiry with cancelled follower + 8 active followers.
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let release_rx = Arc::new(Mutex::new(release_rx));
    let concurrent_calls = Arc::new(AtomicI32::new(0));
    let cc = Arc::clone(&concurrent_calls);
    let entered_tx = Arc::new(Mutex::new(Some(entered_tx)));

    let concurrent = CachedProbe::new(
        Duration::from_secs(1),
        None,
        Some(Arc::new(move || {
            cc.fetch_add(1, Ordering::SeqCst);
            if let Some(tx) = entered_tx.lock().unwrap().take() {
                let _ = tx.send(());
            }
            let _ = release_rx.lock().unwrap().recv();
            Ok(())
        })),
    );

    let leader_probe = Arc::clone(&concurrent);
    let leader_rx = never_rx.clone();
    let leader = tokio::spawn(async move { leader_probe.check(leader_rx).await });

    entered_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("cache leader started");

    let (cancel_tx, cancel_rx) = watch::channel(false);
    let follower_probe = Arc::clone(&concurrent);
    let cancelled_follower = tokio::spawn(async move { follower_probe.check(cancel_rx).await });
    tokio::task::yield_now().await;
    let _ = cancel_tx.send(true);
    let err = cancelled_follower
        .await
        .unwrap()
        .expect_err("cancelled follower");
    assert!(err.is_canceled());

    let mut followers = Vec::new();
    for _ in 0..8 {
        let p = Arc::clone(&concurrent);
        let rx = never_rx.clone();
        followers.push(tokio::spawn(async move { p.check(rx).await }));
    }
    tokio::time::sleep(Duration::from_millis(20)).await;
    let _ = release_tx.send(());

    leader.await.unwrap().expect("leader ok");
    for f in followers {
        f.await.unwrap().expect("follower ok");
    }
    assert_eq!(concurrent_calls.load(Ordering::SeqCst), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_cached_probe_does_not_start_or_return_after_cancellation() {
    let calls = Arc::new(AtomicI32::new(0));
    let calls_c = Arc::clone(&calls);
    let probe = CachedProbe::new(
        Duration::from_secs(1),
        None,
        Some(Arc::new(move || {
            calls_c.fetch_add(1, Ordering::SeqCst);
            Ok(())
        })),
    );

    let (cancel_tx, cancel_rx) = watch::channel(true);
    let _ = cancel_tx;
    let err = probe
        .check(cancel_rx.clone())
        .await
        .expect_err("cancelled cache miss");
    assert!(err.is_canceled());
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    let (_never_tx, never_rx) = watch::channel(false);
    probe.check(never_rx.clone()).await.expect("seed cache");
    let err = probe
        .check(cancel_rx)
        .await
        .expect_err("cancelled cache hit");
    assert!(err.is_canceled());
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    // Cancelled leader still caches physical probe outcome.
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let release_rx = Arc::new(Mutex::new(release_rx));
    let entered_tx = Arc::new(Mutex::new(Some(entered_tx)));
    let blocked_calls = Arc::new(AtomicI32::new(0));
    let bc = Arc::clone(&blocked_calls);
    let blocked = CachedProbe::new(
        Duration::from_secs(5),
        None,
        Some(Arc::new(move || {
            bc.fetch_add(1, Ordering::SeqCst);
            if let Some(tx) = entered_tx.lock().unwrap().take() {
                let _ = tx.send(());
            }
            let _ = release_rx.lock().unwrap().recv();
            Ok(())
        })),
    );

    let (leader_cancel_tx, leader_cancel_rx) = watch::channel(false);
    let b_leader = Arc::clone(&blocked);
    let leader = tokio::spawn(async move { b_leader.check(leader_cancel_rx).await });
    entered_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("leader entered");
    let _ = leader_cancel_tx.send(true);
    let err = leader.await.unwrap().expect_err("cancelled leader");
    assert!(err.is_canceled());
    let _ = release_tx.send(());

    blocked
        .check(never_rx)
        .await
        .expect("physical leader outcome cached");
    assert_eq!(blocked_calls.load(Ordering::SeqCst), 1);
}

// --- shutdown_grace_test.go (virtual time via tokio::time::pause) ---

#[tokio::test(start_paused = true)]
async fn test_run_shutdown_grace_announces_remaining_time() {
    let announced = Arc::new(Mutex::new(Vec::<u64>::new()));
    let announced_c = Arc::clone(&announced);
    let (done_tx, mut done_rx) = mpsc::unbounded_channel::<()>();
    let (_skip_tx, skip_rx) = mpsc::channel(1);
    let start = tokio::time::Instant::now();

    let skipped = run_shutdown_grace(
        Duration::from_secs(90),
        move |left| {
            announced_c
                .lock()
                .unwrap()
                .push(left.as_secs_f64().round() as u64);
            let _ = done_tx.send(());
        },
        skip_rx,
    )
    .await;

    for _ in 0..4 {
        let _ = done_rx.recv().await;
    }

    assert!(!skipped);
    assert_eq!(start.elapsed(), Duration::from_secs(90));
    let mut got = announced.lock().unwrap().clone();
    got.sort_by(|a, b| b.cmp(a));
    assert_eq!(got, vec![90, 60, 30, 10]);
}

#[tokio::test(start_paused = true)]
async fn test_run_shutdown_grace_second_signal_skips() {
    let (skip_tx, skip_rx) = mpsc::channel(1);
    let start = tokio::time::Instant::now();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(5)).await;
        let _ = skip_tx.send(()).await;
    });
    let calls = Arc::new(AtomicI32::new(0));
    let calls_c = Arc::clone(&calls);
    let (done_tx, mut done_rx) = mpsc::unbounded_channel::<()>();

    let skipped = run_shutdown_grace(
        Duration::from_secs(120),
        move |_| {
            calls_c.fetch_add(1, Ordering::SeqCst);
            let _ = done_tx.send(());
        },
        skip_rx,
    )
    .await;

    let _ = done_rx.recv().await;
    assert!(skipped);
    assert_eq!(start.elapsed(), Duration::from_secs(5));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[tokio::test(start_paused = true)]
async fn test_run_shutdown_grace_ignores_blocked_announcements() {
    let (entered_tx, entered_rx) = std::sync::mpsc::channel::<()>();
    let entered_tx = Arc::new(Mutex::new(Some(entered_tx)));
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let release_rx = Arc::new(Mutex::new(release_rx));
    let (_skip_tx, skip_rx) = mpsc::channel(1);
    let start = tokio::time::Instant::now();

    let skipped = run_shutdown_grace(
        Duration::from_secs(20),
        move |_| {
            if let Some(tx) = entered_tx.lock().unwrap().take() {
                let _ = tx.send(());
            }
            // Genuinely block this blocking-pool callback until released after
            // run_shutdown_grace returns at virtual t=20s.
            let _ = release_rx
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(5));
        },
        skip_rx,
    )
    .await;

    assert!(!skipped);
    assert_eq!(start.elapsed(), Duration::from_secs(20));
    entered_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("announcement callback genuinely ran");
    let _ = release_tx.send(());
}

#[tokio::test(start_paused = true)]
async fn test_run_shutdown_grace_closed_skip_channel_waits_for_deadline() {
    let announced = Arc::new(Mutex::new(Vec::<u64>::new()));
    let announced_c = Arc::clone(&announced);
    let (done_tx, mut done_rx) = mpsc::unbounded_channel::<()>();
    let (skip_tx, skip_rx) = mpsc::channel(1);
    // Drop the sender immediately so skip.recv() yields None.
    drop(skip_tx);
    let start = tokio::time::Instant::now();

    let skipped = run_shutdown_grace(
        Duration::from_secs(90),
        move |left| {
            announced_c
                .lock()
                .unwrap()
                .push(left.as_secs_f64().round() as u64);
            let _ = done_tx.send(());
        },
        skip_rx,
    )
    .await;

    for _ in 0..4 {
        let _ = done_rx.recv().await;
    }

    assert!(!skipped);
    assert_eq!(start.elapsed(), Duration::from_secs(90));
    let mut got = announced.lock().unwrap().clone();
    got.sort_by(|a, b| b.cmp(a));
    assert_eq!(got, vec![90, 60, 30, 10]);
}

// --- Pre-merge review regression tests ---

#[test]
fn test_join_shutdown_error_preserves_prior_error_when_next_is_none() {
    let prior = Some("shutting down health HTTP server: boom".to_owned());
    let after_ok = join_shutdown_error(prior.clone(), "TCP control server", None, false);
    assert_eq!(after_ok, prior);

    let after_closed = join_shutdown_error(prior.clone(), "gRPC server", Some("closed"), true);
    assert_eq!(after_closed, prior);

    let combined = join_shutdown_error(prior, "web listener", Some("timeout"), false);
    assert_eq!(
        combined.as_deref(),
        Some("shutting down health HTTP server: boom\nshutting down web listener: timeout")
    );
}

#[tokio::test]
async fn test_start_service_reports_panic_exit() {
    let (tx, mut rx) = mpsc::channel::<ServiceExit>(4);
    let handle = start_service(tx, "panicky listener", async move {
        panic!("simulated service panic");
    });
    let exit = tokio::time::timeout(Duration::from_secs(2), rx.recv())
        .await
        .expect("panic exit timeout")
        .expect("panic exit received");
    assert_eq!(exit.name, "panicky listener");
    assert_eq!(exit.err.as_deref(), Some("service task panicked"));
    assert!(handle.await.is_err());
}

#[test]
fn test_normalize_listen_addr() {
    assert_eq!(normalize_listen_addr(":12333"), "[::]:12333");
    assert_eq!(normalize_listen_addr(" :12342 "), "[::]:12342");
    assert_eq!(normalize_listen_addr("127.0.0.1:12337"), "127.0.0.1:12337");
    assert_eq!(normalize_listen_addr("[::]:12333"), "[::]:12333");
    assert_eq!(normalize_listen_addr("::1"), "::1");
    assert_eq!(normalize_listen_addr(""), "");
}

#[tokio::test]
async fn test_readiness_dropped_cancel_sender_does_not_cancel() {
    let (cancel_tx, cancel_rx) = watch::channel(false);
    drop(cancel_tx);

    let attempts = Arc::new(AtomicI32::new(0));
    let attempts_c = Arc::clone(&attempts);
    let res = retry_once(cancel_rx.clone(), Duration::from_millis(5), move |_| {
        let attempts_c = Arc::clone(&attempts_c);
        async move {
            if attempts_c.fetch_add(1, Ordering::SeqCst) == 0 {
                Err(ReadinessError::failed("transient"))
            } else {
                Ok(())
            }
        }
    })
    .await;
    assert_eq!(res, Ok(()));
    assert_eq!(attempts.load(Ordering::SeqCst), 2);

    let probe = CachedProbe::new(Duration::from_secs(5), None, Some(Arc::new(|| Ok(()))));
    assert_eq!(probe.check(cancel_rx).await, Ok(()));
}

#[test]
fn test_parse_voice_diag_query_percent_decoding() {
    use noxa_cmd_server::adapters::parse_voice_diag_query;

    assert_eq!(
        parse_voice_diag_query("client_id=c%2F1+test&unique_id=u%C3%A9%20id"),
        ("c/1 test".to_owned(), "ué id".to_owned())
    );
    // Duplicate key preserves first value (matches Go r.URL.Query().Get).
    assert_eq!(
        parse_voice_diag_query("client_id=first&client_id=second&unique_id=u1"),
        ("first".to_owned(), "u1".to_owned())
    );
    // Malformed percent encoding is skipped without breaking valid pairs.
    assert_eq!(
        parse_voice_diag_query("bad=%ZZ&client_id=ok%21"),
        ("ok!".to_owned(), String::new())
    );
}

#[test]
fn test_header_map_to_string_map_duplicates_and_non_utf8() {
    use noxa_cmd_server::adapters::header_map_to_string_map;

    let mut headers = http::HeaderMap::new();
    headers.append(
        http::header::ORIGIN,
        HeaderValue::from_static("https://evil.example"),
    );
    headers.append(http::header::ORIGIN, HeaderValue::from_static(""));
    headers.append(
        http::header::HeaderName::from_static("x-forwarded-for"),
        HeaderValue::from_bytes(&[0xff, b'1', b'.', b'2']).unwrap(),
    );
    headers.append(
        http::header::HeaderName::from_static("x-upgrade"),
        HeaderValue::from_static(""),
    );
    headers.append(
        http::header::HeaderName::from_static("x-upgrade"),
        HeaderValue::from_static("value"),
    );

    let flat = header_map_to_string_map(&headers);
    assert_eq!(
        flat.get("origin").map(String::as_str),
        Some("https://evil.example")
    );
    assert!(
        flat.get("x-forwarded-for")
            .is_some_and(|v| v.contains("1.2") && !v.is_empty()),
        "non-UTF-8 header must be preserved: {flat:?}"
    );
    assert_eq!(flat.get("x-upgrade").map(String::as_str), Some("value"));
}

#[test]
fn test_check_secure_credentials_propagates_trusted_proxy_https_is_tls() {
    let mut headers = http::HeaderMap::new();
    headers.insert("x-forwarded-proto", HeaderValue::from_static("https"));
    headers.insert("x-forwarded-for", HeaderValue::from_static("203.0.113.42"));
    let peer = PeerInfo {
        remote_addr: "127.0.0.1:44444".to_owned(),
        is_tls: false,
    };
    let trusted: Vec<ipnet::IpNet> = vec!["127.0.0.0/8".parse().unwrap()];
    let effective = noxa_health::check_secure_credentials(&headers, &peer, &trusted)
        .expect("trusted proxy https accepted");
    assert!(
        effective.is_tls,
        "trusted proxy X-Forwarded-Proto: https must propagate is_tls = true"
    );
    assert_eq!(effective.remote_addr, "203.0.113.42:0");
}

fn encode_masked_ws_binary(payload: &[u8], mask: [u8; 4]) -> Vec<u8> {
    let mut out = Vec::with_capacity(14 + payload.len());
    out.push(0x82);
    let len = payload.len();
    if len <= 125 {
        out.push(0x80 | (len as u8));
    } else if len <= u16::MAX as usize {
        out.push(0x80 | 126);
        out.extend_from_slice(&(len as u16).to_be_bytes());
    } else {
        out.push(0x80 | 127);
        out.extend_from_slice(&(len as u64).to_be_bytes());
    }
    out.extend_from_slice(&mask);
    for (i, &b) in payload.iter().enumerate() {
        out.push(b ^ mask[i & 3]);
    }
    out
}

async fn read_unmasked_ws_frame<R: tokio::io::AsyncRead + Unpin>(r: &mut R) -> (u8, Vec<u8>) {
    use tokio::io::AsyncReadExt as _;
    let mut head = [0u8; 2];
    r.read_exact(&mut head).await.unwrap();
    let opcode = head[0] & 0x0f;
    let len_code = head[1] & 0x7f;
    let len = match len_code {
        0..=125 => usize::from(len_code),
        126 => {
            let mut ext = [0u8; 2];
            r.read_exact(&mut ext).await.unwrap();
            usize::from(u16::from_be_bytes(ext))
        }
        127 => {
            let mut ext = [0u8; 8];
            r.read_exact(&mut ext).await.unwrap();
            usize::try_from(u64::from_be_bytes(ext)).unwrap()
        }
        _ => unreachable!(),
    };
    let mut payload = vec![0u8; len];
    r.read_exact(&mut payload).await.unwrap();
    (opcode, payload)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_bridge_ws_conn_preserves_partial_frame_and_large_bidirectional_traffic() {
    use noxa_cmd_server::adapters::bridge_ws_conn;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    // 1. Send half a masked WebSocket frame, trigger outbound pipe writes, then
    //    finish the inbound frame — verify exact uncorrupted receipt.
    let (mut client_ws, server_ws) = tokio::io::duplex(256 * 1024);
    let addr: std::net::SocketAddr = "127.0.0.1:4321".parse().unwrap();
    let ws = noxa_web::WsConn::new(server_ws, addr, String::new(), 1 << 20);
    let (sd_tx, sd_rx) = watch::channel(false);
    let mut pipe = bridge_ws_conn(ws, sd_rx);

    let payload = b"partial-frame-integrity-check-payload-0123456789";
    let frame = encode_masked_ws_binary(payload, [0x11, 0x22, 0x33, 0x44]);
    let split_at = 10;
    client_ws.write_all(&frame[..split_at]).await.unwrap();
    client_ws.flush().await.unwrap();

    // Outbound write while inbound frame is mid-flight.
    pipe.write_all(b"server-outbound-during-partial")
        .await
        .unwrap();
    pipe.flush().await.unwrap();
    let (op, out_got) = read_unmasked_ws_frame(&mut client_ws).await;
    assert_eq!(op, 0x2);
    assert_eq!(out_got, b"server-outbound-during-partial");

    // Finish the inbound frame and assert zero corruption.
    client_ws.write_all(&frame[split_at..]).await.unwrap();
    client_ws.flush().await.unwrap();
    let mut got_in = vec![0u8; payload.len()];
    pipe.read_exact(&mut got_in).await.unwrap();
    assert_eq!(got_in, payload);

    // 2. Simultaneous >64 KiB (128 KiB each way) bidirectional traffic must not deadlock.
    let big_in: Vec<u8> = (0..(128 * 1024)).map(|i| (i % 251) as u8).collect();
    let big_out: Vec<u8> = (0..(128 * 1024)).map(|i| ((i * 7) % 251) as u8).collect();
    let big_in_expected = big_in.clone();
    let big_out_expected = big_out.clone();

    let (mut pipe_r, mut pipe_w) = tokio::io::split(pipe);
    let (mut ws_r, mut ws_w) = tokio::io::split(client_ws);

    let c2s_write = tokio::spawn(async move {
        for chunk in big_in.chunks(16 * 1024) {
            let f = encode_masked_ws_binary(chunk, [0xAA, 0x55, 0x12, 0x34]);
            ws_w.write_all(&f).await.unwrap();
        }
        ws_w.flush().await.unwrap();
        ws_w
    });
    let s2c_write = tokio::spawn(async move {
        pipe_w.write_all(&big_out).await.unwrap();
        pipe_w.flush().await.unwrap();
        pipe_w
    });
    let s_read = tokio::spawn(async move {
        let mut buf = vec![0u8; big_in_expected.len()];
        pipe_r.read_exact(&mut buf).await.unwrap();
        assert_eq!(buf, big_in_expected);
        pipe_r
    });
    let c_read = tokio::spawn(async move {
        let mut received = Vec::with_capacity(big_out_expected.len());
        while received.len() < big_out_expected.len() {
            let (op, data) = read_unmasked_ws_frame(&mut ws_r).await;
            assert_eq!(op, 0x2);
            received.extend_from_slice(&data);
        }
        assert_eq!(received, big_out_expected);
        ws_r
    });

    let (_ws_w, _pipe_w, _pipe_r, _ws_r) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(c2s_write, s2c_write, s_read, c_read)
    })
    .await
    .expect("128 KiB full-duplex bridge must not deadlock");
    let _ = sd_tx.send(true);
}

struct NoopFileStore;

impl noxa_filetransfer::FileStore for NoopFileStore {
    fn add_file<'a>(
        &'a self,
        _rec: noxa_store::FileRecord,
    ) -> noxa_filetransfer::BoxFuture<'a, Result<(), noxa_filetransfer::Error>> {
        Box::pin(async { Ok(()) })
    }
    fn get_file<'a>(
        &'a self,
        _channel_id: i64,
        _folder: &'a str,
        _name: &'a str,
    ) -> noxa_filetransfer::BoxFuture<'a, Result<noxa_store::FileRecord, noxa_filetransfer::Error>>
    {
        Box::pin(async { Err(noxa_filetransfer::Error::other("not found")) })
    }
    fn list_files<'a>(
        &'a self,
        _channel_id: i64,
        _folder: &'a str,
    ) -> noxa_filetransfer::BoxFuture<
        'a,
        Result<Vec<noxa_store::FileRecord>, noxa_filetransfer::Error>,
    > {
        Box::pin(async { Ok(Vec::new()) })
    }
    fn list_file_folders<'a>(
        &'a self,
        _channel_id: i64,
    ) -> noxa_filetransfer::BoxFuture<'a, Result<Vec<String>, noxa_filetransfer::Error>> {
        Box::pin(async { Ok(Vec::new()) })
    }
    fn list_file_versions<'a>(
        &'a self,
        _channel_id: i64,
        _folder: &'a str,
        _base_name: &'a str,
    ) -> noxa_filetransfer::BoxFuture<
        'a,
        Result<Vec<noxa_store::FileRecord>, noxa_filetransfer::Error>,
    > {
        Box::pin(async { Ok(Vec::new()) })
    }
    fn rename_file<'a>(
        &'a self,
        _channel_id: i64,
        _folder: &'a str,
        _name: &'a str,
        _new_folder: &'a str,
        _new_name: &'a str,
    ) -> noxa_filetransfer::BoxFuture<'a, Result<(), noxa_filetransfer::Error>> {
        Box::pin(async { Ok(()) })
    }
    fn move_file<'a>(
        &'a self,
        _channel_id: i64,
        _folder: &'a str,
        _name: &'a str,
        _new_channel_id: i64,
        _new_folder: &'a str,
        _new_name: &'a str,
    ) -> noxa_filetransfer::BoxFuture<'a, Result<(), noxa_filetransfer::Error>> {
        Box::pin(async { Ok(()) })
    }
    fn delete_file<'a>(
        &'a self,
        _channel_id: i64,
        _folder: &'a str,
        _name: &'a str,
    ) -> noxa_filetransfer::BoxFuture<'a, Result<(), noxa_filetransfer::Error>> {
        Box::pin(async { Ok(()) })
    }
    fn find_file_by_sha<'a>(
        &'a self,
        _channel_id: i64,
        _sha256: &'a str,
        _excl_folder: &'a str,
        _excl_name: &'a str,
    ) -> noxa_filetransfer::BoxFuture<
        'a,
        Result<Option<noxa_store::FileRecord>, noxa_filetransfer::Error>,
    > {
        Box::pin(async { Ok(None) })
    }
    fn channel_file_usage<'a>(
        &'a self,
        _channel_id: i64,
    ) -> noxa_filetransfer::BoxFuture<'a, Result<i64, noxa_filetransfer::Error>> {
        Box::pin(async { Ok(0) })
    }
    fn uploader_file_usage<'a>(
        &'a self,
        _uploader: &'a str,
    ) -> noxa_filetransfer::BoxFuture<'a, Result<i64, noxa_filetransfer::Error>> {
        Box::pin(async { Ok(0) })
    }
    fn file_content_usage<'a>(
        &'a self,
        _channel_id: i64,
        _sha256: &'a str,
        _uploader: &'a str,
    ) -> noxa_filetransfer::BoxFuture<'a, Result<(i64, i64), noxa_filetransfer::Error>> {
        Box::pin(async { Ok((0, 0)) })
    }
    fn uploader_content_usage_except<'a>(
        &'a self,
        _channel_id: i64,
        _sha256: &'a str,
        _uploader: &'a str,
        _folder: &'a str,
        _name: &'a str,
    ) -> noxa_filetransfer::BoxFuture<'a, Result<i64, noxa_filetransfer::Error>> {
        Box::pin(async { Ok(0) })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_server_role_file_transfer_ops_in_spawn_blocking_and_async_context() {
    use noxa_cmd_server::adapters::ServerRoleFileTransferOps;
    use noxa_filetransfer::{
        Config as FtConfig, Error as FtError, RequestContext as FtRequestContext,
        Server as FileTransferServer,
    };
    use noxa_server::{
        Client, FileTransferServerAdapter, FilesAssetsExtension, RoleFileTransferOps,
    };

    let tmp = unique_temp_dir("role-ft-ops");
    let ft_srv = FileTransferServer::new(
        FtConfig {
            root_dir: tmp.clone(),
            ..FtConfig::default()
        },
        Arc::new(NoopFileStore),
    );
    let ft_adapter = Arc::new(FileTransferServerAdapter::new(Arc::clone(&ft_srv)));
    let files_ext = Arc::new(FilesAssetsExtension::new());
    let ops = ServerRoleFileTransferOps::new(
        ft_adapter,
        Arc::clone(&files_ext),
        tokio::runtime::Handle::current(),
    );

    // 1. Calling revoke_transfers & tombstone_channel_data directly from an async
    //    worker thread AND from inside spawn_blocking must never panic and must
    //    propagate invalid-channel errors.
    ops.revoke_transfers(&|_, _, _| true);
    assert!(ops.tombstone_channel_data(0).is_err());
    assert!(ops.tombstone_channel_data(42).is_ok());

    let ops_bg = Arc::clone(&ops);
    tokio::task::spawn_blocking(move || {
        ops_bg.revoke_transfers(&|_, _, _| false);
        assert!(ops_bg.tombstone_channel_data(-1).is_err());
        assert!(ops_bg.tombstone_channel_data(43).is_ok());
    })
    .await
    .expect("spawn_blocking must not panic");

    // 2. guard_conversation_transfer passes real transfer_folder in FtRequestContext:
    //    - scope == 0 without folder fails closed (AccessRevoked)
    //    - scope == 0 with non-reserved folder ("") succeeds
    //    - scope == 0 with reserved conversation folder fails closed for non-member
    //      and succeeds once granted in shared ConversationFileAccess
    let client = Client::new(
        "c1".into(),
        "127.0.0.1:9999".into(),
        false,
        String::new(),
        "tcp",
        None,
    );
    client.set_identity("alice-uid", "Alice", 1, false);

    assert!(matches!(
        ops.guard_conversation_transfer(&FtRequestContext::new(), &client, 0)
            .await,
        Err(FtError::AccessRevoked)
    ));
    assert!(
        ops.guard_conversation_transfer(
            &FtRequestContext::new().with_transfer_folder(""),
            &client,
            0,
        )
        .await
        .is_ok()
    );

    let conv_id = "11111111-1111-4111-8111-111111111111";
    let conv_folder = format!("private-groups/{conv_id}");
    assert!(matches!(
        ops.guard_conversation_transfer(
            &FtRequestContext::new().with_transfer_folder(&conv_folder),
            &client,
            0,
        )
        .await,
        Err(FtError::AccessRevoked)
    ));
    let conv_files = files_ext.conversation_file_access();
    conv_files.grant("alice-uid", conv_id, Instant::now(), conv_files.epoch());
    assert!(
        ops.guard_conversation_transfer(
            &FtRequestContext::new().with_transfer_folder(&conv_folder),
            &client,
            0,
        )
        .await
        .is_ok()
    );
    // Non-member authorize_conversation_file fails closed.
    assert!(
        ops.authorize_conversation_file("mallory-uid", &conv_folder, "download", "x.vcx")
            .await
            .is_err()
    );

    let _ = std::fs::remove_dir_all(&tmp);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_full_authority_channels_adapter_uses_policy_authority() {
    use noxa_authorization::{Role, RolePolicy};
    use noxa_channels::RoleAuthority as ChannelsRoleAuthority;
    use noxa_cmd_server::adapters::FullAuthorityChannelsAdapter;
    use noxa_server::{InMemoryRoleAuthority, RolePolicyAuthority};

    let policy = RolePolicy {
        revision: 7,
        owner_id: 1,
        everyone_id: 1,
        roles: vec![Role {
            id: 1,
            name: "@everyone".to_owned(),
            ..Role::default()
        }],
        ..RolePolicy::default()
    };
    let auth: Arc<dyn RolePolicyAuthority> = Arc::new(InMemoryRoleAuthority::new(policy));
    let adapter = FullAuthorityChannelsAdapter::new(auth, tokio::runtime::Handle::current());

    let got = adapter.role_policy().expect("role_policy through adapter");
    assert_eq!(got.revision, 7);
    adapter.reload().expect("reload through adapter");

    let adapter_bg = Arc::clone(&adapter);
    let rev = tokio::task::spawn_blocking(move || adapter_bg.role_policy().unwrap().revision)
        .await
        .unwrap();
    assert_eq!(rev, 7);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_reconcile_media_hooks_remove_channel_icon_handles_missing_and_present_icons() {
    use noxa_cmd_server::adapters::ServerReconcileMediaHooks;
    use noxa_recorder::{ChannelRecorder, Config as RecorderConfig};
    use noxa_server::{AssetStorage, MediaExtension, ReconcileMediaHooks};
    use noxa_webrtc::{
        Engine as WebRtcEngine, MediaPolicy, NetworkConfig, Router as WebRtcRouter, VideoBounds,
        Voice as WebRtcVoice,
    };

    let tmp = unique_temp_dir("reconcile-icon");
    let engine = WebRtcEngine::new_with_media_policy(
        &[],
        false,
        NetworkConfig::default(),
        VideoBounds {
            width: 1280,
            height: 720,
        },
        MediaPolicy { e2ee: true },
    )
    .expect("webrtc engine");
    let router = WebRtcRouter::new();
    let voice = WebRtcVoice::new(Arc::clone(&engine), Arc::clone(&router));
    let media_ext = MediaExtension::builder().build();
    let recorder = Arc::new(ChannelRecorder::new(RecorderConfig::default(), None));
    let hooks = ServerReconcileMediaHooks::new(media_ext, voice, recorder, None, None, tmp.clone());

    // 1. Deleting an iconless channel when `icons/` does not exist yet must succeed
    //    (must NOT fail with "asset not found" and poison noxa-authorization).
    hooks
        .remove_channel_icon(118)
        .expect("missing icons dir must not fail channel reconciliation");

    // 2. Write two valid PNG icons (`99.png` and `118.png`).
    // Minimal valid 1x1 transparent PNG.
    const PNG_1X1: &[u8] = &[
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F,
        0x15, 0xC4, 0x89, 0x00, 0x00, 0x00, 0x0A, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0x00,
        0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00, 0x00, 0x00, 0x00, 0x49,
        0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
    ];
    let storage = AssetStorage::new(&tmp);
    storage
        .write_image("icons", "99", ".png", PNG_1X1)
        .expect("write channel 99 icon");
    storage
        .write_image("icons", "118", ".png", PNG_1X1)
        .expect("write channel 118 icon");

    // 3. Removing a missing icon when `icons/` exists must succeed and leave other icons intact.
    hooks
        .remove_channel_icon(200)
        .expect("missing icon in existing icons dir must succeed");
    assert!(storage.read_image("icons", "99").is_ok());

    // 4. Removing an existing icon deletes it and re-removing it is idempotent.
    hooks
        .remove_channel_icon(118)
        .expect("remove existing channel 118 icon");
    assert!(storage.read_image("icons", "118").is_err());
    assert!(storage.read_image("icons", "99").is_ok());
    hooks
        .remove_channel_icon(118)
        .expect("idempotent second removal must succeed");

    // 5. Stopping a recording on a channel that is not being recorded must also
    //    succeed rather than failing reconciliation with `NotRecording`.
    assert_eq!(hooks.stop_recording(118), Some(Ok(())));

    // 6. Real filesystem/safety errors (e.g., `icons` replaced by a regular file)
    //    must still return Err rather than being swallowed.
    let bad_root = unique_temp_dir("reconcile-icon-unsafe");
    std::fs::write(bad_root.join("icons"), b"not-a-directory").unwrap();
    let bad_hooks = ServerReconcileMediaHooks::new(
        MediaExtension::builder().build(),
        WebRtcVoice::new(Arc::clone(&engine), Arc::clone(&router)),
        Arc::new(ChannelRecorder::new(RecorderConfig::default(), None)),
        None,
        None,
        bad_root.clone(),
    );
    assert!(
        bad_hooks.remove_channel_icon(118).is_err(),
        "unsafe/non-directory icons path must still return Err"
    );

    engine.close();
    let _ = std::fs::remove_dir_all(&tmp);
    let _ = std::fs::remove_dir_all(&bad_root);
}
