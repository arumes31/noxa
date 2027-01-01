//! Session-owned `noxa-olm-v1` consumer core, error taxonomy, pure protocol
//! rules, and archive redaction (port of `client/ratchet_consumer.go` and
//! `ratchetConsumer.redact` from `client/dm_disappearing.go`).

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::fmt;
use std::ops::Deref;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD_NO_PAD;
use noxa_admission::{Receipt, Target};
use noxa_e2ee_durable::{
    AccountAuthority, Error as DurableError, Handle, INBOX, Namespace, OUTBOX, OutboundRecord,
    Record, Ref, SessionContext, Snapshot, Store,
};
use noxa_e2ee_ratchet::{self as ratchet, Engine as RatchetEngine, Request, Response};
use noxa_netproto::{OlmAdmissionRequest, OlmDirectoryRequest, OlmDirectoryResult};
use noxa_olmdir::{Bundle, Reset};
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use super::control::RatchetControl;
use super::wire::{
    bytes_b64, is_false, ratchet_body_disappearing, ratchet_redacted_archive, raw_json,
    serde_opt_receipt,
};

pub const RATCHET_PROTOCOL: &str = "noxa-olm-v1";
/// Seconds before a deadline at which an unstarted attempt is aborted (and
/// later resealed), not begun.
pub const RATCHET_DEADLINE_MARGIN: i64 = 30;
/// Bounds restarts after a local CAS loss.
pub const RATCHET_LOCAL_RETRY: usize = 3;
pub const RATCHET_MAX_DIRECT: usize = 20;
pub const RATCHET_MAX_GROUP: usize = 160;
pub const RATCHET_PRE_KEYS: usize = 20;
pub const RATCHET_REFILL: usize = 10;
pub const RATCHET_RETIRE_WIN: usize = 64;
/// Delayed-delivery window after pin retirement (7 days).
pub const RATCHET_HISTORICAL_RECEIVE_WINDOW: i64 = 7 * 24 * 3600;

/// Bounds for in-memory session caches (memory-DoS protection).
pub(crate) const MAX_CLAIMS_CACHE: usize = 512;
pub(crate) const MAX_SKEWED_CACHE: usize = 512;
pub(crate) const MAX_QUARANTINE_ENTRIES: usize = 4096;
pub(crate) const MAX_RETIRED_CACHE: usize = 8192;
pub(crate) const MAX_UNRETIRABLE_CACHE: usize = 4096;
pub(crate) const MAX_RECEIVE_LOGGED: usize = 512;

/// Server transport identifiers. Opaque strings (UUIDs), never coerced into
/// legacy numeric message IDs.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RatchetTransport {
    #[serde(
        default,
        rename = "message_id",
        skip_serializing_if = "String::is_empty"
    )]
    pub message: String,
    #[serde(
        default,
        rename = "attempt_id",
        skip_serializing_if = "String::is_empty"
    )]
    pub attempt: String,
    #[serde(
        default,
        rename = "delivery_id",
        skip_serializing_if = "String::is_empty"
    )]
    pub delivery: String,
}

fn is_zero_f64(v: &f64) -> bool {
    *v == 0.0
}

/// One authoritative archive entry (own send or receipt).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RatchetRecord {
    #[serde(default)]
    pub protocol: String,
    #[serde(default)]
    pub provenance: String,
    #[serde(default)]
    pub sender: String,
    #[serde(default)]
    pub sender_device: String,
    #[serde(default)]
    pub logical_id: String,
    #[serde(default)]
    pub key: String,
    #[serde(default)]
    pub scope: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub peer: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub conversation: String,
    #[serde(default)]
    pub purpose: String,
    /// A control's single target device.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub device: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub reference: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub reference_key: String,
    #[serde(default, with = "raw_json")]
    pub body: Vec<u8>,
    #[serde(default)]
    pub sent_at: f64,
    /// When this device put it into its archive, by its own clock. 0 in
    /// archives of older versions.
    #[serde(default, skip_serializing_if = "is_zero_f64")]
    pub stored_at: f64,
    #[serde(default, rename = "self")]
    pub is_self: bool,
    #[serde(default)]
    pub copied: bool,
    #[serde(default)]
    pub transport: RatchetTransport,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub status: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub reason: String,
}

/// Result of one durable operation. `reused` means the logical ID already had
/// a committed operation: `record` is its ORIGINAL content.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RatchetOutcome {
    pub record: RatchetRecord,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "serde_opt_receipt"
    )]
    pub receipt: Option<Receipt>,
    #[serde(default)]
    pub reused: bool,
}

/// Truthful placeholder for a copy that could not be opened. Never ACKed and
/// never decoded as legacy.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RatchetQuarantine {
    pub id: String,
    pub sender: String,
    pub code: String,
    pub scope: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub peer: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub conversation: String,
    pub seen_at: f64,
}

/// One logical operation intent (`chat`, `edit`, `delete`, or `control`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RatchetIntent {
    pub logical_id: String,
    pub scope: String,
    pub peer: String,
    pub device: String,
    pub conversation: String,
    pub purpose: String,
    pub reference: String,
    pub body: Vec<u8>,
}

/// Coded ratchet error carrying optional committed outcome, post-commit flag,
/// retry hint, and wrapped cause description.
#[derive(Debug, Clone, PartialEq)]
pub struct RatchetError {
    pub code: String,
    pub committed: Option<Box<RatchetOutcome>>,
    pub after_commit: bool,
    pub retry_after: Option<Duration>,
    pub detail: Option<String>,
    pub durable_err: Option<DurableError>,
}

impl RatchetError {
    #[must_use]
    pub fn coded(code: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            committed: None,
            after_commit: false,
            retry_after: None,
            detail: None,
            durable_err: None,
        }
    }

    #[must_use]
    pub fn wrapped(code: impl Into<String>, detail: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            committed: None,
            after_commit: false,
            retry_after: None,
            detail: Some(detail.into()),
            durable_err: None,
        }
    }

    #[must_use]
    pub fn uncoded(detail: impl Into<String>) -> Self {
        Self {
            code: String::new(),
            committed: None,
            after_commit: false,
            retry_after: None,
            detail: Some(detail.into()),
            durable_err: None,
        }
    }

    #[must_use]
    pub fn from_durable(err: DurableError) -> Self {
        let code = durable_error_code(&err).to_owned();
        let detail = err.to_string();
        Self {
            code,
            committed: None,
            after_commit: false,
            retry_after: None,
            detail: Some(detail),
            durable_err: Some(err),
        }
    }

    #[must_use]
    pub fn is_durable_exhausted(&self) -> bool {
        self.durable_err == Some(DurableError::Exhausted)
    }

    #[must_use]
    pub fn code(&self) -> &str {
        &self.code
    }

    #[must_use]
    pub fn detail_text(&self) -> String {
        if !self.code.is_empty() {
            if let Some(ref d) = self.detail {
                return format!("{}: {d}", self.code);
            }
            return format!("ratchet: {}", self.code);
        }
        self.detail
            .clone()
            .unwrap_or_else(|| "ratchet: ".to_owned())
    }
}

impl fmt::Display for RatchetError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if !self.code.is_empty() {
            write!(f, "ratchet: {}", self.code)
        } else if let Some(ref d) = self.detail {
            f.write_str(d)
        } else {
            f.write_str("ratchet: ")
        }
    }
}

impl std::error::Error for RatchetError {}

impl From<DurableError> for RatchetError {
    fn from(err: DurableError) -> Self {
        Self::from_durable(err)
    }
}

/// Constructs a coded [`RatchetError`] (`rfail`).
#[must_use]
pub fn rfail(code: &str) -> RatchetError {
    RatchetError::coded(code)
}

/// Maps a [`DurableError`] to its canonical string code.
#[must_use]
pub fn durable_error_code(err: &DurableError) -> &'static str {
    match err {
        DurableError::Conflict => "conflict",
        DurableError::Fenced => "fenced",
        DurableError::Revoked => "revoked",
        DurableError::Invalid => "invalid",
        DurableError::Exhausted => "exhausted",
        DurableError::Corrupt => "corrupt",
        DurableError::Unavailable => "unavailable",
        DurableError::InUse => "in_use",
        DurableError::Backend(_) => "",
    }
}

/// Extracts the string code of a [`RatchetError`] (`""` if uncoded).
#[must_use]
pub fn ratchet_code(err: &RatchetError) -> &str {
    err.code()
}

/// Returns the code plus wrapped cause for logs (`ratchetDetail`).
#[must_use]
pub fn ratchet_detail(err: &RatchetError) -> String {
    err.detail_text()
}

/// Relabels a claim answered `"exhausted"` as `"device_unpublished"`.
#[must_use]
pub fn ratchet_claim_error(err: RatchetError) -> RatchetError {
    if err.code() == "exhausted" {
        RatchetError::wrapped("device_unpublished", err.to_string())
    } else {
        err
    }
}

/// Truncates a principal for logs without splitting UTF-8 boundaries
/// (`ratchetShortID`).
#[must_use]
pub fn ratchet_short_id(principal: &str) -> String {
    principal.chars().take(8).collect()
}

/// Attaches a committed [`RatchetOutcome`] to an error if not already present.
#[must_use]
pub fn with_committed(mut err: RatchetError, out: RatchetOutcome) -> RatchetError {
    if err.committed.is_none() {
        err.committed = Some(Box::new(out));
    }
    err
}

/// Deterministic receive error codes that a retry cannot fix (quarantined).
#[must_use]
pub fn is_deterministic_receive_code(code: &str) -> bool {
    matches!(
        code,
        "invalid"
            | "unauthenticated"
            | "invalid_evidence"
            | "lost_key"
            | "fenced_copy"
            | "untrusted_device"
            | "revoked"
            | "account_changed"
            | "identity_changed"
            | "legacy_session"
            | "session_mismatch"
            | "digest_mismatch"
    )
}

/// Transient receive error codes that should be retried on the next drain.
#[must_use]
pub fn is_transient_receive_code(code: &str) -> bool {
    matches!(
        code,
        "core_unavailable"
            | "fenced"
            | "rate-limit"
            | "unavailable"
            | "conflict"
            | "aborted"
            | "local_conflict"
    )
}

/// Runs one verification/crypto stage; known codes pass through, anything else
/// becomes `code` (`ratchetDeterministic`).
pub fn ratchet_deterministic<T, F>(code: &str, work: F) -> Result<T, RatchetError>
where
    F: FnOnce() -> Result<T, RatchetError>,
{
    match work() {
        Ok(v) => Ok(v),
        Err(err) => {
            let c = err.code();
            if is_deterministic_receive_code(c) || is_transient_receive_code(c) {
                Err(err)
            } else {
                Err(RatchetError::wrapped(code, err.to_string()))
            }
        }
    }
}

/// Classifies a receive failure: `"retry"`, `"skip"` (another consumer of this
/// namespace committed the same delivery), or `"quarantine"`.
#[must_use]
pub fn ratchet_receive_disposition(code: &str, committed_elsewhere: bool) -> &'static str {
    if !is_deterministic_receive_code(code) {
        return "retry";
    }
    if committed_elsewhere && (code == "lost_key" || code == "unauthenticated") {
        return "skip";
    }
    "quarantine"
}

/// Reports whether `c` is a Unicode General Category `Cf` (Format) codepoint.
fn is_unicode_format_char(c: char) -> bool {
    let u = c as u32;
    matches!(
        u,
        0x00AD
            | 0x0600..=0x0605
            | 0x061C
            | 0x06DD
            | 0x070F
            | 0x0890..=0x0891
            | 0x08E2
            | 0x180E
            | 0x200B..=0x200F
            | 0x202A..=0x202E
            | 0x2060..=0x2064
            | 0x2066..=0x206F
            | 0xFEFF
            | 0xFFF9..=0xFFFB
            | 0x110BD
            | 0x110CD
            | 0x13430..=0x1343F
            | 0x1BCA0..=0x1BCA3
            | 0x1D173..=0x1D17A
            | 0xE0001
            | 0xE0020..=0xE007F
    )
}

/// Validates a delivery ID (`ratchetValidDeliveryID`).
#[must_use]
pub fn ratchet_valid_delivery_id(id: &str) -> bool {
    if id.is_empty() || id.len() > 512 {
        return false;
    }
    !id.chars()
        .any(|c| c.is_control() || is_unicode_format_char(c))
}

/// Where a later round may start once every delivery up to `id` is settled, or
/// `None` for an ID that says nothing about the order: older servers use random
/// ones. IDs are "z", the time in microseconds as 16 hex digits, "-" and a UUID.
/// Messages that are accepted at the same time can become visible in another
/// order, so the last minute is asked for again.
#[must_use]
pub(crate) fn ratchet_round_start(id: &str) -> Option<String> {
    let (place, rest) = id.strip_prefix('z')?.split_at_checked(16)?;
    let hex = |b: u8| matches!(b, b'0'..=b'9' | b'a'..=b'f');
    if !rest.starts_with('-') || !place.bytes().all(hex) {
        return None;
    }
    let place = u64::from_str_radix(place, 16).ok()?;
    Some(format!("z{:016x}", place.saturating_sub(60_000_000)))
}

/// Encodes `v` as compact JSON without HTML escaping (`ratchetJSON`).
#[must_use]
pub fn ratchet_json<T: Serialize>(v: &T) -> Vec<u8> {
    serde_json::to_vec(v).unwrap_or_default()
}

/// Collision-free UI/semantic key for one sender's logical message ID
/// (`ratchetSemanticKey`).
#[must_use]
pub fn ratchet_semantic_key(sender: &str, logical_id: &str) -> String {
    String::from_utf8(ratchet_json(&[RATCHET_PROTOCOL, sender, logical_id]))
        .expect("JSON of UTF-8 strings is UTF-8")
}

/// Enforces `direct <= 20` and `group <= 160` non-empty target lists.
pub fn ratchet_check_fanout(scope: &str, targets: &[Target]) -> Result<(), RatchetError> {
    let limit = if scope == "group" {
        RATCHET_MAX_GROUP
    } else {
        RATCHET_MAX_DIRECT
    };
    if targets.is_empty() || targets.len() > limit {
        return Err(rfail("fanout_limit"));
    }
    Ok(())
}

/// Keeps the newest attempt per logical ID ordered by `(epoch, sequence)`.
#[must_use]
pub fn ratchet_latest_attempts<F>(ids: &[String], logical: F) -> Vec<String>
where
    F: Fn(&str) -> String,
{
    let order = |id: &str| -> (i64, i64) {
        let (e, s) = id.split_once(':').unwrap_or((id, ""));
        (e.parse::<i64>().unwrap_or(0), s.parse::<i64>().unwrap_or(0))
    };
    let mut sorted = ids.to_vec();
    sorted.sort_by_key(|a| order(a));
    let mut latest: HashMap<String, String> = HashMap::new();
    let mut keys: Vec<String> = Vec::new();
    for id in sorted {
        let l = logical(&id);
        if !latest.contains_key(&l) {
            keys.push(l.clone());
        }
        latest.insert(l, id);
    }
    keys.into_iter().filter_map(|k| latest.remove(&k)).collect()
}

/// Reads the recipient one-time key from an Olm v1 prekey message (version 3,
/// protobuf field 1). Only selects a local obligation; the core authenticates.
pub fn ratchet_initial_one_time_key(body: &str) -> Result<String, RatchetError> {
    if body.is_empty() || body.len() > 8192 {
        return Err(rfail("invalid"));
    }
    let trimmed = body.trim_end_matches('=');
    let raw = STANDARD_NO_PAD
        .decode(trimmed)
        .map_err(|_| rfail("invalid"))?;
    if raw.len() < 35 || raw[0] != 3 || raw[1] != 0x0a || raw[2] != 32 {
        return Err(rfail("invalid"));
    }
    Ok(STANDARD_NO_PAD.encode(&raw[3..35]))
}

/// Reports whether a committed record carries the intent's content (scope,
/// destination, purpose, reference, body ignoring `sentAt`).
#[must_use]
pub fn ratchet_same_content(r: &RatchetRecord, intent: &RatchetIntent) -> bool {
    let purpose = if intent.purpose.is_empty() {
        "chat"
    } else {
        intent.purpose.as_str()
    };
    let (dest, got) = if intent.scope == "group" {
        (intent.conversation.as_str(), r.conversation.as_str())
    } else {
        (intent.peer.as_str(), r.peer.as_str())
    };
    let norm = |b: &[u8]| -> Vec<u8> {
        match serde_json::from_slice::<BTreeMap<String, serde_json::Value>>(b) {
            Ok(mut map) => {
                map.remove("sentAt");
                ratchet_json(&map)
            }
            Err(_) => b.to_vec(),
        }
    };
    r.scope == intent.scope
        && got == dest
        && r.purpose == purpose
        && r.reference == intent.reference
        && norm(&r.body) == norm(&intent.body)
}

/// Extracts `sentAt` from a JSON body, falling back to `fallback`.
#[must_use]
pub fn ratchet_body_sent_at(body: &[u8], fallback: f64) -> f64 {
    #[derive(Deserialize)]
    struct SentAtBody {
        #[serde(rename = "sentAt")]
        sent_at: Option<serde_json::Number>,
    }
    if let Ok(parsed) = serde_json::from_slice::<SentAtBody>(body)
        && let Some(num) = parsed.sent_at
        && let Some(f) = num.as_f64()
        && f > 0.0
    {
        return f;
    }
    fallback
}

/// Extracts `text` from a JSON body (`""` if absent or invalid).
#[must_use]
pub fn ratchet_body_text(body: &[u8]) -> String {
    #[derive(Deserialize)]
    struct TextBody {
        #[serde(default)]
        text: String,
    }
    serde_json::from_slice::<TextBody>(body)
        .map(|b| b.text)
        .unwrap_or_default()
}

// --- Clean Dependency Traits & Store Wrapper ---

/// Reference to a durable store (either direct [`Store`] or shared [`Handle`]).
#[derive(Clone)]
pub enum RatchetStore {
    Direct(Arc<Store>),
    Shared(Arc<Handle>),
}

impl Deref for RatchetStore {
    type Target = Store;

    fn deref(&self) -> &Self::Target {
        match self {
            Self::Direct(s) => s,
            Self::Shared(h) => h,
        }
    }
}

impl From<Arc<Store>> for RatchetStore {
    fn from(s: Arc<Store>) -> Self {
        Self::Direct(s)
    }
}

impl From<Arc<Handle>> for RatchetStore {
    fn from(h: Arc<Handle>) -> Self {
        Self::Shared(h)
    }
}

/// Stateless Olm ratchet core boundary (`ratchet.Engine`).
pub trait RatchetCore: Send + Sync {
    fn apply(&self, req: &Request) -> Result<Response, ratchet::Error>;
}

impl RatchetCore for RatchetEngine {
    fn apply(&self, req: &Request) -> Result<Response, ratchet::Error> {
        RatchetEngine::apply(self, req)
    }
}

/// Transport client for Olm admission (`202`/`203`) and directory (`200`/`201`)
/// requests.
pub trait RatchetTransportClient: Send + Sync {
    fn admission(&self, req: OlmAdmissionRequest) -> Result<Vec<u8>, RatchetError>;
    fn directory(&self, req: OlmDirectoryRequest) -> Result<OlmDirectoryResult, RatchetError>;
}

/// Provides a peer device's pinned noXa Ed25519 signing key.
pub trait RatchetDeviceKeyProvider: Send + Sync {
    /// When `fresh` is `true`, implementations MUST bypass cached device lists.
    fn device_key(
        &self,
        principal: &str,
        device: &str,
        fresh: bool,
    ) -> Result<[u8; 32], RatchetError>;
}

/// Signs Olm directory bundles and (optionally) account reset transitions with
/// this device's noXa Ed25519 private key.
pub trait RatchetSigner: Send + Sync {
    fn sign_bundle(&self, bundle: Bundle) -> Result<Bundle, RatchetError>;
    fn sign_reset(&self, _reset: Reset) -> Result<Reset, RatchetError> {
        Err(rfail("unavailable"))
    }
    /// Public half of the device's noXa signing key (`None` if recovery is unavailable).
    fn own_key(&self) -> Option<[u8; 32]> {
        None
    }
}

/// Optional durable trust-reset confirmation store for confirmed contact
/// identity changes.
pub trait RatchetTrustResetStore: Send + Sync {
    /// Returns `Some(token)` when `principal` has an explicitly confirmed
    /// identity change whose ratchet trust reset has not yet been applied.
    fn trust_reset(&self, principal: &str) -> Result<Option<String>, RatchetError>;
    /// Clears exactly `token` once the newly fetched key is pinned.
    fn trust_reset_done(&self, principal: &str, token: &str) -> Result<(), RatchetError>;
}

pub type AssertCurrentFn = Arc<dyn Fn() -> Result<(), String> + Send + Sync>;
pub type StoreFullFn = Arc<dyn Fn() + Send + Sync>;
pub type ClockFn = Arc<dyn Fn() -> SystemTime + Send + Sync>;
pub type BeforeCommitFn = Arc<dyn Fn(&Namespace) -> Result<(), RatchetError> + Send + Sync>;
pub type ProjectorFn = Arc<dyn Fn(RatchetRecord, bool) + Send + Sync>;
pub type ControlHandlerFn = Arc<dyn Fn(RatchetControl) + Send + Sync>;

/// Construction dependencies for [`RatchetConsumer`].
pub struct RatchetDeps {
    pub store: RatchetStore,
    pub core: Arc<dyn RatchetCore>,
    pub namespace: Namespace,
    pub transport: Arc<dyn RatchetTransportClient>,
    pub device_keys: Arc<dyn RatchetDeviceKeyProvider>,
    pub signer: Arc<dyn RatchetSigner>,
    pub assert_current: AssertCurrentFn,
    pub trust_reset: Option<Arc<dyn RatchetTrustResetStore>>,
    pub store_full: Option<StoreFullFn>,
    /// Attempt TTL in seconds (0 defaults to 300; valid range `35..=3000`).
    pub attempt_ttl: i64,
    /// Readiness refresh interval (zero defaults to 1 hour).
    pub refresh_every: Duration,
    /// Clock source (defaults to `SystemTime::now`).
    pub now: Option<ClockFn>,
    /// Optional test seam invoked just before `CommitAttempt`.
    pub before_commit: Option<BeforeCommitFn>,
}

// --- Internal state structs ---

#[derive(Debug, Clone)]
pub(crate) struct RatchetReadiness {
    pub(crate) identity: String,
    // Mirrors Go `ratchetReadiness.epoch`, which is recorded but not read yet.
    #[allow(dead_code)]
    pub(crate) epoch: i64,
    pub(crate) expires_at: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct RatchetPin {
    pub(crate) epoch: i64,
    pub(crate) identity: String,
    pub(crate) signing: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct RatchetHistoryPin {
    #[serde(flatten)]
    pub(crate) pin: RatchetPin,
    pub(crate) retired_at: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct RatchetTrustValue {
    pub(crate) principal: String,
    pub(crate) device: String,
    pub(crate) noxa: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) pin: Option<RatchetPin>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) history: Vec<RatchetHistoryPin>,
}

#[derive(Debug, Clone)]
pub(crate) struct RatchetTrusted {
    pub(crate) id: String,
    pub(crate) key: [u8; 32],
    pub(crate) pin: Option<RatchetPin>,
    pub(crate) history: Vec<RatchetHistoryPin>,
}

#[derive(Debug, Clone)]
pub(crate) struct RatchetKeptClaim {
    pub(crate) id: String,
    pub(crate) key: String,
    pub(crate) until: i64,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub(crate) struct RatchetLogical {
    #[serde(default, rename = "AttemptID")]
    pub(crate) attempt_id: String,
    #[serde(default, rename = "State")]
    pub(crate) state: String,
}

/// Hashable index key derived from [`SessionContext`].
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct SessionContextKey {
    local_account_id: String,
    local_epoch: i64,
    peer_epoch: i64,
    peer_principal: String,
    peer_device: String,
    peer_identity: String,
    scope: String,
    protocol: String,
}

impl From<&SessionContext> for SessionContextKey {
    fn from(c: &SessionContext) -> Self {
        Self {
            local_account_id: c.local_account_id.clone(),
            local_epoch: c.local_epoch,
            peer_epoch: c.peer_epoch,
            peer_principal: c.peer_principal.clone(),
            peer_device: c.peer_device.clone(),
            peer_identity: c.peer_identity.clone(),
            scope: c.scope.clone(),
            protocol: c.protocol.clone(),
        }
    }
}

pub(crate) struct ConsumerState {
    pub(crate) ready: Option<RatchetReadiness>,
    pub(crate) ready_at: SystemTime,
    pub(crate) sticky: Option<RatchetError>,
    pub(crate) identity: String,
    pub(crate) claims: HashMap<String, RatchetKeptClaim>,
    pub(crate) skewed: HashSet<String>,
    pub(crate) projectors: Vec<ProjectorFn>,
    pub(crate) controls: Vec<ControlHandlerFn>,
    pub(crate) quarantined: HashMap<String, RatchetQuarantine>,
    pub(crate) qorder: VecDeque<String>,
    pub(crate) quarantined_controls: HashMap<String, String>,
    pub(crate) qcontrol_order: VecDeque<String>,
    pub(crate) sessions: Option<HashMap<SessionContextKey, String>>,
    pub(crate) retired: HashSet<String>,
    pub(crate) unretirable: HashSet<String>,
    pub(crate) receive_logged: HashSet<String>,
    pub(crate) store_full_noted: bool,
    /// Nothing that waits before this is new; empty: ask for everything.
    pub(crate) round_start: String,
    pub(crate) full_round_at: Option<Instant>,
}

impl Default for ConsumerState {
    fn default() -> Self {
        Self {
            ready: None,
            ready_at: UNIX_EPOCH,
            sticky: None,
            identity: String::new(),
            claims: HashMap::new(),
            skewed: HashSet::new(),
            projectors: Vec::new(),
            controls: Vec::new(),
            quarantined: HashMap::new(),
            qorder: VecDeque::new(),
            quarantined_controls: HashMap::new(),
            qcontrol_order: VecDeque::new(),
            sessions: None,
            retired: HashSet::new(),
            unretirable: HashSet::new(),
            receive_logged: HashSet::new(),
            store_full_noted: false,
            round_start: String::new(),
            full_round_at: None,
        }
    }
}

/// Session-owned `noxa-olm-v1` consumer.
pub struct RatchetConsumer {
    pub(crate) d: RatchetDeps,
    pub(crate) closed: AtomicBool,
    cancel_mu: Mutex<bool>,
    cancel_cv: Condvar,
    pub(crate) sticky_code: RwLock<String>,
    pub(crate) serial: Mutex<ConsumerState>,
    pub(crate) turns: Turns,
}

/// Who goes next, sending or fetching: each takes several round trips to the
/// server. A fetch waits for one send at most, and never goes twice in a row
/// while a send waits.
#[derive(Default)]
pub(crate) struct Turns {
    state: Mutex<TurnState>,
    free: Condvar,
}

#[derive(Default)]
struct TurnState {
    busy: bool,
    sends: usize,
    fetches: usize,
    fetched_last: bool,
}

pub(crate) struct Turn<'a>(&'a Turns);

impl Turns {
    pub(crate) fn send(&self) -> Turn<'_> {
        let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        st.sends += 1;
        let mut st = self
            .free
            .wait_while(st, |t| t.busy || (t.fetches > 0 && !t.fetched_last))
            .unwrap_or_else(PoisonError::into_inner);
        st.sends -= 1;
        (st.busy, st.fetched_last) = (true, false);
        Turn(self)
    }

    pub(crate) fn fetch(&self) -> Turn<'_> {
        let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        st.fetches += 1;
        let mut st = self
            .free
            .wait_while(st, |t| t.busy || (t.sends > 0 && t.fetched_last))
            .unwrap_or_else(PoisonError::into_inner);
        st.fetches -= 1;
        (st.busy, st.fetched_last) = (true, true);
        Turn(self)
    }
}

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        let mut st = self.0.state.lock().unwrap_or_else(PoisonError::into_inner);
        st.busy = false;
        self.0.free.notify_all();
    }
}

impl RatchetConsumer {
    /// Creates a new consumer after validating configuration bounds.
    pub fn new(mut d: RatchetDeps) -> Result<Self, RatchetError> {
        if d.attempt_ttl == 0 {
            d.attempt_ttl = 300;
        }
        if d.attempt_ttl < RATCHET_DEADLINE_MARGIN + 5 || d.attempt_ttl > 3000 {
            return Err(rfail("invalid_config"));
        }
        if d.refresh_every.is_zero() {
            d.refresh_every = Duration::from_secs(3600);
        }
        if d.now.is_none() {
            d.now = Some(Arc::new(SystemTime::now));
        }
        Ok(Self {
            d,
            closed: AtomicBool::new(false),
            cancel_mu: Mutex::new(false),
            cancel_cv: Condvar::new(),
            sticky_code: RwLock::new(String::new()),
            serial: Mutex::new(ConsumerState::default()),
            turns: Turns::default(),
        })
    }

    pub(crate) fn now_time(&self) -> SystemTime {
        match &self.d.now {
            Some(f) => f(),
            None => SystemTime::now(),
        }
    }

    pub(crate) fn now_unix(&self) -> i64 {
        self.now_time()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
    }

    pub(crate) fn now_unix_secs_f64(&self) -> f64 {
        self.now_time()
            .duration_since(UNIX_EPOCH)
            .map_or(0.0, |d| (d.as_millis() as f64) / 1000.0)
    }

    /// Returns the consumer's configured namespace.
    #[must_use]
    pub fn namespace(&self) -> &Namespace {
        &self.d.namespace
    }

    /// Returns a reference to the underlying durable store.
    #[must_use]
    pub fn store(&self) -> &Store {
        &self.d.store
    }

    /// Returns the sticky refusal code (`""` when none), without waiting on
    /// `serial`.
    #[must_use]
    pub fn sticky_code(&self) -> String {
        self.sticky_code
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Registers a projector called after each durable commit (`is_new` comes
    /// from the durable receive outcome). Views are never receipt proof.
    pub fn project(&self, fn_: ProjectorFn) {
        let mut st = self.serial.lock().unwrap_or_else(PoisonError::into_inner);
        st.projectors.push(fn_);
    }

    /// Fences the consumer, cancels in-flight sleeps, and waits for any active
    /// operation on `serial` to finish before returning.
    pub fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
        {
            let mut cancelled = self
                .cancel_mu
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            *cancelled = true;
            self.cancel_cv.notify_all();
        }
        let _guard = self.serial.lock().unwrap_or_else(PoisonError::into_inner);
    }

    /// Checks whether this consumer is still active and current.
    pub fn check(&self) -> Result<(), RatchetError> {
        if self.closed.load(Ordering::SeqCst) {
            return Err(rfail("fenced"));
        }
        if let Err(reason) = (self.d.assert_current)() {
            return Err(RatchetError::wrapped("fenced", reason));
        }
        Ok(())
    }

    pub(crate) fn note_store_full(&self, st: &mut ConsumerState, err: &RatchetError) {
        if st.store_full_noted || !err.is_durable_exhausted() {
            return;
        }
        if let Some(ref cb) = self.d.store_full {
            st.store_full_noted = true;
            cb();
        }
    }

    pub(crate) fn emit(
        &self,
        st: &ConsumerState,
        rec: RatchetRecord,
        is_new: bool,
    ) -> Result<(), RatchetError> {
        self.check()?;
        if rec.purpose == "control" {
            return self.emit_control(st, rec, is_new);
        }
        for fn_ in &st.projectors {
            let rec_clone = rec.clone();
            let cb = Arc::clone(fn_);
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
                cb(rec_clone, is_new);
            }));
            self.check()?;
        }
        Ok(())
    }

    pub(crate) fn sleep(&self, dur: Duration) -> Result<(), RatchetError> {
        let guard = self
            .cancel_mu
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if *guard {
            return Err(rfail("fenced"));
        }
        let (guard, _) = self
            .cancel_cv
            .wait_timeout_while(guard, dur, |cancelled| !*cancelled)
            .unwrap_or_else(PoisonError::into_inner);
        if *guard { Err(rfail("fenced")) } else { Ok(()) }
    }

    /// Retries a server rate limit with bounded backoff (`400ms * (i+1)`, up
    /// to 7 retries); afterwards returns the error with `retry_after = 3s`.
    pub(crate) fn net<T, F>(&self, mut f: F) -> Result<T, RatchetError>
    where
        F: FnMut() -> Result<T, RatchetError>,
    {
        for i in 0u64.. {
            self.check()?;
            match f() {
                Ok(val) => {
                    self.check()?;
                    return Ok(val);
                }
                Err(mut err) => {
                    if err.code() != "rate-limit" {
                        return Err(err);
                    }
                    if i >= 7 {
                        err.retry_after = Some(Duration::from_secs(3));
                        return Err(err);
                    }
                    let delay_ms = 400u64.saturating_mul(i.saturating_add(1));
                    self.sleep(Duration::from_millis(delay_ms))?;
                }
            }
        }
        unreachable!()
    }

    pub(crate) fn call_raw(&self, req: OlmAdmissionRequest) -> Result<Vec<u8>, RatchetError> {
        self.net(|| self.d.transport.admission(req.clone()))
    }

    pub(crate) fn call_json<T: for<'de> Deserialize<'de>>(
        &self,
        req: OlmAdmissionRequest,
    ) -> Result<T, RatchetError> {
        let data = self.call_raw(req)?;
        if data.is_empty() || data == b"null" {
            return Err(rfail("invalid"));
        }
        serde_json::from_slice(&data).map_err(|_| rfail("invalid"))
    }

    pub(crate) fn call_void(&self, req: OlmAdmissionRequest) -> Result<(), RatchetError> {
        let _ = self.call_raw(req)?;
        Ok(())
    }

    pub(crate) fn directory(
        &self,
        req: OlmDirectoryRequest,
    ) -> Result<OlmDirectoryResult, RatchetError> {
        self.net(|| self.d.transport.directory(req.clone()))
    }

    pub(crate) fn read(&self, refs: &[Ref]) -> Result<Snapshot, RatchetError> {
        self.check()?;
        let s = self.d.store.read(refs)?;
        self.check()?;
        Ok(s)
    }

    pub(crate) fn authority(&self) -> Result<AccountAuthority, RatchetError> {
        let s = self.read(&[])?;
        let a = self.d.store.account_authority(s.fence)?;
        if a.blocked || a.account_id.is_empty() || a.epoch < 1 {
            return Err(rfail("recovery_required"));
        }
        self.check()?;
        Ok(a)
    }

    pub(crate) fn handoff_raw(
        &self,
        a: &AccountAuthority,
        mut req: OlmAdmissionRequest,
    ) -> Result<Vec<u8>, RatchetError> {
        self.d.store.check_account_authority(a)?;
        req.account_epoch = a.epoch;
        self.call_raw(req)
    }

    pub(crate) fn handoff_json<T: for<'de> Deserialize<'de>>(
        &self,
        a: &AccountAuthority,
        mut req: OlmAdmissionRequest,
    ) -> Result<T, RatchetError> {
        self.d.store.check_account_authority(a)?;
        req.account_epoch = a.epoch;
        self.call_json(req)
    }

    pub(crate) fn handoff_void(
        &self,
        a: &AccountAuthority,
        mut req: OlmAdmissionRequest,
    ) -> Result<(), RatchetError> {
        self.d.store.check_account_authority(a)?;
        req.account_epoch = a.epoch;
        self.call_void(req)
    }

    /// Runs one operation against the Olm ratchet core, waiting up to 50x20ms
    /// when slots are busy. Core rejections (`"ratchet: ..."`) stay uncoded so
    /// the receive stage relabels them deterministically; environment failures
    /// become retryable `"core_unavailable"`.
    pub(crate) fn core_apply(&self, mut req: Request) -> Result<Response, RatchetError> {
        self.check()?;
        let core_key = Zeroizing::new(
            self.d
                .store
                .core_key()
                .ok_or_else(|| rfail("core_unavailable"))?,
        );
        req.key = (*core_key).clone();
        let mut last_err = None;
        for _ in 0..50 {
            match self.d.core.apply(&req) {
                Ok(resp) => {
                    self.check()?;
                    return Ok(resp);
                }
                Err(err) => {
                    if err.to_string() == "ratchet core busy" {
                        last_err = Some(err);
                        self.sleep(Duration::from_millis(20))?;
                        continue;
                    }
                    last_err = Some(err);
                    break;
                }
            }
        }
        let err = last_err.expect("loop executed at least once");
        let msg = err.to_string();
        if msg.starts_with("ratchet: ") {
            Err(RatchetError::uncoded(msg))
        } else {
            Err(RatchetError::wrapped("core_unavailable", msg))
        }
    }

    pub(crate) fn refs(&self, kind: &str) -> Result<Vec<Ref>, RatchetError> {
        let mut out = Vec::new();
        let mut after = String::new();
        loop {
            self.check()?;
            let page = self.d.store.pending_refs(kind, &after, 200)?;
            let count = page.len();
            if let Some(last) = page.last() {
                after = last.id.clone();
            }
            out.extend(page);
            if count < 200 {
                return Ok(out);
            }
        }
    }

    pub(crate) fn read_many(&self, refs: &[Ref]) -> Result<BTreeMap<Ref, Record>, RatchetError> {
        let mut out = BTreeMap::new();
        for chunk in refs.chunks(200) {
            let s = self.read(chunk)?;
            out.extend(s.records);
        }
        Ok(out)
    }

    /// Replaces the archived body of every record of `targets` (keyed by
    /// [`ratchet_semantic_key`]: the message itself and its edits) with the
    /// expired marker. Returns `(found, blocked)` where `blocked` are own sends
    /// without a terminal receipt yet (`ratchetConsumer.redact`).
    pub fn redact(
        &self,
        targets: &BTreeSet<String>,
    ) -> Result<(BTreeSet<String>, BTreeSet<String>), RatchetError> {
        let _st = self.serial.lock().unwrap_or_else(PoisonError::into_inner);
        self.check()?;
        let mut found = BTreeSet::new();
        let mut blocked = BTreeSet::new();
        for kind in [INBOX, OUTBOX] {
            let refs = self.refs(kind)?;
            let records = self.read_many(&refs)?;
            for (rref, rec_data) in records {
                let Some(archive) = ratchet_archive_of(kind, &rec_data.data) else {
                    continue;
                };
                let Ok(rec) = serde_json::from_slice::<RatchetRecord>(&archive) else {
                    continue;
                };
                if rec.scope != "direct" {
                    continue;
                }
                let key = if rec.purpose == "edit" {
                    ratchet_semantic_key(&rec.sender, &rec.reference)
                } else {
                    ratchet_semantic_key(&rec.sender, &rec.logical_id)
                };
                if !targets.contains(&key) {
                    continue;
                }
                let (_, _, done) = ratchet_body_disappearing(&rec.body);
                if done {
                    found.insert(key);
                    continue;
                }
                let Ok(redacted) = ratchet_redacted_archive(&archive) else {
                    continue;
                };
                let snap = self.read(std::slice::from_ref(&rref))?;
                match self.d.store.redact_archive(&snap, &rref, &redacted) {
                    Ok(()) => {
                        found.insert(key);
                    }
                    Err(DurableError::Conflict) => {
                        blocked.insert(key);
                    }
                    Err(err) => return Err(err.into()),
                }
            }
        }
        for k in &blocked {
            found.remove(k);
        }
        Ok((found, blocked))
    }

    /// Test helper: marks the consumer ready at a synthetic identity/epoch.
    #[doc(hidden)]
    pub fn mark_ready_for_test(&self, identity: &str, epoch: i64, expires_at: i64) {
        let mut st = self.serial.lock().unwrap_or_else(PoisonError::into_inner);
        st.ready = Some(RatchetReadiness {
            identity: identity.to_owned(),
            epoch,
            expires_at,
        });
        st.ready_at = self.now_time();
        st.identity = identity.to_owned();
    }

    /// Test helper: commits an inbox archive record into the durable store so
    /// archive-redaction tests can verify `redact` removes stored plaintext.
    #[doc(hidden)]
    pub fn seed_inbox_record_for_test(
        &self,
        delivery_id: &str,
        rec: &RatchetRecord,
    ) -> Result<(), RatchetError> {
        let _st = self.serial.lock().unwrap_or_else(PoisonError::into_inner);
        let trust_id = "test-trust";
        let session_id = "test-sess";
        let trust_ref = Ref::new(noxa_e2ee_durable::TRUST, trust_id);
        let snap0 = self.read(std::slice::from_ref(&trust_ref))?;
        self.d.store.set_trust(&snap0, trust_id, b"{}", false)?;
        let refs = [
            trust_ref,
            Ref::new(noxa_e2ee_durable::SESSION, session_id),
            Ref::new(INBOX, delivery_id),
        ];
        let snap1 = self.read(&refs)?;
        let candidate = noxa_e2ee_durable::ReceiveCandidate {
            account_id: String::new(),
            session_id: session_id.to_owned(),
            trust_id: trust_id.to_owned(),
            session: b"{}".to_vec(),
            account: Vec::new(),
            archive: ratchet_json(rec),
            envelope: b"{}".to_vec(),
            consumed_otk: String::new(),
            context: noxa_e2ee_durable::SessionContext {
                scope: noxa_e2ee_durable::DEVICE_PAIR_SCOPE.to_owned(),
                local_account_id: "local".to_owned(),
                local_epoch: 1,
                peer_principal: rec.peer.clone(),
                peer_device: "test-dev".to_owned(),
                peer_identity: "test-peer-id".to_owned(),
                peer_epoch: 1,
                protocol: RATCHET_PROTOCOL.to_owned(),
            },
        };
        let _ = self
            .d
            .store
            .commit_receive(&snap1, delivery_id, &candidate)?;
        Ok(())
    }

    /// Test helper: commits a durable pending outbound attempt for `logical_id`
    /// so `logical_state(logical_id)` returns `"pending"`, returning the
    /// committed `attempt_id`.
    #[doc(hidden)]
    pub fn seed_pending_attempt_for_test(
        &self,
        logical_id: &str,
        peer: &str,
    ) -> Result<String, RatchetError> {
        use noxa_admission::{
            Copy as AdmissionCopy, Manifest, Roster, Target, VERSION as ADMISSION_VERSION,
            expected_binding, freeze,
        };
        use noxa_e2ee_durable::{
            LOGICAL, SendCandidate, SessionClaim, SessionContext, attempt_id, session_ref,
        };
        use noxa_e2ee_ratchet::{
            Binding as RatchetBinding, Envelope as RatchetEnvelope, VERSION as RATCHET_VERSION,
        };

        let _st = self.serial.lock().unwrap_or_else(PoisonError::into_inner);
        let ns = &self.d.namespace;
        let trust_id = format!("test-trust-{peer}");
        let raw_sess_id = format!("test-sess-{logical_id}");
        let sess_ref = session_ref(&raw_sess_id);
        let trust_ref = Ref::new(noxa_e2ee_durable::TRUST, &trust_id);
        let snap0 = self.read(std::slice::from_ref(&trust_ref))?;
        self.d.store.set_trust(&snap0, &trust_id, b"{}", false)?;

        let mut m = Manifest {
            version: ADMISSION_VERSION.to_owned(),
            server: ns.server.clone(),
            sender: ns.principal.clone(),
            device: ns.device.clone(),
            account_epoch: 1,
            attempt_id: "1".to_owned(),
            logical_id: logical_id.to_owned(),
            purpose: "chat".to_owned(),
            scope: "direct".to_owned(),
            peer: peer.to_owned(),
            deadline: 1_900_000_000,
            rosters: vec![
                Roster {
                    principal: ns.principal.clone(),
                    version: 1,
                },
                Roster {
                    principal: peer.to_owned(),
                    version: 1,
                },
            ],
            targets: vec![
                Target {
                    principal: ns.principal.clone(),
                    device: ns.device.clone(),
                    account_epoch: 1,
                    identity: "local-id".to_owned(),
                    local: true,
                },
                Target {
                    principal: peer.to_owned(),
                    device: "peer-dev".to_owned(),
                    account_epoch: 1,
                    identity: "peer-id".to_owned(),
                    local: false,
                },
            ],
            ..Manifest::default()
        };
        let b = expected_binding(&m, &m.targets[1]);
        let env = RatchetEnvelope {
            version: RATCHET_VERSION.to_owned(),
            session_id: raw_sess_id.clone(),
            binding: RatchetBinding {
                server: b.server,
                conversation: b.conversation,
                sender: b.sender,
                sender_device: b.sender_device,
                recipient: b.recipient,
                recipient_device: b.recipient_device,
                message_id: b.message_id,
                purpose: b.purpose,
            },
            message: Some(br#"{"type":0,"body":"cipher"}"#.to_vec()),
        };
        let env_bytes = serde_json::to_vec(&env).map_err(|_| rfail("invalid"))?;
        let parts = freeze(
            &mut m,
            &[AdmissionCopy {
                principal: peer.to_owned(),
                device: "peer-dev".to_owned(),
                account_epoch: 1,
                session_id: raw_sess_id,
                claim_id: "claim-1".to_owned(),
                envelope: Some(env_bytes.clone()),
            }],
        )
        .map_err(|_| rfail("invalid"))?;

        let snap1 = self.read(&[
            trust_ref,
            Ref::new(noxa_e2ee_durable::SESSION, &sess_ref),
            Ref::new(LOGICAL, logical_id),
        ])?;
        let att_id = attempt_id(&m);
        let _ = self.d.store.commit_attempt(
            &snap1,
            m,
            parts,
            &[SendCandidate {
                session_id: sess_ref,
                trust_id,
                state: b"{}".to_vec(),
                envelope: env_bytes,
                context: SessionContext {
                    scope: noxa_e2ee_durable::DEVICE_PAIR_SCOPE.to_owned(),
                    local_account_id: "local".to_owned(),
                    local_epoch: 1,
                    peer_principal: peer.to_owned(),
                    peer_device: "peer-dev".to_owned(),
                    peer_identity: "peer-id".to_owned(),
                    peer_epoch: 1,
                    protocol: RATCHET_PROTOCOL.to_owned(),
                },
                claim: Some(SessionClaim {
                    claim_id: "claim-1".to_owned(),
                    claim_until: 1_900_000_000,
                }),
                ..SendCandidate::default()
            }],
            b"{}",
        )?;
        Ok(att_id)
    }

    /// Test helper: resolves a durable outbound attempt to a terminal receipt
    /// state (`"accepted"`, `"rejected"`, or `"aborted"`).
    #[doc(hidden)]
    pub fn resolve_attempt_for_test(
        &self,
        attempt_id: &str,
        logical_id: &str,
        state: &str,
    ) -> Result<(), RatchetError> {
        use noxa_admission::Receipt;
        use noxa_e2ee_durable::LOGICAL;

        let _st = self.serial.lock().unwrap_or_else(PoisonError::into_inner);
        let snap = self.read(&[Ref::new(OUTBOX, attempt_id), Ref::new(LOGICAL, logical_id)])?;
        let meta = self
            .d
            .store
            .attempt_status_request(snap.fence, attempt_id)?;
        let receipt = Receipt {
            server: meta.manifest.server,
            account_epoch: meta.manifest.account_epoch,
            attempt_id: meta.manifest.attempt_id,
            logical_id: meta.manifest.logical_id,
            digest: meta.digest,
            state: state.to_owned(),
            message_id: if state == "accepted" {
                "msg-accepted-1".to_owned()
            } else {
                String::new()
            },
            ..Receipt::default()
        };
        self.d
            .store
            .apply_attempt_result(&snap, attempt_id, &receipt)?;
        Ok(())
    }

    /// Test helper: sets the sticky error directly.
    #[doc(hidden)]
    pub fn set_sticky_for_test(&self, err: Option<RatchetError>) {
        let mut st = self.serial.lock().unwrap_or_else(PoisonError::into_inner);
        self.set_sticky(&mut st, err);
    }

    /// Test helper: sets the local identity directly.
    #[doc(hidden)]
    pub fn set_identity_for_test(&self, identity: &str) {
        let mut st = self.serial.lock().unwrap_or_else(PoisonError::into_inner);
        st.identity = identity.to_owned();
    }

    /// Test helper: invokes `emit` directly.
    #[doc(hidden)]
    pub fn emit_for_test(&self, rec: RatchetRecord, is_new: bool) -> Result<(), RatchetError> {
        let st = self.serial.lock().unwrap_or_else(PoisonError::into_inner);
        self.emit(&st, rec, is_new)
    }

    /// Test helper: exposes `seal` directly for targeted validation tests.
    #[doc(hidden)]
    pub fn seal_for_test(
        &self,
        a: &AccountAuthority,
        intent: RatchetIntent,
        reused: bool,
    ) -> Result<RatchetOutcome, RatchetError> {
        let mut st = self.serial.lock().unwrap_or_else(PoisonError::into_inner);
        self.seal(&mut st, a, intent, reused)
    }

    /// Test helper: exposes `authority` directly.
    #[doc(hidden)]
    pub fn authority_for_test(&self) -> Result<AccountAuthority, RatchetError> {
        self.authority()
    }

    /// Test helper: exposes `close_keys` directly.
    #[doc(hidden)]
    pub fn close_keys_for_test(&self, a: &AccountAuthority) -> Result<(), RatchetError> {
        let mut st = self.serial.lock().unwrap_or_else(PoisonError::into_inner);
        self.close_keys(&mut st, a)
    }

    /// Test helper: exposes `latest_publication` directly.
    #[doc(hidden)]
    pub fn latest_publication_for_test(
        &self,
        a: &AccountAuthority,
    ) -> Result<Option<Bundle>, RatchetError> {
        self.latest_publication(a)
    }
}

fn ratchet_archive_of(kind: &str, data: &[u8]) -> Option<Vec<u8>> {
    if kind == INBOX {
        #[derive(Deserialize)]
        struct Saved {
            #[serde(default, with = "bytes_b64")]
            archive: Vec<u8>,
        }
        let s: Saved = serde_json::from_slice(data).ok()?;
        if s.archive.is_empty() {
            None
        } else {
            Some(s.archive)
        }
    } else {
        let op: OutboundRecord = serde_json::from_slice(data).ok()?;
        if op.archive.is_empty() {
            None
        } else {
            Some(op.archive)
        }
    }
}

/// Inserts a key/value into a bounded `HashMap`, evicting an entry if full.
pub(crate) fn bounded_map_insert<K: Eq + std::hash::Hash + Clone, V>(
    map: &mut HashMap<K, V>,
    key: K,
    val: V,
    cap: usize,
) {
    if !map.contains_key(&key)
        && map.len() >= cap
        && let Some(evict) = map.keys().next().cloned()
    {
        map.remove(&evict);
    }
    map.insert(key, val);
}

/// Inserts a key into a bounded `HashSet`, evicting an entry if full.
pub(crate) fn bounded_set_insert<K: Eq + std::hash::Hash + Clone>(
    set: &mut HashSet<K>,
    key: K,
    cap: usize,
) {
    if !set.contains(&key)
        && set.len() >= cap
        && let Some(evict) = set.iter().next().cloned()
    {
        set.remove(&evict);
    }
    set.insert(key);
}

#[allow(dead_code)]
fn _unused_is_false_ref() {
    let _ = is_false(&false);
}
