//! Pure-Rust NaCl `secretbox`, `box`, and anonymous sealed box
//! (`crypto_box_seal`) compatible with `golang.org/x/crypto/nacl/{box,secretbox}`.

use blake2::digest::consts::U24;
use blake2::{Blake2b, Digest};
use crypto_secretbox::aead::{Aead, KeyInit};
use crypto_secretbox::{Nonce, XSalsa20Poly1305};
use x25519_dalek::{PublicKey, StaticSecret};
use zeroize::{Zeroize, Zeroizing};

/// Poly1305 authentication tag overhead in bytes (`secretbox.Overhead`).
pub const SECRETBOX_OVERHEAD: usize = 16;

/// Overhead of `box_seal_anonymous`: 32-byte ephemeral public key + 16-byte tag.
pub const ANONYMOUS_OVERHEAD: usize = 32 + SECRETBOX_OVERHEAD;

/// Generates a fresh X25519 key pair `(public, private)` using OS randomness.
pub fn generate_keypair() -> Result<([u8; 32], [u8; 32]), String> {
    let mut priv_bytes = Zeroizing::new([0u8; 32]);
    getrandom::fill(priv_bytes.as_mut()).map_err(|e| format!("generating X25519 key: {e}"))?;
    let secret = StaticSecret::from(*priv_bytes);
    let public = PublicKey::from(&secret);
    Ok((*public.as_bytes(), secret.to_bytes()))
}

/// Reports whether `public_key` produces a contributory X25519 shared secret
/// (rejecting the all-zero key and all small-subgroup Curve25519 points).
#[must_use]
pub fn is_contributory_public_key(public_key: &[u8; 32]) -> bool {
    let probe = StaticSecret::from([1u8; 32]);
    probe
        .diffie_hellman(&PublicKey::from(*public_key))
        .was_contributory()
}

/// Fills an array with OS cryptographic random bytes.
pub fn random_bytes<const N: usize>() -> Result<[u8; N], String> {
    let mut buf = [0u8; N];
    getrandom::fill(&mut buf).map_err(|e| format!("generating random bytes: {e}"))?;
    Ok(buf)
}

/// Encrypts `plaintext` with XSalsa20-Poly1305 (`nacl/secretbox.Seal`).
pub fn secretbox_seal(plaintext: &[u8], nonce: &[u8; 24], key: &[u8; 32]) -> Vec<u8> {
    let cipher = XSalsa20Poly1305::new(key.into());
    cipher
        .encrypt(Nonce::from_slice(nonce), plaintext)
        .expect("secretbox encryption does not fail for bounded messages")
}

/// Decrypts `ciphertext` with XSalsa20-Poly1305 (`nacl/secretbox.Open`).
pub fn secretbox_open(ciphertext: &[u8], nonce: &[u8; 24], key: &[u8; 32]) -> Option<Vec<u8>> {
    if ciphertext.len() < SECRETBOX_OVERHEAD {
        return None;
    }
    let cipher = XSalsa20Poly1305::new(key.into());
    cipher.decrypt(Nonce::from_slice(nonce), ciphertext).ok()
}

/// Derives the shared NaCl box key from `(peer_public, own_private)` via
/// X25519 + HSalsa20(0^16) (`nacl/box.Precompute`), rejecting non-contributory
/// or low-order Curve25519 points.
pub fn box_precompute(
    peer_public: &[u8; 32],
    own_private: &[u8; 32],
) -> Option<Zeroizing<[u8; 32]>> {
    let secret = StaticSecret::from(*own_private);
    let shared = secret.diffie_hellman(&PublicKey::from(*peer_public));
    if !shared.was_contributory() {
        return None;
    }
    let zero_nonce = [0u8; 16];
    let mut derived = salsa20::hsalsa::<salsa20::cipher::consts::U10>(
        shared.as_bytes().into(),
        (&zero_nonce).into(),
    );
    let mut out = Zeroizing::new([0u8; 32]);
    out.copy_from_slice(&derived);
    derived.as_mut_slice().zeroize();
    Some(out)
}

/// Encrypts `plaintext` with `nacl/box.Seal`, failing on non-contributory
/// peer public keys.
pub fn box_seal(
    plaintext: &[u8],
    nonce: &[u8; 24],
    peer_public: &[u8; 32],
    own_private: &[u8; 32],
) -> Result<Vec<u8>, String> {
    let shared = box_precompute(peer_public, own_private)
        .ok_or_else(|| "non-contributory Curve25519 public key".to_owned())?;
    Ok(secretbox_seal(plaintext, nonce, &shared))
}

/// Decrypts `ciphertext` with `nacl/box.Open`, rejecting non-contributory
/// peer public keys.
pub fn box_open(
    ciphertext: &[u8],
    nonce: &[u8; 24],
    peer_public: &[u8; 32],
    own_private: &[u8; 32],
) -> Option<Vec<u8>> {
    let shared = box_precompute(peer_public, own_private)?;
    secretbox_open(ciphertext, nonce, &shared)
}

fn anonymous_nonce(ephemeral_public: &[u8; 32], recipient_public: &[u8; 32]) -> [u8; 24] {
    let mut hasher = Blake2b::<U24>::new();
    hasher.update(ephemeral_public);
    hasher.update(recipient_public);
    let digest = hasher.finalize();
    let mut nonce = [0u8; 24];
    nonce.copy_from_slice(&digest);
    nonce
}

/// Seals `plaintext` anonymously to `recipient_public` (`nacl/box.SealAnonymous`).
pub fn box_seal_anonymous(
    plaintext: &[u8],
    recipient_public: &[u8; 32],
) -> Result<Vec<u8>, String> {
    let (eph_pub, eph_priv_raw) = generate_keypair()?;
    let eph_priv = Zeroizing::new(eph_priv_raw);
    let nonce = anonymous_nonce(&eph_pub, recipient_public);
    let sealed = box_seal(plaintext, &nonce, recipient_public, &eph_priv)?;
    let mut out = Vec::with_capacity(32 + sealed.len());
    out.extend_from_slice(&eph_pub);
    out.extend_from_slice(&sealed);
    Ok(out)
}

/// Opens an anonymous sealed box (`nacl/box.OpenAnonymous`).
pub fn box_open_anonymous(
    sealed: &[u8],
    recipient_public: &[u8; 32],
    recipient_private: &[u8; 32],
) -> Option<Vec<u8>> {
    if sealed.len() < ANONYMOUS_OVERHEAD {
        return None;
    }
    let eph_pub: [u8; 32] = sealed[..32].try_into().ok()?;
    let nonce = anonymous_nonce(&eph_pub, recipient_public);
    box_open(&sealed[32..], &nonce, &eph_pub, recipient_private)
}
