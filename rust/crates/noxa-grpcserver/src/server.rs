//! HTTP/2 gRPC server built on `h2` + `tokio` + `tokio-rustls` (`aws-lc-rs`),
//! implementing Basic metadata auth, `noxa-authorization-model: roles-v1`
//! negotiation, per-account & global stream quotas, bounded frame/header caps,
//! panic recovery, and graceful/forced shutdown (port of
//! `internal/grpcserver/server.go`, `roles.go`, `role_events.go`).

use std::collections::HashMap;
use std::fmt;
use std::future::Future;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use bytes::{Bytes, BytesMut};
use h2::RecvStream;
use h2::server::SendResponse;
use http::{HeaderMap, HeaderName, HeaderValue, Request, Response, StatusCode};
use noxa_auth::{
    IntegrationPrincipal, LoginAttempt, account_password_scope, host_only, login_failure_scope,
};
use noxa_eventbus::Bus;
use noxa_netproto::AUTHORIZATION_MODEL_ROLES_V1;
use noxa_query::{BackendError, QueryBackend};
use prost::Message as _;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpListener;
use tokio::sync::{Notify, Semaphore, broadcast};
use tokio::time::timeout;
use tokio_rustls::TlsAcceptor;
use tracing::{debug, error, info, warn};

use crate::control::dispatch_control_unary;
use crate::events::subscribe_role_events;
use crate::framing::{
    GRPC_FRAME_HEADER_LEN, decode_grpc_frame, encode_grpc_frame, parse_grpc_timeout,
};
use crate::proto::*;
use crate::scopes::method_allowed_by_scope;
use crate::status::{Code, Status, percent_encode_grpc_message, role_status};

pub const MAX_BASIC_AUTHORIZATION_BYTES: usize = 1024;
pub const MAX_HEADER_LIST_BYTES: u32 = 4 * 1024;
pub const MAX_RECEIVE_MESSAGE_BYTES: usize = 1 << 20;
pub const MAX_CONCURRENT_STREAMS: u32 = 128;
pub const DEFAULT_STREAM_LIFETIME: Duration = Duration::from_secs(3600);
pub const DEFAULT_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(30);
pub const DEFAULT_ROLE_STREAM_SLOTS: usize = 64;
pub const MAX_ROLE_STREAMS_PER_ACCOUNT: usize = 8;

pub const MODEL_HEADER: &str = "noxa-authorization-model";

/// Shared login brute-force limiter trait (implemented for [`noxa_query::Server`]).
pub trait LoginLimiter: Send + Sync {
    fn reserve_login_attempt(&self, scopes: &[&str]) -> Option<LoginAttempt>;

    fn record_auth_failure(&self, _transport: &str, _reason: &str) {}
}

impl LoginLimiter for noxa_query::Server {
    fn reserve_login_attempt(&self, scopes: &[&str]) -> Option<LoginAttempt> {
        noxa_query::Server::reserve_login_attempt(self, scopes)
    }

    fn record_auth_failure(&self, transport: &str, reason: &str) {
        noxa_query::Server::record_auth_failure(self, transport, reason);
    }
}

/// Validates that `addr` is loopback-only (`localhost`, `127.0.0.0/8`, `::1`),
/// matching Go's `validateLoopbackAddr`.
pub fn validate_loopback_addr(addr: &str) -> Result<(), String> {
    let (host, port_str) = split_host_port(addr)
        .ok_or_else(|| format!("invalid grpc address {addr:?}: missing host or port"))?;
    if port_str.is_empty() || !port_str.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!("invalid grpc address {addr:?}: invalid port"));
    }
    if host.eq_ignore_ascii_case("localhost") {
        return Ok(());
    }
    let ip: IpAddr = host.parse().map_err(|_| {
        format!("grpc address {addr:?} must be loopback-only because the listener is plaintext")
    })?;
    if !ip.is_loopback() {
        return Err(format!(
            "grpc address {addr:?} must be loopback-only because the listener is plaintext"
        ));
    }
    Ok(())
}

fn split_host_port(addr: &str) -> Option<(&str, &str)> {
    if let Some(rest) = addr.strip_prefix('[') {
        let (host, after) = rest.split_once(']')?;
        let port = after.strip_prefix(':')?;
        Some((host, port))
    } else {
        let idx = addr.rfind(':')?;
        let (host, port_with_colon) = addr.split_at(idx);
        if host.contains(':') {
            return None; // unbracketed IPv6
        }
        Some((host, &port_with_colon[1..]))
    }
}

/// Decodes an HTTP `Basic <base64(user:pass)>` authorization header value,
/// enforcing [`MAX_BASIC_AUTHORIZATION_BYTES`] before base64 decoding.
pub fn parse_basic(header: &str) -> Result<(String, String), String> {
    const PREFIX: &str = "Basic ";
    if header.len() > MAX_BASIC_AUTHORIZATION_BYTES {
        return Err("authorization metadata is too long".into());
    }
    if header.len() <= PREFIX.len() || !header[..PREFIX.len()].eq_ignore_ascii_case(PREFIX) {
        return Err("authorization must be Basic".into());
    }
    let raw = BASE64_STANDARD
        .decode(&header[PREFIX.len()..])
        .map_err(|_| "malformed Basic credential".to_string())?;
    let text = String::from_utf8(raw).map_err(|_| "malformed Basic credential".to_string())?;
    let (user, pass) = text
        .split_once(':')
        .ok_or_else(|| "malformed Basic credential".to_string())?;
    Ok((user.to_string(), pass.to_string()))
}

/// Error returned by [`Server::shutdown`] or [`Server::start`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShutdownError {
    DeadlineExceeded,
    InvalidAddr(String),
    Io(String),
}

impl fmt::Display for ShutdownError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::DeadlineExceeded => f.write_str("context deadline exceeded"),
            Self::InvalidAddr(s) | Self::Io(s) => f.write_str(s),
        }
    }
}

impl std::error::Error for ShutdownError {}

/// Configuration options for [`Server`].
#[derive(Clone)]
pub struct ServerOptions {
    pub addr: String,
    pub stream_lifetime: Duration,
    pub shutdown_timeout: Duration,
    pub max_role_streams: usize,
    pub max_role_streams_per_account: usize,
    /// When `true` (TLS listener), non-loopback bind addresses are permitted.
    pub allow_non_loopback: bool,
}

impl Default for ServerOptions {
    fn default() -> Self {
        Self {
            addr: "127.0.0.1:12338".into(),
            stream_lifetime: DEFAULT_STREAM_LIFETIME,
            shutdown_timeout: DEFAULT_SHUTDOWN_TIMEOUT,
            max_role_streams: DEFAULT_ROLE_STREAM_SLOTS,
            max_role_streams_per_account: MAX_ROLE_STREAMS_PER_ACCOUNT,
            allow_non_loopback: false,
        }
    }
}

/// HTTP/2 gRPC server for `voicx.v1.Control` and `voicx.v1.Events`.
pub struct Server {
    opts: ServerOptions,
    backend: Option<Arc<dyn QueryBackend>>,
    bus: Option<Arc<Bus>>,
    limiter: Option<Arc<dyn LoginLimiter>>,

    role_stream_slots: Arc<Semaphore>,
    role_streams_by_user: Mutex<HashMap<String, usize>>,

    draining: AtomicBool,
    active_rpcs: AtomicUsize,
    drain_notify: Notify,

    stop_accept_tx: broadcast::Sender<()>,
    force_stop_tx: broadcast::Sender<()>,
    shutdown_started: AtomicBool,
    shutdown_done: AtomicBool,
    shutdown_done_notify: Notify,
    shutdown_err: Mutex<Option<ShutdownError>>,
}

impl Server {
    pub fn new(
        addr: impl Into<String>,
        backend: Option<Arc<dyn QueryBackend>>,
        bus: Option<Arc<Bus>>,
        limiter: Option<Arc<dyn LoginLimiter>>,
    ) -> Arc<Self> {
        let opts = ServerOptions {
            addr: addr.into(),
            ..ServerOptions::default()
        };
        Self::with_options(opts, backend, bus, limiter)
    }

    pub fn with_options(
        opts: ServerOptions,
        backend: Option<Arc<dyn QueryBackend>>,
        bus: Option<Arc<Bus>>,
        limiter: Option<Arc<dyn LoginLimiter>>,
    ) -> Arc<Self> {
        let (stop_accept_tx, _) = broadcast::channel(1);
        let (force_stop_tx, _) = broadcast::channel(1);
        let slots = if opts.max_role_streams == 0 {
            DEFAULT_ROLE_STREAM_SLOTS
        } else {
            opts.max_role_streams
        };
        Arc::new(Self {
            opts,
            backend,
            bus,
            limiter,
            role_stream_slots: Arc::new(Semaphore::new(slots)),
            role_streams_by_user: Mutex::new(HashMap::new()),
            draining: AtomicBool::new(false),
            active_rpcs: AtomicUsize::new(0),
            drain_notify: Notify::new(),
            stop_accept_tx,
            force_stop_tx,
            shutdown_started: AtomicBool::new(false),
            shutdown_done: AtomicBool::new(false),
            shutdown_done_notify: Notify::new(),
            shutdown_err: Mutex::new(None),
        })
    }

    pub fn addr(&self) -> &str {
        &self.opts.addr
    }

    pub fn stream_lifetime(&self) -> Duration {
        if self.opts.stream_lifetime.is_zero() {
            DEFAULT_STREAM_LIFETIME
        } else {
            self.opts.stream_lifetime
        }
    }

    pub fn shutdown_timeout(&self) -> Duration {
        if self.opts.shutdown_timeout.is_zero() {
            DEFAULT_SHUTDOWN_TIMEOUT
        } else {
            self.opts.shutdown_timeout
        }
    }

    pub fn is_draining(&self) -> bool {
        self.draining.load(Ordering::SeqCst)
    }

    pub fn set_draining_for_test(&self, v: bool) {
        self.draining.store(v, Ordering::SeqCst);
    }

    fn role_backend(&self) -> Option<&Arc<dyn QueryBackend>> {
        self.backend
            .as_ref()
            .filter(|b| b.role_integrations_enabled())
    }

    fn record_auth_failure(&self, reason: &str) {
        if let Some(lim) = &self.limiter {
            lim.record_auth_failure("grpc", reason);
        }
    }

    fn reserve_role_stream(&self, account: &str) -> bool {
        let cap = if self.opts.max_role_streams_per_account == 0 {
            MAX_ROLE_STREAMS_PER_ACCOUNT
        } else {
            self.opts.max_role_streams_per_account
        };
        let mut map = self.role_streams_by_user.lock().expect("role_streams lock");
        let cur = map.get(account).copied().unwrap_or(0);
        if cur >= cap {
            return false;
        }
        *map.entry(account.to_string()).or_insert(0) += 1;
        true
    }

    fn release_role_stream(&self, account: &str) {
        let mut map = self.role_streams_by_user.lock().expect("role_streams lock");
        if let Some(cur) = map.get_mut(account) {
            if *cur <= 1 {
                map.remove(account);
            } else {
                *cur -= 1;
            }
        }
    }

    /// Validates loopback address, binds `self.addr()`, and serves HTTP/2
    /// cleartext (h2c) gRPC connections until [`Self::shutdown`] completes.
    pub async fn start(self: &Arc<Self>) -> Result<(), ShutdownError> {
        if self.shutdown_done.load(Ordering::SeqCst) {
            return match self.shutdown_err.lock().expect("shutdown_err").clone() {
                Some(e) => Err(e),
                None => Ok(()),
            };
        }
        if !self.opts.allow_non_loopback {
            validate_loopback_addr(&self.opts.addr).map_err(ShutdownError::InvalidAddr)?;
        }
        let listener = TcpListener::bind(&self.opts.addr)
            .await
            .map_err(|e| ShutdownError::Io(format!("grpc listen on {}: {e}", self.opts.addr)))?;
        info!(addr = %self.opts.addr, "gRPC listener started");
        self.serve_listener(listener).await
    }

    /// Serves plaintext HTTP/2 (h2c) gRPC connections on an already-bound
    /// [`TcpListener`].
    pub async fn serve_listener(
        self: &Arc<Self>,
        listener: TcpListener,
    ) -> Result<(), ShutdownError> {
        self.serve_listener_inner(listener, None).await
    }

    /// Serves TLS 1.3+ HTTP/2 (`h2`) gRPC connections on an already-bound
    /// [`TcpListener`].
    pub async fn serve_tls_listener(
        self: &Arc<Self>,
        listener: TcpListener,
        acceptor: TlsAcceptor,
    ) -> Result<(), ShutdownError> {
        self.serve_listener_inner(listener, Some(acceptor)).await
    }

    async fn serve_listener_inner(
        self: &Arc<Self>,
        listener: TcpListener,
        tls: Option<TlsAcceptor>,
    ) -> Result<(), ShutdownError> {
        if self.shutdown_done.load(Ordering::SeqCst) {
            return match self.shutdown_err.lock().expect("shutdown_err").clone() {
                Some(e) => Err(e),
                None => Ok(()),
            };
        }
        let mut stop_rx = self.stop_accept_tx.subscribe();
        loop {
            let accept_res = tokio::select! {
                _ = stop_rx.recv() => break,
                res = listener.accept() => res,
            };
            let (stream, peer) = match accept_res {
                Ok(v) => v,
                Err(e) => {
                    if self.draining.load(Ordering::SeqCst) {
                        break;
                    }
                    let _ = self.shutdown(self.shutdown_timeout()).await;
                    return Err(ShutdownError::Io(format!("grpc accept: {e}")));
                }
            };
            let _ = stream.set_nodelay(true);
            let srv = Arc::clone(self);
            let tls_clone = tls.clone();
            tokio::spawn(async move {
                if let Some(acceptor) = tls_clone {
                    match timeout(Duration::from_secs(15), acceptor.accept(stream)).await {
                        Ok(Ok(tls_stream)) => srv.serve_h2_conn(tls_stream, peer).await,
                        Ok(Err(e)) => {
                            debug!(remote = %peer, error = %e, "grpc TLS handshake failed")
                        }
                        Err(_) => debug!(remote = %peer, "grpc TLS handshake timed out"),
                    }
                } else {
                    srv.serve_h2_conn(stream, peer).await;
                }
            });
        }
        Ok(())
    }

    /// Gracefully stops accepting new RPCs and waits up to `grace` for active
    /// RPCs/streams to drain. If `grace` elapses, forces active streams to
    /// terminate and persists [`ShutdownError::DeadlineExceeded`] for all
    /// callers.
    pub async fn shutdown(&self, grace: Duration) -> Result<(), ShutdownError> {
        if !self.shutdown_started.swap(true, Ordering::SeqCst) {
            self.draining.store(true, Ordering::SeqCst);
            let _ = self.stop_accept_tx.send(());

            let drain_ok = if self.active_rpcs.load(Ordering::SeqCst) == 0 {
                true
            } else {
                timeout(grace, async {
                    while self.active_rpcs.load(Ordering::SeqCst) > 0 {
                        self.drain_notify.notified().await;
                    }
                })
                .await
                .is_ok()
            };

            if !drain_ok && self.active_rpcs.load(Ordering::SeqCst) > 0 {
                warn!("gRPC graceful shutdown timed out; forcing stop");
                *self.shutdown_err.lock().expect("shutdown_err") =
                    Some(ShutdownError::DeadlineExceeded);
                let _ = self.force_stop_tx.send(());
                let _ = timeout(Duration::from_secs(2), async {
                    while self.active_rpcs.load(Ordering::SeqCst) > 0 {
                        self.drain_notify.notified().await;
                    }
                })
                .await;
            }
            self.shutdown_done.store(true, Ordering::SeqCst);
            self.shutdown_done_notify.notify_waiters();
        } else {
            while !self.shutdown_done.load(Ordering::SeqCst) {
                self.shutdown_done_notify.notified().await;
            }
        }

        match self.shutdown_err.lock().expect("shutdown_err").clone() {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    async fn serve_h2_conn<IO>(self: &Arc<Self>, io: IO, peer: SocketAddr)
    where
        IO: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let mut builder = h2::server::Builder::new();
        builder
            .max_concurrent_streams(MAX_CONCURRENT_STREAMS)
            .max_header_list_size(MAX_HEADER_LIST_BYTES);

        let Ok(mut conn) = builder.handshake(io).await else {
            return;
        };

        let mut stop_rx = self.stop_accept_tx.subscribe();
        let mut force_rx = self.force_stop_tx.subscribe();
        let mut goaway_sent = false;

        loop {
            let next = tokio::select! {
                _ = force_rx.recv() => {
                    conn.abrupt_shutdown(h2::Reason::NO_ERROR);
                    return;
                }
                _ = stop_rx.recv(), if !goaway_sent => {
                    goaway_sent = true;
                    conn.graceful_shutdown();
                    continue;
                }
                item = conn.accept() => item,
            };

            let Some(stream_res) = next else {
                break;
            };
            let Ok((req, respond)) = stream_res else {
                break;
            };
            let srv = Arc::clone(self);
            srv.active_rpcs.fetch_add(1, Ordering::SeqCst);
            tokio::spawn(async move {
                let _guard = RpcGuard {
                    srv: Arc::clone(&srv),
                };
                srv.handle_h2_request(req, respond, peer).await;
            });
        }
    }

    async fn handle_h2_request(
        self: &Arc<Self>,
        req: Request<RecvStream>,
        mut respond: SendResponse<Bytes>,
        peer: SocketAddr,
    ) {
        let full_method = req.uri().path().to_string();
        let headers = req.headers().clone();
        let rpc_timeout = headers
            .get("grpc-timeout")
            .and_then(|v| v.to_str().ok())
            .and_then(parse_grpc_timeout);
        let remote_ip = host_only(&peer.to_string()).to_string();

        // Catch any panic inside auth or handlers without exposing panic values.
        let srv = Arc::clone(self);
        let body = req.into_body();
        let method_for_log = full_method.clone();
        let panic_res = CatchUnwind(Box::pin(async move {
            if full_method == EVENTS_SUBSCRIBE {
                srv.handle_stream_rpc(&full_method, &headers, body, &mut respond, &remote_ip)
                    .await;
            } else {
                srv.handle_unary_rpc(
                    &full_method,
                    &headers,
                    body,
                    &mut respond,
                    &remote_ip,
                    rpc_timeout,
                )
                .await;
            }
        }))
        .await;

        if panic_res.is_err() {
            error!(full_method = %method_for_log, "grpc handler panic");
        }
    }

    async fn handle_unary_rpc(
        self: &Arc<Self>,
        full_method: &str,
        headers: &HeaderMap,
        body: RecvStream,
        respond: &mut SendResponse<Bytes>,
        remote_ip: &str,
        rpc_timeout: Option<Duration>,
    ) {
        if self.draining.load(Ordering::SeqCst) {
            send_grpc_error(respond, &Status::unavailable("server shutting down"), false);
            return;
        }
        let Some(backend) = self.role_backend() else {
            send_grpc_error(
                respond,
                &Status::failed_precondition("roles-v1 integration backend unavailable"),
                false,
            );
            return;
        };

        // Read bounded gRPC request frame first (so oversized requests fail
        // with ResourceExhausted before backend auth, matching grpc-go).
        let raw_frame = match collect_bounded_grpc_body(body, MAX_RECEIVE_MESSAGE_BYTES).await {
            Ok(b) => b,
            Err(st) => {
                send_grpc_error(respond, &st, true);
                return;
            }
        };

        // Enforce single `noxa-authorization-model: roles-v1` header on every RPC,
        // and always echo `noxa-authorization-model: roles-v1` in response headers.
        if !has_valid_model_header(headers) {
            send_grpc_error(
                respond,
                &Status::failed_precondition(
                    "roles-v1 authorization required; upgrade your integration and send noxa-authorization-model: roles-v1",
                ),
                true,
            );
            return;
        }

        let (identifier, password, is_authenticate, decoded_payload) = if full_method
            == CONTROL_AUTHENTICATE
        {
            let auth_req: AuthenticateRequest =
                match decode_grpc_frame(&raw_frame, MAX_RECEIVE_MESSAGE_BYTES) {
                    Ok(r) => r,
                    Err(st) => {
                        send_grpc_error(respond, &st, true);
                        return;
                    }
                };
            (auth_req.username, auth_req.password, true, Vec::new())
        } else if is_known_role_unary_method(full_method) {
            let (u, p) = match self.extract_basic_credentials(headers) {
                Ok(creds) => creds,
                Err(st) => {
                    send_grpc_error(respond, &st, true);
                    return;
                }
            };
            let msg_bytes = match extract_raw_grpc_payload(&raw_frame, MAX_RECEIVE_MESSAGE_BYTES) {
                Ok(b) => b,
                Err(st) => {
                    send_grpc_error(respond, &st, true);
                    return;
                }
            };
            (u, p, false, msg_bytes)
        } else {
            send_grpc_error(
                respond,
                &Status::failed_precondition("RPC unavailable with roles-v1 authorization"),
                true,
            );
            return;
        };

        let principal = match self
            .authenticate_role_integration(backend, &identifier, &password, remote_ip)
            .await
        {
            Ok(p) => p,
            Err(st) => {
                send_grpc_error(respond, &st, true);
                return;
            }
        };

        if is_authenticate {
            let resp = AuthenticateResponse {
                success: true,
                user_id: principal.unique_id().to_string(),
                ..Default::default()
            };
            send_grpc_unary_ok(respond, &resp.encode_to_vec()).await;
            return;
        }

        if !method_allowed_by_scope(&principal, full_method) {
            send_grpc_error(
                respond,
                &Status::permission_denied("RPC outside this integration's scopes"),
                true,
            );
            return;
        }

        match dispatch_control_unary(
            full_method,
            &decoded_payload,
            &principal,
            backend,
            rpc_timeout,
        )
        .await
        {
            Ok(resp_bytes) => send_grpc_unary_ok(respond, &resp_bytes).await,
            Err(st) => send_grpc_error(respond, &st, true),
        }
    }

    async fn handle_stream_rpc(
        self: &Arc<Self>,
        full_method: &str,
        headers: &HeaderMap,
        body: RecvStream,
        respond: &mut SendResponse<Bytes>,
        remote_ip: &str,
    ) {
        if self.draining.load(Ordering::SeqCst) {
            send_grpc_error(respond, &Status::unavailable("server shutting down"), false);
            return;
        }
        let Some(backend) = self.role_backend() else {
            send_grpc_error(
                respond,
                &Status::failed_precondition("roles-v1 integration backend unavailable"),
                false,
            );
            return;
        };
        if backend.role_events().is_none() {
            send_grpc_error(
                respond,
                &Status::failed_precondition("role-aware event streaming is unavailable"),
                false,
            );
            return;
        }
        let raw_frame = match collect_bounded_grpc_body(body, MAX_RECEIVE_MESSAGE_BYTES).await {
            Ok(b) => b,
            Err(st) => {
                send_grpc_error(respond, &st, true);
                return;
            }
        };
        if !has_valid_model_header(headers) {
            send_grpc_error(
                respond,
                &Status::failed_precondition(
                    "roles-v1 authorization required; send noxa-authorization-model: roles-v1",
                ),
                true,
            );
            return;
        }
        let (identifier, password) = match self.extract_basic_credentials(headers) {
            Ok(c) => c,
            Err(st) => {
                send_grpc_error(respond, &st, true);
                return;
            }
        };
        let principal = match self
            .authenticate_role_integration(backend, &identifier, &password, remote_ip)
            .await
        {
            Ok(p) => p,
            Err(st) => {
                send_grpc_error(respond, &st, true);
                return;
            }
        };
        if !method_allowed_by_scope(&principal, full_method) {
            send_grpc_error(
                respond,
                &Status::permission_denied("RPC outside this integration's scopes"),
                true,
            );
            return;
        }
        let req: SubscribeEventsRequest =
            match decode_grpc_frame(&raw_frame, MAX_RECEIVE_MESSAGE_BYTES) {
                Ok(r) => r,
                Err(st) => {
                    send_grpc_error(respond, &st, true);
                    return;
                }
            };
        let Some(bus) = self.bus.as_ref() else {
            send_grpc_error(
                respond,
                &Status::unavailable("role event stream unavailable"),
                true,
            );
            return;
        };

        let account = principal.unique_id().to_string();
        if !self.reserve_role_stream(&account) {
            send_grpc_error(
                respond,
                &Status::resource_exhausted(
                    "role event subscription limit reached for this account",
                ),
                true,
            );
            return;
        }
        struct AccountGuard<'a> {
            srv: &'a Server,
            account: String,
        }
        impl Drop for AccountGuard<'_> {
            fn drop(&mut self) {
                self.srv.release_role_stream(&self.account);
            }
        }
        let _acct_guard = AccountGuard { srv: self, account };

        let Ok(_slot_permit) = self.role_stream_slots.clone().try_acquire_owned() else {
            send_grpc_error(
                respond,
                &Status::resource_exhausted("role event subscription limit reached"),
                true,
            );
            return;
        };

        // Validate event_types before sending 200 OK headers so invalid filter
        // requests return clean immediate status trailers without reading snapshots.
        if let Err(st) = crate::events::role_event_types(&req) {
            send_grpc_error(respond, &st, true);
            return;
        }

        let response = build_grpc_headers(true);
        let Ok(send_stream) = respond.send_response(response, false) else {
            return;
        };
        let shared_stream = Arc::new(tokio::sync::Mutex::new(send_stream));
        let force_rx = self.force_stop_tx.subscribe();
        let end_status = subscribe_role_events(
            &req,
            &principal,
            backend,
            bus,
            Arc::clone(&shared_stream),
            self.stream_lifetime(),
            force_rx,
        )
        .await;

        let trailers = build_grpc_trailers(&end_status);
        let _ = shared_stream.lock().await.send_trailers(trailers);
    }

    pub fn extract_basic_credentials(
        &self,
        headers: &HeaderMap,
    ) -> Result<(String, String), Status> {
        let mut iter = headers.get_all("authorization").iter();
        let Some(first) = iter.next() else {
            self.record_auth_failure("malformed_metadata");
            return Err(Status::unauthenticated("missing authorization metadata"));
        };
        if iter.next().is_some() {
            self.record_auth_failure("malformed_metadata");
            return Err(Status::unauthenticated(
                "exactly one authorization value is required",
            ));
        }
        let Ok(val) = first.to_str() else {
            self.record_auth_failure("malformed_metadata");
            return Err(Status::unauthenticated("malformed Basic credential"));
        };
        parse_basic(val).map_err(|msg| {
            self.record_auth_failure("malformed_metadata");
            Status::unauthenticated(msg)
        })
    }

    /// Authenticates one integration RPC call with per-principal + shared
    /// [`account_password_scope`] rate limiting (matching Go's
    /// `authenticateRoleIntegration`).
    pub async fn authenticate_role_integration(
        &self,
        backend: &Arc<dyn QueryBackend>,
        identifier: &str,
        password: &str,
        remote_ip: &str,
    ) -> Result<IntegrationPrincipal, Status> {
        let Some(limiter) = &self.limiter else {
            return Err(Status::unavailable("integration authorization unavailable"));
        };
        let scope = login_failure_scope("grpc", identifier);
        let account_scope = account_password_scope(identifier);
        let Some(attempt) = limiter.reserve_login_attempt(&[&scope, &account_scope]) else {
            self.record_auth_failure("locked_out");
            return Err(Status::resource_exhausted(
                "too many authentication attempts; retry later",
            ));
        };

        let res = timeout(
            Duration::from_secs(10),
            backend.authenticate_integration(identifier, password, remote_ip),
        )
        .await;

        match res {
            Ok(Ok(p)) => {
                attempt.succeed(&[&scope, &account_scope]);
                Ok(p)
            }
            Ok(Err(BackendError::IntegrationDenied)) => {
                attempt.fail();
                self.record_auth_failure("invalid_credentials");
                Err(role_status(BackendError::IntegrationDenied))
            }
            Ok(Err(err)) => {
                attempt.cancel();
                Err(role_status(err))
            }
            Err(_) => {
                attempt.cancel();
                Err(Status::deadline_exceeded("context deadline exceeded"))
            }
        }
    }
}

struct RpcGuard {
    srv: Arc<Server>,
}

impl Drop for RpcGuard {
    fn drop(&mut self) {
        if self.srv.active_rpcs.fetch_sub(1, Ordering::SeqCst) == 1 {
            self.srv.drain_notify.notify_waiters();
        }
    }
}

struct CatchUnwind<F>(Pin<Box<F>>);

impl<F: Future> Future for CatchUnwind<F> {
    type Output = Result<F::Output, Box<dyn std::any::Any + Send>>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        match catch_unwind(AssertUnwindSafe(|| self.0.as_mut().poll(cx))) {
            Ok(Poll::Ready(val)) => Poll::Ready(Ok(val)),
            Ok(Poll::Pending) => Poll::Pending,
            Err(payload) => Poll::Ready(Err(payload)),
        }
    }
}

fn has_valid_model_header(headers: &HeaderMap) -> bool {
    let mut values = headers.get_all(MODEL_HEADER).iter();
    let Some(first) = values.next() else {
        return false;
    };
    if values.next().is_some() {
        return false;
    }
    first.to_str().ok() == Some(AUTHORIZATION_MODEL_ROLES_V1)
}

fn is_known_role_unary_method(full_method: &str) -> bool {
    matches!(
        full_method,
        CONTROL_LIST_CHANNELS
            | CONTROL_CHANGE_ROLES
            | CONTROL_CHANGE_CHANNEL
            | CONTROL_SET_MEMBER_VOICE
            | CONTROL_MOVE_MEMBER
            | CONTROL_DISCONNECT_MEMBER
            | CONTROL_KICK_MEMBER
            | CONTROL_BAN_MEMBER
            | CONTROL_GET_SERVER_INFO
            | CONTROL_GET_CLIENT_INFO
            | CONTROL_GET_SERVER_CONFIG
            | CONTROL_GET_MEDIA_LIMITS
            | CONTROL_SET_MEDIA_LIMITS
            | CONTROL_LIST_BANS
            | CONTROL_LIST_DEVICES
            | CONTROL_REVOKE_DEVICE
            | CONTROL_RESET_DEVICES
            | CONTROL_GET_ROLE_STATE
            | CONTROL_LIST_ROLE_MEMBERS
            | CONTROL_CHECK_ACCESS
            | CONTROL_GET_CHANNEL_OPTIONS
            | CONTROL_LIST_CLIENTS
            | CONTROL_GET_CHANNEL_INFO
            | CONTROL_LIST_AUDIT_LOG
            | CONTROL_LIST_COMPLAINTS
            | CONTROL_CLEAR_COMPLAINTS
            | CONTROL_GET_SERVER_RULES
            | CONTROL_SET_SERVER_CONFIG
            | CONTROL_GET_CHAT_FILTERS
            | CONTROL_SET_CHAT_FILTERS
            | CONTROL_SET_SERVER_TEXT
            | CONTROL_LIST_CUSTOM_METADATA
            | CONTROL_CHANGE_CUSTOM_METADATA
            | CONTROL_BULK_DELETE_MESSAGES
            | CONTROL_GET_INTEGRATION_SCOPES
            | CONTROL_SET_INTEGRATION_SCOPES
    )
}

fn build_grpc_headers(include_model: bool) -> Response<()> {
    let mut builder = Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "application/grpc");
    if include_model {
        builder = builder.header(MODEL_HEADER, AUTHORIZATION_MODEL_ROLES_V1);
    }
    builder.body(()).expect("valid grpc headers")
}

fn build_grpc_trailers(status: &Status) -> HeaderMap {
    let mut trailers = HeaderMap::new();
    trailers.insert(
        HeaderName::from_static("grpc-status"),
        HeaderValue::from_str(&status.code.as_u8().to_string()).expect("ascii digit"),
    );
    if !status.message.is_empty() {
        let encoded = percent_encode_grpc_message(&status.message);
        if let Ok(val) = HeaderValue::from_str(&encoded) {
            trailers.insert(HeaderName::from_static("grpc-message"), val);
        }
    }
    trailers
}

fn send_grpc_error(respond: &mut SendResponse<Bytes>, status: &Status, include_model: bool) {
    let mut resp = build_grpc_headers(include_model);
    let trailers = build_grpc_trailers(status);
    // Trailers-only HTTP/2 response (standard gRPC fast error path).
    for (k, v) in trailers {
        if let Some(name) = k {
            resp.headers_mut().insert(name, v);
        }
    }
    let _ = respond.send_response(resp, true);
}

async fn send_grpc_unary_ok(respond: &mut SendResponse<Bytes>, msg_bytes: &[u8]) {
    let header = build_grpc_headers(true);
    let Ok(mut send_stream) = respond.send_response(header, false) else {
        return;
    };
    let len_u32 = match u32::try_from(msg_bytes.len()) {
        Ok(n) => n,
        Err(_) => {
            let _ = send_stream.send_trailers(build_grpc_trailers(&Status::resource_exhausted(
                "protected response exceeds limit",
            )));
            return;
        }
    };
    let mut frame = BytesMut::with_capacity(GRPC_FRAME_HEADER_LEN + msg_bytes.len());
    frame.extend_from_slice(&[0u8]);
    frame.extend_from_slice(&len_u32.to_be_bytes());
    frame.extend_from_slice(msg_bytes);
    let mut data = frame.freeze();

    let send_ok = timeout(Duration::from_secs(10), async {
        while !data.is_empty() {
            send_stream.reserve_capacity(data.len());
            let cap = std::future::poll_fn(|cx| send_stream.poll_capacity(cx)).await;
            match cap {
                Some(Ok(n)) if n > 0 => {
                    let chunk = data.split_to(n.min(data.len()));
                    if send_stream.send_data(chunk, false).is_err() {
                        return false;
                    }
                }
                _ => return false,
            }
        }
        true
    })
    .await;

    if matches!(send_ok, Ok(true)) {
        let _ = send_stream.send_trailers(build_grpc_trailers(&Status::ok()));
    } else {
        send_stream.send_reset(h2::Reason::CANCEL);
    }
}

async fn collect_bounded_grpc_body(
    mut body: RecvStream,
    max_msg_bytes: usize,
) -> Result<Bytes, Status> {
    let limit = max_msg_bytes + GRPC_FRAME_HEADER_LEN;
    let mut out = BytesMut::new();
    while let Some(chunk_res) = body.data().await {
        let chunk = chunk_res.map_err(|e| Status::canceled(format!("stream read error: {e}")))?;
        let _ = body.flow_control().release_capacity(chunk.len());
        if out.len() + chunk.len() > limit {
            return Err(Status::resource_exhausted(format!(
                "grpc: received message larger than max ({} vs. {max_msg_bytes})",
                out.len() + chunk.len()
            )));
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out.freeze())
}

fn extract_raw_grpc_payload(raw: &[u8], max_bytes: usize) -> Result<Vec<u8>, Status> {
    if raw.len() < GRPC_FRAME_HEADER_LEN {
        return Err(Status::invalid_argument("truncated grpc frame"));
    }
    if raw[0] > 1 {
        return Err(Status::invalid_argument(
            "invalid grpc message compression flag",
        ));
    }
    if raw[0] == 1 {
        return Err(Status::unimplemented("grpc compression is not supported"));
    }
    let declared = u32::from_be_bytes([raw[1], raw[2], raw[3], raw[4]]) as usize;
    if declared > max_bytes {
        return Err(Status::resource_exhausted(format!(
            "grpc: received message larger than max ({declared} vs. {max_bytes})"
        )));
    }
    let payload = &raw[GRPC_FRAME_HEADER_LEN..];
    if payload.len() != declared {
        return Err(Status::invalid_argument("truncated or trailing grpc frame"));
    }
    Ok(payload.to_vec())
}

/// Helper for tests and clients: executes one unary HTTP/2 gRPC call over an
/// existing [`h2::client::SendRequest`], returning `(response_headers,
/// response_payload_bytes, status)`.
pub async fn call_grpc_unary<Req: prost::Message>(
    client: &mut h2::client::SendRequest<Bytes>,
    full_method: &str,
    extra_headers: &[(&str, &str)],
    req_msg: &Req,
) -> io::Result<(HeaderMap, Vec<u8>, Status)> {
    let frame = encode_grpc_frame(req_msg, MAX_RECEIVE_MESSAGE_BYTES)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))?;
    let mut builder = Request::builder()
        .method("POST")
        .uri(format!("http://127.0.0.1{full_method}"))
        .header("content-type", "application/grpc")
        .header("te", "trailers");
    for &(k, v) in extra_headers {
        builder = builder.header(k, v);
    }
    let request = builder.body(()).expect("valid request");
    let (response_fut, mut send_stream) = client
        .send_request(request, false)
        .map_err(|e| io::Error::other(e.to_string()))?;
    send_stream
        .send_data(frame, true)
        .map_err(|e| io::Error::other(e.to_string()))?;

    let response = response_fut
        .await
        .map_err(|e| io::Error::other(e.to_string()))?;
    let resp_headers = response.headers().clone();
    let mut body = response.into_body();
    let mut raw = BytesMut::new();
    while let Some(chunk) = body.data().await {
        let c = chunk.map_err(|e| io::Error::other(e.to_string()))?;
        let _ = body.flow_control().release_capacity(c.len());
        raw.extend_from_slice(&c);
    }
    let trailers = body
        .trailers()
        .await
        .map_err(|e| io::Error::other(e.to_string()))?;
    let status = parse_status_from_headers(&resp_headers, trailers.as_ref());
    let payload = if status.code == Code::Ok && raw.len() >= GRPC_FRAME_HEADER_LEN {
        let len = u32::from_be_bytes([raw[1], raw[2], raw[3], raw[4]]) as usize;
        raw[GRPC_FRAME_HEADER_LEN..(GRPC_FRAME_HEADER_LEN + len).min(raw.len())].to_vec()
    } else {
        Vec::new()
    };
    Ok((resp_headers, payload, status))
}

/// Parses gRPC status code & message from HTTP/2 trailers (or trailers-only headers).
pub fn parse_status_from_headers(headers: &HeaderMap, trailers: Option<&HeaderMap>) -> Status {
    let source = trailers
        .filter(|t| t.contains_key("grpc-status"))
        .unwrap_or(headers);
    let code = source
        .get("grpc-status")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<u8>().ok())
        .map(Code::from_u8)
        .unwrap_or(Code::Unknown);
    let message = source
        .get("grpc-message")
        .and_then(|v| v.to_str().ok())
        .map(crate::status::percent_decode_grpc_message)
        .unwrap_or_default();
    Status::new(code, message)
}
