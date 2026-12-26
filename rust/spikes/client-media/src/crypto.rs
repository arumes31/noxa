//! The app's media frame encryption ("noxa-media-e2ee-v1"), as the pinned
//! LiveKit 2.23.0 FrameCryptor does it (see `internal/framecrypt/framecrypt.go`
//! and `shared/media-e2ee-core.js`): AES-128-GCM, key = HKDF-SHA256(material,
//! salt "LKFrameEncryptionKey", info 128 zero bytes), clear codec header as
//! AAD, trailer `IV(12) | 12 | key index`.

use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes128Gcm, Nonce};
use hkdf::Hkdf;
use sha2::Sha256;

pub const OVERHEAD: usize = 16 + 12 + 2;

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Codec {
    Opus,
    Vp8,
    H264,
}

#[derive(Debug, PartialEq)]
pub enum DecryptError {
    /// No trailer: not an encrypted frame.
    Plaintext,
    /// The codec header could not be found (H264 without a slice).
    Codec,
    /// The key did not authenticate the frame.
    Unauthenticated,
}

pub fn derive(material: &[u8]) -> Aes128Gcm {
    let mut key = [0u8; 16];
    Hkdf::<Sha256>::new(Some(b"LKFrameEncryptionKey"), material).expand(&[0u8; 128], &mut key).expect("hkdf length");
    Aes128Gcm::new_from_slice(&key).expect("key length")
}

/// The successor keys of one epoch ("ratchet", `shared/media-keys.js`).
pub fn ratchet(material: &[u8], slot: &str) -> [u8; 32] {
    let mut out = [0u8; 32];
    Hkdf::<Sha256>::new(Some(&[0u8; 32]), material)
        .expand(format!("noxa-media-ratchet-v1|{slot}").as_bytes(), &mut out)
        .expect("hkdf length");
    out
}

/// Number of leading bytes that stay clear, or None when the frame has no
/// place for them.
fn clear_bytes(codec: Codec, frame: &[u8]) -> Option<usize> {
    match codec {
        Codec::Opus => Some(1),
        // LiveKit: 10 bytes of a keyframe, 3 of a delta frame. Bit 0 of the
        // first byte is 0 on a keyframe.
        Codec::Vp8 => Some(if frame.first()? & 1 == 0 { 10 } else { 3 }),
        Codec::H264 => {
            // Through the first slice NAL header plus one byte.
            let mut i = 0;
            while i + 3 < frame.len() {
                if frame[i] == 0 && frame[i + 1] == 0 && frame[i + 2] == 1 {
                    let kind = frame[i + 3] & 0x1f;
                    if kind == 1 || kind == 5 {
                        return (i + 5 <= frame.len()).then_some(i + 5);
                    }
                    i += 3;
                } else {
                    i += 1;
                }
            }
            None
        }
    }
}

/// The trailer's key index and IV of an encrypted frame.
pub fn trailer(codec: Codec, frame: &[u8]) -> Result<(u8, [u8; 12]), DecryptError> {
    let clear = clear_bytes(codec, frame).ok_or(DecryptError::Codec)?;
    if frame.len() < clear {
        return Err(DecryptError::Plaintext);
    }
    let tail = &frame[clear..];
    let n = tail.len();
    // The last 14 bytes are never RBSP-escaped in a way that moves them:
    // read them from the unescaped tail to be exact.
    let tail = if codec == Codec::H264 { unescape(tail) } else { tail.to_vec() };
    let n2 = tail.len();
    if n < OVERHEAD || n2 < OVERHEAD || tail[n2 - 2] != 12 || tail[n2 - 1] >= 16 {
        return Err(DecryptError::Plaintext);
    }
    Ok((tail[n2 - 1], tail[n2 - 14..n2 - 2].try_into().unwrap()))
}

pub fn decrypt(codec: Codec, key: &Aes128Gcm, frame: &[u8]) -> Result<Vec<u8>, DecryptError> {
    let clear = clear_bytes(codec, frame).ok_or(DecryptError::Codec)?;
    if frame.len() < clear + OVERHEAD {
        return Err(DecryptError::Plaintext);
    }
    let (header, tail) = frame.split_at(clear);
    let tail = if codec == Codec::H264 { unescape(tail) } else { tail.to_vec() };
    let n = tail.len();
    if n < OVERHEAD || tail[n - 2] != 12 {
        return Err(DecryptError::Plaintext);
    }
    let plain = key
        .decrypt(Nonce::from_slice(&tail[n - 14..n - 2]), Payload { msg: &tail[..n - 14], aad: header })
        .map_err(|_| DecryptError::Unauthenticated)?;
    let mut out = header.to_vec();
    out.extend_from_slice(&plain);
    Ok(out)
}

/// Encrypts one Opus packet. `count` is the sender's per-SSRC frame counter.
pub fn encrypt_opus(key: &Aes128Gcm, kid: u8, packet: &[u8], ssrc: u32, timestamp: u32, count: u64) -> Vec<u8> {
    let mut iv = [0u8; 12];
    iv[0..4].copy_from_slice(&ssrc.to_be_bytes());
    iv[4..8].copy_from_slice(&timestamp.to_be_bytes());
    iv[8..12].copy_from_slice(&timestamp.wrapping_sub((count % 0xffff) as u32).to_be_bytes());
    let sealed = key.encrypt(Nonce::from_slice(&iv), Payload { msg: &packet[1..], aad: &packet[..1] }).expect("aes-gcm");
    let mut out = Vec::with_capacity(packet.len() + OVERHEAD);
    out.push(packet[0]);
    out.extend_from_slice(&sealed);
    out.extend_from_slice(&iv);
    out.extend_from_slice(&[12, kid]);
    out
}

/// Removes the emulation prevention bytes LiveKit adds to the encrypted tail.
fn unescape(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    for (i, &b) in bytes.iter().enumerate() {
        if i >= 2 && b == 3 && bytes[i - 1] == 0 && bytes[i - 2] == 0 && i + 1 < bytes.len() && bytes[i + 1] <= 3 {
            continue;
        }
        out.push(b);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    fn unhex(s: &str) -> Vec<u8> {
        (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap()).collect()
    }

    /// The vectors the Go port is checked with, made by the LiveKit worker.
    fn vectors(name: &str) -> Vec<Value> {
        let root = std::env::var("NOXA_REPO").unwrap_or_else(|_| format!("{}/../../..", env!("CARGO_MANIFEST_DIR")));
        let raw = std::fs::read_to_string(format!("{root}/internal/framecrypt/testdata/{name}")).expect("vector file");
        serde_json::from_str::<Value>(&raw).unwrap()["vectors"].as_array().unwrap().clone()
    }

    #[test]
    fn opus_vectors_both_ways() {
        let all = vectors("livekit-opus-vectors.json");
        assert!(all.len() >= 4);
        for v in all {
            let key = derive(&unhex(v["key"].as_str().unwrap()));
            let (plain, cipher) = (unhex(v["plaintext"].as_str().unwrap()), unhex(v["ciphertext"].as_str().unwrap()));
            let (kid, ssrc, ts) = (v["kid"].as_u64().unwrap() as u8, v["ssrc"].as_u64().unwrap() as u32, v["ts"].as_u64().unwrap() as u32);
            let count = v["seed"].as_u64().unwrap() + v["index"].as_u64().unwrap();
            assert_eq!(encrypt_opus(&key, kid, &plain, ssrc, ts, count), cipher);
            assert_eq!(trailer(Codec::Opus, &cipher).unwrap().0, kid);
            assert_eq!(decrypt(Codec::Opus, &key, &cipher).unwrap(), plain);
            let mut bad = cipher.clone();
            bad[3] ^= 1;
            assert_eq!(decrypt(Codec::Opus, &key, &bad), Err(DecryptError::Unauthenticated));
        }
    }

    #[test]
    fn h264_vectors_decrypt() {
        let all = vectors("livekit-h264-vectors.json");
        assert!(all.len() >= 8);
        for v in all {
            let key = derive(&unhex(v["key"].as_str().unwrap()));
            let (plain, cipher) = (unhex(v["plaintext"].as_str().unwrap()), unhex(v["ciphertext"].as_str().unwrap()));
            let out = decrypt(Codec::H264, &key, &cipher).unwrap();
            // The clear header is normalised to 4-byte start codes by the
            // sender; the slice data must be the original.
            let slice = |f: &[u8]| f[clear_bytes(Codec::H264, f).unwrap()..].to_vec();
            assert_eq!(slice(&out), slice(&plain));
        }
    }
}
