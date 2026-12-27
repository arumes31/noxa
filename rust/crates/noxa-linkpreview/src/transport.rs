//! Safe HTTPS transport with single-lookup public-IP dialing (anti-DNS-rebinding),
//! TLS via `noxa-tlscert::provider()` (`aws-lc-rs`, zero `ring`), no proxy,
//! disabled keep-alives, 16 KiB response header cap, and per-hop redirect
//! validation.

use std::future::Future;
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use http::{Method, Request, header};
use http_body_util::{BodyExt as _, Empty};
use hyper::body::Bytes;
use hyper::client::conn::http1;
use hyper_util::rt::TokioIo;
use rustls::pki_types::ServerName;
use rustls::{ClientConfig, RootCertStore};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use url::Url;

use crate::{Error, MAX_RESPONSE_HEADER_BYTES, PREVIEW_TIMEOUT};

const DIAL_TIMEOUT: Duration = Duration::from_secs(3);
const TLS_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(3);
const RESPONSE_HEADER_TIMEOUT: Duration = Duration::from_secs(4);

struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// A boxed transport future.
pub type TransportFuture<'a> =
    Pin<Box<dyn Future<Output = Result<HttpResponse, Error>> + Send + 'a>>;

/// Outbound HTTP GET request issued by [`crate::Service`].
#[derive(Debug, Clone)]
pub struct HttpRequest {
    pub url: Url,
    pub user_agent: Option<String>,
    pub accept: Option<String>,
    /// Maximum body bytes the caller will accept. Transports should stop
    /// reading once `max_body_bytes + 1` bytes have arrived.
    pub max_body_bytes: usize,
}

impl HttpRequest {
    pub fn get(url: Url) -> Self {
        Self {
            url,
            user_agent: None,
            accept: None,
            max_body_bytes: usize::MAX,
        }
    }
}

/// Bounded HTTP response returned by a [`Transport`].
#[derive(Debug, Clone)]
pub struct HttpResponse {
    pub status: u16,
    pub content_type: Option<String>,
    pub location: Option<String>,
    pub body: Vec<u8>,
    /// The final URL that served this response (after any redirects).
    pub final_url: Url,
}

/// Result of evaluating a redirect hop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RedirectDecision {
    /// Follow the redirect to this (possibly normalized) URL.
    Follow(Url),
    /// Stop following redirects and return the 3xx response as-is
    /// (Go's `http.ErrUseLastResponse`).
    Stop,
    /// Abort the request with an error.
    Reject(Error),
}

/// Single-hop HTTP transport (no automatic redirect following).
pub trait Transport: Send + Sync {
    fn round_trip<'a>(&'a self, req: HttpRequest) -> TransportFuture<'a>;
}

/// Resolves `host` once via `lookup`, verifies that **every** returned IP
/// address is globally routable (rejecting mixed public/private DNS responses
/// and IPv6 zone-scoped addresses), and dials the verified IP addresses
/// directly without re-resolving the hostname.
pub async fn resolved_dial<C, L, LFut, D, DFut>(
    host: &str,
    port: u16,
    lookup: L,
    mut dial: D,
) -> Result<C, Error>
where
    L: FnOnce(String) -> LFut,
    LFut: Future<Output = Result<Vec<(IpAddr, String)>, Error>>,
    D: FnMut(SocketAddr) -> DFut,
    DFut: Future<Output = Result<C, Error>>,
{
    if port != 443 {
        return Err(Error::Unavailable);
    }
    let addrs = lookup(host.to_owned()).await?;
    if addrs.is_empty() {
        return Err(Error::Unavailable);
    }
    for (ip, zone) in &addrs {
        if !noxa_netguard::public_in_zone(*ip, zone) {
            return Err(Error::Unavailable);
        }
    }
    let mut last_err = Error::Unavailable;
    for (ip, _) in addrs {
        match dial(SocketAddr::new(ip, port)).await {
            Ok(conn) => return Ok(conn),
            Err(err) => last_err = err,
        }
    }
    Err(last_err)
}

/// Production HTTPS transport: port 443 only, no proxy, single-lookup public-IP
/// dialing, `rustls` with `noxa_tlscert::provider()` (`aws-lc-rs`, zero `ring`)
/// and Mozilla root CAs (`webpki-roots`), disabled keep-alives, 16 KiB response
/// header cap, and 3s/3s/4s connect/TLS/header timeouts.
pub struct SafeHttpsTransport {
    tls: TlsConnector,
}

impl Default for SafeHttpsTransport {
    fn default() -> Self {
        Self::new()
    }
}

impl SafeHttpsTransport {
    #[must_use]
    pub fn new() -> Self {
        let roots = RootCertStore {
            roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
        };
        Self::with_root_store(roots)
    }

    #[must_use]
    pub fn with_root_store(roots: RootCertStore) -> Self {
        let provider = Arc::new(noxa_tlscert::provider());
        let config = ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .expect("aws-lc-rs provider supports safe TLS versions")
            .with_root_certificates(roots)
            .with_no_client_auth();
        Self {
            tls: TlsConnector::from(Arc::new(config)),
        }
    }

    async fn fetch_once(&self, req: HttpRequest) -> Result<HttpResponse, Error> {
        if req.url.scheme() != "https" {
            return Err(Error::Unavailable);
        }
        let port = req.url.port_or_known_default().ok_or(Error::Unavailable)?;
        if port != 443 {
            return Err(Error::Unavailable);
        }
        let host_raw = req.url.host_str().ok_or(Error::Unavailable)?.to_owned();
        let host = host_raw
            .strip_prefix('[')
            .and_then(|s| s.strip_suffix(']'))
            .unwrap_or(&host_raw)
            .to_owned();

        let tcp = safe_dial_tcp(&host, port).await?;
        self.fetch_over_tcp(tcp, &host, &host_raw, req).await
    }

    async fn fetch_over_tcp(
        &self,
        tcp: TcpStream,
        host: &str,
        host_raw: &str,
        req: HttpRequest,
    ) -> Result<HttpResponse, Error> {
        let server_name = ServerName::try_from(host.to_owned()).map_err(|_| Error::Unavailable)?;
        let tls_stream =
            tokio::time::timeout(TLS_HANDSHAKE_TIMEOUT, self.tls.connect(server_name, tcp))
                .await
                .map_err(|_| Error::Unavailable)?
                .map_err(|_| Error::Unavailable)?;

        let io = TokioIo::new(tls_stream);
        let (mut sender, conn) = http1::Builder::new()
            .max_buf_size(MAX_RESPONSE_HEADER_BYTES)
            .handshake::<_, Empty<Bytes>>(io)
            .await
            .map_err(|_| Error::Unavailable)?;

        let _conn_guard = AbortOnDrop(tokio::spawn(async move {
            let _ = conn.await;
        }));

        let path_and_query = match req.url.query() {
            Some(q) => format!("{}?{q}", req.url.path()),
            None => req.url.path().to_owned(),
        };
        let mut builder = Request::builder()
            .method(Method::GET)
            .uri(path_and_query)
            .header(header::HOST, host_raw)
            .header(header::CONNECTION, "close");
        if let Some(ref ua) = req.user_agent {
            builder = builder.header(header::USER_AGENT, ua.as_str());
        }
        if let Some(ref accept) = req.accept {
            builder = builder.header(header::ACCEPT, accept.as_str());
        }
        let hyper_req = builder
            .body(Empty::<Bytes>::new())
            .map_err(|_| Error::Unavailable)?;

        let response =
            tokio::time::timeout(RESPONSE_HEADER_TIMEOUT, sender.send_request(hyper_req))
                .await
                .map_err(|_| Error::Unavailable)?
                .map_err(|_| Error::Unavailable)?;

        let status = response.status().as_u16();
        let content_type = response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(ToOwned::to_owned);
        let location = response
            .headers()
            .get(header::LOCATION)
            .and_then(|v| v.to_str().ok())
            .map(ToOwned::to_owned);

        let is_redirect_with_location =
            matches!(status, 301 | 302 | 303 | 307 | 308) && location.is_some();
        let mut body = Vec::new();
        if !is_redirect_with_location {
            let cap = req.max_body_bytes.saturating_add(1);
            let mut body_stream = response.into_body();
            while let Some(frame_res) = body_stream.frame().await {
                let frame = frame_res.map_err(|_| Error::Unavailable)?;
                if let Ok(chunk) = frame.into_data() {
                    let remaining = cap.saturating_sub(body.len());
                    if chunk.len() > remaining {
                        body.extend_from_slice(&chunk[..remaining]);
                        break;
                    }
                    body.extend_from_slice(&chunk);
                    if body.len() >= cap {
                        break;
                    }
                }
            }
        }
        drop(_conn_guard);

        Ok(HttpResponse {
            status,
            content_type,
            location,
            body,
            final_url: req.url,
        })
    }
}

impl Transport for SafeHttpsTransport {
    fn round_trip<'a>(&'a self, req: HttpRequest) -> TransportFuture<'a> {
        Box::pin(async move {
            tokio::time::timeout(PREVIEW_TIMEOUT, self.fetch_once(req))
                .await
                .map_err(|_| Error::Unavailable)?
        })
    }
}

async fn safe_dial_tcp(host: &str, port: u16) -> Result<TcpStream, Error> {
    resolved_dial(
        host,
        port,
        |h| async move {
            let iter =
                tokio::time::timeout(DIAL_TIMEOUT, tokio::net::lookup_host((h.as_str(), port)))
                    .await
                    .map_err(|_| Error::Unavailable)?
                    .map_err(|_| Error::Unavailable)?;
            let mut out = Vec::new();
            for sa in iter {
                let zone = match sa {
                    SocketAddr::V6(v6) if v6.scope_id() != 0 => v6.scope_id().to_string(),
                    _ => String::new(),
                };
                out.push((sa.ip(), zone));
            }
            Ok(out)
        },
        |addr| async move {
            tokio::time::timeout(DIAL_TIMEOUT, TcpStream::connect(addr))
                .await
                .map_err(|_| Error::Unavailable)?
                .map_err(|_| Error::Unavailable)
        },
    )
    .await
}

/// Executes `req` over `transport`, following HTTP 301/302/303/307/308
/// redirects only as permitted by `check_redirect`.
pub async fn execute_with_redirects<F>(
    transport: &dyn Transport,
    mut req: HttpRequest,
    mut check_redirect: F,
) -> Result<HttpResponse, Error>
where
    F: FnMut(&str, &[Url]) -> RedirectDecision,
{
    let mut via: Vec<Url> = Vec::new();
    loop {
        let current_url = req.url.clone();
        let resp = transport.round_trip(req.clone()).await?;
        let is_redirect = matches!(resp.status, 301 | 302 | 303 | 307 | 308);
        if !is_redirect {
            return Ok(resp);
        }
        let Some(ref loc) = resp.location else {
            return Ok(resp);
        };
        if loc.bytes().any(|b| b < 0x20 || b == 0x7f) {
            return Err(Error::Unavailable);
        }
        // Reject backslash-prefixed locations that WHATWG Url::join would
        // normalize into protocol-relative authority references.
        if loc.starts_with('\\') || loc.starts_with("/\\") {
            return Err(Error::Unavailable);
        }
        // Resolve Location against the current URL while preserving raw
        // authority syntax (explicit `:443`, host casing, `@` userinfo) for
        // absolute and protocol-relative targets to match Go's net/url.
        let resolved_raw = if loc.starts_with("//") {
            format!("{}:{loc}", current_url.scheme())
        } else if has_rfc3986_scheme(loc) {
            loc.clone()
        } else {
            match current_url.join(loc) {
                Ok(u) => u.into(),
                Err(_) => return Err(Error::Unavailable),
            }
        };
        via.push(current_url);
        match check_redirect(&resolved_raw, &via) {
            RedirectDecision::Follow(next_url) => {
                req.url = next_url;
            }
            RedirectDecision::Stop => return Ok(resp),
            RedirectDecision::Reject(err) => return Err(err),
        }
    }
}

fn has_rfc3986_scheme(s: &str) -> bool {
    let bytes = s.as_bytes();
    let Some(&first) = bytes.first() else {
        return false;
    };
    if !first.is_ascii_alphabetic() {
        return false;
    }
    for &b in &bytes[1..] {
        if b == b':' {
            return true;
        }
        if b == b'/' || b == b'?' || b == b'#' {
            return false;
        }
        if !(b.is_ascii_alphanumeric() || b == b'+' || b == b'-' || b == b'.') {
            return false;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustls::ServerConfig;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::net::TcpListener;
    use tokio_rustls::TlsAcceptor;

    async fn run_tls_server_once(response: Vec<u8>) -> (SocketAddr, RootCertStore) {
        let dir = std::env::temp_dir().join(format!(
            "noxa-linkpreview-tls-test-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let (cert, _) = noxa_tlscert::ensure(&dir, None, None, &["localhost"]).expect("cert");
        let mut roots = RootCertStore::empty();
        roots.add(cert.chain[0].clone()).expect("add root");
        let _ = std::fs::remove_dir_all(&dir);

        let server_cfg = ServerConfig::builder_with_provider(Arc::new(noxa_tlscert::provider()))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(cert.chain, cert.key)
            .expect("server config");
        let acceptor = TlsAcceptor::from(Arc::new(server_cfg));
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().unwrap();

        tokio::spawn(async move {
            let Ok((tcp, _)) = listener.accept().await else {
                return;
            };
            let Ok(mut tls) = acceptor.accept(tcp).await else {
                return;
            };
            let mut req_buf = [0u8; 2048];
            let _ = tls.read(&mut req_buf).await;
            let _ = tls.write_all(&response).await;
            let _ = tls.shutdown().await;
        });

        (addr, roots)
    }

    #[tokio::test]
    async fn tls_http1_roundtrip_and_body_cap() {
        let raw = b"HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: 100\r\nConnection: close\r\n\r\n"
            .iter()
            .copied()
            .chain(std::iter::repeat_n(b'A', 100))
            .collect();
        let (addr, roots) = run_tls_server_once(raw).await;
        let transport = SafeHttpsTransport::with_root_store(roots);
        let tcp = TcpStream::connect(addr).await.unwrap();
        let mut req = HttpRequest::get(Url::parse("https://localhost/test").unwrap());
        req.max_body_bytes = 16;
        let resp = transport
            .fetch_over_tcp(tcp, "localhost", "localhost", req)
            .await
            .expect("tls http1 ok");
        assert_eq!(resp.status, 200);
        assert_eq!(resp.content_type.as_deref(), Some("text/html"));
        // Bounded at max_body_bytes + 1 so caller detects oversize without buffering all 100 bytes.
        assert_eq!(resp.body.len(), 17);
    }

    #[tokio::test]
    async fn tls_http1_rejects_oversized_response_headers() {
        let mut raw = b"HTTP/1.1 200 OK\r\nContent-Type: text/html\r\n".to_vec();
        for i in 0..300 {
            raw.extend_from_slice(format!("X-Pad-{i:03}: {}\r\n", "v".repeat(64)).as_bytes());
        }
        raw.extend_from_slice(b"Content-Length: 2\r\n\r\nok");
        assert!(raw.len() > MAX_RESPONSE_HEADER_BYTES);

        let (addr, roots) = run_tls_server_once(raw).await;
        let transport = SafeHttpsTransport::with_root_store(roots);
        let tcp = TcpStream::connect(addr).await.unwrap();
        let req = HttpRequest::get(Url::parse("https://localhost/big-hdr").unwrap());
        let res = transport
            .fetch_over_tcp(tcp, "localhost", "localhost", req)
            .await;
        assert!(
            res.is_err(),
            "oversized response headers (>16 KiB) were accepted"
        );
    }
}
