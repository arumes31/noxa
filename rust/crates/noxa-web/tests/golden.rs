//! Repeats every line of `rust/golden/web/golden.txt`.

use std::sync::Arc;

use bytes::Bytes;
use http::{HeaderValue, Method, Request, Response, StatusCode};
use noxa_config::WebConfig;
use noxa_health::{PeerInfo, set_peer_info};
use noxa_web::{BoxFuture, ControlServer, Server, WsConn};
use tokio::sync::watch;

const GOLDEN: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../golden/web/golden.txt");

struct StubControl {
    guest: bool,
    password: bool,
}

impl ControlServer for StubControl {
    fn serve_external_conn(
        &self,
        mut conn: WsConn,
        _shutdown: watch::Receiver<bool>,
    ) -> BoxFuture<'static, Result<(), String>> {
        Box::pin(async move {
            let _ = conn.close().await;
            Ok(())
        })
    }

    fn web_guest_login_policy(&self) -> (bool, bool) {
        (self.guest, self.password)
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn hdr(res: &Response<Bytes>, name: &str) -> String {
    res.headers()
        .get(name)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_owned()
}

#[tokio::test]
async fn golden() {
    let text = std::fs::read_to_string(GOLDEN).expect("golden file");
    let dir = std::env::temp_dir().join(format!("noxa-web-golden-rs-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("assets")).unwrap();
    std::fs::write(dir.join("index.html"), b"<!doctype html>app").unwrap();
    std::fs::write(dir.join("assets").join("main-abc.js"), b"console.log(1)").unwrap();
    std::fs::write(dir.join("manifest.webmanifest"), br#"{"name":"noXa"}"#).unwrap();
    std::fs::write(dir.join("sw.js"), b"self.skipWaiting()").unwrap();

    let cfg = WebConfig {
        enabled: true,
        addr: "127.0.0.1:0".into(),
        public_url: "https://chat.example".into(),
        allowed_origins: vec!["https://extra.example:8443".into()],
        trusted_proxies: vec!["127.0.0.0/8".into(), "10.0.0.0/8".into()],
        app_dir: dir.to_string_lossy().into_owned(),
        max_devices_per_account: 10,
        ws_connections_per_ip: 2,
        ws_attempts_per_minute: 30,
        ..WebConfig::default()
    };

    let srv = Server::new(
        cfg.clone(),
        "noXa test",
        Some(Arc::new(StubControl {
            guest: true,
            password: true,
        })),
    )
    .unwrap();
    srv.set_version("<version>");
    let handler = srv.handler();

    let mut dev_enabled = false;
    let mut count = 0usize;

    for (index, line) in text.lines().enumerate() {
        let fields: Vec<&str> = line.split('\t').collect();
        let got = match fields[0] {
            "new_nil" => {
                let err = Server::new(cfg.clone(), "noXa", None)
                    .err()
                    .expect("expected error");
                format!("new_nil\t{err}")
            }
            "http" => {
                let name = fields[1];
                let (method, path, remote, is_tls, origin, xfp, xff) = match name {
                    "info_tls" => (
                        Method::GET,
                        "/api/v1/web/info",
                        "198.51.100.5:4000",
                        true,
                        "",
                        "",
                        "",
                    ),
                    "info_proxy_https" => (
                        Method::GET,
                        "/api/v1/web/info",
                        "127.0.0.1:4000",
                        false,
                        "",
                        "https",
                        "203.0.113.7",
                    ),
                    "info_proxy_plain_rejected" => (
                        Method::GET,
                        "/api/v1/web/info",
                        "127.0.0.1:4000",
                        false,
                        "",
                        "",
                        "203.0.113.7",
                    ),
                    "info_untrusted_plain_rejected" => (
                        Method::GET,
                        "/api/v1/web/info",
                        "198.51.100.5:4000",
                        false,
                        "",
                        "https",
                        "",
                    ),
                    "root_redirect" => (Method::GET, "/", "127.0.0.1:4000", true, "", "", ""),
                    "share_post_redirect" => (
                        Method::POST,
                        "/app/share",
                        "127.0.0.1:4000",
                        true,
                        "",
                        "",
                        "",
                    ),
                    "app_index" => (Method::GET, "/app/", "127.0.0.1:4000", true, "", "", ""),
                    "app_spa_fallback" => (
                        Method::GET,
                        "/app/channels/general",
                        "127.0.0.1:4000",
                        true,
                        "",
                        "",
                        "",
                    ),
                    "app_link" => (Method::GET, "/link", "127.0.0.1:4000", true, "", "", ""),
                    "app_invite" => (
                        Method::GET,
                        "/invite/42",
                        "127.0.0.1:4000",
                        true,
                        "",
                        "",
                        "",
                    ),
                    "app_asset_immutable" => (
                        Method::GET,
                        "/app/assets/main-abc.js",
                        "127.0.0.1:4000",
                        true,
                        "",
                        "",
                        "",
                    ),
                    "app_manifest" => (
                        Method::GET,
                        "/app/manifest.webmanifest",
                        "127.0.0.1:4000",
                        true,
                        "",
                        "",
                        "",
                    ),
                    "app_sw" => (
                        Method::GET,
                        "/app/sw.js",
                        "127.0.0.1:4000",
                        true,
                        "",
                        "",
                        "",
                    ),
                    "app_missing_ext" => (
                        Method::GET,
                        "/app/missing.js",
                        "127.0.0.1:4000",
                        true,
                        "",
                        "",
                        "",
                    ),
                    "ft_unconfigured" => (
                        Method::GET,
                        "/ft",
                        "127.0.0.1:4000",
                        true,
                        "https://chat.example",
                        "",
                        "",
                    ),
                    "ws_foreign_origin" => (
                        Method::GET,
                        "/ws",
                        "127.0.0.1:4000",
                        true,
                        "https://evil.example",
                        "",
                        "",
                    ),
                    "ws_loopback_denied_prod" => (
                        Method::GET,
                        "/ws",
                        "127.0.0.1:4000",
                        true,
                        "http://127.0.0.1:5174",
                        "",
                        "",
                    ),
                    "ws_post_405" => (Method::POST, "/ws", "127.0.0.1:4000", true, "", "", ""),
                    other => panic!("unknown http case {other}"),
                };
                let mut req = Request::builder()
                    .method(method)
                    .uri(path)
                    .body(Bytes::new())
                    .unwrap();
                set_peer_info(
                    &mut req,
                    PeerInfo {
                        remote_addr: remote.into(),
                        is_tls,
                    },
                );
                if !origin.is_empty() {
                    req.headers_mut()
                        .insert("origin", HeaderValue::from_str(origin).unwrap());
                }
                if !xfp.is_empty() {
                    req.headers_mut()
                        .insert("x-forwarded-proto", HeaderValue::from_str(xfp).unwrap());
                }
                if !xff.is_empty() {
                    req.headers_mut()
                        .insert("x-forwarded-for", HeaderValue::from_str(xff).unwrap());
                }
                let res = handler(req).await;
                format!(
                    "http\t{name}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}|{}",
                    res.status().as_u16(),
                    hdr(&res, "content-type"),
                    hdr(&res, "cache-control"),
                    hdr(&res, "location"),
                    hdr(&res, "service-worker-allowed"),
                    hdr(&res, "content-security-policy"),
                    hdr(&res, "x-content-type-options"),
                    hdr(&res, "referrer-policy"),
                    hdr(&res, "cross-origin-opener-policy"),
                    hdr(&res, "permissions-policy"),
                    hdr(&res, "strict-transport-security"),
                    hex(res.body()),
                )
            }
            "origin_dev" => {
                if !dev_enabled {
                    srv.allow_loopback_origins();
                    dev_enabled = true;
                }
                let name = fields[1];
                let origin = match name {
                    "prod_origin" => "https://chat.example",
                    "allowed_extra" => "https://extra.example:8443",
                    "dev_localhost" => "http://localhost",
                    "dev_127_port" => "http://127.0.0.1:5174",
                    "dev_v6_port" => "https://[::1]:8443",
                    "dev_path_rejected" => "http://localhost/",
                    "dev_lan_rejected" => "http://192.168.1.2",
                    "dev_spoof_rejected" => "http://localhost.evil.example",
                    "dev_null_rejected" => "null",
                    other => panic!("unknown origin_dev {other}"),
                };
                let mut req = Request::builder()
                    .method(Method::GET)
                    .uri("/ws")
                    .body(Bytes::new())
                    .unwrap();
                set_peer_info(
                    &mut req,
                    PeerInfo {
                        remote_addr: "127.0.0.1:4000".into(),
                        is_tls: true,
                    },
                );
                req.headers_mut()
                    .insert("origin", HeaderValue::from_str(origin).unwrap());
                let res = handler(req).await;
                // Passing origin & admission reaches the buffered upgrade check (400);
                // rejected origins fail with 403.
                assert!(
                    res.status() == StatusCode::BAD_REQUEST
                        || res.status() == StatusCode::FORBIDDEN,
                    "origin_dev {name}: unexpected status {}",
                    res.status()
                );
                let allowed = res.status() == StatusCode::BAD_REQUEST;
                format!("origin_dev\t{name}\t{allowed}")
            }
            other => panic!("line {}: unknown kind {other}", index + 1),
        };
        assert_eq!(got, line, "line {}", index + 1);
        count += 1;
    }

    let _ = std::fs::remove_dir_all(&dir);
    println!("golden web: {count} lines");
}
