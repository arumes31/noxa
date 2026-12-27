//! Go-compatible JSON encoding/decoding helpers for durable records, AADs,
//! `noxa-admission` structs, and `noxa-olmdir` digests.

use base64::{Engine as _, engine::general_purpose::STANDARD};
use noxa_admission::{Manifest, Part, Receipt, Roster, Target};
use noxa_gocompat_json::write_string;
use noxa_olmdir::{Bundle, Reset};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::{KeyClosure, Namespace, Ref};

/// Deserializes JSON `null` as an empty `Vec<T>` for Go slice parity.
pub(crate) fn null_as_empty_vec<'de, D, T>(d: D) -> Result<Vec<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    Ok(Option::<Vec<T>>::deserialize(d)?.unwrap_or_default())
}

/// Serializes `Vec<u8>` as Go's `[]byte`: standard base64 when non-empty,
/// `null` when empty; deserializes `null` as empty `Vec<u8>`.
pub(crate) mod bytes_b64 {
    use super::*;

    pub(crate) fn serialize<S: Serializer>(bytes: &[u8], s: S) -> Result<S::Ok, S::Error> {
        if bytes.is_empty() {
            s.serialize_none()
        } else {
            s.serialize_str(&STANDARD.encode(bytes))
        }
    }

    pub(crate) fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<u8>, D::Error> {
        let opt: Option<String> = Option::deserialize(d)?;
        match opt {
            None => Ok(Vec::new()),
            Some(s) => STANDARD.decode(s).map_err(serde::de::Error::custom),
        }
    }
}

/// Serializes `Vec<Vec<u8>>` (admission wire parts) as JSON array of base64
/// strings (or `null` if empty).
pub(crate) mod vec_bytes_b64 {
    use super::*;

    pub(crate) fn serialize<S: Serializer>(parts: &[Vec<u8>], s: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeSeq;
        let mut seq = s.serialize_seq(Some(parts.len()))?;
        for part in parts {
            if part.is_empty() {
                seq.serialize_element(&Option::<&str>::None)?;
            } else {
                seq.serialize_element(&STANDARD.encode(part))?;
            }
        }
        seq.end()
    }

    pub(crate) fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<Vec<u8>>, D::Error> {
        let opt: Option<Vec<Option<String>>> = Option::deserialize(d)?;
        let Some(items) = opt else {
            return Ok(Vec::new());
        };
        items
            .into_iter()
            .map(|item| match item {
                None => Ok(Vec::new()),
                Some(s) => STANDARD.decode(s).map_err(serde::de::Error::custom),
            })
            .collect()
    }
}

/// Serde shadow types for `noxa_admission::Manifest` and `Receipt` so
/// `noxa-admission` does not need to change (preserving its parity gate).
#[derive(Serialize, Deserialize)]
struct WireRoster {
    principal: String,
    version: i64,
}

#[derive(Serialize, Deserialize)]
struct WireTarget {
    principal: String,
    device: String,
    account_epoch: i64,
    identity: String,
    #[serde(default, skip_serializing_if = "is_false")]
    local: bool,
}

fn is_false(b: &bool) -> bool {
    !*b
}

fn is_zero_i64(n: &i64) -> bool {
    *n == 0
}

#[derive(Serialize, Deserialize)]
struct WirePart {
    digest: String,
    length: i64,
}

#[derive(Serialize, Deserialize)]
struct WireManifest {
    version: String,
    server: String,
    sender: String,
    device: String,
    account_epoch: i64,
    attempt_id: String,
    logical_id: String,
    purpose: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    reference: String,
    scope: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    peer: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    conversation: String,
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    revision: i64,
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    epoch: i64,
    deadline: i64,
    #[serde(default, deserialize_with = "null_as_empty_vec")]
    rosters: Vec<WireRoster>,
    #[serde(default, deserialize_with = "null_as_empty_vec")]
    targets: Vec<WireTarget>,
    #[serde(default, deserialize_with = "null_as_empty_vec")]
    parts: Vec<WirePart>,
}

impl From<&Manifest> for WireManifest {
    fn from(m: &Manifest) -> Self {
        Self {
            version: m.version.clone(),
            server: m.server.clone(),
            sender: m.sender.clone(),
            device: m.device.clone(),
            account_epoch: m.account_epoch,
            attempt_id: m.attempt_id.clone(),
            logical_id: m.logical_id.clone(),
            purpose: m.purpose.clone(),
            reference: m.reference.clone(),
            scope: m.scope.clone(),
            peer: m.peer.clone(),
            conversation: m.conversation.clone(),
            revision: m.revision,
            epoch: m.epoch,
            deadline: m.deadline,
            rosters: m
                .rosters
                .iter()
                .map(|r| WireRoster {
                    principal: r.principal.clone(),
                    version: r.version,
                })
                .collect(),
            targets: m
                .targets
                .iter()
                .map(|t| WireTarget {
                    principal: t.principal.clone(),
                    device: t.device.clone(),
                    account_epoch: t.account_epoch,
                    identity: t.identity.clone(),
                    local: t.local,
                })
                .collect(),
            parts: m
                .parts
                .iter()
                .map(|p| WirePart {
                    digest: p.digest.clone(),
                    length: p.length,
                })
                .collect(),
        }
    }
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
            rosters: w
                .rosters
                .into_iter()
                .map(|r| Roster {
                    principal: r.principal,
                    version: r.version,
                })
                .collect(),
            targets: w
                .targets
                .into_iter()
                .map(|t| Target {
                    principal: t.principal,
                    device: t.device,
                    account_epoch: t.account_epoch,
                    identity: t.identity,
                    local: t.local,
                })
                .collect(),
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

pub(crate) mod serde_manifest {
    use super::*;

    pub(crate) fn serialize<S: Serializer>(m: &Manifest, s: S) -> Result<S::Ok, S::Error> {
        WireManifest::from(m).serialize(s)
    }

    pub(crate) fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Manifest, D::Error> {
        Ok(WireManifest::deserialize(d)?.into())
    }
}

#[derive(Serialize, Deserialize)]
struct WireReceipt {
    state: String,
    attempt_id: String,
    digest: String,
    server: String,
    account_epoch: i64,
    logical_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    message_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    reason: String,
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

struct GoObject(Vec<u8>);

impl GoObject {
    fn new() -> Self {
        Self(vec![b'{'])
    }

    fn key(&mut self, name: &str) -> &mut Vec<u8> {
        if self.0.len() > 1 {
            self.0.push(b',');
        }
        self.0.push(b'"');
        self.0.extend_from_slice(name.as_bytes());
        self.0.extend_from_slice(b"\":");
        &mut self.0
    }

    fn str_field(&mut self, name: &str, value: &str) {
        write_string(self.key(name), value);
    }

    fn i64_field(&mut self, name: &str, value: i64) {
        self.key(name)
            .extend_from_slice(value.to_string().as_bytes());
    }

    fn bytes_field(&mut self, name: &str, value: &[u8]) {
        let out = self.key(name);
        if value.is_empty() {
            out.extend_from_slice(b"null");
        } else {
            out.push(b'"');
            out.extend_from_slice(STANDARD.encode(value).as_bytes());
            out.push(b'"');
        }
    }

    fn finish(mut self) -> Vec<u8> {
        self.0.push(b'}');
        self.0
    }
}

/// Encodes `Namespace` identically to Go's `json.Marshal(ns)`.
pub(crate) fn encode_namespace(ns: &Namespace) -> String {
    let mut o = GoObject::new();
    o.str_field("Server", &ns.server);
    o.str_field("Principal", &ns.principal);
    o.str_field("Device", &ns.device);
    String::from_utf8(o.finish()).expect("JSON is UTF-8")
}

/// Decodes `Namespace` from the canonical JSON string stored in `Store::ns`.
pub(crate) fn decode_namespace(s: &str) -> Option<Namespace> {
    #[derive(Deserialize)]
    struct WireNs {
        #[serde(rename = "Server")]
        server: String,
        #[serde(rename = "Principal")]
        principal: String,
        #[serde(rename = "Device")]
        device: String,
    }
    let w: WireNs = serde_json::from_str(s).ok()?;
    Some(Namespace {
        server: w.server,
        principal: w.principal,
        device: w.device,
    })
}

/// Encodes `Ref` identically to Go's `json.Marshal(r)` (`{"Kind":"...","ID":"..."}`).
pub(crate) fn encode_ref(r: &Ref) -> Vec<u8> {
    let mut o = GoObject::new();
    o.str_field("Kind", &r.kind);
    o.str_field("ID", &r.id);
    o.finish()
}

/// Decodes a `Ref` key from the B-tree table.
pub(crate) fn decode_ref(raw: &[u8]) -> Option<Ref> {
    #[derive(Deserialize)]
    struct WireRef {
        #[serde(rename = "Kind")]
        kind: String,
        #[serde(rename = "ID")]
        id: String,
    }
    let w: WireRef = serde_json::from_slice(raw).ok()?;
    Some(Ref {
        kind: w.kind,
        id: w.id,
    })
}

/// Encodes record AAD identically to Go's
/// `json.Marshal([]any{"noxa-local-ratchet-v1", ns, r.Kind, r.ID, rev})`.
pub(crate) fn encode_aad(ns: &str, r: &Ref, rev: u64) -> Vec<u8> {
    let mut out = Vec::with_capacity(64 + ns.len() + r.kind.len() + r.id.len());
    out.extend_from_slice(b"[\"noxa-local-ratchet-v1\",");
    write_string(&mut out, ns);
    out.push(b',');
    write_string(&mut out, &r.kind);
    out.push(b',');
    write_string(&mut out, &r.id);
    out.push(b',');
    out.extend_from_slice(rev.to_string().as_bytes());
    out.push(b']');
    out
}

/// Encodes `olmdir::Reset` identically to Go's `json.Marshal(r)`.
pub(crate) fn encode_reset(r: &Reset) -> Vec<u8> {
    let mut o = GoObject::new();
    o.str_field("version", &r.version);
    o.str_field("server", &r.server);
    o.str_field("principal", &r.principal);
    o.str_field("device", &r.device);
    o.str_field("transition_id", &r.transition_id);
    o.i64_field("old_epoch", r.old_epoch);
    o.str_field("old_identity", &r.old_identity);
    o.str_field("old_signing", &r.old_signing);
    o.i64_field("new_epoch", r.new_epoch);
    o.str_field("new_identity", &r.new_identity);
    o.str_field("new_signing", &r.new_signing);
    o.i64_field("generation", r.generation);
    o.str_field("publication_digest", &r.publication_digest);
    o.str_field("reason", &r.reason);
    o.bytes_field("signature", &r.signature);
    o.finish()
}

/// Encodes `olmdir::Bundle` identically to Go's `json.Marshal(b)`.
pub(crate) fn encode_bundle(b: &Bundle) -> Vec<u8> {
    let mut o = GoObject::new();
    o.str_field("version", &b.version);
    o.str_field("protocol", &b.protocol);
    o.str_field("server", &b.server);
    o.str_field("principal", &b.principal);
    o.str_field("device_id", &b.device_id);
    o.i64_field("account_epoch", b.account_epoch);
    o.i64_field("generation", b.generation);
    o.i64_field("issued_at", b.issued_at);
    o.i64_field("expires_at", b.expires_at);
    o.str_field("identity", &b.identity);
    o.str_field("signing", &b.signing);
    {
        let out = o.key("one_time_keys");
        if b.one_time_keys.is_empty() {
            out.extend_from_slice(b"null");
        } else {
            out.push(b'[');
            for (i, k) in b.one_time_keys.iter().enumerate() {
                if i > 0 {
                    out.push(b',');
                }
                let mut ko = GoObject::new();
                ko.str_field("id", &k.id);
                ko.str_field("key", &k.key);
                out.extend_from_slice(&ko.finish());
            }
            out.push(b']');
        }
    }
    o.bytes_field("signature", &b.signature);
    o.finish()
}

/// Encodes `KeyClosure` identically to Go's `json.Marshal(p)`.
pub(crate) fn encode_key_closure(p: &KeyClosure) -> Vec<u8> {
    let mut o = GoObject::new();
    o.str_field("server", &p.server);
    o.str_field("device", &p.device);
    o.i64_field("account_epoch", p.account_epoch);
    o.str_field("key_id", &p.key_id);
    o.str_field("state", &p.state);
    o.str_field("proof", &p.proof);
    o.finish()
}
