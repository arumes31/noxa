//! Request guardrails, authentication rate limiting, RFC 6455 framing, and
//! HTTP/WebSocket handler for the roles-v1 event stream (port of
//! `internal/eventbus/ws.go`).

use std::collections::{HashMap, HashSet};
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use aws_lc_rs::digest::{SHA1_FOR_LEGACY_USE_ONLY, digest};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use bytes::Bytes;
use http::header::{
    ALLOW, AUTHORIZATION, CACHE_CONTROL, CONNECTION, CONTENT_TYPE, HOST, ORIGIN, REFERRER_POLICY,
    RETRY_AFTER, SEC_WEBSOCKET_ACCEPT, SEC_WEBSOCKET_KEY, SEC_WEBSOCKET_VERSION, UPGRADE,
    WWW_AUTHENTICATE, X_CONTENT_TYPE_OPTIONS,
};
use http::{HeaderMap, HeaderName, HeaderValue, Method, Request, Response, StatusCode};
use http_body_util::Full;
use hyper::body::Incoming;
use hyper_util::rt::TokioIo;
use noxa_auth::{
    LoginFailureLimiter, SCOPE_EVENTS_READ, account_password_scope, login_failure_scope,
    source_address_key,
};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, watch};
use url::Url;

use crate::bus::Bus;
use crate::role_ws::{RoleBackend, RoleBackendError, role_ws_types, serve_role_stream};

/// Bounds a single WebSocket frame write.
pub const WS_WRITE_TIMEOUT: Duration = Duration::from_secs(10);

/// Maximum incoming frame size accepted from an authenticated event-stream peer.
pub const WS_MAX_INCOMING_BYTES: usize = 4 << 10;

pub const MAX_WS_CONNECTIONS: usize = 64;
pub const MAX_WS_AUTH_ATTEMPTS: usize = 20;
pub const WS_AUTH_WINDOW: Duration = Duration::from_secs(60);
pub const MAX_WS_AUTH_BUCKETS: usize = 4096;
pub const MAX_BASIC_HEADER_SIZE: usize = 2048;
pub const MAX_UNIQUE_ID_SIZE: usize = 128;
pub const MAX_PASSWORD_SIZE: usize = 1024;
pub const MAX_RAW_QUERY_SIZE: usize = 4096;
pub const MAX_TYPE_QUERY_SIZE: usize = 1024;
pub const MAX_TYPE_SIZE: usize = 64;
pub const MAX_TYPE_FILTERS: usize = 32;
pub const DEFAULT_STREAM_LIFETIME: Duration = Duration::from_secs(3600);

/// Exact Go error string for `errInvalidEventFilter`.
pub const ERR_INVALID_EVENT_FILTER: &str = "invalid event type filter";

const HEADER_AUTH_MODEL: HeaderName = HeaderName::from_static("noxa-authorization-model");
const WS_GUID: &[u8] = b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11";
const MAX_CONTROL_PAYLOAD: usize = 125;

/// Optional auth failure metric recorder matching Go's `authFailureRecorder`.
pub trait AuthFailureRecorder: Send + Sync + 'static {
    fn inc_auth_failure(&self, transport: &str, reason: &str);
}

/// Clock callback for deterministic limiter tests.
pub type ClockFn = Arc<dyn Fn() -> SystemTime + Send + Sync>;

/// Configuration for [`EventStreamHandler`].
#[derive(Clone)]
pub struct WsHandlerConfig {
    pub max_connections: usize,
    pub max_auth_attempts: usize,
    pub auth_window: Duration,
    pub max_auth_buckets: usize,
    pub now: Option<ClockFn>,
    pub login_limiter: Option<Arc<LoginFailureLimiter>>,
    pub failures: Option<Arc<dyn AuthFailureRecorder>>,
    pub role_backend: Option<Arc<dyn RoleBackend>>,
    pub stream_lifetime: Duration,
}

impl Default for WsHandlerConfig {
    fn default() -> Self {
        Self {
            max_connections: MAX_WS_CONNECTIONS,
            max_auth_attempts: MAX_WS_AUTH_ATTEMPTS,
            auth_window: WS_AUTH_WINDOW,
            max_auth_buckets: MAX_WS_AUTH_BUCKETS,
            now: None,
            login_limiter: None,
            failures: None,
            role_backend: None,
            stream_lifetime: DEFAULT_STREAM_LIFETIME,
        }
    }
}

/// Computes RFC 6455 `Sec-WebSocket-Accept` from `Sec-WebSocket-Key`.
#[must_use]
pub fn accept_key(client_key: &str) -> String {
    let mut input = Vec::with_capacity(client_key.len() + WS_GUID.len());
    input.extend_from_slice(client_key.trim().as_bytes());
    input.extend_from_slice(WS_GUID);
    let sum = digest(&SHA1_FOR_LEGACY_USE_ONLY, &input);
    STANDARD.encode(sum.as_ref())
}

/// Parses the `?types=` query parameter following Go's `url.ParseQuery` rules.
pub fn request_types(raw_query: &str) -> Result<Vec<String>, &'static str> {
    let params = parse_go_query(raw_query)?;
    let Some(values) = params.get("types") else {
        return Ok(Vec::new());
    };
    if values.len() > 1 {
        return Err(ERR_INVALID_EVENT_FILTER);
    }
    parse_types(values.first().map_or("", String::as_str))
}

/// Replicates Go's `url.ParseQuery` strictly: rejects `;` separators and
/// malformed `%XX` sequences, and decodes `+` as space.
fn parse_go_query(raw: &str) -> Result<HashMap<String, Vec<String>>, &'static str> {
    let mut out: HashMap<String, Vec<String>> = HashMap::new();
    if raw.is_empty() {
        return Ok(out);
    }
    for part in raw.split('&') {
        if part.is_empty() {
            continue;
        }
        if part.contains(';') {
            return Err(ERR_INVALID_EVENT_FILTER);
        }
        let (k, v) = match part.split_once('=') {
            Some((k, v)) => (k, v),
            None => (part, ""),
        };
        let key = query_unescape(k)?;
        let val = query_unescape(v)?;
        out.entry(key).or_default().push(val);
    }
    Ok(out)
}

fn query_unescape(s: &str) -> Result<String, &'static str> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' => {
                if i + 2 >= bytes.len() {
                    return Err(ERR_INVALID_EVENT_FILTER);
                }
                let hi = hex_nibble(bytes[i + 1]).ok_or(ERR_INVALID_EVENT_FILTER)?;
                let lo = hex_nibble(bytes[i + 2]).ok_or(ERR_INVALID_EVENT_FILTER)?;
                out.push((hi << 4) | lo);
                i += 3;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8(out).map_err(|_| ERR_INVALID_EVENT_FILTER)
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Splits, trims, validates, and deduplicates the comma-separated `?types=`
/// filter list.
pub fn parse_types(raw: &str) -> Result<Vec<String>, &'static str> {
    if raw.len() > MAX_TYPE_QUERY_SIZE {
        return Err(ERR_INVALID_EVENT_FILTER);
    }
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for piece in raw.split(',') {
        let t = piece.trim();
        if t.is_empty() {
            continue;
        }
        if t.len() > MAX_TYPE_SIZE || t.chars().any(char::is_control) {
            return Err(ERR_INVALID_EVENT_FILTER);
        }
        if !seen.insert(t.to_owned()) {
            continue;
        }
        if out.len() >= MAX_TYPE_FILTERS {
            return Err(ERR_INVALID_EVENT_FILTER);
        }
        out.push(t.to_owned());
    }
    Ok(out)
}

/// Sets standard security headers on event-stream HTTP responses.
pub fn set_ws_headers(headers: &mut HeaderMap) {
    headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    headers.insert(
        WWW_AUTHENTICATE,
        HeaderValue::from_static(r#"Basic realm="noxa events""#),
    );
    headers.insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
}

/// Reports whether HTTP headers carry `Upgrade: websocket` and a `Connection`
/// token list containing `upgrade`.
#[must_use]
pub fn is_websocket_upgrade(headers: &HeaderMap) -> bool {
    let upgrade_ok = headers
        .get(UPGRADE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|s| s.trim().eq_ignore_ascii_case("websocket"));
    if !upgrade_ok {
        return false;
    }
    headers.get_all(CONNECTION).iter().any(|v| {
        v.to_str().is_ok_and(|s| {
            s.split(',')
                .any(|tok| tok.trim().eq_ignore_ascii_case("upgrade"))
        })
    })
}

/// Validates all `Origin` headers on an upgrade request: rejects duplicate
/// `Origin` headers and non-ASCII header bytes (never downgrading invalid
/// values to an absent origin).
pub fn validate_ws_origin_headers(
    headers: &HeaderMap,
    host: &str,
    is_tls: bool,
) -> Result<(), &'static str> {
    let mut origins = headers.get_all(ORIGIN).iter();
    let first = origins.next();
    if origins.next().is_some() {
        return Err("multiple websocket origin headers");
    }
    let origin = match first {
        None => None,
        Some(v) => Some(v.to_str().map_err(|_| "invalid websocket origin")?),
    };
    validate_ws_origin(origin, host, is_tls)
}

/// Validates an optional `Origin` header against the listener authority and
/// scheme. Absent `Origin` is allowed (non-browser bot clients). Default ports
/// (`80` for `http`, `443` for `https`) are normalized consistently on both
/// `Origin` and `Host`.
pub fn validate_ws_origin(
    origin: Option<&str>,
    host: &str,
    is_tls: bool,
) -> Result<(), &'static str> {
    let Some(raw) = origin else {
        return Ok(());
    };
    if raw.is_empty() {
        return Ok(());
    }
    let parsed = Url::parse(raw).map_err(|_| "invalid websocket origin")?;
    let Some(origin_host) = parsed.host_str() else {
        return Err("invalid websocket origin");
    };
    if !parsed.username().is_empty() || parsed.password().is_some() || raw.contains('@') {
        // Reject userinfo in origin (e.g. `https://user@host`).
        if let Some(after_scheme) = raw.split_once("://").map(|(_, rest)| rest) {
            let authority = after_scheme.split(['/', '?', '#']).next().unwrap_or("");
            if authority.contains('@') {
                return Err("invalid websocket origin");
            }
        }
    }
    let want_scheme = if is_tls { "https" } else { "http" };
    if !parsed.scheme().eq_ignore_ascii_case(want_scheme) {
        return Err("websocket origin scheme does not match request");
    }
    if host.is_empty() || host.contains(['/', '?', '#', '@', '\\']) {
        return Err("websocket origin does not match request host");
    }
    let req_url = Url::parse(&format!("{want_scheme}://{host}"))
        .map_err(|_| "websocket origin does not match request host")?;
    let Some(req_host) = req_url.host_str() else {
        return Err("websocket origin does not match request host");
    };
    if !req_url.username().is_empty()
        || req_url.password().is_some()
        || req_url.path() != "/"
        || req_url.query().is_some()
        || req_url.fragment().is_some()
    {
        return Err("websocket origin does not match request host");
    }
    if !origin_host.eq_ignore_ascii_case(req_host)
        || parsed.port_or_known_default() != req_url.port_or_known_default()
    {
        return Err("websocket origin does not match request host");
    }
    Ok(())
}

/// Extracts and unmaps the peer IP from `remote_addr` (`ip:port` or bare `ip`),
/// returning `"unknown"` on parse failure.
#[must_use]
pub fn remote_ip_key(remote_addr: &str) -> String {
    if let Ok(addr_port) = remote_addr.parse::<SocketAddr>() {
        return unmap_ip(addr_port.ip()).to_string();
    }
    if let Ok(addr) = remote_addr.parse::<IpAddr>() {
        return unmap_ip(addr).to_string();
    }
    "unknown".to_owned()
}

fn unmap_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(IpAddr::V6(v6), IpAddr::V4),
        v4 => v4,
    }
}

fn positive_duration(duration: Duration) -> Duration {
    if duration.is_zero() {
        Duration::from_secs(1)
    } else {
        duration
    }
}

/// Formats a `Retry-After` header value in whole seconds (ceiling, min 1).
#[must_use]
pub fn retry_after_seconds(duration: Duration) -> String {
    let d = positive_duration(duration);
    let nanos = d.as_nanos();
    let sec_ns = 1_000_000_000u128;
    let seconds = nanos.div_ceil(sec_ns);
    seconds.to_string()
}

#[derive(Clone, Copy)]
struct WsAuthBucket {
    started: SystemTime,
    attempts: usize,
}

/// Per-source (IPv6 `/64`-grouped) authentication attempt rate limiter with
/// bounded bucket table.
pub struct WsAuthLimiter {
    buckets: Mutex<HashMap<String, WsAuthBucket>>,
    limit: usize,
    window: Duration,
    max_buckets: usize,
    now: ClockFn,
}

impl WsAuthLimiter {
    #[must_use]
    pub fn new(
        max_auth_attempts: usize,
        auth_window: Duration,
        max_auth_buckets: usize,
        now: Option<ClockFn>,
    ) -> Self {
        Self {
            buckets: Mutex::new(HashMap::new()),
            limit: max_auth_attempts.max(1),
            window: if auth_window.is_zero() {
                Duration::from_secs(60)
            } else {
                auth_window
            },
            max_buckets: max_auth_buckets.max(1),
            now: now.unwrap_or_else(|| Arc::new(SystemTime::now)),
        }
    }

    /// Checks whether `remote_addr` may make another authentication attempt.
    /// Returns `(allowed, retry_after)`.
    pub fn allow(&self, remote_addr: &str) -> (bool, Duration) {
        let now = (self.now)();
        let key = source_address_key(&remote_ip_key(remote_addr));
        let mut buckets = self.buckets.lock().unwrap_or_else(|e| e.into_inner());

        if let Some(bucket) = buckets.get(&key)
            && elapsed_since(now, bucket.started) >= self.window
        {
            buckets.remove(&key);
        }
        if !buckets.contains_key(&key) && buckets.len() >= self.max_buckets {
            buckets.retain(|_, b| elapsed_since(now, b.started) < self.window);
            if buckets.len() >= self.max_buckets {
                return (false, self.window);
            }
        }
        let bucket = buckets.entry(key).or_insert(WsAuthBucket {
            started: now,
            attempts: 0,
        });
        if bucket.attempts >= self.limit {
            let elapsed = elapsed_since(now, bucket.started);
            let remaining = self.window.saturating_sub(elapsed);
            return (false, positive_duration(remaining));
        }
        bucket.attempts += 1;
        (true, Duration::ZERO)
    }
}

fn elapsed_since(now: SystemTime, started: SystemTime) -> Duration {
    now.duration_since(started).unwrap_or(Duration::ZERO)
}

fn parse_basic_auth(header: &str) -> Option<(String, String)> {
    let rest = header.strip_prefix("Basic ").or_else(|| {
        if header.len() >= 6 && header[..6].eq_ignore_ascii_case("basic ") {
            Some(&header[6..])
        } else {
            None
        }
    })?;
    let decoded = STANDARD.decode(rest.trim()).ok()?;
    let text = String::from_utf8(decoded).ok()?;
    let (user, pass) = text.split_once(':')?;
    Some((user.to_owned(), pass.to_owned()))
}

fn plain_text_error(status: StatusCode, body: &str) -> Response<Full<Bytes>> {
    let mut res = Response::new(Full::new(Bytes::from(format!("{body}\n"))));
    *res.status_mut() = status;
    res.headers_mut().insert(
        CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    res
}

/// Authorized WebSocket upgrade ticket returned after all guardrails pass.
pub struct AuthorizedStream {
    pub principal: noxa_auth::IntegrationPrincipal,
    pub want_speaking: bool,
    pub want_devices: bool,
    pub permit: OwnedSemaphorePermit,
}

enum HandlerMode {
    Unavailable,
    Active {
        bus: Option<Bus>,
        limiter: WsAuthLimiter,
        connections: Arc<Semaphore>,
        login_limiter: Option<Arc<LoginFailureLimiter>>,
        failures: Option<Arc<dyn AuthFailureRecorder>>,
        role_backend: Option<Arc<dyn RoleBackend>>,
        stream_lifetime: Duration,
    },
}

/// HTTP/WebSocket handler implementing all roles-v1 event stream guardrails.
#[derive(Clone)]
pub struct EventStreamHandler {
    mode: Arc<HandlerMode>,
}

impl EventStreamHandler {
    /// Returns a handler that fails closed with `503 Service Unavailable`.
    #[must_use]
    pub fn unavailable() -> Self {
        Self {
            mode: Arc::new(HandlerMode::Unavailable),
        }
    }

    /// Constructs a handler with explicit configuration (mirrors `newWSHandler`).
    #[must_use]
    pub fn new(bus: Option<Bus>, cfg: WsHandlerConfig) -> Self {
        let max_connections = cfg.max_connections.max(1);
        let limiter = WsAuthLimiter::new(
            cfg.max_auth_attempts,
            cfg.auth_window,
            cfg.max_auth_buckets,
            cfg.now,
        );
        Self {
            mode: Arc::new(HandlerMode::Active {
                bus,
                limiter,
                connections: Arc::new(Semaphore::new(max_connections)),
                login_limiter: cfg.login_limiter,
                failures: cfg.failures,
                role_backend: cfg.role_backend,
                stream_lifetime: cfg.stream_lifetime,
            }),
        }
    }

    /// Evaluates all HTTP guardrails and authentication for an incoming request.
    /// Returns `Ok(AuthorizedStream)` when the caller should complete the
    /// RFC 6455 WebSocket upgrade, or `Err(Response)` with exact status codes
    /// and security headers on rejection.
    pub async fn authorize_request(
        &self,
        method: &Method,
        raw_query: &str,
        host: &str,
        headers: &HeaderMap,
        remote_addr: &str,
        is_tls: bool,
    ) -> Result<AuthorizedStream, Response<Full<Bytes>>> {
        let HandlerMode::Active {
            bus,
            limiter,
            connections,
            login_limiter,
            failures,
            role_backend,
            ..
        } = self.mode.as_ref()
        else {
            return Err(plain_text_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "roles-v1 integration backend unavailable",
            ));
        };

        let finish = |mut res: Response<Full<Bytes>>| {
            set_ws_headers(res.headers_mut());
            res.headers_mut()
                .insert(HEADER_AUTH_MODEL, HeaderValue::from_static("roles-v1"));
            res
        };

        if method != Method::GET {
            let mut res = finish(plain_text_error(
                StatusCode::METHOD_NOT_ALLOWED,
                "method not allowed",
            ));
            res.headers_mut()
                .insert(ALLOW, HeaderValue::from_static("GET"));
            return Err(res);
        }
        let (Some(_bus), Some(backend)) = (bus.as_ref(), role_backend.as_ref()) else {
            return Err(finish(plain_text_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "event stream unavailable",
            )));
        };

        if headers.get(AUTHORIZATION).map_or(0, |v| v.as_bytes().len()) > MAX_BASIC_HEADER_SIZE {
            record_ws_auth_failure(failures.as_deref(), "malformed_metadata");
            return Err(finish(plain_text_error(
                StatusCode::REQUEST_HEADER_FIELDS_TOO_LARGE,
                "request header too large",
            )));
        }
        if raw_query.len() > MAX_RAW_QUERY_SIZE {
            return Err(finish(plain_text_error(
                StatusCode::URI_TOO_LONG,
                "request URI too long",
            )));
        }
        let models: Vec<&[u8]> = headers
            .get_all(&HEADER_AUTH_MODEL)
            .iter()
            .map(HeaderValue::as_bytes)
            .collect();
        if models.len() != 1 || models[0] != b"roles-v1" {
            return Err(finish(plain_text_error(
                StatusCode::PRECONDITION_FAILED,
                "roles-v1 authorization required",
            )));
        }
        let types = match request_types(raw_query) {
            Ok(t) => t,
            Err(_) => {
                return Err(finish(plain_text_error(
                    StatusCode::BAD_REQUEST,
                    "roles-v1 requires role_snapshot, optionally speaking_changed",
                )));
            }
        };
        let (want_speaking, want_devices) = match role_ws_types(&types) {
            Ok(flags) => flags,
            Err(_) => {
                return Err(finish(plain_text_error(
                    StatusCode::BAD_REQUEST,
                    "roles-v1 requires role_snapshot, optionally speaking_changed",
                )));
            }
        };

        let (allowed, retry_after) = limiter.allow(remote_addr);
        if !allowed {
            record_ws_auth_failure(failures.as_deref(), "locked_out");
            let mut res = finish(plain_text_error(
                StatusCode::TOO_MANY_REQUESTS,
                "too many authentication attempts",
            ));
            if let Ok(val) = HeaderValue::from_str(&retry_after_seconds(retry_after)) {
                res.headers_mut().insert(RETRY_AFTER, val);
            }
            return Err(res);
        }

        let basic = headers
            .get(AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(parse_basic_auth);
        let Some((user, password)) = basic else {
            record_ws_auth_failure(failures.as_deref(), "malformed_metadata");
            return Err(finish(plain_text_error(
                StatusCode::UNAUTHORIZED,
                "authentication required",
            )));
        };
        if user.is_empty() || user.len() > MAX_UNIQUE_ID_SIZE || password.len() > MAX_PASSWORD_SIZE
        {
            record_ws_auth_failure(failures.as_deref(), "malformed_metadata");
            return Err(finish(plain_text_error(
                StatusCode::UNAUTHORIZED,
                "authentication required",
            )));
        }

        let remote_ip = remote_ip_key(remote_addr);
        let principal_scope = login_failure_scope("events", &user);
        let account_scope = account_password_scope(&user);
        let attempt = if let Some(ll) = login_limiter {
            let source_scope =
                login_failure_scope(&format!("ws:{}", source_address_key(&remote_ip)), "");
            let Some(attempt) = ll.reserve(&[&source_scope, &principal_scope, &account_scope])
            else {
                record_ws_auth_failure(failures.as_deref(), "locked_out");
                return Err(finish(plain_text_error(
                    StatusCode::TOO_MANY_REQUESTS,
                    "too many authentication attempts",
                )));
            };
            Some(attempt)
        } else {
            None
        };

        let auth_result = tokio::time::timeout(
            WS_WRITE_TIMEOUT,
            backend.authenticate_integration(&user, &password, &remote_ip),
        )
        .await;

        let principal = match auth_result {
            Ok(Ok(p)) => {
                if let Some(attempt) = attempt {
                    attempt.succeed(&[&principal_scope, &account_scope]);
                }
                p
            }
            Ok(Err(RoleBackendError::IntegrationDenied)) => {
                if let Some(attempt) = attempt {
                    attempt.fail();
                }
                record_ws_auth_failure(failures.as_deref(), "invalid_credentials");
                tracing::warn!(
                    unique_id = %user,
                    remote = %remote_addr,
                    "event stream login refused"
                );
                return Err(finish(plain_text_error(
                    StatusCode::UNAUTHORIZED,
                    "invalid credentials",
                )));
            }
            Ok(Err(err)) => {
                // Dropping `attempt` cancels it automatically.
                tracing::warn!(error = %err, "event stream auth error");
                return Err(finish(plain_text_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "internal error",
                )));
            }
            Err(_) => {
                tracing::warn!("event stream auth timed out");
                return Err(finish(plain_text_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "internal error",
                )));
            }
        };

        if !principal.allows_scope(SCOPE_EVENTS_READ) {
            return Err(finish(plain_text_error(
                StatusCode::FORBIDDEN,
                "event stream outside this integration's scopes",
            )));
        }
        if !is_websocket_upgrade(headers) {
            return Err(finish(plain_text_error(
                StatusCode::BAD_REQUEST,
                "websocket upgrade required",
            )));
        }
        if validate_ws_origin_headers(headers, host, is_tls).is_err() {
            return Err(finish(plain_text_error(
                StatusCode::FORBIDDEN,
                "websocket origin rejected",
            )));
        }
        let Ok(permit) = Arc::clone(connections).try_acquire_owned() else {
            let mut res = finish(plain_text_error(
                StatusCode::TOO_MANY_REQUESTS,
                "too many event streams",
            ));
            res.headers_mut()
                .insert(RETRY_AFTER, HeaderValue::from_static("5"));
            return Err(res);
        };

        Ok(AuthorizedStream {
            principal,
            want_speaking,
            want_devices,
            permit,
        })
    }

    /// Handles a live hyper 1 HTTP request, upgrading authorized WebSocket
    /// requests to a roles-v1 event stream and holding the connection slot
    /// permit via RAII until the stream completes.
    pub async fn handle_hyper_request(
        &self,
        mut req: Request<Incoming>,
        remote_addr: SocketAddr,
        is_tls: bool,
        shutdown: watch::Receiver<bool>,
    ) -> Response<Full<Bytes>> {
        let host = req
            .headers()
            .get(HOST)
            .and_then(|v| v.to_str().ok())
            .or_else(|| req.uri().authority().map(http::uri::Authority::as_str))
            .unwrap_or("")
            .to_owned();
        let raw_query = req.uri().query().unwrap_or("").to_owned();

        let authorized = match self
            .authorize_request(
                req.method(),
                &raw_query,
                &host,
                req.headers(),
                &remote_addr.to_string(),
                is_tls,
            )
            .await
        {
            Ok(a) => a,
            Err(res) => return res,
        };

        let valid_version = req
            .headers()
            .get(SEC_WEBSOCKET_VERSION)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|ver| ver.trim() == "13");
        let Some(ws_key) = req
            .headers()
            .get(SEC_WEBSOCKET_KEY)
            .and_then(|v| v.to_str().ok())
            .filter(|k| {
                !k.trim().is_empty()
                    && STANDARD
                        .decode(k.trim())
                        .is_ok_and(|decoded| decoded.len() == 16)
            })
            .map(str::to_owned)
        else {
            let mut res = plain_text_error(StatusCode::BAD_REQUEST, "invalid Sec-WebSocket-Key");
            set_ws_headers(res.headers_mut());
            res.headers_mut()
                .insert(HEADER_AUTH_MODEL, HeaderValue::from_static("roles-v1"));
            return res;
        };
        if !valid_version {
            let mut res =
                plain_text_error(StatusCode::BAD_REQUEST, "unsupported WebSocket version");
            set_ws_headers(res.headers_mut());
            res.headers_mut()
                .insert(HEADER_AUTH_MODEL, HeaderValue::from_static("roles-v1"));
            return res;
        }

        let HandlerMode::Active {
            bus: Some(bus),
            role_backend: Some(backend),
            stream_lifetime,
            ..
        } = self.mode.as_ref()
        else {
            return plain_text_error(StatusCode::SERVICE_UNAVAILABLE, "event stream unavailable");
        };

        let bus = bus.clone();
        let backend = Arc::clone(backend);
        let lifetime = *stream_lifetime;
        let accept = accept_key(&ws_key);

        let mut res = Response::new(Full::new(Bytes::new()));
        *res.status_mut() = StatusCode::SWITCHING_PROTOCOLS;
        set_ws_headers(res.headers_mut());
        res.headers_mut()
            .insert(HEADER_AUTH_MODEL, HeaderValue::from_static("roles-v1"));
        res.headers_mut()
            .insert(UPGRADE, HeaderValue::from_static("websocket"));
        res.headers_mut()
            .insert(CONNECTION, HeaderValue::from_static("Upgrade"));
        if let Ok(val) = HeaderValue::from_str(&accept) {
            res.headers_mut().insert(SEC_WEBSOCKET_ACCEPT, val);
        }

        tokio::spawn(async move {
            let _permit = authorized.permit;
            match tokio::time::timeout(WS_WRITE_TIMEOUT, hyper::upgrade::on(&mut req)).await {
                Ok(Ok(upgraded)) => {
                    let io = TokioIo::new(upgraded);
                    serve_role_stream(
                        io,
                        bus,
                        backend,
                        authorized.principal,
                        authorized.want_speaking,
                        authorized.want_devices,
                        lifetime,
                        shutdown,
                    )
                    .await;
                }
                Ok(Err(err)) => {
                    tracing::debug!(error = %err, "event stream websocket upgrade failed");
                }
                Err(_) => {
                    tracing::debug!("event stream websocket upgrade timed out");
                }
            }
        });

        res
    }
}

fn record_ws_auth_failure(recorder: Option<&dyn AuthFailureRecorder>, reason: &str) {
    if let Some(rec) = recorder {
        rec.inc_auth_failure("ws", reason);
    }
}

/// Reads one RFC 6455 frame with strict mask, RSV, control-length, and
/// payload-cap validation.
pub(crate) async fn read_ws_frame<R: AsyncRead + Unpin>(
    r: &mut R,
    require_mask: bool,
    max_payload: usize,
) -> io::Result<Option<(bool, u8, Vec<u8>)>> {
    let mut head = [0u8; 2];
    match r.read_exact(&mut head).await {
        Ok(_) => {}
        Err(err) if err.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(err) => return Err(err),
    }
    let fin = (head[0] & 0x80) != 0;
    if (head[0] & 0x70) != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "non-zero WebSocket RSV bits",
        ));
    }
    let opcode = head[0] & 0x0f;
    if !matches!(opcode, 0x0 | 0x1 | 0x2 | 0x8 | 0x9 | 0xA) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("unsupported WebSocket opcode {opcode:#x}"),
        ));
    }
    let is_control = opcode >= 0x8;
    if is_control && !fin {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "fragmented WebSocket control frame",
        ));
    }
    let masked = (head[1] & 0x80) != 0;
    if require_mask && !masked {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "client WebSocket frame must be masked",
        ));
    }
    let len_code = head[1] & 0x7f;
    let payload_len: usize = match len_code {
        0..=125 => usize::from(len_code),
        126 => {
            let mut ext = [0u8; 2];
            r.read_exact(&mut ext).await?;
            usize::from(u16::from_be_bytes(ext))
        }
        127 => {
            let mut ext = [0u8; 8];
            r.read_exact(&mut ext).await?;
            let raw = u64::from_be_bytes(ext);
            if raw & (1u64 << 63) != 0 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid 64-bit WebSocket length MSB",
                ));
            }
            usize::try_from(raw)
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "frame too large"))?
        }
        _ => unreachable!(),
    };
    if is_control && payload_len > MAX_CONTROL_PAYLOAD {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "WebSocket control frame exceeds 125 bytes",
        ));
    }
    if payload_len > max_payload {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "WebSocket payload exceeds limit",
        ));
    }
    let mask = if masked {
        let mut m = [0u8; 4];
        r.read_exact(&mut m).await?;
        Some(m)
    } else {
        None
    };

    let mut payload = vec![0u8; payload_len];
    if payload_len > 0 {
        r.read_exact(&mut payload).await?;
        if let Some(m) = mask {
            for (i, b) in payload.iter_mut().enumerate() {
                *b ^= m[i & 3];
            }
        }
    }
    Ok(Some((fin, opcode, payload)))
}

/// Writes one RFC 6455 frame and flushes.
pub(crate) async fn write_ws_frame<W: AsyncWrite + Unpin>(
    w: &mut W,
    first_byte: u8,
    payload: &[u8],
    mask: Option<[u8; 4]>,
) -> io::Result<()> {
    let mut header = Vec::with_capacity(14);
    header.push(first_byte);
    let mask_bit = if mask.is_some() { 0x80u8 } else { 0u8 };
    let len = payload.len();
    if len <= 125 {
        header.push(mask_bit | (len as u8));
    } else if len <= u16::MAX as usize {
        header.push(mask_bit | 126);
        header.extend_from_slice(&(len as u16).to_be_bytes());
    } else {
        header.push(mask_bit | 127);
        header.extend_from_slice(&(len as u64).to_be_bytes());
    }
    if let Some(m) = mask {
        header.extend_from_slice(&m);
        w.write_all(&header).await?;
        let mut masked = payload.to_vec();
        for (i, b) in masked.iter_mut().enumerate() {
            *b ^= m[i & 3];
        }
        w.write_all(&masked).await?;
    } else {
        w.write_all(&header).await?;
        if !payload.is_empty() {
            w.write_all(payload).await?;
        }
    }
    w.flush().await
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicI32, AtomicU64, Ordering};
    use std::time::UNIX_EPOCH;

    use hyper::server::conn::http1;
    use hyper::service::service_fn;
    use noxa_auth::{IntegrationPrincipal, LoginFailureLimiterConfig};
    use noxa_broadcast::{ChannelNode, TreeSnapshot};
    use noxa_state::Channel;
    use tokio::net::TcpListener;

    use super::*;
    use crate::role_ws::{
        BoxFuture, EventDeliver, RoleBackend, SnapshotDeliver, handler_with_role_backend,
    };

    struct TestBackend {
        logins: AtomicI32,
        reads: AtomicI32,
        deny: bool,
        snapshot_delay: Option<Arc<tokio::sync::Notify>>,
        snapshot_ready: Option<Arc<tokio::sync::Notify>>,
    }

    impl TestBackend {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                logins: AtomicI32::new(0),
                reads: AtomicI32::new(0),
                deny: false,
                snapshot_delay: None,
                snapshot_ready: None,
            })
        }
    }

    impl RoleBackend for TestBackend {
        fn role_integrations_enabled(&self) -> bool {
            true
        }

        fn authenticate_integration<'a>(
            &'a self,
            _unique_id: &'a str,
            _password: &'a str,
            _remote_ip: &'a str,
        ) -> BoxFuture<'a, Result<IntegrationPrincipal, RoleBackendError>> {
            self.logins.fetch_add(1, Ordering::SeqCst);
            let deny = self.deny;
            Box::pin(async move {
                if deny {
                    Err(RoleBackendError::IntegrationDenied)
                } else {
                    Ok(IntegrationPrincipal::default())
                }
            })
        }

        fn with_integration_snapshot<'a>(
            &'a self,
            _principal: &'a IntegrationPrincipal,
            deliver: SnapshotDeliver<'a>,
        ) -> BoxFuture<'a, Result<(), RoleBackendError>> {
            self.reads.fetch_add(1, Ordering::SeqCst);
            let ready = self.snapshot_ready.clone();
            let delay = self.snapshot_delay.clone();
            Box::pin(async move {
                if let Some(r) = ready {
                    r.notify_one();
                }
                if let Some(d) = delay {
                    d.notified().await;
                }
                let snap = TreeSnapshot {
                    root_channels: vec![ChannelNode {
                        channel: Channel {
                            channel_id: 1,
                            name: "Lobby".into(),
                            ..Channel::default()
                        },
                        ..ChannelNode::default()
                    }],
                    ..TreeSnapshot::default()
                };
                deliver(&snap).await
            })
        }

        fn with_integration_event<'a>(
            &'a self,
            principal: &'a IntegrationPrincipal,
            _event: &'a crate::bus::Event,
            deliver: EventDeliver<'a>,
        ) -> BoxFuture<'a, Result<(), RoleBackendError>> {
            self.with_integration_snapshot(
                principal,
                Box::new(move |snap| {
                    let ev = noxa_broadcast::IntegrationEvent {
                        snapshot: Some(snap.clone()),
                        ..Default::default()
                    };
                    Box::pin(async move { deliver(&ev).await })
                }),
            )
        }
    }

    fn basic_header(user: &str, pass: &str) -> HeaderValue {
        let encoded = STANDARD.encode(format!("{user}:{pass}"));
        HeaderValue::from_str(&format!("Basic {encoded}")).unwrap()
    }

    #[test]
    fn parse_types_is_bounded_and_deduplicated() {
        let got = parse_types(" joined, left,joined ,, left ").unwrap();
        assert_eq!(got, vec!["joined", "left"]);

        let many: Vec<String> = (0..=MAX_TYPE_FILTERS).map(|i| format!("type{i}")).collect();
        for bad in [
            "x".repeat(MAX_TYPE_QUERY_SIZE + 1),
            "x".repeat(MAX_TYPE_SIZE + 1),
            "valid,has\ncontrol".to_owned(),
            many.join(","),
        ] {
            assert!(parse_types(&bad).is_err(), "expected error for {bad:?}");
        }
    }

    #[test]
    fn request_types_rejects_ambiguous_and_malformed_queries() {
        for bad in [
            "types=joined&types=left",
            "types=%zz",
            "types=a;b=c",
            "types=%2",
        ] {
            assert!(request_types(bad).is_err(), "expected error for {bad:?}");
        }
    }

    #[test]
    fn ws_auth_limiter_bounds_attempts_buckets_and_ipv6_slash64() {
        let clock = Arc::new(AtomicU64::new(1_786_104_000));
        let c = Arc::clone(&clock);
        let limiter = WsAuthLimiter::new(
            2,
            Duration::from_secs(60),
            1,
            Some(Arc::new(move || {
                UNIX_EPOCH + Duration::from_secs(c.load(Ordering::SeqCst))
            })),
        );
        assert!(limiter.allow("127.0.0.1:1000").0);
        assert!(limiter.allow("[::ffff:127.0.0.1]:1001").0);
        let (ok, wait) = limiter.allow("127.0.0.1:1002");
        assert!(!ok);
        assert_eq!(wait, Duration::from_secs(60));
        // Bucket table full
        assert!(!limiter.allow("192.0.2.1:1000").0);
        // Advance clock by 60s -> expired bucket pruned
        clock.fetch_add(60, Ordering::SeqCst);
        assert!(limiter.allow("192.0.2.1:1000").0);

        // IPv6 /64 grouping
        let v6_limiter = WsAuthLimiter::new(2, Duration::from_secs(60), 8, None);
        assert!(v6_limiter.allow("[2001:db8:1:2::1]:1000").0);
        assert!(v6_limiter.allow("[2001:db8:1:2:ffff::9]:1000").0);
        assert!(!v6_limiter.allow("[2001:db8:1:2::abcd]:1000").0);
        assert!(v6_limiter.allow("[2001:db8:1:3::1]:1000").0);
    }

    #[tokio::test]
    async fn handler_rejects_unsafe_requests_before_auth() {
        let bus = Bus::new();
        let backend = TestBackend::new();
        let handler =
            handler_with_role_backend(Some(bus.clone()), Some(backend.clone()), None, None);

        // Wrong method
        let err = handler
            .authorize_request(
                &Method::POST,
                "",
                "localhost",
                &HeaderMap::new(),
                "127.0.0.1:1234",
                false,
            )
            .await
            .err()
            .unwrap();
        assert_eq!(err.status(), StatusCode::METHOD_NOT_ALLOWED);
        assert_eq!(err.headers().get(CACHE_CONTROL).unwrap(), "no-store");
        assert_eq!(
            err.headers().get(X_CONTENT_TYPE_OPTIONS).unwrap(),
            "nosniff"
        );

        // Oversized Authorization
        let mut h = HeaderMap::new();
        h.insert(
            AUTHORIZATION,
            HeaderValue::from_str(&"x".repeat(MAX_BASIC_HEADER_SIZE + 1)).unwrap(),
        );
        let err = handler
            .authorize_request(&Method::GET, "", "localhost", &h, "127.0.0.1:1234", false)
            .await
            .err()
            .unwrap();
        assert_eq!(err.status(), StatusCode::REQUEST_HEADER_FIELDS_TOO_LARGE);

        // Oversized query
        let big_q = format!("types={}", "x".repeat(MAX_RAW_QUERY_SIZE + 1));
        let err = handler
            .authorize_request(
                &Method::GET,
                &big_q,
                "localhost",
                &HeaderMap::new(),
                "127.0.0.1:1234",
                false,
            )
            .await
            .err()
            .unwrap();
        assert_eq!(err.status(), StatusCode::URI_TOO_LONG);

        // Missing/legacy/duplicate model + bad types
        for (models, query, want) in [
            (vec![], "", StatusCode::PRECONDITION_FAILED),
            (vec!["legacy"], "", StatusCode::PRECONDITION_FAILED),
            (
                vec!["roles-v1", "roles-v1"],
                "",
                StatusCode::PRECONDITION_FAILED,
            ),
            (
                vec!["roles-v1"],
                "types=user_moved",
                StatusCode::BAD_REQUEST,
            ),
            (
                vec!["roles-v1"],
                "types=speaking_changed",
                StatusCode::BAD_REQUEST,
            ),
        ] {
            let mut hdrs = HeaderMap::new();
            hdrs.insert(AUTHORIZATION, basic_header("reader", "pw"));
            for m in models {
                hdrs.append(&HEADER_AUTH_MODEL, HeaderValue::from_static(m));
            }
            let err = handler
                .authorize_request(
                    &Method::GET,
                    query,
                    "localhost",
                    &hdrs,
                    "127.0.0.1:1",
                    false,
                )
                .await
                .err()
                .unwrap();
            assert_eq!(err.status(), want);
            assert_eq!(err.headers().get(&HEADER_AUTH_MODEL).unwrap(), "roles-v1");
        }
        assert_eq!(backend.logins.load(Ordering::SeqCst), 0);
        assert_eq!(backend.reads.load(Ordering::SeqCst), 0);
        bus.close();
    }

    #[tokio::test]
    async fn unavailable_backend_fails_closed() {
        let bus = Bus::new();
        let h1 = handler_with_role_backend(Some(bus.clone()), None, None, None);
        let h2 = handler_with_role_backend(None, Some(TestBackend::new()), None, None);
        for h in [h1, h2] {
            let err = h
                .authorize_request(
                    &Method::GET,
                    "",
                    "localhost",
                    &HeaderMap::new(),
                    "127.0.0.1:1",
                    false,
                )
                .await
                .err()
                .unwrap();
            assert_eq!(err.status(), StatusCode::SERVICE_UNAVAILABLE);
        }
        assert_eq!(bus.stats().subscribers, 0);
        bus.close();
    }

    #[tokio::test]
    async fn handler_rate_limits_auth_and_reserves_shared_kdf() {
        let bus = Bus::new();
        let backend = Arc::new(TestBackend {
            logins: AtomicI32::new(0),
            reads: AtomicI32::new(0),
            deny: true,
            snapshot_delay: None,
            snapshot_ready: None,
        });
        let handler = EventStreamHandler::new(
            Some(bus.clone()),
            WsHandlerConfig {
                max_connections: 2,
                max_auth_attempts: 2,
                auth_window: Duration::from_secs(60),
                max_auth_buckets: 8,
                role_backend: Some(backend),
                ..WsHandlerConfig::default()
            },
        );
        let mut hdrs = HeaderMap::new();
        hdrs.insert(AUTHORIZATION, basic_header("admin-uid", "wrong"));
        hdrs.insert(&HEADER_AUTH_MODEL, HeaderValue::from_static("roles-v1"));

        for attempt in 1..=3 {
            let err = handler
                .authorize_request(
                    &Method::GET,
                    "",
                    "localhost",
                    &hdrs,
                    "192.0.2.15:4321",
                    false,
                )
                .await
                .err()
                .unwrap();
            if attempt < 3 {
                assert_eq!(err.status(), StatusCode::UNAUTHORIZED);
            } else {
                assert_eq!(err.status(), StatusCode::TOO_MANY_REQUESTS);
                assert!(err.headers().get(RETRY_AFTER).is_some());
            }
        }

        // Shared LoginFailureLimiter KDF cap test
        let ll = LoginFailureLimiter::new(LoginFailureLimiterConfig {
            max_failures: 5,
            lockout_duration: Duration::from_secs(60),
            failure_ttl: Duration::from_secs(60),
            max_entries: 16,
            max_concurrent_kdf: 1,
            now: None,
        });
        let _held = ll.reserve(&["other"]).unwrap();
        let h_ll = EventStreamHandler::new(
            Some(bus.clone()),
            WsHandlerConfig {
                max_auth_attempts: 10,
                login_limiter: Some(ll),
                role_backend: Some(TestBackend::new()),
                ..WsHandlerConfig::default()
            },
        );
        let err = h_ll
            .authorize_request(
                &Method::GET,
                "",
                "localhost",
                &hdrs,
                "192.0.2.11:1000",
                false,
            )
            .await
            .err()
            .unwrap();
        assert_eq!(err.status(), StatusCode::TOO_MANY_REQUESTS);
        bus.close();
    }

    #[tokio::test]
    async fn live_ws_stream_origin_capacity_lifetime_and_drop_resync() {
        let bus = Bus::new();
        let backend = TestBackend::new();
        let handler = EventStreamHandler::new(
            Some(bus.clone()),
            WsHandlerConfig {
                max_connections: 1,
                max_auth_attempts: 20,
                auth_window: Duration::from_secs(60),
                max_auth_buckets: 16,
                role_backend: Some(backend),
                stream_lifetime: Duration::from_millis(350),
                ..WsHandlerConfig::default()
            },
        );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let srv_handler = handler.clone();
        let srv_shutdown = shutdown_rx.clone();
        let srv = tokio::spawn(async move {
            let mut sd = srv_shutdown.clone();
            loop {
                let accepted = tokio::select! {
                    _ = sd.changed() => break,
                    r = listener.accept() => r,
                };
                let Ok((stream, peer)) = accepted else {
                    break;
                };
                let h = srv_handler.clone();
                let conn_sd = srv_shutdown.clone();
                tokio::spawn(async move {
                    let io = TokioIo::new(stream);
                    let svc = service_fn(move |req| {
                        let h = h.clone();
                        let conn_sd = conn_sd.clone();
                        async move {
                            Ok::<_, std::convert::Infallible>(
                                h.handle_hyper_request(req, peer, false, conn_sd).await,
                            )
                        }
                    });
                    let _ = http1::Builder::new()
                        .serve_connection(io, svc)
                        .with_upgrades()
                        .await;
                });
            }
        });

        let auth_val = STANDARD.encode("reader:pw");
        let ws_key = STANDARD.encode(b"the sample nonce");

        // 1. Cross-origin rejected with 403
        let mut cross = tokio::net::TcpStream::connect(addr).await.unwrap();
        let req_cross = format!(
            "GET / HTTP/1.1\r\nHost: {addr}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
             Sec-WebSocket-Version: 13\r\nSec-WebSocket-Key: {ws_key}\r\n\
             Origin: https://attacker.example\r\n\
             Authorization: Basic {auth_val}\r\nNoxa-Authorization-Model: roles-v1\r\n\r\n"
        );
        cross.write_all(req_cross.as_bytes()).await.unwrap();
        let mut resp_buf = [0u8; 512];
        let n = cross.read(&mut resp_buf).await.unwrap();
        assert!(std::str::from_utf8(&resp_buf[..n]).unwrap().contains("403"));
        drop(cross);

        // 2. Originless bot succeeds, receives initial protojson RoleSnapshot
        let mut bot = tokio::net::TcpStream::connect(addr).await.unwrap();
        let req_ok = format!(
            "GET / HTTP/1.1\r\nHost: {addr}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
             Sec-WebSocket-Version: 13\r\nSec-WebSocket-Key: {ws_key}\r\n\
             Authorization: Basic {auth_val}\r\nNoxa-Authorization-Model: roles-v1\r\n\r\n"
        );
        bot.write_all(req_ok.as_bytes()).await.unwrap();
        // Read HTTP 101 response headers
        let mut header_bytes = Vec::new();
        let mut byte = [0u8; 1];
        while !header_bytes.ends_with(b"\r\n\r\n") {
            bot.read_exact(&mut byte).await.unwrap();
            header_bytes.push(byte[0]);
        }
        assert!(
            std::str::from_utf8(&header_bytes)
                .unwrap()
                .starts_with("HTTP/1.1 101")
        );

        let (fin, opcode, payload) = read_ws_frame(&mut bot, false, 1 << 20)
            .await
            .unwrap()
            .unwrap();
        assert!(fin);
        assert_eq!(opcode, 0x1);
        let parsed: serde_json::Value = serde_json::from_slice(&payload).unwrap();
        assert_eq!(parsed["type"], "EVENT_TYPE_ROLE_SNAPSHOT");
        assert_eq!(parsed["roleSnapshot"]["channels"][0]["name"], "Lobby");

        // 3. Second concurrent stream hits capacity limit (429)
        let mut second = tokio::net::TcpStream::connect(addr).await.unwrap();
        second.write_all(req_ok.as_bytes()).await.unwrap();
        let n = second.read(&mut resp_buf).await.unwrap();
        assert!(std::str::from_utf8(&resp_buf[..n]).unwrap().contains("429"));
        drop(second);

        // 4. Wait for stream_lifetime (350ms) to expire and release slot
        let _ = read_ws_frame(&mut bot, false, 1 << 20).await;
        drop(bot);
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(bus.stats().subscribers, 0);

        // 5. Third stream succeeds after slot released, and sending oversized incoming frame disconnects it
        let mut third = tokio::net::TcpStream::connect(addr).await.unwrap();
        third.write_all(req_ok.as_bytes()).await.unwrap();
        header_bytes.clear();
        while !header_bytes.ends_with(b"\r\n\r\n") {
            third.read_exact(&mut byte).await.unwrap();
            header_bytes.push(byte[0]);
        }
        assert!(
            std::str::from_utf8(&header_bytes)
                .unwrap()
                .starts_with("HTTP/1.1 101")
        );
        let _ = read_ws_frame(&mut third, false, 1 << 20).await.unwrap();
        // Send oversized incoming frame (> WS_MAX_INCOMING_BYTES)
        write_ws_frame(
            &mut third,
            0x81,
            &vec![b'x'; WS_MAX_INCOMING_BYTES + 1],
            Some([1, 2, 3, 4]),
        )
        .await
        .unwrap();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while bus.stats().subscribers > 0 && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        assert_eq!(bus.stats().subscribers, 0);

        let _ = shutdown_tx.send(true);
        srv.await.unwrap();
        bus.close();
    }

    #[tokio::test]
    async fn dropped_event_closes_stream_for_resync() {
        let bus = Bus::new();
        bus.set_buffer(1);
        bus.set_max_drops(100);
        let ready = Arc::new(tokio::sync::Notify::new());
        let delay = Arc::new(tokio::sync::Notify::new());
        let backend = Arc::new(TestBackend {
            logins: AtomicI32::new(0),
            reads: AtomicI32::new(0),
            deny: false,
            snapshot_ready: Some(Arc::clone(&ready)),
            snapshot_delay: Some(Arc::clone(&delay)),
        });

        let (mut client, server) = tokio::io::duplex(65536);
        let (_sd_tx, sd_rx) = watch::channel(false);
        let task = tokio::spawn(serve_role_stream(
            server,
            bus.clone(),
            backend,
            IntegrationPrincipal::default(),
            true,
            false,
            Duration::from_secs(10),
            sd_rx,
        ));

        ready.notified().await;
        // Fill buffer (1) and drop 1 event while initial snapshot is blocked
        bus.publish("channel_updated", b"{}");
        bus.publish("channel_updated", b"{}");
        assert_eq!(bus.stats().dropped, 1);

        // Release initial snapshot -> stream sends snapshot then closes for resync
        delay.notify_one();
        let first = read_ws_frame(&mut client, false, 1 << 20)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(first.1, 0x1);
        // Next frame should be Close (0x8) or EOF
        let next = read_ws_frame(&mut client, false, 1 << 20).await.unwrap();
        assert!(next.is_none() || next.unwrap().1 == 0x8);

        task.await.unwrap();
        assert_eq!(bus.stats().subscribers, 0);
        bus.close();
    }

    #[tokio::test]
    async fn origin_validation_rejects_non_ascii_and_duplicates_and_normalizes_default_ports() {
        // Default port matching (443 for https, 80 for http)
        assert!(
            validate_ws_origin(Some("https://example.com:443"), "example.com:443", true).is_ok()
        );
        assert!(validate_ws_origin(Some("https://example.com:443"), "example.com", true).is_ok());
        assert!(validate_ws_origin(Some("https://example.com"), "example.com:443", true).is_ok());
        assert!(validate_ws_origin(Some("http://example.com:80"), "example.com", false).is_ok());
        assert!(validate_ws_origin(Some("http://example.com:80"), "example.com:80", false).is_ok());
        assert!(
            validate_ws_origin(Some("https://example.com:443"), "example.com:8443", true).is_err()
        );
        assert!(
            validate_ws_origin(Some("https://example.com:443"), "example.com:443", false).is_err()
        );

        let bus = Bus::new();
        let handler =
            handler_with_role_backend(Some(bus.clone()), Some(TestBackend::new()), None, None);

        let base_headers = || {
            let mut h = HeaderMap::new();
            h.insert(AUTHORIZATION, basic_header("reader", "pw"));
            h.insert(&HEADER_AUTH_MODEL, HeaderValue::from_static("roles-v1"));
            h.insert(UPGRADE, HeaderValue::from_static("websocket"));
            h.append(CONNECTION, HeaderValue::from_static("keep-alive"));
            h.append(CONNECTION, HeaderValue::from_static("Upgrade"));
            h
        };

        // Multiple Connection headers with Upgrade in the second header must be accepted
        assert!(is_websocket_upgrade(&base_headers()));
        let mut h_port443 = base_headers();
        h_port443.insert(ORIGIN, HeaderValue::from_static("https://example.com:443"));
        assert!(
            handler
                .authorize_request(
                    &Method::GET,
                    "",
                    "example.com:443",
                    &h_port443,
                    "127.0.0.1:1000",
                    true,
                )
                .await
                .is_ok()
        );

        // Non-ASCII obs-text Origin bytes must be rejected with 403 (never treated as absent)
        let mut h_non_ascii = base_headers();
        h_non_ascii.insert(
            ORIGIN,
            HeaderValue::from_bytes(b"https://evil.\xff.example").unwrap(),
        );
        let err = handler
            .authorize_request(
                &Method::GET,
                "",
                "example.com",
                &h_non_ascii,
                "127.0.0.1:1001",
                true,
            )
            .await
            .err()
            .unwrap();
        assert_eq!(err.status(), StatusCode::FORBIDDEN);

        // Duplicate Origin headers must be rejected with 403
        let mut h_dup = base_headers();
        h_dup.append(ORIGIN, HeaderValue::from_static("https://example.com"));
        h_dup.append(ORIGIN, HeaderValue::from_static("https://attacker.example"));
        let err = handler
            .authorize_request(
                &Method::GET,
                "",
                "example.com",
                &h_dup,
                "127.0.0.1:1002",
                true,
            )
            .await
            .err()
            .unwrap();
        assert_eq!(err.status(), StatusCode::FORBIDDEN);

        bus.close();
    }

    #[tokio::test]
    async fn role_stream_handles_ping_pong_and_rejects_oversized_or_invalid_fragments() {
        let bus = Bus::new();
        let backend: Arc<dyn RoleBackend> = TestBackend::new();
        let (mut client, server) = tokio::io::duplex(65536);
        let (sd_tx, sd_rx) = watch::channel(false);
        let task = tokio::spawn(serve_role_stream(
            server,
            bus.clone(),
            Arc::clone(&backend),
            IntegrationPrincipal::default(),
            true,
            false,
            Duration::from_secs(10),
            sd_rx,
        ));

        // Initial snapshot
        let snap = read_ws_frame(&mut client, false, 1 << 20)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(snap.1, 0x1);

        // Send masked Ping (0x89), expect Pong (0xA) echoing payload
        write_ws_frame(&mut client, 0x89, b"hb-ping-42", Some([9, 8, 7, 6]))
            .await
            .unwrap();
        let pong = tokio::time::timeout(
            Duration::from_secs(2),
            read_ws_frame(&mut client, false, 1 << 20),
        )
        .await
        .unwrap()
        .unwrap()
        .unwrap();
        assert!(pong.0);
        assert_eq!(pong.1, 0xA);
        assert_eq!(pong.2, b"hb-ping-42");

        // Send valid fragmented message <= WS_MAX_INCOMING_BYTES (interleaved with Ping)
        write_ws_frame(&mut client, 0x01, &[b'a'; 100], Some([1, 2, 3, 4]))
            .await
            .unwrap();
        write_ws_frame(&mut client, 0x89, b"mid-frag", Some([4, 3, 2, 1]))
            .await
            .unwrap();
        let pong2 = tokio::time::timeout(
            Duration::from_secs(2),
            read_ws_frame(&mut client, false, 1 << 20),
        )
        .await
        .unwrap()
        .unwrap()
        .unwrap();
        assert_eq!(pong2.1, 0xA);
        assert_eq!(pong2.2, b"mid-frag");
        write_ws_frame(&mut client, 0x80, &[b'b'; 100], Some([1, 2, 3, 4]))
            .await
            .unwrap();
        assert_eq!(bus.stats().subscribers, 1);

        // Now send fragmented message exceeding WS_MAX_INCOMING_BYTES (2049 + 2049 > 4096)
        write_ws_frame(&mut client, 0x01, &[b'x'; 2049], Some([1, 2, 3, 4]))
            .await
            .unwrap();
        write_ws_frame(&mut client, 0x80, &[b'y'; 2049], Some([5, 6, 7, 8]))
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(bus.stats().subscribers, 0);
        drop(sd_tx);

        // Unexpected continuation opcode without prior non-FIN frame disconnects immediately
        let (mut c2, s2) = tokio::io::duplex(65536);
        let (_sd_tx2, sd_rx2) = watch::channel(false);
        let task2 = tokio::spawn(serve_role_stream(
            s2,
            bus.clone(),
            Arc::clone(&backend),
            IntegrationPrincipal::default(),
            true,
            false,
            Duration::from_secs(10),
            sd_rx2,
        ));
        let _ = read_ws_frame(&mut c2, false, 1 << 20).await.unwrap();
        write_ws_frame(&mut c2, 0x80, b"orphan-cont", Some([1, 2, 3, 4]))
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), task2)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(bus.stats().subscribers, 0);

        bus.close();
    }

    #[tokio::test]
    async fn stalled_role_backend_cancels_on_lifetime_shutdown_and_peer_disconnect() {
        struct StalledBackend;
        impl RoleBackend for StalledBackend {
            fn role_integrations_enabled(&self) -> bool {
                true
            }
            fn authenticate_integration<'a>(
                &'a self,
                _u: &'a str,
                _p: &'a str,
                _r: &'a str,
            ) -> BoxFuture<'a, Result<IntegrationPrincipal, RoleBackendError>> {
                Box::pin(async { Ok(IntegrationPrincipal::default()) })
            }
            fn with_integration_snapshot<'a>(
                &'a self,
                _principal: &'a IntegrationPrincipal,
                _deliver: SnapshotDeliver<'a>,
            ) -> BoxFuture<'a, Result<(), RoleBackendError>> {
                Box::pin(std::future::pending())
            }
            fn with_integration_event<'a>(
                &'a self,
                _principal: &'a IntegrationPrincipal,
                _event: &'a crate::bus::Event,
                _deliver: EventDeliver<'a>,
            ) -> BoxFuture<'a, Result<(), RoleBackendError>> {
                Box::pin(std::future::pending())
            }
        }

        let bus = Bus::new();
        let backend: Arc<dyn RoleBackend> = Arc::new(StalledBackend);

        // 1. Stalled backend cancelled on stream_lifetime expiry
        let (_c1, s1) = tokio::io::duplex(4096);
        let (_sd_tx1, sd_rx1) = watch::channel(false);
        let t1 = tokio::spawn(serve_role_stream(
            s1,
            bus.clone(),
            Arc::clone(&backend),
            IntegrationPrincipal::default(),
            true,
            false,
            Duration::from_millis(80),
            sd_rx1,
        ));
        tokio::time::timeout(Duration::from_secs(2), t1)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(bus.stats().subscribers, 0);

        // 2. Stalled backend cancelled on shutdown signal
        let (_c2, s2) = tokio::io::duplex(4096);
        let (sd_tx2, sd_rx2) = watch::channel(false);
        let t2 = tokio::spawn(serve_role_stream(
            s2,
            bus.clone(),
            Arc::clone(&backend),
            IntegrationPrincipal::default(),
            true,
            false,
            Duration::from_secs(60),
            sd_rx2,
        ));
        tokio::time::sleep(Duration::from_millis(30)).await;
        let _ = sd_tx2.send(true);
        tokio::time::timeout(Duration::from_secs(2), t2)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(bus.stats().subscribers, 0);

        // 3. Stalled backend cancelled on peer disconnect
        let (c3, s3) = tokio::io::duplex(4096);
        let (_sd_tx3, sd_rx3) = watch::channel(false);
        let t3 = tokio::spawn(serve_role_stream(
            s3,
            bus.clone(),
            Arc::clone(&backend),
            IntegrationPrincipal::default(),
            true,
            false,
            Duration::from_secs(60),
            sd_rx3,
        ));
        tokio::time::sleep(Duration::from_millis(30)).await;
        drop(c3);
        tokio::time::timeout(Duration::from_secs(2), t3)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(bus.stats().subscribers, 0);

        bus.close();
    }
}
