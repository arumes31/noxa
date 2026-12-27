//! Capture pipeline types, crop/scaling geometry, in-flight frame tracking,
//! ring slot allocation and resize settling. Port of `pipeline.go`.

use noxa_gocompat_time::Time;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::studio::Scene;

/// How long a new source size must hold before the sized pipeline is rebuilt
/// (300 ms): dragging a window edge changes it every frame.
pub const RESIZE_SETTLE_NANOS: i64 = 300_000_000;

/// Maximum duration a submitted ring slot counts as held (1 s): an encoder
/// that silently dropped a frame must not pin its slot forever.
pub const FLIGHT_HOLD_NANOS: i64 = 1_000_000_000;

pub(crate) mod u64_string {
    use super::*;

    pub fn serialize<S: Serializer>(value: &u64, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&value.to_string())
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<u64, D::Error> {
        let s = Option::<String>::deserialize(deserializer)?;
        match s {
            None => Ok(0),
            Some(text) => text.parse::<u64>().map_err(serde::de::Error::custom),
        }
    }
}

pub(crate) fn is_false(v: &bool) -> bool {
    !*v
}

/// Selects what to capture: a window when `window != 0`, else a monitor.
/// `region` crops the capture; `studio` composes the session's scene instead.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Source {
    #[serde(default)]
    pub monitor: i64,
    #[serde(default, with = "u64_string")]
    pub window: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub region: Option<Region>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub studio: bool,
}

/// Crop rectangle in fractions (`0..=1`) of the captured frame.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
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

/// Rectangle in pixels.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PixelRect {
    pub x: i64,
    pub y: i64,
    pub w: i64,
    pub h: i64,
}

/// Computes `region` in pixels of a `w x h` frame, aligned to even values as
/// `share-frame-geometry.js cropRect` and Go's `cropRect` do. A `None` region
/// (or a frame smaller than 2x2) returns the whole frame.
pub fn crop_rect(w: i64, h: i64, region: Option<&Region>) -> PixelRect {
    let Some(r) = region else {
        return PixelRect { x: 0, y: 0, w, h };
    };
    if w < 2 || h < 2 {
        return PixelRect { x: 0, y: 0, w, h };
    }
    let unit = |v: f64| -> f64 {
        if v.is_nan() {
            f64::NAN
        } else {
            v.clamp(0.0, 1.0)
        }
    };
    let even = |v: f64| -> i64 {
        if !v.is_finite() || v <= 0.0 {
            0
        } else {
            ((v as i64) / 2 * 2).max(0)
        }
    };
    let x = even(unit(r.x) * (w as f64)).min(even((w - 2) as f64));
    let y = even(unit(r.y) * (h as f64)).min(even((h - 2) as f64));
    let cw = even(unit(r.width) * (w as f64))
        .min(even((w - x) as f64))
        .max(2);
    let ch = even(unit(r.height) * (h as f64))
        .min(even((h - y) as f64))
        .max(2);
    PixelRect { x, y, w: cw, h: ch }
}

/// Decoded RGBA8 Studio overlay image (stand-in for Go's `*image.NRGBA`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OverlayImage {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

/// Requested capture/encode profile.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Config {
    pub source: Source,
    pub max_width: i64,
    pub max_height: i64,
    pub fps: i64,
    /// Bits per second.
    pub bitrate: i64,
    pub scene: Scene,
    pub overlays: Vec<OverlayImage>,
    pub canvas_width: i64,
    pub canvas_height: i64,
    /// Experimental (PR #428, monitor shares): capture an HDR monitor in scRGB
    /// and tone-map to SDR before encoding.
    pub hdr_tone_map: bool,
}

/// One encoded H.264 access unit (Annex-B).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Frame {
    pub data: Vec<u8>,
    pub keyframe: bool,
    /// `MF_MT_MPEG_SEQUENCE_HEADER` (Annex-B SPS/PPS), may be empty.
    pub seq_header: Vec<u8>,
    pub captured: Time,
    pub width: i64,
    pub height: i64,
}

/// Describes the H.264 encoder actually in use.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EncoderInfo {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub vendor: String,
    #[serde(default)]
    pub hardware: bool,
}

/// Cumulative capture/encode counters since `start`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Stats {
    pub captured: u64,
    pub encoded: u64,
    pub keyframes: u64,
    pub converted: u64,
    pub submitted: u64,
    pub need_input: u64,
    /// Sum of submit-to-output latencies, in nanoseconds.
    pub encode_time_nanos: i64,
    pub width: i64,
    pub height: i64,
    pub minimized: bool,
    pub camera_error: String,
}

/// Fits `(w, h)` into `(max_w, max_h)` preserving aspect ratio, with even
/// dimensions as NV12 and H.264 4:2:0 require; never upscales.
pub fn output_size(w: i64, h: i64, max_w: i64, max_h: i64) -> (i64, i64) {
    if w <= 0 || h <= 0 {
        return (0, 0);
    }
    let max_w = if max_w <= 0 { w } else { max_w };
    let max_h = if max_h <= 0 { h } else { max_h };
    let scale = (1.0_f64)
        .min(max_w as f64 / w as f64)
        .min(max_h as f64 / h as f64);
    let ow = ((w as f64 * scale) as i64) & !1;
    let oh = ((h as f64 * scale) as i64) & !1;
    (ow.max(2), oh.max(2))
}

/// One submitted picture: its capture time, NV12 ring slot and encoder sample
/// time (100 ns units).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Flight {
    pub at: Time,
    pub slot: usize,
    pub ts: i64,
}

/// Pops in-flight pictures up to an output's sample time `ts` (an async MFT
/// may drop inputs) and returns the remaining slice and matching capture time.
/// Without a usable sample time (`has_ts == false`), falls back to the oldest
/// picture.
pub fn take_flight(in_flight: &[Flight], ts: i64, has_ts: bool) -> (&[Flight], Option<Time>) {
    let mut n = 0usize;
    if has_ts {
        while n < in_flight.len() && in_flight[n].ts <= ts {
            n += 1;
        }
    }
    if n == 0 {
        if in_flight.is_empty() {
            return (in_flight, None);
        }
        n = 1;
    }
    (&in_flight[n..], Some(in_flight[n - 1].at))
}

/// Debounces source size changes across frames.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SizeHold {
    w: i64,
    h: i64,
    since: Time,
}

impl SizeHold {
    /// Reports whether a `cur_w x cur_h` pipeline is due a rebuild for a
    /// `w x h` source at `now`: only once that size has held for
    /// [`RESIZE_SETTLE_NANOS`].
    pub fn rebuild(&mut self, cur_w: i64, cur_h: i64, w: i64, h: i64, now: Time) -> bool {
        if w == cur_w && h == cur_h {
            *self = Self::default();
            return false;
        }
        if w != self.w || h != self.h {
            *self = Self { w, h, since: now };
            return false;
        }
        now.sub(self.since) >= RESIZE_SETTLE_NANOS
    }
}

/// Returns the first ring slot from `next` (in `0..size`) that no recent
/// in-flight picture holds, or `None` when the encoder holds them all.
pub fn free_slot(next: usize, size: usize, in_flight: &[Flight], now: Time) -> Option<usize> {
    if size == 0 {
        return None;
    }
    let mut slot = next % size;
    for _ in 0..size {
        let held = in_flight
            .iter()
            .any(|f| f.slot == slot && now.sub(f.at) < FLIGHT_HOLD_NANOS);
        if !held {
            return Some(slot);
        }
        slot += 1;
        if slot == size {
            slot = 0;
        }
    }
    None
}

/// One capturable top-level window (noXa's own are never listed).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Window {
    #[serde(default, with = "u64_string")]
    pub handle: u64,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub exe: String,
    #[serde(default)]
    pub fullscreen: bool,
}

/// One display, in `EnumDisplayMonitors` order.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Monitor {
    #[serde(default)]
    pub index: i64,
    #[serde(default)]
    pub width: i64,
    #[serde(default)]
    pub height: i64,
    #[serde(default)]
    pub primary: bool,
}
