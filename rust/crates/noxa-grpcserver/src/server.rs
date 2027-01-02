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
use h2::server::SendResponse;
use h2::{RecvStream, SendStream};
use http::{HeaderMap, HeaderName, HeaderValue, Request, Response, StatusCode};
use noxa_auth::{
    IntegrationPrincipal, LoginAttempt, account_password_scope, host_only, login_failure_scope,
};
use noxa_eventbus::Bus;
use noxa_netproto::AUTHORIZATION_MODEL_ROLES_V1;
use noxa_query::{BackendError, QueryBackend};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpListener;
use tokio::sync::{Notify, Semaphore, watch};
use tokio::time::{Instant, timeout};
use tokio_rustls::TlsAcceptor;
use tracing::{debug, error, info, warn};

use crate::control::{MAX_PROTECTED_GRPC_RESPONSE_BYTES, dispatch_control_unary};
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
pub const DEFAULT_BODY_READ_TIMEOUT: Duration = Duration::from_secs(10);
pub const DEFAULT_ROLE_STREAM_SLOTS: usize = 64;
pub const MAX_ROLE_STREAMS_PER_ACCOUNT: usize = 8;

/// A silent connection is asked for a sign of life this often.
const KEEPALIVE_TIME: Duration = Duration::from_secs(2 * 60);
/// How long the answer may take before the connection counts as dead.
const KEEPALIVE_TIMEOUT: Duration = Duration::from_secs(20);

pub const MODEL_HEADER: &str = "noxa-authorization-model";

/// Ends when the peer leaves a ping unanswered. Without this a client whose
/// machine vanished would keep its event stream slot for the whole lifetime.
async fn peer_gone(mut ping_pong: h2::PingPong, every: Duration, answer_within: Duration) {
    loop {
        tokio::time::sleep(every).await;
        let ping = ping_pong.ping(h2::Ping::opaque());
        if !matches!(timeout(answer_within, ping).await, Ok(Ok(_))) {
            return;
        }
    }
}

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

/// Validates that `addr` is loopback-only (`localhost`, `127.0.0.0/8`, `::1`,
/// or IPv4-mapped loopback `::ffff:127.0.0.0/8`), matching Go's
/// `validateLoopbackAddr`.
pub fn validate_loopback_addr(addr: &str) -> Result<(), String> {
    let (host, port_str) = split_host_port(addr)
        .ok_or_else(|| format!("invalid grpc address {addr:?}: missing host or port"))?;
    if port_str.is_empty()
        || !port_str.bytes().all(|b| b.is_ascii_digit())
        || port_str.parse::<u16>().is_err()
    {
        return Err(format!("invalid grpc address {addr:?}: invalid port"));
    }
    if host.eq_ignore_ascii_case("localhost") {
        return Ok(());
    }
    let ip: IpAddr = host.parse().map_err(|_| {
        format!("grpc address {addr:?} must be loopback-only because the listener is plaintext")
    })?;
    let is_loopback = match ip {
        IpAddr::V4(v4) => v4.is_loopback(),
        IpAddr::V6(v6) => {
            v6.is_loopback() || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback())
        }
    };
    if !is_loopback {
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
    let bytes = header.as_bytes();
    if bytes.len() <= PREFIX.len() || !bytes[..PREFIX.len()].eq_ignore_ascii_case(PREFIX.as_bytes())
    {
        return Err("authorization must be Basic".into());
    }
    let raw = BASE64_STANDARD
        .decode(&bytes[PREFIX.len()..])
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
    pub body_read_timeout: Duration,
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
            body_read_timeout: DEFAULT_BODY_READ_TIMEOUT,
            max_role_streams: DEFAULT_ROLE_STREAM_SLOTS,
            max_role_streams_per_account: MAX_ROLE_STREAMS_PER_ACCOUNT,
            allow_non_loopback: false,
        }
    }
}

pub(crate) async fn wait_flag(rx: &mut watch::Receiver<bool>) {
    let _ = rx.wait_for(|&v| v).await;
}

pub(crate) fn remaining_budget(
    deadline: Option<Instant>,
    cap: Duration,
) -> Result<Duration, Status> {
    match deadline {
        None => Ok(cap),
        Some(dl) => {
            let now = Instant::now();
            if now >= dl {
                Err(Status::deadline_exceeded("context deadline exceeded"))
            } else {
                Ok((dl - now).min(cap))
            }
        }
    }
}

enum ResponderState {
    Pending(SendResponse<Bytes>),
    Streaming(Arc<tokio::sync::Mutex<SendStream<Bytes>>>),
    Done,
}

/// Shared HTTP/2 response handle owned outside the panic recovery boundary so
/// panics return `INTERNAL` (`grpc-status: 13`) and protected reads can stream
/// their response inside the backend's policy lease callback.
#[derive(Clone)]
pub struct RpcResponder {
    inner: Arc<tokio::sync::Mutex<ResponderState>>,
    deadline: Option<Instant>,
    force_stop_rx: watch::Receiver<bool>,
}

impl RpcResponder {
    pub(crate) fn new(
        respond: SendResponse<Bytes>,
        deadline: Option<Instant>,
        force_stop_rx: watch::Receiver<bool>,
    ) -> Self {
        Self {
            inner: Arc::new(tokio::sync::Mutex::new(ResponderState::Pending(respond))),
            deadline,
            force_stop_rx,
        }
    }

    pub(crate) async fn is_done(&self) -> bool {
        matches!(*self.inner.lock().await, ResponderState::Done)
    }

    pub(crate) async fn send_error_if_pending(&self, status: &Status, include_model: bool) {
        let mut guard = self.inner.lock().await;
        if !matches!(*guard, ResponderState::Pending(_)) {
            return;
        }
        if let ResponderState::Pending(mut respond) =
            std::mem::replace(&mut *guard, ResponderState::Done)
        {
            send_grpc_error(&mut respond, status, include_model);
        }
    }

    pub(crate) async fn send_internal_panic_error(&self) {
        let state = {
            let mut guard = self.inner.lock().await;
            std::mem::replace(&mut *guard, ResponderState::Done)
        };
        let st = Status::internal("internal error");
        match state {
            ResponderState::Pending(mut respond) => {
                send_grpc_error(&mut respond, &st, true);
            }
            ResponderState::Streaming(shared) => {
                let _ = shared.lock().await.send_trailers(build_grpc_trailers(&st));
            }
            ResponderState::Done => {}
        }
    }

    pub(crate) async fn start_stream(
        &self,
        include_model: bool,
    ) -> Option<Arc<tokio::sync::Mutex<SendStream<Bytes>>>> {
        let mut guard = self.inner.lock().await;
        let ResponderState::Pending(mut respond) =
            std::mem::replace(&mut *guard, ResponderState::Done)
        else {
            return None;
        };
        let response = build_grpc_headers(include_model);
        let Ok(send_stream) = respond.send_response(response, false) else {
            return None;
        };
        let shared = Arc::new(tokio::sync::Mutex::new(send_stream));
        *guard = ResponderState::Streaming(Arc::clone(&shared));
        Some(shared)
    }

    pub(crate) async fn finish_stream(&self, status: &Status) {
        let state = {
            let mut guard = self.inner.lock().await;
            std::mem::replace(&mut *guard, ResponderState::Done)
        };
        if let ResponderState::Streaming(shared) = state {
            let _ = shared
                .lock()
                .await
                .send_trailers(build_grpc_trailers(status));
        }
    }

    /// Encodes and writes one unary protobuf response onto the HTTP/2 stream,
    /// respecting `MAX_PROTECTED_GRPC_RESPONSE_BYTES`, HTTP/2 flow control,
    /// request deadline, and forced shutdown. Designed to run inside a
    /// protected `DeliverFn` callback so the backend policy lease is held
    /// through transport delivery.
    pub async fn deliver_proto<M: prost::Message>(&self, msg: &M) -> Result<(), BackendError> {
        if msg.encoded_len() > MAX_PROTECTED_GRPC_RESPONSE_BYTES {
            return Err(BackendError::ResponseTooLarge);
        }
        if *self.force_stop_rx.borrow() {
            return Err(BackendError::Canceled);
        }
        let write_dur = remaining_budget(self.deadline, Duration::from_secs(10))
            .map_err(|_| BackendError::DeadlineExceeded)?;
        let frame = encode_grpc_frame(msg, MAX_PROTECTED_GRPC_RESPONSE_BYTES)
            .map_err(|_| BackendError::ResponseTooLarge)?;
        self.deliver_frame(frame, write_dur).await
    }

    async fn deliver_frame(
        &self,
        mut data: Bytes,
        write_dur: Duration,
    ) -> Result<(), BackendError> {
        let Some(shared) = self.start_stream(true).await else {
            return Err(BackendError::Canceled);
        };
        let mut force_rx = self.force_stop_rx.clone();
        let write_result = tokio::select! {
            biased;
            _ = wait_flag(&mut force_rx) => Err(BackendError::Canceled),
            res = timeout(write_dur, async {
                let mut send_stream = shared.lock().await;
                while !data.is_empty() {
                    send_stream.reserve_capacity(data.len());
                    let cap = std::future::poll_fn(|cx| send_stream.poll_capacity(cx)).await;
                    match cap {
                        Some(Ok(n)) if n > 0 => {
                            let chunk = data.split_to(n.min(data.len()));
                            send_stream
                                .send_data(chunk, false)
                                .map_err(|_| BackendError::Canceled)?;
                        }
                        _ => return Err(BackendError::Canceled),
                    }
                }
                Ok(())
            }) => match res {
                Ok(Ok(())) => Ok(()),
                Ok(Err(e)) => Err(e),
                Err(_) => Err(BackendError::DeadlineExceeded),
            }
        };

        let state = {
            let mut guard = self.inner.lock().await;
            std::mem::replace(&mut *guard, ResponderState::Done)
        };
        match (write_result, state) {
            (Ok(()), ResponderState::Streaming(s)) => {
                let _ = s
                    .lock()
                    .await
                    .send_trailers(build_grpc_trailers(&Status::ok()));
                Ok(())
            }
            (Err(err), ResponderState::Streaming(s)) => {
                s.lock().await.send_reset(h2::Reason::CANCEL);
                Err(err)
            }
            (Ok(()), _) => Ok(()),
            (Err(err), _) => Err(err),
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

    stop_accept_tx: watch::Sender<bool>,
    force_stop_tx: watch::Sender<bool>,
    shutdown_started: AtomicBool,
    shutdown_done_tx: watch::Sender<bool>,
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
        let (stop_accept_tx, _) = watch::channel(false);
        let (force_stop_tx, _) = watch::channel(false);
        let (shutdown_done_tx, _) = watch::channel(false);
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
            shutdown_done_tx,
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

    pub fn body_read_timeout(&self) -> Duration {
        if self.opts.body_read_timeout.is_zero() {
            DEFAULT_BODY_READ_TIMEOUT
        } else {
            self.opts.body_read_timeout
        }
    }

    fn is_shutdown_done(&self) -> bool {
        *self.shutdown_done_tx.borrow()
    }

    async fn wait_rpcs_zero(&self) {
        loop {
            let notified = self.drain_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.active_rpcs.load(Ordering::SeqCst) == 0 {
                return;
            }
            notified.await;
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
        if self.is_shutdown_done() {
            return match self.shutdown_err.lock().expect("shutdown_err").clone() {
                Some(e) => Err(e),
                None => Ok(()),
            };
        }
        // Plaintext HTTP/2 (h2c) carries Basic credentials and is restricted to
        // loopback addresses regardless of `allow_non_loopback` (which applies
        // only to TLS listeners).
        validate_loopback_addr(&self.opts.addr).map_err(ShutdownError::InvalidAddr)?;
        let listener = TcpListener::bind(&self.opts.addr)
            .await
            .map_err(|e| ShutdownError::Io(format!("grpc listen on {}: {e}", self.opts.addr)))?;
        info!(addr = %self.opts.addr, "gRPC listener started");
        self.serve_listener(listener).await
    }

    /// Serves plaintext HTTP/2 (h2c) gRPC connections on an already-bound
    /// [`TcpListener`]. Rejects non-loopback listeners to avoid exposing Basic
    /// credentials over plaintext networks.
    pub async fn serve_listener(
        self: &Arc<Self>,
        listener: TcpListener,
    ) -> Result<(), ShutdownError> {
        let local = listener
            .local_addr()
            .map_err(|e| ShutdownError::Io(format!("grpc local addr: {e}")))?;
        let is_loopback = match local.ip() {
            IpAddr::V4(v4) => v4.is_loopback(),
            IpAddr::V6(v6) => {
                v6.is_loopback() || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback())
            }
        };
        if !is_loopback {
            return Err(ShutdownError::InvalidAddr(format!(
                "grpc plaintext listener must bind loopback, got {local}"
            )));
        }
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
        if self.is_shutdown_done() {
            return match self.shutdown_err.lock().expect("shutdown_err").clone() {
                Some(e) => Err(e),
                None => Ok(()),
            };
        }
        let mut stop_rx = self.stop_accept_tx.subscribe();
        loop {
            let accept_res = tokio::select! {
                biased;
                _ = wait_flag(&mut stop_rx) => break,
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
                    let mut force_rx = srv.force_stop_tx.subscribe();
                    let hs = tokio::select! {
                        biased;
                        _ = wait_flag(&mut force_rx) => return,
                        res = timeout(Duration::from_secs(15), acceptor.accept(stream)) => res,
                    };
                    match hs {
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
    ///
    /// The shutdown coordinator runs in a dedicated owned task so dropping the
    /// first caller's future mid-drain never strands subsequent `shutdown()`
    /// callers.
    pub async fn shutdown(self: &Arc<Self>, grace: Duration) -> Result<(), ShutdownError> {
        if !self.shutdown_started.swap(true, Ordering::SeqCst) {
            self.draining.store(true, Ordering::SeqCst);
            self.stop_accept_tx.send_replace(true);
            let this = Arc::clone(self);
            tokio::spawn(async move {
                let drain_ok = timeout(grace, this.wait_rpcs_zero()).await.is_ok();
                if !drain_ok && this.active_rpcs.load(Ordering::SeqCst) > 0 {
                    warn!("gRPC graceful shutdown timed out; forcing stop");
                    *this.shutdown_err.lock().expect("shutdown_err") =
                        Some(ShutdownError::DeadlineExceeded);
                    this.force_stop_tx.send_replace(true);
                    let _ = timeout(Duration::from_secs(2), this.wait_rpcs_zero()).await;
                }
                this.shutdown_done_tx.send_replace(true);
            });
        }
        let mut done_rx = self.shutdown_done_tx.subscribe();
        wait_flag(&mut done_rx).await;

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

        let mut force_rx = self.force_stop_tx.subscribe();
        let Ok(mut conn) = (tokio::select! {
            biased;
            _ = wait_flag(&mut force_rx) => return,
            res = builder.handshake(io) => res,
        }) else {
            return;
        };

        let ping_pong = conn.ping_pong().expect("taken once per connection");
        let mut peer_gone = std::pin::pin!(peer_gone(ping_pong, KEEPALIVE_TIME, KEEPALIVE_TIMEOUT));
        let mut stop_rx = self.stop_accept_tx.subscribe();
        let mut goaway_sent = false;
        if *stop_rx.borrow() {
            goaway_sent = true;
            conn.graceful_shutdown();
        }

        loop {
            let next = tokio::select! {
                biased;
                _ = wait_flag(&mut force_rx) => {
                    conn.abrupt_shutdown(h2::Reason::NO_ERROR);
                    return;
                }
                _ = wait_flag(&mut stop_rx), if !goaway_sent => {
                    goaway_sent = true;
                    conn.graceful_shutdown();
                    continue;
                }
                () = &mut peer_gone => {
                    debug!(remote = %peer, "grpc connection dropped: keepalive ping not answered");
                    return;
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
        respond: SendResponse<Bytes>,
        peer: SocketAddr,
    ) {
        let arrived_at = Instant::now();
        let full_method = req.uri().path().to_string();
        let headers = req.headers().clone();
        let rpc_timeout = headers
            .get("grpc-timeout")
            .and_then(|v| v.to_str().ok())
            .and_then(parse_grpc_timeout);
        let req_deadline = rpc_timeout.map(|d| arrived_at + d);
        let remote_ip = host_only(&peer.to_string()).to_string();

        // Keep responder outside CatchUnwind so any panic still emits
        // gRPC status 13 (`INTERNAL` / "internal error") cleanly.
        let responder = RpcResponder::new(respond, req_deadline, self.force_stop_tx.subscribe());
        let responder_for_task = responder.clone();
        let srv = Arc::clone(self);
        let body = req.into_body();
        let method_for_log = full_method.clone();
        let panic_res = CatchUnwind(Box::pin(async move {
            if full_method == EVENTS_SUBSCRIBE {
                srv.handle_stream_rpc(
                    &full_method,
                    &headers,
                    body,
                    &responder_for_task,
                    &remote_ip,
                    req_deadline,
                )
                .await;
            } else {
                srv.handle_unary_rpc(
                    &full_method,
                    &headers,
                    body,
                    &responder_for_task,
                    &remote_ip,
                    req_deadline,
                )
                .await;
            }
        }))
        .await;

        if panic_res.is_err() {
            error!(full_method = %method_for_log, "grpc handler panic");
            responder.send_internal_panic_error().await;
        }
    }

    async fn handle_unary_rpc(
        self: &Arc<Self>,
        full_method: &str,
        headers: &HeaderMap,
        body: RecvStream,
        responder: &RpcResponder,
        remote_ip: &str,
        req_deadline: Option<Instant>,
    ) {
        if self.draining.load(Ordering::SeqCst) {
            responder
                .send_error_if_pending(&Status::unavailable("server shutting down"), false)
                .await;
            return;
        }
        let Some(backend) = self.role_backend() else {
            responder
                .send_error_if_pending(
                    &Status::failed_precondition("roles-v1 integration backend unavailable"),
                    false,
                )
                .await;
            return;
        };

        // Read bounded gRPC request frame first (so oversized requests fail
        // with ResourceExhausted before backend auth, matching grpc-go),
        // bounded by req_deadline, body_read_timeout, and forced shutdown.
        let raw_frame = match collect_bounded_grpc_body(
            body,
            MAX_RECEIVE_MESSAGE_BYTES,
            req_deadline,
            self.body_read_timeout(),
            self.force_stop_tx.subscribe(),
        )
        .await
        {
            Ok(b) => b,
            Err(st) => {
                responder.send_error_if_pending(&st, true).await;
                return;
            }
        };

        // Enforce single `noxa-authorization-model: roles-v1` header on every RPC,
        // and always echo `noxa-authorization-model: roles-v1` in response headers.
        if !has_valid_model_header(headers) {
            responder
                .send_error_if_pending(
                    &Status::failed_precondition(
                        "roles-v1 authorization required; upgrade your integration and send noxa-authorization-model: roles-v1",
                    ),
                    true,
                )
                .await;
            return;
        }

        let (identifier, password, is_authenticate, decoded_payload) = if full_method
            == CONTROL_AUTHENTICATE
        {
            let auth_req: AuthenticateRequest =
                match decode_grpc_frame(&raw_frame, MAX_RECEIVE_MESSAGE_BYTES) {
                    Ok(r) => r,
                    Err(st) => {
                        responder.send_error_if_pending(&st, true).await;
                        return;
                    }
                };
            (auth_req.username, auth_req.password, true, Vec::new())
        } else if is_known_role_unary_method(full_method) {
            let (u, p) = match self.extract_basic_credentials(headers) {
                Ok(creds) => creds,
                Err(st) => {
                    responder.send_error_if_pending(&st, true).await;
                    return;
                }
            };
            let msg_bytes = match extract_raw_grpc_payload(&raw_frame, MAX_RECEIVE_MESSAGE_BYTES) {
                Ok(b) => b,
                Err(st) => {
                    responder.send_error_if_pending(&st, true).await;
                    return;
                }
            };
            (u, p, false, msg_bytes)
        } else {
            responder
                .send_error_if_pending(
                    &Status::failed_precondition("RPC unavailable with roles-v1 authorization"),
                    true,
                )
                .await;
            return;
        };

        let principal = match self
            .authenticate_role_integration_with_deadline(
                backend,
                &identifier,
                &password,
                remote_ip,
                req_deadline,
            )
            .await
        {
            Ok(p) => p,
            Err(st) => {
                responder.send_error_if_pending(&st, true).await;
                return;
            }
        };

        if is_authenticate {
            let resp = AuthenticateResponse {
                success: true,
                user_id: principal.unique_id().to_string(),
                ..Default::default()
            };
            if let Err(err) = responder.deliver_proto(&resp).await {
                responder
                    .send_error_if_pending(&role_status(err), true)
                    .await;
            }
            return;
        }

        if !method_allowed_by_scope(&principal, full_method) {
            responder
                .send_error_if_pending(
                    &Status::permission_denied("RPC outside this integration's scopes"),
                    true,
                )
                .await;
            return;
        }

        if let Err(st) = dispatch_control_unary(
            full_method,
            &decoded_payload,
            &principal,
            backend,
            req_deadline,
            self.force_stop_tx.subscribe(),
            responder,
        )
        .await
        {
            responder.send_error_if_pending(&st, true).await;
        }
    }

    async fn handle_stream_rpc(
        self: &Arc<Self>,
        full_method: &str,
        headers: &HeaderMap,
        body: RecvStream,
        responder: &RpcResponder,
        remote_ip: &str,
        req_deadline: Option<Instant>,
    ) {
        if self.draining.load(Ordering::SeqCst) {
            responder
                .send_error_if_pending(&Status::unavailable("server shutting down"), false)
                .await;
            return;
        }
        let Some(backend) = self.role_backend() else {
            responder
                .send_error_if_pending(
                    &Status::failed_precondition("roles-v1 integration backend unavailable"),
                    false,
                )
                .await;
            return;
        };
        if backend.role_events().is_none() {
            responder
                .send_error_if_pending(
                    &Status::failed_precondition("role-aware event streaming is unavailable"),
                    false,
                )
                .await;
            return;
        }
        let raw_frame = match collect_bounded_grpc_body(
            body,
            MAX_RECEIVE_MESSAGE_BYTES,
            req_deadline,
            self.body_read_timeout(),
            self.force_stop_tx.subscribe(),
        )
        .await
        {
            Ok(b) => b,
            Err(st) => {
                responder.send_error_if_pending(&st, true).await;
                return;
            }
        };
        if !has_valid_model_header(headers) {
            responder
                .send_error_if_pending(
                    &Status::failed_precondition(
                        "roles-v1 authorization required; send noxa-authorization-model: roles-v1",
                    ),
                    true,
                )
                .await;
            return;
        }
        let (identifier, password) = match self.extract_basic_credentials(headers) {
            Ok(c) => c,
            Err(st) => {
                responder.send_error_if_pending(&st, true).await;
                return;
            }
        };
        let principal = match self
            .authenticate_role_integration_with_deadline(
                backend,
                &identifier,
                &password,
                remote_ip,
                req_deadline,
            )
            .await
        {
            Ok(p) => p,
            Err(st) => {
                responder.send_error_if_pending(&st, true).await;
                return;
            }
        };
        if !method_allowed_by_scope(&principal, full_method) {
            responder
                .send_error_if_pending(
                    &Status::permission_denied("RPC outside this integration's scopes"),
                    true,
                )
                .await;
            return;
        }
        let req: SubscribeEventsRequest =
            match decode_grpc_frame(&raw_frame, MAX_RECEIVE_MESSAGE_BYTES) {
                Ok(r) => r,
                Err(st) => {
                    responder.send_error_if_pending(&st, true).await;
                    return;
                }
            };
        let Some(bus) = self.bus.as_ref() else {
            responder
                .send_error_if_pending(&Status::unavailable("role event stream unavailable"), true)
                .await;
            return;
        };

        let lifetime_deadline = Instant::now() + self.stream_lifetime();
        let effective_deadline = match req_deadline {
            Some(dl) => dl.min(lifetime_deadline),
            None => lifetime_deadline,
        };
        if Instant::now() >= effective_deadline {
            responder
                .send_error_if_pending(
                    &Status::deadline_exceeded("context deadline exceeded"),
                    true,
                )
                .await;
            return;
        }

        let account = principal.unique_id().to_string();
        if !self.reserve_role_stream(&account) {
            responder
                .send_error_if_pending(
                    &Status::resource_exhausted(
                        "role event subscription limit reached for this account",
                    ),
                    true,
                )
                .await;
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
            responder
                .send_error_if_pending(
                    &Status::resource_exhausted("role event subscription limit reached"),
                    true,
                )
                .await;
            return;
        };

        // Validate event_types before sending 200 OK headers so invalid filter
        // requests return clean immediate status trailers without reading snapshots.
        if let Err(st) = crate::events::role_event_types(&req) {
            responder.send_error_if_pending(&st, true).await;
            return;
        }

        let Some(shared_stream) = responder.start_stream(true).await else {
            return;
        };
        let force_rx = self.force_stop_tx.subscribe();
        let end_status = subscribe_role_events(
            &req,
            &principal,
            backend,
            bus,
            Arc::clone(&shared_stream),
            effective_deadline,
            force_rx,
        )
        .await;

        responder.finish_stream(&end_status).await;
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
        self.authenticate_role_integration_with_deadline(
            backend, identifier, password, remote_ip, None,
        )
        .await
    }

    async fn authenticate_role_integration_with_deadline(
        &self,
        backend: &Arc<dyn QueryBackend>,
        identifier: &str,
        password: &str,
        remote_ip: &str,
        req_deadline: Option<Instant>,
    ) -> Result<IntegrationPrincipal, Status> {
        let Some(limiter) = &self.limiter else {
            return Err(Status::unavailable("integration authorization unavailable"));
        };
        let auth_dur = remaining_budget(req_deadline, Duration::from_secs(10))?;
        let mut force_rx = self.force_stop_tx.subscribe();
        if *force_rx.borrow() {
            return Err(Status::unavailable("server shutting down"));
        }

        let scope = login_failure_scope("grpc", identifier);
        let account_scope = account_password_scope(identifier);
        let Some(attempt) = limiter.reserve_login_attempt(&[&scope, &account_scope]) else {
            self.record_auth_failure("locked_out");
            return Err(Status::resource_exhausted(
                "too many authentication attempts; retry later",
            ));
        };

        let res = tokio::select! {
            biased;
            _ = wait_flag(&mut force_rx) => {
                attempt.cancel();
                return Err(Status::unavailable("server shutting down"));
            }
            r = timeout(
                auth_dur,
                backend.authenticate_integration(identifier, password, remote_ip),
            ) => r,
        };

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

async fn collect_bounded_grpc_body(
    mut body: RecvStream,
    max_msg_bytes: usize,
    req_deadline: Option<Instant>,
    body_read_timeout: Duration,
    mut force_stop_rx: watch::Receiver<bool>,
) -> Result<Bytes, Status> {
    if *force_stop_rx.borrow() {
        return Err(Status::unavailable("server shutting down"));
    }
    let read_dur = remaining_budget(req_deadline, body_read_timeout)?;
    let limit = max_msg_bytes + GRPC_FRAME_HEADER_LEN;
    tokio::select! {
        biased;
        _ = wait_flag(&mut force_stop_rx) => Err(Status::unavailable("server shutting down")),
        res = timeout(read_dur, async {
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
        }) => match res {
            Ok(inner) => inner,
            Err(_) => Err(Status::deadline_exceeded("context deadline exceeded")),
        }
    }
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
    let payload = if status.code == Code::Ok {
        if raw.len() < GRPC_FRAME_HEADER_LEN {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "truncated gRPC response frame header",
            ));
        }
        if raw[0] != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unsupported compressed gRPC response frame",
            ));
        }
        let len = u32::from_be_bytes([raw[1], raw[2], raw[3], raw[4]]) as usize;
        if raw.len() != GRPC_FRAME_HEADER_LEN + len {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "gRPC response frame length mismatch: declared {len}, body {}",
                    raw.len() - GRPC_FRAME_HEADER_LEN
                ),
            ));
        }
        raw[GRPC_FRAME_HEADER_LEN..].to_vec()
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

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn keepalive_ends_only_when_the_peer_stops_answering() {
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (client, server) = tokio::join!(
            h2::client::handshake(client_io),
            h2::server::handshake(server_io)
        );
        // Holding the sender keeps the client connection open.
        let (_sender, client_conn) = client.expect("client handshake");
        let mut server_conn = server.expect("server handshake");
        let gone = peer_gone(
            server_conn.ping_pong().expect("first take"),
            Duration::from_millis(10),
            Duration::from_millis(500),
        );
        let driver = tokio::spawn(async move { while server_conn.accept().await.is_some() {} });
        let mut gone = std::pin::pin!(gone);

        let answering = tokio::spawn(client_conn);
        assert!(
            timeout(Duration::from_millis(1500), &mut gone)
                .await
                .is_err(),
            "a peer that answers must stay connected"
        );
        // A stalled client: the connection is alive but nobody answers.
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (client, server) = tokio::join!(
            h2::client::handshake(client_io),
            h2::server::handshake(server_io)
        );
        let _stalled = client.expect("client handshake");
        let mut stalled_conn = server.expect("server handshake");
        let gone = peer_gone(
            stalled_conn.ping_pong().expect("first take"),
            Duration::from_millis(10),
            Duration::from_millis(100),
        );
        let stalled_driver =
            tokio::spawn(async move { while stalled_conn.accept().await.is_some() {} });
        timeout(Duration::from_secs(5), gone)
            .await
            .expect("a silent peer must be dropped");
        for task in [driver, stalled_driver] {
            task.abort();
        }
        answering.abort();
    }
}
