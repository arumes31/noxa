//! Outbound HTTP/HTTPS delivery client with SSRF public-IP dial guard,
//! proxy screening, and strict no-redirect enforcement (port of `client.go`).

use std::future::Future;
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STD;
use bytes::Bytes;
use http::{HeaderMap, HeaderValue, Method, Request, Response, StatusCode, Uri};
use http_body_util::{BodyExt, Full};
use hyper::client::conn::{http1, http2};
use hyper_util::rt::{TokioExecutor, TokioIo};
use ipnet::IpNet;
use rustls::pki_types::ServerName;
use rustls::{ClientConfig, RootCertStore};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use url::Url;
use zeroize::Zeroizing;

use crate::url_util::{proxy_dial_addr, proxy_target_allowed};
use crate::{Error, MAX_RESPONSE_DRAIN};

const CLIENT_TIMEOUT: Duration = Duration::from_secs(15);
const DIAL_TIMEOUT: Duration = Duration::from_secs(10);
const TLS_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const RESPONSE_HEADER_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_CONNECT_RESPONSE_BYTES: usize = 16 << 10;

/// Boxed future returned by [`HttpTransport::send`].
pub type TransportFuture<'a> =
    Pin<Box<dyn Future<Output = Result<HttpResponse, Error>> + Send + 'a>>;

/// Minimal HTTP response returned to [`crate::Sender`].
#[derive(Debug, Clone)]
pub struct HttpResponse {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: Bytes,
}

/// Abstract HTTP transport so tests can substitute a local TLS/mock server
/// without relaxing [`DeliveryClient`]'s public-IP guard.
pub trait HttpTransport: Send + Sync {
    fn send(&self, req: Request<Bytes>) -> TransportFuture<'_>;
}

/// Resolves an optional proxy URL for an outbound request URL (mirroring Go's
/// `func(*http.Request) (*url.URL, error)`).
pub type ProxyResolver = Arc<dyn Fn(&Url) -> Result<Option<Url>, String> + Send + Sync>;

/// Aborts a spawned hyper connection driver task on drop (including errors,
/// timeouts, and cancelled futures).
struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Production HTTP delivery client: guards direct connections at connect time
/// via [`noxa_netguard::public`], screens proxied targets via
/// [`proxy_target_allowed`], uses `noxa_tlscert::provider()` (`aws-lc-rs`),
/// and refuses all HTTP redirects.
#[derive(Clone)]
pub struct DeliveryClient {
    proxy: ProxyResolver,
    tls: Arc<ClientConfig>,
    proxy_tls: Arc<ClientConfig>,
    enforce_public_ip: bool,
    follow_redirects_forbidden: bool,
}

impl DeliveryClient {
    /// Creates a delivery client using `HTTP_PROXY`/`HTTPS_PROXY`/`NO_PROXY`
    /// from the environment and system root CAs.
    pub fn from_env() -> Result<Self, Error> {
        Self::with_proxy(Arc::new(proxy_from_env))
    }

    /// Creates a delivery client with an explicit proxy resolver and system
    /// root CAs.
    pub fn with_proxy(proxy: ProxyResolver) -> Result<Self, Error> {
        let mut roots = RootCertStore::empty();
        for cert in rustls_native_certs::load_native_certs().certs {
            let _ = roots.add(cert);
        }
        Self::with_proxy_and_roots(proxy, roots, true)
    }

    /// Creates a delivery client with custom root certificates (for tests or
    /// pinned push endpoints). When `enforce_public_ip` is `false`, direct
    /// connections skip the `noxa_netguard::public` check (test-only usage,
    /// mirroring Go's `httptest.NewTLSServer().Client()`).
    pub fn with_proxy_and_roots(
        proxy: ProxyResolver,
        roots: RootCertStore,
        enforce_public_ip: bool,
    ) -> Result<Self, Error> {
        let mut tls = ClientConfig::builder_with_provider(Arc::new(noxa_tlscert::provider()))
            .with_protocol_versions(&[&rustls::version::TLS13, &rustls::version::TLS12])
            .map_err(|e| Error::Transport(e.to_string()))?
            .with_root_certificates(roots)
            .with_no_client_auth();
        let mut proxy_tls = tls.clone();
        tls.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
        // HTTPS proxies speak HTTP/1.1 for CONNECT / absolute-form forwarding.
        proxy_tls.alpn_protocols = vec![b"http/1.1".to_vec()];
        Ok(Self {
            proxy,
            tls: Arc::new(tls),
            proxy_tls: Arc::new(proxy_tls),
            enforce_public_ip,
            follow_redirects_forbidden: true,
        })
    }

    /// Executes `req` enforcing timeouts, SSRF guards, and no-redirect policy.
    pub async fn execute(&self, req: Request<Bytes>) -> Result<HttpResponse, Error> {
        tokio::time::timeout(CLIENT_TIMEOUT, self.execute_inner(req))
            .await
            .map_err(|_| Error::Transport("request timed out".into()))?
    }

    async fn execute_inner(&self, req: Request<Bytes>) -> Result<HttpResponse, Error> {
        let target_url =
            Url::parse(&req.uri().to_string()).map_err(|e| Error::Transport(e.to_string()))?;
        match target_url.scheme() {
            "http" | "https" => {}
            scheme => {
                return Err(Error::Transport(format!("unsupported scheme: {scheme}")));
            }
        }
        let proxy_url = (self.proxy)(&target_url).map_err(Error::Transport)?;

        let resp = match proxy_url {
            None => self.send_direct(&target_url, req).await?,
            Some(proxy) => {
                let host = target_url.host_str().unwrap_or("");
                let bare_host = strip_brackets(host);
                if !proxy_target_allowed(bare_host) {
                    return Err(Error::DestinationNotPublic);
                }
                self.send_proxied(&target_url, &proxy, req).await?
            }
        };

        // Match Go's http.Client.CheckRedirect: invoked on 301/302/303/307/308
        // only when a non-empty Location header is present.
        if self.follow_redirects_forbidden
            && is_redirect_status(resp.status)
            && resp
                .headers
                .get(http::header::LOCATION)
                .is_some_and(|v| !v.is_empty())
        {
            return Err(Error::Redirect);
        }

        Ok(resp)
    }

    async fn send_direct(&self, target: &Url, req: Request<Bytes>) -> Result<HttpResponse, Error> {
        let host = target
            .host_str()
            .ok_or_else(|| Error::Transport("missing host".into()))?;
        let bare_host = strip_brackets(host);
        let port = target
            .port_or_known_default()
            .ok_or_else(|| Error::Transport("unsupported scheme".into()))?;

        let stream = dial_guarded(bare_host, port, self.enforce_public_ip).await?;
        let is_https = target.scheme() == "https";
        let wire_req = build_origin_request(target, req)?;
        send_on_stream(stream, is_https, bare_host, &self.tls, wire_req).await
    }

    async fn send_proxied(
        &self,
        target: &Url,
        proxy: &Url,
        req: Request<Bytes>,
    ) -> Result<HttpResponse, Error> {
        match proxy.scheme() {
            "http" | "https" => {}
            scheme => {
                return Err(Error::Transport(format!(
                    "unsupported proxy scheme: {scheme}"
                )));
            }
        }

        let dial_addr = proxy_dial_addr(proxy);
        let tcp = tokio::time::timeout(DIAL_TIMEOUT, TcpStream::connect(&dial_addr))
            .await
            .map_err(|_| Error::Transport("proxy dial timed out".into()))?
            .map_err(|e| Error::Transport(format!("dialing proxy {dial_addr}: {e}")))?;

        let proxy_auth = proxy_authorization_header(proxy);
        if proxy.scheme() == "https" {
            let proxy_host = proxy
                .host_str()
                .ok_or_else(|| Error::Transport("missing proxy host".into()))?;
            let bare_proxy_host = strip_brackets(proxy_host);
            let server_name = ServerName::try_from(bare_proxy_host.to_owned())
                .map_err(|e| Error::Transport(format!("invalid proxy TLS server name: {e}")))?;
            let connector = TlsConnector::from(self.proxy_tls.clone());
            let tls_stream =
                tokio::time::timeout(TLS_HANDSHAKE_TIMEOUT, connector.connect(server_name, tcp))
                    .await
                    .map_err(|_| Error::Transport("proxy TLS handshake timed out".into()))?
                    .map_err(|e| Error::Transport(format!("proxy TLS handshake: {e}")))?;
            self.send_over_proxy_stream(
                tls_stream,
                target,
                proxy_auth.as_deref().map(String::as_str),
                req,
            )
            .await
        } else {
            self.send_over_proxy_stream(tcp, target, proxy_auth.as_deref().map(String::as_str), req)
                .await
        }
    }

    async fn send_over_proxy_stream<S>(
        &self,
        stream: S,
        target: &Url,
        proxy_auth: Option<&str>,
        req: Request<Bytes>,
    ) -> Result<HttpResponse, Error>
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        if target.scheme() == "https" {
            let host = target
                .host_str()
                .ok_or_else(|| Error::Transport("missing host".into()))?;
            let bare_host = strip_brackets(host);
            let port = target.port_or_known_default().unwrap_or(443);
            let authority = if bare_host.contains(':') {
                format!("[{bare_host}]:{port}")
            } else {
                format!("{bare_host}:{port}")
            };
            let tunneled = http_connect_tunnel(stream, &authority, proxy_auth).await?;
            let wire_req = build_origin_request(target, req)?;
            send_on_stream(tunneled, true, bare_host, &self.tls, wire_req).await
        } else {
            // Plain HTTP over an HTTP(S) proxy sends the absolute-form request-target.
            let wire_req = build_proxy_http_request(target, proxy_auth, req)?;
            send_http1(TokioIo::new(stream), wire_req).await
        }
    }
}

impl HttpTransport for DeliveryClient {
    fn send(&self, req: Request<Bytes>) -> TransportFuture<'_> {
        Box::pin(self.execute(req))
    }
}

fn strip_brackets(host: &str) -> &str {
    host.strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host)
}

fn percent_decode(input: &str) -> Zeroizing<Vec<u8>> {
    let bytes = input.as_bytes();
    let mut out = Zeroizing::new(Vec::with_capacity(bytes.len()));
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    out
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn proxy_authorization_header(proxy: &Url) -> Option<Zeroizing<String>> {
    if proxy.username().is_empty() && proxy.password().is_none() {
        return None;
    }
    let user = percent_decode(proxy.username());
    let pass = proxy.password().map(percent_decode);
    let mut creds = Zeroizing::new(Vec::with_capacity(
        user.len() + 1 + pass.as_ref().map_or(0, |p| p.len()),
    ));
    creds.extend_from_slice(&user);
    creds.push(b':');
    if let Some(pass) = pass {
        creds.extend_from_slice(&pass);
    }
    let encoded = Zeroizing::new(BASE64_STD.encode(creds.as_slice()));
    Some(Zeroizing::new(format!("Basic {}", encoded.as_str())))
}

fn is_redirect_status(status: StatusCode) -> bool {
    matches!(
        status,
        StatusCode::MOVED_PERMANENTLY
            | StatusCode::FOUND
            | StatusCode::SEE_OTHER
            | StatusCode::TEMPORARY_REDIRECT
            | StatusCode::PERMANENT_REDIRECT
    )
}

pub(crate) fn socket_addr_is_public(addr: SocketAddr) -> bool {
    match addr {
        SocketAddr::V6(v6) if v6.scope_id() != 0 => {
            noxa_netguard::public_in_zone(addr.ip(), &v6.scope_id().to_string())
        }
        _ => noxa_netguard::public(addr.ip()),
    }
}

/// Checks resolved socket addresses against [`noxa_netguard::public`] (and
/// [`noxa_netguard::public_in_zone`] for scoped IPv6) before opening the TCP
/// connection, preventing DNS-rebinding SSRF.
async fn dial_guarded(host: &str, port: u16, enforce_public_ip: bool) -> Result<TcpStream, Error> {
    let addrs: Vec<SocketAddr> =
        tokio::time::timeout(DIAL_TIMEOUT, tokio::net::lookup_host((host, port)))
            .await
            .map_err(|_| Error::Transport("DNS lookup timed out".into()))?
            .map_err(|e| Error::Transport(format!("resolving {host}:{port}: {e}")))?
            .collect();

    if addrs.is_empty() {
        return Err(Error::Transport(format!(
            "no addresses resolved for {host}"
        )));
    }

    let mut last_err = None;
    for addr in addrs {
        if enforce_public_ip && !socket_addr_is_public(addr) {
            return Err(Error::DestinationNotPublic);
        }
        match tokio::time::timeout(DIAL_TIMEOUT, TcpStream::connect(addr)).await {
            Ok(Ok(stream)) => return Ok(stream),
            Ok(Err(e)) => last_err = Some(Error::Transport(e.to_string())),
            Err(_) => last_err = Some(Error::Transport("dial timed out".into())),
        }
    }
    Err(last_err.unwrap_or_else(|| Error::Transport("dial failed".into())))
}

pub(crate) async fn http_connect_tunnel<S>(
    mut stream: S,
    authority: &str,
    proxy_auth: Option<&str>,
) -> Result<S, Error>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    if authority.is_empty() || authority.bytes().any(|b| b <= 0x20 || b == 0x7f) {
        return Err(Error::Transport("invalid proxy CONNECT authority".into()));
    }
    if let Some(auth) = proxy_auth
        && auth.bytes().any(|b| b < 0x20 || b == 0x7f)
    {
        return Err(Error::Transport(
            "invalid proxy authorization header".into(),
        ));
    }

    let mut req_buf = Zeroizing::new(Vec::with_capacity(
        64 + authority.len() * 2 + proxy_auth.map_or(0, |a| a.len() + 24),
    ));
    req_buf.extend_from_slice(b"CONNECT ");
    req_buf.extend_from_slice(authority.as_bytes());
    req_buf.extend_from_slice(b" HTTP/1.1\r\nHost: ");
    req_buf.extend_from_slice(authority.as_bytes());
    req_buf.extend_from_slice(b"\r\n");
    if let Some(auth) = proxy_auth {
        req_buf.extend_from_slice(b"Proxy-Authorization: ");
        req_buf.extend_from_slice(auth.as_bytes());
        req_buf.extend_from_slice(b"\r\n");
    }
    req_buf.extend_from_slice(b"\r\n");

    let header_bytes = tokio::time::timeout(RESPONSE_HEADER_TIMEOUT, async {
        stream
            .write_all(&req_buf)
            .await
            .map_err(|e| Error::Transport(format!("proxy CONNECT write: {e}")))?;
        stream
            .flush()
            .await
            .map_err(|e| Error::Transport(format!("proxy CONNECT flush: {e}")))?;

        // Read 1 byte at a time up to the end-of-headers terminator so zero
        // bytes belonging to the tunneled protocol are ever over-read or lost.
        let mut buf = Vec::with_capacity(128);
        let mut byte = [0u8; 1];
        loop {
            let n = stream
                .read(&mut byte)
                .await
                .map_err(|e| Error::Transport(format!("proxy CONNECT read: {e}")))?;
            if n == 0 {
                return Err(Error::Transport(
                    "proxy CONNECT closed before headers complete".into(),
                ));
            }
            buf.push(byte[0]);
            if buf.ends_with(b"\r\n\r\n") || buf.ends_with(b"\n\n") {
                return Ok(buf);
            }
            if buf.len() >= MAX_CONNECT_RESPONSE_BYTES {
                return Err(Error::Transport(
                    "proxy CONNECT response headers too large".into(),
                ));
            }
        }
    })
    .await
    .map_err(|_| Error::Transport("proxy CONNECT timed out".into()))??;

    let first_line_end = header_bytes
        .iter()
        .position(|&b| b == b'\n')
        .unwrap_or(header_bytes.len());
    let first_line_raw = header_bytes[..first_line_end]
        .strip_suffix(b"\r")
        .unwrap_or(&header_bytes[..first_line_end]);
    let status_line = std::str::from_utf8(first_line_raw)
        .map_err(|_| Error::Transport("proxy CONNECT non-UTF-8 status line".into()))?;

    if !is_valid_connect_2xx_status(status_line) {
        return Err(Error::Transport(format!(
            "proxy CONNECT rejected: {status_line}"
        )));
    }
    Ok(stream)
}

fn is_valid_connect_2xx_status(status_line: &str) -> bool {
    let Some(rest) = status_line
        .strip_prefix("HTTP/1.1 ")
        .or_else(|| status_line.strip_prefix("HTTP/1.0 "))
    else {
        return false;
    };
    let bytes = rest.as_bytes();
    if bytes.len() < 3 {
        return false;
    }
    if bytes[0] != b'2' || !bytes[1].is_ascii_digit() || !bytes[2].is_ascii_digit() {
        return false;
    }
    bytes.len() == 3 || bytes[3] == b' '
}

fn build_origin_request(target: &Url, req: Request<Bytes>) -> Result<Request<Full<Bytes>>, Error> {
    let (mut parts, body) = req.into_parts();
    let mut path_and_query = target.path().to_owned();
    if path_and_query.is_empty() {
        path_and_query.push('/');
    }
    if let Some(q) = target.query() {
        path_and_query.push('?');
        path_and_query.push_str(q);
    }
    parts.uri = path_and_query
        .parse::<Uri>()
        .map_err(|e| Error::Transport(e.to_string()))?;
    set_host_header(&mut parts.headers, target)?;
    Ok(Request::from_parts(parts, Full::new(body)))
}

fn build_proxy_http_request(
    target: &Url,
    proxy_auth: Option<&str>,
    req: Request<Bytes>,
) -> Result<Request<Full<Bytes>>, Error> {
    let (mut parts, body) = req.into_parts();
    parts.uri = target
        .as_str()
        .parse::<Uri>()
        .map_err(|e| Error::Transport(e.to_string()))?;
    set_host_header(&mut parts.headers, target)?;
    if let Some(auth) = proxy_auth
        && !parts
            .headers
            .contains_key(http::header::PROXY_AUTHORIZATION)
    {
        let val = HeaderValue::from_str(auth).map_err(|e| Error::Transport(e.to_string()))?;
        parts.headers.insert(http::header::PROXY_AUTHORIZATION, val);
    }
    Ok(Request::from_parts(parts, Full::new(body)))
}

fn set_host_header(headers: &mut HeaderMap, target: &Url) -> Result<(), Error> {
    if headers.contains_key(http::header::HOST) {
        return Ok(());
    }
    let host = target.host_str().unwrap_or("");
    let host_val = match target.port() {
        Some(port) => format!("{host}:{port}"),
        None => host.to_owned(),
    };
    let val = HeaderValue::from_str(&host_val).map_err(|e| Error::Transport(e.to_string()))?;
    headers.insert(http::header::HOST, val);
    Ok(())
}

async fn send_on_stream<S>(
    stream: S,
    is_https: bool,
    server_host: &str,
    tls: &Arc<ClientConfig>,
    req: Request<Full<Bytes>>,
) -> Result<HttpResponse, Error>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    if !is_https {
        return send_http1(TokioIo::new(stream), req).await;
    }
    let server_name = ServerName::try_from(server_host.to_owned())
        .map_err(|e| Error::Transport(format!("invalid TLS server name: {e}")))?;
    let connector = TlsConnector::from(tls.clone());
    let tls_stream = tokio::time::timeout(
        TLS_HANDSHAKE_TIMEOUT,
        connector.connect(server_name, stream),
    )
    .await
    .map_err(|_| Error::Transport("TLS handshake timed out".into()))?
    .map_err(|e| Error::Transport(format!("TLS handshake: {e}")))?;

    let is_h2 = tls_stream.get_ref().1.alpn_protocol() == Some(b"h2");
    if is_h2 {
        send_http2(TokioIo::new(tls_stream), req).await
    } else {
        send_http1(TokioIo::new(tls_stream), req).await
    }
}

async fn send_http1<IO>(io: TokioIo<IO>, req: Request<Full<Bytes>>) -> Result<HttpResponse, Error>
where
    IO: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (mut sender, conn) = http1::handshake(io)
        .await
        .map_err(|e| Error::Transport(format!("HTTP/1 handshake: {e}")))?;
    let _driver = AbortOnDrop(tokio::spawn(async move {
        let _ = conn.await;
    }));
    let resp = tokio::time::timeout(RESPONSE_HEADER_TIMEOUT, sender.send_request(req))
        .await
        .map_err(|_| Error::Transport("response header timeout".into()))?
        .map_err(|e| Error::Transport(format!("HTTP/1 send: {e}")))?;
    collect_response(resp).await
}

async fn send_http2<IO>(
    io: TokioIo<IO>,
    mut req: Request<Full<Bytes>>,
) -> Result<HttpResponse, Error>
where
    IO: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    // HTTP/2 uses `:authority` from the URI instead of `Host`.
    if let Some(host) = req.headers_mut().remove(http::header::HOST)
        && let Ok(host_str) = host.to_str()
    {
        let pq = req.uri().path_and_query().map_or("/", |pq| pq.as_str());
        if let Ok(full_uri) = format!("https://{host_str}{pq}").parse::<Uri>() {
            *req.uri_mut() = full_uri;
        }
    }
    let (mut sender, conn) = http2::handshake(TokioExecutor::new(), io)
        .await
        .map_err(|e| Error::Transport(format!("HTTP/2 handshake: {e}")))?;
    let _driver = AbortOnDrop(tokio::spawn(async move {
        let _ = conn.await;
    }));
    let resp = tokio::time::timeout(RESPONSE_HEADER_TIMEOUT, sender.send_request(req))
        .await
        .map_err(|_| Error::Transport("response header timeout".into()))?
        .map_err(|e| Error::Transport(format!("HTTP/2 send: {e}")))?;
    collect_response(resp).await
}

async fn collect_response(resp: Response<hyper::body::Incoming>) -> Result<HttpResponse, Error> {
    let (parts, mut body) = resp.into_parts();
    let mut collected = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(2), async {
        while collected.len() < MAX_RESPONSE_DRAIN {
            match body.frame().await {
                Some(Ok(frame)) => {
                    if let Some(data) = frame.data_ref() {
                        let take = (MAX_RESPONSE_DRAIN - collected.len()).min(data.len());
                        collected.extend_from_slice(&data[..take]);
                    }
                }
                Some(Err(_)) | None => break,
            }
        }
    })
    .await;
    Ok(HttpResponse {
        status: parts.status,
        headers: parts.headers,
        body: Bytes::from(collected),
    })
}

/// Environment-based proxy lookup matching Go's `http.ProxyFromEnvironment`
/// (`HTTP_PROXY`/`HTTPS_PROXY`/`NO_PROXY`, case-insensitive).
pub fn proxy_from_env(target: &Url) -> Result<Option<Url>, String> {
    let env_get = |upper: &str, lower: &str| {
        std::env::var(upper)
            .ok()
            .filter(|v| !v.is_empty())
            .or_else(|| std::env::var(lower).ok().filter(|v| !v.is_empty()))
    };
    let http_proxy = env_get("HTTP_PROXY", "http_proxy");
    let https_proxy = env_get("HTTPS_PROXY", "https_proxy");
    let no_proxy = env_get("NO_PROXY", "no_proxy");
    proxy_from_values(
        target,
        http_proxy.as_deref(),
        https_proxy.as_deref(),
        no_proxy.as_deref(),
    )
}

pub(crate) fn proxy_from_values(
    target: &Url,
    http_proxy: Option<&str>,
    https_proxy: Option<&str>,
    no_proxy: Option<&str>,
) -> Result<Option<Url>, String> {
    let host = target.host_str().unwrap_or("");
    let port = target.port_or_known_default();
    if let Some(no_proxy) = no_proxy
        && matches_no_proxy(host, port, no_proxy)
    {
        return Ok(None);
    }
    let raw = match target.scheme() {
        "https" => https_proxy.filter(|v| !v.is_empty()),
        "http" => http_proxy.filter(|v| !v.is_empty()),
        _ => None,
    };
    let Some(raw) = raw else {
        return Ok(None);
    };
    let with_scheme = if raw.contains("://") {
        raw.to_owned()
    } else {
        format!("http://{raw}")
    };
    let url = Url::parse(&with_scheme).map_err(|e| format!("invalid proxy URL: {e}"))?;
    Ok(Some(url))
}

fn split_no_proxy_host_port(entry: &str) -> Option<(&str, Option<u16>)> {
    if let Some(rest) = entry.strip_prefix('[') {
        let (inner, after) = rest.split_once(']')?;
        if after.is_empty() {
            return Some((inner, None));
        }
        let port = after.strip_prefix(':')?.parse::<u16>().ok()?;
        return Some((inner, Some(port)));
    }
    if entry.matches(':').count() == 1
        && let Some((h, p)) = entry.split_once(':')
    {
        let port = p.parse::<u16>().ok()?;
        return Some((h, Some(port)));
    }
    Some((entry, None))
}

fn matches_no_proxy(host: &str, port: Option<u16>, no_proxy: &str) -> bool {
    let lower = strip_brackets(host).to_ascii_lowercase();
    let host = lower.trim_end_matches('.');
    if host.is_empty() {
        return false;
    }
    let target_ip: Option<IpAddr> = host.parse().ok();

    for raw_entry in no_proxy.split(',') {
        let entry = raw_entry.trim().to_ascii_lowercase();
        if entry.is_empty() {
            continue;
        }
        if entry == "*" {
            return true;
        }
        if let Ok(net) = entry.parse::<IpNet>() {
            if target_ip.is_some_and(|ip| net.contains(&ip)) {
                return true;
            }
            continue;
        }
        let Some((entry_host, entry_port)) = split_no_proxy_host_port(&entry) else {
            continue;
        };
        if let Some(ep) = entry_port
            && port != Some(ep)
        {
            continue;
        }
        let entry_host = entry_host.trim_end_matches('.');
        if entry_host.is_empty() {
            continue;
        }
        if let Ok(entry_ip) = entry_host.parse::<IpAddr>() {
            if target_ip == Some(entry_ip) {
                return true;
            }
            continue;
        }
        let normalized = entry_host
            .strip_prefix("*.")
            .map_or(entry_host, |_| &entry_host[1..]);
        let subdomain_only = normalized.starts_with('.');
        let domain = normalized.trim_start_matches('.');
        if !domain.is_empty() {
            if subdomain_only {
                if host.ends_with(&format!(".{domain}")) {
                    return true;
                }
            } else if host == domain || host.ends_with(&format!(".{domain}")) {
                return true;
            }
        }
    }
    false
}

/// Helper to build a minimal POST request (used by `Sender` and tests).
pub fn post_request(endpoint: &str, body: Bytes) -> Result<Request<Bytes>, Error> {
    Request::builder()
        .method(Method::POST)
        .uri(endpoint)
        .body(body)
        .map_err(|e| Error::Transport(e.to_string()))
}

#[cfg(test)]
mod tests {
    use std::net::{Ipv6Addr, SocketAddr, SocketAddrV6};

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};
    use url::Url;

    use super::{
        http_connect_tunnel, is_valid_connect_2xx_status, proxy_authorization_header,
        proxy_from_values, socket_addr_is_public,
    };

    #[test]
    fn test_is_valid_connect_2xx_status() {
        assert!(is_valid_connect_2xx_status(
            "HTTP/1.1 200 Connection Established"
        ));
        assert!(is_valid_connect_2xx_status("HTTP/1.0 200"));
        assert!(is_valid_connect_2xx_status("HTTP/1.1 204 No Content"));
        assert!(!is_valid_connect_2xx_status("HTTP/1.1 407 Proxy Auth"));
        assert!(!is_valid_connect_2xx_status("HTTP/1.1 200OK"));
        assert!(!is_valid_connect_2xx_status("HTTP/1.1 2000 OK"));
        assert!(!is_valid_connect_2xx_status("HTTP/1.1 2xx OK"));
        assert!(!is_valid_connect_2xx_status("HTTP/2 200 OK"));
        assert!(!is_valid_connect_2xx_status("GARBAGE 200 OK"));
    }

    #[test]
    fn test_proxy_authorization_header() {
        let plain = Url::parse("http://proxy.internal:3128").unwrap();
        assert!(proxy_authorization_header(&plain).is_none());

        let with_creds = Url::parse("http://alice:s3cr%3At@proxy.internal:3128").unwrap();
        let auth = proxy_authorization_header(&with_creds).expect("auth");
        // base64("alice:s3cr:t") = "YWxpY2U6czNjcjp0"
        assert_eq!(auth.as_str(), "Basic YWxpY2U6czNjcjp0");
    }

    #[test]
    fn test_socket_addr_is_public_rejects_scoped_ipv6() {
        let global_v6: Ipv6Addr = "2607:f8b0::1".parse().unwrap();
        assert!(socket_addr_is_public(SocketAddr::V6(SocketAddrV6::new(
            global_v6, 443, 0, 0
        ))));
        assert!(!socket_addr_is_public(SocketAddr::V6(SocketAddrV6::new(
            global_v6, 443, 0, 2
        ))));
    }

    #[test]
    fn test_proxy_from_values_parity() {
        let https_target = Url::parse("https://push.example/send").unwrap();
        // Go 1.27.5 does NOT fall back to HTTP_PROXY for https URLs.
        assert!(
            proxy_from_values(&https_target, Some("http://http-only:8080"), None, None)
                .expect("ok")
                .is_none()
        );

        // HTTPS uses HTTPS_PROXY when set.
        let p = proxy_from_values(
            &https_target,
            Some("http://http-p:8080"),
            Some("https://https-p:8443"),
            None,
        )
        .expect("ok")
        .expect("proxy");
        assert_eq!(p.as_str(), "https://https-p:8443/");

        // Subdomain-only NO_PROXY (.push.example and *.push.example) do not match bare host.
        let sub_target = Url::parse("https://sub.push.example/send").unwrap();
        for rule in [".push.example", "*.push.example"] {
            assert!(
                proxy_from_values(&https_target, None, Some("http://p:8080"), Some(rule))
                    .expect("ok")
                    .is_some(),
                "rule {rule} must not bypass bare host"
            );
            assert!(
                proxy_from_values(&sub_target, None, Some("http://p:8080"), Some(rule))
                    .expect("ok")
                    .is_none(),
                "rule {rule} must bypass subdomain"
            );
        }

        // Trailing dot and subdomain matching in NO_PROXY.
        let dotted = Url::parse("https://sub.push.example./send").unwrap();
        assert!(
            proxy_from_values(&dotted, None, Some("http://p:8080"), Some("push.example"))
                .expect("ok")
                .is_none()
        );

        // IPv6 bracket stripping and CIDR matching in NO_PROXY.
        let v6 = Url::parse("https://[fd00::42]:443/send").unwrap();
        assert!(
            proxy_from_values(&v6, None, Some("http://p:8080"), Some("fd00::/8"))
                .expect("ok")
                .is_none()
        );
        assert!(
            proxy_from_values(&v6, None, Some("http://p:8080"), Some("[fd00::42]"))
                .expect("ok")
                .is_none()
        );

        // IPv4 CIDR matching in NO_PROXY.
        let v4 = Url::parse("http://10.1.2.3/x").unwrap();
        assert!(
            proxy_from_values(&v4, Some("http://p:8080"), None, Some("10.0.0.0/8"))
                .expect("ok")
                .is_none()
        );

        // host:port entry in NO_PROXY matches only the specified port.
        let port_match = Url::parse("https://push.example:8443/send").unwrap();
        let port_other = Url::parse("https://push.example:9443/send").unwrap();
        assert!(
            proxy_from_values(
                &port_match,
                None,
                Some("http://p:8080"),
                Some("push.example:8443")
            )
            .expect("ok")
            .is_none()
        );
        assert!(
            proxy_from_values(
                &port_other,
                None,
                Some("http://p:8080"),
                Some("push.example:8443")
            )
            .expect("ok")
            .is_some()
        );
    }

    #[tokio::test]
    async fn test_http_connect_tunnel_trailing_bytes_auth_and_rejections() {
        // 1. Valid 200 response with immediately trailing tunneled bytes + Proxy-Authorization.
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.expect("accept");
            let mut req = Vec::new();
            let mut b = [0u8; 1];
            while !req.ends_with(b"\r\n\r\n") {
                sock.read_exact(&mut b).await.expect("read");
                req.push(b[0]);
            }
            let req_str = String::from_utf8(req).expect("utf8");
            assert!(req_str.starts_with("CONNECT push.example:443 HTTP/1.1\r\n"));
            assert!(req_str.contains("Proxy-Authorization: Basic dXNlcjpwYXNz\r\n"));
            sock.write_all(b"HTTP/1.1 200 Connection Established\r\nX-Proxy: ok\r\n\r\nTLS_BYTES")
                .await
                .expect("write");
        });
        let tcp = TcpStream::connect(addr).await.expect("connect");
        let mut tunneled = http_connect_tunnel(tcp, "push.example:443", Some("Basic dXNlcjpwYXNz"))
            .await
            .expect("tunnel");
        let mut trailing = [0u8; 9];
        tunneled.read_exact(&mut trailing).await.expect("trailing");
        assert_eq!(&trailing, b"TLS_BYTES");
        server.await.expect("server");

        // 2. Rejects CRLF / whitespace in authority without touching the wire.
        let (client_io, _server_io) = tokio::io::duplex(64);
        assert!(
            http_connect_tunnel(client_io, "push.example:443\r\nX-Evil: 1", None)
                .await
                .is_err()
        );
        let (client_io, _server_io) = tokio::io::duplex(64);
        assert!(
            http_connect_tunnel(client_io, "push.example:443 extra", None)
                .await
                .is_err()
        );

        // 3. Rejects bad status line (407 / malformed 200OK).
        for resp in [
            b"HTTP/1.1 407 Proxy Authentication Required\r\n\r\n".as_slice(),
            b"HTTP/1.1 200OK\r\n\r\n".as_slice(),
            b"HTTP/2 200 OK\r\n\r\n".as_slice(),
        ] {
            let (client_io, mut server_io) = tokio::io::duplex(256);
            let responder = tokio::spawn(async move {
                let mut discard = [0u8; 128];
                let _ = server_io.read(&mut discard).await;
                let _ = server_io.write_all(resp).await;
            });
            assert!(
                http_connect_tunnel(client_io, "push.example:443", None)
                    .await
                    .is_err()
            );
            let _ = responder.await;
        }

        // 4. Rejects oversized headers (> 16 KiB).
        let (client_io, mut server_io) = tokio::io::duplex(32 * 1024);
        let responder = tokio::spawn(async move {
            let mut discard = [0u8; 128];
            let _ = server_io.read(&mut discard).await;
            let mut huge = b"HTTP/1.1 200 OK\r\nX-Pad: ".to_vec();
            huge.extend(std::iter::repeat_n(b'a', 20 * 1024));
            huge.extend_from_slice(b"\r\n\r\n");
            let _ = server_io.write_all(&huge).await;
        });
        let err = http_connect_tunnel(client_io, "push.example:443", None)
            .await
            .expect_err("oversized headers rejected");
        assert!(err.to_string().contains("too large"), "got: {err}");
        let _ = responder.await;
    }
}
