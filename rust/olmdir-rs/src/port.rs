//! Adapter between the rust-anything bridge and `noxa_olmdir`.
//! The port itself lives in `rust/crates/noxa-olmdir`.
//!
//! The Go side of the bridge is `testdata/olmdir`. Keys cross as bytes, the
//! time as Unix seconds, the methods of `Bundle` and `Reset` are functions,
//! and the pages `VerifyResetChain` fetches are a list. A struct has the
//! layout of Go's JSON, but a Go `[]byte` arrives as a list of numbers or as
//! base64, null for nil, and is answered as a list of numbers.

#![forbid(unsafe_code)]

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use noxa_olmdir::{Bundle, Reset, ResetPin, ResetReceipt};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

fn bridge(e: impl std::fmt::Display) -> String {
    format!("bridge: {e}")
}

/// A `[]byte`: base64, null, or the list a recording holds.
fn bytes(value: &Value) -> Result<Vec<u8>, String> {
    match value {
        Value::Null => Ok(Vec::new()),
        Value::String(text) => STANDARD.decode(text).map_err(bridge),
        list => serde_json::from_value(list.clone()).map_err(bridge),
    }
}

fn ints(bytes: &[u8]) -> Vec<i64> {
    bytes.iter().map(|&b| b.into()).collect()
}

/// A struct of the adapter. Go's nil slice is null, which leaves the field
/// at its zero value; a signature can also be a list of numbers.
fn object<T: DeserializeOwned>(mut value: Value) -> Result<T, String> {
    if let Some(fields) = value.as_object_mut() {
        fields.retain(|_, field| !field.is_null());
        if let Some(signature) = fields.get_mut("signature") {
            *signature = Value::String(STANDARD.encode(bytes(signature)?));
        }
    }
    serde_json::from_value(value).map_err(bridge)
}

fn value(result: impl Serialize) -> Result<Value, String> {
    let mut value = serde_json::to_value(result).map_err(bridge)?;
    if let Some(signature) = value.get_mut("signature") {
        *signature = serde_json::json!(bytes(signature)?);
    }
    Ok(value)
}

fn text<T, E: std::fmt::Display>(result: Result<T, E>) -> Result<T, String> {
    result.map_err(|e| e.to_string())
}

/// Port of `PackageConstants` (`olmdir/adapter.go`).
pub fn package_constants() -> Result<Value, String> {
    Ok(json!({
        "Version": noxa_olmdir::VERSION,
        "Protocol": noxa_olmdir::PROTOCOL,
        "MaxKeys": noxa_olmdir::MAX_KEYS,
        "MaxBytes": noxa_olmdir::MAX_BYTES,
        "MaxLifetime": noxa_olmdir::MAX_LIFETIME.as_secs(),
        "DeliveryGrace": noxa_olmdir::DELIVERY_GRACE.as_secs(),
        "ResetVersion": noxa_olmdir::RESET_VERSION,
        "MaxResetChainPages": noxa_olmdir::MAX_RESET_CHAIN_PAGES,
        "ErrInvalid": noxa_olmdir::Error::Invalid.to_string(),
    }))
}

/// Port of `ServerBinding` (`olmdir/adapter.go`).
pub fn server_binding(verified_fingerprint: String) -> Result<String, String> {
    text(noxa_olmdir::server_binding(&verified_fingerprint))
}

/// Port of `ValidText` (`olmdir/adapter.go`).
pub fn valid_text(s: String) -> Result<bool, String> {
    Ok(noxa_olmdir::valid_text(&s))
}

/// Port of `KeyNumber` (`olmdir/adapter.go`).
pub fn key_number(id: String) -> Result<i64, String> {
    text(noxa_olmdir::key_number(&id))
}

/// Port of `ValidCurve` (`olmdir/adapter.go`).
pub fn valid_curve(s: String) -> Result<bool, String> {
    Ok(noxa_olmdir::valid_curve(&s))
}

/// Port of `ValidSigning` (`olmdir/adapter.go`).
pub fn valid_signing(s: String) -> Result<bool, String> {
    Ok(noxa_olmdir::valid_signing(&s))
}

/// Port of `BundleTranscript` (`olmdir/adapter.go`).
pub fn bundle_transcript(b: Value) -> Result<Vec<i64>, String> {
    text(object::<Bundle>(b)?.transcript()).map(|t| ints(&t))
}

/// Port of `BundleVerify` (`olmdir/adapter.go`).
pub fn bundle_verify(
    b: Value,
    key: Value,
    server: String,
    principal: String,
    device: String,
    now: i64,
) -> Result<(), String> {
    text(object::<Bundle>(b)?.verify(&bytes(&key)?, &server, &principal, &device, now))
}

/// Port of `BundleVerifyClaim` (`olmdir/adapter.go`).
#[allow(clippy::too_many_arguments)]
pub fn bundle_verify_claim(
    b: Value,
    key: Value,
    server: String,
    principal: String,
    device: String,
    pinned_identity: String,
    claimed_id: String,
    now: i64,
) -> Result<Value, String> {
    let key = bytes(&key)?;
    value(text(object::<Bundle>(b)?.verify_claim(
        &key,
        &server,
        &principal,
        &device,
        &pinned_identity,
        &claimed_id,
        now,
    ))?)
}

/// Port of `BundleSign` (`olmdir/adapter.go`).
pub fn bundle_sign(b: Value, noxa_device_key: Value) -> Result<Value, String> {
    value(text(object::<Bundle>(b)?.sign(&bytes(&noxa_device_key)?))?)
}

/// Port of `BundleVerifyEvidence` (`olmdir/adapter.go`).
pub fn bundle_verify_evidence(
    b: Value,
    key: Value,
    server: String,
    principal: String,
    device: String,
) -> Result<(), String> {
    text(object::<Bundle>(b)?.verify_evidence(&bytes(&key)?, &server, &principal, &device))
}

/// Port of `BundleVerifyReservedClaim` (`olmdir/adapter.go`).
#[allow(clippy::too_many_arguments)]
pub fn bundle_verify_reserved_claim(
    b: Value,
    key: Value,
    server: String,
    principal: String,
    device: String,
    pinned_identity: String,
    claimed_id: String,
    claim_until: i64,
    now: i64,
) -> Result<Value, String> {
    let key = bytes(&key)?;
    value(text(object::<Bundle>(b)?.verify_reserved_claim(
        &key,
        &server,
        &principal,
        &device,
        &pinned_identity,
        &claimed_id,
        claim_until,
        now,
    ))?)
}

/// Port of `PublicationDigest` (`olmdir/adapter.go`).
pub fn publication_digest(b: Value) -> Result<String, String> {
    text(noxa_olmdir::publication_digest(&object(b)?))
}

/// Port of `ResetTranscript` (`olmdir/adapter.go`).
pub fn reset_transcript(r: Value) -> Result<Vec<i64>, String> {
    text(object::<Reset>(r)?.transcript()).map(|t| ints(&t))
}

/// Port of `ResetSign` (`olmdir/adapter.go`).
pub fn reset_sign(r: Value, key: Value) -> Result<Value, String> {
    value(text(object::<Reset>(r)?.sign(&bytes(&key)?))?)
}

/// Port of `ResetVerify` (`olmdir/adapter.go`).
#[allow(clippy::too_many_arguments)]
pub fn reset_verify(
    r: Value,
    key: Value,
    server: String,
    principal: String,
    device: String,
    epoch: i64,
    identity: String,
    signing: String,
) -> Result<(), String> {
    text(object::<Reset>(r)?.verify(
        &bytes(&key)?,
        &server,
        &principal,
        &device,
        epoch,
        &identity,
        &signing,
    ))
}

/// Port of `Receipt` (`olmdir/adapter.go`).
pub fn receipt(r: Value) -> Result<Value, String> {
    value(object::<ResetReceipt>(r)?)
}

/// Port of `VerifyResetChain` (`olmdir/adapter.go`). The n-th call of fetch
/// returns the n-th page; after the last one it fails with `fetch_error`
/// and the number and argument of the call, or returns no transition where
/// `fetch_error` is empty.
#[allow(clippy::too_many_arguments)]
pub fn verify_reset_chain(
    from: Value,
    to: Value,
    key: Value,
    server: String,
    principal: String,
    device: String,
    pages: Value,
    fetch_error: String,
) -> Result<Value, String> {
    let (from, to): (ResetPin, ResetPin) = (object(from)?, object(to)?);
    let pages: Vec<Option<Vec<Value>>> = serde_json::from_value::<Option<_>>(pages)
        .map_err(bridge)?
        .unwrap_or_default();
    let mut pages = pages.into_iter();
    let mut fetched = Vec::new();
    let fetch = |after: i64| {
        fetched.push(after);
        match pages.next() {
            Some(page) => page
                .unwrap_or_default()
                .into_iter()
                .map(object::<Reset>)
                .collect(),
            None if fetch_error.is_empty() => Ok(Vec::new()),
            None => Err(format!(
                "{fetch_error} (call {}, after {after})",
                fetched.len() - 1
            )),
        }
    };
    let (pin, passed) = text(noxa_olmdir::verify_reset_chain(
        &from,
        &to,
        &bytes(&key)?,
        &server,
        &principal,
        &device,
        fetch,
    ))?;
    Ok(json!({ "Pin": pin, "Passed": passed, "Fetched": fetched }))
}
