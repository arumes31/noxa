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
    ECDSA_P256_SHA256_ASN1, ECDSA_P384_SHA384_ASN1, ED25519, RSA_PKCS1_2048_8192_SHA256,
    RSA_PKCS1_2048_8192_SHA384, RSA_PKCS1_2048_8192_SHA512, RSA_PSS_2048_8192_SHA256,
    RSA_PSS_2048_8192_SHA384, RSA_PSS_2048_8192_SHA512, UnparsedPublicKey,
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

/// Stored WebAuthn credential JSON persisted in `webauthn_credentials.credential`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoredCredential {
    #[serde(rename = "ID")]
    pub id: String,
    /// Raw COSE-encoded public key bytes (base64 standard) or SPKI DER bytes.
    #[serde(rename = "PublicKey")]
    pub public_key: String,
    /// COSE algorithm identifier (`-7` ES256, `-35` ES384, `-8` EdDSA, `-257` RS256, etc.).
    #[serde(default)]
    pub algorithm: i64,
    /// SPKI DER public key bytes (base64 standard), derived from COSE key.
    #[serde(default)]
    pub spki_der: String,
    #[serde(default, rename = "Authenticator")]
    pub authenticator: StoredAuthenticator,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct StoredAuthenticator {
    #[serde(default, rename = "SignCount")]
    pub sign_count: u32,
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

#[derive(Debug, Clone)]
enum CborValue {
    Uint(u64),
    NegInt(i128),
    Bytes(Vec<u8>),
    Text(String),
    #[allow(dead_code)]
    Array(Vec<CborValue>),
    Map(Vec<(CborValue, CborValue)>),
    Other,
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
            (u64::from(input[1]), 2)
        }
        25 => {
            if input.len() < 3 {
                return Err("truncated CBOR");
            }
            (u64::from(u16::from_be_bytes([input[1], input[2]])), 3)
        }
        26 => {
            if input.len() < 5 {
                return Err("truncated CBOR");
            }
            (
                u64::from(u32::from_be_bytes([input[1], input[2], input[3], input[4]])),
                5,
            )
        }
        27 => {
            if input.len() < 9 {
                return Err("truncated CBOR");
            }
            let mut arr = [0u8; 8];
            arr.copy_from_slice(&input[1..9]);
            (u64::from_be_bytes(arr), 9)
        }
        _ => return Err("unsupported CBOR additional info"),
    };

    match major {
        0 => Ok((CborValue::Uint(arg), pos)),
        1 => Ok((CborValue::NegInt(-1 - i128::from(arg)), pos)),
        2 => {
            let len = usize::try_from(arg).map_err(|_| "CBOR length overflow")?;
            if input.len().saturating_sub(pos) < len {
                return Err("truncated CBOR bytes");
            }
            let out = input[pos..pos + len].to_vec();
            Ok((CborValue::Bytes(out), pos + len))
        }
        3 => {
            let len = usize::try_from(arg).map_err(|_| "CBOR length overflow")?;
            if input.len().saturating_sub(pos) < len {
                return Err("truncated CBOR text");
            }
            let s = std::str::from_utf8(&input[pos..pos + len])
                .map_err(|_| "invalid UTF-8 in CBOR")?
                .to_string();
            Ok((CborValue::Text(s), pos + len))
        }
        4 => {
            let count = usize::try_from(arg).map_err(|_| "CBOR array overflow")?;
            if count > 1024 {
                return Err("CBOR array too large");
            }
            let mut items = Vec::with_capacity(count);
            for _ in 0..count {
                let (val, used) = cbor_decode_depth(&input[pos..], depth + 1)?;
                pos += used;
                items.push(val);
            }
            Ok((CborValue::Array(items), pos))
        }
        5 => {
            let count = usize::try_from(arg).map_err(|_| "CBOR map overflow")?;
            if count > 1024 {
                return Err("CBOR map too large");
            }
            let mut entries = Vec::with_capacity(count);
            for _ in 0..count {
                let (k, k_used) = cbor_decode_depth(&input[pos..], depth + 1)?;
                pos += k_used;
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
        7 => Ok((CborValue::Other, pos)),
        _ => Err("invalid CBOR major type"),
    }
}

// --- COSE public key -> SPKI DER & aws-lc-rs verification ---

fn der_len(len: usize) -> Vec<u8> {
    if len < 0x80 {
        vec![len as u8]
    } else if len <= 0xff {
        vec![0x81, len as u8]
    } else {
        vec![0x82, (len >> 8) as u8, (len & 0xff) as u8]
    }
}

fn der_tlv(tag: u8, body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(1 + 3 + body.len());
    out.push(tag);
    out.extend_from_slice(&der_len(body.len()));
    out.extend_from_slice(body);
    out
}

fn der_bit_string(bytes: &[u8]) -> Vec<u8> {
    let mut body = Vec::with_capacity(1 + bytes.len());
    body.push(0x00);
    body.extend_from_slice(bytes);
    der_tlv(0x03, &body)
}

fn der_unsigned_int(bytes: &[u8]) -> Vec<u8> {
    let trimmed = bytes
        .iter()
        .position(|&b| b != 0)
        .map_or(&bytes[bytes.len().saturating_sub(1)..], |i| &bytes[i..]);
    let mut body = Vec::with_capacity(trimmed.len() + 1);
    if trimmed.is_empty() || trimmed[0] & 0x80 != 0 {
        body.push(0x00);
    }
    body.extend_from_slice(trimmed);
    der_tlv(0x02, &body)
}

/// Parses a COSE_Key CBOR blob into `(cose_alg, spki_der, raw_verify_key)`.
fn parse_cose_public_key(cose_bytes: &[u8]) -> Result<(i64, Vec<u8>, Vec<u8>), &'static str> {
    let (val, _) = cbor_decode(cose_bytes)?;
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
            // SPKI for Ed25519: SEQUENCE { SEQUENCE { OID 1.3.101.112 }, BIT STRING x }
            let alg_id = der_tlv(0x30, &[0x06, 0x03, 0x2b, 0x65, 0x70]);
            let mut spki_body = alg_id;
            spki_body.extend_from_slice(&der_bit_string(x));
            Ok((alg, der_tlv(0x30, &spki_body), x.to_vec()))
        }
        // EC2 (P-256 / P-384)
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
            let (coord_len, curve_oid): (usize, &[u8]) = match (crv, alg) {
                (1, -7) => (
                    32,
                    &[0x06, 0x08, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07],
                ),
                (2, -35) => (48, &[0x06, 0x05, 0x2b, 0x81, 0x04, 0x00, 0x22]),
                _ => return Err("unsupported EC2 curve/alg"),
            };
            if x.len() != coord_len || y.len() != coord_len {
                return Err("invalid EC2 coordinate length");
            }
            let mut uncompressed = Vec::with_capacity(1 + 2 * coord_len);
            uncompressed.push(0x04);
            uncompressed.extend_from_slice(x);
            uncompressed.extend_from_slice(y);
            let mut alg_seq = vec![0x06, 0x07, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01];
            alg_seq.extend_from_slice(curve_oid);
            let mut spki_body = der_tlv(0x30, &alg_seq);
            spki_body.extend_from_slice(&der_bit_string(&uncompressed));
            Ok((alg, der_tlv(0x30, &spki_body), uncompressed))
        }
        // RSA
        3 => {
            let n = val
                .map_get_int(-1)
                .and_then(CborValue::as_bytes)
                .ok_or("missing n")?;
            let e = val
                .map_get_int(-2)
                .and_then(CborValue::as_bytes)
                .ok_or("missing e")?;
            if !matches!(alg, -257 | -258 | -259 | -37 | -38 | -39) || n.len() < 256 || e.is_empty()
            {
                return Err("unsupported RSA key");
            }
            let mut rsa_pub_body = der_unsigned_int(n);
            rsa_pub_body.extend_from_slice(&der_unsigned_int(e));
            let rsa_pub_der = der_tlv(0x30, &rsa_pub_body);
            // rsaEncryption OID 1.2.840.113549.1.1.1 + NULL
            let alg_id = der_tlv(
                0x30,
                &[
                    0x06, 0x09, 0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x01, 0x05, 0x00,
                ],
            );
            let mut spki_body = alg_id;
            spki_body.extend_from_slice(&der_bit_string(&rsa_pub_der));
            Ok((alg, der_tlv(0x30, &spki_body), rsa_pub_der))
        }
        _ => Err("unsupported COSE key type"),
    }
}

fn verify_cose_signature(
    cose_bytes: &[u8],
    signed: &[u8],
    signature: &[u8],
) -> Result<(), &'static str> {
    let (alg, _spki, raw_key) = parse_cose_public_key(cose_bytes)?;
    let verifier: &dyn aws_lc_rs::signature::VerificationAlgorithm = match alg {
        -7 => &ECDSA_P256_SHA256_ASN1,
        -35 => &ECDSA_P384_SHA384_ASN1,
        -8 => &ED25519,
        -257 => &RSA_PKCS1_2048_8192_SHA256,
        -258 => &RSA_PKCS1_2048_8192_SHA384,
        -259 => &RSA_PKCS1_2048_8192_SHA512,
        -37 => &RSA_PSS_2048_8192_SHA256,
        -38 => &RSA_PSS_2048_8192_SHA384,
        -39 => &RSA_PSS_2048_8192_SHA512,
        _ => return Err("unsupported COSE algorithm"),
    };
    UnparsedPublicKey::new(verifier, raw_key)
        .verify(signed, signature)
        .map_err(|_| "signature verification failed")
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
        let (att_cbor, _) = cbor_decode(&att_raw)?;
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
        let flags = auth_data[32];
        // UP (0x01) | UV (0x04) | AT (0x40)
        if flags & 0x45 != 0x45 {
            return Err("authenticator flags missing UP/UV/AT");
        }
        let sign_count =
            u32::from_be_bytes([auth_data[33], auth_data[34], auth_data[35], auth_data[36]]);
        let cred_len = usize::from(u16::from_be_bytes([auth_data[53], auth_data[54]]));
        if cred_len == 0 || auth_data.len() < 55 + cred_len + 1 {
            return Err("invalid credential ID length");
        }
        let cred_id = auth_data[55..55 + cred_len].to_vec();
        let raw_id_b64 = if !resp.raw_id.is_empty() {
            &resp.raw_id
        } else {
            &resp.id
        };
        if !raw_id_b64.is_empty() && decode_b64url_flexible(raw_id_b64)? != cred_id {
            return Err("rawId does not match attested credential ID");
        }
        let cose_slice = &auth_data[55 + cred_len..];
        let (cose_alg, spki_der, _) = parse_cose_public_key(cose_slice)?;
        let stored = StoredCredential {
            id: STANDARD.encode(&cred_id),
            public_key: STANDARD.encode(cose_slice),
            algorithm: cose_alg,
            spki_der: STANDARD.encode(&spki_der),
            authenticator: StoredAuthenticator { sign_count },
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
        if let Some(auth_backend) = self.deps.auth.as_ref()
            && let Ok(user) = auth_backend.lookup_user(&principal).await
        {
            user_id = user.id;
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
        // UP (0x01) | UV (0x04)
        if auth_data[32] & 0x05 != 0x05 {
            return Err("authenticator flags missing UP/UV");
        }
        let new_sign_count =
            u32::from_be_bytes([auth_data[33], auth_data[34], auth_data[35], auth_data[36]]);
        let signature = decode_b64url_flexible(&resp.response.signature)?;
        let user_handle = decode_b64url_flexible(&resp.response.user_handle)?;
        if user_handle.is_empty() {
            return Err("missing userHandle");
        }
        let cred_id_str = if !resp.raw_id.is_empty() {
            &resp.raw_id
        } else {
            &resp.id
        };
        let cred_id = decode_b64url_flexible(cred_id_str)?;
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
    fn cose_p256_roundtrip() {
        let cose = encode_cose_p256(&[0x11u8; 32], &[0x22u8; 32]);
        let (alg, spki, raw) = parse_cose_public_key(&cose).expect("parse P-256 COSE");
        assert_eq!(alg, -7);
        assert_eq!(raw.len(), 65);
        assert_eq!(raw[0], 0x04);
        assert!(!spki.is_empty());
    }
}
