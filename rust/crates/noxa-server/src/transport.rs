//! Async TCP + TLS 1.3 control-channel listener (`tcp.go`), external stream
//! admission (`external_conn.go`), bounded async framing, keepalive ping loop,
//! and close-reason classification.
//!
//! TLS 1.3 uses `noxa_tlscert::provider()` (`aws-lc-rs`, zero `ring`).

use std::borrow::Cow;
use std::fmt;
use std::io::ErrorKind;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use noxa_auth::source_address_key;
use noxa_netproto::{
    CONTROL_CLOSE_AUTH_TIMEOUT, CONTROL_CLOSE_EOF, CONTROL_CLOSE_LOCAL,
    CONTROL_CLOSE_PREAUTH_REJECTED, CONTROL_CLOSE_PROTOCOL_ERROR, CONTROL_CLOSE_READ_TIMEOUT,
    CONTROL_CLOSE_SERVER_INACTIVITY, CONTROL_CLOSE_SHUTDOWN, CONTROL_CLOSE_WRITE_TIMEOUT,
    ControlCloseReason, Frame, FrameError, MAX_FRAME_SIZE, MAX_PAYLOAD_SIZE, MSG_HANDOVER_COMMIT,
    MSG_PING, MessageType, Ping, control_read_close_reason, control_write_close_reason,
};
use noxa_quicconn::{CLOSE_LINGER as QUIC_CLOSE_LINGER, QuicConn, quinn};
use noxa_tlscert::{
    Certificate as TlsCertificate, ensure as ensure_tls_cert, provider as tls_provider,
};
use noxa_traffic::CountedIo;
use noxa_traffic::listen::canonical;
use rustls::ServerConfig;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::sync::{oneshot, watch};
use tokio_rustls::TlsAcceptor;

use crate::budget::{PREAUTH_FRAME_LIMIT, PreauthPermit};
use crate::hub::{
    Client, DispatchError, LifecycleState, ROLE_WRITE_CEILING, TcpServer, new_client_id,
    system_time_to_go,
};

/// Server ping cadence for standard clients (15 seconds).
pub const SERVER_PING_INTERVAL: Duration = Duration::from_secs(15);

/// Server ping cadence for fast-heartbeat clients (3 seconds).
pub const FAST_SERVER_PING_INTERVAL: Duration = Duration::from_secs(3);

/// Fast-heartbeat silence check interval (1 second).
pub const FAST_HEARTBEAT_CHECK: Duration = Duration::from_secs(1);

/// Tick gap indicating local process pause (GC/VM stall) — skips one round.
pub const FAST_HEARTBEAT_STALL: Duration = Duration::from_secs(2);

/// Ping write timeout (`pingWriteTimeout = roleWriteCeiling`).
pub const PING_WRITE_TIMEOUT: Duration = ROLE_WRITE_CEILING;

/// Error returned when an external control connection is rejected because the
/// server is not running or pre-auth admission limits are full
/// (`ErrConnectionRejected` in `external_conn.go`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConnectionRejectedError;

impl fmt::Display for ConnectionRejectedError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("control connection rejected")
    }
}

impl std::error::Error for ConnectionRejectedError {}

/// Metadata describing a control connection admitted through
/// [`TcpServer::serve_external_conn`].
#[derive(Clone)]
pub struct ExternalConnInfo {
    pub remote_addr: String,
    pub remote_addr_fn: Option<Arc<dyn Fn() -> SocketAddr + Send + Sync>>,
    pub web_transport: bool,
    pub web_origin: String,
    pub transport_label: &'static str,
}

impl fmt::Debug for ExternalConnInfo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ExternalConnInfo")
            .field("remote_addr", &self.remote_addr)
            .field("remote_addr_fn", &self.remote_addr_fn.is_some())
            .field("web_transport", &self.web_transport)
            .field("web_origin", &self.web_origin)
            .field("transport_label", &self.transport_label)
            .finish()
    }
}

impl ExternalConnInfo {
    #[must_use]
    pub fn tcp(remote_addr: impl Into<String>) -> Self {
        Self {
            remote_addr: remote_addr.into(),
            remote_addr_fn: None,
            web_transport: false,
            web_origin: String::new(),
            transport_label: "tcp",
        }
    }

    #[must_use]
    pub fn web_socket(remote_addr: impl Into<String>, origin: impl Into<String>) -> Self {
        Self {
            remote_addr: remote_addr.into(),
            remote_addr_fn: None,
            web_transport: true,
            web_origin: origin.into(),
            transport_label: "ws",
        }
    }

    #[must_use]
    pub fn quic(remote_addr: impl Into<String>) -> Self {
        Self {
            remote_addr: remote_addr.into(),
            remote_addr_fn: None,
            web_transport: false,
            web_origin: String::new(),
            transport_label: "quic",
        }
    }
}

fn is_valid_port(port: &str) -> bool {
    !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) && port.parse::<u16>().is_ok()
}

/// Extracts the port portion from a Go/Rust `host:port` string (`:12333`,
/// `0.0.0.0:12333`, `[::]:12333`), rejecting malformed or non-numeric ports.
fn split_port(addr: &str) -> Option<&str> {
    let trimmed = addr.trim();
    if let Some(rest) = trimmed.strip_prefix('[') {
        let (_, port_part) = rest.split_once("]:")?;
        return is_valid_port(port_part).then_some(port_part);
    }
    let (host, port) = trimmed.rsplit_once(':')?;
    if host.contains(':') || !is_valid_port(port) {
        return None;
    }
    Some(port)
}

/// Classifies a dispatch error into a bounded [`ControlCloseReason`]
/// (`dispatchCloseReason` in `tcp.go`).
#[must_use]
pub fn dispatch_close_reason(err: &DispatchError) -> ControlCloseReason {
    match err {
        DispatchError::Write(fe) => control_write_close_reason(fe),
        DispatchError::WriteTimeout => CONTROL_CLOSE_WRITE_TIMEOUT,
        DispatchError::RefusedShuttingDown => CONTROL_CLOSE_SHUTDOWN,
        DispatchError::IngressShieldRejected => CONTROL_CLOSE_PREAUTH_REJECTED,
        DispatchError::HandoverUnavailable
        | DispatchError::AuthBudgetExhausted
        | DispatchError::Protocol(_) => CONTROL_CLOSE_PROTOCOL_ERROR,
    }
}

// --- Async Frame I/O matching noxa-netproto wire format ---

async fn read_full_async<R: AsyncRead + Unpin>(
    r: &mut R,
    mut buf: &mut [u8],
    stage: &'static str,
) -> Result<(), FrameError> {
    let mut read_any = false;
    while !buf.is_empty() {
        match r.read(buf).await {
            Ok(0) => {
                return Err(if read_any {
                    FrameError::UnexpectedEof { stage }
                } else {
                    FrameError::Eof { stage }
                });
            }
            Ok(n) => {
                read_any = true;
                buf = &mut buf[n..];
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) if e.kind() == ErrorKind::UnexpectedEof => {
                return Err(FrameError::UnexpectedEof { stage });
            }
            Err(e) => return Err(FrameError::Io { stage, source: e }),
        }
    }
    Ok(())
}

/// Reads a single control-channel frame asynchronously, enforcing both
/// `MAX_FRAME_SIZE` and `limit` before allocating the payload buffer.
pub async fn read_frame_limit_async<R: AsyncRead + Unpin>(
    r: &mut R,
    limit: u32,
) -> Result<Frame, FrameError> {
    let mut header = [0u8; 4];
    read_full_async(r, &mut header, "reading length prefix").await?;
    let length = u32::from_be_bytes(header);
    if length < 2 {
        return Err(FrameError::InvalidLength(length));
    }
    if length > MAX_FRAME_SIZE || length > limit {
        return Err(FrameError::TooLarge);
    }
    let n = length as usize;
    let payload_len = n - 2;
    let mut type_bytes = [0u8; 2];
    read_full_async(r, &mut type_bytes, "reading frame body").await?;
    let msg_type = u16::from_be_bytes(type_bytes);
    if payload_len == 0 {
        return Ok(Frame::new(msg_type, Vec::new()));
    }
    let mut payload = vec![0u8; payload_len];
    read_full_async(r, &mut payload, "reading frame body").await?;
    Ok(Frame::new(msg_type, payload))
}

/// Writes a single control-channel frame asynchronously and flushes it.
pub async fn write_frame_async<W: AsyncWrite + Unpin>(
    w: &mut W,
    frame: &Frame,
) -> Result<(), FrameError> {
    if frame.payload.len() > MAX_PAYLOAD_SIZE {
        return Err(FrameError::TooLarge);
    }
    let total = u32::try_from(2usize.saturating_add(frame.payload.len()))
        .map_err(|_| FrameError::TooLarge)?;
    let mut header = [0u8; 6];
    header[..4].copy_from_slice(&total.to_be_bytes());
    header[4..6].copy_from_slice(&frame.msg_type.to_be_bytes());
    w.write_all(&header)
        .await
        .map_err(|source| FrameError::Io {
            stage: "writing header",
            source,
        })?;
    if !frame.payload.is_empty() {
        w.write_all(&frame.payload)
            .await
            .map_err(|source| FrameError::Io {
                stage: "writing payload",
                source,
            })?;
    }
    w.flush().await.map_err(|source| FrameError::Io {
        stage: "flushing frame",
        source,
    })?;
    Ok(())
}

/// Builds a TLS 1.3-only `rustls::ServerConfig` using `noxa_tlscert::provider()`
/// (`aws-lc-rs`, zero `ring`).
pub fn build_tls13_server_config(cert: &TlsCertificate) -> Result<Arc<ServerConfig>, String> {
    let config = ServerConfig::builder_with_provider(Arc::new(tls_provider()))
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|e| format!("TLS 1.3 protocol setup: {e}"))?
        .with_no_client_auth()
        .with_single_cert(cert.chain.clone(), cert.key.clone_key())
        .map_err(|e| format!("TLS certificate setup: {e}"))?;
    Ok(Arc::new(config))
}

/// Wraps an `AsyncRead` and refreshes `client.note_read_wait()` whenever
/// `poll_read` reads `n > 0` bytes so slow valid 4 MiB frames do not trip
/// fast-heartbeat inactivity disconnects.
struct ActivityReader<R> {
    inner: R,
    client: Arc<Client>,
}

impl<R: AsyncRead + Unpin> AsyncRead for ActivityReader<R> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let before = buf.filled().len();
        let poll = Pin::new(&mut self.inner).poll_read(cx, buf);
        if matches!(poll, Poll::Ready(Ok(()))) && buf.filled().len() > before {
            self.client.note_read_wait();
        }
        poll
    }
}

/// RAII guard resetting `LifecycleState::Starting` back to `New` if `start()`
/// returns an error or is cancelled before binding completes.
struct StartingResetGuard<'a> {
    server: &'a TcpServer,
    armed: bool,
}

impl Drop for StartingResetGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            let mut lc = self
                .server
                .lifecycle
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if lc.state == LifecycleState::Starting {
                lc.state = LifecycleState::New;
            }
        }
    }
}

/// RAII guard decrementing `lifecycle.active_conns` when a connection exits.
struct ActiveConnGuard {
    server: Arc<TcpServer>,
}

impl Drop for ActiveConnGuard {
    fn drop(&mut self) {
        let mut lc = self
            .server
            .lifecycle
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        lc.active_conns = lc.active_conns.saturating_sub(1);
        let _ = self.server.active_conns_tx.send_replace(lc.active_conns);
    }
}

/// RAII guard ensuring `serve_quic` closes the QUIC endpoint and clears
/// `lifecycle.quic_local_addr` on both normal return and task abort.
struct QuicListenerGuard {
    server: Arc<TcpServer>,
    endpoint: quinn::Endpoint,
}

impl Drop for QuicListenerGuard {
    fn drop(&mut self) {
        self.endpoint.close(quinn::VarInt::from_u32(0), b"");
        let mut lc = self
            .server
            .lifecycle
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        lc.quic_local_addr = None;
    }
}

/// RAII guard guaranteeing connection teardown if `serve_admitted_stream`
/// (e.g. via `serve_external_conn`) is cancelled or dropped mid-flight.
struct AdmittedStreamGuard {
    server: Arc<TcpServer>,
    client: Arc<Client>,
    ping_stop_tx: watch::Sender<bool>,
    ping_abort: tokio::task::AbortHandle,
    preauth_permit: Option<PreauthPermit>,
    conn_guard: Option<ActiveConnGuard>,
    transport_label: &'static str,
    metrics_recorded: bool,
    armed: bool,
}

impl Drop for AdmittedStreamGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        self.client.close_connection();
        let _ = self.ping_stop_tx.send_replace(true);
        self.ping_abort.abort();
        if !self.metrics_recorded {
            let final_reason = self.client.close_cause().unwrap_or(CONTROL_CLOSE_LOCAL);
            self.client.set_read_close(final_reason);
            self.server
                .metrics_sink()
                .inc_control_disconnect(self.transport_label, final_reason.as_str());
        }
        let srv = Arc::clone(&self.server);
        let client = Arc::clone(&self.client);
        let mut preauth_permit = self.preauth_permit.take();
        let conn_guard = self.conn_guard.take();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                client.drop_writer().await;
                if srv.deps.authority.is_some() {
                    srv.on_disconnect(&client).await;
                    srv.unregister_client(&client);
                } else {
                    srv.unregister_client(&client);
                    srv.on_disconnect(&client).await;
                }
                client.mark_gone();
                if let Some(p) = preauth_permit.as_mut() {
                    p.release();
                }
                drop(conn_guard);
            });
        } else {
            srv.unregister_client(&client);
            client.mark_gone();
            if let Some(p) = preauth_permit.as_mut() {
                p.release();
            }
            drop(conn_guard);
        }
    }
}

impl TcpServer {
    /// Marks the server as running without binding a TCP listener — used when
    /// serving only external connections (e.g. WebSocket or in-memory `duplex`
    /// streams in tests).
    pub fn mark_running_for_external(&self) {
        let mut lc = self.lifecycle.lock().unwrap_or_else(|e| e.into_inner());
        if lc.state == LifecycleState::New {
            lc.state = LifecycleState::Running;
        }
        let _ = self.started_tx.send_replace(true);
    }

    /// Binds the TCP control listener (with TLS 1.3 when `cfg.tls_enabled`),
    /// accepts connections, enforces pre-auth admission limits, and runs until
    /// [`Self::shutdown`] is called.
    pub async fn start(self: &Arc<Self>) -> Result<(), String> {
        let (tcp_addr, tls_enabled, tls_dir, tls_cert_file, tls_key_file, server_name) = {
            let mut lc = self.lifecycle.lock().unwrap_or_else(|e| e.into_inner());
            if lc.state != LifecycleState::New {
                return Ok(());
            }
            lc.state = LifecycleState::Starting;
            let cfg = self.cfg.read().unwrap_or_else(|e| e.into_inner());
            (
                cfg.tcp_addr.clone(),
                cfg.tls_enabled,
                cfg.tls_dir.clone(),
                cfg.tls_cert_file.clone(),
                cfg.tls_key_file.clone(),
                cfg.server_name.clone(),
            )
        };
        let mut start_guard = StartingResetGuard {
            server: self,
            armed: true,
        };

        let (tls_acceptor, tls_fingerprint) = if tls_enabled {
            let existing = {
                let lc = self.lifecycle.lock().unwrap_or_else(|e| e.into_inner());
                lc.tls_cert.clone().map(|c| (c, lc.tls_fingerprint.clone()))
            };
            let (cert, fp) = match existing {
                Some(pair) => pair,
                None => {
                    let dir = tls_dir.clone();
                    let cert_file = tls_cert_file.clone();
                    let key_file = tls_key_file.clone();
                    let sname = server_name.clone();
                    let (ensured, fp) = tokio::task::spawn_blocking(move || {
                        let cert_opt =
                            (!cert_file.is_empty()).then_some(std::path::Path::new(&cert_file));
                        let key_opt =
                            (!key_file.is_empty()).then_some(std::path::Path::new(&key_file));
                        ensure_tls_cert(
                            std::path::Path::new(&dir),
                            cert_opt,
                            key_opt,
                            &["localhost", &sname],
                        )
                    })
                    .await
                    .map_err(|e| format!("preparing control-channel TLS: {e}"))?
                    .map_err(|e| format!("preparing control-channel TLS: {e}"))?;
                    (Arc::new(ensured), fp)
                }
            };
            let tls_cfg = build_tls13_server_config(&cert)?;
            (Some(TlsAcceptor::from(tls_cfg)), fp)
        } else {
            (None, String::new())
        };

        let listener = noxa_traffic::listen::bind_tcp(&tcp_addr)
            .await
            .map_err(|e| format!("tcp listen on {tcp_addr}: {e}"))?;
        let bound_addr = listener
            .local_addr()
            .map_err(|e| format!("tcp local addr: {e}"))?;

        {
            let mut lc = self.lifecycle.lock().unwrap_or_else(|e| e.into_inner());
            if lc.state != LifecycleState::Starting || self.is_stopping() {
                start_guard.armed = false;
                return Ok(());
            }
            lc.state = LifecycleState::Running;
            lc.local_addr = Some(bound_addr);
            lc.tls_fingerprint = tls_fingerprint.clone();
        }
        start_guard.armed = false;
        let _ = self.started_tx.send_replace(true);

        if tls_enabled {
            tracing::info!(
                addr = %bound_addr,
                tls_fingerprint = %tls_fingerprint,
                "TCP control listener started (TLS 1.3)"
            );
        } else {
            tracing::info!(addr = %bound_addr, "TCP control listener started (plaintext!)");
        }

        let file_root = self
            .cfg
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .file_root
            .clone();
        crate::avatar_cache::spawn_avatar_pruner(
            crate::asset_handlers::AssetStorage::new(file_root),
            self.stop_tx.subscribe(),
        );

        let mut stop_rx = self.stop_tx.subscribe();
        loop {
            if *stop_rx.borrow() {
                break;
            }
            let accepted = tokio::select! {
                _ = stop_rx.wait_for(|&s| s) => break,
                res = listener.accept() => res,
            };
            let (tcp_stream, remote) = match accepted {
                Ok((stream, remote)) => (stream, canonical(remote)),
                Err(err) => {
                    if self.is_stopping() {
                        break;
                    }
                    return Err(format!("tcp accept: {err}"));
                }
            };

            let remote_str = remote.to_string();
            let ip_key = source_address_key(&remote.ip().to_string());
            let (permit, conn_guard) = match self.admit_connection(&ip_key, "tcp") {
                Ok(pair) => pair,
                Err(_) => {
                    drop(tcp_stream);
                    continue;
                }
            };

            let srv = Arc::clone(self);
            let acceptor = tls_acceptor.clone();
            let traffic = self.deps.traffic.clone();
            let auth_deadline = tokio::time::Instant::now() + self.auth_timeout();
            tokio::spawn(async move {
                let counted = CountedIo::new(tcp_stream, traffic);
                let info = ExternalConnInfo::tcp(remote_str);
                if let Some(acceptor) = acceptor {
                    // Enforce one shared pre-auth deadline across TLS handshake and auth frames.
                    match tokio::time::timeout_at(auth_deadline, acceptor.accept(counted)).await {
                        Ok(Ok(tls_stream)) => {
                            srv.serve_admitted_stream(
                                tls_stream,
                                info,
                                permit,
                                conn_guard,
                                auth_deadline,
                            )
                            .await;
                        }
                        Ok(Err(_)) => {
                            srv.metrics_sink()
                                .inc_control_disconnect("tcp", CONTROL_CLOSE_LOCAL.as_str());
                            drop(permit);
                            drop(conn_guard);
                        }
                        Err(_) => {
                            srv.metrics_sink()
                                .inc_control_disconnect("tcp", CONTROL_CLOSE_AUTH_TIMEOUT.as_str());
                            drop(permit);
                            drop(conn_guard);
                        }
                    }
                } else {
                    srv.serve_admitted_stream(counted, info, permit, conn_guard, auth_deadline)
                        .await;
                }
            });
        }
        Ok(())
    }

    /// Returns the configured QUIC control address (`cfg.quic_addr`, falling
    /// back to `cfg.tcp_addr` when empty, matching Go `TCPServer.quicAddr`).
    #[must_use]
    pub fn quic_addr(&self) -> String {
        let cfg = self.cfg.read().unwrap_or_else(|e| e.into_inner());
        if !cfg.quic_addr.is_empty() {
            cfg.quic_addr.clone()
        } else {
            cfg.tcp_addr.clone()
        }
    }

    /// Reports whether the UDP probe or WebRTC UDP listener is configured on
    /// the same port as [`Self::quic_addr`] (`quicPortShared` in `quic.go`).
    #[must_use]
    pub fn quic_port_shared(&self) -> bool {
        let (quic_addr, udp_addr, webrtc_udp_addr) = {
            let cfg = self.cfg.read().unwrap_or_else(|e| e.into_inner());
            let qa = if !cfg.quic_addr.is_empty() {
                cfg.quic_addr.clone()
            } else {
                cfg.tcp_addr.clone()
            };
            (qa, cfg.udp_addr.clone(), cfg.webrtc.udp_addr.clone())
        };
        let Some(port) = split_port(&quic_addr) else {
            return false;
        };
        let Ok(port_num) = port.parse::<u16>() else {
            return false;
        };
        if port_num == 0 {
            return false;
        }
        [udp_addr.as_str(), webrtc_udp_addr.as_str()]
            .into_iter()
            .any(|addr| split_port(addr).and_then(|p| p.parse::<u16>().ok()) == Some(port_num))
    }

    /// Binds a QUIC server [`quinn::Endpoint`] on `addr` using the control TLS
    /// certificate (`ALPN = "noxa-control/1"`, TLS 1.3 only, `aws-lc-rs`,
    /// max 1 incoming bidirectional stream, 0 incoming unidirectional streams).
    pub async fn bind_quic_endpoint(
        addr: &str,
        cert: &TlsCertificate,
    ) -> Result<quinn::Endpoint, String> {
        let server_cfg =
            noxa_quicconn::server_config(cert).map_err(|e| format!("quic server config: {e}"))?;
        let trimmed = addr.trim();
        let normalized: Cow<'_, str> = if let Some(port) = trimmed.strip_prefix(':')
            && !port.is_empty()
            && !port.contains(':')
        {
            Cow::Owned(format!("[::]:{port}"))
        } else {
            Cow::Borrowed(trimmed)
        };
        let socket = noxa_traffic::listen::bind_udp(&normalized)
            .await
            .map_err(|e| format!("quic listen on {normalized}: {e}"))?;
        quinn::Endpoint::new(
            quinn::EndpointConfig::default(),
            Some(server_cfg),
            socket,
            Arc::new(quinn::TokioRuntime),
        )
        .map_err(|e| format!("quic listen on {normalized}: {e}"))
    }

    /// Binds a QUIC control listener on `addr` with `cert`, notifies `ready_tx`
    /// with the bound address, and serves incoming QUIC control connections
    /// until [`Self::shutdown`] is called.
    pub async fn run_quic_listener(
        self: &Arc<Self>,
        addr: &str,
        cert: &TlsCertificate,
        ready_tx: Option<oneshot::Sender<SocketAddr>>,
    ) -> Result<(), String> {
        let endpoint = Self::bind_quic_endpoint(addr, cert).await?;
        let bound = endpoint
            .local_addr()
            .map_err(|e| format!("quic local addr: {e}"))?;
        {
            let mut lc = self.lifecycle.lock().unwrap_or_else(|e| e.into_inner());
            lc.quic_local_addr = Some(bound);
        }
        tracing::info!(addr = %bound, "QUIC control listener started");
        if let Some(tx) = ready_tx {
            let _ = tx.send(bound);
        }
        self.serve_quic(endpoint).await
    }

    /// Accepts QUIC control connections from `endpoint`, enforces QUIC Retry
    /// source-address validation, shares the pre-auth admission limits and auth
    /// deadline with TCP, adapts the single bidirectional control stream via
    /// [`QuicConn`], and feeds it into the control handler with transport tag
    /// `"quic"` (matching Go `internal/server/quic.go`).
    pub async fn serve_quic(self: &Arc<Self>, endpoint: quinn::Endpoint) -> Result<(), String> {
        let local_addr = endpoint.local_addr().ok();
        {
            let mut lc = self.lifecycle.lock().unwrap_or_else(|e| e.into_inner());
            lc.quic_local_addr = local_addr;
        }
        let _listener_guard = QuicListenerGuard {
            server: Arc::clone(self),
            endpoint: endpoint.clone(),
        };

        // Wait until the server is marked running (either via `start()` or
        // `mark_running_for_external()`) so early packets aren't rejected during
        // concurrent TCP+QUIC startup.
        if !*self.started_tx.borrow() && !self.is_stopping() {
            self.wait_started().await;
        }

        let mut stop_rx = self.stop_tx.subscribe();
        loop {
            if *stop_rx.borrow() {
                break;
            }
            let incoming = tokio::select! {
                _ = stop_rx.wait_for(|&s| s) => break,
                inc = endpoint.accept() => match inc {
                    Some(inc) => inc,
                    None => break,
                },
            };

            // Every unvalidated address answers a stateless QUIC Retry first so
            // spoofed sources cannot consume pre-auth slots or amplification bytes.
            if !incoming.remote_address_validated() {
                let _ = incoming.retry();
                continue;
            }

            let remote = canonical(incoming.remote_address());
            let remote_str = remote.to_string();
            let ip_key = source_address_key(&remote.ip().to_string());
            let (permit, conn_guard) = match self.admit_connection(&ip_key, "quic") {
                Ok(pair) => pair,
                Err(_) => {
                    incoming.refuse();
                    continue;
                }
            };

            let srv = Arc::clone(self);
            let traffic = self.deps.traffic.clone();
            let auth_deadline = tokio::time::Instant::now() + self.auth_timeout();
            tokio::spawn(async move {
                let mut conn_stop_rx = srv.conn_stop_tx.subscribe();
                let connecting = match incoming.accept() {
                    Ok(c) => c,
                    Err(_) => {
                        srv.metrics_sink()
                            .inc_control_disconnect("quic", CONTROL_CLOSE_LOCAL.as_str());
                        drop(permit);
                        drop(conn_guard);
                        return;
                    }
                };

                let conn = tokio::select! {
                    _ = conn_stop_rx.wait_for(|&s| s) => {
                        srv.metrics_sink()
                            .inc_control_disconnect("quic", CONTROL_CLOSE_SHUTDOWN.as_str());
                        drop(permit);
                        drop(conn_guard);
                        return;
                    }
                    res = tokio::time::timeout_at(auth_deadline, connecting) => match res {
                        Ok(Ok(conn)) => conn,
                        Ok(Err(_)) => {
                            srv.metrics_sink()
                                .inc_control_disconnect("quic", CONTROL_CLOSE_LOCAL.as_str());
                            drop(permit);
                            drop(conn_guard);
                            return;
                        }
                        Err(_) => {
                            srv.metrics_sink()
                                .inc_control_disconnect("quic", CONTROL_CLOSE_AUTH_TIMEOUT.as_str());
                            drop(permit);
                            drop(conn_guard);
                            return;
                        }
                    }
                };

                let (send, recv) = tokio::select! {
                    _ = conn_stop_rx.wait_for(|&s| s) => {
                        conn.close(quinn::VarInt::from_u32(0), b"");
                        srv.metrics_sink()
                            .inc_control_disconnect("quic", CONTROL_CLOSE_SHUTDOWN.as_str());
                        drop(permit);
                        drop(conn_guard);
                        return;
                    }
                    res = tokio::time::timeout_at(auth_deadline, conn.accept_bi()) => match res {
                        Ok(Ok(pair)) => pair,
                        Ok(Err(_)) => {
                            conn.close(quinn::VarInt::from_u32(0), b"");
                            srv.metrics_sink()
                                .inc_control_disconnect("quic", CONTROL_CLOSE_LOCAL.as_str());
                            drop(permit);
                            drop(conn_guard);
                            return;
                        }
                        Err(_) => {
                            conn.close(quinn::VarInt::from_u32(0), b"");
                            srv.metrics_sink()
                                .inc_control_disconnect("quic", CONTROL_CLOSE_AUTH_TIMEOUT.as_str());
                            drop(permit);
                            drop(conn_guard);
                            return;
                        }
                    }
                };

                let conn_for_addr = conn.clone();
                let qconn = match local_addr {
                    Some(la) => QuicConn::with_local_addr(conn, send, recv, la),
                    None => QuicConn::new(conn, send, recv),
                };
                let counted = CountedIo::new(qconn, traffic);
                let mut info = ExternalConnInfo::quic(remote_str);
                info.remote_addr_fn =
                    Some(Arc::new(move || canonical(conn_for_addr.remote_address())));
                srv.serve_admitted_stream(counted, info, permit, conn_guard, auth_deadline)
                    .await;
            });
        }

        // Stop accepting new QUIC connections and let final frames (such as
        // `server_shutdown`) linger cleanly before closing the UDP socket.
        endpoint.set_server_config(None);
        let shutdown_budget = {
            let cfg = self.cfg.read().unwrap_or_else(|e| e.into_inner());
            let nanos = cfg.shutdown_timeout.as_nanos();
            if nanos > 0 {
                Duration::from_nanos(nanos as u64)
            } else {
                Duration::from_secs(30)
            }
        };
        let shutdown_deadline = tokio::time::Instant::now() + shutdown_budget;
        let min_idle = QUIC_CLOSE_LINGER + Duration::from_secs(1);
        let drain_budget = if shutdown_budget > min_idle {
            shutdown_budget - min_idle
        } else {
            shutdown_budget
        };
        let mut active_rx = self.active_conns_tx.subscribe();
        let _ = tokio::time::timeout(drain_budget, active_rx.wait_for(|&n| n == 0)).await;
        let remaining = shutdown_deadline.saturating_duration_since(tokio::time::Instant::now());
        let idle_budget = remaining.min(min_idle);
        if !idle_budget.is_zero() {
            let _ = tokio::time::timeout(idle_budget, endpoint.wait_idle()).await;
        }
        // `_listener_guard` closes `endpoint` and clears `lc.quic_local_addr`.
        Ok(())
    }

    /// Admits and serves an external control stream (e.g., WebSocket from
    /// `noxa-web`, or in-memory `tokio::io::duplex` stream) with identical
    /// pre-auth admission limits, auth deadline, dispatch, and shutdown tracking
    /// (`ServeExternalConn` in `external_conn.go`).
    pub async fn serve_external_conn<S>(
        self: &Arc<Self>,
        stream: S,
        info: ExternalConnInfo,
    ) -> Result<(), ConnectionRejectedError>
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let ip_key = source_address_key(noxa_auth::host_only(&info.remote_addr));
        let (permit, conn_guard) = self.admit_connection(&ip_key, info.transport_label)?;
        let counted = CountedIo::new(stream, self.deps.traffic.clone());
        let auth_deadline = tokio::time::Instant::now() + self.auth_timeout();
        self.serve_admitted_stream(counted, info, permit, conn_guard, auth_deadline)
            .await;
        Ok(())
    }

    fn admit_connection(
        self: &Arc<Self>,
        ip_key: &str,
        transport_label: &'static str,
    ) -> Result<(PreauthPermit, ActiveConnGuard), ConnectionRejectedError> {
        let mut lc = self.lifecycle.lock().unwrap_or_else(|e| e.into_inner());
        if lc.state != LifecycleState::Running || self.is_stopping() {
            return Err(ConnectionRejectedError);
        }
        let Some(permit) = self.preauth.try_acquire(ip_key) else {
            drop(lc);
            self.metrics_sink()
                .inc_control_disconnect(transport_label, CONTROL_CLOSE_PREAUTH_REJECTED.as_str());
            return Err(ConnectionRejectedError);
        };
        lc.active_conns += 1;
        let _ = self.active_conns_tx.send_replace(lc.active_conns);
        drop(lc);
        self.note_ingress_arrival(ip_key, system_time_to_go(SystemTime::now()));
        self.metrics_sink().inc_tcp_connections();
        Ok((
            permit,
            ActiveConnGuard {
                server: Arc::clone(self),
            },
        ))
    }

    fn auth_timeout(&self) -> Duration {
        let cfg = self.cfg.read().unwrap_or_else(|e| e.into_inner());
        if cfg.client_timeout_seconds > 0 && cfg.client_timeout_seconds < 10 {
            Duration::from_secs(cfg.client_timeout_seconds as u64)
        } else {
            Duration::from_secs(10)
        }
    }

    async fn serve_admitted_stream<S>(
        self: &Arc<Self>,
        stream: S,
        info: ExternalConnInfo,
        preauth_permit: PreauthPermit,
        conn_guard: ActiveConnGuard,
        initial_auth_deadline: tokio::time::Instant,
    ) where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let (raw_reader, writer) = tokio::io::split(stream);
        let client = Client::new_with_remote_addr_fn(
            new_client_id(),
            info.remote_addr.clone(),
            info.remote_addr_fn.clone(),
            info.web_transport,
            info.web_origin.clone(),
            info.transport_label,
            Some(Box::new(writer)),
        );
        let mut reader = ActivityReader {
            inner: raw_reader,
            client: Arc::clone(&client),
        };
        self.register_client(&client);

        let mut auth_deadline: Option<tokio::time::Instant> = Some(initial_auth_deadline);
        let mut passkey_window_granted = false;
        let mut pow_window_granted = false;
        let mut standby_window_granted = false;

        tracing::info!(
            client_id = %client.id(),
            remote = %info.remote_addr,
            "client connected"
        );

        let (ping_stop_tx, ping_stop_rx) = watch::channel(false);
        let ping_task = {
            let srv = Arc::clone(self);
            let client_ping = Arc::clone(&client);
            tokio::spawn(async move {
                srv.ping_loop(client_ping, ping_stop_rx).await;
            })
        };
        let mut guard = AdmittedStreamGuard {
            server: Arc::clone(self),
            client: Arc::clone(&client),
            ping_stop_tx,
            ping_abort: ping_task.abort_handle(),
            preauth_permit: Some(preauth_permit),
            conn_guard: Some(conn_guard),
            transport_label: info.transport_label,
            metrics_recorded: false,
            armed: true,
        };

        let mut conn_stop_rx = self.conn_stop_tx.subscribe();
        let mut close_rx = client.subscribe_closed();
        let close_reason: Option<ControlCloseReason>;

        loop {
            if *conn_stop_rx.borrow() {
                close_reason = Some(CONTROL_CLOSE_SHUTDOWN);
                break;
            }
            if *close_rx.borrow() {
                close_reason = Some(CONTROL_CLOSE_LOCAL);
                break;
            }

            let limit = if client.is_authed() {
                MAX_FRAME_SIZE
            } else {
                PREAUTH_FRAME_LIMIT
            };

            let read_res = match auth_deadline {
                Some(deadline) => {
                    tokio::select! {
                        _ = conn_stop_rx.wait_for(|&s| s) => {
                            close_reason = Some(CONTROL_CLOSE_SHUTDOWN);
                            break;
                        }
                        _ = close_rx.wait_for(|&c| c) => {
                            close_reason = Some(CONTROL_CLOSE_LOCAL);
                            break;
                        }
                        res = tokio::time::timeout_at(deadline, read_frame_limit_async(&mut reader, limit)) => {
                            match res {
                                Ok(r) => r,
                                Err(_) => {
                                    close_reason = Some(CONTROL_CLOSE_AUTH_TIMEOUT);
                                    break;
                                }
                            }
                        }
                    }
                }
                None => {
                    tokio::select! {
                        _ = conn_stop_rx.wait_for(|&s| s) => {
                            close_reason = Some(CONTROL_CLOSE_SHUTDOWN);
                            break;
                        }
                        _ = close_rx.wait_for(|&c| c) => {
                            close_reason = Some(CONTROL_CLOSE_LOCAL);
                            break;
                        }
                        r = read_frame_limit_async(&mut reader, limit) => r,
                    }
                }
            };

            let frame = match read_res {
                Ok(f) => f,
                Err(err) => {
                    let mut reason = control_read_close_reason(&err);
                    if reason == CONTROL_CLOSE_READ_TIMEOUT && auth_deadline.is_some() {
                        reason = CONTROL_CLOSE_AUTH_TIMEOUT;
                    }
                    close_reason = Some(reason);
                    if reason != CONTROL_CLOSE_EOF && reason != CONTROL_CLOSE_LOCAL {
                        tracing::warn!(client_id = %client.id(), %reason, "read frame error");
                    }
                    break;
                }
            };

            client.note_read_wait();
            client.note_received(frame.payload.len());

            if auth_deadline.is_some_and(|d| tokio::time::Instant::now() >= d) {
                close_reason = Some(CONTROL_CLOSE_AUTH_TIMEOUT);
                break;
            }

            if auth_deadline.is_some()
                && MessageType(frame.msg_type) == MSG_HANDOVER_COMMIT
                && client.in_handover_standby()
            {
                auth_deadline = Some(tokio::time::Instant::now() + self.handover_commit_window());
            }

            client.clear_read_wait();
            let dispatch_res = match auth_deadline {
                Some(deadline) => {
                    match tokio::time::timeout_at(deadline, self.dispatch(&client, &frame)).await {
                        Ok(r) => r,
                        Err(_) => {
                            close_reason = Some(CONTROL_CLOSE_AUTH_TIMEOUT);
                            break;
                        }
                    }
                }
                None => self.dispatch(&client, &frame).await,
            };
            client.flush_replies().await;
            client.note_read_wait();

            if let Err(err) = dispatch_res {
                close_reason = Some(dispatch_close_reason(&err));
                tracing::warn!(
                    client_id = %client.id(),
                    msg_type = %MessageType(frame.msg_type),
                    error = %err,
                    "dispatch error"
                );
                break;
            }

            // Discoverable passkey login needs user interaction beyond the
            // ordinary handshake timeout: extend the pre-auth deadline once for
            // unauthenticated web transports (tcp.go:1206-1215).
            if let Some(curr) = auth_deadline
                && !passkey_window_granted
                && client.is_web_transport()
                && !client.is_authed()
                && let Some(pk_dl) = client.passkey_login_deadline()
                && let Ok(rem) = pk_dl.duration_since(SystemTime::now())
            {
                let next_dl = tokio::time::Instant::now() + rem;
                if next_dl > curr {
                    auth_deadline = Some(next_dl);
                    passkey_window_granted = true;
                }
            }

            // First PoW challenge extends pre-auth deadline once.
            if let Some(curr) = auth_deadline
                && !pow_window_granted
                && !client.is_authed()
                && let Some(pow_dl) = client.pow_login_deadline()
            {
                let target_sys = UNIX_EPOCH
                    + Duration::from_secs(u64::try_from(pow_dl.unix()).unwrap_or(0))
                    + Duration::from_nanos(u64::try_from(pow_dl.nanosecond()).unwrap_or(0));
                if let Ok(rem) = target_sys.duration_since(SystemTime::now()) {
                    let next_dl = tokio::time::Instant::now() + rem;
                    if next_dl > curr {
                        auth_deadline = Some(next_dl);
                        pow_window_granted = true;
                    }
                }
            }

            // Update handover standby extends pre-auth deadline to its standby window.
            if auth_deadline.is_some()
                && !standby_window_granted
                && !client.is_authed()
                && let Some(standby_dl) = client.handover_deadline()
            {
                let rem = standby_dl
                    .duration_since(SystemTime::now())
                    .unwrap_or(Duration::ZERO);
                auth_deadline = Some(tokio::time::Instant::now() + rem);
                standby_window_granted = true;
            }

            // Authentication completed: release pre-auth slot & clear auth deadline.
            if auth_deadline.is_some() && client.is_authed() {
                if let Some(p) = guard.preauth_permit.as_mut() {
                    p.release();
                }
                auth_deadline = None;
                // Guests have user_id == 0 and no offline spool. Run post-auth
                // extension hooks (offline spool replay) strictly AFTER clearing
                // `auth_deadline` so replay's own timeout governs without tripping
                // `CONTROL_CLOSE_AUTH_TIMEOUT`.
                let uid = client.user_id();
                if uid > 0
                    && !client.is_closed()
                    && !client.session_revoked()
                    && let Some(ext) = self.deps.extension_dispatcher.as_ref()
                {
                    ext.on_authenticated(self, &client, uid).await;
                }
                if client.is_closed() || client.session_revoked() {
                    close_reason = Some(CONTROL_CLOSE_LOCAL);
                    break;
                }
            }
        }

        // Shutdown ping loop and drop both halves of the socket immediately so
        // parked ResumeEntries holding Arc<Client> never keep sockets open.
        client.close_connection();
        let _ = guard.ping_stop_tx.send_replace(true);
        let _ = ping_task.await;
        drop(reader);
        client.drop_writer().await;

        let final_reason = client
            .close_cause()
            .or(close_reason)
            .unwrap_or(CONTROL_CLOSE_LOCAL);
        client.set_read_close(final_reason);
        tracing::info!(client_id = %client.id(), reason = %final_reason, "client disconnected");
        self.metrics_sink()
            .inc_control_disconnect(info.transport_label, final_reason.as_str());
        guard.metrics_recorded = true;

        if self.deps.authority.is_some() {
            self.on_disconnect(&client).await;
            self.unregister_client(&client);
        } else {
            self.unregister_client(&client);
            self.on_disconnect(&client).await;
        }
        client.mark_gone();
        if let Some(p) = guard.preauth_permit.as_mut() {
            p.release();
        }
        guard.armed = false;
        drop(guard);
    }

    async fn ping_loop(&self, client: Arc<Client>, mut stop_rx: watch::Receiver<bool>) {
        let mut ticker = tokio::time::interval(FAST_HEARTBEAT_CHECK);
        ticker.tick().await;
        let mut last_ping = Instant::now();
        let mut last_tick = last_ping;
        let mut conn_stop_rx = self.conn_stop_tx.subscribe();
        let mut close_rx = client.subscribe_closed();

        loop {
            tokio::select! {
                _ = stop_rx.wait_for(|&s| s) => return,
                _ = conn_stop_rx.wait_for(|&s| s) => return,
                _ = close_rx.wait_for(|&c| c) => return,
                _ = ticker.tick() => {}
            }
            if *close_rx.borrow() || *conn_stop_rx.borrow() || *stop_rx.borrow() {
                return;
            }
            let now = Instant::now();
            let stalled = now.saturating_duration_since(last_tick) > FAST_HEARTBEAT_STALL;
            last_tick = now;

            let timeout_secs = self
                .cfg
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .client_timeout_seconds;

            if !stalled
                && timeout_secs > 0
                && let Some(idle) = client.fast_heartbeat_lost()
            {
                client.mark_close_cause(CONTROL_CLOSE_SERVER_INACTIVITY);
                tracing::info!(
                    reason = CONTROL_CLOSE_SERVER_INACTIVITY.as_str(),
                    idle_ms = idle.as_millis() as u64,
                    fast_heartbeat = true,
                    "control connection closed"
                );
                client.close_connection();
                return;
            }

            let interval = if client.is_fast_heartbeat() {
                FAST_SERVER_PING_INTERVAL
            } else {
                SERVER_PING_INTERVAL
            };
            if now.saturating_duration_since(last_ping) < interval {
                continue;
            }
            last_ping = now;

            // Unauthenticated web passkey ceremonies and update-handover
            // standbys have their own bounded pre-auth deadlines enforced by
            // the read loop; do not cut them off early on small
            // `client_timeout_seconds` while the browser is at the chooser.
            let sys_now = SystemTime::now();
            if !stalled && timeout_secs > 0 && !inactivity_check_suppressed(&client, sys_now) {
                let idle = sys_now
                    .duration_since(client.last_activity())
                    .unwrap_or(Duration::ZERO);
                if idle > Duration::from_secs(timeout_secs as u64) {
                    client.mark_close_cause(CONTROL_CLOSE_SERVER_INACTIVITY);
                    tracing::info!(
                        reason = CONTROL_CLOSE_SERVER_INACTIVITY.as_str(),
                        idle_ms = idle.as_millis() as u64,
                        timeout_seconds = timeout_secs,
                        "control connection closed"
                    );
                    client.close_connection();
                    return;
                }
            }

            client.note_ping_sent();
            let _ = self
                .write_frame_with_ceiling(
                    &client,
                    &noxa_netproto::encode(MSG_PING, &Ping).expect("Ping encodes"),
                    PING_WRITE_TIMEOUT,
                )
                .await;
        }
    }
}

/// Reports whether `ping_loop` should skip the `client_timeout_seconds`
/// inactivity close because `client` is unauthenticated and inside an active
/// bounded pre-auth window (discoverable passkey ceremony or handover standby).
pub(crate) fn inactivity_check_suppressed(client: &Client, now: SystemTime) -> bool {
    if client.is_authed() {
        return false;
    }
    client.passkey_login_deadline().is_some_and(|dl| now < dl)
        || client.handover_deadline().is_some_and(|dl| now < dl)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::passkeys::PasskeyCeremony;

    #[test]
    fn passkey_and_handover_windows_suppress_inactivity_close_only_preauth() {
        let client = Client::new(
            "c-pk".to_string(),
            "127.0.0.1:1234".to_string(),
            true,
            String::new(),
            "web",
            None,
        );
        let now = SystemTime::now();
        assert!(!inactivity_check_suppressed(&client, now));

        // Active discoverable passkey ceremony suppresses pre-auth inactivity close.
        client.set_passkey_ceremony(Some(PasskeyCeremony {
            action: noxa_netproto::DEVICE_ACTION_PASSKEY_LOGIN_FINISH.to_string(),
            challenge: "ch".to_string(),
            user_handle: Vec::new(),
            nonce: Vec::new().into(),
            ed_public: String::new(),
            x_public: String::new(),
            expires: now + Duration::from_secs(60),
        }));
        assert!(inactivity_check_suppressed(&client, now));
        // Once the ceremony deadline passes, inactivity close resumes.
        assert!(!inactivity_check_suppressed(
            &client,
            now + Duration::from_secs(61)
        ));

        // Once authenticated, inactivity close is no longer suppressed.
        client.set_identity("alice", "Alice", 1, false);
        assert!(!inactivity_check_suppressed(&client, now));
    }

    #[test]
    fn quic_steps_aside_for_shared_udp_port() {
        let cases = [
            ("defaults", ":12333", "", ":12334", "", false),
            ("probe port", ":12333", "", "0.0.0.0:12333", "", true),
            ("webrtc port", ":12333", "", ":12334", ":12333", true),
            ("own quic addr", ":12333", ":12400", ":12333", "", false),
            (
                "ephemeral :0 never collides",
                ":0",
                "",
                "0.0.0.0:0",
                "[::]:0",
                false,
            ),
            ("malformed port ignored", ":abc", "", ":abc", "", false),
        ];
        for (name, tcp_addr, quic_addr, udp_addr, webrtc_udp_addr, want) in cases {
            let mut cfg = noxa_config::Config::default();
            cfg.tcp_addr = tcp_addr.to_string();
            cfg.quic_addr = quic_addr.to_string();
            cfg.udp_addr = udp_addr.to_string();
            cfg.webrtc.udp_addr = webrtc_udp_addr.to_string();
            let srv = TcpServer::new(cfg, crate::Deps::default());
            assert_eq!(srv.quic_port_shared(), want, "case: {name}");
        }
        assert_eq!(split_port(":12333"), Some("12333"));
        assert_eq!(split_port("[::]:12333"), Some("12333"));
        assert_eq!(split_port(":abc"), None);
        assert_eq!(split_port("[::]:12:34"), None);
        assert_eq!(split_port(":99999"), None);
        assert_eq!(split_port(":+80"), None);
    }
}
