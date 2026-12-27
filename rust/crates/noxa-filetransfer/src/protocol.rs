//! Wire framing and message types for the file-transfer port (port of
//! `internal/filetransfer/protocol.go`).
//!
//! Uses `noxa-netproto` 4-byte big-endian length + 2-byte big-endian type +
//! payload framing over async byte streams (`AsyncRead + AsyncWrite`).

use std::io;

use noxa_netproto::{Frame, FrameError, MAX_FRAME_SIZE, MAX_PAYLOAD_SIZE};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// Client -> server: `{token, transfer_id, offset?}`.
pub const FRAME_INIT: u16 = 1;
/// Both directions: raw file bytes.
pub const FRAME_CHUNK: u16 = 2;
/// Upload (client -> server) / Download (server -> client): `{sha256}`.
pub const FRAME_DIGEST: u16 = 3;
/// Server -> client: `{ok, error?}`.
pub const FRAME_STATUS: u16 = 4;

/// Payload size of download chunk frames (32 KiB).
pub const CHUNK_SIZE: usize = 32 * 1024;

/// Maximum init frame size (4 KiB).
pub const INIT_FRAME_LIMIT: u32 = 4096;

#[allow(clippy::trivially_copy_pass_by_ref)]
fn is_zero_i64(v: &i64) -> bool {
    *v == 0
}

/// Authenticates a file-transfer connection.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct InitMsg {
    pub token: String,
    pub transfer_id: String,
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub offset: i64,
}

/// Carries the lowercase hex SHA-256 of the transferred file.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DigestMsg {
    pub sha256: String,
}

/// Server's final reply on a transfer connection.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatusMsg {
    pub ok: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub error: String,
}

/// Reads one `noxa-netproto` length-prefixed frame asynchronously, enforcing
/// `limit` and `MAX_FRAME_SIZE` before allocating.
pub async fn read_frame_limit_async<R: AsyncRead + Unpin>(
    r: &mut R,
    limit: u32,
) -> Result<Frame, FrameError> {
    let mut header = [0u8; 4];
    read_full_async(r, &mut header, "reading length prefix").await?;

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
        read_full_async(r, &mut type_bytes, "reading frame body").await?;
        return Ok(Frame::new(u16::from_be_bytes(type_bytes), Vec::new()));
    }

    let mut body = vec![0u8; n];
    read_full_async(r, &mut body, "reading frame body").await?;
    let msg_type = u16::from_be_bytes([body[0], body[1]]);
    body.copy_within(2.., 0);
    body.truncate(payload_len);
    Ok(Frame::new(msg_type, body))
}

/// Reads one frame up to `MAX_FRAME_SIZE`.
pub async fn read_frame_async<R: AsyncRead + Unpin>(r: &mut R) -> Result<Frame, FrameError> {
    read_frame_limit_async(r, MAX_FRAME_SIZE).await
}

async fn read_full_async<R: AsyncRead + Unpin>(
    r: &mut R,
    mut buf: &mut [u8],
    stage: &'static str,
) -> Result<(), FrameError> {
    let mut read_any = false;
    while !buf.is_empty() {
        match r.read(buf).await {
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
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => {
                return Err(FrameError::UnexpectedEof { stage });
            }
            Err(e) => return Err(FrameError::Io { stage, source: e }),
        }
    }
    Ok(())
}

/// Writes one `noxa-netproto` length-prefixed frame asynchronously and flushes.
pub async fn write_frame_async<W: AsyncWrite + Unpin>(
    w: &mut W,
    msg_type: u16,
    payload: &[u8],
) -> Result<(), FrameError> {
    if payload.len() > MAX_PAYLOAD_SIZE {
        return Err(FrameError::TooLarge);
    }
    let total = u32::try_from(2usize + payload.len()).map_err(|_| FrameError::TooLarge)?;
    let mut header = [0u8; 6];
    header[..4].copy_from_slice(&total.to_be_bytes());
    header[4..6].copy_from_slice(&msg_type.to_be_bytes());
    w.write_all(&header)
        .await
        .map_err(|source| FrameError::Io {
            stage: "writing header",
            source,
        })?;
    if !payload.is_empty() {
        w.write_all(payload)
            .await
            .map_err(|source| FrameError::Io {
                stage: "writing payload",
                source,
            })?;
    }
    w.flush().await.map_err(|source| FrameError::Io {
        stage: "flushing frame",
        source,
    })
}

/// Marshals `value` as JSON and writes it as a frame of type `frame_type`.
pub async fn write_json_async<W: AsyncWrite + Unpin, T: Serialize>(
    w: &mut W,
    frame_type: u16,
    value: &T,
) -> Result<(), io::Error> {
    let payload = serde_json::to_vec(value)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
    write_frame_async(w, frame_type, &payload)
        .await
        .map_err(|e| io::Error::other(e.to_string()))
}

/// Sends the final status frame, ignoring write errors (peer may be gone).
pub async fn write_status_async<W: AsyncWrite + Unpin>(w: &mut W, ok: bool, err_msg: &str) {
    let _ = write_json_async(
        w,
        FRAME_STATUS,
        &StatusMsg {
            ok,
            error: err_msg.to_owned(),
        },
    )
    .await;
}

/// Unmarshals a JSON frame payload.
pub fn decode_json<T: for<'de> Deserialize<'de>>(frame: &Frame) -> Result<T, String> {
    serde_json::from_slice(&frame.payload)
        .map_err(|e| format!("decoding frame {}: {e}", frame.msg_type))
}
