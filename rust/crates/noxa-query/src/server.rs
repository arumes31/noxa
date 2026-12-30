//! ServerQuery TCP/TLS listener, connection caps, CIDR allowlist, brute-force
//! login limiter, session command loop, and roles-v1 command execution (port
//! of `internal/query/server.go`, `commands.go`, and `role_*.go`).

use std::collections::HashMap;
use std::fmt::Write as _;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ipnet::IpNet;
use noxa_auth::{
    DEFAULT_LOGIN_FAILURE_LOCKOUT, DEFAULT_LOGIN_FAILURE_MAX_CONCURRENT_KDF,
    DEFAULT_LOGIN_FAILURE_MAX_ENTRIES, DEFAULT_LOGIN_FAILURE_MAX_FAILURES,
    DEFAULT_LOGIN_FAILURE_TTL, IntegrationPrincipal, LoginAttempt, LoginFailureLimiter,
    LoginFailureLimiterConfig, account_password_scope, host_only, login_failure_scope,
    source_address_key,
};
use noxa_authorization::RoleChange;
use noxa_broadcast::{ChannelNode, ClientInfo, TreeSnapshot};
use noxa_gocompat_time::Time;
use noxa_metrics::{Noop, Sink};
use noxa_netproto::{
    AUTHORIZATION_MODEL_ROLES_V1, AccessCheck, AuditLog, BanQuery, ChatFilterSet, ComplaintClear,
    ComplaintQuery, CustomMetadataChange, CustomMetadataQuery, IngressShieldSet,
    IntegrationDeviceRequest, IntegrationScopesQuery, IntegrationScopesSet,
    MAX_BAN_DURATION_SECONDS, MEDIA_E2EE_REASON_CHANNEL_FULL, MediaLimitsSet, MemberBan,
    MemberDisconnect, MemberKick, MemberVoiceSet, MessageBulkDelete, MoveClient, RoleChannelChange,
    RoleChannelQuery, ServerBroadcast, ServerConfig, ServerTextSet,
};
use noxa_traffic::listen::canonical;
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::sync::{Notify, watch};
use tokio::time::{Instant, timeout};
use tokio_rustls::TlsAcceptor;
use tracing::{debug, info, warn};

use crate::backend::{BackendError, QueryBackend};
use crate::json_codec::{decode_member_query, decode_role_request, encode_wire_json};
use crate::protocol::{
    Command, DEFAULT_MAX_LINE_LENGTH, ERR_CHANNEL_FULL, ERR_INSUFFICIENT_PERMISSIONS,
    ERR_INVALID_PARAMETER, ERR_LOGIN_FAILED, ERR_OK, ERR_ROLE_CONFLICT, ERR_SERVER_ERROR,
    ERR_TOO_MANY_CONNECTIONS, LineReadError, error_line, escape, parse_command, read_query_line,
};
use crate::scopes::{ROLE_HELP_TEXT, command_allowed_by_scope};

/// Maximum ServerQuery integration response size in bytes (8 MiB).
pub const MAX_INTEGRATION_RESPONSE_BYTES: usize = 8 << 20;

/// Maximum concurrent ServerQuery sessions from a single source address key.
pub const MAX_QUERY_CONNS_PER_SOURCE: usize = 4;

/// Maximum time an unauthenticated connection may remain open before login.
pub const PRE_AUTH_TIMEOUT: Duration = Duration::from_secs(30);

/// Default write timeout for each ServerQuery reply.
pub const DEFAULT_RESPONSE_WRITE_TIMEOUT: Duration = Duration::from_secs(10);

pub const AUTHORIZATION_MODEL_UPGRADE: &str = "roles-v1 authorization required; upgrade your integration and declare authorization_model=roles-v1";

pub const SSH_AUTHORIZATION_MODEL_UPGRADE: &str = "roles-v1 authorization required; upgrade your integration and set NOXA_AUTHORIZATION_MODEL=roles-v1 before opening the SSH shell or command";

const NO_AUTH_COMMANDS: &[&str] = &["login", "help", "quit", "version"];

/// Per-connection ServerQuery session state (transport-agnostic).
#[derive(Debug, Default)]
pub struct Session {
    pub remote_ip: String,
    pub authed: bool,
    pub username: String,
    pub principal: IntegrationPrincipal,
    pub authorization_model: String,
    /// When true (SSH transport), `NOXA_AUTHORIZATION_MODEL=roles-v1` must be
    /// negotiated on the channel before `login` or protected commands succeed.
    pub ssh_model_required: bool,
    pub ssh_model_accepted: bool,
    /// The SSH connection this channel shares; `None` on other transports.
    pub ssh: Option<Arc<crate::ssh::SshTransport>>,
}

impl Session {
    pub fn new(remote_ip: impl Into<String>) -> Self {
        Self {
            remote_ip: remote_ip.into(),
            ..Self::default()
        }
    }
}

/// Configuration knobs for [`Server`]. Zero values fall back to Go defaults.
#[derive(Clone)]
pub struct ServerConfigOptions {
    pub addr: String,
    pub version: String,
    pub max_conns: usize,
    pub idle_timeout: Duration,
    pub max_line_length: usize,
    pub response_write_timeout: Duration,
    pub max_login_failures: usize,
    pub lockout_duration: Duration,
    pub login_failure_ttl: Duration,
    pub max_login_failure_entries: usize,
    pub max_concurrent_login_kdf: usize,
    pub allowed_prefixes: Vec<IpNet>,
    pub login_now: Option<Arc<dyn Fn() -> Time + Send + Sync>>,
}

impl Default for ServerConfigOptions {
    fn default() -> Self {
        Self {
            addr: String::new(),
            version: noxa_version::string(),
            max_conns: 10,
            idle_timeout: Duration::from_secs(5 * 60),
            max_line_length: DEFAULT_MAX_LINE_LENGTH,
            response_write_timeout: DEFAULT_RESPONSE_WRITE_TIMEOUT,
            max_login_failures: DEFAULT_LOGIN_FAILURE_MAX_FAILURES,
            lockout_duration: DEFAULT_LOGIN_FAILURE_LOCKOUT,
            login_failure_ttl: DEFAULT_LOGIN_FAILURE_TTL,
            max_login_failure_entries: DEFAULT_LOGIN_FAILURE_MAX_ENTRIES,
            max_concurrent_login_kdf: DEFAULT_LOGIN_FAILURE_MAX_CONCURRENT_KDF,
            allowed_prefixes: Vec::new(),
            login_now: None,
        }
    }
}

struct ConnRegistry {
    closed: bool,
    active: HashMap<u64, String>,
    by_source: HashMap<String, usize>,
}

/// ServerQuery TCP/TLS listener and command dispatcher.
pub struct Server {
    backend: Option<Arc<dyn QueryBackend>>,
    cfg: ServerConfigOptions,

    next_conn_id: AtomicU64,
    registry: Mutex<ConnRegistry>,
    active_tasks: AtomicU64,
    drain_notify: Notify,
    stop_tx: watch::Sender<bool>,

    limiter_mu: Mutex<Option<Arc<LoginFailureLimiter>>>,
    metrics_mu: Mutex<Arc<dyn Sink>>,
}

#[derive(Default)]
struct DeliveryOutcome {
    write_started: bool,
    delivered: bool,
}

pub(crate) async fn wait_stopped(stop_rx: &mut watch::Receiver<bool>) {
    let _ = stop_rx.wait_for(|&stopped| stopped).await;
}

impl Server {
    /// Constructs a new ServerQuery [`Server`] with default limits.
    pub fn new(addr: impl Into<String>, backend: Option<Arc<dyn QueryBackend>>) -> Arc<Self> {
        let cfg = ServerConfigOptions {
            addr: addr.into(),
            ..ServerConfigOptions::default()
        };
        Self::with_options(cfg, backend)
    }

    /// Constructs a new ServerQuery [`Server`] with custom options.
    pub fn with_options(
        mut cfg: ServerConfigOptions,
        backend: Option<Arc<dyn QueryBackend>>,
    ) -> Arc<Self> {
        if cfg.max_conns == 0 {
            cfg.max_conns = 10;
        }
        let (stop_tx, _) = watch::channel(false);
        Arc::new(Self {
            backend,
            cfg,
            next_conn_id: AtomicU64::new(1),
            registry: Mutex::new(ConnRegistry {
                closed: false,
                active: HashMap::new(),
                by_source: HashMap::new(),
            }),
            active_tasks: AtomicU64::new(0),
            drain_notify: Notify::new(),
            stop_tx,
            limiter_mu: Mutex::new(None),
            metrics_mu: Mutex::new(Arc::new(Noop)),
        })
    }

    fn is_stopped(&self) -> bool {
        *self.stop_tx.borrow()
    }

    pub(crate) fn subscribe_stop(&self) -> watch::Receiver<bool> {
        self.stop_tx.subscribe()
    }

    pub fn addr(&self) -> &str {
        &self.cfg.addr
    }

    pub fn version(&self) -> &str {
        &self.cfg.version
    }

    pub fn banner(&self) -> String {
        format!("NOXA ServerQuery {}", self.cfg.version)
    }

    pub fn banner_hint(&self) -> &'static str {
        "type 'help' for a list of commands"
    }

    pub fn greeting(&self) -> String {
        format!("{}\n{}\n", self.banner(), self.banner_hint())
    }

    pub fn max_conns(&self) -> usize {
        self.cfg.max_conns
    }

    pub fn idle_timeout(&self) -> Duration {
        self.cfg.idle_timeout
    }

    pub fn max_login_failures(&self) -> usize {
        self.cfg.max_login_failures
    }

    pub fn set_metrics(&self, sink: Arc<dyn Sink>) {
        *self.metrics_mu.lock().expect("metrics lock") = sink;
    }

    pub fn set_login_limiter(&self, limiter: Arc<LoginFailureLimiter>) {
        *self.limiter_mu.lock().expect("limiter lock") = Some(limiter);
    }

    pub fn metrics_sink(&self) -> Arc<dyn Sink> {
        Arc::clone(&self.metrics_mu.lock().expect("metrics lock"))
    }

    pub fn login_failure_limiter(&self) -> Arc<LoginFailureLimiter> {
        let mut guard = self.limiter_mu.lock().expect("limiter lock");
        if let Some(lim) = guard.as_ref() {
            return Arc::clone(lim);
        }
        let lim = LoginFailureLimiter::new(LoginFailureLimiterConfig {
            max_failures: self.cfg.max_login_failures,
            lockout_duration: self.cfg.lockout_duration,
            failure_ttl: self.cfg.login_failure_ttl,
            max_entries: self.cfg.max_login_failure_entries,
            max_concurrent_kdf: self.cfg.max_concurrent_login_kdf,
            now: self.cfg.login_now.clone(),
        });
        *guard = Some(Arc::clone(&lim));
        lim
    }

    pub fn login_allowed(&self, scope: &str) -> bool {
        self.login_failure_limiter().allowed(scope)
    }

    pub fn reserve_login_attempt(&self, scopes: &[&str]) -> Option<LoginAttempt> {
        self.login_failure_limiter().reserve(scopes)
    }

    pub fn record_login_failure(&self, scope: &str) {
        self.login_failure_limiter().record_failure(&[scope]);
    }

    pub fn clear_login_failures(&self, scope: &str) {
        self.login_failure_limiter().clear(&[scope]);
    }

    pub fn record_auth_failure(&self, transport: &str, reason: &str) {
        self.metrics_sink().inc_auth_failure(transport, reason);
    }

    pub fn active_connections(&self) -> usize {
        self.registry.lock().expect("registry lock").active.len()
    }

    /// Reports whether `remote` is permitted by `allowed_prefixes`.
    /// IPv4-mapped IPv6 addresses (`::ffff:a.b.c.d`) are unmapped first.
    pub fn source_allowed(&self, remote: SocketAddr) -> bool {
        if self.cfg.allowed_prefixes.is_empty() {
            return true;
        }
        let ip = match remote.ip() {
            IpAddr::V4(v4) => IpAddr::V4(v4),
            IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(IpAddr::V6(v6), IpAddr::V4),
        };
        self.cfg.allowed_prefixes.iter().any(|p| p.contains(&ip))
    }

    /// Registers an active connection slot. Returns `Ok(Some(id))` if admitted,
    /// `Ok(None)` if capacity is exceeded, or `Err(())` if closed.
    pub(crate) fn register_conn(&self, remote: &str) -> Result<Option<u64>, ()> {
        let source = source_address_key(host_only(remote));
        let mut reg = self.registry.lock().expect("registry lock");
        if reg.closed {
            return Err(());
        }
        let max_conns = self.cfg.max_conns;
        let per_source = MAX_QUERY_CONNS_PER_SOURCE.min(max_conns);
        let cur_source = reg.by_source.get(&source).copied().unwrap_or(0);
        if reg.active.len() >= max_conns || (per_source > 0 && cur_source >= per_source) {
            return Ok(None);
        }
        let id = self.next_conn_id.fetch_add(1, Ordering::Relaxed);
        reg.active.insert(id, source.clone());
        *reg.by_source.entry(source).or_insert(0) += 1;
        // Increment active_tasks under registry lock so close() cannot observe
        // active_tasks == 0 after admitting a connection.
        self.active_tasks.fetch_add(1, Ordering::SeqCst);
        Ok(Some(id))
    }

    pub(crate) fn unregister_conn(&self, id: u64) {
        let removed = {
            let mut reg = self.registry.lock().expect("registry lock");
            if let Some(source) = reg.active.remove(&id) {
                if let Some(count) = reg.by_source.get_mut(&source) {
                    if *count <= 1 {
                        reg.by_source.remove(&source);
                    } else {
                        *count -= 1;
                    }
                }
                true
            } else {
                false
            }
        };
        if removed && self.active_tasks.fetch_sub(1, Ordering::SeqCst) == 1 {
            self.drain_notify.notify_waiters();
        }
    }

    pub(crate) fn role_backend(&self) -> Option<&Arc<dyn QueryBackend>> {
        self.backend
            .as_ref()
            .filter(|b| b.role_integrations_enabled())
    }

    /// Binds `self.addr()` and serves plain TCP connections until `close()` is
    /// called or `stop_rx` fires.
    pub async fn start(self: &Arc<Self>) -> io::Result<()> {
        let listener = noxa_traffic::listen::bind_tcp(&self.cfg.addr).await?;
        info!(addr = %self.cfg.addr, "ServerQuery listener started");
        self.serve_listener(listener).await
    }

    /// Serves plain TCP connections on an already-bound [`TcpListener`].
    pub async fn serve_listener(self: &Arc<Self>, listener: TcpListener) -> io::Result<()> {
        self.serve_listener_inner(listener, None).await
    }

    /// Serves TLS 1.3+ connections on an already-bound [`TcpListener`].
    pub async fn serve_tls_listener(
        self: &Arc<Self>,
        listener: TcpListener,
        acceptor: TlsAcceptor,
    ) -> io::Result<()> {
        self.serve_listener_inner(listener, Some(acceptor)).await
    }

    async fn serve_listener_inner(
        self: &Arc<Self>,
        listener: TcpListener,
        tls: Option<TlsAcceptor>,
    ) -> io::Result<()> {
        let mut stop_rx = self.stop_tx.subscribe();
        if self.is_stopped() {
            return Ok(());
        }
        loop {
            let accept_res = tokio::select! {
                biased;
                _ = wait_stopped(&mut stop_rx) => return Ok(()),
                res = listener.accept() => res,
            };
            let (mut stream, peer) = match accept_res {
                Ok((stream, peer)) => (stream, canonical(peer)),
                Err(e) => {
                    if self.is_stopped() {
                        return Ok(());
                    }
                    return Err(e);
                }
            };

            if !self.source_allowed(peer) {
                warn!(remote = %peer, "query connection refused: source not in query_allowed_cidrs");
                drop(stream);
                continue;
            }

            let conn_id = match self.register_conn(&peer.to_string()) {
                Err(()) => {
                    drop(stream);
                    return Ok(());
                }
                Ok(None) => {
                    warn!(remote = %peer, "query connection refused: too many connections");
                    let _ = timeout(
                        Duration::from_secs(2),
                        stream.write_all(
                            error_line(ERR_TOO_MANY_CONNECTIONS, "too many connections").as_bytes(),
                        ),
                    )
                    .await;
                    let _ = stream.shutdown().await;
                    continue;
                }
                Ok(Some(id)) => id,
            };

            let srv = Arc::clone(self);
            let tls_clone = tls.clone();
            tokio::spawn(async move {
                let _guard = TaskGuard {
                    srv: Arc::clone(&srv),
                    conn_id,
                };
                debug!(remote = %peer, "query connection accepted");
                let remote_ip = host_only(&peer.to_string()).to_string();
                if let Some(acceptor) = tls_clone {
                    let mut task_stop_rx = srv.stop_tx.subscribe();
                    let hs = tokio::select! {
                        biased;
                        _ = wait_stopped(&mut task_stop_rx) => return,
                        res = timeout(PRE_AUTH_TIMEOUT, acceptor.accept(stream)) => res,
                    };
                    match hs {
                        Ok(Ok(tls_stream)) => {
                            srv.serve_stream(tls_stream, remote_ip).await;
                        }
                        Ok(Err(e)) => {
                            debug!(remote = %peer, error = %e, "query TLS handshake failed");
                        }
                        Err(_) => {
                            debug!(remote = %peer, "query TLS handshake timed out");
                        }
                    }
                } else {
                    srv.serve_stream(stream, remote_ip).await;
                }
            });
        }
    }

    /// Stops accepting new connections, cancels all active sessions, and waits
    /// for them to exit. Safe to call multiple times.
    pub async fn close(&self) {
        {
            let mut reg = self.registry.lock().expect("registry lock");
            reg.closed = true;
        }
        self.stop_tx.send_replace(true);
        loop {
            let notified = self.drain_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.active_tasks.load(Ordering::SeqCst) == 0 {
                break;
            }
            notified.await;
        }
    }

    /// Serves a single accepted stream (greeting banner + command loop).
    pub async fn serve_stream<S>(&self, stream: S, remote_ip: String)
    where
        S: AsyncRead + AsyncWrite + Unpin + Send,
    {
        let (read_half, mut write_half) = tokio::io::split(stream);
        let greeting = self.greeting();
        if !self.write_bounded(&mut write_half, &greeting).await {
            return;
        }
        let mut reader = BufReader::new(read_half);
        let mut sess = Session::new(remote_ip);
        self.run_session(&mut reader, &mut write_half, &mut sess)
            .await;
        let mut stop_rx = self.stop_tx.subscribe();
        tokio::select! {
            biased;
            _ = wait_stopped(&mut stop_rx) => {}
            _ = timeout(Duration::from_secs(2), write_half.shutdown()) => {}
        }
    }

    /// Runs the transport-agnostic command loop on `reader` / `writer` with
    /// pre-auth timeout, idle timeout, bounded line reading, and shutdown
    /// awareness.
    pub async fn run_session<R, W>(
        &self,
        reader: &mut BufReader<R>,
        writer: &mut W,
        sess: &mut Session,
    ) where
        R: AsyncRead + Unpin + Send,
        W: AsyncWrite + Unpin + Send,
    {
        let mut stop_rx = self.stop_tx.subscribe();
        let mut auth_deadline = if !sess.authed {
            Some(Instant::now() + PRE_AUTH_TIMEOUT)
        } else {
            None
        };

        loop {
            let read_timeout = if let Some(transport) = &sess.ssh {
                // SSH channels share one deadline, owned by the connection.
                let idle = self.cfg.idle_timeout;
                transport.arm(match auth_deadline {
                    None => idle,
                    Some(at) => {
                        let rem = at.saturating_duration_since(Instant::now());
                        if rem.is_zero() {
                            return;
                        }
                        if idle.is_zero() { rem } else { idle.min(rem) }
                    }
                });
                None
            } else if !sess.authed {
                if let Some(deadline) = auth_deadline {
                    let now = Instant::now();
                    if now >= deadline {
                        return;
                    }
                    let rem = deadline - now;
                    if !self.cfg.idle_timeout.is_zero() && self.cfg.idle_timeout < rem {
                        Some(self.cfg.idle_timeout)
                    } else {
                        Some(rem)
                    }
                } else {
                    (!self.cfg.idle_timeout.is_zero()).then_some(self.cfg.idle_timeout)
                }
            } else {
                (!self.cfg.idle_timeout.is_zero()).then_some(self.cfg.idle_timeout)
            };

            let read_res = if let Some(dur) = read_timeout {
                tokio::select! {
                    biased;
                    _ = wait_stopped(&mut stop_rx) => return,
                    res = timeout(dur, read_query_line(reader, self.cfg.max_line_length)) => {
                        match res {
                            Ok(inner) => inner,
                            Err(_) => return,
                        }
                    }
                }
            } else {
                tokio::select! {
                    biased;
                    _ = wait_stopped(&mut stop_rx) => return,
                    inner = read_query_line(reader, self.cfg.max_line_length) => inner,
                }
            };

            let line = match read_res {
                Ok(l) => l,
                Err(LineReadError::TooLong) => {
                    let _ = self
                        .write_bounded(writer, &error_line(ERR_INVALID_PARAMETER, "line too long"))
                        .await;
                    return;
                }
                Err(LineReadError::Eof) => return,
                Err(LineReadError::Io(e)) => {
                    debug!(error = %e, "query read error");
                    return;
                }
            };

            let line = line.trim_end_matches(['\r', '\n']);
            if line.is_empty() {
                continue;
            }
            if self.is_stopped() {
                return;
            }
            let was_authed = sess.authed;
            let keep_open = if !was_authed {
                if let Some(deadline) = auth_deadline {
                    let now = Instant::now();
                    if now >= deadline {
                        return;
                    }
                    let rem = deadline - now;
                    tokio::select! {
                        biased;
                        _ = wait_stopped(&mut stop_rx) => false,
                        res = timeout(rem, self.execute(sess, writer, line)) => res.unwrap_or(false),
                    }
                } else {
                    tokio::select! {
                        biased;
                        _ = wait_stopped(&mut stop_rx) => false,
                        keep = self.execute(sess, writer, line) => keep,
                    }
                }
            } else {
                tokio::select! {
                    biased;
                    _ = wait_stopped(&mut stop_rx) => false,
                    keep = self.execute(sess, writer, line) => keep,
                }
            };
            if !keep_open {
                return;
            }
            if sess.authed {
                auth_deadline = None;
            } else if was_authed {
                // Re-arm pre-auth timeout whenever authentication is cleared
                // (e.g. `logout`, failed re-login, or `IntegrationDenied`).
                auth_deadline = Some(Instant::now() + PRE_AUTH_TIMEOUT);
            }
        }
    }

    /// Parses and executes one command line, writing the reply to `writer`.
    /// Returns `false` when the connection must close (`quit` or write error).
    pub async fn execute<W: AsyncWrite + Unpin + Send>(
        &self,
        sess: &mut Session,
        writer: &mut W,
        line: &str,
    ) -> bool {
        let cmd = parse_command(line);
        if cmd.name.is_empty() {
            return true;
        }
        let transport = sess.ssh.clone();
        let _serial = match &transport {
            Some(transport) => Some(transport.commands.lock().await),
            None => None,
        };
        if !sess.authed && !NO_AUTH_COMMANDS.contains(&cmd.name.as_str()) {
            return self
                .write_bounded(
                    writer,
                    &error_line(ERR_INSUFFICIENT_PERMISSIONS, "not logged in"),
                )
                .await;
        }

        match cmd.name.as_str() {
            "login" => return self.cmd_login(sess, writer, &cmd).await,
            "logout" => {
                sess.authed = false;
                sess.username.clear();
                sess.principal = IntegrationPrincipal::default();
                sess.authorization_model.clear();
                return self.write_bounded(writer, &error_line(ERR_OK, "ok")).await;
            }
            "quit" => {
                let _ = self.write_bounded(writer, &error_line(ERR_OK, "ok")).await;
                return false;
            }
            "help" => {
                let text = format!("{ROLE_HELP_TEXT}{}", error_line(ERR_OK, "ok"));
                return self.write_bounded(writer, &text).await;
            }
            "version" => {
                let text = format!("version={}\n{}", self.cfg.version, error_line(ERR_OK, "ok"));
                return self.write_bounded(writer, &text).await;
            }
            _ => {}
        }

        let Some(backend) = self.role_backend() else {
            return self
                .write_bounded(
                    writer,
                    &error_line(ERR_SERVER_ERROR, "roles-v1 integration backend unavailable"),
                )
                .await;
        };

        if sess.authorization_model != AUTHORIZATION_MODEL_ROLES_V1 {
            let msg = if sess.ssh_model_required {
                SSH_AUTHORIZATION_MODEL_UPGRADE
            } else {
                AUTHORIZATION_MODEL_UPGRADE
            };
            return self
                .write_bounded(writer, &error_line(ERR_INSUFFICIENT_PERMISSIONS, msg))
                .await;
        }

        self.execute_role_command(sess, writer, Arc::clone(backend), &cmd)
            .await
    }

    pub(crate) async fn write_bounded<W: AsyncWrite + Unpin + Send>(
        &self,
        writer: &mut W,
        text: &str,
    ) -> bool {
        let mut stop_rx = self.stop_tx.subscribe();
        let dur = if self.cfg.response_write_timeout.is_zero() {
            DEFAULT_RESPONSE_WRITE_TIMEOUT
        } else {
            self.cfg.response_write_timeout
        };
        tokio::select! {
            biased;
            _ = wait_stopped(&mut stop_rx) => false,
            res = timeout(dur, async {
                writer.write_all(text.as_bytes()).await?;
                writer.flush().await
            }) => matches!(res, Ok(Ok(()))),
        }
    }

    async fn deliver_bounded_payload<W: AsyncWrite + Unpin + Send>(
        &self,
        writer: &mut W,
        payload: &str,
        outcome: &mut DeliveryOutcome,
    ) -> Result<(), BackendError> {
        if payload.len() > MAX_INTEGRATION_RESPONSE_BYTES {
            return Err(BackendError::ResponseTooLarge);
        }
        outcome.write_started = true;
        if self.write_bounded(writer, payload).await {
            outcome.delivered = true;
            Ok(())
        } else {
            Err(BackendError::Canceled)
        }
    }

    async fn deliver_json_payload<W: AsyncWrite + Unpin + Send>(
        &self,
        writer: &mut W,
        json_text: &str,
        outcome: &mut DeliveryOutcome,
    ) -> Result<(), BackendError> {
        let response = format_json_response(json_text)?;
        self.deliver_bounded_payload(writer, &response, outcome)
            .await
    }

    async fn cmd_login<W: AsyncWrite + Unpin + Send>(
        &self,
        sess: &mut Session,
        writer: &mut W,
        cmd: &Command,
    ) -> bool {
        // Every login attempt clears prior identity and negotiated model.
        sess.authed = false;
        sess.username.clear();
        sess.principal = IntegrationPrincipal::default();
        sess.authorization_model.clear();

        let Some(backend) = self.role_backend() else {
            return self
                .write_bounded(
                    writer,
                    &error_line(ERR_SERVER_ERROR, "roles-v1 integration backend unavailable"),
                )
                .await;
        };

        if sess.ssh_model_required && !sess.ssh_model_accepted {
            return self
                .write_bounded(
                    writer,
                    &error_line(
                        ERR_INSUFFICIENT_PERMISSIONS,
                        SSH_AUTHORIZATION_MODEL_UPGRADE,
                    ),
                )
                .await;
        }

        let expected_model = format!("authorization_model={AUTHORIZATION_MODEL_ROLES_V1}");
        if cmd.positional.len() != 3 || cmd.positional[2] != expected_model {
            return self
                .write_bounded(
                    writer,
                    &error_line(ERR_INSUFFICIENT_PERMISSIONS, AUTHORIZATION_MODEL_UPGRADE),
                )
                .await;
        }

        let unique_id = &cmd.positional[0];
        let password = &cmd.positional[1];
        let transport = if sess.ssh_model_required {
            "ssh"
        } else {
            "query"
        };
        let source_scope = login_failure_scope(
            &format!("{transport}:{}", source_address_key(&sess.remote_ip)),
            "",
        );
        let principal_scope = login_failure_scope(transport, unique_id);
        let account_scope = account_password_scope(unique_id);

        let scope_refs: Vec<&str> = if transport == "ssh" {
            vec![&source_scope, &principal_scope, &account_scope]
        } else {
            vec![&source_scope, &principal_scope]
        };

        let Some(attempt) = self.reserve_login_attempt(&scope_refs) else {
            self.record_auth_failure(transport, "locked_out");
            return self
                .write_bounded(
                    writer,
                    &error_line(ERR_LOGIN_FAILED, "too many failed logins, try again later"),
                )
                .await;
        };

        match backend
            .authenticate_integration(unique_id, password, &sess.remote_ip)
            .await
        {
            Ok(p) => {
                let success_scopes: Vec<&str> = if transport == "ssh" {
                    vec![&principal_scope, &account_scope]
                } else {
                    vec![&principal_scope]
                };
                attempt.succeed(&success_scopes);
                sess.authed = true;
                sess.username = p.unique_id().to_string();
                sess.principal = p;
                sess.authorization_model = AUTHORIZATION_MODEL_ROLES_V1.to_string();
                let resp = format!(
                    "authorization_model={}\n{}",
                    sess.authorization_model,
                    error_line(ERR_OK, "ok")
                );
                self.write_bounded(writer, &resp).await
            }
            Err(BackendError::IntegrationDenied) => {
                attempt.fail();
                self.record_auth_failure(transport, "invalid_credentials");
                self.write_bounded(
                    writer,
                    &error_line(ERR_LOGIN_FAILED, "invalid loginname or password"),
                )
                .await
            }
            Err(err) => {
                attempt.cancel();
                warn!(error = %err, "query integration login error");
                self.write_bounded(
                    writer,
                    &error_line(ERR_SERVER_ERROR, "integration authentication unavailable"),
                )
                .await
            }
        }
    }

    async fn execute_role_command<W: AsyncWrite + Unpin + Send>(
        &self,
        sess: &mut Session,
        writer: &mut W,
        backend: Arc<dyn QueryBackend>,
        cmd: &Command,
    ) -> bool {
        if !command_allowed_by_scope(&sess.principal, &cmd.name) {
            return self
                .write_bounded(
                    writer,
                    &error_line(
                        ERR_INSUFFICIENT_PERMISSIONS,
                        "command outside this integration's scopes",
                    ),
                )
                .await;
        }

        match cmd.name.as_str() {
            "messagebulkdelete" | "integrationscopes" | "integrationscopesset" => {
                self.execute_role_bots(sess, writer, &backend, cmd).await
            }
            "medialimits" | "medialimitsset" => {
                self.execute_role_media_limits(sess, writer, &backend, cmd)
                    .await
            }
            "customquery" | "customchange" => {
                self.execute_role_custom_metadata(sess, writer, &backend, cmd)
                    .await
            }
            "servertextset" => self.execute_role_text(sess, writer, &backend, cmd).await,
            "broadcast" => {
                self.execute_role_broadcast(sess, writer, &backend, cmd)
                    .await
            }
            "ingressshield" | "ingressshieldset" => {
                self.execute_role_ingress_shield(sess, writer, &backend, cmd)
                    .await
            }
            "chatfilterquery" | "chatfilterset" => {
                self.execute_role_filters(sess, writer, &backend, cmd).await
            }
            "serverconfigset" => self.execute_role_config(sess, writer, &backend, cmd).await,
            "rulesquery" => self.execute_role_rules(sess, writer, &backend, cmd).await,
            "complaintquery" | "complaintclear" => {
                self.execute_role_complaints(sess, writer, &backend, cmd)
                    .await
            }
            "auditquery" => self.execute_role_audit(sess, writer, &backend, cmd).await,
            "serverinfo" | "clientinfo" | "serverconfig" => {
                self.execute_role_metadata(sess, writer, &backend, cmd)
                    .await
            }
            "banquery" => {
                self.execute_role_ban_query(sess, writer, &backend, cmd)
                    .await
            }
            "devicelist" | "devicerevoke" | "devicereset" => {
                self.execute_role_devices(sess, writer, &backend, cmd).await
            }
            "memberkick" | "memberban" => {
                self.execute_role_member_removal(sess, writer, &backend, cmd)
                    .await
            }
            "memberdisconnect" => {
                self.execute_role_member_disconnect(sess, writer, &backend, cmd)
                    .await
            }
            "membermove" => {
                self.execute_role_member_move(sess, writer, &backend, cmd)
                    .await
            }
            "membervoice" => {
                self.execute_role_voice_moderation(sess, writer, &backend, cmd)
                    .await
            }
            "channelquery" | "channelchange" => {
                self.execute_role_channel(sess, writer, &backend, cmd).await
            }
            "rolemembers" | "accesscheck" => {
                self.execute_role_inspection(sess, writer, &backend, cmd)
                    .await
            }
            "rolelist" | "rolechange" => {
                self.execute_role_management(sess, writer, &backend, cmd)
                    .await
            }
            _ => self.execute_role_read(sess, writer, &backend, cmd).await,
        }
    }

    async fn execute_role_read<W: AsyncWrite + Unpin + Send>(
        &self,
        sess: &mut Session,
        writer: &mut W,
        backend: &Arc<dyn QueryBackend>,
        cmd: &Command,
    ) -> bool {
        if !matches!(
            cmd.name.as_str(),
            "clientlist" | "channellist" | "channelinfo"
        ) {
            return self
                .write_bounded(
                    writer,
                    &error_line(
                        ERR_INSUFFICIENT_PERMISSIONS,
                        "command unavailable with roles-v1 authorization",
                    ),
                )
                .await;
        }
        let mut channel_id = 0i64;
        if cmd.name == "channelinfo" {
            let parsed = cmd
                .args
                .get("cid")
                .and_then(|v| v.parse::<i64>().ok())
                .unwrap_or(0);
            if parsed <= 0 {
                return self
                    .write_bounded(
                        writer,
                        &error_line(ERR_INVALID_PARAMETER, "usage: channelinfo cid=<id>"),
                    )
                    .await;
            }
            channel_id = parsed;
        }

        let cmd_name = cmd.name.clone();
        let principal = sess.principal.clone();
        let mut outcome = DeliveryOutcome::default();
        let outcome_ref = &mut outcome;
        let writer_ref = &mut *writer;

        let op = timeout(
            Duration::from_secs(10),
            backend.with_integration_snapshot(
                &principal,
                Box::new(move |snapshot: TreeSnapshot| {
                    Box::pin(async move {
                        let rendered = render_snapshot_command(&cmd_name, channel_id, &snapshot)?;
                        self.deliver_bounded_payload(writer_ref, &rendered, outcome_ref)
                            .await
                    })
                }),
            ),
        )
        .await;

        self.finish_delivered_read(sess, writer, op, outcome).await
    }

    async fn deliver_json<W: AsyncWrite + Unpin + Send>(
        &self,
        sess: &mut Session,
        writer: &mut W,
        json_text: String,
    ) -> bool {
        match format_json_response(&json_text) {
            Ok(response) => self.write_bounded(writer, &response).await,
            Err(err) => self.integration_error(sess, writer, err).await,
        }
    }

    async fn execute_role_management<W: AsyncWrite + Unpin + Send>(
        &self,
        sess: &mut Session,
        writer: &mut W,
        backend: &Arc<dyn QueryBackend>,
        cmd: &Command,
    ) -> bool {
        let Some(b) = backend.role_management() else {
            return self
                .write_bounded(
                    writer,
                    &error_line(ERR_INSUFFICIENT_PERMISSIONS, "role management unavailable"),
                )
                .await;
        };
        let principal = sess.principal.clone();
        if cmd.name == "rolelist" {
            let mut channel_id = 0i64;
            if let Some(v) = cmd.args.get("cid").filter(|s| !s.is_empty()) {
                match v.parse::<i64>() {
                    Ok(n) if n >= 0 => channel_id = n,
                    _ => {
                        return self
                            .write_bounded(
                                writer,
                                &error_line(
                                    ERR_INVALID_PARAMETER,
                                    "usage: rolelist [cid=<channel_id>]",
                                ),
                            )
                            .await;
                    }
                }
            }
            let mut outcome = DeliveryOutcome::default();
            let outcome_ref = &mut outcome;
            let writer_ref = &mut *writer;
            let res = timeout(
                Duration::from_secs(10),
                b.with_integration_role_state(
                    &principal,
                    channel_id,
                    Box::new(move |state| {
                        Box::pin(async move {
                            let encoded = encode_wire_json(&state).map_err(BackendError::Other)?;
                            self.deliver_json_payload(writer_ref, &encoded, outcome_ref)
                                .await
                        })
                    }),
                ),
            )
            .await;
            return self.finish_delivered_read(sess, writer, res, outcome).await;
        }

        let Some(data) = cmd.args.get("data") else {
            return self
                .write_bounded(
                    writer,
                    &error_line(
                        ERR_INVALID_PARAMETER,
                        "rolechange requires data=<escaped JSON> with expected_revision",
                    ),
                )
                .await;
        };
        let Ok(change) = decode_role_request::<RoleChange>(data) else {
            return self
                .write_bounded(
                    writer,
                    &error_line(
                        ERR_INVALID_PARAMETER,
                        "rolechange requires data=<escaped JSON> with expected_revision",
                    ),
                )
                .await;
        };
        if change.expected_revision <= 0 {
            return self
                .write_bounded(
                    writer,
                    &error_line(
                        ERR_INVALID_PARAMETER,
                        "rolechange requires data=<escaped JSON> with expected_revision",
                    ),
                )
                .await;
        }
        let res = timeout(
            Duration::from_secs(30),
            b.change_integration_roles(&principal, change),
        )
        .await;
        self.finish_commit_json(sess, writer, res, |r| encode_wire_json(&r))
            .await
    }

    async fn execute_role_inspection<W: AsyncWrite + Unpin + Send>(
        &self,
        sess: &mut Session,
        writer: &mut W,
        backend: &Arc<dyn QueryBackend>,
        cmd: &Command,
    ) -> bool {
        let Some(b) = backend.role_inspection() else {
            return self
                .write_bounded(
                    writer,
                    &error_line(ERR_INSUFFICIENT_PERMISSIONS, "role inspection unavailable"),
                )
                .await;
        };
        let principal = sess.principal.clone();
        let data = cmd.args.get("data").map(String::as_str).unwrap_or("");
        if cmd.name == "rolemembers" {
            let Ok(q) = decode_member_query(data) else {
                return self
                    .write_bounded(
                        writer,
                        &error_line(
                            ERR_INVALID_PARAMETER,
                            "expected one data=<escaped JSON> with a positive expected_revision",
                        ),
                    )
                    .await;
            };
            if q.expected_revision <= 0
                || q.channel_id < 0
                || q.after_id < 0
                || q.search.len() > 100
            {
                return self
                    .write_bounded(
                        writer,
                        &error_line(
                            ERR_INVALID_PARAMETER,
                            "expected one data=<escaped JSON> with a positive expected_revision",
                        ),
                    )
                    .await;
            }
            let mut outcome = DeliveryOutcome::default();
            let outcome_ref = &mut outcome;
            let writer_ref = &mut *writer;
            let res = timeout(
                Duration::from_secs(10),
                b.with_integration_role_members(
                    &principal,
                    q,
                    Box::new(move |page| {
                        Box::pin(async move {
                            let encoded = serde_json::to_string(&page)
                                .map_err(|e| BackendError::Other(e.to_string()))?;
                            self.deliver_json_payload(writer_ref, &encoded, outcome_ref)
                                .await
                        })
                    }),
                ),
            )
            .await;
            return self.finish_delivered_read(sess, writer, res, outcome).await;
        }

        let Ok(check) = decode_role_request::<AccessCheck>(data) else {
            return self
                .write_bounded(
                    writer,
                    &error_line(
                        ERR_INVALID_PARAMETER,
                        "expected one data=<escaped JSON> with a positive expected_revision",
                    ),
                )
                .await;
        };
        if check.expected_revision <= 0
            || check.channel_id < 0
            || check.user_id < 0
            || check.capability.as_str().is_empty()
        {
            return self
                .write_bounded(
                    writer,
                    &error_line(
                        ERR_INVALID_PARAMETER,
                        "expected one data=<escaped JSON> with a positive expected_revision",
                    ),
                )
                .await;
        }
        let mut outcome = DeliveryOutcome::default();
        let outcome_ref = &mut outcome;
        let writer_ref = &mut *writer;
        let res = timeout(
            Duration::from_secs(10),
            b.with_integration_access_check(
                &principal,
                check,
                Box::new(move |result| {
                    Box::pin(async move {
                        let encoded = encode_wire_json(&result).map_err(BackendError::Other)?;
                        self.deliver_json_payload(writer_ref, &encoded, outcome_ref)
                            .await
                    })
                }),
            ),
        )
        .await;
        self.finish_delivered_read(sess, writer, res, outcome).await
    }

    async fn execute_role_channel<W: AsyncWrite + Unpin + Send>(
        &self,
        sess: &mut Session,
        writer: &mut W,
        backend: &Arc<dyn QueryBackend>,
        cmd: &Command,
    ) -> bool {
        let Some(b) = backend.role_channels() else {
            return self
                .write_bounded(
                    writer,
                    &error_line(
                        ERR_INSUFFICIENT_PERMISSIONS,
                        "role channel management unavailable",
                    ),
                )
                .await;
        };
        let principal = sess.principal.clone();
        let data = cmd.args.get("data").map(String::as_str).unwrap_or("");
        if cmd.name == "channelquery" {
            let Ok(req) = decode_role_request::<RoleChannelQuery>(data) else {
                return self
                    .write_bounded(
                        writer,
                        &error_line(
                            ERR_INVALID_PARAMETER,
                            "channelquery requires data=<escaped JSON> with kind and optional channel_id",
                        ),
                    )
                    .await;
            };
            if req.kind.as_str().is_empty() || req.channel_id < 0 {
                return self
                    .write_bounded(
                        writer,
                        &error_line(
                            ERR_INVALID_PARAMETER,
                            "channelquery requires data=<escaped JSON> with kind and optional channel_id",
                        ),
                    )
                    .await;
            }
            let mut outcome = DeliveryOutcome::default();
            let outcome_ref = &mut outcome;
            let writer_ref = &mut *writer;
            let res = timeout(
                Duration::from_secs(10),
                b.with_integration_channel_state(
                    &principal,
                    req,
                    Box::new(move |state| {
                        Box::pin(async move {
                            let encoded = encode_wire_json(&state).map_err(BackendError::Other)?;
                            self.deliver_json_payload(writer_ref, &encoded, outcome_ref)
                                .await
                        })
                    }),
                ),
            )
            .await;
            return self.finish_delivered_read(sess, writer, res, outcome).await;
        }

        let Ok(req) = decode_role_request::<RoleChannelChange>(data) else {
            return self
                .write_bounded(
                    writer,
                    &error_line(
                        ERR_INVALID_PARAMETER,
                        "channelchange requires data=<escaped JSON> with expected_revision",
                    ),
                )
                .await;
        };
        if req.expected_revision <= 0 {
            return self
                .write_bounded(
                    writer,
                    &error_line(
                        ERR_INVALID_PARAMETER,
                        "channelchange requires data=<escaped JSON> with expected_revision",
                    ),
                )
                .await;
        }
        let res = timeout(
            Duration::from_secs(30),
            b.change_integration_channel(&principal, req),
        )
        .await;
        self.finish_commit_json(sess, writer, res, |r| encode_wire_json(&r))
            .await
    }

    async fn execute_role_voice_moderation<W: AsyncWrite + Unpin + Send>(
        &self,
        sess: &mut Session,
        writer: &mut W,
        backend: &Arc<dyn QueryBackend>,
        cmd: &Command,
    ) -> bool {
        let Some(b) = backend.role_voice() else {
            return self
                .write_bounded(
                    writer,
                    &error_line(
                        ERR_INSUFFICIENT_PERMISSIONS,
                        "role voice moderation unavailable",
                    ),
                )
                .await;
        };
        let data = cmd.args.get("data").map(String::as_str).unwrap_or("");
        let Ok(req) = decode_role_request::<MemberVoiceSet>(data) else {
            return self
                .write_bounded(
                    writer,
                    &error_line(
                        ERR_INVALID_PARAMETER,
                        "membervoice requires data=<escaped JSON> with client_id, channel_id and muted or deafened",
                    ),
                )
                .await;
        };
        if req.channel_id <= 0
            || req.client_id.is_empty()
            || (req.muted.is_none() && req.deafened.is_none())
        {
            return self
                .write_bounded(
                    writer,
                    &error_line(
                        ERR_INVALID_PARAMETER,
                        "membervoice requires data=<escaped JSON> with client_id, channel_id and muted or deafened",
                    ),
                )
                .await;
        }
        let principal = sess.principal.clone();
        let res = timeout(
            Duration::from_secs(10),
            b.set_integration_member_voice(&principal, req),
        )
        .await;
        self.finish_commit_json(sess, writer, res, |r| encode_wire_json(&r))
            .await
    }

    async fn execute_role_member_move<W: AsyncWrite + Unpin + Send>(
        &self,
        sess: &mut Session,
        writer: &mut W,
        backend: &Arc<dyn QueryBackend>,
        cmd: &Command,
    ) -> bool {
        let Some(b) = backend.role_member_move() else {
            return self
                .write_bounded(
                    writer,
                    &error_line(
                        ERR_INSUFFICIENT_PERMISSIONS,
                        "role member movement unavailable",
                    ),
                )
                .await;
        };
        let data = cmd.args.get("data").map(String::as_str).unwrap_or("");
        let Ok(req) = decode_role_request::<MoveClient>(data) else {
            return self
                .write_bounded(
                    writer,
                    &error_line(
                        ERR_INVALID_PARAMETER,
                        "membermove requires data=<escaped JSON> with client_id and destination channel_id",
                    ),
                )
                .await;
        };
        if req.channel_id <= 0 || req.client_id.is_empty() {
            return self
                .write_bounded(
                    writer,
                    &error_line(
                        ERR_INVALID_PARAMETER,
                        "membermove requires data=<escaped JSON> with client_id and destination channel_id",
                    ),
                )
                .await;
        }
        let principal = sess.principal.clone();
        let ack = req.clone();
        let res = timeout(
            Duration::from_secs(10),
            b.move_integration_member(&principal, req),
        )
        .await
        .map(|inner| inner.map(|()| ack));
        self.finish_commit_json(sess, writer, res, |r| encode_wire_json(&r))
            .await
    }

    async fn execute_role_member_disconnect<W: AsyncWrite + Unpin + Send>(
        &self,
        sess: &mut Session,
        writer: &mut W,
        backend: &Arc<dyn QueryBackend>,
        cmd: &Command,
    ) -> bool {
        let Some(b) = backend.role_member_disconnect() else {
            return self
                .write_bounded(
                    writer,
                    &error_line(
                        ERR_INSUFFICIENT_PERMISSIONS,
                        "role member disconnection unavailable",
                    ),
                )
                .await;
        };
        let data = cmd.args.get("data").map(String::as_str).unwrap_or("");
        let Ok(req) = decode_role_request::<MemberDisconnect>(data) else {
            return self
                .write_bounded(
                    writer,
                    &error_line(
                        ERR_INVALID_PARAMETER,
                        "memberdisconnect requires data=<escaped JSON> with client_id and current channel_id",
                    ),
                )
                .await;
        };
        if req.channel_id <= 0 || req.client_id.is_empty() || req.reason.len() > 4096 {
            return self
                .write_bounded(
                    writer,
                    &error_line(
                        ERR_INVALID_PARAMETER,
                        "memberdisconnect requires data=<escaped JSON> with client_id and current channel_id",
                    ),
                )
                .await;
        }
        let principal = sess.principal.clone();
        let res = timeout(
            Duration::from_secs(10),
            b.disconnect_integration_member(&principal, req),
        )
        .await;
        self.finish_commit_json(sess, writer, res, |r| encode_wire_json(&r))
            .await
    }

    async fn execute_role_member_removal<W: AsyncWrite + Unpin + Send>(
        &self,
        sess: &mut Session,
        writer: &mut W,
        backend: &Arc<dyn QueryBackend>,
        cmd: &Command,
    ) -> bool {
        let Some(b) = backend.role_member_removal() else {
            return self
                .write_bounded(
                    writer,
                    &error_line(
                        ERR_INSUFFICIENT_PERMISSIONS,
                        "role member removal unavailable",
                    ),
                )
                .await;
        };
        let principal = sess.principal.clone();
        let data = cmd.args.get("data").map(String::as_str).unwrap_or("");
        if cmd.name == "memberkick" {
            let Ok(req) = decode_role_request::<MemberKick>(data) else {
                return self
                    .write_bounded(
                        writer,
                        &error_line(
                            ERR_INVALID_PARAMETER,
                            "memberkick requires data=<escaped JSON> with client_id and optional reason",
                        ),
                    )
                    .await;
            };
            if req.client_id.is_empty() || req.reason.len() > 4096 {
                return self
                    .write_bounded(
                        writer,
                        &error_line(
                            ERR_INVALID_PARAMETER,
                            "memberkick requires data=<escaped JSON> with client_id and optional reason",
                        ),
                    )
                    .await;
            }
            let res = timeout(
                Duration::from_secs(30),
                b.kick_integration_member(&principal, req),
            )
            .await;
            return self
                .finish_commit_json(sess, writer, res, |r| encode_wire_json(&r))
                .await;
        }

        let Ok(req) = decode_role_request::<MemberBan>(data) else {
            return self
                .write_bounded(
                    writer,
                    &error_line(
                        ERR_INVALID_PARAMETER,
                        "memberban requires data=<escaped JSON> with client_id and nonnegative duration_seconds; zero means permanent",
                    ),
                )
                .await;
        };
        if req.client_id.is_empty()
            || req.reason.len() > 4096
            || req.duration_seconds < 0
            || req.duration_seconds > MAX_BAN_DURATION_SECONDS
        {
            return self
                .write_bounded(
                    writer,
                    &error_line(
                        ERR_INVALID_PARAMETER,
                        "memberban requires data=<escaped JSON> with client_id and nonnegative duration_seconds; zero means permanent",
                    ),
                )
                .await;
        }
        let res = timeout(
            Duration::from_secs(30),
            b.ban_integration_member(&principal, req),
        )
        .await;
        self.finish_commit_json(sess, writer, res, |r| encode_wire_json(&r))
            .await
    }

    async fn execute_role_ban_query<W: AsyncWrite + Unpin + Send>(
        &self,
        sess: &mut Session,
        writer: &mut W,
        backend: &Arc<dyn QueryBackend>,
        cmd: &Command,
    ) -> bool {
        let Some(b) = backend.role_bans() else {
            return self
                .write_bounded(
                    writer,
                    &error_line(ERR_INSUFFICIENT_PERMISSIONS, "ban inspection unavailable"),
                )
                .await;
        };
        let data = cmd.args.get("data").map(String::as_str).unwrap_or("");
        let Ok(req) = decode_role_request::<BanQuery>(data) else {
            return self
                .write_bounded(
                    writer,
                    &error_line(
                        ERR_INVALID_PARAMETER,
                        "banquery requires data=<escaped JSON> with nonnegative before_id and limit from 0 to 100",
                    ),
                )
                .await;
        };
        if req.before_id < 0 || req.limit < 0 || req.limit > 100 {
            return self
                .write_bounded(
                    writer,
                    &error_line(
                        ERR_INVALID_PARAMETER,
                        "banquery requires data=<escaped JSON> with nonnegative before_id and limit from 0 to 100",
                    ),
                )
                .await;
        }
        let principal = sess.principal.clone();
        let mut outcome = DeliveryOutcome::default();
        let outcome_ref = &mut outcome;
        let writer_ref = &mut *writer;
        let res = timeout(
            Duration::from_secs(10),
            b.with_integration_bans(
                &principal,
                req,
                Box::new(move |page| {
                    Box::pin(async move {
                        let encoded = encode_wire_json(&page).map_err(BackendError::Other)?;
                        self.deliver_json_payload(writer_ref, &encoded, outcome_ref)
                            .await
                    })
                }),
            ),
        )
        .await;
        self.finish_delivered_read(sess, writer, res, outcome).await
    }

    async fn execute_role_devices<W: AsyncWrite + Unpin + Send>(
        &self,
        sess: &mut Session,
        writer: &mut W,
        backend: &Arc<dyn QueryBackend>,
        cmd: &Command,
    ) -> bool {
        let Some(b) = backend.role_devices() else {
            return self
                .write_bounded(
                    writer,
                    &error_line(
                        ERR_INSUFFICIENT_PERMISSIONS,
                        "device administration unavailable",
                    ),
                )
                .await;
        };
        let action = match cmd.name.as_str() {
            "devicelist" => "list",
            "devicerevoke" => "revoke",
            "devicereset" => "reset",
            _ => "",
        };
        let req = IntegrationDeviceRequest {
            action: action.to_string(),
            unique_id: cmd.args.get("uid").cloned().unwrap_or_default(),
            device_id: cmd.args.get("did").cloned().unwrap_or_default(),
            keep: cmd.args.get("keep").cloned().unwrap_or_default(),
        };
        if !req.valid() {
            return self
                .write_bounded(
                    writer,
                    &error_line(
                        ERR_INVALID_PARAMETER,
                        "devicelist uid=<unique_id>; devicerevoke uid=<unique_id> did=<device_id>; devicereset uid=<unique_id> [keep=<device_id>]",
                    ),
                )
                .await;
        }
        let principal = sess.principal.clone();
        let mut outcome = DeliveryOutcome::default();
        let outcome_ref = &mut outcome;
        let writer_ref = &mut *writer;
        let res = timeout(
            Duration::from_secs(10),
            b.with_integration_devices(
                &principal,
                req,
                Box::new(move |result| {
                    Box::pin(async move {
                        let encoded = encode_wire_json(&result).map_err(BackendError::Other)?;
                        self.deliver_json_payload(writer_ref, &encoded, outcome_ref)
                            .await
                    })
                }),
            ),
        )
        .await;
        self.finish_delivered_read(sess, writer, res, outcome).await
    }

    async fn execute_role_audit<W: AsyncWrite + Unpin + Send>(
        &self,
        sess: &mut Session,
        writer: &mut W,
        backend: &Arc<dyn QueryBackend>,
        cmd: &Command,
    ) -> bool {
        let Some(b) = backend.role_audit() else {
            return self
                .write_bounded(
                    writer,
                    &error_line(ERR_INSUFFICIENT_PERMISSIONS, "audit inspection unavailable"),
                )
                .await;
        };
        let invalid_msg = "auditquery requires data=<escaped JSON> with nonnegative before_id and limit from 0 to 200";
        if !cmd.positional.is_empty() || cmd.args.len() != 1 {
            return self
                .write_bounded(writer, &error_line(ERR_INVALID_PARAMETER, invalid_msg))
                .await;
        }
        let data = cmd.args.get("data").map(String::as_str).unwrap_or("");
        let Ok(req) = decode_role_request::<AuditLog>(data) else {
            return self
                .write_bounded(writer, &error_line(ERR_INVALID_PARAMETER, invalid_msg))
                .await;
        };
        if req.before_id < 0 || req.limit < 0 || req.limit > 200 {
            return self
                .write_bounded(writer, &error_line(ERR_INVALID_PARAMETER, invalid_msg))
                .await;
        }
        let principal = sess.principal.clone();
        let mut outcome = DeliveryOutcome::default();
        let outcome_ref = &mut outcome;
        let writer_ref = &mut *writer;
        let res = timeout(
            Duration::from_secs(10),
            b.with_integration_audit(
                &principal,
                req,
                Box::new(move |page| {
                    Box::pin(async move {
                        let encoded = encode_wire_json(&page).map_err(BackendError::Other)?;
                        self.deliver_json_payload(writer_ref, &encoded, outcome_ref)
                            .await
                    })
                }),
            ),
        )
        .await;
        self.finish_delivered_read(sess, writer, res, outcome).await
    }

    async fn execute_role_complaints<W: AsyncWrite + Unpin + Send>(
        &self,
        sess: &mut Session,
        writer: &mut W,
        backend: &Arc<dyn QueryBackend>,
        cmd: &Command,
    ) -> bool {
        let Some(b) = backend.role_complaints() else {
            return self
                .write_bounded(
                    writer,
                    &error_line(
                        ERR_INSUFFICIENT_PERMISSIONS,
                        "complaint management unavailable",
                    ),
                )
                .await;
        };
        if cmd.args.len() != 1 || !cmd.positional.is_empty() {
            return self
                .write_bounded(
                    writer,
                    &error_line(ERR_INVALID_PARAMETER, "expected one data=<escaped JSON>"),
                )
                .await;
        }
        let principal = sess.principal.clone();
        let data = cmd.args.get("data").map(String::as_str).unwrap_or("");
        if cmd.name == "complaintquery" {
            let Ok(req) = decode_role_request::<ComplaintQuery>(data) else {
                return self
                    .write_bounded(
                        writer,
                        &error_line(ERR_INVALID_PARAMETER, "invalid complaint page"),
                    )
                    .await;
            };
            if req.after_id < 0 || req.limit < 0 || req.limit > 100 {
                return self
                    .write_bounded(
                        writer,
                        &error_line(ERR_INVALID_PARAMETER, "invalid complaint page"),
                    )
                    .await;
            }
            let mut outcome = DeliveryOutcome::default();
            let outcome_ref = &mut outcome;
            let writer_ref = &mut *writer;
            let res = timeout(
                Duration::from_secs(10),
                b.with_integration_complaints(
                    &principal,
                    req,
                    Box::new(move |page| {
                        Box::pin(async move {
                            let encoded = encode_wire_json(&page).map_err(BackendError::Other)?;
                            self.deliver_json_payload(writer_ref, &encoded, outcome_ref)
                                .await
                        })
                    }),
                ),
            )
            .await;
            return self.finish_delivered_read(sess, writer, res, outcome).await;
        }

        let Ok(req) = decode_role_request::<ComplaintClear>(data) else {
            return self
                .write_bounded(
                    writer,
                    &error_line(ERR_INVALID_PARAMETER, "target_unique_id required"),
                )
                .await;
        };
        if req.target_unique_id.is_empty() {
            return self
                .write_bounded(
                    writer,
                    &error_line(ERR_INVALID_PARAMETER, "target_unique_id required"),
                )
                .await;
        }
        let res = timeout(
            Duration::from_secs(10),
            b.clear_integration_complaints(&principal, req),
        )
        .await;
        self.finish_commit_json(sess, writer, res, |r| encode_wire_json(&r))
            .await
    }

    async fn execute_role_metadata<W: AsyncWrite + Unpin + Send>(
        &self,
        sess: &mut Session,
        writer: &mut W,
        backend: &Arc<dyn QueryBackend>,
        cmd: &Command,
    ) -> bool {
        let Some(b) = backend.role_metadata() else {
            return self
                .write_bounded(
                    writer,
                    &error_line(
                        ERR_INSUFFICIENT_PERMISSIONS,
                        "metadata inspection unavailable",
                    ),
                )
                .await;
        };
        let clid = cmd.args.get("clid").map(String::as_str).unwrap_or("");
        if !cmd.positional.is_empty()
            || (cmd.name == "clientinfo" && (cmd.args.len() != 1 || clid.is_empty()))
            || (cmd.name != "clientinfo" && !cmd.args.is_empty())
        {
            return self
                .write_bounded(
                    writer,
                    &error_line(
                        ERR_INVALID_PARAMETER,
                        "expected serverinfo, serverconfig or clientinfo clid=<client_id>",
                    ),
                )
                .await;
        }
        let principal = sess.principal.clone();
        let mut outcome = DeliveryOutcome::default();
        let outcome_ref = &mut outcome;
        let writer_ref = &mut *writer;
        let res = match cmd.name.as_str() {
            "serverinfo" => {
                timeout(
                    Duration::from_secs(10),
                    b.with_integration_server_info(
                        &principal,
                        Box::new(move |info| {
                            Box::pin(async move {
                                let encoded =
                                    encode_wire_json(&info).map_err(BackendError::Other)?;
                                self.deliver_json_payload(writer_ref, &encoded, outcome_ref)
                                    .await
                            })
                        }),
                    ),
                )
                .await
            }
            "clientinfo" => {
                timeout(
                    Duration::from_secs(10),
                    b.with_integration_client_info(
                        &principal,
                        clid,
                        Box::new(move |info| {
                            Box::pin(async move {
                                let encoded =
                                    encode_wire_json(&info).map_err(BackendError::Other)?;
                                self.deliver_json_payload(writer_ref, &encoded, outcome_ref)
                                    .await
                            })
                        }),
                    ),
                )
                .await
            }
            _ => {
                timeout(
                    Duration::from_secs(10),
                    b.with_integration_server_config(
                        &principal,
                        Box::new(move |cfg| {
                            Box::pin(async move {
                                let encoded =
                                    encode_wire_json(&cfg).map_err(BackendError::Other)?;
                                self.deliver_json_payload(writer_ref, &encoded, outcome_ref)
                                    .await
                            })
                        }),
                    ),
                )
                .await
            }
        };
        self.finish_delivered_read(sess, writer, res, outcome).await
    }

    async fn execute_role_rules<W: AsyncWrite + Unpin + Send>(
        &self,
        sess: &mut Session,
        writer: &mut W,
        backend: &Arc<dyn QueryBackend>,
        cmd: &Command,
    ) -> bool {
        let Some(b) = backend.role_rules() else {
            return self
                .write_bounded(
                    writer,
                    &error_line(ERR_INSUFFICIENT_PERMISSIONS, "rules inspection unavailable"),
                )
                .await;
        };
        if !cmd.args.is_empty() || !cmd.positional.is_empty() {
            return self
                .write_bounded(
                    writer,
                    &error_line(
                        ERR_INVALID_PARAMETER,
                        "expected rulesquery without arguments",
                    ),
                )
                .await;
        }
        let principal = sess.principal.clone();
        let mut outcome = DeliveryOutcome::default();
        let outcome_ref = &mut outcome;
        let writer_ref = &mut *writer;
        let res = timeout(
            Duration::from_secs(10),
            b.with_integration_rules(
                &principal,
                Box::new(move |rules| {
                    Box::pin(async move {
                        let encoded = encode_wire_json(&rules).map_err(BackendError::Other)?;
                        self.deliver_json_payload(writer_ref, &encoded, outcome_ref)
                            .await
                    })
                }),
            ),
        )
        .await;
        self.finish_delivered_read(sess, writer, res, outcome).await
    }

    async fn execute_role_config<W: AsyncWrite + Unpin + Send>(
        &self,
        sess: &mut Session,
        writer: &mut W,
        backend: &Arc<dyn QueryBackend>,
        cmd: &Command,
    ) -> bool {
        let Some(b) = backend.role_config() else {
            return self
                .write_bounded(
                    writer,
                    &error_line(
                        ERR_INSUFFICIENT_PERMISSIONS,
                        "server configuration unavailable",
                    ),
                )
                .await;
        };
        let invalid_msg = "expected data=<escaped complete server configuration>";
        if cmd.args.len() != 1 || !cmd.positional.is_empty() {
            return self
                .write_bounded(writer, &error_line(ERR_INVALID_PARAMETER, invalid_msg))
                .await;
        }
        let data = cmd.args.get("data").map(String::as_str).unwrap_or("");
        let Ok(req) = decode_role_request::<ServerConfig>(data) else {
            return self
                .write_bounded(writer, &error_line(ERR_INVALID_PARAMETER, invalid_msg))
                .await;
        };
        if !req.valid_limits() {
            return self
                .write_bounded(writer, &error_line(ERR_INVALID_PARAMETER, invalid_msg))
                .await;
        }
        let principal = sess.principal.clone();
        let res = timeout(
            Duration::from_secs(10),
            b.set_integration_server_config(&principal, req),
        )
        .await;
        self.finish_commit_json(sess, writer, res, |r| encode_wire_json(&r))
            .await
    }

    async fn execute_role_filters<W: AsyncWrite + Unpin + Send>(
        &self,
        sess: &mut Session,
        writer: &mut W,
        backend: &Arc<dyn QueryBackend>,
        cmd: &Command,
    ) -> bool {
        let Some(b) = backend.role_filters() else {
            return self
                .write_bounded(
                    writer,
                    &error_line(
                        ERR_INSUFFICIENT_PERMISSIONS,
                        "chat-filter management unavailable",
                    ),
                )
                .await;
        };
        let principal = sess.principal.clone();
        if cmd.name == "chatfilterquery" {
            if !cmd.args.is_empty() || !cmd.positional.is_empty() {
                return self
                    .write_bounded(
                        writer,
                        &error_line(
                            ERR_INVALID_PARAMETER,
                            "expected chatfilterquery without arguments",
                        ),
                    )
                    .await;
            }
            let mut outcome = DeliveryOutcome::default();
            let outcome_ref = &mut outcome;
            let writer_ref = &mut *writer;
            let res = timeout(
                Duration::from_secs(10),
                b.with_integration_chat_filters(
                    &principal,
                    Box::new(move |filters| {
                        Box::pin(async move {
                            let encoded =
                                encode_wire_json(&filters).map_err(BackendError::Other)?;
                            self.deliver_json_payload(writer_ref, &encoded, outcome_ref)
                                .await
                        })
                    }),
                ),
            )
            .await;
            return self.finish_delivered_read(sess, writer, res, outcome).await;
        }

        let invalid_msg = "expected data=<escaped JSON with at least one filter list>";
        if cmd.args.len() != 1 || !cmd.positional.is_empty() {
            return self
                .write_bounded(writer, &error_line(ERR_INVALID_PARAMETER, invalid_msg))
                .await;
        }
        let data = cmd.args.get("data").map(String::as_str).unwrap_or("");
        let Ok(patch) = decode_role_request::<ChatFilterSet>(data) else {
            return self
                .write_bounded(writer, &error_line(ERR_INVALID_PARAMETER, invalid_msg))
                .await;
        };
        if !patch.valid_lists()
            || (patch.word_filter.is_none()
                && patch.link_blacklist.is_none()
                && patch.link_whitelist.is_none())
        {
            return self
                .write_bounded(writer, &error_line(ERR_INVALID_PARAMETER, invalid_msg))
                .await;
        }
        let res = timeout(
            Duration::from_secs(10),
            b.set_integration_chat_filters(&principal, patch),
        )
        .await;
        self.finish_commit_json(sess, writer, res, |r| encode_wire_json(&r))
            .await
    }

    async fn execute_role_text<W: AsyncWrite + Unpin + Send>(
        &self,
        sess: &mut Session,
        writer: &mut W,
        backend: &Arc<dyn QueryBackend>,
        cmd: &Command,
    ) -> bool {
        let Some(b) = backend.role_text() else {
            return self
                .write_bounded(
                    writer,
                    &error_line(
                        ERR_INSUFFICIENT_PERMISSIONS,
                        "server text management unavailable",
                    ),
                )
                .await;
        };
        let invalid_msg = "expected data=<escaped JSON with supported key and value>";
        if cmd.args.len() != 1 || !cmd.positional.is_empty() {
            return self
                .write_bounded(writer, &error_line(ERR_INVALID_PARAMETER, invalid_msg))
                .await;
        }
        let data = cmd.args.get("data").map(String::as_str).unwrap_or("");
        let Ok(req) = decode_role_request::<ServerTextSet>(data) else {
            return self
                .write_bounded(writer, &error_line(ERR_INVALID_PARAMETER, invalid_msg))
                .await;
        };
        if !req.valid() {
            return self
                .write_bounded(writer, &error_line(ERR_INVALID_PARAMETER, invalid_msg))
                .await;
        }
        let principal = sess.principal.clone();
        let res = timeout(
            Duration::from_secs(10),
            b.set_integration_server_text(&principal, req),
        )
        .await;
        self.finish_commit_json(sess, writer, res, |r| encode_wire_json(&r))
            .await
    }

    async fn execute_role_broadcast<W: AsyncWrite + Unpin + Send>(
        &self,
        sess: &mut Session,
        writer: &mut W,
        backend: &Arc<dyn QueryBackend>,
        cmd: &Command,
    ) -> bool {
        let Some(b) = backend.role_broadcast() else {
            return self
                .write_bounded(
                    writer,
                    &error_line(ERR_INSUFFICIENT_PERMISSIONS, "server broadcast unavailable"),
                )
                .await;
        };
        let invalid_msg = "expected data=<escaped JSON with non-empty text up to 2048 bytes>";
        if cmd.args.len() != 1 || !cmd.positional.is_empty() {
            return self
                .write_bounded(writer, &error_line(ERR_INVALID_PARAMETER, invalid_msg))
                .await;
        }
        let data = cmd.args.get("data").map(String::as_str).unwrap_or("");
        let Ok(req) = decode_role_request::<ServerBroadcast>(data) else {
            return self
                .write_bounded(writer, &error_line(ERR_INVALID_PARAMETER, invalid_msg))
                .await;
        };
        if !req.valid() {
            return self
                .write_bounded(writer, &error_line(ERR_INVALID_PARAMETER, invalid_msg))
                .await;
        }
        let principal = sess.principal.clone();
        let res = timeout(
            Duration::from_secs(10),
            b.broadcast_integration_alert(&principal, req),
        )
        .await;
        self.finish_commit_json(sess, writer, res, |r| encode_wire_json(&r))
            .await
    }

    async fn execute_role_ingress_shield<W: AsyncWrite + Unpin + Send>(
        &self,
        sess: &mut Session,
        writer: &mut W,
        backend: &Arc<dyn QueryBackend>,
        cmd: &Command,
    ) -> bool {
        let Some(b) = backend.role_ingress_shield() else {
            return self
                .write_bounded(
                    writer,
                    &error_line(ERR_INSUFFICIENT_PERMISSIONS, "ingress shield unavailable"),
                )
                .await;
        };
        let principal = sess.principal.clone();
        if cmd.name == "ingressshield" {
            if !cmd.args.is_empty() || !cmd.positional.is_empty() {
                return self
                    .write_bounded(
                        writer,
                        &error_line(ERR_INVALID_PARAMETER, "ingressshield takes no parameters"),
                    )
                    .await;
            }
            let res = timeout(
                Duration::from_secs(10),
                b.integration_ingress_shield(&principal),
            )
            .await;
            return self
                .finish_commit_json(sess, writer, res, |r| encode_wire_json(&r))
                .await;
        }

        let invalid_msg = r#"expected data=<escaped JSON {"override":"on"|"off"|"auto"}>"#;
        if cmd.args.len() != 1 || !cmd.positional.is_empty() {
            return self
                .write_bounded(writer, &error_line(ERR_INVALID_PARAMETER, invalid_msg))
                .await;
        }
        let data = cmd.args.get("data").map(String::as_str).unwrap_or("");
        let Ok(req) = decode_role_request::<IngressShieldSet>(data) else {
            return self
                .write_bounded(writer, &error_line(ERR_INVALID_PARAMETER, invalid_msg))
                .await;
        };
        if !req.valid() {
            return self
                .write_bounded(writer, &error_line(ERR_INVALID_PARAMETER, invalid_msg))
                .await;
        }
        let res = timeout(
            Duration::from_secs(10),
            b.set_integration_ingress_shield(&principal, req),
        )
        .await;
        self.finish_commit_json(sess, writer, res, |r| encode_wire_json(&r))
            .await
    }

    async fn execute_role_media_limits<W: AsyncWrite + Unpin + Send>(
        &self,
        sess: &mut Session,
        writer: &mut W,
        backend: &Arc<dyn QueryBackend>,
        cmd: &Command,
    ) -> bool {
        let Some(b) = backend.role_media_limits() else {
            return self
                .write_bounded(
                    writer,
                    &error_line(
                        ERR_INSUFFICIENT_PERMISSIONS,
                        "media limit management unavailable",
                    ),
                )
                .await;
        };
        let principal = sess.principal.clone();
        if cmd.name == "medialimits" {
            if !cmd.args.is_empty() || !cmd.positional.is_empty() {
                return self
                    .write_bounded(
                        writer,
                        &error_line(ERR_INVALID_PARAMETER, "expected medialimits"),
                    )
                    .await;
            }
            let mut outcome = DeliveryOutcome::default();
            let outcome_ref = &mut outcome;
            let writer_ref = &mut *writer;
            let res = timeout(
                Duration::from_secs(10),
                b.with_integration_media_limits(
                    &principal,
                    Box::new(move |limits| {
                        Box::pin(async move {
                            let encoded = encode_wire_json(&limits).map_err(BackendError::Other)?;
                            self.deliver_json_payload(writer_ref, &encoded, outcome_ref)
                                .await
                        })
                    }),
                ),
            )
            .await;
            return self.finish_delivered_read(sess, writer, res, outcome).await;
        }

        let invalid_msg = "expected data=<escaped_complete_media_limits>";
        if cmd.args.len() != 1 || !cmd.positional.is_empty() {
            return self
                .write_bounded(writer, &error_line(ERR_INVALID_PARAMETER, invalid_msg))
                .await;
        }
        let data = cmd.args.get("data").map(String::as_str).unwrap_or("");
        let Ok(req) = decode_role_request::<MediaLimitsSet>(data) else {
            return self
                .write_bounded(writer, &error_line(ERR_INVALID_PARAMETER, invalid_msg))
                .await;
        };
        let (limits, valid) = req.limits();
        if !valid {
            return self
                .write_bounded(writer, &error_line(ERR_INVALID_PARAMETER, invalid_msg))
                .await;
        }
        let res = timeout(
            Duration::from_secs(10),
            b.set_integration_media_limits(&principal, limits),
        )
        .await;
        self.finish_commit_json(sess, writer, res, |r| encode_wire_json(&r))
            .await
    }

    async fn execute_role_custom_metadata<W: AsyncWrite + Unpin + Send>(
        &self,
        sess: &mut Session,
        writer: &mut W,
        backend: &Arc<dyn QueryBackend>,
        cmd: &Command,
    ) -> bool {
        let Some(b) = backend.role_custom_metadata() else {
            return self
                .write_bounded(
                    writer,
                    &error_line(ERR_INSUFFICIENT_PERMISSIONS, "custom metadata unavailable"),
                )
                .await;
        };
        if cmd.args.len() != 1 || !cmd.positional.is_empty() {
            return self
                .write_bounded(
                    writer,
                    &error_line(ERR_INVALID_PARAMETER, "expected one data=<escaped JSON>"),
                )
                .await;
        }
        let principal = sess.principal.clone();
        let data = cmd.args.get("data").map(String::as_str).unwrap_or("");
        if cmd.name == "customquery" {
            let Ok(req) = decode_role_request::<CustomMetadataQuery>(data) else {
                return self
                    .write_bounded(
                        writer,
                        &error_line(ERR_INVALID_PARAMETER, "invalid custom metadata page"),
                    )
                    .await;
            };
            if !req.valid() {
                return self
                    .write_bounded(
                        writer,
                        &error_line(ERR_INVALID_PARAMETER, "invalid custom metadata page"),
                    )
                    .await;
            }
            let mut outcome = DeliveryOutcome::default();
            let outcome_ref = &mut outcome;
            let writer_ref = &mut *writer;
            let res = timeout(
                Duration::from_secs(10),
                b.with_integration_custom_metadata(
                    &principal,
                    req,
                    Box::new(move |page| {
                        Box::pin(async move {
                            let encoded = encode_wire_json(&page).map_err(BackendError::Other)?;
                            self.deliver_json_payload(writer_ref, &encoded, outcome_ref)
                                .await
                        })
                    }),
                ),
            )
            .await;
            return self.finish_delivered_read(sess, writer, res, outcome).await;
        }

        let invalid_msg =
            "custom metadata requires unique_id, key and exactly one of value or delete=true";
        let Ok(req) = decode_role_request::<CustomMetadataChange>(data) else {
            return self
                .write_bounded(writer, &error_line(ERR_INVALID_PARAMETER, invalid_msg))
                .await;
        };
        if !req.valid() {
            return self
                .write_bounded(writer, &error_line(ERR_INVALID_PARAMETER, invalid_msg))
                .await;
        }
        let res = timeout(
            Duration::from_secs(10),
            b.change_integration_custom_metadata(&principal, req),
        )
        .await;
        self.finish_commit_json(sess, writer, res, |r| encode_wire_json(&r))
            .await
    }

    async fn execute_role_bots<W: AsyncWrite + Unpin + Send>(
        &self,
        sess: &mut Session,
        writer: &mut W,
        backend: &Arc<dyn QueryBackend>,
        cmd: &Command,
    ) -> bool {
        let Some(b) = backend.role_bots() else {
            return self
                .write_bounded(
                    writer,
                    &error_line(
                        ERR_INSUFFICIENT_PERMISSIONS,
                        "bot integration commands unavailable",
                    ),
                )
                .await;
        };
        if cmd.args.len() != 1 || !cmd.positional.is_empty() {
            return self
                .write_bounded(
                    writer,
                    &error_line(ERR_INVALID_PARAMETER, "expected data=<escaped JSON>"),
                )
                .await;
        }
        let principal = sess.principal.clone();
        let data = cmd.args.get("data").map(String::as_str).unwrap_or("");
        match cmd.name.as_str() {
            "messagebulkdelete" => {
                let invalid_msg =
                    "expected data=<escaped JSON with channel_id and 1-100 unique message_ids>";
                let Ok(req) = decode_role_request::<MessageBulkDelete>(data) else {
                    return self
                        .write_bounded(writer, &error_line(ERR_INVALID_PARAMETER, invalid_msg))
                        .await;
                };
                if !req.valid() {
                    return self
                        .write_bounded(writer, &error_line(ERR_INVALID_PARAMETER, invalid_msg))
                        .await;
                }
                let res = timeout(
                    Duration::from_secs(30),
                    b.bulk_delete_integration_messages(&principal, req),
                )
                .await;
                self.finish_commit_json(sess, writer, res, |r| encode_wire_json(&r))
                    .await
            }
            "integrationscopes" => {
                let invalid_msg = "expected data=<escaped JSON with unique_id>";
                let Ok(req) = decode_role_request::<IntegrationScopesQuery>(data) else {
                    return self
                        .write_bounded(writer, &error_line(ERR_INVALID_PARAMETER, invalid_msg))
                        .await;
                };
                if !req.valid() {
                    return self
                        .write_bounded(writer, &error_line(ERR_INVALID_PARAMETER, invalid_msg))
                        .await;
                }
                let res = timeout(
                    Duration::from_secs(10),
                    b.get_integration_scopes(&principal, req),
                )
                .await;
                self.finish_commit_json(sess, writer, res, |r| encode_wire_json(&r))
                    .await
            }
            _ => {
                let invalid_msg =
                    "expected data=<escaped JSON with unique_id and scopes, or full=true>";
                let Ok(req) = decode_role_request::<IntegrationScopesSet>(data) else {
                    return self
                        .write_bounded(writer, &error_line(ERR_INVALID_PARAMETER, invalid_msg))
                        .await;
                };
                if !req.valid() {
                    return self
                        .write_bounded(writer, &error_line(ERR_INVALID_PARAMETER, invalid_msg))
                        .await;
                }
                let res = timeout(
                    Duration::from_secs(10),
                    b.set_integration_scopes(&principal, req),
                )
                .await;
                self.finish_commit_json(sess, writer, res, |r| encode_wire_json(&r))
                    .await
            }
        }
    }

    async fn finish_delivered_read<W: AsyncWrite + Unpin + Send>(
        &self,
        sess: &mut Session,
        writer: &mut W,
        res: Result<Result<(), BackendError>, tokio::time::error::Elapsed>,
        outcome: DeliveryOutcome,
    ) -> bool {
        if outcome.write_started {
            return outcome.delivered && matches!(res, Ok(Ok(())));
        }
        match res {
            Ok(Ok(())) => {
                self.integration_error(
                    sess,
                    writer,
                    BackendError::Unavailable("missing response payload".into()),
                )
                .await
            }
            Ok(Err(err)) => self.integration_error(sess, writer, err).await,
            Err(_) => {
                self.integration_error(sess, writer, BackendError::DeadlineExceeded)
                    .await
            }
        }
    }

    async fn finish_commit_json<W, T, F>(
        &self,
        sess: &mut Session,
        writer: &mut W,
        res: Result<Result<T, BackendError>, tokio::time::error::Elapsed>,
        encode: F,
    ) -> bool
    where
        W: AsyncWrite + Unpin + Send,
        F: FnOnce(T) -> Result<String, String>,
    {
        match res {
            Ok(Ok(val)) => match encode(val) {
                Ok(json_text) => self.deliver_json(sess, writer, json_text).await,
                Err(e) => {
                    self.integration_error(sess, writer, BackendError::Other(e))
                        .await
                }
            },
            Ok(Err(err)) => self.integration_error(sess, writer, err).await,
            Err(_) => {
                self.integration_error(sess, writer, BackendError::DeadlineExceeded)
                    .await
            }
        }
    }

    async fn integration_error<W: AsyncWrite + Unpin + Send>(
        &self,
        sess: &mut Session,
        writer: &mut W,
        err: BackendError,
    ) -> bool {
        match err {
            BackendError::IntegrationDenied => {
                sess.authed = false;
                sess.username.clear();
                sess.principal = IntegrationPrincipal::default();
                self.write_bounded(
                    writer,
                    &error_line(
                        ERR_INSUFFICIENT_PERMISSIONS,
                        "integration access denied; log in again",
                    ),
                )
                .await
            }
            BackendError::RoleForbidden => {
                self.write_bounded(
                    writer,
                    &error_line(ERR_INSUFFICIENT_PERMISSIONS, "role operation forbidden"),
                )
                .await
            }
            BackendError::RoleConflict => {
                self.write_bounded(
                    writer,
                    &error_line(
                        ERR_ROLE_CONFLICT,
                        "permissions changed; refresh before saving",
                    ),
                )
                .await
            }
            BackendError::RoleInvalid => {
                self.write_bounded(
                    writer,
                    &error_line(ERR_INVALID_PARAMETER, "invalid role operation"),
                )
                .await
            }
            BackendError::MediaE2eeChannelFull => {
                self.write_bounded(
                    writer,
                    &error_line(ERR_CHANNEL_FULL, MEDIA_E2EE_REASON_CHANNEL_FULL),
                )
                .await
            }
            other => {
                warn!(error = %other, "query integration operation failed");
                self.write_bounded(
                    writer,
                    &error_line(ERR_SERVER_ERROR, "integration authorization unavailable"),
                )
                .await
            }
        }
    }
}

pub(crate) struct TaskGuard {
    srv: Arc<Server>,
    conn_id: u64,
}

impl TaskGuard {
    pub(crate) fn new(srv: Arc<Server>, conn_id: u64) -> Self {
        Self { srv, conn_id }
    }
}

impl Drop for TaskGuard {
    fn drop(&mut self) {
        self.srv.unregister_conn(self.conn_id);
    }
}

fn bool_int(v: bool) -> i32 {
    if v { 1 } else { 0 }
}

pub(crate) fn format_json_response(json_text: &str) -> Result<String, BackendError> {
    if json_text.len() > MAX_INTEGRATION_RESPONSE_BYTES {
        return Err(BackendError::ResponseTooLarge);
    }
    let response = format!("data={}\n{}", escape(json_text), error_line(ERR_OK, "ok"));
    if response.len() > MAX_INTEGRATION_RESPONSE_BYTES {
        return Err(BackendError::ResponseTooLarge);
    }
    Ok(response)
}

pub(crate) fn render_snapshot_command(
    cmd_name: &str,
    channel_id: i64,
    snapshot: &TreeSnapshot,
) -> Result<String, BackendError> {
    let mut out = String::new();
    let check_len = |s: &str| -> Result<(), BackendError> {
        if s.len() > MAX_INTEGRATION_RESPONSE_BYTES {
            Err(BackendError::ResponseTooLarge)
        } else {
            Ok(())
        }
    };
    let write_client = |out: &mut String, c: &ClientInfo| -> Result<(), BackendError> {
        check_len(out)?;
        let _ = writeln!(
            out,
            "clid={} client_unique_identifier={} client_nickname={} cid={}",
            escape(&c.client_id),
            escape(&c.unique_id),
            escape(&c.nickname),
            c.channel_id
        );
        Ok(())
    };

    if cmd_name == "clientlist" {
        for c in &snapshot.unassigned_clients {
            write_client(&mut out, c)?;
        }
    }

    let mut found = false;
    fn visit(
        nodes: &[ChannelNode],
        cmd_name: &str,
        channel_id: i64,
        out: &mut String,
        found: &mut bool,
    ) -> Result<(), BackendError> {
        for ch in nodes {
            if out.len() > MAX_INTEGRATION_RESPONSE_BYTES {
                return Err(BackendError::ResponseTooLarge);
            }
            match cmd_name {
                "clientlist" => {
                    for c in &ch.clients {
                        if out.len() > MAX_INTEGRATION_RESPONSE_BYTES {
                            return Err(BackendError::ResponseTooLarge);
                        }
                        let _ = writeln!(
                            out,
                            "clid={} client_unique_identifier={} client_nickname={} cid={}",
                            escape(&c.client_id),
                            escape(&c.unique_id),
                            escape(&c.nickname),
                            c.channel_id
                        );
                    }
                }
                "channellist" => {
                    let _ = writeln!(
                        out,
                        "cid={} pid={} channel_name={} channel_type={} total_clients={}",
                        ch.channel.channel_id,
                        ch.channel.parent_id,
                        escape(&ch.channel.name),
                        ch.channel.channel_type,
                        ch.channel.client_count
                    );
                }
                "channelinfo" if ch.channel.channel_id == channel_id => {
                    *found = true;
                    let _ = writeln!(
                        out,
                        "cid={} pid={} channel_name={} channel_topic={} channel_type={} channel_maxclients={} total_clients={} opus_bitrate={} opus_fec={} opus_dtx={} opus_stereo={} slow_mode_seconds={}",
                        ch.channel.channel_id,
                        ch.channel.parent_id,
                        escape(&ch.channel.name),
                        escape(&ch.channel.topic),
                        ch.channel.channel_type,
                        ch.channel.max_clients,
                        ch.channel.client_count,
                        ch.channel.opus_bitrate,
                        bool_int(ch.channel.opus_fec),
                        bool_int(ch.channel.opus_dtx),
                        bool_int(ch.channel.opus_stereo),
                        ch.channel.slow_mode_seconds
                    );
                }
                _ => {}
            }
            visit(&ch.children, cmd_name, channel_id, out, found)?;
        }
        if out.len() > MAX_INTEGRATION_RESPONSE_BYTES {
            return Err(BackendError::ResponseTooLarge);
        }
        Ok(())
    }

    visit(
        &snapshot.root_channels,
        cmd_name,
        channel_id,
        &mut out,
        &mut found,
    )?;

    if cmd_name == "channelinfo" && !found {
        out.push_str(&error_line(ERR_INVALID_PARAMETER, "channel not found"));
    } else {
        out.push_str(&error_line(ERR_OK, "ok"));
    }
    check_len(&out)?;
    Ok(out)
}
