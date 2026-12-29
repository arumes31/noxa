#![forbid(unsafe_code)]

use std::io::ErrorKind;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use noxa_quicconn::{
    ALPN, CLOSE_LINGER, QuicConn, client_config, client_tls_config, server_config,
    server_tls_config,
};
use noxa_tlscert::{
    Certificate, ensure as ensure_tls_cert, fingerprint_der, provider as tls_provider,
};
use quinn::Endpoint;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, SignatureScheme};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

fn temp_cert(tag: &str) -> (Certificate, String) {
    static SEQ: AtomicUsize = AtomicUsize::new(0);
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir: PathBuf = std::env::temp_dir().join(format!(
        "noxa-quicconn-test-{tag}-{}-{n}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    let pair = ensure_tls_cert(&dir, None, None, &["localhost", "127.0.0.1"])
        .expect("generate loopback cert");
    let _ = std::fs::remove_dir_all(&dir);
    pair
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

#[test]
fn constants_match_go() {
    assert_eq!(ALPN, "noxa-control/1");
    assert_eq!(CLOSE_LINGER, Duration::from_millis(500));
}

/// Port of Go `TestConnRoundTripAndLocalClose` in `internal/quicconn/quicconn_test.go`.
#[tokio::test]
async fn test_conn_round_trip_and_local_close() {
    let (cert, fp) = temp_cert("roundtrip");
    let srv_cfg = server_config(&cert).expect("server_config");
    let cli_cfg = client_config(Arc::new(PinnedVerifier::new(fp))).expect("client_config");

    let loopback = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0);
    let server_ep = Endpoint::server(srv_cfg, loopback).expect("server endpoint");
    let server_addr = server_ep.local_addr().expect("server local addr");

    let mut client_ep = Endpoint::client(loopback).expect("client endpoint");
    client_ep.set_default_client_config(cli_cfg);
    let client_local = client_ep.local_addr().expect("client local addr");

    let server_ep_accept = server_ep.clone();
    let server_task = tokio::spawn(async move {
        let incoming = server_ep_accept.accept().await.expect("accept incoming");
        let conn = incoming.await.expect("server handshake");
        let (send, recv) = conn.accept_bi().await.expect("accept bi stream");
        QuicConn::with_local_addr(conn, send, recv, server_addr)
    });

    let c_conn = client_ep
        .connect(server_addr, "localhost")
        .expect("connect")
        .await
        .expect("client handshake");
    let (c_send, c_recv) = c_conn.open_bi().await.expect("open bi stream");
    let mut client = QuicConn::with_local_addr(c_conn, c_send, c_recv, client_local);

    client.write_all(b"ping").await.expect("client write ping");
    client.flush().await.expect("client flush ping");

    let mut server = tokio::time::timeout(Duration::from_secs(5), server_task)
        .await
        .expect("server accept timeout")
        .expect("server task join");

    let mut buf = [0u8; 16];
    let n = server.read(&mut buf).await.expect("server read ping");
    assert_eq!(&buf[..n], b"ping");

    assert_eq!(client.local_addr(), Some(client_local));
    assert_eq!(client.remote_addr(), server_addr);
    assert_eq!(server.local_addr(), Some(server_addr));
    assert_eq!(server.remote_addr(), client_local);

    // Peer receives final write before close completes, and local close is idempotent.
    server.write_all(b"bye").await.expect("server write bye");
    server.flush().await.expect("server flush bye");
    let server_close = tokio::spawn(async move { server.close().await });

    let mut final_buf = [0u8; 3];
    tokio::time::timeout(Duration::from_secs(5), client.read_exact(&mut final_buf))
        .await
        .expect("final read timeout")
        .expect("client final read");
    assert_eq!(&final_buf, b"bye");

    client.close().await.expect("first client close");
    client.close().await.expect("second client close");
    assert!(client.is_closed());

    let read_err = client
        .read(&mut buf)
        .await
        .expect_err("read after local close must fail");
    assert_eq!(read_err.kind(), ErrorKind::NotConnected);

    let write_err = client
        .write(b"after")
        .await
        .expect_err("write after local close must fail");
    assert_eq!(write_err.kind(), ErrorKind::NotConnected);

    server_close
        .await
        .expect("server close join")
        .expect("server close ok");
    server_ep.close(0u32.into(), b"");
    client_ep.close(0u32.into(), b"");
}

#[tokio::test]
async fn tls_negotiates_alpn_and_pq_kx() {
    let (cert, fp) = temp_cert("alpn");
    let srv_tls = server_tls_config(&cert).expect("server_tls_config");
    let cli_tls =
        client_tls_config(Arc::new(PinnedVerifier::new(fp.clone()))).expect("client_tls_config");
    let want_kx = [
        rustls::NamedGroup::X25519MLKEM768,
        rustls::NamedGroup::X25519,
        rustls::NamedGroup::secp256r1,
    ];
    let srv_kx: Vec<_> = srv_tls
        .crypto_provider()
        .kx_groups
        .iter()
        .map(|g| g.name())
        .collect();
    let cli_kx: Vec<_> = cli_tls
        .crypto_provider()
        .kx_groups
        .iter()
        .map(|g| g.name())
        .collect();
    assert_eq!(srv_kx, want_kx, "server PQ KX group order mismatch");
    assert_eq!(cli_kx, want_kx, "client PQ KX group order mismatch");

    let srv_cfg = server_config(&cert).expect("server_config");
    let cli_cfg = client_config(Arc::new(PinnedVerifier::new(fp))).expect("client_config");

    let loopback = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0);
    let server_ep = Endpoint::server(srv_cfg, loopback).expect("server endpoint");
    let server_addr = server_ep.local_addr().expect("server local addr");

    let mut client_ep = Endpoint::client(loopback).expect("client endpoint");
    client_ep.set_default_client_config(cli_cfg);

    let server_ep_accept = server_ep.clone();
    let srv_handle = tokio::spawn(async move {
        let incoming = server_ep_accept.accept().await.expect("incoming");
        incoming.await.expect("server handshake")
    });

    let c_conn = client_ep
        .connect(server_addr, "localhost")
        .expect("connect")
        .await
        .expect("client handshake");
    let s_conn = srv_handle.await.expect("srv join");

    let hdata = c_conn
        .handshake_data()
        .expect("handshake data")
        .downcast::<quinn::crypto::rustls::HandshakeData>()
        .expect("rustls handshake data");
    assert_eq!(hdata.protocol.as_deref(), Some(ALPN.as_bytes()));

    c_conn.close(0u32.into(), b"");
    s_conn.close(0u32.into(), b"");
    server_ep.close(0u32.into(), b"");
    client_ep.close(0u32.into(), b"");
}

#[tokio::test]
async fn poll_shutdown_is_idempotent_and_preserves_close_linger() {
    let (cert, fp) = temp_cert("shutdown-idempotent");
    let srv_cfg = server_config(&cert).expect("server_config");
    let cli_cfg = client_config(Arc::new(PinnedVerifier::new(fp))).expect("client_config");

    let loopback = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0);
    let server_ep = Endpoint::server(srv_cfg, loopback).expect("server endpoint");
    let server_addr = server_ep.local_addr().expect("server local addr");

    let mut client_ep = Endpoint::client(loopback).expect("client endpoint");
    client_ep.set_default_client_config(cli_cfg);

    let server_ep_accept = server_ep.clone();
    let server_task = tokio::spawn(async move {
        let incoming = server_ep_accept.accept().await.expect("incoming");
        let conn = incoming.await.expect("server handshake");
        let (send, recv) = conn.accept_bi().await.expect("accept bi");
        QuicConn::new(conn, send, recv)
    });

    let c_conn = client_ep
        .connect(server_addr, "localhost")
        .expect("connect")
        .await
        .expect("client handshake");
    let (c_send, c_recv) = c_conn.open_bi().await.expect("open bi");
    let mut client = QuicConn::new(c_conn, c_send, c_recv);

    client.write_all(b"hi").await.expect("client write");
    client.flush().await.expect("client flush");

    let mut server = tokio::time::timeout(Duration::from_secs(5), server_task)
        .await
        .expect("server accept timeout")
        .expect("server join");

    let mut buf = [0u8; 8];
    let n = server.read(&mut buf).await.expect("server read");
    assert_eq!(&buf[..n], b"hi");

    // Repeated shutdown() calls must both succeed without tripping peer_done
    // and skipping CLOSE_LINGER.
    server
        .write_all(b"final-frame")
        .await
        .expect("server write final");
    server.flush().await.expect("server flush final");
    server.shutdown().await.expect("first shutdown");
    server.shutdown().await.expect("second shutdown");

    let server_close = tokio::spawn(async move { server.close().await });
    // Brief delay before reading verifies close() lingered instead of sending
    // immediate CONNECTION_CLOSE.
    tokio::time::sleep(Duration::from_millis(80)).await;

    let mut received = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), client.read_to_end(&mut received))
        .await
        .expect("client read timeout")
        .expect("client read final");
    assert_eq!(received, b"final-frame");

    client.close().await.expect("client close");
    server_close
        .await
        .expect("server close join")
        .expect("server close ok");
    server_ep.close(0u32.into(), b"");
    client_ep.close(0u32.into(), b"");
}

#[tokio::test]
async fn close_cancelled_mid_linger_still_closes_connection() {
    let (cert, fp) = temp_cert("close-cancel");
    let srv_cfg = server_config(&cert).expect("server_config");
    let cli_cfg = client_config(Arc::new(PinnedVerifier::new(fp))).expect("client_config");

    let loopback = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0);
    let server_ep = Endpoint::server(srv_cfg, loopback).expect("server endpoint");
    let server_addr = server_ep.local_addr().expect("server local addr");

    let mut client_ep = Endpoint::client(loopback).expect("client endpoint");
    client_ep.set_default_client_config(cli_cfg);

    let server_ep_accept = server_ep.clone();
    let server_task = tokio::spawn(async move {
        let incoming = server_ep_accept.accept().await.expect("incoming");
        let conn = incoming.await.expect("server handshake");
        let (send, recv) = conn.accept_bi().await.expect("accept bi");
        QuicConn::new(conn, send, recv)
    });

    let c_conn = client_ep
        .connect(server_addr, "localhost")
        .expect("connect")
        .await
        .expect("client handshake");
    let (c_send, c_recv) = c_conn.open_bi().await.expect("open bi");
    let mut client = QuicConn::new(c_conn, c_send, c_recv);

    client.write_all(b"hi").await.expect("client write");
    client.flush().await.expect("client flush");

    let mut server = tokio::time::timeout(Duration::from_secs(5), server_task)
        .await
        .expect("server accept timeout")
        .expect("server join");
    let mut buf = [0u8; 8];
    let _ = server.read(&mut buf).await.expect("server read");

    // Cancel client.close() mid-CLOSE_LINGER while keeping `client` alive
    // (and without closing `server`). The underlying connection must still close.
    let raw_conn = client.connection().clone();
    let cancelled = tokio::time::timeout(Duration::from_millis(50), client.close()).await;
    assert!(
        cancelled.is_err(),
        "close() should still be lingering at 50ms"
    );
    assert!(client.is_closed());

    tokio::time::timeout(Duration::from_secs(2), raw_conn.closed())
        .await
        .expect("cancelled close() must still close underlying QUIC connection");

    // Repeat close() remains idempotent.
    client.close().await.expect("repeat close after cancel");
    drop(client);
    drop(server);
    server_ep.close(0u32.into(), b"");
    client_ep.close(0u32.into(), b"");
}
