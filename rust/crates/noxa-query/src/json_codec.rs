//! Strict JSON request decoding (`DisallowUnknownFields` + single-value
//! check) and Go-compatible JSON response encoding for ServerQuery commands.

use std::fmt;

use noxa_authorization::MemberQuery;
use noxa_gocompat_json::{Shape, shape};
use noxa_netproto::{WireEncode, WireObject};
use serde::Deserialize;

/// Error returned when a JSON ServerQuery `data=` argument is malformed,
/// contains unknown fields, or has trailing tokens.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DecodeRequestError;

impl fmt::Display for DecodeRequestError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("invalid role request JSON")
    }
}

impl std::error::Error for DecodeRequestError {}

/// Decodes a single JSON object into `T`, rejecting unknown fields and any
/// trailing JSON tokens (matching Go's `decodeRoleRequest`).
pub fn decode_role_request<T: WireObject + Default>(data: &str) -> Result<T, DecodeRequestError> {
    let mut out = T::default();
    match shape(data.as_bytes()).map_err(|_| DecodeRequestError)? {
        Shape::Null => Ok(out),
        Shape::Object(members) => {
            for (name, val) in members {
                if let Some(res) = out.wire_decode_field(true, &name, val) {
                    res.map_err(|_| DecodeRequestError)?;
                } else if let Some(res) = out.wire_decode_field(false, &name, val) {
                    res.map_err(|_| DecodeRequestError)?;
                } else {
                    return Err(DecodeRequestError);
                }
            }
            Ok(out)
        }
        _ => Err(DecodeRequestError),
    }
}

/// Strict decoder for [`MemberQuery`] (whose wire type lives in
/// `noxa-authorization` and derives serde).
pub fn decode_member_query(data: &str) -> Result<MemberQuery, DecodeRequestError> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct StrictMemberQuery {
        #[serde(default)]
        channel_id: i64,
        #[serde(default)]
        expected_revision: i64,
        #[serde(default)]
        search: String,
        #[serde(default)]
        after_id: i64,
    }

    // `serde_json::from_str` rejects trailing tokens by default.
    let parsed: StrictMemberQuery = serde_json::from_str(data).map_err(|_| DecodeRequestError)?;
    Ok(MemberQuery {
        channel_id: parsed.channel_id,
        expected_revision: parsed.expected_revision,
        search: parsed.search,
        after_id: parsed.after_id,
    })
}

/// Encodes a `WireEncode` response value into compact Go-compatible JSON text.
pub fn encode_wire_json<T: WireEncode>(value: &T) -> Result<String, String> {
    let mut out = Vec::new();
    value.wire_encode(&mut out)?;
    String::from_utf8(out).map_err(|e| e.to_string())
}
