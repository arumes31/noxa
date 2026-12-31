//! Receiving side: authenticated decryption with replay protection, the rules
//! of `shared/media-e2ee-core.js`, `media-frame-envelope.js` and
//! `media-replay.js`. Every rejection drops the frame; nothing falls back to
//! clear text.

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::time::{Duration, Instant};

use aes_gcm::aead::{Aead, Payload};
use aes_gcm::{Aes128Gcm, Nonce};
use sha2::{Digest, Sha256};

use crate::{
    Codec, Error, IV_LENGTH, KEYRING, MAX_EPOCHS, derive, normalize_annex_b_start_codes,
    vp8_clear_bytes,
};

/// GCM tag, IV, IV length and key index.
pub const OVERHEAD: usize = 16 + IV_LENGTH + 2;
/// Two five-minute renewals plus grace; longer would weaken the replay window.
pub const MAX_RECEIVE_EPOCH_AGE: Duration = Duration::from_secs(12 * 60);
const MAX_FRAME: usize = 16 * 1024 * 1024;
const MAX_HEADER: usize = 64 * 1024;
const MAX_HEADER_NALS: usize = 128;

/// Why a received frame was dropped (the worker's drop reasons).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DropReason {
    /// The receiver is not bound to a publication.
    Unbound,
    Empty,
    /// No encryption trailer: a clear frame is never accepted.
    Plaintext,
    /// The frame names a key that is not live.
    NoKey,
    /// The frame does not parse as the codec it claims.
    Codec,
    /// The key is older than [`MAX_RECEIVE_EPOCH_AGE`].
    Stale,
    /// The authentication tag is wrong.
    Unauthenticated,
    Replay,
    ReplayOld,
    ReplayFull,
}

impl DropReason {
    /// The name the web client reports.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unbound => "unbound",
            Self::Empty => "empty",
            Self::Plaintext => "plaintext",
            Self::NoKey => "nokey",
            Self::Codec => "codec",
            Self::Stale => "stale",
            Self::Unauthenticated => "unauthenticated",
            Self::Replay => "replay",
            Self::ReplayOld => "replay-old",
            Self::ReplayFull => "replay-full",
        }
    }
}

impl fmt::Display for DropReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::error::Error for DropReason {}

struct Source {
    first: u32,
    newest: u32,
    frames: HashMap<(u32, u32), ()>,
}

/// Remembers accepted IVs per SSRC within a bounded timestamp window.
/// Eviction never admits old ciphertext: whatever leaves the window is older
/// than it. Use one window per key, and only after authentication.
#[derive(Default)]
pub struct ReplayWindow {
    sources: HashMap<u32, Source>,
}

impl ReplayWindow {
    const MAX_SOURCES: usize = 8;
    const MAX_FRAMES: usize = 8192;
    const TIMESTAMPS: i32 = 1_800_000;
    /// How far one source may move under one key. Beyond half the range an old
    /// timestamp looks new again; a key's lifetime needs a small part of it.
    const MAX_TRAVEL: u32 = 1 << 30;

    /// Accepts and remembers the IV of an authenticated frame.
    pub fn check(&mut self, iv: &[u8; IV_LENGTH]) -> Result<(), DropReason> {
        let word = |at: usize| u32::from_be_bytes([iv[at], iv[at + 1], iv[at + 2], iv[at + 3]]);
        let (ssrc, timestamp, counter) = (word(0), word(4), word(8));
        if !self.sources.contains_key(&ssrc) && self.sources.len() >= Self::MAX_SOURCES {
            return Err(DropReason::ReplayFull);
        }
        let source = self.sources.entry(ssrc).or_insert_with(|| Source {
            first: timestamp,
            newest: timestamp,
            frames: HashMap::new(),
        });
        // Signed modular subtraction handles one rollover of the timestamp.
        let distance = timestamp.wrapping_sub(source.newest).cast_signed();
        if source.frames.contains_key(&(timestamp, counter)) {
            return Err(DropReason::Replay);
        }
        if distance < -Self::TIMESTAMPS {
            return Err(DropReason::ReplayOld);
        }
        let newest = if distance > 0 {
            timestamp
        } else {
            source.newest
        };
        if newest.wrapping_sub(source.first) > Self::MAX_TRAVEL {
            return Err(DropReason::ReplayFull);
        }
        let stays = |seen: u32| newest.wrapping_sub(seen) <= Self::TIMESTAMPS.unsigned_abs();
        // A rejected frame must not move the window.
        if source.frames.len() >= Self::MAX_FRAMES
            && source.frames.keys().all(|&(seen, _)| stays(seen))
        {
            return Err(DropReason::ReplayFull);
        }
        if distance > 0 {
            source.newest = newest;
            source.frames.retain(|&(seen, _), ()| stays(seen));
        }
        source.frames.insert((timestamp, counter), ());
        Ok(())
    }
}

struct ReceiveEpoch {
    kid: u8,
    aead: Aes128Gcm,
    fingerprint: [u8; 32],
    installed: Instant,
    replay: ReplayWindow,
}

/// The receive keys of one publication (pid "client|slot"). Retired epochs
/// never return, also not after [`Decryptor::forget`].
#[derive(Default)]
pub struct Decryptor {
    epochs: BTreeMap<u64, ReceiveEpoch>,
    retired: u64,
}

impl Decryptor {
    pub fn new() -> Self {
        Self::default()
    }

    /// Installs one epoch's 32-byte key material in key slot `kid`.
    pub fn set_key(
        &mut self,
        epoch: u64,
        kid: u8,
        material: &[u8],
        now: Instant,
    ) -> Result<(), Error> {
        if material.len() != 32 || kid >= KEYRING || epoch == 0 || epoch > i64::MAX as u64 {
            return Err(Error::InvalidKey);
        }
        if epoch <= self.retired {
            return Err(Error::RetiredEpoch);
        }
        let fingerprint: [u8; 32] = Sha256::digest(material).into();
        if let Some(old) = self.epochs.get(&epoch) {
            let same = old.fingerprint == fingerprint && old.kid == kid;
            return if same {
                Ok(())
            } else {
                Err(Error::ConflictingKey)
            };
        }
        if let Some((&other, _)) = self.epochs.iter().find(|(_, e)| e.kid == kid) {
            if other > epoch {
                return Err(Error::NewerEpochHoldsSlot);
            }
            self.retire_one(other);
        }
        if self.epochs.len() >= MAX_EPOCHS {
            let oldest = *self.epochs.keys().next().expect("not empty");
            if epoch < oldest {
                return Err(Error::OlderEpoch);
            }
            self.retire_one(oldest);
        }
        self.epochs.insert(
            epoch,
            ReceiveEpoch {
                kid,
                aead: derive(material),
                fingerprint,
                installed: now,
                replay: ReplayWindow::default(),
            },
        );
        Ok(())
    }

    /// Removes every epoch up to and including `through`.
    pub fn retire(&mut self, through: u64) {
        self.epochs.retain(|&epoch, _| epoch > through);
        self.retired = self.retired.max(through);
    }

    /// Removes exactly one epoch.
    pub fn retire_one(&mut self, epoch: u64) {
        if self.epochs.remove(&epoch).is_some() {
            self.retired = self.retired.max(epoch);
        }
    }

    /// Removes all epochs.
    pub fn forget(&mut self) {
        if let Some((&newest, _)) = self.epochs.last_key_value() {
            self.retire(newest);
        }
    }

    pub fn has_keys(&self) -> bool {
        !self.epochs.is_empty()
    }

    /// Decrypts one encoded frame. The result is exactly what the sender
    /// encrypted, with 4-byte start codes in the clear H.264 header.
    pub fn decrypt(
        &mut self,
        codec: Codec,
        frame: &[u8],
        now: Instant,
    ) -> Result<Vec<u8>, DropReason> {
        if frame.is_empty() {
            return Err(DropReason::Empty);
        }
        if frame.len() > MAX_FRAME {
            return Err(DropReason::Codec);
        }
        let (mut out, tail) = match codec {
            Codec::Opus => (frame[..1].to_vec(), frame[1..].to_vec()),
            Codec::Vp8 => {
                let (clear, tail) = frame.split_at(vp8_clear_bytes(frame));
                (clear.to_vec(), tail.to_vec())
            }
            Codec::H264 => {
                let length = h264_clear_header(frame).ok_or(DropReason::Codec)?;
                let (clear, tail) = frame.split_at(length);
                (normalize_annex_b_start_codes(clear), unescape(tail))
            }
        };
        let sealed = tail
            .len()
            .checked_sub(IV_LENGTH + 2)
            .filter(|&n| n >= 16 && tail[tail.len() - 2] == IV_LENGTH as u8)
            .ok_or(DropReason::Plaintext)?;
        let kid = tail[tail.len() - 1];
        let epoch = self
            .epochs
            .values_mut()
            .find(|e| e.kid == kid)
            .ok_or(DropReason::NoKey)?;
        if now.saturating_duration_since(epoch.installed) > MAX_RECEIVE_EPOCH_AGE {
            return Err(DropReason::Stale);
        }
        let iv: [u8; IV_LENGTH] = tail[sealed..sealed + IV_LENGTH]
            .try_into()
            .expect("the length is fixed");
        let plain = epoch
            .aead
            .decrypt(
                &Nonce::from(iv),
                Payload {
                    msg: &tail[..sealed],
                    aad: &out,
                },
            )
            .map_err(|_| DropReason::Unauthenticated)?;
        epoch.replay.check(&iv)?;
        out.extend(plain);
        Ok(out)
    }
}

fn start_code(b: &[u8]) -> usize {
    match b {
        [0, 0, 1, ..] => 3,
        [0, 0, 0, 1, ..] => 4,
        _ => 0,
    }
}

/// Media Foundation emits temporal SVC prefixes; spatial and MVC extensions
/// are not admitted.
fn temporal_prefix(nal: &[u8]) -> bool {
    (5..=16).contains(&nal.len())
        && nal[1] & 0x80 != 0
        && nal[2] == 0x80
        && nal[3] & 0x10 == 0
        && nal[3] & 3 == 3
        && nal[3] >> 5 <= 2
}

/// The length of the clear header, through the byte after the header of the
/// first slice NAL.
fn h264_clear_header(bytes: &[u8]) -> Option<usize> {
    let (mut offset, mut prefix) = (0, None::<u8>);
    for _ in 0..MAX_HEADER_NALS {
        if offset >= bytes.len() || offset > MAX_HEADER {
            return None;
        }
        let code = start_code(&bytes[offset..]);
        let nal = offset + code;
        if code == 0 || nal + 1 >= bytes.len() || bytes[nal] & 0x80 != 0 {
            return None;
        }
        let kind = bytes[nal] & 31;
        if matches!(kind, 1 | 5) {
            let matches = prefix.is_none_or(|flags| (flags & 0x40 != 0) == (kind == 5));
            return matches.then_some(nal + 2);
        }
        if !matches!(kind, 6 | 7 | 8 | 9 | 12 | 14) {
            return None;
        }
        let end = (nal + 1..bytes.len())
            .find(|&at| start_code(&bytes[at..]) != 0)
            .unwrap_or(bytes.len());
        if end > MAX_HEADER {
            return None;
        }
        if kind == 14 {
            if prefix.is_some() || !temporal_prefix(&bytes[nal..end]) {
                return None;
            }
            prefix = Some(bytes[nal + 1]);
        }
        offset = end;
    }
    None
}

/// Removes the emulation prevention LiveKit puts into the encrypted tail.
fn unescape(tail: &[u8]) -> Vec<u8> {
    let escape = |i: usize| {
        i >= 2
            && tail[i] == 3
            && tail[i - 1] == 0
            && tail[i - 2] == 0
            && tail.get(i + 1).is_some_and(|&next| next <= 3)
    };
    (0..tail.len())
        .filter(|&i| !escape(i))
        .map(|i| tail[i])
        .collect()
}
