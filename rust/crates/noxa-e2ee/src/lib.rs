//! The cryptographic helpers used by private chat: X25519 key pairs, signed
//! prekey bundles, labelled message keys, encrypted file chunks and signed
//! key records. Port of `internal/e2ee` (the package itself, not its
//! subpackages); the error texts match Go.

mod key_record;

use std::fmt;

use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Nonce};
use curve25519_dalek::edwards::CompressedEdwardsY;
use curve25519_dalek::montgomery::MontgomeryPoint;
use hkdf::Hkdf;
use noxa_gocompat_ed25519::{sign, verify};
use sha2::Sha256;
use subtle::ConstantTimeEq;

pub use key_record::{
    KeyRecord, KeyRecordError, decode_key_record, fingerprint_certifies_uid, parse_key_record,
    sign_key_record,
};

const NONCE_SIZE: usize = 12;

/// The per-chunk overhead of [`encrypt_file_chunk`]: the random AES-GCM
/// nonce followed by the authentication tag.
pub const FILE_CHUNK_CIPHERTEXT_OVERHEAD: usize = NONCE_SIZE + 16;

/// Size of an Ed25519 private key as Go holds it: the seed, then the public
/// key.
pub const SIGNING_PRIVATE_KEY_SIZE: usize = noxa_gocompat_ed25519::PRIVATE_KEY_SIZE;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    InvalidCiphertext,
    Authentication,
    /// The public half of a signing key is not a curve point. Go signs with
    /// such a key and makes a signature that nothing verifies.
    SigningKey,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::InvalidCiphertext => "invalid ciphertext",
            Self::Authentication => "cipher: message authentication failed",
            Self::SigningKey => "the public half of the signing key is not a curve point",
        })
    }
}

impl std::error::Error for Error {}

/// An X25519 key pair as raw bytes.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct KeyPair {
    pub private: Vec<u8>,
    pub public: Vec<u8>,
}

/// Fills a buffer from the operating system's random numbers.
fn os_random(buf: &mut [u8]) -> Result<(), getrandom::Error> {
    getrandom::fill(buf)
}

/// Makes a fresh X25519 key pair.
pub fn generate_x25519() -> Result<KeyPair, getrandom::Error> {
    x25519_from(os_random)
}

/// Like [`generate_x25519`], with `random` filling the 32 bytes of the
/// private key. For the comparison with Go and for tests only; Go has no
/// such function.
#[cfg(feature = "deterministic-for-parity")]
pub fn generate_x25519_with<E>(
    random: impl FnOnce(&mut [u8]) -> Result<(), E>,
) -> Result<KeyPair, E> {
    x25519_from(random)
}

fn x25519_from<E>(random: impl FnOnce(&mut [u8]) -> Result<(), E>) -> Result<KeyPair, E> {
    let mut private = [0; 32];
    random(&mut private)?;
    let public = MontgomeryPoint::mul_base_clamped(private);
    Ok(KeyPair {
        private: private.to_vec(),
        public: public.0.to_vec(),
    })
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PreKeyBundle {
    pub identity_dh: Vec<u8>,
    pub signing_public: Vec<u8>,
    pub signed_pre_key_id: u32,
    pub signed_pre_key: Vec<u8>,
    pub signature: Vec<u8>,
    pub one_time_pre_key_id: u32,
    pub one_time_pre_key: Vec<u8>,
}

fn pre_key_signed_bytes(id: u32, public: &[u8]) -> Vec<u8> {
    [
        b"voicx:signed-prekey:".as_slice(),
        &id.to_be_bytes(),
        public,
    ]
    .concat()
}

/// Builds the bundle a device publishes: its identity key, its signing key
/// and a signed prekey, with the signature that binds the prekey to the
/// signing key.
pub fn new_pre_key_bundle(
    identity_dh: &KeyPair,
    signing_private: &[u8; SIGNING_PRIVATE_KEY_SIZE],
    signed_id: u32,
    signed_pre_key: &KeyPair,
    one_time_id: u32,
    one_time_pre_key: &KeyPair,
) -> Result<PreKeyBundle, Error> {
    Ok(PreKeyBundle {
        identity_dh: identity_dh.public.clone(),
        signing_public: signing_private[32..].to_vec(),
        signed_pre_key_id: signed_id,
        signed_pre_key: signed_pre_key.public.clone(),
        signature: sign(
            signing_private,
            &pre_key_signed_bytes(signed_id, &signed_pre_key.public),
        )
        .ok_or(Error::SigningKey)?
        .to_vec(),
        one_time_pre_key_id: one_time_id,
        one_time_pre_key: one_time_pre_key.public.clone(),
    })
}

/// Validates the binding between a device signing identity and its
/// medium-lived X25519 signed prekey without initiating a session.
pub fn verify_pre_key_bundle(bundle: &PreKeyBundle) -> bool {
    valid_x25519_key(&bundle.identity_dh)
        && valid_x25519_key(&bundle.signed_pre_key)
        && valid_ed25519_key(&bundle.signing_public)
        && verify(
            &bundle.signing_public,
            &pre_key_signed_bytes(bundle.signed_pre_key_id, &bundle.signed_pre_key),
            &bundle.signature,
        )
}

/// A canonically encoded Ed25519 point that is not of small order.
pub(crate) fn valid_ed25519_key(raw: &[u8]) -> bool {
    let Ok(compressed) = CompressedEdwardsY::from_slice(raw) else {
        return false;
    };
    compressed
        .decompress()
        .is_some_and(|p| p.compress() == compressed && !p.is_small_order())
}

/// An X25519 public key that is not a low-order point.
pub(crate) fn valid_x25519_key(raw: &[u8]) -> bool {
    <[u8; 32]>::try_from(raw)
        .is_ok_and(|raw| MontgomeryPoint(raw).mul_clamped([0; 32]).0 != [0; 32])
}

/// The common HKDF construction for protocol layers that need a separately
/// labelled key without reusing a chain key directly.
pub fn derive_message_key(root: &[u8], conversation_id: &str, number: u64) -> [u8; 32] {
    let info = [
        b"voicx:message:",
        conversation_id.as_bytes(),
        &number.to_be_bytes(),
    ]
    .concat();
    let mut key = [0; 32];
    Hkdf::<Sha256>::new(None, root)
        .expand(&info, &mut key)
        .expect("32 bytes are within the HKDF limit");
    key
}

/// The key and the associated data of one file chunk.
fn file_chunk(master: &[u8], file_id: &str, index: u64) -> (Aes256Gcm, Vec<u8>) {
    let key = derive_message_key(master, &format!("file:{file_id}"), index);
    (
        Aes256Gcm::new(&key.into()),
        [file_id.as_bytes(), &index.to_be_bytes()].concat(),
    )
}

/// Encrypts one chunk of a file under a fresh random nonce. The chunk is
/// bound to the file and to its index.
pub fn encrypt_file_chunk(
    master: &[u8],
    file_id: &str,
    index: u64,
    plain: &[u8],
) -> Result<Vec<u8>, getrandom::Error> {
    seal_file_chunk(os_random, master, file_id, index, plain)
}

/// Like [`encrypt_file_chunk`], with `random` filling the 12 bytes of the
/// nonce. For the comparison with Go and for tests only; Go has no such
/// function: a nonce must never be used twice for one chunk key.
#[cfg(feature = "deterministic-for-parity")]
pub fn encrypt_file_chunk_with<E>(
    random: impl FnOnce(&mut [u8]) -> Result<(), E>,
    master: &[u8],
    file_id: &str,
    index: u64,
    plain: &[u8],
) -> Result<Vec<u8>, E> {
    seal_file_chunk(random, master, file_id, index, plain)
}

fn seal_file_chunk<E>(
    random: impl FnOnce(&mut [u8]) -> Result<(), E>,
    master: &[u8],
    file_id: &str,
    index: u64,
    plain: &[u8],
) -> Result<Vec<u8>, E> {
    let (aead, aad) = file_chunk(master, file_id, index);
    let mut nonce = [0; NONCE_SIZE];
    random(&mut nonce)?;
    let sealed = aead
        .encrypt(
            &Nonce::from(nonce),
            Payload {
                msg: plain,
                aad: &aad,
            },
        )
        .expect("a file chunk is far below the AES-GCM length limit");
    Ok([nonce.as_slice(), &sealed].concat())
}

/// Opens a chunk made by [`encrypt_file_chunk`] for the same file and index.
pub fn decrypt_file_chunk(
    master: &[u8],
    file_id: &str,
    index: u64,
    blob: &[u8],
) -> Result<Vec<u8>, Error> {
    let (aead, aad) = file_chunk(master, file_id, index);
    if blob.len() < FILE_CHUNK_CIPHERTEXT_OVERHEAD {
        return Err(Error::InvalidCiphertext);
    }
    let (nonce, sealed) = blob.split_at(NONCE_SIZE);
    let nonce: [u8; NONCE_SIZE] = nonce.try_into().expect("12 bytes");
    aead.decrypt(
        &Nonce::from(nonce),
        Payload {
            msg: sealed,
            aad: &aad,
        },
    )
    .map_err(|_| Error::Authentication)
}

/// Compares two identity fingerprints without data-dependent early exits.
pub fn equal_fingerprint(a: &[u8], b: &[u8]) -> bool {
    a.ct_eq(b).into()
}
