//! H.264 RTP forwarding access-unit assembly, parameter-set/keyframe
//! detection, and discontinuity diagnostics (`h264_forward.go`).

use noxa_gocompat_time::Time;

use crate::rtp::{MILLISECOND, RtpPacket, SECOND, is_video_padding};
use crate::video_reorder::VIDEO_REORDER_WAIT;

/// Maximum idle time between packets of an unfinished H.264 access unit.
pub const H264_FORWARD_IDLE_WAIT: i64 = VIDEO_REORDER_WAIT + 500 * MILLISECOND;
/// Maximum total residence time for an unfinished H.264 access unit.
pub const H264_FORWARD_MAX_WAIT: i64 = VIDEO_REORDER_WAIT + 2 * SECOND;

/// Per-access-unit bounds shared with `h264_bounds.go` and `h265_forward.go`.
pub const H264_ACCESS_UNIT_BYTES: usize = 1024 * 1024;
pub const H264_ACCESS_UNIT_PACKETS: usize = 1024;
pub const H264_ACCESS_UNIT_NALS: usize = 128;
pub const H264_PARAMETER_BYTES: usize = 4096;
pub const H264_ACCESS_UNIT_WAIT: i64 = 500 * MILLISECOND;

/// Bitmask describing simultaneous discontinuity causes on an unfinished unit.
pub type H264DiscontinuityMask = u8;

pub const H264_DISCONTINUITY_SSRC: H264DiscontinuityMask = 1 << 0;
pub const H264_DISCONTINUITY_TIMESTAMP: H264DiscontinuityMask = 1 << 1;
pub const H264_DISCONTINUITY_SEQUENCE: H264DiscontinuityMask = 1 << 2;

/// Reason an H.264 forwarding access unit was rejected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum H264RejectReason {
    Malformed = 0,
    Capacity = 1,
    Discontinuity = 2,
    Idle = 3,
    Age = 4,
}

/// Output of [`H264ForwardFrame::push`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct H264ForwardResult {
    pub packets: Vec<RtpPacket>,
    pub keyframe: bool,
    pub lost: bool,
}

type RejectHook = Box<dyn FnMut(H264RejectReason, H264DiscontinuityMask) + Send>;

/// Assembles complete H.264 RTP access units and checks in-band SPS+PPS before
/// IDR without decoding or mutating payloads (`h264_forward.go`).
pub struct H264ForwardFrame {
    encrypted: bool,
    observed: bool,
    last_ssrc: u32,
    last_sequence: u16,
    packets: Vec<RtpPacket>,
    bytes: usize,
    started: Time,
    last_packet: Time,
    on_reject: Option<RejectHook>,
    ssrc: u32,
    timestamp: u32,
    sequence: u16,
    fragment: u8,
    sps: bool,
    pps: bool,
    idr: bool,
    nals: usize,
    configuration_before_idr: bool,
    rejected: bool,
    rejected_ssrc: u32,
    rejected_timestamp: u32,
}

impl Default for H264ForwardFrame {
    fn default() -> Self {
        Self::new(false)
    }
}

impl H264ForwardFrame {
    /// Creates a new H.264 forwarding frame assembler. When `encrypted` is
    /// true, NAL type 14 (LiveKit temporal prefix) is permitted.
    pub fn new(encrypted: bool) -> Self {
        Self {
            encrypted,
            observed: false,
            last_ssrc: 0,
            last_sequence: 0,
            packets: Vec::new(),
            bytes: 0,
            started: Time::default(),
            last_packet: Time::default(),
            on_reject: None,
            ssrc: 0,
            timestamp: 0,
            sequence: 0,
            fragment: 0,
            sps: false,
            pps: false,
            idr: false,
            nals: 0,
            configuration_before_idr: false,
            rejected: false,
            rejected_ssrc: 0,
            rejected_timestamp: 0,
        }
    }

    /// Installs a rejection observer callback.
    pub fn with_on_reject<F>(mut self, f: F) -> Self
    where
        F: FnMut(H264RejectReason, H264DiscontinuityMask) + Send + 'static,
    {
        self.on_reject = Some(Box::new(f));
        self
    }

    /// Number of currently buffered packets in an unfinished unit.
    pub fn buffered_packets(&self) -> usize {
        self.packets.len()
    }

    /// Number of currently buffered bytes in an unfinished unit.
    pub fn buffered_bytes(&self) -> usize {
        self.bytes
    }

    /// Aborts any in-progress access unit on a dispatch discontinuity while
    /// preserving the rejection observer hook.
    pub fn abort_discontinuity(&mut self) {
        if !self.packets.is_empty() {
            self.reject(H264RejectReason::Discontinuity);
        } else {
            self.clear_unit();
        }
    }

    /// Resets frame state while preserving the rejection observer hook.
    pub fn reset_keep_hook(&mut self) {
        self.observed = false;
        self.last_ssrc = 0;
        self.last_sequence = 0;
        self.rejected = false;
        self.rejected_ssrc = 0;
        self.rejected_timestamp = 0;
        self.clear_unit();
    }

    /// Quarantines `(ssrc, timestamp)` across a rejected codec transition while
    /// preserving the rejection observer hook.
    pub fn quarantine(&mut self, ssrc: u32, timestamp: u32) {
        self.reset_keep_hook();
        self.rejected = true;
        self.rejected_ssrc = ssrc;
        self.rejected_timestamp = timestamp;
    }

    /// Resets frame state on an admitted codec change, quarantining any
    /// unfinished access unit while preserving the rejection observer hook.
    pub fn reset_on_codec_change(&mut self) {
        let prev = if !self.packets.is_empty() {
            Some((self.ssrc, self.timestamp))
        } else {
            None
        };
        self.reset_keep_hook();
        if let Some((ssrc, ts)) = prev {
            self.rejected = true;
            self.rejected_ssrc = ssrc;
            self.rejected_timestamp = ts;
        }
    }

    fn clear_unit(&mut self) {
        self.packets.clear();
        self.bytes = 0;
        self.started = Time::default();
        self.last_packet = Time::default();
        self.ssrc = 0;
        self.timestamp = 0;
        self.sequence = 0;
        self.fragment = 0;
        self.sps = false;
        self.pps = false;
        self.idr = false;
        self.nals = 0;
        self.configuration_before_idr = false;
    }

    fn reject(&mut self, reason: H264RejectReason) {
        self.reject_observed(reason, 0);
    }

    fn reject_observed(&mut self, reason: H264RejectReason, mask: H264DiscontinuityMask) {
        if let Some(cb) = &mut self.on_reject {
            cb(reason, mask);
        }
        self.rejected = true;
        self.rejected_ssrc = self.ssrc;
        self.rejected_timestamp = self.timestamp;
        self.clear_unit();
    }

    fn expired(&self, now: Time) -> Option<H264RejectReason> {
        if now.sub(self.started) > H264_FORWARD_MAX_WAIT {
            return Some(H264RejectReason::Age);
        }
        if now.sub(self.last_packet) > H264_FORWARD_IDLE_WAIT {
            return Some(H264RejectReason::Idle);
        }
        None
    }

    fn nal(&mut self, header: u8) -> bool {
        if header & 0x80 != 0 || self.nals >= H264_ACCESS_UNIT_NALS {
            return false;
        }
        self.nals += 1;
        match header & 31 {
            14 => {
                if !self.encrypted {
                    return false;
                }
            }
            1 | 6 | 9 | 12 => {}
            5 => {
                if !self.idr {
                    self.configuration_before_idr = self.sps && self.pps;
                }
                self.idr = true;
            }
            7 => self.sps = true,
            8 => self.pps = true,
            _ => return false,
        }
        true
    }

    /// Pushes one ordered RTP packet into the access-unit assembler.
    /// Clones buffered packets so the caller may reuse its buffers.
    pub fn push(&mut self, p: &RtpPacket, now: Time) -> H264ForwardResult {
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

    fn push_inner(&mut self, p: &RtpPacket, now: Time) -> H264ForwardResult {
        let mut lost = false;
        if !self.packets.is_empty()
            && let Some(reason) = self.expired(now)
        {
            self.reject(reason);
            lost = true;
        }

        if is_video_padding(p) {
            if self.packets.is_empty() {
                return H264ForwardResult {
                    packets: vec![p.clone()],
                    keyframe: false,
                    lost,
                };
            }
            if p.header.ssrc == self.ssrc
                && p.header.sequence_number == self.sequence.wrapping_add(1)
            {
                let size = p.marshal_size();
                if size > H264_ACCESS_UNIT_BYTES - self.bytes
                    || self.packets.len() >= H264_ACCESS_UNIT_PACKETS
                {
                    self.reject(H264RejectReason::Capacity);
                    return H264ForwardResult {
                        packets: Vec::new(),
                        keyframe: false,
                        lost: true,
                    };
                }
                self.sequence = p.header.sequence_number;
                self.bytes += size;
                self.packets.push(p.clone());
            }
            return H264ForwardResult {
                packets: Vec::new(),
                keyframe: false,
                lost,
            };
        }

        if !self.packets.is_empty()
            && (p.header.ssrc != self.ssrc
                || p.header.timestamp != self.timestamp
                || p.header.sequence_number != self.sequence.wrapping_add(1))
        {
            let mut mask = 0u8;
            if p.header.ssrc != self.ssrc {
                mask |= H264_DISCONTINUITY_SSRC;
            }
            if p.header.timestamp != self.timestamp {
                mask |= H264_DISCONTINUITY_TIMESTAMP;
            }
            if p.header.sequence_number != self.sequence.wrapping_add(1) {
                mask |= H264_DISCONTINUITY_SEQUENCE;
            }
            self.reject_observed(H264RejectReason::Discontinuity, mask);
            lost = true;
        }

        if self.rejected
            && p.header.ssrc == self.rejected_ssrc
            && p.header.timestamp == self.rejected_timestamp
        {
            return H264ForwardResult {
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

        let size = p.marshal_size();
        if size > H264_ACCESS_UNIT_BYTES - self.bytes
            || self.packets.len() >= H264_ACCESS_UNIT_PACKETS
        {
            self.reject(H264RejectReason::Capacity);
            return H264ForwardResult {
                packets: Vec::new(),
                keyframe: false,
                lost: true,
            };
        }

        if p.payload.len() < 2 || p.payload[0] & 0x80 != 0 {
            self.reject(H264RejectReason::Malformed);
            return H264ForwardResult {
                packets: Vec::new(),
                keyframe: false,
                lost: true,
            };
        }

        self.last_packet = now;
        self.sequence = p.header.sequence_number;
        self.bytes += size;

        match p.payload[0] & 31 {
            24 => {
                if self.fragment != 0 {
                    self.reject(H264RejectReason::Malformed);
                    return H264ForwardResult {
                        packets: Vec::new(),
                        keyframe: false,
                        lost: true,
                    };
                }
                let mut data = &p.payload[1..];
                while !data.is_empty() {
                    if data.len() < 2 {
                        self.reject(H264RejectReason::Malformed);
                        return H264ForwardResult {
                            packets: Vec::new(),
                            keyframe: false,
                            lost: true,
                        };
                    }
                    let nal_size = usize::from(u16::from_be_bytes([data[0], data[1]]));
                    data = &data[2..];
                    if nal_size < 2 || nal_size > data.len() || !self.nal(data[0]) {
                        self.reject(H264RejectReason::Malformed);
                        return H264ForwardResult {
                            packets: Vec::new(),
                            keyframe: false,
                            lost: true,
                        };
                    }
                    data = &data[nal_size..];
                }
            }
            28 => {
                let header = (p.payload[0] & 0xe0) | (p.payload[1] & 31);
                let start = p.payload[1] & 0x80 != 0;
                let end = p.payload[1] & 0x40 != 0;
                if start {
                    if end || self.fragment != 0 || !self.nal(header) {
                        self.reject(H264RejectReason::Malformed);
                        return H264ForwardResult {
                            packets: Vec::new(),
                            keyframe: false,
                            lost: true,
                        };
                    }
                    self.fragment = header;
                } else if self.fragment == 0 || self.fragment != header {
                    self.reject(H264RejectReason::Malformed);
                    return H264ForwardResult {
                        packets: Vec::new(),
                        keyframe: false,
                        lost: true,
                    };
                }
                if end {
                    self.fragment = 0;
                }
            }
            _ => {
                if self.fragment != 0 || !self.nal(p.payload[0]) {
                    self.reject(H264RejectReason::Malformed);
                    return H264ForwardResult {
                        packets: Vec::new(),
                        keyframe: false,
                        lost: true,
                    };
                }
            }
        }

        self.packets.push(p.clone());
        if !p.header.marker {
            return H264ForwardResult {
                packets: Vec::new(),
                keyframe: false,
                lost,
            };
        }
        if self.fragment != 0 {
            self.reject(H264RejectReason::Malformed);
            return H264ForwardResult {
                packets: Vec::new(),
                keyframe: false,
                lost: true,
            };
        }

        let packets = std::mem::take(&mut self.packets);
        let keyframe = self.configuration_before_idr && self.idr;
        self.clear_unit();
        H264ForwardResult {
            packets,
            keyframe,
            lost,
        }
    }
}
