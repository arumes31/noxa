//! Signed key records: an account's encryption key bound to its Ed25519
//! identity. Port of `internal/e2ee/key_record.go`.

use std::fmt;
use std::fmt::Write as _;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use serde_json::Value;
use sha2::{Digest, Sha256};

use noxa_gocompat_ed25519::{sign, verify};

use crate::{SIGNING_PRIVATE_KEY_SIZE, valid_ed25519_key, valid_x25519_key};

const KEY_RECORD_PREFIX: &str = "noxa-dm-key-v1:";

/// The one error of every key record function.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyRecordError;

impl fmt::Display for KeyRecordError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a valid signed encryption identity is required; update the peer client")
    }
}

impl std::error::Error for KeyRecordError {}

/// Binds an account UID and its encryption key to an Ed25519 identity.
/// Account aliases are authenticated by the server on publication; peers
/// retain the signing identity on first contact and require confirmation
/// for changes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct KeyRecord {
    pub unique_id: String,
    pub signing_key: Vec<u8>,
    pub encryption_key: Vec<u8>,
    pub signature: Vec<u8>,
}

/// A string as `json.Marshal` of Go 1.27.5 writes it (measured, and
/// recorded in `rust/e2ee-rs`): `<`, `>`, `&`, U+2028 and U+2029 are
/// escaped as well, U+0008 and U+000C are `\b` and `\f`, U+007F is written
/// as it is. This text is what gets signed, so it must stay what the Go
/// release of the other clients writes; `rust/MAP.md` says what that means
/// for a Go release that escapes otherwise.
fn go_json_string(s: &str, out: &mut String) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\0'..='\u{1f}' | '<' | '>' | '&' | '\u{2028}' | '\u{2029}' => {
                write!(out, "\\u{:04x}", c as u32).expect("writing to a string");
            }
            _ => out.push(c),
        }
    }
    out.push('"');
}

/// A JSON object as Go's `json.Marshal` writes a struct with a string field
/// followed by byte slice fields.
fn go_json(uid: (&str, &str), bytes: &[(&str, &[u8])]) -> Vec<u8> {
    let mut out = format!("{{\"{}\":", uid.0);
    go_json_string(uid.1, &mut out);
    for (name, value) in bytes {
        write!(out, ",\"{name}\":\"{}\"", STANDARD.encode(value)).expect("writing to a string");
    }
    out.push('}');
    out.into_bytes()
}

impl KeyRecord {
    /// JSON has unambiguous string and byte-string boundaries. The domain is
    /// distinct from authentication challenges and signed prekey bundles.
    fn payload(&self) -> Vec<u8> {
        let fields = [
            ("SigningKey", &*self.signing_key),
            ("EncryptionKey", &*self.encryption_key),
        ];
        [
            b"noxa/dm-identity/v1\0".as_slice(),
            &go_json(("UID", &self.unique_id), &fields),
        ]
        .concat()
    }

    fn json(&self) -> Vec<u8> {
        let fields = [
            ("signing_key", &*self.signing_key),
            ("encryption_key", &*self.encryption_key),
            ("signature", &*self.signature),
        ];
        go_json(("uid", &self.unique_id), &fields)
    }

    /// The encryption key: its first 32 bytes, filled up with zeros.
    pub fn public_key(&self) -> [u8; 32] {
        let mut key = [0; 32];
        let n = self.encryption_key.len().min(32);
        key[..n].copy_from_slice(&self.encryption_key[..n]);
        key
    }

    /// SHA-256 of the signing key, in hex.
    pub fn fingerprint(&self) -> String {
        hex(&Sha256::digest(&self.signing_key))
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Signs a key record for `uid` with an Ed25519 private key as Go holds it
/// (seed, then public key) and returns its text form.
pub fn sign_key_record(
    uid: &str,
    encryption: &[u8; 32],
    private: &[u8],
) -> Result<String, KeyRecordError> {
    let private: &[u8; SIGNING_PRIVATE_KEY_SIZE] =
        private.try_into().map_err(|_| KeyRecordError)?;
    let mut record = KeyRecord {
        unique_id: uid.to_owned(),
        signing_key: private[32..].to_vec(),
        encryption_key: encryption.to_vec(),
        signature: Vec::new(),
    };
    record.signature = sign(private, &record.payload())
        .ok_or(KeyRecordError)?
        .to_vec();
    let encoded = format!("{KEY_RECORD_PREFIX}{}", STANDARD.encode(record.json()));
    parse_key_record(&encoded, uid)?;
    Ok(encoded)
}

/// Decodes a key record and requires it to be the one of `uid`.
pub fn parse_key_record(encoded: &str, uid: &str) -> Result<KeyRecord, KeyRecordError> {
    decode_key_record(encoded)
        .ok()
        .filter(|r| r.unique_id == uid)
        .ok_or(KeyRecordError)
}

/// Decodes a key record and checks its form and its signature. Only the
/// exact text [`sign_key_record`] writes is accepted.
pub fn decode_key_record(encoded: &str) -> Result<KeyRecord, KeyRecordError> {
    let body = encoded
        .strip_prefix(KEY_RECORD_PREFIX)
        .filter(|_| encoded.len() <= 2048)
        .ok_or(KeyRecordError)?;
    let json = STANDARD.decode(body).map_err(|_| KeyRecordError)?;
    let value: Value = serde_json::from_slice(&json).map_err(|_| KeyRecordError)?;
    let bytes = |name: &str| {
        value
            .get(name)?
            .as_str()
            .and_then(|text| STANDARD.decode(text).ok())
    };
    let field = |name: &str| bytes(name).ok_or(KeyRecordError);
    let r = KeyRecord {
        unique_id: value
            .get("uid")
            .and_then(Value::as_str)
            .ok_or(KeyRecordError)?
            .to_owned(),
        signing_key: field("signing_key")?,
        encryption_key: field("encryption_key")?,
        signature: field("signature")?,
    };
    // Whatever the JSON parser took, the record counts only when it is the
    // exact bytes Go writes for it.
    let valid = r.json() == json
        && STANDARD.encode(&json) == body
        && !r.unique_id.is_empty()
        && r.unique_id.len() <= 256
        && !r.unique_id.contains('\0')
        && r.signing_key.len() == 32
        && r.encryption_key.len() == 32
        && r.signature.len() == 64
        && valid_ed25519_key(&r.signing_key)
        && verify(&r.signing_key, &r.payload(), &r.signature)
        // Reject low-order X25519 keys at the common signature boundary.
        && valid_x25519_key(&r.encryption_key);
    if valid { Ok(r) } else { Err(KeyRecordError) }
}

/// Reports whether `uid` is the key-derived unique ID
/// (base64(base64(sha256(key)))) of the signing key with this fingerprint.
/// Such a uid is bound to that key: no other key can ever speak for it, so a
/// different key for it is a substitution, not a legitimate change. Password
/// accounts also carry uids of this shape (from a discarded server key), so
/// the shape alone proves nothing.
pub fn fingerprint_certifies_uid(fingerprint: &str, uid: &str) -> bool {
    let digit = |b: u8| (b as char).to_digit(16).map(|d| d as u8);
    let sum: Option<Vec<u8>> = fingerprint
        .as_bytes()
        .chunks(2)
        .map(|pair| Some(digit(pair[0])? << 4 | digit(*pair.get(1)?)?))
        .collect();
    sum.is_some_and(|sum| sum.len() == 32 && STANDARD.encode(STANDARD.encode(sum)) == uid)
}
