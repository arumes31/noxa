//! Time-limited coturn REST TURN credentials (draft-uberti-behave-turn-rest-00)
//! and RFC 5389 long-term credential key derivation (port of `internal/turn/turn.go`).

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use aws_lc_rs::hmac;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use md5::{Digest as _, Md5};
use subtle::ConstantTimeEq;

/// Mints a coturn REST credential `(username, credential)` valid until
/// `now + ttl`.
///
/// Format: `username = "<expiry unix>:<label>"`,
/// `credential = base64(HMAC-SHA1(secret, username))`.
#[must_use]
pub fn credentials(secret: &str, label: &str, ttl: Duration, now: SystemTime) -> (String, String) {
    let target = now + ttl;
    let expiry_unix = match target.duration_since(UNIX_EPOCH) {
        Ok(d) => i64::try_from(d.as_secs()).unwrap_or(i64::MAX),
        Err(e) => {
            let secs = i64::try_from(e.duration().as_secs()).unwrap_or(i64::MAX);
            if e.duration().subsec_nanos() == 0 {
                -secs
            } else {
                -secs - 1
            }
        }
    };
    credentials_at_unix(secret, label, expiry_unix)
}

/// Deterministic helper minting `(username, credential)` for an explicit Unix
/// expiry timestamp in seconds.
#[must_use]
pub fn credentials_at_unix(secret: &str, label: &str, expiry_unix: i64) -> (String, String) {
    let username = format!("{expiry_unix}:{label}");
    let key = hmac::Key::new(hmac::HMAC_SHA1_FOR_LEGACY_USE_ONLY, secret.as_bytes());
    let tag = hmac::sign(&key, username.as_bytes());
    let credential = BASE64_STANDARD.encode(tag.as_ref());
    (username, credential)
}

/// Verifies a coturn REST `(username, credential)` pair in constant time and
/// checks that the embedded Unix expiry timestamp has not passed (`expiry >= now_unix`).
#[must_use]
pub fn verify_credentials(secret: &str, username: &str, credential: &str, now_unix: i64) -> bool {
    let Some((expiry_str, _label)) = username.split_once(':') else {
        return false;
    };
    let Ok(expiry) = expiry_str.parse::<i64>() else {
        return false;
    };
    if expiry < now_unix {
        return false;
    }
    let key = hmac::Key::new(hmac::HMAC_SHA1_FOR_LEGACY_USE_ONLY, secret.as_bytes());
    let expected_tag = hmac::sign(&key, username.as_bytes());
    let expected_b64 = BASE64_STANDARD.encode(expected_tag.as_ref());
    bool::from(expected_b64.as_bytes().ct_eq(credential.as_bytes()))
}

/// Computes the RFC 5389 long-term credential key `MD5(username ":" realm ":" password)`,
/// matching `pion/turn.GenerateAuthKey`.
#[must_use]
pub fn generate_auth_key(username: &str, realm: &str, password: &str) -> [u8; 16] {
    let mut hasher = Md5::new();
    hasher.update(username.as_bytes());
    hasher.update(b":");
    hasher.update(realm.as_bytes());
    hasher.update(b":");
    hasher.update(password.as_bytes());
    let digest = hasher.finalize();
    let mut out = [0u8; 16];
    out.copy_from_slice(&digest);
    out
}
