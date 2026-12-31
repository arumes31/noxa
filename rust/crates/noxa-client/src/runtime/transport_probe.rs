//! Control-transport TLS 1.3 + TOFU dialing, QUIC/TCP racing & fallback,
//! sleep-resume liveness probing, and synthetic connection benchmark lifecycle
//! (port of `client/conn_probe.go`, `client/conn_quic.go`, and
//! `client/connection_benchmark.go`).

use std::fmt;
use std::future::Future;
use std::io;
use std::net::IpAddr;
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use noxa_connectionbenchmark::{BenchmarkResult, Options as BenchmarkOptions, Progress};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{WebPkiSupportedAlgorithms, verify_tls12_signature, verify_tls13_signature};
use rustls::pki_types::{CertificateDer, IpAddr as PkiIpAddr, ServerName, UnixTime};
use rustls::{ClientConfig, DigitallySignedStruct, Error as TlsError};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;
use tokio::sync::watch;
use tokio_rustls::TlsConnector;
use zeroize::Zeroizing;

use crate::tofu::{KnownServers, TofuError, TrustStatus};

use super::conn::{ConnError, ConnManager};

/// Boxed `Send` future used across runtime transport & benchmark traits.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Async duplex transport stream carried by a control connection.
pub trait AsyncStream: AsyncRead + AsyncWrite + Unpin + Send + 'static {}

impl<T: AsyncRead + AsyncWrite + Unpin + Send + 'static> AsyncStream for T {}

/// Transport protocol backing an established control connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransportKind {
    TcpTls,
    Quic,
    Plaintext,
}

impl TransportKind {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::TcpTls | Self::Plaintext => "tcp",
            Self::Quic => "quic",
        }
    }
}

/// Established duplex stream plus metadata about how it was dialed.
pub struct DialedStream {
    pub stream: Box<dyn AsyncStream>,
    pub transport: TransportKind,
    pub remote_addr: Option<String>,
}

impl fmt::Debug for DialedStream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DialedStream")
            .field("transport", &self.transport)
            .field("remote_addr", &self.remote_addr)
            .finish()
    }
}

/// Default QUIC head-start before racing TCP/TLS (`quicHeadStart`).
pub const DEFAULT_QUIC_HEAD_START: Duration = Duration::from_millis(300);

/// Default TCP dial timeout matching Go's `net.Dialer{Timeout: 5 * time.Second}`.
pub const DEFAULT_DIAL_TIMEOUT: Duration = Duration::from_secs(5);

/// How long a resume liveness probe waits for any server frame (`resumeProbeTimeout`).
pub const RESUME_PROBE_TIMEOUT: Duration = Duration::from_secs(5);

/// ALPN protocol name for QUIC control connections (matching `noxa_quicconn::ALPN`
/// and Go `internal/quicconn`).
pub const QUIC_CONTROL_ALPN: &str = "noxa-control/1";

/// Error returned when a connection benchmark is requested on an E2EE server
/// (`errConnectionBenchmarkE2EE` in `client/connection_benchmark.go`).
pub const ERR_CONNECTION_BENCHMARK_E2EE_RUNTIME: &str = "connection_benchmark_unavailable_e2ee: the connection benchmark is unavailable while channel media is end-to-end encrypted";

/// Result of one pinned transport dial attempt (`pinnedDial`).
/// Each racing transport owns its own instance so concurrent attempts can never
/// mix certificate metadata.
pub struct PinnedDialResult {
    pub stream: Option<DialedStream>,
    pub err: Option<ConnError>,
    pub fingerprint: String,
    pub cert_der: Vec<u8>,
    pub first_seen: bool,
    pub not_before: Option<SystemTime>,
    pub not_after: Option<SystemTime>,
}

impl fmt::Debug for PinnedDialResult {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PinnedDialResult")
            .field("has_stream", &self.stream.is_some())
            .field("err", &self.err)
            .field("fingerprint", &self.fingerprint)
            .field("cert_der_len", &self.cert_der.len())
            .field("first_seen", &self.first_seen)
            .field("not_before", &self.not_before)
            .field("not_after", &self.not_after)
            .finish()
    }
}

impl PinnedDialResult {
    /// Reports whether this attempt reached a terminal decision (success or
    /// fail-closed trust error) matching Go's `final(d)`.
    #[must_use]
    pub fn is_final(&self) -> bool {
        match &self.err {
            None => self.stream.is_some(),
            Some(err) => err.is_trust_terminal(),
        }
    }

    /// Creates a failed dial result carrying only an error.
    #[must_use]
    pub fn failure(err: ConnError) -> Self {
        Self {
            stream: None,
            err: Some(err),
            fingerprint: String::new(),
            cert_der: Vec::new(),
            first_seen: false,
            not_before: None,
            not_after: None,
        }
    }
}

/// Optional QUIC transport dialer.
///
/// `internal/quicconn` is parked in Rust per ADR-012 (`rust/MAP.md`), so
/// production uses [`NoopQuicDialer`] (which fails immediately so TCP/TLS 1.3
/// takes over without waiting for `quic_head_start`), while tests or future
/// QUIC backends can plug in a custom implementation with identical TOFU
/// certificate verification and race/fallback semantics.
pub trait QuicDialer: Send + Sync {
    fn dial_quic<'a>(
        &'a self,
        addr: &'a str,
        tls_config: ClientConfig,
        state: Arc<Mutex<TofuHandshakeState>>,
    ) -> BoxFuture<'a, Result<DialedStream, ConnError>>;
}

/// Default QUIC dialer when QUIC is parked: returns immediately so TCP/TLS
/// proceeds without delay.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopQuicDialer;

impl QuicDialer for NoopQuicDialer {
    fn dial_quic<'a>(
        &'a self,
        _addr: &'a str,
        _tls_config: ClientConfig,
        _state: Arc<Mutex<TofuHandshakeState>>,
    ) -> BoxFuture<'a, Result<DialedStream, ConnError>> {
        Box::pin(async {
            Err(ConnError::Transport(
                "QUIC control transport unavailable".to_owned(),
            ))
        })
    }
}

/// Certificate metadata and trust-store error captured during a single TLS 1.3
/// handshake.
#[derive(Debug, Default)]
pub struct TofuHandshakeState {
    pub fingerprint: String,
    pub cert_der: Vec<u8>,
    pub first_seen: bool,
    pub not_before: Option<SystemTime>,
    pub not_after: Option<SystemTime>,
    pub trust_err: Option<ConnError>,
}

/// Fail-closed TOFU `ServerCertVerifier` backed by `noxa-tlscert::provider()`
/// (`aws-lc-rs`, zero `ring`) and [`KnownServers`].
struct TofuCertVerifier {
    known_servers: Option<Arc<KnownServers>>,
    canonical_addr: String,
    state: Arc<Mutex<TofuHandshakeState>>,
    algorithms: WebPkiSupportedAlgorithms,
}

impl fmt::Debug for TofuCertVerifier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TofuCertVerifier")
            .field("has_known_servers", &self.known_servers.is_some())
            .field("canonical_addr", &self.canonical_addr)
            .finish()
    }
}

impl ServerCertVerifier for TofuCertVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, TlsError> {
        if end_entity.is_empty() {
            return Err(TlsError::General(
                "server presented no TLS certificate".to_owned(),
            ));
        }
        let leaf = noxa_tlscert::leaf(std::slice::from_ref(end_entity))
            .map_err(|e| TlsError::General(format!("invalid TLS certificate: {e}")))?;
        let fingerprint = noxa_tlscert::fingerprint_der(end_entity.as_ref());
        let not_before = offset_datetime_to_system_time(leaf.validity().not_before.to_datetime());
        let not_after = offset_datetime_to_system_time(leaf.validity().not_after.to_datetime());

        let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        st.fingerprint = fingerprint.clone();
        st.cert_der.clear();
        st.cert_der.extend_from_slice(end_entity.as_ref());
        st.not_before = not_before;
        st.not_after = not_after;
        st.first_seen = false;
        st.trust_err = None;

        let Some(ks) = &self.known_servers else {
            return Ok(ServerCertVerified::assertion());
        };
        match ks.verify(&self.canonical_addr, &fingerprint) {
            Ok(TrustStatus::Ok) => Ok(ServerCertVerified::assertion()),
            Ok(TrustStatus::Unknown) => {
                st.first_seen = true;
                Ok(ServerCertVerified::assertion())
            }
            Ok(TrustStatus::Mismatch) => {
                st.trust_err = Some(ConnError::Tofu(TofuError::FingerprintMismatch));
                Err(TlsError::General(
                    TofuError::FingerprintMismatch.to_string(),
                ))
            }
            Err(err) => {
                let wrapped = ConnError::Tofu(err.clone());
                st.trust_err = Some(wrapped);
                Err(TlsError::General(format!(
                    "TLS trust store unavailable: {err}"
                )))
            }
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        verify_tls12_signature(message, cert, dss, &self.algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        verify_tls13_signature(message, cert, dss, &self.algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.algorithms.supported_schemes()
    }
}

fn offset_datetime_to_system_time(dt: time::OffsetDateTime) -> Option<SystemTime> {
    let secs = dt.unix_timestamp();
    let nanos = dt.nanosecond();
    if secs >= 0 {
        UNIX_EPOCH.checked_add(Duration::new(u64::try_from(secs).ok()?, nanos))
    } else {
        let abs_secs = secs.checked_neg()?;
        let base = UNIX_EPOCH.checked_sub(Duration::from_secs(u64::try_from(abs_secs).ok()?))?;
        base.checked_add(Duration::from_nanos(u64::from(nanos)))
    }
}

/// Builds a TLS 1.3-only `rustls::ClientConfig` using `noxa_tlscert::provider()`
/// (`aws-lc-rs`, zero `ring`) and a fail-closed TOFU certificate verifier.
pub fn build_tofu_tls_config(
    known_servers: Option<Arc<KnownServers>>,
    canonical_addr: String,
    alpn: Option<&[u8]>,
) -> (ClientConfig, Arc<Mutex<TofuHandshakeState>>) {
    let provider = Arc::new(noxa_tlscert::provider());
    let algorithms = provider.signature_verification_algorithms;
    let state = Arc::new(Mutex::new(TofuHandshakeState::default()));
    let verifier = Arc::new(TofuCertVerifier {
        known_servers,
        canonical_addr,
        state: Arc::clone(&state),
        algorithms,
    });
    let mut cfg = ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .expect("aws-lc-rs supports TLS 1.3")
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_no_client_auth();
    if let Some(proto) = alpn {
        cfg.alpn_protocols = vec![proto.to_vec()];
    }
    (cfg, state)
}

/// Extracts a `rustls` `ServerName` from `host:port` (or `[ipv6]:port`).
#[must_use]
pub fn server_name_for_addr(addr: &str) -> ServerName<'static> {
    let host = if let Some(rest) = addr.strip_prefix('[') {
        rest.split(']').next().unwrap_or("localhost")
    } else {
        addr.rsplit_once(':').map_or(addr, |(h, _)| h)
    };
    if let Ok(ip) = host.parse::<IpAddr>() {
        let pki = match ip {
            IpAddr::V4(v4) => PkiIpAddr::V4(v4.into()),
            IpAddr::V6(v6) => PkiIpAddr::V6(v6.into()),
        };
        ServerName::IpAddress(pki)
    } else {
        ServerName::try_from(host.to_owned())
            .unwrap_or_else(|_| ServerName::try_from("localhost".to_owned()).expect("localhost"))
    }
}

fn finish_dial_attempt(
    result: Result<DialedStream, ConnError>,
    state: &Arc<Mutex<TofuHandshakeState>>,
) -> PinnedDialResult {
    let st = state.lock().unwrap_or_else(PoisonError::into_inner);
    match result {
        Ok(stream) => PinnedDialResult {
            stream: Some(stream),
            err: None,
            fingerprint: st.fingerprint.clone(),
            cert_der: st.cert_der.clone(),
            first_seen: st.first_seen,
            not_before: st.not_before,
            not_after: st.not_after,
        },
        Err(err) => {
            let final_err = st.trust_err.clone().unwrap_or(err);
            PinnedDialResult {
                stream: None,
                err: Some(final_err),
                fingerprint: st.fingerprint.clone(),
                cert_der: st.cert_der.clone(),
                first_seen: st.first_seen,
                not_before: st.not_before,
                not_after: st.not_after,
            }
        }
    }
}

/// Dials a control server over TCP + TLS 1.3 with fail-closed TOFU verification.
pub async fn dial_pinned_tcp(
    addr: &str,
    known_servers: Option<Arc<KnownServers>>,
    canonical_addr: &str,
    dial_timeout: Duration,
) -> PinnedDialResult {
    let (tls_cfg, state) = build_tofu_tls_config(known_servers, canonical_addr.to_owned(), None);
    let tcp = match tokio::time::timeout(dial_timeout, TcpStream::connect(addr)).await {
        Ok(Ok(stream)) => stream,
        Ok(Err(err)) => return PinnedDialResult::failure(ConnError::Io(err.to_string())),
        Err(_) => return PinnedDialResult::failure(ConnError::Timeout("dial tcp timeout".into())),
    };
    let remote_addr = tcp.peer_addr().ok().map(|a| a.to_string());
    let connector = TlsConnector::from(Arc::new(tls_cfg));
    let server_name = server_name_for_addr(addr);
    let tls_result =
        match tokio::time::timeout(dial_timeout, connector.connect(server_name, tcp)).await {
            Ok(Ok(stream)) => Ok(DialedStream {
                stream: Box::new(stream),
                transport: TransportKind::TcpTls,
                remote_addr,
            }),
            Ok(Err(err)) => Err(ConnError::Tls(err.to_string())),
            Err(_) => Err(ConnError::Timeout("TLS handshake timeout".into())),
        };
    finish_dial_attempt(tls_result, &state)
}

async fn dial_pinned_quic(
    quic_dialer: &dyn QuicDialer,
    addr: &str,
    known_servers: Option<Arc<KnownServers>>,
    canonical_addr: &str,
) -> PinnedDialResult {
    let (tls_cfg, state) = build_tofu_tls_config(
        known_servers,
        canonical_addr.to_owned(),
        Some(QUIC_CONTROL_ALPN.as_bytes()),
    );
    let res = quic_dialer
        .dial_quic(addr, tls_cfg, Arc::clone(&state))
        .await;
    finish_dial_attempt(res, &state)
}

struct AbortOnDrop<T>(Option<tokio::task::JoinHandle<T>>);

impl<T> AbortOnDrop<T> {
    fn new(handle: tokio::task::JoinHandle<T>) -> Self {
        Self(Some(handle))
    }

    fn take(&mut self) -> Option<tokio::task::JoinHandle<T>> {
        self.0.take()
    }

    fn abort(&mut self) {
        if let Some(handle) = self.0.take() {
            handle.abort();
        }
    }
}

impl<T> Future for AbortOnDrop<T> {
    type Output = Result<T, tokio::task::JoinError>;

    fn poll(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Self::Output> {
        let handle = self
            .0
            .as_mut()
            .expect("AbortOnDrop polled after completion or take");
        match Pin::new(handle).poll(cx) {
            std::task::Poll::Ready(out) => {
                self.0 = None;
                std::task::Poll::Ready(out)
            }
            std::task::Poll::Pending => std::task::Poll::Pending,
        }
    }
}

impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        if let Some(handle) = self.0.take() {
            handle.abort();
        }
    }
}

/// Dials a secured control transport, racing QUIC (given `quic_head_start`)
/// against TCP/TLS 1.3 (`dialPinned` in `client/conn_quic.go`).
///
/// A trust failure (fingerprint mismatch or trust store unavailable) on either
/// transport is final and prevents falling back to the other transport or to
/// plaintext.
pub async fn dial_pinned(
    addr: &str,
    known_servers: Option<Arc<KnownServers>>,
    canonical_addr: &str,
    use_quic: bool,
    quic_head_start: Duration,
    dial_timeout: Duration,
    quic_dialer: Option<Arc<dyn QuicDialer>>,
) -> PinnedDialResult {
    let Some(quic) = quic_dialer.filter(|_| use_quic) else {
        return dial_pinned_tcp(addr, known_servers, canonical_addr, dial_timeout).await;
    };

    let addr_q = addr.to_owned();
    let canonical_q = canonical_addr.to_owned();
    let ks_q = known_servers.clone();
    let mut quic_task = AbortOnDrop::new(tokio::spawn(async move {
        dial_pinned_quic(quic.as_ref(), &addr_q, ks_q, &canonical_q).await
    }));

    // Give QUIC a head start before launching TCP/TLS.
    tokio::select! {
        res = &mut quic_task => {
            if let Ok(d) = res && d.is_final() {
                return d;
            }
            return dial_pinned_tcp(addr, known_servers, canonical_addr, dial_timeout).await;
        }
        () = tokio::time::sleep(quic_head_start) => {}
    }

    let addr_t = addr.to_owned();
    let canonical_t = canonical_addr.to_owned();
    let ks_t = known_servers;
    let mut tcp_task = AbortOnDrop::new(tokio::spawn(async move {
        dial_pinned_tcp(&addr_t, ks_t, &canonical_t, dial_timeout).await
    }));

    tokio::select! {
        res = &mut quic_task => {
            if let Ok(d) = res && d.is_final() {
                tcp_task.abort();
                return d;
            }
            match tcp_task.await {
                Ok(d) => d,
                Err(_) => PinnedDialResult::failure(ConnError::Transport("tcp dial task cancelled".into())),
            }
        }
        res = &mut tcp_task => {
            let tcp_res = match res {
                Ok(d) => d,
                Err(_) => PinnedDialResult::failure(ConnError::Transport("tcp dial task cancelled".into())),
            };
            if !tcp_res.is_final() {
                // TCP failed for an ordinary reason: allow an almost-finished
                // QUIC handshake up to 1s to win.
                match tokio::time::timeout(Duration::from_secs(1), &mut quic_task).await {
                    Ok(Ok(q)) if q.is_final() => return q,
                    Ok(_) => return tcp_res,
                    Err(_) => {}
                }
            }
            // Give a still-pending losing QUIC attempt up to 2s to finish and
            // drop cleanly, then abort it so pre-auth slots never leak.
            if let Some(mut handle) = quic_task.take() {
                tokio::spawn(async move {
                    if tokio::time::timeout(Duration::from_secs(2), &mut handle)
                        .await
                        .is_err()
                    {
                        handle.abort();
                    }
                });
            }
            tcp_res
        }
    }
}

/// Formats a control-read failure with transport name and error kind/OS code,
/// deliberately omitting IP addresses and hostnames (`readFailure` in
/// `client/conn_quic.go`).
#[must_use]
pub fn read_failure_summary(transport: TransportKind, err: &io::Error) -> String {
    let mut part = format!("io::Error({:?})", err.kind());
    if let Some(code) = err.raw_os_error() {
        part.push_str(&format!("(os={code})"));
    }
    format!("transport={} error={part}", transport.as_str())
}

/// Probes every provided connection after sleep resume and returns how many
/// connections were actively probed (`ProbeConnections` in `client/conn_probe.go`).
pub async fn probe_connections(managers: &[Arc<ConnManager>]) -> usize {
    // All at once: a dead connection must not hold up the check of the others.
    let mut probes = tokio::task::JoinSet::new();
    for cm in managers {
        let cm = Arc::clone(cm);
        probes.spawn(async move { cm.probe_liveness(RESUME_PROBE_TIMEOUT).await });
    }
    let results = probes.join_all().await;
    results.into_iter().filter(|probed| *probed).count()
}

// --- Connection benchmark lifecycle (port of client/connection_benchmark.go) ---

/// Renderer-safe benchmark status: timing only, never addresses, credentials,
/// or ephemeral identity keys (`ConnectionBenchmarkStatus`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ConnectionBenchmarkStatus {
    pub id: String,
    pub phase: String,
    pub elapsed_seconds: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<BenchmarkResult>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub error: String,
}

/// Async runner seam for synthetic RTP benchmarks (allows deterministic testing
/// without public network traffic).
pub trait ConnectionBenchmarkRunner: Send + Sync {
    fn run<'a>(
        &'a self,
        options: BenchmarkOptions,
        cancel: watch::Receiver<bool>,
        progress: Arc<dyn Fn(Progress) + Send + Sync>,
    ) -> BoxFuture<'a, Result<BenchmarkResult, String>>;
}

/// Default runner delegating to [`noxa_connectionbenchmark::run`].
#[derive(Debug, Default, Clone, Copy)]
pub struct DefaultBenchmarkRunner;

impl ConnectionBenchmarkRunner for DefaultBenchmarkRunner {
    fn run<'a>(
        &'a self,
        options: BenchmarkOptions,
        mut cancel: watch::Receiver<bool>,
        progress: Arc<dyn Fn(Progress) + Send + Sync>,
    ) -> BoxFuture<'a, Result<BenchmarkResult, String>> {
        Box::pin(async move {
            tokio::select! {
                biased;
                _ = wait_cancelled(&mut cancel) => Err("cancelled".to_owned()),
                res = noxa_connectionbenchmark::run(options, Some(progress)) => {
                    res.map_err(|e| e.to_string())
                }
            }
        })
    }
}

async fn wait_cancelled(rx: &mut watch::Receiver<bool>) {
    let _ = rx.wait_for(|&flag| flag).await;
}

struct BenchmarkOpState {
    tab_id: String,
    status: ConnectionBenchmarkStatus,
    cancel: Option<watch::Sender<bool>>,
    timed_out: bool,
}

/// Single-flight synthetic connection benchmark manager bound to a tab and
/// connection epoch (`connectionBenchmarkOperation`).
pub struct ConnectionBenchmarkManager {
    inner: Arc<Mutex<BenchmarkOpState>>,
    runner: Arc<dyn ConnectionBenchmarkRunner>,
    timeout: Duration,
}

impl Default for ConnectionBenchmarkManager {
    fn default() -> Self {
        Self::new(Arc::new(DefaultBenchmarkRunner))
    }
}

impl fmt::Debug for ConnectionBenchmarkManager {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let st = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        f.debug_struct("ConnectionBenchmarkManager")
            .field("tab_id", &st.tab_id)
            .field("status", &st.status)
            .field("running", &st.cancel.is_some())
            .finish()
    }
}

impl ConnectionBenchmarkManager {
    /// Creates a benchmark manager using `runner` and the default 45s timeout.
    #[must_use]
    pub fn new(runner: Arc<dyn ConnectionBenchmarkRunner>) -> Self {
        Self {
            inner: Arc::new(Mutex::new(BenchmarkOpState {
                tab_id: String::new(),
                status: ConnectionBenchmarkStatus::default(),
                cancel: None,
                timed_out: false,
            })),
            runner,
            timeout: Duration::from_secs(45),
        }
    }

    /// Overrides the per-benchmark timeout (useful in tests).
    #[must_use]
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Starts a single synthetic self-echo benchmark scoped to `tab_id` and
    /// `cm`'s current TLS connection epoch (`StartConnectionBenchmark`).
    pub fn start(
        &self,
        tab_id: &str,
        cm: Arc<ConnManager>,
        server_password: Zeroizing<String>,
    ) -> Result<ConnectionBenchmarkStatus, String> {
        let (connected, tls_used, fingerprint, supports_media_e2ee, remote_addr, epoch) =
            cm.benchmark_snapshot();
        if !connected || !tls_used || fingerprint.is_empty() {
            return Err("a connected, trusted TLS server tab is required".to_owned());
        }
        if supports_media_e2ee {
            return Err(ERR_CONNECTION_BENCHMARK_E2EE_RUNTIME.to_owned());
        }
        let address = remote_addr
            .filter(|a| !a.is_empty())
            .ok_or_else(|| "a connected, trusted TLS server tab is required".to_owned())?;

        let mut buf = [0u8; 12];
        getrandom::fill(&mut buf).map_err(|e| e.to_string())?;
        let id = hex::encode(buf);

        let (cancel_tx, cancel_rx) = watch::channel(false);
        let status = ConnectionBenchmarkStatus {
            id: id.clone(),
            phase: "connecting".to_owned(),
            elapsed_seconds: 0,
            result: None,
            error: String::new(),
        };

        {
            let mut st = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
            if st.cancel.is_some() {
                return Err("a connection test is already running".to_owned());
            }
            st.tab_id = tab_id.to_owned();
            st.status = status.clone();
            st.cancel = Some(cancel_tx.clone());
            st.timed_out = false;
        }

        let opts = BenchmarkOptions {
            address,
            fingerprint,
            server_password: (*server_password).clone(),
        };
        let inner = Arc::clone(&self.inner);
        let runner = Arc::clone(&self.runner);
        let timeout = self.timeout;
        let run_id = id.clone();
        let watch_cm = Arc::downgrade(&cm);
        drop(cm);

        tokio::spawn(async move {
            // Watch the original connection's epoch and cancel immediately if
            // it disconnects or reconnects.
            let watch_cancel = cancel_tx.clone();
            let mut watch_stop = cancel_rx.clone();
            let watcher_cm = watch_cm.clone();
            let watcher = tokio::spawn(async move {
                let mut tick = tokio::time::interval(Duration::from_millis(200));
                tick.tick().await;
                loop {
                    tokio::select! {
                        biased;
                        _ = wait_cancelled(&mut watch_stop) => return,
                        _ = tick.tick() => {
                            let still_owned = watcher_cm
                                .upgrade()
                                .is_some_and(|m| m.is_epoch_active(epoch));
                            if !still_owned {
                                let _ = watch_cancel.send(true);
                                return;
                            }
                        }
                    }
                }
            });

            let progress_inner = Arc::clone(&inner);
            let progress_id = run_id.clone();
            let progress: Arc<dyn Fn(Progress) + Send + Sync> = Arc::new(move |p: Progress| {
                let mut st = progress_inner
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                if st.status.id == progress_id {
                    st.status.phase = p.phase;
                    st.status.elapsed_seconds = p.elapsed_seconds;
                }
            });

            let run_future = runner.run(opts, cancel_rx.clone(), progress);
            let outcome = tokio::time::timeout(timeout, run_future).await;
            let was_cancelled = *cancel_rx.borrow();
            let _ = cancel_tx.send(true);
            let _ = watcher.await;
            let epoch_still_active = watch_cm.upgrade().is_some_and(|c| c.is_epoch_active(epoch));

            let mut st = inner.lock().unwrap_or_else(PoisonError::into_inner);
            if st.status.id != run_id {
                return;
            }
            st.cancel = None;
            match outcome {
                Err(_) => {
                    st.timed_out = true;
                    st.status.phase = "failed".to_owned();
                    st.status.error = "The connection test timed out.".to_owned();
                }
                Ok(_) if was_cancelled || !epoch_still_active => {
                    st.status.phase = "cancelled".to_owned();
                }
                Ok(Err(_)) => {
                    // Never expose raw transport errors, which may contain addresses.
                    st.status.phase = "failed".to_owned();
                    st.status.error = "Connection test unavailable. This server must allow temporary guests and private Echo Test, with a reachable trusted media connection.".to_owned();
                }
                Ok(Ok(result)) => {
                    st.status.phase = "complete".to_owned();
                    st.status.result = Some(result);
                }
            }
        });

        Ok(status)
    }

    /// Runs one benchmark to its end; the error is a sentence for the user.
    pub async fn run(
        &self,
        tab_id: &str,
        cm: Arc<ConnManager>,
        server_password: Zeroizing<String>,
    ) -> Result<BenchmarkResult, String> {
        let id = self.start(tab_id, cm, server_password)?.id;
        loop {
            tokio::time::sleep(Duration::from_millis(100)).await;
            let status = self.status_for_tab(tab_id, &id)?;
            match status.phase.as_str() {
                "complete" => return Ok(status.result.unwrap_or_default()),
                "failed" => return Err(status.error),
                "cancelled" => return Err("The connection changed during the test.".to_owned()),
                _ => {}
            }
        }
    }

    /// Reads the status only if it belongs to `(tab_id, id)`
    /// (`ConnectionBenchmarkStatusForTab`).
    pub fn status_for_tab(
        &self,
        tab_id: &str,
        id: &str,
    ) -> Result<ConnectionBenchmarkStatus, String> {
        let st = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        if tab_id.is_empty() || id.is_empty() || st.tab_id != tab_id || st.status.id != id {
            return Err("connection test is not available for this tab".to_owned());
        }
        Ok(st.status.clone())
    }

    /// Cancels the benchmark only if it belongs to `(tab_id, id)`
    /// (`CancelConnectionBenchmark`).
    pub fn cancel_for_tab(&self, tab_id: &str, id: &str) -> Result<(), String> {
        let cancel = {
            let st = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
            if tab_id.is_empty() || id.is_empty() || st.tab_id != tab_id || st.status.id != id {
                return Err("connection test is not available for this tab".to_owned());
            }
            st.cancel.clone()
        };
        if let Some(tx) = cancel {
            let _ = tx.send(true);
        }
        Ok(())
    }

    /// Cancels any active benchmark on native shutdown (`cancelConnectionBenchmark`).
    pub fn cancel_all(&self) {
        let cancel = {
            let st = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
            st.cancel.clone()
        };
        if let Some(tx) = cancel {
            let _ = tx.send(true);
        }
    }
}
