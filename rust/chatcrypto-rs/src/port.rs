//! Adapter between the rust-anything bridge and `noxa_chatcrypto`.
//! The port itself lives in `rust/crates/noxa-chatcrypto`.
//!
//! The Go side of the bridge is `testdata/chatcrypto`. Each method of the
//! KEK ring is a function that loads the ring from the environment value
//! first, and the bytes `crypto/rand` yields for the nonce of `Wrap` are a
//! parameter: those bytes, then zeros. The key file does not cross; the
//! tests of the product crate cover it.

#![forbid(unsafe_code)]

use std::path::Path;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use noxa_chatcrypto::KekRing;
use serde_json::{Value, json};

fn bytes(values: Vec<i64>) -> Vec<u8> {
    values.into_iter().map(|v| v as u8).collect()
}

fn ints(bytes: &[u8]) -> Vec<i64> {
    bytes.iter().map(|&b| b.into()).collect()
}

/// `load` of `chatcrypto/adapter.go`: `LoadKEKRing` without a key file.
fn load(env_b64: &str) -> Result<KekRing, String> {
    noxa_chatcrypto::load_kek_ring(Path::new(""), env_b64, false).map_err(|e| e.to_string())
}

/// Port of `WrappedLen` (`chatcrypto/adapter.go:19`).
pub fn wrapped_len() -> Result<i64, String> {
    Ok(noxa_chatcrypto::WRAPPED_LEN as i64)
}

/// Port of `Wrap` (`chatcrypto/adapter.go:52`). This call crosses as JSON,
/// where a Go `[]byte` argument is base64, or null for nil.
pub fn wrap(env_b64: String, random: Value, key: Vec<i64>) -> Result<Value, String> {
    let ring = load(&env_b64)?;
    let random = match random {
        Value::Null => Vec::new(),
        Value::String(text) => STANDARD.decode(text).map_err(|e| format!("bridge: {e}"))?,
        list => serde_json::from_value(list).map_err(|e| format!("bridge: {e}"))?,
    };
    let key: [u8; 32] = bytes(key)
        .try_into()
        .map_err(|_| "bridge: a scope key is 32 bytes")?;
    // Like the adapter's reader: the given bytes, then zeros.
    let mut random = random.into_iter();
    let mut fixed = |buf: &mut [u8]| {
        buf.fill_with(|| random.next().unwrap_or(0));
        Ok(())
    };
    let (kek_id, wrapped) =
        noxa_chatcrypto::deterministic::wrap(&ring, &key, &mut fixed).map_err(|e| e.to_string())?;
    Ok(json!([kek_id, ints(&wrapped)]))
}

/// Port of `Unwrap` (`chatcrypto/adapter.go:62`).
pub fn unwrap(env_b64: String, kek_id: i64, wrapped: Vec<i64>) -> Result<Vec<i64>, String> {
    let key = load(&env_b64)?
        .unwrap(kek_id as u16, &bytes(wrapped))
        .map_err(|e| e.to_string())?;
    Ok(ints(&key))
}

/// Port of `NewestID` (`chatcrypto/adapter.go:75`).
pub fn newest_id(env_b64: String) -> Result<i64, String> {
    Ok(load(&env_b64)?.newest_id().into())
}

/// Port of `IDs` (`chatcrypto/adapter.go:85`).
pub fn i_ds(env_b64: String) -> Result<Vec<i64>, String> {
    Ok(load(&env_b64)?.ids().into_iter().map(i64::from).collect())
}

/// Port of `Fingerprint` (`chatcrypto/adapter.go:96`).
pub fn fingerprint(env_b64: String) -> Result<String, String> {
    Ok(load(&env_b64)?.fingerprint())
}
