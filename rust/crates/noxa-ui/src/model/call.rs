//! Voice/video call, stage tiles, stream quality and the screen-share picker.

use std::sync::Arc;

use noxa_client::app::ContactVerification;
use noxa_client::desktop::{AudioMode, Region};
use noxa_client_video::RgbaFrame;
use noxa_client_video::quality::SharePreset;
use serde::{Deserialize, Serialize};

use super::info::format_bitrate;

/// Format live stream telemetry (`1080p60 · 6.2 Mbps`) matching `shell-model.js`.
pub fn format_stream_stats(height: u32, fps: f32, bitrate_bps: u64) -> String {
    let resolution = if height > 0 {
        let rounded_fps = if fps.is_finite() && fps > 0.0 {
            fps.round() as u32
        } else {
            0
        };
        if rounded_fps > 0 {
            format!("{height}p{rounded_fps}")
        } else {
            format!("{height}p")
        }
    } else {
        String::new()
    };

    let bitrate = if bitrate_bps >= 1_000_000 {
        format!("{:.1} Mbps", bitrate_bps as f64 / 1_000_000.0)
    } else if bitrate_bps > 0 {
        format!("{} kbps", ((bitrate_bps as f64) / 1_000.0).round() as u64)
    } else {
        String::new()
    };

    match (resolution.is_empty(), bitrate.is_empty()) {
        (false, false) => format!("{resolution} · {bitrate}"),
        (false, true) => resolution,
        (true, false) => bitrate,
        (true, true) => String::new(),
    }
}

/// Voice / media diagnostics summary shown in the voice dock and diagnostics tab.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
pub struct VoiceDiagnosticsSummary {
    pub rtt_ms: u32,
    pub jitter_ms: f32,
    pub packet_loss_pct: f32,
    pub codec: String,
    pub bitrate_kbps: u32,
    pub e2ee_epoch: u64,
}

/// Three-step call connection status (`call-connection.css` #141).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CallConnectionPhase {
    #[default]
    Connecting,
    Connected,
    Media,
}

impl CallConnectionPhase {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Connecting => "Connecting…",
            Self::Connected => "Connected",
            Self::Media => "Voice active",
        }
    }
}

/// Active voice channel or private-call state.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
pub struct ActiveCallState {
    pub call_id: String,
    pub label: String,
    pub is_private_call: bool,
    pub incoming_ringing: bool,
    pub connection_phase: CallConnectionPhase,
    pub media_direction: String,
    pub duration_secs: u64,
    pub mic_muted: bool,
    pub deafened: bool,
    pub ptt_mode: bool,
    pub ptt_active: bool,
    #[serde(default)]
    pub mic_level: f32,
    pub camera_on: bool,
    pub screen_sharing: bool,
    /// It starts or stops; its button waits.
    #[serde(default)]
    pub camera_busy: bool,
    #[serde(default)]
    pub screen_busy: bool,
    /// The own camera or screen is being captured right now.
    #[serde(default)]
    pub live: bool,
    #[serde(default)]
    pub share: Option<OwnShareStatus>,
    pub low_bandwidth: bool,
    pub recording_active: bool,
    pub safety_number: Option<String>,
    #[serde(default)]
    pub verification: ContactVerification,
    pub diagnostics: VoiceDiagnosticsSummary,
}

/// The running share of this user's screen.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
pub struct OwnShareStatus {
    pub source: String,
    pub sound: AudioMode,
    /// What holds it up; empty while it is sent.
    pub notice: String,
    /// Why it is not sent as it was asked for.
    pub reduced: String,
    pub width: u32,
    pub height: u32,
    pub fps: f32,
    pub bitrate_bps: u64,
    pub viewers: Vec<String>,
    /// Also those whose names are not known; `None` in a private call.
    pub viewer_count: Option<u32>,
}

impl OwnShareStatus {
    /// `1920 × 1080 · 30 FPS · 4.20 Mbit/s · System sound · Watching: 2 (Ann, Bob)`
    #[must_use]
    pub fn summary(&self) -> String {
        let mut parts = Vec::new();
        if !self.notice.is_empty() {
            parts.push(self.notice.clone());
        } else if self.height > 0 {
            parts.push(format!("{} × {}", self.width, self.height));
            parts.push(format!("{:.0} FPS", self.fps));
            parts.push(format_bitrate(Some(self.bitrate_bps)));
        }
        let sound = match self.sound {
            AudioMode::None => "No sound",
            AudioMode::Application => "Sound of this window",
            AudioMode::System => "System sound",
        };
        parts.push(sound.to_owned());
        match (self.viewer_count, self.viewers.join(", ")) {
            (None, _) => {}
            (Some(0), _) => parts.push("Nobody is watching".to_owned()),
            (Some(n), names) if names.is_empty() => parts.push(format!("Watching: {n}")),
            (Some(n), names) => parts.push(format!("Watching: {n} ({names})")),
        }
        parts.join(" · ")
    }
}

/// Stage layout mode (`arctic-stage.css`).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum StageLayout {
    #[default]
    Grid,
    Focus,
    Stack,
    Theater,
}

/// Video stream quality tier selector.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum StreamQuality {
    #[default]
    Auto,
    High1080p60,
    Medium720p60,
    Low480p30,
    LowBandwidth,
}

impl StreamQuality {
    pub const ALL: &'static [StreamQuality] = &[
        Self::Auto,
        Self::High1080p60,
        Self::Medium720p60,
        Self::Low480p30,
        Self::LowBandwidth,
    ];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Auto => "Auto",
            Self::High1080p60 => "1080p60",
            Self::Medium720p60 => "720p60",
            Self::Low480p30 => "480p30",
            Self::LowBandwidth => "Low bandwidth",
        }
    }
}

/// Kind of video tile on the stage.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum VideoTileKind {
    #[default]
    Camera,
    ScreenShare,
}

/// Whether this user sees a camera or screen that somebody shows.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum StreamWatch {
    /// It can be watched, but the user has not asked for it.
    Offered,
    Starting,
    #[default]
    Watching,
    /// In a private call: always shown.
    Direct,
    /// It ended while it was watched.
    Ended,
    /// The user's own camera or screen.
    Own,
}

impl StreamWatch {
    #[must_use]
    pub const fn on(self) -> bool {
        matches!(self, Self::Watching | Self::Direct)
    }
}

/// One active video or screen-share tile on the stage.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
pub struct VideoTileState {
    pub id: String,
    pub owner_uid: String,
    pub owner_name: String,
    pub kind: VideoTileKind,
    pub height: u32,
    pub fps: f32,
    pub bitrate_bps: u64,
    pub is_live: bool,
    pub audio_source: bool,
    pub focused: bool,
    /// This user does not hear its sound.
    pub muted: bool,
    /// Percent of its sound for this user; `None`: it is not theirs to set.
    pub volume: Option<i32>,
    pub quality: StreamQuality,
    pub watch: StreamWatch,
    /// What to say about the picture, or instead of it.
    pub notice: String,
    /// The user can ask for the stream once more.
    pub retry: bool,
    /// The client IDs of those who watch it.
    pub viewers: Vec<String>,
    /// The server has smaller versions to choose from.
    pub qualities: bool,
    #[serde(skip)]
    pub picture: Option<Arc<RgbaFrame>>,
    /// Its size on the screen in pixels; `None` while nobody can see it.
    #[serde(skip)]
    pub shown: Option<[u32; 2]>,
}

impl VideoTileState {
    /// Human-readable telemetry summary (`1080p60 · 6.2 Mbps`).
    pub fn stats_summary(&self) -> String {
        format_stream_stats(self.height, self.fps, self.bitrate_bps)
    }
}

/// Active tab inside the collapsible Theater right panel (`arctic-stage.css`).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum StageSideTab {
    #[default]
    Chat,
    Viewers,
}

/// One selectable display or application window in the screen-share picker modal.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScreenShareSourceItem {
    pub id: String,
    pub title: String,
    pub app_name: String,
    pub is_display: bool,
    pub primary: bool,
    /// It covers its screen, as a running game does.
    pub game: bool,
    pub width: u32,
    pub height: u32,
    /// Optional decoded RGBA8 thumbnail `(width, height, pixels)` for preview cards.
    #[serde(skip)]
    pub thumbnail_rgba: Option<(u32, u32, Vec<u8>)>,
}

/// A large picture of the chosen source.
#[derive(Clone, PartialEq, Eq)]
pub struct SharePreview {
    pub source_id: String,
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

impl std::fmt::Debug for SharePreview {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} {}x{}", self.source_id, self.width, self.height)
    }
}

/// State for the Screen Share source picker modal (`DialogState::ScreenSharePicker`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScreenSharePickerState {
    pub loading: bool,
    pub sources: Vec<ScreenShareSourceItem>,
    pub selected_source_id: Option<String>,
    /// The sound with a whole screen.
    pub audio: AudioMode,
    /// The sound with a window; its own one until the user says otherwise.
    pub window_audio: Option<AudioMode>,
    /// The part of the screen to share.
    pub region: Option<Region>,
    #[serde(skip)]
    pub preview: Option<SharePreview>,
    #[serde(skip)]
    pub quality: SharePreset,
    /// Bits per second; 0 is automatic.
    pub ceiling: i64,
    pub error: Option<String>,
    /// Generation counter incremented whenever the picker opens, refreshes, or closes
    /// so cached GPU thumbnail textures are invalidated cleanly.
    #[serde(skip)]
    pub scan_gen: u64,
}

impl ScreenSharePickerState {
    #[must_use]
    pub fn chosen(&self) -> Option<&ScreenShareSourceItem> {
        let id = self.selected_source_id.as_ref()?;
        self.sources.iter().find(|s| s.id == *id)
    }

    /// The sound that goes with the chosen source.
    #[must_use]
    pub fn sound(&self) -> AudioMode {
        match self.chosen() {
            Some(s) if !s.is_display => self.window_audio.unwrap_or(AudioMode::Application),
            // A whole screen has no window whose sound could be taken.
            _ if self.audio == AudioMode::Application => AudioMode::None,
            _ => self.audio,
        }
    }
}
