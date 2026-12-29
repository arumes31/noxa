//! Minimal RFC 6455 WebSocket server framing over a hyper upgraded stream
//! (binary byte-stream adapter matching `golang.org/x/net/websocket.Conn` with
//! `BinaryFrame`, zero `unsafe`, zero extra external crates).

use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use aws_lc_rs::digest::{SHA1_FOR_LEGACY_USE_ONLY, digest};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadHalf, WriteHalf};
use tokio::sync::Mutex as AsyncMutex;

const WS_GUID: &[u8] = b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11";

/// RFC 6455 §5.5 maximum control frame payload length.
const MAX_CONTROL_PAYLOAD: usize = 125;

/// Cap consecutive non-payload (control or empty data) frames to prevent a peer
/// from spinning the reader task indefinitely.
const MAX_CONSECUTIVE_CONTROL_OR_EMPTY_FRAMES: usize = 32;

/// Incremental read chunk size so a frame header declaring a large payload
/// cannot pin 1 MiB of memory before payload bytes actually arrive.
const READ_CHUNK_SIZE: usize = 8192;

/// Upper bound on reflecting Pong/Close control frames back to a stalled peer.
const CONTROL_WRITE_TIMEOUT: Duration = Duration::from_secs(10);

/// Minimum spacing between client `Ping` frames treated as idle keepalives
/// rather than a rapid non-data frame flood.
const KEEPALIVE_PING_MIN_INTERVAL: Duration = Duration::from_secs(1);

/// Computes RFC 6455 `Sec-WebSocket-Accept` from `Sec-WebSocket-Key`.
#[must_use]
pub fn accept_key(client_key: &str) -> String {
    let mut input = Vec::with_capacity(client_key.len() + WS_GUID.len());
    input.extend_from_slice(client_key.trim().as_bytes());
    input.extend_from_slice(WS_GUID);
    let sum = digest(&SHA1_FOR_LEGACY_USE_ONLY, &input);
    STANDARD.encode(sum.as_ref())
}

/// Server-side WebSocket connection carrying binary frames as a continuous byte
/// stream, reporting the real client address and allowed handshake Origin.
pub struct WsConn {
    stream: Box<dyn AsyncStream>,
    remote: SocketAddr,
    origin: String,
    max_payload_bytes: usize,
    read_buf: Vec<u8>,
    read_pos: usize,
    in_fragment: bool,
    eof: bool,
    #[cfg(test)]
    now: Box<dyn Fn() -> Instant + Send>,
}

trait AsyncStream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> AsyncStream for T {}

impl WsConn {
    pub fn new<S>(stream: S, remote: SocketAddr, origin: String, max_payload_bytes: usize) -> Self
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        Self {
            stream: Box::new(stream),
            remote,
            origin,
            max_payload_bytes,
            read_buf: Vec::new(),
            read_pos: 0,
            in_fragment: false,
            eof: false,
            #[cfg(test)]
            now: Box::new(Instant::now),
        }
    }

    fn current_instant(&self) -> Instant {
        #[cfg(test)]
        {
            (self.now)()
        }
        #[cfg(not(test))]
        {
            Instant::now()
        }
    }

    #[must_use]
    pub fn remote_addr(&self) -> SocketAddr {
        self.remote
    }

    /// Marks the session as a mobile web app connection.
    #[must_use]
    pub fn web_transport(&self) -> bool {
        true
    }

    /// The allowed `Origin` of the handshake.
    #[must_use]
    pub fn web_origin(&self) -> &str {
        &self.origin
    }

    /// Reads the next payload chunk into `buf` (returns `0` on clean Close/EOF).
    pub async fn read_bytes(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        while self.read_pos >= self.read_buf.len() {
            if self.eof {
                return Ok(0);
            }
            if !self.read_next_data_frame().await? {
                self.eof = true;
                return Ok(0);
            }
        }
        let avail = self.read_buf.len() - self.read_pos;
        let n = avail.min(buf.len());
        buf[..n].copy_from_slice(&self.read_buf[self.read_pos..self.read_pos + n]);
        self.read_pos += n;
        if self.read_pos == self.read_buf.len() {
            self.read_buf.clear();
            self.read_pos = 0;
        }
        Ok(n)
    }

    /// Writes `data` as a single unmasked RFC 6455 Binary frame.
    pub async fn write_bytes(&mut self, data: &[u8]) -> io::Result<()> {
        write_frame_raw(&mut self.stream, 0x82, data, None).await
    }

    /// Sends a Close frame and shuts down the underlying stream.
    pub async fn close(&mut self) -> io::Result<()> {
        let _ = tokio::time::timeout(
            CONTROL_WRITE_TIMEOUT,
            write_frame_raw(&mut self.stream, 0x88, &[], None),
        )
        .await;
        let _ = tokio::time::timeout(CONTROL_WRITE_TIMEOUT, self.stream.shutdown()).await;
        Ok(())
    }

    /// Splits the connection into an independent [`WsReader`] and cloneable
    /// [`WsWriter`] so inbound frame decoding is never cancelled by concurrent
    /// outbound writes and full-duplex backpressure cannot deadlock.
    #[must_use]
    pub fn split(self) -> (WsReader, WsWriter) {
        let (reader, writer) = tokio::io::split(self.stream);
        let shared_writer = Arc::new(AsyncMutex::new(writer));
        let ws_reader = WsReader {
            reader,
            writer: Arc::clone(&shared_writer),
            max_payload_bytes: self.max_payload_bytes,
            read_buf: self.read_buf,
            read_pos: self.read_pos,
            in_fragment: self.in_fragment,
            eof: self.eof,
            #[cfg(test)]
            now: self.now,
        };
        let ws_writer = WsWriter {
            writer: shared_writer,
        };
        (ws_reader, ws_writer)
    }

    async fn read_next_data_frame(&mut self) -> io::Result<bool> {
        let mut non_data_frames = 0usize;
        let mut last_ping: Option<Instant> = None;
        loop {
            let Some((fin, opcode, payload)) =
                read_frame_raw(&mut self.stream, true, self.max_payload_bytes).await?
            else {
                return Ok(false);
            };
            match opcode {
                // Continuation (RFC 6455 §5.4)
                0x0 => {
                    if !self.in_fragment {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "unsolicited WebSocket continuation frame",
                        ));
                    }
                    if fin {
                        self.in_fragment = false;
                    }
                    if payload.is_empty() {
                        non_data_frames += 1;
                        if non_data_frames > MAX_CONSECUTIVE_CONTROL_OR_EMPTY_FRAMES {
                            return Err(io::Error::new(
                                io::ErrorKind::InvalidData,
                                "too many consecutive empty or control WebSocket frames",
                            ));
                        }
                        continue;
                    }
                    self.read_buf = payload;
                    self.read_pos = 0;
                    return Ok(true);
                }
                // Text / Binary (RFC 6455 §5.4)
                0x1 | 0x2 => {
                    if self.in_fragment {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "interleaved WebSocket data frame during fragmentation",
                        ));
                    }
                    if !fin {
                        self.in_fragment = true;
                    }
                    if payload.is_empty() {
                        non_data_frames += 1;
                        if non_data_frames > MAX_CONSECUTIVE_CONTROL_OR_EMPTY_FRAMES {
                            return Err(io::Error::new(
                                io::ErrorKind::InvalidData,
                                "too many consecutive empty or control WebSocket frames",
                            ));
                        }
                        continue;
                    }
                    self.read_buf = payload;
                    self.read_pos = 0;
                    return Ok(true);
                }
                // Close
                0x8 => {
                    let _ = tokio::time::timeout(
                        CONTROL_WRITE_TIMEOUT,
                        write_frame_raw(&mut self.stream, 0x88, &[], None),
                    )
                    .await;
                    return Ok(false);
                }
                // Ping -> Pong (payload already bounded to <= 125 bytes by read_frame_raw)
                0x9 => {
                    let now = self.current_instant();
                    let spaced_keepalive = last_ping.is_some_and(|prev| {
                        now.saturating_duration_since(prev) >= KEEPALIVE_PING_MIN_INTERVAL
                    });
                    last_ping = Some(now);
                    if !spaced_keepalive {
                        non_data_frames += 1;
                        if non_data_frames > MAX_CONSECUTIVE_CONTROL_OR_EMPTY_FRAMES {
                            return Err(io::Error::new(
                                io::ErrorKind::InvalidData,
                                "too many consecutive empty or control WebSocket frames",
                            ));
                        }
                    }
                    tokio::time::timeout(
                        CONTROL_WRITE_TIMEOUT,
                        write_frame_raw(&mut self.stream, 0x8A, &payload, None),
                    )
                    .await
                    .map_err(|_| {
                        io::Error::new(io::ErrorKind::TimedOut, "WebSocket pong write timeout")
                    })??;
                }
                // Pong -> ignore
                0xA => {
                    non_data_frames += 1;
                    if non_data_frames > MAX_CONSECUTIVE_CONTROL_OR_EMPTY_FRAMES {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "too many consecutive empty or control WebSocket frames",
                        ));
                    }
                }
                other => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("unsupported WebSocket opcode {other:#x}"),
                    ));
                }
            }
        }
    }
}

/// Read half returned by [`WsConn::split`]. Shares the underlying write half
/// under an async mutex solely to reflect RFC 6455 Pong and Close control
/// frames without interleaving with concurrent [`WsWriter`] binary frames.
pub struct WsReader {
    reader: ReadHalf<Box<dyn AsyncStream>>,
    writer: Arc<AsyncMutex<WriteHalf<Box<dyn AsyncStream>>>>,
    max_payload_bytes: usize,
    read_buf: Vec<u8>,
    read_pos: usize,
    in_fragment: bool,
    eof: bool,
    #[cfg(test)]
    now: Box<dyn Fn() -> Instant + Send>,
}

/// Cloneable write half returned by [`WsConn::split`].
#[derive(Clone)]
pub struct WsWriter {
    writer: Arc<AsyncMutex<WriteHalf<Box<dyn AsyncStream>>>>,
}

impl WsWriter {
    /// Writes `data` as a single unmasked RFC 6455 Binary frame.
    pub async fn write_bytes(&self, data: &[u8]) -> io::Result<()> {
        let mut w = self.writer.lock().await;
        write_frame_raw(&mut *w, 0x82, data, None).await
    }

    /// Sends a Close frame and shuts down the underlying stream within
    /// `CONTROL_WRITE_TIMEOUT`.
    pub async fn close(&self) -> io::Result<()> {
        let _ = tokio::time::timeout(CONTROL_WRITE_TIMEOUT, async {
            let mut w = self.writer.lock().await;
            let _ = write_frame_raw(&mut *w, 0x88, &[], None).await;
            let _ = w.shutdown().await;
        })
        .await;
        Ok(())
    }
}

impl WsReader {
    fn current_instant(&self) -> Instant {
        #[cfg(test)]
        {
            (self.now)()
        }
        #[cfg(not(test))]
        {
            Instant::now()
        }
    }

    /// Reads the next payload chunk into `buf` (returns `0` on clean Close/EOF).
    pub async fn read_bytes(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        while self.read_pos >= self.read_buf.len() {
            if self.eof {
                return Ok(0);
            }
            if !self.read_next_data_frame().await? {
                self.eof = true;
                return Ok(0);
            }
        }
        let avail = self.read_buf.len() - self.read_pos;
        let n = avail.min(buf.len());
        buf[..n].copy_from_slice(&self.read_buf[self.read_pos..self.read_pos + n]);
        self.read_pos += n;
        if self.read_pos == self.read_buf.len() {
            self.read_buf.clear();
            self.read_pos = 0;
        }
        Ok(n)
    }

    async fn read_next_data_frame(&mut self) -> io::Result<bool> {
        let mut non_data_frames = 0usize;
        let mut last_ping: Option<Instant> = None;
        loop {
            let Some((fin, opcode, payload)) =
                read_frame_raw(&mut self.reader, true, self.max_payload_bytes).await?
            else {
                return Ok(false);
            };
            match opcode {
                // Continuation (RFC 6455 §5.4)
                0x0 => {
                    if !self.in_fragment {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "unsolicited WebSocket continuation frame",
                        ));
                    }
                    if fin {
                        self.in_fragment = false;
                    }
                    if payload.is_empty() {
                        non_data_frames += 1;
                        if non_data_frames > MAX_CONSECUTIVE_CONTROL_OR_EMPTY_FRAMES {
                            return Err(io::Error::new(
                                io::ErrorKind::InvalidData,
                                "too many consecutive empty or control WebSocket frames",
                            ));
                        }
                        continue;
                    }
                    self.read_buf = payload;
                    self.read_pos = 0;
                    return Ok(true);
                }
                // Text / Binary (RFC 6455 §5.4)
                0x1 | 0x2 => {
                    if self.in_fragment {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "interleaved WebSocket data frame during fragmentation",
                        ));
                    }
                    if !fin {
                        self.in_fragment = true;
                    }
                    if payload.is_empty() {
                        non_data_frames += 1;
                        if non_data_frames > MAX_CONSECUTIVE_CONTROL_OR_EMPTY_FRAMES {
                            return Err(io::Error::new(
                                io::ErrorKind::InvalidData,
                                "too many consecutive empty or control WebSocket frames",
                            ));
                        }
                        continue;
                    }
                    self.read_buf = payload;
                    self.read_pos = 0;
                    return Ok(true);
                }
                // Close
                0x8 => {
                    let _ = tokio::time::timeout(CONTROL_WRITE_TIMEOUT, async {
                        let mut w = self.writer.lock().await;
                        let _ = write_frame_raw(&mut *w, 0x88, &[], None).await;
                    })
                    .await;
                    return Ok(false);
                }
                // Ping -> Pong (payload already bounded to <= 125 bytes by read_frame_raw)
                0x9 => {
                    let now = self.current_instant();
                    let spaced_keepalive = last_ping.is_some_and(|prev| {
                        now.saturating_duration_since(prev) >= KEEPALIVE_PING_MIN_INTERVAL
                    });
                    last_ping = Some(now);
                    if !spaced_keepalive {
                        non_data_frames += 1;
                        if non_data_frames > MAX_CONSECUTIVE_CONTROL_OR_EMPTY_FRAMES {
                            return Err(io::Error::new(
                                io::ErrorKind::InvalidData,
                                "too many consecutive empty or control WebSocket frames",
                            ));
                        }
                    }
                    tokio::time::timeout(CONTROL_WRITE_TIMEOUT, async {
                        let mut w = self.writer.lock().await;
                        write_frame_raw(&mut *w, 0x8A, &payload, None).await
                    })
                    .await
                    .map_err(|_| {
                        io::Error::new(io::ErrorKind::TimedOut, "WebSocket pong write timeout")
                    })??;
                }
                // Pong -> ignore
                0xA => {
                    non_data_frames += 1;
                    if non_data_frames > MAX_CONSECUTIVE_CONTROL_OR_EMPTY_FRAMES {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "too many consecutive empty or control WebSocket frames",
                        ));
                    }
                }
                other => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("unsupported WebSocket opcode {other:#x}"),
                    ));
                }
            }
        }
    }
}

pub(crate) async fn read_frame_raw<R: AsyncRead + Unpin>(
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
    let rsv = head[0] & 0x70;
    if rsv != 0 {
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
    if opcode == 0x8 && payload_len == 1 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid 1-byte WebSocket close frame",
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

    // Read payload incrementally so a peer declaring a 1 MiB frame header and
    // stalling cannot pin 1 MiB of memory before sending payload bytes.
    let mut payload = Vec::with_capacity(payload_len.min(READ_CHUNK_SIZE));
    let mut remaining = payload_len;
    let mut chunk = [0u8; READ_CHUNK_SIZE];
    let mut offset = 0usize;
    while remaining > 0 {
        let want = remaining.min(chunk.len());
        r.read_exact(&mut chunk[..want]).await?;
        if let Some(m) = mask {
            for (i, byte) in chunk[..want].iter_mut().enumerate() {
                *byte ^= m[(offset + i) & 3];
            }
        }
        payload.extend_from_slice(&chunk[..want]);
        offset += want;
        remaining -= want;
    }
    Ok(Some((fin, opcode, payload)))
}

pub(crate) async fn write_frame_raw<W: AsyncWrite + Unpin>(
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
        for (i, byte) in masked.iter_mut().enumerate() {
            *byte ^= m[i & 3];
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
    use std::net::{IpAddr, Ipv4Addr};

    use super::*;

    fn test_addr() -> SocketAddr {
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 1234)
    }

    #[tokio::test]
    async fn rejects_oversized_ping_control_frame() {
        let (mut client, server) = tokio::io::duplex(4096);
        let mut conn = WsConn::new(server, test_addr(), String::new(), 1 << 20);
        write_frame_raw(&mut client, 0x89, &[b'a'; 126], Some([1, 2, 3, 4]))
            .await
            .unwrap();
        let mut buf = [0u8; 64];
        let err = conn.read_bytes(&mut buf).await.unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[tokio::test]
    async fn rejects_nonzero_rsv_bits() {
        for rsv in [0x40u8, 0x20, 0x10] {
            let (mut client, server) = tokio::io::duplex(1024);
            let mut conn = WsConn::new(server, test_addr(), String::new(), 1024);
            write_frame_raw(&mut client, 0x82 | rsv, b"hi", Some([1, 2, 3, 4]))
                .await
                .unwrap();
            let mut buf = [0u8; 16];
            let err = conn.read_bytes(&mut buf).await.unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        }
    }

    #[tokio::test]
    async fn rejects_fragmented_control_frame() {
        let (mut client, server) = tokio::io::duplex(1024);
        let mut conn = WsConn::new(server, test_addr(), String::new(), 1024);
        // FIN=0, opcode=0x9 (Ping)
        write_frame_raw(&mut client, 0x09, b"ping", Some([1, 2, 3, 4]))
            .await
            .unwrap();
        let mut buf = [0u8; 16];
        let err = conn.read_bytes(&mut buf).await.unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[tokio::test]
    async fn rejects_unsolicited_continuation_and_interleaved_data() {
        let (mut client, server) = tokio::io::duplex(1024);
        let mut conn = WsConn::new(server, test_addr(), String::new(), 1024);
        // Continuation without prior FIN=0 data frame
        write_frame_raw(&mut client, 0x80, b"bad", Some([1, 2, 3, 4]))
            .await
            .unwrap();
        let mut buf = [0u8; 16];
        let err = conn.read_bytes(&mut buf).await.unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);

        // Interleaved data frame during fragmentation
        let (mut client, server) = tokio::io::duplex(1024);
        let mut conn = WsConn::new(server, test_addr(), String::new(), 1024);
        write_frame_raw(&mut client, 0x02, b"part1", Some([1, 2, 3, 4]))
            .await
            .unwrap();
        write_frame_raw(&mut client, 0x82, b"interleaved", Some([1, 2, 3, 4]))
            .await
            .unwrap();
        let mut buf = [0u8; 16];
        let n = conn.read_bytes(&mut buf).await.unwrap();
        assert_eq!(&buf[..n], b"part1");
        let err = conn.read_bytes(&mut buf).await.unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[tokio::test]
    async fn allows_valid_fragmented_data_with_interleaved_ping() {
        let (mut client, server) = tokio::io::duplex(2048);
        let mut conn = WsConn::new(server, test_addr(), String::new(), 1024);
        write_frame_raw(&mut client, 0x02, b"hello ", Some([1, 2, 3, 4]))
            .await
            .unwrap();
        write_frame_raw(&mut client, 0x89, b"ok", Some([5, 6, 7, 8]))
            .await
            .unwrap();
        write_frame_raw(&mut client, 0x80, b"world", Some([9, 10, 11, 12]))
            .await
            .unwrap();

        let mut got = Vec::new();
        let mut buf = [0u8; 16];
        while got.len() < 11 {
            let n = conn.read_bytes(&mut buf).await.unwrap();
            assert!(n > 0);
            got.extend_from_slice(&buf[..n]);
        }
        assert_eq!(got, b"hello world");

        let (fin, opcode, pong) = read_frame_raw(&mut client, false, 1024)
            .await
            .unwrap()
            .unwrap();
        assert!(fin);
        assert_eq!(opcode, 0xA);
        assert_eq!(pong, b"ok");
    }

    #[tokio::test]
    async fn rejects_one_byte_close_and_unknown_opcodes() {
        let (mut client, server) = tokio::io::duplex(1024);
        let mut conn = WsConn::new(server, test_addr(), String::new(), 1024);
        write_frame_raw(&mut client, 0x88, &[0x03], Some([1, 2, 3, 4]))
            .await
            .unwrap();
        let mut buf = [0u8; 16];
        let err = conn.read_bytes(&mut buf).await.unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);

        let (mut client, server) = tokio::io::duplex(1024);
        let mut conn = WsConn::new(server, test_addr(), String::new(), 1024);
        write_frame_raw(&mut client, 0x83, b"reserved", Some([1, 2, 3, 4]))
            .await
            .unwrap();
        let err = conn.read_bytes(&mut buf).await.unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[tokio::test]
    async fn caps_consecutive_control_or_empty_frames() {
        let (mut client, server) = tokio::io::duplex(8192);
        let mut conn = WsConn::new(server, test_addr(), String::new(), 1024);
        for _ in 0..=MAX_CONSECUTIVE_CONTROL_OR_EMPTY_FRAMES {
            write_frame_raw(&mut client, 0x8A, b"", Some([1, 2, 3, 4]))
                .await
                .unwrap();
        }
        let mut buf = [0u8; 16];
        let err = conn.read_bytes(&mut buf).await.unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[tokio::test]
    async fn allows_spaced_keepalive_pings_on_idle_connection() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicU64, Ordering};

        let base = Instant::now();
        let elapsed_ms = Arc::new(AtomicU64::new(0));
        let clock_ms = Arc::clone(&elapsed_ms);

        let (mut client, server) = tokio::io::duplex(4096);
        let mut conn = WsConn::new(server, test_addr(), String::new(), 1024);
        conn.now = Box::new(move || base + Duration::from_millis(clock_ms.load(Ordering::Relaxed)));

        let reader = tokio::spawn(async move {
            let mut buf = [0u8; 32];
            let n = conn.read_bytes(&mut buf).await?;
            Ok::<Vec<u8>, io::Error>(buf[..n].to_vec())
        });

        let step_ms = KEEPALIVE_PING_MIN_INTERVAL.as_millis() as u64;
        for i in 0..(MAX_CONSECUTIVE_CONTROL_OR_EMPTY_FRAMES + 8) {
            if i > 0 {
                elapsed_ms.fetch_add(step_ms, Ordering::Relaxed);
            }
            let payload = format!("k{i}");
            write_frame_raw(&mut client, 0x89, payload.as_bytes(), Some([1, 2, 3, 4]))
                .await
                .unwrap();
            let (fin, opcode, pong) = read_frame_raw(&mut client, false, 1024)
                .await
                .unwrap()
                .unwrap();
            assert!(fin);
            assert_eq!(opcode, 0xA);
            assert_eq!(pong, payload.as_bytes());
        }

        write_frame_raw(&mut client, 0x82, b"still alive", Some([5, 6, 7, 8]))
            .await
            .unwrap();
        let data = reader.await.unwrap().unwrap();
        assert_eq!(data, b"still alive");
    }

    #[tokio::test]
    async fn caps_rapid_ping_flood() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicU64, Ordering};

        let base = Instant::now();
        let elapsed_ms = Arc::new(AtomicU64::new(0));
        let clock_ms = Arc::clone(&elapsed_ms);

        let (mut client, server) = tokio::io::duplex(8192);
        let mut conn = WsConn::new(server, test_addr(), String::new(), 1024);
        conn.now = Box::new(move || base + Duration::from_millis(clock_ms.load(Ordering::Relaxed)));

        let reader = tokio::spawn(async move {
            let mut buf = [0u8; 16];
            conn.read_bytes(&mut buf).await
        });

        for i in 0..=MAX_CONSECUTIVE_CONTROL_OR_EMPTY_FRAMES {
            // Advance by half the keepalive interval: still a rapid ping flood.
            elapsed_ms.fetch_add(500, Ordering::Relaxed);
            write_frame_raw(&mut client, 0x89, b"p", Some([1, 2, 3, 4]))
                .await
                .unwrap();
            if i < MAX_CONSECUTIVE_CONTROL_OR_EMPTY_FRAMES {
                let (fin, opcode, pong) = read_frame_raw(&mut client, false, 1024)
                    .await
                    .unwrap()
                    .unwrap();
                assert!(fin);
                assert_eq!(opcode, 0xA);
                assert_eq!(pong, b"p");
            }
        }

        let err = reader.await.unwrap().unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[tokio::test]
    async fn split_conn_full_duplex_and_ping_pong() {
        let (mut client, server) = tokio::io::duplex(4096);
        let conn = WsConn::new(server, test_addr(), "https://example.test".into(), 65536);
        let (mut ws_read, ws_write) = conn.split();

        let writer_task = tokio::spawn(async move {
            ws_write.write_bytes(b"server-hello").await.unwrap();
            ws_write
        });

        // Client sends a Ping followed by a Binary frame while server writes concurrently.
        write_frame_raw(&mut client, 0x89, b"ping!", Some([1, 2, 3, 4]))
            .await
            .unwrap();
        write_frame_raw(&mut client, 0x82, b"client-hello", Some([5, 6, 7, 8]))
            .await
            .unwrap();

        let mut buf = [0u8; 32];
        let n = ws_read.read_bytes(&mut buf).await.unwrap();
        assert_eq!(&buf[..n], b"client-hello");

        let ws_write = writer_task.await.unwrap();

        // Client receives both the server Binary frame and the Pong (order may interleave safely).
        let mut saw_binary = false;
        let mut saw_pong = false;
        for _ in 0..2 {
            let (fin, opcode, payload) = read_frame_raw(&mut client, false, 4096)
                .await
                .unwrap()
                .unwrap();
            assert!(fin);
            match opcode {
                0x2 => {
                    assert_eq!(payload, b"server-hello");
                    saw_binary = true;
                }
                0xA => {
                    assert_eq!(payload, b"ping!");
                    saw_pong = true;
                }
                other => panic!("unexpected opcode {other:#x}"),
            }
        }
        assert!(saw_binary && saw_pong);
        ws_write.close().await.unwrap();
    }
}
