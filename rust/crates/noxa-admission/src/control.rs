//! Media controls (purpose "control"): short-lived, explicitly targeted
//! operations for exactly one participating device. They use the same
//! ratchet, admission and receive machinery as chat, but:
//!
//! - the manifest has scope "direct", no reference, and exactly one
//!   non-local target, whose principal is the manifest's peer (the sender's
//!   own other device is allowed: peer == sender). No implicit fanout;
//! - the server accepts a control whose single target matches its current
//!   directory state, with a deadline of at most `MAX_CONTROL_TTL` seconds,
//!   and bounds pending controls per target device;
//! - the core binding purpose is "media-key";
//! - the application body ([`ControlBody`], inside the ciphertext) binds
//!   kind, scope, epoch and expiry; receivers store an expired control's
//!   disposition and acknowledge it without delivering its data;
//! - clients never show controls in chat, activity, search, history
//!   transfer or export, and never reference them by edit or delete.

use noxa_gocompat_json::{self as json, Decode, RawMessage, Shape, decode_struct};
use noxa_olmdir::valid_text;

use crate::{Error, MAX_SAFE, Manifest, Object, Target, safe};

/// Bounds a control's admission deadline and its expiry, in seconds.
pub const MAX_CONTROL_TTL: i64 = 300;

/// Bounds a control's opaque data.
pub const MAX_CONTROL_DATA: usize = 4096;

/// Bounds one control copy's envelope on the server. The encrypted body
/// cannot be inspected, so without this a "control" label could carry
/// chat-sized ciphertext outside the chat budgets.
pub const MAX_CONTROL_ENVELOPE_BYTES: usize = 12 << 10;

/// Bounds pending (unacknowledged) controls per sender device and target
/// device, so one sender's unreadable controls can never block other
/// senders' controls to that device.
pub const MAX_PENDING_CONTROLS: usize = 64;

/// A control copy that opened a device-pair session and is still pending this
/// many seconds after its manifest deadline is cleared by server maintenance.
/// Other controls are cleared as soon as no receiver can use them any more.
pub const CONTROL_PENDING_TTL: i64 = 86400;

/// Keeps epochs safe for JavaScript (both clients accept the same range).
pub const MAX_CONTROL_EPOCH: i64 = MAX_SAFE;

/// Tolerates sender and receiver clock differences when a receiver bounds
/// `expires_at`, in seconds.
pub const CONTROL_CLOCK_SKEW: i64 = 300;

/// What a control is about (for example "call" and its id); the receiving
/// application checks it is current.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ControlScope {
    pub r#type: String,
    pub id: String,
}

/// The authenticated application body of a control.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ControlBody {
    pub kind: String,
    pub scope: ControlScope,
    pub epoch: i64,
    pub expires_at: i64,
    pub data: RawMessage,
}

decode_struct!(ControlScope {
    r#type: "type",
    id: "id"
});
decode_struct!(ControlBody {
    kind: "kind",
    scope: "scope",
    epoch: "epoch",
    expires_at: "expires_at",
    data: "data",
});

fn valid_control_word(s: &str) -> bool {
    (1..=64).contains(&s.len())
        && s.chars()
            .all(|c| matches!(c, 'a'..='z' | '0'..='9' | '-' | '_' | '.'))
}

/// The members of a JSON object with only the given names, each at most
/// once. The names are compared as they are written out: Go's decoder
/// alone would also take another case.
fn exact_keys<'a>(raw: &'a [u8], allowed: &[&str]) -> Option<Vec<(String, &'a [u8])>> {
    let Ok(Shape::Object(members)) = json::shape(raw) else {
        return None;
    };
    let exact = members.iter().enumerate().all(|(i, (name, _))| {
        allowed.contains(&name.as_str()) && members[..i].iter().all(|(seen, _)| seen != name)
    });
    exact.then_some(members)
}

/// A plain JSON integer: not null, `1.0` or `1e2`.
fn integer_literal(raw: Option<&[u8]>) -> bool {
    raw.is_some_and(|raw| {
        matches!(json::shape(raw), Ok(Shape::Number(text)) if text.iter().all(|c| !matches!(c, b'.' | b'e' | b'E')))
    })
}

fn find<'a>(members: &[(String, &'a [u8])], name: &str) -> Option<&'a [u8]> {
    members
        .iter()
        .find(|(key, _)| key == name)
        .map(|&(_, value)| value)
}

/// Validates the shape of a control body, not its expiry.
pub fn parse_control_body(body: &[u8]) -> Result<ControlBody, Error> {
    let names = ["kind", "scope", "epoch", "expires_at", "data"];
    let members = (!body.is_empty() && body.len() <= MAX_CONTROL_DATA + 1024)
        .then(|| exact_keys(body, &names))
        .flatten()
        .ok_or(Error::Invalid)?;
    let scope = find(&members, "scope").and_then(|scope| exact_keys(scope, &["type", "id"]));
    let mut b = ControlBody::default();
    if scope.is_none()
        || !integer_literal(find(&members, "epoch"))
        || !integer_literal(find(&members, "expires_at"))
        || b.decode(body).is_err()
    {
        return Err(Error::Invalid);
    }
    // The size of the data is that of its compact JSON, which is what
    // JavaScript's JSON.stringify of the parsed value gives for honest data.
    let fits =
        |data: &[u8]| json::compact(data, 1, false).is_ok_and(|c| c.len() <= MAX_CONTROL_DATA);
    if !valid_control_word(&b.kind)
        || !valid_control_word(&b.scope.r#type)
        || !valid_text(&b.scope.id)
        || b.epoch < 0
        || b.epoch > MAX_CONTROL_EPOCH
        || !safe(b.expires_at)
        || !b.data.as_deref().is_none_or(fits)
    {
        return Err(Error::Invalid);
    }
    Ok(b)
}

/// Classifies a received control body (the exact authenticated bytes):
/// "delivered", "expired", or "invalid" (malformed, or an expiry further
/// ahead than a sender may set plus clock skew). The JavaScript client
/// mirrors it exactly. The sums wrap as Go's do.
pub fn control_disposition(body: &[u8], now: i64) -> &'static str {
    let ahead = now
        .wrapping_add(MAX_CONTROL_TTL)
        .wrapping_add(CONTROL_CLOCK_SKEW);
    match parse_control_body(body) {
        Ok(b) if b.expires_at > ahead => "invalid",
        Ok(b) if b.expires_at <= now => "expired",
        Ok(_) => "delivered",
        Err(_) => "invalid",
    }
}

/// What a client keeps at rest for a control: kind, scope, epoch and
/// expiry, never the data (future media keys). Nothing for a body that is
/// not valid.
pub fn control_archive_body(body: &[u8]) -> Option<Vec<u8>> {
    let b = parse_control_body(body).ok()?;
    let mut scope = Object::new();
    scope.string("type", &b.scope.r#type);
    scope.string("id", &b.scope.id);
    let mut o = Object::new();
    o.string("kind", &b.kind);
    o.name("scope").extend_from_slice(&scope.end());
    o.int("epoch", b.epoch);
    o.int("expires_at", b.expires_at);
    Some(o.end())
}

/// Checks a control a sender is about to seal: valid, not expired, and
/// expiring within `MAX_CONTROL_TTL`. The sum wraps as Go's does.
pub fn validate_control_send(body: &[u8], now: i64) -> Result<ControlBody, Error> {
    match parse_control_body(body) {
        Ok(b) if b.expires_at > now && b.expires_at <= now.wrapping_add(MAX_CONTROL_TTL) => Ok(b),
        _ => Err(Error::Invalid),
    }
}

/// The single non-local target of a control manifest, and whether it is a
/// device of the manifest's peer. As in Go, the target is given also when
/// it is not; without one it is the empty target.
pub fn control_target(m: &Manifest) -> (Target, bool) {
    let target = (m.purpose == "control" && m.targets.len() == 2)
        .then(|| m.targets.iter().find(|t| !t.local))
        .flatten();
    match target {
        Some(t) => (t.clone(), t.principal == m.peer),
        None => (Target::default(), false),
    }
}
