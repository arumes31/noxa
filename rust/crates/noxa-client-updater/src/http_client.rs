//! Bounded HTTP/HTTPS update client with per-hop URL policy validation,
//! TLS via `noxa-tlscert::provider()` (`aws-lc-rs`, zero `ring`), progress
//! sampling, and cancellation-safe downloads (port of HTTP client & download
//! helpers in `client/updater.go`).

use std::future::Future;
use std::io::{self, Write};
use std::net::IpAddr;
use std::pin::Pin;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use bytes::Bytes;
use cap_std::fs::{Dir, OpenOptions};
use http::{Method, Request, StatusCode, header};
use http_body_util::{BodyExt as _, Empty};
use hyper::client::conn::http1;
use hyper_util::client::proxy::matcher::{Intercept, Matcher};
use hyper_util::rt::TokioIo;
use rustls::pki_types::ServerName;
use rustls::{ClientConfig, RootCertStore};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;
use url::Url;

use crate::Error;
use crate::operation::CancelToken;
use crate::url_policy::{MAX_UPDATE_REDIRECTS, UpdateUrlPolicy, has_raw_userinfo};

/// Timeout for GitHub release metadata queries.
pub const METADATA_TIMEOUT: Duration = Duration::from_secs(10);

/// Overall timeout for downloading and verifying an update.
pub const UPDATE_TIMEOUT: Duration = Duration::from_secs(10 * 60);

/// Maximum release metadata JSON size (1 MiB).
pub const MAX_RELEASE_METADATA_SIZE: u64 = 1 << 20;

/// Maximum downloadable client asset size (512 MiB).
pub const MAX_CLIENT_ASSET_SIZE: u64 = 512 << 20;

const DIAL_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_PROXY_HEAD: usize = 8 << 10;
const PROGRESS_SAMPLE_INTERVAL: Duration = Duration::from_millis(250);

/// Download progress event payload matching Go's `updateProgress`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct UpdateProgress {
    pub downloaded_bytes: i64,
    pub total_bytes: i64,
    pub percent: i32,
    pub bytes_per_second: f64,
    /// `true` during a delta-patch download; the full-client fallback clears it.
    pub patch: bool,
}

/// Throttles progress callbacks to 250 ms intervals and computes transfer speed.
#[derive(Debug, Clone)]
pub struct UpdateProgressSampler {
    last_time: Instant,
    last_bytes: i64,
}

impl UpdateProgressSampler {
    /// Creates a sampler anchored at `start`.
    #[must_use]
    pub fn new(start: Instant) -> Self {
        Self {
            last_time: start,
            last_bytes: 0,
        }
    }

    /// Evaluates whether a progress sample should be emitted at `now`.
    ///
    /// Matches `updateProgressSampler.sample` in `client/updater.go`:
    /// - throttles non-complete updates to `>= 250ms`
    /// - avoids emitting a duplicate final sample when `written > 0 && written == last_bytes`
    /// - sets `percent = -1` when `total <= 0`, clamped to `100` otherwise
    /// - avoids divide-by-zero when `elapsed == 0`
    pub fn sample(
        &mut self,
        written: i64,
        total: i64,
        now: Instant,
        complete: bool,
    ) -> Option<UpdateProgress> {
        let elapsed = now.saturating_duration_since(self.last_time);
        if (!complete && elapsed < PROGRESS_SAMPLE_INTERVAL)
            || (complete && written > 0 && written == self.last_bytes)
        {
            return None;
        }
        let mut progress = UpdateProgress {
            downloaded_bytes: written,
            total_bytes: total,
            percent: -1,
            bytes_per_second: 0.0,
            patch: false,
        };
        if total > 0 {
            let pct = written.saturating_mul(100) / total;
            progress.percent = pct.clamp(0, 100) as i32;
        }
        let secs = elapsed.as_secs_f64();
        if secs > 0.0 {
            progress.bytes_per_second = (written - self.last_bytes) as f64 / secs;
        }
        self.last_time = now;
        self.last_bytes = written;
        Some(progress)
    }
}

/// Outbound HTTP GET request issued by [`UpdateHttpClient`].
#[derive(Debug, Clone)]
pub struct UpdateRequest {
    pub url: Url,
    pub accept: Option<String>,
    pub user_agent: Option<String>,
}

/// Streaming response body yielded by an [`UpdateTransport`].
pub struct ResponseBody {
    rx: mpsc::Receiver<Result<Bytes, Error>>,
}

impl ResponseBody {
    /// Creates a response body backed by an mpsc chunk receiver.
    #[must_use]
    pub fn from_receiver(rx: mpsc::Receiver<Result<Bytes, Error>>) -> Self {
        Self { rx }
    }

    /// Creates a response body from an in-memory byte buffer.
    #[must_use]
    pub fn from_bytes(data: impl Into<Bytes>) -> Self {
        let (tx, rx) = mpsc::channel(1);
        let bytes = data.into();
        if !bytes.is_empty() {
            let _ = tx.try_send(Ok(bytes));
        }
        Self { rx }
    }

    /// Reads the next chunk, returning `None` at EOF.
    pub async fn next_chunk(&mut self) -> Option<Result<Bytes, Error>> {
        self.rx.recv().await
    }
}

/// Single-hop HTTP response returned by an [`UpdateTransport`].
pub struct UpdateResponse {
    pub status: StatusCode,
    pub content_length: Option<u64>,
    pub location: Option<String>,
    pub body: ResponseBody,
}

impl std::fmt::Debug for UpdateResponse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UpdateResponse")
            .field("status", &self.status)
            .field("content_length", &self.content_length)
            .field("location", &self.location)
            .finish_non_exhaustive()
    }
}

/// Boxed future returned by [`UpdateTransport::round_trip`].
pub type RoundTripFuture<'a> =
    Pin<Box<dyn Future<Output = Result<UpdateResponse, Error>> + Send + 'a>>;

/// Single-hop HTTP transport abstraction (no automatic redirect following).
pub trait UpdateTransport: Send + Sync {
    fn round_trip<'a>(&'a self, req: UpdateRequest) -> RoundTripFuture<'a>;
}

/// Production HTTP/1.1 + HTTPS transport using `hyper`, `tokio-rustls` and
/// `noxa-tlscert::provider()` (`aws-lc-rs`, zero `ring`).
#[derive(Default)]
pub struct HttpsUpdateTransport {
    /// Built on first use: reading the system certificate store takes time.
    tls: OnceLock<TlsConnector>,
    /// Replaces the proxy settings of the system.
    proxy: Option<Matcher>,
}

impl HttpsUpdateTransport {
    /// Builds a transport that trusts the Mozilla roots and those of the system,
    /// where company networks install their own.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Builds a transport with a custom [`RootCertStore`] (useful for HTTPS tests).
    #[must_use]
    pub fn with_root_store(roots: RootCertStore) -> Self {
        Self {
            tls: OnceLock::from(tls_connector(roots)),
            proxy: None,
        }
    }

    /// Uses `proxy` for every HTTPS request instead of the system settings.
    #[must_use]
    pub fn with_proxy(mut self, proxy: &str) -> Self {
        self.proxy = Some(Matcher::builder().https(proxy).build());
        self
    }
}

fn system_roots() -> RootCertStore {
    let mut roots = RootCertStore {
        roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
    };
    let native = rustls_native_certs::load_native_certs();
    for err in &native.errors {
        tracing::debug!(error = %err, "system certificate store");
    }
    roots.add_parsable_certificates(native.certs);
    roots
}

fn tls_connector(roots: RootCertStore) -> TlsConnector {
    let provider = Arc::new(noxa_tlscert::provider());
    let config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .expect("aws-lc-rs provider supports safe TLS versions")
        .with_root_certificates(roots)
        .with_no_client_auth();
    TlsConnector::from(Arc::new(config))
}

fn is_loopback(host: &str) -> bool {
    host.eq_ignore_ascii_case("localhost")
        || host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

async fn connect_tcp(host: &str, port: u16) -> Result<TcpStream, Error> {
    tokio::time::timeout(DIAL_TIMEOUT, TcpStream::connect((host, port)))
        .await
        .map_err(|_| Error::Http("connect timed out".into()))?
        .map_err(|e| Error::Http(format!("connect {host}:{port}: {e}")))
}

trait Tunnel: AsyncRead + AsyncWrite + Send + Unpin {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin> Tunnel for T {}

/// Asks an HTTP proxy for a tunnel to `host:port`.
async fn http_connect(
    stream: &mut dyn Tunnel,
    auth: Option<&http::HeaderValue>,
    host: &str,
    port: u16,
) -> io::Result<()> {
    let target = if host.contains(':') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    };
    let mut request = format!("CONNECT {target} HTTP/1.1\r\nHost: {target}\r\n").into_bytes();
    if let Some(auth) = auth {
        request.extend_from_slice(b"Proxy-Authorization: ");
        request.extend_from_slice(auth.as_bytes());
        request.extend_from_slice(b"\r\n");
    }
    request.extend_from_slice(b"\r\n");
    stream.write_all(&request).await?;
    stream.flush().await?;

    let mut head = Vec::new();
    // The server sends nothing before our TLS hello, so this ends at the head.
    while !head.ends_with(b"\r\n\r\n") {
        if head.len() >= MAX_PROXY_HEAD {
            return Err(io::Error::other("answer is too long"));
        }
        head.push(stream.read_u8().await?);
    }
    let head = String::from_utf8_lossy(&head);
    let status = head.split(' ').nth(1).unwrap_or_default();
    if !head.starts_with("HTTP/1.") || status.len() != 3 || !status.starts_with('2') {
        let line = head.lines().next().unwrap_or_default();
        let line: String = line.chars().take(80).collect();
        return Err(io::Error::other(format!("refused the connection: {line}")));
    }
    Ok(())
}

/// Asks a SOCKS5 proxy for a connection to `host:port` (RFC 1928 and 1929).
/// Like in Go the proxy looks the name up, for `socks5` and `socks5h` alike.
async fn socks5_connect(
    stream: &mut dyn Tunnel,
    auth: Option<(&str, &str)>,
    host: &str,
    port: u16,
) -> io::Result<()> {
    // Every text has its length in one byte in front of it.
    fn text(to: &mut Vec<u8>, value: &str, what: &str) -> io::Result<()> {
        let len = u8::try_from(value.len());
        to.push(len.map_err(|_| io::Error::other(format!("{what} is too long")))?);
        to.extend_from_slice(value.as_bytes());
        Ok(())
    }
    const NO_LOGIN: u8 = 0;
    const PASSWORD: u8 = 2;

    let methods: &[u8] = if auth.is_some() {
        &[5, 2, NO_LOGIN, PASSWORD]
    } else {
        &[5, 1, NO_LOGIN]
    };
    stream.write_all(methods).await?;
    stream.flush().await?;
    let mut chosen = [0; 2];
    stream.read_exact(&mut chosen).await?;
    match (chosen, auth) {
        ([5, NO_LOGIN], _) => {}
        ([5, PASSWORD], Some((user, password))) => {
            let mut login = vec![1];
            text(&mut login, user, "the user name")?;
            text(&mut login, password, "the password")?;
            stream.write_all(&login).await?;
            stream.flush().await?;
            let mut answer = [0; 2];
            stream.read_exact(&mut answer).await?;
            if answer[1] != 0 {
                return Err(io::Error::other("refused the user name or password"));
            }
        }
        ([5, _], _) => return Err(io::Error::other("wants a login that is not supported")),
        _ => return Err(io::Error::other("is no SOCKS5 proxy")),
    }

    let mut request = vec![5, 1, 0];
    match host.parse() {
        Ok(IpAddr::V4(ip)) => {
            request.push(1);
            request.extend_from_slice(&ip.octets());
        }
        Ok(IpAddr::V6(ip)) => {
            request.push(4);
            request.extend_from_slice(&ip.octets());
        }
        Err(_) => {
            request.push(3);
            text(&mut request, host, "the host name")?;
        }
    }
    request.extend_from_slice(&port.to_be_bytes());
    stream.write_all(&request).await?;
    stream.flush().await?;

    let mut answer = [0; 4];
    stream.read_exact(&mut answer).await?;
    if answer[0] != 5 {
        return Err(io::Error::other("is no SOCKS5 proxy"));
    }
    if answer[1] != 0 {
        let reason = match answer[1] {
            2 => "not allowed by its rules",
            3 => "network unreachable",
            4 => "host unreachable",
            5 => "connection refused",
            6 => "timed out",
            _ => "general failure",
        };
        return Err(io::Error::other(format!(
            "refused the connection: {reason}"
        )));
    }
    // The address that the proxy uses, of no interest here.
    let address = match answer[3] {
        1 => 4,
        4 => 16,
        3 => usize::from(stream.read_u8().await?),
        _ => return Err(io::Error::other("sent a broken answer")),
    };
    stream.read_exact(&mut vec![0; address + 2]).await?;
    Ok(())
}

impl UpdateTransport for HttpsUpdateTransport {
    fn round_trip<'a>(&'a self, req: UpdateRequest) -> RoundTripFuture<'a> {
        Box::pin(async move { self.send_once(req).await })
    }
}

impl HttpsUpdateTransport {
    async fn tls<S: Tunnel>(&self, host: &str, stream: S) -> Result<TlsStream<S>, Error> {
        let name = ServerName::try_from(host.to_owned())
            .map_err(|_| Error::Http("invalid TLS server name".into()))?;
        let tls = self.tls.get_or_init(|| tls_connector(system_roots()));
        tokio::time::timeout(DIAL_TIMEOUT, tls.connect(name, stream))
            .await
            .map_err(|_| Error::Http("TLS handshake timed out".into()))?
            .map_err(|e| Error::Http(format!("TLS handshake: {e}")))
    }

    /// Opens a connection to `host:port` that `proxy` passes on.
    async fn connect_through_proxy(
        &self,
        proxy: &Intercept,
        from_system_settings: bool,
        host: &str,
        port: u16,
    ) -> Result<Box<dyn Tunnel>, Error> {
        let failed = |e: Error| Error::Http(format!("proxy: {e}"));
        let uri = proxy.uri();
        let (encrypted, socks, default_port) = match uri.scheme_str() {
            Some("http") => (false, false, 80),
            // `https=host:port` in the Windows settings is a plain proxy for HTTPS.
            Some("https") if from_system_settings => (false, false, 80),
            Some("https") => (true, false, 443),
            Some("socks5" | "socks5h") => (false, true, 1080),
            _ => {
                return Err(Error::Http(
                    "only HTTP, HTTPS and SOCKS5 proxies are supported".into(),
                ));
            }
        };
        let proxy_host = uri.host().unwrap_or_default();
        let proxy_host = proxy_host.trim_start_matches('[').trim_end_matches(']');
        let tcp = connect_tcp(proxy_host, uri.port_u16().unwrap_or(default_port))
            .await
            .map_err(failed)?;
        let mut stream: Box<dyn Tunnel> = if encrypted {
            Box::new(self.tls(proxy_host, tcp).await.map_err(failed)?)
        } else {
            Box::new(tcp)
        };
        let exchange = async {
            if socks {
                socks5_connect(&mut *stream, proxy.raw_auth(), host, port).await
            } else {
                http_connect(&mut *stream, proxy.basic_auth(), host, port).await
            }
        };
        tokio::time::timeout(DIAL_TIMEOUT, exchange)
            .await
            .map_err(|_| Error::Http("proxy timed out".into()))?
            .map_err(|e| Error::Http(format!("proxy: {e}")))?;
        Ok(stream)
    }

    async fn send_once(&self, req: UpdateRequest) -> Result<UpdateResponse, Error> {
        let scheme = req.url.scheme();
        let use_tls = match scheme {
            "https" => true,
            "http" => false,
            other => {
                return Err(Error::UrlPolicy(format!(
                    "unsupported update URL scheme {other:?}"
                )));
            }
        };
        let host_str = req
            .url
            .host_str()
            .ok_or_else(|| Error::UrlPolicy("invalid update URL".into()))?;
        let port = req
            .url
            .port_or_known_default()
            .ok_or_else(|| Error::UrlPolicy("invalid update URL".into()))?;

        let direct_host = host_str.trim_start_matches('[').trim_end_matches(']');
        // Only TLS goes through a proxy; plain HTTP is allowed for loopback alone.
        let proxy = if use_tls && !is_loopback(direct_host) {
            let target = req.url[..url::Position::BeforePath]
                .parse::<http::Uri>()
                .map_err(|e| Error::Http(format!("invalid update URL: {e}")))?;
            match &self.proxy {
                Some(fixed) => {
                    let proxy = fixed
                        .intercept(&target)
                        .ok_or_else(|| Error::Http("invalid update proxy".into()))?;
                    Some((proxy, false))
                }
                // Read every time: a laptop changes between networks.
                None => match Matcher::from_env().intercept(&target) {
                    Some(proxy) => Some((proxy, false)),
                    None => Matcher::from_system().intercept(&target).map(|p| (p, true)),
                },
            }
        } else {
            None
        };
        let stream: Box<dyn Tunnel> = match &proxy {
            Some((proxy, from_system_settings)) => {
                self.connect_through_proxy(proxy, *from_system_settings, direct_host, port)
                    .await?
            }
            None => Box::new(connect_tcp(direct_host, port).await?),
        };

        let path_and_query = match req.url.query() {
            Some(q) => format!("{}?{q}", req.url.path()),
            None => req.url.path().to_owned(),
        };
        let host_header = match req.url.port() {
            Some(p) => format!("{host_str}:{p}"),
            None => host_str.to_owned(),
        };
        let mut builder = Request::builder()
            .method(Method::GET)
            .uri(path_and_query)
            .header(header::HOST, host_header)
            .header(header::CONNECTION, "close");
        if let Some(accept) = &req.accept {
            builder = builder.header(header::ACCEPT, accept.as_str());
        }
        if let Some(ua) = &req.user_agent {
            builder = builder.header(header::USER_AGENT, ua.as_str());
        }
        let http_req = builder
            .body(Empty::<Bytes>::new())
            .map_err(|e| Error::Http(format!("create request: {e}")))?;

        if use_tls {
            drive_http1(self.tls(direct_host, stream).await?, http_req).await
        } else {
            drive_http1(stream, http_req).await
        }
    }
}

struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

async fn drive_http1<S>(stream: S, req: Request<Empty<Bytes>>) -> Result<UpdateResponse, Error>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let io = TokioIo::new(stream);
    let (mut sender, conn) = http1::handshake(io)
        .await
        .map_err(|e| Error::Http(format!("HTTP handshake: {e}")))?;
    let conn_guard = AbortOnDrop(tokio::spawn(async move {
        let _ = conn.await;
    }));

    let resp = sender
        .send_request(req)
        .await
        .map_err(|e| Error::Http(format!("HTTP request failed: {e}")))?;
    let status = resp.status();
    let content_length = resp
        .headers()
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok());
    let location = resp
        .headers()
        .get(header::LOCATION)
        .and_then(|v| v.to_str().ok())
        .map(ToOwned::to_owned);

    let mut incoming = resp.into_body();
    let (tx, rx) = mpsc::channel::<Result<Bytes, Error>>(8);
    tokio::spawn(async move {
        // Keep sender and abort-on-drop connection guard alive while streaming;
        // when the receiver (`ResponseBody`) is dropped, `tx.closed()` fires
        // immediately, dropping `_conn_guard` and aborting the HTTP/1 socket.
        let _sender = sender;
        let _conn_guard = conn_guard;
        loop {
            let frame = tokio::select! {
                biased;
                () = tx.closed() => break,
                frame = incoming.frame() => frame,
            };
            let Some(frame) = frame else {
                break;
            };
            match frame {
                Ok(frame) => {
                    if let Ok(data) = frame.into_data()
                        && !data.is_empty()
                    {
                        let sent = tokio::select! {
                            biased;
                            () = tx.closed() => false,
                            res = tx.send(Ok(data)) => res.is_ok(),
                        };
                        if !sent {
                            break;
                        }
                    }
                }
                Err(e) => {
                    let _ = tx
                        .send(Err(Error::Http(format!("read update response: {e}"))))
                        .await;
                    break;
                }
            }
        }
    });

    Ok(UpdateResponse {
        status,
        content_length,
        location,
        body: ResponseBody::from_receiver(rx),
    })
}

/// Policy-enforcing HTTP client for update metadata and asset downloads.
pub struct UpdateHttpClient {
    policy: UpdateUrlPolicy,
    transport: Arc<dyn UpdateTransport>,
}

impl UpdateHttpClient {
    /// Creates an HTTP client with the default production HTTPS transport.
    #[must_use]
    pub fn new(policy: UpdateUrlPolicy) -> Self {
        Self {
            policy,
            transport: Arc::new(HttpsUpdateTransport::new()),
        }
    }

    /// Creates an HTTP client with a custom transport (for tests or custom roots).
    #[must_use]
    pub fn with_transport(policy: UpdateUrlPolicy, transport: Arc<dyn UpdateTransport>) -> Self {
        Self { policy, transport }
    }

    /// Returns the URL policy enforced by this client.
    #[must_use]
    pub fn policy(&self) -> &UpdateUrlPolicy {
        &self.policy
    }

    /// Executes a GET request with redirect validation BEFORE contacting any
    /// redirect target (up to [`MAX_UPDATE_REDIRECTS`]).
    pub async fn get(
        &self,
        raw_url: &str,
        accept: Option<&str>,
        user_agent: Option<&str>,
        cancel: &CancelToken,
    ) -> Result<UpdateResponse, Error> {
        let mut current = self.policy.parse_url(raw_url)?;
        for redirects in 0..=MAX_UPDATE_REDIRECTS {
            cancel.check()?;
            let req = UpdateRequest {
                url: current.clone(),
                accept: accept.map(ToOwned::to_owned),
                user_agent: user_agent.map(ToOwned::to_owned),
            };
            let resp = tokio::select! {
                res = self.transport.round_trip(req) => res?,
                () = cancel.cancelled() => {
                    cancel.check()?;
                    return Err(Error::Cancelled);
                }
            };
            if is_redirect(resp.status) {
                let Some(loc) = resp.location.as_deref() else {
                    return Ok(resp);
                };
                if redirects >= MAX_UPDATE_REDIRECTS {
                    return Err(Error::Http("too many update redirects".into()));
                }
                if has_raw_userinfo(loc) {
                    return Err(Error::UrlPolicy("invalid update URL".into()));
                }
                let next = current
                    .join(loc)
                    .map_err(|e| Error::UrlPolicy(format!("parse update URL: {e}")))?;
                // Validate the destination BEFORE making the next request.
                self.policy.validate_url(&next)?;
                current = next;
                continue;
            }
            return Ok(resp);
        }
        Err(Error::Http("too many update redirects".into()))
    }

    /// Reads an HTTP response body into memory, enforcing `max_bytes` and cancellation.
    pub async fn read_limited(
        mut body: ResponseBody,
        max_bytes: u64,
        cancel: &CancelToken,
    ) -> Result<Vec<u8>, Error> {
        let mut out = Vec::new();
        loop {
            cancel.check()?;
            let chunk = tokio::select! {
                chunk = body.next_chunk() => chunk,
                () = cancel.cancelled() => {
                    cancel.check()?;
                    return Err(Error::Cancelled);
                }
            };
            match chunk {
                None => return Ok(out),
                Some(Err(e)) => return Err(e),
                Some(Ok(bytes)) => {
                    let next_len = (out.len() as u64).saturating_add(bytes.len() as u64);
                    if next_len > max_bytes {
                        return Err(Error::Http(format!(
                            "response exceeds {max_bytes}-byte limit"
                        )));
                    }
                    out.extend_from_slice(&bytes);
                }
            }
        }
    }

    /// Downloads `raw_url` into `dest_name` inside `dest_root`, enforcing
    /// `max_bytes`, URL policy, cancellation, and progress reporting.
    ///
    /// On any error or cancellation, any partial file written to `dest_root` is
    /// removed before returning.
    pub async fn download_to<F>(
        &self,
        cancel: &CancelToken,
        raw_url: &str,
        dest_root: &Dir,
        dest_name: &str,
        max_bytes: u64,
        mut on_progress: Option<F>,
    ) -> Result<(), Error>
    where
        F: FnMut(UpdateProgress),
    {
        let resp = self
            .get(raw_url, None, None, cancel)
            .await
            .map_err(|e| match e {
                Error::Cancelled | Error::UrlPolicy(_) => e,
                other => Error::Http(format!("download failed: {other}")),
            })?;
        if resp.status != StatusCode::OK {
            return Err(Error::Http(format!(
                "download failed: {}",
                format_status(resp.status)
            )));
        }
        if let Some(len) = resp.content_length
            && len > max_bytes
        {
            return Err(Error::Http(format!(
                "download exceeds {max_bytes}-byte limit"
            )));
        }

        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use cap_std::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut out = dest_root
            .open_with(dest_name, &opts)
            .map_err(|e| Error::msg(format!("create update file: {e}")))?;

        let total: i64 = resp
            .content_length
            .and_then(|v| i64::try_from(v).ok())
            .unwrap_or(-1);
        let mut written: u64 = 0;
        let mut sampler = UpdateProgressSampler::new(Instant::now());
        let mut body = resp.body;

        let write_result: Result<(), Error> = async {
            loop {
                cancel.check()?;
                let chunk = tokio::select! {
                    chunk = body.next_chunk() => chunk,
                    () = cancel.cancelled() => {
                        cancel.check()?;
                        return Err(Error::Cancelled);
                    }
                };
                match chunk {
                    None => break,
                    Some(Err(e)) => return Err(e),
                    Some(Ok(bytes)) => {
                        if bytes.is_empty() {
                            continue;
                        }
                        if written > max_bytes.saturating_sub(bytes.len() as u64)
                            || (bytes.len() as u64) > max_bytes
                        {
                            return Err(Error::Http(format!(
                                "download exceeds {max_bytes}-byte limit"
                            )));
                        }
                        out.write_all(&bytes)
                            .map_err(|e| Error::msg(format!("write update file: {e}")))?;
                        written += bytes.len() as u64;
                        if let Some(cb) = on_progress.as_mut()
                            && let Some(p) =
                                sampler.sample(written as i64, total, Instant::now(), false)
                        {
                            cb(p);
                        }
                    }
                }
            }
            if let Some(cb) = on_progress.as_mut()
                && let Some(p) = sampler.sample(written as i64, total, Instant::now(), true)
            {
                cb(p);
            }
            cancel.check()?;
            out.sync_all()
                .map_err(|e| Error::msg(format!("sync update file: {e}")))?;
            cancel.check()?;
            Ok(())
        }
        .await;

        drop(out);
        if let Err(err) = write_result {
            let _ = dest_root.remove_file(dest_name);
            return Err(err);
        }
        Ok(())
    }
}

fn is_redirect(status: StatusCode) -> bool {
    matches!(
        status,
        StatusCode::MOVED_PERMANENTLY
            | StatusCode::FOUND
            | StatusCode::SEE_OTHER
            | StatusCode::TEMPORARY_REDIRECT
            | StatusCode::PERMANENT_REDIRECT
    )
}

/// Formats an HTTP status code like Go's `resp.Status` (e.g., `"503 Service Unavailable"`).
#[must_use]
pub fn format_status(status: StatusCode) -> String {
    match status.canonical_reason() {
        Some(reason) => format!("{} {reason}", status.as_u16()),
        None => status.as_u16().to_string(),
    }
}
