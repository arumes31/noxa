#![forbid(unsafe_code)]

//! Adapts one QUIC connection carrying one bidirectional stream to a Tokio
//! `AsyncRead` + `AsyncWrite` stream so the noXa control protocol runs over
//! QUIC unchanged (port of Go `internal/quicconn`).
//!
//! All TLS 1.3 endpoints built here use `noxa_tlscert::provider()` (`aws-lc-rs`,
//! exact KX order `[X25519MLKEM768, X25519, secp256r1]`, TLS 1.3 only, ALPN
//! [`ALPN`]).

use std::fmt;
use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll};
use std::time::Duration;

use noxa_tlscert::{Certificate, provider as tls_provider};
pub use quinn;
use quinn::crypto::rustls::{NoInitialCipherSuite, QuicClientConfig, QuicServerConfig};
use quinn::{Connection, RecvStream, SendStream, TransportConfig, VarInt};
use rustls::client::danger::ServerCertVerifier;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

/// Application protocol (ALPN) of the control channel over QUIC.
pub const ALPN: &str = "noxa-control/1";

/// Maximum time [`QuicConn::close`] waits for the peer to read the last frames
/// and close the connection before sending `CONNECTION_CLOSE`.
pub const CLOSE_LINGER: Duration = Duration::from_millis(500);

/// Maximum age of an address-validation token from an earlier connection
/// (matching Go `MaxTokenAge: 5 * time.Minute` in `internal/server/quic.go`).
///
/// Applied to `NEW_TOKEN` validation tokens via
/// `ServerConfig::validation_token`; stateless Retry tokens keep Quinn's 15s
/// default. Note that `quinn`'s `bloom` feature is disabled in this crate, so
/// `NEW_TOKEN` issuance/acceptance is off by default and every new connection
/// performs a fresh 15s stateless Retry.
pub const MAX_TOKEN_AGE: Duration = Duration::from_secs(5 * 60);

/// Error returned while constructing QUIC/TLS configurations.
#[derive(Debug)]
pub enum Error {
    Tls(rustls::Error),
    NoInitialCipherSuite(NoInitialCipherSuite),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Tls(err) => write!(f, "quic TLS configuration: {err}"),
            Self::NoInitialCipherSuite(err) => {
                write!(f, "quic initial cipher suite unavailable: {err}")
            }
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Tls(err) => Some(err),
            Self::NoInitialCipherSuite(err) => Some(err),
        }
    }
}

impl From<rustls::Error> for Error {
    fn from(err: rustls::Error) -> Self {
        Self::Tls(err)
    }
}

impl From<NoInitialCipherSuite> for Error {
    fn from(err: NoInitialCipherSuite) -> Self {
        Self::NoInitialCipherSuite(err)
    }
}

/// Builds the TLS 1.3-only `rustls::ServerConfig` for the QUIC control
/// listener using `noxa_tlscert::provider()` and ALPN [`ALPN`].
pub fn server_tls_config(cert: &Certificate) -> Result<rustls::ServerConfig, Error> {
    let mut tls = rustls::ServerConfig::builder_with_provider(Arc::new(tls_provider()))
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .with_no_client_auth()
        .with_single_cert(cert.chain.clone(), cert.key.clone_key())?;
    tls.alpn_protocols = vec![ALPN.as_bytes().to_vec()];
    Ok(tls)
}

/// Builds a `quinn::ServerConfig` for the control listener: TLS 1.3 only,
/// `noxa_tlscert::provider()` KX order `[X25519MLKEM768, X25519, secp256r1]`,
/// ALPN [`ALPN`], at most 1 incoming bidirectional control stream, 0 incoming
/// unidirectional streams, tightened pre-accept buffering caps, and
/// `NEW_TOKEN` validation token lifetime [`MAX_TOKEN_AGE`] (matching Go
/// `internal/server/quic.go`). Stateless Retry tokens retain Quinn's 15s
/// default; because `quinn`'s `bloom` feature is disabled, `NEW_TOKEN` is off
/// and every new connection performs a fresh 15s Retry.
pub fn server_config(cert: &Certificate) -> Result<quinn::ServerConfig, Error> {
    let tls = server_tls_config(cert)?;
    let quic_crypto = QuicServerConfig::try_from(tls)?;
    let mut cfg = quinn::ServerConfig::with_crypto(Arc::new(quic_crypto));
    let mut transport = TransportConfig::default();
    transport.max_concurrent_bidi_streams(VarInt::from_u32(1));
    transport.max_concurrent_uni_streams(VarInt::from_u32(0));
    cfg.transport_config(Arc::new(transport));
    // Keep Quinn's 15s default retry_token_lifetime; apply MAX_TOKEN_AGE only
    // to NEW_TOKEN validation tokens (off while quinn's `bloom` feature is
    // disabled, so every new connection performs a fresh 15s Retry).
    cfg.validation_token.lifetime(MAX_TOKEN_AGE);
    cfg.max_incoming(2048);
    cfg.incoming_buffer_size(64 * 1024);
    cfg.incoming_buffer_size_total(16 * 1024 * 1024);
    Ok(cfg)
}

/// Builds the TLS 1.3-only `rustls::ClientConfig` for the QUIC control client
/// using `noxa_tlscert::provider()`, ALPN [`ALPN`], and a custom certificate
/// verifier (such as TOFU fingerprint pinning).
pub fn client_tls_config(
    verifier: Arc<dyn ServerCertVerifier>,
) -> Result<rustls::ClientConfig, Error> {
    let mut tls = rustls::ClientConfig::builder_with_provider(Arc::new(tls_provider()))
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_no_client_auth();
    tls.alpn_protocols = vec![ALPN.as_bytes().to_vec()];
    Ok(tls)
}

/// Builds a `quinn::ClientConfig` from a custom certificate verifier using
/// `noxa_tlscert::provider()`, TLS 1.3 only, and ALPN [`ALPN`].
pub fn client_config(verifier: Arc<dyn ServerCertVerifier>) -> Result<quinn::ClientConfig, Error> {
    let tls = client_tls_config(verifier)?;
    let quic_crypto = QuicClientConfig::try_from(tls)?;
    Ok(quinn::ClientConfig::new(Arc::new(quic_crypto)))
}

/// Builds a `quinn::ClientConfig` from a root certificate store using
/// `noxa_tlscert::provider()`, TLS 1.3 only, and ALPN [`ALPN`].
pub fn client_config_with_roots(
    roots: rustls::RootCertStore,
) -> Result<quinn::ClientConfig, Error> {
    let mut tls = rustls::ClientConfig::builder_with_provider(Arc::new(tls_provider()))
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .with_root_certificates(roots)
        .with_no_client_auth();
    tls.alpn_protocols = vec![ALPN.as_bytes().to_vec()];
    let quic_crypto = QuicClientConfig::try_from(tls)?;
    Ok(quinn::ClientConfig::new(Arc::new(quic_crypto)))
}

fn closed_error() -> io::Error {
    io::Error::new(
        io::ErrorKind::NotConnected,
        "use of closed network connection",
    )
}

fn is_transient_error(err: &io::Error) -> bool {
    matches!(
        err.kind(),
        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
    )
}

/// A bidirectional byte stream over one QUIC connection and its single control
/// stream, implementing [`AsyncRead`] and [`AsyncWrite`] with Go `quicconn.Conn`
/// close-linger and closed-error semantics.
pub struct QuicConn {
    conn: Connection,
    send: SendStream,
    recv: RecvStream,
    local_addr: Option<SocketAddr>,
    peer_done: AtomicBool,
    send_finished: AtomicBool,
    closing: AtomicBool,
    closed_once: AtomicBool,
    conn_closed: AtomicBool,
}

struct CloseGuard<'a> {
    conn: &'a Connection,
    conn_closed: &'a AtomicBool,
    linger_deadline: tokio::time::Instant,
    armed: bool,
}

impl Drop for CloseGuard<'_> {
    fn drop(&mut self) {
        if !self.armed || self.conn_closed.swap(true, Ordering::AcqRel) {
            return;
        }
        let conn = self.conn.clone();
        let remaining = self
            .linger_deadline
            .saturating_duration_since(tokio::time::Instant::now());
        if !remaining.is_zero()
            && let Ok(handle) = tokio::runtime::Handle::try_current()
        {
            handle.spawn(async move {
                let _ = tokio::time::timeout(remaining, conn.closed()).await;
                conn.close(VarInt::from_u32(0), b"");
            });
            return;
        }
        conn.close(VarInt::from_u32(0), b"");
    }
}

impl fmt::Debug for QuicConn {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("QuicConn")
            .field("local_addr", &self.local_addr())
            .field("remote_addr", &self.remote_addr())
            .field("closing", &self.closing.load(Ordering::Relaxed))
            .finish()
    }
}

impl QuicConn {
    /// Wraps a QUIC connection and its single bidirectional control stream.
    #[must_use]
    pub fn new(conn: Connection, send: SendStream, recv: RecvStream) -> Self {
        Self {
            conn,
            send,
            recv,
            local_addr: None,
            peer_done: AtomicBool::new(false),
            send_finished: AtomicBool::new(false),
            closing: AtomicBool::new(false),
            closed_once: AtomicBool::new(false),
            conn_closed: AtomicBool::new(false),
        }
    }

    /// Wraps a QUIC connection, its bidirectional stream, and the local socket
    /// address of the owning `quinn::Endpoint`.
    #[must_use]
    pub fn with_local_addr(
        conn: Connection,
        send: SendStream,
        recv: RecvStream,
        local_addr: SocketAddr,
    ) -> Self {
        Self {
            conn,
            send,
            recv,
            local_addr: Some(local_addr),
            peer_done: AtomicBool::new(false),
            send_finished: AtomicBool::new(false),
            closing: AtomicBool::new(false),
            closed_once: AtomicBool::new(false),
            conn_closed: AtomicBool::new(false),
        }
    }

    /// Returns the local socket address when known (from [`Self::with_local_addr`]
    /// or `Connection::local_ip`).
    #[must_use]
    pub fn local_addr(&self) -> Option<SocketAddr> {
        self.local_addr
            .or_else(|| self.conn.local_ip().map(|ip| SocketAddr::new(ip, 0)))
    }

    /// Returns the peer's current address. Updates dynamically after QUIC
    /// connection migration once the new path is validated.
    #[must_use]
    pub fn remote_addr(&self) -> SocketAddr {
        self.conn.remote_address()
    }

    /// Returns a reference to the underlying `quinn::Connection`.
    #[must_use]
    pub fn connection(&self) -> &Connection {
        &self.conn
    }

    /// Reports whether local [`Self::close`] has been initiated.
    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.closing.load(Ordering::Acquire)
    }

    fn note_err(&self, err: io::Error) -> io::Error {
        if self.closing.load(Ordering::Acquire) {
            return closed_error();
        }
        if !is_transient_error(&err) {
            self.peer_done.store(true, Ordering::Release);
        }
        err
    }

    /// Ends the stream and closes the QUIC connection idempotently.
    ///
    /// Closing a QUIC connection immediately discards unread stream data on the
    /// peer, so unless the peer has already finished, `close` stops reading,
    /// finishes the send stream (FIN), and waits up to [`CLOSE_LINGER`] (500 ms)
    /// for the peer to close the connection before sending `CONNECTION_CLOSE`.
    /// If the returned future is dropped mid-linger, an internal drop guard
    /// still closes the underlying connection after the remaining linger.
    pub async fn close(&mut self) -> io::Result<()> {
        if self.closed_once.swap(true, Ordering::AcqRel) {
            return Ok(());
        }
        self.closing.store(true, Ordering::Release);
        if !self.peer_done.load(Ordering::Acquire) {
            let _ = self.recv.stop(VarInt::from_u32(0));
            if !self.send_finished.swap(true, Ordering::AcqRel) {
                let _ = self.send.finish();
            }
            let deadline = tokio::time::Instant::now() + CLOSE_LINGER;
            let mut guard = CloseGuard {
                conn: &self.conn,
                conn_closed: &self.conn_closed,
                linger_deadline: deadline,
                armed: true,
            };
            let _ = tokio::time::timeout_at(deadline, self.conn.closed()).await;
            guard.armed = false;
        }
        if !self.conn_closed.swap(true, Ordering::AcqRel) {
            self.conn.close(VarInt::from_u32(0), b"");
        }
        Ok(())
    }
}

impl Drop for QuicConn {
    fn drop(&mut self) {
        if self.closed_once.swap(true, Ordering::AcqRel) {
            if !self.conn_closed.swap(true, Ordering::AcqRel) {
                self.conn.close(VarInt::from_u32(0), b"");
            }
            return;
        }
        self.closing.store(true, Ordering::Release);
        if self.peer_done.load(Ordering::Acquire) {
            if !self.conn_closed.swap(true, Ordering::AcqRel) {
                self.conn.close(VarInt::from_u32(0), b"");
            }
            return;
        }
        let _ = self.recv.stop(VarInt::from_u32(0));
        if !self.send_finished.swap(true, Ordering::AcqRel) {
            let _ = self.send.finish();
        }
        if !self.conn_closed.swap(true, Ordering::AcqRel) {
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                let conn = self.conn.clone();
                handle.spawn(async move {
                    let _ = tokio::time::timeout(CLOSE_LINGER, conn.closed()).await;
                    conn.close(VarInt::from_u32(0), b"");
                });
            } else {
                self.conn.close(VarInt::from_u32(0), b"");
            }
        }
    }
}

impl AsyncRead for QuicConn {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if self.closing.load(Ordering::Acquire) {
            return Poll::Ready(Err(closed_error()));
        }
        let before_filled = buf.filled().len();
        let before_remaining = buf.remaining();
        match Pin::new(&mut self.recv).poll_read(cx, buf) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Ok(())) => {
                if before_remaining > 0 && buf.filled().len() == before_filled {
                    if self.closing.load(Ordering::Acquire) {
                        return Poll::Ready(Err(closed_error()));
                    }
                    self.peer_done.store(true, Ordering::Release);
                }
                Poll::Ready(Ok(()))
            }
            Poll::Ready(Err(err)) => Poll::Ready(Err(self.note_err(err))),
        }
    }
}

impl AsyncWrite for QuicConn {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        if self.closing.load(Ordering::Acquire) {
            return Poll::Ready(Err(closed_error()));
        }
        match AsyncWrite::poll_write(Pin::new(&mut self.send), cx, buf) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Ok(n)) => Poll::Ready(Ok(n)),
            Poll::Ready(Err(err)) => Poll::Ready(Err(self.note_err(err))),
        }
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if self.closing.load(Ordering::Acquire) {
            return Poll::Ready(Err(closed_error()));
        }
        match AsyncWrite::poll_flush(Pin::new(&mut self.send), cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Ok(())) => Poll::Ready(Ok(())),
            Poll::Ready(Err(err)) => Poll::Ready(Err(self.note_err(err))),
        }
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if self.closing.load(Ordering::Acquire) || self.send_finished.load(Ordering::Acquire) {
            return Poll::Ready(Ok(()));
        }
        match AsyncWrite::poll_shutdown(Pin::new(&mut self.send), cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Ok(())) => {
                self.send_finished.store(true, Ordering::Release);
                Poll::Ready(Ok(()))
            }
            Poll::Ready(Err(err)) => Poll::Ready(Err(self.note_err(err))),
        }
    }
}
