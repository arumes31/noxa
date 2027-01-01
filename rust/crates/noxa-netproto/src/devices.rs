//! Device management, linking, revocation, passkey delegation and history transfer
//! envelopes (port of `devices.go`, `dm_devices.go`, `device_revocation.go`,
//! `passkey_proof.go`, `history_envelope.go`).

use std::fmt;
use std::time::Duration;

use base64::Engine as _;
use base64::alphabet::STANDARD as B64_ALPHA;
use base64::engine::general_purpose::{GeneralPurpose, PAD, STANDARD};
use noxa_gocompat_json::{self as json, Decode, RawMessage, Shape, TypeError};
use sha2::{Digest as _, Sha256};

use crate::text::go_equal_fold_ascii;
use crate::wire_json::wire_struct;

const GO_JSON_BASE64: GeneralPurpose =
    GeneralPurpose::new(&B64_ALPHA, PAD.with_decode_allow_trailing_bits(true));

pub(crate) fn sha256_hex(data: &[u8]) -> String {
    Sha256::digest(data)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// RFC 2104 HMAC-SHA256 over concatenated `parts`.
fn hmac_sha256(key: &[u8], parts: &[&[u8]]) -> [u8; 32] {
    let mut k = [0u8; 64];
    if key.len() > 64 {
        let digest = Sha256::digest(key);
        k[..32].copy_from_slice(&digest);
    } else {
        k[..key.len()].copy_from_slice(key);
    }
    let mut ipad = [0x36u8; 64];
    let mut opad = [0x5cu8; 64];
    for i in 0..64 {
        ipad[i] ^= k[i];
        opad[i] ^= k[i];
    }
    let mut inner = Sha256::new();
    inner.update(ipad);
    for p in parts {
        inner.update(p);
    }
    let inner_hash = inner.finalize();
    let mut outer = Sha256::new();
    outer.update(opad);
    outer.update(inner_hash);
    outer.finalize().into()
}

/// Decodes Go's `encoding/json` `[]byte` (null, base64 ignoring `\r`/`\n` with
/// trailing bits dropped, or JSON array of byte integers).
pub(crate) fn decode_go_base64_str(s: &str) -> Result<Vec<u8>, TypeError> {
    let clean: Vec<u8> = s.bytes().filter(|&b| b != b'\r' && b != b'\n').collect();
    GO_JSON_BASE64.decode(clean).map_err(|_| TypeError)
}

pub(crate) fn decode_go_bytes(src: &[u8]) -> Result<Vec<u8>, TypeError> {
    match json::shape(src)? {
        Shape::Null => Ok(Vec::new()),
        Shape::String(s) => decode_go_base64_str(&s),
        Shape::Array(elems) => {
            let mut out = Vec::with_capacity(elems.len());
            for elem in elems {
                let b = match json::shape(elem)? {
                    Shape::Null => 0u8,
                    Shape::Number(raw) => std::str::from_utf8(raw)
                        .map_err(|_| TypeError)?
                        .parse::<u8>()
                        .map_err(|_| TypeError)?,
                    _ => return Err(TypeError),
                };
                out.push(b);
            }
            Ok(out)
        }
        _ => Err(TypeError),
    }
}

// --- devices.go constants ---

pub const DEVICE_ACTION_LIST: &str = "list";
pub const DEVICE_ACTION_RENAME: &str = "rename";
pub const DEVICE_ACTION_REVOKE: &str = "revoke";
pub const DEVICE_ACTION_SIGN_OUT: &str = "sign_out";
pub const DEVICE_ACTION_LINK_CREATE: &str = "link_create";
pub const DEVICE_ACTION_LINK_CANCEL: &str = "link_cancel";
pub const DEVICE_ACTION_LINK_DECIDE: &str = "link_decide";
pub const DEVICE_ACTION_LINK_CLAIM: &str = "link_claim";
pub const DEVICE_ACTION_LINK_STATUS: &str = "link_status";

pub const DEVICE_ACTION_PASSKEY_REGISTER_BEGIN: &str = "passkey_register_begin";
pub const DEVICE_ACTION_PASSKEY_REGISTER_FINISH: &str = "passkey_register_finish";
pub const DEVICE_ACTION_PASSKEY_LOGIN_BEGIN: &str = "passkey_login_begin";
pub const DEVICE_ACTION_PASSKEY_LOGIN_FINISH: &str = "passkey_login_finish";
pub const DEVICE_ACTION_PASSKEY_DELETE: &str = "passkey_delete";

pub const DEVICE_ACTION_PUSH_CONFIG: &str = "push_config";
pub const DEVICE_ACTION_PUSH_SUBSCRIBE: &str = "push_subscribe";
pub const DEVICE_ACTION_PUSH_UNSUBSCRIBE: &str = "push_unsubscribe";
pub const DEVICE_ACTION_PUSH_PREFERENCES: &str = "push_preferences";
pub const DEVICE_ACTION_ACTIVITY: &str = "activity";
pub const DEVICE_ACTION_READ: &str = "read";

pub const READ_SCOPE_DM: &str = "dm";
pub const READ_SCOPE_CONVERSATION: &str = "conversation";
pub const READ_SCOPE_CHANNEL: &str = "channel";

pub const MAX_PUSH_FILTER_ENTRIES: usize = 500;
const MAX_PUSH_FILTER_TAG: usize = 160;
pub const MAX_WEBAUTHN_PAYLOAD: usize = 16 << 10;

pub const LINK_STATE_PENDING: &str = "pending";
pub const LINK_STATE_CLAIMED: &str = "claimed";
pub const LINK_STATE_APPROVED: &str = "approved";
pub const LINK_STATE_DENIED: &str = "denied";
pub const LINK_STATE_EXPIRED: &str = "expired";

pub const DEVICE_EVENT_LINK_CLAIMED: &str = "link_claimed";
pub const DEVICE_EVENT_LINKED: &str = "linked";
pub const DEVICE_EVENT_REVOKED: &str = "revoked";
pub const DEVICE_EVENT_RENAMED: &str = "renamed";
pub const DEVICE_EVENT_EXPIRY_WARNING: &str = "expiry_warning";
pub const DEVICE_EVENT_READ: &str = "read";
pub const DEVICE_EVENT_ENDORSED: &str = "endorsed";

pub const CAPABILITY_DEVICES: &str = "devices_v1";
pub const CAPABILITY_WEB_LOGIN: &str = "web_login_v1";

// --- dm_devices.go constants & types ---

pub const CAPABILITY_DM_DEVICES: &str = "dm_devices_v1";
pub const MAX_DM_COPIES: usize = 24;

pub const DM_ACTION_EDIT: &str = "edit";
pub const DM_ACTION_DELETE: &str = "delete";

pub const DEVICE_ACTION_ENDORSE: &str = "endorse";
pub const DEVICE_ACTION_KEY_CLAIM: &str = "key_claim";
pub const DEVICE_ACTION_HISTORY_PUT: &str = "history_put";
pub const DEVICE_ACTION_HISTORY_GET: &str = "history_get";
pub const DEVICE_ACTION_HISTORY_ACK: &str = "history_ack";
pub const DEVICE_EVENT_HISTORY_READY: &str = "history_ready";

pub const MAX_HISTORY_CHUNK: usize = 256 << 10;
pub const MAX_HISTORY_CHUNKS: i64 = 256;
pub const MAX_HISTORY_BYTES: usize = 50 << 20;
pub const MAX_HISTORY_MESSAGES: usize = 10_000;

pub const HISTORY_PROVENANCE_AUTHENTICATED: &str = "authenticated";
pub const HISTORY_PROVENANCE_TRANSFERRED: &str = "transferred";

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DmDevice {
    pub revoked_at: i64,
    pub device_id: String,
    pub kind: String,
    pub ed25519_public: String,
    pub x25519_public: String,
    pub first_device: bool,
    pub approved_by: String,
    pub approval_signature: Vec<u8>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DmCopy {
    pub device_id: String,
    pub text: String,
}

/// Checks a direct-message change (`""`, `"edit"`, or `"delete"`).
pub fn valid_dm_action(action: &str, ref_id: &str) -> bool {
    match action {
        "" => ref_id.is_empty(),
        DM_ACTION_EDIT | DM_ACTION_DELETE => !ref_id.is_empty() && ref_id.len() <= 128,
        _ => false,
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HistoryChunk {
    pub seq: i64,
    pub total: i64,
    pub from_device_id: String,
    pub data: Vec<u8>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HistoryMessage {
    pub peer: String,
    pub peer_nickname: String,
    pub from: String,
    pub from_nickname: String,
    pub body: String,
    pub sent_at: i64,
    pub is_self: bool,
    pub client_msg_id: String,
    pub protocol: String,
    pub provenance: String,
}

// --- devices.go structs & methods ---

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReadMarker {
    pub scope: String,
    pub id: String,
    pub message_id: String,
}

impl ReadMarker {
    pub fn valid(&self) -> bool {
        matches!(
            self.scope.as_str(),
            READ_SCOPE_DM | READ_SCOPE_CONVERSATION | READ_SCOPE_CHANNEL
        ) && !self.id.is_empty()
            && self.id.len() <= 128
            && self.message_id.len() <= 128
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PushSubscriptionKeys {
    pub endpoint: String,
    pub p256dh: String,
    pub auth: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PushPreferences {
    pub subscribed: bool,
    pub hide_details: bool,
    pub always_notify: bool,
    pub filters: Option<PushFilters>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PushFilters {
    pub muted_channels: Vec<i64>,
    pub muted_tags: Vec<String>,
    pub muted_kinds: Vec<String>,
    pub chat_level: String,
    pub dnd_until: i64,
    pub quiet_from: String,
    pub quiet_to: String,
    pub utc_offset_minutes: i64,
}

impl PushFilters {
    pub fn valid(&self) -> bool {
        if self.muted_channels.len() > MAX_PUSH_FILTER_ENTRIES
            || self.muted_tags.len() > MAX_PUSH_FILTER_ENTRIES
            || self.muted_kinds.len() > 16
        {
            return false;
        }
        if self
            .muted_tags
            .iter()
            .any(|t| t.is_empty() || t.len() > MAX_PUSH_FILTER_TAG)
        {
            return false;
        }
        if self
            .muted_kinds
            .iter()
            .any(|k| k.is_empty() || k.len() > 32)
        {
            return false;
        }
        if !matches!(self.chat_level.as_str(), "" | "all" | "mentions" | "dm") {
            return false;
        }
        if !self.quiet_from.is_empty() && clock_minutes(&self.quiet_from).is_none() {
            return false;
        }
        if !self.quiet_to.is_empty() && clock_minutes(&self.quiet_to).is_none() {
            return false;
        }
        (-14 * 60..=14 * 60).contains(&self.utc_offset_minutes) && self.dnd_until >= 0
    }
}

/// Parses `"HH:MM"` into minutes after midnight.
pub fn clock_minutes(v: &str) -> Option<i64> {
    let b = v.as_bytes();
    if b.len() != 5 || b[2] != b':' {
        return None;
    }
    let mut h = 0i64;
    let mut m = 0i64;
    for (i, &c) in b.iter().enumerate() {
        if i == 2 {
            continue;
        }
        if !c.is_ascii_digit() {
            return None;
        }
        if i < 2 {
            h = h * 10 + i64::from(c - b'0');
        } else {
            m = m * 10 + i64::from(c - b'0');
        }
    }
    if h > 23 || m > 59 {
        return None;
    }
    Some(h * 60 + m)
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DeviceRequest {
    pub action: String,
    pub device_id: String,
    pub name: String,
    pub link_id: String,
    pub code: String,
    pub proof: Vec<u8>,
    pub approve: bool,
    pub signature: Vec<u8>,
    pub revoked_at: i64,
    pub server_binding: String,
    pub binding_signature: Vec<u8>,
    pub ed25519_public_key: String,
    pub x25519_public_key: String,
    pub platform: String,
    pub dm_certificate: RawMessage,
    pub webauthn: RawMessage,
    pub passkey_id: String,
    pub subscription: Option<PushSubscriptionKeys>,
    pub preferences: Option<PushPreferences>,
    pub active: bool,
    pub read: Option<ReadMarker>,
    pub history: Option<HistoryChunk>,
    pub seq: i64,
}

impl DeviceRequest {
    pub fn valid(&self) -> bool {
        let dm_cert_len = self.dm_certificate.as_ref().map_or(0, Vec::len);
        let webauthn_len = self.webauthn.as_ref().map_or(0, Vec::len);
        if self.name.len() > 256
            || self.platform.len() > 128
            || self.code.len() > 16
            || self.link_id.len() > 64
            || self.device_id.len() > 64
            || self.proof.len() > 64
            || self.signature.len() > 128
            || self.binding_signature.len() > 128
            || (!self.server_binding.is_empty() && !valid_server_binding(&self.server_binding))
            || self.ed25519_public_key.len() > 512
            || self.x25519_public_key.len() > 128
            || dm_cert_len > MAX_PASSKEY_PROOF
            || webauthn_len > MAX_WEBAUTHN_PAYLOAD
            || self.passkey_id.len() > 1400
        {
            return false;
        }
        if let Some(h) = &self.history
            && (h.data.is_empty()
                || h.data.len() > MAX_HISTORY_CHUNK
                || h.seq < 0
                || h.total < 1
                || h.total > MAX_HISTORY_CHUNKS
                || h.seq >= h.total)
        {
            return false;
        }
        if self.seq < 0 || self.seq > MAX_HISTORY_CHUNKS {
            return false;
        }
        if let Some(sub) = &self.subscription
            && (sub.endpoint.len() > 1024 || sub.p256dh.len() > 128 || sub.auth.len() > 64)
        {
            return false;
        }
        match self.action.as_str() {
            DEVICE_ACTION_PUSH_CONFIG | DEVICE_ACTION_PUSH_UNSUBSCRIBE | DEVICE_ACTION_ACTIVITY => {
                self.subscription.is_none() && self.read.is_none()
            }
            DEVICE_ACTION_PUSH_SUBSCRIBE => {
                self.subscription
                    .as_ref()
                    .is_some_and(|s| !s.endpoint.is_empty())
                    && self
                        .preferences
                        .as_ref()
                        .and_then(|p| p.filters.as_ref())
                        .is_none_or(PushFilters::valid)
            }
            DEVICE_ACTION_PUSH_PREFERENCES => self
                .preferences
                .as_ref()
                .is_some_and(|p| p.filters.as_ref().is_none_or(PushFilters::valid)),
            DEVICE_ACTION_READ => self.read.as_ref().is_some_and(ReadMarker::valid),
            DEVICE_ACTION_PASSKEY_REGISTER_BEGIN | DEVICE_ACTION_PASSKEY_LOGIN_BEGIN => {
                webauthn_len == 0 && self.device_id.is_empty() && self.link_id.is_empty()
            }
            DEVICE_ACTION_PASSKEY_REGISTER_FINISH => webauthn_len > 0,
            DEVICE_ACTION_PASSKEY_LOGIN_FINISH => {
                webauthn_len > 0
                    && !self.ed25519_public_key.is_empty()
                    && !self.x25519_public_key.is_empty()
                    && self.signature.len() == 64
            }
            DEVICE_ACTION_PASSKEY_DELETE => !self.passkey_id.is_empty(),
            DEVICE_ACTION_SIGN_OUT | DEVICE_ACTION_LIST | DEVICE_ACTION_LINK_CREATE => {
                self.device_id.is_empty() && self.link_id.is_empty()
            }
            DEVICE_ACTION_RENAME => !self.device_id.is_empty() && !self.name.trim().is_empty(),
            DEVICE_ACTION_REVOKE => {
                !self.device_id.is_empty()
                    && ((self.signature.is_empty() && self.revoked_at == 0)
                        || (self.signature.len() == 64 && self.revoked_at > 0))
            }
            DEVICE_ACTION_ENDORSE => !self.device_id.is_empty() && !self.signature.is_empty(),
            DEVICE_ACTION_KEY_CLAIM => {
                self.device_id.is_empty() && self.link_id.is_empty() && self.signature.len() == 64
            }
            DEVICE_ACTION_HISTORY_PUT => !self.device_id.is_empty() && self.history.is_some(),
            DEVICE_ACTION_HISTORY_GET | DEVICE_ACTION_HISTORY_ACK => {
                self.history.is_none() && self.device_id.is_empty()
            }
            DEVICE_ACTION_LINK_CANCEL => !self.link_id.is_empty(),
            DEVICE_ACTION_LINK_DECIDE => {
                !self.link_id.is_empty() && (!self.approve || !self.signature.is_empty())
            }
            DEVICE_ACTION_LINK_CLAIM => {
                let has_qr =
                    !self.link_id.is_empty() && !self.proof.is_empty() && self.code.is_empty();
                let has_code =
                    !self.code.is_empty() && self.link_id.is_empty() && self.proof.is_empty();
                (has_qr || has_code)
                    && !self.ed25519_public_key.is_empty()
                    && !self.x25519_public_key.is_empty()
                    && self.signature.len() == 64
            }
            DEVICE_ACTION_LINK_STATUS => {
                !self.link_id.is_empty() && !self.ed25519_public_key.is_empty()
            }
            _ => false,
        }
    }
}

/// First 16 hex chars of SHA-256 over the trimmed key, in groups of 4.
pub fn key_fingerprint(public_key: &str) -> String {
    let sum = Sha256::digest(public_key.trim().as_bytes());
    let h: String = sum[..8].iter().map(|b| format!("{b:02x}")).collect();
    format!("{} {} {} {}", &h[0..4], &h[4..8], &h[8..12], &h[12..16])
}

pub fn link_claim_transcript(link_id: &str, ed25519_public: &str, x25519_public: &str) -> Vec<u8> {
    format!("noxa-device-link-claim-v1\n{link_id}\n{ed25519_public}\n{x25519_public}").into_bytes()
}

pub fn device_key_claim_transcript(
    reference: &str,
    ed25519_public: &str,
    x25519_public: &str,
) -> Vec<u8> {
    format!("noxa-device-key-claim-v1\n{reference}\n{ed25519_public}\n{x25519_public}").into_bytes()
}

pub fn device_key_claim_ref(principal: &str) -> String {
    format!("device:{principal}")
}

pub fn device_approval_transcript(
    principal: &str,
    approver_device_id: &str,
    ed25519_public: &str,
    x25519_public: &str,
) -> Vec<u8> {
    format!(
        "noxa-device-approval-v1\n{principal}\n{approver_device_id}\n{ed25519_public}\n{x25519_public}"
    )
    .into_bytes()
}

pub fn device_link_binding_transcript(
    principal: &str,
    approver_device_id: &str,
    ed25519_public: &str,
    x25519_public: &str,
    server_binding: &str,
) -> Vec<u8> {
    format!(
        "noxa-device-link-binding-v1\n{principal}\n{approver_device_id}\n{ed25519_public}\n{x25519_public}\n{server_binding}"
    )
    .into_bytes()
}

/// Reports whether `b` is `"tls-sha256:"` + 64 lowercase hex digits.
pub fn valid_server_binding(b: &str) -> bool {
    let Some(hex_part) = b.strip_prefix("tls-sha256:") else {
        return false;
    };
    hex_part.len() == 64
        && hex_part
            .bytes()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
}

/// Two-digit short authentication string derived from `link_key` and `transcript`.
pub fn link_sas(link_key: &[u8], transcript: &[u8]) -> String {
    let sum = hmac_sha256(link_key, &[b"noxa-device-link-sas-v1\n", transcript]);
    let n = (u16::from(sum[0]) << 8 | u16::from(sum[1])) % 100;
    format!(
        "{}{}",
        (b'0' + (n / 10) as u8) as char,
        (b'0' + (n % 10) as u8) as char
    )
}

/// Claim MAC over `LinkClaimTranscript` with `link_key`.
pub fn link_proof(link_key: &[u8], transcript: &[u8]) -> [u8; 32] {
    hmac_sha256(link_key, &[transcript])
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IntegrationDeviceRequest {
    pub action: String,
    pub unique_id: String,
    pub device_id: String,
    pub keep: String,
}

impl IntegrationDeviceRequest {
    pub fn valid(&self) -> bool {
        if self.unique_id.is_empty()
            || self.unique_id.len() > 256
            || self.device_id.len() > 64
            || self.keep.len() > 64
        {
            return false;
        }
        match self.action.as_str() {
            "list" => self.device_id.is_empty() && self.keep.is_empty(),
            "revoke" => !self.device_id.is_empty() && self.keep.is_empty(),
            "reset" => self.device_id.is_empty(),
            _ => false,
        }
    }
}

// --- device_revocation.go ---

pub const DEVICE_REVOCATION_REASON_USER: &str = "user";
pub const MAX_DEVICE_REVOCATION_SKEW: Duration = Duration::from_secs(10 * 60);
pub const MAX_LISTED_REVOCATIONS: usize = 32;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DeviceRevocation {
    pub device_id: String,
    pub ed25519_public: String,
    pub x25519_public: String,
    pub revoked_at: i64,
    pub reason: String,
    pub signer_device_id: String,
    pub signed_at: i64,
    pub signature: Vec<u8>,
}

impl DeviceRevocation {
    pub fn signed(&self) -> bool {
        !self.signer_device_id.is_empty() && !self.signature.is_empty()
    }
}

pub fn device_revocation_transcript(
    principal: &str,
    signer_device_id: &str,
    device_id: &str,
    ed25519_public: &str,
    x25519_public: &str,
    signed_at: i64,
    reason: &str,
) -> Vec<u8> {
    format!(
        "noxa-device-revocation-v1\n{principal}\n{signer_device_id}\n{device_id}\n{ed25519_public}\n{x25519_public}\n{signed_at}\n{reason}"
    )
    .into_bytes()
}

pub fn valid_revocation_fields(r: &DeviceRevocation) -> bool {
    let single = |s: &str, max_len: usize| s.len() <= max_len && !s.contains(['\r', '\n', '\0']);
    let pem = r.ed25519_public.len() <= 256 && !r.ed25519_public.contains(['\r', '\0']);
    if r.device_id.is_empty()
        || !single(&r.device_id, 64)
        || !pem
        || !single(&r.x25519_public, 64)
        || !single(&r.reason, 32)
        || !single(&r.signer_device_id, 64)
        || r.revoked_at < 0
    {
        return false;
    }
    if r.signer_device_id.is_empty() && r.signature.is_empty() {
        return r.signed_at == 0;
    }
    !r.signer_device_id.is_empty()
        && r.signature.len() == 64
        && r.signed_at > 0
        && r.reason == DEVICE_REVOCATION_REASON_USER
}

// --- passkey_proof.go ---

pub const MAX_PASSKEY_PROOF: usize = 32 << 10;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PasskeyCertificate {
    pub principal: String,
    pub issuer: String,
    pub credential_id: String,
    pub algorithm: i64,
    pub public_key: Vec<u8>,
    pub rp_id: String,
    pub origin: String,
    pub signature: Vec<u8>,
    pub chain: Vec<DmDevice>,
}

impl PasskeyCertificate {
    pub fn transcript(&self) -> Vec<u8> {
        let pub_b64 = STANDARD.encode(&self.public_key);
        format!(
            "noxa-passkey-delegation-v1\n{}\n{}\n{}\n{pub_b64}\n{}\n{}\n{}",
            self.principal,
            self.issuer,
            self.credential_id,
            self.rp_id,
            self.origin,
            self.algorithm
        )
        .into_bytes()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PasskeyLoginProof {
    pub certificate: PasskeyCertificate,
    pub nonce: Vec<u8>,
    pub assertion: RawMessage,
}

pub fn passkey_device_challenge(nonce: &[u8], ed_public: &str, x_public: &str) -> [u8; 32] {
    let nonce_b64 = STANDARD.encode(nonce);
    let transcript = format!("noxa-passkey-device-v1\n{nonce_b64}\n{ed_public}\n{x_public}");
    Sha256::digest(transcript.as_bytes()).into()
}

// --- history_envelope.go ---

pub const HISTORY_ENVELOPE_VERSION: &str = "noxa-history-v1";
const HISTORY_CHUNK_DOMAIN: &str = "noxa-history-chunk-v1";
pub const HISTORY_ENVELOPE_RESERVE: usize = 1024;
pub const HISTORY_ENVELOPE_PREFIX: &str = r#"{"v":"noxa-history-v1""#;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HistoryHeader {
    pub v: String,
    pub source: String,
    pub target: String,
    pub transfer: String,
    pub seq: i64,
    pub total: i64,
    pub digest: String,
    pub signature: Vec<u8>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HistoryEnvelopeError;

impl fmt::Display for HistoryEnvelopeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("invalid history chunk envelope")
    }
}

impl std::error::Error for HistoryEnvelopeError {}

fn history_field(s: &str) -> bool {
    !s.is_empty() && s.len() <= 128 && !s.contains(['\r', '\n'])
}

/// Signed transcript of a history transfer chunk header.
pub fn history_chunk_transcript(h: &HistoryHeader) -> Result<Vec<u8>, HistoryEnvelopeError> {
    if h.v != HISTORY_ENVELOPE_VERSION
        || !history_field(&h.source)
        || !history_field(&h.target)
        || !history_field(&h.transfer)
        || h.seq < 0
        || h.total < 1
        || h.total > MAX_HISTORY_CHUNKS
        || h.seq >= h.total
        || h.digest.len() != 64
    {
        return Err(HistoryEnvelopeError);
    }
    Ok(format!(
        "{HISTORY_CHUNK_DOMAIN}\n{}\n{}\n{}\n{}\n{}\n{}",
        h.source, h.target, h.transfer, h.seq, h.total, h.digest
    )
    .into_bytes())
}

fn marshal_history_header(h: &HistoryHeader) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(br#"{"v":"#);
    json::write_string(&mut out, &h.v);
    out.extend_from_slice(br#","source":"#);
    json::write_string(&mut out, &h.source);
    out.extend_from_slice(br#","target":"#);
    json::write_string(&mut out, &h.target);
    out.extend_from_slice(br#","transfer":"#);
    json::write_string(&mut out, &h.transfer);
    out.extend_from_slice(format!(r#","seq":{},"total":{},"digest":"#, h.seq, h.total).as_bytes());
    json::write_string(&mut out, &h.digest);
    out.extend_from_slice(br#","sig":"#);
    if h.signature.is_empty() {
        out.extend_from_slice(b"null");
    } else {
        json::write_string(&mut out, &STANDARD.encode(&h.signature));
    }
    out.push(b'}');
    out
}

/// Builds the plaintext history chunk (`<header JSON>\n<records>`).
pub fn encode_history_chunk<E>(
    mut h: HistoryHeader,
    records: &[u8],
    sign: impl FnOnce(&[u8]) -> Result<Vec<u8>, E>,
) -> Result<Vec<u8>, EncodeHistoryError<E>> {
    h.v = HISTORY_ENVELOPE_VERSION.to_string();
    h.digest = sha256_hex(records);
    let transcript = history_chunk_transcript(&h).map_err(EncodeHistoryError::Envelope)?;
    h.signature = sign(&transcript).map_err(EncodeHistoryError::Sign)?;
    let mut out = marshal_history_header(&h);
    out.push(b'\n');
    out.extend_from_slice(records);
    Ok(out)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EncodeHistoryError<E> {
    Envelope(HistoryEnvelopeError),
    Sign(E),
}

impl<E: fmt::Display> fmt::Display for EncodeHistoryError<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Envelope(e) => e.fmt(f),
            Self::Sign(e) => e.fmt(f),
        }
    }
}

impl<E: fmt::Debug + fmt::Display> std::error::Error for EncodeHistoryError<E> {}

fn decode_history_header(src: &[u8]) -> Result<HistoryHeader, TypeError> {
    let mut h = HistoryHeader::default();
    match json::shape(src)? {
        Shape::Null => Ok(h),
        Shape::Object(members) => {
            for (name, val) in members {
                if go_equal_fold_ascii(&name, "v") {
                    h.v.decode(val)?;
                } else if go_equal_fold_ascii(&name, "source") {
                    h.source.decode(val)?;
                } else if go_equal_fold_ascii(&name, "target") {
                    h.target.decode(val)?;
                } else if go_equal_fold_ascii(&name, "transfer") {
                    h.transfer.decode(val)?;
                } else if go_equal_fold_ascii(&name, "seq") {
                    h.seq.decode(val)?;
                } else if go_equal_fold_ascii(&name, "total") {
                    h.total.decode(val)?;
                } else if go_equal_fold_ascii(&name, "digest") {
                    h.digest.decode(val)?;
                } else if go_equal_fold_ascii(&name, "sig") {
                    h.signature = decode_go_bytes(val)?;
                }
            }
            Ok(h)
        }
        _ => Err(TypeError),
    }
}

/// Splits and validates a history chunk envelope (signature verification is the caller's job).
pub fn decode_history_chunk(plain: &[u8]) -> Result<(HistoryHeader, &[u8]), HistoryEnvelopeError> {
    let Some(nl) = plain.iter().position(|&b| b == b'\n') else {
        return Err(HistoryEnvelopeError);
    };
    if !plain.starts_with(HISTORY_ENVELOPE_PREFIX.as_bytes()) {
        return Err(HistoryEnvelopeError);
    }
    let h = decode_history_header(&plain[..nl]).map_err(|_| HistoryEnvelopeError)?;
    let records = &plain[nl + 1..];
    history_chunk_transcript(&h)?;
    if h.digest != sha256_hex(records) {
        return Err(HistoryEnvelopeError);
    }
    Ok((h, records))
}

/// Reports text that must never be shown as a DM.
pub fn is_history_envelope(text: &str) -> bool {
    text.starts_with(HISTORY_ENVELOPE_PREFIX)
}

// --- Remaining devices.go structs ---

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DeviceInfo {
    pub passkey_proof: RawMessage,
    pub device_id: String,
    pub kind: String,
    pub name: String,
    pub fingerprint: String,
    pub x25519_public: String,
    pub key_claim: Vec<u8>,
    pub ed25519_public: String,
    pub confirmed: bool,
    pub first_device: bool,
    pub approved_by: String,
    pub current: bool,
    pub created_at: i64,
    pub last_seen_at: i64,
    pub expiry_warned_at: i64,
    pub revoked_at: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PasskeyInfo {
    pub passkey_id: String,
    pub name: String,
    pub device_id: String,
    pub created_at: i64,
    pub last_used_at: i64,
}

/// `Debug` leaves out the secret, the code and the URL of a link.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct DeviceResult {
    pub dm_certificate: Option<PasskeyCertificate>,
    pub action: String,
    pub devices: Vec<DeviceInfo>,
    pub device: Option<DeviceInfo>,
    pub passkeys: Vec<PasskeyInfo>,
    pub webauthn: RawMessage,
    pub link_id: String,
    pub secret: Vec<u8>,
    pub code: String,
    pub url: String,
    pub expires_at: i64,
    pub state: String,
    pub approver_fingerprint: String,
    pub server_binding: String,
    pub binding_signature: Vec<u8>,
    pub approver_device_id: String,
    pub approver_key: String,
    pub principal: String,
    pub vapid_public_key: String,
    pub preferences: Option<PushPreferences>,
    pub history: Vec<HistoryChunk>,
}

impl fmt::Debug for DeviceResult {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DeviceResult")
            .field("action", &self.action)
            .field("link_id", &self.link_id)
            .field("state", &self.state)
            .field("device", &self.device)
            .field("devices", &self.devices)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DeviceEvent {
    pub event: String,
    pub device: Option<DeviceInfo>,
    pub link_id: String,
    pub platform: String,
    pub ed25519_public_key: String,
    pub x25519_public_key: String,
    pub key_claim: Vec<u8>,
    pub via: String,
    pub reason: String,
    pub expires_at: i64,
    pub read: Option<ReadMarker>,
    pub history_total: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IntegrationDeviceResult {
    pub action: String,
    pub unique_id: String,
    pub devices: Vec<DeviceInfo>,
    pub revoked: Vec<DeviceInfo>,
}

// --- WireEncode / WireDecode ---

wire_struct!(DmDevice {
    revoked_at: "revoked_at"(omit),
    device_id: "device_id",
    kind: "kind",
    ed25519_public: "ed25519_public_key",
    x25519_public: "x25519_public_key",
    first_device: "first_device"(omit),
    approved_by: "approved_by"(omit),
    approval_signature: "approval_signature"(bytes_omit),
});

wire_struct!(DmCopy {
    device_id: "device_id",
    text: "text",
});

wire_struct!(HistoryChunk {
    seq: "seq",
    total: "total",
    from_device_id: "from_device_id"(omit),
    data: "data"(bytes_omit),
});

wire_struct!(HistoryMessage {
    peer: "peer",
    peer_nickname: "peer_nickname"(omit),
    from: "from",
    from_nickname: "from_nickname"(omit),
    body: "body",
    sent_at: "sent_at",
    is_self: "self"(omit),
    client_msg_id: "client_msg_id"(omit),
    protocol: "protocol"(omit),
    provenance: "provenance"(omit),
});

wire_struct!(ReadMarker {
    scope: "scope",
    id: "id",
    message_id: "message_id"(omit),
});

wire_struct!(PushSubscriptionKeys {
    endpoint: "endpoint",
    p256dh: "p256dh",
    auth: "auth",
});

wire_struct!(PushPreferences {
    subscribed: "subscribed",
    hide_details: "hide_details",
    always_notify: "always_notify",
    filters: "filters"(omit),
});

wire_struct!(PushFilters {
    muted_channels: "muted_channels"(omit),
    muted_tags: "muted_tags"(omit),
    muted_kinds: "muted_kinds"(omit),
    chat_level: "chat_level"(omit),
    dnd_until: "dnd_until"(omit),
    quiet_from: "quiet_from"(omit),
    quiet_to: "quiet_to"(omit),
    utc_offset_minutes: "utc_offset_minutes"(omit),
});

wire_struct!(DeviceRequest {
    action: "action",
    device_id: "device_id"(omit),
    name: "name"(omit),
    link_id: "link_id"(omit),
    code: "code"(omit),
    proof: "proof"(bytes_omit),
    approve: "approve"(omit),
    signature: "signature"(bytes_omit),
    revoked_at: "revoked_at"(omit),
    server_binding: "server_binding"(omit),
    binding_signature: "binding_signature"(bytes_omit),
    ed25519_public_key: "ed25519_public_key"(omit),
    x25519_public_key: "x25519_public_key"(omit),
    platform: "platform"(omit),
    dm_certificate: "dm_certificate"(raw_omit),
    webauthn: "webauthn"(raw_omit),
    passkey_id: "passkey_id"(omit),
    subscription: "subscription"(omit),
    preferences: "preferences"(omit),
    active: "active"(omit),
    read: "read"(omit),
    history: "history"(omit),
    seq: "seq"(omit),
});

wire_struct!(DeviceInfo {
    passkey_proof: "passkey_proof"(raw_omit),
    device_id: "device_id",
    kind: "kind",
    name: "name",
    fingerprint: "fingerprint",
    x25519_public: "x25519_public_key"(omit),
    key_claim: "key_claim"(bytes_omit),
    ed25519_public: "ed25519_public_key"(omit),
    confirmed: "confirmed"(omit),
    first_device: "first_device"(omit),
    approved_by: "approved_by"(omit),
    current: "current"(omit),
    created_at: "created_at",
    last_seen_at: "last_seen_at",
    expiry_warned_at: "expiry_warned_at"(omit),
    revoked_at: "revoked_at"(omit),
});

wire_struct!(PasskeyInfo {
    passkey_id: "passkey_id",
    name: "name",
    device_id: "device_id",
    created_at: "created_at",
    last_used_at: "last_used_at"(omit),
});

wire_struct!(DeviceResult {
    dm_certificate: "dm_certificate"(omit),
    action: "action",
    devices: "devices"(omit),
    device: "device"(omit),
    passkeys: "passkeys"(omit),
    webauthn: "webauthn"(raw_omit),
    link_id: "link_id"(omit),
    secret: "secret"(bytes_omit),
    code: "code"(omit),
    url: "url"(omit),
    expires_at: "expires_at"(omit),
    state: "state"(omit),
    approver_fingerprint: "approver_fingerprint"(omit),
    server_binding: "server_binding"(omit),
    binding_signature: "binding_signature"(bytes_omit),
    approver_device_id: "approver_device_id"(omit),
    approver_key: "approver_key"(omit),
    principal: "principal"(omit),
    vapid_public_key: "vapid_public_key"(omit),
    preferences: "preferences"(omit),
    history: "history"(omit),
});

wire_struct!(DeviceEvent {
    event: "event",
    device: "device"(omit),
    link_id: "link_id"(omit),
    platform: "platform"(omit),
    ed25519_public_key: "ed25519_public_key"(omit),
    x25519_public_key: "x25519_public_key"(omit),
    key_claim: "key_claim"(bytes_omit),
    via: "via"(omit),
    reason: "reason"(omit),
    expires_at: "expires_at"(omit),
    read: "read"(omit),
    history_total: "history_total"(omit),
});

wire_struct!(IntegrationDeviceRequest {
    action: "action",
    unique_id: "unique_id",
    device_id: "device_id"(omit),
    keep: "keep"(omit),
});

wire_struct!(IntegrationDeviceResult {
    action: "action",
    unique_id: "unique_id",
    devices: "devices"(array),
    revoked: "revoked"(omit),
});

wire_struct!(DeviceRevocation {
    device_id: "device_id",
    ed25519_public: "ed25519_public_key",
    x25519_public: "x25519_public_key",
    revoked_at: "revoked_at",
    reason: "reason"(omit),
    signer_device_id: "signer_device_id"(omit),
    signed_at: "signed_at"(omit),
    signature: "signature"(bytes_omit),
});

wire_struct!(PasskeyCertificate {
    principal: "principal",
    issuer: "issuer",
    credential_id: "credential_id",
    algorithm: "algorithm",
    public_key: "public_key"(bytes),
    rp_id: "rp_id",
    origin: "origin",
    signature: "signature"(bytes),
    chain: "chain",
});

wire_struct!(PasskeyLoginProof {
    certificate: "certificate",
    nonce: "nonce"(bytes),
    assertion: "assertion"(raw),
});

wire_struct!(HistoryHeader {
    v: "v",
    source: "source",
    target: "target",
    transfer: "transfer",
    seq: "seq",
    total: "total",
    digest: "digest",
    signature: "sig"(bytes),
});
