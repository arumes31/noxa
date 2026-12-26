//! The final, inactive Olm message transaction wire: the manifest of one
//! attempt, the copies for its target devices, the payload inside a copy
//! and the media controls. Port of `internal/e2ee/admission`; the JSON is
//! byte for byte what Go reads and writes, and the error texts match Go.

mod control;
mod payload;

use std::collections::{HashMap, HashSet};
use std::fmt;

use noxa_gocompat_json::{self as json, Decode, RawMessage, Reader, Token, decode_struct};
use noxa_olmdir::valid_text;
use sha2::{Digest as _, Sha256};

pub use control::*;
pub use payload::*;

pub const VERSION: &str = "noxa-olm-admission-v1";
pub const MAX_TARGETS: usize = 160;
pub const MAX_PART_BYTES: usize = 512 << 10;
pub const MAX_WIRE_BYTES: usize = 4 << 20;
pub const MAX_ENVELOPE_BYTES: usize = 24 << 10;
pub const MAX_PARTS: usize = 8;
pub const MAX_MANIFEST_BYTES: usize = 128 << 10;

/// The largest integer JavaScript holds exactly.
const MAX_SAFE: i64 = 9007199254740991;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// Go's `ErrInvalid`.
    Invalid,
    /// An error of Go's `encoding/json`, with its text: a body or an
    /// envelope that is not JSON, or one nested too deep to write.
    Json(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Invalid => f.write_str("invalid Olm admission"),
            Error::Json(text) => f.write_str(text),
        }
    }
}

impl std::error::Error for Error {}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Roster {
    pub principal: String,
    pub version: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Target {
    pub principal: String,
    pub device: String,
    pub account_epoch: i64,
    pub identity: String,
    pub local: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Part {
    pub digest: String,
    /// Go's `int`, which has 64 bits where noXa runs.
    pub length: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Manifest {
    pub version: String,
    pub server: String,
    pub sender: String,
    pub device: String,
    pub account_epoch: i64,
    pub attempt_id: String,
    pub logical_id: String,
    pub purpose: String,
    pub reference: String,
    pub scope: String,
    pub peer: String,
    pub conversation: String,
    pub revision: i64,
    pub epoch: i64,
    pub deadline: i64,
    pub rosters: Vec<Roster>,
    pub targets: Vec<Target>,
    pub parts: Vec<Part>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Copy {
    pub principal: String,
    pub device: String,
    pub account_epoch: i64,
    pub session_id: String,
    pub claim_id: String,
    pub envelope: RawMessage,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Receipt {
    pub state: String,
    pub attempt_id: String,
    pub digest: String,
    pub server: String,
    pub account_epoch: i64,
    pub logical_id: String,
    pub message_id: String,
    pub reason: String,
}

decode_struct!(Roster {
    principal: "principal",
    version: "version"
});
decode_struct!(Target {
    principal: "principal",
    device: "device",
    account_epoch: "account_epoch",
    identity: "identity",
    local: "local",
});
decode_struct!(Part {
    digest: "digest",
    length: "length"
});
decode_struct!(Manifest {
    version: "version",
    server: "server",
    sender: "sender",
    device: "device",
    account_epoch: "account_epoch",
    attempt_id: "attempt_id",
    logical_id: "logical_id",
    purpose: "purpose",
    reference: "reference",
    scope: "scope",
    peer: "peer",
    conversation: "conversation",
    revision: "revision",
    epoch: "epoch",
    deadline: "deadline",
    rosters: "rosters",
    targets: "targets",
    parts: "parts",
});
decode_struct!(Copy {
    principal: "principal",
    device: "device",
    account_epoch: "account_epoch",
    session_id: "session_id",
    claim_id: "claim_id",
    envelope: "envelope",
});
decode_struct!(Receipt {
    state: "state",
    attempt_id: "attempt_id",
    digest: "digest",
    server: "server",
    account_epoch: "account_epoch",
    logical_id: "logical_id",
    message_id: "message_id",
    reason: "reason",
});

/// Writes the members of a JSON object as Go's `json.Marshal` writes the
/// fields of a struct.
pub(crate) struct Object(Vec<u8>);

impl Object {
    pub(crate) fn new() -> Self {
        Object(vec![b'{'])
    }

    /// The name of the next member; its value is appended to the answer.
    pub(crate) fn name(&mut self, name: &str) -> &mut Vec<u8> {
        if self.0.len() > 1 {
            self.0.push(b',');
        }
        self.0.extend_from_slice(format!("\"{name}\":").as_bytes());
        &mut self.0
    }

    pub(crate) fn string(&mut self, name: &str, value: &str) {
        json::write_string(self.name(name), value);
    }

    /// A string with `omitempty`.
    pub(crate) fn text(&mut self, name: &str, value: &str) {
        if !value.is_empty() {
            self.string(name, value);
        }
    }

    pub(crate) fn int(&mut self, name: &str, value: i64) {
        self.name(name)
            .extend_from_slice(value.to_string().as_bytes());
    }

    /// A number with `omitempty`.
    pub(crate) fn count(&mut self, name: &str, value: i64) {
        if value != 0 {
            self.int(name, value);
        }
    }

    pub(crate) fn list<T>(&mut self, name: &str, items: &[T], item: impl Fn(&T) -> Vec<u8>) {
        let out = self.name(name);
        out.push(b'[');
        for (i, value) in items.iter().enumerate() {
            if i > 0 {
                out.push(b',');
            }
            out.extend_from_slice(&item(value));
        }
        out.push(b']');
    }

    pub(crate) fn end(mut self) -> Vec<u8> {
        self.0.push(b'}');
        self.0
    }
}

/// The SHA-256 of `b` in lower-case hex.
pub fn digest(b: &[u8]) -> String {
    Sha256::digest(b)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn valid_digest(s: &[u8]) -> bool {
    s.len() == 64 && s.iter().all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f'))
}

pub(crate) fn safe(n: i64) -> bool {
    n > 0 && n <= MAX_SAFE
}

/// The number an attempt id stands for: 1 to 2^53-1, written the one way
/// Go writes it.
pub fn attempt_sequence(id: &str) -> Result<i64, Error> {
    match id.parse::<i64>() {
        Ok(n) if safe(n) && n.to_string() == id => Ok(n),
        _ => Err(Error::Invalid),
    }
}

fn length(raw: &RawMessage) -> usize {
    raw.as_ref().map_or(0, Vec::len)
}

impl Copy {
    /// What Go's `json.Marshal` writes for the copy at nesting `depth`.
    fn json(&self, depth: usize) -> Result<Vec<u8>, json::MarshalError> {
        let mut o = Object::new();
        o.string("principal", &self.principal);
        o.string("device", &self.device);
        o.int("account_epoch", self.account_epoch);
        o.string("session_id", &self.session_id);
        o.text("claim_id", &self.claim_id);
        json::marshal_raw(o.name("envelope"), self.envelope.as_deref(), depth + 1)?;
        Ok(o.end())
    }
}

/// A part: the copies of a batch as a JSON array.
fn batch(copies: &[&Copy]) -> Result<Vec<u8>, json::MarshalError> {
    let copies: Result<Vec<_>, _> = copies.iter().map(|c| c.json(2)).collect();
    Ok([b"[".as_slice(), &copies?.join(&b','), b"]"].concat())
}

impl Manifest {
    fn json(&self) -> Vec<u8> {
        let mut o = Object::new();
        o.string("version", &self.version);
        o.string("server", &self.server);
        o.string("sender", &self.sender);
        o.string("device", &self.device);
        o.int("account_epoch", self.account_epoch);
        o.string("attempt_id", &self.attempt_id);
        o.string("logical_id", &self.logical_id);
        o.string("purpose", &self.purpose);
        o.text("reference", &self.reference);
        o.string("scope", &self.scope);
        o.text("peer", &self.peer);
        o.text("conversation", &self.conversation);
        o.count("revision", self.revision);
        o.count("epoch", self.epoch);
        o.int("deadline", self.deadline);
        o.list("rosters", &self.rosters, |r| {
            let mut o = Object::new();
            o.string("principal", &r.principal);
            o.int("version", r.version);
            o.end()
        });
        o.list("targets", &self.targets, |t| {
            let mut o = Object::new();
            o.string("principal", &t.principal);
            o.string("device", &t.device);
            o.int("account_epoch", t.account_epoch);
            o.string("identity", &t.identity);
            if t.local {
                o.name("local").extend_from_slice(b"true");
            }
            o.end()
        });
        o.list("parts", &self.parts, |p| {
            let mut o = Object::new();
            o.string("digest", &p.digest);
            o.int("length", p.length);
            o.end()
        });
        o.end()
    }

    pub fn validate(&self) -> Result<(), Error> {
        let m = self;
        attempt_sequence(&m.attempt_id)?;
        let server = m.server.as_bytes();
        let counts = (1..=MAX_TARGETS).contains(&m.targets.len())
            && (1..=16).contains(&m.rosters.len())
            && (1..=MAX_PARTS).contains(&m.parts.len());
        let valid = m.version == VERSION
            && server.len() == 75
            && &server[..11] == b"tls-sha256:"
            && valid_digest(&server[11..])
            && safe(m.account_epoch)
            && safe(m.deadline)
            && counts
            && [&m.sender, &m.device, &m.attempt_id, &m.logical_id]
                .iter()
                .all(|s| valid_text(s))
            && match m.purpose.as_str() {
                "chat" => m.reference.is_empty(),
                "edit" | "delete" => valid_text(&m.reference),
                // One explicitly targeted device, never a fanout.
                "control" => m.reference.is_empty() && m.scope == "direct" && m.targets.len() == 2,
                _ => false,
            }
            && match m.scope.as_str() {
                "direct" => {
                    valid_text(&m.peer)
                        && m.conversation.is_empty()
                        && m.revision == 0
                        && m.epoch == 0
                        && m.rosters.len() <= 2
                }
                "group" => {
                    valid_text(&m.conversation)
                        && m.peer.is_empty()
                        && safe(m.revision)
                        && safe(m.epoch)
                }
                _ => false,
            };
        if !valid {
            return Err(Error::Invalid);
        }
        let mut roster = HashSet::new();
        for r in &m.rosters {
            if !valid_text(&r.principal) || !safe(r.version) || !roster.insert(r.principal.as_str())
            {
                return Err(Error::Invalid);
            }
        }
        if !roster.contains(m.sender.as_str())
            || m.scope == "direct" && !roster.contains(m.peer.as_str())
        {
            return Err(Error::Invalid);
        }
        let mut seen = HashSet::new();
        let mut local = 0;
        for t in &m.targets {
            if !roster.contains(t.principal.as_str())
                || !valid_text(&t.device)
                || !safe(t.account_epoch)
                || !valid_text(&t.identity)
                || !seen.insert(t.device.as_str())
            {
                return Err(Error::Invalid);
            }
            if t.local {
                local += 1;
                if t.principal != m.sender
                    || t.device != m.device
                    || t.account_epoch != m.account_epoch
                {
                    return Err(Error::Invalid);
                }
            }
        }
        if local != 1 || m.purpose == "control" && !control_target(m).1 {
            return Err(Error::Invalid);
        }
        let mut total = 0;
        for p in &m.parts {
            if !valid_digest(p.digest.as_bytes())
                || p.length < 2
                || p.length > MAX_PART_BYTES as i64
            {
                return Err(Error::Invalid);
            }
            total += p.length as usize;
        }
        let bytes = m.json().len();
        if bytes > MAX_MANIFEST_BYTES || bytes + total > MAX_WIRE_BYTES {
            return Err(Error::Invalid);
        }
        Ok(())
    }

    /// The manifest as it goes on the wire, if it is valid.
    pub fn bytes(&self) -> Result<Vec<u8>, Error> {
        self.validate()?;
        Ok(self.json())
    }
}

/// Splits `copies` into the parts of `m` and writes their digests and
/// lengths into it. As in Go, the parts of `m` are already replaced when
/// the result does not open.
pub fn freeze(m: &mut Manifest, copies: &[Copy]) -> Result<Vec<Vec<u8>>, Error> {
    if copies.len() > MAX_TARGETS - 1 {
        return Err(Error::Invalid);
    }
    let mut parts = Vec::new();
    let mut pending = Vec::new();
    let mut open_bytes = 2; // "[]"
    for c in copies {
        if length(&c.envelope) > envelope_limit(m) {
            return Err(Error::Invalid);
        }
        let copy_bytes = c.json(1).map_err(|_| Error::Invalid)?.len();
        let next_bytes = open_bytes + copy_bytes + usize::from(!pending.is_empty()); // ","
        if !pending.is_empty() && next_bytes > MAX_PART_BYTES {
            parts.push(batch(&pending).map_err(|_| Error::Invalid)?);
            pending = vec![c];
            open_bytes = 2 + copy_bytes;
        } else {
            pending.push(c);
            open_bytes = next_bytes;
        }
    }
    // Go returns the error of this one `json.Marshal` as it is.
    parts.push(batch(&pending).map_err(|e| Error::Json(e.to_string()))?);
    m.parts = parts
        .iter()
        .map(|p| Part {
            digest: digest(p),
            length: p.len() as i64,
        })
        .collect();
    open(m, &parts)?;
    Ok(parts)
}

/// The copies in `parts`, if they are exactly the ones `m` names: one for
/// every target that is not the sending device.
pub fn open<P: AsRef<[u8]>>(m: &Manifest, parts: &[P]) -> Result<Vec<Copy>, Error> {
    if m.validate().is_err() || parts.len() != m.parts.len() {
        return Err(Error::Invalid);
    }
    let mut targets: HashMap<&str, &Target> = HashMap::new();
    for t in m.targets.iter().filter(|t| !t.local) {
        targets.insert(&t.device, t);
    }
    let mut out = Vec::new();
    for (part, b) in m.parts.iter().zip(parts) {
        let b = b.as_ref();
        if b.len() as i64 != part.length || digest(b) != part.digest {
            return Err(Error::Invalid);
        }
        let copies: Vec<Copy> = decode(b, MAX_PART_BYTES)?;
        for c in copies {
            let known = targets
                .get(c.device.as_str())
                .is_some_and(|t| t.principal == c.principal && t.account_epoch == c.account_epoch);
            let envelope = c.envelope.as_deref().unwrap_or_default();
            if !known
                || !valid_text(&c.session_id)
                || envelope.len() < 2
                || envelope.len() > envelope_limit(m)
                || !json::valid(envelope)
                || !c.claim_id.is_empty() && !valid_text(&c.claim_id)
            {
                return Err(Error::Invalid);
            }
            targets.remove(c.device.as_str());
            out.push(c);
        }
    }
    if !targets.is_empty() {
        return Err(Error::Invalid);
    }
    Ok(out)
}

/// The strict wire grammar: no value below 16 levels of nesting, every
/// member name made of `a` to `z`, digits and `_`, not empty and only once
/// in its object, every number one that Go's `float64` holds.
fn grammar(b: &[u8]) -> Result<(), Error> {
    let mut reader = Reader::new(b);
    let mut names: Vec<HashSet<String>> = Vec::new();
    while let Some(token) = reader.next().map_err(|_| Error::Invalid)? {
        let valid = match token {
            Token::EndObject | Token::EndArray => {
                names.pop();
                true
            }
            Token::Key(name) => {
                !name.is_empty()
                    && name
                        .chars()
                        .all(|c| matches!(c, 'a'..='z' | '0'..='9' | '_'))
                    && names
                        .last_mut()
                        .expect("a name is in an object")
                        .insert(name)
            }
            Token::BeginObject | Token::BeginArray => {
                names.push(HashSet::new());
                names.len() <= 17
            }
            Token::Number => {
                let text = std::str::from_utf8(reader.raw()).unwrap_or_default();
                names.len() <= 16 && text.parse::<f64>().is_ok_and(f64::is_finite)
            }
            _ => names.len() <= 16,
        };
        if !valid {
            return Err(Error::Invalid);
        }
    }
    Ok(())
}

/// Decodes `b`, of at most `max` bytes, into a value of the wire. Aliases
/// of a name, a name twice, an unknown field and anything after the value
/// are refused.
pub fn decode<T: Decode + Default>(b: &[u8], max: usize) -> Result<T, Error> {
    if b.is_empty() || b.len() > max {
        return Err(Error::Invalid);
    }
    grammar(b)?;
    let mut out = T::default();
    out.decode(b).map_err(|_| Error::Invalid)?;
    Ok(out)
}

/// The largest envelope of a copy of this manifest: the server cannot see
/// into a control, so a control is held to `MAX_CONTROL_ENVELOPE_BYTES`.
fn envelope_limit(m: &Manifest) -> usize {
    if m.purpose == "control" {
        MAX_CONTROL_ENVELOPE_BYTES
    } else {
        MAX_ENVELOPE_BYTES
    }
}
