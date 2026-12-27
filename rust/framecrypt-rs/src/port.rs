//! Adapter between the rust-anything bridge and `noxa_framecrypt`.
//! The port itself lives in `rust/crates/noxa-framecrypt`.
//!
//! The Go side of the bridge is `testdata/framecrypt`. It drives an Encryptor
//! with a list of calls and takes the bytes `crypto/rand` yields as a
//! parameter: those bytes, then zeros. A Go `[]byte` is a list of numbers
//! where a call crosses in the binary form, and base64 (null for nil) where
//! it crosses as JSON, which is every call with a struct or a nil result.

#![forbid(unsafe_code)]

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use noxa_framecrypt::{Encryptor, Error};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

fn bytes(values: Vec<i64>) -> Vec<u8> {
    values.into_iter().map(|v| v as u8).collect()
}

fn ints(bytes: &[u8]) -> Vec<i64> {
    bytes.iter().map(|&b| b.into()).collect()
}

/// A `[]byte` of a JSON call: base64, null, or the list a recording holds.
fn json_bytes(value: &Value) -> Result<Vec<u8>, String> {
    match value {
        Value::Null => Ok(Vec::new()),
        Value::String(text) => STANDARD.decode(text).map_err(|e| format!("bridge: {e}")),
        list => serde_json::from_value(list.clone()).map_err(|e| format!("bridge: {e}")),
    }
}

/// `Call` of `framecrypt/adapter.go`.
#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Call {
    op: String,
    epoch: u64,
    kid: u8,
    data: Value,
    #[serde(rename = "SSRC")]
    ssrc: u32,
    timestamp: u32,
}

/// `Result` of `framecrypt/adapter.go`.
#[derive(Serialize, Default)]
#[serde(rename_all = "PascalCase")]
struct CallResult {
    err: String,
    no_key: bool,
    data: Option<String>,
    epoch: u64,
    #[serde(rename = "OK")]
    ok: bool,
}

/// Port of `SplitAnnexB` (`framecrypt/adapter.go:17`). Go returns a nil
/// slice where there is no NAL unit.
pub fn split_annex_b(b: Value) -> Result<Value, String> {
    let b = json_bytes(&b)?;
    let lists: Vec<_> = noxa_framecrypt::split_annex_b(&b)
        .into_iter()
        .map(ints)
        .collect();
    Ok(if lists.is_empty() {
        Value::Null
    } else {
        json!(lists)
    })
}

/// Port of `SplitAnnexBCount` (`framecrypt/adapter.go:22`).
pub fn split_annex_b_count(b: Value) -> Result<i64, String> {
    let b = json_bytes(&b)?;
    Ok(noxa_framecrypt::split_annex_b(&b).len() as i64)
}

/// Port of `CanonicalH264` (`framecrypt/adapter.go:27`).
pub fn canonical_h264(au: Vec<i64>, sps: Vec<i64>, pps: Vec<i64>) -> Result<Value, String> {
    let (out, keyframe) = noxa_framecrypt::canonical_h264(&bytes(au), &bytes(sps), &bytes(pps))
        .map_err(|e| e.to_string())?;
    Ok(json!([ints(&out), keyframe]))
}

/// Port of `Encryptor` (`framecrypt/adapter.go:75`).
pub fn encryptor(random: Value, calls: Option<Vec<Value>>) -> Result<Vec<Value>, String> {
    let mut random = json_bytes(&random)?.into_iter();
    let mut enc = Encryptor::with_random(move |buf| buf.fill_with(|| random.next().unwrap_or(0)));
    calls
        .unwrap_or_default()
        .into_iter()
        .map(|call| {
            let call: Call = serde_json::from_value(call).map_err(|e| format!("bridge: {e}"))?;
            let data = json_bytes(&call.data)?;
            let mut result = CallResult::default();
            let outcome = match call.op.as_str() {
                "SetKey" => enc
                    .set_key(call.epoch, call.kid, &data)
                    .map_err(|e| e.to_string()),
                "Activate" => enc.activate(call.epoch).map_err(|e| e.to_string()),
                "Retire" => {
                    enc.retire(call.epoch);
                    Ok(())
                }
                "RetireOne" => {
                    enc.retire_one(call.epoch);
                    Ok(())
                }
                "Forget" => {
                    enc.forget();
                    Ok(())
                }
                "Active" => {
                    let active = enc.active();
                    result.epoch = active.unwrap_or(0);
                    result.ok = active.is_some();
                    Ok(())
                }
                "EncryptH264" | "EncryptOpus" => {
                    let sealed = if call.op == "EncryptH264" {
                        enc.encrypt_h264(&data, call.ssrc, call.timestamp)
                    } else {
                        enc.encrypt_opus(&data, call.ssrc, call.timestamp)
                    };
                    result.no_key = sealed == Err(Error::NoKey);
                    sealed
                        .map(|sealed| result.data = Some(STANDARD.encode(sealed)))
                        .map_err(|e| e.to_string())
                }
                _ => Err("adapter: unknown call".to_owned()),
            };
            result.err = outcome.err().unwrap_or_default();
            serde_json::to_value(result).map_err(|e| e.to_string())
        })
        .collect()
}
