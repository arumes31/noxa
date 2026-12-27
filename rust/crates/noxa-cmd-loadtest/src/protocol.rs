//! Async framed control-channel helpers, server-error classification,
//! early WebRTC answer/offer reading, and RTP identifier generation.

use std::fmt;
use std::io::{self, Read};
use std::sync::Arc;
use std::time::Duration;

use noxa_netproto::{
    Error as WireError, Frame, IceCandidate, MAX_FRAME_SIZE, MAX_PAYLOAD_SIZE, MSG_ERROR,
    MSG_ICE_CANDIDATE, MSG_PING, MSG_PONG, MSG_WEBRTC_ANSWER, MSG_WEBRTC_OFFER, MessageType, Pong,
    WebRTCAnswer, WireEncode, decode, encode,
};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::Mutex;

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

/// Serialized async control-channel writer shared between the signaling reader
/// and periodic traffic writer so header and payload bytes never interleave.
pub struct ControlWriter<W> {
    inner: Arc<Mutex<W>>,
}

impl<W> Clone for ControlWriter<W> {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
        }
    }
}

impl<W: AsyncWrite + Unpin> ControlWriter<W> {
    pub fn new(writer: W) -> Self {
        Self {
            inner: Arc::new(Mutex::new(writer)),
        }
    }

    pub async fn write_frame(&self, frame: &Frame) -> Result<(), ProtocolError> {
        let mut w = self.inner.lock().await;
        write_frame_async(&mut *w, frame).await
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
        let mut w = self.inner.lock().await;
        let _ = w.shutdown().await;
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
                    return Err(ProtocolError::Message(
                        "server rejected media setup".to_owned(),
                    ));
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
                        candidates.push(candidate);
                    }
                }
                MSG_WEBRTC_ANSWER => {
                    let answer: WebRTCAnswer =
                        decode(Some(&frame)).map_err(|e| ProtocolError::Message(e.to_string()))?;
                    return Ok((answer, candidates, early_offer));
                }
                MSG_PING => {
                    let _ = writer.write_msg(MSG_PONG, &Pong).await;
                }
                _ => {}
            }
        }
    })
    .await
    .map_err(|_| ProtocolError::Timeout)?
}
