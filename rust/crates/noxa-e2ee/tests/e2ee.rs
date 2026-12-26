//! The tests of `internal/e2ee/crypto_test.go`, `key_record_test.go` and
//! `key_record_uid_test.go`, and what the recording in rust/e2ee-rs cannot
//! hold: the operating system's random numbers and the one known difference
//! from Go.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use ed25519_dalek::SigningKey;
use hkdf::Hkdf;
use noxa_e2ee::*;
use sha2::{Digest, Sha256};

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn unhex(s: &str) -> Vec<u8> {
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
        .collect()
}

/// An Ed25519 private key as Go holds it: seed, then public key.
fn signing_key() -> [u8; 64] {
    let mut seed = [0; 32];
    getrandom::fill(&mut seed).unwrap();
    SigningKey::from_bytes(&seed).to_keypair_bytes()
}

/// The text form of a record as Go's `json.Marshal` writes it.
fn encode(r: &KeyRecord) -> String {
    let b64 = |bytes: &[u8]| STANDARD.encode(bytes);
    let json = format!(
        "{{\"uid\":\"{}\",\"signing_key\":\"{}\",\"encryption_key\":\"{}\",\"signature\":\"{}\"}}",
        r.unique_id,
        b64(&r.signing_key),
        b64(&r.encryption_key),
        b64(&r.signature)
    );
    format!("noxa-dm-key-v1:{}", b64(json.as_bytes()))
}

/// Go's private `hkdf` helper is `crypto/hkdf`; here it is the `hkdf` crate.
/// Its vectors pin that both give the same bytes, also without a salt.
#[test]
fn hkdf_preserves_existing_vectors() {
    let secret = b"voicx hkdf secret";
    let info = [0, 0xff, 1, 0x80, b'A'];
    for (salt, want) in [
        (
            None,
            "513aea0af16e6632e061361077bafe38b2dc159fecf81a39463e86b1a9939be2",
        ),
        (
            Some(&[1u8, 2, 3, 4, 5, 6, 7, 8][..]),
            "d8be36b07f0478379dec7930f1295b889aa7faa7f68021f8019efa6f17b8c27a",
        ),
    ] {
        let mut got = [0; 32];
        Hkdf::<Sha256>::new(salt, secret)
            .expand(&info, &mut got)
            .unwrap();
        assert_eq!(hex(&got), want);
    }
}

#[test]
fn hkdf_round_trip_labels_remain_distinct() {
    let first = derive_message_key(b"shared secret", "chat", 0xff);
    assert_ne!(first, derive_message_key(b"shared secret", "chat", 0xfe));
    assert_ne!(first, derive_message_key(b"shared secret", "chat\0", 0xff));
    // The label ends with the number, so a longer name cannot stand for it.
    let mut info = b"voicx:message:chat".to_vec();
    info.extend(0xffu64.to_be_bytes());
    let mut want = [0; 32];
    Hkdf::<Sha256>::new(None, b"shared secret")
        .expand(&info, &mut want)
        .unwrap();
    assert_eq!(first, want);
}

#[test]
fn file_chunk_binding() {
    let secret = [0; 32];
    let blob = encrypt_file_chunk(&secret, "file-a", 3, b"payload").unwrap();
    assert_eq!(
        blob.len(),
        b"payload".len() + FILE_CHUNK_CIPHERTEXT_OVERHEAD
    );
    assert_eq!(
        decrypt_file_chunk(&secret, "file-a", 3, &blob).unwrap(),
        b"payload"
    );
    assert_eq!(
        decrypt_file_chunk(&secret, "file-a", 4, &blob),
        Err(Error::Authentication)
    );
    assert_eq!(
        decrypt_file_chunk(&secret, "file-b", 3, &blob),
        Err(Error::Authentication)
    );
    assert_eq!(
        decrypt_file_chunk(&[1; 32], "file-a", 3, &blob),
        Err(Error::Authentication)
    );
    assert_eq!(
        decrypt_file_chunk(&secret, "file-a", 3, &blob[..27]),
        Err(Error::InvalidCiphertext)
    );
    // A fresh nonce for every chunk, from the operating system.
    let again = encrypt_file_chunk(&secret, "file-a", 3, b"payload").unwrap();
    assert_ne!(blob[..12], again[..12], "nonce repeated");
}

/// RFC 7748, section 6.1: Alice's key pair.
#[test]
fn generate_x25519_derives_the_public_key() {
    let private = unhex("77076d0a7318a57d3c16c17251b26645df4c2f87ebc0992ab177fba51db92c2a");
    let pair = generate_x25519_with(|buf| {
        buf.copy_from_slice(&private);
        Ok::<_, ()>(())
    })
    .unwrap();
    assert_eq!(pair.private, private);
    assert_eq!(
        hex(&pair.public),
        "8520f0098930a754748b7ddcb43ef75a0dbf3a0d26381af4eba4a98eaa9b4e6a"
    );
    assert_eq!(
        generate_x25519_with(|_| Err("no random numbers")).err(),
        Some("no random numbers")
    );
    let (a, b) = (generate_x25519().unwrap(), generate_x25519().unwrap());
    assert!(
        a.private != b.private
            && a.public != b.public
            && a.private.len() == 32
            && a.public.len() == 32
    );
}

#[test]
fn signed_pre_key_tamper_rejected() {
    let (identity, signed, one_time) = (
        generate_x25519().unwrap(),
        generate_x25519().unwrap(),
        generate_x25519().unwrap(),
    );
    let mut bundle =
        new_pre_key_bundle(&identity, &signing_key(), 1, &signed, 2, &one_time).unwrap();
    assert!(verify_pre_key_bundle(&bundle), "valid bundle rejected");
    assert_eq!(bundle.one_time_pre_key, one_time.public);
    bundle.signed_pre_key[0] ^= 1;
    assert!(
        !verify_pre_key_bundle(&bundle),
        "tampered signed prekey accepted"
    );
}

/// The known difference from Go: a private key whose public half is not a
/// curve point is refused. Go signs with it; nothing verifies the result.
#[test]
fn signing_key_without_a_curve_point_is_refused() {
    let pair = generate_x25519().unwrap();
    let mut private = signing_key();
    private[32..].copy_from_slice(&[2; 32]);
    assert_eq!(
        new_pre_key_bundle(&pair, &private, 1, &pair, 2, &pair),
        Err(Error::SigningKey)
    );
    assert_eq!(
        sign_key_record("account-alias", &[9; 32], &private),
        Err(KeyRecordError)
    );
}

#[test]
fn signed_dm_identity_binding() {
    let signing = signing_key();
    let public: [u8; 32] = generate_x25519().unwrap().public.try_into().unwrap();
    let encoded = sign_key_record("account-alias", &public, &signing).unwrap();
    let record = parse_key_record(&encoded, "account-alias").unwrap();
    assert_eq!(record.public_key(), public);
    assert_eq!(encode(&record), encoded);
    assert!(
        parse_key_record(&encoded, "other-account").is_err(),
        "cross-account substitution"
    );
    assert!(
        parse_key_record(&STANDARD.encode(public), "account-alias").is_err(),
        "unsigned fallback"
    );
    let mutations: [fn(&mut KeyRecord); 4] = [
        |r| r.unique_id = "other-account".into(),
        |r| r.signing_key[0] ^= 1,
        |r| r.encryption_key[0] ^= 1,
        |r| r.signature[0] ^= 1,
    ];
    for mutate in mutations {
        let mut r = decode_key_record(&encoded).unwrap();
        mutate(&mut r);
        assert!(
            decode_key_record(&encode(&r)).is_err(),
            "tampered record accepted"
        );
    }
    assert!(
        decode_key_record(&encoded.replacen(':', ":\n", 1)).is_err(),
        "noncanonical record accepted"
    );
    assert!(
        sign_key_record("account-alias", &[0; 32], &signing).is_err(),
        "low-order key accepted"
    );
    assert!(
        sign_key_record("account-alias", &public, &signing[..63]).is_err(),
        "short private key accepted"
    );
    // Forged signature with the Ed25519 identity point (order 1).
    let mut small = vec![0; 32];
    small[0] = 1;
    let mut sig = vec![0; 64];
    sig[0] = 1;
    let forged = KeyRecord {
        unique_id: "account-alias".into(),
        signing_key: small.clone(),
        encryption_key: public.to_vec(),
        signature: sig.clone(),
    };
    assert!(
        decode_key_record(&encode(&forged)).is_err(),
        "small-order Ed25519 key record accepted"
    );
    let bundle = |identity_dh: Vec<u8>| PreKeyBundle {
        identity_dh,
        signing_public: small.clone(),
        signed_pre_key: public.to_vec(),
        signature: sig.clone(),
        ..Default::default()
    };
    assert!(
        !verify_pre_key_bundle(&bundle(public.to_vec())),
        "small-order Ed25519 prekey bundle accepted"
    );
    assert!(
        !verify_pre_key_bundle(&bundle(vec![0; 32])),
        "low-order X25519 prekey bundle accepted"
    );
}

/// The client-side derivation must match the server's key-login unique ID:
/// base64 of base64 of the SHA-256 of the public key.
#[test]
fn fingerprint_certifies_uid_matches_key_login() {
    let private = signing_key();
    let uid = STANDARD.encode(STANDARD.encode(Sha256::digest(&private[32..])));
    let encoded = sign_key_record(&uid, &[9; 32], &private).unwrap();
    let record = parse_key_record(&encoded, &uid).unwrap();
    assert_eq!(record.fingerprint(), hex(&Sha256::digest(&private[32..])));
    assert!(
        fingerprint_certifies_uid(&record.fingerprint(), &uid),
        "key-derived uid not recognised"
    );
    assert!(fingerprint_certifies_uid(
        &record.fingerprint().to_uppercase(),
        &uid
    ));
    let forged = sign_key_record(&uid, &[9; 32], &signing_key()).unwrap();
    let forged = parse_key_record(&forged, &uid).unwrap();
    assert!(
        !fingerprint_certifies_uid(&forged.fingerprint(), &uid),
        "another key certifies the uid"
    );
    assert!(
        !fingerprint_certifies_uid("zz", &uid),
        "malformed input certified"
    );
    assert!(!fingerprint_certifies_uid(
        &record.fingerprint(),
        "password-account"
    ));
}

#[test]
fn equal_fingerprint_compares_whole_values() {
    assert!(equal_fingerprint(b"", b"") && equal_fingerprint(b"abc", b"abc"));
    assert!(
        !equal_fingerprint(b"abc", b"abd")
            && !equal_fingerprint(b"abc", b"ab")
            && !equal_fingerprint(b"", b"a")
    );
}
