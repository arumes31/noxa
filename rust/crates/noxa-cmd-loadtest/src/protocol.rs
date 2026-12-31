//! Async framed control-channel helpers, server-error classification,
//! early WebRTC answer/offer reading, and RTP identifier generation.

use std::fmt;
use std::io::{self, Read};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll};
use std::time::Duration;

use noxa_netproto::{
    Error as WireError, Frame, IceCandidate, MAX_FRAME_SIZE, MAX_PAYLOAD_SIZE, MSG_ERROR,
    MSG_ICE_CANDIDATE, MSG_PING, MSG_PONG, MSG_WEBRTC_ANSWER, MSG_WEBRTC_OFFER, MessageType, Pong,
    WebRTCAnswer, WireEncode, decode, encode,
};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::sync::{Mutex, watch};

/// Upper bound on a single control-channel frame write before treating the
/// connection as stalled.
pub const CONTROL_WRITE_TIMEOUT: Duration = Duration::from_secs(5);

/// Upper bound on graceful TCP/TLS write-half shutdown.
pub const CONTROL_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(1);

/// Typed protocol errors used to classify authentication failures safely
/// without leaking credentials, peer messages, or decoded payloads.
#[derive(Debug)]
pub enum ProtocolError {
    ServerReply { code: u16 },
    MalformedServerReply,
    AuthorizationModelMismatch,
    ControlRejected,
    Timeout,
    Message(String),
    Io(io::Error),
}

impl ProtocolError {
    #[must_use]
    pub fn is_timeout(&self) -> bool {
        match self {
            Self::Timeout => true,
            Self::Io(e) => e.kind() == io::ErrorKind::TimedOut,
            _ => false,
        }
    }
}

impl fmt::Display for ProtocolError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ServerReply { code } => write!(f, "server rejected request (code={code})"),
            Self::MalformedServerReply => f.write_str("malformed server error frame"),
            Self::AuthorizationModelMismatch => f.write_str(
                "authorization model mismatch; select the server model with -authorization-model",
            ),
            Self::ControlRejected => f.write_str("server rejected control operation"),
            Self::Timeout => f.write_str("i/o timeout"),
            Self::Message(msg) => f.write_str(msg),
            Self::Io(err) => err.fmt(f),
        }
    }
}

impl std::error::Error for ProtocolError {}

impl From<io::Error> for ProtocolError {
    fn from(err: io::Error) -> Self {
        if err.kind() == io::ErrorKind::TimedOut {
            Self::Timeout
        } else {
            Self::Io(err)
        }
    }
}

struct PoisonGuard<'a> {
    poisoned: &'a AtomicBool,
    armed: bool,
}

impl Drop for PoisonGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.poisoned.store(true, Ordering::Release);
        }
    }
}

fn poisoned_writer_error() -> ProtocolError {
    ProtocolError::Io(io::Error::new(
        io::ErrorKind::BrokenPipe,
        "control writer closed after interrupted write",
    ))
}

/// Serialized async control-channel writer shared between the signaling reader
/// and periodic traffic writer so header and payload bytes never interleave.
/// Any failed, timed-out, or cancelled mid-frame write poisons all clones so
/// subsequent writes cannot corrupt framing.
pub struct ControlWriter<W> {
    inner: Arc<Mutex<W>>,
    poisoned: Arc<AtomicBool>,
    write_timeout: Duration,
    cancel_rx: Option<watch::Receiver<bool>>,
}

impl<W> Clone for ControlWriter<W> {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
            poisoned: Arc::clone(&self.poisoned),
            write_timeout: self.write_timeout,
            cancel_rx: self.cancel_rx.clone(),
        }
    }
}

impl<W: AsyncWrite + Unpin> ControlWriter<W> {
    pub fn new(writer: W) -> Self {
        Self {
            inner: Arc::new(Mutex::new(writer)),
            poisoned: Arc::new(AtomicBool::new(false)),
            write_timeout: CONTROL_WRITE_TIMEOUT,
            cancel_rx: None,
        }
    }

    /// Constructs a [`ControlWriter`] whose writes also abort promptly when
    /// `cancel_rx` signals `true` (e.g. when `-duration` expires).
    pub fn with_cancel(writer: W, cancel_rx: watch::Receiver<bool>) -> Self {
        Self {
            inner: Arc::new(Mutex::new(writer)),
            poisoned: Arc::new(AtomicBool::new(false)),
            write_timeout: CONTROL_WRITE_TIMEOUT,
            cancel_rx: Some(cancel_rx),
        }
    }

    /// Overrides the per-frame write timeout (primarily for tests).
    #[must_use]
    pub fn with_write_timeout(mut self, timeout: Duration) -> Self {
        self.write_timeout = timeout;
        self
    }

    pub async fn write_frame(&self, frame: &Frame) -> Result<(), ProtocolError> {
        if frame.payload.len() > MAX_PAYLOAD_SIZE {
            return Err(ProtocolError::Message("netproto: frame too large".into()));
        }
        if self.poisoned.load(Ordering::Acquire) {
            return Err(poisoned_writer_error());
        }
        let write_op = async {
            let mut w = self.inner.lock().await;
            if self.poisoned.load(Ordering::Acquire) {
                return Err(poisoned_writer_error());
            }
            let mut guard = PoisonGuard {
                poisoned: &self.poisoned,
                armed: true,
            };
            let res = write_frame_async(&mut *w, frame).await;
            if res.is_ok() {
                guard.armed = false;
            }
            res
        };
        let timed = tokio::time::timeout(self.write_timeout, write_op);
        if let Some(mut cancel_rx) = self.cancel_rx.clone() {
            if *cancel_rx.borrow() {
                return Err(ProtocolError::Timeout);
            }
            tokio::select! {
                res = timed => res.map_err(|_| ProtocolError::Timeout)?,
                _ = cancel_rx.changed() => Err(ProtocolError::Timeout),
            }
        } else {
            timed.await.map_err(|_| ProtocolError::Timeout)?
        }
    }

    pub async fn write_msg<T: WireEncode>(
        &self,
        mt: MessageType,
        msg: &T,
    ) -> Result<(), ProtocolError> {
        let frame = encode(mt, msg).map_err(|e| ProtocolError::Message(e.to_string()))?;
        self.write_frame(&frame).await
    }

    pub async fn shutdown(&self) {
        let _ = tokio::time::timeout(CONTROL_SHUTDOWN_TIMEOUT, async {
            let mut w = self.inner.lock().await;
            let _ = w.shutdown().await;
        })
        .await;
    }
}

/// Cancel-safe buffered async reader for length-prefixed `noxa-netproto`
/// frames. Partially received bytes remain buffered across cancelled/timed-out
/// reads so subsequent reads never lose frame alignment.
pub struct FrameReader<R> {
    inner: R,
    buf: Vec<u8>,
}

impl<R: AsyncRead + Unpin> FrameReader<R> {
    pub fn new(inner: R) -> Self {
        Self {
            inner,
            buf: Vec::new(),
        }
    }

    /// Reads one complete length-prefixed frame without losing buffered bytes
    /// if the returned future is dropped on timeout or cancellation.
    pub async fn read_frame(&mut self) -> Result<Frame, ProtocolError> {
        loop {
            let want = if self.buf.len() >= 4 {
                let length =
                    u32::from_be_bytes([self.buf[0], self.buf[1], self.buf[2], self.buf[3]]);
                if length < 2 {
                    return Err(ProtocolError::Message(format!(
                        "netproto: invalid frame length {length} (must be >= 2)"
                    )));
                }
                if length > MAX_FRAME_SIZE {
                    return Err(ProtocolError::Message("netproto: frame too large".into()));
                }
                let total = 4 + length as usize;
                if self.buf.len() >= total {
                    let msg_type = u16::from_be_bytes([self.buf[4], self.buf[5]]);
                    let payload = self.buf[6..total].to_vec();
                    self.buf.drain(..total);
                    return Ok(Frame::new(msg_type, payload));
                }
                (total - self.buf.len()).min(4096)
            } else {
                4096
            };
            let mut tmp = [0u8; 4096];
            let n = self.inner.read(&mut tmp[..want]).await?;
            if n == 0 {
                return Err(ProtocolError::Io(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "unexpected EOF while reading frame",
                )));
            }
            self.buf.extend_from_slice(&tmp[..n]);
        }
    }
}

impl<R: AsyncRead + Unpin> AsyncRead for FrameReader<R> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if !self.buf.is_empty() {
            let n = self.buf.len().min(buf.remaining());
            buf.put_slice(&self.buf[..n]);
            self.buf.drain(..n);
            return Poll::Ready(Ok(()));
        }
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

/// Reads one length-prefixed `noxa-netproto` frame asynchronously.
pub async fn read_frame_async<R: AsyncRead + Unpin>(r: &mut R) -> Result<Frame, ProtocolError> {
    let mut header = [0u8; 4];
    r.read_exact(&mut header).await?;
    let length = u32::from_be_bytes(header);
    if length < 2 {
        return Err(ProtocolError::Message(format!(
            "netproto: invalid frame length {length} (must be >= 2)"
        )));
    }
    if length > MAX_FRAME_SIZE {
        return Err(ProtocolError::Message("netproto: frame too large".into()));
    }
    let n = length as usize;
    let mut body = vec![0u8; n];
    r.read_exact(&mut body).await?;
    let msg_type = u16::from_be_bytes([body[0], body[1]]);
    body.copy_within(2.., 0);
    body.truncate(n - 2);
    Ok(Frame::new(msg_type, body))
}

/// Writes one length-prefixed `noxa-netproto` frame asynchronously.
pub async fn write_frame_async<W: AsyncWrite + Unpin>(
    w: &mut W,
    frame: &Frame,
) -> Result<(), ProtocolError> {
    if frame.payload.len() > MAX_PAYLOAD_SIZE {
        return Err(ProtocolError::Message("netproto: frame too large".into()));
    }
    let total = (2 + frame.payload.len()) as u32;
    let mut header = [0u8; 6];
    header[..4].copy_from_slice(&total.to_be_bytes());
    header[4..6].copy_from_slice(&frame.msg_type.to_be_bytes());
    w.write_all(&header).await?;
    if !frame.payload.is_empty() {
        w.write_all(&frame.payload).await?;
    }
    w.flush().await?;
    Ok(())
}

/// Reads big-endian `(sequence, timestamp, ssrc)` from 10 random bytes.
pub fn read_rtp_identifiers(mut source: impl Read) -> io::Result<(u16, u32, u32)> {
    let mut seed = [0u8; 10];
    source.read_exact(&mut seed)?;
    Ok((
        u16::from_be_bytes([seed[0], seed[1]]),
        u32::from_be_bytes([seed[2], seed[3], seed[4], seed[5]]),
        u32::from_be_bytes([seed[6], seed[7], seed[8], seed[9]]),
    ))
}

/// Reads frames until `mt` arrives, a server `MsgError` rejects the request,
/// or `timeout` expires. Requesting `MSG_ERROR` explicitly returns its raw frame.
pub async fn read_of_type<R, F>(
    reader: &mut R,
    mt: MessageType,
    timeout: Duration,
    mut observe: F,
) -> Result<Frame, ProtocolError>
where
    R: AsyncRead + Unpin,
    F: FnMut(&Frame) -> Result<(), ProtocolError>,
{
    tokio::time::timeout(timeout, async {
        loop {
            let frame = read_frame_async(reader).await?;
            observe(&frame)?;
            let got = MessageType(frame.msg_type);
            if got == mt {
                return Ok(frame);
            }
            if got == MSG_ERROR {
                let reply: WireError =
                    decode(Some(&frame)).map_err(|_| ProtocolError::MalformedServerReply)?;
                return Err(ProtocolError::ServerReply { code: reply.code });
            }
        }
    })
    .await
    .map_err(|_| ProtocolError::Timeout)?
}

/// Reads frames until the initial `MsgWebRTCAnswer` arrives, collecting early
/// ICE candidates and at most one early server renegotiation offer.
pub async fn read_webrtc_answer<R, W, F>(
    reader: &mut R,
    writer: &ControlWriter<W>,
    timeout: Duration,
    mut observe: F,
) -> Result<(WebRTCAnswer, Vec<IceCandidate>, Option<Frame>), ProtocolError>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
    F: FnMut(&Frame) -> Result<(), ProtocolError>,
{
    tokio::time::timeout(timeout, async {
        let mut candidates = Vec::new();
        let mut early_offer: Option<Frame> = None;
        loop {
            let frame = read_frame_async(reader).await?;
            observe(&frame)?;
            match MessageType(frame.msg_type) {
                MSG_ERROR => {
                    let reply: WireError =
                        decode(Some(&frame)).map_err(|_| ProtocolError::MalformedServerReply)?;
                    return Err(ProtocolError::ServerReply { code: reply.code });
                }
                MSG_WEBRTC_OFFER => {
                    // A peer can have only one unanswered local offer. Bound buffering
                    // even if a broken server sends repeated offers without an answer.
                    if early_offer.is_some() {
                        return Err(ProtocolError::Message(
                            "multiple WebRTC offers before the initial answer".to_owned(),
                        ));
                    }
                    early_offer = Some(frame);
                }
                MSG_ICE_CANDIDATE => {
                    if let Ok(candidate) = decode::<IceCandidate>(Some(&frame)) {
                        if candidates.len() >= noxa_webrtc::MAX_REMOTE_ICE_CANDIDATES {
                            return Err(ProtocolError::Message(
                                "too many remote ICE candidates before the initial answer"
                                    .to_owned(),
                            ));
                        }
                        candidates.push(candidate);
                    }
                }
                MSG_WEBRTC_ANSWER => {
                    let answer: WebRTCAnswer =
                        decode(Some(&frame)).map_err(|e| ProtocolError::Message(e.to_string()))?;
                    return Ok((answer, candidates, early_offer));
                }
                MSG_PING => {
                    writer.write_msg(MSG_PONG, &Pong).await?;
                }
                _ => {}
            }
        }
    })
    .await
    .map_err(|_| ProtocolError::Timeout)?
}
