#![forbid(unsafe_code)]

//! Live loopback QUIC control-channel E2E tests for `noxa-server`
//! (ports of `internal/server/quic_test.go`).

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use noxa_auth::{Ban, User};
use noxa_config::Config;
use noxa_netproto::{
    AuthResponse, Authenticate, MSG_AUTH_RESPONSE, MSG_AUTHENTICATE, MSG_PING, MSG_PONG,
    MessageType, Ping, decode, encode,
};
use noxa_quicconn::quinn::Endpoint;
use noxa_quicconn::{ALPN, QuicConn, client_config};
use noxa_server::{
    AuthBackend, BackendError, Deps, MAX_PREAUTH_PER_IP, TcpServer, read_frame_limit_async,
    write_frame_async,
};
use noxa_tlscert::{
    Certificate, ensure as ensure_tls_cert, fingerprint_der, provider as tls_provider,
};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, SignatureScheme};
use tokio::io::AsyncReadExt;
use tokio::net::TcpStream;
use tokio::sync::oneshot;

struct SingleUserAuth {
    user: User,
    password: String,
}

#[async_trait]
impl AuthBackend for SingleUserAuth {
    async fn authenticate_identifier(
        &self,
        identifier: &str,
        password: &str,
    ) -> Result<Option<User>, BackendError> {
        if identifier == self.user.unique_id || identifier == self.user.nickname {
            if password == self.password {
                return Ok(Some(self.user.clone()));
            }
            return Ok(None);
        }
        Err(BackendError::UserNotFound)
    }

    async fn authenticate_identity_challenge(
        &self,
        _unique_id: &str,
        _server_binding: &str,
        _challenge: &[u8],
        _signature: &[u8],
    ) -> Result<(String, bool), BackendError> {
        Ok((String::new(), false))
    }

    async fn lookup_user(&self, unique_id: &str) -> Result<User, BackendError> {
        if unique_id == self.user.unique_id {
            return Ok(self.user.clone());
        }
        Err(BackendError::UserNotFound)
    }

    async fn lookup_user_by_public_key(&self, _public_key: &str) -> Result<User, BackendError> {
        Err(BackendError::UserNotFound)
    }

    async fn lookup_active_ban(
        &self,
        _unique_id: &str,
        _ip: &str,
    ) -> Result<Option<Ban>, BackendError> {
        Ok(None)
    }

    async fn bind_public_key(
        &self,
        _user_id: i64,
        _public_key: &str,
        _proven: bool,
    ) -> Result<(), BackendError> {
        Ok(())
    }

    async fn set_e2e_public_key(
        &self,
        _user_id: i64,
        _public_key: &str,
    ) -> Result<(), BackendError> {
        Ok(())
    }

    async fn get_e2e_public_key(&self, _unique_id: &str) -> Result<String, BackendError> {
        Ok(String::new())
    }
}

#[derive(Debug)]
struct PinnedVerifier {
    expected_fp: String,
    provider: rustls::crypto::CryptoProvider,
}

impl PinnedVerifier {
    fn new(expected_fp: String) -> Self {
        Self {
            expected_fp,
            provider: tls_provider(),
        }
    }
}

impl ServerCertVerifier for PinnedVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let got = fingerprint_der(end_entity.as_ref());
        if got == self.expected_fp {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(rustls::Error::General(format!(
                "fingerprint mismatch: got {got}, want {}",
                self.expected_fp
            )))
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

fn temp_cert(tag: &str) -> (Certificate, String) {
    static SEQ: AtomicUsize = AtomicUsize::new(0);
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir: PathBuf = std::env::temp_dir().join(format!(
        "noxa-server-quic-e2e-{tag}-{}-{n}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    let pair = ensure_tls_cert(&dir, None, None, &["localhost", "127.0.0.1"])
        .expect("generate loopback cert");
    let _ = std::fs::remove_dir_all(&dir);
    pair
}

fn clone_cert(cert: &Certificate) -> Certificate {
    Certificate {
        chain: cert.chain.clone(),
        key: cert.key.clone_key(),
    }
}

fn test_server(tag: &str, client_timeout_secs: i64) -> (Arc<TcpServer>, Certificate, String) {
    let (cert, fp) = temp_cert(tag);
    let mut cfg = Config::default();
    cfg.tcp_addr = "127.0.0.1:0".to_string();
    cfg.quic_addr = "127.0.0.1:0".to_string();
    cfg.tls_enabled = true;
    cfg.quic_enabled = true;
    cfg.client_timeout_seconds = client_timeout_secs;

    let auth = Arc::new(SingleUserAuth {
        user: User {
            id: 42,
            unique_id: "user-uid".to_string(),
            nickname: "Alice".to_string(),
            display_name: "Alice".to_string(),
            is_bot: false,
        },
        password: "pw".to_string(),
    });
    let deps = Deps {
        auth: Some(auth),
        ..Deps::default()
    };
    let srv = TcpServer::new(cfg, deps);
    srv.use_tls_material(clone_cert(&cert), fp.clone());
    (srv, cert, fp)
}

fn client_endpoint(fp: &str) -> Endpoint {
    let cli_cfg = client_config(Arc::new(PinnedVerifier::new(fp.to_string())))
        .expect("build quic client_config");
    let mut ep = Endpoint::client(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
        .expect("bind client UDP socket");
    ep.set_default_client_config(cli_cfg);
    ep
}

/// Live loopback QUIC E2E: connects over ALPN `noxa-control/1`, verifies the
/// control certificate pin, authenticates, exchanges ping/pong frames, checks
/// transport tag `"quic"`, and disconnects + shuts down cleanly.
#[tokio::test]
async fn quic_control_login_frames_and_clean_shutdown() {
    let (srv, cert, fp) = test_server("login", 10);
    let srv_tcp = Arc::clone(&srv);
    let tcp_task = tokio::spawn(async move { srv_tcp.start().await });
    srv.wait_started().await;

    let (quic_ready_tx, quic_ready_rx) = oneshot::channel();
    let srv_quic = Arc::clone(&srv);
    let quic_task = tokio::spawn(async move {
        srv_quic
            .run_quic_listener("127.0.0.1:0", &cert, Some(quic_ready_tx))
            .await
    });
    let quic_addr = tokio::time::timeout(Duration::from_secs(5), quic_ready_rx)
        .await
        .expect("quic ready timeout")
        .expect("quic ready");
    assert_eq!(srv.quic_local_addr(), Some(quic_addr));

    let ep = client_endpoint(&fp);
    let client_local = ep.local_addr().expect("client local addr");
    let conn = tokio::time::timeout(
        Duration::from_secs(5),
        ep.connect(quic_addr, "localhost").expect("connect"),
    )
    .await
    .expect("connect timeout")
    .expect("quic handshake");

    let hdata = conn
        .handshake_data()
        .expect("handshake data")
        .downcast::<noxa_quicconn::quinn::crypto::rustls::HandshakeData>()
        .expect("rustls handshake data");
    assert_eq!(hdata.protocol.as_deref(), Some(ALPN.as_bytes()));

    let (send, recv) = conn.open_bi().await.expect("open control stream");
    let mut qconn = QuicConn::with_local_addr(conn, send, recv, client_local);

    let auth_frame = encode(
        MSG_AUTHENTICATE,
        &Authenticate {
            username: "user-uid".to_string(),
            password: "pw".to_string(),
            ..Authenticate::default()
        },
    )
    .expect("encode auth");
    write_frame_async(&mut qconn, &auth_frame)
        .await
        .expect("write auth");

    let mut auth_resp: Option<AuthResponse> = None;
    for _ in 0..8 {
        let frame = tokio::time::timeout(
            Duration::from_secs(5),
            read_frame_limit_async(&mut qconn, noxa_netproto::MAX_FRAME_SIZE),
        )
        .await
        .expect("read timeout")
        .expect("read frame");
        if MessageType(frame.msg_type) == MSG_AUTH_RESPONSE {
            auth_resp = Some(decode(Some(&frame)).expect("decode auth response"));
            break;
        }
    }
    let resp = auth_resp.expect("received auth response");
    assert!(resp.ok, "login over QUIC refused: {}", resp.reason);

    let session = srv
        .client_by_id(&resp.client_id)
        .expect("session registered for QUIC client");
    assert_eq!(session.transport_label(), "quic");
    assert_eq!(session.remote_addr(), client_local.to_string());

    // Exchange control Ping -> Pong over the live QUIC stream.
    let ping = encode(MSG_PING, &Ping).expect("encode ping");
    write_frame_async(&mut qconn, &ping)
        .await
        .expect("write ping");
    let mut got_pong = false;
    for _ in 0..8 {
        let frame = tokio::time::timeout(
            Duration::from_secs(5),
            read_frame_limit_async(&mut qconn, noxa_netproto::MAX_FRAME_SIZE),
        )
        .await
        .expect("pong timeout")
        .expect("read pong");
        if MessageType(frame.msg_type) == MSG_PONG {
            got_pong = true;
            break;
        }
    }
    assert!(got_pong, "expected Pong over QUIC control stream");

    qconn.close().await.expect("close client quic conn");
    ep.close(0u32.into(), b"");

    srv.shutdown(Duration::from_secs(5))
        .await
        .expect("server shutdown");
    tcp_task.await.expect("tcp join").expect("tcp ok");
    quic_task.await.expect("quic join").expect("quic ok");
    assert_eq!(srv.quic_local_addr(), None);
}

/// Port of Go `TestQUICControlAuthDeadlineClosesIdleConnection`: an idle QUIC
/// connection that never opens/writes its control stream is closed at the auth
/// deadline.
#[tokio::test]
async fn quic_control_auth_deadline_closes_idle_connection() {
    let (srv, cert, fp) = test_server("idle-deadline", 1);
    srv.mark_running_for_external();

    let (quic_ready_tx, quic_ready_rx) = oneshot::channel();
    let srv_quic = Arc::clone(&srv);
    let quic_task = tokio::spawn(async move {
        srv_quic
            .run_quic_listener("127.0.0.1:0", &cert, Some(quic_ready_tx))
            .await
    });
    let quic_addr = quic_ready_rx.await.expect("quic ready");

    let ep = client_endpoint(&fp);
    let conn = ep
        .connect(quic_addr, "localhost")
        .expect("connect")
        .await
        .expect("handshake");

    // Never open/write the control stream; server must close the connection
    // when the 1-second auth deadline expires.
    tokio::time::timeout(Duration::from_secs(5), conn.closed())
        .await
        .expect("idle QUIC connection outlived the auth deadline");

    ep.close(0u32.into(), b"");
    srv.shutdown(Duration::from_secs(5))
        .await
        .expect("shutdown");
    quic_task.await.expect("quic join").expect("quic ok");
}

/// Port of Go `TestQUICControlSharesPreauthLimit`: QUIC connections hold
/// pre-auth slots before opening a stream and share the per-IP cap with TCP.
#[tokio::test]
async fn quic_control_shares_preauth_limit_with_tcp() {
    let (srv, cert, fp) = test_server("preauth-cap", 10);
    let srv_tcp = Arc::clone(&srv);
    let tcp_task = tokio::spawn(async move { srv_tcp.start().await });
    srv.wait_started().await;
    let tcp_addr = srv.local_addr().expect("tcp local addr");

    let (quic_ready_tx, quic_ready_rx) = oneshot::channel();
    let srv_quic = Arc::clone(&srv);
    let quic_task = tokio::spawn(async move {
        srv_quic
            .run_quic_listener("127.0.0.1:0", &cert, Some(quic_ready_tx))
            .await
    });
    let quic_addr = quic_ready_rx.await.expect("quic ready");

    let mut held = Vec::with_capacity(MAX_PREAUTH_PER_IP);
    for _ in 0..MAX_PREAUTH_PER_IP {
        let ep = client_endpoint(&fp);
        let conn = ep
            .connect(quic_addr, "localhost")
            .expect("connect")
            .await
            .expect("dial QUIC within limit");
        held.push((ep, conn));
    }

    // One more QUIC connection from the same loopback IP must be refused.
    let extra_ep = client_endpoint(&fp);
    let extra_res = tokio::time::timeout(
        Duration::from_secs(3),
        extra_ep.connect(quic_addr, "localhost").expect("connect"),
    )
    .await;
    assert!(
        matches!(extra_res, Ok(Err(_))),
        "QUIC connection over per-IP pre-auth limit should be refused, got: {extra_res:?}"
    );
    extra_ep.close(0u32.into(), b"");

    // A TCP connection from the same loopback IP must also be closed at once.
    let mut tcp = TcpStream::connect(tcp_addr).await.expect("dial TCP");
    let mut one = [0u8; 1];
    let read_res = tokio::time::timeout(Duration::from_secs(2), tcp.read(&mut one)).await;
    assert!(
        matches!(read_res, Ok(Ok(0)) | Ok(Err(_))),
        "TCP should be rejected while QUIC holds all per-IP pre-auth slots, got: {read_res:?}"
    );

    // Dropping/closing one QUIC connection releases its slot.
    let (ep0, conn0) = held.remove(0);
    conn0.close(0u32.into(), b"");
    ep0.close(0u32.into(), b"");

    let mut recovered = false;
    for _ in 0..50 {
        let ep = client_endpoint(&fp);
        if let Ok(Ok(c)) = tokio::time::timeout(
            Duration::from_secs(2),
            ep.connect(quic_addr, "localhost").expect("connect"),
        )
        .await
        {
            c.close(0u32.into(), b"");
            ep.close(0u32.into(), b"");
            recovered = true;
            break;
        }
        ep.close(0u32.into(), b"");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(recovered, "slot of closed QUIC connection was not released");

    for (ep, conn) in held {
        conn.close(0u32.into(), b"");
        ep.close(0u32.into(), b"");
    }
    srv.shutdown(Duration::from_secs(5))
        .await
        .expect("shutdown");
    tcp_task.await.expect("tcp join").expect("tcp ok");
    quic_task.await.expect("quic join").expect("quic ok");
}

/// Port of Go `TestQUICControlLoginAndMigration`: after logging in over QUIC,
/// rebinding the client endpoint to a new loopback UDP socket migrates the
/// QUIC path without dropping the control session, and `Client::remote_addr()`
/// / `Client::remote_ip()` reflect the new peer address.
#[tokio::test]
async fn quic_control_login_and_migration() {
    let (srv, cert, fp) = test_server("migration", 10);
    srv.mark_running_for_external();

    let (quic_ready_tx, quic_ready_rx) = oneshot::channel();
    let srv_quic = Arc::clone(&srv);
    let quic_task = tokio::spawn(async move {
        srv_quic
            .run_quic_listener("127.0.0.1:0", &cert, Some(quic_ready_tx))
            .await
    });
    let quic_addr = tokio::time::timeout(Duration::from_secs(5), quic_ready_rx)
        .await
        .expect("quic ready timeout")
        .expect("quic ready");
    assert_eq!(srv.quic_local_addr(), Some(quic_addr));

    let ep = client_endpoint(&fp);
    let initial_local = ep.local_addr().expect("initial client local addr");
    let conn = tokio::time::timeout(
        Duration::from_secs(5),
        ep.connect(quic_addr, "localhost").expect("connect"),
    )
    .await
    .expect("connect timeout")
    .expect("quic handshake");

    let (send, recv) = conn.open_bi().await.expect("open control stream");
    let mut qconn = QuicConn::with_local_addr(conn, send, recv, initial_local);

    let auth_frame = encode(
        MSG_AUTHENTICATE,
        &Authenticate {
            username: "user-uid".to_string(),
            password: "pw".to_string(),
            ..Authenticate::default()
        },
    )
    .expect("encode auth");
    write_frame_async(&mut qconn, &auth_frame)
        .await
        .expect("write auth");

    let mut auth_resp: Option<AuthResponse> = None;
    for _ in 0..8 {
        let frame = tokio::time::timeout(
            Duration::from_secs(5),
            read_frame_limit_async(&mut qconn, noxa_netproto::MAX_FRAME_SIZE),
        )
        .await
        .expect("read timeout")
        .expect("read frame");
        if MessageType(frame.msg_type) == MSG_AUTH_RESPONSE {
            auth_resp = Some(decode(Some(&frame)).expect("decode auth response"));
            break;
        }
    }
    let resp = auth_resp.expect("received auth response");
    assert!(resp.ok, "login over QUIC refused: {}", resp.reason);

    let session = srv
        .client_by_id(&resp.client_id)
        .expect("session registered for QUIC client");
    assert_eq!(session.remote_addr(), initial_local.to_string());
    assert_eq!(session.remote_ip(), initial_local.ip().to_string());

    // Rebind the client QUIC endpoint onto a fresh loopback UDP socket.
    let new_socket = std::net::UdpSocket::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
        .expect("bind new loopback UDP socket");
    let migrated_local = new_socket.local_addr().expect("migrated local addr");
    assert_ne!(migrated_local, initial_local);
    ep.rebind(new_socket).expect("rebind client endpoint");

    // Exchange control Ping -> Pong over the migrated path until path
    // validation completes and the server observes the new peer socket.
    let ping = encode(MSG_PING, &Ping).expect("encode ping");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let mut migrated = false;
    while tokio::time::Instant::now() < deadline {
        write_frame_async(&mut qconn, &ping)
            .await
            .expect("write ping after migration");
        let mut got_pong = false;
        for _ in 0..8 {
            let frame = tokio::time::timeout(
                Duration::from_secs(2),
                read_frame_limit_async(&mut qconn, noxa_netproto::MAX_FRAME_SIZE),
            )
            .await
            .expect("pong timeout after migration")
            .expect("read pong after migration");
            if MessageType(frame.msg_type) == MSG_PONG {
                got_pong = true;
                break;
            }
        }
        assert!(got_pong, "expected Pong after QUIC path migration");
        if session.remote_addr() == migrated_local.to_string() {
            migrated = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(
        migrated,
        "server Client::remote_addr() did not update after QUIC migration: got {}, want {}",
        session.remote_addr(),
        migrated_local
    );
    assert_eq!(session.remote_ip(), migrated_local.ip().to_string());

    qconn.close().await.expect("close migrated quic conn");
    ep.close(0u32.into(), b"");
    srv.shutdown(Duration::from_secs(5))
        .await
        .expect("shutdown");
    quic_task.await.expect("quic join").expect("quic ok");
    assert_eq!(srv.quic_local_addr(), None);
}

#[tokio::test]
async fn bind_quic_endpoint_accepts_hostless_addr_and_abort_clears_local_addr() {
    let (srv, cert, _fp) = test_server("hostless-abort", 10);
    srv.mark_running_for_external();

    let ep = TcpServer::bind_quic_endpoint(":0", &cert)
        .await
        .expect("bind hostless :0 QUIC endpoint");
    let bound = ep.local_addr().expect("bound addr");
    assert_ne!(bound.port(), 0);

    let srv_quic = Arc::clone(&srv);
    let quic_task = tokio::spawn(async move { srv_quic.serve_quic(ep).await });

    // Wait briefly until serve_quic registers quic_local_addr.
    let mut registered = false;
    for _ in 0..50 {
        if srv.quic_local_addr() == Some(bound) {
            registered = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(registered, "serve_quic did not register quic_local_addr");

    // Aborting the task must run the RAII guard and clear quic_local_addr.
    quic_task.abort();
    let _ = quic_task.await;
    assert_eq!(srv.quic_local_addr(), None);
}
