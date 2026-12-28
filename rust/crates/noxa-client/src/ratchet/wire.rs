//! Wire adapters, Olm bundle/claim evidence verification (`olm_directory.go`),
//! disappearing-body helpers (`dm_disappearing.go`), and shared utilities
//! (`newClientMsgID`, `logCode`, `doorbellDrainWait`).

use std::fmt;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STD;
use noxa_admission::{
    ControlBody, ControlScope, Copy as AdmissionCopy, Manifest, Part, Receipt, Roster, Target,
};
use noxa_devicetrust::{self as devicetrust, UntrustedError};
use noxa_netproto::DmDevice;
use noxa_olmdir::{self as olmdir, Bundle, Key as DirKey};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::value::RawValue;

/// Maximum disappearing-message TTL (4 weeks in seconds, `dmDisappearMaxTTL`).
pub const DM_DISAPPEAR_MAX_TTL: i64 = 28 * 24 * 3600;

/// Replacement body of a redacted (expired) archive record.
pub const RATCHET_EXPIRED_BODY: &[u8] = br#"{"expired":true}"#;

/// Minimum spacing between doorbell-triggered drains (`doorbellDrainInterval`).
pub const DOORBELL_DRAIN_INTERVAL: Duration = Duration::from_millis(250);

/// Event type of the server's content-free pending-delivery doorbell.
pub const OLM_PENDING_EVENT: &str = "olm_pending";

/// Returns an RFC 4122 UUIDv4 string (`newClientMsgID`).
pub fn new_client_msg_id() -> String {
    let mut b = [0u8; 16];
    if getrandom::fill(&mut b).is_err() {
        return String::new();
    }
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        b[0],
        b[1],
        b[2],
        b[3],
        b[4],
        b[5],
        b[6],
        b[7],
        b[8],
        b[9],
        b[10],
        b[11],
        b[12],
        b[13],
        b[14],
        b[15],
    )
}

/// Passes only a short plain failure code (`1..=24` ASCII `[a-z0-9_-]`) to the
/// client log; anything else becomes `"unknown"` (`logCode`).
#[must_use]
pub fn log_code(code: &str) -> &str {
    if code.is_empty() || code.len() > 24 {
        return "unknown";
    }
    if code
        .bytes()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'_' || c == b'-')
    {
        code
    } else {
        "unknown"
    }
}

/// Computes how long a doorbell ring waits before draining given the elapsed
/// time since the previous drain started (`doorbellDrainWait`).
#[must_use]
pub fn doorbell_drain_wait(since_last_drain: Duration) -> Duration {
    DOORBELL_DRAIN_INTERVAL.saturating_sub(since_last_drain)
}

/// Reports whether an event frame payload is the `olm_pending` doorbell.
#[must_use]
pub fn is_olm_doorbell(payload: &[u8]) -> bool {
    #[derive(Deserialize)]
    struct Env {
        #[serde(default, rename = "type")]
        kind: String,
    }
    serde_json::from_slice::<Env>(payload).is_ok_and(|e| e.kind == OLM_PENDING_EVENT)
}

/// Reports whether `ttl` is a valid disappearing-message TTL in seconds.
#[must_use]
pub const fn valid_disappear_ttl(ttl: i64) -> bool {
    ttl > 0 && ttl <= DM_DISAPPEAR_MAX_TTL
}

/// Reads disappearing fields of a decrypted body: `(ttl, timer, expired)`.
#[must_use]
pub fn ratchet_body_disappearing(body: &[u8]) -> (i64, Option<i64>, bool) {
    #[derive(Deserialize)]
    struct DisappearingBody {
        #[serde(default)]
        ttl: i64,
        #[serde(default)]
        disappearing: Option<i64>,
        #[serde(default)]
        expired: bool,
    }
    let Ok(parsed) = serde_json::from_slice::<DisappearingBody>(body) else {
        return (0, None, false);
    };
    let ttl = if valid_disappear_ttl(parsed.ttl) {
        parsed.ttl
    } else {
        0
    };
    let timer = parsed
        .disappearing
        .filter(|&v| v == 0 || valid_disappear_ttl(v));
    (ttl, timer, parsed.expired)
}

/// Encodes a direct chat body with optional disappearing `ttl` or `timer`
/// setting change (`ratchetChatBodyWith`).
#[must_use]
pub fn ratchet_chat_body_with(text: &str, sent_at: f64, ttl: i64, timer: Option<i64>) -> Vec<u8> {
    #[derive(Serialize)]
    struct ChatBody<'a> {
        text: &'a str,
        #[serde(rename = "sentAt")]
        sent_at: f64,
        #[serde(skip_serializing_if = "is_zero_i64")]
        ttl: i64,
        #[serde(skip_serializing_if = "Option::is_none")]
        disappearing: Option<i64>,
    }
    serde_json::to_vec(&ChatBody {
        text,
        sent_at,
        ttl,
        disappearing: timer,
    })
    .unwrap_or_else(|_| b"{}".to_vec())
}

/// Replaces the `body` field of an archive JSON object with `{"expired":true}`
/// while keeping every other archive field (`ratchetRedactedArchive`).
pub fn ratchet_redacted_archive(archive: &[u8]) -> Result<Vec<u8>, serde_json::Error> {
    let mut val: serde_json::Map<String, serde_json::Value> = serde_json::from_slice(archive)?;
    let expired: serde_json::Value = serde_json::from_slice(RATCHET_EXPIRED_BODY)?;
    val.insert("body".to_owned(), expired);
    serde_json::to_vec(&val)
}

// --- Olm bundle / claim evidence verification (`client/olm_directory.go`) ---

/// Independently known values a signed Olm bundle must match.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OlmTrustExpectation {
    pub signing_key: Vec<u8>,
    pub server: String,
    pub principal: String,
    pub device: String,
    pub account_epoch: i64,
    pub identity: String,
}

/// Error returned when Olm bundle evidence or a reserved claim fails checks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OlmEvidenceError;

impl fmt::Display for OlmEvidenceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("invalid Olm bundle evidence")
    }
}

impl std::error::Error for OlmEvidenceError {}

/// Verifies a peer's Olm claim against a pinned root signing/encryption key
/// and current device list (`verifyOlmClaim`).
#[allow(clippy::too_many_arguments)]
pub fn verify_olm_claim(
    b: &Bundle,
    server: &str,
    principal: &str,
    device: &str,
    pinned_olm_identity: &str,
    key_id: &str,
    root: &[u8],
    root_x: [u8; 32],
    current: &[DmDevice],
    now_unix: i64,
) -> Result<DirKey, String> {
    let devices = devicetrust::verify(principal, root, root_x, current)
        .map_err(|e: UntrustedError| e.to_string())?;
    for d in &devices {
        if d.id == device {
            return b
                .verify_claim(
                    &d.signing,
                    server,
                    principal,
                    device,
                    pinned_olm_identity,
                    key_id,
                    now_unix,
                )
                .map_err(|e| e.to_string());
        }
    }
    Err(UntrustedError.to_string())
}

/// Authenticates retained signed account evidence (an admitted delivery's
/// source bundle) without publication TTL (`verifyOlmBundleEvidence`).
pub fn verify_olm_bundle_evidence(
    b: &Bundle,
    x: &OlmTrustExpectation,
) -> Result<(), OlmEvidenceError> {
    if x.signing_key.len() != 32
        || x.identity.is_empty()
        || b.account_epoch != x.account_epoch
        || b.identity != x.identity
    {
        return Err(OlmEvidenceError);
    }
    b.verify_evidence(&x.signing_key, &x.server, &x.principal, &x.device)
        .map_err(|_| OlmEvidenceError)
}

/// Checks a fresh directory claim response for a request reserved locally with
/// `claim_until` (`verifyReservedClaim`).
pub fn verify_reserved_claim(
    b: Option<&Bundle>,
    x: &OlmTrustExpectation,
    key_id: &str,
    claim_until: i64,
    now_unix: i64,
) -> Result<DirKey, OlmEvidenceError> {
    let Some(b) = b else {
        return Err(OlmEvidenceError);
    };
    if x.signing_key.len() != 32
        || x.identity.is_empty()
        || b.account_epoch != x.account_epoch
        || b.identity != x.identity
    {
        return Err(OlmEvidenceError);
    }
    b.verify_reserved_claim(
        &x.signing_key,
        &x.server,
        &x.principal,
        &x.device,
        &x.identity,
        key_id,
        claim_until,
        now_unix,
    )
    .map_err(|_| OlmEvidenceError)
}

// --- Serde wire adapters matching Go's encoding/json ---

pub(crate) fn is_false(b: &bool) -> bool {
    !*b
}

pub(crate) fn is_zero_i64(v: &i64) -> bool {
    *v == 0
}

pub(crate) fn null_as_empty_vec<'de, D, T>(d: D) -> Result<Vec<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    Ok(Option::<Vec<T>>::deserialize(d)?.unwrap_or_default())
}

pub(crate) mod bytes_b64 {
    use super::*;

    pub(crate) fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<u8>, D::Error> {
        let opt: Option<String> = Option::deserialize(d)?;
        match opt {
            None => Ok(Vec::new()),
            Some(s) => BASE64_STD.decode(s).map_err(serde::de::Error::custom),
        }
    }
}

/// Serializes `Vec<u8>` as raw inline JSON (or `null` when empty), matching
/// Go's `json.RawMessage`.
pub(crate) mod raw_json {
    use super::*;

    pub(crate) fn serialize<S: Serializer>(bytes: &[u8], s: S) -> Result<S::Ok, S::Error> {
        if bytes.is_empty() {
            return s.serialize_none();
        }
        let text = std::str::from_utf8(bytes).map_err(serde::ser::Error::custom)?;
        let raw = RawValue::from_string(text.to_owned()).map_err(serde::ser::Error::custom)?;
        raw.serialize(s)
    }

    pub(crate) fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<u8>, D::Error> {
        let opt: Option<Box<RawValue>> = Option::deserialize(d)?;
        match opt {
            None => Ok(Vec::new()),
            Some(raw) => Ok(raw.get().as_bytes().to_vec()),
        }
    }
}

#[derive(Serialize, Deserialize)]
pub(crate) struct WireRoster {
    pub(crate) principal: String,
    pub(crate) version: i64,
}

impl From<&Roster> for WireRoster {
    fn from(r: &Roster) -> Self {
        Self {
            principal: r.principal.clone(),
            version: r.version,
        }
    }
}

impl From<WireRoster> for Roster {
    fn from(w: WireRoster) -> Self {
        Self {
            principal: w.principal,
            version: w.version,
        }
    }
}

#[derive(Serialize, Deserialize)]
pub(crate) struct WireTarget {
    pub(crate) principal: String,
    pub(crate) device: String,
    pub(crate) account_epoch: i64,
    pub(crate) identity: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub(crate) local: bool,
}

impl From<&Target> for WireTarget {
    fn from(t: &Target) -> Self {
        Self {
            principal: t.principal.clone(),
            device: t.device.clone(),
            account_epoch: t.account_epoch,
            identity: t.identity.clone(),
            local: t.local,
        }
    }
}

impl From<WireTarget> for Target {
    fn from(w: WireTarget) -> Self {
        Self {
            principal: w.principal,
            device: w.device,
            account_epoch: w.account_epoch,
            identity: w.identity,
            local: w.local,
        }
    }
}

#[derive(Serialize, Deserialize)]
pub(crate) struct WirePart {
    pub(crate) digest: String,
    pub(crate) length: i64,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct WireManifest {
    #[serde(default)]
    pub(crate) version: String,
    #[serde(default)]
    pub(crate) server: String,
    #[serde(default)]
    pub(crate) sender: String,
    #[serde(default)]
    pub(crate) device: String,
    #[serde(default)]
    pub(crate) account_epoch: i64,
    #[serde(default)]
    pub(crate) attempt_id: String,
    #[serde(default)]
    pub(crate) logical_id: String,
    #[serde(default)]
    pub(crate) purpose: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub(crate) reference: String,
    #[serde(default)]
    pub(crate) scope: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub(crate) peer: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub(crate) conversation: String,
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub(crate) revision: i64,
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub(crate) epoch: i64,
    #[serde(default)]
    pub(crate) deadline: i64,
    #[serde(default, deserialize_with = "null_as_empty_vec")]
    pub(crate) rosters: Vec<WireRoster>,
    #[serde(default, deserialize_with = "null_as_empty_vec")]
    pub(crate) targets: Vec<WireTarget>,
    #[serde(default, deserialize_with = "null_as_empty_vec")]
    pub(crate) parts: Vec<WirePart>,
}

impl From<WireManifest> for Manifest {
    fn from(w: WireManifest) -> Self {
        Self {
            version: w.version,
            server: w.server,
            sender: w.sender,
            device: w.device,
            account_epoch: w.account_epoch,
            attempt_id: w.attempt_id,
            logical_id: w.logical_id,
            purpose: w.purpose,
            reference: w.reference,
            scope: w.scope,
            peer: w.peer,
            conversation: w.conversation,
            revision: w.revision,
            epoch: w.epoch,
            deadline: w.deadline,
            rosters: w.rosters.into_iter().map(Into::into).collect(),
            targets: w.targets.into_iter().map(Into::into).collect(),
            parts: w
                .parts
                .into_iter()
                .map(|p| Part {
                    digest: p.digest,
                    length: p.length,
                })
                .collect(),
        }
    }
}

#[derive(Serialize, Deserialize)]
pub(crate) struct WireCopy {
    #[serde(default)]
    pub(crate) principal: String,
    #[serde(default)]
    pub(crate) device: String,
    #[serde(default)]
    pub(crate) account_epoch: i64,
    #[serde(default)]
    pub(crate) session_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub(crate) claim_id: String,
    #[serde(default, with = "raw_json")]
    pub(crate) envelope: Vec<u8>,
}

impl From<WireCopy> for AdmissionCopy {
    fn from(w: WireCopy) -> Self {
        Self {
            principal: w.principal,
            device: w.device,
            account_epoch: w.account_epoch,
            session_id: w.session_id,
            claim_id: w.claim_id,
            envelope: if w.envelope.is_empty() {
                None
            } else {
                Some(w.envelope)
            },
        }
    }
}

#[derive(Serialize, Deserialize)]
pub(crate) struct WireReceipt {
    #[serde(default)]
    pub(crate) state: String,
    #[serde(default)]
    pub(crate) attempt_id: String,
    #[serde(default)]
    pub(crate) digest: String,
    #[serde(default)]
    pub(crate) server: String,
    #[serde(default)]
    pub(crate) account_epoch: i64,
    #[serde(default)]
    pub(crate) logical_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub(crate) message_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub(crate) reason: String,
}

impl From<&Receipt> for WireReceipt {
    fn from(r: &Receipt) -> Self {
        Self {
            state: r.state.clone(),
            attempt_id: r.attempt_id.clone(),
            digest: r.digest.clone(),
            server: r.server.clone(),
            account_epoch: r.account_epoch,
            logical_id: r.logical_id.clone(),
            message_id: r.message_id.clone(),
            reason: r.reason.clone(),
        }
    }
}

impl From<WireReceipt> for Receipt {
    fn from(w: WireReceipt) -> Self {
        Self {
            state: w.state,
            attempt_id: w.attempt_id,
            digest: w.digest,
            server: w.server,
            account_epoch: w.account_epoch,
            logical_id: w.logical_id,
            message_id: w.message_id,
            reason: w.reason,
        }
    }
}

pub(crate) mod serde_opt_receipt {
    use super::*;

    pub(crate) fn serialize<S: Serializer>(r: &Option<Receipt>, s: S) -> Result<S::Ok, S::Error> {
        match r {
            Some(r) => WireReceipt::from(r).serialize(s),
            None => s.serialize_none(),
        }
    }

    pub(crate) fn deserialize<'de, D: Deserializer<'de>>(
        d: D,
    ) -> Result<Option<Receipt>, D::Error> {
        let opt: Option<WireReceipt> = Option::deserialize(d)?;
        Ok(opt.map(Into::into))
    }
}

#[derive(Serialize, Deserialize)]
pub(crate) struct WireControlScope {
    #[serde(default, rename = "type")]
    pub(crate) kind: String,
    #[serde(default)]
    pub(crate) id: String,
}

impl From<&ControlScope> for WireControlScope {
    fn from(s: &ControlScope) -> Self {
        Self {
            kind: s.r#type.clone(),
            id: s.id.clone(),
        }
    }
}

impl From<WireControlScope> for ControlScope {
    fn from(w: WireControlScope) -> Self {
        Self {
            r#type: w.kind,
            id: w.id,
        }
    }
}

pub(crate) mod serde_control_scope {
    use super::*;

    pub(crate) fn serialize<S: Serializer>(c: &ControlScope, s: S) -> Result<S::Ok, S::Error> {
        WireControlScope::from(c).serialize(s)
    }

    pub(crate) fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<ControlScope, D::Error> {
        Ok(WireControlScope::deserialize(d)?.into())
    }
}

/// Serializes `ControlBody` matching Go's `json.Marshal(admission.ControlBody)`.
pub(crate) fn encode_control_body(b: &ControlBody) -> Result<Vec<u8>, serde_json::Error> {
    #[derive(Serialize)]
    struct WireBody<'a> {
        kind: &'a str,
        scope: WireControlScope,
        epoch: i64,
        expires_at: i64,
        #[serde(skip_serializing_if = "Vec::is_empty", with = "raw_json")]
        data: Vec<u8>,
    }
    serde_json::to_vec(&WireBody {
        kind: &b.kind,
        scope: WireControlScope::from(&b.scope),
        epoch: b.epoch,
        expires_at: b.expires_at,
        data: b.data.clone().unwrap_or_default(),
    })
}

/// Helper to deserialize `admission::Receipt` from JSON bytes.
pub(crate) fn decode_receipt_json(data: &[u8]) -> Result<Receipt, serde_json::Error> {
    let w: WireReceipt = serde_json::from_slice(data)?;
    Ok(w.into())
}

/// Helper to deserialize `olmdir::Bundle` / `olmdir::Reset` / `OlmDirectoryRequest`.
pub(crate) fn encode_directory_request_json(
    req: &noxa_netproto::OlmDirectoryRequest,
) -> Result<Vec<u8>, serde_json::Error> {
    #[derive(Serialize)]
    struct WireDirReq<'a> {
        #[serde(skip_serializing_if = "is_zero_i64")]
        account_epoch: i64,
        request_id: &'a str,
        #[serde(skip_serializing_if = "is_zero_i64")]
        claim_until: i64,
        action: &'a str,
        #[serde(skip_serializing_if = "str::is_empty")]
        principal: &'a str,
        #[serde(skip_serializing_if = "str::is_empty")]
        device_id: &'a str,
        #[serde(skip_serializing_if = "Option::is_none")]
        bundle: Option<&'a Bundle>,
    }
    serde_json::to_vec(&WireDirReq {
        account_epoch: req.account_epoch,
        request_id: &req.request_id,
        claim_until: req.claim_until,
        action: &req.action,
        principal: &req.principal,
        device_id: &req.device_id,
        bundle: req.bundle.as_ref(),
    })
}

pub(crate) fn decode_directory_request_json(
    data: &[u8],
) -> Result<noxa_netproto::OlmDirectoryRequest, serde_json::Error> {
    #[derive(Deserialize)]
    struct WireDirReq {
        #[serde(default)]
        account_epoch: i64,
        #[serde(default)]
        request_id: String,
        #[serde(default)]
        claim_until: i64,
        #[serde(default)]
        action: String,
        #[serde(default)]
        principal: String,
        #[serde(default)]
        device_id: String,
        #[serde(default)]
        bundle: Option<Bundle>,
    }
    let w: WireDirReq = serde_json::from_slice(data)?;
    Ok(noxa_netproto::OlmDirectoryRequest {
        account_epoch: w.account_epoch,
        request_id: w.request_id,
        claim_until: w.claim_until,
        action: w.action,
        principal: w.principal,
        device_id: w.device_id,
        bundle: w.bundle,
    })
}

/// Verifies `olmdir::Error` is referenced cleanly.
#[allow(dead_code)]
pub(crate) fn is_olmdir_invalid(err: &olmdir::Error) -> bool {
    *err == olmdir::Error::Invalid
}
