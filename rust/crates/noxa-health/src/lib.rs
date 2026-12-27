//! Minimal HTTP health/readiness and operational endpoint server for the
//! noXa server, a port of the Go package `internal/health`.
//!
//! `/healthz` reports process liveness (200 JSON, disclosing the build
//! version only to direct loopback callers) and `/readyz` reports readiness
//! through a single-flight, 1-second-cached aggregate dependency probe.

use std::fmt;
use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use http::header::{ALLOW, CACHE_CONTROL, CONTENT_TYPE, X_CONTENT_TYPE_OPTIONS};
use http::{HeaderValue, Method, Request, Response, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::service::service_fn;
use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use hyper_util::server::conn::auto;
use hyper_util::server::graceful::GracefulShutdown;
use ipnet::IpNet;
use rustls::ServerConfig;
use tokio::net::TcpListener;
use tokio::sync::{oneshot, watch};
use tokio::time::Instant;
use tokio_rustls::TlsAcceptor;

mod addr;

/// Bounds how long `/readyz` and schema-version probes wait for their callback.
pub const READY_TIMEOUT: Duration = Duration::from_secs(3);
/// How long `/readyz` reuses a completed probe result.
pub const READY_CACHE_TTL: Duration = Duration::from_secs(1);
/// HTTP request read / read-header timeout.
pub const READ_TIMEOUT: Duration = Duration::from_secs(5);
/// HTTP response write timeout.
pub const WRITE_TIMEOUT: Duration = Duration::from_secs(10);
/// Keep-alive idle timeout.
pub const IDLE_TIMEOUT: Duration = Duration::from_secs(60);
/// Maximum header bytes accepted per request (1 MiB).
pub const MAX_HEADERS: usize = 1 << 20;

/// Headers set by reverse proxies. A loopback peer that sends any of them is
/// treated as a same-host proxy relaying a remote caller, not a local operator.
const FORWARDING_HEADERS: [&str; 5] = [
    "forwarded",
    "x-forwarded-for",
    "x-forwarded-proto",
    "x-forwarded-host",
    "x-real-ip",
];

/// Boxed `Send` future used by handlers and probes.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Asynchronous HTTP handler operating on buffered request/response bodies.
pub type Handler = Arc<dyn Fn(Request<Bytes>) -> BoxFuture<'static, Response<Bytes>> + Send + Sync>;

/// Readiness probe callback: `Ok(())` means ready; `Err(reason)` means not ready.
pub type ReadyProbe = Arc<dyn Fn() -> BoxFuture<'static, Result<(), String>> + Send + Sync>;

/// Schema-version probe callback returning the newest applied migration string.
pub type SchemaProbe = Arc<dyn Fn() -> BoxFuture<'static, Result<String, String>> + Send + Sync>;

/// Connection metadata attached to a [`Request`]'s extensions, matching Go's
/// `Request.RemoteAddr` and `Request.TLS != nil`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PeerInfo {
    pub remote_addr: String,
    pub is_tls: bool,
}

/// Attaches `peer` metadata to `req`.
pub fn set_peer_info(req: &mut Request<Bytes>, peer: PeerInfo) {
    req.extensions_mut().insert(peer);
}

/// Reads the [`PeerInfo`] attached to `req`, or the empty default if absent.
#[must_use]
pub fn peer_info(req: &Request<Bytes>) -> PeerInfo {
    req.extensions()
        .get::<PeerInfo>()
        .cloned()
        .unwrap_or_default()
}

/// Wraps an async closure as a [`Handler`].
pub fn handler_fn<F, Fut>(f: F) -> Handler
where
    F: Fn(Request<Bytes>) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Response<Bytes>> + Send + 'static,
{
    Arc::new(move |req| Box::pin(f(req)))
}

/// Errors returned by TLS configuration or listener lifecycle operations.
#[derive(Debug)]
pub enum Error {
    Io(io::Error),
    Tls(rustls::Error),
    ShutdownTimeout,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => err.fmt(f),
            Self::Tls(err) => err.fmt(f),
            Self::ShutdownTimeout => f.write_str("health server shutdown timed out"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            Self::Tls(err) => Some(err),
            Self::ShutdownTimeout => None,
        }
    }
}

/// HTTP server timeout and limit configuration, exposed for inspection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ServerTimeouts {
    pub read_header_timeout: Duration,
    pub read_timeout: Duration,
    pub write_timeout: Duration,
    pub idle_timeout: Duration,
    pub max_header_bytes: usize,
}

impl Default for ServerTimeouts {
    fn default() -> Self {
        Self {
            read_header_timeout: READ_TIMEOUT,
            read_timeout: READ_TIMEOUT,
            write_timeout: WRITE_TIMEOUT,
            idle_timeout: IDLE_TIMEOUT,
            max_header_bytes: MAX_HEADERS,
        }
    }
}

/// Matches Go's `http.Error(w, msg, code)`.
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

fn operational_headers(next: Handler) -> Handler {
    handler_fn(move |req| {
        let next = next.clone();
        async move {
            let mut res = next(req).await;
            res.headers_mut()
                .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
            res.headers_mut()
                .insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
            res
        }
    })
}

fn get_only(next: Handler) -> Handler {
    handler_fn(move |req| {
        let next = next.clone();
        async move {
            if req.method() != Method::GET {
                let mut res = Response::new(Bytes::new());
                *res.status_mut() = StatusCode::METHOD_NOT_ALLOWED;
                res.headers_mut()
                    .insert(ALLOW, HeaderValue::from_static("GET"));
                return res;
            }
            next(req).await
        }
    })
}

fn local_get(next: Handler) -> Handler {
    get_only(handler_fn(move |req| {
        let next = next.clone();
        async move {
            if !direct_loopback(&req) {
                return http_error(
                    StatusCode::FORBIDDEN,
                    "endpoint is available on loopback only",
                );
            }
            next(req).await
        }
    }))
}

/// Reports whether `req` came straight from a loopback peer rather than
/// through a same-host reverse proxy.
#[must_use]
pub fn direct_loopback(req: &Request<Bytes>) -> bool {
    let peer = peer_info(req);
    if !addr::remote_is_loopback(&peer.remote_addr) {
        return false;
    }
    for name in FORWARDING_HEADERS {
        if req.headers().get_all(name).iter().next().is_some() {
            return false;
        }
    }
    true
}

/// Requires TLS, direct loopback access, or a single `X-Forwarded-Proto: https`
/// assertion from an explicitly trusted immediate proxy.
///
/// When the immediate peer is a trusted proxy, `next` receives the request
/// with `PeerInfo.remote_addr` rewritten to `<client>:0` for the nearest
/// untrusted `X-Forwarded-For` hop.
pub fn require_secure_credentials(next: Handler, trusted: Vec<IpNet>) -> Handler {
    let trusted = Arc::new(trusted);
    handler_fn(move |mut req| {
        let next = next.clone();
        let trusted = trusted.clone();
        async move {
            let peer = peer_info(&req);
            let parsed_peer = addr::parse_addr_port(&peer.remote_addr).map(|(ip, _)| ip.unmap());
            let peer_trusted = parsed_peer
                .as_ref()
                .is_some_and(|ip| addr::trusted_addr(ip, &trusted));

            let proto_values: Vec<&[u8]> = req
                .headers()
                .get_all("x-forwarded-proto")
                .iter()
                .map(HeaderValue::as_bytes)
                .collect();
            let proxy_https = peer_trusted
                && proto_values.len() == 1
                && proto_values[0].eq_ignore_ascii_case(b"https");

            if !peer.is_tls && !direct_loopback(&req) && !proxy_https {
                let mut res = http_error(
                    StatusCode::FORBIDDEN,
                    "content and credentials require HTTPS",
                );
                res.headers_mut()
                    .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
                return res;
            }

            if peer_trusted && let Some(peer_ip) = parsed_peer {
                let xff: Vec<&str> = req
                    .headers()
                    .get_all("x-forwarded-for")
                    .iter()
                    .filter_map(|v| v.to_str().ok())
                    .collect();
                let client = forwarded_client(&peer_ip, &xff, &trusted);
                if client != peer_ip {
                    set_peer_info(
                        &mut req,
                        PeerInfo {
                            remote_addr: client.format_with_port(0),
                            is_tls: peer.is_tls,
                        },
                    );
                }
            }

            next(req).await
        }
    })
}

fn forwarded_client(
    peer: &addr::ParsedAddr,
    forwarded_for: &[&str],
    trusted: &[IpNet],
) -> addr::ParsedAddr {
    let mut current = peer.clone();
    if forwarded_for.is_empty() {
        return current;
    }
    let joined = forwarded_for.join(",");
    for hop_raw in joined.rsplit(',') {
        let Some(hop) = addr::parse_addr(hop_raw.trim()) else {
            return current;
        };
        let hop = hop.unmap();
        if !addr::trusted_addr(&hop, trusted) {
            return hop;
        }
        current = hop;
    }
    current
}

/// Reports the newest successfully applied schema migration on loopback GET.
/// Probe errors are logged via `tracing::warn!` and never disclosed to callers.
pub fn schema_version_handler(probe: Option<SchemaProbe>) -> Handler {
    local_get(handler_fn(move |_req| {
        let probe = probe.clone();
        async move {
            let Some(probe) = probe else {
                tracing::warn!("schema version probe is not configured");
                return http_error(StatusCode::SERVICE_UNAVAILABLE, "service unavailable");
            };
            let result = match tokio::time::timeout(READY_TIMEOUT, probe()).await {
                Ok(res) => res,
                Err(_) => Err("context deadline exceeded".into()),
            };
            let version = match result {
                Ok(v) => v,
                Err(err) => {
                    tracing::warn!(error = %err, "schema version probe failed");
                    return http_error(StatusCode::SERVICE_UNAVAILABLE, "service unavailable");
                }
            };
            let mut body = b"{\"version\":".to_vec();
            noxa_gocompat_json::write_string(&mut body, &version);
            body.extend_from_slice(b"}\n");
            let mut res = Response::new(Bytes::from(body));
            *res.status_mut() = StatusCode::OK;
            res.headers_mut()
                .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
            res
        }
    }))
}

struct SharedReadyState {
    checked: Option<Instant>,
    last: Result<(), String>,
    in_flight: Option<watch::Receiver<bool>>,
}

/// Clears `in_flight` if the spawned probe task ever unwinds unexpectedly.
struct InFlightGuard {
    state: Arc<Mutex<SharedReadyState>>,
    tx: Option<watch::Sender<bool>>,
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.in_flight = None;
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(true);
        }
    }
}

/// Serializes readiness probes and reuses a result for [`READY_CACHE_TTL`].
/// A caller that cancels or times out leaves immediately without cancelling
/// the shared probe.
pub fn shared_ready(probe: ReadyProbe) -> ReadyProbe {
    let state = Arc::new(Mutex::new(SharedReadyState {
        checked: None,
        last: Ok(()),
        in_flight: None,
    }));

    Arc::new(move || {
        let probe = probe.clone();
        let state = state.clone();
        Box::pin(async move {
            loop {
                let mut rx = {
                    let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(checked) = guard.checked
                        && checked.elapsed() < READY_CACHE_TTL
                    {
                        return guard.last.clone();
                    }
                    if let Some(rx) = guard.in_flight.clone() {
                        rx
                    } else {
                        let (tx, rx) = watch::channel(false);
                        guard.in_flight = Some(rx.clone());
                        let state_bg = state.clone();
                        let probe_bg = probe.clone();
                        // Spawn detached so a caller disconnect never cancels
                        // the shared probe (matching Go's context.WithoutCancel).
                        tokio::spawn(async move {
                            let mut in_flight_guard = InFlightGuard {
                                state: state_bg.clone(),
                                tx: Some(tx),
                            };
                            let result = match tokio::time::timeout(READY_TIMEOUT, probe_bg()).await
                            {
                                Ok(res) => res,
                                Err(_) => Err("context deadline exceeded".into()),
                            };
                            let mut guard = state_bg.lock().unwrap_or_else(|e| e.into_inner());
                            guard.checked = Some(Instant::now());
                            guard.last = result;
                            guard.in_flight = None;
                            if let Some(tx) = in_flight_guard.tx.take() {
                                let _ = tx.send(true);
                            }
                        });
                        rx
                    }
                };
                // Wait for the in-flight probe to finish; if dropped/timed out
                // by the caller, we return immediately while the probe finishes.
                while !*rx.borrow() {
                    if rx.changed().await.is_err() {
                        break;
                    }
                }
            }
        })
    })
}

/// Minimal path router following Go's `http.ServeMux` exact and subtree rules.
#[derive(Clone, Default)]
struct Mux {
    routes: Arc<Mutex<Vec<(String, Handler)>>>,
}

impl Mux {
    fn handle(&self, pattern: String, handler: Handler) {
        let mut routes = self.routes.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((_, existing)) = routes.iter_mut().find(|(p, _)| *p == pattern) {
            *existing = handler;
        } else {
            routes.push((pattern, handler));
        }
    }

    fn lookup(&self, path: &str) -> Option<Handler> {
        let routes = self.routes.lock().unwrap_or_else(|e| e.into_inner());
        let mut best: Option<(usize, &Handler)> = None;
        for (pattern, handler) in routes.iter() {
            let matched = if pattern.ends_with('/') {
                path.starts_with(pattern.as_str())
            } else {
                path == pattern
            };
            if matched && best.is_none_or(|(len, _)| pattern.len() > len) {
                best = Some((pattern.len(), handler));
            }
        }
        best.map(|(_, h)| h.clone())
    }

    fn into_handler(self) -> Handler {
        handler_fn(move |req| {
            let mux = self.clone();
            async move {
                let path = req.uri().path();
                match mux.lookup(path) {
                    Some(handler) => handler(req).await,
                    None => http_error(StatusCode::NOT_FOUND, "404 page not found"),
                }
            }
        })
    }
}

/// Exposes `/healthz`, `/readyz`, and operator-registered routes over HTTP/HTTPS.
pub struct Server {
    addr: String,
    version: Arc<Mutex<String>>,
    mux: Mux,
    timeouts: ServerTimeouts,
    tls: Mutex<Option<Arc<ServerConfig>>>,
    shutdown_tx: watch::Sender<bool>,
    shutdown_rx: watch::Receiver<bool>,
    drained_tx: watch::Sender<bool>,
    drained_rx: watch::Receiver<bool>,
}

impl Server {
    /// Constructs a [`Server`] bound to `addr`. `ready` is the aggregate
    /// readiness check invoked by `/readyz`; `None` always reports ready.
    #[must_use]
    pub fn new(addr: impl Into<String>, ready: Option<ReadyProbe>) -> Self {
        let version = Arc::new(Mutex::new(noxa_version::Metadata::default().to_string()));
        let mux = Mux::default();

        let ver = version.clone();
        mux.handle(
            "/healthz".into(),
            get_only(handler_fn(move |req| {
                let ver = ver.clone();
                async move { handle_healthz(&req, &ver) }
            })),
        );

        let shared = ready.map(shared_ready);
        mux.handle(
            "/readyz".into(),
            get_only(handler_fn(move |_req| {
                let shared = shared.clone();
                async move { handle_readyz(shared).await }
            })),
        );

        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let (drained_tx, drained_rx) = watch::channel(false);
        Self {
            addr: addr.into(),
            version,
            mux,
            timeouts: ServerTimeouts::default(),
            tls: Mutex::new(None),
            shutdown_tx,
            shutdown_rx,
            drained_tx,
            drained_rx,
        }
    }

    /// Overrides the build version string disclosed by `/healthz` to direct
    /// loopback callers.
    pub fn set_version(&self, version: impl Into<String>) {
        *self.version.lock().unwrap_or_else(|e| e.into_inner()) = version.into();
    }

    /// Returns the server's configured HTTP timeouts and header limit.
    #[must_use]
    pub fn timeouts(&self) -> ServerTimeouts {
        self.timeouts
    }

    /// Registers an additional handler on the server's mux.
    pub fn handle(&self, pattern: impl Into<String>, handler: Handler) {
        self.mux.handle(pattern.into(), handler);
    }

    /// Registers a GET-only endpoint suitable for authenticated or remote routes.
    pub fn handle_get(&self, pattern: impl Into<String>, handler: Handler) {
        self.handle(pattern, get_only(handler));
    }

    /// Registers a GET-only endpoint restricted to direct loopback callers.
    pub fn handle_local_get(&self, pattern: impl Into<String>, handler: Handler) {
        self.handle(pattern, local_get(handler));
    }

    /// Configures HTTPS using `cert` and `noxa_tlscert::provider()` (TLS 1.2+
    /// with `noxa_tlscert::curve_preferences()`).
    pub fn set_tls_certificate(&self, cert: noxa_tlscert::Certificate) -> Result<(), Error> {
        let mut cfg = ServerConfig::builder_with_provider(Arc::new(noxa_tlscert::provider()))
            .with_protocol_versions(&[&rustls::version::TLS13, &rustls::version::TLS12])
            .map_err(Error::Tls)?
            .with_no_client_auth()
            .with_single_cert(cert.chain, cert.key)
            .map_err(Error::Tls)?;
        cfg.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
        *self.tls.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::new(cfg));
        Ok(())
    }

    /// Reports whether TLS has been configured via [`Self::set_tls_certificate`].
    #[must_use]
    pub fn has_tls(&self) -> bool {
        self.tls.lock().unwrap_or_else(|e| e.into_inner()).is_some()
    }

    /// Returns the server's root HTTP handler (including operational headers),
    /// primarily for in-memory tests.
    #[must_use]
    pub fn handler(&self) -> Handler {
        operational_headers(self.mux.clone().into_handler())
    }

    /// Serves HTTP/HTTPS until [`Self::shutdown`] is called or binding fails.
    /// A clean shutdown returns `Ok(())`.
    pub async fn start(&self) -> Result<(), Error> {
        self.start_notifying(None).await
    }

    /// Like [`Self::start`], sending the bound socket address on `listening`
    /// once the TCP listener is active.
    pub async fn start_notifying(
        &self,
        listening: Option<oneshot::Sender<SocketAddr>>,
    ) -> Result<(), Error> {
        let tls_cfg = self.tls.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let listener = TcpListener::bind(&self.addr).await.map_err(Error::Io)?;
        let local_addr = listener.local_addr().map_err(Error::Io)?;
        tracing::info!(
            addr = %local_addr,
            tls = tls_cfg.is_some(),
            "health listener started"
        );
        if let Some(tx) = listening {
            let _ = tx.send(local_addr);
        }

        let acceptor = tls_cfg.map(TlsAcceptor::from);
        let root_handler = self.handler();
        let timeouts = self.timeouts;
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
                    tracing::warn!(error = %err, "health listener accept error");
                    continue;
                }
            };
            let handler = root_handler.clone();
            let acceptor = acceptor.clone();
            let watcher = graceful.watcher();
            tokio::spawn(async move {
                let mut builder = auto::Builder::new(TokioExecutor::new());
                builder
                    .http1()
                    .timer(TokioTimer::new())
                    .header_read_timeout(timeouts.read_header_timeout)
                    .max_buf_size(timeouts.max_header_bytes);
                let svc = |is_tls: bool| {
                    let handler = handler.clone();
                    let remote_addr = peer_addr.to_string();
                    service_fn(move |req: Request<Incoming>| {
                        let handler = handler.clone();
                        let remote_addr = remote_addr.clone();
                        async move {
                            let (parts, body) = req.into_parts();
                            let bytes =
                                match tokio::time::timeout(timeouts.read_timeout, body.collect())
                                    .await
                                {
                                    Ok(Ok(collected)) => collected.to_bytes(),
                                    _ => {
                                        let mut res = Response::new(Full::new(Bytes::new()));
                                        *res.status_mut() = StatusCode::REQUEST_TIMEOUT;
                                        return Ok::<_, std::convert::Infallible>(res);
                                    }
                                };
                            let mut buffered = Request::from_parts(parts, bytes);
                            set_peer_info(
                                &mut buffered,
                                PeerInfo {
                                    remote_addr,
                                    is_tls,
                                },
                            );
                            let resp = handler(buffered).await;
                            let (parts, body) = resp.into_parts();
                            Ok::<_, std::convert::Infallible>(Response::from_parts(
                                parts,
                                Full::new(body),
                            ))
                        }
                    })
                };

                if let Some(acceptor) = acceptor {
                    let Ok(Ok(tls_stream)) =
                        tokio::time::timeout(timeouts.read_timeout, acceptor.accept(stream)).await
                    else {
                        return;
                    };
                    let conn = builder.serve_connection(TokioIo::new(tls_stream), svc(true));
                    let _ = watcher.watch(conn).await;
                } else {
                    let conn = builder.serve_connection(TokioIo::new(stream), svc(false));
                    let _ = watcher.watch(conn).await;
                }
            });
        }

        drop(listener);
        graceful.shutdown().await;
        let _ = self.drained_tx.send(true);
        Ok(())
    }

    /// Gracefully stops the server, honoring `timeout`.
    pub async fn shutdown(&self, timeout: Duration) -> Result<(), Error> {
        let _ = self.shutdown_tx.send(true);
        let mut drained = self.drained_rx.clone();
        if *drained.borrow() {
            return Ok(());
        }
        tokio::time::timeout(timeout, async move {
            while !*drained.borrow() {
                if drained.changed().await.is_err() {
                    break;
                }
            }
        })
        .await
        .map_err(|_| Error::ShutdownTimeout)
    }
}

fn handle_healthz(req: &Request<Bytes>, version: &Mutex<String>) -> Response<Bytes> {
    let body = if direct_loopback(req) {
        let ver = version.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let quoted = noxa_gocompat_strconv::quote(ver.as_bytes());
        format!("{{\"status\":\"ok\",\"version\":{quoted}}}\n")
    } else {
        "{\"status\":\"ok\"}\n".to_owned()
    };
    let mut res = Response::new(Bytes::from(body));
    *res.status_mut() = StatusCode::OK;
    res.headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    res
}

async fn handle_readyz(ready: Option<ReadyProbe>) -> Response<Bytes> {
    if let Some(ready) = ready {
        let result = match tokio::time::timeout(READY_TIMEOUT, ready()).await {
            Ok(res) => res,
            Err(_) => Err("context deadline exceeded".into()),
        };
        if let Err(err) = result {
            tracing::warn!(error = %err, "readiness probe failed");
            let mut res = Response::new(Bytes::from_static(b"not ready\n"));
            *res.status_mut() = StatusCode::SERVICE_UNAVAILABLE;
            res.headers_mut().insert(
                CONTENT_TYPE,
                HeaderValue::from_static("text/plain; charset=utf-8"),
            );
            return res;
        }
    }
    let mut res = Response::new(Bytes::from_static(b"ok\n"));
    *res.status_mut() = StatusCode::OK;
    res.headers_mut().insert(
        CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    res
}
