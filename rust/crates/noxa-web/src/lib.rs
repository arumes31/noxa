//! Mobile web app listener: PWA bundle, WebSocket control and file-transfer
//! transport, and `/api/v1/web/info` metadata (port of `internal/web`).

pub mod acme;
pub mod admission;
pub mod ws;

use std::collections::HashSet;
use std::fmt;
use std::future::Future;
use std::io;
use std::net::{IpAddr, Ipv6Addr, SocketAddr};
use std::path::{Component, Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, SystemTime};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use bytes::Bytes;
use http::header::{
    ALLOW, CACHE_CONTROL, CONNECTION, CONTENT_LENGTH, CONTENT_TYPE, LOCATION, ORIGIN, RETRY_AFTER,
    SEC_WEBSOCKET_ACCEPT, SEC_WEBSOCKET_KEY, SEC_WEBSOCKET_VERSION, TRANSFER_ENCODING, UPGRADE,
    X_CONTENT_TYPE_OPTIONS,
};
use http::{HeaderMap, HeaderName, HeaderValue, Method, Request, Response, StatusCode, Version};
use http_body_util::{BodyExt, Full, LengthLimitError, Limited};
use hyper::body::Incoming;
use hyper::service::service_fn;
use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use hyper_util::server::conn::auto;
use hyper_util::server::graceful::GracefulShutdown;
use ipnet::IpNet;
use noxa_config::WebConfig;
use noxa_health::{
    Handler, PeerInfo, handler_fn, peer_info, require_secure_credentials, set_peer_info,
};
use noxa_netproto::MAX_FRAME_SIZE;
use rustls::ServerConfig;
use rustls_pki_types::pem::PemObject;
use rustls_pki_types::{CertificateDer, PrivateKeyDer};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::sync::{Semaphore, oneshot, watch};
use tokio_rustls::{LazyConfigAcceptor, TlsAcceptor};

pub use acme::{
    ACME_TLS_ALPN, AcmeCertResolver, AcmeError, AcmeManager, AcmeOptions, DirCache, HostWhitelist,
    LETS_ENCRYPT_PRODUCTION_DIRECTORY,
};
pub use admission::{
    Admission, AdmissionGuard, LIMITER_IDLE_TTL, MAX_ADMISSION_ENTRIES, admission_key,
};
pub use ws::{WsConn, WsReader, WsWriter, accept_key};

/// Web app protocol version this server speaks.
pub const PROTOCOL_VERSION: i64 = 1;

pub const READ_HEADER_TIMEOUT: Duration = Duration::from_secs(10);
pub const IDLE_TIMEOUT: Duration = Duration::from_secs(60);
pub const STATIC_WRITE_TIMEOUT: Duration = Duration::from_secs(60);
pub const DEFAULT_REQUEST_READ_TIMEOUT: Duration = Duration::from_secs(30);
pub const MAX_HEADER_BYTES: usize = 1 << 16;
pub const MAX_REQUEST_BODY_BYTES: usize = 256 << 10;
pub const MAX_STATIC_ASSET_BYTES: usize = 64 << 20;
const MAX_CONCURRENT_TLS_HANDSHAKES: usize = 256;

/// Mirrors `netproto`'s type + length prefix.
pub const FRAME_HEADER_SIZE: usize = 8;

/// Exact Content-Security-Policy header emitted on every web response.
pub const CONTENT_SECURITY_POLICY: &str = "default-src 'self'; script-src 'self' 'wasm-unsafe-eval'; \
style-src 'self' 'unsafe-inline'; img-src 'self' data: blob:; media-src 'self' blob:; \
connect-src 'self'; worker-src 'self'; manifest-src 'self'; frame-ancestors 'none'; \
base-uri 'none'; form-action 'self'; object-src 'none'";

/// Boxed `Send` future used by [`ControlServer`].
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Runs the control (or file-transfer) protocol on an accepted WebSocket
/// connection. `shutdown` transitions to `true` when [`Server::shutdown`] is
/// invoked.
pub trait ControlServer: Send + Sync {
    fn serve_external_conn(
        &self,
        conn: WsConn,
        shutdown: watch::Receiver<bool>,
    ) -> BoxFuture<'static, Result<(), String>>;

    /// Optional guest-login policy reported by `/api/v1/web/info` as
    /// `(guest_login, server_password_required)`.
    fn web_guest_login_policy(&self) -> (bool, bool) {
        (false, false)
    }
}

/// Public app metadata returned by `/api/v1/web/info`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Info {
    pub server_name: String,
    pub public_url: String,
    pub rp_id: String,
    pub protocol_version: i64,
    pub version: String,
    pub guest_login: bool,
    pub server_password_required: bool,
}

/// Errors returned by [`Server::new`], [`Server::start`], and [`Server::shutdown`].
#[derive(Debug)]
pub enum Error {
    ControlRequired,
    TlsLoad(String),
    Acme(String),
    Io(io::Error),
    ShutdownTimeout,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ControlRequired => f.write_str("web: control server is required"),
            Self::TlsLoad(msg) => write!(f, "web: loading TLS certificate: {msg}"),
            Self::Acme(msg) => write!(f, "web: acme: {msg}"),
            Self::Io(err) => err.fmt(f),
            Self::ShutdownTimeout => f.write_str("web server shutdown timed out"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            _ => None,
        }
    }
}

#[derive(Clone)]
struct CustomRoute {
    method: Option<Method>,
    pattern: String,
    handler: Handler,
}

#[derive(Clone)]
enum ServerTls {
    Static(Arc<ServerConfig>),
    Acme {
        http_config: Arc<ServerConfig>,
        challenge_config: Arc<ServerConfig>,
        manager: Arc<AcmeManager>,
    },
}

struct Inner {
    cfg: WebConfig,
    server_name: String,
    control: Arc<dyn ControlServer>,
    files: Mutex<Option<Arc<dyn ControlServer>>>,
    origins: HashSet<String>,
    proxies: Vec<IpNet>,
    admission: Admission,
    dev_loopback: Mutex<bool>,
    version: Mutex<String>,
    request_read_timeout: Mutex<Duration>,
    idle_timeout: Mutex<Duration>,
    write_timeout: Mutex<Duration>,
    max_static_asset_bytes: Mutex<usize>,
    custom_routes: Mutex<Vec<CustomRoute>>,
    tls: Option<ServerTls>,
}

/// Mobile web listener serving the PWA bundle, `/api/v1/web/info`, `/ws`, and
/// `/ft`.
pub struct Server {
    inner: Arc<Inner>,
    shutdown_tx: watch::Sender<bool>,
    shutdown_rx: watch::Receiver<bool>,
    drained_tx: watch::Sender<bool>,
    drained_rx: watch::Receiver<bool>,
}

impl Server {
    /// Builds the listener without opening sockets until [`Self::start`].
    pub fn new(
        cfg: WebConfig,
        server_name: impl Into<String>,
        control: Option<Arc<dyn ControlServer>>,
    ) -> Result<Self, Error> {
        Self::new_with_acme_options(cfg, server_name, control, AcmeOptions::default())
    }

    /// Like [`Self::new`], allowing callers or tests to customize ACME
    /// directory URL, root certificates, polling, and renewal intervals.
    pub fn new_with_acme_options(
        cfg: WebConfig,
        server_name: impl Into<String>,
        control: Option<Arc<dyn ControlServer>>,
        acme_options: AcmeOptions,
    ) -> Result<Self, Error> {
        let control = control.ok_or(Error::ControlRequired)?;
        let origins: HashSet<String> = cfg.origins().into_iter().collect();
        let proxies = cfg.proxy_networks();
        let admission = Admission::new(cfg.ws_connections_per_ip, cfg.ws_attempts_per_minute);
        let tls = build_tls_config(&cfg, acme_options)?;

        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let (drained_tx, drained_rx) = watch::channel(false);

        Ok(Self {
            inner: Arc::new(Inner {
                cfg,
                server_name: server_name.into(),
                control,
                files: Mutex::new(None),
                origins,
                proxies,
                admission,
                dev_loopback: Mutex::new(false),
                version: Mutex::new(noxa_version::short()),
                request_read_timeout: Mutex::new(DEFAULT_REQUEST_READ_TIMEOUT),
                idle_timeout: Mutex::new(IDLE_TIMEOUT),
                write_timeout: Mutex::new(STATIC_WRITE_TIMEOUT),
                max_static_asset_bytes: Mutex::new(MAX_STATIC_ASSET_BYTES),
                custom_routes: Mutex::new(Vec::new()),
                tls,
            }),
            shutdown_tx,
            shutdown_rx,
            drained_tx,
            drained_rx,
        })
    }

    /// Configures the file-transfer WebSocket server served on `/ft`.
    pub fn set_file_server(&self, files: Arc<dyn ControlServer>) {
        *self.inner.files.lock().unwrap_or_else(|e| e.into_inner()) = Some(files);
    }

    /// Accepts `http(s)://localhost`, `127.0.0.1` and `[::1]` origins on any
    /// port. Call only for `dev_mode` servers.
    pub fn allow_loopback_origins(&self) {
        *self
            .inner
            .dev_loopback
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = true;
    }

    /// Overrides the build version string reported by `/api/v1/web/info`.
    pub fn set_version(&self, version: impl Into<String>) {
        *self.inner.version.lock().unwrap_or_else(|e| e.into_inner()) = version.into();
    }

    /// Overrides the per-request body read timeout (default 30s).
    pub fn set_request_read_timeout(&self, timeout: Duration) {
        *self
            .inner
            .request_read_timeout
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = timeout;
    }

    /// Reports whether TLS is configured directly on this listener.
    #[must_use]
    pub fn has_tls(&self) -> bool {
        self.inner.tls.is_some()
    }

    /// Reports whether `origin` is permitted to open `/ws` or `/ft`.
    #[must_use]
    pub fn origin_allowed(&self, origin: &str) -> bool {
        self.inner.origin_allowed(origin)
    }

    /// Returns the client IP for a request: the peer address, or the nearest
    /// untrusted `X-Forwarded-For` hop when the peer is a configured proxy.
    #[must_use]
    pub fn client_ip<B: AsRef<[u8]>>(&self, remote_addr: &str, xff_headers: &[B]) -> IpAddr {
        let slices: Vec<&[u8]> = xff_headers.iter().map(AsRef::as_ref).collect();
        self.inner.client_ip_bytes(remote_addr, &slices)
    }

    #[cfg(test)]
    fn set_stream_timeouts(&self, idle: Duration, write: Duration) {
        *self
            .inner
            .idle_timeout
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = idle;
        *self
            .inner
            .write_timeout
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = write;
    }

    #[cfg(test)]
    fn set_max_static_asset_bytes(&self, max_bytes: usize) {
        *self
            .inner
            .max_static_asset_bytes
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = max_bytes;
    }

    /// Registers an additional route (supporting optional `"GET "` / `"POST "`
    /// method prefixes and trailing-slash subtrees).
    pub fn handle(&self, pattern: impl Into<String>, handler: Handler) {
        let raw = pattern.into();
        let (method, path) = match raw.split_once(' ') {
            Some((m, p)) => (Method::from_bytes(m.as_bytes()).ok(), p.to_owned()),
            None => (None, raw),
        };
        self.inner
            .custom_routes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(CustomRoute {
                method,
                pattern: path,
                handler,
            });
    }

    /// Returns the full HTTP handler chain (for in-memory tests and embedding).
    #[must_use]
    pub fn handler(&self) -> Handler {
        let inner = Arc::clone(&self.inner);
        let proxies = inner.proxies.clone();
        let mux = handler_fn(move |req| {
            let inner = Arc::clone(&inner);
            async move { inner.dispatch_buffered(req).await }
        });
        security_headers(require_secure_credentials(mux, proxies))
    }

    /// Serves HTTP/HTTPS until [`Self::shutdown`] is called or binding fails.
    pub async fn start(&self) -> Result<(), Error> {
        self.start_notifying(None).await
    }

    /// Like [`Self::start`], sending the bound address on `listening` once active.
    pub async fn start_notifying(
        &self,
        listening: Option<oneshot::Sender<SocketAddr>>,
    ) -> Result<(), Error> {
        let listener = noxa_traffic::listen::bind_tcp(&self.inner.cfg.addr)
            .await
            .map_err(Error::Io)?;
        let local_addr = listener.local_addr().map_err(Error::Io)?;
        tracing::info!(
            addr = %local_addr,
            tls = self.inner.tls.is_some(),
            public_url = %self.inner.cfg.public_url,
            "web listener started"
        );
        if let Some(tx) = listening {
            let _ = tx.send(local_addr);
        }

        let tls_mode = self.inner.tls.clone();
        let renewal_task = match &tls_mode {
            Some(ServerTls::Acme { manager, .. }) => {
                Some(manager.spawn_renewal_loop(self.shutdown_rx.clone()))
            }
            _ => None,
        };
        let static_acceptor = match &tls_mode {
            Some(ServerTls::Static(cfg)) => Some(TlsAcceptor::from(Arc::clone(cfg))),
            _ => None,
        };
        let handshake_sem = Arc::new(Semaphore::new(MAX_CONCURRENT_TLS_HANDSHAKES));
        let acme_wait_sem = Arc::new(Semaphore::new(MAX_CONCURRENT_TLS_HANDSHAKES));
        let graceful = GracefulShutdown::new();
        let mut shutdown_rx = self.shutdown_rx.clone();

        loop {
            let accept = tokio::select! {
                _ = shutdown_rx.changed() => break,
                res = listener.accept() => res,
            };
            let (stream, peer_addr) = match accept {
                Ok((stream, peer)) => (stream, noxa_traffic::listen::canonical(peer)),
                Err(err) => {
                    tracing::warn!(error = %err, "web accept error");
                    continue;
                }
            };
            let handshake_permit = if tls_mode.is_some() {
                match Arc::clone(&handshake_sem).try_acquire_owned() {
                    Ok(permit) => Some(permit),
                    Err(_) => {
                        tracing::debug!(
                            peer = %peer_addr,
                            "web TLS handshake concurrency limit reached; closing connection"
                        );
                        drop(stream);
                        continue;
                    }
                }
            } else {
                None
            };
            let inner = Arc::clone(&self.inner);
            let tls_mode = tls_mode.clone();
            let static_acceptor = static_acceptor.clone();
            let acme_wait_sem = Arc::clone(&acme_wait_sem);
            let watcher = graceful.watcher();
            let conn_shutdown = self.shutdown_rx.clone();
            tokio::spawn(async move {
                match tls_mode {
                    Some(ServerTls::Static(_)) => {
                        let Some(acceptor) = static_acceptor else {
                            return;
                        };
                        match tokio::time::timeout(READ_HEADER_TIMEOUT, acceptor.accept(stream))
                            .await
                        {
                            Ok(Ok(tls_stream)) => {
                                drop(handshake_permit);
                                serve_connection(
                                    tls_stream,
                                    peer_addr,
                                    true,
                                    inner,
                                    watcher,
                                    conn_shutdown,
                                )
                                .await;
                            }
                            Ok(Err(err)) => {
                                tracing::debug!(error = %err, "web TLS handshake failed");
                            }
                            Err(_) => {
                                tracing::debug!("web TLS handshake timed out");
                            }
                        }
                    }
                    Some(ServerTls::Acme {
                        http_config,
                        challenge_config,
                        manager,
                    }) => {
                        if *conn_shutdown.borrow() {
                            return;
                        }
                        let start = match tokio::time::timeout(
                            READ_HEADER_TIMEOUT,
                            LazyConfigAcceptor::new(rustls::server::Acceptor::default(), stream),
                        )
                        .await
                        {
                            Ok(Ok(start)) => start,
                            Ok(Err(err)) => {
                                tracing::debug!(error = %err, "web ACME TLS ClientHello failed");
                                return;
                            }
                            Err(_) => {
                                tracing::debug!("web ACME TLS ClientHello timed out");
                                return;
                            }
                        };

                        if *conn_shutdown.borrow() {
                            return;
                        }

                        if acme::is_acme_tls_alpn(&start.client_hello()) {
                            match tokio::time::timeout(
                                READ_HEADER_TIMEOUT,
                                start.into_stream(challenge_config),
                            )
                            .await
                            {
                                Ok(Ok(mut tls_stream)) => {
                                    // RFC 8737 §3: close immediately after acme-tls/1 handshake.
                                    let _ = tokio::time::timeout(
                                        READ_HEADER_TIMEOUT,
                                        tls_stream.shutdown(),
                                    )
                                    .await;
                                }
                                Ok(Err(err)) => {
                                    tracing::debug!(
                                        error = %err,
                                        "web ACME tls-alpn-01 handshake failed"
                                    );
                                }
                                Err(_) => {
                                    tracing::debug!("web ACME tls-alpn-01 handshake timed out");
                                }
                            }
                            return;
                        }

                        let Some(sni) = start.client_hello().server_name().map(str::to_owned)
                        else {
                            tracing::debug!("web ACME TLS rejected connection without SNI");
                            let _ = tokio::time::timeout(
                                READ_HEADER_TIMEOUT,
                                start.into_stream(http_config),
                            )
                            .await;
                            return;
                        };
                        // Move non-challenge clients onto a separate bounded semaphore before
                        // awaiting certificate issuance so cold-cache traffic cannot exhaust
                        // handshake_sem and starve incoming acme-tls/1 CA validation callbacks.
                        let Ok(acme_wait_permit) = acme_wait_sem.try_acquire_owned() else {
                            tracing::debug!(
                                peer = %peer_addr,
                                "web ACME issuance wait concurrency limit reached; closing connection"
                            );
                            return;
                        };
                        drop(handshake_permit);

                        if let Err(err) = manager
                            .ensure_cert_for_host(&sni, conn_shutdown.clone())
                            .await
                        {
                            if matches!(err, AcmeError::Cancelled) || *conn_shutdown.borrow() {
                                return;
                            }
                            tracing::debug!(
                                sni = %sni,
                                error = %err,
                                "web ACME certificate acquisition failed"
                            );
                            let _ = tokio::time::timeout(
                                READ_HEADER_TIMEOUT,
                                start.into_stream(http_config),
                            )
                            .await;
                            return;
                        }
                        if *conn_shutdown.borrow() {
                            return;
                        }

                        match tokio::time::timeout(
                            READ_HEADER_TIMEOUT,
                            start.into_stream(http_config),
                        )
                        .await
                        {
                            Ok(Ok(tls_stream)) => {
                                drop(acme_wait_permit);
                                serve_connection(
                                    tls_stream,
                                    peer_addr,
                                    true,
                                    inner,
                                    watcher,
                                    conn_shutdown,
                                )
                                .await;
                            }
                            Ok(Err(err)) => {
                                tracing::debug!(error = %err, "web ACME TLS handshake failed");
                            }
                            Err(_) => {
                                tracing::debug!("web ACME TLS handshake timed out");
                            }
                        }
                    }
                    None => {
                        serve_connection(stream, peer_addr, false, inner, watcher, conn_shutdown)
                            .await;
                    }
                }
            });
        }

        if let Some(task) = renewal_task {
            let _ = task.await;
        }
        if let Some(ServerTls::Acme { manager, .. }) = &tls_mode {
            manager.shutdown().await;
        }
        graceful.shutdown().await;
        let _ = self.drained_tx.send(true);
        Ok(())
    }

    /// Stops accepting new connections and waits up to `timeout` for in-flight
    /// requests to drain.
    pub async fn shutdown(&self, timeout: Duration) -> Result<(), Error> {
        let _ = self.shutdown_tx.send(true);
        let mut drained = self.drained_rx.clone();
        if *drained.borrow() {
            return Ok(());
        }
        match tokio::time::timeout(timeout, async {
            while !*drained.borrow() {
                if drained.changed().await.is_err() {
                    break;
                }
            }
        })
        .await
        {
            Ok(()) => Ok(()),
            Err(_) => Err(Error::ShutdownTimeout),
        }
    }
}

/// Enforces connection-level idle read and write deadlines on pre-upgrade HTTP
/// streams and disarms cleanly when a connection upgrades to WebSocket.
struct DisarmableTimeoutStream<S> {
    inner: S,
    idle_timeout: Duration,
    write_timeout: Duration,
    armed: Arc<AtomicBool>,
    read_sleep: Option<Pin<Box<tokio::time::Sleep>>>,
    write_sleep: Option<Pin<Box<tokio::time::Sleep>>>,
}

impl<S> DisarmableTimeoutStream<S> {
    fn new(
        inner: S,
        idle_timeout: Duration,
        write_timeout: Duration,
        armed: Arc<AtomicBool>,
    ) -> Self {
        Self {
            inner,
            idle_timeout,
            write_timeout,
            armed,
            read_sleep: None,
            write_sleep: None,
        }
    }

    fn is_armed(&self) -> bool {
        self.armed.load(Ordering::Acquire)
    }

    fn poll_write_deadline(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if !self.is_armed() {
            self.write_sleep = None;
            return Poll::Pending;
        }
        let timeout = self.write_timeout;
        let sleep = self
            .write_sleep
            .get_or_insert_with(|| Box::pin(tokio::time::sleep(timeout)));
        if sleep.as_mut().poll(cx).is_ready() {
            self.write_sleep = None;
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "connection write timeout",
            )));
        }
        Poll::Pending
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for DisarmableTimeoutStream<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if !self.is_armed() {
            self.read_sleep = None;
            return Pin::new(&mut self.inner).poll_read(cx, buf);
        }
        match Pin::new(&mut self.inner).poll_read(cx, buf) {
            Poll::Ready(res) => {
                self.read_sleep = None;
                Poll::Ready(res)
            }
            Poll::Pending => {
                let timeout = self.idle_timeout;
                let sleep = self
                    .read_sleep
                    .get_or_insert_with(|| Box::pin(tokio::time::sleep(timeout)));
                if sleep.as_mut().poll(cx).is_ready() {
                    self.read_sleep = None;
                    return Poll::Ready(Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "connection idle timeout",
                    )));
                }
                Poll::Pending
            }
        }
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for DisarmableTimeoutStream<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        if !self.is_armed() {
            self.write_sleep = None;
            return Pin::new(&mut self.inner).poll_write(cx, buf);
        }
        match Pin::new(&mut self.inner).poll_write(cx, buf) {
            Poll::Ready(res) => {
                self.write_sleep = None;
                if matches!(res, Ok(n) if n > 0) {
                    self.read_sleep = None;
                }
                Poll::Ready(res)
            }
            Poll::Pending => match self.poll_write_deadline(cx) {
                Poll::Ready(Err(err)) => Poll::Ready(Err(err)),
                _ => Poll::Pending,
            },
        }
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if !self.is_armed() {
            self.write_sleep = None;
            return Pin::new(&mut self.inner).poll_flush(cx);
        }
        match Pin::new(&mut self.inner).poll_flush(cx) {
            Poll::Ready(res) => {
                self.write_sleep = None;
                Poll::Ready(res)
            }
            Poll::Pending => self.poll_write_deadline(cx),
        }
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if !self.is_armed() {
            self.write_sleep = None;
            return Pin::new(&mut self.inner).poll_shutdown(cx);
        }
        match Pin::new(&mut self.inner).poll_shutdown(cx) {
            Poll::Ready(res) => {
                self.write_sleep = None;
                Poll::Ready(res)
            }
            Poll::Pending => self.poll_write_deadline(cx),
        }
    }
}

async fn serve_connection<S>(
    stream: S,
    peer_addr: SocketAddr,
    is_tls: bool,
    inner: Arc<Inner>,
    watcher: hyper_util::server::graceful::Watcher,
    shutdown_rx: watch::Receiver<bool>,
) where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let idle_timeout = *inner.idle_timeout.lock().unwrap_or_else(|e| e.into_inner());
    let write_timeout = *inner
        .write_timeout
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let stream_armed = Arc::new(AtomicBool::new(true));
    let wrapped = DisarmableTimeoutStream::new(
        stream,
        idle_timeout,
        write_timeout,
        Arc::clone(&stream_armed),
    );
    let io = TokioIo::new(wrapped);
    let mut builder = auto::Builder::new(TokioExecutor::new());
    builder
        .http1()
        .timer(TokioTimer::new())
        .header_read_timeout(READ_HEADER_TIMEOUT)
        .max_buf_size(MAX_HEADER_BYTES);
    builder
        .http2()
        .timer(TokioTimer::new())
        .max_header_list_size(MAX_HEADER_BYTES.min(u32::MAX as usize) as u32)
        .keep_alive_interval(Some((idle_timeout / 2).max(Duration::from_millis(1))))
        .keep_alive_timeout(write_timeout);

    let service = service_fn(move |req: Request<Incoming>| {
        let inner = Arc::clone(&inner);
        let stream_armed = Arc::clone(&stream_armed);
        let shutdown_rx = shutdown_rx.clone();
        async move {
            Ok::<_, std::convert::Infallible>(
                handle_live_request(req, peer_addr, is_tls, inner, stream_armed, shutdown_rx).await,
            )
        }
    });

    let conn = builder.serve_connection_with_upgrades(io, service);
    let _ = watcher.watch(conn).await;
}

fn has_header_token(headers: &HeaderMap, name: HeaderName, token: &str) -> bool {
    headers.get_all(name).iter().any(|val| {
        val.to_str().ok().is_some_and(|s| {
            s.split(',')
                .any(|part| part.trim().eq_ignore_ascii_case(token))
        })
    })
}

fn is_valid_ws_key(key: &str) -> bool {
    let trimmed = key.trim();
    !trimmed.is_empty()
        && STANDARD
            .decode(trimmed)
            .is_ok_and(|bytes| bytes.len() == 16)
}

fn has_request_body(headers: &HeaderMap) -> bool {
    if headers.contains_key(TRANSFER_ENCODING) {
        return true;
    }
    match headers.get(CONTENT_LENGTH) {
        None => false,
        Some(v) => v
            .to_str()
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok())
            .is_none_or(|n| n > 0),
    }
}

async fn check_secure_credentials(
    parts: &http::request::Parts,
    peer_addr: SocketAddr,
    is_tls: bool,
    proxies: Vec<IpNet>,
) -> Result<PeerInfo, Response<Bytes>> {
    let captured: Arc<Mutex<Option<PeerInfo>>> = Arc::new(Mutex::new(None));
    let captured_next = Arc::clone(&captured);
    let mut probe = Request::builder()
        .method(parts.method.clone())
        .uri(parts.uri.clone())
        .body(Bytes::new())
        .expect("probe request");
    *probe.headers_mut() = parts.headers.clone();
    set_peer_info(
        &mut probe,
        PeerInfo {
            remote_addr: peer_addr.to_string(),
            is_tls,
        },
    );
    let check_handler = security_headers(require_secure_credentials(
        handler_fn(move |checked_req| {
            let captured_next = Arc::clone(&captured_next);
            async move {
                *captured_next.lock().unwrap_or_else(|e| e.into_inner()) =
                    Some(peer_info(&checked_req));
                let mut ok = Response::new(Bytes::new());
                *ok.status_mut() = StatusCode::OK;
                ok
            }
        }),
        proxies,
    ));
    let res = check_handler(probe).await;
    if res.status() != StatusCode::OK {
        return Err(res);
    }
    Ok(captured
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take()
        .unwrap_or(PeerInfo {
            remote_addr: peer_addr.to_string(),
            is_tls,
        }))
}

async fn handle_live_request(
    mut req: Request<Incoming>,
    peer_addr: SocketAddr,
    is_tls: bool,
    inner: Arc<Inner>,
    stream_armed: Arc<AtomicBool>,
    shutdown_rx: watch::Receiver<bool>,
) -> Response<Full<Bytes>> {
    let path = req.uri().path().to_owned();
    let method = req.method().clone();
    let is_ws_upgrade = method == Method::GET
        && (path == "/ws" || path == "/ft")
        && has_header_token(req.headers(), UPGRADE, "websocket");

    if is_ws_upgrade {
        // Run security checks + origin + admission before accepting upgrade.
        let mut probe = Request::builder()
            .method(method)
            .uri(req.uri().clone())
            .body(Bytes::new())
            .expect("probe request");
        *probe.headers_mut() = req.headers().clone();
        set_peer_info(
            &mut probe,
            PeerInfo {
                remote_addr: peer_addr.to_string(),
                is_tls,
            },
        );
        let proxies = inner.proxies.clone();
        let inner_check = Arc::clone(&inner);
        let check_handler = security_headers(require_secure_credentials(
            handler_fn(move |checked_req| {
                let inner_check = Arc::clone(&inner_check);
                async move {
                    if checked_req.uri().path() == "/ft"
                        && inner_check
                            .files
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .is_none()
                    {
                        return http_error(StatusCode::NOT_FOUND, "404 page not found");
                    }
                    let origin = checked_req
                        .headers()
                        .get(ORIGIN)
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("");
                    if !inner_check.origin_allowed(origin) {
                        return http_error(StatusCode::FORBIDDEN, "origin not allowed");
                    }
                    let mut ok = Response::new(Bytes::new());
                    *ok.status_mut() = StatusCode::OK;
                    ok
                }
            }),
            proxies,
        ));
        let check_res = check_handler(probe).await;
        if check_res.status() != StatusCode::OK {
            return into_full_response(check_res);
        }

        let target = if path == "/ft" {
            inner
                .files
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
        } else {
            Some(Arc::clone(&inner.control))
        };
        let Some(target) = target else {
            let mut r = http_error(StatusCode::NOT_FOUND, "404 page not found");
            apply_security_headers(r.headers_mut());
            return into_full_response(r);
        };

        let xff: Vec<&[u8]> = req
            .headers()
            .get_all("x-forwarded-for")
            .iter()
            .map(HeaderValue::as_bytes)
            .collect();
        let client_ip = inner.client_ip_bytes(&peer_addr.to_string(), &xff);
        let Some(guard) = inner.admission.admit(client_ip, SystemTime::now()) else {
            let mut r = http_error(StatusCode::TOO_MANY_REQUESTS, "too many connections");
            r.headers_mut()
                .insert(RETRY_AFTER, HeaderValue::from_static("60"));
            apply_security_headers(r.headers_mut());
            return into_full_response(r);
        };

        // Strict RFC 6455 §4.2.1 upgrade handshake validation.
        if req.version() != Version::HTTP_11 {
            drop(guard);
            let mut r = http_error(
                StatusCode::BAD_REQUEST,
                "websocket upgrade requires HTTP/1.1",
            );
            apply_security_headers(r.headers_mut());
            return into_full_response(r);
        }
        if !has_header_token(req.headers(), CONNECTION, "upgrade") {
            drop(guard);
            let mut r = http_error(StatusCode::BAD_REQUEST, "missing Connection: Upgrade");
            apply_security_headers(r.headers_mut());
            return into_full_response(r);
        }
        let valid_version = req
            .headers()
            .get(SEC_WEBSOCKET_VERSION)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|ver| ver.trim() == "13");
        if !valid_version {
            drop(guard);
            let mut r = http_error(StatusCode::BAD_REQUEST, "unsupported Sec-WebSocket-Version");
            r.headers_mut()
                .insert(SEC_WEBSOCKET_VERSION, HeaderValue::from_static("13"));
            apply_security_headers(r.headers_mut());
            return into_full_response(r);
        }
        let Some(ws_key) = req
            .headers()
            .get(SEC_WEBSOCKET_KEY)
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|k| is_valid_ws_key(k))
            .map(str::to_owned)
        else {
            drop(guard);
            let mut r = http_error(StatusCode::BAD_REQUEST, "invalid Sec-WebSocket-Key");
            apply_security_headers(r.headers_mut());
            return into_full_response(r);
        };

        let origin = req
            .headers()
            .get(ORIGIN)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_owned();
        let accept = accept_key(&ws_key);
        let on_upgrade = hyper::upgrade::on(&mut req);
        let remote = SocketAddr::new(client_ip, 0);
        let max_payload = (MAX_FRAME_SIZE as usize) + FRAME_HEADER_SIZE;

        // Disarm pre-upgrade HTTP idle/write deadlines now that the connection
        // is switching to WebSocket.
        stream_armed.store(false, Ordering::Release);

        tokio::spawn(async move {
            let _guard = guard;
            match on_upgrade.await {
                Ok(upgraded) => {
                    let conn = WsConn::new(TokioIo::new(upgraded), remote, origin, max_payload);
                    if let Err(err) = target.serve_external_conn(conn, shutdown_rx).await {
                        tracing::debug!(path = %path, error = %err, "web connection rejected");
                    }
                }
                Err(err) => {
                    tracing::debug!(path = %path, error = %err, "websocket upgrade failed");
                }
            }
        });

        let mut res = Response::new(Full::new(Bytes::new()));
        *res.status_mut() = StatusCode::SWITCHING_PROTOCOLS;
        let h = res.headers_mut();
        apply_security_headers(h);
        h.insert(UPGRADE, HeaderValue::from_static("websocket"));
        h.insert(CONNECTION, HeaderValue::from_static("Upgrade"));
        h.insert(
            SEC_WEBSOCKET_ACCEPT,
            HeaderValue::from_str(&accept).expect("valid base64"),
        );
        return res;
    }

    // Non-upgrade request: check transport security and resolve route/method
    // before buffering any request body bytes.
    let (parts, body) = req.into_parts();
    let declared_body = has_request_body(&parts.headers);
    let resolved_peer =
        match check_secure_credentials(&parts, peer_addr, is_tls, inner.proxies.clone()).await {
            Ok(peer) => peer,
            Err(mut res) => {
                if declared_body {
                    res.headers_mut()
                        .insert(CONNECTION, HeaderValue::from_static("close"));
                }
                return into_full_response(res);
            }
        };

    let matched = inner.resolve_route(&parts.method, parts.uri.path());
    let needs_body = matches!(&matched, RouteResolution::Custom(_))
        && (declared_body || (parts.method != Method::GET && parts.method != Method::HEAD));

    let body_bytes = if needs_body {
        let read_timeout = *inner
            .request_read_timeout
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        match tokio::time::timeout(
            read_timeout,
            Limited::new(body, MAX_REQUEST_BODY_BYTES).collect(),
        )
        .await
        {
            Ok(Ok(c)) => c.to_bytes(),
            Ok(Err(err)) => {
                let mut res = if err.downcast_ref::<LengthLimitError>().is_some() {
                    http_error(StatusCode::PAYLOAD_TOO_LARGE, "request body too large")
                } else {
                    http_error(StatusCode::BAD_REQUEST, "failed to read request body")
                };
                apply_security_headers(res.headers_mut());
                res.headers_mut()
                    .insert(CONNECTION, HeaderValue::from_static("close"));
                return into_full_response(res);
            }
            Err(_) => {
                let mut res = http_error(StatusCode::REQUEST_TIMEOUT, "request timeout");
                apply_security_headers(res.headers_mut());
                res.headers_mut()
                    .insert(CONNECTION, HeaderValue::from_static("close"));
                return into_full_response(res);
            }
        }
    } else {
        Bytes::new()
    };

    let mut buffered = Request::from_parts(parts, body_bytes);
    set_peer_info(&mut buffered, resolved_peer);
    let mut res = inner.execute_resolved(matched, buffered).await;
    apply_security_headers(res.headers_mut());
    if !needs_body && declared_body {
        res.headers_mut()
            .insert(CONNECTION, HeaderValue::from_static("close"));
    }
    into_full_response(res)
}

fn into_full_response(res: Response<Bytes>) -> Response<Full<Bytes>> {
    let (parts, body) = res.into_parts();
    Response::from_parts(parts, Full::new(body))
}

#[derive(Clone, Copy)]
enum BuiltInRoute {
    RootRedirect,
    Info,
    Share,
    Index,
    Ws,
    Ft,
    App,
}

enum RouteResolution {
    Custom(Handler),
    BuiltIn(BuiltInRoute),
    MethodNotAllowed(String),
    NotFound,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Specificity {
    exact: bool,
    literal_segments: usize,
    total_segments: usize,
    pattern_len: usize,
    has_method: bool,
    is_custom: bool,
}

fn match_pattern(pattern: &str, path: &str) -> Option<(bool, usize, usize, usize)> {
    if pattern == "/{$}" {
        return (path == "/").then_some((true, 1, 1, 1));
    }
    if pattern.ends_with('/') {
        if !path.starts_with(pattern) {
            return None;
        }
        let segs = pattern.split('/').filter(|s| !s.is_empty()).count();
        return Some((false, segs, segs, pattern.len()));
    }
    let pat_trimmed = pattern.strip_prefix('/').unwrap_or(pattern);
    let path_trimmed = path.strip_prefix('/').unwrap_or(path);
    let pat_segs: Vec<&str> = pat_trimmed.split('/').collect();
    let path_segs: Vec<&str> = path_trimmed.split('/').collect();
    if pat_segs.len() != path_segs.len() {
        return None;
    }
    let mut literal = 0usize;
    for (p, s) in pat_segs.iter().zip(path_segs.iter()) {
        if p.starts_with('{') && p.ends_with('}') && p.len() > 2 {
            if s.is_empty() {
                return None;
            }
        } else if p == s {
            literal += 1;
        } else {
            return None;
        }
    }
    Some((true, literal, pat_segs.len(), pattern.len()))
}

fn method_matches(route_method: Option<&Method>, req_method: &Method) -> bool {
    match route_method {
        None => true,
        Some(m) if *m == Method::GET => *req_method == Method::GET || *req_method == Method::HEAD,
        Some(m) => m == req_method,
    }
}

fn push_allowed_methods(route_method: Option<&Method>, out: &mut Vec<&'static str>) {
    let mut push = |m: &'static str| {
        if !out.contains(&m) {
            out.push(m);
        }
    };
    let Some(m) = route_method else {
        return;
    };
    if *m == Method::GET {
        push("GET");
        push("HEAD");
    } else if *m == Method::POST {
        push("POST");
    } else if *m == Method::PUT {
        push("PUT");
    } else if *m == Method::DELETE {
        push("DELETE");
    } else if *m == Method::PATCH {
        push("PATCH");
    } else if *m == Method::HEAD {
        push("HEAD");
    }
}

impl Inner {
    fn origin_allowed(&self, origin: &str) -> bool {
        if self.origins.contains(origin) {
            return true;
        }
        if !*self.dev_loopback.lock().unwrap_or_else(|e| e.into_inner()) {
            return false;
        }
        is_loopback_origin(origin)
    }

    fn client_ip_bytes(&self, remote_addr: &str, xff_headers: &[&[u8]]) -> IpAddr {
        let Ok(peer) = remote_addr.parse::<SocketAddr>() else {
            return IpAddr::V6(Ipv6Addr::UNSPECIFIED);
        };
        let mut addr = admission::unmap_ip(peer.ip());
        if !self.trusted(addr) {
            return addr;
        }
        for header in xff_headers.iter().rev() {
            for hop_raw in header.rsplit(|&b| b == b',') {
                let Ok(hop_str) = std::str::from_utf8(hop_raw) else {
                    return addr;
                };
                let Ok(hop) = hop_str.trim().parse::<IpAddr>() else {
                    return addr;
                };
                let hop = admission::unmap_ip(hop);
                if !self.trusted(hop) {
                    return hop;
                }
                addr = hop;
            }
        }
        addr
    }

    fn trusted(&self, addr: IpAddr) -> bool {
        self.proxies.iter().any(|net| net.contains(&addr))
    }

    fn resolve_route(&self, method: &Method, path: &str) -> RouteResolution {
        const BUILTINS: &[(Method, &str, BuiltInRoute)] = &[
            (Method::GET, "/ws", BuiltInRoute::Ws),
            (Method::GET, "/ft", BuiltInRoute::Ft),
            (Method::GET, "/api/v1/web/info", BuiltInRoute::Info),
            (Method::GET, "/app/", BuiltInRoute::App),
            (Method::POST, "/app/share", BuiltInRoute::Share),
            (Method::GET, "/link", BuiltInRoute::Index),
            (Method::GET, "/invite/{channel}", BuiltInRoute::Index),
            (Method::GET, "/{$}", BuiltInRoute::RootRedirect),
        ];

        let mut best: Option<(Specificity, RouteResolution)> = None;
        let mut allowed_methods: Vec<&'static str> = Vec::new();

        for (m, pat, kind) in BUILTINS {
            let Some((exact, literal_segments, total_segments, pattern_len)) =
                match_pattern(pat, path)
            else {
                continue;
            };
            push_allowed_methods(Some(m), &mut allowed_methods);
            if method_matches(Some(m), method) {
                let spec = Specificity {
                    exact,
                    literal_segments,
                    total_segments,
                    pattern_len,
                    has_method: true,
                    is_custom: false,
                };
                if best.as_ref().is_none_or(|(b, _)| spec > *b) {
                    best = Some((spec, RouteResolution::BuiltIn(*kind)));
                }
            }
        }

        let routes = self
            .custom_routes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        for r in routes {
            let Some((exact, literal_segments, total_segments, pattern_len)) =
                match_pattern(&r.pattern, path)
            else {
                continue;
            };
            push_allowed_methods(r.method.as_ref(), &mut allowed_methods);
            if method_matches(r.method.as_ref(), method) {
                let spec = Specificity {
                    exact,
                    literal_segments,
                    total_segments,
                    pattern_len,
                    has_method: r.method.is_some(),
                    is_custom: true,
                };
                if best.as_ref().is_none_or(|(b, _)| spec > *b) {
                    best = Some((spec, RouteResolution::Custom(r.handler)));
                }
            }
        }

        if let Some((_, resolution)) = best {
            return resolution;
        }
        if !allowed_methods.is_empty() {
            allowed_methods.sort_unstable();
            return RouteResolution::MethodNotAllowed(allowed_methods.join(", "));
        }
        RouteResolution::NotFound
    }

    async fn execute_resolved(
        &self,
        resolved: RouteResolution,
        req: Request<Bytes>,
    ) -> Response<Bytes> {
        match resolved {
            RouteResolution::Custom(handler) => handler(req).await,
            RouteResolution::BuiltIn(BuiltInRoute::RootRedirect) => {
                redirect_response(req.method(), "/app/", StatusCode::FOUND)
            }
            RouteResolution::BuiltIn(BuiltInRoute::Info) => self.handle_info(),
            RouteResolution::BuiltIn(BuiltInRoute::Share) => {
                redirect_response(req.method(), "/app/#/share", StatusCode::SEE_OTHER)
            }
            RouteResolution::BuiltIn(BuiltInRoute::Index) => self.serve_index().await,
            RouteResolution::BuiltIn(BuiltInRoute::Ws) => self.check_ws_buffered(&req),
            RouteResolution::BuiltIn(BuiltInRoute::Ft) => {
                if self
                    .files
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .is_none()
                {
                    return http_error(StatusCode::NOT_FOUND, "404 page not found");
                }
                self.check_ws_buffered(&req)
            }
            RouteResolution::BuiltIn(BuiltInRoute::App) => self.handle_app(req.uri().path()).await,
            RouteResolution::MethodNotAllowed(allow) => method_not_allowed(&allow),
            RouteResolution::NotFound => http_error(StatusCode::NOT_FOUND, "404 page not found"),
        }
    }

    async fn dispatch_buffered(&self, req: Request<Bytes>) -> Response<Bytes> {
        let resolved = self.resolve_route(req.method(), req.uri().path());
        self.execute_resolved(resolved, req).await
    }

    fn check_ws_buffered(&self, req: &Request<Bytes>) -> Response<Bytes> {
        let origin = req
            .headers()
            .get(ORIGIN)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        if !self.origin_allowed(origin) {
            return http_error(StatusCode::FORBIDDEN, "origin not allowed");
        }
        let peer = peer_info(req);
        let xff: Vec<&[u8]> = req
            .headers()
            .get_all("x-forwarded-for")
            .iter()
            .map(HeaderValue::as_bytes)
            .collect();
        let ip = self.client_ip_bytes(&peer.remote_addr, &xff);
        let Some(_guard) = self.admission.admit(ip, SystemTime::now()) else {
            let mut r = http_error(StatusCode::TOO_MANY_REQUESTS, "too many connections");
            r.headers_mut()
                .insert(RETRY_AFTER, HeaderValue::from_static("60"));
            return r;
        };
        http_error(StatusCode::BAD_REQUEST, "websocket upgrade required")
    }

    fn handle_info(&self) -> Response<Bytes> {
        let (guest_login, server_password_required) = self.control.web_guest_login_policy();
        let public_url = self.cfg.public_origin().unwrap_or_default();
        let version = self
            .version
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let info = Info {
            server_name: self.server_name.clone(),
            public_url,
            rp_id: self.cfg.rpid(),
            protocol_version: PROTOCOL_VERSION,
            version,
            guest_login,
            server_password_required,
        };
        let mut body = serde_json::to_vec(&info).unwrap_or_default();
        body.push(b'\n');
        let mut res = Response::new(Bytes::from(body));
        *res.status_mut() = StatusCode::OK;
        res.headers_mut()
            .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        res.headers_mut()
            .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
        res
    }

    async fn handle_app(&self, raw_path: &str) -> Response<Bytes> {
        let cleaned = clean_url_path(raw_path);
        if cleaned != "/app" && !cleaned.starts_with("/app/") {
            return http_error(StatusCode::NOT_FOUND, "404 page not found");
        }
        let rel = cleaned
            .strip_prefix("/app")
            .unwrap_or("")
            .trim_start_matches('/');
        if rel.is_empty() || rel == "index.html" {
            return self.serve_index().await;
        }
        if !is_valid_fs_path(rel) {
            return http_error(StatusCode::NOT_FOUND, "404 page not found");
        }
        let Ok(canon_app_dir) = tokio::fs::canonicalize(&self.cfg.app_dir).await else {
            return http_error(StatusCode::NOT_FOUND, "404 page not found");
        };
        let full = canon_app_dir.join(rel);
        let canon_full = match tokio::fs::canonicalize(&full).await {
            Ok(p) => p,
            Err(_) => {
                return if path_ext(rel).is_empty() {
                    self.serve_index().await
                } else {
                    http_error(StatusCode::NOT_FOUND, "404 page not found")
                };
            }
        };
        if !canon_full.starts_with(&canon_app_dir) {
            return http_error(StatusCode::NOT_FOUND, "404 page not found");
        }
        let Ok(meta) = tokio::fs::metadata(&canon_full).await else {
            return http_error(StatusCode::NOT_FOUND, "404 page not found");
        };
        if !meta.is_file() {
            return if meta.is_dir() && path_ext(rel).is_empty() {
                self.serve_index().await
            } else {
                http_error(StatusCode::NOT_FOUND, "404 page not found")
            };
        }
        let max_bytes = *self
            .max_static_asset_bytes
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let data = match read_bounded_file(&canon_full, meta.len(), max_bytes).await {
            Ok(data) => data,
            Err(ReadAssetError::TooLarge) => {
                return http_error(StatusCode::PAYLOAD_TOO_LARGE, "static asset exceeds limit");
            }
            Err(ReadAssetError::Io) => {
                return http_error(StatusCode::NOT_FOUND, "404 page not found");
            }
        };
        let mut res = Response::new(Bytes::from(data));
        *res.status_mut() = StatusCode::OK;
        if rel == "sw.js" || rel == "manifest.webmanifest" {
            res.headers_mut()
                .insert(CACHE_CONTROL, HeaderValue::from_static("no-cache"));
        } else if rel.starts_with("assets/") {
            res.headers_mut().insert(
                CACHE_CONTROL,
                HeaderValue::from_static("public, max-age=31536000, immutable"),
            );
        }
        if rel == "manifest.webmanifest" {
            res.headers_mut().insert(
                CONTENT_TYPE,
                HeaderValue::from_static("application/manifest+json"),
            );
        } else if let Some(ct) = content_type_for_ext(path_ext(rel)) {
            res.headers_mut()
                .insert(CONTENT_TYPE, HeaderValue::from_static(ct));
        }
        if rel == "sw.js" {
            res.headers_mut().insert(
                HeaderName::from_static("service-worker-allowed"),
                HeaderValue::from_static("/"),
            );
        }
        res
    }

    async fn serve_index(&self) -> Response<Bytes> {
        let Ok(canon_app_dir) = tokio::fs::canonicalize(&self.cfg.app_dir).await else {
            return http_error(StatusCode::NOT_FOUND, "404 page not found");
        };
        let index_path: PathBuf = canon_app_dir.join("index.html");
        let Ok(canon_index) = tokio::fs::canonicalize(&index_path).await else {
            return http_error(StatusCode::NOT_FOUND, "404 page not found");
        };
        if !canon_index.starts_with(&canon_app_dir) {
            return http_error(StatusCode::NOT_FOUND, "404 page not found");
        }
        let Ok(meta) = tokio::fs::metadata(&canon_index).await else {
            return http_error(StatusCode::NOT_FOUND, "404 page not found");
        };
        if !meta.is_file() {
            return http_error(StatusCode::NOT_FOUND, "404 page not found");
        }
        let max_bytes = *self
            .max_static_asset_bytes
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        match read_bounded_file(&canon_index, meta.len(), max_bytes).await {
            Ok(data) => {
                let mut res = Response::new(Bytes::from(data));
                *res.status_mut() = StatusCode::OK;
                res.headers_mut()
                    .insert(CACHE_CONTROL, HeaderValue::from_static("no-cache"));
                res.headers_mut().insert(
                    CONTENT_TYPE,
                    HeaderValue::from_static("text/html; charset=utf-8"),
                );
                res
            }
            Err(ReadAssetError::TooLarge) => {
                http_error(StatusCode::PAYLOAD_TOO_LARGE, "static asset exceeds limit")
            }
            Err(ReadAssetError::Io) => http_error(StatusCode::NOT_FOUND, "404 page not found"),
        }
    }
}

enum ReadAssetError {
    TooLarge,
    Io,
}

async fn read_bounded_file(
    path: &Path,
    meta_len: u64,
    max_bytes: usize,
) -> Result<Vec<u8>, ReadAssetError> {
    if meta_len > max_bytes as u64 {
        return Err(ReadAssetError::TooLarge);
    }
    let file = tokio::fs::File::open(path)
        .await
        .map_err(|_| ReadAssetError::Io)?;
    let mut data = Vec::with_capacity((meta_len as usize).min(max_bytes));
    let mut reader = file.take((max_bytes as u64).saturating_add(1));
    reader
        .read_to_end(&mut data)
        .await
        .map_err(|_| ReadAssetError::Io)?;
    if data.len() > max_bytes {
        return Err(ReadAssetError::TooLarge);
    }
    Ok(data)
}

/// Applies the six security headers emitted on every web response.
pub fn apply_security_headers(h: &mut HeaderMap) {
    h.insert(
        HeaderName::from_static("content-security-policy"),
        HeaderValue::from_static(CONTENT_SECURITY_POLICY),
    );
    h.insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    h.insert(
        HeaderName::from_static("referrer-policy"),
        HeaderValue::from_static("no-referrer"),
    );
    h.insert(
        HeaderName::from_static("cross-origin-opener-policy"),
        HeaderValue::from_static("same-origin"),
    );
    h.insert(
        HeaderName::from_static("permissions-policy"),
        HeaderValue::from_static(
            "camera=(self), microphone=(self), display-capture=(), geolocation=()",
        ),
    );
    h.insert(
        HeaderName::from_static("strict-transport-security"),
        HeaderValue::from_static("max-age=31536000"),
    );
}

/// Middleware attaching [`apply_security_headers`] to every response.
pub fn security_headers(next: Handler) -> Handler {
    handler_fn(move |req| {
        let next = next.clone();
        async move {
            let mut res = next(req).await;
            apply_security_headers(res.headers_mut());
            res
        }
    })
}

fn http_error(status: StatusCode, msg: &str) -> Response<Bytes> {
    let mut res = Response::new(Bytes::from(format!("{msg}\n")));
    *res.status_mut() = status;
    res.headers_mut().insert(
        CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    res.headers_mut()
        .insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    res
}

fn method_not_allowed(allow: &str) -> Response<Bytes> {
    let mut res = http_error(StatusCode::METHOD_NOT_ALLOWED, "Method Not Allowed");
    if let Ok(val) = HeaderValue::from_str(allow) {
        res.headers_mut().insert(ALLOW, val);
    }
    res
}

fn redirect_response(
    method: &Method,
    location: &'static str,
    status: StatusCode,
) -> Response<Bytes> {
    let body = if *method == Method::GET {
        let reason = status.canonical_reason().unwrap_or("");
        Bytes::from(format!("<a href=\"{location}\">{reason}</a>.\n\n"))
    } else {
        Bytes::new()
    };
    let mut res = Response::new(body);
    *res.status_mut() = status;
    res.headers_mut()
        .insert(LOCATION, HeaderValue::from_static(location));
    if *method == Method::GET {
        res.headers_mut().insert(
            CONTENT_TYPE,
            HeaderValue::from_static("text/html; charset=utf-8"),
        );
    }
    res
}

/// Matches Go's `url.Parse` loopback origin check: `http` or `https`, empty
/// path, and host `localhost`, `127.0.0.1`, or `[::1]` (optional port).
fn is_loopback_origin(origin: &str) -> bool {
    let rest = if let Some(r) = origin.strip_prefix("http://") {
        r
    } else if let Some(r) = origin.strip_prefix("https://") {
        r
    } else {
        return false;
    };
    if rest.is_empty() || rest.contains(['/', '?', '#', '@']) {
        return false;
    }
    if let Some(bracketed) = rest.strip_prefix('[') {
        let Some((h, after)) = bracketed.split_once(']') else {
            return false;
        };
        if !after.is_empty() {
            let Some(port) = after.strip_prefix(':') else {
                return false;
            };
            if port.is_empty() || !port.bytes().all(|b| b.is_ascii_digit()) {
                return false;
            }
        }
        h == "::1"
    } else if let Some((h, port)) = rest.split_once(':') {
        if port.is_empty() || !port.bytes().all(|b| b.is_ascii_digit()) {
            return false;
        }
        matches!(h, "localhost" | "127.0.0.1")
    } else {
        matches!(rest, "localhost" | "127.0.0.1")
    }
}

fn clean_url_path(p: &str) -> String {
    let mut stack: Vec<&str> = Vec::new();
    for seg in p.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                stack.pop();
            }
            s => stack.push(s),
        }
    }
    format!("/{}", stack.join("/"))
}

fn is_valid_fs_path(rel: &str) -> bool {
    if rel.is_empty() || rel.starts_with('/') || rel.ends_with('/') || rel.contains('\0') {
        return false;
    }
    for seg in rel.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." || seg.contains('\\') || seg.contains(':') {
            return false;
        }
    }
    Path::new(rel)
        .components()
        .all(|c| matches!(c, Component::Normal(_)))
}

fn path_ext(p: &str) -> &str {
    let base = p.rsplit('/').next().unwrap_or(p);
    match base.rfind('.') {
        Some(idx) => &base[idx..],
        None => "",
    }
}

fn content_type_for_ext(ext: &str) -> Option<&'static str> {
    match ext.to_ascii_lowercase().as_str() {
        ".html" | ".htm" => Some("text/html; charset=utf-8"),
        ".js" | ".mjs" => Some("text/javascript; charset=utf-8"),
        ".css" => Some("text/css; charset=utf-8"),
        ".json" => Some("application/json"),
        ".svg" => Some("image/svg+xml"),
        ".png" => Some("image/png"),
        ".jpg" | ".jpeg" => Some("image/jpeg"),
        ".webp" => Some("image/webp"),
        ".ico" => Some("image/x-icon"),
        ".wasm" => Some("application/wasm"),
        ".woff2" => Some("font/woff2"),
        ".txt" => Some("text/plain; charset=utf-8"),
        _ => None,
    }
}

fn build_tls_config(
    cfg: &WebConfig,
    acme_options: AcmeOptions,
) -> Result<Option<ServerTls>, Error> {
    if !cfg.cert_file.is_empty() {
        let certs: Vec<CertificateDer<'static>> = CertificateDer::pem_file_iter(&cfg.cert_file)
            .map_err(|e| Error::TlsLoad(e.to_string()))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| Error::TlsLoad(e.to_string()))?;
        let key = PrivateKeyDer::from_pem_file(&cfg.key_file)
            .map_err(|e| Error::TlsLoad(e.to_string()))?;
        let mut server_cfg =
            ServerConfig::builder_with_provider(Arc::new(noxa_tlscert::provider()))
                .with_protocol_versions(&[&rustls::version::TLS13, &rustls::version::TLS12])
                .map_err(|e| Error::TlsLoad(e.to_string()))?
                .with_no_client_auth()
                .with_single_cert(certs, key)
                .map_err(|e| Error::TlsLoad(e.to_string()))?;
        server_cfg.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
        return Ok(Some(ServerTls::Static(Arc::new(server_cfg))));
    }
    if cfg.acme {
        let manager = Arc::new(
            AcmeManager::new(
                vec![cfg.rpid()],
                Path::new(&cfg.acme_cache_dir),
                cfg.acme_email.clone(),
                acme_options,
            )
            .map_err(|e| Error::Acme(e.to_string()))?,
        );
        let http_config = manager
            .http_tls_config()
            .map_err(|e| Error::Acme(e.to_string()))?;
        let challenge_config = manager
            .challenge_tls_config()
            .map_err(|e| Error::Acme(e.to_string()))?;
        return Ok(Some(ServerTls::Acme {
            http_config,
            challenge_config,
            manager,
        }));
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;
    use tokio::sync::mpsc;

    use super::*;

    struct EchoControl {
        remote_tx: Option<mpsc::UnboundedSender<String>>,
        guest_login: bool,
        server_password_required: bool,
    }

    impl EchoControl {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                remote_tx: None,
                guest_login: false,
                server_password_required: false,
            })
        }

        fn with_remote(tx: mpsc::UnboundedSender<String>) -> Arc<Self> {
            Arc::new(Self {
                remote_tx: Some(tx),
                guest_login: false,
                server_password_required: false,
            })
        }
    }

    impl ControlServer for EchoControl {
        fn serve_external_conn(
            &self,
            mut conn: WsConn,
            mut shutdown: watch::Receiver<bool>,
        ) -> BoxFuture<'static, Result<(), String>> {
            let tx = self.remote_tx.clone();
            Box::pin(async move {
                if let Some(tx) = tx {
                    let _ = tx.send(conn.remote_addr().to_string());
                }
                let mut buf = [0u8; 4096];
                loop {
                    let read_res = tokio::select! {
                        biased;
                        _ = shutdown.wait_for(|&s| s) => break,
                        res = conn.read_bytes(&mut buf) => res,
                    };
                    let n = read_res.map_err(|e| e.to_string())?;
                    if n == 0 {
                        break;
                    }
                    conn.write_bytes(&buf[..n])
                        .await
                        .map_err(|e| e.to_string())?;
                }
                let _ = conn.close().await;
                Ok(())
            })
        }

        fn web_guest_login_policy(&self) -> (bool, bool) {
            (self.guest_login, self.server_password_required)
        }
    }

    static TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

    fn temp_app_dir() -> PathBuf {
        let id = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("noxa-web-test-{}-{id}", std::process::id()));
        std::fs::create_dir_all(dir.join("assets")).unwrap();
        std::fs::write(dir.join("index.html"), b"<!doctype html>app").unwrap();
        std::fs::write(dir.join("assets").join("main-abc.js"), b"js").unwrap();
        dir
    }

    fn test_config(dir: &Path) -> WebConfig {
        WebConfig {
            enabled: true,
            addr: "127.0.0.1:0".into(),
            public_url: "https://chat.example".into(),
            trusted_proxies: vec!["127.0.0.0/8".into()],
            app_dir: dir.to_string_lossy().into_owned(),
            max_devices_per_account: 10,
            ws_connections_per_ip: 2,
            ws_attempts_per_minute: 30,
            ..WebConfig::default()
        }
    }

    async fn start_test_server(
        cfg: WebConfig,
        control: Arc<dyn ControlServer>,
    ) -> (Arc<Server>, SocketAddr) {
        let srv = Arc::new(Server::new(cfg, "noXa test", Some(control)).unwrap());
        let (tx, rx) = oneshot::channel();
        let bg = Arc::clone(&srv);
        tokio::spawn(async move {
            let _ = bg.start_notifying(Some(tx)).await;
        });
        let addr = rx.await.unwrap();
        (srv, addr)
    }

    async fn dial_ws(
        addr: SocketAddr,
        path: &str,
        origin: &str,
        xff: Option<&str>,
    ) -> Result<TcpStream, String> {
        use base64::Engine as _;
        let mut stream = TcpStream::connect(addr).await.map_err(|e| e.to_string())?;
        let ws_key = base64::engine::general_purpose::STANDARD.encode([0u8; 16]);
        let mut req = format!(
            "GET {path} HTTP/1.1\r\n\
             Host: chat.example\r\n\
             Upgrade: websocket\r\n\
             Connection: Upgrade\r\n\
             Sec-WebSocket-Key: {ws_key}\r\n\
             Sec-WebSocket-Version: 13\r\n\
             Origin: {origin}\r\n\
             X-Forwarded-Proto: https\r\n"
        );
        if let Some(ip) = xff {
            req.push_str(&format!("X-Forwarded-For: {ip}\r\n"));
        }
        req.push_str("\r\n");
        stream
            .write_all(req.as_bytes())
            .await
            .map_err(|e| e.to_string())?;
        let mut resp = Vec::new();
        let mut byte = [0u8; 1];
        while !resp.ends_with(b"\r\n\r\n") {
            let n = stream.read(&mut byte).await.map_err(|e| e.to_string())?;
            if n == 0 {
                return Err("eof during handshake".into());
            }
            resp.push(byte[0]);
        }
        let head = String::from_utf8_lossy(&resp);
        if !head.starts_with("HTTP/1.1 101 ") {
            return Err(head.lines().next().unwrap_or("").to_owned());
        }
        Ok(stream)
    }

    #[tokio::test]
    async fn ws_carries_control_byte_stream() {
        let dir = temp_app_dir();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let (srv, addr) = start_test_server(test_config(&dir), EchoControl::with_remote(tx)).await;

        let mut ws = dial_ws(addr, "/ws", "https://chat.example", Some("203.0.113.7"))
            .await
            .unwrap();
        let remote = rx.recv().await.unwrap();
        assert!(remote.starts_with("203.0.113.7"), "got {remote}");

        ws::write_frame_raw(&mut ws, 0x82, &[1, 2, 3], Some([0x11, 0x22, 0x33, 0x44]))
            .await
            .unwrap();
        ws::write_frame_raw(&mut ws, 0x82, &[4, 5], Some([0x55, 0x66, 0x77, 0x88]))
            .await
            .unwrap();

        let mut got = Vec::new();
        while got.len() < 5 {
            let (_, _, payload) = ws::read_frame_raw(&mut ws, false, 1024)
                .await
                .unwrap()
                .unwrap();
            got.extend_from_slice(&payload);
        }
        assert_eq!(got, vec![1, 2, 3, 4, 5]);

        drop(ws);
        srv.shutdown(Duration::from_secs(2)).await.unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn ws_rejects_foreign_origin_and_limits_open_per_ip() {
        let dir = temp_app_dir();
        let (srv, addr) = start_test_server(test_config(&dir), EchoControl::new()).await;

        assert!(
            dial_ws(addr, "/ws", "https://evil.example", Some("203.0.113.7"))
                .await
                .is_err()
        );

        let c1 = dial_ws(addr, "/ws", "https://chat.example", Some("203.0.113.7"))
            .await
            .unwrap();
        let c2 = dial_ws(addr, "/ws", "https://chat.example", Some("203.0.113.7"))
            .await
            .unwrap();
        assert!(
            dial_ws(addr, "/ws", "https://chat.example", Some("203.0.113.7"))
                .await
                .is_err()
        );
        drop(c1);
        drop(c2);
        srv.shutdown(Duration::from_secs(2)).await.unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn ft_carries_file_transfers_when_configured() {
        let dir = temp_app_dir();
        let (srv, addr) = start_test_server(test_config(&dir), EchoControl::new()).await;

        assert!(
            dial_ws(addr, "/ft", "https://chat.example", None)
                .await
                .is_err()
        );

        let (tx, mut rx) = mpsc::unbounded_channel();
        srv.set_file_server(EchoControl::with_remote(tx));
        assert!(
            dial_ws(addr, "/ft", "https://evil.example", None)
                .await
                .is_err()
        );

        let mut ws = dial_ws(addr, "/ft", "https://chat.example", None)
            .await
            .unwrap();
        let _ = rx.recv().await.unwrap();
        ws::write_frame_raw(&mut ws, 0x82, b"chunk", Some([1, 2, 3, 4]))
            .await
            .unwrap();
        let (_, _, payload) = ws::read_frame_raw(&mut ws, false, 1024)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(payload, b"chunk");

        drop(ws);
        srv.shutdown(Duration::from_secs(2)).await.unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn admission_rate_limits_attempts_and_groups_ipv6_by_prefix() {
        let a = Admission::new(100, 3);
        let ip: IpAddr = "198.51.100.1".parse().unwrap();
        let now = SystemTime::now();
        for _ in 0..3 {
            let g = a.admit(ip, now).expect("admitted");
            g.release();
        }
        assert!(a.admit(ip, now).is_none());
        assert!(a.admit("198.51.100.2".parse().unwrap(), now).is_some());
        assert!(a.admit(ip, now + Duration::from_secs(30)).is_some());

        let v6 = Admission::new(1, 100);
        let _g1 = v6
            .admit("2001:db8:1:2::1".parse().unwrap(), now)
            .expect("first v6");
        assert!(
            v6.admit("2001:db8:1:2:ffff::9".parse().unwrap(), now)
                .is_none()
        );
        assert!(v6.admit("2001:db8:1:3::1".parse().unwrap(), now).is_some());
    }

    #[test]
    fn client_ip_ignores_forwarded_from_untrusted_peer() {
        let dir = temp_app_dir();
        let srv = Server::new(test_config(&dir), "noXa", Some(EchoControl::new())).unwrap();
        assert_eq!(
            srv.client_ip("192.0.2.10:5555", &["203.0.113.7"]),
            "192.0.2.10".parse::<IpAddr>().unwrap()
        );
        assert_eq!(
            srv.client_ip("127.0.0.1:5555", &["203.0.113.7, 127.0.0.2"]),
            "203.0.113.7".parse::<IpAddr>().unwrap()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn loopback_origins_only_in_dev_mode() {
        let dir = temp_app_dir();
        let srv = Server::new(test_config(&dir), "noXa", Some(EchoControl::new())).unwrap();
        assert!(!srv.origin_allowed("http://127.0.0.1:5174"));
        srv.allow_loopback_origins();
        for (origin, want) in [
            ("http://127.0.0.1:5174", true),
            ("http://localhost", true),
            ("https://[::1]:8443", true),
            ("http://192.168.1.2", false),
            ("http://localhost.evil.example", false),
            ("http://localhost/", false),
            ("null", false),
        ] {
            assert_eq!(srv.origin_allowed(origin), want, "origin={origin}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn info_and_app_routes_and_guest_policy() {
        let dir = temp_app_dir();
        std::fs::write(
            dir.join("manifest.webmanifest"),
            br#"{"name":"noXa","display":"standalone"}"#,
        )
        .unwrap();
        std::fs::write(dir.join("sw.js"), b"self.addEventListener('fetch',()=>{})").unwrap();

        let ctrl = Arc::new(EchoControl {
            remote_tx: None,
            guest_login: true,
            server_password_required: true,
        });
        let srv = Server::new(test_config(&dir), "noXa test", Some(ctrl)).unwrap();
        let handler = srv.handler();

        let call = |method: Method, path: &str| {
            let h = handler.clone();
            let path = path.to_owned();
            async move {
                let mut req = Request::builder()
                    .method(method)
                    .uri(&path)
                    .body(Bytes::new())
                    .unwrap();
                set_peer_info(
                    &mut req,
                    PeerInfo {
                        remote_addr: "127.0.0.1:4000".into(),
                        is_tls: true,
                    },
                );
                h(req).await
            }
        };

        let res = call(Method::GET, "/api/v1/web/info").await;
        assert_eq!(res.status(), StatusCode::OK);
        let info: Info = serde_json::from_slice(res.body()).unwrap();
        assert_eq!(info.rp_id, "chat.example");
        assert_eq!(info.protocol_version, PROTOCOL_VERSION);
        assert_eq!(info.public_url, "https://chat.example");
        assert!(info.guest_login);
        assert!(info.server_password_required);
        assert!(
            res.headers()
                .get("content-security-policy")
                .unwrap()
                .to_str()
                .unwrap()
                .contains("frame-ancestors 'none'")
        );

        for path in [
            "/app/",
            "/app/channels/general",
            "/link",
            "/invite/42",
            "/app/invite/42",
        ] {
            let r = call(Method::GET, path).await;
            assert_eq!(r.status(), StatusCode::OK, "path={path}");
            assert!(std::str::from_utf8(r.body()).unwrap().contains("app"));
        }

        let asset = call(Method::GET, "/app/assets/main-abc.js").await;
        assert!(
            asset
                .headers()
                .get(CACHE_CONTROL)
                .unwrap()
                .to_str()
                .unwrap()
                .contains("immutable")
        );

        let manifest = call(Method::GET, "/app/manifest.webmanifest").await;
        assert_eq!(
            manifest.headers().get(CONTENT_TYPE).unwrap(),
            "application/manifest+json"
        );
        assert_eq!(manifest.headers().get(CACHE_CONTROL).unwrap(), "no-cache");

        let sw = call(Method::GET, "/app/sw.js").await;
        assert_eq!(sw.headers().get("service-worker-allowed").unwrap(), "/");

        let missing = call(Method::GET, "/app/missing.js").await;
        assert_eq!(missing.status(), StatusCode::NOT_FOUND);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn slow_body_is_cut_while_websockets_stay_open() {
        let dir = temp_app_dir();
        let (srv, addr) = start_test_server(test_config(&dir), EchoControl::new()).await;
        srv.set_request_read_timeout(Duration::from_millis(200));

        let mut ws = dial_ws(addr, "/ws", "https://chat.example", None)
            .await
            .unwrap();

        for target in ["/app/share", "/ws", "/ft"] {
            let mut tcp = TcpStream::connect(addr).await.unwrap();
            let req = format!(
                "POST {target} HTTP/1.1\r\nHost: chat.example\r\nX-Forwarded-Proto: https\r\nContent-Length: 200000\r\n\r\n"
            );
            tcp.write_all(req.as_bytes()).await.unwrap();
            let mut buf = Vec::new();
            let read_res = tokio::time::timeout(Duration::from_secs(3), tcp.read_to_end(&mut buf))
                .await
                .expect("slow body was not cut in time");
            assert!(read_res.is_ok());
            assert!(!buf.is_empty());
        }

        // WebSocket outlives the 200ms request read deadline.
        ws::write_frame_raw(&mut ws, 0x82, &[7], Some([9, 8, 7, 6]))
            .await
            .unwrap();
        let (_, _, payload) = ws::read_frame_raw(&mut ws, false, 1024)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(payload, vec![7]);

        drop(ws);
        srv.shutdown(Duration::from_secs(2)).await.unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn static_path_traversal_windows_drive_symlink_and_size_limit() {
        let dir = temp_app_dir();
        std::fs::write(dir.join("manifest.webmanifest"), b"manifest").unwrap();
        let outside = std::env::temp_dir().join(format!(
            "noxa-web-outside-{}-{}",
            std::process::id(),
            TEMP_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::write(&outside, b"top-secret").unwrap();

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&outside, dir.join("assets").join("escape.js")).unwrap();
        }

        let srv = Server::new(test_config(&dir), "noXa", Some(EchoControl::new())).unwrap();
        let handler = srv.handler();
        let call = |path: &str| {
            let h = handler.clone();
            let path = path.to_owned();
            async move {
                let mut req = Request::builder()
                    .method(Method::GET)
                    .uri(&path)
                    .body(Bytes::new())
                    .unwrap();
                set_peer_info(
                    &mut req,
                    PeerInfo {
                        remote_addr: "127.0.0.1:4000".into(),
                        is_tls: true,
                    },
                );
                h(req).await
            }
        };

        // /app/../manifest.webmanifest must NOT fall back to serving app_dir/manifest.webmanifest
        assert_eq!(
            call("/app/../manifest.webmanifest").await.status(),
            StatusCode::NOT_FOUND
        );
        // Windows drive-letter / colon traversal rejected on all platforms
        assert_eq!(
            call("/app/C:/Windows/win.ini").await.status(),
            StatusCode::NOT_FOUND
        );
        assert_eq!(call("/app/foo:bar").await.status(), StatusCode::NOT_FOUND);

        // Symlink pointing outside app_dir rejected
        #[cfg(unix)]
        {
            assert_eq!(
                call("/app/assets/escape.js").await.status(),
                StatusCode::NOT_FOUND
            );
        }

        // Static asset size limit enforced
        std::fs::write(dir.join("assets").join("big.js"), vec![b'x'; 2048]).unwrap();
        srv.set_max_static_asset_bytes(1024);
        assert_eq!(
            call("/app/assets/big.js").await.status(),
            StatusCode::PAYLOAD_TOO_LARGE
        );

        let _ = std::fs::remove_file(&outside);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn ws_upgrade_enforces_rfc6455_headers() {
        let dir = temp_app_dir();
        let (srv, addr) = start_test_server(test_config(&dir), EchoControl::new()).await;

        let send_raw = |raw_req: String| async move {
            let mut tcp = TcpStream::connect(addr).await.unwrap();
            tcp.write_all(raw_req.as_bytes()).await.unwrap();
            let mut buf = vec![0u8; 4096];
            let n = tcp.read(&mut buf).await.unwrap();
            String::from_utf8_lossy(&buf[..n]).into_owned()
        };

        let valid_key = STANDARD.encode([1u8; 16]);
        // Missing Sec-WebSocket-Version
        let r = send_raw(format!(
            "GET /ws HTTP/1.1\r\nHost: chat.example\r\nX-Forwarded-Proto: https\r\nOrigin: https://chat.example\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {valid_key}\r\n\r\n"
        ))
        .await;
        assert!(r.starts_with("HTTP/1.1 400 "), "got {r}");

        // Wrong Sec-WebSocket-Version
        let r = send_raw(format!(
            "GET /ws HTTP/1.1\r\nHost: chat.example\r\nX-Forwarded-Proto: https\r\nOrigin: https://chat.example\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Version: 8\r\nSec-WebSocket-Key: {valid_key}\r\n\r\n"
        ))
        .await;
        assert!(r.starts_with("HTTP/1.1 400 "), "got {r}");

        // Missing Connection: Upgrade
        let r = send_raw(format!(
            "GET /ws HTTP/1.1\r\nHost: chat.example\r\nX-Forwarded-Proto: https\r\nOrigin: https://chat.example\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: {valid_key}\r\n\r\n"
        ))
        .await;
        assert!(r.starts_with("HTTP/1.1 400 "), "got {r}");

        // Invalid Sec-WebSocket-Key (decodes to 4 bytes instead of 16)
        let bad_key = STANDARD.encode([1u8; 4]);
        let r = send_raw(format!(
            "GET /ws HTTP/1.1\r\nHost: chat.example\r\nX-Forwarded-Proto: https\r\nOrigin: https://chat.example\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: {bad_key}\r\n\r\n"
        ))
        .await;
        assert!(r.starts_with("HTTP/1.1 400 "), "got {r}");

        // HTTP/1.0 rejected for upgrade
        let r = send_raw(format!(
            "GET /ws HTTP/1.0\r\nHost: chat.example\r\nX-Forwarded-Proto: https\r\nOrigin: https://chat.example\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: {valid_key}\r\n\r\n"
        ))
        .await;
        assert!(r.contains(" 400 "), "got {r}");

        srv.shutdown(Duration::from_secs(2)).await.unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn route_auth_and_status_before_body_buffering() {
        let dir = temp_app_dir();
        let (srv, addr) = start_test_server(test_config(&dir), EchoControl::new()).await;
        srv.set_request_read_timeout(Duration::from_millis(200));
        srv.handle(
            "POST /api/custom",
            handler_fn(|req| async move { Response::new(req.into_body()) }),
        );

        let send_and_read = |raw: Vec<u8>| async move {
            let mut tcp = TcpStream::connect(addr).await.unwrap();
            tcp.write_all(&raw).await.unwrap();
            let mut buf = Vec::new();
            tokio::time::timeout(Duration::from_secs(2), tcp.read_to_end(&mut buf))
                .await
                .unwrap()
                .unwrap();
            String::from_utf8_lossy(&buf).into_owned()
        };

        // POST /app/share with Content-Length > 256 KiB returns 303 immediately without reading body.
        let r = send_and_read(
            b"POST /app/share HTTP/1.1\r\nHost: chat.example\r\nX-Forwarded-Proto: https\r\nContent-Length: 500000\r\n\r\n"
                .to_vec(),
        )
        .await;
        assert!(r.starts_with("HTTP/1.1 303 "), "got {r}");

        // Plain HTTP through proxy gets 403 immediately (not 408).
        let r = send_and_read(
            b"POST /api/custom HTTP/1.1\r\nHost: chat.example\r\nX-Forwarded-For: 203.0.113.7\r\nContent-Length: 500000\r\n\r\n"
                .to_vec(),
        )
        .await;
        assert!(r.starts_with("HTTP/1.1 403 "), "got {r}");

        // POST /ws gets 405 immediately (not 408).
        let r = send_and_read(
            b"POST /ws HTTP/1.1\r\nHost: chat.example\r\nX-Forwarded-Proto: https\r\nContent-Length: 500000\r\n\r\n"
                .to_vec(),
        )
        .await;
        assert!(r.starts_with("HTTP/1.1 405 "), "got {r}");

        // Custom POST route with body > 256 KiB returns 413 Payload Too Large.
        let big_body = vec![b'a'; MAX_REQUEST_BODY_BYTES + 16];
        let mut req = format!(
            "POST /api/custom HTTP/1.1\r\nHost: chat.example\r\nX-Forwarded-Proto: https\r\nContent-Length: {}\r\n\r\n",
            big_body.len()
        )
        .into_bytes();
        req.extend_from_slice(&big_body);
        let r = send_and_read(req).await;
        assert!(r.starts_with("HTTP/1.1 413 "), "got {r}");

        // Custom POST route with stalled body returns 408 Request Timeout.
        let r = send_and_read(
            b"POST /api/custom HTTP/1.1\r\nHost: chat.example\r\nX-Forwarded-Proto: https\r\nContent-Length: 100\r\n\r\n"
                .to_vec(),
        )
        .await;
        assert!(r.starts_with("HTTP/1.1 408 "), "got {r}");

        srv.shutdown(Duration::from_secs(2)).await.unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn idle_timeout_closes_http_while_ws_disarms_and_receives_shutdown() {
        let dir = temp_app_dir();
        let (shutdown_seen_tx, shutdown_seen_rx) = oneshot::channel::<bool>();
        struct ShutdownSpy {
            tx: Mutex<Option<oneshot::Sender<bool>>>,
        }
        impl ControlServer for ShutdownSpy {
            fn serve_external_conn(
                &self,
                mut conn: WsConn,
                mut shutdown: watch::Receiver<bool>,
            ) -> BoxFuture<'static, Result<(), String>> {
                let tx = self.tx.lock().unwrap().take();
                Box::pin(async move {
                    let _ = shutdown.wait_for(|&s| s).await;
                    if let Some(tx) = tx {
                        let _ = tx.send(*shutdown.borrow());
                    }
                    let _ = conn.close().await;
                    Ok(())
                })
            }
        }
        let spy = Arc::new(ShutdownSpy {
            tx: Mutex::new(Some(shutdown_seen_tx)),
        });
        let srv = Arc::new(Server::new(test_config(&dir), "noXa", Some(spy)).unwrap());
        srv.set_stream_timeouts(Duration::from_millis(120), Duration::from_millis(120));
        let (addr_tx, addr_rx) = oneshot::channel();
        let bg = Arc::clone(&srv);
        tokio::spawn(async move {
            let _ = bg.start_notifying(Some(addr_tx)).await;
        });
        let addr = addr_rx.await.unwrap();

        // Idle raw HTTP connection is cut after idle_timeout.
        let mut idle_tcp = TcpStream::connect(addr).await.unwrap();
        let mut buf = [0u8; 16];
        let n = tokio::time::timeout(Duration::from_secs(2), idle_tcp.read(&mut buf))
            .await
            .expect("idle HTTP connection was not closed")
            .unwrap();
        assert_eq!(n, 0);

        // Upgraded WS connection disarms idle timeout and outlives 250ms (> 120ms).
        let mut ws = dial_ws(addr, "/ws", "https://chat.example", None)
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(250)).await;

        // Server::shutdown propagates cancellation to active WS session.
        srv.shutdown(Duration::from_secs(2)).await.unwrap();
        assert!(
            tokio::time::timeout(Duration::from_secs(2), shutdown_seen_rx)
                .await
                .unwrap()
                .unwrap()
        );
        // Client observes close frame / EOF.
        let _ = ws.read(&mut buf).await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn client_ip_halts_on_non_utf8_xff() {
        let dir = temp_app_dir();
        let srv = Server::new(test_config(&dir), "noXa", Some(EchoControl::new())).unwrap();
        assert_eq!(
            srv.client_ip(
                "127.0.0.1:5555",
                &[b"203.0.113.7".as_slice(), b"\xff, 127.0.0.2".as_slice()]
            ),
            "127.0.0.2".parse::<IpAddr>().unwrap()
        );
        assert_eq!(
            srv.client_ip(
                "127.0.0.1:5555",
                &[b"203.0.113.7".as_slice(), b"\xff".as_slice()]
            ),
            "127.0.0.1".parse::<IpAddr>().unwrap()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn custom_routes_head_specificity_and_loopback_bracket_checks() {
        let dir = temp_app_dir();
        let srv = Server::new(test_config(&dir), "noXa", Some(EchoControl::new())).unwrap();
        srv.allow_loopback_origins();
        assert!(!srv.origin_allowed("http://[localhost]"));
        assert!(!srv.origin_allowed("http://[127.0.0.1]"));
        assert!(srv.origin_allowed("http://[::1]"));

        // Register a low-specificity catch-all `/` and a GET custom route.
        srv.handle(
            "/",
            handler_fn(|_| async { Response::new(Bytes::from("catchall")) }),
        );
        srv.handle(
            "GET /api/v1/items/{id}",
            handler_fn(|_| async { Response::new(Bytes::from("item")) }),
        );
        let handler = srv.handler();
        let call = |method: Method, path: &str| {
            let h = handler.clone();
            let path = path.to_owned();
            async move {
                let mut req = Request::builder()
                    .method(method)
                    .uri(&path)
                    .body(Bytes::new())
                    .unwrap();
                set_peer_info(
                    &mut req,
                    PeerInfo {
                        remote_addr: "127.0.0.1:4000".into(),
                        is_tls: true,
                    },
                );
                h(req).await
            }
        };

        // Built-in /api/v1/web/info is more specific than custom `/`.
        let info_res = call(Method::GET, "/api/v1/web/info").await;
        assert_eq!(info_res.status(), StatusCode::OK);
        assert!(
            std::str::from_utf8(info_res.body())
                .unwrap()
                .contains("protocol_version")
        );

        // Custom GET route also matches HEAD and supports {id} wildcard.
        assert_eq!(
            call(Method::GET, "/api/v1/items/42").await.body().as_ref(),
            b"item"
        );
        assert_eq!(
            call(Method::HEAD, "/api/v1/items/42").await.status(),
            StatusCode::OK
        );

        // Unmatched path falls through to custom `/`.
        assert_eq!(
            call(Method::GET, "/unknown").await.body().as_ref(),
            b"catchall"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tls_config_sets_h2_and_http11_alpn() {
        let dir = temp_app_dir();
        let cert_dir = dir.join("certs");
        let _ = noxa_tlscert::ensure(&cert_dir, None, None, &[]).unwrap();
        let mut cfg = test_config(&dir);
        cfg.cert_file = cert_dir.join("cert.pem").to_string_lossy().into_owned();
        cfg.key_file = cert_dir.join("key.pem").to_string_lossy().into_owned();
        let Some(ServerTls::Static(tls)) = build_tls_config(&cfg, AcmeOptions::default()).unwrap()
        else {
            panic!("expected static tls config");
        };
        assert_eq!(
            tls.alpn_protocols,
            vec![b"h2".to_vec(), b"http/1.1".to_vec()]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
