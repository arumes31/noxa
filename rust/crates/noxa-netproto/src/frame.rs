//! Length-prefixed binary framing for the control channel
//! (port of `internal/netproto/frame.go` and `frame_pool.go`).

use std::fmt;
use std::io::{self, ErrorKind, Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};

use noxa_safecast::isize_to_u32;

/// Largest frame (type + payload) accepted on the control channel (1 MiB).
pub const MAX_FRAME_SIZE: u32 = 1 << 20;

/// Largest payload allowed (`MAX_FRAME_SIZE - 2`).
pub const MAX_PAYLOAD_SIZE: usize = (MAX_FRAME_SIZE as usize) - 2;

const FRAME_BUFFER_TIERS: [usize; 3] = [4 << 10, 64 << 10, MAX_FRAME_SIZE as usize];
const MAX_POOLED_PER_TIER: usize = 64;

static POISON_RELEASED_FRAMES: AtomicBool = AtomicBool::new(false);
static FRAME_BUFFER_POOLS: OnceLock<[Mutex<Vec<Vec<u8>>>; 3]> = OnceLock::new();

fn pools() -> &'static [Mutex<Vec<Vec<u8>>>; 3] {
    FRAME_BUFFER_POOLS.get_or_init(|| {
        [
            Mutex::new(Vec::new()),
            Mutex::new(Vec::new()),
            Mutex::new(Vec::new()),
        ]
    })
}

/// Enables or disables overwriting released pooled buffers with `0xA5` (tests only).
pub fn set_frame_poisoning(on: bool) {
    POISON_RELEASED_FRAMES.store(on, Ordering::SeqCst);
}

fn frame_buffer_tier(n: usize) -> Option<usize> {
    FRAME_BUFFER_TIERS.iter().position(|&size| n <= size)
}

/// Single control-channel frame.
#[derive(Debug)]
pub struct Frame {
    pub msg_type: u16,
    pub payload: Vec<u8>,
    pooled_tier: Option<usize>,
}

impl PartialEq for Frame {
    fn eq(&self, other: &Self) -> bool {
        self.msg_type == other.msg_type && self.payload == other.payload
    }
}

impl Eq for Frame {}

impl Clone for Frame {
    fn clone(&self) -> Self {
        Self {
            msg_type: self.msg_type,
            payload: self.payload.clone(),
            pooled_tier: None,
        }
    }
}

impl Frame {
    pub fn new(msg_type: u16, payload: Vec<u8>) -> Self {
        Self {
            msg_type,
            payload,
            pooled_tier: None,
        }
    }

    /// Returns a pooled frame's buffer to its tier pool and clears `payload`.
    /// No-op for non-pooled frames and repeat calls.
    pub fn release(&mut self) {
        let Some(tier) = self.pooled_tier.take() else {
            return;
        };
        let mut buf = std::mem::take(&mut self.payload);
        if POISON_RELEASED_FRAMES.load(Ordering::SeqCst) {
            buf.fill(0xA5);
        }
        if buf.capacity() == FRAME_BUFFER_TIERS[tier]
            && let Ok(mut pool) = pools()[tier].lock()
            && pool.len() < MAX_POOLED_PER_TIER
        {
            pool.push(buf);
        }
    }
}

/// Errors returned while reading or writing a control-channel frame.
#[derive(Debug)]
pub enum FrameError {
    /// Peer announced a frame larger than `MAX_FRAME_SIZE` or the caller limit,
    /// or caller attempted to write a payload exceeding `MAX_PAYLOAD_SIZE`.
    TooLarge,
    /// Peer announced a frame shorter than the 2-byte type header.
    InvalidLength(u32),
    /// Clean EOF before any bytes of the length prefix or body were read.
    Eof { stage: &'static str },
    /// Partial read ended in EOF before completing the length prefix or body.
    UnexpectedEof { stage: &'static str },
    /// Underlying connection was closed locally (`net.ErrClosed`).
    Closed { stage: &'static str },
    /// Underlying I/O error during framing.
    Io {
        stage: &'static str,
        source: io::Error,
    },
}

impl fmt::Display for FrameError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooLarge => f.write_str("netproto: frame too large"),
            Self::InvalidLength(len) => {
                write!(f, "netproto: invalid frame length {len} (must be >= 2)")
            }
            Self::Eof { stage } => write!(f, "netproto: {stage}: EOF"),
            Self::UnexpectedEof { stage } => write!(f, "netproto: {stage}: unexpected EOF"),
            Self::Closed { stage } => {
                write!(f, "netproto: {stage}: use of closed network connection")
            }
            Self::Io { stage, source } => write!(f, "netproto: {stage}: {source}"),
        }
    }
}

impl std::error::Error for FrameError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            _ => None,
        }
    }
}

/// Matches Go's `io.ReadFull`: distinguishes 0 bytes (`EOF`) from partial (`unexpected EOF`).
fn read_full<R: Read>(
    r: &mut R,
    mut buf: &mut [u8],
    stage: &'static str,
) -> Result<(), FrameError> {
    let mut read_any = false;
    while !buf.is_empty() {
        match r.read(buf) {
            Ok(0) => {
                return Err(if read_any {
                    FrameError::UnexpectedEof { stage }
                } else {
                    FrameError::Eof { stage }
                });
            }
            Ok(n) => {
                read_any = true;
                buf = &mut buf[n..];
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) if e.kind() == ErrorKind::UnexpectedEof => {
                return Err(FrameError::UnexpectedEof { stage });
            }
            Err(e) => return Err(FrameError::Io { stage, source: e }),
        }
    }
    Ok(())
}

/// Reads a single frame using `MAX_FRAME_SIZE`.
pub fn read_frame<R: Read>(r: &mut R) -> Result<Frame, FrameError> {
    read_frame_limit(r, MAX_FRAME_SIZE)
}

/// Reads a single frame, rejecting oversized declarations before allocation.
/// Never raises the protocol-wide maximum (`MAX_FRAME_SIZE`).
pub fn read_frame_limit<R: Read>(r: &mut R, limit: u32) -> Result<Frame, FrameError> {
    let mut header = [0u8; 4];
    read_full(r, &mut header, "reading length prefix")?;

    let length = u32::from_be_bytes(header);
    if length < 2 {
        return Err(FrameError::InvalidLength(length));
    }
    if length > MAX_FRAME_SIZE || length > limit {
        return Err(FrameError::TooLarge);
    }

    let n = length as usize;
    let payload_len = n - 2;
    if payload_len == 0 {
        let mut type_bytes = [0u8; 2];
        read_full(r, &mut type_bytes, "reading frame body")?;
        return Ok(Frame {
            msg_type: u16::from_be_bytes(type_bytes),
            payload: Vec::new(),
            pooled_tier: None,
        });
    }

    // Read into one contiguous allocation so 0 bytes -> EOF, partial -> UnexpectedEof.
    let mut body = vec![0u8; n];
    read_full(r, &mut body, "reading frame body")?;
    let msg_type = u16::from_be_bytes([body[0], body[1]]);
    body.copy_within(2.., 0);
    body.truncate(payload_len);

    Ok(Frame {
        msg_type,
        payload: body,
        pooled_tier: None,
    })
}

/// Like [`read_frame_limit`], reusing tiered payload buffers when released via
/// [`Frame::release`]. On error no buffer is held.
pub fn read_frame_limit_pooled<R: Read>(r: &mut R, limit: u32) -> Result<Frame, FrameError> {
    let mut header = [0u8; 4];
    read_full(r, &mut header, "reading length prefix")?;

    let length = u32::from_be_bytes(header);
    if length < 2 {
        return Err(FrameError::InvalidLength(length));
    }
    if length > MAX_FRAME_SIZE || length > limit {
        return Err(FrameError::TooLarge);
    }

    let n = length as usize;
    let tier = frame_buffer_tier(n).ok_or(FrameError::TooLarge)?;
    let tier_size = FRAME_BUFFER_TIERS[tier];

    let mut buf = pools()[tier]
        .lock()
        .ok()
        .and_then(|mut pool| pool.pop())
        .unwrap_or_else(|| Vec::with_capacity(tier_size));
    if buf.capacity() < n {
        buf = Vec::with_capacity(tier_size);
    }
    buf.resize(n, 0);

    if let Err(err) = read_full(r, &mut buf, "reading frame body") {
        if let Ok(mut pool) = pools()[tier].lock()
            && pool.len() < MAX_POOLED_PER_TIER
        {
            pool.push(buf);
        }
        return Err(err);
    }

    let msg_type = u16::from_be_bytes([buf[0], buf[1]]);
    let payload_len = n - 2;
    buf.copy_within(2..n, 0);
    buf.truncate(payload_len);

    Ok(Frame {
        msg_type,
        payload: buf,
        pooled_tier: Some(tier),
    })
}

/// Writes a single frame to `w`.
pub fn write_frame<W: Write>(w: &mut W, frame: &Frame) -> Result<(), FrameError> {
    if frame.payload.len() > MAX_PAYLOAD_SIZE {
        return Err(FrameError::TooLarge);
    }
    let total = 2usize
        .checked_add(frame.payload.len())
        .and_then(|v| isize::try_from(v).ok())
        .and_then(|v| isize_to_u32(v).ok())
        .ok_or(FrameError::TooLarge)?;

    let mut header = [0u8; 6];
    header[..4].copy_from_slice(&total.to_be_bytes());
    header[4..6].copy_from_slice(&frame.msg_type.to_be_bytes());

    w.write_all(&header).map_err(|source| FrameError::Io {
        stage: "writing header",
        source,
    })?;
    if !frame.payload.is_empty() {
        w.write_all(&frame.payload)
            .map_err(|source| FrameError::Io {
                stage: "writing payload",
                source,
            })?;
    }
    Ok(())
}
