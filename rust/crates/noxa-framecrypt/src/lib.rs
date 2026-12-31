//! Encrypts H.264 frames and Opus packets for encrypted channel media
//! ("noxa-media-e2ee-v1") byte-identically to the pinned LiveKit 2.23.0
//! FrameCryptor used by the webview (`shared/media-e2ee-core.js`):
//! AES-128-GCM keyed by HKDF-SHA256(salt "LKFrameEncryptionKey", 128 zero info
//! bytes), clear header through the first slice header byte (start codes
//! normalized to 4 bytes, authenticated as AAD), IV = SSRC | RTP timestamp |
//! timestamp - send count, trailer IV(12) | 12 | key index, and an RBSP-escaped
//! encrypted tail. Port of `internal/framecrypt`; the error texts match Go.

mod annexb;
mod decrypt;

use std::collections::{BTreeMap, HashMap};
use std::fmt;

use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes128Gcm, Nonce};
use hkdf::Hkdf;
use sha2::{Digest, Sha256};

pub use annexb::{canonical_h264, split_annex_b};
pub use decrypt::{Decryptor, DropReason, MAX_RECEIVE_EPOCH_AGE, OVERHEAD, ReplayWindow};

const IV_LENGTH: usize = 12;
const KEYRING: u8 = 16;
pub const MAX_EPOCHS: usize = 4;
const RATCHET_SALT: &[u8] = b"LKFrameEncryptionKey";

/// The codecs admitted in encrypted channels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Codec {
    Opus,
    Vp8,
    H264,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    /// No key is active: the frame must be dropped, never sent.
    NoKey,
    InvalidKey,
    RetiredEpoch,
    ConflictingKey,
    NewerEpochHoldsSlot,
    UnknownEpoch,
    OlderEpoch,
    EmptyOpus,
    EmptyVp8,
    LeadingData,
    NoSliceNal,
    NotAnnexB,
    ForbiddenZeroBit,
    MultipleSlices,
    DuplicateSps,
    DuplicatePps,
    UnsupportedNal,
    NoSlice,
    KeyframeWithoutParameterSets,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("framecrypt: ")?;
        f.write_str(match self {
            Self::NoKey => "no active media key",
            Self::InvalidKey => "invalid media key",
            Self::RetiredEpoch => "retired media epoch",
            Self::ConflictingKey => "conflicting media key for epoch",
            Self::NewerEpochHoldsSlot => "a newer media epoch holds this key slot",
            Self::UnknownEpoch => "unknown media epoch",
            Self::OlderEpoch => "media epoch is older than the active one",
            Self::EmptyOpus => "empty Opus packet",
            Self::EmptyVp8 => "empty VP8 frame",
            Self::LeadingData => "byte stream contains leading data",
            Self::NoSliceNal => "no H.264 slice NAL",
            Self::NotAnnexB => "not an Annex-B access unit",
            Self::ForbiddenZeroBit => "forbidden_zero_bit set",
            Self::MultipleSlices => "more than one slice in access unit",
            Self::DuplicateSps => "duplicate SPS",
            Self::DuplicatePps => "duplicate PPS",
            Self::UnsupportedNal => "unsupported H.264 NAL type",
            Self::NoSlice => "access unit has no slice",
            Self::KeyframeWithoutParameterSets => "keyframe without SPS/PPS",
        })
    }
}

impl std::error::Error for Error {}

/// Fills a buffer with random bytes.
type Random = Box<dyn FnMut(&mut [u8]) + Send>;

struct EpochKey {
    kid: u8,
    aead: Aes128Gcm,
    fingerprint: [u8; 32],
}

/// Holds one publication's key epochs (pid "self|screen").
pub struct Encryptor {
    epochs: BTreeMap<u64, EpochKey>,
    active: u64,
    retired: u64,
    send_counts: HashMap<u32, u64>,
    random: Random,
}

// No `Default`: Go's zero `Encryptor{}` has no maps and fails on first use.
#[allow(clippy::new_without_default)]
impl Encryptor {
    /// Returns an Encryptor without keys.
    pub fn new() -> Self {
        Self::seeded_by(|buf| getrandom::fill(buf).expect("operating system random numbers"))
    }

    /// Like [`Encryptor::new`], with `random` filling the bytes the first
    /// send count of every SSRC is drawn from. For the comparison with Go
    /// and for tests only; Go has no such function. A source that never
    /// yields a number below 0xffff never returns, as with Go's `rand.Int`.
    #[cfg(feature = "deterministic-for-parity")]
    pub fn with_random(random: impl FnMut(&mut [u8]) + Send + 'static) -> Self {
        Self::seeded_by(random)
    }

    fn seeded_by(random: impl FnMut(&mut [u8]) + Send + 'static) -> Self {
        Self {
            epochs: BTreeMap::new(),
            active: 0,
            retired: 0,
            send_counts: HashMap::new(),
            random: Box::new(random),
        }
    }

    /// Mirrors LiveKit's `Math.floor(Math.random() * 0xffff)`, drawn the way
    /// Go's `rand.Int` does: two bytes, big-endian, again while not below.
    fn seed(&mut self) -> u64 {
        loop {
            let mut bytes = [0; 2];
            (self.random)(&mut bytes);
            let n = u16::from_be_bytes(bytes);
            if n < 0xffff {
                return n.into();
            }
        }
    }

    /// Installs one epoch's 32-byte key material in key slot `kid`.
    pub fn set_key(&mut self, epoch: u64, kid: u8, material: &[u8]) -> Result<(), Error> {
        if material.len() != 32 || kid >= KEYRING || epoch == 0 || epoch > i64::MAX as u64 {
            return Err(Error::InvalidKey);
        }
        let fingerprint: [u8; 32] = Sha256::digest(material).into();
        if epoch <= self.retired {
            return Err(Error::RetiredEpoch);
        }
        if let Some(old) = self.epochs.get(&epoch) {
            if old.fingerprint != fingerprint || old.kid != kid {
                return Err(Error::ConflictingKey);
            }
            return Ok(());
        }
        if self
            .epochs
            .iter()
            .any(|(&other, entry)| entry.kid == kid && other > epoch)
        {
            return Err(Error::NewerEpochHoldsSlot);
        }
        let aead = derive(material);
        let same_slot: Vec<u64> = self
            .epochs
            .iter()
            .filter(|(_, e)| e.kid == kid)
            .map(|(&epoch, _)| epoch)
            .collect();
        for other in same_slot {
            self.retire_one(other);
        }
        while self.epochs.len() >= MAX_EPOCHS {
            let oldest = *self.epochs.keys().next().expect("not empty");
            self.retire_one(oldest);
        }
        self.epochs.insert(
            epoch,
            EpochKey {
                kid,
                aead,
                fingerprint,
            },
        );
        Ok(())
    }

    /// Makes an installed epoch the one frames are encrypted with.
    pub fn activate(&mut self, epoch: u64) -> Result<(), Error> {
        if !self.epochs.contains_key(&epoch) {
            return Err(Error::UnknownEpoch);
        }
        if self.active != 0 && epoch < self.active {
            return Err(Error::OlderEpoch);
        }
        self.active = epoch;
        Ok(())
    }

    /// Removes every epoch up to and including `through`.
    pub fn retire(&mut self, through: u64) {
        self.epochs.retain(|&epoch, _| epoch > through);
        if self.active <= through {
            self.active = 0;
        }
        self.retired = self.retired.max(through);
    }

    /// Removes exactly one epoch.
    pub fn retire_one(&mut self, epoch: u64) {
        if self.epochs.remove(&epoch).is_none() {
            return;
        }
        self.retired = self.retired.max(epoch);
        if self.active == epoch {
            self.active = 0;
        }
    }

    /// Removes all epochs; retired epochs can still never return.
    pub fn forget(&mut self) {
        if let Some((&newest, _)) = self.epochs.last_key_value() {
            self.retired = self.retired.max(newest);
        }
        self.epochs.clear();
        self.active = 0;
    }

    /// The epoch frames are currently encrypted with.
    pub fn active(&self) -> Option<u64> {
        (self.active != 0).then_some(self.active)
    }

    /// Encrypts one Annex-B access unit sent with this RTP SSRC and
    /// timestamp. It fails closed with [`Error::NoKey`] when no epoch is
    /// active.
    pub fn encrypt_h264(
        &mut self,
        frame: &[u8],
        ssrc: u32,
        rtp_timestamp: u32,
    ) -> Result<Vec<u8>, Error> {
        let (clear, payload) = frame.split_at(unencrypted_bytes(frame)?);
        let mut out = normalize_annex_b_start_codes(clear);
        let sealed = self.seal(&out, payload, ssrc, rtp_timestamp)?;
        write_rbsp(&sealed, &mut out);
        Ok(out)
    }

    /// Encrypts one Opus packet like LiveKit's audio path: the TOC byte stays
    /// clear (and authenticated), no NAL processing. It fails closed with
    /// [`Error::NoKey`] when no epoch is active.
    pub fn encrypt_opus(
        &mut self,
        packet: &[u8],
        ssrc: u32,
        rtp_timestamp: u32,
    ) -> Result<Vec<u8>, Error> {
        // Receivers drop empty frames.
        let (toc, payload) = packet.split_at_checked(1).ok_or(Error::EmptyOpus)?;
        let mut out = toc.to_vec();
        out.extend(self.seal(toc, payload, ssrc, rtp_timestamp)?);
        Ok(out)
    }

    /// Encrypts one VP8 frame: the frame tag and, on a keyframe, start code
    /// and size stay clear for the server. It fails closed with
    /// [`Error::NoKey`] when no epoch is active.
    pub fn encrypt_vp8(
        &mut self,
        frame: &[u8],
        ssrc: u32,
        rtp_timestamp: u32,
    ) -> Result<Vec<u8>, Error> {
        if frame.is_empty() {
            return Err(Error::EmptyVp8);
        }
        let (clear, payload) = frame.split_at(vp8_clear_bytes(frame));
        let mut out = clear.to_vec();
        out.extend(self.seal(clear, payload, ssrc, rtp_timestamp)?);
        Ok(out)
    }

    /// Encrypts one encoded frame of `codec`.
    pub fn encrypt(
        &mut self,
        codec: Codec,
        frame: &[u8],
        ssrc: u32,
        rtp_timestamp: u32,
    ) -> Result<Vec<u8>, Error> {
        match codec {
            Codec::Opus => self.encrypt_opus(frame, ssrc, rtp_timestamp),
            Codec::Vp8 => self.encrypt_vp8(frame, ssrc, rtp_timestamp),
            Codec::H264 => self.encrypt_h264(frame, ssrc, rtp_timestamp),
        }
    }

    /// Returns AES-GCM(payload, AAD header) | IV | 12 | key index, with the
    /// IV = SSRC | RTP timestamp | timestamp - per-SSRC send count.
    fn seal(
        &mut self,
        header: &[u8],
        payload: &[u8],
        ssrc: u32,
        rtp_timestamp: u32,
    ) -> Result<Vec<u8>, Error> {
        if !self.epochs.contains_key(&self.active) {
            return Err(Error::NoKey);
        }
        let count = match self.send_counts.get(&ssrc) {
            Some(&count) => count,
            None => self.seed(),
        };
        self.send_counts.insert(ssrc, count.wrapping_add(1));
        let mut iv = [0; IV_LENGTH];
        iv[..4].copy_from_slice(&ssrc.to_be_bytes());
        iv[4..8].copy_from_slice(&rtp_timestamp.to_be_bytes());
        iv[8..].copy_from_slice(
            &rtp_timestamp
                .wrapping_sub((count % 0xffff) as u32)
                .to_be_bytes(),
        );
        let entry = &self.epochs[&self.active];
        let mut sealed = entry
            .aead
            .encrypt(
                &Nonce::from(iv),
                Payload {
                    msg: payload,
                    aad: header,
                },
            )
            .expect("a frame is far below the AES-GCM length limit");
        sealed.extend(iv);
        sealed.extend([IV_LENGTH as u8, entry.kid]);
        Ok(sealed)
    }
}

/// LiveKit's key derivation: 32 bytes of material to the AES-128-GCM key.
fn derive(material: &[u8]) -> Aes128Gcm {
    let mut key = [0; 16];
    Hkdf::<Sha256>::new(Some(RATCHET_SALT), material)
        .expand(&[0; 128], &mut key)
        .expect("16 bytes are within the HKDF limit");
    Aes128Gcm::new(&key.into())
}

/// The first bit of a VP8 frame is 0 on a keyframe.
fn vp8_clear_bytes(frame: &[u8]) -> usize {
    let clear = if frame[0] & 1 == 0 { 10 } else { 3 };
    clear.min(frame.len())
}

/// LiveKit's processNALUsForEncryption for H.264: the offset of the first
/// slice NAL header plus two bytes.
fn unencrypted_bytes(frame: &[u8]) -> Result<usize, Error> {
    find_nalu_indices(frame)?
        .into_iter()
        .find(|&index| matches!(frame[index] & 0x1f, 1 | 5))
        .map(|index| index + 2)
        .ok_or(Error::NoSliceNal)
}

/// Ports LiveKit naluUtils.findNALUIndices. A NAL unit that starts in the
/// last three bytes is not listed, as there.
fn find_nalu_indices(stream: &[u8]) -> Result<Vec<usize>, Error> {
    let mut result = Vec::new();
    let search_length = stream.len().saturating_sub(3);
    let (mut start, mut pos) = (0, 0);
    while pos < search_length {
        while pos < search_length {
            if pos + 1 < search_length && stream[pos..pos + 4] == annexb::START_CODE {
                break;
            }
            if stream[pos..pos + 3] == [0, 0, 1] {
                break;
            }
            pos += 1;
        }
        if pos >= search_length {
            pos = stream.len();
        }
        let mut end = pos;
        while end > start && stream[end - 1] == 0 {
            end -= 1;
        }
        if start != 0 {
            result.push(start);
        } else if end != start {
            return Err(Error::LeadingData);
        }
        let four = pos + 3 < stream.len() && stream[pos..pos + 4] == annexb::START_CODE;
        start = pos + if four { 4 } else { 3 };
        pos = start;
    }
    Ok(result)
}

/// Ports LiveKit's 3-byte to 4-byte start code rewrite.
fn normalize_annex_b_start_codes(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() + 4);
    let (mut from, mut i) = (0, 0);
    while i + 2 < data.len() {
        if data[i + 2] == 0 {
            i += 1;
            continue;
        }
        if data[i..i + 3] == [0, 0, 1] && (i == 0 || data[i - 1] != 0) {
            out.extend(&data[from..i]);
            out.push(0);
            from = i;
        }
        i += 3;
    }
    out.extend(&data[from..]);
    out
}

/// Ports LiveKit's emulation prevention of the encrypted tail.
fn write_rbsp(input: &[u8], out: &mut Vec<u8>) {
    let mut zeros = 0;
    for &b in input {
        if b <= 3 && zeros >= 2 {
            out.push(3);
            zeros = 0;
        }
        out.push(b);
        zeros = if b == 0 { zeros + 1 } else { 0 };
    }
}
