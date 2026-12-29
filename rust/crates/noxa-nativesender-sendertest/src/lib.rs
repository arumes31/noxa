//! In-process and live `rtc` 0.21.5 (`crypto-aws-lc-rs`, zero `ring`)
//! loopback receivers for [`noxa_nativesender::Sender`]: answers native
//! offers, exchanges ICE candidates, depacketizes H.264 RTP packets into
//! Annex-B access units, and decrypts H.264 and Opus frames identically to
//! LiveKit's `decodeFunction` (port of `internal/nativesender/sendertest`).

pub mod rtc_receiver;

use std::collections::VecDeque;
use std::fmt;
use std::sync::{Arc, Mutex, Weak};

pub use rtc_receiver::RtcLoopbackReceiver;

use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes128Gcm, Nonce};
use hkdf::Hkdf;
use noxa_nativesender::{
    Error as SenderError, IceCandidate, PEER_NATIVE, PeerConnectionState, PeerTransport,
    RtcpFeedbackPacket, RtpPacket, Sender, Signaling, TransportStats, WebRtcAnswer, WebRtcOffer,
};
use sha2::Sha256;

const RATCHET_SALT: &[u8] = b"LKFrameEncryptionKey";
const ANNEX_B_START: [u8; 4] = [0x00, 0x00, 0x00, 0x01];

const STAP_A_NALU_TYPE: u8 = 24;
const FU_A_NALU_TYPE: u8 = 28;
const FU_A_HEADER_SIZE: usize = 2;
const STAP_A_HEADER_SIZE: usize = 1;
const STAP_A_NALU_LENGTH_SIZE: usize = 2;
const NALU_TYPE_BITMASK: u8 = 0x1F;
const NALU_REF_IDC_BITMASK: u8 = 0x60;
const FU_START_BITMASK: u8 = 0x80;
const FU_END_BITMASK: u8 = 0x40;
const MAX_FUA_BUFFER_BYTES: usize = 16 * 1024 * 1024;

/// Errors returned by decryption or H.264 depacketization.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    NoSliceNal,
    NoEncryptedTrailer,
    AuthenticationFailed,
    ShortPacket,
    UnhandledNaluType(u8),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoSliceNal => f.write_str("no slice NAL"),
            Self::NoEncryptedTrailer => f.write_str("no encrypted trailer"),
            Self::AuthenticationFailed => f.write_str("authentication failed"),
            Self::ShortPacket => f.write_str("packet is not large enough"),
            Self::UnhandledNaluType(t) => write!(f, "NALU type is currently not handled: {t}"),
        }
    }
}

impl std::error::Error for Error {}

fn derive_frame_key(material: &[u8]) -> [u8; 16] {
    let mut key = [0u8; 16];
    Hkdf::<Sha256>::new(Some(RATCHET_SALT), material)
        .expand(&[0u8; 128], &mut key)
        .expect("16 bytes is within HKDF limit");
    key
}

/// Receiver half of the H.264 frame cipher (LiveKit `decodeFunction`): finds
/// the clear header through the first slice NAL header + 1 byte, strips RBSP
/// emulation-prevention bytes from the encrypted tail, and verifies/decrypts
/// with AES-128-GCM.
pub fn decrypt(material: &[u8], frame: &[u8]) -> Result<Vec<u8>, Error> {
    let mut clear: Option<usize> = None;
    let mut i = 0usize;
    while i + 4 < frame.len() {
        if frame[i..i + 4] == ANNEX_B_START {
            let nal = frame[i + 4] & 31;
            if nal == 1 || nal == 5 {
                clear = Some(i + 6);
                break;
            }
        }
        i += 1;
    }
    let clear = clear.ok_or(Error::NoSliceNal)?;
    if clear > frame.len() {
        return Err(Error::NoEncryptedTrailer);
    }
    let (header, tail) = frame.split_at(clear);

    // Undo emulation prevention of the encrypted tail.
    let mut raw = Vec::with_capacity(tail.len());
    for idx in 0..tail.len() {
        if idx >= 2
            && tail[idx] == 3
            && tail[idx - 1] == 0
            && tail[idx - 2] == 0
            && idx + 1 < tail.len()
            && tail[idx + 1] <= 3
        {
            continue;
        }
        raw.push(tail[idx]);
    }

    if raw.len() < 30 || raw[raw.len() - 2] != 12 {
        return Err(Error::NoEncryptedTrailer);
    }
    let iv_start = raw.len() - 14;
    let iv: [u8; 12] = raw[iv_start..raw.len() - 2].try_into().expect("12-byte IV");
    let key = derive_frame_key(material);
    let aead = Aes128Gcm::new(&key.into());
    let plain = aead
        .decrypt(
            &Nonce::from(iv),
            Payload {
                msg: &raw[..iv_start],
                aad: header,
            },
        )
        .map_err(|_| Error::AuthenticationFailed)?;

    let mut out = Vec::with_capacity(header.len() + plain.len());
    out.extend_from_slice(header);
    out.extend_from_slice(&plain);
    Ok(out)
}

/// Receiver half for audio (LiveKit `decodeFunction`): one clear TOC byte,
/// no RBSP emulation prevention.
pub fn decrypt_opus(material: &[u8], frame: &[u8]) -> Result<Vec<u8>, Error> {
    if frame.len() < 31 || frame[frame.len() - 2] != 12 {
        return Err(Error::NoEncryptedTrailer);
    }
    let iv_start = frame.len() - 14;
    let iv: [u8; 12] = frame[iv_start..frame.len() - 2]
        .try_into()
        .expect("12-byte IV");
    let key = derive_frame_key(material);
    let aead = Aes128Gcm::new(&key.into());
    let plain = aead
        .decrypt(
            &Nonce::from(iv),
            Payload {
                msg: &frame[1..iv_start],
                aad: &frame[..1],
            },
        )
        .map_err(|_| Error::AuthenticationFailed)?;

    let mut out = Vec::with_capacity(1 + plain.len());
    out.push(frame[0]);
    out.extend_from_slice(&plain);
    Ok(out)
}

/// RFC 6184 H.264 RTP depacketizer matching `pion/rtp/codecs.H264Packet`.
#[derive(Debug, Default, Clone)]
pub struct H264Depacketizer {
    pub is_avc: bool,
    fua_buffer: Option<Vec<u8>>,
}

impl H264Depacketizer {
    fn package(&self, out: &mut Vec<u8>, nalu: &[u8]) -> Result<(), Error> {
        if self.is_avc {
            let len = u32::try_from(nalu.len()).map_err(|_| Error::ShortPacket)?;
            out.extend_from_slice(&len.to_be_bytes());
        } else {
            out.extend_from_slice(&ANNEX_B_START);
        }
        out.extend_from_slice(nalu);
        Ok(())
    }

    /// Parses one H.264 RTP payload into Annex-B (or AVC) bytes.
    pub fn unmarshal(&mut self, payload: &[u8]) -> Result<Vec<u8>, Error> {
        if payload.is_empty() {
            return Err(Error::ShortPacket);
        }
        let nalu_type = payload[0] & NALU_TYPE_BITMASK;
        if nalu_type > 0 && nalu_type < 24 {
            let mut out = Vec::with_capacity(4 + payload.len());
            self.package(&mut out, payload)?;
            return Ok(out);
        }
        if nalu_type == STAP_A_NALU_TYPE {
            let mut offset = STAP_A_HEADER_SIZE;
            let mut result = Vec::new();
            while offset < payload.len() {
                if payload.len() - offset < STAP_A_NALU_LENGTH_SIZE {
                    break;
                }
                let nalu_size =
                    usize::from(u16::from_be_bytes([payload[offset], payload[offset + 1]]));
                offset += STAP_A_NALU_LENGTH_SIZE;
                if payload.len() < offset + nalu_size {
                    return Err(Error::ShortPacket);
                }
                self.package(&mut result, &payload[offset..offset + nalu_size])?;
                offset += nalu_size;
            }
            return Ok(result);
        }
        if nalu_type == FU_A_NALU_TYPE {
            if payload.len() < FU_A_HEADER_SIZE {
                return Err(Error::ShortPacket);
            }
            if payload[1] & FU_START_BITMASK != 0 {
                self.fua_buffer = Some(Vec::new());
            }
            let chunk = &payload[FU_A_HEADER_SIZE..];
            let buf = self.fua_buffer.get_or_insert_with(Vec::new);
            if buf.len().saturating_add(chunk.len()) > MAX_FUA_BUFFER_BYTES {
                self.fua_buffer = None;
                return Err(Error::ShortPacket);
            }
            buf.extend_from_slice(chunk);
            if payload[1] & FU_END_BITMASK != 0 {
                let nalu_ref_idc = payload[0] & NALU_REF_IDC_BITMASK;
                let fragmented_type = payload[1] & NALU_TYPE_BITMASK;
                let frag = self.fua_buffer.take().unwrap_or_default();
                let mut nalu = Vec::with_capacity(1 + frag.len());
                nalu.push(nalu_ref_idc | fragmented_type);
                nalu.extend_from_slice(&frag);
                let mut out = Vec::with_capacity(4 + nalu.len());
                self.package(&mut out, &nalu)?;
                return Ok(out);
            }
            return Ok(Vec::new());
        }
        Err(Error::UnhandledNaluType(nalu_type))
    }
}

type LocalCandidateHandler = Arc<dyn Fn(IceCandidate) + Send + Sync>;

struct ReceiverState {
    offers: Vec<WebRtcOffer>,
    remote_description_set: bool,
    candidate_before_offer: Vec<String>,
    remote_candidates: Vec<IceCandidate>,
    unsent_server_candidates: Vec<IceCandidate>,
    offer_local_candidates: Vec<IceCandidate>,
    local_candidate_handler: Option<LocalCandidateHandler>,
    sender: Option<Weak<Sender>>,
    state: PeerConnectionState,
    depacketizer: H264Depacketizer,
    current_frame: Vec<u8>,
    frames: VecDeque<Vec<u8>>,
    audio: VecDeque<RtpPacket>,
    ssrc: Option<u32>,
    packets_sent: u64,
    bytes_sent: u64,
}

/// In-process SFU stand-in implementing both [`Signaling`] and [`PeerTransport`].
pub struct Receiver {
    video_ssrc: u32,
    audio_ssrc: u32,
    inner: Mutex<ReceiverState>,
}

impl Default for Receiver {
    fn default() -> Self {
        Self::new(0x1122_3344, 0x5566_7788)
    }
}

impl Receiver {
    /// Creates an in-process receiver with fixed video and audio SSRCs.
    pub fn new(video_ssrc: u32, audio_ssrc: u32) -> Self {
        Self {
            video_ssrc,
            audio_ssrc,
            inner: Mutex::new(ReceiverState {
                offers: Vec::new(),
                remote_description_set: false,
                candidate_before_offer: Vec::new(),
                remote_candidates: Vec::new(),
                unsent_server_candidates: Vec::new(),
                offer_local_candidates: Vec::new(),
                local_candidate_handler: None,
                sender: None,
                state: PeerConnectionState::New,
                depacketizer: H264Depacketizer::default(),
                current_frame: Vec::new(),
                frames: VecDeque::new(),
                audio: VecDeque::new(),
                ssrc: None,
                packets_sent: 0,
                bytes_sent: 0,
            }),
        }
    }

    /// Queues a local ICE candidate to be emitted during [`PeerTransport::create_offer_sdp`]
    /// so callers can test candidate staging prior to receiving the remote answer.
    pub fn queue_offer_local_candidate(&self, candidate: IceCandidate) {
        self.inner
            .lock()
            .expect("receiver mutex")
            .offer_local_candidates
            .push(candidate);
    }

    /// Returns all remote ICE candidates received via signaling or `add_ice_candidate`.
    pub fn remote_candidates(&self) -> Vec<IceCandidate> {
        self.inner
            .lock()
            .expect("receiver mutex")
            .remote_candidates
            .clone()
    }

    /// Connects the receiver's buffered server ICE candidates to `sender`
    /// using a weak reference so `Sender <-> Receiver` cannot form an `Arc` cycle.
    pub fn set_sender(&self, sender: &Arc<Sender>) {
        let unsent = {
            let mut st = self.inner.lock().expect("receiver mutex");
            st.sender = Some(Arc::downgrade(sender));
            std::mem::take(&mut st.unsent_server_candidates)
        };
        for c in unsent {
            let _ = sender.add_candidate(c);
        }
    }

    /// Simulates a server-side ICE candidate; buffers until [`Self::set_sender`].
    pub fn emit_server_candidate(&self, candidate: IceCandidate) {
        let sender = {
            let mut st = self.inner.lock().expect("receiver mutex");
            match st.sender.as_ref().and_then(Weak::upgrade) {
                Some(s) => Some(s),
                None => {
                    st.unsent_server_candidates.push(candidate.clone());
                    None
                }
            }
        };
        if let Some(s) = sender {
            let _ = s.add_candidate(candidate);
        }
    }

    /// Sends RTCP feedback packets (e.g. PLI) back to the connected [`Sender`].
    pub fn write_rtcp(&self, packets: &[RtcpFeedbackPacket]) {
        let sender = self
            .inner
            .lock()
            .expect("receiver mutex")
            .sender
            .as_ref()
            .and_then(Weak::upgrade);
        if let Some(s) = sender {
            s.handle_rtcp(packets);
        }
    }

    /// Returns the first native offer received.
    pub fn offer0(&self) -> Option<WebRtcOffer> {
        self.inner
            .lock()
            .expect("receiver mutex")
            .offers
            .first()
            .cloned()
    }

    /// Returns any candidates that arrived before an offer was set.
    pub fn candidates_before_offer(&self) -> Vec<String> {
        self.inner
            .lock()
            .expect("receiver mutex")
            .candidate_before_offer
            .clone()
    }

    /// Returns the observed video track SSRC once the first packet arrives.
    pub fn observed_ssrc(&self) -> Option<u32> {
        self.inner.lock().expect("receiver mutex").ssrc
    }

    /// Pops the next reassembled video access unit.
    pub fn next_frame(&self) -> Option<Vec<u8>> {
        self.inner
            .lock()
            .expect("receiver mutex")
            .frames
            .pop_front()
    }

    /// Pops the next received audio RTP packet.
    pub fn next_audio(&self) -> Option<RtpPacket> {
        self.inner.lock().expect("receiver mutex").audio.pop_front()
    }
}

impl Signaling for Receiver {
    fn offer(&self, offer: WebRtcOffer) -> Result<WebRtcAnswer, SenderError> {
        let mut st = self.inner.lock().expect("receiver mutex");
        st.offers.push(offer);
        st.remote_description_set = true;
        st.state = PeerConnectionState::Connected;
        Ok(WebRtcAnswer {
            sdp: "v=0\r\n".to_owned(),
            peer: PEER_NATIVE.to_owned(),
        })
    }

    fn candidate(&self, c: IceCandidate) -> Result<(), SenderError> {
        if c.peer != PEER_NATIVE {
            return Err(SenderError::Signaling(
                "candidate without native peer tag".to_owned(),
            ));
        }
        let mut st = self.inner.lock().expect("receiver mutex");
        if !st.remote_description_set {
            st.candidate_before_offer.push(c.candidate.clone());
        }
        st.remote_candidates.push(c);
        Ok(())
    }
}

impl PeerTransport for Receiver {
    fn video_ssrc(&self) -> u32 {
        self.video_ssrc
    }

    fn audio_ssrc(&self) -> u32 {
        self.audio_ssrc
    }

    fn set_local_candidate_handler(&self, handler: Arc<dyn Fn(IceCandidate) + Send + Sync>) {
        self.inner
            .lock()
            .expect("receiver mutex")
            .local_candidate_handler = Some(handler);
    }

    fn create_offer_sdp(&self, _has_audio: bool) -> Result<String, SenderError> {
        let (handler, candidates) = {
            let mut st = self.inner.lock().expect("receiver mutex");
            (
                st.local_candidate_handler.clone(),
                std::mem::take(&mut st.offer_local_candidates),
            )
        };
        if let Some(cb) = handler {
            for c in candidates {
                cb(c);
            }
        }
        Ok("v=0\r\n".to_owned())
    }

    fn set_remote_answer_sdp(&self, _sdp: &str) -> Result<(), SenderError> {
        let mut st = self.inner.lock().expect("receiver mutex");
        st.state = PeerConnectionState::Connected;
        Ok(())
    }

    fn add_ice_candidate(&self, c: IceCandidate) -> Result<(), SenderError> {
        let mut st = self.inner.lock().expect("receiver mutex");
        st.remote_candidates.push(c);
        Ok(())
    }

    fn connection_state(&self) -> PeerConnectionState {
        self.inner.lock().expect("receiver mutex").state
    }

    fn write_video_rtp(&self, packet: &RtpPacket) -> Result<(), SenderError> {
        let mut st = self.inner.lock().expect("receiver mutex");
        st.packets_sent += 1;
        st.bytes_sent += packet.payload.len() as u64;
        if st.ssrc.is_none() {
            st.ssrc = Some(packet.header.ssrc);
        }
        let data = st
            .depacketizer
            .unmarshal(&packet.payload)
            .map_err(|e| SenderError::Transport(format!("depacketize: {e}")))?;
        st.current_frame.extend_from_slice(&data);
        if packet.header.marker {
            let frame = std::mem::take(&mut st.current_frame);
            st.frames.push_back(frame);
        }
        Ok(())
    }

    fn write_audio_rtp(&self, packet: &RtpPacket) -> Result<(), SenderError> {
        let mut st = self.inner.lock().expect("receiver mutex");
        st.audio.push_back(packet.clone());
        Ok(())
    }

    fn transport_stats(&self) -> TransportStats {
        let st = self.inner.lock().expect("receiver mutex");
        TransportStats {
            packets_sent: st.packets_sent,
            bytes_sent: st.bytes_sent,
            ..TransportStats::default()
        }
    }

    fn close(&self) -> Result<(), SenderError> {
        let mut st = self.inner.lock().expect("receiver mutex");
        st.state = PeerConnectionState::Closed;
        st.sender = None;
        st.local_candidate_handler = None;
        Ok(())
    }
}
