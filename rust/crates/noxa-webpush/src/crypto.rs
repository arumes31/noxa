//! RFC 8291 (`aes128gcm`, RFC 8188) message encryption/decryption and
//! RFC 8292 VAPID ES256 key management and JWT signing.

use std::fs;
use std::io;
use std::path::Path;

use aes_gcm::aead::{Aead, KeyInit};
use aes_gcm::{Aes128Gcm, Nonce};
use aws_lc_rs::agreement::{
    ECDH_P256, EphemeralPrivateKey, UnparsedPublicKey as AgreementPublicKey, agree_ephemeral,
};
use aws_lc_rs::encoding::AsDer;
use aws_lc_rs::rand::{SecureRandom, SystemRandom};
use aws_lc_rs::signature::{
    ECDSA_P256_SHA256_FIXED, ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair, KeyPair,
    UnparsedPublicKey as SignaturePublicKey,
};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use hkdf::Hkdf;
use num_bigint::BigUint;
use sha2::Sha256;
use time::{Duration, OffsetDateTime};
use zeroize::Zeroizing;

use crate::pem::{self, Sec1Curve};
use crate::url_util;
use crate::{Error, MAX_PAYLOAD, P256_PUBLIC_LEN, RECORD_SIZE, Subscription};

const P256_P_HEX: &str = "ffffffff00000001000000000000000000000000ffffffffffffffffffffffff";
const P256_B_HEX: &str = "5ac635d8aa3a93e7b3ebbd55769886bc651d06b0cc53b0f63bce3c3e27d2604b";

/// Validates an uncompressed NIST P-256 public key (65 bytes, `0x04 || x || y`,
/// coordinates below `p`, on curve `y^2 = x^3 - 3x + b (mod p)`).
pub(crate) fn is_valid_p256_public_key(bytes: &[u8]) -> bool {
    if bytes.len() != P256_PUBLIC_LEN || bytes[0] != 0x04 {
        return false;
    }
    let p = BigUint::parse_bytes(P256_P_HEX.as_bytes(), 16).expect("constant");
    let b = BigUint::parse_bytes(P256_B_HEX.as_bytes(), 16).expect("constant");
    let x = BigUint::from_bytes_be(&bytes[1..33]);
    let y = BigUint::from_bytes_be(&bytes[33..65]);
    if x >= p || y >= p {
        return false;
    }
    let three = BigUint::from(3u8);
    let rhs = (&x * &x * &x + b + &p * &three - &three * &x) % &p;
    (&y * &y) % &p == rhs
}

/// Encrypts `plaintext` for `sub` according to RFC 8291 (`aes128gcm`, RFC 8188).
pub fn encrypt(sub: &Subscription, plaintext: &[u8]) -> Result<Vec<u8>, Error> {
    if plaintext.len() > MAX_PAYLOAD {
        return Err(Error::PayloadTooLarge {
            len: plaintext.len(),
            max: MAX_PAYLOAD,
        });
    }
    if !is_valid_p256_public_key(&sub.p256dh) {
        return Err(Error::InvalidP256dh);
    }
    if sub.auth.len() != 16 {
        return Err(Error::InvalidAuth);
    }

    let rng = SystemRandom::new();
    let as_private = EphemeralPrivateKey::generate(&ECDH_P256, &rng)
        .map_err(|_| Error::Crypto("failed to generate ephemeral P-256 key".into()))?;
    let as_public = as_private
        .compute_public_key()
        .map_err(|_| Error::Crypto("failed to compute P-256 public key".into()))?;
    let as_public_bytes = as_public.as_ref();
    if as_public_bytes.len() != P256_PUBLIC_LEN {
        return Err(Error::Crypto("unexpected P-256 public key length".into()));
    }

    let mut salt = [0u8; 16];
    rng.fill(&mut salt)
        .map_err(|_| Error::Crypto("failed to generate salt".into()))?;

    let ua_public = AgreementPublicKey::new(&ECDH_P256, &sub.p256dh);
    let shared = Zeroizing::new(
        agree_ephemeral(as_private, ua_public, (), |shared| Ok(shared.to_vec()))
            .map_err(|_| Error::InvalidP256dh)?,
    );

    let mut key_info = Vec::with_capacity(14 + sub.p256dh.len() + as_public_bytes.len());
    key_info.extend_from_slice(b"WebPush: info\x00");
    key_info.extend_from_slice(&sub.p256dh);
    key_info.extend_from_slice(as_public_bytes);

    let mut ikm = Zeroizing::new([0u8; 32]);
    Hkdf::<Sha256>::new(Some(&sub.auth), shared.as_slice())
        .expand(&key_info, ikm.as_mut())
        .map_err(|_| Error::Crypto("hkdf ikm expansion failed".into()))?;

    let prk = Hkdf::<Sha256>::new(Some(&salt), ikm.as_slice());
    let mut cek = Zeroizing::new([0u8; 16]);
    prk.expand(b"Content-Encoding: aes128gcm\x00", cek.as_mut())
        .map_err(|_| Error::Crypto("hkdf cek expansion failed".into()))?;
    let mut nonce_bytes = Zeroizing::new([0u8; 12]);
    prk.expand(b"Content-Encoding: nonce\x00", nonce_bytes.as_mut())
        .map_err(|_| Error::Crypto("hkdf nonce expansion failed".into()))?;

    let mut record = Zeroizing::new(Vec::with_capacity(plaintext.len() + 1));
    record.extend_from_slice(plaintext);
    record.push(0x02);

    let cipher = Aes128Gcm::new(&(*cek).into());
    let ciphertext = cipher
        .encrypt(&Nonce::from(*nonce_bytes), record.as_slice())
        .map_err(|_| Error::Crypto("aes-128-gcm seal failed".into()))?;

    let mut out = Vec::with_capacity(86 + ciphertext.len());
    out.extend_from_slice(&salt);
    out.extend_from_slice(&RECORD_SIZE.to_be_bytes());
    out.push(P256_PUBLIC_LEN as u8);
    out.extend_from_slice(as_public_bytes);
    out.extend_from_slice(&ciphertext);
    Ok(out)
}

/// User-agent side RFC 8291 decryption for round-trip and cross-implementation
/// verification. `ua_private_pkcs8` or raw 32-byte scalar `ua_private_raw` can
/// be passed via `decrypt_with_raw_key`.
pub fn decrypt_with_raw_key(
    ua_private_raw: &[u8],
    ua_public: &[u8],
    auth: &[u8],
    body: &[u8],
) -> Result<Vec<u8>, Error> {
    if body.len() < 21 {
        return Err(Error::Crypto("body shorter than header".into()));
    }
    let salt = &body[..16];
    let rs = u32::from_be_bytes([body[16], body[17], body[18], body[19]]);
    if rs != RECORD_SIZE {
        return Err(Error::Crypto(format!("unexpected record size {rs}")));
    }
    let idlen = usize::from(body[20]);
    if body.len() < 21 + idlen + 17 {
        return Err(Error::Crypto("body truncated".into()));
    }
    let as_public_bytes = &body[21..21 + idlen];
    let ciphertext = &body[21 + idlen..];

    let ua_private = aws_lc_rs::agreement::PrivateKey::from_private_key(&ECDH_P256, ua_private_raw)
        .map_err(|_| Error::Crypto("invalid UA private key".into()))?;
    let as_public = AgreementPublicKey::new(&ECDH_P256, as_public_bytes);
    let shared = Zeroizing::new(
        aws_lc_rs::agreement::agree(&ua_private, as_public, (), |s| Ok(s.to_vec()))
            .map_err(|_| Error::Crypto("ECDH agreement failed".into()))?,
    );

    let mut key_info = Vec::with_capacity(14 + ua_public.len() + as_public_bytes.len());
    key_info.extend_from_slice(b"WebPush: info\x00");
    key_info.extend_from_slice(ua_public);
    key_info.extend_from_slice(as_public_bytes);

    let mut ikm = Zeroizing::new([0u8; 32]);
    Hkdf::<Sha256>::new(Some(auth), shared.as_slice())
        .expand(&key_info, ikm.as_mut())
        .map_err(|_| Error::Crypto("hkdf ikm failed".into()))?;

    let prk = Hkdf::<Sha256>::new(Some(salt), ikm.as_slice());
    let mut cek = Zeroizing::new([0u8; 16]);
    prk.expand(b"Content-Encoding: aes128gcm\x00", cek.as_mut())
        .map_err(|_| Error::Crypto("hkdf cek failed".into()))?;
    let mut nonce_bytes = Zeroizing::new([0u8; 12]);
    prk.expand(b"Content-Encoding: nonce\x00", nonce_bytes.as_mut())
        .map_err(|_| Error::Crypto("hkdf nonce failed".into()))?;

    let cipher = Aes128Gcm::new(&(*cek).into());
    let plain = Zeroizing::new(
        cipher
            .decrypt(&Nonce::from(*nonce_bytes), ciphertext)
            .map_err(|_| Error::Crypto("aes-128-gcm open failed".into()))?,
    );

    let Some(end) = plain.iter().rposition(|&b| b == 0x02) else {
        return Err(Error::Crypto("missing final-record delimiter".into()));
    };
    if plain[end + 1..].iter().any(|&b| b != 0) {
        return Err(Error::Crypto("non-zero padding after delimiter".into()));
    }
    Ok(plain[..end].to_vec())
}

/// Application server's VAPID signing key (RFC 8292).
pub struct Vapid {
    key: EcdsaKeyPair,
    pub subject: String,
}

impl std::fmt::Debug for Vapid {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Vapid")
            .field("subject", &self.subject)
            .field("public_key", &self.public_key())
            .finish()
    }
}

impl Vapid {
    /// Returns the uncompressed 65-byte P-256 public key encoded as base64url
    /// without padding (87 characters), as `PushManager.subscribe` expects.
    #[must_use]
    pub fn public_key(&self) -> String {
        URL_SAFE_NO_PAD.encode(self.key.public_key().as_ref())
    }

    /// Raw 65-byte uncompressed P-256 public key bytes.
    #[must_use]
    pub fn public_key_bytes(&self) -> &[u8] {
        self.key.public_key().as_ref()
    }

    /// Signs an ES256 VAPID JWT for `endpoint`'s origin, valid for 12 hours
    /// from `now`.
    pub fn token(&self, endpoint: &str, now: OffsetDateTime) -> Result<String, Error> {
        let aud = url_util::endpoint_origin(endpoint)
            .map_err(|e| Error::Crypto(format!("parsing endpoint: {e}")))?;
        let header = URL_SAFE_NO_PAD.encode(br#"{"typ":"JWT","alg":"ES256"}"#);
        let exp = (now + Duration::hours(12)).unix_timestamp();

        // Match Go's json.Marshal(map[string]any{"aud", "exp", "sub"}): keys sorted
        // alphabetically, Go string escaping.
        let mut claims = b"{\"aud\":".to_vec();
        noxa_gocompat_json::write_string(&mut claims, &aud);
        claims.extend_from_slice(format!(",\"exp\":{exp},\"sub\":").as_bytes());
        noxa_gocompat_json::write_string(&mut claims, &self.subject);
        claims.push(b'}');

        let signing_input = format!("{header}.{}", URL_SAFE_NO_PAD.encode(&claims));
        let rng = SystemRandom::new();
        let sig = self
            .key
            .sign(&rng, signing_input.as_bytes())
            .map_err(|_| Error::Crypto("ES256 signing failed".into()))?;
        Ok(format!(
            "{signing_input}.{}",
            URL_SAFE_NO_PAD.encode(sig.as_ref())
        ))
    }

    /// Verifies an ES256 VAPID JWT against an uncompressed 65-byte P-256
    /// public key.
    #[must_use]
    pub fn verify_token(token: &str, public_key_bytes: &[u8]) -> bool {
        let mut parts = token.split('.');
        let (Some(header), Some(payload), Some(sig_b64), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return false;
        };
        let Ok(sig) = URL_SAFE_NO_PAD.decode(sig_b64) else {
            return false;
        };
        if sig.len() != 64 {
            return false;
        }
        let signing_input = format!("{header}.{payload}");
        let verifier = SignaturePublicKey::new(&ECDSA_P256_SHA256_FIXED, public_key_bytes);
        verifier.verify(signing_input.as_bytes(), &sig).is_ok()
    }
}

/// Reads a SEC1 PEM EC P-256 private key from `path`, or creates one (`0600`)
/// if `path` does not exist.
pub fn load_or_create_vapid(path: &Path, subject: &str) -> Result<Vapid, Error> {
    if subject.trim().is_empty() {
        return Err(Error::MissingSubject);
    }
    match fs::read(path) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            let rng = SystemRandom::new();
            let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &rng)
                .map_err(|_| Error::Crypto("failed to generate P-256 key".into()))?;
            let key = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, pkcs8.as_ref())
                .map_err(|_| Error::Crypto("failed to load generated P-256 key".into()))?;
            let sec1 = key
                .private_key()
                .as_der()
                .map_err(|_| Error::Crypto("failed to marshal EC private key".into()))?;
            let parent = match path.parent() {
                Some(p) if !p.as_os_str().is_empty() => p,
                _ => Path::new("."),
            };
            create_dir_all_mode(parent, 0o700).map_err(Error::Io)?;
            let pem_bytes = Zeroizing::new(pem::encode("EC PRIVATE KEY", sec1.as_ref()));
            write_file_mode(path, &pem_bytes, 0o600).map_err(Error::Io)?;
            Ok(Vapid {
                key,
                subject: subject.to_owned(),
            })
        }
        Err(err) => Err(Error::Io(err)),
        Ok(data) => {
            let data = Zeroizing::new(data);
            let Some((_, der)) = pem::decode_first(&data) else {
                return Err(Error::NotPem(path.to_path_buf()));
            };
            let der = Zeroizing::new(der);
            match pem::inspect_sec1_curve(&der) {
                Sec1Curve::P256 => {}
                Sec1Curve::OtherKnownCurve => return Err(Error::WrongCurve),
                Sec1Curve::Invalid(msg) => {
                    return Err(Error::InvalidKey {
                        path: path.to_path_buf(),
                        cause: msg.to_owned(),
                    });
                }
            }
            let key = EcdsaKeyPair::from_private_key_der(&ECDSA_P256_SHA256_FIXED_SIGNING, &der)
                .map_err(|e| Error::InvalidKey {
                    path: path.to_path_buf(),
                    cause: e.to_string(),
                })?;
            Ok(Vapid {
                key,
                subject: subject.to_owned(),
            })
        }
    }
}

fn create_dir_all_mode(dir: &Path, mode: u32) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, mode);
    #[cfg(not(unix))]
    let _ = mode;
    builder.create(dir)
}

fn write_file_mode(path: &Path, data: &[u8], mode: u32) -> io::Result<()> {
    use std::io::Write;
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut opts, mode);
    #[cfg(not(unix))]
    let _ = mode;
    let mut file = opts.open(path)?;
    file.write_all(data)?;
    Ok(())
}
