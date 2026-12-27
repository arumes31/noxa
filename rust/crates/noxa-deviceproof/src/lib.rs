//! Passkey delegation certificate and WebAuthn login proof verification
//! independently of server trust (port of `internal/deviceproof`).

use std::collections::HashMap;
use std::fmt;
use std::net::IpAddr;

use aws_lc_rs::signature;
use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD as BASE64_STANDARD, URL_SAFE_NO_PAD};
use curve25519_dalek::montgomery::MontgomeryPoint;
use noxa_gocompat_ed25519::SIGNATURE_SIZE;
use noxa_netproto::{
    DmDevice, MAX_PASSKEY_PROOF, MAX_WEBAUTHN_PAYLOAD, PasskeyCertificate, PasskeyLoginProof,
    WireDecode as _, device_approval_transcript, passkey_device_challenge,
};

const PUBLIC_KEY_SIZE: usize = 32;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq as _;
use url::Url;
use x509_parser::prelude::FromDer as _;
use x509_parser::x509::SubjectPublicKeyInfo;

/// Returned whenever a passkey delegation certificate or WebAuthn login proof
/// fails any structural, lineage, relying-party, or cryptographic check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ErrProof;

impl fmt::Display for ErrProof {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("unverified passkey device authorization")
    }
}

impl std::error::Error for ErrProof {}

/// Optional device-revocation predicate passed to [`certificate_issuer`] and
/// [`verify`].
pub type RevokedFn<'a> = &'a dyn Fn(&DmDevice) -> bool;

fn valid_rpid(rpid: &str) -> bool {
    if rpid.is_empty() || rpid.len() > 253 || rpid != rpid.to_lowercase() || !rpid.contains('.') {
        return false;
    }
    if rpid.parse::<IpAddr>().is_ok() {
        return false;
    }
    for label in rpid.split('.') {
        if label.is_empty() || label.len() > 63 || label.starts_with('-') || label.ends_with('-') {
            return false;
        }
        if !label
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
        {
            return false;
        }
    }
    true
}

fn valid_x25519_public(encoded: &str) -> bool {
    let Ok(raw) = BASE64_STANDARD.decode(encoded) else {
        return false;
    };
    if raw.len() != 32 || BASE64_STANDARD.encode(&raw) != encoded {
        return false;
    }
    if raw[31] & 0x80 != 0 {
        return false;
    }
    const P: [u8; 32] = [
        0xed, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
        0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
        0xff, 0x7f,
    ];
    for i in (0..32).rev() {
        if raw[i] < P[i] {
            break;
        }
        if raw[i] > P[i] || i == 0 {
            return false;
        }
    }
    let mut point_bytes = [0u8; 32];
    point_bytes.copy_from_slice(&raw);
    let product = MontgomeryPoint(point_bytes).mul_clamped([0u8; 32]);
    !bool::from(product.to_bytes().ct_eq(&[0u8; 32]))
}

/// Validates `origin` with Go `net/url.Parse` semantics for:
/// `origin.Scheme == "https" && origin.Host != "" && origin.User == nil &&
///  origin.Path == "" && origin.RawQuery == "" && origin.Fragment == ""`.
/// Returns the lowercased hostname.
fn parse_https_origin_hostname(origin: &str) -> Option<String> {
    if origin.bytes().any(|b| b <= 0x20 || b == 0x7f) {
        return None;
    }
    let rest = origin.strip_prefix("https://").or_else(|| {
        let (scheme, after) = origin.split_once("://")?;
        if scheme.eq_ignore_ascii_case("https") {
            Some(after)
        } else {
            None
        }
    })?;
    // Reject empty authority, userinfo (@), any path (/), query (?), or fragment (#).
    if rest.is_empty() || rest.contains(['/', '?', '#', '@', '\\']) {
        return None;
    }
    let parsed = Url::parse(origin).ok()?;
    if parsed.scheme() != "https"
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return None;
    }
    let host = parsed.host_str()?;
    if host.is_empty() {
        return None;
    }
    Some(host.trim_matches(['[', ']']).to_lowercase())
}

/// Checks the signed device chain in `c` against the locally pinned account
/// identity `pinned` and returns the verified 32-byte Ed25519 public key of
/// the issuing device.
///
/// Historical certificates grant no ability to receive DMs. A device the chain
/// lists as revoked (`revoked_at != 0`), or that `revoked` reports, cannot
/// vouch for anything. The first device (`first_device == true`) must match
/// `pinned`.
pub fn certificate_issuer(
    c: &PasskeyCertificate,
    principal: &str,
    pinned: &[u8],
    revoked: Option<RevokedFn<'_>>,
) -> Result<[u8; PUBLIC_KEY_SIZE], ErrProof> {
    if c.principal != principal
        || pinned.len() != PUBLIC_KEY_SIZE
        || c.chain.is_empty()
        || c.chain.len() > 32
    {
        return Err(ErrProof);
    }
    for field in [
        c.principal.as_str(),
        c.issuer.as_str(),
        c.credential_id.as_str(),
        c.rp_id.as_str(),
        c.origin.as_str(),
    ] {
        if field.is_empty() || field.len() > 2048 || field.contains(['\r', '\n']) {
            return Err(ErrProof);
        }
    }
    let host = parse_https_origin_hostname(&c.origin).ok_or(ErrProof)?;
    if !valid_rpid(&c.rp_id) {
        return Err(ErrProof);
    }
    if host != c.rp_id && !host.ends_with(&format!(".{}", c.rp_id)) {
        return Err(ErrProof);
    }
    if c.public_key.len() > 4096 || c.signature.len() != SIGNATURE_SIZE {
        return Err(ErrProof);
    }

    let mut by_id: HashMap<&str, &DmDevice> = HashMap::with_capacity(c.chain.len());
    let mut trusted: HashMap<&str, [u8; PUBLIC_KEY_SIZE]> = HashMap::new();
    let mut roots = 0usize;

    for d in &c.chain {
        if d.device_id.is_empty() {
            return Err(ErrProof);
        }
        if by_id.insert(d.device_id.as_str(), d).is_some() {
            return Err(ErrProof);
        }
        if d.first_device {
            roots += 1;
            if d.revoked_at != 0 || revoked.is_some_and(|f| f(d)) {
                return Err(ErrProof);
            }
            let key = noxa_auth::load_public_key(&d.ed25519_public).map_err(|_| ErrProof)?;
            if key.as_slice() != pinned {
                return Err(ErrProof);
            }
            trusted.insert(d.device_id.as_str(), key);
        }
    }
    if roots != 1 {
        return Err(ErrProof);
    }

    loop {
        let mut changed = false;
        for (&id, &d) in &by_id {
            if trusted.contains_key(id) || d.revoked_at != 0 || revoked.is_some_and(|f| f(d)) {
                continue;
            }
            let Some(&approver_key) = trusted.get(d.approved_by.as_str()) else {
                continue;
            };
            let Ok(key) = noxa_auth::load_public_key(&d.ed25519_public) else {
                continue;
            };
            let transcript = device_approval_transcript(
                principal,
                &d.approved_by,
                &d.ed25519_public,
                &d.x25519_public,
            );
            if !noxa_gocompat_ed25519::verify(&approver_key, &transcript, &d.approval_signature) {
                continue;
            }
            trusted.insert(id, key);
            changed = true;
        }
        if !changed {
            break;
        }
    }

    let &issuer = trusted.get(c.issuer.as_str()).ok_or(ErrProof)?;
    if !noxa_gocompat_ed25519::verify(&issuer, &c.transcript(), &c.signature) {
        return Err(ErrProof);
    }
    Ok(issuer)
}

#[derive(Deserialize)]
struct WebAuthnAssertion {
    #[serde(default, rename = "type")]
    kind: String,
    #[serde(default, rename = "rawId")]
    raw_id: String,
    #[serde(default)]
    response: WebAuthnAssertionResponse,
}

#[derive(Default, Deserialize)]
struct WebAuthnAssertionResponse {
    #[serde(default, rename = "clientDataJSON")]
    client_data: String,
    #[serde(default, rename = "authenticatorData")]
    auth_data: String,
    #[serde(default)]
    signature: String,
}

fn deserialize_nullable_bool<'de, D>(deserializer: D) -> Result<bool, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Option::<bool>::deserialize(deserializer)?.unwrap_or(false))
}

#[derive(Deserialize)]
struct WebAuthnClientData {
    #[serde(default, rename = "type")]
    kind: String,
    #[serde(default)]
    challenge: String,
    #[serde(default)]
    origin: String,
    #[serde(
        default,
        rename = "crossOrigin",
        deserialize_with = "deserialize_nullable_bool"
    )]
    cross_origin: bool,
}

const OID_RSA_ENCRYPTION: &str = "1.2.840.113549.1.1.1";
const OID_EC_PUBLIC_KEY: &str = "1.2.840.10045.2.1";
const OID_PRIME256V1: &str = "1.2.840.10045.3.1.7";
const OID_SECP384R1: &str = "1.3.132.0.34";
const OID_SECP521R1: &str = "1.3.132.0.35";
const OID_ED25519: &str = "1.3.101.112";

fn verify_pkix_signature(
    spki_der: &[u8],
    cose_alg: i64,
    signed: &[u8],
    sig: &[u8],
) -> Result<(), ErrProof> {
    let (rem, spki) = SubjectPublicKeyInfo::from_der(spki_der).map_err(|_| ErrProof)?;
    if !rem.is_empty() || spki.subject_public_key.unused_bits != 0 {
        return Err(ErrProof);
    }
    let key_bytes = spki.subject_public_key.as_ref();
    let alg_oid = spki.algorithm.algorithm.to_id_string();

    match alg_oid.as_str() {
        OID_EC_PUBLIC_KEY => {
            let curve_oid = spki
                .algorithm
                .parameters
                .as_ref()
                .and_then(|p| p.as_oid().ok())
                .map(|o| o.to_id_string())
                .ok_or(ErrProof)?;
            let verifier: &dyn signature::VerificationAlgorithm =
                match (curve_oid.as_str(), cose_alg) {
                    (OID_PRIME256V1, -7) => &signature::ECDSA_P256_SHA256_ASN1,
                    (OID_PRIME256V1, -35) => &signature::ECDSA_P256_SHA384_ASN1,
                    (OID_SECP384R1, -7) => &signature::ECDSA_P384_SHA256_ASN1,
                    (OID_SECP384R1, -35) => &signature::ECDSA_P384_SHA384_ASN1,
                    (OID_SECP521R1, -36) => &signature::ECDSA_P521_SHA512_ASN1,
                    _ => return Err(ErrProof),
                };
            signature::UnparsedPublicKey::new(verifier, key_bytes)
                .verify(signed, sig)
                .map_err(|_| ErrProof)
        }
        OID_RSA_ENCRYPTION => {
            let verifier: &dyn signature::VerificationAlgorithm = match cose_alg {
                -257 => &signature::RSA_PKCS1_2048_8192_SHA256,
                -258 => &signature::RSA_PKCS1_2048_8192_SHA384,
                -259 => &signature::RSA_PKCS1_2048_8192_SHA512,
                -37 => &signature::RSA_PSS_2048_8192_SHA256,
                -38 => &signature::RSA_PSS_2048_8192_SHA384,
                -39 => &signature::RSA_PSS_2048_8192_SHA512,
                _ => return Err(ErrProof),
            };
            signature::UnparsedPublicKey::new(verifier, key_bytes)
                .verify(signed, sig)
                .map_err(|_| ErrProof)
        }
        OID_ED25519 => {
            if cose_alg != -8
                || spki.algorithm.parameters.is_some()
                || key_bytes.len() != PUBLIC_KEY_SIZE
            {
                return Err(ErrProof);
            }
            if noxa_gocompat_ed25519::verify(key_bytes, signed, sig) {
                Ok(())
            } else {
                Err(ErrProof)
            }
        }
        _ => Err(ErrProof),
    }
}

/// Verifies certificate lineage, RP/origin, user presence & user verification,
/// credential identity, and the WebAuthn assertion challenge committing both
/// target device keys (`ed_public` and `x_public`).
///
/// `rp_host` is the host this client knows the server by: the certificate's RP
/// ID must be that host or a parent domain of it, so a certificate minted for
/// an attacker's site is refused. An empty `rp_host` refuses every proof.
pub fn verify(
    principal: &str,
    pinned: &[u8],
    ed_public: &str,
    x_public: &str,
    raw: &[u8],
    rp_host: &str,
    revoked: Option<RevokedFn<'_>>,
) -> Result<(), ErrProof> {
    if raw.is_empty() || raw.len() > MAX_PASSKEY_PROOF {
        return Err(ErrProof);
    }
    let mut proof = PasskeyLoginProof::default();
    proof.wire_decode(raw).map_err(|_| ErrProof)?;
    if proof.nonce.len() != 32 {
        return Err(ErrProof);
    }
    let c = &proof.certificate;
    let rp_host_lower = rp_host.to_lowercase();
    if !valid_rpid(&c.rp_id)
        || rp_host_lower.is_empty()
        || (rp_host_lower != c.rp_id && !rp_host_lower.ends_with(&format!(".{}", c.rp_id)))
    {
        return Err(ErrProof);
    }
    certificate_issuer(c, principal, pinned, revoked)?;
    noxa_auth::load_public_key(ed_public).map_err(|_| ErrProof)?;
    if !valid_x25519_public(x_public) {
        return Err(ErrProof);
    }
    let assertion_bytes = proof.assertion.as_deref().unwrap_or(&[]);
    if assertion_bytes.len() > MAX_WEBAUTHN_PAYLOAD {
        return Err(ErrProof);
    }
    let assertion: WebAuthnAssertion =
        serde_json::from_slice(assertion_bytes).map_err(|_| ErrProof)?;
    if assertion.kind != "public-key" || assertion.raw_id != c.credential_id {
        return Err(ErrProof);
    }
    let client_data = URL_SAFE_NO_PAD
        .decode(&assertion.response.client_data)
        .map_err(|_| ErrProof)?;
    let auth_data = URL_SAFE_NO_PAD
        .decode(&assertion.response.auth_data)
        .map_err(|_| ErrProof)?;
    if auth_data.len() < 37 || auth_data.len() > 2048 {
        return Err(ErrProof);
    }
    let sig = URL_SAFE_NO_PAD
        .decode(&assertion.response.signature)
        .map_err(|_| ErrProof)?;

    let data: WebAuthnClientData = serde_json::from_slice(&client_data).map_err(|_| ErrProof)?;
    if data.kind != "webauthn.get" || data.origin != c.origin || data.cross_origin {
        return Err(ErrProof);
    }
    let expected_challenge =
        URL_SAFE_NO_PAD.encode(passkey_device_challenge(&proof.nonce, ed_public, x_public));
    if data.challenge != expected_challenge {
        return Err(ErrProof);
    }
    let rp_hash = Sha256::digest(c.rp_id.as_bytes());
    if auth_data[..32] != rp_hash[..] || (auth_data[32] & 5) != 5 {
        return Err(ErrProof);
    }

    let client_hash = Sha256::digest(&client_data);
    let mut signed = Vec::with_capacity(auth_data.len() + client_hash.len());
    signed.extend_from_slice(&auth_data);
    signed.extend_from_slice(&client_hash);

    verify_pkix_signature(&c.public_key, c.algorithm, &signed, &sig)
}

#[cfg(test)]
mod tests {
    use super::*;
    use aws_lc_rs::encoding::AsDer;
    use aws_lc_rs::rand::SystemRandom;
    use aws_lc_rs::rsa::{KeySize, PrivateDecryptingKey};
    use aws_lc_rs::signature::{
        ECDSA_P256_SHA256_ASN1_SIGNING, ECDSA_P384_SHA384_ASN1_SIGNING,
        ECDSA_P521_SHA512_ASN1_SIGNING, EcdsaKeyPair, Ed25519KeyPair, KeyPair, RSA_PKCS1_SHA384,
        RSA_PKCS1_SHA512, RSA_PSS_SHA256, RSA_PSS_SHA384, RSA_PSS_SHA512, RsaKeyPair,
    };
    use noxa_netproto::WireEncode as _;

    type BoxedRevoked = Box<dyn Fn(&DmDevice) -> bool>;
    type FixtureMutator = Box<dyn Fn(&mut Fixture)>;

    struct Fixture {
        proof: PasskeyLoginProof,
        root: [u8; 32],
        device_ed: String,
        device_x: String,
        ec_key: EcdsaKeyPair,
        issuer_private: String,
        rp_host: String,
        revoked: Option<BoxedRevoked>,
    }

    fn make_fixture() -> Fixture {
        let (root_pem, root_private) = noxa_auth::generate_identity_key_pair().unwrap();
        let root = noxa_auth::load_public_key(&root_pem).unwrap();
        let (issuer_pem, issuer_private) = noxa_auth::generate_identity_key_pair().unwrap();
        let x = BASE64_STANDARD.encode([0u8; 32]);
        let approval_sig = noxa_auth::sign_challenge(
            &root_private,
            &device_approval_transcript("account", "master", &issuer_pem, &x),
        )
        .unwrap()
        .to_vec();
        let issuer = DmDevice {
            device_id: "phone".into(),
            ed25519_public: issuer_pem,
            x25519_public: x.clone(),
            approved_by: "master".into(),
            approval_signature: approval_sig,
            ..Default::default()
        };

        let rng = SystemRandom::new();
        let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &rng).unwrap();
        let ec_key =
            EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, pkcs8.as_ref()).unwrap();
        let spki = ec_key.public_key().as_der().unwrap().as_ref().to_vec();

        let mut cert = PasskeyCertificate {
            algorithm: -7,
            principal: "account".into(),
            issuer: "phone".into(),
            credential_id: "Y3JlZA".into(),
            public_key: spki,
            rp_id: "example.test".into(),
            origin: "https://example.test".into(),
            signature: Vec::new(),
            chain: vec![
                DmDevice {
                    device_id: "master".into(),
                    first_device: true,
                    ed25519_public: root_pem,
                    x25519_public: x,
                    ..Default::default()
                },
                issuer,
            ],
        };
        cert.signature = noxa_auth::sign_challenge(&issuer_private, &cert.transcript())
            .unwrap()
            .to_vec();

        let (device_ed, _) = noxa_auth::generate_identity_key_pair().unwrap();
        let mut target_x = [0u8; 32];
        target_x[0] = 9;
        let mut f = Fixture {
            proof: PasskeyLoginProof {
                certificate: cert,
                nonce: vec![0u8; 32],
                assertion: None,
            },
            root,
            device_ed,
            device_x: BASE64_STANDARD.encode(target_x),
            ec_key,
            issuer_private: (*issuer_private).clone(),
            rp_host: "example.test".into(),
            revoked: None,
        };
        f.set_assertion(false, 5);
        f
    }

    impl Fixture {
        fn set_assertion(&mut self, cross: bool, flags: u8) {
            let challenge = URL_SAFE_NO_PAD.encode(passkey_device_challenge(
                &self.proof.nonce,
                &self.device_ed,
                &self.device_x,
            ));
            let data = serde_json::to_vec(&serde_json::json!({
                "type": "webauthn.get",
                "challenge": challenge,
                "origin": "https://example.test",
                "crossOrigin": cross,
            }))
            .unwrap();
            let rp = Sha256::digest(b"example.test");
            let mut ad = Vec::with_capacity(37);
            ad.extend_from_slice(&rp);
            ad.extend_from_slice(&[flags, 0, 0, 0, 1]);
            let hash = Sha256::digest(&data);
            let mut signed = Vec::with_capacity(ad.len() + hash.len());
            signed.extend_from_slice(&ad);
            signed.extend_from_slice(&hash);
            let rng = SystemRandom::new();
            let sig = self.ec_key.sign(&rng, &signed).unwrap();
            let assertion = serde_json::to_vec(&serde_json::json!({
                "type": "public-key",
                "rawId": "Y3JlZA",
                "response": {
                    "clientDataJSON": URL_SAFE_NO_PAD.encode(&data),
                    "authenticatorData": URL_SAFE_NO_PAD.encode(&ad),
                    "signature": URL_SAFE_NO_PAD.encode(sig.as_ref()),
                }
            }))
            .unwrap();
            self.proof.assertion = Some(assertion);
        }

        fn verify(&self) -> Result<(), ErrProof> {
            let mut raw = Vec::new();
            self.proof.wire_encode(&mut raw).unwrap();
            let rev: Option<RevokedFn<'_>> = self.revoked.as_deref();
            verify(
                "account",
                &self.root,
                &self.device_ed,
                &self.device_x,
                &raw,
                &self.rp_host,
                rev,
            )
        }
    }

    #[test]
    fn passkey_proof_requires_pinned_chain_and_bound_verified_assertion() {
        let cases: Vec<(&str, FixtureMutator, bool)> = vec![
            ("valid", Box::new(|_| {}), true),
            (
                "other account",
                Box::new(|f| f.proof.certificate.principal = "other".into()),
                false,
            ),
            (
                "forged delegation",
                Box::new(|f| f.proof.certificate.signature[0] ^= 1),
                false,
            ),
            (
                "forged device approval",
                Box::new(|f| f.proof.certificate.chain[1].approval_signature[0] ^= 1),
                false,
            ),
            (
                "cyclic issuer",
                Box::new(|f| f.proof.certificate.chain[1].approved_by = "phone".into()),
                false,
            ),
            (
                "wrong root",
                Box::new(|f| {
                    let (pem, _) = noxa_auth::generate_identity_key_pair().unwrap();
                    f.root = noxa_auth::load_public_key(&pem).unwrap();
                }),
                false,
            ),
            (
                "duplicate device",
                Box::new(|f| {
                    let first = f.proof.certificate.chain[0].clone();
                    f.proof.certificate.chain.push(first);
                }),
                false,
            ),
            (
                "new encryption key",
                Box::new(|f| {
                    f.device_x = BASE64_STANDARD.encode(b"01234567890123456789012345678901");
                }),
                false,
            ),
            (
                "new signing key",
                Box::new(|f| {
                    f.device_ed = noxa_auth::generate_identity_key_pair().unwrap().0;
                }),
                false,
            ),
            (
                "different nonce",
                Box::new(|f| f.proof.nonce[0] ^= 1),
                false,
            ),
            (
                "different credential",
                Box::new(|f| f.proof.certificate.credential_id = "b3RoZXI".into()),
                false,
            ),
            (
                "cross origin",
                Box::new(|f| f.set_assertion(true, 5)),
                false,
            ),
            (
                "no user verification",
                Box::new(|f| f.set_assertion(false, 1)),
                false,
            ),
            (
                "no user presence",
                Box::new(|f| f.set_assertion(false, 4)),
                false,
            ),
            (
                "subdomain host",
                Box::new(|f| f.rp_host = "chat.example.test".into()),
                true,
            ),
            (
                "other relying party",
                Box::new(|f| f.rp_host = "attacker.test".into()),
                false,
            ),
            (
                "unknown relying party",
                Box::new(|f| f.rp_host.clear()),
                false,
            ),
            (
                "revoked issuer",
                Box::new(|f| f.revoked = Some(Box::new(|d| d.device_id == "phone"))),
                false,
            ),
            (
                "revoked root by callback",
                Box::new(|f| f.revoked = Some(Box::new(|d| d.device_id == "master"))),
                false,
            ),
            (
                "root listed as revoked",
                Box::new(|f| f.proof.certificate.chain[0].revoked_at = 1),
                false,
            ),
            (
                "single-label rpid",
                Box::new(|f| {
                    f.proof.certificate.rp_id = "test".into();
                    f.proof.certificate.signature = noxa_auth::sign_challenge(
                        &f.issuer_private,
                        &f.proof.certificate.transcript(),
                    )
                    .unwrap()
                    .to_vec();
                }),
                false,
            ),
            (
                "low-order target x25519",
                Box::new(|f| {
                    let mut low = [0u8; 32];
                    low[0] = 1;
                    f.device_x = BASE64_STANDARD.encode(low);
                    f.set_assertion(false, 5);
                }),
                false,
            ),
            (
                "issuer listed as revoked",
                Box::new(|f| f.proof.certificate.chain[1].revoked_at = 1),
                false,
            ),
            (
                "revocation of an unrelated device",
                Box::new(|f| f.revoked = Some(Box::new(|d| d.device_id == "tablet"))),
                true,
            ),
        ];

        for (name, change, want_valid) in cases {
            let mut f = make_fixture();
            change(&mut f);
            let res = f.verify();
            assert_eq!(res.is_ok(), want_valid, "case {name}: res={res:?}");
        }
    }

    #[test]
    fn passkey_proof_uses_credential_algorithm() {
        let rng = SystemRandom::new();
        let rsa_priv = PrivateDecryptingKey::generate(KeySize::Rsa2048).unwrap();
        let rsa_pkcs8 = rsa_priv.as_der().unwrap();
        let rsa_kp = RsaKeyPair::from_pkcs8(rsa_pkcs8.as_ref()).unwrap();
        let rsa_spki = rsa_kp.public_key().as_der().unwrap().as_ref().to_vec();

        let p384_pkcs8 =
            EcdsaKeyPair::generate_pkcs8(&ECDSA_P384_SHA384_ASN1_SIGNING, &rng).unwrap();
        let p384_kp =
            EcdsaKeyPair::from_pkcs8(&ECDSA_P384_SHA384_ASN1_SIGNING, p384_pkcs8.as_ref()).unwrap();
        let p384_spki = p384_kp.public_key().as_der().unwrap().as_ref().to_vec();

        let p521_pkcs8 =
            EcdsaKeyPair::generate_pkcs8(&ECDSA_P521_SHA512_ASN1_SIGNING, &rng).unwrap();
        let p521_kp =
            EcdsaKeyPair::from_pkcs8(&ECDSA_P521_SHA512_ASN1_SIGNING, p521_pkcs8.as_ref()).unwrap();
        let p521_spki = p521_kp.public_key().as_der().unwrap().as_ref().to_vec();

        let ed_pkcs8 = Ed25519KeyPair::generate_pkcs8(&rng).unwrap();
        let ed_kp = Ed25519KeyPair::from_pkcs8(ed_pkcs8.as_ref()).unwrap();
        let ed_spki = ed_kp.public_key().as_der().unwrap().as_ref().to_vec();

        enum Signer<'a> {
            Rsa(&'a RsaKeyPair, &'static dyn signature::RsaEncoding, bool),
            Ec(&'a EcdsaKeyPair),
            Ed(&'a Ed25519KeyPair),
        }

        let cases = [
            (
                "RSA-PSS256",
                -37i64,
                &rsa_spki,
                Signer::Rsa(&rsa_kp, &RSA_PSS_SHA256, true),
            ),
            (
                "RSA-PSS384",
                -38,
                &rsa_spki,
                Signer::Rsa(&rsa_kp, &RSA_PSS_SHA384, true),
            ),
            (
                "RSA-PSS512",
                -39,
                &rsa_spki,
                Signer::Rsa(&rsa_kp, &RSA_PSS_SHA512, true),
            ),
            (
                "RSA384",
                -258,
                &rsa_spki,
                Signer::Rsa(&rsa_kp, &RSA_PKCS1_SHA384, false),
            ),
            (
                "RSA512",
                -259,
                &rsa_spki,
                Signer::Rsa(&rsa_kp, &RSA_PKCS1_SHA512, false),
            ),
            ("ECDSA384", -35, &p384_spki, Signer::Ec(&p384_kp)),
            ("ECDSA512", -36, &p521_spki, Signer::Ec(&p521_kp)),
            ("Ed25519", -8, &ed_spki, Signer::Ed(&ed_kp)),
        ];

        for (name, alg, spki, signer) in cases {
            let mut f = make_fixture();
            f.proof.certificate.algorithm = alg;
            f.proof.certificate.public_key = spki.clone();
            f.proof.certificate.signature =
                noxa_auth::sign_challenge(&f.issuer_private, &f.proof.certificate.transcript())
                    .unwrap()
                    .to_vec();

            let mut assertion: serde_json::Value =
                serde_json::from_slice(f.proof.assertion.as_deref().unwrap()).unwrap();
            let cd = URL_SAFE_NO_PAD
                .decode(assertion["response"]["clientDataJSON"].as_str().unwrap())
                .unwrap();
            let ad = URL_SAFE_NO_PAD
                .decode(assertion["response"]["authenticatorData"].as_str().unwrap())
                .unwrap();
            let client_hash = Sha256::digest(&cd);
            let mut signed = Vec::with_capacity(ad.len() + client_hash.len());
            signed.extend_from_slice(&ad);
            signed.extend_from_slice(&client_hash);

            let (sig_bytes, is_pss) = match signer {
                Signer::Rsa(kp, enc, pss) => {
                    let mut out = vec![0u8; kp.public_modulus_len()];
                    kp.sign(enc, &rng, &signed, &mut out).unwrap();
                    (out, pss)
                }
                Signer::Ec(kp) => (kp.sign(&rng, &signed).unwrap().as_ref().to_vec(), false),
                Signer::Ed(kp) => (kp.sign(&signed).as_ref().to_vec(), false),
            };
            assertion["response"]["signature"] =
                serde_json::Value::String(URL_SAFE_NO_PAD.encode(&sig_bytes));
            f.proof.assertion = Some(serde_json::to_vec(&assertion).unwrap());

            assert!(f.verify().is_ok(), "case {name} failed");
            if is_pss {
                f.proof.certificate.algorithm = -257;
                f.proof.certificate.signature =
                    noxa_auth::sign_challenge(&f.issuer_private, &f.proof.certificate.transcript())
                        .unwrap()
                        .to_vec();
                assert!(
                    f.verify().is_err(),
                    "case {name}: algorithm substitution accepted"
                );
            }
        }
    }

    #[test]
    fn origin_with_space_rejected_and_null_cross_origin_accepted() {
        assert_eq!(parse_https_origin_hostname("https://example.test "), None);
        assert_eq!(parse_https_origin_hostname(" https://example.test"), None);
        assert_eq!(parse_https_origin_hostname("https://example .test"), None);

        let mut f = make_fixture();
        f.proof.certificate.origin = "https://example.test ".into();
        f.proof.certificate.signature =
            noxa_auth::sign_challenge(&f.issuer_private, &f.proof.certificate.transcript())
                .unwrap()
                .to_vec();
        assert!(f.verify().is_err(), "origin with trailing space must fail");

        // Go encoding/json treats `"crossOrigin": null` as false.
        let mut f = make_fixture();
        let challenge = URL_SAFE_NO_PAD.encode(passkey_device_challenge(
            &f.proof.nonce,
            &f.device_ed,
            &f.device_x,
        ));
        let data = serde_json::to_vec(&serde_json::json!({
            "type": "webauthn.get",
            "challenge": challenge,
            "origin": "https://example.test",
            "crossOrigin": null,
        }))
        .unwrap();
        let rp = Sha256::digest(b"example.test");
        let mut ad = Vec::with_capacity(37);
        ad.extend_from_slice(&rp);
        ad.extend_from_slice(&[5, 0, 0, 0, 1]);
        let hash = Sha256::digest(&data);
        let mut signed = Vec::with_capacity(ad.len() + hash.len());
        signed.extend_from_slice(&ad);
        signed.extend_from_slice(&hash);
        let rng = SystemRandom::new();
        let sig = f.ec_key.sign(&rng, &signed).unwrap();
        f.proof.assertion = Some(
            serde_json::to_vec(&serde_json::json!({
                "type": "public-key",
                "rawId": "Y3JlZA",
                "response": {
                    "clientDataJSON": URL_SAFE_NO_PAD.encode(&data),
                    "authenticatorData": URL_SAFE_NO_PAD.encode(&ad),
                    "signature": URL_SAFE_NO_PAD.encode(sig.as_ref()),
                }
            }))
            .unwrap(),
        );
        assert!(f.verify().is_ok(), "crossOrigin: null must decode as false");
    }
}
