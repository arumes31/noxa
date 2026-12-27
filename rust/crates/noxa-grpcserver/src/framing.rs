//! Standard gRPC over HTTP/2 Length-Prefixed-Message wire framing and
//! `grpc-timeout` parsing.

use std::time::Duration;

use bytes::{BufMut, Bytes, BytesMut};
use prost::Message;

use crate::status::Status;

/// Length of the gRPC message prefix: 1 compression byte + 4 big-endian length bytes.
pub const GRPC_FRAME_HEADER_LEN: usize = 5;

/// Encodes a protobuf message into a 5-byte-prefixed uncompressed gRPC frame,
/// rejecting payloads exceeding `max_bytes`.
pub fn encode_grpc_frame<M: Message>(msg: &M, max_bytes: usize) -> Result<Bytes, Status> {
    let len = msg.encoded_len();
    if len > max_bytes {
        return Err(Status::resource_exhausted(
            "protected response exceeds limit",
        ));
    }
    let len_u32 = u32::try_from(len)
        .map_err(|_| Status::resource_exhausted("protected response exceeds limit"))?;
    let mut buf = BytesMut::with_capacity(GRPC_FRAME_HEADER_LEN + len);
    buf.put_u8(0); // Compressed-Flag = 0 (uncompressed)
    buf.put_u32(len_u32);
    msg.encode(&mut buf)
        .map_err(|e| Status::internal(format!("protobuf encode: {e}")))?;
    Ok(buf.freeze())
}

/// Decodes a single length-prefixed gRPC frame from `raw`, enforcing `max_bytes`
/// and rejecting compressed or truncated/trailing frames.
pub fn decode_grpc_frame<M: Message + Default>(raw: &[u8], max_bytes: usize) -> Result<M, Status> {
    if raw.len() < GRPC_FRAME_HEADER_LEN {
        return Err(Status::invalid_argument("truncated grpc frame"));
    }
    let compressed = raw[0];
    if compressed > 1 {
        return Err(Status::invalid_argument(
            "invalid grpc message compression flag",
        ));
    }
    if compressed == 1 {
        return Err(Status::unimplemented("grpc compression is not supported"));
    }
    let declared = u32::from_be_bytes([raw[1], raw[2], raw[3], raw[4]]) as usize;
    if declared > max_bytes {
        return Err(Status::resource_exhausted(format!(
            "grpc: received message larger than max ({declared} vs. {max_bytes})"
        )));
    }
    let payload = &raw[GRPC_FRAME_HEADER_LEN..];
    if payload.len() != declared {
        return Err(Status::invalid_argument("truncated or trailing grpc frame"));
    }
    M::decode(payload).map_err(|e| Status::invalid_argument(format!("invalid protobuf: {e}")))
}

/// Parses a gRPC `grpc-timeout` header value (e.g. `"5S"`, `"250m"`, `"1H"`).
pub fn parse_grpc_timeout(header: &str) -> Option<Duration> {
    let header = header.trim();
    if !header.is_ascii() || header.len() < 2 {
        return None;
    }
    let (digits, unit) = header.split_at(header.len() - 1);
    if digits.is_empty() || digits.len() > 8 || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let value: u64 = digits.parse().ok()?;
    match unit {
        "H" => Some(Duration::from_secs(value.saturating_mul(3600))),
        "M" => Some(Duration::from_secs(value.saturating_mul(60))),
        "S" => Some(Duration::from_secs(value)),
        "m" => Some(Duration::from_millis(value)),
        "u" => Some(Duration::from_micros(value)),
        "n" => Some(Duration::from_nanos(value)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_grpc_timeout_rejects_non_ascii_without_panic() {
        assert_eq!(parse_grpc_timeout("1é"), None);
        assert_eq!(parse_grpc_timeout("éS"), None);
        assert_eq!(parse_grpc_timeout("5S"), Some(Duration::from_secs(5)));
    }
}
