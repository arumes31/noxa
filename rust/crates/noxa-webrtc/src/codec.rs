//! Codec admission, capability masks, VP8/H.264 dimension bounds inspection,
//! and VP8/H.264/H.265/audio continuity translation (`video_bounds.go`,
//! `h264_bounds.go`, `h264_syntax.go`, `h264_encrypted.go`,
//! `h264_profile_admission.go`, `h265_codec_admission.go`,
//! `video_codec_selection.go`, `video_codec.go`, `video_continuity.go`,
//! `audio_continuity.go`).

use std::collections::HashMap;
use std::fmt;

use noxa_gocompat_time::Time;

use crate::h264_forward::{
    H264_ACCESS_UNIT_BYTES, H264_ACCESS_UNIT_NALS, H264_ACCESS_UNIT_PACKETS, H264_ACCESS_UNIT_WAIT,
    H264_PARAMETER_BYTES,
};
use crate::h265_forward::h265_unit_vcl_type;
use crate::media_timing::TIMING_PRESERVE_MAX_STEP;
use crate::rtp::{
    MIME_TYPE_H264, MIME_TYPE_H265, MIME_TYPE_RTX, MIME_TYPE_VP8, RtpCodecCapability,
    RtpCodecParameters, RtpPacket, SECOND, h264_emulation_prevention_remove, is_video_padding,
    parse_vp8_descriptor, rtp_sequence_delta,
};

/// Codec capability bitmask bits (`video_codec_selection.go`).
pub const VIDEO_CODEC_VP8: u8 = 1 << 0;
pub const VIDEO_CODEC_H264: u8 = 1 << 1;
pub const VIDEO_CODEC_H265: u8 = 1 << 2;

/// Encoded frame dimension bounds; `(0, 0)` means unlimited (`video_bounds.go`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct VideoBounds {
    pub width: i32,
    pub height: i32,
}

impl VideoBounds {
    pub fn is_zero(self) -> bool {
        self.width == 0 && self.height == 0
    }

    pub fn validate(self) -> Result<(), &'static str> {
        if self.is_zero() {
            return Ok(());
        }
        if self.width < 1 || self.height < 1 || self.width > 16383 || self.height > 16383 {
            return Err("video dimensions must both be zero or between 1 and 16383");
        }
        Ok(())
    }
}

/// Error returned when an H.264 access unit violates syntax or dimension bounds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct H264BoundsError;

impl fmt::Display for H264BoundsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "invalid, incomplete or out-of-bounds H.264 access unit")
    }
}

impl std::error::Error for H264BoundsError {}

/// Extracts a single unambiguous `name=value` parameter from an SDP `fmtp` line
/// without allocating (`h264_profile_admission.go`).
pub fn single_format_parameter<'a>(mut line: &'a str, name: &str) -> Option<&'a str> {
    let mut found: Option<&'a str> = None;
    while !line.is_empty() {
        let (parameter, rest) = match line.split_once(';') {
            Some((p, r)) => (p, r),
            None => (line, ""),
        };
        line = rest;
        let trimmed = parameter.trim();
        let (key, candidate) = match trimmed.split_once('=') {
            Some((k, v)) => (k.trim(), Some(v.trim())),
            None => (trimmed, None),
        };
        if !key.eq_ignore_ascii_case(name) {
            continue;
        }
        if found.is_some() {
            return None;
        }
        let value = candidate?;
        found = Some(value);
    }
    found
}

/// Checks whether `codec` is an admitted H.264 Baseline 4200xx mode 1 90 kHz
/// codec (`h264_profile_admission.go`).
pub fn admitted_h264_codec(codec: &RtpCodecCapability) -> bool {
    if !codec.mime_type.eq_ignore_ascii_case(MIME_TYPE_H264) || codec.clock_rate != 90_000 {
        return false;
    }
    let Some(mode) = single_format_parameter(&codec.sdp_fmtp_line, "packetization-mode") else {
        return false;
    };
    if mode != "1" {
        return false;
    }
    let Some(profile) = single_format_parameter(&codec.sdp_fmtp_line, "profile-level-id") else {
        return false;
    };
    if profile.len() != 6 || !profile[..4].eq_ignore_ascii_case("4200") {
        return false;
    }
    profile.as_bytes()[4..6]
        .iter()
        .all(|b| b.is_ascii_hexdigit())
}

/// Parses an RTX `apt=<pt>` payload type when unambiguous (`h264_profile_admission.go`).
pub fn repair_format_payload(codec: &RtpCodecCapability) -> Option<u8> {
    let apt = single_format_parameter(&codec.sdp_fmtp_line, "apt")?;
    if apt.is_empty() || codec.clock_rate != 90_000 || !apt.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let pt: u8 = apt.parse().ok()?;
    if pt <= 127 { Some(pt) } else { None }
}

/// Reports whether `level` is a valid HEVC `level-id` (`h265_codec_admission.go`).
pub fn valid_hevc_level(level: u8) -> bool {
    matches!(
        level,
        30 | 60 | 63 | 90 | 93 | 120 | 123 | 150 | 153 | 156 | 180 | 183 | 186
    )
}

/// Admits Main 8-bit, Main tier, SRST without DONL H.265 codecs and returns
/// their validated `level-id` (`h265_codec_admission.go`).
pub fn admitted_h265_level(codec: &RtpCodecCapability) -> Option<u8> {
    if !codec.mime_type.eq_ignore_ascii_case(MIME_TYPE_H265)
        || codec.clock_rate != 90_000
        || codec.sdp_fmtp_line.len() > 512
    {
        return None;
    }
    let mut line = codec.sdp_fmtp_line.as_str();
    let mut seen = 0u8;
    let mut level = 0u8;
    loop {
        let (field, rest, more) = match line.split_once(';') {
            Some((f, r)) => (f, r, true),
            None => (line, "", false),
        };
        let (k, v) = field.trim().split_once('=')?;
        let key = k.trim();
        let value = v.trim();
        if key.is_empty() || value.is_empty() {
            return None;
        }
        let bit = if key.eq_ignore_ascii_case("profile-id") {
            if value != "1" {
                return None;
            }
            1u8
        } else if key.eq_ignore_ascii_case("tier-flag") {
            if value != "0" {
                return None;
            }
            2u8
        } else if key.eq_ignore_ascii_case("tx-mode") {
            if value != "SRST" {
                return None;
            }
            4u8
        } else if key.eq_ignore_ascii_case("sprop-max-don-diff") {
            if value != "0" {
                return None;
            }
            8u8
        } else if key.eq_ignore_ascii_case("interop-constraints") {
            if value.len() != 12 || !value.bytes().all(|b| b.is_ascii_hexdigit()) {
                return None;
            }
            16u8
        } else if key.eq_ignore_ascii_case("level-id") {
            let bytes = value.as_bytes();
            if !(2..=3).contains(&bytes.len())
                || bytes[0] == b'0'
                || !bytes.iter().all(|b| b.is_ascii_digit())
            {
                return None;
            }
            let parsed: u8 = value.parse().ok()?;
            if !valid_hevc_level(parsed) {
                return None;
            }
            level = parsed;
            32u8
        } else {
            return None;
        };
        if seen & bit != 0 {
            return None;
        }
        seen |= bit;
        if !more {
            break;
        }
        line = rest;
    }
    if seen & 32 != 0 { Some(level) } else { None }
}

/// Filters a codec parameter list to admitted primary codecs and their
/// unambiguous RTX companions (`h264_profile_admission.go`).
pub fn admitted_video_formats(
    codecs: &[RtpCodecParameters],
    vp8_only: bool,
) -> Vec<RtpCodecParameters> {
    let mut counts: HashMap<u8, usize> = HashMap::with_capacity(codecs.len());
    for codec in codecs {
        *counts.entry(codec.payload_type).or_insert(0) += 1;
    }
    let mut primary: HashMap<u8, bool> = HashMap::with_capacity(codecs.len());
    for codec in codecs {
        if counts.get(&codec.payload_type).copied().unwrap_or(0) != 1 {
            continue;
        }
        let mime = &codec.capability.mime_type;
        if mime.eq_ignore_ascii_case(MIME_TYPE_RTX) {
            continue;
        }
        if vp8_only && !mime.eq_ignore_ascii_case(MIME_TYPE_VP8) {
            continue;
        }
        if mime.eq_ignore_ascii_case(MIME_TYPE_H264) && !admitted_h264_codec(&codec.capability) {
            continue;
        }
        if mime.eq_ignore_ascii_case(MIME_TYPE_H265) {
            primary.insert(
                codec.payload_type,
                admitted_h265_level(&codec.capability).is_some(),
            );
        } else {
            primary.insert(codec.payload_type, true);
        }
    }
    let mut retained = Vec::with_capacity(codecs.len());
    for codec in codecs {
        if counts.get(&codec.payload_type).copied().unwrap_or(0) != 1 {
            continue;
        }
        if codec
            .capability
            .mime_type
            .eq_ignore_ascii_case(MIME_TYPE_RTX)
        {
            if let Some(apt) = repair_format_payload(&codec.capability)
                && primary.get(&apt).copied().unwrap_or(false)
            {
                retained.push(codec.clone());
            }
        } else if primary.get(&codec.payload_type).copied().unwrap_or(false) {
            retained.push(codec.clone());
        }
    }
    retained
}

/// Validates and converts client-declared codec names to a capability bitmask
/// (`video_codec_selection.go`).
pub fn video_codec_capabilities(codecs: &[&str]) -> Option<u8> {
    if codecs.is_empty() {
        return Some(VIDEO_CODEC_VP8);
    }
    if codecs.len() > 3 {
        return None;
    }
    let mut mask = 0u8;
    for &codec in codecs {
        let bit = match codec {
            "vp8" => VIDEO_CODEC_VP8,
            "h264" => VIDEO_CODEC_H264,
            "h265" => VIDEO_CODEC_H265,
            _ => return None,
        };
        if mask & bit != 0 {
            return None;
        }
        mask |= bit;
    }
    if mask & VIDEO_CODEC_VP8 != 0 {
        Some(mask)
    } else {
        None
    }
}

/// Validates codec list + HEVC level combination (`video_codec_selection.go`).
pub fn video_format_capabilities(codecs: &[&str], level: u8) -> Option<u8> {
    let mask = video_codec_capabilities(codecs)?;
    if (mask & VIDEO_CODEC_H265 != 0 && !valid_hevc_level(level))
        || (mask & VIDEO_CODEC_H265 == 0 && level != 0)
    {
        return None;
    }
    Some(mask)
}

/// Reports whether two video codec capabilities match (`video_codec.go`).
pub fn same_video_codec(a: &RtpCodecCapability, b: &RtpCodecCapability) -> bool {
    a.mime_type.eq_ignore_ascii_case(&b.mime_type)
        && a.clock_rate == b.clock_rate
        && a.sdp_fmtp_line == b.sdp_fmtp_line
}

/// Per-layer VP8 dimension bounds inspector (`video_bounds.go`).
#[derive(Debug, Default)]
pub struct Vp8BoundsInspector {
    bounds: VideoBounds,
    known: bool,
    frame: bool,
    seen: bool,
    timestamp: u32,
    sequence: u16,
}

impl Vp8BoundsInspector {
    pub fn new(bounds: VideoBounds) -> Self {
        Self {
            bounds,
            ..Self::default()
        }
    }

    pub fn stale(&self, pkt: &RtpPacket) -> bool {
        self.seen && rtp_sequence_delta(pkt.header.sequence_number, self.sequence) <= 0
    }

    pub fn accept(&mut self, pkt: &RtpPacket) -> bool {
        if self.bounds.validate().is_err() {
            self.known = false;
            self.frame = false;
            return false;
        }
        if self.stale(pkt) {
            return false;
        }
        if self.seen && pkt.header.sequence_number != self.sequence.wrapping_add(1) {
            self.known = false;
            self.frame = false;
        }
        self.sequence = pkt.header.sequence_number;
        self.seen = true;
        if is_video_padding(pkt) {
            return true;
        }
        let Some((descriptor, data)) = parse_vp8_descriptor(&pkt.payload) else {
            self.known = false;
            self.frame = false;
            return false;
        };
        if data.is_empty() {
            self.known = false;
            self.frame = false;
            return false;
        }
        if descriptor.s == 1 && descriptor.pid == 0 {
            self.frame = false;
            self.timestamp = pkt.header.timestamp;
            if data.len() < 3 || ((data[0] >> 1) & 7) > 3 {
                self.known = false;
                return false;
            }
            if data[0] & 1 == 0 {
                self.known = false;
                if data.len() < 10 || data[3] != 0x9d || data[4] != 1 || data[5] != 0x2a {
                    return false;
                }
                let width = i32::from(u16::from_le_bytes([data[6], data[7]]));
                let height = i32::from(u16::from_le_bytes([data[8], data[9]]));
                if width < 1
                    || height < 1
                    || width > self.bounds.width
                    || height > self.bounds.height
                {
                    return false;
                }
                self.known = true;
            }
            self.frame = self.known;
        } else if !self.frame || self.timestamp != pkt.header.timestamp {
            self.known = false;
            self.frame = false;
            return false;
        }
        let allowed = self.frame && self.known;
        if pkt.header.marker {
            self.frame = false;
        }
        allowed
    }
}

/// Checked bitstream reader for H.264 RBSP syntax (`h264_syntax.go`).
#[derive(Clone)]
struct H264Bits<'a> {
    data: &'a [u8],
    pos: usize,
    failed: bool,
}

impl<'a> H264Bits<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self {
            data,
            pos: 0,
            failed: false,
        }
    }

    fn read(&mut self, n: usize) -> u32 {
        if self.failed || n > 32 || n > self.data.len() * 8 - self.pos {
            self.failed = true;
            return 0;
        }
        let mut value = 0u32;
        for _ in 0..n {
            let bit = u32::from((self.data[self.pos / 8] >> (7 - self.pos % 8)) & 1);
            value = (value << 1) | bit;
            self.pos += 1;
        }
        value
    }

    fn ue(&mut self, maximum: u32) -> u32 {
        let mut zeros = 0usize;
        while !self.failed && self.read(1) == 0 {
            zeros += 1;
            if zeros >= 32 {
                self.failed = true;
                return 0;
            }
        }
        let base = (1u32 << zeros) - 1;
        let suffix = self.read(zeros);
        let value = base.wrapping_add(suffix);
        if value > maximum {
            self.failed = true;
        }
        value
    }

    fn se(&mut self, minimum: i32, maximum: i32) -> i32 {
        let u = self.ue(u32::MAX - 1);
        let value = if u & 1 != 0 {
            (u >> 1) as i32 + 1
        } else {
            -((u >> 1) as i32)
        };
        if value < minimum || value > maximum {
            self.failed = true;
        }
        value
    }

    fn more(&self) -> bool {
        let n = self.data.len() * 8 - self.pos;
        if self.failed || n == 0 {
            return false;
        }
        if n > 8 {
            return true;
        }
        let mut copy = self.clone();
        copy.read(n) != (1u32 << (n - 1))
    }

    fn end(&mut self) -> bool {
        let n = self.data.len() * 8 - self.pos;
        !self.failed && n > 0 && n <= 8 && self.read(n) == (1u32 << (n - 1))
    }
}

fn read_h264_vui(r: &mut H264Bits<'_>) {
    if r.read(1) != 0 && r.read(8) == 255 {
        r.read(16);
        r.read(16);
    }
    if r.read(1) != 0 {
        r.read(1);
    }
    if r.read(1) != 0 {
        r.read(3);
        r.read(1);
        if r.read(1) != 0 {
            r.read(24);
        }
    }
    if r.read(1) != 0 {
        r.ue(5);
        r.ue(5);
    }
    if r.read(1) != 0 {
        let tick = r.read(32);
        let scale = r.read(32);
        if tick == 0 || scale == 0 {
            r.failed = true;
        }
        r.read(1);
    }
    let nal_hrd = r.read(1) != 0;
    if nal_hrd {
        read_h264_hrd(r);
    }
    let vcl_hrd = r.read(1) != 0;
    if vcl_hrd {
        read_h264_hrd(r);
    }
    if nal_hrd || vcl_hrd {
        r.read(1);
    }
    r.read(1);
    if r.read(1) != 0 {
        r.read(1);
        for _ in 0..4 {
            r.ue(16);
        }
        r.ue(16);
        r.ue(16);
    }
}

fn read_h264_hrd(r: &mut H264Bits<'_>) {
    let count = r.ue(31) + 1;
    r.read(8);
    for _ in 0..count {
        if r.failed {
            break;
        }
        r.ue(u32::MAX - 1);
        r.ue(u32::MAX - 1);
        r.read(1);
    }
    r.read(20);
}

/// Preflight-validates every variable-width field of a Baseline H.264 SPS
/// (`h264_syntax.go`).
pub fn preflight_h264_sps(nal: &[u8]) -> bool {
    if nal.is_empty() {
        return false;
    }
    let rbsp = h264_emulation_prevention_remove(&nal[1..]);
    let mut r = H264Bits::new(&rbsp);
    r.read(24);
    r.ue(31);
    r.ue(12);
    match r.ue(2) {
        0 => {
            r.ue(12);
        }
        1 => {
            r.read(1);
            r.se(-2_147_483_647, 2_147_483_647);
            r.se(-2_147_483_647, 2_147_483_647);
            let count = r.ue(255);
            for _ in 0..count {
                if r.failed {
                    break;
                }
                r.se(-2_147_483_647, 2_147_483_647);
            }
        }
        _ => {}
    }
    r.ue(16);
    r.read(1);
    r.ue(1023);
    r.ue(1023);
    if r.read(1) != 1 {
        return false;
    }
    r.read(1);
    if r.read(1) != 0 {
        for _ in 0..4 {
            r.ue(8192);
        }
    }
    if r.read(1) != 0 {
        read_h264_vui(&mut r);
    }
    r.end()
}

/// Validated Baseline H.264 SPS (`h264_bounds.go`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct H264Sps {
    pub raw: Vec<u8>,
    pub width: i32,
    pub height: i32,
    pub macroblocks: usize,
    pub id: u32,
    pub log2_max_frame_num_minus4: u32,
    pub pic_order_cnt_type: u32,
    pub log2_max_pic_order_cnt_lsb_minus4: u32,
    pub delta_pic_order_always_zero_flag: bool,
}

/// Validated Constrained Baseline H.264 PPS (`h264_bounds.go`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct H264Pps {
    pub raw: Vec<u8>,
    pub sps: u32,
    pub bottom_poc: bool,
    pub deblocking: bool,
    pub initial_qp: i32,
}

/// Parsed picture-identifying fields of an H.264 slice header (`h264_syntax.go`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct H264Picture {
    pub frame_num: u32,
    pub idr_id: u32,
    pub poc_lsb: u32,
    pub delta_bottom: i32,
    pub delta0: i32,
    pub delta1: i32,
    pub reference: bool,
}

/// Parsed H.264 slice header (`h264_syntax.go`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct H264Slice {
    pub pps: u32,
    pub first_mb: u32,
    pub key: bool,
    pub picture: H264Picture,
}

/// Validated H.264 access unit emitted by [`H264BoundsInspector`] (`h264_bounds.go`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct H264AccessUnit {
    pub packets: Vec<RtpPacket>,
    pub configuration: Vec<Vec<u8>>,
    pub keyframe: bool,
    pub width: i32,
    pub height: i32,
}

/// Parses and validates a Constrained Baseline H.264 SPS against `bounds`
/// (`h264_bounds.go`).
pub fn parse_h264_sps(nal: &[u8], bounds: VideoBounds) -> Result<(u32, H264Sps), H264BoundsError> {
    bounds.validate().map_err(|_| H264BoundsError)?;
    if nal.len() < 5
        || nal.len() > H264_PARAMETER_BYTES
        || nal[0] & 0x80 != 0
        || (nal[0] & 31) != 7
        || nal[0] & 0x60 == 0
        || nal[1] != 66
        || nal[2] & 0x40 == 0
        || nal[2] & 3 != 0
    {
        return Err(H264BoundsError);
    }
    let rbsp = h264_emulation_prevention_remove(&nal[1..]);
    let mut r = H264Bits::new(&rbsp);
    r.read(24);
    let id = r.ue(31);
    let log2_max_frame_num_minus4 = r.ue(12);
    let pic_order_cnt_type = r.ue(2);
    let mut log2_max_pic_order_cnt_lsb_minus4 = 0u32;
    let mut delta_pic_order_always_zero_flag = false;
    match pic_order_cnt_type {
        0 => {
            log2_max_pic_order_cnt_lsb_minus4 = r.ue(12);
        }
        1 => {
            delta_pic_order_always_zero_flag = r.read(1) != 0;
            r.se(-2_147_483_647, 2_147_483_647);
            r.se(-2_147_483_647, 2_147_483_647);
            let count = r.ue(255);
            for _ in 0..count {
                if r.failed {
                    break;
                }
                r.se(-2_147_483_647, 2_147_483_647);
            }
        }
        _ => {}
    }
    r.ue(16);
    r.read(1);
    let pic_width_in_mbs_minus1 = r.ue(1023);
    let pic_height_in_map_units_minus1 = r.ue(1023);
    if r.read(1) != 1 {
        return Err(H264BoundsError);
    }
    r.read(1);
    let cropping = if r.read(1) != 0 {
        Some([r.ue(8192), r.ue(8192), r.ue(8192), r.ue(8192)])
    } else {
        None
    };
    if r.read(1) != 0 {
        read_h264_vui(&mut r);
    }
    if !r.end() || id > 31 {
        return Err(H264BoundsError);
    }
    let (max_width, max_height) = if bounds.is_zero() {
        (16383u64, 16383u64)
    } else {
        (bounds.width as u64, bounds.height as u64)
    };
    let mut w = (u64::from(pic_width_in_mbs_minus1) + 1) * 16;
    let mut h = (u64::from(pic_height_in_map_units_minus1) + 1) * 16;
    if w > 16384 || h > 16384 || w > max_width.div_ceil(16) * 16 || h > max_height.div_ceil(16) * 16
    {
        return Err(H264BoundsError);
    }
    let blocks = (w / 16) * (h / 16);
    if blocks > 1024 * 1024 {
        return Err(H264BoundsError);
    }
    let macroblocks = blocks as usize;
    if let Some([left, right, top, bottom]) = cropping {
        let x = (u64::from(left) + u64::from(right)) * 2;
        let y = (u64::from(top) + u64::from(bottom)) * 2;
        if x >= w || y >= h {
            return Err(H264BoundsError);
        }
        w -= x;
        h -= y;
    }
    if w == 0 || h == 0 || w > 16384 || h > 16384 || w > max_width || h > max_height {
        return Err(H264BoundsError);
    }
    Ok((
        id,
        H264Sps {
            raw: nal.to_vec(),
            width: w as i32,
            height: h as i32,
            macroblocks,
            id,
            log2_max_frame_num_minus4,
            pic_order_cnt_type,
            log2_max_pic_order_cnt_lsb_minus4,
            delta_pic_order_always_zero_flag,
        },
    ))
}

/// Parses and validates a Constrained Baseline H.264 PPS (`h264_syntax.go`).
pub fn parse_h264_pps(nal: &[u8]) -> Result<(u32, H264Pps), H264BoundsError> {
    if nal.len() < 2
        || nal.len() > H264_PARAMETER_BYTES
        || nal[0] & 0x80 != 0
        || (nal[0] & 31) != 8
        || nal[0] & 0x60 == 0
    {
        return Err(H264BoundsError);
    }
    let rbsp = h264_emulation_prevention_remove(&nal[1..]);
    let mut r = H264Bits::new(&rbsp);
    let id = r.ue(255);
    let sps = r.ue(31);
    if r.read(1) != 0 {
        return Err(H264BoundsError);
    }
    let bottom_poc = r.read(1) != 0;
    if r.ue(0) != 0 {
        return Err(H264BoundsError);
    }
    r.ue(31);
    r.ue(31);
    if r.read(1) != 0 || r.read(2) != 0 {
        return Err(H264BoundsError);
    }
    let initial_qp = 26 + r.se(-26, 25);
    r.se(-26, 25);
    r.se(-12, 12);
    let deblocking = r.read(1) != 0;
    r.read(1);
    if r.read(1) != 0 {
        return Err(H264BoundsError);
    }
    if r.more() {
        if r.read(2) != 0 {
            return Err(H264BoundsError);
        }
        r.se(-12, 12);
    }
    if !r.end() {
        return Err(H264BoundsError);
    }
    Ok((
        id,
        H264Pps {
            raw: nal.to_vec(),
            sps,
            bottom_poc,
            deblocking,
            initial_qp,
        },
    ))
}

/// Parses and validates a supported H.264 slice header (`h264_syntax.go`).
pub fn parse_h264_slice(
    nal: &[u8],
    pps_sets: &HashMap<u32, H264Pps>,
    sps_sets: &HashMap<u32, H264Sps>,
) -> Result<H264Slice, H264BoundsError> {
    if nal.len() < 2 {
        return Err(H264BoundsError);
    }
    let end = nal.len().min(H264_PARAMETER_BYTES + 1);
    let rbsp = h264_emulation_prevention_remove(&nal[1..end]);
    let mut r = H264Bits::new(&rbsp);
    let mut out = H264Slice {
        first_mb: r.ue(1024 * 1024 - 1),
        key: (nal[0] & 31) == 5,
        ..H264Slice::default()
    };
    let typ = r.ue(9) % 5;
    if typ != 0 && typ != 2 {
        return Err(H264BoundsError);
    }
    out.pps = r.ue(255);
    let pps = pps_sets.get(&out.pps).ok_or(H264BoundsError)?;
    let sps = sps_sets.get(&pps.sps).ok_or(H264BoundsError)?;
    if (out.first_mb as usize) >= sps.macroblocks || (out.key && (typ != 2 || nal[0] & 0x60 == 0)) {
        return Err(H264BoundsError);
    }
    out.picture.frame_num = r.read(sps.log2_max_frame_num_minus4 as usize + 4);
    out.picture.reference = nal[0] & 0x60 != 0;
    if out.key {
        if out.picture.frame_num != 0 {
            return Err(H264BoundsError);
        }
        out.picture.idr_id = r.ue(65535);
    }
    if sps.pic_order_cnt_type == 0 {
        out.picture.poc_lsb = r.read(sps.log2_max_pic_order_cnt_lsb_minus4 as usize + 4);
        if pps.bottom_poc {
            out.picture.delta_bottom = r.se(-2_147_483_647, 2_147_483_647);
        }
    } else if sps.pic_order_cnt_type == 1 && !sps.delta_pic_order_always_zero_flag {
        out.picture.delta0 = r.se(-2_147_483_647, 2_147_483_647);
        if pps.bottom_poc {
            out.picture.delta1 = r.se(-2_147_483_647, 2_147_483_647);
        }
    }
    if typ == 0 {
        if r.read(1) != 0 {
            r.ue(31);
        }
        if r.read(1) != 0 {
            for count in 0.. {
                if r.failed || count >= 64 {
                    return Err(H264BoundsError);
                }
                let op = r.ue(3);
                if op == 3 {
                    break;
                }
                r.ue(65535);
            }
        }
    }
    if nal[0] & 0x60 != 0 {
        if out.key {
            r.read(2);
        } else if r.read(1) != 0 {
            for count in 0.. {
                if r.failed || count >= 64 {
                    return Err(H264BoundsError);
                }
                let op = r.ue(6);
                if op == 0 {
                    break;
                }
                if op == 1 || op == 3 {
                    r.ue(65535);
                }
                if op == 2 {
                    r.ue(65535);
                }
                if op == 3 || op == 6 {
                    r.ue(65535);
                }
                if op == 4 {
                    r.ue(65536);
                }
            }
        }
    }
    r.se(-pps.initial_qp, 51 - pps.initial_qp);
    if pps.deblocking && r.ue(2) != 1 {
        r.se(-6, 6);
        r.se(-6, 6);
    }
    if r.failed || !r.more() {
        return Err(H264BoundsError);
    }
    Ok(out)
}

/// Validates a LiveKit H.264 NAL type 14 temporal prefix (`h264_encrypted.go`).
pub fn valid_h264_temporal_prefix(nal: &[u8]) -> bool {
    nal.len() >= 5
        && nal.len() <= 16
        && nal[0] & 0x80 == 0
        && (nal[0] & 31) == 14
        && nal[1] & 0x80 != 0
        && nal[2] == 0x80
        && nal[3] & 0x10 == 0
        && (nal[3] & 3) == 3
        && (nal[3] >> 5) <= 2
}

/// Strict H.264 dimension-policy bounds inspector (`h264_bounds.go`, `h264_encrypted.go`).
#[derive(Debug, Default)]
pub struct H264BoundsInspector {
    encrypted: bool,
    bounds: VideoBounds,
    seen: bool,
    known: bool,
    reference_pps: u32,
    sequence: u16,
    ssrc: u32,
    timestamp: u32,
    started: Time,
    packets: Vec<RtpPacket>,
    nals: Vec<Vec<u8>>,
    fragment: Vec<u8>,
    bytes: usize,
    sps: HashMap<u32, H264Sps>,
    pps: HashMap<u32, H264Pps>,
}

impl H264BoundsInspector {
    pub fn new(bounds: VideoBounds, encrypted: bool) -> Self {
        Self {
            encrypted,
            bounds,
            ..Self::default()
        }
    }

    fn clear_unit(&mut self) {
        self.packets.clear();
        self.nals.clear();
        self.fragment.clear();
        self.bytes = 0;
        self.started = Time::default();
    }

    fn reject(&mut self) -> Result<Option<H264AccessUnit>, H264BoundsError> {
        self.clear_unit();
        self.sps.clear();
        self.pps.clear();
        self.known = false;
        Err(H264BoundsError)
    }

    pub fn push(
        &mut self,
        packet: Option<&RtpPacket>,
        now: Time,
    ) -> Result<Option<H264AccessUnit>, H264BoundsError> {
        if self.bounds.validate().is_err() {
            return self.reject();
        }
        let Some(packet) = packet else {
            return self.reject();
        };
        if self.seen && rtp_sequence_delta(packet.header.sequence_number, self.sequence) <= 0 {
            return Ok(None);
        }
        let gap = self.seen
            && (packet.header.sequence_number != self.sequence.wrapping_add(1)
                || packet.header.ssrc != self.ssrc);
        self.sequence = packet.header.sequence_number;
        self.ssrc = packet.header.ssrc;
        self.seen = true;
        if gap {
            self.clear_unit();
            self.sps.clear();
            self.pps.clear();
            self.known = false;
        }
        if !self.packets.is_empty()
            && ((!is_video_padding(packet) && packet.header.timestamp != self.timestamp)
                || now.sub(self.started) > H264_ACCESS_UNIT_WAIT)
        {
            self.clear_unit();
            self.sps.clear();
            self.pps.clear();
            self.known = false;
        }
        if is_video_padding(packet) {
            return Ok(None);
        }
        let size = packet.marshal_size();
        if packet.payload.is_empty()
            || packet.payload[0] & 0x80 != 0
            || size > H264_ACCESS_UNIT_BYTES - self.bytes
            || self.packets.len() >= H264_ACCESS_UNIT_PACKETS
        {
            return self.reject();
        }
        if self.packets.is_empty() {
            self.timestamp = packet.header.timestamp;
            self.started = now;
        }
        self.bytes += size;
        let payload = &packet.payload;
        match payload[0] & 31 {
            24 => {
                if !self.fragment.is_empty() {
                    return self.reject();
                }
                let mut data = &payload[1..];
                if data.is_empty() {
                    return self.reject();
                }
                while !data.is_empty() {
                    if data.len() < 2 {
                        return self.reject();
                    }
                    let nal_size = usize::from(u16::from_be_bytes([data[0], data[1]]));
                    data = &data[2..];
                    if nal_size == 0 || nal_size > data.len() || !self.add_nal(&data[..nal_size]) {
                        return self.reject();
                    }
                    data = &data[nal_size..];
                }
            }
            28 => {
                if payload.len() < 3 || payload[1] & 0x20 != 0 {
                    return self.reject();
                }
                let start = payload[1] & 0x80 != 0;
                let end = payload[1] & 0x40 != 0;
                let header = (payload[0] & 0xe0) | (payload[1] & 31);
                if (start && end) || (header & 31) == 0 || (header & 31) >= 24 {
                    return self.reject();
                }
                if start {
                    if !self.fragment.is_empty() {
                        return self.reject();
                    }
                    self.fragment = vec![header];
                } else if self.fragment.is_empty() || self.fragment[0] != header {
                    return self.reject();
                }
                self.fragment.extend_from_slice(&payload[2..]);
                if end {
                    let frag = std::mem::take(&mut self.fragment);
                    if !self.add_nal(&frag) {
                        return self.reject();
                    }
                }
            }
            _ => {
                if !self.fragment.is_empty() || !self.add_nal(payload) {
                    return self.reject();
                }
            }
        }
        self.packets.push(packet.clone());
        if !packet.header.marker {
            return Ok(None);
        }
        if !self.fragment.is_empty() {
            return self.reject();
        }
        let unit = match self.finish() {
            Ok(u) => u,
            Err(_) => return self.reject(),
        };
        self.clear_unit();
        Ok(unit)
    }

    fn add_nal(&mut self, nal: &[u8]) -> bool {
        if nal.len() < 2 || nal[0] & 0x80 != 0 || self.nals.len() >= H264_ACCESS_UNIT_NALS {
            return false;
        }
        match nal[0] & 31 {
            14 => {
                if !self.encrypted || !valid_h264_temporal_prefix(nal) {
                    return false;
                }
                self.nals.push(nal.to_vec());
                true
            }
            1 | 5 | 6 | 7 | 8 | 9 | 12 => {
                self.nals.push(nal.to_vec());
                true
            }
            _ => false,
        }
    }

    fn finish(&mut self) -> Result<Option<H264AccessUnit>, H264BoundsError> {
        if self.encrypted {
            return self.finish_encrypted();
        }
        let mut unit: Option<H264AccessUnit> = None;
        let mut picture_pps = 0u32;
        let mut picture = H264Picture::default();
        let mut previous_mb = 0u32;
        let nals = std::mem::take(&mut self.nals);
        for nal in &nals {
            match nal[0] & 31 {
                7 => {
                    if unit.is_some() {
                        return Err(H264BoundsError);
                    }
                    let (id, config) = parse_h264_sps(nal, self.bounds)?;
                    if self.sps.get(&id).map(|s| s.raw.as_slice()) != Some(nal.as_slice()) {
                        self.known = false;
                    }
                    self.sps.insert(id, config);
                }
                8 => {
                    if unit.is_some() || nal.len() > H264_PARAMETER_BYTES || nal[0] & 0x60 == 0 {
                        return Err(H264BoundsError);
                    }
                    let (id, pps) = parse_h264_pps(nal)?;
                    if !self.sps.contains_key(&pps.sps) {
                        return Err(H264BoundsError);
                    }
                    if self.pps.get(&id).map(|p| p.raw.as_slice()) != Some(nal.as_slice()) {
                        self.known = false;
                    }
                    self.pps.insert(id, pps);
                }
                1 | 5 => {
                    let slice = parse_h264_slice(nal, &self.pps, &self.sps)?;
                    let pps_id = slice.pps;
                    let key = slice.key;
                    let pps = self.pps.get(&pps_id).ok_or(H264BoundsError)?;
                    let sps = self.sps.get(&pps.sps).ok_or(H264BoundsError)?;
                    if !key && (!self.known || self.reference_pps != pps_id) {
                        return Err(H264BoundsError);
                    }
                    if let Some(ref existing) = unit {
                        if existing.keyframe != key
                            || picture_pps != pps_id
                            || picture != slice.picture
                            || slice.first_mb <= previous_mb
                        {
                            return Err(H264BoundsError);
                        }
                    } else {
                        if slice.first_mb != 0 {
                            return Err(H264BoundsError);
                        }
                        picture_pps = pps_id;
                        picture = slice.picture;
                        unit = Some(H264AccessUnit {
                            packets: std::mem::take(&mut self.packets),
                            configuration: vec![sps.raw.clone(), pps.raw.clone()],
                            keyframe: key,
                            width: sps.width,
                            height: sps.height,
                        });
                    }
                    previous_mb = slice.first_mb;
                }
                _ => {}
            }
        }
        if unit.is_some() {
            self.known = true;
            self.reference_pps = picture_pps;
        }
        Ok(unit)
    }

    fn finish_encrypted(&mut self) -> Result<Option<H264AccessUnit>, H264BoundsError> {
        let mut unit: Option<H264AccessUnit> = None;
        let mut prefix: Option<Vec<u8>> = None;
        let mut sps_seen = false;
        let mut pps_seen = false;
        let nals = std::mem::take(&mut self.nals);
        for nal in &nals {
            match nal[0] & 31 {
                7 => {
                    if unit.is_some() || sps_seen || nal.len() > H264_PARAMETER_BYTES {
                        return Err(H264BoundsError);
                    }
                    let trimmed = trim_trailing_zeros(nal);
                    let (id, mut config) = parse_h264_sps(trimmed, self.bounds)?;
                    config.raw = nal.clone();
                    if self.sps.get(&id).map(|s| s.raw.as_slice()) != Some(nal.as_slice()) {
                        self.known = false;
                    }
                    self.sps.clear();
                    self.sps.insert(id, config);
                    sps_seen = true;
                }
                8 => {
                    if unit.is_some() || pps_seen || nal.len() > H264_PARAMETER_BYTES {
                        return Err(H264BoundsError);
                    }
                    let trimmed = trim_trailing_zeros(nal);
                    let (id, mut config) = parse_h264_pps(trimmed)?;
                    if !self.sps.contains_key(&config.sps) {
                        return Err(H264BoundsError);
                    }
                    config.raw = nal.clone();
                    if self.pps.get(&id).map(|p| p.raw.as_slice()) != Some(nal.as_slice()) {
                        self.known = false;
                    }
                    self.pps.clear();
                    self.pps.insert(id, config);
                    pps_seen = true;
                }
                14 => {
                    if unit.is_some() || prefix.is_some() || !valid_h264_temporal_prefix(nal) {
                        return Err(H264BoundsError);
                    }
                    prefix = Some(nal.clone());
                }
                1 | 5 => {
                    if unit.is_some()
                        || nal.len() < 32
                        || nal[nal.len() - 2] != 12
                        || nal[nal.len() - 1] > 15
                        || self.pps.len() != 1
                    {
                        return Err(H264BoundsError);
                    }
                    let key = (nal[0] & 31) == 5;
                    if let Some(ref pfx) = prefix
                        && (pfx[1] & 0x40 != 0) != key
                    {
                        return Err(H264BoundsError);
                    }
                    if (key && (!sps_seen || !pps_seen)) || (!key && !self.known) {
                        return Err(H264BoundsError);
                    }
                    let pps = self.pps.values().next().ok_or(H264BoundsError)?;
                    let sps = self.sps.get(&pps.sps).ok_or(H264BoundsError)?;
                    unit = Some(H264AccessUnit {
                        packets: std::mem::take(&mut self.packets),
                        configuration: vec![sps.raw.clone(), pps.raw.clone()],
                        keyframe: key,
                        width: sps.width,
                        height: sps.height,
                    });
                }
                6 | 9 | 12 => {
                    if unit.is_some() {
                        return Err(H264BoundsError);
                    }
                }
                _ => return Err(H264BoundsError),
            }
        }
        if unit.is_some() {
            self.known = true;
        }
        Ok(unit)
    }
}

fn trim_trailing_zeros(mut s: &[u8]) -> &[u8] {
    while s.last() == Some(&0) {
        s = &s[..s.len() - 1];
    }
    s
}

/// Per-subscriber video RTP continuity translator across source/layer/watch
/// switches (`video_continuity.go`, `h264_forward.go`, `h265_forward.go`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VideoContinuity {
    pub seen: bool,
    pub h265_drop_rasl: bool,
    pub h265_drop_unit: bool,
    pub pending_epoch: bool,
    pub ssrc: u32,
    pub sequence: u16,
    pub sequence_offset: u16,
    pub media_sequence: u16,
    pub timestamp: u32,
    pub timestamp_offset: u32,
    pub picture: u16,
    pub picture_input: u16,
    pub tl0: u8,
    pub tl0_offset: u8,
    pub key: u8,
    pub key_offset: u8,
    pub last: Time,
    pub epoch_packets: u32,
    pub preferred_offset: u32,
    pub preferred_offset_ok: bool,
}

impl VideoContinuity {
    pub fn new() -> Self {
        Self::default()
    }

    /// Marks the start of a new watch/source epoch, waiting for a decodable
    /// keyframe while preserving sequence/reference spaces.
    pub fn begin_epoch(&mut self) {
        self.pending_epoch = true;
        self.h265_drop_unit = false;
    }

    /// Chooses the outbound timestamp offset for a new source or watch epoch
    /// (`video_continuity.go`).
    pub fn switch_timestamp_offset(&self, pkt: &RtpPacket, now: Time) -> u32 {
        if self.preferred_offset_ok {
            let step = pkt
                .header
                .timestamp
                .wrapping_add(self.preferred_offset)
                .wrapping_sub(self.timestamp);
            if step != 0 && step < TIMING_PRESERVE_MAX_STEP {
                return self.preferred_offset;
            }
        }
        let gap = now.sub(self.last);
        let elapsed = ((gap / SECOND) * 90_000 + (gap % SECOND) * 90_000 / SECOND).max(1);
        self.timestamp
            .wrapping_add((elapsed & 0xffff_ffff) as u32)
            .wrapping_sub(pkt.header.timestamp)
    }

    /// Translates a VP8 RTP packet (or RTP padding packet) (`video_continuity.go`).
    pub fn translate(&mut self, pkt: &RtpPacket, now: Time) -> Option<RtpPacket> {
        if is_video_padding(pkt) {
            if !self.seen || self.pending_epoch || self.ssrc != pkt.header.ssrc {
                return None;
            }
            let mut out = pkt.clone();
            out.header.sequence_number = out
                .header
                .sequence_number
                .wrapping_add(self.sequence_offset);
            out.header.timestamp = out.header.timestamp.wrapping_add(self.timestamp_offset);
            let delta = rtp_sequence_delta(out.header.sequence_number, self.sequence);
            if delta < 0 && (-delta) as u32 > self.epoch_packets {
                return None;
            }
            if delta > 0 {
                self.sequence = out.header.sequence_number;
                self.epoch_packets = (self.epoch_packets + delta as u32).min(32768);
            }
            return Some(out);
        }

        let (descriptor, data) = parse_vp8_descriptor(&pkt.payload)?;
        if data.is_empty() {
            return None;
        }
        let switching = self.seen && (self.ssrc != pkt.header.ssrc || self.pending_epoch);
        if (switching || self.pending_epoch)
            && (descriptor.s != 1
                || descriptor.pid != 0
                || data.len() < 10
                || data[0] & 1 != 0
                || data[3] != 0x9d
                || data[4] != 1
                || data[5] != 0x2a)
        {
            return None;
        }
        self.pending_epoch = false;
        let first = !self.seen;
        if switching {
            self.sequence_offset = self
                .sequence
                .wrapping_add(1)
                .wrapping_sub(pkt.header.sequence_number);
            self.timestamp_offset = self.switch_timestamp_offset(pkt, now);
            self.tl0_offset = self
                .tl0
                .wrapping_add(1)
                .wrapping_sub(descriptor.tl0_pic_idx);
            self.key_offset = self.key.wrapping_add(1).wrapping_sub(descriptor.key_idx);
        }
        let mut out = pkt.clone();
        out.header.sequence_number = out
            .header
            .sequence_number
            .wrapping_add(self.sequence_offset);
        out.header.timestamp = out.header.timestamp.wrapping_add(self.timestamp_offset);
        let sequence_delta = rtp_sequence_delta(out.header.sequence_number, self.sequence);
        let media_delta = rtp_sequence_delta(out.header.sequence_number, self.media_sequence);
        if self.seen
            && !switching
            && sequence_delta < 0
            && (-sequence_delta) as u32 > self.epoch_packets
        {
            return None;
        }

        let mut picture = descriptor.picture_id;
        if switching {
            picture = self.picture.wrapping_add(1) & 0x7fff;
        } else if self.seen && descriptor.i != 0 {
            let mask: u16 = if pkt.payload[2] & 0x80 == 0 {
                0x7f
            } else {
                0x7fff
            };
            if media_delta >= 0 {
                let diff = descriptor.picture_id.wrapping_sub(self.picture_input) & mask;
                picture = self.picture.wrapping_add(diff) & 0x7fff;
            } else {
                let diff = self.picture_input.wrapping_sub(descriptor.picture_id) & mask;
                picture = self.picture.wrapping_sub(diff) & 0x7fff;
            }
        }
        let tl0 = descriptor.tl0_pic_idx.wrapping_add(self.tl0_offset);
        let key = descriptor.key_idx.wrapping_add(self.key_offset) & 31;
        if descriptor.i != 0 || self.tl0_offset != 0 || self.key_offset != 0 {
            let desc_len = pkt.payload.len() - data.len();
            let mut header = pkt.payload[..desc_len].to_vec();
            let mut pos = 2usize;
            if descriptor.i != 0 {
                let width = if header[pos] & 0x80 != 0 { 2 } else { 1 };
                let rest = header[pos + width..].to_vec();
                header.truncate(pos);
                header.push(0x80 | ((picture >> 8) as u8));
                header.push((picture & 0xff) as u8);
                header.extend_from_slice(&rest);
                pos += 2;
            }
            if descriptor.l != 0 {
                header[pos] = tl0;
                pos += 1;
            }
            if descriptor.k != 0 {
                header[pos] = (header[pos] & 0xe0) | key;
            }
            header.extend_from_slice(data);
            out.payload = header;
        }

        if first || switching || sequence_delta > 0 {
            if first || switching {
                self.epoch_packets = 0;
            } else {
                self.epoch_packets =
                    (self.epoch_packets + (sequence_delta as u32 & 0xffff)).min(32768);
            }
            self.sequence = out.header.sequence_number;
        }
        if first || switching || media_delta > 0 {
            if first || switching || out.header.timestamp != self.timestamp {
                self.last = now;
            }
            self.seen = true;
            self.ssrc = pkt.header.ssrc;
            self.media_sequence = out.header.sequence_number;
            self.timestamp = out.header.timestamp;
            self.picture = picture;
            self.tl0 = tl0;
            self.key = key;
            self.picture_input = descriptor.picture_id;
        }
        Some(out)
    }

    /// Translates an H.264 RTP packet without touching payload bytes (`h264_forward.go`).
    pub fn translate_h264(
        &mut self,
        pkt: &RtpPacket,
        now: Time,
        frame_start: bool,
    ) -> Option<RtpPacket> {
        if is_video_padding(pkt) {
            return self.translate(pkt, now);
        }
        let switching = self.seen && (self.ssrc != pkt.header.ssrc || self.pending_epoch);
        if (!self.seen || switching || self.pending_epoch) && !frame_start {
            return None;
        }
        let first = !self.seen;
        if switching {
            self.sequence_offset = self
                .sequence
                .wrapping_add(1)
                .wrapping_sub(pkt.header.sequence_number);
            self.timestamp_offset = self.switch_timestamp_offset(pkt, now);
        }
        let mut out = pkt.clone();
        out.header.sequence_number = out
            .header
            .sequence_number
            .wrapping_add(self.sequence_offset);
        out.header.timestamp = out.header.timestamp.wrapping_add(self.timestamp_offset);
        let delta = rtp_sequence_delta(out.header.sequence_number, self.sequence);
        if self.seen && !switching && delta < 0 {
            let backtrack = noxa_safecast::i32_to_u32(-delta).ok()?;
            if backtrack > self.epoch_packets {
                return None;
            }
        }
        self.pending_epoch = false;
        if first || switching || delta > 0 {
            if first || switching {
                self.epoch_packets = 0;
            } else {
                let delta_packets = noxa_safecast::i32_to_u32(delta).ok()?;
                self.epoch_packets = (self.epoch_packets + delta_packets).min(32768);
            }
            if first || switching || out.header.timestamp != self.timestamp {
                self.last = now;
            }
            self.seen = true;
            self.ssrc = pkt.header.ssrc;
            self.sequence = out.header.sequence_number;
            self.timestamp = out.header.timestamp;
        }
        Some(out)
    }

    /// Translates an H.265 RTP packet without touching payload bytes (`h265_forward.go`).
    pub fn translate_h265(
        &mut self,
        pkt: &RtpPacket,
        now: Time,
        frame_start: bool,
    ) -> Option<RtpPacket> {
        self.translate_h264(pkt, now, frame_start)
    }

    /// Runs once per viewer before translating packets of a complete validated
    /// H.265 unit, dropping undecodable RASL pictures after random access to an
    /// IRAP while preserving RADL pictures (`h265_forward.go`).
    pub fn begin_h265_frame(&mut self, packets: &[RtpPacket], keyframe: bool) -> bool {
        let Some(first) = packets.first() else {
            return false;
        };
        let vcl = h265_unit_vcl_type(packets);
        let fresh = !self.seen || self.pending_epoch || self.ssrc != first.header.ssrc;
        if fresh {
            let Some(kind) = vcl else {
                return false;
            };
            if !keyframe || !(16..=21).contains(&kind) {
                return false;
            }
            self.h265_drop_rasl = true;
            return true;
        }
        let Some(kind) = vcl else {
            return true;
        };
        if kind == 8 || kind == 9 {
            if self.h265_drop_rasl {
                self.sequence_offset = self
                    .sequence_offset
                    .wrapping_sub((packets.len() & 0xffff) as u16);
                return false;
            }
        } else if kind <= 5 || kind >= 16 {
            self.h265_drop_rasl = false;
        }
        true
    }
}

/// Per-subscriber audio RTP continuity translator across source/epoch switches
/// (`audio_continuity.go`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AudioContinuity {
    pub seen: bool,
    pub epoch: u64,
    pub ssrc: u32,
    pub sequence: u16,
    pub sequence_offset: u16,
    pub timestamp: u32,
    pub timestamp_offset: u32,
    pub epoch_packets: u32,
    pub last: Time,
}

impl AudioContinuity {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn translate(
        &mut self,
        packet: &RtpPacket,
        epoch: u64,
        clock_rate: u32,
        now: Time,
        preferred: u32,
        have_preferred: bool,
    ) -> Option<RtpPacket> {
        if clock_rate == 0 || (self.seen && epoch < self.epoch) {
            return None;
        }
        let switching = self.seen && (epoch != self.epoch || packet.header.ssrc != self.ssrc);
        if self.seen && epoch != 0 && epoch == self.epoch && packet.header.ssrc != self.ssrc {
            return None;
        }
        let first = !self.seen;
        if switching {
            self.sequence_offset = self
                .sequence
                .wrapping_add(1)
                .wrapping_sub(packet.header.sequence_number);
            let elapsed = now.sub(self.last).max(0) as u64;
            let rate = u64::from(clock_rate);
            let sec = SECOND as u64;
            let ticks = (elapsed / sec)
                .wrapping_mul(rate)
                .wrapping_add((elapsed % sec).wrapping_mul(rate) / sec);
            let advance = ((ticks & 0xffff_ffff) as u32).max(1);
            self.timestamp_offset = self
                .timestamp
                .wrapping_add(advance)
                .wrapping_sub(packet.header.timestamp);
            let step = packet
                .header
                .timestamp
                .wrapping_add(preferred)
                .wrapping_sub(self.timestamp);
            if have_preferred && step != 0 && step < TIMING_PRESERVE_MAX_STEP {
                self.timestamp_offset = preferred;
            }
        }
        let mut out = packet.clone();
        out.header.sequence_number = out
            .header
            .sequence_number
            .wrapping_add(self.sequence_offset);
        out.header.timestamp = out.header.timestamp.wrapping_add(self.timestamp_offset);
        let delta = rtp_sequence_delta(out.header.sequence_number, self.sequence);
        if self.seen && !switching && delta < 0 && (-delta) as u32 > self.epoch_packets {
            return None;
        }
        if first || switching || delta > 0 {
            if first {
                self.epoch_packets = 32768;
            } else if switching {
                self.epoch_packets = 0;
            } else {
                let dist = u32::from(out.header.sequence_number.wrapping_sub(self.sequence));
                self.epoch_packets = (self.epoch_packets + dist).min(32768);
            }
            self.seen = true;
            self.epoch = epoch;
            self.ssrc = packet.header.ssrc;
            self.sequence = out.header.sequence_number;
            self.timestamp = out.header.timestamp;
            self.last = now;
        }
        Some(out)
    }
}
