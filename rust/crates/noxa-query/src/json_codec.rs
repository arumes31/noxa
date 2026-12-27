//! Strict JSON request decoding (`DisallowUnknownFields` + single-value
//! check) and Go-compatible JSON response encoding for ServerQuery commands.

use std::fmt;

use noxa_authorization::MemberQuery;
use noxa_gocompat_json::{Shape, equal_fold, shape};
use noxa_netproto::{WireDecode, WireEncode, WireObject, decode_object_strict};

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

/// Decodes a single JSON object into `T`, rejecting unknown fields recursively
/// at all object depths and rejecting any trailing JSON tokens (matching Go's
/// `decodeRoleRequest`).
pub fn decode_role_request<T: WireObject + Default>(data: &str) -> Result<T, DecodeRequestError> {
    let mut out = T::default();
    decode_object_strict(&mut out, data.as_bytes()).map_err(|_| DecodeRequestError)?;
    Ok(out)
}

/// Strict Go-compatible decoder for [`MemberQuery`] using `noxa-gocompat-json`
/// so `data=null`, explicit `null` primitive fields, and case-insensitive keys
/// match Go `encoding/json` with `DisallowUnknownFields()`.
pub fn decode_member_query(data: &str) -> Result<MemberQuery, DecodeRequestError> {
    let mut out = MemberQuery::default();
    match shape(data.as_bytes()).map_err(|_| DecodeRequestError)? {
        Shape::Null => Ok(out),
        Shape::Object(members) => {
            for (name, val) in members {
                let matched = decode_member_query_field(&mut out, true, &name, val)
                    .or_else(|| decode_member_query_field(&mut out, false, &name, val));
                match matched {
                    Some(Ok(())) => {}
                    Some(Err(_)) | None => return Err(DecodeRequestError),
                }
            }
            Ok(out)
        }
        _ => Err(DecodeRequestError),
    }
}

fn decode_member_query_field(
    out: &mut MemberQuery,
    exact: bool,
    name: &str,
    val: &[u8],
) -> Option<Result<(), String>> {
    let matches = |tag: &str| {
        if exact {
            name == tag
        } else {
            equal_fold(name, tag)
        }
    };
    if matches("channel_id") {
        Some(out.channel_id.wire_decode(val))
    } else if matches("expected_revision") {
        Some(out.expected_revision.wire_decode(val))
    } else if matches("search") {
        Some(out.search.wire_decode(val))
    } else if matches("after_id") {
        Some(out.after_id.wire_decode(val))
    } else {
        None
    }
}

/// Encodes a `WireEncode` response value into compact Go-compatible JSON text.
pub fn encode_wire_json<T: WireEncode>(value: &T) -> Result<String, String> {
    let mut out = Vec::new();
    value.wire_encode(&mut out)?;
    String::from_utf8(out).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use noxa_authorization::RoleChange;

    #[test]
    fn decode_role_request_rejects_unknown_nested_fields() {
        let misspelled_role =
            r#"{"expected_revision":1,"role":{"name":"mod","permissons":["speak"]}}"#;
        assert!(decode_role_request::<RoleChange>(misspelled_role).is_err());

        let misspelled_override =
            r#"{"expected_revision":1,"channel":{"overrides":[{"capabilty":"speak"}]}}"#;
        assert!(decode_role_request::<RoleChange>(misspelled_override).is_err());

        let valid = r#"{"expected_revision":1,"role":{"name":"mod","permissions":["speak"]}}"#;
        let parsed = decode_role_request::<RoleChange>(valid).expect("valid role change");
        assert_eq!(parsed.expected_revision, 1);
        assert_eq!(parsed.role.name, "mod");
        assert_eq!(parsed.role.permissions.len(), 1);
    }

    #[test]
    fn decode_member_query_matches_go_json_semantics() {
        assert_eq!(decode_member_query("null").unwrap(), MemberQuery::default());

        let q = decode_member_query(
            r#"{"EXPECTED_REVISION":4,"channel_id":null,"search":null,"after_id":7}"#,
        )
        .unwrap();
        assert_eq!(q.expected_revision, 4);
        assert_eq!(q.channel_id, 0);
        assert_eq!(q.search, "");
        assert_eq!(q.after_id, 7);

        assert!(decode_member_query(r#"{"expected_revision":1,"extra":true}"#).is_err());
        assert!(decode_member_query(r#"{"expected_revision":1} {}"#).is_err());
    }
}
