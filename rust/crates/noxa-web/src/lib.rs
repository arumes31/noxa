//! Mobile web app listener: PWA bundle, WebSocket control and file-transfer
//! transport, and `/api/v1/web/info` metadata (port of `internal/web`).

pub mod admission;
pub mod ws;

use std::collections::HashSet;
use std::fmt;
use std::future::Future;
use std::io;
use std::net::{IpAddr, Ipv6Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use bytes::Bytes;
use http::header::{
    ALLOW, CACHE_CONTROL, CONNECTION, CONTENT_TYPE, LOCATION, ORIGIN, RETRY_AFTER,
    SEC_WEBSOCKET_ACCEPT, SEC_WEBSOCKET_KEY, SEC_WEBSOCKET_VERSION, UPGRADE,
    X_CONTENT_TYPE_OPTIONS,
};
use http::{HeaderMap, HeaderName, HeaderValue, Method, Request, Response, StatusCode};
use http_body_util::{BodyExt, Full, Limited};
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
use tokio::net::TcpListener;
use tokio::sync::{oneshot, watch};
use tokio_rustls::TlsAcceptor;

pub use admission::{
    Admission, AdmissionGuard, LIMITER_IDLE_TTL, MAX_ADMISSION_ENTRIES, admission_key,
};
pub use ws::{WsConn, accept_key};

/// Web app protocol version this server speaks.
pub const PROTOCOL_VERSION: i64 = 1;

pub const READ_HEADER_TIMEOUT: Duration = Duration::from_secs(10);
pub const IDLE_TIMEOUT: Duration = Duration::from_secs(60);
pub const STATIC_WRITE_TIMEOUT: Duration = Duration::from_secs(60);
pub const DEFAULT_REQUEST_READ_TIMEOUT: Duration = Duration::from_secs(30);
pub const MAX_HEADER_BYTES: usize = 1 << 16;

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
/// connection.
pub trait ControlServer: Send + Sync {
    fn serve_external_conn(&self, conn: WsConn) -> BoxFuture<'static, Result<(), String>>;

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
    AcmeUnsupported,
    Io(io::Error),
    ShutdownTimeout,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ControlRequired => f.write_str("web: control server is required"),
            Self::TlsLoad(msg) => write!(f, "web: loading TLS certificate: {msg}"),
            Self::AcmeUnsupported => {
                f.write_str("web: ACME automatic TLS is not yet wired in Rust")
            }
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
    custom_routes: Mutex<Vec<CustomRoute>>,
    tls: Option<Arc<ServerConfig>>,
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
        let control = control.ok_or(Error::ControlRequired)?;
        let origins: HashSet<String> = cfg.origins().into_iter().collect();
        let proxies = cfg.proxy_networks();
        let admission = Admission::new(cfg.ws_connections_per_ip, cfg.ws_attempts_per_minute);
        let tls = build_tls_config(&cfg)?;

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
    pub fn client_ip(&self, remote_addr: &str, xff_headers: &[&str]) -> IpAddr {
        self.inner.client_ip(remote_addr, xff_headers)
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
        let listener = TcpListener::bind(&self.inner.cfg.addr)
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

        let acceptor = self.inner.tls.clone().map(TlsAcceptor::from);
        let graceful = GracefulShutdown::new();
        let mut shutdown_rx = self.shutdown_rx.clone();

        loop {
            let accept = tokio::select! {
                _ = shutdown_rx.changed() => break,
                res = listener.accept() => res,
            };
            let (stream, peer_addr) = match accept {
                Ok(pair) => pair,
                Err(err) => {
                    tracing::warn!(error = %err, "web accept error");
                    continue;
                }
            };
            let inner = Arc::clone(&self.inner);
            let acceptor = acceptor.clone();
            let watcher = graceful.watcher();
            tokio::spawn(async move {
                if let Some(acceptor) = acceptor {
                    match tokio::time::timeout(READ_HEADER_TIMEOUT, acceptor.accept(stream)).await {
                        Ok(Ok(tls_stream)) => {
                            serve_connection(tls_stream, peer_addr, true, inner, watcher).await;
                        }
                        Ok(Err(err)) => {
                            tracing::debug!(error = %err, "web TLS handshake failed");
                        }
                        Err(_) => {
                            tracing::debug!("web TLS handshake timed out");
                        }
                    }
                } else {
                    serve_connection(stream, peer_addr, false, inner, watcher).await;
                }
            });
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

async fn serve_connection<S>(
    stream: S,
    peer_addr: SocketAddr,
    is_tls: bool,
    inner: Arc<Inner>,
    watcher: hyper_util::server::graceful::Watcher,
) where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let io = TokioIo::new(stream);
    let mut builder = auto::Builder::new(TokioExecutor::new());
    builder
        .http1()
        .timer(TokioTimer::new())
        .header_read_timeout(READ_HEADER_TIMEOUT)
        .max_buf_size(MAX_HEADER_BYTES);

    let service = service_fn(move |req: Request<Incoming>| {
        let inner = Arc::clone(&inner);
        async move {
            Ok::<_, std::convert::Infallible>(
                handle_live_request(req, peer_addr, is_tls, inner).await,
            )
        }
    });

    let conn = builder.serve_connection_with_upgrades(io, service);
    let _ = watcher.watch(conn).await;
}

async fn handle_live_request(
    mut req: Request<Incoming>,
    peer_addr: SocketAddr,
    is_tls: bool,
    inner: Arc<Inner>,
) -> Response<Full<Bytes>> {
    let path = req.uri().path().to_owned();
    let method = req.method().clone();
    let is_ws_upgrade = method == Method::GET
        && (path == "/ws" || path == "/ft")
        && req
            .headers()
            .get(UPGRADE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.eq_ignore_ascii_case("websocket"));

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

        let xff: Vec<&str> = req
            .headers()
            .get_all("x-forwarded-for")
            .iter()
            .filter_map(|v| v.to_str().ok())
            .collect();
        let client_ip = inner.client_ip(&peer_addr.to_string(), &xff);
        let Some(guard) = inner.admission.admit(client_ip, SystemTime::now()) else {
            let mut r = http_error(StatusCode::TOO_MANY_REQUESTS, "too many connections");
            r.headers_mut()
                .insert(RETRY_AFTER, HeaderValue::from_static("60"));
            apply_security_headers(r.headers_mut());
            return into_full_response(r);
        };

        let Some(ws_key) = req
            .headers()
            .get(SEC_WEBSOCKET_KEY)
            .and_then(|v| v.to_str().ok())
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
        else {
            drop(guard);
            let mut r = http_error(StatusCode::BAD_REQUEST, "missing Sec-WebSocket-Key");
            apply_security_headers(r.headers_mut());
            return into_full_response(r);
        };
        if let Some(ver) = req
            .headers()
            .get(SEC_WEBSOCKET_VERSION)
            .and_then(|v| v.to_str().ok())
            && ver != "13"
        {
            drop(guard);
            let mut r = http_error(StatusCode::BAD_REQUEST, "unsupported Sec-WebSocket-Version");
            apply_security_headers(r.headers_mut());
            return into_full_response(r);
        }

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

        tokio::spawn(async move {
            let _guard = guard;
            match on_upgrade.await {
                Ok(upgraded) => {
                    let conn = WsConn::new(TokioIo::new(upgraded), remote, origin, max_payload);
                    if let Err(err) = target.serve_external_conn(conn).await {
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

    // Non-upgrade request: bound body reading by request_read_timeout.
    let read_timeout = *inner
        .request_read_timeout
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let (parts, body) = req.into_parts();
    let collected =
        tokio::time::timeout(read_timeout, Limited::new(body, 256 << 10).collect()).await;
    let body_bytes = match collected {
        Ok(Ok(c)) => c.to_bytes(),
        Ok(Err(_)) | Err(_) => {
            // Cut slow or oversized bodies immediately and close connection.
            let mut res = http_error(StatusCode::REQUEST_TIMEOUT, "request timeout");
            apply_security_headers(res.headers_mut());
            res.headers_mut()
                .insert(CONNECTION, HeaderValue::from_static("close"));
            return into_full_response(res);
        }
    };

    let mut buffered = Request::from_parts(parts, body_bytes);
    set_peer_info(
        &mut buffered,
        PeerInfo {
            remote_addr: peer_addr.to_string(),
            is_tls,
        },
    );
    let proxies = inner.proxies.clone();
    let mux = handler_fn(move |r| {
        let inner = Arc::clone(&inner);
        async move { inner.dispatch_buffered(r).await }
    });
    let chain = security_headers(require_secure_credentials(mux, proxies));
    into_full_response(chain(buffered).await)
}

fn into_full_response(res: Response<Bytes>) -> Response<Full<Bytes>> {
    let (parts, body) = res.into_parts();
    Response::from_parts(parts, Full::new(body))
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

    fn client_ip(&self, remote_addr: &str, xff_headers: &[&str]) -> IpAddr {
        let Ok(peer) = remote_addr.parse::<SocketAddr>() else {
            return IpAddr::V6(Ipv6Addr::UNSPECIFIED);
        };
        let mut addr = admission::unmap_ip(peer.ip());
        if !self.trusted(addr) {
            return addr;
        }
        for header in xff_headers.iter().rev() {
            for hop_str in header.rsplit(',') {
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

    async fn dispatch_buffered(&self, req: Request<Bytes>) -> Response<Bytes> {
        let method = req.method();
        let path = req.uri().path();

        // Check custom registered routes first (exact or subtree).
        let custom = {
            let routes = self.custom_routes.lock().unwrap_or_else(|e| e.into_inner());
            let mut best: Option<CustomRoute> = None;
            for r in routes.iter() {
                let matched = if r.pattern.ends_with('/') {
                    path.starts_with(&r.pattern)
                } else {
                    path == r.pattern
                };
                if matched
                    && r.method.as_ref().is_none_or(|m| m == method)
                    && best
                        .as_ref()
                        .is_none_or(|b| r.pattern.len() > b.pattern.len())
                {
                    best = Some(r.clone());
                }
            }
            best
        };
        if let Some(route) = custom {
            return (route.handler)(req).await;
        }

        // Built-in routes matching Go's routes()
        match path {
            "/" => {
                if method == Method::GET || method == Method::HEAD {
                    redirect_response(method, "/app/", StatusCode::FOUND)
                } else {
                    method_not_allowed("GET, HEAD")
                }
            }
            "/api/v1/web/info" => {
                if method == Method::GET || method == Method::HEAD {
                    self.handle_info()
                } else {
                    method_not_allowed("GET, HEAD")
                }
            }
            "/app/share" => {
                if method == Method::POST {
                    redirect_response(method, "/app/#/share", StatusCode::SEE_OTHER)
                } else if method == Method::GET || method == Method::HEAD {
                    // Falls under GET /app/ in Go ServeMux!
                    self.handle_app(path).await
                } else {
                    method_not_allowed("GET, HEAD, POST")
                }
            }
            "/link" => {
                if method == Method::GET || method == Method::HEAD {
                    self.serve_index().await
                } else {
                    method_not_allowed("GET, HEAD")
                }
            }
            "/ws" => {
                if method != Method::GET && method != Method::HEAD {
                    return method_not_allowed("GET, HEAD");
                }
                self.check_ws_buffered(&req)
            }
            "/ft" => {
                if method != Method::GET && method != Method::HEAD {
                    return method_not_allowed("GET, HEAD");
                }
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
            p if p.starts_with("/invite/")
                && !p["/invite/".len()..].is_empty()
                && !p["/invite/".len()..].contains('/') =>
            {
                if method == Method::GET || method == Method::HEAD {
                    self.serve_index().await
                } else {
                    method_not_allowed("GET, HEAD")
                }
            }
            p if p.starts_with("/app/") => {
                if method == Method::GET || method == Method::HEAD {
                    self.handle_app(p).await
                } else {
                    method_not_allowed("GET, HEAD")
                }
            }
            _ => http_error(StatusCode::NOT_FOUND, "404 page not found"),
        }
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
        let xff: Vec<&str> = req
            .headers()
            .get_all("x-forwarded-for")
            .iter()
            .filter_map(|v| v.to_str().ok())
            .collect();
        let ip = self.client_ip(&peer.remote_addr, &xff);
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
        let rel = cleaned
            .strip_prefix("/app")
            .unwrap_or(&cleaned)
            .trim_start_matches('/');
        if rel.is_empty() || rel == "index.html" {
            return self.serve_index().await;
        }
        if !is_valid_fs_path(rel) {
            return if path_ext(rel).is_empty() {
                self.serve_index().await
            } else {
                http_error(StatusCode::NOT_FOUND, "404 page not found")
            };
        }
        let full = Path::new(&self.cfg.app_dir).join(rel);
        let meta = tokio::fs::metadata(&full).await;
        if meta.as_ref().is_err() || meta.as_ref().is_ok_and(|m| m.is_dir()) {
            return if path_ext(rel).is_empty() {
                self.serve_index().await
            } else {
                http_error(StatusCode::NOT_FOUND, "404 page not found")
            };
        }
        let Ok(data) = tokio::fs::read(&full).await else {
            return http_error(StatusCode::NOT_FOUND, "404 page not found");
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
        let index_path: PathBuf = Path::new(&self.cfg.app_dir).join("index.html");
        match tokio::fs::read(&index_path).await {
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
            Err(_) => http_error(StatusCode::NOT_FOUND, "404 page not found"),
        }
    }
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

fn method_not_allowed(allow: &'static str) -> Response<Bytes> {
    let mut res = http_error(StatusCode::METHOD_NOT_ALLOWED, "Method Not Allowed");
    res.headers_mut()
        .insert(ALLOW, HeaderValue::from_static(allow));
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
/// path, and host `localhost`, `127.0.0.1`, or `::1` (optional port).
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
    let host = if let Some(bracketed) = rest.strip_prefix('[') {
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
        h
    } else if let Some((h, port)) = rest.split_once(':') {
        if port.is_empty() || !port.bytes().all(|b| b.is_ascii_digit()) {
            return false;
        }
        h
    } else {
        rest
    };
    matches!(host, "localhost" | "127.0.0.1" | "::1")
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
        if seg.is_empty() || seg == "." || seg == ".." || seg.contains('\\') {
            return false;
        }
    }
    true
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

fn build_tls_config(cfg: &WebConfig) -> Result<Option<Arc<ServerConfig>>, Error> {
    if !cfg.cert_file.is_empty() {
        let certs: Vec<CertificateDer<'static>> = CertificateDer::pem_file_iter(&cfg.cert_file)
            .map_err(|e| Error::TlsLoad(e.to_string()))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| Error::TlsLoad(e.to_string()))?;
        let key = PrivateKeyDer::from_pem_file(&cfg.key_file)
            .map_err(|e| Error::TlsLoad(e.to_string()))?;
        let server_cfg = ServerConfig::builder_with_provider(Arc::new(noxa_tlscert::provider()))
            .with_protocol_versions(&[&rustls::version::TLS13, &rustls::version::TLS12])
            .map_err(|e| Error::TlsLoad(e.to_string()))?
            .with_no_client_auth()
            .with_single_cert(certs, key)
            .map_err(|e| Error::TlsLoad(e.to_string()))?;
        return Ok(Some(Arc::new(server_cfg)));
    }
    if cfg.acme {
        return Err(Error::AcmeUnsupported);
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
        fn serve_external_conn(&self, mut conn: WsConn) -> BoxFuture<'static, Result<(), String>> {
            let tx = self.remote_tx.clone();
            Box::pin(async move {
                if let Some(tx) = tx {
                    let _ = tx.send(conn.remote_addr().to_string());
                }
                let mut buf = [0u8; 4096];
                loop {
                    let n = conn.read_bytes(&mut buf).await.map_err(|e| e.to_string())?;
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
            let (_, payload) = ws::read_frame_raw(&mut ws, false, 1024)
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
        let (_, payload) = ws::read_frame_raw(&mut ws, false, 1024)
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
        let (_, payload) = ws::read_frame_raw(&mut ws, false, 1024)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(payload, vec![7]);

        drop(ws);
        srv.shutdown(Duration::from_secs(2)).await.unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
