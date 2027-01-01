//! Native capture pipeline core: audio capture framing/planning, H.264
//! encoder selection & multi-slice rejection, Studio scene clamping &
//! compositor geometry, pipeline crop/sizing/flight/debounce state machines,
//! and pluggable hardware backend traits.
//!
//! Port of `client/internal/nativecapture/`:
//! - `audio.go`, `audio_other.go`, `audio_windows.go`, `opus_windows.go`
//! - `encoder.go`, `mf_windows.go`
//! - `pipeline.go`, `pipeline_other.go`, `pipeline_windows.go`, `d3d_windows.go`,
//!   `wgc_windows.go`, `com_windows.go`, `thumbs_windows.go`
//! - `studio.go`, `compositor_windows.go`, `camera_windows.go`

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde::{Deserialize, Deserializer, Serialize, Serializer};

// ---------------------------------------------------------------------------
// Error types & exact error strings
// ---------------------------------------------------------------------------

pub const ERR_CAPTURE_UNSUPPORTED: &str = "native screen capture is not supported here";
pub const ERR_CAPTURE_SOURCE_CLOSED: &str = "captured window closed";
pub const ERR_CAPTURE_AUDIO_UNSUPPORTED: &str = "process loopback audio is not supported here";
pub const ERR_CAPTURE_OPUS_UNAVAILABLE: &str = "opus encoder unavailable";
pub const ERR_CAPTURE_CAMERA_BUSY: &str = "camera busy";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CaptureError {
    Unsupported,
    SourceClosed,
    AudioUnsupported,
    OpusUnavailable,
    CameraBusy,
    Backend(String),
}

impl fmt::Display for CaptureError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unsupported => f.write_str(ERR_CAPTURE_UNSUPPORTED),
            Self::SourceClosed => f.write_str(ERR_CAPTURE_SOURCE_CLOSED),
            Self::AudioUnsupported => f.write_str(ERR_CAPTURE_AUDIO_UNSUPPORTED),
            Self::OpusUnavailable => f.write_str(ERR_CAPTURE_OPUS_UNAVAILABLE),
            Self::CameraBusy => f.write_str(ERR_CAPTURE_CAMERA_BUSY),
            Self::Backend(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for CaptureError {}

// ---------------------------------------------------------------------------
// Audio capture planning & 20 ms Opus framing (`audio.go`)
// ---------------------------------------------------------------------------

pub const AUDIO_RATE: usize = 48_000;
pub const AUDIO_CHANNELS: usize = 2;
pub const AUDIO_FRAME: usize = 960;
pub const AUDIO_BITRATE: i64 = 128_000;
pub const AUDIO_FRAME_DURATION: Duration = Duration::from_millis(20);

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AudioMode {
    #[default]
    None,
    Application,
    System,
}

impl AudioMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Application => "application",
            Self::System => "system",
        }
    }

    pub fn parse(raw: &str) -> Self {
        match raw {
            "application" => Self::Application,
            "system" => Self::System,
            _ => Self::None,
        }
    }
}

/// Ordered audio fallback plan (`AudioPlan` in `audio.go`): an application
/// window share falls back to system audio (minus noXa), never to endpoint
/// loopback.
pub fn audio_plan(requested: &str, has_window: bool) -> Vec<AudioMode> {
    match AudioMode::parse(requested) {
        AudioMode::Application => {
            if has_window {
                vec![AudioMode::Application, AudioMode::System]
            } else {
                vec![AudioMode::System]
            }
        }
        AudioMode::System => vec![AudioMode::System],
        AudioMode::None => Vec::new(),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioPacket {
    pub data: Vec<u8>,
    pub captured: Instant,
}

/// Cuts interleaved stereo 16-bit PCM into 20 ms (960 samples/channel) Opus
/// frames dated by the first sample, resetting partial samples on gap or
/// discontinuity (`audioFramer` in `audio.go`).
#[derive(Debug, Default)]
pub struct AudioFramer {
    buf: Vec<i16>,
    start: Option<Instant>,
}

impl AudioFramer {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push<F>(&mut self, pcm: &[i16], at: Instant, discontinuity: bool, mut emit: F)
    where
        F: FnMut(&[i16], Instant),
    {
        // Trim any trailing odd sample so stereo L/R channel alignment is preserved.
        let usable = pcm.len() - (pcm.len() % AUDIO_CHANNELS);
        let pcm = &pcm[..usable];
        if !self.buf.is_empty()
            && let Some(start) = self.start
        {
            let frames = (self.buf.len() / AUDIO_CHANNELS) as u64;
            let expected = start + Duration::from_nanos(frames * 1_000_000_000 / AUDIO_RATE as u64);
            let delta = if at >= expected {
                at.duration_since(expected)
            } else {
                expected.duration_since(at)
            };
            if discontinuity || delta > AUDIO_FRAME_DURATION {
                self.buf.clear();
            }
        }
        if pcm.is_empty() {
            return;
        }
        if self.buf.is_empty() {
            self.start = Some(at);
        }
        self.buf.extend_from_slice(pcm);
        let frame_samples = AUDIO_FRAME * AUDIO_CHANNELS;
        while self.buf.len() >= frame_samples {
            let ts = self.start.unwrap_or(at);
            emit(&self.buf[..frame_samples], ts);
            self.buf.drain(..frame_samples);
            self.start = Some(ts + AUDIO_FRAME_DURATION);
        }
    }

    pub fn buffered_samples(&self) -> usize {
        self.buf.len()
    }
}

// ---------------------------------------------------------------------------
// Encoder selection, adapter matching & Annex-B slice count (`encoder.go`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EncoderCandidate {
    pub name: String,
    pub vendor: String,
    pub vendor_id: String,
    pub hardware: bool,
    pub async_mft: bool,
    pub luid: u64,
    pub on_adapter: bool,
}

impl fmt::Display for EncoderCandidate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let vendor = if self.vendor.is_empty() {
            "?"
        } else {
            &self.vendor
        };
        let kind = if self.hardware { "hw" } else { "sw" };
        write!(
            f,
            "{:?} vendor={vendor} {kind} async={}",
            self.name, self.async_mft
        )?;
        if self.luid != 0 {
            write!(f, " luid={:016X}", self.luid)?;
        }
        if self.on_adapter {
            f.write_str(" on-adapter")?;
        }
        Ok(())
    }
}

/// Reports whether a hardware MFT candidate belongs to the capture adapter.
pub fn matches_adapter(
    info: &EncoderCandidate,
    luid: u64,
    vendor_id: u32,
    by_vendor: bool,
) -> bool {
    if !info.hardware {
        return false;
    }
    if info.luid != 0 {
        return info.luid == luid;
    }
    by_vendor
        && vendor_id != 0
        && info
            .vendor_id
            .eq_ignore_ascii_case(&format!("VEN_{vendor_id:04X}"))
}

/// Orders encoder candidates: on-adapter HW -> other HW -> SW, preserving
/// Media Foundation merit order within each tier and skipping rejected ones.
pub fn rank_encoders<F>(infos: &[EncoderCandidate], rejected: F) -> Vec<usize>
where
    F: Fn(&EncoderCandidate) -> bool,
{
    let tier = |i: &EncoderCandidate| -> u8 {
        if i.hardware && i.on_adapter {
            0
        } else if i.hardware {
            1
        } else {
            2
        }
    };
    let mut order = Vec::new();
    for t in 0..3 {
        for (idx, info) in infos.iter().enumerate() {
            if tier(info) == t && !rejected(info) {
                order.push(idx);
            }
        }
    }
    order
}

/// Tracks hardware encoders that emitted multi-slice keyframes so they are
/// skipped for the remainder of the process (`multiSliceEncoders`).
#[derive(Debug, Default)]
pub struct MultiSliceTracker {
    rejected: Mutex<HashSet<String>>,
}

impl MultiSliceTracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// Records a hardware encoder that ignored single-slice configuration.
    /// Software encoders are last resort and never rejected (returns `false`).
    pub fn reject(&self, info: &EncoderCandidate) -> bool {
        if !info.hardware {
            return false;
        }
        self.rejected
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(info.name.clone());
        true
    }

    pub fn is_rejected(&self, info: &EncoderCandidate) -> bool {
        info.hardware
            && self
                .rejected
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .contains(&info.name)
    }
}

fn find_annex_b_start_code(b: &[u8]) -> Option<usize> {
    b.windows(3).position(|w| w == [0, 0, 1])
}

fn trim_annex_b_trailing_zeros(b: &[u8]) -> &[u8] {
    &b[..b.iter().rposition(|&x| x != 0).map_or(0, |i| i + 1)]
}

/// Splits an Annex-B byte stream into individual NAL units (3-byte or 4-byte
/// start codes), matching `framecrypt.SplitAnnexB` / `noxa_framecrypt::split_annex_b`:
/// rejects non-zero leading data before the first `00 00 01`, strips trailing
/// `0x00` bytes from each NAL, and drops empty NALs.
pub fn split_annex_b(data: &[u8]) -> Vec<&[u8]> {
    let mut nals = Vec::new();
    let Some(first) = find_annex_b_start_code(data) else {
        return nals;
    };
    if data[..first].iter().any(|&x| x != 0) {
        return nals;
    }
    let mut rest = &data[first + 3..];
    loop {
        let next = find_annex_b_start_code(rest);
        let nal = trim_annex_b_trailing_zeros(&rest[..next.unwrap_or(rest.len())]);
        if !nal.is_empty() {
            nals.push(nal);
        }
        match next {
            Some(pos) => rest = &rest[pos + 3..],
            None => return nals,
        }
    }
}

/// Counts coded slices (H.264 NAL types 1 and 5) in an Annex-B access unit.
pub fn slice_count(au: &[u8]) -> usize {
    split_annex_b(au)
        .into_iter()
        .filter(|nal| nal.first().is_some_and(|&hdr| matches!(hdr & 0x1f, 1 | 5)))
        .count()
}

// ---------------------------------------------------------------------------
// Capture targets, geometry, Studio scenes & compositor math
// (`pipeline.go`, `studio.go`)
// ---------------------------------------------------------------------------

pub const MAX_STUDIO_LAYERS: usize = 17;
pub const LAYER_DISPLAY: &str = "display";
pub const LAYER_CAMERA: &str = "camera";
pub const LAYER_OVERLAY: &str = "overlay";
pub const RESIZE_SETTLE: Duration = Duration::from_millis(300);
pub const FLIGHT_HOLD: Duration = Duration::from_secs(1);
pub const NV12_RING_SIZE: usize = 4;

fn serialize_u64_string<S: Serializer>(val: &u64, s: S) -> Result<S::Ok, S::Error> {
    s.serialize_str(&val.to_string())
}

fn deserialize_u64_string<'de, D: Deserializer<'de>>(d: D) -> Result<u64, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum StringOrU64 {
        Str(String),
        Num(u64),
    }
    match Option::<StringOrU64>::deserialize(d)? {
        None => Ok(0),
        Some(StringOrU64::Num(n)) => Ok(n),
        Some(StringOrU64::Str(s)) if s.is_empty() => Ok(0),
        Some(StringOrU64::Str(s)) => s.parse::<u64>().map_err(serde::de::Error::custom),
    }
}

fn canonical_f64_bits(v: f64) -> u64 {
    if v == 0.0 {
        0.0_f64.to_bits()
    } else if v.is_nan() {
        f64::NAN.to_bits()
    } else {
        v.to_bits()
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Region {
    #[serde(default)]
    pub x: f64,
    #[serde(default)]
    pub y: f64,
    #[serde(default)]
    pub width: f64,
    #[serde(default)]
    pub height: f64,
}

impl PartialEq for Region {
    fn eq(&self, other: &Self) -> bool {
        canonical_f64_bits(self.x) == canonical_f64_bits(other.x)
            && canonical_f64_bits(self.y) == canonical_f64_bits(other.y)
            && canonical_f64_bits(self.width) == canonical_f64_bits(other.width)
            && canonical_f64_bits(self.height) == canonical_f64_bits(other.height)
    }
}

impl Eq for Region {}

impl std::hash::Hash for Region {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        canonical_f64_bits(self.x).hash(state);
        canonical_f64_bits(self.y).hash(state);
        canonical_f64_bits(self.width).hash(state);
        canonical_f64_bits(self.height).hash(state);
    }
}

/// Canonical `PartialEq`/`Eq`/`Hash` for `Source` matching Go's comparable
/// struct (normalizing `-0.0` to `0.0` and canonicalizing NaN consistently
/// across equality and hashing).
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Source {
    #[serde(default)]
    pub monitor: i32,
    #[serde(
        default,
        serialize_with = "serialize_u64_string",
        deserialize_with = "deserialize_u64_string"
    )]
    pub window: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub region: Option<Region>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub studio: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PixelRect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

/// Converts a normalized `Region` into even-aligned pixel bounds (`cropRect`).
pub fn crop_rect(w: i32, h: i32, r: Option<&Region>) -> PixelRect {
    let Some(r) = r else {
        return PixelRect { x: 0, y: 0, w, h };
    };
    if w < 2 || h < 2 {
        return PixelRect { x: 0, y: 0, w, h };
    }
    let unit = |v: f64| v.clamp(0.0, 1.0);
    let even = |v: f64| ((v as i32) / 2 * 2).max(0);
    let x = even(unit(r.x) * f64::from(w)).min(even(f64::from(w - 2)));
    let y = even(unit(r.y) * f64::from(h)).min(even(f64::from(h - 2)));
    let cw = even(unit(r.width) * f64::from(w))
        .min(even(f64::from(w - x)))
        .max(2);
    let ch = even(unit(r.height) * f64::from(h))
        .min(even(f64::from(h - y)))
        .max(2);
    PixelRect { x, y, w: cw, h: ch }
}

/// Fits `(w, h)` inside `(max_w, max_h)` preserving aspect ratio with even
/// NV12/H.264 dimensions; never upscales (`outputSize`). Returns `(0, 0)` when
/// inputs cannot produce a positive even output within bounds.
pub fn output_size(w: i32, h: i32, mut max_w: i32, mut max_h: i32) -> (i32, i32) {
    if w < 2 || h < 2 {
        return (0, 0);
    }
    if max_w <= 0 {
        max_w = w;
    }
    if max_h <= 0 {
        max_h = h;
    }
    if max_w < 2 || max_h < 2 {
        return (0, 0);
    }
    let scale = 1.0_f64
        .min(f64::from(max_w) / f64::from(w))
        .min(f64::from(max_h) / f64::from(h));
    let ow = ((f64::from(w) * scale) as i32) & !1;
    let oh = ((f64::from(h) * scale) as i32) & !1;
    if ow < 2 || oh < 2 {
        return (0, 0);
    }
    (ow, oh)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Flight {
    pub at: Instant,
    pub slot: usize,
    pub ts: i64,
}

/// Pops in-flight pictures up to `ts` (or the oldest picture when `has_ts` is
/// false), returning `(remaining, capture_time)`. When `has_ts` is true and no
/// tracked flight is at or before `ts`, preserves `in_flight` and returns `None`.
pub fn take_flight(in_flight: &[Flight], ts: i64, has_ts: bool) -> (Vec<Flight>, Option<Instant>) {
    if in_flight.is_empty() {
        return (Vec::new(), None);
    }
    if has_ts {
        let mut n = 0usize;
        while n < in_flight.len() && in_flight[n].ts <= ts {
            n += 1;
        }
        if n == 0 {
            return (in_flight.to_vec(), None);
        }
        return (in_flight[n..].to_vec(), Some(in_flight[n - 1].at));
    }
    (in_flight[1..].to_vec(), Some(in_flight[0].at))
}

/// Debounces source dimension changes until stable for [`RESIZE_SETTLE`].
#[derive(Debug, Default, Clone, Copy)]
pub struct SizeHold {
    w: i32,
    h: i32,
    since: Option<Instant>,
}

impl SizeHold {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn should_rebuild(&mut self, cur_w: i32, cur_h: i32, w: i32, h: i32, now: Instant) -> bool {
        if w == cur_w && h == cur_h {
            *self = Self::default();
            return false;
        }
        if w != self.w || h != self.h {
            self.w = w;
            self.h = h;
            self.since = Some(now);
            return false;
        }
        self.since
            .is_some_and(|since| now.saturating_duration_since(since) >= RESIZE_SETTLE)
    }
}

/// Returns the first NV12 ring slot from `next` not pinned by a recent
/// in-flight frame (`< FLIGHT_HOLD`), or `None` when all slots are held.
pub fn free_slot(next: usize, size: usize, in_flight: &[Flight], now: Instant) -> Option<usize> {
    if size == 0 {
        return None;
    }
    for i in 0..size {
        let slot = (next + i) % size;
        let held = in_flight
            .iter()
            .any(|f| f.slot == slot && now.saturating_duration_since(f.at) < FLIGHT_HOLD);
        if !held {
            return Some(slot);
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Studio scene model & GPU compositor geometry (`studio.go`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct Crop {
    #[serde(default)]
    pub l: f64,
    #[serde(default)]
    pub t: f64,
    #[serde(default)]
    pub r: f64,
    #[serde(default)]
    pub b: f64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Transition {
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub ms: i32,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Layer {
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub source: Source,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub audio: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub camera: String,
    #[serde(default)]
    pub overlay: i32,
    #[serde(default)]
    pub x: f64,
    #[serde(default)]
    pub y: f64,
    #[serde(default)]
    pub w: f64,
    #[serde(default)]
    pub h: f64,
    #[serde(default)]
    pub crop: Crop,
}

fn deserialize_null_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    T: Default + Deserialize<'de>,
    D: Deserializer<'de>,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Scene {
    #[serde(
        default,
        serialize_with = "serialize_u64_string",
        deserialize_with = "deserialize_u64_string"
    )]
    pub take: u64,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub layers: Vec<Layer>,
    #[serde(default)]
    pub transition: Transition,
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct RectF {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Camera {
    pub id: String,
    pub name: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowTarget {
    #[serde(
        serialize_with = "serialize_u64_string",
        deserialize_with = "deserialize_u64_string"
    )]
    pub handle: u64,
    pub title: String,
    pub exe: String,
    pub fullscreen: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MonitorTarget {
    pub index: i32,
    pub width: i32,
    pub height: i32,
    pub primary: bool,
}

/// Decoded RGBA8 Studio overlay image.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OverlayImage {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

/// Clamps untrusted Studio scene values (`clampScene` in `studio.go`).
pub fn clamp_scene(s: &Scene, overlay_count: usize) -> Scene {
    let unit = |v: f64, lo: f64, hi: f64| -> f64 { if v.is_nan() { lo } else { v.clamp(lo, hi) } };
    let mut out = Scene {
        take: s.take,
        layers: Vec::new(),
        transition: Transition {
            kind: if s.transition.kind == "cut" {
                "cut".to_string()
            } else {
                "fade".to_string()
            },
            ms: s.transition.ms.clamp(0, 1500),
        },
    };
    for layer in &s.layers {
        if out.layers.len() == MAX_STUDIO_LAYERS {
            break;
        }
        let mut l = layer.clone();
        match l.kind.as_str() {
            LAYER_OVERLAY => {
                if l.overlay < 0 || (l.overlay as usize) >= overlay_count {
                    continue;
                }
                out.layers.push(Layer {
                    kind: LAYER_OVERLAY.to_string(),
                    overlay: l.overlay,
                    ..Default::default()
                });
                continue;
            }
            LAYER_DISPLAY => {
                l.camera.clear();
                l.source.studio = false;
                l.source.region = None;
            }
            LAYER_CAMERA => {
                l.source = Source::default();
                l.audio = false;
            }
            _ => continue,
        }
        l.w = unit(l.w, 0.02, 1.0);
        l.h = unit(l.h, 0.02, 1.0);
        l.x = unit(l.x, 0.0, 1.0 - l.w);
        l.y = unit(l.y, 0.0, 1.0 - l.h);
        l.crop = Crop {
            l: unit(l.crop.l, 0.0, 0.45),
            t: unit(l.crop.t, 0.0, 0.45),
            r: unit(l.crop.r, 0.0, 0.45),
            b: unit(l.crop.b, 0.0, 0.45),
        };
        l.overlay = 0;
        out.layers.push(l);
    }
    out
}

/// Computes normalized destination and texture UV rectangles for a Studio layer
/// (`placement` in `studio.go`).
pub fn placement(l: &Layer, canvas_w: i32, canvas_h: i32, w: i32, h: i32) -> (RectF, RectF) {
    let finite_or = |v: f64, fallback: f64| if v.is_finite() { v } else { fallback };
    let crop_l = finite_or(l.crop.l, 0.0).clamp(0.0, 0.45);
    let crop_t = finite_or(l.crop.t, 0.0).clamp(0.0, 0.45);
    let crop_r = finite_or(l.crop.r, 0.0).clamp(0.0, 0.45);
    let crop_b = finite_or(l.crop.b, 0.0).clamp(0.0, 0.45);
    let uv = RectF {
        x: crop_l,
        y: crop_t,
        w: (1.0 - crop_l - crop_r).max(0.0),
        h: (1.0 - crop_t - crop_b).max(0.0),
    };
    let box_rect = RectF {
        x: finite_or(l.x, 0.0),
        y: finite_or(l.y, 0.0),
        w: finite_or(l.w, 0.0).max(0.0),
        h: finite_or(l.h, 0.0).max(0.0),
    };
    if w <= 0
        || h <= 0
        || canvas_w <= 0
        || canvas_h <= 0
        || uv.w <= 0.0
        || uv.h <= 0.0
        || box_rect.w <= 0.0
        || box_rect.h <= 0.0
    {
        return (box_rect, uv);
    }
    let cw = f64::from(w) * uv.w;
    let ch = f64::from(h) * uv.h;
    if !cw.is_finite() || !ch.is_finite() || cw <= 0.0 || ch <= 0.0 {
        return (box_rect, uv);
    }
    let bw = box_rect.w * f64::from(canvas_w);
    let bh = box_rect.h * f64::from(canvas_h);
    let scale = (bw / cw).min(bh / ch);
    if !scale.is_finite() || scale <= 0.0 {
        return (box_rect, uv);
    }
    let fw = cw * scale / f64::from(canvas_w);
    let fh = ch * scale / f64::from(canvas_h);
    (
        RectF {
            x: box_rect.x + (box_rect.w - fw) / 2.0,
            y: box_rect.y + (box_rect.h - fh) / 2.0,
            w: fw,
            h: fh,
        },
        uv,
    )
}

/// Returns `(progress_0_to_1, finished)` for a Studio fade transition.
pub fn fade_progress(start: Instant, now: Instant, ms: i32) -> (f64, bool) {
    if ms <= 0 {
        return (1.0, true);
    }
    let elapsed = now.saturating_duration_since(start).as_secs_f64();
    let p = elapsed / (f64::from(ms) / 1000.0);
    if p >= 1.0 {
        (1.0, true)
    } else {
        (p.max(0.0), false)
    }
}

/// Lists distinct display sources and camera IDs referenced across `scenes`.
pub fn scene_sources(scenes: &[&Scene]) -> (Vec<Source>, Vec<String>) {
    let mut displays = Vec::new();
    let mut cameras = Vec::new();
    let mut seen_d = HashSet::new();
    let mut seen_c = HashSet::new();
    for s in scenes {
        for l in &s.layers {
            if l.kind == LAYER_DISPLAY && seen_d.insert(l.source.clone()) {
                displays.push(l.source.clone());
            } else if l.kind == LAYER_CAMERA
                && !l.camera.is_empty()
                && seen_c.insert(l.camera.clone())
            {
                cameras.push(l.camera.clone());
            }
        }
    }
    (displays, cameras)
}

/// Copies `h` rows of `w` BGRA pixels (handling negative bottom-up stride) into
/// a top-down buffer with alpha forced to `255` (`bgraRows` in `studio.go`).
pub fn bgra_rows(src: &[u8], w: usize, h: usize, stride: isize) -> Option<Vec<u8>> {
    if w == 0 || h == 0 {
        return None;
    }
    let row = w.checked_mul(4)?;
    let abs = stride.unsigned_abs();
    if abs < row {
        return None;
    }
    let required = abs.checked_mul(h - 1)?.checked_add(row)?;
    if src.len() < required {
        return None;
    }
    let mut out = vec![0u8; row.checked_mul(h)?];
    for y in 0..h {
        let sy = if stride < 0 { h - 1 - y } else { y };
        out[y * row..(y + 1) * row].copy_from_slice(&src[sy * abs..sy * abs + row]);
    }
    for px in out.as_chunks_mut::<4>().0 {
        px[3] = 255;
    }
    Some(out)
}

// ---------------------------------------------------------------------------
// Capture config, frames, stats & backend traits
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default)]
pub struct CaptureConfig {
    pub source: Source,
    pub max_width: i32,
    pub max_height: i32,
    pub fps: i32,
    pub bitrate: i64,
    pub scene: Scene,
    pub overlays: Vec<OverlayImage>,
    pub canvas_width: i32,
    pub canvas_height: i32,
    /// VP8 instead of H.264, for viewers that cannot open H.264.
    pub vp8: bool,
}

#[derive(Debug, Clone)]
pub struct CapturedFrame {
    pub data: Vec<u8>,
    pub keyframe: bool,
    pub seq_header: Vec<u8>,
    pub captured: Instant,
    pub width: i32,
    pub height: i32,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EncoderInfo {
    pub name: String,
    pub vendor: String,
    pub hardware: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CaptureStats {
    pub captured: u64,
    pub encoded: u64,
    pub keyframes: u64,
    pub converted: u64,
    pub submitted: u64,
    pub need_input: u64,
    pub encode_time: Duration,
    pub width: i32,
    pub height: i32,
    pub minimized: bool,
    pub camera_error: String,
}

/// Active native video capture/encode session interface.
pub trait NativeCaptureSession: Send + Sync {
    fn request_keyframe(&self);
    fn set_paused(&self, paused: bool);
    fn set_fps(&self, fps: i32);
    fn set_bitrate(&self, bitrate: i64);
    fn set_max_size(&self, max_w: i32, max_h: i32);
    fn set_scene(&self, scene: Scene, overlays: Vec<OverlayImage>);
    fn info(&self) -> EncoderInfo;
    fn stats(&self) -> CaptureStats;
    /// The error that ended the session (`Session.Fatal`), once.
    fn take_failure(&self) -> Option<CaptureError> {
        None
    }
    /// The newest captured picture, scaled down to fit, for the local preview.
    fn preview(&self, _max_w: i32, _max_h: i32) -> Option<OverlayImage> {
        None
    }
    fn close(&self);
}

/// Active native audio loopback session interface.
pub trait NativeAudioSession: Send + Sync {
    fn mode(&self) -> AudioMode;
    /// The error that ended the capture for good (`AudioSession.Failed`), once.
    fn take_failure(&self) -> Option<CaptureError> {
        None
    }
    fn close(&self);
}

/// Platform hardware capture backend (`WGC/DXGI/D3D11/MF/WASAPI/libopus` on
/// Windows; non-Windows stub everywhere else).
pub trait NativeCaptureBackend: Send + Sync {
    fn supported(&self) -> bool;
    fn monitors(&self) -> Vec<MonitorTarget>;
    fn windows(&self) -> Vec<WindowTarget>;
    fn cameras(&self) -> Vec<Camera>;
    fn foreground_window(&self) -> u64;
    fn window_state(&self, hwnd: u64) -> (bool, bool);
    fn thumbnails(
        &self,
        sources: &[Source],
        max_w: i32,
        max_h: i32,
        budget: Duration,
    ) -> HashMap<Source, Vec<u8>>;
    fn start(
        &self,
        cfg: CaptureConfig,
        on_frame: Box<dyn Fn(CapturedFrame) + Send + Sync>,
    ) -> Result<Box<dyn NativeCaptureSession>, CaptureError>;
    fn start_audio(
        &self,
        mode: AudioMode,
        window: u64,
        on_packet: Box<dyn Fn(AudioPacket) + Send + Sync>,
    ) -> Result<Box<dyn NativeAudioSession>, CaptureError>;
}

/// Portable non-Windows stub matching `pipeline_other.go` and `audio_other.go`.
#[derive(Debug, Default, Clone, Copy)]
pub struct UnsupportedNativeCaptureBackend;

impl NativeCaptureBackend for UnsupportedNativeCaptureBackend {
    fn supported(&self) -> bool {
        false
    }

    fn monitors(&self) -> Vec<MonitorTarget> {
        Vec::new()
    }

    fn windows(&self) -> Vec<WindowTarget> {
        Vec::new()
    }

    fn cameras(&self) -> Vec<Camera> {
        Vec::new()
    }

    fn foreground_window(&self) -> u64 {
        0
    }

    fn window_state(&self, _hwnd: u64) -> (bool, bool) {
        (false, false)
    }

    fn thumbnails(
        &self,
        _sources: &[Source],
        _max_w: i32,
        _max_h: i32,
        _budget: Duration,
    ) -> HashMap<Source, Vec<u8>> {
        HashMap::new()
    }

    fn start(
        &self,
        _cfg: CaptureConfig,
        _on_frame: Box<dyn Fn(CapturedFrame) + Send + Sync>,
    ) -> Result<Box<dyn NativeCaptureSession>, CaptureError> {
        Err(CaptureError::Unsupported)
    }

    fn start_audio(
        &self,
        _mode: AudioMode,
        _window: u64,
        _on_packet: Box<dyn Fn(AudioPacket) + Send + Sync>,
    ) -> Result<Box<dyn NativeAudioSession>, CaptureError> {
        Err(CaptureError::AudioUnsupported)
    }
}
