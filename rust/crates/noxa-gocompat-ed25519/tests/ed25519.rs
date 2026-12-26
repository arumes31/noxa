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

fn bytes(s: &str) -> Vec<u8> {
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).expect("hex"))
        .collect()
}

/// `tests/vectors.txt` is what `gen/vectors.go` prints from Go's
/// `crypto/ed25519`: keys of small order, encodings that are not canonical,
/// scalars that are not reduced, private keys whose halves do not belong
/// together. `rust/tools/parity.sh` keeps the file current.
#[test]
fn edge_cases_like_go() {
    let (mut verified, mut signed, mut refused) = (0, 0, 0);
    for line in include_str!("vectors.txt").lines() {
        let fields: Vec<&str> = line.split(' ').collect();
        let [kind, key, message, signature, answer] = fields[..] else {
            panic!("five fields: {line}");
        };
        let (key, message, signature) = (bytes(key), bytes(message), bytes(signature));
        let answer = answer == "true";
        match kind {
            "verify" => {
                assert_eq!(verify(&key, &message, &signature), answer, "{line}");
                verified += usize::from(answer);
            }
            // Go signs with these halves; the answer is whether the
            // signature verifies under the public half.
            "sign" => {
                let private: [u8; 64] = key.try_into().expect("64 bytes");
                let made = sign(&private, &message).expect("a public half that is a point");
                assert_eq!(made.as_slice(), signature, "{line}");
                assert_eq!(verify(&private[32..], &message, &made), answer, "{line}");
                signed += 1;
            }
            // The known difference: Go signs, the port does not.
            "sign-no-point" => {
                let private: [u8; 64] = key.try_into().expect("64 bytes");
                assert_eq!(sign(&private, &message), None, "{line}");
                assert!(!answer, "{line}");
                refused += 1;
            }
            other => panic!("unknown line {other}"),
        }
    }
    assert!(verified > 2 && signed > 2 && refused > 0);
}

/// Go panics on a public key that is not 32 bytes; the port answers false.
#[test]
fn verify_refuses_a_key_of_another_length() {
    assert!(!verify(&[1; 31], b"", &[0; 64]));
    assert!(!verify(&[1; 33], b"", &[0; 64]));
    assert!(!verify(&[], b"", &[0; 64]));
}
