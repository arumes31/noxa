//! Adapter between the rust-anything bridge and `noxa_admission`.
//! The port itself lives in `rust/crates/noxa-admission`.
//!
//! The Go side of the bridge is `testdata/admission`. A struct has the
//! layout of the adapter's JSON. A Go `[]byte` arrives as a list of
//! numbers or as base64, null for nil, and is answered as a list of
//! numbers, null for nil. A Go slice that is nil arrives as null and is
//! the empty list in the port; an empty list is answered as null, as the
//! adapter answers it.

#![forbid(unsafe_code)]

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use noxa_admission as admission;
use serde_json::{Value, json};

fn bridge(e: impl std::fmt::Display) -> String {
    format!("bridge: {e}")
}

/// A `[]byte`: base64, the list a recording holds, or nothing for nil.
fn raw(value: &Value) -> Result<Option<Vec<u8>>, String> {
    match value {
        Value::Null => Ok(None),
        Value::String(text) => STANDARD.decode(text).map(Some).map_err(bridge),
        list => serde_json::from_value(list.clone())
            .map(Some)
            .map_err(bridge),
    }
}

/// A `[]byte` where Go only reads its bytes: nil is empty.
fn plain(value: &Value) -> Result<Vec<u8>, String> {
    Ok(raw(value)?.unwrap_or_default())
}

fn ints(bytes: &[u8]) -> Value {
    json!(bytes.iter().map(|&b| i64::from(b)).collect::<Vec<_>>())
}

fn text<T>(result: Result<T, admission::Error>) -> Result<T, String> {
    result.map_err(|e| e.to_string())
}

fn string(value: &Value, name: &str) -> Result<String, String> {
    value[name]
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| bridge(format!("{name} is no string")))
}

fn int(value: &Value, name: &str) -> Result<i64, String> {
    value[name]
        .as_i64()
        .ok_or_else(|| bridge(format!("{name} is no integer")))
}

/// A slice: null is Go's nil, the empty list here.
fn list<T>(value: &Value, item: impl Fn(&Value) -> Result<T, String>) -> Result<Vec<T>, String> {
    match value {
        Value::Null => Ok(Vec::new()),
        Value::Array(items) => items.iter().map(item).collect(),
        _ => Err(bridge("no list")),
    }
}

/// A slice as the adapter answers it: null where it is empty.
fn answer<T>(items: &[T], item: impl Fn(&T) -> Value) -> Value {
    if items.is_empty() {
        Value::Null
    } else {
        items.iter().map(item).collect()
    }
}

fn target(t: &Value) -> Result<admission::Target, String> {
    Ok(admission::Target {
        principal: string(t, "principal")?,
        device: string(t, "device")?,
        account_epoch: int(t, "account_epoch")?,
        identity: string(t, "identity")?,
        local: t["local"]
            .as_bool()
            .ok_or_else(|| bridge("local is no bool"))?,
    })
}

fn target_value(t: &admission::Target) -> Value {
    json!({
        "principal": t.principal, "device": t.device, "account_epoch": t.account_epoch,
        "identity": t.identity, "local": t.local,
    })
}

fn manifest(m: &Value) -> Result<admission::Manifest, String> {
    Ok(admission::Manifest {
        version: string(m, "version")?,
        server: string(m, "server")?,
        sender: string(m, "sender")?,
        device: string(m, "device")?,
        account_epoch: int(m, "account_epoch")?,
        attempt_id: string(m, "attempt_id")?,
        logical_id: string(m, "logical_id")?,
        purpose: string(m, "purpose")?,
        reference: string(m, "reference")?,
        scope: string(m, "scope")?,
        peer: string(m, "peer")?,
        conversation: string(m, "conversation")?,
        revision: int(m, "revision")?,
        epoch: int(m, "epoch")?,
        deadline: int(m, "deadline")?,
        rosters: list(&m["rosters"], |r| {
            Ok(admission::Roster {
                principal: string(r, "principal")?,
                version: int(r, "version")?,
            })
        })?,
        targets: list(&m["targets"], target)?,
        parts: list(&m["parts"], |p| {
            Ok(admission::Part {
                digest: string(p, "digest")?,
                length: int(p, "length")?,
            })
        })?,
    })
}

fn manifest_value(m: &admission::Manifest) -> Value {
    json!({
        "version": m.version, "server": m.server, "sender": m.sender, "device": m.device,
        "account_epoch": m.account_epoch, "attempt_id": m.attempt_id, "logical_id": m.logical_id,
        "purpose": m.purpose, "reference": m.reference, "scope": m.scope, "peer": m.peer,
        "conversation": m.conversation, "revision": m.revision, "epoch": m.epoch, "deadline": m.deadline,
        "rosters": answer(&m.rosters, |r| json!({"principal": r.principal, "version": r.version})),
        "targets": answer(&m.targets, target_value),
        "parts": answer(&m.parts, |p| json!({"digest": p.digest, "length": p.length})),
    })
}

fn copy(c: &Value) -> Result<admission::Copy, String> {
    Ok(admission::Copy {
        principal: string(c, "principal")?,
        device: string(c, "device")?,
        account_epoch: int(c, "account_epoch")?,
        session_id: string(c, "session_id")?,
        claim_id: string(c, "claim_id")?,
        envelope: raw(&c["envelope"])?,
    })
}

fn copy_value(c: &admission::Copy) -> Value {
    json!({
        "principal": c.principal, "device": c.device, "account_epoch": c.account_epoch,
        "session_id": c.session_id, "claim_id": c.claim_id,
        "envelope": c.envelope.as_deref().map(ints),
    })
}

fn context_value(c: &admission::PayloadContext) -> Value {
    json!({
        "version": c.version, "server": c.server, "sender": c.sender, "device": c.device,
        "account_epoch": c.account_epoch, "attempt_id": c.attempt_id, "logical_id": c.logical_id,
        "purpose": c.purpose, "reference": c.reference, "scope": c.scope, "peer": c.peer,
        "conversation": c.conversation, "revision": c.revision, "epoch": c.epoch,
        "target_principal": c.target_principal, "target_device": c.target_device,
        "target_epoch": c.target_epoch,
    })
}

fn binding_value(b: &admission::Binding) -> Value {
    json!({
        "server": b.server, "conversation": b.conversation, "sender": b.sender,
        "sender_device": b.sender_device, "recipient": b.recipient,
        "recipient_device": b.recipient_device, "message_id": b.message_id, "purpose": b.purpose,
    })
}

fn body_value(b: &admission::ControlBody) -> Value {
    json!({
        "kind": b.kind, "scope": {"type": b.scope.r#type, "id": b.scope.id}, "epoch": b.epoch,
        "expires_at": b.expires_at, "data": b.data.as_deref().map(ints),
    })
}

/// Go's `int` limit of `Decode`. A negative one refuses every input, as 0
/// does: the port's limit is a `usize`.
fn limit(max: i64) -> usize {
    usize::try_from(max).unwrap_or(0)
}

/// Port of `PackageConstants` (`admission/adapter.go`).
pub fn package_constants() -> Result<Value, String> {
    Ok(json!({
        "Version": admission::VERSION,
        "MaxTargets": admission::MAX_TARGETS,
        "MaxPartBytes": admission::MAX_PART_BYTES,
        "MaxWireBytes": admission::MAX_WIRE_BYTES,
        "MaxEnvelopeBytes": admission::MAX_ENVELOPE_BYTES,
        "MaxParts": admission::MAX_PARTS,
        "MaxManifestBytes": admission::MAX_MANIFEST_BYTES,
        "ErrInvalid": admission::Error::Invalid.to_string(),
        "MaxControlTTL": admission::MAX_CONTROL_TTL,
        "MaxControlData": admission::MAX_CONTROL_DATA,
        "MaxControlEnvelopeBytes": admission::MAX_CONTROL_ENVELOPE_BYTES,
        "MaxPendingControls": admission::MAX_PENDING_CONTROLS,
        "ControlPendingTTL": admission::CONTROL_PENDING_TTL,
        "MaxControlEpoch": admission::MAX_CONTROL_EPOCH,
        "ControlClockSkew": admission::CONTROL_CLOCK_SKEW,
    }))
}

/// Port of `Digest` (`admission/adapter.go`).
pub fn digest(b: Value) -> Result<String, String> {
    Ok(admission::digest(&plain(&b)?))
}

/// Port of `AttemptSequence` (`admission/adapter.go`).
pub fn attempt_sequence(id: String) -> Result<i64, String> {
    text(admission::attempt_sequence(&id))
}

/// Port of `Validate` (`admission/adapter.go`).
pub fn validate(m: Value) -> Result<(), String> {
    text(manifest(&m)?.validate())
}

/// Port of `Bytes` (`admission/adapter.go`).
pub fn bytes(m: Value) -> Result<String, String> {
    String::from_utf8(text(manifest(&m)?.bytes())?).map_err(bridge)
}

/// Port of `Freeze` (`admission/adapter.go`).
pub fn freeze(m: Value, copies: Value) -> Result<Value, String> {
    let mut m = manifest(&m)?;
    let (parts, error) = match admission::freeze(&mut m, &list(&copies, copy)?) {
        Ok(parts) => (parts.iter().map(|p| ints(p)).collect(), String::new()),
        Err(e) => (Value::Null, e.to_string()),
    };
    Ok(json!({ "Parts": parts, "Manifest": manifest_value(&m), "Err": error }))
}

/// Port of `Open` (`admission/adapter.go`).
pub fn open(m: Value, parts: Value) -> Result<Value, String> {
    let copies = text(admission::open(&manifest(&m)?, &list(&parts, plain)?))?;
    Ok(answer(&copies, copy_value))
}

/// Port of `DecodeManifest` (`admission/adapter.go`).
pub fn decode_manifest(b: Value, max: i64) -> Result<Value, String> {
    let m: admission::Manifest = text(admission::decode(&plain(&b)?, limit(max)))?;
    Ok(manifest_value(&m))
}

/// Port of `DecodeCopies` (`admission/adapter.go`).
pub fn decode_copies(b: Value, max: i64) -> Result<Value, String> {
    let copies: Vec<admission::Copy> = text(admission::decode(&plain(&b)?, limit(max)))?;
    Ok(answer(&copies, copy_value))
}

/// Port of `DecodeReceipt` (`admission/adapter.go`).
pub fn decode_receipt(b: Value, max: i64) -> Result<Value, String> {
    let r: admission::Receipt = text(admission::decode(&plain(&b)?, limit(max)))?;
    Ok(json!({
        "state": r.state, "attempt_id": r.attempt_id, "digest": r.digest, "server": r.server,
        "account_epoch": r.account_epoch, "logical_id": r.logical_id, "message_id": r.message_id,
        "reason": r.reason,
    }))
}

/// Port of `DecodeContext` (`admission/adapter.go`).
pub fn decode_context(b: Value, max: i64) -> Result<Value, String> {
    let c: admission::PayloadContext = text(admission::decode(&plain(&b)?, limit(max)))?;
    Ok(context_value(&c))
}

/// Port of `DecodeEnvelope` (`admission/adapter.go`).
pub fn decode_envelope(b: Value, max: i64) -> Result<Value, String> {
    let e: admission::Envelope = text(admission::decode(&plain(&b)?, limit(max)))?;
    Ok(json!({
        "version": e.version, "session_id": e.session_id, "binding": binding_value(&e.binding),
        "message": e.message.as_deref().map(ints),
    }))
}

/// Port of `Context` (`admission/adapter.go`).
pub fn context(m: Value, t: Value) -> Result<Value, String> {
    Ok(context_value(&admission::context(
        &manifest(&m)?,
        &target(&t)?,
    )))
}

/// Port of `SealPayload` (`admission/adapter.go`).
pub fn seal_payload(m: Value, t: Value, body: Value) -> Result<Value, String> {
    let body = raw(&body)?;
    text(admission::seal_payload(
        &manifest(&m)?,
        &target(&t)?,
        body.as_deref(),
    ))
    .map(|b| ints(&b))
}

/// Port of `OpenPayload` (`admission/adapter.go`).
pub fn open_payload(m: Value, t: Value, plaintext: Value) -> Result<Value, String> {
    text(admission::open_payload(
        &manifest(&m)?,
        &target(&t)?,
        &plain(&plaintext)?,
    ))
    .map(|b| ints(&b))
}

/// Port of `ExpectedBinding` (`admission/adapter.go`).
pub fn expected_binding(m: Value, t: Value) -> Result<Value, String> {
    Ok(binding_value(&admission::expected_binding(
        &manifest(&m)?,
        &target(&t)?,
    )))
}

/// Port of `CheckEnvelope` (`admission/adapter.go`).
pub fn check_envelope(m: Value, c: Value) -> Result<(), String> {
    text(admission::check_envelope(&manifest(&m)?, &copy(&c)?))
}

/// Port of `ParseControlBody` (`admission/adapter.go`).
pub fn parse_control_body(body: Value) -> Result<Value, String> {
    text(admission::parse_control_body(&plain(&body)?)).map(|b| body_value(&b))
}

/// Port of `ControlDisposition` (`admission/adapter.go`).
pub fn control_disposition(body: Value, now: i64) -> Result<String, String> {
    Ok(admission::control_disposition(&plain(&body)?, now).into())
}

/// Port of `ControlArchiveBody` (`admission/adapter.go`).
pub fn control_archive_body(body: Value) -> Result<Value, String> {
    Ok(json!(
        admission::control_archive_body(&plain(&body)?)
            .as_deref()
            .map(ints)
    ))
}

/// Port of `ValidateControlSend` (`admission/adapter.go`).
pub fn validate_control_send(body: Value, now: i64) -> Result<Value, String> {
    text(admission::validate_control_send(&plain(&body)?, now)).map(|b| body_value(&b))
}

/// Port of `ControlTarget` (`admission/adapter.go`).
pub fn control_target(m: Value) -> Result<Value, String> {
    let (t, ok) = admission::control_target(&manifest(&m)?);
    Ok(json!({ "Target": target_value(&t), "OK": ok }))
}
