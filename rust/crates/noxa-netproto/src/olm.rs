//! Strict wire decoders for Olm directory and Olm admission control frames
//! (port of `internal/netproto/olm_directory.go` and `olm_admission.go`).

use std::collections::HashSet;
use std::fmt;

use noxa_admission::{self as admission, MAX_PART_BYTES, Manifest, attempt_sequence};
use noxa_gocompat_json::{self as json, Decode, RawMessage, Reader, Shape, Token, TypeError};
use noxa_olmdir::{self as olmdir, Bundle, Key, Reset, valid_text};

use crate::Frame;
use crate::devices::decode_go_bytes;
use crate::wire_json::wire_struct;

const MAX_SAFE_INTEGER: i64 = 9_007_199_254_740_991;
const MAX_OLM_ADMISSION_BYTES: usize = 768 << 10;

pub const CAPABILITY_OLM_DIRECTORY: &str = olmdir::VERSION;
pub const CAPABILITY_OLM_ADMISSION: &str = "noxa-olm-admission-v1";
pub const REQUEST_RATE_LIMIT_MESSAGE: &str = "request rate limit exceeded; retry shortly";
/// How the refusal of a chat message starts that is only too early: the protocol
/// has no code of its own for it.
pub const CHAT_RATE_LIMIT_MESSAGE: &str = "chat rate limit exceeded";
/// The same for a channel in slow mode; the seconds to wait follow, as in `7s`.
pub const SLOW_MODE_MESSAGE: &str = "slow mode: wait ";

fn decode_olmdir_key(src: &[u8]) -> Result<Key, TypeError> {
    let mut k = Key::default();
    json::decode_fields(src, |name, val| match name {
        "id" => Some(k.id.decode(val)),
        "key" => Some(k.key.decode(val)),
        _ => None,
    })?;
    Ok(k)
}

fn decode_olmdir_keys(src: &[u8]) -> Result<Vec<Key>, TypeError> {
    match json::shape(src)? {
        Shape::Null => Ok(Vec::new()),
        Shape::Array(elems) => elems.into_iter().map(decode_olmdir_key).collect(),
        _ => Err(TypeError),
    }
}

fn decode_olmdir_bundle(src: &[u8]) -> Result<Bundle, TypeError> {
    let mut b = Bundle::default();
    json::decode_fields(src, |name, val| match name {
        "version" => Some(b.version.decode(val)),
        "protocol" => Some(b.protocol.decode(val)),
        "server" => Some(b.server.decode(val)),
        "principal" => Some(b.principal.decode(val)),
        "device_id" => Some(b.device_id.decode(val)),
        "account_epoch" => Some(b.account_epoch.decode(val)),
        "generation" => Some(b.generation.decode(val)),
        "issued_at" => Some(b.issued_at.decode(val)),
        "expires_at" => Some(b.expires_at.decode(val)),
        "identity" => Some(b.identity.decode(val)),
        "signing" => Some(b.signing.decode(val)),
        "one_time_keys" => Some(decode_olmdir_keys(val).map(|ks| b.one_time_keys = ks)),
        "signature" => Some(decode_go_bytes(val).map(|sig| b.signature = sig)),
        _ => None,
    })?;
    Ok(b)
}

fn decode_olmdir_reset(src: &[u8]) -> Result<Reset, TypeError> {
    let mut r = Reset::default();
    json::decode_fields(src, |name, val| match name {
        "version" => Some(r.version.decode(val)),
        "server" => Some(r.server.decode(val)),
        "principal" => Some(r.principal.decode(val)),
        "device" => Some(r.device.decode(val)),
        "transition_id" => Some(r.transition_id.decode(val)),
        "old_epoch" => Some(r.old_epoch.decode(val)),
        "old_identity" => Some(r.old_identity.decode(val)),
        "old_signing" => Some(r.old_signing.decode(val)),
        "new_epoch" => Some(r.new_epoch.decode(val)),
        "new_identity" => Some(r.new_identity.decode(val)),
        "new_signing" => Some(r.new_signing.decode(val)),
        "generation" => Some(r.generation.decode(val)),
        "publication_digest" => Some(r.publication_digest.decode(val)),
        "reason" => Some(r.reason.decode(val)),
        "signature" => Some(decode_go_bytes(val).map(|sig| r.signature = sig)),
        _ => None,
    })?;
    Ok(r)
}

fn decode_opt<T>(
    slot: &mut Option<T>,
    src: &[u8],
    f: impl FnOnce(&[u8]) -> Result<T, TypeError>,
) -> Result<(), TypeError> {
    match json::shape(src)? {
        Shape::Null => {
            *slot = None;
            Ok(())
        }
        Shape::Object(_) => {
            *slot = Some(f(src)?);
            Ok(())
        }
        _ => Err(TypeError),
    }
}

// --- olm_admission.go ---

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OlmAdmissionRequest {
    pub request_id: String,
    pub action: String,
    pub account_epoch: i64,
    pub attempt_id: String,
    pub manifest: Option<Manifest>,
    pub part: i64,
    pub data: Vec<u8>,
    pub scope: String,
    pub peer: String,
    pub conversation: String,
    pub delivery_id: String,
    pub digest: String,
    pub after: String,
    pub keys: Vec<String>,
    pub reset: Option<Reset>,
    pub bundle: Option<Bundle>,
    pub target_device: String,
    pub after_epoch: i64,
}

impl Decode for OlmAdmissionRequest {
    fn decode(&mut self, src: &[u8]) -> Result<(), TypeError> {
        json::decode_fields(src, |name, val| match name {
            "request_id" => Some(self.request_id.decode(val)),
            "action" => Some(self.action.decode(val)),
            "account_epoch" => Some(self.account_epoch.decode(val)),
            "attempt_id" => Some(self.attempt_id.decode(val)),
            "manifest" => Some(decode_opt(&mut self.manifest, val, |b| {
                let mut m = Manifest::default();
                m.decode(b)?;
                Ok(m)
            })),
            "part" => Some(self.part.decode(val)),
            "data" => Some(decode_go_bytes(val).map(|d| self.data = d)),
            "scope" => Some(self.scope.decode(val)),
            "peer" => Some(self.peer.decode(val)),
            "conversation" => Some(self.conversation.decode(val)),
            "delivery_id" => Some(self.delivery_id.decode(val)),
            "digest" => Some(self.digest.decode(val)),
            "after" => Some(self.after.decode(val)),
            "keys" => Some(self.keys.decode(val)),
            "reset" => Some(decode_opt(&mut self.reset, val, decode_olmdir_reset)),
            "bundle" => Some(decode_opt(&mut self.bundle, val, decode_olmdir_bundle)),
            "target_device" => Some(self.target_device.decode(val)),
            "after_epoch" => Some(self.after_epoch.decode(val)),
            _ => None,
        })
    }
}

/// Decodes and validates a strict `OlmAdmissionRequest` control frame.
pub fn decode_olm_admission_request(
    frame: Option<&Frame>,
) -> Result<OlmAdmissionRequest, admission::Error> {
    let Some(frame) = frame else {
        return Err(admission::Error::Invalid);
    };
    let r: OlmAdmissionRequest = admission::decode(&frame.payload, MAX_OLM_ADMISSION_BYTES)?;
    if !valid_text(&r.request_id) || !(1..=MAX_SAFE_INTEGER).contains(&r.account_epoch) {
        return Err(admission::Error::Invalid);
    }
    match r.action.as_str() {
        "begin" | "abort" => {
            if r.manifest.as_ref().is_none_or(|m| m.validate().is_err()) {
                return Err(admission::Error::Invalid);
            }
        }
        "put_part" => {
            if attempt_sequence(&r.attempt_id).is_err()
                || r.data.len() > MAX_PART_BYTES
                || !(0..8).contains(&r.part)
            {
                return Err(admission::Error::Invalid);
            }
        }
        "finalize" | "status" | "retire_receipt" => {
            attempt_sequence(&r.attempt_id)?;
        }
        "snapshot" => {
            if r.scope != "direct" && r.scope != "group" {
                return Err(admission::Error::Invalid);
            }
            if !r.target_device.is_empty()
                && (r.scope != "direct"
                    || !r.conversation.is_empty()
                    || !valid_text(&r.peer)
                    || !valid_text(&r.target_device))
            {
                return Err(admission::Error::Invalid);
            }
        }
        "receive_ack" => {
            if !valid_text(&r.delivery_id) || r.digest.len() != 64 {
                return Err(admission::Error::Invalid);
            }
        }
        "deliveries" => {}
        "close_keys" => {
            if !(1..=100).contains(&r.keys.len()) {
                return Err(admission::Error::Invalid);
            }
        }
        "reset" => {
            if r.reset.is_none() || r.bundle.is_none() {
                return Err(admission::Error::Invalid);
            }
        }
        "reset_chain" => {
            if !valid_text(&r.target_device) || r.after_epoch < 1 {
                return Err(admission::Error::Invalid);
            }
        }
        _ => return Err(admission::Error::Invalid),
    }
    Ok(r)
}

// --- olm_directory.go ---

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OlmDirectoryRequest {
    pub account_epoch: i64,
    pub request_id: String,
    pub claim_until: i64,
    pub action: String,
    pub principal: String,
    pub device_id: String,
    pub bundle: Option<Bundle>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OlmDirectoryResult {
    pub request_id: String,
    pub claim_until: i64,
    pub action: String,
    pub error: String,
    pub bundle: Option<Bundle>,
    pub key_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OlmDirectoryError {
    Invalid,
    Json,
}

impl fmt::Display for OlmDirectoryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalid => olmdir::Error::Invalid.fmt(f),
            Self::Json => f.write_str("invalid Olm directory JSON"),
        }
    }
}

impl std::error::Error for OlmDirectoryError {}

fn canonical_olm_wire_name(name: &str) -> bool {
    let b = name.as_bytes();
    if b.is_empty() || b[0] == b'_' || b[b.len() - 1] == b'_' {
        return false;
    }
    for (i, &c) in b.iter().enumerate() {
        if c.is_ascii_lowercase() {
            continue;
        }
        if c != b'_' || b[i - 1] == b'_' {
            return false;
        }
    }
    true
}

impl Decode for OlmDirectoryRequest {
    fn decode(&mut self, src: &[u8]) -> Result<(), TypeError> {
        json::decode_fields(src, |name, val| match name {
            "account_epoch" => Some(self.account_epoch.decode(val)),
            "request_id" => Some(self.request_id.decode(val)),
            "claim_until" => Some(self.claim_until.decode(val)),
            "action" => Some(self.action.decode(val)),
            "principal" => Some(self.principal.decode(val)),
            "device_id" => Some(self.device_id.decode(val)),
            "bundle" => Some(decode_opt(&mut self.bundle, val, decode_olmdir_bundle)),
            _ => None,
        })
    }
}

/// Rejects duplicate fields, non-canonical field names, unknown fields,
/// nesting deeper than 8 levels and trailing JSON before interpreting
/// authority or signed directory data.
pub fn decode_olm_directory_request(
    frame: Option<&Frame>,
) -> Result<OlmDirectoryRequest, OlmDirectoryError> {
    let Some(frame) = frame else {
        return Err(OlmDirectoryError::Invalid);
    };
    if frame.payload.len() > olmdir::MAX_BYTES {
        return Err(OlmDirectoryError::Invalid);
    }

    let mut reader = Reader::new(&frame.payload);
    let mut seen_stack: Vec<HashSet<String>> = Vec::new();
    let mut saw_any = false;
    loop {
        let trailing = saw_any && seen_stack.is_empty();
        let Some(token) = reader.next().map_err(|_| {
            if trailing {
                OlmDirectoryError::Invalid
            } else {
                OlmDirectoryError::Json
            }
        })?
        else {
            break;
        };
        saw_any = true;
        match token {
            Token::BeginObject | Token::BeginArray => {
                // Entering a container checks `depth > 8` where depth = open - 1.
                if reader.open() - 1 > 8 {
                    return Err(OlmDirectoryError::Invalid);
                }
                seen_stack.push(HashSet::new());
            }
            Token::EndObject | Token::EndArray => {
                seen_stack.pop();
            }
            Token::Key(k) => {
                if !canonical_olm_wire_name(&k) {
                    return Err(OlmDirectoryError::Invalid);
                }
                let seen = seen_stack.last_mut().ok_or(OlmDirectoryError::Invalid)?;
                if !seen.insert(k) {
                    return Err(OlmDirectoryError::Invalid);
                }
            }
            Token::Null | Token::Bool(_) | Token::Number | Token::String(_) => {
                if reader.open() > 8 {
                    return Err(OlmDirectoryError::Invalid);
                }
            }
        }
    }

    let mut r = OlmDirectoryRequest::default();
    r.decode(&frame.payload)
        .map_err(|_| OlmDirectoryError::Json)?;

    if !valid_text(&r.request_id) {
        return Err(OlmDirectoryError::Invalid);
    }
    match r.action.as_str() {
        "publish" => {
            if r.account_epoch != 0
                || r.claim_until != 0
                || r.bundle.is_none()
                || !r.principal.is_empty()
                || !r.device_id.is_empty()
            {
                return Err(OlmDirectoryError::Invalid);
            }
        }
        "own_state" => {
            if r.account_epoch != 0
                || r.claim_until != 0
                || r.bundle.is_some()
                || !r.principal.is_empty()
                || !r.device_id.is_empty()
            {
                return Err(OlmDirectoryError::Invalid);
            }
        }
        "claim" => {
            if !(1..=MAX_SAFE_INTEGER).contains(&r.account_epoch)
                || !(1..=MAX_SAFE_INTEGER).contains(&r.claim_until)
                || r.bundle.is_some()
                || !valid_text(&r.principal)
                || !valid_text(&r.device_id)
            {
                return Err(OlmDirectoryError::Invalid);
            }
        }
        _ => return Err(OlmDirectoryError::Invalid),
    }
    Ok(r)
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OlmAdmissionResult {
    pub request_id: String,
    pub action: String,
    pub error: String,
    pub data: RawMessage,
}

// --- WireEncode / WireDecode ---

wire_struct!(OlmAdmissionRequest {
    request_id: "request_id",
    action: "action",
    account_epoch: "account_epoch",
    attempt_id: "attempt_id"(omit),
    manifest: "manifest"(omit),
    part: "part"(omit),
    data: "data"(bytes_omit),
    scope: "scope"(omit),
    peer: "peer"(omit),
    conversation: "conversation"(omit),
    delivery_id: "delivery_id"(omit),
    digest: "digest"(omit),
    after: "after"(omit),
    keys: "keys"(omit),
    reset: "reset"(omit),
    bundle: "bundle"(omit),
    target_device: "target_device"(omit),
    after_epoch: "after_epoch"(omit),
});

wire_struct!(OlmAdmissionResult {
    request_id: "request_id",
    action: "action",
    error: "error"(omit),
    data: "data"(any_raw_omit),
});

wire_struct!(OlmDirectoryRequest {
    account_epoch: "account_epoch"(omit),
    request_id: "request_id",
    claim_until: "claim_until"(omit),
    action: "action",
    principal: "principal"(omit),
    device_id: "device_id"(omit),
    bundle: "bundle"(omit),
});

wire_struct!(OlmDirectoryResult {
    request_id: "request_id",
    claim_until: "claim_until"(omit),
    action: "action",
    error: "error"(omit),
    bundle: "bundle"(omit),
    key_id: "key_id"(omit),
});
