//! WebAuthn passkey registration, discoverable login, credential deletion,
//! single-use TTL challenge tracking, and passkey delegation certificate
//! verification (port of `internal/server/passkeys.go`).
//!
//! Uses `aws-lc-rs` (ES256, ES384, EdDSA, RS256/RS384/RS512, PS256/PS384/PS512)
//! and a minimal strict CBOR/COSE decoder with zero new external crates and
//! zero `unsafe`.

use std::collections::HashMap;
use std::fmt;
use std::time::{Duration, SystemTime};

use aws_lc_rs::signature::{
    ECDSA_P256_SHA256_ASN1, ECDSA_P384_SHA384_ASN1, ECDSA_P521_SHA512_ASN1, ED25519,
    RSA_PKCS1_2048_8192_SHA256, RSA_PKCS1_2048_8192_SHA384, RSA_PKCS1_2048_8192_SHA512,
    RSA_PSS_2048_8192_SHA256, RSA_PSS_2048_8192_SHA384, RSA_PSS_2048_8192_SHA512,
    UnparsedPublicKey,
};
use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use noxa_auth::{load_public_key, login_failure_scope, source_address_key, verify_challenge};
use noxa_gocompat_ed25519::verify as ed25519_verify;
use noxa_netproto::{
    DEVICE_ACTION_PASSKEY_DELETE, DEVICE_ACTION_PASSKEY_LOGIN_BEGIN,
    DEVICE_ACTION_PASSKEY_LOGIN_FINISH, DEVICE_ACTION_PASSKEY_REGISTER_BEGIN,
    DEVICE_ACTION_PASSKEY_REGISTER_FINISH, DEVICE_EVENT_LINKED, DeviceEvent, DeviceRequest,
    DeviceResult, DmDevice, LINK_STATE_APPROVED, MAX_PASSKEY_PROOF, MSG_DEVICE_RESULT, MessageType,
    PasskeyCertificate, PasskeyInfo, PasskeyLoginProof, WireDecode, WireEncode,
    device_approval_transcript, device_key_claim_transcript, passkey_device_challenge,
};
use noxa_store::{DEVICE_KIND_WEB, Device, NewDevice, Passkey, canonical_device_key};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use time::OffsetDateTime;
use url::Url;
use zeroize::Zeroizing;

use crate::deps::{BackendError, PasskeyStore};
use crate::devices::device_info;
use crate::hub::{
    Client, DispatchError, ERR_CODE_MALFORMED, ERR_CODE_NOT_FOUND, ERR_CODE_PERMISSION_DENIED,
    ERR_CODE_UNAVAILABLE, TcpServer,
};

/// Lifetime of a pending WebAuthn registration or login ceremony (2 minutes).
pub const PASSKEY_CEREMONY_TTL: Duration = Duration::from_secs(120);

/// Pending single-use WebAuthn ceremony stored on a connection.
#[derive(Clone)]
pub struct PasskeyCeremony {
    pub action: String,
    pub challenge: String,
    pub user_handle: Vec<u8>,
    pub expires: SystemTime,
    pub nonce: Zeroizing<Vec<u8>>,
    pub ed_public: String,
    pub x_public: String,
}

impl fmt::Debug for PasskeyCeremony {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PasskeyCeremony")
            .field("action", &self.action)
            .field("challenge", &"[REDACTED]")
            .field("expires", &self.expires)
            .field("has_nonce", &!self.nonce.is_empty())
            .finish()
    }
}

fn is_zero_i64(v: &i64) -> bool {
    *v == 0
}

/// WebAuthn credential flags persisted alongside a stored credential
/// (matching Go `webauthn.CredentialFlags` JSON tags).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredCredentialFlags {
    #[serde(default, rename = "userPresent", alias = "UserPresent")]
    pub user_present: bool,
    #[serde(default, rename = "userVerified", alias = "UserVerified")]
    pub user_verified: bool,
    #[serde(default, rename = "backupEligible", alias = "BackupEligible")]
    pub backup_eligible: bool,
    #[serde(default, rename = "backupState", alias = "BackupState")]
    pub backup_state: bool,
}

/// Stored WebAuthn credential JSON persisted in `webauthn_credentials.credential`.
/// Uses Go `webauthn.Credential` JSON field names (accepting legacy PascalCase
/// aliases on read) and preserves unknown Go-written fields via `extra`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoredCredential {
    #[serde(rename = "id", alias = "ID")]
    pub id: String,
    /// Raw COSE-encoded public key bytes (base64 standard).
    #[serde(rename = "publicKey", alias = "PublicKey")]
    pub public_key: String,
    /// COSE algorithm identifier (`-7` ES256, `-35` ES384, `-36` ES512, `-8` EdDSA, `-257` RS256, etc.).
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub algorithm: i64,
    /// SPKI DER public key bytes (base64 standard), derived from COSE key.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub spki_der: String,
    /// WebAuthn authenticator flags (`UP`, `UV`, `BE`, `BS`).
    #[serde(default, rename = "flags", alias = "Flags")]
    pub flags: StoredCredentialFlags,
    #[serde(default, rename = "authenticator", alias = "Authenticator")]
    pub authenticator: StoredAuthenticator,
    /// Preserves Go-written fields (`attestationType`, `attestationFormat`,
    /// `transport`, `attestation`, `extensions`, etc.) across login updates.
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct StoredAuthenticator {
    #[serde(default, rename = "signCount", alias = "SignCount")]
    pub sign_count: u32,
    /// Preserves Go-written authenticator fields (`AAGUID`, `cloneWarning`,
    /// `attachment`, etc.) across login updates.
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

/// Relying party configuration extracted from `Config`.
struct RelyingParty {
    rp_id: String,
    rp_display_name: String,
    rp_origins: Vec<String>,
}

/// Projects `store::Passkey` rows into wire `netproto::PasskeyInfo`.
#[must_use]
pub fn passkey_infos(rows: &[Passkey]) -> Vec<PasskeyInfo> {
    rows.iter()
        .map(|row| PasskeyInfo {
            passkey_id: URL_SAFE_NO_PAD.encode(&row.credential_id),
            name: row.name.clone(),
            device_id: row.device_id.clone(),
            created_at: row.created_at.unix_timestamp(),
            last_used_at: row.last_used_at.map_or(0, OffsetDateTime::unix_timestamp),
        })
        .collect()
}

fn decode_b64url_flexible(s: &str) -> Result<Vec<u8>, &'static str> {
    URL_SAFE_NO_PAD
        .decode(s.trim_end_matches('='))
        .map_err(|_| "invalid base64url")
}

// --- Minimal strict CBOR decoder for WebAuthn attestationObject & COSE keys ---

const MAX_CBOR_BYTES: usize = 65_536;
const MAX_CBOR_ITEMS: usize = 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
enum CborValue {
    Uint(u64),
    NegInt(i128),
    Bytes(Vec<u8>),
    Text(String),
    Array(Vec<CborValue>),
    Map(Vec<(CborValue, CborValue)>),
    Other(u8, u64),
}

impl CborValue {
    fn as_i64(&self) -> Option<i64> {
        match *self {
            Self::Uint(u) => i64::try_from(u).ok(),
            Self::NegInt(n) => i64::try_from(n).ok(),
            _ => None,
        }
    }

    fn as_bytes(&self) -> Option<&[u8]> {
        match self {
            Self::Bytes(b) => Some(b),
            _ => None,
        }
    }

    fn map_get_text(&self, key: &str) -> Option<&CborValue> {
        let Self::Map(entries) = self else {
            return None;
        };
        entries.iter().find_map(|(k, v)| match k {
            Self::Text(t) if t == key => Some(v),
            _ => None,
        })
    }

    fn map_get_int(&self, key: i64) -> Option<&CborValue> {
        let Self::Map(entries) = self else {
            return None;
        };
        entries
            .iter()
            .find_map(|(k, v)| (k.as_i64() == Some(key)).then_some(v))
    }
}

fn cbor_decode(input: &[u8]) -> Result<(CborValue, usize), &'static str> {
    cbor_decode_depth(input, 0)
}

fn cbor_decode_depth(input: &[u8], depth: usize) -> Result<(CborValue, usize), &'static str> {
    if depth > 16 || input.is_empty() {
        return Err("invalid CBOR");
    }
    let head = input[0];
    let major = head >> 5;
    let info = head & 0x1f;
    let (arg, mut pos) = match info {
        0..=23 => (u64::from(info), 1usize),
        24 => {
            if input.len() < 2 {
                return Err("truncated CBOR");
            }
            let val = u64::from(input[1]);
            if major <= 6 && val < 24 {
                return Err("non-canonical CBOR integer");
            }
            if major == 7 && val < 32 {
                return Err("non-canonical CBOR simple value");
            }
            (val, 2)
        }
        25 => {
            if input.len() < 3 {
                return Err("truncated CBOR");
            }
            let val = u64::from(u16::from_be_bytes([input[1], input[2]]));
            if major <= 6 && val <= u64::from(u8::MAX) {
                return Err("non-canonical CBOR integer");
            }
            (val, 3)
        }
        26 => {
            if input.len() < 5 {
                return Err("truncated CBOR");
            }
            let val = u64::from(u32::from_be_bytes([input[1], input[2], input[3], input[4]]));
            if major <= 6 && val <= u64::from(u16::MAX) {
                return Err("non-canonical CBOR integer");
            }
            (val, 5)
        }
        27 => {
            if input.len() < 9 {
                return Err("truncated CBOR");
            }
            let mut arr = [0u8; 8];
            arr.copy_from_slice(&input[1..9]);
            let val = u64::from_be_bytes(arr);
            if major <= 6 && val <= u64::from(u32::MAX) {
                return Err("non-canonical CBOR integer");
            }
            (val, 9)
        }
        _ => return Err("unsupported CBOR additional info"),
    };

    match major {
        0 => Ok((CborValue::Uint(arg), pos)),
        1 => Ok((CborValue::NegInt(-1 - i128::from(arg)), pos)),
        2 => {
            let len = usize::try_from(arg).map_err(|_| "CBOR length overflow")?;
            if len > MAX_CBOR_BYTES || input.len().saturating_sub(pos) < len {
                return Err("invalid CBOR bytes length");
            }
            let out = input[pos..pos + len].to_vec();
            Ok((CborValue::Bytes(out), pos + len))
        }
        3 => {
            let len = usize::try_from(arg).map_err(|_| "CBOR length overflow")?;
            if len > MAX_CBOR_BYTES || input.len().saturating_sub(pos) < len {
                return Err("invalid CBOR text length");
            }
            let s = std::str::from_utf8(&input[pos..pos + len])
                .map_err(|_| "invalid UTF-8 in CBOR")?
                .to_string();
            Ok((CborValue::Text(s), pos + len))
        }
        4 => {
            let count = usize::try_from(arg).map_err(|_| "CBOR array overflow")?;
            if count > MAX_CBOR_ITEMS || count > input.len().saturating_sub(pos) {
                return Err("CBOR array too large");
            }
            let mut items = Vec::with_capacity(count.min(64));
            for _ in 0..count {
                let (val, used) = cbor_decode_depth(&input[pos..], depth + 1)?;
                pos += used;
                items.push(val);
            }
            Ok((CborValue::Array(items), pos))
        }
        5 => {
            let count = usize::try_from(arg).map_err(|_| "CBOR map overflow")?;
            if count > MAX_CBOR_ITEMS || count.saturating_mul(2) > input.len().saturating_sub(pos) {
                return Err("CBOR map too large");
            }
            let mut entries: Vec<(CborValue, CborValue)> = Vec::with_capacity(count.min(64));
            for _ in 0..count {
                let (k, k_used) = cbor_decode_depth(&input[pos..], depth + 1)?;
                pos += k_used;
                if entries.iter().any(|(existing_k, _)| existing_k == &k) {
                    return Err("duplicate CBOR map key");
                }
                let (v, v_used) = cbor_decode_depth(&input[pos..], depth + 1)?;
                pos += v_used;
                entries.push((k, v));
            }
            Ok((CborValue::Map(entries), pos))
        }
        6 => {
            let (inner, used) = cbor_decode_depth(&input[pos..], depth + 1)?;
            Ok((inner, pos + used))
        }
        7 => Ok((CborValue::Other(info, arg), pos)),
        _ => Err("invalid CBOR major type"),
    }
}

// --- COSE public key -> SPKI DER & aws-lc-rs verification ---

fn der_len(len: usize) -> Result<Vec<u8>, &'static str> {
    if len > 0xffff {
        return Err("DER length exceeds limit");
    }
    if len < 0x80 {
        Ok(vec![len as u8])
    } else if len <= 0xff {
        Ok(vec![0x81, len as u8])
    } else {
        Ok(vec![0x82, (len >> 8) as u8, (len & 0xff) as u8])
    }
}

fn der_tlv(tag: u8, body: &[u8]) -> Result<Vec<u8>, &'static str> {
    let encoded_len = der_len(body.len())?;
    let mut out = Vec::with_capacity(1 + encoded_len.len() + body.len());
    out.push(tag);
    out.extend_from_slice(&encoded_len);
    out.extend_from_slice(body);
    Ok(out)
}

fn der_bit_string(bytes: &[u8]) -> Result<Vec<u8>, &'static str> {
    let mut body = Vec::with_capacity(1 + bytes.len());
    body.push(0x00);
    body.extend_from_slice(bytes);
    der_tlv(0x03, &body)
}

fn strip_leading_zeros(bytes: &[u8]) -> &[u8] {
    bytes
        .iter()
        .position(|&b| b != 0)
        .map_or(&[], |i| &bytes[i..])
}

fn der_unsigned_int(bytes: &[u8]) -> Result<Vec<u8>, &'static str> {
    let trimmed = strip_leading_zeros(bytes);
    let trimmed = if trimmed.is_empty() { &[0u8] } else { trimmed };
    let mut body = Vec::with_capacity(trimmed.len() + 1);
    if trimmed[0] & 0x80 != 0 {
        body.push(0x00);
    }
    body.extend_from_slice(trimmed);
    der_tlv(0x02, &body)
}

fn cose_verifier(alg: i64) -> Option<&'static dyn aws_lc_rs::signature::VerificationAlgorithm> {
    match alg {
        -7 => Some(&ECDSA_P256_SHA256_ASN1),
        -35 => Some(&ECDSA_P384_SHA384_ASN1),
        -36 => Some(&ECDSA_P521_SHA512_ASN1),
        -8 => Some(&ED25519),
        -257 => Some(&RSA_PKCS1_2048_8192_SHA256),
        -258 => Some(&RSA_PKCS1_2048_8192_SHA384),
        -259 => Some(&RSA_PKCS1_2048_8192_SHA512),
        -37 => Some(&RSA_PSS_2048_8192_SHA256),
        -38 => Some(&RSA_PSS_2048_8192_SHA384),
        -39 => Some(&RSA_PSS_2048_8192_SHA512),
        _ => None,
    }
}

/// Parses a COSE_Key CBOR value at the start of `cose_bytes`, validating the
/// cryptographic public key material and returning `(cose_alg, spki_der, raw_verify_key, bytes_used)`.
#[allow(clippy::type_complexity)]
fn parse_cose_public_key_prefix(
    cose_bytes: &[u8],
) -> Result<(i64, Vec<u8>, Vec<u8>, usize), &'static str> {
    let (val, used) = cbor_decode(cose_bytes)?;
    if !matches!(val, CborValue::Map(_)) {
        return Err("COSE key must be a CBOR map");
    }
    let kty = val
        .map_get_int(1)
        .and_then(CborValue::as_i64)
        .ok_or("missing kty")?;
    let alg = val
        .map_get_int(3)
        .and_then(CborValue::as_i64)
        .ok_or("missing alg")?;
    match kty {
        // OKP (Ed25519)
        1 => {
            let crv = val
                .map_get_int(-1)
                .and_then(CborValue::as_i64)
                .ok_or("missing crv")?;
            let x = val
                .map_get_int(-2)
                .and_then(CborValue::as_bytes)
                .ok_or("missing x")?;
            if crv != 6 || alg != -8 || x.len() != 32 {
                return Err("unsupported OKP key");
            }
            UnparsedPublicKey::new(&ED25519, x)
                .parse()
                .map_err(|_| "invalid Ed25519 public key")?;
            // SPKI for Ed25519: SEQUENCE { SEQUENCE { OID 1.3.101.112 }, BIT STRING x }
            let alg_id = der_tlv(0x30, &[0x06, 0x03, 0x2b, 0x65, 0x70])?;
            let mut spki_body = alg_id;
            spki_body.extend_from_slice(&der_bit_string(x)?);
            Ok((alg, der_tlv(0x30, &spki_body)?, x.to_vec(), used))
        }
        // EC2 (P-256 / P-384 / P-521)
        2 => {
            let crv = val
                .map_get_int(-1)
                .and_then(CborValue::as_i64)
                .ok_or("missing crv")?;
            let x = val
                .map_get_int(-2)
                .and_then(CborValue::as_bytes)
                .ok_or("missing x")?;
            let y = val
                .map_get_int(-3)
                .and_then(CborValue::as_bytes)
                .ok_or("missing y")?;
            let (coord_len, curve_oid, verifier): (
                usize,
                &[u8],
                &'static dyn aws_lc_rs::signature::VerificationAlgorithm,
            ) = match (crv, alg) {
                (1, -7) => (
                    32,
                    &[0x06, 0x08, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07],
                    &ECDSA_P256_SHA256_ASN1,
                ),
                (2, -35) => (
                    48,
                    &[0x06, 0x05, 0x2b, 0x81, 0x04, 0x00, 0x22],
                    &ECDSA_P384_SHA384_ASN1,
                ),
                (3, -36) => (
                    66,
                    &[0x06, 0x05, 0x2b, 0x81, 0x04, 0x00, 0x23],
                    &ECDSA_P521_SHA512_ASN1,
                ),
                _ => return Err("unsupported EC2 curve/alg"),
            };
            if x.len() != coord_len || y.len() != coord_len {
                return Err("invalid EC2 coordinate length");
            }
            let mut uncompressed = Vec::with_capacity(1 + 2 * coord_len);
            uncompressed.push(0x04);
            uncompressed.extend_from_slice(x);
            uncompressed.extend_from_slice(y);
            // Validate (x, y) lies on the NIST curve via AWS-LC.
            UnparsedPublicKey::new(verifier, &uncompressed)
                .parse()
                .map_err(|_| "EC2 public key point not on curve")?;
            let mut alg_seq = vec![0x06, 0x07, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01];
            alg_seq.extend_from_slice(curve_oid);
            let mut spki_body = der_tlv(0x30, &alg_seq)?;
            spki_body.extend_from_slice(&der_bit_string(&uncompressed)?);
            Ok((alg, der_tlv(0x30, &spki_body)?, uncompressed, used))
        }
        // RSA
        3 => {
            let n_raw = val
                .map_get_int(-1)
                .and_then(CborValue::as_bytes)
                .ok_or("missing n")?;
            let e_raw = val
                .map_get_int(-2)
                .and_then(CborValue::as_bytes)
                .ok_or("missing e")?;
            if !matches!(alg, -257 | -258 | -259 | -37 | -38 | -39) {
                return Err("unsupported RSA algorithm");
            }
            let n = strip_leading_zeros(n_raw);
            let e = strip_leading_zeros(e_raw);
            if !(256..=1024).contains(&n.len())
                || !(1..=8).contains(&e.len())
                || (e[e.len() - 1] & 1) == 0
                || (e.len() == 1 && e[0] == 1)
            {
                return Err("invalid RSA key parameters");
            }
            let mut rsa_pub_body = der_unsigned_int(n)?;
            rsa_pub_body.extend_from_slice(&der_unsigned_int(e)?);
            let rsa_pub_der = der_tlv(0x30, &rsa_pub_body)?;
            let verifier = cose_verifier(alg).ok_or("unsupported RSA algorithm")?;
            UnparsedPublicKey::new(verifier, &rsa_pub_der)
                .parse()
                .map_err(|_| "invalid RSA public key")?;
            // rsaEncryption OID 1.2.840.113549.1.1.1 + NULL
            let alg_id = der_tlv(
                0x30,
                &[
                    0x06, 0x09, 0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x01, 0x05, 0x00,
                ],
            )?;
            let mut spki_body = alg_id;
            spki_body.extend_from_slice(&der_bit_string(&rsa_pub_der)?);
            Ok((alg, der_tlv(0x30, &spki_body)?, rsa_pub_der, used))
        }
        _ => Err("unsupported COSE key type"),
    }
}

/// Parses a standalone COSE_Key CBOR blob into `(cose_alg, spki_der, raw_verify_key)`,
/// rejecting any trailing bytes.
fn parse_cose_public_key(cose_bytes: &[u8]) -> Result<(i64, Vec<u8>, Vec<u8>), &'static str> {
    let (alg, spki, raw, used) = parse_cose_public_key_prefix(cose_bytes)?;
    if used != cose_bytes.len() {
        return Err("trailing bytes in COSE key");
    }
    Ok((alg, spki, raw))
}

fn verify_cose_signature(
    cose_bytes: &[u8],
    signed: &[u8],
    signature: &[u8],
) -> Result<(), &'static str> {
    let (alg, _spki, raw_key) = parse_cose_public_key(cose_bytes)?;
    let verifier = cose_verifier(alg).ok_or("unsupported COSE algorithm")?;
    UnparsedPublicKey::new(verifier, raw_key)
        .verify(signed, signature)
        .map_err(|_| "signature verification failed")
}

fn parse_and_validate_credential_id(id: &str, raw_id: &str) -> Result<Vec<u8>, &'static str> {
    if raw_id.is_empty() && id.is_empty() {
        return Err("missing credential id");
    }
    let decoded_raw = if !raw_id.is_empty() {
        Some(decode_b64url_flexible(raw_id)?)
    } else {
        None
    };
    let decoded_id = if !id.is_empty() {
        Some(decode_b64url_flexible(id)?)
    } else {
        None
    };
    match (decoded_raw, decoded_id) {
        (Some(r), Some(i)) => {
            if r.is_empty() || r != i {
                return Err("id and rawId mismatch");
            }
            Ok(r)
        }
        (Some(r), None) | (None, Some(r)) => {
            if r.is_empty() {
                return Err("missing credential id");
            }
            Ok(r)
        }
        (None, None) => Err("missing credential id"),
    }
}

// --- Built-in PasskeyCertificate chain verifier (`deviceproof.CertificateIssuer`) ---

fn valid_rpid(rpid: &str) -> bool {
    if rpid.is_empty()
        || rpid.len() > 253
        || rpid != rpid.to_ascii_lowercase()
        || !rpid.contains('.')
        || rpid.parse::<std::net::IpAddr>().is_ok()
    {
        return false;
    }
    rpid.split('.').all(|label| {
        !label.is_empty()
            && label.len() <= 63
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    })
}

/// Verifies a [`PasskeyCertificate`]'s signed device approval chain against the
/// pinned first device Ed25519 key (`deviceproof.CertificateIssuer`).
pub fn verify_passkey_certificate_issuer(
    c: &PasskeyCertificate,
    principal: &str,
    pinned: &[u8; 32],
) -> Result<[u8; 32], &'static str> {
    if c.principal != principal || c.chain.is_empty() || c.chain.len() > 32 {
        return Err("unverified passkey device authorization");
    }
    for field in [
        &c.principal,
        &c.issuer,
        &c.credential_id,
        &c.rp_id,
        &c.origin,
    ] {
        if field.is_empty() || field.len() > 2048 || field.contains(['\r', '\n']) {
            return Err("unverified passkey device authorization");
        }
    }
    let parsed_origin =
        Url::parse(&c.origin).map_err(|_| "unverified passkey device authorization")?;
    if parsed_origin.scheme() != "https"
        || parsed_origin.host_str().is_none()
        || !parsed_origin.username().is_empty()
        || parsed_origin.password().is_some()
        || (parsed_origin.path() != "" && parsed_origin.path() != "/")
        || c.origin.ends_with('/')
        || parsed_origin.query().is_some()
        || parsed_origin.fragment().is_some()
    {
        return Err("unverified passkey device authorization");
    }
    if !valid_rpid(&c.rp_id) {
        return Err("unverified passkey device authorization");
    }
    let host = parsed_origin
        .host_str()
        .unwrap_or_default()
        .to_ascii_lowercase();
    if host != c.rp_id && !host.ends_with(&format!(".{}", c.rp_id)) {
        return Err("unverified passkey device authorization");
    }
    if c.public_key.len() > 4096 || c.signature.len() != 64 {
        return Err("unverified passkey device authorization");
    }

    let mut by_id: HashMap<&str, &DmDevice> = HashMap::new();
    let mut trusted: HashMap<&str, [u8; 32]> = HashMap::new();
    let mut roots = 0usize;
    for d in &c.chain {
        if d.device_id.is_empty() || by_id.insert(d.device_id.as_str(), d).is_some() {
            return Err("unverified passkey device authorization");
        }
        if d.first_device {
            roots += 1;
            if d.revoked_at != 0 {
                return Err("unverified passkey device authorization");
            }
            let key = load_public_key(&d.ed25519_public)
                .map_err(|_| "unverified passkey device authorization")?;
            if key != *pinned {
                return Err("unverified passkey device authorization");
            }
            trusted.insert(d.device_id.as_str(), key);
        }
    }
    if roots != 1 {
        return Err("unverified passkey device authorization");
    }
    let mut changed = true;
    while changed {
        changed = false;
        for (id, d) in &by_id {
            if trusted.contains_key(id) || d.revoked_at != 0 {
                continue;
            }
            let Some(&approver_key) = trusted.get(d.approved_by.as_str()) else {
                continue;
            };
            let Ok(key) = load_public_key(&d.ed25519_public) else {
                continue;
            };
            let tr = device_approval_transcript(
                principal,
                &d.approved_by,
                &d.ed25519_public,
                &d.x25519_public,
            );
            if ed25519_verify(&approver_key, &tr, &d.approval_signature) {
                trusted.insert(id, key);
                changed = true;
            }
        }
    }
    let Some(&issuer) = trusted.get(c.issuer.as_str()) else {
        return Err("unverified passkey device authorization");
    };
    if !ed25519_verify(&issuer, &c.transcript(), &c.signature) {
        return Err("unverified passkey device authorization");
    }
    Ok(issuer)
}

// --- WebAuthn JSON wire payloads ---

#[derive(Deserialize)]
struct ClientDataJson {
    #[serde(rename = "type")]
    kind: String,
    challenge: String,
    origin: String,
    #[serde(default, rename = "crossOrigin")]
    cross_origin: bool,
}

#[derive(Deserialize)]
struct RegistrationResponseJson {
    #[serde(default)]
    id: String,
    #[serde(default, rename = "rawId")]
    raw_id: String,
    #[serde(default, rename = "type")]
    kind: String,
    response: RegistrationAuthenticatorResponse,
}

#[derive(Deserialize)]
struct RegistrationAuthenticatorResponse {
    #[serde(rename = "clientDataJSON")]
    client_data_json: String,
    #[serde(rename = "attestationObject")]
    attestation_object: String,
}

#[derive(Deserialize)]
struct AssertionResponseJson {
    #[serde(default)]
    id: String,
    #[serde(default, rename = "rawId")]
    raw_id: String,
    #[serde(default, rename = "type")]
    kind: String,
    response: AssertionAuthenticatorResponse,
}

#[derive(Deserialize)]
struct AssertionAuthenticatorResponse {
    #[serde(rename = "clientDataJSON")]
    client_data_json: String,
    #[serde(rename = "authenticatorData")]
    authenticator_data: String,
    signature: String,
    #[serde(default, rename = "userHandle")]
    user_handle: String,
}

impl TcpServer {
    fn relying_party(&self) -> Result<RelyingParty, &'static str> {
        let cfg = self.cfg.read().unwrap_or_else(|e| e.into_inner());
        let rp_id = cfg.web.rpid();
        if !cfg.web.enabled || rp_id.is_empty() {
            return Err("passkeys need the mobile web app on a domain name");
        }
        Ok(RelyingParty {
            rp_id,
            rp_display_name: cfg.server_name.clone(),
            rp_origins: cfg.web.origins(),
        })
    }

    /// Dispatches all WebAuthn passkey device actions (`handlePasskeyRequest`
    /// in `passkeys.go`).
    pub(crate) async fn handle_passkey_request(
        &self,
        client: &Client,
        origin: MessageType,
        req: DeviceRequest,
    ) -> Result<(), DispatchError> {
        let Some(keys) = self.deps.passkeys.as_ref() else {
            return self
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_UNAVAILABLE,
                    "passkeys are unavailable",
                )
                .await;
        };
        let rp = match self.relying_party() {
            Ok(rp) => rp,
            Err(msg) => {
                return self
                    .send_error_for(client, origin, ERR_CODE_UNAVAILABLE, msg)
                    .await;
            }
        };

        match req.action.as_str() {
            DEVICE_ACTION_PASSKEY_LOGIN_BEGIN => {
                let mut nonce = Zeroizing::new(Vec::new());
                let challenge_bytes: [u8; 32] =
                    if !req.ed25519_public_key.is_empty() || !req.x25519_public_key.is_empty() {
                        if canonical_device_key(&req.ed25519_public_key).as_deref()
                            != Some(req.ed25519_public_key.as_str())
                        {
                            return self
                                .send_error_for(
                                    client,
                                    origin,
                                    ERR_CODE_MALFORMED,
                                    "invalid device key",
                                )
                                .await;
                        }
                        let Ok(x) = STANDARD.decode(&req.x25519_public_key) else {
                            return self
                                .send_error_for(
                                    client,
                                    origin,
                                    ERR_CODE_MALFORMED,
                                    "invalid encryption key",
                                )
                                .await;
                        };
                        if x.len() != 32 || x.iter().all(|&b| b == 0) {
                            return self
                                .send_error_for(
                                    client,
                                    origin,
                                    ERR_CODE_MALFORMED,
                                    "invalid encryption key",
                                )
                                .await;
                        }
                        let mut raw_nonce = vec![0u8; 32];
                        if getrandom::fill(&mut raw_nonce).is_err() {
                            return self
                                .send_error_for(
                                    client,
                                    origin,
                                    ERR_CODE_UNAVAILABLE,
                                    "device request failed",
                                )
                                .await;
                        }
                        let ch = passkey_device_challenge(
                            &raw_nonce,
                            &req.ed25519_public_key,
                            &req.x25519_public_key,
                        );
                        nonce = Zeroizing::new(raw_nonce);
                        ch
                    } else {
                        let mut ch = [0u8; 32];
                        if getrandom::fill(&mut ch).is_err() {
                            return self
                                .send_error_for(
                                    client,
                                    origin,
                                    ERR_CODE_UNAVAILABLE,
                                    "device request failed",
                                )
                                .await;
                        }
                        ch
                    };

                let challenge_b64 = URL_SAFE_NO_PAD.encode(challenge_bytes);
                let expires = SystemTime::now() + PASSKEY_CEREMONY_TTL;
                client.set_passkey_ceremony(Some(PasskeyCeremony {
                    action: DEVICE_ACTION_PASSKEY_LOGIN_FINISH.to_string(),
                    challenge: challenge_b64.clone(),
                    user_handle: Vec::new(),
                    expires,
                    nonce,
                    ed_public: req.ed25519_public_key,
                    x_public: req.x25519_public_key,
                }));
                let options = serde_json::json!({
                    "publicKey": {
                        "challenge": challenge_b64,
                        "timeout": PASSKEY_CEREMONY_TTL.as_millis() as u64,
                        "rpId": rp.rp_id,
                        "userVerification": "required",
                    }
                });
                let data = serde_json::to_vec(&options)
                    .map_err(|e| DispatchError::Protocol(e.to_string()))?;
                return self
                    .write_message(
                        client,
                        MSG_DEVICE_RESULT,
                        &DeviceResult {
                            action: req.action,
                            webauthn: Some(data),
                            ..Default::default()
                        },
                    )
                    .await;
            }
            DEVICE_ACTION_PASSKEY_LOGIN_FINISH => {
                return self
                    .finish_passkey_login(client, origin, &rp, keys, req)
                    .await;
            }
            _ => {}
        }

        let principal = client.unique_id();
        let device_id = client.current_device_id();
        match req.action.as_str() {
            DEVICE_ACTION_PASSKEY_REGISTER_BEGIN => {
                if device_id.is_empty() || !client.is_web_transport() {
                    return self
                        .send_error_for(
                            client,
                            origin,
                            ERR_CODE_PERMISSION_DENIED,
                            "passkeys are saved from a linked phone or browser",
                        )
                        .await;
                }
                let handle = match keys.passkey_user_handle(&principal).await {
                    Ok(h) => h,
                    Err(err) => return self.device_failure(client, origin, &err).await,
                };
                let existing = match keys.passkeys(&principal).await {
                    Ok(rows) => rows,
                    Err(err) => return self.device_failure(client, origin, &err).await,
                };
                let mut challenge_bytes = [0u8; 32];
                if getrandom::fill(&mut challenge_bytes).is_err() {
                    return self
                        .send_error_for(
                            client,
                            origin,
                            ERR_CODE_UNAVAILABLE,
                            "device request failed",
                        )
                        .await;
                }
                let challenge_b64 = URL_SAFE_NO_PAD.encode(challenge_bytes);
                let exclusions: Vec<serde_json::Value> = existing
                    .iter()
                    .map(|row| {
                        serde_json::json!({
                            "type": "public-key",
                            "id": URL_SAFE_NO_PAD.encode(&row.credential_id),
                        })
                    })
                    .collect();
                let display = {
                    let nick = client.nickname();
                    if nick.is_empty() {
                        principal.clone()
                    } else {
                        nick
                    }
                };
                let options = serde_json::json!({
                    "publicKey": {
                        "rp": {
                            "name": rp.rp_display_name,
                            "id": rp.rp_id,
                        },
                        "user": {
                            "id": URL_SAFE_NO_PAD.encode(&handle),
                            "name": display,
                            "displayName": display,
                        },
                        "challenge": challenge_b64,
                        "pubKeyCredParams": [
                            {"type": "public-key", "alg": -7},
                            {"type": "public-key", "alg": -8},
                            {"type": "public-key", "alg": -35},
                            {"type": "public-key", "alg": -36},
                            {"type": "public-key", "alg": -257},
                        ],
                        "timeout": PASSKEY_CEREMONY_TTL.as_millis() as u64,
                        "excludeCredentials": exclusions,
                        "authenticatorSelection": {
                            "residentKey": "required",
                            "requireResidentKey": true,
                            "userVerification": "required",
                        },
                        "attestation": "none",
                    }
                });
                let data = serde_json::to_vec(&options)
                    .map_err(|e| DispatchError::Protocol(e.to_string()))?;
                client.set_passkey_ceremony(Some(PasskeyCeremony {
                    action: DEVICE_ACTION_PASSKEY_REGISTER_FINISH.to_string(),
                    challenge: challenge_b64,
                    user_handle: handle,
                    expires: SystemTime::now() + PASSKEY_CEREMONY_TTL,
                    nonce: Zeroizing::new(Vec::new()),
                    ed_public: String::new(),
                    x_public: String::new(),
                }));
                let chain = self.dm_devices(&principal).await.unwrap_or_default();
                let dm_certificate =
                    chain
                        .iter()
                        .any(|d| d.device_id == device_id)
                        .then(|| PasskeyCertificate {
                            principal: principal.clone(),
                            issuer: device_id.clone(),
                            rp_id: rp.rp_id.clone(),
                            chain,
                            ..Default::default()
                        });
                self.write_message(
                    client,
                    MSG_DEVICE_RESULT,
                    &DeviceResult {
                        action: req.action,
                        webauthn: Some(data),
                        dm_certificate,
                        ..Default::default()
                    },
                )
                .await
            }
            DEVICE_ACTION_PASSKEY_REGISTER_FINISH => {
                let Some(ceremony) = client.take_passkey_ceremony(&req.action) else {
                    return self
                        .send_error_for(
                            client,
                            origin,
                            ERR_CODE_PERMISSION_DENIED,
                            "start saving the passkey again",
                        )
                        .await;
                };
                if device_id.is_empty() || SystemTime::now() > ceremony.expires {
                    return self
                        .send_error_for(
                            client,
                            origin,
                            ERR_CODE_PERMISSION_DENIED,
                            "start saving the passkey again",
                        )
                        .await;
                }
                let raw_webauthn = req.webauthn.as_deref().unwrap_or(&[]);
                let parsed: RegistrationResponseJson = match serde_json::from_slice(raw_webauthn) {
                    Ok(p) => p,
                    Err(_) => {
                        return self
                            .send_error_for(
                                client,
                                origin,
                                ERR_CODE_MALFORMED,
                                "invalid passkey response",
                            )
                            .await;
                    }
                };
                let (cred_id, stored_cred, cose_alg, spki_der) =
                    match self.verify_registration_response(&rp, &ceremony, &parsed) {
                        Ok(v) => v,
                        Err(reason) => {
                            tracing::info!(
                                client_id = %client.id(),
                                reason,
                                "passkey registration rejected"
                            );
                            return self
                                .send_error_for(
                                    client,
                                    origin,
                                    ERR_CODE_PERMISSION_DENIED,
                                    "the passkey could not be verified",
                                )
                                .await;
                        }
                    };
                let existing = match keys.passkeys(&principal).await {
                    Ok(rows) => rows,
                    Err(err) => return self.device_failure(client, origin, &err).await,
                };
                if existing.iter().any(|r| r.credential_id == cred_id) {
                    return self
                        .send_error_for(
                            client,
                            origin,
                            ERR_CODE_PERMISSION_DENIED,
                            "the passkey could not be verified",
                        )
                        .await;
                }
                let cert_bytes = match self
                    .validate_passkey_certificate(
                        &principal,
                        &device_id,
                        req.dm_certificate.as_deref().unwrap_or(&[]),
                        &cred_id,
                        cose_alg,
                        &spki_der,
                        &rp,
                    )
                    .await
                {
                    Ok(b) => b,
                    Err(_) => {
                        return self
                            .send_error_for(
                                client,
                                origin,
                                ERR_CODE_PERMISSION_DENIED,
                                "invalid passkey device authorization",
                            )
                            .await;
                    }
                };
                let record = serde_json::to_vec(&stored_cred)
                    .map_err(|e| DispatchError::Protocol(e.to_string()))?;
                let name = if req.name.is_empty() {
                    "Passkey".to_string()
                } else {
                    req.name
                };
                if let Err(err) = keys
                    .add_passkey(&Passkey {
                        credential_id: cred_id,
                        principal: principal.clone(),
                        user_handle: ceremony.user_handle,
                        device_id: device_id.clone(),
                        name,
                        credential: record,
                        dm_certificate: cert_bytes,
                        created_at: OffsetDateTime::now_utc(),
                        last_used_at: None,
                    })
                    .await
                {
                    return self.device_failure(client, origin, &err).await;
                }
                if let Some(devices) = self.deps.devices.as_ref()
                    && let Ok(d) = devices.device_by_id(&principal, &device_id).await
                {
                    self.publish_device_change(
                        "passkey_added",
                        &principal,
                        "",
                        device_info(&d, ""),
                    );
                }
                self.audit(
                    &principal,
                    "passkey_add",
                    &principal,
                    &format!("device={device_id}"),
                )
                .await;
                self.write_passkey_list(client, origin, keys.as_ref(), req.action)
                    .await
            }
            DEVICE_ACTION_PASSKEY_DELETE => {
                let Ok(id) = URL_SAFE_NO_PAD.decode(&req.passkey_id) else {
                    return self
                        .send_error_for(client, origin, ERR_CODE_MALFORMED, "invalid passkey")
                        .await;
                };
                if let Err(err) = keys.delete_passkey(&principal, &id).await {
                    if matches!(err, BackendError::PasskeyNotFound) {
                        return self
                            .send_error_for(client, origin, ERR_CODE_NOT_FOUND, "passkey not found")
                            .await;
                    }
                    return self.device_failure(client, origin, &err).await;
                }
                self.write_passkey_list(client, origin, keys.as_ref(), req.action)
                    .await
            }
            _ => {
                self.send_error_for(client, origin, ERR_CODE_MALFORMED, "invalid device request")
                    .await
            }
        }
    }

    #[allow(clippy::type_complexity)]
    fn verify_registration_response(
        &self,
        rp: &RelyingParty,
        ceremony: &PasskeyCeremony,
        resp: &RegistrationResponseJson,
    ) -> Result<(Vec<u8>, StoredCredential, i64, Vec<u8>), &'static str> {
        if !resp.kind.is_empty() && resp.kind != "public-key" {
            return Err("unexpected credential type");
        }
        let client_data_raw = decode_b64url_flexible(&resp.response.client_data_json)?;
        let client_data: ClientDataJson =
            serde_json::from_slice(&client_data_raw).map_err(|_| "malformed clientDataJSON")?;
        if client_data.kind != "webauthn.create"
            || client_data.cross_origin
            || !rp.rp_origins.iter().any(|o| o == &client_data.origin)
        {
            return Err("clientDataJSON mismatch");
        }
        let ch_match: bool = client_data
            .challenge
            .as_bytes()
            .ct_eq(ceremony.challenge.as_bytes())
            .into();
        if !ch_match {
            return Err("challenge mismatch");
        }

        let att_raw = decode_b64url_flexible(&resp.response.attestation_object)?;
        let (att_cbor, att_used) = cbor_decode(&att_raw)?;
        if att_used != att_raw.len() || !matches!(att_cbor, CborValue::Map(_)) {
            return Err("invalid attestationObject");
        }
        let auth_data = att_cbor
            .map_get_text("authData")
            .and_then(CborValue::as_bytes)
            .ok_or("missing authData")?;
        // 32 rpIdHash + 1 flags + 4 signCount + 16 aaguid + 2 credIdLen = 55 min
        if auth_data.len() < 55 {
            return Err("authData too short");
        }
        let expected_rp_hash: [u8; 32] = Sha256::digest(rp.rp_id.as_bytes()).into();
        if auth_data[..32] != expected_rp_hash {
            return Err("rpIdHash mismatch");
        }
        let flags_byte = auth_data[32];
        // UP (0x01) | UV (0x04) | AT (0x40)
        if flags_byte & 0x45 != 0x45 {
            return Err("authenticator flags missing UP/UV/AT");
        }
        let backup_eligible = (flags_byte & 0x08) != 0;
        let backup_state = (flags_byte & 0x10) != 0;
        if !backup_eligible && backup_state {
            return Err("backup state set without backup eligible");
        }
        let sign_count =
            u32::from_be_bytes([auth_data[33], auth_data[34], auth_data[35], auth_data[36]]);
        let cred_len = usize::from(u16::from_be_bytes([auth_data[53], auth_data[54]]));
        if cred_len == 0 || auth_data.len() < 55 + cred_len + 1 {
            return Err("invalid credential ID length");
        }
        let cred_id = auth_data[55..55 + cred_len].to_vec();
        let presented_id = parse_and_validate_credential_id(&resp.id, &resp.raw_id)?;
        if presented_id != cred_id {
            return Err("rawId does not match attested credential ID");
        }
        let cose_slice = &auth_data[55 + cred_len..];
        let (cose_alg, spki_der, _, cose_used) = parse_cose_public_key_prefix(cose_slice)?;
        let cose_key = &cose_slice[..cose_used];
        let has_extensions = (flags_byte & 0x80) != 0;
        if !has_extensions {
            if cose_used != cose_slice.len() {
                return Err("trailing bytes in authData without ED flag");
            }
        } else {
            let ext_slice = &cose_slice[cose_used..];
            if ext_slice.is_empty() {
                return Err("ED flag set without extensions in authData");
            }
            let (ext_val, ext_used) = cbor_decode(ext_slice)?;
            if !matches!(ext_val, CborValue::Map(_)) || cose_used + ext_used != cose_slice.len() {
                return Err("invalid authData extensions");
            }
        }
        let stored = StoredCredential {
            id: STANDARD.encode(&cred_id),
            public_key: STANDARD.encode(cose_key),
            algorithm: cose_alg,
            spki_der: STANDARD.encode(&spki_der),
            flags: StoredCredentialFlags {
                user_present: (flags_byte & 0x01) != 0,
                user_verified: (flags_byte & 0x04) != 0,
                backup_eligible,
                backup_state,
            },
            authenticator: StoredAuthenticator {
                sign_count,
                extra: serde_json::Map::new(),
            },
            extra: serde_json::Map::new(),
        };
        Ok((cred_id, stored, cose_alg, spki_der))
    }

    async fn finish_passkey_login(
        &self,
        client: &Client,
        origin: MessageType,
        rp: &RelyingParty,
        keys: &std::sync::Arc<dyn PasskeyStore>,
        req: DeviceRequest,
    ) -> Result<(), DispatchError> {
        let Some(ceremony) = client.take_passkey_ceremony(&req.action) else {
            return self
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_PERMISSION_DENIED,
                    "start the passkey sign-in again",
                )
                .await;
        };
        if SystemTime::now() > ceremony.expires {
            return self
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_PERMISSION_DENIED,
                    "start the passkey sign-in again",
                )
                .await;
        }
        if !ceremony.nonce.is_empty()
            && (req.ed25519_public_key != ceremony.ed_public
                || req.x25519_public_key != ceremony.x_public)
        {
            return self
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_PERMISSION_DENIED,
                    "device keys changed during passkey sign-in",
                )
                .await;
        }
        if load_public_key(&req.ed25519_public_key).is_err() {
            return self
                .send_error_for(client, origin, ERR_CODE_MALFORMED, "invalid device key")
                .await;
        }
        let claim = device_key_claim_transcript(
            &format!("passkey:{}", ceremony.challenge),
            &req.ed25519_public_key,
            &req.x25519_public_key,
        );
        if verify_challenge(&req.ed25519_public_key, &claim, &req.signature).is_err() {
            return self
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_PERMISSION_DENIED,
                    "the device did not prove its key",
                )
                .await;
        }

        let ip = client.remote_ip();
        let source_scope = login_failure_scope(&format!("passkey:{}", source_address_key(&ip)), "");
        let Some(attempt) = self
            .login_limiter
            .reserve_signature(&[source_scope.as_str()])
        else {
            self.metrics_sink().inc_auth_failure("tcp", "locked_out");
            return self
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_PERMISSION_DENIED,
                    "too many failed sign-ins, try again later",
                )
                .await;
        };

        let raw_webauthn = req.webauthn.as_deref().unwrap_or(&[]);
        let parsed: AssertionResponseJson = match serde_json::from_slice(raw_webauthn) {
            Ok(p) => p,
            Err(_) => {
                attempt.fail();
                return self
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_MALFORMED,
                        "invalid passkey response",
                    )
                    .await;
            }
        };

        let verified = self
            .verify_assertion_response(rp, &ceremony, keys.as_ref(), &parsed)
            .await;
        let (principal, mut stored_cred, matched_row) = match verified {
            Ok(v) => v,
            Err(_) => {
                attempt.fail();
                self.metrics_sink().inc_auth_failure("tcp", "passkey");
                return self
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_PERMISSION_DENIED,
                        "the passkey was not accepted",
                    )
                    .await;
            }
        };
        attempt.succeed(&[source_scope.as_str()]);

        if let Ok(record) = serde_json::to_vec(&stored_cred)
            && let Err(err) = keys
                .record_passkey_use(&matched_row.credential_id, &record)
                .await
        {
            tracing::warn!(error = %err, "recording passkey use failed");
        }
        // Keep `stored_cred` mutation clear of unused warnings.
        let _ = &mut stored_cred;

        match self.ban_reject_reason(client, &principal, &ip).await {
            Ok(Some(reason)) => {
                return self
                    .send_error_for(client, origin, ERR_CODE_PERMISSION_DENIED, &reason)
                    .await;
            }
            Err(_) => {
                return self
                    .send_error_for(client, origin, ERR_CODE_PERMISSION_DENIED, "internal error")
                    .await;
            }
            Ok(None) => {}
        }

        let mut login_proof = Vec::new();
        if !ceremony.nonce.is_empty() && !matched_row.dm_certificate.is_empty() {
            let mut cert = PasskeyCertificate::default();
            if cert.wire_decode(&matched_row.dm_certificate).is_ok() {
                let proof = PasskeyLoginProof {
                    certificate: cert,
                    nonce: ceremony.nonce.to_vec(),
                    assertion: Some(raw_webauthn.to_vec()),
                };
                let mut encoded = Vec::new();
                if proof.wire_encode(&mut encoded).is_ok() && encoded.len() <= MAX_PASSKEY_PROOF {
                    login_proof = encoded;
                }
            }
        }

        let mut user_id = 0i64;
        if let Some(auth_backend) = self.deps.auth.as_ref() {
            match auth_backend.lookup_user(&principal).await {
                Ok(user) => user_id = user.id,
                Err(BackendError::UserNotFound) => {}
                Err(err) => {
                    tracing::warn!(error = %err, "passkey login user lookup failed");
                    return self
                        .send_error_for(
                            client,
                            origin,
                            ERR_CODE_UNAVAILABLE,
                            "user lookup unavailable",
                        )
                        .await;
                }
            }
        }
        let name = if req.platform.is_empty() {
            "Phone".to_string()
        } else {
            req.platform
        };
        let Some(devices) = self.deps.devices.as_ref() else {
            return self
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_UNAVAILABLE,
                    "device management is unavailable",
                )
                .await;
        };
        let limit = self
            .cfg
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .web
            .device_limit();
        let d = match devices
            .add_device(
                NewDevice {
                    principal: principal.clone(),
                    user_id,
                    kind: DEVICE_KIND_WEB.to_string(),
                    name,
                    ed25519_public: req.ed25519_public_key,
                    x25519_public: req.x25519_public_key,
                    approved_by: matched_row.device_id.clone(),
                    passkey_proof: login_proof,
                    require_credential_id: Some(matched_row.credential_id.clone()),
                    ..Default::default()
                },
                limit,
            )
            .await
        {
            Ok(d) => d,
            Err(err) => return self.device_failure(client, origin, &err).await,
        };
        let info = device_info(&d, "");
        self.notify_devices(
            &principal,
            DeviceEvent {
                event: DEVICE_EVENT_LINKED.to_string(),
                device: Some(info.clone()),
                ..Default::default()
            },
        );
        self.publish_device_change("linked", &principal, "", info.clone());
        self.audit(
            &principal,
            "passkey_login",
            &principal,
            &format!(
                "device={} passkey_device={}",
                d.device_id, matched_row.device_id
            ),
        )
        .await;
        self.write_message(
            client,
            MSG_DEVICE_RESULT,
            &DeviceResult {
                action: req.action,
                state: LINK_STATE_APPROVED.to_string(),
                device: Some(info),
                ..Default::default()
            },
        )
        .await
    }

    async fn verify_assertion_response(
        &self,
        rp: &RelyingParty,
        ceremony: &PasskeyCeremony,
        keys: &dyn PasskeyStore,
        resp: &AssertionResponseJson,
    ) -> Result<(String, StoredCredential, Passkey), &'static str> {
        if !resp.kind.is_empty() && resp.kind != "public-key" {
            return Err("unexpected assertion type");
        }
        let client_data_raw = decode_b64url_flexible(&resp.response.client_data_json)?;
        let client_data: ClientDataJson =
            serde_json::from_slice(&client_data_raw).map_err(|_| "malformed clientDataJSON")?;
        if client_data.kind != "webauthn.get"
            || client_data.cross_origin
            || !rp.rp_origins.iter().any(|o| o == &client_data.origin)
        {
            return Err("clientDataJSON mismatch");
        }
        let ch_match: bool = client_data
            .challenge
            .as_bytes()
            .ct_eq(ceremony.challenge.as_bytes())
            .into();
        if !ch_match {
            return Err("challenge mismatch");
        }
        let auth_data = decode_b64url_flexible(&resp.response.authenticator_data)?;
        if auth_data.len() < 37 || auth_data.len() > 2048 {
            return Err("invalid authenticatorData length");
        }
        let expected_rp_hash: [u8; 32] = Sha256::digest(rp.rp_id.as_bytes()).into();
        if auth_data[..32] != expected_rp_hash {
            return Err("rpIdHash mismatch");
        }
        let flags_byte = auth_data[32];
        // UP (0x01) | UV (0x04)
        if flags_byte & 0x05 != 0x05 {
            return Err("authenticator flags missing UP/UV");
        }
        if flags_byte & 0x40 != 0 {
            return Err("unexpected AT flag in assertion");
        }
        let assert_be = (flags_byte & 0x08) != 0;
        let assert_bs = (flags_byte & 0x10) != 0;
        if !assert_be && assert_bs {
            return Err("backup state set without backup eligible");
        }
        if (flags_byte & 0x80) == 0 {
            if auth_data.len() != 37 {
                return Err("trailing bytes in assertion authData without ED flag");
            }
        } else {
            let ext_slice = &auth_data[37..];
            if ext_slice.is_empty() {
                return Err("ED flag set without extensions in assertion authData");
            }
            let (ext_val, ext_used) = cbor_decode(ext_slice)?;
            if !matches!(ext_val, CborValue::Map(_)) || 37 + ext_used != auth_data.len() {
                return Err("invalid assertion authData extensions");
            }
        }
        let new_sign_count =
            u32::from_be_bytes([auth_data[33], auth_data[34], auth_data[35], auth_data[36]]);
        let signature = decode_b64url_flexible(&resp.response.signature)?;
        let user_handle = decode_b64url_flexible(&resp.response.user_handle)?;
        if user_handle.is_empty() {
            return Err("missing userHandle");
        }
        let cred_id = parse_and_validate_credential_id(&resp.id, &resp.raw_id)?;
        let rows = keys
            .passkeys_by_handle(&user_handle)
            .await
            .map_err(|_| "passkey lookup failed")?;
        let matched = rows
            .into_iter()
            .find(|r| r.credential_id == cred_id)
            .ok_or("passkey not found")?;
        let mut stored: StoredCredential =
            serde_json::from_slice(&matched.credential).map_err(|_| "corrupt credential")?;
        if stored.flags.backup_eligible != assert_be {
            return Err("backup eligible flag mismatch");
        }
        let cose_key = STANDARD
            .decode(&stored.public_key)
            .map_err(|_| "corrupt credential key")?;
        let client_hash: [u8; 32] = Sha256::digest(&client_data_raw).into();
        let mut signed = Vec::with_capacity(auth_data.len() + 32);
        signed.extend_from_slice(&auth_data);
        signed.extend_from_slice(&client_hash);
        verify_cose_signature(&cose_key, &signed, &signature)?;

        // WebAuthn signCount clone check: if either counter is non-zero, the new
        // counter must strictly advance.
        if (stored.authenticator.sign_count != 0 || new_sign_count != 0)
            && new_sign_count <= stored.authenticator.sign_count
        {
            return Err("passkey signCount did not advance");
        }
        stored.authenticator.sign_count = new_sign_count;
        stored.flags.user_present = (flags_byte & 0x01) != 0;
        stored.flags.user_verified = stored.flags.user_verified || (flags_byte & 0x04) != 0;
        stored.flags.backup_eligible = assert_be;
        stored.flags.backup_state = assert_bs;
        let principal = matched.principal.clone();
        Ok((principal, stored, matched))
    }

    #[allow(clippy::too_many_arguments)]
    async fn validate_passkey_certificate(
        &self,
        principal: &str,
        device_id: &str,
        raw: &[u8],
        credential_id: &[u8],
        cose_alg: i64,
        spki_der: &[u8],
        rp: &RelyingParty,
    ) -> Result<Vec<u8>, &'static str> {
        if raw.is_empty() {
            return Ok(Vec::new());
        }
        if raw.len() > MAX_PASSKEY_PROOF {
            return Err("proof too large");
        }
        let mut cert = PasskeyCertificate::default();
        cert.wire_decode(raw).map_err(|_| "malformed certificate")?;
        if cert.principal != principal
            || cert.issuer != device_id
            || cert.rp_id != rp.rp_id
            || cert.credential_id != URL_SAFE_NO_PAD.encode(credential_id)
            || cert.algorithm != cose_alg
            || !rp.rp_origins.iter().any(|o| o == &cert.origin)
            || cert.public_key != spki_der
        {
            return Err("certificate fields mismatch");
        }
        let Some(devices) = self.deps.devices.as_ref() else {
            return Err("device store unavailable");
        };
        let list = devices
            .list_devices(principal, false)
            .await
            .map_err(|_| "listing devices failed")?;
        let root: Option<&Device> = list.iter().find(|d| d.first_device);
        let issuer: Option<&Device> = list.iter().find(|d| d.device_id == device_id);
        let (Some(root), Some(issuer)) = (root, issuer) else {
            return Err("missing root or issuer");
        };
        if !issuer.first_device && issuer.approval_signature.is_empty() {
            return Err("issuer device unconfirmed");
        }
        let pinned = load_public_key(&root.ed25519_public).map_err(|_| "invalid root key")?;
        let expected = load_public_key(&issuer.ed25519_public).map_err(|_| "invalid issuer key")?;

        let signing = if let Some(hook) = self.deps.device_proof.as_ref() {
            match hook.verify_passkey_certificate(&cert, principal, &pinned) {
                Ok(Some(key)) => key,
                Ok(None) => verify_passkey_certificate_issuer(&cert, principal, &pinned)?,
                Err(_) => return Err("device proof hook rejected certificate"),
            }
        } else {
            verify_passkey_certificate_issuer(&cert, principal, &pinned)?
        };
        if signing != expected {
            return Err("certificate issuer mismatch");
        }
        let mut encoded = Vec::new();
        cert.wire_encode(&mut encoded)
            .map_err(|_| "encoding certificate failed")?;
        Ok(encoded)
    }

    async fn write_passkey_list(
        &self,
        client: &Client,
        origin: MessageType,
        keys: &dyn PasskeyStore,
        action: String,
    ) -> Result<(), DispatchError> {
        let rows = match keys.passkeys(&client.unique_id()).await {
            Ok(r) => r,
            Err(err) => return self.device_failure(client, origin, &err).await,
        };
        self.write_message(
            client,
            MSG_DEVICE_RESULT,
            &DeviceResult {
                action,
                passkeys: passkey_infos(&rows),
                ..Default::default()
            },
        )
        .await
    }
}

/// Helper for tests: encodes a raw COSE EC2 P-256 public key from `(x, y)` 32-byte coords.
#[cfg(test)]
pub(crate) fn encode_cose_p256(x: &[u8; 32], y: &[u8; 32]) -> Vec<u8> {
    // Map of 5 entries: {1: 2, 3: -7, -1: 1, -2: bstr(32), -3: bstr(32)}
    let mut out = Vec::with_capacity(80);
    out.push(0xa5); // map(5)
    out.extend_from_slice(&[0x01, 0x02]); // 1: 2 (EC2)
    out.extend_from_slice(&[0x03, 0x26]); // 3: -7 (ES256)
    out.extend_from_slice(&[0x20, 0x01]); // -1: 1 (P-256)
    out.extend_from_slice(&[0x21, 0x58, 0x20]); // -2: bytes(32)
    out.extend_from_slice(x);
    out.extend_from_slice(&[0x22, 0x58, 0x20]); // -3: bytes(32)
    out.extend_from_slice(y);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use aws_lc_rs::rand::SystemRandom;
    use aws_lc_rs::signature::{
        ECDSA_P256_SHA256_ASN1_SIGNING, ECDSA_P521_SHA512_ASN1_SIGNING, EcdsaKeyPair, KeyPair,
    };

    #[test]
    fn cose_ed25519_and_cbor_roundtrip() {
        let mut cose = vec![0xa4, 0x01, 0x01, 0x03, 0x27, 0x20, 0x06, 0x21, 0x58, 0x20];
        cose.extend_from_slice(&[0x42u8; 32]);
        let (alg, spki, raw) = parse_cose_public_key(&cose).expect("parse Ed25519 COSE");
        assert_eq!(alg, -8);
        assert_eq!(raw, vec![0x42u8; 32]);
        assert!(!spki.is_empty());
    }

    #[test]
    fn cose_p256_roundtrip_and_rejects_off_curve_point() {
        let rng = SystemRandom::new();
        let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &rng).unwrap();
        let kp = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, pkcs8.as_ref()).unwrap();
        let pub_bytes = kp.public_key().as_ref();
        let x: [u8; 32] = pub_bytes[1..33].try_into().unwrap();
        let y: [u8; 32] = pub_bytes[33..65].try_into().unwrap();
        let cose = encode_cose_p256(&x, &y);
        let (alg, spki, raw) = parse_cose_public_key(&cose).expect("parse valid P-256 COSE");
        assert_eq!(alg, -7);
        assert_eq!(raw.len(), 65);
        assert_eq!(raw[0], 0x04);
        assert!(!spki.is_empty());

        // Off-curve coordinates must be rejected at key-parse time.
        let bad = encode_cose_p256(&[0x11u8; 32], &[0x22u8; 32]);
        assert!(parse_cose_public_key(&bad).is_err());
    }

    #[test]
    fn cose_p521_es512_roundtrip_and_signature_verify() {
        let rng = SystemRandom::new();
        let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P521_SHA512_ASN1_SIGNING, &rng).unwrap();
        let kp = EcdsaKeyPair::from_pkcs8(&ECDSA_P521_SHA512_ASN1_SIGNING, pkcs8.as_ref()).unwrap();
        let pub_bytes = kp.public_key().as_ref();
        assert_eq!(pub_bytes.len(), 1 + 66 + 66);
        let mut cose = Vec::new();
        cose.push(0xa5);
        cose.extend_from_slice(&[0x01, 0x02]); // 1: 2 (EC2)
        cose.extend_from_slice(&[0x03, 0x38, 0x23]); // 3: -36 (ES512)
        cose.extend_from_slice(&[0x20, 0x03]); // -1: 3 (P-521)
        cose.extend_from_slice(&[0x21, 0x58, 0x42]); // -2: bstr(66)
        cose.extend_from_slice(&pub_bytes[1..67]);
        cose.extend_from_slice(&[0x22, 0x58, 0x42]); // -3: bstr(66)
        cose.extend_from_slice(&pub_bytes[67..133]);

        let (alg, spki, raw) = parse_cose_public_key(&cose).expect("parse P-521 COSE");
        assert_eq!(alg, -36);
        assert_eq!(raw.len(), 133);
        assert!(!spki.is_empty());

        let msg = b"p521-es512-webauthn-assertion";
        let sig = kp.sign(&rng, msg).unwrap();
        verify_cose_signature(&cose, msg, sig.as_ref()).expect("verify ES512 signature");
        assert!(verify_cose_signature(&cose, b"tampered", sig.as_ref()).is_err());
    }

    #[test]
    fn strict_cbor_rejects_non_canonical_duplicates_and_trailing_bytes() {
        // Non-canonical uint: 0x18 0x05 encodes 5 with 1-byte arg instead of inline 0x05.
        assert!(cbor_decode(&[0x18, 0x05]).is_err());
        // Non-canonical uint16: 0x19 0x00 0xff encodes 255 in 2 bytes.
        assert!(cbor_decode(&[0x19, 0x00, 0xff]).is_err());
        // Indefinite-length map (0xbf ... 0xff).
        assert!(cbor_decode(&[0xbf, 0xff]).is_err());
        // Duplicate map keys: {1: 2, 1: 3}.
        assert!(cbor_decode(&[0xa2, 0x01, 0x02, 0x01, 0x03]).is_err());
        // Standalone COSE key with trailing byte rejected.
        let mut cose = vec![0xa4, 0x01, 0x01, 0x03, 0x27, 0x20, 0x06, 0x21, 0x58, 0x20];
        cose.extend_from_slice(&[0x42u8; 32]);
        cose.push(0x00);
        assert!(parse_cose_public_key(&cose).is_err());
        // der_len rejects > 0xffff.
        assert!(der_len(0x10000).is_err());
        assert!(der_len(0xffff).is_ok());
    }

    #[test]
    fn rsa_cose_strips_leading_zeros_and_rejects_weak_params() {
        // Build COSE RSA map with 256 zero bytes + 1 byte => stripped len == 1 (< 256) -> rejected!
        let mut padded_short_n = vec![0u8; 255];
        padded_short_n.push(0x99);
        let mut cose = vec![0xa4, 0x01, 0x03, 0x03, 0x39, 0x01, 0x00]; // kty=3, alg=-257
        cose.extend_from_slice(&[0x20, 0x59, 0x01, 0x00]); // -1: bstr(256)
        cose.extend_from_slice(&padded_short_n);
        cose.extend_from_slice(&[0x21, 0x43, 0x01, 0x00, 0x01]); // -2: 65537
        assert!(parse_cose_public_key(&cose).is_err());

        // e = 1 rejected; even e = 2 rejected.
        for bad_e in [&[0x01u8][..], &[0x02u8][..], &[0x00, 0x01][..]] {
            let mut cose_e = vec![0xa4, 0x01, 0x03, 0x03, 0x39, 0x01, 0x00];
            cose_e.extend_from_slice(&[0x20, 0x59, 0x01, 0x00]);
            let mut n = vec![0xffu8; 256];
            n[0] = 0x80;
            cose_e.extend_from_slice(&n);
            cose_e.push(0x21);
            cose_e.push(0x40 | (bad_e.len() as u8));
            cose_e.extend_from_slice(bad_e);
            assert!(parse_cose_public_key(&cose_e).is_err());
        }
    }

    #[test]
    fn stored_credential_preserves_go_fields_and_flags() {
        let go_json = serde_json::json!({
            "id": "Y3JlZC0x",
            "publicKey": "cGsta2V5",
            "attestationType": "none",
            "attestationFormat": "none",
            "transport": ["internal", "hybrid"],
            "flags": {
                "userPresent": true,
                "userVerified": true,
                "backupEligible": true,
                "backupState": true
            },
            "authenticator": {
                "AAGUID": "AAAAAAAAAAAAAAAAAAAAAA==",
                "signCount": 7,
                "cloneWarning": false,
                "attachment": "platform"
            }
        });
        let mut cred: StoredCredential = serde_json::from_value(go_json).unwrap();
        assert_eq!(cred.id, "Y3JlZC0x");
        assert_eq!(cred.public_key, "cGsta2V5");
        assert!(cred.flags.backup_eligible);
        assert!(cred.flags.backup_state);
        assert_eq!(cred.authenticator.sign_count, 7);
        cred.authenticator.sign_count = 8;

        let out: serde_json::Value = serde_json::to_value(&cred).unwrap();
        assert_eq!(out["attestationType"], "none");
        assert_eq!(out["attestationFormat"], "none");
        assert_eq!(out["transport"], serde_json::json!(["internal", "hybrid"]));
        assert_eq!(out["authenticator"]["AAGUID"], "AAAAAAAAAAAAAAAAAAAAAA==");
        assert_eq!(out["authenticator"]["attachment"], "platform");
        assert_eq!(out["authenticator"]["signCount"], 8);
        assert_eq!(out["flags"]["backupEligible"], true);
    }
}
