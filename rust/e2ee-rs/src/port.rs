//! Adapter between the rust-anything bridge and `noxa_e2ee`.
//! The port itself lives in `rust/crates/noxa-e2ee`.
//!
//! The Go side of the bridge is `testdata/e2ee`. Keys cross as bytes, the
//! methods of `KeyRecord` are functions, and the bytes `crypto/rand` yields
//! for a nonce are a parameter: those bytes, and then the reader is empty.
//! A Go `[]byte` arrives as a list of numbers where the tool gives a call
//! its binary form and as base64 where the call crosses as JSON, null for
//! nil in both; it is answered as a list of numbers.

#![forbid(unsafe_code)]

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use noxa_e2ee::{KeyPair, KeyRecord, PreKeyBundle};
use serde_json::{Value, json};

/// A `[]byte`: a list of numbers, base64, or null.
fn bytes(value: &Value) -> Result<Vec<u8>, String> {
    match value {
        Value::Null => Ok(Vec::new()),
        Value::String(text) => STANDARD.decode(text).map_err(|e| format!("bridge: {e}")),
        list => serde_json::from_value(list.clone()).map_err(|e| format!("bridge: {e}")),
    }
}

fn ints(bytes: &[u8]) -> Vec<i64> {
    bytes.iter().map(|&b| b.into()).collect()
}

/// A `[]byte` field of a struct.
fn field(object: &Value, name: &str) -> Result<Vec<u8>, String> {
    bytes(&object[name])
}

fn number(object: &Value, name: &str) -> Result<u32, String> {
    serde_json::from_value(object[name].clone()).map_err(|e| format!("bridge: {e}"))
}

/// `KeyPair` of `e2ee/adapter.go`.
fn key_pair(value: &Value) -> Result<KeyPair, String> {
    Ok(KeyPair {
        private: field(value, "Private")?,
        public: field(value, "Public")?,
    })
}

/// `KeyRecord` of `e2ee/adapter.go`.
fn key_record(value: &Value) -> Result<KeyRecord, String> {
    Ok(KeyRecord {
        unique_id: value["uid"].as_str().unwrap_or_default().to_owned(),
        signing_key: field(value, "signing_key")?,
        encryption_key: field(value, "encryption_key")?,
        signature: field(value, "signature")?,
    })
}

fn key_record_value(record: KeyRecord) -> Value {
    json!({
        "uid": record.unique_id,
        "signing_key": record.signing_key,
        "encryption_key": record.encryption_key,
        "signature": record.signature,
    })
}

/// The reader of the adapter: the given bytes, then the errors of
/// `io.ReadFull` on an empty reader.
fn fixed_random(random: Vec<u8>) -> impl FnOnce(&mut [u8]) -> Result<(), String> {
    move |buf| match random.len() {
        0 => Err("EOF".into()),
        n if n < buf.len() => Err("unexpected EOF".into()),
        _ => {
            buf.copy_from_slice(&random[..buf.len()]);
            Ok(())
        }
    }
}

/// Port of `FileChunkCiphertextOverhead` (`e2ee/adapter.go`).
pub fn file_chunk_ciphertext_overhead() -> Result<i64, String> {
    Ok(noxa_e2ee::FILE_CHUNK_CIPHERTEXT_OVERHEAD as i64)
}

/// Port of `NewPreKeyBundle` (`e2ee/adapter.go`). Go panics on a private
/// key that is not 64 bytes; no such call is recorded.
pub fn new_pre_key_bundle(
    identity_dh: Value,
    signing_private: Value,
    signed_id: i64,
    signed_pre_key: Value,
    one_time_id: i64,
    one_time_pre_key: Value,
) -> Result<Value, String> {
    let private = bytes(&signing_private)?;
    let private =
        <&[u8; 64]>::try_from(&private[..]).map_err(|_| "ed25519: bad private key length")?;
    let bundle = noxa_e2ee::new_pre_key_bundle(
        &key_pair(&identity_dh)?,
        private,
        signed_id as u32,
        &key_pair(&signed_pre_key)?,
        one_time_id as u32,
        &key_pair(&one_time_pre_key)?,
    )
    .map_err(|e| e.to_string())?;
    // Go keeps a nil public key nil.
    let public = |key: &Value, bytes: Vec<u8>| (!key["Public"].is_null()).then_some(bytes);
    Ok(json!({
        "IdentityDH": public(&identity_dh, bundle.identity_dh),
        "SigningPublic": bundle.signing_public,
        "SignedPreKeyID": bundle.signed_pre_key_id,
        "SignedPreKey": public(&signed_pre_key, bundle.signed_pre_key),
        "Signature": bundle.signature,
        "OneTimePreKeyID": bundle.one_time_pre_key_id,
        "OneTimePreKey": public(&one_time_pre_key, bundle.one_time_pre_key),
    }))
}

/// Port of `VerifyPreKeyBundle` (`e2ee/adapter.go`).
pub fn verify_pre_key_bundle(bundle: Value) -> Result<bool, String> {
    Ok(noxa_e2ee::verify_pre_key_bundle(&PreKeyBundle {
        identity_dh: field(&bundle, "IdentityDH")?,
        signing_public: field(&bundle, "SigningPublic")?,
        signed_pre_key_id: number(&bundle, "SignedPreKeyID")?,
        signed_pre_key: field(&bundle, "SignedPreKey")?,
        signature: field(&bundle, "Signature")?,
        one_time_pre_key_id: number(&bundle, "OneTimePreKeyID")?,
        one_time_pre_key: field(&bundle, "OneTimePreKey")?,
    }))
}

/// Port of `DeriveMessageKey` (`e2ee/adapter.go`).
pub fn derive_message_key(
    root: Value,
    conversation_id: String,
    number: u64,
) -> Result<Vec<i64>, String> {
    Ok(ints(&noxa_e2ee::derive_message_key(
        &bytes(&root)?,
        &conversation_id,
        number,
    )))
}

/// Port of `EncryptFileChunk` (`e2ee/adapter.go`).
pub fn encrypt_file_chunk(
    random: Value,
    master: Value,
    file_id: String,
    index: u64,
    plain: Value,
) -> Result<Vec<i64>, String> {
    let random = fixed_random(bytes(&random)?);
    noxa_e2ee::encrypt_file_chunk_with(random, &bytes(&master)?, &file_id, index, &bytes(&plain)?)
        .map(|blob| ints(&blob))
}

/// Port of `DecryptFileChunk` (`e2ee/adapter.go`). Go's AES-GCM answers an
/// empty chunk with a nil slice.
pub fn decrypt_file_chunk(
    master: Value,
    file_id: String,
    index: u64,
    blob: Value,
) -> Result<Option<Vec<i64>>, String> {
    noxa_e2ee::decrypt_file_chunk(&bytes(&master)?, &file_id, index, &bytes(&blob)?)
        .map(|plain| (!plain.is_empty()).then(|| ints(&plain)))
        .map_err(|e| e.to_string())
}

/// Port of `EqualFingerprint` (`e2ee/adapter.go`).
pub fn equal_fingerprint(a: Value, b: Value) -> Result<bool, String> {
    Ok(noxa_e2ee::equal_fingerprint(&bytes(&a)?, &bytes(&b)?))
}

/// Port of `SignKeyRecord` (`e2ee/adapter.go`).
pub fn sign_key_record(uid: String, encryption: Value, private: Value) -> Result<String, String> {
    let encryption: [u8; 32] = bytes(&encryption)?
        .try_into()
        .map_err(|_| "bridge: an encryption key is 32 bytes")?;
    noxa_e2ee::sign_key_record(&uid, &encryption, &bytes(&private)?).map_err(|e| e.to_string())
}

/// Port of `ParseKeyRecord` (`e2ee/adapter.go`).
pub fn parse_key_record(encoded: String, uid: String) -> Result<Value, String> {
    noxa_e2ee::parse_key_record(&encoded, &uid)
        .map(key_record_value)
        .map_err(|e| e.to_string())
}

/// Port of `DecodeKeyRecord` (`e2ee/adapter.go`).
pub fn decode_key_record(encoded: String) -> Result<Value, String> {
    noxa_e2ee::decode_key_record(&encoded)
        .map(key_record_value)
        .map_err(|e| e.to_string())
}

/// Port of `KeyRecordPublicKey` (`e2ee/adapter.go`).
pub fn key_record_public_key(r: Value) -> Result<Vec<i64>, String> {
    Ok(ints(&key_record(&r)?.public_key()))
}

/// Port of `KeyRecordFingerprint` (`e2ee/adapter.go`).
pub fn key_record_fingerprint(r: Value) -> Result<String, String> {
    Ok(key_record(&r)?.fingerprint())
}

/// Port of `FingerprintCertifiesUID` (`e2ee/adapter.go`).
pub fn fingerprint_certifies_uid(fingerprint: String, uid: String) -> Result<bool, String> {
    Ok(noxa_e2ee::fingerprint_certifies_uid(&fingerprint, &uid))
}
