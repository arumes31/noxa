//! The receiving side against ciphertext the LiveKit worker produced, and the
//! drop rules of `shared/media-e2ee-core.js` and `media-replay.js`.

use std::time::{Duration, Instant};

use noxa_framecrypt::{
    Codec, Decryptor, DropReason, Encryptor, Error, MAX_RECEIVE_EPOCH_AGE, OVERHEAD, ReplayWindow,
};
use serde_json::Value;

fn unhex(v: &Value) -> Vec<u8> {
    let s = v.as_str().unwrap();
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
        .collect()
}

fn vectors(path: &str) -> Vec<Value> {
    let path = format!("{}/{path}", env!("CARGO_MANIFEST_DIR"));
    let file: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    let vectors = file["vectors"].as_array().unwrap().clone();
    assert!(vectors.len() >= 2);
    vectors
}

const GO: &str = "../../../internal/framecrypt/testdata";

/// H.264 vectors may have 3-byte start codes in the clear header.
fn four_byte_codes(b: &[u8]) -> Vec<u8> {
    let nals = noxa_framecrypt::split_annex_b(b);
    nals.iter()
        .flat_map(|n| [&[0, 0, 0, 1][..], n].concat())
        .collect()
}

#[test]
fn decrypts_livekit_frames() {
    for (codec, path) in [
        (Codec::Opus, format!("{GO}/livekit-opus-vectors.json")),
        (Codec::H264, format!("{GO}/livekit-h264-vectors.json")),
        (Codec::Vp8, "tests/testdata/livekit-vp8-vectors.json".into()),
    ] {
        for v in vectors(&path) {
            let kid = v["kid"].as_u64().unwrap() as u8;
            let (now, sealed) = (Instant::now(), unhex(&v["ciphertext"]));
            let mut d = Decryptor::new();
            d.set_key(9, kid, &unhex(&v["key"]), now).unwrap();
            let plain = d.decrypt(codec, &sealed, now).unwrap();
            let want = unhex(&v["plaintext"]);
            if codec == Codec::H264 {
                assert_eq!(four_byte_codes(&plain), four_byte_codes(&want));
            } else {
                assert_eq!(plain, want);
            }
            assert_eq!(d.decrypt(codec, &sealed, now), Err(DropReason::Replay));
            for at in [0, sealed.len() / 2, sealed.len() - 3] {
                let mut bad = sealed.clone();
                bad[at] ^= 2;
                let mut d = Decryptor::new();
                d.set_key(9, kid, &unhex(&v["key"]), now).unwrap();
                assert!(d.decrypt(codec, &bad, now).is_err(), "{codec:?} byte {at}");
                // A rejected frame leaves no mark in the replay window.
                assert!(d.decrypt(codec, &sealed, now).is_ok());
            }
        }
    }
}

#[test]
fn encrypts_vp8_like_livekit() {
    let vectors = vectors("tests/testdata/livekit-vp8-vectors.json");
    let seed = (vectors[0]["seed"].as_u64().unwrap() as u16).to_be_bytes();
    let mut enc = Encryptor::with_random(move |b| b.copy_from_slice(&seed));
    assert_eq!(enc.encrypt_vp8(&[1, 2, 3, 4], 1, 1), Err(Error::NoKey));
    enc.set_key(7, 5, &unhex(&vectors[0]["key"])).unwrap();
    enc.activate(7).unwrap();
    for v in vectors {
        let number = |k: &str| v[k].as_u64().unwrap() as u32;
        let out = enc.encrypt_vp8(&unhex(&v["plaintext"]), number("ssrc"), number("ts"));
        assert_eq!(out.unwrap(), unhex(&v["ciphertext"]));
    }
}

fn pair(epoch: u64, kid: u8, fill: u8, now: Instant) -> (Encryptor, Decryptor) {
    let (mut enc, mut dec) = (Encryptor::new(), Decryptor::new());
    enc.set_key(epoch, kid, &[fill; 32]).unwrap();
    enc.activate(epoch).unwrap();
    dec.set_key(epoch, kid, &[fill; 32], now).unwrap();
    (enc, dec)
}

#[test]
fn drops_what_it_cannot_trust() {
    let now = Instant::now();
    let (mut enc, mut dec) = pair(5, 1, 7, now);
    let opus = [0xf8, 1, 2, 3];
    let sealed = enc.encrypt_opus(&opus, 1, 960).unwrap();
    assert_eq!(sealed.len(), opus.len() + OVERHEAD);
    let mut none = Decryptor::new();
    assert_eq!(
        none.decrypt(Codec::Opus, &sealed, now),
        Err(DropReason::NoKey)
    );
    assert_eq!(dec.decrypt(Codec::Opus, &[], now), Err(DropReason::Empty));
    assert_eq!(
        dec.decrypt(Codec::Opus, &opus, now),
        Err(DropReason::Plaintext)
    );
    assert_eq!(
        dec.decrypt(Codec::Opus, &[9; 60], now),
        Err(DropReason::Plaintext)
    );
    assert_eq!(
        dec.decrypt(Codec::H264, &sealed, now),
        Err(DropReason::Codec)
    );
    let (mut other, _) = pair(5, 1, 8, now);
    let foreign = other.encrypt_opus(&opus, 1, 960).unwrap();
    let verdict = dec.decrypt(Codec::Opus, &foreign, now);
    assert_eq!(verdict, Err(DropReason::Unauthenticated));
    let late = now + MAX_RECEIVE_EPOCH_AGE + Duration::from_millis(1);
    assert_eq!(
        dec.decrypt(Codec::Opus, &sealed, late),
        Err(DropReason::Stale)
    );
    assert_eq!(dec.decrypt(Codec::Opus, &sealed, now).unwrap(), opus);
    dec.retire(5);
    assert_eq!(
        dec.decrypt(Codec::Opus, &sealed, now),
        Err(DropReason::NoKey)
    );
    assert_eq!(dec.set_key(5, 1, &[7; 32], now), Err(Error::RetiredEpoch));
}

#[test]
fn epoch_rules() {
    let now = Instant::now();
    let mut d = Decryptor::new();
    for epoch in [10, 11, 12, 13] {
        d.set_key(epoch, epoch as u8, &[1; 32], now).unwrap();
    }
    assert_eq!(d.set_key(9, 9, &[1; 32], now), Err(Error::OlderEpoch));
    assert_eq!(d.set_key(10, 10, &[2; 32], now), Err(Error::ConflictingKey));
    assert_eq!(
        d.set_key(9, 13, &[1; 32], now),
        Err(Error::NewerEpochHoldsSlot)
    );
    d.set_key(14, 14, &[1; 32], now).unwrap();
    assert_eq!(d.set_key(10, 10, &[1; 32], now), Err(Error::RetiredEpoch));
    d.forget();
    assert!(!d.has_keys());
    assert_eq!(d.set_key(14, 14, &[1; 32], now), Err(Error::RetiredEpoch));
    d.set_key(15, 0, &[1; 32], now).unwrap();
}

fn iv(ssrc: u32, timestamp: u32, counter: u32) -> [u8; 12] {
    let mut out = [0; 12];
    out[..4].copy_from_slice(&ssrc.to_be_bytes());
    out[4..8].copy_from_slice(&timestamp.to_be_bytes());
    out[8..].copy_from_slice(&counter.to_be_bytes());
    out
}

#[test]
fn replay_window_rules() {
    let mut w = ReplayWindow::default();
    let start = u32::MAX - 1000;
    assert_eq!(w.check(&iv(1, start, 1)), Ok(()));
    assert_eq!(w.check(&iv(1, start, 1)), Err(DropReason::Replay));
    assert_eq!(
        w.check(&iv(1, start, 2)),
        Ok(()),
        "same frame time, other counter"
    );
    let next = start.wrapping_add(1_800_000);
    assert_eq!(w.check(&iv(1, next, 3)), Ok(()), "timestamp rollover");
    assert_eq!(w.check(&iv(1, start, 1)), Err(DropReason::Replay));
    assert_eq!(w.check(&iv(1, next + 1, 4)), Ok(()));
    assert_eq!(w.check(&iv(1, start, 1)), Err(DropReason::ReplayOld));
    for ssrc in 2..=8 {
        assert_eq!(w.check(&iv(ssrc, 5, 1)), Ok(()));
    }
    assert_eq!(w.check(&iv(9, 5, 1)), Err(DropReason::ReplayFull));
    let mut w = ReplayWindow::default();
    for counter in 0..8192 {
        assert_eq!(w.check(&iv(1, 5, counter)), Ok(()));
    }
    assert_eq!(w.check(&iv(1, 5, 9000)), Err(DropReason::ReplayFull));
}

#[test]
fn a_jumping_timestamp_neither_fills_the_window_nor_reopens_it() {
    let mut w = ReplayWindow::default();
    for counter in 0..8192 {
        assert_eq!(w.check(&iv(1, 5, counter)), Ok(()));
    }
    // Refused, and therefore without effect.
    let window = 1_800_000;
    assert_eq!(w.check(&iv(1, 5 + window, 1)), Err(DropReason::ReplayFull));
    assert_eq!(w.check(&iv(1, 5, 1)), Err(DropReason::Replay));
    // The next frame time moves the full window on.
    assert_eq!(w.check(&iv(1, 6 + window, 1)), Ok(()));
    assert_eq!(w.check(&iv(1, 5, 1)), Err(DropReason::ReplayOld));

    // Half the timestamp range ahead old frames would look like new ones.
    let mut w = ReplayWindow::default();
    assert_eq!(w.check(&iv(1, window, 1)), Ok(()));
    assert_eq!(w.check(&iv(1, 0, 1)), Ok(()));
    let far = window + i32::MAX as u32;
    assert_eq!(w.check(&iv(1, far, 1)), Err(DropReason::ReplayFull));
    for step in 1..=4 {
        let _ = w.check(&iv(1, window + step * (1 << 29), 1));
    }
    for old in [0, window] {
        assert!(w.check(&iv(1, old, 1)).is_err(), "{old} was replayed");
    }
    assert_eq!(w.check(&iv(1, window + (1 << 30) - 1, 1)), Ok(()));
}
