//! Known answers for `noxa_gocompat_ed25519`. The cases where Go's behaviour
//! is special (keys of mixed order, halves of two keys, scalars that are not
//! reduced) are recorded from Go in rust/e2ee-rs and rust/olmdir-rs.

use noxa_gocompat_ed25519::{sign, verify};

fn unhex<const N: usize>(s: &str) -> [u8; N] {
    std::array::from_fn(|i| u8::from_str_radix(&s[2 * i..2 * i + 2], 16).unwrap())
}

/// RFC 8032, section 7.1, test 2.
#[test]
fn rfc8032_test_2() {
    let private: [u8; 64] = unhex(
        "4ccd089b28ff96da9db6c346ec114e0f5b8a319f35aba624da8cf6ed4fb8a6fb\
         3d4017c3e843895a92b70aa74d1b7ebc9c982ccf2ec4968cc0cd55f12af4660c",
    );
    let signature: [u8; 64] = unhex(
        "92a009a9f0d4cab8720e820b5f642540a2b27b5416503f8fb3762223ebdb69da\
         085ac1e43e15996e458f3613d0f11d8c387b2eaeb4302aeeb00d291612bb0c00",
    );
    assert_eq!(sign(&private, &[0x72]), Some(signature));
    assert!(verify(&private[32..], &[0x72], &signature));
    assert!(!verify(&private[32..], &[0x73], &signature));
    assert!(!verify(&private[32..], &[0x72], &signature[..63]));
    assert!(!verify(&private[..31], &[0x72], &signature));
}

/// The public half is hashed as it is: another key's half gives another
/// signature, which does not verify, and a half that is no curve point is
/// refused.
#[test]
fn the_halves_need_not_belong_together() {
    let mut private = ed25519_dalek::SigningKey::from_bytes(&[7; 32]).to_keypair_bytes();
    let own = sign(&private, b"m");
    private[32..].copy_from_slice(&unhex::<32>(
        "3d4017c3e843895a92b70aa74d1b7ebc9c982ccf2ec4968cc0cd55f12af4660c",
    ));
    let other = sign(&private, b"m").unwrap();
    assert!(own.is_some_and(|own| own != other));
    assert!(!verify(&private[32..], b"m", &other));
    private[32..].copy_from_slice(&[2; 32]);
    assert_eq!(sign(&private, b"m"), None);
}
