//! Outbound HTTP/HTTPS delivery client with SSRF public-IP dial guard,
//! proxy screening, and strict no-redirect enforcement (port of `client.go`).

use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use http::{HeaderMap, HeaderValue, Method, Request, Response, StatusCode, Uri};
use http_body_util::{BodyExt, Full};
use hyper::client::conn::{http1, http2};
use hyper_util::rt::{TokioExecutor, TokioIo};
use rustls::pki_types::ServerName;
use rustls::{ClientConfig, RootCertStore};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use url::Url;

use crate::url_util::{proxy_dial_addr, proxy_target_allowed};
use crate::{Error, MAX_RESPONSE_DRAIN};

const CLIENT_TIMEOUT: Duration = Duration::from_secs(15);
const DIAL_TIMEOUT: Duration = Duration::from_secs(10);
const TLS_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const RESPONSE_HEADER_TIMEOUT: Duration = Duration::from_secs(10);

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

/// Production HTTP delivery client: guards direct connections at connect time
/// via [`noxa_netguard::public`], screens proxied targets via
/// [`proxy_target_allowed`], uses `noxa_tlscert::provider()` (`aws-lc-rs`),
/// and refuses all HTTP redirects.
#[derive(Clone)]
pub struct DeliveryClient {
    proxy: ProxyResolver,
    tls: Arc<ClientConfig>,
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
        tls.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
        Ok(Self {
            proxy,
            tls: Arc::new(tls),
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
        let proxy_url = (self.proxy)(&target_url).map_err(Error::Transport)?;

        let resp = match proxy_url {
            None => self.send_direct(&target_url, req).await?,
            Some(proxy) => {
                let host = target_url.host_str().unwrap_or("");
                let bare_host = host
                    .strip_prefix('[')
                    .and_then(|h| h.strip_suffix(']'))
                    .unwrap_or(host);
                if !proxy_target_allowed(bare_host) {
                    return Err(Error::DestinationNotPublic);
                }
                self.send_proxied(&target_url, &proxy, req).await?
            }
        };

        // Match Go's http.Client.CheckRedirect: invoked on 301/302/303/307/308
        // when a Location header is present.
        if self.follow_redirects_forbidden
            && is_redirect_status(resp.status)
            && resp.headers.contains_key(http::header::LOCATION)
        {
            return Err(Error::Redirect);
        }

        Ok(resp)
    }

    async fn send_direct(&self, target: &Url, req: Request<Bytes>) -> Result<HttpResponse, Error> {
        let host = target
            .host_str()
            .ok_or_else(|| Error::Transport("missing host".into()))?;
        let bare_host = host
            .strip_prefix('[')
            .and_then(|h| h.strip_suffix(']'))
            .unwrap_or(host);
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
        let dial_addr = proxy_dial_addr(proxy);
        let stream = tokio::time::timeout(DIAL_TIMEOUT, TcpStream::connect(&dial_addr))
            .await
            .map_err(|_| Error::Transport("proxy dial timed out".into()))?
            .map_err(|e| Error::Transport(format!("dialing proxy {dial_addr}: {e}")))?;

        if target.scheme() == "https" {
            let host = target
                .host_str()
                .ok_or_else(|| Error::Transport("missing host".into()))?;
            let bare_host = host
                .strip_prefix('[')
                .and_then(|h| h.strip_suffix(']'))
                .unwrap_or(host);
            let port = target.port_or_known_default().unwrap_or(443);
            let authority = if bare_host.contains(':') {
                format!("[{bare_host}]:{port}")
            } else {
                format!("{bare_host}:{port}")
            };
            let tunneled = http_connect_tunnel(stream, &authority).await?;
            let wire_req = build_origin_request(target, req)?;
            send_on_stream(tunneled, true, bare_host, &self.tls, wire_req).await
        } else {
            // Plain HTTP over an HTTP proxy sends the absolute-form request-target.
            let wire_req = build_proxy_http_request(target, req)?;
            send_http1(TokioIo::new(stream), wire_req).await
        }
    }
}

impl HttpTransport for DeliveryClient {
    fn send(&self, req: Request<Bytes>) -> TransportFuture<'_> {
        Box::pin(self.execute(req))
    }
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

/// Checks resolved socket addresses against [`noxa_netguard::public`] before
/// opening the TCP connection, preventing DNS-rebinding SSRF.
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
        if enforce_public_ip && !noxa_netguard::public(addr.ip()) {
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

async fn http_connect_tunnel(mut stream: TcpStream, authority: &str) -> Result<TcpStream, Error> {
    let connect = format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n\r\n");
    stream
        .write_all(connect.as_bytes())
        .await
        .map_err(|e| Error::Transport(format!("proxy CONNECT write: {e}")))?;

    let mut reader = BufReader::new(stream);
    let mut status_line = String::new();
    tokio::time::timeout(RESPONSE_HEADER_TIMEOUT, reader.read_line(&mut status_line))
        .await
        .map_err(|_| Error::Transport("proxy CONNECT timed out".into()))?
        .map_err(|e| Error::Transport(format!("proxy CONNECT read: {e}")))?;

    let ok = status_line
        .split_whitespace()
        .nth(1)
        .is_some_and(|code| code.starts_with('2'));
    if !ok {
        return Err(Error::Transport(format!(
            "proxy CONNECT rejected: {}",
            status_line.trim()
        )));
    }
    loop {
        let mut line = String::new();
        reader
            .read_line(&mut line)
            .await
            .map_err(|e| Error::Transport(format!("proxy CONNECT headers: {e}")))?;
        if line == "\r\n" || line == "\n" || line.is_empty() {
            break;
        }
    }
    Ok(reader.into_inner())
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
    req: Request<Bytes>,
) -> Result<Request<Full<Bytes>>, Error> {
    let (mut parts, body) = req.into_parts();
    parts.uri = target
        .as_str()
        .parse::<Uri>()
        .map_err(|e| Error::Transport(e.to_string()))?;
    set_host_header(&mut parts.headers, target)?;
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

async fn send_on_stream(
    stream: TcpStream,
    is_https: bool,
    server_host: &str,
    tls: &Arc<ClientConfig>,
    req: Request<Full<Bytes>>,
) -> Result<HttpResponse, Error> {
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
    IO: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let (mut sender, conn) = http1::handshake(io)
        .await
        .map_err(|e| Error::Transport(format!("HTTP/1 handshake: {e}")))?;
    let driver = tokio::spawn(async move {
        let _ = conn.await;
    });
    let resp = tokio::time::timeout(RESPONSE_HEADER_TIMEOUT, sender.send_request(req))
        .await
        .map_err(|_| Error::Transport("response header timeout".into()))?
        .map_err(|e| Error::Transport(format!("HTTP/1 send: {e}")))?;
    let out = collect_response(resp).await?;
    driver.abort();
    Ok(out)
}

async fn send_http2<IO>(
    io: TokioIo<IO>,
    mut req: Request<Full<Bytes>>,
) -> Result<HttpResponse, Error>
where
    IO: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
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
    let driver = tokio::spawn(async move {
        let _ = conn.await;
    });
    let resp = tokio::time::timeout(RESPONSE_HEADER_TIMEOUT, sender.send_request(req))
        .await
        .map_err(|_| Error::Transport("response header timeout".into()))?
        .map_err(|e| Error::Transport(format!("HTTP/2 send: {e}")))?;
    let out = collect_response(resp).await?;
    driver.abort();
    Ok(out)
}

async fn collect_response(resp: Response<hyper::body::Incoming>) -> Result<HttpResponse, Error> {
    let (parts, mut body) = resp.into_parts();
    let mut collected = Vec::new();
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
    let host = target.host_str().unwrap_or("");
    if let Some(no_proxy) = env_get("NO_PROXY", "no_proxy")
        && matches_no_proxy(host, &no_proxy)
    {
        return Ok(None);
    }
    let raw = match target.scheme() {
        "https" => env_get("HTTPS_PROXY", "https_proxy"),
        "http" => env_get("HTTP_PROXY", "http_proxy"),
        _ => None,
    };
    let Some(raw) = raw else {
        return Ok(None);
    };
    let with_scheme = if raw.contains("://") {
        raw
    } else {
        format!("http://{raw}")
    };
    let url = Url::parse(&with_scheme).map_err(|e| format!("invalid proxy URL: {e}"))?;
    Ok(Some(url))
}

fn matches_no_proxy(host: &str, no_proxy: &str) -> bool {
    let host = host.to_ascii_lowercase();
    for entry in no_proxy.split(',') {
        let entry = entry.trim().to_ascii_lowercase();
        if entry.is_empty() {
            continue;
        }
        if entry == "*" {
            return true;
        }
        let domain = entry.trim_start_matches('.');
        if host == domain || host.ends_with(&format!(".{domain}")) {
            return true;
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
