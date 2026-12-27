//! PROXY protocol v1/v2 parser and bounded TLS-proxy backend listener
//! (port of `internal/turn/proxy_listener.go`).

use std::collections::{HashMap, HashSet};
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Semaphore, mpsc, watch};
use tokio::task::AbortHandle;

use crate::tcp_listener::{
    ACCEPT_BACKOFF_INITIAL, is_recoverable_accept_error, next_accept_backoff,
};

/// Default timeout to read a complete PROXY protocol header (2 seconds).
pub const DEFAULT_PROXY_HEADER_TIMEOUT: Duration = Duration::from_secs(2);

/// Maximum concurrent in-flight PROXY header parses.
pub const MAX_PROXY_CONCURRENCY: usize = 64;

/// Maximum PROXY v1 header line length per HAProxy spec (including CRLF).
const MAX_V1_HEADER_LEN: usize = 107;

/// Maximum PROXY v2 payload length accepted (addresses + TLVs) to bound memory.
const MAX_V2_PAYLOAD_LEN: usize = 536;

/// 12-byte PROXY protocol v2 signature.
const V2_SIGNATURE: [u8; 12] = [
    0x0D, 0x0A, 0x0D, 0x0A, 0x00, 0x0D, 0x0A, 0x51, 0x55, 0x49, 0x54, 0x0A,
];

/// Parsed PROXY protocol v1/v2 TCP header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProxyHeader {
    pub version: u8,
    pub source: SocketAddr,
    pub destination: SocketAddr,
}

/// Parses a PROXY protocol v1 or v2 header from `reader` with strict length,
/// protocol, command, and address bounds. Returns the parsed header and any
/// buffered trailing payload bytes already read past the header.
pub async fn parse_proxy_header<R: AsyncRead + Unpin>(
    reader: &mut R,
) -> io::Result<(ProxyHeader, Vec<u8>)> {
    let mut prefix = [0u8; 6];
    reader.read_exact(&mut prefix).await?;

    if &prefix == b"PROXY " {
        let mut line = Vec::with_capacity(MAX_V1_HEADER_LEN);
        line.extend_from_slice(&prefix);
        while line.len() < MAX_V1_HEADER_LEN {
            let mut b = [0u8; 1];
            let n = reader.read(&mut b).await?;
            if n == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "truncated PROXY v1 header",
                ));
            }
            line.push(b[0]);
            if line.len() >= 2 && line[line.len() - 2] == b'\r' && line[line.len() - 1] == b'\n' {
                let header = parse_v1_line(&line)?;
                return Ok((header, Vec::new()));
            }
        }
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "PROXY v1 header exceeds 107 bytes",
        ));
    }

    if prefix == V2_SIGNATURE[..6] {
        let mut rest_sig = [0u8; 10];
        reader.read_exact(&mut rest_sig).await?;
        if rest_sig[..6] != V2_SIGNATURE[6..] {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid PROXY v2 signature",
            ));
        }
        let ver_cmd = rest_sig[6];
        let version = ver_cmd >> 4;
        let command = ver_cmd & 0x0F;
        if version != 2 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unsupported PROXY v2 version",
            ));
        }
        // Only PROXY command (1) is accepted; LOCAL (0) and others are rejected.
        if command != 1 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "PROXY v2 command is not PROXY",
            ));
        }
        let fam_proto = rest_sig[7];
        let payload_len = usize::from(u16::from_be_bytes([rest_sig[8], rest_sig[9]]));
        if payload_len > MAX_V2_PAYLOAD_LEN {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "PROXY v2 header payload too large",
            ));
        }
        let mut payload = vec![0u8; payload_len];
        reader.read_exact(&mut payload).await?;
        let header = parse_v2_payload(fam_proto, &payload)?;
        return Ok((header, Vec::new()));
    }

    Err(io::Error::new(
        io::ErrorKind::InvalidData,
        "missing PROXY protocol signature",
    ))
}

/// Synchronously parses a PROXY v1/v2 header from a byte slice, returning the
/// parsed header and the byte offset immediately following the header.
pub fn parse_proxy_header_bytes(input: &[u8]) -> io::Result<(ProxyHeader, usize)> {
    if input.starts_with(b"PROXY ") {
        let limit = input.len().min(MAX_V1_HEADER_LEN);
        let slice = &input[..limit];
        let Some(pos) = slice.windows(2).position(|w| w == b"\r\n") else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "incomplete or oversized PROXY v1 header",
            ));
        };
        let end = pos + 2;
        let header = parse_v1_line(&slice[..end])?;
        return Ok((header, end));
    }

    if input.len() >= 16 && input[..12] == V2_SIGNATURE {
        let ver_cmd = input[12];
        if (ver_cmd >> 4) != 2 || (ver_cmd & 0x0F) != 1 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid PROXY v2 version or command",
            ));
        }
        let fam_proto = input[13];
        let payload_len = usize::from(u16::from_be_bytes([input[14], input[15]]));
        if payload_len > MAX_V2_PAYLOAD_LEN {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "PROXY v2 header payload too large",
            ));
        }
        let total = 16 + payload_len;
        if input.len() < total {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "truncated PROXY v2 payload",
            ));
        }
        let header = parse_v2_payload(fam_proto, &input[16..total])?;
        return Ok((header, total));
    }

    Err(io::Error::new(
        io::ErrorKind::InvalidData,
        "missing PROXY protocol signature",
    ))
}

fn parse_v1_line(line: &[u8]) -> io::Result<ProxyHeader> {
    let body = line
        .strip_suffix(b"\r\n")
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing CRLF"))?;
    let text = std::str::from_utf8(body)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "non-UTF8 PROXY v1 header"))?;
    let parts: Vec<&str> = text.split(' ').collect();
    if parts.len() != 6 || parts[0] != "PROXY" {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid PROXY v1 field count",
        ));
    }
    let (src_ip, dst_ip) = match parts[1] {
        "TCP4" => {
            let s: Ipv4Addr = parts[2]
                .parse()
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid TCP4 source"))?;
            let d: Ipv4Addr = parts[3]
                .parse()
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid TCP4 dest"))?;
            (IpAddr::V4(s), IpAddr::V4(d))
        }
        "TCP6" => {
            let s: Ipv6Addr = parts[2]
                .parse()
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid TCP6 source"))?;
            let d: Ipv6Addr = parts[3]
                .parse()
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid TCP6 dest"))?;
            (IpAddr::V6(s), IpAddr::V6(d))
        }
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unsupported PROXY v1 transport",
            ));
        }
    };
    let src_port: u16 = parse_port(parts[4])?;
    let dst_port: u16 = parse_port(parts[5])?;
    validate_source(src_ip, src_port)?;
    Ok(ProxyHeader {
        version: 1,
        source: SocketAddr::new(src_ip, src_port),
        destination: SocketAddr::new(dst_ip, dst_port),
    })
}

fn parse_port(s: &str) -> io::Result<u16> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid port"));
    }
    if s.len() > 1 && s.starts_with('0') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "leading zero in port",
        ));
    }
    s.parse::<u16>()
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "port out of range"))
}

fn parse_v2_payload(fam_proto: u8, payload: &[u8]) -> io::Result<ProxyHeader> {
    match fam_proto {
        // AF_INET (1) + STREAM (1) = 0x11
        0x11 => {
            if payload.len() < 12 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "short PROXY v2 IPv4 payload",
                ));
            }
            let src_ip = IpAddr::V4(Ipv4Addr::new(
                payload[0], payload[1], payload[2], payload[3],
            ));
            let dst_ip = IpAddr::V4(Ipv4Addr::new(
                payload[4], payload[5], payload[6], payload[7],
            ));
            let src_port = u16::from_be_bytes([payload[8], payload[9]]);
            let dst_port = u16::from_be_bytes([payload[10], payload[11]]);
            validate_v2_tlvs(&payload[12..])?;
            validate_source(src_ip, src_port)?;
            Ok(ProxyHeader {
                version: 2,
                source: SocketAddr::new(src_ip, src_port),
                destination: SocketAddr::new(dst_ip, dst_port),
            })
        }
        // AF_INET6 (2) + STREAM (1) = 0x21
        0x21 => {
            if payload.len() < 36 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "short PROXY v2 IPv6 payload",
                ));
            }
            let mut src_octets = [0u8; 16];
            let mut dst_octets = [0u8; 16];
            src_octets.copy_from_slice(&payload[0..16]);
            dst_octets.copy_from_slice(&payload[16..32]);
            let src_ip = IpAddr::V6(Ipv6Addr::from(src_octets));
            let dst_ip = IpAddr::V6(Ipv6Addr::from(dst_octets));
            let src_port = u16::from_be_bytes([payload[32], payload[33]]);
            let dst_port = u16::from_be_bytes([payload[34], payload[35]]);
            validate_v2_tlvs(&payload[36..])?;
            validate_source(src_ip, src_port)?;
            Ok(ProxyHeader {
                version: 2,
                source: SocketAddr::new(src_ip, src_port),
                destination: SocketAddr::new(dst_ip, dst_port),
            })
        }
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "unsupported PROXY v2 family/protocol",
        )),
    }
}

fn validate_v2_tlvs(mut tlvs: &[u8]) -> io::Result<()> {
    while !tlvs.is_empty() {
        if tlvs.len() < 3 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "truncated PROXY v2 TLV header",
            ));
        }
        let tlv_len = usize::from(u16::from_be_bytes([tlvs[1], tlvs[2]]));
        let total = 3 + tlv_len;
        if tlvs.len() < total {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "truncated PROXY v2 TLV value",
            ));
        }
        tlvs = &tlvs[total..];
    }
    Ok(())
}

fn validate_source(ip: IpAddr, port: u16) -> io::Result<()> {
    let ip = unmap_ip(ip);
    if port == 0 || ip.is_unspecified() || ip.is_multicast() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid PROXY source address",
        ));
    }
    Ok(())
}

/// TCP stream accepted through [`ProxyListener`], reporting the parsed client
/// address from the PROXY header as [`Self::remote_addr`] while preserving any
/// buffered trailing bytes.
pub struct ProxyStream {
    inner: TcpStream,
    buffered: Vec<u8>,
    offset: usize,
    remote: SocketAddr,
}

impl ProxyStream {
    #[must_use]
    pub const fn remote_addr(&self) -> SocketAddr {
        self.remote
    }

    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.inner.local_addr()
    }
}

impl AsyncRead for ProxyStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if self.offset < self.buffered.len() {
            let remaining = &self.buffered[self.offset..];
            let to_copy = remaining.len().min(buf.remaining());
            buf.put_slice(&remaining[..to_copy]);
            self.offset += to_copy;
            if self.offset == self.buffered.len() {
                self.buffered.clear();
                self.offset = 0;
            }
            return Poll::Ready(Ok(()));
        }
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl AsyncWrite for ProxyStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

struct PendingGuard {
    pending: Arc<Mutex<HashMap<u64, AbortHandle>>>,
    id: u64,
}

impl Drop for PendingGuard {
    fn drop(&mut self) {
        self.pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.id);
    }
}

/// Bounded, concurrent PROXY protocol listener for a private TLS-terminating
/// reverse proxy. Public TURN listeners must never use this.
pub struct ProxyListener {
    local_addr: SocketAddr,
    ready_rx: tokio::sync::Mutex<mpsc::Receiver<ProxyStream>>,
    close_tx: watch::Sender<bool>,
    closed: Arc<AtomicBool>,
    pending: Arc<Mutex<HashMap<u64, AbortHandle>>>,
    accept_task: Mutex<Option<AbortHandle>>,
}

impl ProxyListener {
    /// Wraps `listener`, admitting only connections from `trusted_ips` and
    /// parsing PROXY protocol v1/v2 headers concurrently (up to 64 in flight,
    /// 2-second timeout per header).
    pub fn new(listener: TcpListener, trusted_ips: &[String]) -> io::Result<Arc<Self>> {
        Self::with_timeout(listener, trusted_ips, DEFAULT_PROXY_HEADER_TIMEOUT)
    }

    /// Like [`Self::new`] with a custom header read timeout (for tests).
    pub fn with_timeout(
        listener: TcpListener,
        trusted_ips: &[String],
        header_timeout: Duration,
    ) -> io::Result<Arc<Self>> {
        let local_addr = listener.local_addr()?;
        let mut trusted = HashSet::with_capacity(trusted_ips.len());
        for s in trusted_ips {
            if let Ok(ip) = s.parse::<IpAddr>() {
                trusted.insert(unmap_ip(ip));
            }
        }
        let trusted = Arc::new(trusted);
        let (ready_tx, ready_rx) = mpsc::channel::<ProxyStream>(MAX_PROXY_CONCURRENCY);
        let (close_tx, mut close_rx) = watch::channel(false);
        let slots = Arc::new(Semaphore::new(MAX_PROXY_CONCURRENCY));
        let closed = Arc::new(AtomicBool::new(false));
        let pending: Arc<Mutex<HashMap<u64, AbortHandle>>> = Arc::new(Mutex::new(HashMap::new()));
        let next_id = Arc::new(AtomicU64::new(1));

        let pending_accept = Arc::clone(&pending);
        let closed_accept = Arc::clone(&closed);
        let close_tx_accept = close_tx.clone();
        let accept_task = tokio::spawn(async move {
            let mut backoff = ACCEPT_BACKOFF_INITIAL;
            loop {
                let accepted = tokio::select! {
                    biased;
                    _ = wait_closed(&mut close_rx) => break,
                    res = listener.accept() => res,
                };
                let (mut stream, peer_addr) = match accepted {
                    Ok(pair) => {
                        backoff = ACCEPT_BACKOFF_INITIAL;
                        pair
                    }
                    Err(err) => {
                        if *close_rx.borrow() || closed_accept.load(Ordering::Acquire) {
                            break;
                        }
                        if is_recoverable_accept_error(&err) {
                            tracing::warn!(
                                error = %err,
                                backoff_ms = backoff.as_millis(),
                                "proxy tcp accept error; retrying"
                            );
                            tokio::select! {
                                biased;
                                _ = wait_closed(&mut close_rx) => break,
                                () = tokio::time::sleep(backoff) => {}
                            }
                            backoff = next_accept_backoff(backoff);
                            continue;
                        }
                        tracing::warn!(error = %err, "proxy tcp accept loop terminating");
                        let _ = close_tx_accept.send(true);
                        break;
                    }
                };
                if !trusted.contains(&unmap_ip(peer_addr.ip())) {
                    drop(stream);
                    continue;
                }
                let Ok(permit) = Arc::clone(&slots).try_acquire_owned() else {
                    drop(stream);
                    continue;
                };
                if *close_rx.borrow() || closed_accept.load(Ordering::Acquire) {
                    drop(stream);
                    break;
                }
                let id = next_id.fetch_add(1, Ordering::Relaxed);
                let pending_task = Arc::clone(&pending_accept);
                let ready_tx_task = ready_tx.clone();
                let mut close_rx_task = close_rx.clone();
                let mut map = pending_accept.lock().unwrap_or_else(|e| e.into_inner());
                if closed_accept.load(Ordering::Acquire) {
                    drop(map);
                    drop(stream);
                    break;
                }
                let handle = tokio::spawn(async move {
                    let _permit = permit;
                    let pending_guard = PendingGuard {
                        pending: pending_task,
                        id,
                    };
                    let parse_res = tokio::select! {
                        biased;
                        _ = wait_closed(&mut close_rx_task) => Err(io::Error::new(io::ErrorKind::BrokenPipe, "closed")),
                        res = tokio::time::timeout(header_timeout, parse_proxy_header(&mut stream)) => {
                            match res {
                                Ok(r) => r,
                                Err(_) => Err(io::Error::new(io::ErrorKind::TimedOut, "proxy header timeout")),
                            }
                        }
                    };
                    drop(pending_guard);
                    if let Ok((header, buffered)) = parse_res {
                        let wrapped = ProxyStream {
                            inner: stream,
                            buffered,
                            offset: 0,
                            remote: header.source,
                        };
                        tokio::select! {
                            biased;
                            _ = wait_closed(&mut close_rx_task) => {}
                            _ = ready_tx_task.send(wrapped) => {}
                        }
                    }
                });
                map.insert(id, handle.abort_handle());
            }
        });

        Ok(Arc::new(Self {
            local_addr,
            ready_rx: tokio::sync::Mutex::new(ready_rx),
            close_tx,
            closed,
            pending,
            accept_task: Mutex::new(Some(accept_task.abort_handle())),
        }))
    }

    #[must_use]
    pub const fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// Accepts the next stream whose PROXY header has been parsed and validated.
    pub async fn accept(&self) -> io::Result<ProxyStream> {
        let mut rx = self.ready_rx.lock().await;
        rx.recv()
            .await
            .ok_or_else(|| io::Error::new(io::ErrorKind::BrokenPipe, "listener closed"))
    }

    /// Closes the listener and aborts all in-flight incomplete PROXY header
    /// tasks immediately.
    pub fn close(&self) {
        if self.closed.swap(true, Ordering::AcqRel) {
            return;
        }
        let _ = self.close_tx.send(true);
        if let Some(h) = self
            .accept_task
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            h.abort();
        }
        let mut map = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        for (_, h) in map.drain() {
            h.abort();
        }
    }
}

impl Drop for ProxyListener {
    fn drop(&mut self) {
        self.close();
    }
}

fn unmap_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V4(v4) => IpAddr::V4(v4),
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(IpAddr::V6(v6), IpAddr::V4),
    }
}

async fn wait_closed(rx: &mut watch::Receiver<bool>) {
    if *rx.borrow() {
        return;
    }
    while rx.changed().await.is_ok() {
        if *rx.borrow() {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use tokio::io::AsyncWriteExt;

    use super::*;

    #[tokio::test]
    async fn pending_map_never_leaks_across_fast_and_aborted_headers() {
        let raw = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy =
            ProxyListener::with_timeout(raw, &["127.0.0.1".to_owned()], Duration::from_secs(5))
                .unwrap();
        let addr = proxy.local_addr();

        // Burst of immediate valid headers + immediate EOFs (fast tasks that
        // previously raced remove() ahead of insert()).
        let mut clients = Vec::new();
        for i in 0..32u16 {
            let mut c = TcpStream::connect(addr).await.unwrap();
            if i % 2 == 0 {
                let hdr = format!("PROXY TCP4 192.0.2.10 127.0.0.1 {} 12341\r\n", 40000 + i);
                c.write_all(hdr.as_bytes()).await.unwrap();
                clients.push(c);
            } else {
                // Immediate close -> parse fails almost instantaneously.
                drop(c);
            }
        }
        for _ in 0..16 {
            let _ = tokio::time::timeout(Duration::from_secs(1), proxy.accept())
                .await
                .unwrap()
                .unwrap();
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            proxy.pending.lock().unwrap().is_empty(),
            "fast proxy tasks leaked entries in pending map"
        );

        // Slow connection aborted via close() must also leave pending empty.
        let mut slow = TcpStream::connect(addr).await.unwrap();
        slow.write_all(b"PRO").await.unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
        proxy.close();
        assert!(proxy.pending.lock().unwrap().is_empty());
        drop(clients);
    }
}
