//! Minimal RFC 6455 WebSocket server framing over a hyper upgraded stream
//! (binary byte-stream adapter matching `golang.org/x/net/websocket.Conn` with
//! `BinaryFrame`, zero `unsafe`, zero extra external crates).

use std::io;
use std::net::SocketAddr;

use aws_lc_rs::digest::{SHA1_FOR_LEGACY_USE_ONLY, digest};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

const WS_GUID: &[u8] = b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11";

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
    eof: bool,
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
            eof: false,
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
        let _ = write_frame_raw(&mut self.stream, 0x88, &[], None).await;
        self.stream.shutdown().await
    }

    async fn read_next_data_frame(&mut self) -> io::Result<bool> {
        loop {
            let Some((opcode, payload)) =
                read_frame_raw(&mut self.stream, true, self.max_payload_bytes).await?
            else {
                return Ok(false);
            };
            match opcode {
                // Continuation / Text / Binary
                0x0..=0x2 => {
                    if payload.is_empty() {
                        continue;
                    }
                    self.read_buf = payload;
                    self.read_pos = 0;
                    return Ok(true);
                }
                // Close
                0x8 => {
                    let _ = write_frame_raw(&mut self.stream, 0x88, &[], None).await;
                    return Ok(false);
                }
                // Ping -> Pong
                0x9 => {
                    write_frame_raw(&mut self.stream, 0x8A, &payload, None).await?;
                }
                // Pong -> ignore
                0xA => {}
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
) -> io::Result<Option<(u8, Vec<u8>)>> {
    let mut head = [0u8; 2];
    match r.read_exact(&mut head).await {
        Ok(_) => {}
        Err(err) if err.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(err) => return Err(err),
    }
    let opcode = head[0] & 0x0f;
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
            usize::try_from(raw)
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "frame too large"))?
        }
        _ => unreachable!(),
    };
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
    }
    if let Some(m) = mask {
        for (i, byte) in payload.iter_mut().enumerate() {
            *byte ^= m[i & 3];
        }
    }
    Ok(Some((opcode, payload)))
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
