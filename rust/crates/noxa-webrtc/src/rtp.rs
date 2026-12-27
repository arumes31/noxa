//! Wire-compatible RTP/RTCP structures, sequence-delta arithmetic, VP8
//! descriptor parsing, and shared time/slot constants matching `internal/webrtc`.

use std::fmt;
use std::time::{SystemTime, UNIX_EPOCH};

use noxa_gocompat_time::Time;

/// Duration unit constants in nanoseconds (matching Go `time.Duration`).
pub const MICROSECOND: i64 = 1_000;
pub const MILLISECOND: i64 = 1_000_000;
pub const SECOND: i64 = 1_000_000_000;
pub const MINUTE: i64 = 60 * SECOND;

/// Slot names matching `internal/webrtc/router.go`.
pub const SLOT_MIC: &str = "mic";
pub const SLOT_CAM: &str = "cam";
pub const SLOT_SCREEN: &str = "screen";
pub const SLOT_SCREEN_AUDIO: &str = "screenaudio";

/// Codec MIME types matching `github.com/pion/webrtc/v4`.
pub const MIME_TYPE_VP8: &str = "video/VP8";
pub const MIME_TYPE_H264: &str = "video/H264";
pub const MIME_TYPE_H265: &str = "video/H265";
pub const MIME_TYPE_RTX: &str = "video/rtx";
pub const MIME_TYPE_OPUS: &str = "audio/opus";

/// Transport-wide CC header extension URI.
pub const TIMING_TRANSPORT_URI: &str =
    "http://www.ietf.org/id/draft-holmer-rmcat-transport-wide-cc-extensions-01";

/// RFC 8285 RTP header extension profile identifiers.
pub const EXTENSION_PROFILE_ONE_BYTE: u16 = 0xBEDE;
pub const EXTENSION_PROFILE_TWO_BYTE: u16 = 0x1000;

/// Coalescing window for simultaneous subscriber PLIs/FIRs (`router_keyframe.go`).
pub const KEYFRAME_REQUEST_WINDOW: i64 = SECOND;

/// Write timeout / initial backoff delay (`media_socket.go`).
pub const MEDIA_SOCKET_WRITE_TIMEOUT: i64 = 250 * MILLISECOND;

/// Returns the current wall clock as a Go-compatible [`Time`].
pub fn now_time() -> Time {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(d) => Time::from_unix(d.as_secs() as i64, d.subsec_nanos() as i64),
        Err(e) => {
            let d = e.duration();
            Time::from_unix(-(d.as_secs() as i64), -(d.subsec_nanos() as i64))
        }
    }
}

/// Converts a Go-compatible [`Time`] to Unix milliseconds without `i64`
/// nanosecond overflow outside years 1678..2262.
pub fn unix_milli(t: Time) -> i64 {
    t.unix() * 1000 + i64::from(t.nanosecond()) / 1_000_000
}

/// Errors produced when mutating or marshaling/unmarshaling RTP packets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RtpError {
    InvalidExtensionId,
    ExtensionTooLarge,
    PacketTooShort,
    InvalidPadding,
    InvalidExtension,
    TooManyCsrcs,
}

impl fmt::Display for RtpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidExtensionId => write!(f, "invalid RTP header extension ID"),
            Self::ExtensionTooLarge => write!(f, "RTP header extension payload too large"),
            Self::PacketTooShort => write!(f, "RTP packet buffer too short"),
            Self::InvalidPadding => write!(f, "invalid RTP padding"),
            Self::InvalidExtension => write!(f, "invalid RTP header extension"),
            Self::TooManyCsrcs => write!(f, "RTP header has more than 15 CSRCs"),
        }
    }
}

impl std::error::Error for RtpError {}

/// Wire-compatible RTP header matching Pion's `rtp.Header`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RtpHeader {
    pub version: u8,
    pub padding: bool,
    pub extension: bool,
    pub marker: bool,
    pub payload_type: u8,
    pub sequence_number: u16,
    pub timestamp: u32,
    pub ssrc: u32,
    pub csrc: Vec<u32>,
    pub extension_profile: u16,
    pub extensions: Vec<(u8, Vec<u8>)>,
    pub padding_size: u8,
}

impl RtpHeader {
    /// Returns the marshaled byte size of this RTP header, matching Pion's
    /// `rtp.Header.MarshalSize()`.
    pub fn marshal_size(&self) -> usize {
        let mut size = 12 + self.csrc.len() * 4;
        if self.extension {
            let mut ext_size = 4usize;
            match self.extension_profile {
                EXTENSION_PROFILE_ONE_BYTE => {
                    for (_, payload) in &self.extensions {
                        ext_size += 1 + payload.len();
                    }
                }
                EXTENSION_PROFILE_TWO_BYTE => {
                    for (_, payload) in &self.extensions {
                        ext_size += 2 + payload.len();
                    }
                }
                _ => {
                    if let Some((_, payload)) = self.extensions.first() {
                        ext_size += payload.len();
                    }
                }
            }
            size += ext_size.div_ceil(4) * 4;
        }
        size
    }

    /// Returns the payload of extension `id`, matching Pion's
    /// `rtp.Header.GetExtension(id)`.
    pub fn get_extension(&self, id: u8) -> Option<&[u8]> {
        if !self.extension {
            return None;
        }
        self.extensions
            .iter()
            .find(|(ext_id, _)| *ext_id == id)
            .map(|(_, data)| data.as_slice())
    }

    /// Sets or replaces extension `id`, matching Pion's `rtp.Header.SetExtension`.
    pub fn set_extension(&mut self, id: u8, payload: Vec<u8>) -> Result<(), RtpError> {
        if self.extension {
            match self.extension_profile {
                EXTENSION_PROFILE_ONE_BYTE => {
                    if id == 0 || id > 14 {
                        return Err(RtpError::InvalidExtensionId);
                    }
                    if !(1..=16).contains(&payload.len()) {
                        return Err(RtpError::ExtensionTooLarge);
                    }
                }
                EXTENSION_PROFILE_TWO_BYTE => {
                    if id == 0 {
                        return Err(RtpError::InvalidExtensionId);
                    }
                    if payload.len() > 255 {
                        return Err(RtpError::ExtensionTooLarge);
                    }
                }
                _ => {
                    if id != 0 {
                        return Err(RtpError::InvalidExtensionId);
                    }
                }
            }
            if let Some(entry) = self.extensions.iter_mut().find(|(ext_id, _)| *ext_id == id) {
                entry.1 = payload;
                return Ok(());
            }
            self.extensions.push((id, payload));
            Ok(())
        } else {
            self.extension = true;
            if (1..=16).contains(&payload.len()) && (1..=14).contains(&id) {
                self.extension_profile = EXTENSION_PROFILE_ONE_BYTE;
            } else if id >= 1 && payload.len() <= 255 {
                self.extension_profile = EXTENSION_PROFILE_TWO_BYTE;
            } else {
                self.extension = false;
                return Err(if id == 0 {
                    RtpError::InvalidExtensionId
                } else {
                    RtpError::ExtensionTooLarge
                });
            }
            self.extensions.push((id, payload));
            Ok(())
        }
    }

    /// Marshals this RTP header to RFC 3550 / RFC 8285 wire bytes, matching
    /// Pion's `rtp.Header.Marshal()`.
    pub fn marshal(&self) -> Result<Vec<u8>, RtpError> {
        if self.csrc.len() > 15 {
            return Err(RtpError::TooManyCsrcs);
        }
        let mut buf = Vec::with_capacity(self.marshal_size());
        let mut b0 = (self.version & 0x03) << 6;
        if self.padding {
            b0 |= 1 << 5;
        }
        if self.extension {
            b0 |= 1 << 4;
        }
        b0 |= (self.csrc.len() as u8) & 0x0f;
        let mut b1 = self.payload_type & 0x7f;
        if self.marker {
            b1 |= 1 << 7;
        }
        buf.push(b0);
        buf.push(b1);
        buf.extend_from_slice(&self.sequence_number.to_be_bytes());
        buf.extend_from_slice(&self.timestamp.to_be_bytes());
        buf.extend_from_slice(&self.ssrc.to_be_bytes());
        for &csrc in &self.csrc {
            buf.extend_from_slice(&csrc.to_be_bytes());
        }
        if self.extension {
            buf.extend_from_slice(&self.extension_profile.to_be_bytes());
            let ext_len_pos = buf.len();
            buf.extend_from_slice(&[0u8, 0u8]);
            let payload_start = buf.len();
            match self.extension_profile {
                EXTENSION_PROFILE_ONE_BYTE => {
                    for (id, payload) in &self.extensions {
                        if *id == 0 || *id > 14 {
                            return Err(RtpError::InvalidExtensionId);
                        }
                        if payload.is_empty() || payload.len() > 16 {
                            return Err(RtpError::ExtensionTooLarge);
                        }
                        buf.push((*id << 4) | ((payload.len() as u8) - 1));
                        buf.extend_from_slice(payload);
                    }
                }
                EXTENSION_PROFILE_TWO_BYTE => {
                    for (id, payload) in &self.extensions {
                        if *id == 0 {
                            return Err(RtpError::InvalidExtensionId);
                        }
                        if payload.len() > 255 {
                            return Err(RtpError::ExtensionTooLarge);
                        }
                        buf.push(*id);
                        buf.push(payload.len() as u8);
                        buf.extend_from_slice(payload);
                    }
                }
                _ => {
                    if let Some((_, payload)) = self.extensions.first() {
                        buf.extend_from_slice(payload);
                    }
                }
            }
            while (buf.len() - payload_start) % 4 != 0 {
                buf.push(0);
            }
            let words = u16::try_from((buf.len() - payload_start) / 4)
                .map_err(|_| RtpError::ExtensionTooLarge)?;
            buf[ext_len_pos..ext_len_pos + 2].copy_from_slice(&words.to_be_bytes());
        }
        Ok(buf)
    }

    /// Unmarshals an RTP header from `raw`, returning `(header, bytes_read)`.
    pub fn unmarshal(raw: &[u8]) -> Result<(Self, usize), RtpError> {
        if raw.len() < 12 {
            return Err(RtpError::PacketTooShort);
        }
        let version = raw[0] >> 6;
        let padding = (raw[0] & (1 << 5)) != 0;
        let extension = (raw[0] & (1 << 4)) != 0;
        let cc = usize::from(raw[0] & 0x0f);
        let marker = (raw[1] & (1 << 7)) != 0;
        let payload_type = raw[1] & 0x7f;
        let sequence_number = u16::from_be_bytes([raw[2], raw[3]]);
        let timestamp = u32::from_be_bytes([raw[4], raw[5], raw[6], raw[7]]);
        let ssrc = u32::from_be_bytes([raw[8], raw[9], raw[10], raw[11]]);

        let mut offset = 12;
        if raw.len() < offset + cc * 4 {
            return Err(RtpError::PacketTooShort);
        }
        let mut csrc = Vec::with_capacity(cc);
        for _ in 0..cc {
            csrc.push(u32::from_be_bytes([
                raw[offset],
                raw[offset + 1],
                raw[offset + 2],
                raw[offset + 3],
            ]));
            offset += 4;
        }
        let mut extension_profile = 0u16;
        let mut extensions = Vec::new();
        if extension {
            if raw.len() < offset + 4 {
                return Err(RtpError::PacketTooShort);
            }
            extension_profile = u16::from_be_bytes([raw[offset], raw[offset + 1]]);
            let ext_words = usize::from(u16::from_be_bytes([raw[offset + 2], raw[offset + 3]]));
            offset += 4;
            let ext_end = offset + ext_words * 4;
            if raw.len() < ext_end {
                return Err(RtpError::PacketTooShort);
            }
            let ext_data = &raw[offset..ext_end];
            match extension_profile {
                EXTENSION_PROFILE_ONE_BYTE => {
                    let mut i = 0;
                    while i < ext_data.len() {
                        if ext_data[i] == 0 {
                            i += 1;
                            continue;
                        }
                        let id = ext_data[i] >> 4;
                        if id == 0 {
                            return Err(RtpError::InvalidExtension);
                        }
                        if id == 15 {
                            break;
                        }
                        let len = usize::from(ext_data[i] & 0x0f) + 1;
                        i += 1;
                        if i + len > ext_data.len() {
                            return Err(RtpError::InvalidExtension);
                        }
                        extensions.push((id, ext_data[i..i + len].to_vec()));
                        i += len;
                    }
                }
                EXTENSION_PROFILE_TWO_BYTE => {
                    let mut i = 0;
                    while i < ext_data.len() {
                        if ext_data[i] == 0 {
                            i += 1;
                            continue;
                        }
                        if i + 2 > ext_data.len() {
                            return Err(RtpError::InvalidExtension);
                        }
                        let id = ext_data[i];
                        let len = usize::from(ext_data[i + 1]);
                        i += 2;
                        if i + len > ext_data.len() {
                            return Err(RtpError::InvalidExtension);
                        }
                        extensions.push((id, ext_data[i..i + len].to_vec()));
                        i += len;
                    }
                }
                _ => {
                    if !ext_data.is_empty() {
                        extensions.push((0, ext_data.to_vec()));
                    }
                }
            }
            offset = ext_end;
        }
        Ok((
            Self {
                version,
                padding,
                extension,
                marker,
                payload_type,
                sequence_number,
                timestamp,
                ssrc,
                csrc,
                extension_profile,
                extensions,
                padding_size: 0,
            },
            offset,
        ))
    }
}

/// Wire-compatible RTP packet matching Pion's `rtp.Packet`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RtpPacket {
    pub header: RtpHeader,
    pub payload: Vec<u8>,
    /// Legacy packet-level padding size field matching Pion's `rtp.Packet.PaddingSize`.
    pub padding_size: u8,
}

impl RtpPacket {
    /// Returns the effective padding size, matching Pion's `Packet.paddingSize()`.
    pub fn effective_padding_size(&self) -> u8 {
        if self.header.padding_size != 0 {
            self.header.padding_size
        } else {
            self.padding_size
        }
    }

    /// Returns the marshaled byte size of this packet, matching Pion's
    /// `rtp.Packet.MarshalSize()`.
    pub fn marshal_size(&self) -> usize {
        self.header.marshal_size() + self.payload.len() + self.effective_padding_size() as usize
    }

    /// Marshals this RTP packet to wire bytes, matching Pion's `rtp.Packet.Marshal()`.
    pub fn marshal(&self) -> Result<Vec<u8>, RtpError> {
        let pad = self.effective_padding_size();
        if self.header.padding && pad == 0 {
            return Err(RtpError::InvalidPadding);
        }
        let mut header = self.header.clone();
        if pad > 0 {
            header.padding = true;
        }
        let mut buf = header.marshal()?;
        buf.extend_from_slice(&self.payload);
        if pad > 0 {
            buf.resize(buf.len() + usize::from(pad) - 1, 0);
            buf.push(pad);
        }
        Ok(buf)
    }

    /// Unmarshals an RTP packet from wire bytes, matching Pion's `rtp.Packet.Unmarshal()`.
    pub fn unmarshal(raw: &[u8]) -> Result<Self, RtpError> {
        let (mut header, offset) = RtpHeader::unmarshal(raw)?;
        let mut end = raw.len();
        let mut pad = 0u8;
        if header.padding {
            if end <= offset {
                return Err(RtpError::InvalidPadding);
            }
            pad = raw[end - 1];
            if pad == 0 || usize::from(pad) > end - offset {
                return Err(RtpError::InvalidPadding);
            }
            end -= usize::from(pad);
            header.padding_size = pad;
        }
        Ok(Self {
            header,
            payload: raw[offset..end].to_vec(),
            padding_size: pad,
        })
    }
}

/// RTCP Goodbye packet (RFC 3550 §6.6, PT=203), matching Pion's `rtcp.Goodbye`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RtcpGoodbye {
    pub sources: Vec<u32>,
    pub reason: String,
}

impl RtcpGoodbye {
    /// Marshals this RTCP BYE packet to wire bytes, matching Pion's `rtcp.Goodbye.Marshal()`.
    pub fn marshal(&self) -> Result<Vec<u8>, RtpError> {
        if self.sources.len() > 31 || self.reason.len() > 255 {
            return Err(RtpError::InvalidPadding);
        }
        let reason_bytes = self.reason.as_bytes();
        let raw_len = 4
            + self.sources.len() * 4
            + if reason_bytes.is_empty() {
                0
            } else {
                1 + reason_bytes.len()
            };
        let padded_len = raw_len.div_ceil(4) * 4;
        let words_minus_one = ((padded_len / 4) - 1) as u16;
        let mut buf = Vec::with_capacity(padded_len);
        // V=2, P=0, SC=len(sources), PT=203 (BYE)
        buf.push(0x80 | (self.sources.len() as u8 & 0x1f));
        buf.push(203);
        buf.extend_from_slice(&words_minus_one.to_be_bytes());
        for &src in &self.sources {
            buf.extend_from_slice(&src.to_be_bytes());
        }
        if !reason_bytes.is_empty() {
            buf.push(reason_bytes.len() as u8);
            buf.extend_from_slice(reason_bytes);
        }
        buf.resize(padded_len, 0);
        Ok(buf)
    }
}

/// Reports whether `pkt` is an RTP padding-only packet (`video_continuity.go`).
pub fn is_video_padding(pkt: &RtpPacket) -> bool {
    pkt.header.padding
        && pkt.payload.is_empty()
        && (pkt.header.padding_size != 0 || pkt.padding_size != 0)
}

/// Orders RTP sequence numbers in the signed half of their 16-bit wire space
/// (`rtp_sequence.go`).
pub fn rtp_sequence_delta(sequence: u16, previous: u16) -> i32 {
    let mut delta = i32::from(sequence.wrapping_sub(previous));
    if delta >= (1 << 15) {
        delta -= 1 << 16;
    }
    delta
}

/// RTCP feedback declaration on a codec capability.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RtcpFeedback {
    pub kind: String,
    pub parameter: String,
}

/// Codec capability matching Pion's `webrtc.RTPCodecCapability`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RtpCodecCapability {
    pub mime_type: String,
    pub clock_rate: u32,
    pub channels: u16,
    pub sdp_fmtp_line: String,
    pub rtcp_feedback: Vec<RtcpFeedback>,
}

/// Codec parameters matching Pion's `webrtc.RTPCodecParameters`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RtpCodecParameters {
    pub capability: RtpCodecCapability,
    pub payload_type: u8,
}

/// RTCP Sender Report (`rtcp.SenderReport`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SenderReport {
    pub ssrc: u32,
    pub ntp_time: u64,
    pub rtp_time: u32,
    pub packet_count: u32,
    pub octet_count: u32,
}

/// RTCP Reception Report block (`rtcp.ReceptionReport`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReceptionReport {
    pub ssrc: u32,
    pub fraction_lost: u8,
    pub total_lost: u32,
    pub jitter: u32,
    pub last_sender_report: u32,
    pub delay: u32,
}

/// Parsed RFC 7741 VP8 RTP payload descriptor matching Pion's `codecs.VP8Packet`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Vp8Descriptor {
    pub x: u8,
    pub n: u8,
    pub s: u8,
    pub pid: u8,
    pub i: u8,
    pub l: u8,
    pub t: u8,
    pub k: u8,
    pub picture_id: u16,
    pub tl0_pic_idx: u8,
    pub tid: u8,
    pub y: u8,
    pub key_idx: u8,
}

/// Unmarshals a VP8 RTP payload descriptor, returning the descriptor and the
/// remaining VP8 bitstream slice (matching Pion `codecs.VP8Packet.Unmarshal`).
pub fn parse_vp8_descriptor(payload: &[u8]) -> Option<(Vp8Descriptor, &[u8])> {
    let payload_len = payload.len();
    let mut idx = 0usize;
    if idx >= payload_len {
        return None;
    }
    let mut d = Vp8Descriptor {
        x: (payload[idx] & 0x80) >> 7,
        n: (payload[idx] & 0x20) >> 5,
        s: (payload[idx] & 0x10) >> 4,
        pid: payload[idx] & 0x07,
        ..Vp8Descriptor::default()
    };
    idx += 1;

    if d.x == 1 {
        if idx >= payload_len {
            return None;
        }
        d.i = (payload[idx] & 0x80) >> 7;
        d.l = (payload[idx] & 0x40) >> 6;
        d.t = (payload[idx] & 0x20) >> 5;
        d.k = (payload[idx] & 0x10) >> 4;
        idx += 1;
    }

    if d.i == 1 {
        if idx >= payload_len {
            return None;
        }
        if payload[idx] & 0x80 > 0 {
            if idx + 1 >= payload_len {
                return None;
            }
            d.picture_id = (u16::from(payload[idx] & 0x7F) << 8) | u16::from(payload[idx + 1]);
            idx += 2;
        } else {
            d.picture_id = u16::from(payload[idx]);
            idx += 1;
        }
    }

    if d.l == 1 {
        if idx >= payload_len {
            return None;
        }
        d.tl0_pic_idx = payload[idx];
        idx += 1;
    }

    if d.t == 1 || d.k == 1 {
        if idx >= payload_len {
            return None;
        }
        if d.t == 1 {
            d.tid = payload[idx] >> 6;
            d.y = (payload[idx] >> 5) & 0x1;
        }
        if d.k == 1 {
            d.key_idx = payload[idx] & 0x1F;
        }
        idx += 1;
    }

    Some((d, &payload[idx..]))
}

/// Removes H.264 emulation prevention bytes (`00 00 03` -> `00 00`), matching
/// `mediacommon/v2/pkg/codecs/h264.EmulationPreventionRemove`.
pub fn h264_emulation_prevention_remove(nalu: &[u8]) -> Vec<u8> {
    let l = nalu.len();
    let mut out = Vec::with_capacity(l);
    let mut start = 0usize;
    let mut i = 2usize;
    while i < l {
        if nalu[i - 2] == 0 && nalu[i - 1] == 0 && nalu[i] == 3 {
            out.extend_from_slice(&nalu[start..i]);
            start = i + 1;
            i += 3;
        } else {
            i += 1;
        }
    }
    out.extend_from_slice(&nalu[start..]);
    out
}
