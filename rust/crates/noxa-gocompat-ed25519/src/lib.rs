//! Go's `crypto/ed25519` behaviour that ported code must keep byte for byte.
//!
//! Go holds a private key as 64 bytes, the seed and then the public key, and
//! never checks that the two belong together. The curve arithmetic is
//! `ed25519-dalek`; this crate only calls it the way Go behaves.

use ed25519_dalek::hazmat::{ExpandedSecretKey, raw_sign};
use ed25519_dalek::{Signature, Verifier, VerifyingKey};
use sha2::Sha512;

/// `ed25519.PrivateKeySize`.
pub const PRIVATE_KEY_SIZE: usize = 64;

/// `ed25519.SignatureSize`.
pub const SIGNATURE_SIZE: usize = 64;

/// `ed25519.Sign`: signs with the seed in the first half of `private` and
/// hashes its second half as the public key, as it is. `None` when that half
/// is not a curve point: Go signs even then, and nothing verifies the
/// result; this is the one case that differs from Go.
pub fn sign(private: &[u8; PRIVATE_KEY_SIZE], message: &[u8]) -> Option<[u8; SIGNATURE_SIZE]> {
    let (seed, public) = private.split_at(32);
    let seed: &[u8; 32] = seed.try_into().expect("32 bytes");
    let public = VerifyingKey::from_bytes(public.try_into().expect("32 bytes")).ok()?;
    Some(raw_sign::<Sha512>(&ExpandedSecretKey::from(seed), message, &public).to_bytes())
}

/// `ed25519.Verify`, and false where Go panics (a key that is not 32 bytes)
/// or where the signature is not 64 bytes. Like Go it takes a key of small
/// order or one that is not canonically encoded, and refuses a signature
/// whose scalar is not reduced.
pub fn verify(public: &[u8], message: &[u8], signature: &[u8]) -> bool {
    let (Ok(public), Ok(signature)) = (
        <&[u8; 32]>::try_from(public),
        <&[u8; SIGNATURE_SIZE]>::try_from(signature),
    ) else {
        return false;
    };
    VerifyingKey::from_bytes(public).is_ok_and(|key| {
        key.verify(message, &Signature::from_bytes(signature))
            .is_ok()
    })
}
