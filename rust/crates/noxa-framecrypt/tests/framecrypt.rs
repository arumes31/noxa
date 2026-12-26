//! The tests of `internal/framecrypt/framecrypt_test.go`, on the public API.
//! The LiveKit vectors are read from the Go package's `testdata`.

use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes128Gcm, Nonce};
use hkdf::Hkdf;
use noxa_framecrypt::{Encryptor, Error, canonical_h264, split_annex_b};
use serde_json::Value;
use sha2::Sha256;

struct Vector {
    key: Vec<u8>,
    kid: u8,
    ssrc: u32,
    ts: u32,
    seed: u16,
    index: u64,
    plaintext: Vec<u8>,
    ciphertext: Vec<u8>,
}

fn unhex(s: &str) -> Vec<u8> {
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
        .collect()
}

fn vectors(name: &str, at_least: usize) -> Vec<Vector> {
    let path = format!(
        "{}/../../../internal/framecrypt/testdata/{name}",
        env!("CARGO_MANIFEST_DIR")
    );
    let file: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    let vectors = file["vectors"].as_array().unwrap();
    assert!(vectors.len() >= at_least, "only {} vectors", vectors.len());
    let number = |v: &Value, field: &str| v[field].as_u64().unwrap();
    let bytes = |v: &Value, field: &str| unhex(v[field].as_str().unwrap());
    vectors
        .iter()
        .map(|v| Vector {
            key: bytes(v, "key"),
            kid: number(v, "kid") as u8,
            ssrc: number(v, "ssrc") as u32,
            ts: number(v, "ts") as u32,
            seed: number(v, "seed") as u16,
            index: number(v, "index"),
            plaintext: bytes(v, "plaintext"),
            ciphertext: bytes(v, "ciphertext"),
        })
        .collect()
}

/// A new LiveKit cryptor: a fresh send count that starts at `seed`.
fn cryptor(v: &Vector) -> Encryptor {
    let seed = v.seed.to_be_bytes();
    let mut enc = Encryptor::with_random(move |buf| buf.copy_from_slice(&seed));
    enc.set_key(1, v.kid, &v.key).unwrap();
    enc.activate(1).unwrap();
    enc
}

/// The clear header of an H.264 frame with 4-byte start codes: through the
/// second byte of the first slice NAL.
fn clear_bytes(frame: &[u8]) -> usize {
    let slice = |w: &[u8]| w[..4] == [0, 0, 0, 1] && matches!(w[4] & 0x1f, 1 | 5);
    frame.windows(5).position(slice).unwrap() + 6
}

/// Mirrors the receiving LiveKit worker, for round-trip checks. Returns the
/// clear header and the decrypted tail.
fn decrypt_h264(material: &[u8], frame: &[u8]) -> (Vec<u8>, Vec<u8>) {
    let (header, rest) = frame.split_at(clear_bytes(frame));
    let mut tail = Vec::new();
    for (i, &b) in rest.iter().enumerate() {
        let escape = i >= 2 && b == 3 && rest[i - 1] == 0 && rest[i - 2] == 0;
        if !(escape && i + 1 < rest.len() && rest[i + 1] <= 3) {
            tail.push(b);
        }
    }
    assert!(
        tail.len() >= 30 && tail[tail.len() - 2] == 12,
        "missing trailer"
    );
    let (sealed, trailer) = tail.split_at(tail.len() - 14);
    let iv: [u8; 12] = trailer[..12].try_into().unwrap();
    let mut key = [0; 16];
    Hkdf::<Sha256>::new(Some(b"LKFrameEncryptionKey"), material)
        .expand(&[0; 128], &mut key)
        .unwrap();
    let plain = Aes128Gcm::new(&key.into())
        .decrypt(
            &Nonce::from(iv),
            Payload {
                msg: sealed,
                aad: header,
            },
        )
        .unwrap();
    (header.to_vec(), plain)
}

#[test]
fn livekit_vectors() {
    let mut escaped = false;
    let mut enc = Encryptor::new();
    for (i, v) in vectors("livekit-h264-vectors.json", 8).iter().enumerate() {
        if v.index == 0 {
            enc = cryptor(v);
        }
        let got = enc.encrypt_h264(&v.plaintext, v.ssrc, v.ts).unwrap();
        assert_eq!(got, v.ciphertext, "vector {i} differs from LiveKit");
        // Round trip: the header comes back normalized (the 3-byte start
        // codes of the plaintext grown to 4), the slice tail original.
        let (header, plain) = decrypt_h264(&v.key, &got);
        assert!(
            v.plaintext.ends_with(&plain),
            "vector {i}: round trip mismatch"
        );
        let nals = |b: &[u8]| {
            split_annex_b(b)
                .iter()
                .map(|n| n.to_vec())
                .collect::<Vec<_>>()
        };
        let clear = v.plaintext.len() - plain.len();
        assert_eq!(
            nals(&header),
            nals(&v.plaintext[..clear]),
            "vector {i}: header mismatch"
        );
        let count = |pattern: &[u8]| {
            v.plaintext
                .windows(pattern.len())
                .filter(|w| *w == pattern)
                .count()
        };
        if count(&[0, 0, 1]) == count(&[0, 0, 0, 1]) && got.len() > v.plaintext.len() + 30 {
            escaped = true;
        }
    }
    assert!(escaped, "no vector exercises emulation prevention");
}

#[test]
fn encryptor_fails_closed() {
    let mut enc = Encryptor::new();
    let frame = [0, 0, 0, 1, 0x41, 0x9a, 1, 2, 3];
    assert_eq!(enc.encrypt_h264(&frame, 1, 1), Err(Error::NoKey));
    enc.set_key(5, 1, &[7; 32]).unwrap();
    assert_eq!(
        enc.encrypt_h264(&frame, 1, 1),
        Err(Error::NoKey),
        "installed but inactive key encrypted"
    );
    enc.activate(5).unwrap();
    enc.encrypt_h264(&frame, 1, 1).unwrap();
    assert!(
        enc.encrypt_h264(&[0, 0, 0, 1, 0x67, 1, 2, 3], 1, 2)
            .is_err(),
        "frame without slice encrypted"
    );
    enc.retire_one(5);
    assert_eq!(
        enc.encrypt_h264(&frame, 1, 3),
        Err(Error::NoKey),
        "retired active key still encrypts"
    );
}

#[test]
fn encryptor_epoch_rules() {
    let mut enc = Encryptor::new();
    let k = |b: u8| [b; 32];
    assert!(enc.set_key(0, 0, &k(1)).is_err());
    assert!(enc.set_key(1, 16, &k(1)).is_err());
    assert!(enc.set_key(1, 0, &k(1)[..31]).is_err());
    assert!(enc.activate(9).is_err());
    enc.set_key(10, 2, &k(1)).unwrap();
    assert!(
        enc.set_key(10, 2, &k(1)).is_ok(),
        "idempotent re-set refused"
    );
    assert!(
        enc.set_key(10, 2, &k(2)).is_err() && enc.set_key(10, 3, &k(1)).is_err(),
        "conflicting re-set accepted"
    );
    assert!(
        enc.set_key(9, 2, &k(3)).is_err(),
        "older epoch took a newer epoch's key slot"
    );
    enc.activate(10).unwrap();
    enc.set_key(11, 2, &k(4)).unwrap(); // Same slot: epoch 10 retires.
    assert_eq!(enc.active(), None, "evicted epoch still active");
    assert!(
        enc.set_key(10, 5, &k(1)).is_err(),
        "retired epoch reinstalled"
    );
    for e in 12..=15 {
        enc.set_key(e, (e % 16) as u8, &k(e as u8)).unwrap();
    }
    // Four live epochs: the oldest was dropped, the others are still there.
    assert_eq!(
        enc.activate(11),
        Err(Error::UnknownEpoch),
        "oldest not dropped"
    );
    for e in 12..=15 {
        assert!(
            enc.set_key(e, (e % 16) as u8, &k(e as u8)).is_ok(),
            "epoch {e} dropped"
        );
    }
    enc.activate(14).unwrap();
    assert!(enc.activate(13).is_err(), "activated an older epoch");
    enc.retire(14);
    assert_eq!(enc.active(), None, "retire left the active epoch");
    assert!(
        enc.activate(13).is_err() && enc.activate(15).is_ok(),
        "retire left epochs"
    );
    enc.forget();
    assert_eq!(enc.active(), None);
    assert!(
        enc.set_key(15, 0, &k(9)).is_err(),
        "forget allowed a retired epoch back"
    );
}

#[test]
fn canonical_h264_cases() {
    let sps: &[u8] = &[0x67, 0x42, 0xc0, 0x1f, 0x0f];
    let pps: &[u8] = &[0x68, 0x87, 0xcb];
    let idr: &[u8] = &[0x65, 0x88, 0x84, 1];
    let p: &[u8] = &[0x41, 0x9a, 2];
    let (sc3, sc4): (&[u8], &[u8]) = (&[0, 0, 1], &[0, 0, 0, 1]);
    let want = [sc4, sps, sc4, pps, sc4, idr].concat();

    // AUD, SEI, prefix and filler dropped; 3-byte codes and SPS trailing zeros normalized.
    let input = [
        sc3,
        &[0x09, 0xf0],
        sc3,
        &[0x06, 5, 1, 0x80],
        sc4,
        sps,
        &[0, 0],
        sc3,
        pps,
        sc3,
        &[0x6e, 0xc0, 0x80, 0x0f, 0x07],
        sc3,
        idr,
        sc3,
        &[0x0c, 0xff, 0xff],
    ]
    .concat();
    assert_eq!(canonical_h264(&input, &[], &[]), Ok((want.clone(), true)));
    // Missing SPS/PPS inserted from the sequence header.
    assert_eq!(
        canonical_h264(&[sc4, idr].concat(), sps, pps),
        Ok((want, true))
    );
    // Delta frames carry only the slice.
    assert_eq!(
        canonical_h264(&[sc4, sps, sc4, pps, sc3, p].concat(), sps, pps),
        Ok(([sc4, p].concat(), false))
    );
    for (name, bad) in [
        ("no slice", [sc4, sps, sc4, pps].concat()),
        ("two slices", [sc4, p, sc4, p].concat()),
        ("partition", [sc4, &[0x42, 1]].concat()),
        ("leading data", [&[1], sc4, p].concat()),
        ("not annex-b", p.to_vec()),
        ("forbidden bit", [sc4, &[0xc1, 1]].concat()),
        ("two sps", [sc4, sps, sc4, sps, sc4, pps, sc4, idr].concat()),
    ] {
        assert!(canonical_h264(&bad, sps, pps).is_err(), "{name} accepted");
    }
    assert_eq!(
        canonical_h264(&[sc4, idr].concat(), &[], &[]),
        Err(Error::KeyframeWithoutParameterSets)
    );
}

/// Opus packets encrypt byte-identically to the pinned LiveKit worker's
/// audio path (1 clear TOC byte, no escaping).
#[test]
fn livekit_opus_vectors() {
    let mut enc = Encryptor::new();
    for (i, v) in vectors("livekit-opus-vectors.json", 5).iter().enumerate() {
        if v.index == 0 {
            enc = cryptor(v);
        }
        let got = enc.encrypt_opus(&v.plaintext, v.ssrc, v.ts).unwrap();
        assert_eq!(got, v.ciphertext, "vector {i} differs from LiveKit");
        assert_eq!(got.len(), v.plaintext.len() + 30, "vector {i}");
    }
    assert_eq!(
        Encryptor::new().encrypt_opus(&[0xfc, 1], 1, 1),
        Err(Error::NoKey)
    );
    assert_eq!(enc.encrypt_opus(&[], 1, 1), Err(Error::EmptyOpus));
}

/// The first send count of an SSRC comes from the operating system and is
/// below 0xffff, so the last four IV bytes are the timestamp minus it.
#[test]
fn random_send_count_is_in_range() {
    let mut enc = Encryptor::new();
    enc.set_key(1, 0, &[1; 32]).unwrap();
    enc.activate(1).unwrap();
    for ssrc in 0..64 {
        let out = enc.encrypt_opus(&[0xfc, 1], ssrc, 0x1_0000).unwrap();
        let iv = &out[out.len() - 14..out.len() - 2];
        let low = u32::from_be_bytes(iv[8..].try_into().unwrap());
        assert!(
            (2..=0x1_0000).contains(&low),
            "count out of range: {low:#x}"
        );
    }
}
