//! H.265 (HEVC) RFC 7798 SRST forwarding access-unit assembly and IRAP
//! parameter-set inspection (`h265_forward.go`).

use noxa_gocompat_time::Time;

use crate::h264_forward::{
    H264_ACCESS_UNIT_BYTES, H264_ACCESS_UNIT_NALS, H264_ACCESS_UNIT_PACKETS,
    H264_FORWARD_IDLE_WAIT, H264_FORWARD_MAX_WAIT,
};
use crate::rtp::{RtpPacket, is_video_padding};

/// Output of [`H265ForwardFrame::push`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct H265ForwardResult {
    pub packets: Vec<RtpPacket>,
    pub keyframe: bool,
    pub lost: bool,
}

/// Parses the two-byte HEVC NAL unit header (RFC 7798 SRST, layer 0, nonzero
/// `temporal_id_plus1`). Returns `Some((nal_type, tid))` when valid.
pub fn h265_header(data: &[u8]) -> Option<(u8, u8)> {
    if data.len() < 2 || data[0] & 0x81 != 0 || data[1] & 0xf8 != 0 || data[1] & 7 == 0 {
        return None;
    }
    Some((data[0] >> 1, data[1] & 7))
}

/// Inspects units already validated by [`H265ForwardFrame`] to find their VCL
/// NAL type without depacketizing (`h265_forward.go`).
pub fn h265_unit_vcl_type(packets: &[RtpPacket]) -> Option<u8> {
    for p in packets {
        if is_video_padding(p) {
            continue;
        }
        let (kind, _) = h265_header(&p.payload)?;
        if kind < 32 {
            return Some(kind);
        }
        if kind == 49 && p.payload.len() >= 4 && (p.payload[2] & 63) < 32 {
            return Some(p.payload[2] & 63);
        }
        if kind == 48 {
            let mut rest = &p.payload[2..];
            while rest.len() >= 2 {
                let size = usize::from(u16::from_be_bytes([rest[0], rest[1]]));
                rest = &rest[2..];
                if size < 3 || size > rest.len() {
                    return None;
                }
                let (nal_kind, _) = h265_header(&rest[..size])?;
                if nal_kind < 32 {
                    return Some(nal_kind);
                }
                rest = &rest[size..];
            }
        }
    }
    None
}

/// Assembles complete RFC 7798 SRST H.265 access units and checks in-band
/// VPS/SPS/PPS before a complete IRAP picture (`h265_forward.go`).
#[derive(Debug, Default)]
pub struct H265ForwardFrame {
    observed: bool,
    last_ssrc: u32,
    last_sequence: u16,
    packets: Vec<RtpPacket>,
    bytes: usize,
    nals: usize,
    started: Time,
    last_packet: Time,
    ssrc: u32,
    timestamp: u32,
    sequence: u16,
    fragment: u16,
    vps: bool,
    sps: bool,
    pps: bool,
    vcl: bool,
    vcl_type: u8,
    vcl_tid: u8,
    configuration_before_irap: bool,
    configuration_boundary: bool,
    rejected: bool,
    rejected_ssrc: u32,
    rejected_timestamp: u32,
}

impl H265ForwardFrame {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn buffered_packets(&self) -> usize {
        self.packets.len()
    }

    pub fn buffered_bytes(&self) -> usize {
        self.bytes
    }

    /// Aborts any in-progress access unit on a dispatch discontinuity.
    pub fn abort_discontinuity(&mut self) {
        if !self.packets.is_empty() {
            let (ssrc, ts) = (self.ssrc, self.timestamp);
            *self = Self::new();
            self.rejected = true;
            self.rejected_ssrc = ssrc;
            self.rejected_timestamp = ts;
        } else {
            *self = Self::new();
        }
    }

    /// Quarantines `(ssrc, timestamp)` across a rejected codec transition.
    pub fn quarantine(&mut self, ssrc: u32, timestamp: u32) {
        *self = Self::new();
        self.rejected = true;
        self.rejected_ssrc = ssrc;
        self.rejected_timestamp = timestamp;
    }

    /// Resets frame state on an admitted codec change, quarantining any
    /// unfinished access unit.
    pub fn reset_on_codec_change(&mut self) {
        let prev = if !self.packets.is_empty() {
            Some((self.ssrc, self.timestamp))
        } else {
            None
        };
        *self = Self::new();
        if let Some((ssrc, ts)) = prev {
            self.rejected = true;
            self.rejected_ssrc = ssrc;
            self.rejected_timestamp = ts;
        }
    }

    fn clear_unit(&mut self) {
        self.packets.clear();
        self.bytes = 0;
        self.nals = 0;
        self.started = Time::default();
        self.last_packet = Time::default();
        self.ssrc = 0;
        self.timestamp = 0;
        self.sequence = 0;
        self.fragment = 0;
        self.vps = false;
        self.sps = false;
        self.pps = false;
        self.vcl = false;
        self.vcl_type = 0;
        self.vcl_tid = 0;
        self.configuration_before_irap = false;
        self.configuration_boundary = false;
    }

    fn reject(&mut self) {
        self.rejected = true;
        self.rejected_ssrc = self.ssrc;
        self.rejected_timestamp = self.timestamp;
        self.clear_unit();
    }

    fn nal(&mut self, header: &[u8], first_payload: u8) -> bool {
        let Some((kind, tid)) = h265_header(header) else {
            return false;
        };
        if self.nals >= H264_ACCESS_UNIT_NALS {
            return false;
        }
        self.nals += 1;
        if matches!(kind, 32 | 33 | 36 | 37) && tid != 1 {
            return false;
        }
        match kind {
            0..=9 | 16..=21 => {
                let first_slice = first_payload & 0x80 != 0;
                if !self.vcl {
                    if !first_slice {
                        return false;
                    }
                    self.vcl = true;
                    self.vcl_type = kind;
                    self.vcl_tid = tid;
                    self.configuration_before_irap = self.vps && self.sps && self.pps;
                } else if first_slice || kind != self.vcl_type || tid != self.vcl_tid {
                    return false;
                }
                if kind >= 16 && tid != 1 {
                    return false;
                }
            }
            32 => self.vps = true,
            33 => self.sps = true,
            34 => self.pps = true,
            35..=40 => {}
            _ => return false,
        }
        true
    }

    fn payload(&mut self, data: &[u8]) -> bool {
        let Some((kind, tid)) = h265_header(data) else {
            return false;
        };
        if data.len() < 3 {
            return false;
        }
        match kind {
            48 => {
                if self.fragment != 0 {
                    return false;
                }
                let mut rest = &data[2..];
                let mut count = 0usize;
                let mut min_tid = 7u8;
                while !rest.is_empty() {
                    if rest.len() < 2 {
                        return false;
                    }
                    let size = usize::from(u16::from_be_bytes([rest[0], rest[1]]));
                    rest = &rest[2..];
                    if size < 3 || size > rest.len() {
                        return false;
                    }
                    let Some((_, nal_tid)) = h265_header(&rest[..size]) else {
                        return false;
                    };
                    if !self.nal(&rest[..2], rest[2]) {
                        return false;
                    }
                    min_tid = min_tid.min(nal_tid);
                    count += 1;
                    rest = &rest[size..];
                }
                count >= 2 && tid == min_tid
            }
            49 => {
                if data.len() < 4 {
                    return false;
                }
                let nal_type = data[2] & 63;
                let start = data[2] & 0x80 != 0;
                let end = data[2] & 0x40 != 0;
                let header = [nal_type << 1, data[1]];
                let identity = u16::from_be_bytes(header);
                if start {
                    if end || self.fragment != 0 || !self.nal(&header, data[3]) {
                        return false;
                    }
                    self.fragment = identity;
                } else if self.fragment == 0 || identity != self.fragment {
                    return false;
                }
                if end {
                    self.fragment = 0;
                }
                true
            }
            _ => self.fragment == 0 && self.nal(&data[..2], data[2]),
        }
    }

    /// Pushes one ordered RTP packet into the H.265 access-unit assembler.
    pub fn push(&mut self, p: &RtpPacket, now: Time) -> H265ForwardResult {
        let gap = self.observed
            && self.last_ssrc == p.header.ssrc
            && p.header.sequence_number != self.last_sequence.wrapping_add(1);
        let mut res = self.push_inner(p, now);
        self.observed = true;
        self.last_ssrc = p.header.ssrc;
        self.last_sequence = p.header.sequence_number;
        res.lost = res.lost || gap;
        res
    }

    fn push_inner(&mut self, p: &RtpPacket, now: Time) -> H265ForwardResult {
        let mut lost = false;
        if !self.packets.is_empty()
            && (now.sub(self.started) > H264_FORWARD_MAX_WAIT
                || now.sub(self.last_packet) > H264_FORWARD_IDLE_WAIT)
        {
            self.reject();
            lost = true;
        }

        if is_video_padding(p) {
            if self.packets.is_empty() {
                return H265ForwardResult {
                    packets: vec![p.clone()],
                    keyframe: false,
                    lost,
                };
            }
            if p.header.ssrc != self.ssrc
                || p.header.sequence_number != self.sequence.wrapping_add(1)
            {
                self.reject();
                return H265ForwardResult {
                    packets: Vec::new(),
                    keyframe: false,
                    lost: true,
                };
            }
            let size = p.marshal_size();
            if size > H264_ACCESS_UNIT_BYTES - self.bytes
                || self.packets.len() >= H264_ACCESS_UNIT_PACKETS
            {
                self.reject();
                return H265ForwardResult {
                    packets: Vec::new(),
                    keyframe: false,
                    lost: true,
                };
            }
            self.sequence = p.header.sequence_number;
            self.bytes += size;
            self.packets.push(p.clone());
            return H265ForwardResult {
                packets: Vec::new(),
                keyframe: false,
                lost,
            };
        }

        if !self.packets.is_empty()
            && (p.header.ssrc != self.ssrc
                || (p.header.timestamp != self.timestamp && !self.configuration_boundary)
                || p.header.sequence_number != self.sequence.wrapping_add(1))
        {
            self.reject();
            lost = true;
        }

        if self.rejected
            && p.header.ssrc == self.rejected_ssrc
            && p.header.timestamp == self.rejected_timestamp
        {
            return H265ForwardResult {
                packets: Vec::new(),
                keyframe: false,
                lost,
            };
        }
        self.rejected = false;

        if self.packets.is_empty() {
            self.ssrc = p.header.ssrc;
            self.timestamp = p.header.timestamp;
            self.started = now;
        }
        self.timestamp = p.header.timestamp;
        self.configuration_boundary = false;

        let size = p.marshal_size();
        if size > H264_ACCESS_UNIT_BYTES - self.bytes
            || self.packets.len() >= H264_ACCESS_UNIT_PACKETS
            || !self.payload(&p.payload)
        {
            self.reject();
            return H265ForwardResult {
                packets: Vec::new(),
                keyframe: false,
                lost: true,
            };
        }

        self.last_packet = now;
        self.sequence = p.header.sequence_number;
        self.bytes += size;
        self.packets.push(p.clone());

        if !p.header.marker {
            return H265ForwardResult {
                packets: Vec::new(),
                keyframe: false,
                lost,
            };
        }
        if self.fragment != 0 {
            self.reject();
            return H265ForwardResult {
                packets: Vec::new(),
                keyframe: false,
                lost: true,
            };
        }
        if !self.vcl {
            self.configuration_boundary = true;
            return H265ForwardResult {
                packets: Vec::new(),
                keyframe: false,
                lost,
            };
        }

        let packets = std::mem::take(&mut self.packets);
        let keyframe =
            self.vcl && (16..=21).contains(&self.vcl_type) && self.configuration_before_irap;
        self.clear_unit();
        H265ForwardResult {
            packets,
            keyframe,
            lost,
        }
    }
}
