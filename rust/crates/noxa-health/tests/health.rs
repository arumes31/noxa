//! Unit and lifecycle tests ported from `internal/health/health_test.go` and
//! `internal/health/lifecycle_test.go`.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use bytes::Bytes;
use http::{HeaderValue, Method, Request, Response, StatusCode};
use http_body_util::{BodyExt, Empty, Full};
use hyper::client::conn::http1;
use hyper_util::rt::TokioIo;
use ipnet::IpNet;
use noxa_health::{
    IDLE_TIMEOUT, MAX_HEADERS, MAX_REQUEST_BODY_BYTES, PeerInfo, READ_TIMEOUT, Server,
    ServerTimeouts, WRITE_TIMEOUT, handler_fn, peer_info, require_secure_credentials,
    schema_version_handler, set_peer_info, shared_ready,
};
use rustls::pki_types::ServerName;
use rustls::{ClientConfig, RootCertStore};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Notify, oneshot};
use tokio_rustls::TlsConnector;
use tracing::Level;
use tracing_subscriber::layer::{Context, SubscriberExt};

fn make_request(method: Method, uri: &str, remote_addr: &str) -> Request<Bytes> {
    let mut req = Request::builder()
        .method(method)
        .uri(uri)
        .body(Bytes::new())
        .expect("request");
    set_peer_info(
        &mut req,
        PeerInfo {
            remote_addr: remote_addr.to_owned(),
            is_tls: false,
        },
    );
    req
}

struct Scratch(std::path::PathBuf);

impl Scratch {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "noxa-health-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("mkdir");
        Self(dir)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[derive(Clone, Default)]
struct WarnCounter(Arc<AtomicUsize>);

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for WarnCounter {
    fn on_event(&self, event: &tracing::Event<'_>, _ctx: Context<'_, S>) {
        if *event.metadata().level() == Level::WARN {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }
}

#[tokio::test]
async fn test_healthz() {
    let srv = Server::new("127.0.0.1:0", None);
    let req = make_request(Method::GET, "/healthz", "127.0.0.1:1234");
    let res = srv.handler()(req).await;

    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(res.headers().get("cache-control").unwrap(), "no-store");
    assert_eq!(
        res.headers().get("x-content-type-options").unwrap(),
        "nosniff"
    );
}

#[tokio::test]
async fn test_healthz_discloses_version_only_to_loopback() {
    let srv = Server::new("127.0.0.1:0", None);
    for (name, remote_addr, want_version) in [
        ("IPv4 loopback", "127.0.0.1:1234", true),
        ("IPv6 loopback", "[::1]:1234", true),
        ("remote IPv4", "192.0.2.10:1234", false),
        ("remote IPv6", "[2001:db8::1]:1234", false),
    ] {
        let req = make_request(Method::GET, "/healthz", remote_addr);
        let res = srv.handler()(req).await;
        assert_eq!(res.status(), StatusCode::OK, "{name}");
        let body: HashMap<String, String> =
            serde_json::from_slice(res.body()).expect("decode json");
        assert_eq!(body.get("status").map(String::as_str), Some("ok"), "{name}");
        assert_eq!(body.contains_key("version"), want_version, "{name}");
    }
}

#[tokio::test]
async fn test_readyz() {
    let srv_ok = Server::new("127.0.0.1:0", Some(Arc::new(|| Box::pin(async { Ok(()) }))));
    let res = srv_ok.handler()(make_request(Method::GET, "/readyz", "127.0.0.1:1234")).await;
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(
        res.headers().get("content-type").unwrap(),
        "text/plain; charset=utf-8"
    );
    assert_eq!(res.body().as_ref(), b"ok\n");

    let srv_fail = Server::new(
        "127.0.0.1:0",
        Some(Arc::new(|| {
            Box::pin(async { Err("database unreachable".to_owned()) })
        })),
    );
    let res = srv_fail.handler()(make_request(Method::GET, "/readyz", "127.0.0.1:1234")).await;
    assert_eq!(res.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        res.headers().get("content-type").unwrap(),
        "text/plain; charset=utf-8"
    );
    assert_eq!(res.body().as_ref(), b"not ready\n");
}

#[tokio::test]
async fn test_readyz_shares_result() {
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_probe = calls.clone();
    let srv = Server::new(
        "127.0.0.1:0",
        Some(Arc::new(move || {
            let calls_probe = calls_probe.clone();
            Box::pin(async move {
                calls_probe.fetch_add(1, Ordering::SeqCst);
                Ok(())
            })
        })),
    );
    let handler = srv.handler();
    for _ in 0..50 {
        let res = handler(make_request(Method::GET, "/readyz", "127.0.0.1:1234")).await;
        assert_eq!(res.status(), StatusCode::OK);
    }
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn test_readyz_nil_probe() {
    let srv = Server::new("127.0.0.1:0", None);
    let res = srv.handler()(make_request(Method::GET, "/readyz", "127.0.0.1:1234")).await;
    assert_eq!(res.status(), StatusCode::OK);
}

#[tokio::test]
async fn test_health_endpoints_require_get() {
    let srv = Server::new("127.0.0.1:0", None);
    for path in ["/healthz", "/readyz"] {
        let res = srv.handler()(make_request(Method::POST, path, "127.0.0.1:1234")).await;
        assert_eq!(res.status(), StatusCode::METHOD_NOT_ALLOWED, "{path}");
        assert_eq!(res.headers().get("allow").unwrap(), "GET", "{path}");
    }
}

#[test]
fn test_server_http_timeouts() {
    let srv = Server::new("127.0.0.1:0", None);
    let t = srv.timeouts();
    assert_eq!(t.read_header_timeout, READ_TIMEOUT);
    assert_eq!(t.read_timeout, READ_TIMEOUT);
    assert_eq!(t.write_timeout, WRITE_TIMEOUT);
    assert_eq!(t.idle_timeout, IDLE_TIMEOUT);
    assert_eq!(t.max_header_bytes, MAX_HEADERS);
}

#[tokio::test]
async fn test_handle_local_get_restricts_method_and_remote_address() {
    let srv = Server::new("127.0.0.1:0", None);
    srv.handle_local_get(
        "/metrics",
        handler_fn(|_| async { Response::new(Bytes::new()) }),
    );
    let handler = srv.handler();

    for (name, method, remote_addr, want) in [
        (
            "IPv4 loopback",
            Method::GET,
            "127.0.0.1:1234",
            StatusCode::OK,
        ),
        ("IPv6 loopback", Method::GET, "[::1]:1234", StatusCode::OK),
        (
            "IPv6 scoped loopback",
            Method::GET,
            "[::1%lo0]:1234",
            StatusCode::OK,
        ),
        (
            "IPv4 mapped loopback",
            Method::GET,
            "[::ffff:127.0.0.1]:1234",
            StatusCode::OK,
        ),
        ("bare loopback", Method::GET, "127.0.0.1", StatusCode::OK),
        (
            "remote",
            Method::GET,
            "192.0.2.10:1234",
            StatusCode::FORBIDDEN,
        ),
        (
            "hostname is not trusted",
            Method::GET,
            "localhost:1234",
            StatusCode::FORBIDDEN,
        ),
        (
            "malformed remote",
            Method::GET,
            "not an address",
            StatusCode::FORBIDDEN,
        ),
        (
            "non GET",
            Method::POST,
            "127.0.0.1:1234",
            StatusCode::METHOD_NOT_ALLOWED,
        ),
    ] {
        let res = handler(make_request(method, "/metrics", remote_addr)).await;
        assert_eq!(res.status(), want, "{name}");
    }
}

#[tokio::test]
async fn test_handle_get_allows_explicit_remote_access() {
    let srv = Server::new("127.0.0.1:0", None);
    srv.handle_get(
        "/metrics",
        handler_fn(|_| async { Response::new(Bytes::new()) }),
    );
    let res = srv.handler()(make_request(Method::GET, "/metrics", "192.0.2.10:1234")).await;
    assert_eq!(res.status(), StatusCode::OK);
}

#[tokio::test]
async fn test_schema_version_handler_method_and_loopback_restriction() {
    let handler =
        schema_version_handler(Some(Arc::new(|| Box::pin(async { Ok("022".to_owned()) }))));

    let res = handler(make_request(
        Method::POST,
        "/api/v1/schema/version",
        "127.0.0.1:1234",
    ))
    .await;
    assert_eq!(res.status(), StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(res.headers().get("allow").unwrap(), "GET");

    let res = handler(make_request(
        Method::GET,
        "/api/v1/schema/version",
        "192.0.2.10:1234",
    ))
    .await;
    assert_eq!(res.status(), StatusCode::FORBIDDEN);

    let res = handler(make_request(
        Method::GET,
        "/api/v1/schema/version",
        "[::1]:1234",
    ))
    .await;
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(res.body().as_ref(), b"{\"version\":\"022\"}\n");
}

#[tokio::test]
async fn test_schema_version_handler_logs_but_does_not_disclose_probe_failure() {
    let secret = "postgres password=top-secret";
    let counter = WarnCounter::default();
    let subscriber = tracing_subscriber::registry().with(counter.clone());
    let _guard = tracing::subscriber::set_default(subscriber);

    let handler = schema_version_handler(Some(Arc::new(move || {
        Box::pin(async move { Err(secret.to_owned()) })
    })));
    let res = handler(make_request(
        Method::GET,
        "/api/v1/schema/version",
        "127.0.0.1:1234",
    ))
    .await;
    assert_eq!(res.status(), StatusCode::SERVICE_UNAVAILABLE);
    let body = std::str::from_utf8(res.body()).expect("utf8");
    assert!(!body.contains(secret));
    assert_eq!(body, "service unavailable\n");
    assert_eq!(counter.0.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn test_schema_version_handler_treats_nil_probe_as_unavailable() {
    let counter = WarnCounter::default();
    let subscriber = tracing_subscriber::registry().with(counter.clone());
    let _guard = tracing::subscriber::set_default(subscriber);

    let handler = schema_version_handler(None);
    let res = handler(make_request(
        Method::GET,
        "/api/v1/schema/version",
        "127.0.0.1:1234",
    ))
    .await;
    assert_eq!(res.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(res.body().as_ref(), b"service unavailable\n");
    assert_eq!(counter.0.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn test_require_secure_credentials() {
    let handler = require_secure_credentials(
        handler_fn(|_| async {
            let mut r = Response::new(Bytes::new());
            *r.status_mut() = StatusCode::NO_CONTENT;
            r
        }),
        Vec::new(),
    );

    for (name, remote, is_tls, forwarded, want) in [
        (
            "remote plaintext",
            "198.51.100.10:4000",
            false,
            "",
            StatusCode::FORBIDDEN,
        ),
        (
            "remote forged http proto",
            "198.51.100.10:4000",
            false,
            "http",
            StatusCode::FORBIDDEN,
        ),
        (
            "remote TLS",
            "198.51.100.10:4000",
            true,
            "",
            StatusCode::NO_CONTENT,
        ),
        (
            "untrusted HTTPS assertion",
            "172.18.0.1:4000",
            false,
            "https",
            StatusCode::FORBIDDEN,
        ),
        (
            "loopback",
            "127.0.0.1:4000",
            false,
            "",
            StatusCode::NO_CONTENT,
        ),
        (
            "IPv6 loopback",
            "[::1]:4000",
            false,
            "",
            StatusCode::NO_CONTENT,
        ),
    ] {
        let mut req = make_request(Method::POST, "/hooks/1", remote);
        set_peer_info(
            &mut req,
            PeerInfo {
                remote_addr: remote.to_owned(),
                is_tls,
            },
        );
        if !forwarded.is_empty() {
            req.headers_mut()
                .insert("x-forwarded-proto", forwarded.parse().unwrap());
        }
        let res = handler(req).await;
        assert_eq!(res.status(), want, "{name}");
    }
}

#[test]
fn test_set_tls_certificate_enables_https() {
    let srv = Server::new("127.0.0.1:0", None);
    assert!(!srv.has_tls());
    let dir = Scratch::new("tls-enable");
    let (cert, _) = noxa_tlscert::ensure(&dir.0, None, None, &[]).expect("cert");
    srv.set_tls_certificate(cert).expect("set tls");
    assert!(srv.has_tls());
}

#[tokio::test]
async fn test_credential_transport_trusts_only_immediate_configured_proxy() {
    let trusted: Vec<IpNet> = ["172.18.0.2/32", "2001:db8::2/128", "127.0.0.1/32"]
        .iter()
        .map(|s| s.parse().unwrap())
        .collect();
    let handler = require_secure_credentials(
        handler_fn(|_| async {
            let mut r = Response::new(Bytes::new());
            *r.status_mut() = StatusCode::NO_CONTENT;
            r
        }),
        trusted,
    );

    for (name, remote, proto, want) in [
        ("trusted HTTPS", "172.18.0.2:1234", vec!["https"], 204),
        (
            "trusted IPv6 HTTPS",
            "[2001:db8::2]:1234",
            vec!["https"],
            204,
        ),
        (
            "untrusted forged HTTPS",
            "172.18.0.3:1234",
            vec!["https"],
            403,
        ),
        ("trusted plaintext", "172.18.0.2:1234", vec!["http"], 403),
        ("missing assertion", "172.18.0.2:1234", vec![], 403),
        ("list assertion", "172.18.0.2:1234", vec!["https,http"], 403),
        (
            "duplicate assertion",
            "172.18.0.2:1234",
            vec!["https", "http"],
            403,
        ),
        ("loopback proxy HTTP", "127.0.0.1:1234", vec!["http"], 403),
        ("loopback proxy HTTPS", "127.0.0.1:1234", vec!["https"], 204),
        (
            "untrusted IPv6 loopback proxy",
            "[::1]:1234",
            vec!["https"],
            403,
        ),
        ("malformed peer", "172.18.0.2:bad", vec!["https"], 403),
    ] {
        let mut req = make_request(
            Method::GET,
            "http://forged.example/dl/0123456789abcdef0123456789abcdef",
            remote,
        );
        for v in proto {
            req.headers_mut()
                .append("x-forwarded-proto", v.parse().unwrap());
        }
        req.headers_mut()
            .insert("x-forwarded-for", "172.18.0.2".parse().unwrap());
        req.headers_mut().insert(
            "forwarded",
            "for=127.0.0.1;proto=https;host=files.example"
                .parse()
                .unwrap(),
        );
        let res = handler(req).await;
        assert_eq!(res.status().as_u16(), want, "{name}");
    }
}

#[tokio::test]
async fn test_handle_local_get_refuses_same_host_proxy() {
    let srv = Server::new("127.0.0.1:0", None);
    srv.handle_local_get(
        "/metrics",
        handler_fn(|_| async {
            let mut r = Response::new(Bytes::new());
            *r.status_mut() = StatusCode::NO_CONTENT;
            r
        }),
    );
    let handler = srv.handler();

    for (name, header, value, want) in [
        ("direct loopback", "", "", StatusCode::NO_CONTENT),
        (
            "x-forwarded-for",
            "x-forwarded-for",
            "198.51.100.7",
            StatusCode::FORBIDDEN,
        ),
        (
            "forwarded",
            "forwarded",
            "for=198.51.100.7",
            StatusCode::FORBIDDEN,
        ),
        (
            "x-forwarded-proto",
            "x-forwarded-proto",
            "https",
            StatusCode::FORBIDDEN,
        ),
        (
            "x-forwarded-host",
            "x-forwarded-host",
            "noxa.example",
            StatusCode::FORBIDDEN,
        ),
        (
            "x-real-ip",
            "x-real-ip",
            "198.51.100.7",
            StatusCode::FORBIDDEN,
        ),
    ] {
        let mut req = make_request(Method::GET, "/metrics", "127.0.0.1:4000");
        if !header.is_empty() {
            req.headers_mut().insert(
                http::header::HeaderName::from_bytes(header.as_bytes()).unwrap(),
                value.parse().unwrap(),
            );
        }
        let res = handler(req).await;
        assert_eq!(res.status(), want, "{name}");
    }
}

#[tokio::test]
async fn test_require_secure_credentials_exposes_forwarded_client() {
    let seen = Arc::new(std::sync::Mutex::new(String::new()));
    let seen_h = seen.clone();
    let handler = require_secure_credentials(
        handler_fn(move |req| {
            let seen_h = seen_h.clone();
            async move {
                *seen_h.lock().unwrap() = peer_info(&req).remote_addr;
                let mut r = Response::new(Bytes::new());
                *r.status_mut() = StatusCode::NO_CONTENT;
                r
            }
        }),
        vec!["172.18.0.0/24".parse().unwrap()],
    );

    for (name, remote, xff, want) in [
        (
            "trusted proxy",
            "172.18.0.2:1234",
            "203.0.113.9",
            "203.0.113.9:0",
        ),
        (
            "spoofed left hop ignored",
            "172.18.0.2:1234",
            "10.9.9.9, 203.0.113.9",
            "203.0.113.9:0",
        ),
        (
            "proxy chain",
            "172.18.0.2:1234",
            "203.0.113.9, 172.18.0.5",
            "203.0.113.9:0",
        ),
        (
            "malformed hop keeps proxy",
            "172.18.0.2:1234",
            "bogus",
            "172.18.0.2:1234",
        ),
        ("no forwarded-for", "172.18.0.2:1234", "", "172.18.0.2:1234"),
        (
            "untrusted peer keeps own address",
            "198.51.100.4:1234",
            "203.0.113.9",
            "198.51.100.4:1234",
        ),
    ] {
        seen.lock().unwrap().clear();
        let mut req = make_request(Method::GET, "/events", remote);
        set_peer_info(
            &mut req,
            PeerInfo {
                remote_addr: remote.to_owned(),
                is_tls: true,
            },
        );
        req.headers_mut()
            .insert("x-forwarded-proto", "https".parse().unwrap());
        if !xff.is_empty() {
            req.headers_mut()
                .insert("x-forwarded-for", xff.parse().unwrap());
        }
        let res = handler(req).await;
        assert_eq!(res.status(), StatusCode::NO_CONTENT, "{name}");
        assert_eq!(*seen.lock().unwrap(), want, "{name}");
    }
}

#[tokio::test]
async fn test_readyz_waiter_leaves_at_deadline() {
    let release = Arc::new(Notify::new());
    let started = Arc::new(Notify::new());
    let release_p = release.clone();
    let started_p = started.clone();

    let ready = shared_ready(Arc::new(move || {
        let release_p = release_p.clone();
        let started_p = started_p.clone();
        Box::pin(async move {
            started_p.notify_one();
            release_p.notified().await;
            Ok(())
        })
    }));

    let first = ready.clone();
    let bg = tokio::spawn(async move { first().await });
    started.notified().await;

    let waited = tokio::time::timeout(Duration::from_millis(50), ready()).await;
    assert!(waited.is_err(), "waiter should time out while probe stalls");

    release.notify_waiters();
    assert_eq!(bg.await.expect("bg task"), Ok(()));
}

#[tokio::test]
async fn test_listener_lifecycle() {
    for secure in [false, true] {
        let srv = Arc::new(Server::new("127.0.0.1:0", None));
        let mut roots = RootCertStore::empty();
        let _dir = if secure {
            let dir = Scratch::new("lifecycle-tls");
            let (cert, _) = noxa_tlscert::ensure(&dir.0, None, None, &[]).expect("cert");
            roots.add(cert.chain[0].clone()).expect("root");
            srv.set_tls_certificate(cert).expect("set tls");
            Some(dir)
        } else {
            None
        };

        let (tx, rx) = oneshot::channel();
        let srv_bg = srv.clone();
        let server_task = tokio::spawn(async move { srv_bg.start_notifying(Some(tx)).await });

        let addr = tokio::time::timeout(Duration::from_secs(3), rx)
            .await
            .expect("listener started")
            .expect("addr");

        for endpoint in ["/healthz", "/readyz"] {
            let req = Request::builder()
                .method(Method::GET)
                .uri(endpoint)
                .header("host", addr.to_string())
                .body(Empty::<Bytes>::new())
                .unwrap();

            let tcp = TcpStream::connect(addr).await.expect("connect");
            let status = if secure {
                let tls_cfg =
                    ClientConfig::builder_with_provider(Arc::new(noxa_tlscert::provider()))
                        .with_protocol_versions(&[&rustls::version::TLS13, &rustls::version::TLS12])
                        .unwrap()
                        .with_root_certificates(roots.clone())
                        .with_no_client_auth();
                let connector = TlsConnector::from(Arc::new(tls_cfg));
                let tls = connector
                    .connect(ServerName::try_from("localhost").unwrap(), tcp)
                    .await
                    .expect("tls connect");
                let (mut sender, conn) = http1::handshake(TokioIo::new(tls)).await.expect("h1");
                tokio::spawn(async move {
                    let _ = conn.await;
                });
                let resp = sender.send_request(req).await.expect("send");
                let status = resp.status();
                let _ = resp.into_body().collect().await.expect("body");
                status
            } else {
                let (mut sender, conn) = http1::handshake(TokioIo::new(tcp)).await.expect("h1");
                tokio::spawn(async move {
                    let _ = conn.await;
                });
                let resp = sender.send_request(req).await.expect("send");
                let status = resp.status();
                let _ = resp.into_body().collect().await.expect("body");
                status
            };
            assert_eq!(status, StatusCode::OK, "secure={secure} {endpoint}");
        }

        srv.shutdown(Duration::from_secs(3))
            .await
            .expect("shutdown");
        tokio::time::timeout(Duration::from_secs(3), server_task)
            .await
            .expect("start returned")
            .expect("join")
            .expect("clean shutdown");
    }
}

#[tokio::test]
async fn test_listener_reports_bind_failure() {
    let occupied = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = occupied.local_addr().unwrap().to_string();
    let srv = Server::new(addr, None);
    let res = tokio::time::timeout(Duration::from_secs(3), srv.start())
        .await
        .expect("bind failure returned");
    assert!(res.is_err(), "occupied address should fail to bind");
    drop(occupied);
}

#[tokio::test]
async fn test_require_secure_credentials_non_utf8_xff() {
    let seen = Arc::new(std::sync::Mutex::new(String::new()));
    let seen_h = seen.clone();
    let handler = require_secure_credentials(
        handler_fn(move |req| {
            let seen_h = seen_h.clone();
            async move {
                *seen_h.lock().unwrap() = peer_info(&req).remote_addr;
                let mut r = Response::new(Bytes::new());
                *r.status_mut() = StatusCode::NO_CONTENT;
                r
            }
        }),
        vec!["172.18.0.0/24".parse().unwrap()],
    );

    // Case 1: Two X-Forwarded-For headers where the rightmost is non-UTF-8.
    // Must halt immediately at the peer instead of silently skipping to the left header.
    let mut req = make_request(Method::GET, "/events", "172.18.0.2:1234");
    set_peer_info(
        &mut req,
        PeerInfo {
            remote_addr: "172.18.0.2:1234".to_owned(),
            is_tls: true,
        },
    );
    req.headers_mut()
        .append("x-forwarded-for", HeaderValue::from_static("203.0.113.9"));
    req.headers_mut().append(
        "x-forwarded-for",
        HeaderValue::from_bytes(b"\xff\xfe").expect("non-utf8 header"),
    );
    let res = handler(req).await;
    assert_eq!(res.status(), StatusCode::NO_CONTENT);
    assert_eq!(*seen.lock().unwrap(), "172.18.0.2:1234");

    // Case 2: Non-UTF-8 hop followed by a trusted hop -> halts at last trusted hop.
    seen.lock().unwrap().clear();
    let mut req2 = make_request(Method::GET, "/events", "172.18.0.2:1234");
    set_peer_info(
        &mut req2,
        PeerInfo {
            remote_addr: "172.18.0.2:1234".to_owned(),
            is_tls: true,
        },
    );
    req2.headers_mut()
        .append("x-forwarded-for", HeaderValue::from_static("203.0.113.9"));
    req2.headers_mut().append(
        "x-forwarded-for",
        HeaderValue::from_bytes(b"\xff, 172.18.0.5").expect("mixed header"),
    );
    let res2 = handler(req2).await;
    assert_eq!(res2.status(), StatusCode::NO_CONTENT);
    assert_eq!(*seen.lock().unwrap(), "172.18.0.5:0");
}

#[tokio::test]
async fn test_shared_ready_panic_recovery_caches_error() {
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_p = calls.clone();
    let ready = shared_ready(Arc::new(move || {
        let calls_p = calls_p.clone();
        Box::pin(async move {
            calls_p.fetch_add(1, Ordering::SeqCst);
            panic!("simulated probe panic");
        })
    }));

    // Fire several concurrent callers; none should hang or spin-loop.
    let mut handles = Vec::new();
    for _ in 0..8 {
        let r = ready.clone();
        handles.push(tokio::spawn(async move {
            tokio::time::timeout(Duration::from_secs(2), r())
                .await
                .expect("waiter did not hang")
        }));
    }
    for h in handles {
        let res = h.await.expect("join");
        assert_eq!(res, Err("readiness probe panicked".to_owned()));
    }
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "panicking probe must be cached and not spin-looped"
    );
}

#[tokio::test]
async fn test_operational_headers_preserve_downstream_override() {
    let srv = Server::new("127.0.0.1:0", None);
    srv.handle_get(
        "/custom-cc",
        handler_fn(|_| async {
            let mut res = Response::new(Bytes::new());
            res.headers_mut().insert(
                "cache-control",
                HeaderValue::from_static("private, max-age=5"),
            );
            res
        }),
    );
    let res = srv.handler()(make_request(Method::GET, "/custom-cc", "127.0.0.1:1234")).await;
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(
        res.headers().get("cache-control").unwrap(),
        "private, max-age=5"
    );
    assert_eq!(
        res.headers().get("x-content-type-options").unwrap(),
        "nosniff"
    );
}

#[tokio::test]
async fn test_request_body_limit_and_timeout_operational_headers() {
    let timeouts = ServerTimeouts {
        read_header_timeout: Duration::from_secs(2),
        read_timeout: Duration::from_millis(200),
        write_timeout: Duration::from_secs(2),
        idle_timeout: Duration::from_millis(300),
        max_header_bytes: MAX_HEADERS,
    };
    let srv = Arc::new(Server::new("127.0.0.1:0", None).with_timeouts(timeouts));
    let seen_upload = Arc::new(AtomicUsize::new(0));
    let seen_u = seen_upload.clone();
    srv.handle(
        "/upload",
        handler_fn(move |req| {
            let seen_u = seen_u.clone();
            async move {
                seen_u.fetch_add(req.body().len(), Ordering::SeqCst);
                Response::new(Bytes::from_static(b"ok"))
            }
        }),
    );

    let (tx, rx) = oneshot::channel();
    let srv_bg = srv.clone();
    let server_task = tokio::spawn(async move { srv_bg.start_notifying(Some(tx)).await });
    let addr = tokio::time::timeout(Duration::from_secs(3), rx)
        .await
        .expect("started")
        .expect("addr");

    // 1. Oversized body (> MAX_REQUEST_BODY_BYTES) -> 413 with operational headers.
    {
        let tcp = TcpStream::connect(addr).await.expect("connect");
        let (mut sender, conn) = http1::handshake(TokioIo::new(tcp)).await.expect("h1");
        tokio::spawn(async move {
            let _ = conn.await;
        });
        let req = Request::builder()
            .method(Method::POST)
            .uri("/upload")
            .header("host", addr.to_string())
            .body(Full::new(Bytes::from(vec![
                b'a';
                MAX_REQUEST_BODY_BYTES + 1
            ])))
            .unwrap();
        let resp = sender.send_request(req).await.expect("send");
        assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(resp.headers().get("cache-control").unwrap(), "no-store");
        assert_eq!(
            resp.headers().get("x-content-type-options").unwrap(),
            "nosniff"
        );
        assert_eq!(seen_upload.load(Ordering::SeqCst), 0);
    }

    // 2. Slow incomplete body -> 408 Request Timeout with operational headers.
    {
        let mut tcp = TcpStream::connect(addr).await.expect("connect");
        tcp.write_all(
            format!("POST /upload HTTP/1.1\r\nHost: {addr}\r\nContent-Length: 100\r\n\r\nhi")
                .as_bytes(),
        )
        .await
        .expect("write");
        let mut raw = Vec::new();
        let _ = tokio::time::timeout(Duration::from_secs(2), tcp.read_to_end(&mut raw))
            .await
            .expect("read 408");
        let text = String::from_utf8_lossy(&raw);
        assert!(text.starts_with("HTTP/1.1 408 "), "got: {text}");
        let lower = text.to_ascii_lowercase();
        assert!(lower.contains("cache-control: no-store"), "got: {text}");
        assert!(
            lower.contains("x-content-type-options: nosniff"),
            "got: {text}"
        );
    }

    // 3. Idle TCP connection is closed after idle_timeout.
    {
        let mut tcp = TcpStream::connect(addr).await.expect("connect");
        let mut buf = [0u8; 16];
        let n = tokio::time::timeout(Duration::from_secs(2), tcp.read(&mut buf))
            .await
            .expect("idle connection should close")
            .expect("read eof");
        assert_eq!(n, 0, "expected EOF after idle_timeout");
    }

    srv.shutdown(Duration::from_secs(3))
        .await
        .expect("shutdown");
    server_task.await.expect("join").expect("clean shutdown");
}
