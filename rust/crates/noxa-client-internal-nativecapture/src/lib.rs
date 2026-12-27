//! Native screen, window and Studio capture logic for noXa.
//!
//! Port of `client/internal/nativecapture` plus the cross-platform additions
//! from PR #428 (exclusive-fullscreen DXGI Desktop Duplication fallback state
//! machine, cursor BGRA conversion, and experimental scRGB HDR-to-SDR tone
//! mapping).
//!
//! All cross-platform types, JSON wire formats, geometry/compositor math,
//! pipeline scheduling, audio framing, encoder selection, duplication retry
//! and cursor conversion, and HDR tone mapping are implemented and tested here.
//! The Windows D3D11/WGC/DXGI/Media Foundation/GDI/WASAPI/libopus device
//! backends wait for real Windows hardware testing; platform entry points
//! (`start`, `start_audio`, `supported`, `monitors`, `windows`, `cameras`,
//! `foreground_window`, `exclusive_fullscreen_monitor`, `window_state`,
//! `thumbnails`) currently behave as the non-Windows stubs.

pub mod audio;
pub mod duplication;
pub mod encoder;
pub mod pipeline;
pub mod studio;
pub mod tonemap;

use std::fmt;
use std::time::Duration;

pub use audio::{
    AUDIO_BITRATE, AUDIO_CHANNELS, AUDIO_FRAME, AUDIO_RATE, AudioFramer, AudioMode, AudioPacket,
    FRAME_DURATION_NANOS, audio_plan,
};
pub use duplication::{
    CaptureStep, DUP_RETRY_BURST, DUP_RETRY_DELAY_NANOS, DUP_RETRY_SLOW_NANOS, DupRetry,
    FULLSCREEN_POLL_NANOS, MonitorCaptureState, POINTER_COLOR, POINTER_MASKED_COLOR,
    POINTER_MONOCHROME, cursor_bgra, cursor_quad, validate_duplication_desc,
};
pub use encoder::{
    EncoderCandidate, MultiSliceTracker, matches_adapter, rank_encoders, slice_count,
};
pub use pipeline::{
    Config, EncoderInfo, FLIGHT_HOLD_NANOS, Flight, Frame, Monitor, OverlayImage, PixelRect,
    RESIZE_SETTLE_NANOS, Region, SizeHold, Source, Stats, Window, crop_rect, free_slot,
    output_size, take_flight,
};
pub use studio::{
    Camera, Crop, LAYER_CAMERA, LAYER_DISPLAY, LAYER_OVERLAY, Layer, MAX_STUDIO_LAYERS, RectF,
    Scene, Transition, bgra_rows, clamp_scene, fade_progress, placement, scene_sources,
};
pub use tonemap::{
    COLOR_SPACE_HDR10, DEFAULT_SDR_WHITE, DXGI_FORMAT_RGBA16F, TONE_KNEE, TONE_MAP_HLSL,
    TONE_MAX_INPUT, f32_to_half, half_to_f32, sdr_white_from_milli_units, srgb_encode, tone_map,
    tone_map_rgb8, tone_map_scrgb_rgba16f_to_bgra8,
};

/// Exact error message of Go's `nativecapture.ErrUnsupported`.
pub const ERR_UNSUPPORTED: &str = "native screen capture is not supported here";
/// Exact error message of Go's `nativecapture.ErrSourceClosed`.
pub const ERR_SOURCE_CLOSED: &str = "captured window closed";
/// Exact error message of Go's `nativecapture.ErrAudioUnsupported`.
pub const ERR_AUDIO_UNSUPPORTED: &str = "process loopback audio is not supported here";
/// Exact error message of Go's `nativecapture.ErrOpusUnavailable`.
pub const ERR_OPUS_UNAVAILABLE: &str = "opus encoder unavailable";
/// Exact error message of Go's `nativecapture.ErrCameraBusy`.
pub const ERR_CAMERA_BUSY: &str = "camera busy";

/// Errors returned by native capture operations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    Unsupported,
    SourceClosed,
    AudioUnsupported,
    OpusUnavailable,
    CameraBusy,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Unsupported => ERR_UNSUPPORTED,
            Self::SourceClosed => ERR_SOURCE_CLOSED,
            Self::AudioUnsupported => ERR_AUDIO_UNSUPPORTED,
            Self::OpusUnavailable => ERR_OPUS_UNAVAILABLE,
            Self::CameraBusy => ERR_CAMERA_BUSY,
        })
    }
}

impl std::error::Error for Error {}

/// Active capture/encode session (stub until the Windows backend is wired).
#[derive(Debug, Default)]
pub struct Session;

impl Session {
    pub fn request_keyframe(&self) {}
    pub fn set_paused(&self, _paused: bool) {}
    pub fn set_fps(&self, _fps: i64) {}
    pub fn set_bitrate(&self, _bitrate: i64) {}
    pub fn set_max_size(&self, _max_w: i64, _max_h: i64) {}
    pub fn set_scene(&self, _scene: Scene, _overlays: Vec<OverlayImage>) {}
    pub fn info(&self) -> EncoderInfo {
        EncoderInfo::default()
    }
    pub fn stats(&self) -> Stats {
        Stats::default()
    }
    pub fn close(&self) {}
}

/// Starts a native capture session (stub returning [`Error::Unsupported`]).
pub fn start<F>(_cfg: Config, _on_frame: F) -> Result<Session, Error>
where
    F: FnMut(Frame) + Send + 'static,
{
    Err(Error::Unsupported)
}

/// Active native share audio session (stub until the Windows backend is wired).
#[derive(Debug, Default)]
pub struct AudioSession {
    pub mode: AudioMode,
}

impl AudioSession {
    pub fn close(&self) {}
}

/// Starts a native process-loopback audio session (stub returning [`Error::AudioUnsupported`]).
pub fn start_audio<F>(_mode: AudioMode, _window: u64, _out: F) -> Result<AudioSession, Error>
where
    F: FnMut(AudioPacket) + Send + 'static,
{
    Err(Error::AudioUnsupported)
}

/// Reports whether native capture is available on this platform.
pub fn supported() -> bool {
    false
}

/// Lists available video capture devices.
pub fn cameras() -> Vec<Camera> {
    Vec::new()
}

/// Lists available displays in enumeration order.
pub fn monitors() -> Vec<Monitor> {
    Vec::new()
}

/// Lists capturable top-level windows.
pub fn windows() -> Vec<Window> {
    Vec::new()
}

/// Returns the current foreground window handle, or 0 off Windows.
pub fn foreground_window() -> u64 {
    0
}

/// Returns the monitor handle (HMONITOR) covered by an exclusive-fullscreen
/// Direct3D application, or 0 (PR #428).
pub fn exclusive_fullscreen_monitor() -> usize {
    0
}

/// Reports `(alive, minimized)` for a window handle.
pub fn window_state(_hwnd: u64) -> (bool, bool) {
    (false, false)
}

/// Captures JPEG thumbnails for the requested sources within `budget`.
pub fn thumbnails(
    _sources: &[Source],
    _max_w: i64,
    _max_h: i64,
    _budget: Duration,
) -> Vec<(Source, Vec<u8>)> {
    Vec::new()
}
