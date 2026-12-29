//! Native screen share orchestration, diagnostics & stall watchdog, private
//! call screen-share fanout, and sender-trace capability arming.
//!
//! Port of:
//! - `client/native_share.go`
//! - `client/native_share_diag.go`
//! - `client/native_call_share.go`
//! - `client/sender_trace.go`, `sender_trace_other.go`, `sender_trace_windows.go`

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::io::Cursor;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STD;
use image::{ImageFormat, ImageReader};
use noxa_netproto::{
    IceCandidate, IceServer, MAX_CONVERSATION_MEMBERS, MediaLimits, VideoSenderDiagnostics,
};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use subtle::ConstantTimeEq;
use tracing::info;
use zeroize::{Zeroize, ZeroizeOnDrop};

use crate::desktop::native_capture::{
    AudioMode, CaptureError, CaptureStats, ERR_CAPTURE_CAMERA_BUSY, EncoderInfo, LAYER_DISPLAY,
    MAX_STUDIO_LAYERS, MonitorTarget, NativeCaptureBackend, OverlayImage, Scene, Source,
    WindowTarget, clamp_scene,
};

// ---------------------------------------------------------------------------
// Sender trace (`sender_trace*.go`)
// ---------------------------------------------------------------------------

pub const ERR_SENDER_TRACE_UNAVAILABLE: &str =
    "native sender timing is unavailable on this platform";

/// Platform backend for arming one-use native sender-timing capabilities.
pub trait SenderTraceBackend: Send + Sync {
    fn supports_sender_trace(&self) -> bool;
    fn arm_sender_trace(&self, scope: &str) -> Result<String, String>;
}

/// Non-Windows stub matching `sender_trace_other.go`.
#[derive(Debug, Default, Clone, Copy)]
pub struct UnsupportedSenderTraceBackend;

impl SenderTraceBackend for UnsupportedSenderTraceBackend {
    fn supports_sender_trace(&self) -> bool {
        false
    }

    fn arm_sender_trace(&self, _scope: &str) -> Result<String, String> {
        Err(ERR_SENDER_TRACE_UNAVAILABLE.to_string())
    }
}

/// Validates authenticated session state before delegating to `backend`
/// (`armSenderTraceForTab` in `sender_trace.go`).
pub fn arm_sender_trace_checked(
    connected: bool,
    client_id: &str,
    scope: &str,
    backend: &dyn SenderTraceBackend,
) -> Result<String, String> {
    if !connected || client_id.is_empty() {
        return Err("not authenticated".to_string());
    }
    backend.arm_sender_trace(scope)
}

// ---------------------------------------------------------------------------
// Native share diagnostics & stall watchdog (`native_share_diag.go`)
// ---------------------------------------------------------------------------

pub const NATIVE_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
pub const NATIVE_VIDEO_TIMEOUT: Duration = Duration::from_secs(10);
pub const NATIVE_REASON_LIMIT: usize = 16;

/// Returns when the `i`-th (0-based) diagnostic stats line is due after start:
/// 2 s, 5 s, 10 s, then every 60 s (`nativeStatsAt`).
pub fn native_stats_at(i: usize) -> Duration {
    const MARKS: [u64; 3] = [2, 5, 10];
    if let Some(&secs) = MARKS.get(i) {
        Duration::from_secs(secs)
    } else {
        Duration::from_secs(10 + ((i - 2) as u64) * 60)
    }
}

/// Cumulative frame-drop diagnostics with bounded first-occurrence reason dedup.
#[derive(Debug, Default)]
pub struct NativeFrameDiag {
    pub unsent: AtomicU64,
    pub rejected: AtomicU64,
    pub dropped: AtomicU64,
    pub no_key: AtomicU64,
    reasons: Mutex<NativeFrameDiagReasons>,
}

#[derive(Debug, Default)]
struct NativeFrameDiagReasons {
    last: String,
    seen: HashSet<String>,
}

impl NativeFrameDiag {
    pub fn new() -> Self {
        Self::default()
    }

    /// Records a refused/dropped frame or audio packet, returning `true` if
    /// this is the first occurrence of this distinct reason (up to 16 distinct).
    pub fn note(&self, kind: &str, err_msg: &str, is_no_key: bool) -> bool {
        match kind {
            "rejected" => {
                self.rejected.fetch_add(1, Ordering::Relaxed);
            }
            "dropped" => {
                self.dropped.fetch_add(1, Ordering::Relaxed);
                if is_no_key {
                    self.no_key.fetch_add(1, Ordering::Relaxed);
                }
            }
            _ => {}
        }
        let reason = format!("{kind}: {}", err_msg.replace('\n', "; "));
        let mut guard = self.reasons.lock().unwrap_or_else(|e| e.into_inner());
        guard.last = reason.clone();
        let first = !guard.seen.contains(&reason) && guard.seen.len() < NATIVE_REASON_LIMIT;
        if first {
            guard.seen.insert(reason.clone());
            drop(guard);
            info!(reason = %reason, "native share first drop/reject");
        }
        first
    }

    pub fn last_reason(&self) -> String {
        self.reasons
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .last
            .clone()
    }

    pub fn distinct_reason_count(&self) -> usize {
        self.reasons
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .seen
            .len()
    }
}

/// Sender transport counters corresponding to `nativesender.Stats`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct NativeSenderStats {
    pub ssrc: u32,
    pub frames_sent: u64,
    pub keyframes_sent: u64,
    pub video_packets: u64,
    pub packets_sent: u64,
    pub bytes_sent: u64,
    pub retransmitted_packets: u64,
    pub retransmitted_bytes: u64,
    pub audio_frames_sent: u64,
    pub audio_frames_dropped: u64,
    pub estimate_bps: i64,
    pub has_remote: bool,
    pub rtt: Duration,
    pub fraction_lost: f64,
}

/// Quality ladder level corresponding to `nativesender.Level`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct NativeQualityLevel {
    pub max_width: i32,
    pub max_height: i32,
    pub fps: i32,
    pub bitrate: i64,
}

/// One structured stats log line input (`nativeShareSnapshot`).
#[derive(Debug, Clone, Default)]
pub struct NativeShareSnapshot {
    pub elapsed: Duration,
    pub peer: String,
    pub upload: bool,
    pub generation: u64,
    pub capture: CaptureStats,
    pub sender: NativeSenderStats,
    pub encoder: EncoderInfo,
    pub unsent: u64,
    pub rejected: u64,
    pub dropped: u64,
    pub no_key: u64,
    pub last: String,
}

impl fmt::Display for NativeShareSnapshot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let on_off = if self.upload { "on" } else { "off" };
        let kind = if self.encoder.hardware { "hw" } else { "sw" };
        let rounded_secs = self.elapsed.as_secs() + u64::from(self.elapsed.subsec_millis() >= 500);
        write!(
            f,
            "t={}s peer={} upload={} gen={} minimized={} captured={} converted={} submitted={} needinput={} encoded={} keyframes={} unsent={} rejected={} dropped={} nokey={} sent={} keysent={} rtp={} wire={} audio={}/{} encoder={:?}/{}/{}",
            rounded_secs,
            self.peer,
            on_off,
            self.generation,
            self.capture.minimized,
            self.capture.captured,
            self.capture.converted,
            self.capture.submitted,
            self.capture.need_input,
            self.capture.encoded,
            self.capture.keyframes,
            self.unsent,
            self.rejected,
            self.dropped,
            self.no_key,
            self.sender.frames_sent,
            self.sender.keyframes_sent,
            self.sender.video_packets,
            self.sender.packets_sent,
            self.sender.audio_frames_sent,
            self.sender.audio_frames_dropped,
            self.encoder.name,
            self.encoder.vendor,
            kind
        )?;
        if !self.last.is_empty() {
            write!(f, " last={:?}", self.last)?;
        }
        Ok(())
    }
}

/// Watchdog state for a native peer (`nativeStallState`).
#[derive(Debug, Clone, Copy, Default)]
pub struct NativeStallState {
    pub offered: Option<Instant>,
    pub connected: Option<Instant>,
    pub last_video: Option<Instant>,
    pub resumed: Option<Instant>,
    pub idle: bool,
    pub fired: bool,
}

/// Reports whether a share is idle by design (`nativeStallIdle`): paused,
/// unpublished (`generation == 0`), minimized, or awaiting an active video key.
pub fn native_stall_idle(upload: bool, generation: u64, minimized: bool, key_active: bool) -> bool {
    !upload || generation == 0 || minimized || !key_active
}

/// Pure stall watchdog decision (`nativeStallReason`).
pub fn native_stall_reason(s: NativeStallState, now: Instant) -> Option<String> {
    if s.fired || s.idle {
        return None;
    }
    let offered = s.offered?;
    let Some(connected) = s.connected else {
        if now.saturating_duration_since(offered) >= NATIVE_CONNECT_TIMEOUT {
            return Some(format!(
                "native peer not connected {}s after the offer",
                NATIVE_CONNECT_TIMEOUT.as_secs()
            ));
        }
        return None;
    };
    let mut since = connected;
    if let Some(t) = s.last_video
        && t > since
    {
        since = t;
    }
    if let Some(t) = s.resumed
        && t > since
    {
        since = t;
    }
    let gap = now.saturating_duration_since(since);
    if gap >= NATIVE_VIDEO_TIMEOUT {
        let secs = gap.as_secs() + u64::from(gap.subsec_millis() >= 500);
        return Some(format!("no video RTP written for {secs}s"));
    }
    None
}

// ---------------------------------------------------------------------------
// Native share types, policies, overlays, keyring & diagnostics (`native_share.go`)
// ---------------------------------------------------------------------------

pub const NATIVE_SHARE_EVENT: &str = "native_share";
pub const NATIVE_RECONNECT_LIMIT: usize = 3;
pub const NATIVE_DIAGNOSTICS_LIMIT: Duration = Duration::from_secs(15);
pub const NATIVE_OVERLAY_BYTES: usize = 8 << 20;
pub const NATIVE_OVERLAY_SIDE: u32 = 3840;
pub const NATIVE_THUMBNAIL_LIMIT: usize = 32;

fn serialize_u64_str<S: Serializer>(val: &u64, s: S) -> Result<S::Ok, S::Error> {
    s.serialize_str(&val.to_string())
}

fn deserialize_u64_str<'de, D: Deserializer<'de>>(d: D) -> Result<u64, D::Error> {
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

mod serde_base64_overlays {
    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD as BASE64_STD;
    use serde::ser::SerializeSeq;
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(overlays: &[Vec<u8>], s: S) -> Result<S::Ok, S::Error> {
        let mut seq = s.serialize_seq(Some(overlays.len()))?;
        for bytes in overlays {
            seq.serialize_element(&BASE64_STD.encode(bytes))?;
        }
        seq.end()
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<Vec<u8>>, D::Error> {
        let items: Option<Vec<Option<String>>> = Option::deserialize(d)?;
        let Some(items) = items else {
            return Ok(Vec::new());
        };
        let mut out = Vec::with_capacity(items.len());
        for item in items {
            match item {
                None => out.push(Vec::new()),
                Some(b64) => {
                    let bytes = BASE64_STD
                        .decode(b64.as_bytes())
                        .map_err(serde::de::Error::custom)?;
                    out.push(bytes);
                }
            }
        }
        Ok(out)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct NativeStudioScene {
    #[serde(flatten)]
    pub scene: Scene,
    #[serde(default, with = "serde_base64_overlays")]
    pub overlays: Vec<Vec<u8>>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct NativeShareRequest {
    pub id: String,
    pub source: Source,
    pub max_width: i32,
    pub max_height: i32,
    pub fps: i32,
    pub bitrate: i64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub audio: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub studio: Option<NativeStudioScene>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NativeShareUpdate {
    pub id: String,
    #[serde(
        serialize_with = "serialize_u64_str",
        deserialize_with = "deserialize_u64_str"
    )]
    pub generation: u64,
    pub upload_active: bool,
    pub codec: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NativeKeyOp {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub slot: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub call: String,
    pub op: String,
    #[serde(default)]
    pub epoch: u64,
    #[serde(default)]
    pub kid: u8,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub key: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NativeShareStatus {
    pub available: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub reason: String,
    #[serde(default)]
    pub monitors: Vec<MonitorTarget>,
    #[serde(default)]
    pub windows: Vec<WindowTarget>,
    #[serde(
        default,
        serialize_with = "serialize_u64_str",
        deserialize_with = "deserialize_u64_str"
    )]
    pub foreground: u64,
    #[serde(default)]
    pub call_available: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NativeShareEventData {
    pub tab: String,
    pub share: String,
    pub state: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub reason: String,
}

/// Validates and decodes Studio overlay PNGs atomically (`decodeOverlays`).
pub fn decode_overlays(pngs: &[Vec<u8>]) -> Result<Vec<OverlayImage>, String> {
    if pngs.len() > MAX_STUDIO_LAYERS {
        return Err("too many overlay images".to_string());
    }
    let mut out = Vec::with_capacity(pngs.len());
    for data in pngs {
        if data.len() > NATIVE_OVERLAY_BYTES {
            return Err("overlay image too large".to_string());
        }
        let reader = ImageReader::with_format(Cursor::new(data), ImageFormat::Png);
        let (w, h) = reader
            .into_dimensions()
            .map_err(|_| "invalid overlay image".to_string())?;
        if !(1..=NATIVE_OVERLAY_SIDE).contains(&w) || !(1..=NATIVE_OVERLAY_SIDE).contains(&h) {
            return Err("invalid overlay image".to_string());
        }
        let img = ImageReader::with_format(Cursor::new(data), ImageFormat::Png)
            .decode()
            .map_err(|_| "invalid overlay image".to_string())?
            .to_rgba8();
        out.push(OverlayImage {
            width: w,
            height: h,
            rgba: img.into_raw(),
        });
    }
    Ok(out)
}

/// Determines the audio mode and window handle for a Studio scene (`studioAudio`).
pub fn studio_audio(scene: &Scene) -> (AudioMode, u64) {
    let mut sources: Vec<Source> = Vec::new();
    for l in &scene.layers {
        if l.kind == LAYER_DISPLAY && l.audio && !sources.contains(&l.source) {
            sources.push(l.source.clone());
        }
    }
    match sources.as_slice() {
        [] => (AudioMode::None, 0),
        [single] if single.window != 0 => (AudioMode::Application, single.window),
        _ => (AudioMode::System, 0),
    }
}

/// Bounds requested video bitrate by server media limits less 15% RTP overhead.
pub fn native_bitrate_cap(requested: i64, limits: MediaLimits) -> i64 {
    let mut bitrate = requested.max(500_000);
    if limits.video_max_bitrate > 0 {
        let cap = (i128::from(limits.video_max_bitrate) * 85 / 100) as i64;
        bitrate = bitrate.min(cap);
    }
    bitrate
}

/// Pure failure policy for native capture pipeline errors (`nativeShareDecision`).
pub fn native_share_decision(err: &CaptureError, restarts: usize) -> &'static str {
    if matches!(err, CaptureError::SourceClosed) {
        "ended"
    } else if restarts < 1 {
        "restart"
    } else {
        "failed"
    }
}

/// Maps a Studio camera failure message to `"busy"` or `"unavailable"`.
pub fn native_camera_reason(msg: &str) -> &'static str {
    if msg.contains(ERR_CAPTURE_CAMERA_BUSY) {
        "busy"
    } else {
        "unavailable"
    }
}

/// Native encoder only produces H.264 (`nativeShareCodecUnsupported`).
pub fn native_share_codec_unsupported(codec: &str) -> bool {
    !codec.is_empty() && codec != "h264"
}

/// Parses a picker value `"m:<monitor>"` or `"w:<window>"` (`nativePickerSource`).
pub fn native_picker_source(value: &str) -> Option<Source> {
    let (kind, id) = value.split_once(':')?;
    match kind {
        "m" => {
            if id.starts_with('+') {
                return None;
            }
            let idx: i32 = id.parse().ok()?;
            if (0..64).contains(&idx) {
                Some(Source {
                    monitor: idx,
                    ..Default::default()
                })
            } else {
                None
            }
        }
        "w" => {
            let hwnd: u64 = id.parse().ok()?;
            if hwnd != 0 {
                Some(Source {
                    window: hwnd,
                    ..Default::default()
                })
            } else {
                None
            }
        }
        _ => None,
    }
}

/// Computes [`NativeShareStatus`] given platform, backend support, and server
/// capability flags (`connManager.nativeStatus`).
pub fn compute_native_share_status(
    is_windows: bool,
    backend: &dyn NativeCaptureBackend,
    supports_native_peer: bool,
    supports_media_e2ee: bool,
) -> NativeShareStatus {
    let supported = backend.supported();
    let mut st = NativeShareStatus {
        available: false,
        reason: String::new(),
        monitors: backend.monitors(),
        windows: backend.windows(),
        foreground: backend.foreground_window(),
        call_available: native_call_available(is_windows, supported, supports_media_e2ee),
    };
    if !is_windows {
        st.reason = "unsupported_platform".to_string();
    } else if !supported {
        st.reason = "unsupported_windows".to_string();
    } else if !supports_native_peer {
        st.reason = "server_outdated".to_string();
    } else if !supports_media_e2ee {
        st.reason = "media_e2ee_unavailable".to_string();
    } else {
        st.available = true;
    }
    st
}

/// Renders bounded JPEG data URL thumbnails for picker values
/// (`NativeScreenThumbnails`).
pub fn native_screen_thumbnails(
    values: &[String],
    backend: &dyn NativeCaptureBackend,
) -> BTreeMap<String, String> {
    let mut sources = Vec::new();
    let mut by_source: HashMap<Source, String> = HashMap::new();
    for value in values {
        if sources.len() >= NATIVE_THUMBNAIL_LIMIT {
            break;
        }
        if let Some(src) = native_picker_source(value)
            && !by_source.contains_key(&src)
        {
            sources.push(src.clone());
            by_source.insert(src, value.clone());
        }
    }
    let rendered = backend.thumbnails(&sources, 320, 180, Duration::from_secs(1));
    let mut out = BTreeMap::new();
    for (src, jpg) in rendered {
        if let Some(key) = by_source.get(&src) {
            out.insert(
                key.clone(),
                format!("data:image/jpeg;base64,{}", BASE64_STD.encode(jpg)),
            );
        }
    }
    out
}

/// Renders one large 1280x720 preview JPEG data URL for Region selection
/// (`NativeScreenPreview`).
pub fn native_screen_preview(value: &str, backend: &dyn NativeCaptureBackend) -> String {
    let Some(src) = native_picker_source(value) else {
        return String::new();
    };
    let rendered = backend.thumbnails(
        std::slice::from_ref(&src),
        1280,
        720,
        Duration::from_secs(2),
    );
    match rendered.get(&src) {
        Some(jpg) if !jpg.is_empty() => {
            format!("data:image/jpeg;base64,{}", BASE64_STD.encode(jpg))
        }
        _ => String::new(),
    }
}

/// Sample point for computing interval deltas in `native_diagnostics_row`.
#[derive(Debug, Clone, Copy)]
pub struct NativeSample {
    pub at: Instant,
    pub captured: u64,
    pub encoded: u64,
    pub sent: u64,
    pub keyframes: u64,
    pub bytes: u64,
    pub retransmit_bytes: u64,
    pub encode_time: Duration,
}

/// Builds a `noxa_netproto::VideoSenderDiagnostics` row from native capture and
/// sender counters (`nativeDiagnosticsRow` in `native_share.go`).
pub fn native_diagnostics_row(
    prev: Option<NativeSample>,
    cur: NativeSample,
    cs: &CaptureStats,
    ss: &NativeSenderStats,
    info: &EncoderInfo,
    level: NativeQualityLevel,
    generation: u64,
) -> VideoSenderDiagnostics {
    let mut row = VideoSenderDiagnostics {
        ssrc: ss.ssrc,
        slot: "screen".to_string(),
        generation,
        codec: "video/h264".to_string(),
        encoder_implementation: "MediaFoundationVideoEncoder".to_string(),
        encoder_vendor: info.vendor.clone(),
        power_efficient: Some(info.hardware),
        capture_backend: "native".to_string(),
        quality_reason: "none".to_string(),
        requested_fps: Some(f64::from(level.fps)),
        settings_fps: Some(f64::from(level.fps)),
        width: Some(f64::from(cs.width)),
        height: Some(f64::from(cs.height)),
        target_bitrate_bps: Some(level.bitrate as f64),
        frames_encoded: Some(cs.encoded as f64),
        frames_sent: Some(ss.frames_sent as f64),
        key_frames: Some(cs.keyframes.min(cs.encoded) as f64),
        packets_sent: Some(ss.packets_sent as f64),
        bytes_sent: Some(ss.bytes_sent as f64),
        retransmitted_packets: Some(ss.retransmitted_packets.min(ss.packets_sent) as f64),
        retransmitted_bytes: Some(ss.retransmitted_bytes.min(ss.bytes_sent) as f64),
        ..Default::default()
    };
    if cs.width > 0 {
        row.capture_width = Some(f64::from(cs.width));
        row.capture_height = Some(f64::from(cs.height));
    }
    if level.bitrate < 4_000_000 && level.fps < 60 {
        row.quality_reason = "bandwidth".to_string();
    }
    if ss.estimate_bps > 0 {
        row.available_outgoing_bitrate_bps = Some((ss.estimate_bps.min(1_000_000_000)) as f64);
    }
    if ss.has_remote {
        row.remote_rtt_ms = Some((ss.rtt.as_millis() as f64).min(60_000.0));
        row.remote_fraction_lost = Some(ss.fraction_lost.clamp(0.0, 1.0));
    }

    let Some(prev) = prev else {
        return row;
    };
    if cur.at <= prev.at {
        return row;
    }
    let elapsed = cur.at.duration_since(prev.at);
    if elapsed > NATIVE_DIAGNOSTICS_LIMIT
        || cur.captured < prev.captured
        || cur.encoded < prev.encoded
        || cur.sent < prev.sent
        || cur.bytes < prev.bytes
    {
        return row;
    }
    let ms = elapsed.as_secs_f64() * 1000.0;
    let rate = |a: u64, b: u64| -> f64 { (((a - b) as f64) * 1000.0 / ms).min(240.0) };
    row.sample_ms = Some(ms);
    row.capture_fps = Some(rate(cur.captured, prev.captured));
    row.encoded_fps = Some(rate(cur.encoded, prev.encoded));
    row.sent_fps = Some(rate(cur.sent, prev.sent));
    row.bitrate_bps = Some((((cur.bytes - prev.bytes) as f64) * 8000.0 / ms).min(1e9));
    if cur.keyframes >= prev.keyframes {
        let kd = cur.keyframes - prev.keyframes;
        if kd <= cur.encoded - prev.encoded {
            row.key_frames_delta = Some(kd as f64);
        }
    }
    let frames = cur.encoded - prev.encoded;
    if frames > 0 {
        let encode_delta_ms = cur.encode_time.saturating_sub(prev.encode_time).as_millis() as f64;
        row.encode_ms = Some((encode_delta_ms / (frames as f64)).min(60_000.0));
        row.frame_bytes = Some(((cur.bytes - prev.bytes) as f64) / (frames as f64));
    }
    if cur.retransmit_bytes >= prev.retransmit_bytes && cur.bytes > prev.bytes {
        let retry = (cur.retransmit_bytes - prev.retransmit_bytes) as f64;
        let sent_delta = (cur.bytes - prev.bytes) as f64;
        if retry <= sent_delta {
            row.retransmit_bitrate_bps = Some(retry * 8000.0 / ms);
            row.retransmit_percent = Some(retry * 100.0 / sent_delta);
        }
    }
    row
}

// ---------------------------------------------------------------------------
// Mirrored media key ring (`applyNativeKeyOp`, `callKeys`)
// ---------------------------------------------------------------------------

pub const MEDIA_KEYRING_SLOTS: u8 = 16;
pub const MEDIA_MAX_EPOCHS: usize = 4;

#[derive(Clone, PartialEq, Eq, Zeroize, ZeroizeOnDrop)]
pub struct MirroredMediaKey {
    pub epoch: u64,
    pub kid: u8,
    pub material: [u8; 32],
}

impl fmt::Debug for MirroredMediaKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MirroredMediaKey")
            .field("epoch", &self.epoch)
            .field("kid", &self.kid)
            .field("material", &"[REDACTED]")
            .finish()
    }
}

/// Epoch-isolated mirrored media keyring for `"screen"` / `"screenaudio"` slots,
/// enforcing all Go `framecrypt.Encryptor` invariants.
#[derive(Debug, Default)]
pub struct NativeMediaKeyring {
    keys: BTreeMap<u64, MirroredMediaKey>,
    active_epoch: Option<u64>,
    retired: u64,
}

impl NativeMediaKeyring {
    pub fn new() -> Self {
        Self::default()
    }

    fn retire_one(&mut self, epoch: u64) {
        if self.keys.remove(&epoch).is_none() {
            return;
        }
        self.retired = self.retired.max(epoch);
        if self.active_epoch == Some(epoch) {
            self.active_epoch = None;
        }
    }

    /// Applies one mirrored [`NativeKeyOp`] (`key`, `activate`, `retire`,
    /// `retireOne`, `forget`), enforcing 32-byte key material, monotonic
    /// retirement high-water mark, slot collision safety, 4-epoch cap, and
    /// monotonic activation matching `framecrypt.Encryptor`.
    pub fn apply(&mut self, op: &NativeKeyOp) -> Result<(), String> {
        match op.op.as_str() {
            "key" => {
                if op.kid >= MEDIA_KEYRING_SLOTS || op.epoch == 0 || op.epoch > i64::MAX as u64 {
                    return Err("invalid media key".to_string());
                }
                let mut raw = BASE64_STD
                    .decode(&op.key)
                    .map_err(|_| "invalid media key".to_string())?;
                if raw.len() != 32 {
                    raw.zeroize();
                    return Err("invalid media key length".to_string());
                }
                let mut material = [0u8; 32];
                material.copy_from_slice(&raw);
                raw.zeroize();

                if op.epoch <= self.retired {
                    material.zeroize();
                    return Err("retired media epoch".to_string());
                }
                if let Some(old) = self.keys.get(&op.epoch) {
                    let same_material = bool::from(old.material.ct_eq(&material));
                    material.zeroize();
                    if !same_material || old.kid != op.kid {
                        return Err("conflicting media key for epoch".to_string());
                    }
                    return Ok(());
                }
                if self
                    .keys
                    .iter()
                    .any(|(&other, entry)| entry.kid == op.kid && other > op.epoch)
                {
                    material.zeroize();
                    return Err("a newer media epoch holds this key slot".to_string());
                }
                let same_slot: Vec<u64> = self
                    .keys
                    .iter()
                    .filter(|(_, entry)| entry.kid == op.kid)
                    .map(|(&epoch, _)| epoch)
                    .collect();
                for other in same_slot {
                    self.retire_one(other);
                }
                while self.keys.len() >= MEDIA_MAX_EPOCHS {
                    if let Some(&oldest) = self.keys.keys().next() {
                        self.retire_one(oldest);
                    } else {
                        break;
                    }
                }
                self.keys.insert(
                    op.epoch,
                    MirroredMediaKey {
                        epoch: op.epoch,
                        kid: op.kid,
                        material,
                    },
                );
                Ok(())
            }
            "activate" => {
                if !self.keys.contains_key(&op.epoch) {
                    return Err("unknown media epoch".to_string());
                }
                if self.active_epoch.is_some_and(|active| op.epoch < active) {
                    return Err("media epoch is older than the active one".to_string());
                }
                self.active_epoch = Some(op.epoch);
                Ok(())
            }
            "retire" => {
                self.keys.retain(|&epoch, _| epoch > op.epoch);
                if self.active_epoch.is_some_and(|e| e <= op.epoch) {
                    self.active_epoch = None;
                }
                self.retired = self.retired.max(op.epoch);
                Ok(())
            }
            "retireOne" => {
                self.retire_one(op.epoch);
                Ok(())
            }
            "forget" => {
                if let Some((&newest, _)) = self.keys.last_key_value() {
                    self.retired = self.retired.max(newest);
                }
                self.keys.clear();
                self.active_epoch = None;
                Ok(())
            }
            _ => Err("unknown media key operation".to_string()),
        }
    }

    pub fn active(&self) -> Option<&MirroredMediaKey> {
        self.active_epoch.and_then(|e| self.keys.get(&e))
    }

    pub fn epoch_count(&self) -> usize {
        self.keys.len()
    }

    pub fn retired_through(&self) -> u64 {
        self.retired
    }
}

/// Per-connection key store keeping channel slots (`screen`/`screenaudio`)
/// strictly isolated from private-call key slots (switching `call_id` drops
/// the previous call's keys immediately, matching `connManager.callKeys`).
#[derive(Debug, Default)]
pub struct NativeShareKeyStore {
    channel_video: NativeMediaKeyring,
    channel_audio: NativeMediaKeyring,
    call_id: String,
    call_video: NativeMediaKeyring,
    call_audio: NativeMediaKeyring,
}

impl NativeShareKeyStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn apply(&mut self, op: &NativeKeyOp) -> Result<(), String> {
        if !op.slot.is_empty() && op.slot != "screen" && op.slot != "screenaudio" {
            return Err("unknown media key slot".to_string());
        }
        if !matches!(
            op.op.as_str(),
            "key" | "activate" | "retire" | "retireOne" | "forget"
        ) {
            return Err("unknown media key operation".to_string());
        }
        let is_audio = op.slot == "screenaudio";
        if !op.call.is_empty() {
            if !validate_call_uuid(&op.call) {
                return Err("invalid call".to_string());
            }
            if self.call_id != op.call {
                // Validate and apply onto fresh keyrings before wiping the
                // active call so a malformed op cannot zero out live call keys.
                let mut next_video = NativeMediaKeyring::new();
                let mut next_audio = NativeMediaKeyring::new();
                if is_audio {
                    next_audio.apply(op)?;
                } else {
                    next_video.apply(op)?;
                }
                self.call_id = op.call.clone();
                self.call_video = next_video;
                self.call_audio = next_audio;
                return Ok(());
            }
            if is_audio {
                self.call_audio.apply(op)
            } else {
                self.call_video.apply(op)
            }
        } else if is_audio {
            self.channel_audio.apply(op)
        } else {
            self.channel_video.apply(op)
        }
    }

    pub fn channel_video(&self) -> &NativeMediaKeyring {
        &self.channel_video
    }

    pub fn channel_audio(&self) -> &NativeMediaKeyring {
        &self.channel_audio
    }

    pub fn call_video(&self, call_id: &str) -> Option<&NativeMediaKeyring> {
        (self.call_id == call_id).then_some(&self.call_video)
    }

    pub fn call_audio(&self, call_id: &str) -> Option<&NativeMediaKeyring> {
        (self.call_id == call_id).then_some(&self.call_audio)
    }
}

// ---------------------------------------------------------------------------
// Share session state machine (generation fencing, Studio Takes, updates)
// ---------------------------------------------------------------------------

/// Stateful session coordinator enforcing share-ID/generation fencing, H.264
/// codec restriction, Studio Take monotonicity, and upload transition tracking.
#[derive(Debug)]
pub struct NativeShareSessionState {
    pub share_id: String,
    pub studio: bool,
    pub generation: u64,
    pub upload: bool,
    pub upload_rev: u64,
    pub scene: Scene,
    pub audio_mode: AudioMode,
    pub audio_window: u64,
    pub bad_frames: u32,
    pub failed: bool,
}

impl NativeShareSessionState {
    pub fn from_request(req: &NativeShareRequest) -> Result<(Self, Vec<OverlayImage>), String> {
        let (scene, overlays, audio_mode, audio_window) = if req.source.studio {
            let Some(studio) = &req.studio else {
                return Err("studio scene missing".to_string());
            };
            let decoded = decode_overlays(&studio.overlays)?;
            let clamped = clamp_scene(&studio.scene, decoded.len());
            let (mode, window) = studio_audio(&clamped);
            (clamped, decoded, mode, window)
        } else {
            if req.studio.is_some() {
                return Err("scene for a non-Studio share".to_string());
            }
            (
                Scene::default(),
                Vec::new(),
                AudioMode::parse(&req.audio),
                req.source.window,
            )
        };
        Ok((
            Self {
                share_id: req.id.clone(),
                studio: req.source.studio,
                generation: 0,
                upload: false,
                upload_rev: 0,
                scene,
                audio_mode,
                audio_window,
                bad_frames: 0,
                failed: false,
            },
            overlays,
        ))
    }

    /// Applies one publication update (`applyUpdate`). Returns `Ok(resumed)`
    /// where `resumed` indicates a keyframe must be requested.
    pub fn apply_update(&mut self, update: &NativeShareUpdate) -> Result<bool, String> {
        if update.id != self.share_id {
            return Err("stale native screen share".to_string());
        }
        if update.generation < self.generation {
            return Err("stale native share generation".to_string());
        }
        if native_share_codec_unsupported(&update.codec) {
            self.failed = true;
            return Err("publication codec is not H.264".to_string());
        }
        self.generation = update.generation;
        let resumed = update.upload_active && !self.upload;
        if update.upload_active != self.upload {
            self.upload_rev += 1;
        }
        self.upload = update.upload_active;
        Ok(resumed)
    }

    /// Applies a Studio Take scene update, ignoring out-of-order older Takes
    /// and returning `Ok((applied, audio_changed, decoded_overlays))`.
    pub fn apply_studio_scene(
        &mut self,
        share_id: &str,
        update: &NativeStudioScene,
    ) -> Result<(bool, bool, Vec<OverlayImage>), String> {
        if share_id != self.share_id || !self.studio {
            return Err("stale native screen share".to_string());
        }
        let overlays = decode_overlays(&update.overlays)?;
        let clamped = clamp_scene(&update.scene, overlays.len());
        if clamped.take < self.scene.take {
            return Ok((false, false, Vec::new()));
        }
        let (mode, window) = studio_audio(&clamped);
        let audio_changed = mode != self.audio_mode || window != self.audio_window;
        self.scene = clamped;
        self.audio_mode = mode;
        self.audio_window = window;
        Ok((true, audio_changed, overlays))
    }

    /// Records a frame-write outcome (`onFrame`): resets `bad_frames` on
    /// success or withheld (`ErrDropped`), triggers `"encoder"` failure at 30
    /// consecutive rejected frames.
    pub fn record_frame_result(&mut self, rejected: bool) -> bool {
        if !rejected {
            self.bad_frames = 0;
            return false;
        }
        self.bad_frames = self.bad_frames.saturating_add(1);
        if self.bad_frames == 30 {
            self.failed = true;
            return true;
        }
        false
    }
}

// ---------------------------------------------------------------------------
// Private call native screen share (`native_call_share.go`)
// ---------------------------------------------------------------------------

pub const NATIVE_CALL_ANSWER_TIMEOUT: Duration = Duration::from_secs(15);
pub const NATIVE_CALL_MAX_CANDIDATES: usize = 64;
pub const NATIVE_CALL_CANDIDATE_BATCH: usize = 16;
pub const NATIVE_CALL_MAX_CANDIDATES_PAYLOAD: usize = 64 * 1024;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct NativeCallShareRequest {
    #[serde(flatten)]
    pub share: NativeShareRequest,
    pub call_id: String,
    #[serde(default)]
    pub targets: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CallCandidate {
    pub candidate: String,
    #[serde(default, rename = "sdpMid", skip_serializing_if = "Option::is_none")]
    pub sdp_mid: Option<String>,
    #[serde(
        default,
        rename = "sdpMLineIndex",
        skip_serializing_if = "Option::is_none"
    )]
    pub sdp_mline_index: Option<u16>,
}

/// Reports whether a private call native share is supported on this host.
pub fn native_call_available(is_windows: bool, capture_supported: bool, e2ee: bool) -> bool {
    is_windows && capture_supported && e2ee
}

/// Validates a canonical lowercase hyphenated UUID (`8-4-4-4-12`), matching
/// `uuid.Parse(id)` + `parsed.String() == id` in `StartNativeCallShareForTab`.
pub fn validate_call_uuid(call_id: &str) -> bool {
    if call_id.len() != 36 {
        return false;
    }
    let parts: Vec<&str> = call_id.split('-').collect();
    if parts.len() != 5 {
        return false;
    }
    parts.iter().zip([8usize, 4, 4, 4, 12]).all(|(part, want)| {
        part.len() == want
            && part
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}

fn is_valid_turn_url(raw: &str) -> bool {
    if !raw.is_ascii()
        || raw
            .bytes()
            .any(|b| b.is_ascii_whitespace() || b.is_ascii_control())
    {
        return false;
    }
    let rest = if raw
        .get(..6)
        .is_some_and(|p| p.eq_ignore_ascii_case("turns:"))
    {
        raw.get(6..).unwrap_or("")
    } else if raw
        .get(..5)
        .is_some_and(|p| p.eq_ignore_ascii_case("turn:"))
    {
        raw.get(5..).unwrap_or("")
    } else {
        return false;
    };
    let host_port = rest.split('?').next().unwrap_or("");
    if host_port.is_empty() {
        return false;
    }
    let host = if let Some(bracketed) = host_port.strip_prefix('[') {
        match bracketed.split_once(']') {
            Some((ipv6, tail))
                if !ipv6.is_empty() && (tail.is_empty() || tail.starts_with(':')) =>
            {
                ipv6
            }
            _ => return false,
        }
    } else {
        host_port.split(':').next().unwrap_or("")
    };
    !host.is_empty()
}

/// Filters ICE servers to relay-only TURN/TURNS entries with credentials
/// (`callRelayServers` in `native_call_share.go`), stripping any non-TURN or
/// malformed URLs from mixed `IceServer.urls` lists.
pub fn call_relay_servers(servers: &[IceServer]) -> Result<Vec<IceServer>, String> {
    let mut out = Vec::new();
    for s in servers {
        if s.username.is_empty() || s.credential.is_empty() {
            continue;
        }
        let turn_urls: Vec<String> = s
            .urls
            .iter()
            .filter(|u| is_valid_turn_url(u))
            .cloned()
            .collect();
        if !turn_urls.is_empty() {
            let mut filtered = s.clone();
            filtered.urls = turn_urls;
            out.push(filtered);
        }
    }
    if out.is_empty() {
        return Err("private calls require an available TURN relay".to_string());
    }
    Ok(out)
}

#[derive(Debug, Clone, Default)]
pub struct NativeCallPeerState {
    pub uid: String,
    pub active_link_id: u64,
    pub reconnects: usize,
    pub estimate_bps: i64,
    pub remote_candidates: Vec<IceCandidate>,
    pub remote_count: usize,
    pub local_candidates: Vec<CallCandidate>,
    pub local_count: usize,
}

/// Target diff result returned by [`NativeCallFanoutState::set_targets`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CallTargetDiff {
    pub added: Vec<String>,
    pub removed: Vec<String>,
}

/// Pure-Rust fan-out state machine for a private call's native screen share
/// (`nativeCall` in `native_call_share.go`).
pub struct NativeCallFanoutState {
    pub call_id: String,
    self_uid: String,
    inner: Mutex<NativeCallFanoutInner>,
}

#[derive(Default)]
struct NativeCallFanoutInner {
    peers: BTreeMap<String, NativeCallPeerState>,
    next_link_id: u64,
    closed: bool,
}

impl NativeCallFanoutState {
    pub fn new(call_id: &str, self_uid: &str) -> Result<Arc<Self>, String> {
        if !validate_call_uuid(call_id) {
            return Err("invalid call".to_string());
        }
        Ok(Arc::new(Self {
            call_id: call_id.to_string(),
            self_uid: self_uid.to_string(),
            inner: Mutex::new(NativeCallFanoutInner::default()),
        }))
    }

    /// Updates viewer targets, enforcing [`MAX_CONVERSATION_MEMBERS`], non-empty
    /// IDs, `len <= 128`, excluding `self_uid`, and rejecting updates once closed.
    pub fn set_targets(&self, targets: &[String]) -> Result<CallTargetDiff, String> {
        if targets.len() > MAX_CONVERSATION_MEMBERS {
            return Err("too many call viewers".to_string());
        }
        let mut want = HashSet::with_capacity(targets.len());
        for uid in targets {
            if uid.is_empty() || uid == &self.self_uid || uid.len() > 128 {
                return Err("invalid call viewer".to_string());
            }
            want.insert(uid.clone());
        }
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.closed {
            return Err("native call share is closed".to_string());
        }
        let mut diff = CallTargetDiff::default();
        let existing: Vec<String> = guard.peers.keys().cloned().collect();
        for uid in existing {
            if !want.contains(&uid) {
                guard.peers.remove(&uid);
                diff.removed.push(uid);
            }
        }
        for uid in want {
            if !guard.peers.contains_key(&uid) {
                guard.next_link_id += 1;
                let link_id = guard.next_link_id;
                guard.peers.insert(
                    uid.clone(),
                    NativeCallPeerState {
                        uid: uid.clone(),
                        active_link_id: link_id,
                        ..Default::default()
                    },
                );
                diff.added.push(uid);
            }
        }
        diff.added.sort();
        diff.removed.sort();
        Ok(diff)
    }

    /// Returns the active link generation for `uid`, or `None` if closed/missing
    /// or no active link exists.
    pub fn active_link_id(&self, uid: &str) -> Option<u64> {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.closed {
            return None;
        }
        guard
            .peers
            .get(uid)
            .map(|p| p.active_link_id)
            .filter(|&id| id != 0)
    }

    /// Records a viewer's bandwidth estimate and returns the slowest active
    /// viewer's estimate (driving the shared encoder).
    pub fn record_estimate(&self, uid: &str, bps: i64) -> Option<i64> {
        let link_id = self.active_link_id(uid)?;
        self.record_estimate_for_link(uid, link_id, bps)
    }

    /// Link-fenced variant of [`Self::record_estimate`]; ignores stale links.
    pub fn record_estimate_for_link(&self, uid: &str, link_id: u64, bps: i64) -> Option<i64> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.closed || link_id == 0 {
            return None;
        }
        let peer = guard.peers.get_mut(uid)?;
        if peer.active_link_id != link_id {
            return None;
        }
        peer.estimate_bps = bps;
        guard
            .peers
            .values()
            .filter(|p| p.active_link_id != 0 && p.estimate_bps > 0)
            .map(|p| p.estimate_bps)
            .min()
    }

    /// Queues one local ICE candidate for `uid`, enforcing the 64-candidate cap.
    pub fn queue_local_candidate(&self, uid: &str, c: &IceCandidate) -> Result<(), String> {
        let link_id = self
            .active_link_id(uid)
            .ok_or_else(|| "unknown call viewer".to_string())?;
        self.queue_local_candidate_for_link(uid, link_id, c)
    }

    /// Link-fenced variant of [`Self::queue_local_candidate`].
    pub fn queue_local_candidate_for_link(
        &self,
        uid: &str,
        link_id: u64,
        c: &IceCandidate,
    ) -> Result<(), String> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.closed {
            return Err("native call share is closed".to_string());
        }
        let Some(peer) = guard.peers.get_mut(uid) else {
            return Err("unknown call viewer".to_string());
        };
        if link_id == 0 || peer.active_link_id != link_id {
            return Err("stale call link".to_string());
        }
        if peer.local_count >= NATIVE_CALL_MAX_CANDIDATES {
            return Err("too many call candidates".to_string());
        }
        peer.local_count += 1;
        peer.local_candidates.push(CallCandidate {
            candidate: c.candidate.clone(),
            sdp_mid: Some(c.sdp_mid.clone()),
            sdp_mline_index: Some(c.sdp_mline_index),
        });
        Ok(())
    }

    /// Pops up to [`NATIVE_CALL_CANDIDATE_BATCH`] (16) queued local candidates
    /// for `uid`.
    pub fn take_local_candidate_batch(&self, uid: &str) -> Vec<CallCandidate> {
        let Some(link_id) = self.active_link_id(uid) else {
            return Vec::new();
        };
        self.take_local_candidate_batch_for_link(uid, link_id)
    }

    /// Link-fenced variant of [`Self::take_local_candidate_batch`].
    pub fn take_local_candidate_batch_for_link(
        &self,
        uid: &str,
        link_id: u64,
    ) -> Vec<CallCandidate> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.closed || link_id == 0 {
            return Vec::new();
        }
        let Some(peer) = guard.peers.get_mut(uid) else {
            return Vec::new();
        };
        if peer.active_link_id != link_id {
            return Vec::new();
        }
        let n = peer.local_candidates.len().min(NATIVE_CALL_CANDIDATE_BATCH);
        peer.local_candidates.drain(..n).collect()
    }

    /// Accepts a JSON-encoded remote `"candidates"` batch from `uid`, enforcing
    /// the 64-candidate cap per connection and payload size bound.
    pub fn accept_remote_candidates(
        &self,
        uid: &str,
        json_payload: &str,
    ) -> Result<Vec<IceCandidate>, String> {
        let link_id = self
            .active_link_id(uid)
            .ok_or_else(|| "unknown call viewer".to_string())?;
        self.accept_remote_candidates_for_link(uid, link_id, json_payload)
    }

    /// Link-fenced variant of [`Self::accept_remote_candidates`].
    pub fn accept_remote_candidates_for_link(
        &self,
        uid: &str,
        link_id: u64,
        json_payload: &str,
    ) -> Result<Vec<IceCandidate>, String> {
        if json_payload.len() > NATIVE_CALL_MAX_CANDIDATES_PAYLOAD {
            return Err("remote call candidates payload too large".to_string());
        }
        let list: Vec<CallCandidate> =
            serde_json::from_str(json_payload).map_err(|e| e.to_string())?;
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.closed {
            return Err("native call share is closed".to_string());
        }
        let Some(peer) = guard.peers.get_mut(uid) else {
            return Err("unknown call viewer".to_string());
        };
        if link_id == 0 || peer.active_link_id != link_id {
            return Err("stale call link".to_string());
        }
        if peer
            .remote_count
            .checked_add(list.len())
            .is_none_or(|total| total > NATIVE_CALL_MAX_CANDIDATES)
        {
            return Err("too many remote call candidates".to_string());
        }
        peer.remote_count += list.len();
        let converted: Vec<IceCandidate> = list
            .into_iter()
            .map(|entry| IceCandidate {
                candidate: entry.candidate,
                sdp_mid: entry.sdp_mid.unwrap_or_default(),
                sdp_mline_index: entry.sdp_mline_index.unwrap_or(0),
                peer: String::new(),
            })
            .collect();
        peer.remote_candidates.extend(converted.clone());
        Ok(converted)
    }

    /// Records a reconnect failure for `uid`, resetting its ICE candidate
    /// queues/counters and issuing a fresh link generation (or clearing
    /// `active_link_id` once consecutive failures exceed
    /// [`NATIVE_RECONNECT_LIMIT`] = 3).
    pub fn record_peer_lost(&self, uid: &str) -> bool {
        let Some(link_id) = self.active_link_id(uid) else {
            return false;
        };
        self.record_peer_lost_for_link(uid, link_id)
            .unwrap_or(false)
    }

    /// Link-fenced variant of [`Self::record_peer_lost`]. Returns `None` if
    /// closed, unknown viewer, or `link_id` does not match the current link;
    /// otherwise resets candidate state, rotates `active_link_id` for the next
    /// attempt, and returns `Some(exceeded)`.
    pub fn record_peer_lost_for_link(&self, uid: &str, link_id: u64) -> Option<bool> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.closed || link_id == 0 {
            return None;
        }
        if guard.peers.get(uid).map(|p| p.active_link_id) != Some(link_id) {
            return None;
        }
        let next_id = guard.next_link_id + 1;
        let peer = guard.peers.get_mut(uid)?;
        peer.reconnects += 1;
        peer.remote_candidates.clear();
        peer.remote_count = 0;
        peer.local_candidates.clear();
        peer.local_count = 0;
        peer.estimate_bps = 0;
        let exceeded = peer.reconnects > NATIVE_RECONNECT_LIMIT;
        if exceeded {
            peer.active_link_id = 0;
        } else {
            peer.active_link_id = next_id;
            guard.next_link_id = next_id;
        }
        Some(exceeded)
    }

    pub fn record_peer_connected(&self, uid: &str) {
        if let Some(link_id) = self.active_link_id(uid) {
            let _ = self.record_peer_connected_for_link(uid, link_id);
        }
    }

    /// Link-fenced variant of [`Self::record_peer_connected`]; returns `false`
    /// for stale links or when closed.
    pub fn record_peer_connected_for_link(&self, uid: &str, link_id: u64) -> bool {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.closed || link_id == 0 {
            return false;
        }
        let Some(peer) = guard.peers.get_mut(uid) else {
            return false;
        };
        if peer.active_link_id != link_id {
            return false;
        }
        peer.reconnects = 0;
        true
    }

    pub fn viewer_count(&self) -> usize {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.closed { 0 } else { guard.peers.len() }
    }

    pub fn is_closed(&self) -> bool {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).closed
    }

    pub fn close(&self) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.closed = true;
        guard.peers.clear();
    }
}
