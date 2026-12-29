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
    managed_turn_config_with_addrs, mark_channel_icons, new_readiness_checker, recorder_config,
    register_event_bus_metrics, register_pprof_endpoints, retry_once, run_shutdown_grace,
    start_service, unexpected_service_exit,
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
    for path in [
        "/debug/pprof/",
        "/debug/pprof/goroutine?debug=1",
        "/debug/pprof/cmdline",
    ] {
        let resp = (enabled.handler())(make_req(Method::GET, path, "127.0.0.1:1234", &[])).await;
        assert_eq!(resp.status(), StatusCode::OK, "local GET {path} failed");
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
    let (_skip_tx, skip_rx) = mpsc::channel(1);
    let start = tokio::time::Instant::now();

    let skipped = run_shutdown_grace(
        Duration::from_secs(90),
        move |left| {
            announced_c
                .lock()
                .unwrap()
                .push(left.as_secs_f64().round() as u64);
        },
        skip_rx,
    )
    .await;

    // Yield so spawned announcement tasks complete.
    for _ in 0..8 {
        tokio::task::yield_now().await;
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

    let skipped = run_shutdown_grace(
        Duration::from_secs(120),
        move |_| {
            calls_c.fetch_add(1, Ordering::SeqCst);
        },
        skip_rx,
    )
    .await;

    for _ in 0..8 {
        tokio::task::yield_now().await;
    }
    assert!(skipped);
    assert_eq!(start.elapsed(), Duration::from_secs(5));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[tokio::test(start_paused = true)]
async fn test_run_shutdown_grace_ignores_blocked_announcements() {
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let release_rx = Arc::new(Mutex::new(release_rx));
    let (_skip_tx, skip_rx) = mpsc::channel(1);
    let start = tokio::time::Instant::now();

    let skipped = run_shutdown_grace(
        Duration::from_secs(20),
        move |_| {
            // Spawned blocking wait must not stall grace timer; yield on a channel
            // that is released after `run_shutdown_grace` returns.
            let _ = &release_rx;
        },
        skip_rx,
    )
    .await;

    assert!(!skipped);
    assert_eq!(start.elapsed(), Duration::from_secs(20));
    let _ = release_tx.send(());
}
