//! Unit tests ported from `internal/webpush/webpush_test.go` and
//! `internal/webpush/client_test.go`.

use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use aws_lc_rs::agreement::{ECDH_P256, PrivateKey};
use aws_lc_rs::rand::{SecureRandom, SystemRandom};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use bytes::Bytes;
use http::{HeaderMap, Request, Response, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use noxa_webpush::{
    DeliveryClient, Error, MAX_PAYLOAD, MAX_RETRY_AFTER, Message, Sender, Subscription, Urgency,
    Vapid, decrypt_with_raw_key, encrypt, load_or_create_vapid, parse_retry_after, post_request,
    proxy_dial_addr,
};
use rustls::{RootCertStore, ServerConfig};
use time::{Date, Month, OffsetDateTime, PrimitiveDateTime, Time};
use tokio::net::TcpListener;
use tokio_rustls::TlsAcceptor;
use url::Url;

struct Scratch(std::path::PathBuf);

impl Scratch {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "noxa-webpush-{tag}-{}-{}",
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

fn test_subscription(endpoint: &str) -> (Subscription, Vec<u8>) {
    let rng = SystemRandom::new();
    let mut raw_priv = [0u8; 32];
    let priv_key = loop {
        rng.fill(&mut raw_priv).expect("rng");
        if let Ok(k) = PrivateKey::from_private_key(&ECDH_P256, &raw_priv) {
            break k;
        }
    };
    let pub_key = priv_key.compute_public_key().expect("pub");
    let mut auth = [0u8; 16];
    rng.fill(&mut auth).expect("auth");
    (
        Subscription {
            endpoint: endpoint.to_owned(),
            p256dh: pub_key.as_ref().to_vec(),
            auth: auth.to_vec(),
        },
        raw_priv.to_vec(),
    )
}

async fn start_http_server<F>(handler: F) -> (SocketAddr, tokio::task::JoinHandle<()>)
where
    F: Fn(Request<Bytes>) -> Response<Bytes> + Send + Sync + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().unwrap();
    let handler = Arc::new(handler);
    let task = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let handler = handler.clone();
            tokio::spawn(async move {
                let svc = service_fn(move |req: Request<Incoming>| {
                    let handler = handler.clone();
                    async move {
                        let (parts, body) = req.into_parts();
                        let bytes = body
                            .collect()
                            .await
                            .map(|c| c.to_bytes())
                            .unwrap_or_default();
                        let resp = handler(Request::from_parts(parts, bytes));
                        let (rparts, rbody) = resp.into_parts();
                        Ok::<_, std::convert::Infallible>(Response::from_parts(
                            rparts,
                            Full::new(rbody),
                        ))
                    }
                });
                let _ = http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), svc)
                    .await;
            });
        }
    });
    (addr, task)
}

async fn start_tls_server<F>(
    handler: F,
) -> (
    SocketAddr,
    RootCertStore,
    Scratch,
    tokio::task::JoinHandle<()>,
)
where
    F: Fn(Request<Bytes>) -> Response<Bytes> + Send + Sync + 'static,
{
    let dir = Scratch::new("tls-push");
    let (cert, _) = noxa_tlscert::ensure(&dir.0, None, None, &[]).expect("cert");
    let mut roots = RootCertStore::empty();
    roots.add(cert.chain[0].clone()).expect("root");
    let tls_cfg = ServerConfig::builder_with_provider(Arc::new(noxa_tlscert::provider()))
        .with_protocol_versions(&[&rustls::version::TLS13, &rustls::version::TLS12])
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(cert.chain, cert.key)
        .expect("server tls");
    let acceptor = TlsAcceptor::from(Arc::new(tls_cfg));

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().unwrap();
    let handler = Arc::new(handler);
    let task = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let acceptor = acceptor.clone();
            let handler = handler.clone();
            tokio::spawn(async move {
                let Ok(tls) = acceptor.accept(stream).await else {
                    return;
                };
                let svc = service_fn(move |req: Request<Incoming>| {
                    let handler = handler.clone();
                    async move {
                        let (parts, body) = req.into_parts();
                        let bytes = body
                            .collect()
                            .await
                            .map(|c| c.to_bytes())
                            .unwrap_or_default();
                        let resp = handler(Request::from_parts(parts, bytes));
                        let (rparts, rbody) = resp.into_parts();
                        Ok::<_, std::convert::Infallible>(Response::from_parts(
                            rparts,
                            Full::new(rbody),
                        ))
                    }
                });
                let _ = http1::Builder::new()
                    .serve_connection(TokioIo::new(tls), svc)
                    .await;
            });
        }
    });
    (addr, roots, dir, task)
}

#[test]
fn test_encrypt_round_trip() {
    let (sub, ua_priv) = test_subscription("https://push.example/x");
    let payload = br#"{"kind":"dm","title":"New message"}"#;
    let body = encrypt(&sub, payload).expect("encrypt");
    let got = decrypt_with_raw_key(&ua_priv, &sub.p256dh, &sub.auth, &body).expect("decrypt");
    assert_eq!(got, payload);

    // Fresh key and salt per message.
    let again = encrypt(&sub, payload).expect("encrypt again");
    assert_ne!(&body[..16], &again[..16], "salt reused");
    assert_ne!(body, again, "ciphertext reused");
}

#[test]
fn test_encrypt_rejects_oversize_and_bad_keys() {
    let (sub, _) = test_subscription("https://push.example/x");
    assert!(encrypt(&sub, &vec![0u8; MAX_PAYLOAD + 1]).is_err());
    encrypt(&sub, &vec![0u8; MAX_PAYLOAD]).expect("max payload accepted");

    let mut bad = sub.clone();
    bad.p256dh = vec![4, 1, 2];
    assert!(encrypt(&bad, b"x").is_err());

    let http_sub = Subscription {
        endpoint: "http://push.example/x".into(),
        p256dh: sub.p256dh.clone(),
        auth: sub.auth.clone(),
    };
    assert!(http_sub.validate().is_err());
    sub.validate().expect("valid sub");
}

#[tokio::test]
async fn test_vapid_key_persists_and_sends() {
    let dir = Scratch::new("vapid-persist");
    let path = dir.0.join("keys").join("vapid.pem");
    let v1 = Arc::new(load_or_create_vapid(&path, "mailto:ops@example.com").expect("create"));
    let v2 = load_or_create_vapid(&path, "mailto:ops@example.com").expect("reload");
    assert_eq!(v1.public_key(), v2.public_key());
    assert_eq!(v1.public_key().len(), 87);

    let got_headers: Arc<Mutex<HeaderMap>> = Arc::new(Mutex::new(HeaderMap::new()));
    let got_body: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
    let status = Arc::new(Mutex::new(StatusCode::CREATED));

    let h_cap = got_headers.clone();
    let b_cap = got_body.clone();
    let s_cap = status.clone();
    let (addr, roots, _tls_dir, server_task) = start_tls_server(move |req| {
        *h_cap.lock().unwrap() = req.headers().clone();
        *b_cap.lock().unwrap() = req.body().to_vec();
        let mut resp = Response::new(Bytes::new());
        *resp.status_mut() = *s_cap.lock().unwrap();
        resp
    })
    .await;

    let origin = format!("https://{addr}");
    let (sub, ua_priv) = test_subscription(&format!("{origin}/send/abc"));
    let client =
        DeliveryClient::with_proxy_and_roots(Arc::new(|_| Ok(None)), roots, false).expect("client");
    let sender = Sender {
        vapid: v1.clone(),
        client: Some(Arc::new(client)),
        now: None,
    };
    let msg = Message {
        payload: b"hello".to_vec(),
        ttl: Duration::from_secs(60),
        urgency: Some(Urgency::High),
        topic: "dm-1".into(),
    };
    sender.send(&sub, &msg).await.expect("send");

    let headers = got_headers.lock().unwrap().clone();
    assert_eq!(headers.get("content-encoding").unwrap(), "aes128gcm");
    assert_eq!(headers.get("ttl").unwrap(), "60");
    assert_eq!(headers.get("urgency").unwrap(), "high");
    assert_eq!(headers.get("topic").unwrap(), "dm-1");

    let body = got_body.lock().unwrap().clone();
    let plain = decrypt_with_raw_key(&ua_priv, &sub.p256dh, &sub.auth, &body).expect("decrypt");
    assert_eq!(plain, b"hello");

    let auth = headers.get("authorization").unwrap().to_str().unwrap();
    let suffix = format!(", k={}", v1.public_key());
    assert!(auth.starts_with("vapid t=") && auth.ends_with(&suffix));
    let token = auth
        .strip_prefix("vapid t=")
        .unwrap()
        .strip_suffix(&suffix)
        .unwrap();
    assert!(Vapid::verify_token(token, v1.public_key_bytes()));

    let claims_b64 = token.split('.').nth(1).unwrap();
    let claims_json = URL_SAFE_NO_PAD.decode(claims_b64).expect("b64");
    let claims: serde_json::Value = serde_json::from_slice(&claims_json).expect("json");
    assert_eq!(claims["aud"].as_str(), Some(origin.as_str()));
    assert_eq!(claims["sub"].as_str(), Some("mailto:ops@example.com"));
    assert!(claims["exp"].as_i64().unwrap() > OffsetDateTime::now_utc().unix_timestamp());

    *status.lock().unwrap() = StatusCode::GONE;
    assert!(matches!(sender.send(&sub, &msg).await, Err(Error::Gone)));

    *status.lock().unwrap() = StatusCode::TOO_MANY_REQUESTS;
    let err = sender.send(&sub, &msg).await.expect_err("429");
    assert!(!matches!(err, Error::Gone));

    server_task.abort();
}

#[test]
fn test_vapid_requires_subject() {
    let dir = Scratch::new("vapid-subj");
    assert!(load_or_create_vapid(&dir.0.join("v.pem"), " ").is_err());
}

#[tokio::test]
async fn test_status_error_carries_retry_after() {
    let dir = Scratch::new("retry-after");
    let v = Arc::new(
        load_or_create_vapid(&dir.0.join("vapid.pem"), "mailto:ops@example.com").expect("vapid"),
    );
    let state = Arc::new(Mutex::new((StatusCode::TOO_MANY_REQUESTS, "7".to_owned())));
    let state_h = state.clone();
    let (addr, roots, _tls_dir, server_task) = start_tls_server(move |_| {
        let (st, ra) = state_h.lock().unwrap().clone();
        let mut resp = Response::new(Bytes::new());
        *resp.status_mut() = st;
        if !ra.is_empty() {
            resp.headers_mut()
                .insert("retry-after", ra.parse().unwrap());
        }
        resp
    })
    .await;

    let (sub, _) = test_subscription(&format!("https://{addr}/send/x"));
    let client =
        DeliveryClient::with_proxy_and_roots(Arc::new(|_| Ok(None)), roots, false).expect("client");
    let sender = Sender {
        vapid: v,
        client: Some(Arc::new(client)),
        now: None,
    };
    let msg = Message {
        payload: b"x".to_vec(),
        ..Default::default()
    };

    let Error::Status(se) = sender.send(&sub, &msg).await.expect_err("429") else {
        panic!("expected StatusError");
    };
    assert_eq!(se.status, 429);
    assert_eq!(se.retry_after, Duration::from_secs(7));
    assert!(se.retryable());

    *state.lock().unwrap() = (StatusCode::SERVICE_UNAVAILABLE, "99999".to_owned());
    let Error::Status(se) = sender.send(&sub, &msg).await.expect_err("503") else {
        panic!("expected StatusError");
    };
    assert_eq!(se.retry_after, MAX_RETRY_AFTER);
    assert!(se.retryable());

    *state.lock().unwrap() = (StatusCode::BAD_REQUEST, String::new());
    let Error::Status(se) = sender.send(&sub, &msg).await.expect_err("400") else {
        panic!("expected StatusError");
    };
    assert_eq!(se.retry_after, Duration::ZERO);
    assert!(!se.retryable());

    server_task.abort();
}

#[test]
fn test_parse_retry_after() {
    let now = PrimitiveDateTime::new(
        Date::from_calendar_date(2026, Month::November, 6).unwrap(),
        Time::from_hms(12, 0, 0).unwrap(),
    )
    .assume_utc();
    for (value, want) in [
        ("", Duration::ZERO),
        ("30", Duration::from_secs(30)),
        ("-5", Duration::ZERO),
        ("soon", Duration::ZERO),
        ("Fri, 06 Nov 2026 12:00:45 GMT", Duration::from_secs(45)),
        ("Fri, 06 Nov 2026 11:00:00 GMT", Duration::ZERO),
        ("600", Duration::from_secs(600)),
        ("999999999999", Duration::from_secs(600)),
    ] {
        assert_eq!(parse_retry_after(value, now), want, "{value:?}");
    }
}

#[tokio::test]
async fn test_delivery_client_rejects_non_public_destinations() {
    let hit = Arc::new(Mutex::new(false));
    let hit_h = hit.clone();
    let (addr, server_task) = start_http_server(move |_| {
        *hit_h.lock().unwrap() = true;
        Response::new(Bytes::new())
    })
    .await;

    let client = DeliveryClient::with_proxy(Arc::new(|_| Ok(None))).expect("client");
    let req = post_request(&format!("http://{addr}"), Bytes::new()).unwrap();
    let err = client.execute(req).await.expect_err("loopback rejected");
    assert!(
        matches!(err, Error::DestinationNotPublic),
        "unexpected err: {err}"
    );
    assert!(!*hit.lock().unwrap(), "delivery reached loopback service");
    server_task.abort();
}

#[tokio::test]
async fn test_delivery_client_does_not_follow_redirects() {
    let target_hit = Arc::new(Mutex::new(false));
    let hit_h = target_hit.clone();
    let (target_addr, target_task) = start_http_server(move |_| {
        *hit_h.lock().unwrap() = true;
        Response::new(Bytes::new())
    })
    .await;

    let target_url = format!("http://{target_addr}");
    let (redir_addr, redir_task) = start_http_server(move |_| {
        let mut resp = Response::new(Bytes::new());
        *resp.status_mut() = StatusCode::TEMPORARY_REDIRECT;
        resp.headers_mut()
            .insert("location", target_url.parse().unwrap());
        resp
    })
    .await;

    let client =
        DeliveryClient::with_proxy_and_roots(Arc::new(|_| Ok(None)), RootCertStore::empty(), false)
            .expect("client");
    let req = post_request(&format!("http://{redir_addr}"), Bytes::new()).unwrap();
    let err = client.execute(req).await.expect_err("redirect rejected");
    assert!(matches!(err, Error::Redirect), "unexpected err: {err}");
    assert!(!*target_hit.lock().unwrap(), "redirect was followed");

    target_task.abort();
    redir_task.abort();
}

#[test]
fn test_public_addr() {
    for (addr, want) in [
        ("8.8.8.8", true),
        ("2607:f8b0::1", true),
        ("127.0.0.1", false),
        ("10.1.2.3", false),
        ("169.254.169.254", false),
        ("100.64.0.1", false),
        ("::1", false),
        ("fd00::1", false),
        ("fe80::1", false),
        ("::ffff:127.0.0.1", false),
        ("0.0.0.0", false),
    ] {
        let ip: IpAddr = addr.parse().unwrap();
        assert_eq!(noxa_netguard::public(ip), want, "{addr}");
    }
}

#[tokio::test]
async fn test_delivery_client_guards_destinations_with_egress_proxy() {
    let proxied: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let proxied_h = proxied.clone();
    let (proxy_addr, proxy_task) = start_http_server(move |req| {
        let host = req
            .headers()
            .get("host")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_owned();
        proxied_h.lock().unwrap().push(host);
        let mut resp = Response::new(Bytes::new());
        *resp.status_mut() = StatusCode::CREATED;
        resp
    })
    .await;
    let proxy_url = Url::parse(&format!("http://{proxy_addr}")).unwrap();

    let internal_hit = Arc::new(Mutex::new(false));
    let hit_h = internal_hit.clone();
    let (internal_addr, internal_task) = start_http_server(move |_| {
        *hit_h.lock().unwrap() = true;
        Response::new(Bytes::new())
    })
    .await;
    let internal_url = Url::parse(&format!("http://{internal_addr}")).unwrap();
    let internal_host_port = format!(
        "{}:{}",
        internal_url.host_str().unwrap(),
        internal_addr.port()
    );

    let client = DeliveryClient::with_proxy(Arc::new(move |target| {
        let target_hp = match (target.host_str(), target.port()) {
            (Some(h), Some(p)) => format!("{h}:{p}"),
            (Some(h), None) => h.to_owned(),
            _ => String::new(),
        };
        if target_hp == internal_host_port {
            Ok(None)
        } else {
            Ok(Some(proxy_url.clone()))
        }
    }))
    .expect("client");

    let err = client
        .execute(post_request(internal_url.as_str(), Bytes::new()).unwrap())
        .await
        .expect_err("direct loopback refused");
    assert!(matches!(err, Error::DestinationNotPublic));
    assert!(!*internal_hit.lock().unwrap());

    for target in [
        "http://127.0.0.1:9/x",
        "http://[::1]/x",
        "http://169.254.169.254/x",
        "http://localhost/x",
        "http://a.localhost./x",
    ] {
        let err = client
            .execute(post_request(target, Bytes::new()).unwrap())
            .await
            .expect_err(target);
        assert!(
            matches!(err, Error::DestinationNotPublic),
            "{target}: {err}"
        );
    }

    let resp = client
        .execute(post_request("http://push.example/send", Bytes::new()).unwrap())
        .await
        .expect("proxied public delivery");
    assert_eq!(resp.status, StatusCode::CREATED);
    assert_eq!(*proxied.lock().unwrap(), vec!["push.example".to_owned()]);

    proxy_task.abort();
    internal_task.abort();
}

#[test]
fn test_proxy_dial_addr() {
    for (raw, want) in [
        ("http://Proxy.Internal", "proxy.internal:80"),
        ("https://p:8443", "p:8443"),
        ("socks5://10.0.0.5", "10.0.0.5:1080"),
        ("http://[fd00::1]:3128", "[fd00::1]:3128"),
    ] {
        let u = Url::parse(raw).unwrap();
        assert_eq!(proxy_dial_addr(&u), want, "{raw}");
    }
}

#[tokio::test]
async fn test_delivery_client_rejects_unsupported_schemes_and_proxy_schemes() {
    let client =
        DeliveryClient::with_proxy_and_roots(Arc::new(|_| Ok(None)), RootCertStore::empty(), false)
            .expect("client");

    for bad_target in [
        "ftp://push.example/send",
        "file://localhost/etc/passwd",
        "ws://push.example/send",
    ] {
        let req = post_request(bad_target, Bytes::new()).unwrap();
        let err = client.execute(req).await.expect_err(bad_target);
        assert!(
            matches!(err, Error::Transport(ref m) if m.contains("unsupported scheme")),
            "{bad_target}: {err}"
        );
    }

    for bad_proxy in [
        "socks5://127.0.0.1:1080",
        "socks5h://127.0.0.1:1080",
        "ftp://127.0.0.1:21",
    ] {
        let proxy_url = Url::parse(bad_proxy).unwrap();
        let client = DeliveryClient::with_proxy_and_roots(
            Arc::new(move |_| Ok(Some(proxy_url.clone()))),
            RootCertStore::empty(),
            false,
        )
        .expect("client");
        let req = post_request("https://push.example/send", Bytes::new()).unwrap();
        let err = client.execute(req).await.expect_err(bad_proxy);
        assert!(
            matches!(err, Error::Transport(ref m) if m.contains("unsupported proxy scheme")),
            "{bad_proxy}: {err}"
        );
    }
}

#[tokio::test]
async fn test_delivery_client_empty_location_is_not_redirect() {
    let (addr, server_task) = start_http_server(|_| {
        let mut resp = Response::new(Bytes::new());
        *resp.status_mut() = StatusCode::FOUND;
        resp.headers_mut()
            .insert("location", "".parse().expect("empty location"));
        resp
    })
    .await;

    let client =
        DeliveryClient::with_proxy_and_roots(Arc::new(|_| Ok(None)), RootCertStore::empty(), false)
            .expect("client");
    let req = post_request(&format!("http://{addr}/send"), Bytes::new()).unwrap();
    let resp = client
        .execute(req)
        .await
        .expect("empty Location should not trigger Error::Redirect");
    assert_eq!(resp.status, StatusCode::FOUND);
    server_task.abort();
}

#[tokio::test]
async fn test_delivery_client_https_proxy_with_auth() {
    let seen_auth: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let seen_auth_h = seen_auth.clone();
    let (proxy_addr, roots, _dir, proxy_task) = start_tls_server(move |req| {
        *seen_auth_h.lock().unwrap() = req
            .headers()
            .get("proxy-authorization")
            .and_then(|v| v.to_str().ok())
            .map(ToOwned::to_owned);
        let mut resp = Response::new(Bytes::new());
        *resp.status_mut() = StatusCode::CREATED;
        resp
    })
    .await;

    let proxy_url = Url::parse(&format!("https://bob:pw@localhost:{}", proxy_addr.port())).unwrap();
    let client = DeliveryClient::with_proxy_and_roots(
        Arc::new(move |_| Ok(Some(proxy_url.clone()))),
        roots,
        true,
    )
    .expect("client");

    let resp = client
        .execute(post_request("http://push.example/send", Bytes::new()).unwrap())
        .await
        .expect("https proxy delivery");
    assert_eq!(resp.status, StatusCode::CREATED);
    // base64("bob:pw") = "Ym9iOnB3"
    assert_eq!(seen_auth.lock().unwrap().as_deref(), Some("Basic Ym9iOnB3"));
    proxy_task.abort();
}

#[test]
fn test_corrupt_p384_sec1_is_invalid_key_not_wrong_curve() {
    // Minimal SEC1 ECPrivateKey with valid P-384 OID (1.3.132.0.34) but a
    // corrupt 1-byte zero private scalar (0x00). Must fail as InvalidKey, not
    // WrongCurve.
    let der: Vec<u8> = vec![
        0x30, 0x0f, // SEQUENCE (15 bytes)
        0x02, 0x01, 0x01, // INTEGER 1 (version)
        0x04, 0x01, 0x00, // OCTET STRING [0x00] (invalid zero scalar)
        0xa0, 0x07, // [0] EXPLICIT parameters
        0x06, 0x05, 0x2b, 0x81, 0x04, 0x00, 0x22, // OID secp384r1
    ];
    let b64 = base64::engine::general_purpose::STANDARD.encode(&der);
    let pem = format!("-----BEGIN EC PRIVATE KEY-----\n{b64}\n-----END EC PRIVATE KEY-----\n");

    let dir = Scratch::new("corrupt-p384");
    let path = dir.0.join("bad-p384.pem");
    std::fs::write(&path, pem).expect("write");

    let err = load_or_create_vapid(&path, "mailto:ops@example.com").expect_err("must fail");
    assert!(
        matches!(err, Error::InvalidKey { .. }),
        "expected InvalidKey, got: {err:?}"
    );
}

#[test]
fn test_subscription_validate_rejects_leading_space_and_backslash() {
    let (mut sub, _) = test_subscription("https://push.example/send");
    for bad in [
        " https://push.example/send",
        "https://push.example/send ",
        "https://evil.example\\@push.example/send",
        "https://evil.example\\push.example/send",
    ] {
        sub.endpoint = bad.to_owned();
        assert!(
            matches!(sub.validate(), Err(Error::InvalidEndpoint)),
            "should reject {bad:?}"
        );
    }
}
