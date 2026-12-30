//! Declarative UI state and action model bridging `noxa-ui` to `noxa-client`.
//!
//! Every view renders purely from `&mut UiState` and emits typed `UiAction`
//! values for the host/runtime layer to execute asynchronously.

use std::fmt;

use noxa_client::{Bookmark, RecentServer, Settings, TrustStatus};
use serde::{Deserialize, Serialize};
use zeroize::Zeroize as _;

use crate::animations::{
    CONNECT_QUIP_SWAP_SECS, CONNECT_SPLASH_MIN_VISIBLE_SECS, CONNECT_SPLASH_OUT_SECS,
    CONNECT_SPLASH_QUIP_SECS, UPDATE_BLOOM_SECS, UPDATE_INTRO_DURATION_SECS,
    UPDATE_INTRO_REDUCED_DURATION_SECS, UPDATE_LOGO_TWEEN_SECS, connect_quip,
    shuffled_quip_indices,
};
use crate::audio_catalog::SpeechLocale;
use crate::theme::ThemeId;

/// Maximum number of concurrent floating toast notifications kept in `UiState`.
pub const MAX_TOASTS: usize = 8;

/// Clamp a finite `f32` to `[lo, hi]`, returning `lo` when non-finite.
pub fn safe_clamp_f32(v: f32, lo: f32, hi: f32) -> f32 {
    if v.is_finite() { v.clamp(lo, hi) } else { lo }
}

/// Clamp a finite `f32` to `[0.0, 1.0]`, returning `0.0` when non-finite.
pub fn safe_unit_f32(v: f32) -> f32 {
    safe_clamp_f32(v, 0.0, 1.0)
}

/// Strip C0/DEL/C1 control characters and Unicode BiDi override/isolate marks
/// from untrusted single-line display metadata (filenames, nicknames, addresses,
/// domains, fingerprints).
pub fn sanitize_display_text(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        let code = ch as u32;
        let is_c0 = code <= 0x1F;
        let is_del_or_c1 = (0x7F..=0x9F).contains(&code);
        let is_bidi = matches!(
            code,
            0x061C | 0x200E | 0x200F | 0x202A..=0x202E | 0x2066..=0x2069
        );
        if is_c0 || is_del_or_c1 || is_bidi {
            continue;
        }
        out.push(ch);
    }
    out
}

/// Strip BiDi overrides and control characters from untrusted multiline text
/// (server rules, release notes) while preserving `\n` and `\t`.
pub fn sanitize_multiline_text(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if ch == '\n' || ch == '\t' {
            out.push(ch);
            continue;
        }
        let code = ch as u32;
        let is_c0 = code <= 0x1F;
        let is_del_or_c1 = (0x7F..=0x9F).contains(&code);
        let is_bidi = matches!(
            code,
            0x061C | 0x200E | 0x200F | 0x202A..=0x202E | 0x2066..=0x2069
        );
        if is_c0 || is_del_or_c1 || is_bidi {
            continue;
        }
        out.push(ch);
    }
    out
}

/// Validate that a link preview URL uses `http://` or `https://` (ASCII
/// case-insensitive), has a non-empty host, and contains no control, BiDi,
/// or whitespace bytes.
pub fn is_safe_http_url(raw: &str) -> bool {
    if raw.is_empty() {
        return false;
    }
    if raw.chars().any(|ch| {
        let code = ch as u32;
        ch.is_whitespace()
            || code <= 0x1F
            || (0x7F..=0x9F).contains(&code)
            || matches!(
                code,
                0x061C | 0x200E | 0x200F | 0x202A..=0x202E | 0x2066..=0x2069
            )
    }) {
        return false;
    }
    let rest = if raw.len() >= 8 && raw[..8].eq_ignore_ascii_case("https://") {
        &raw[8..]
    } else if raw.len() >= 7 && raw[..7].eq_ignore_ascii_case("http://") {
        &raw[7..]
    } else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() || authority.contains('@') {
        return false;
    }
    let host = if let Some(after_open) = authority.strip_prefix('[') {
        // IPv6 literal `[::1]` or `[::1]:8080`
        let Some(end) = after_open.find(']') else {
            return false;
        };
        let inner = &after_open[..end];
        if inner.is_empty() {
            return false;
        }
        let trailing = &after_open[end + 1..];
        if !trailing.is_empty()
            && !trailing
                .strip_prefix(':')
                .is_some_and(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
        {
            return false;
        }
        inner
    } else if let Some((h, port)) = authority.split_once(':') {
        if port.is_empty() || !port.bytes().all(|b| b.is_ascii_digit()) {
            return false;
        }
        h
    } else {
        authority
    };
    !host.is_empty() && !host.starts_with('.') && !host.ends_with('.')
}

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

/// Extract the leading alphanumeric uppercase initial for a server badge (`shell-model.js`).
pub fn server_initial(name: &str) -> String {
    name.chars()
        .find(|c| c.is_alphanumeric())
        .map(|c| c.to_uppercase().to_string())
        .unwrap_or_default()
}

/// Connection quality bucket matching `app-shell.css` & `ui-egui` spike.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ConnectionQuality {
    #[default]
    Unknown,
    Good,
    Fair,
    Poor,
}

impl ConnectionQuality {
    /// Classify a round-trip latency in milliseconds (`<100` good, `<250` fair, else poor).
    pub const fn from_latency_ms(ms: Option<u32>) -> Self {
        match ms {
            None => Self::Unknown,
            Some(0..=99) => Self::Good,
            Some(100..=249) => Self::Fair,
            Some(_) => Self::Poor,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::Good => "good",
            Self::Fair => "fair",
            Self::Poor => "poor",
        }
    }
}

/// User online presence state.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PresenceStatus {
    #[default]
    Online,
    Away,
    Busy,
    Offline,
}

/// End-to-end encryption visual badge state (`arctic-dm.css`).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum E2eeBadgeState {
    #[default]
    None,
    /// Encrypted (lock icon).
    Encrypted,
    /// Encrypted & peer identity verified (shield icon).
    Verified,
    /// Missing key / identity key changed warning.
    Warning,
}

/// Kind of channel in the sidebar tree.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ChannelKind {
    #[default]
    Voice,
    Text,
}

/// One node in the server channel tree.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChannelTreeItem {
    pub id: i64,
    pub parent_id: i64,
    pub name: String,
    pub topic: String,
    pub kind: ChannelKind,
    pub depth: u8,
    pub collapsed: bool,
    pub locked: bool,
    pub password_protected: bool,
    pub recording: bool,
    pub unread_count: u32,
    pub mention_count: u32,
    pub user_limit: u32,
    pub is_current_voice: bool,
    #[serde(default)]
    pub access_denied: bool,
    #[serde(default)]
    pub slow_mode_secs: u32,
    #[serde(default)]
    pub system_kind: String,
}

/// One member in the server roster.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemberEntry {
    pub unique_id: String,
    #[serde(default)]
    pub client_id: String,
    pub nickname: String,
    pub avatar_initials: String,
    pub avatar_color_hex: String,
    pub presence: PresenceStatus,
    pub voice_channel_id: i64,
    pub muted: bool,
    #[serde(default)]
    pub server_muted: bool,
    pub deafened: bool,
    pub speaking: bool,
    pub streaming: bool,
    pub watching_stream: bool,
    pub connecting: bool,
    pub key_pending: bool,
    pub role_name: String,
    pub role_color_hex: String,
    pub is_self: bool,
}

/// Compact reply preview attached to a message.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplyPreview {
    pub message_id: u64,
    pub author_name: String,
    pub excerpt: String,
}

/// One emoji reaction chip under a message.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReactionChip {
    pub emoji: String,
    pub count: u32,
    pub reacted_by_self: bool,
}

/// File or voice-note attachment on a message.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
pub struct AttachmentItem {
    pub id: String,
    pub file_name: String,
    pub size_bytes: u64,
    pub mime_type: String,
    pub encrypted: bool,
    pub upload_progress: Option<f32>,
    pub download_progress: Option<f32>,
    pub is_voice_note: bool,
    pub duration_secs: Option<f32>,
}

/// One option inside an inline poll.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PollOptionItem {
    pub id: String,
    pub label: String,
    pub votes: u32,
    pub voted_by_self: bool,
}

/// Inline chat poll widget data.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PollItem {
    pub id: String,
    pub question: String,
    pub options: Vec<PollOptionItem>,
    pub total_votes: u32,
    pub multi_select: bool,
    pub closed: bool,
}

/// Provider kind for link preview cards (`midnight.css`).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum LinkPreviewKind {
    #[default]
    Generic,
    YouTube,
    XPost,
    VideoPortal,
}

/// Embedded link, YouTube, or X preview card.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinkPreviewCard {
    pub kind: LinkPreviewKind,
    pub provider_label: String,
    pub title: String,
    pub author: String,
    pub description: String,
    pub site: String,
    pub url: String,
    pub image_blocked: bool,
}

/// Delivery / read receipt indicator for DM messages.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DeliveryReceipt {
    Sending,
    Sent,
    Delivered,
    Read,
    Failed,
}

/// One message rendered inside the virtualized chat log.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChatMessageItem {
    pub id: u64,
    pub author_uid: String,
    pub author_name: String,
    pub author_initials: String,
    pub author_color_hex: String,
    pub timestamp: String,
    /// Unix epoch milliseconds for accurate 5-minute message grouping and formatting.
    #[serde(default)]
    pub sent_at_ms: i64,
    pub text: String,
    pub edited: bool,
    pub is_self: bool,
    pub is_system: bool,
    pub e2ee_state: E2eeBadgeState,
    pub reply_to: Option<ReplyPreview>,
    pub reactions: Vec<ReactionChip>,
    pub thread_count: u32,
    pub pinned: bool,
    pub saved: bool,
    pub attachments: Vec<AttachmentItem>,
    pub poll: Option<PollItem>,
    pub link_preview: Option<LinkPreviewCard>,
    pub receipt: Option<DeliveryReceipt>,
}

/// Direct message or private group entry in the DM sidebar.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DmConversationItem {
    pub id: String,
    pub peer_uid: String,
    pub title: String,
    pub is_group: bool,
    pub member_count: u32,
    pub presence: PresenceStatus,
    pub last_preview: String,
    pub last_timestamp: String,
    pub unread_count: u32,
    pub e2ee_state: E2eeBadgeState,
    pub typing_peers: Vec<String>,
    pub disappearing_ttl_secs: Option<u64>,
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
    pub low_bandwidth: bool,
    pub recording_active: bool,
    pub safety_number: Option<String>,
    pub e2ee_verified: bool,
    pub diagnostics: VoiceDiagnosticsSummary,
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
    pub muted: bool,
    pub quality: StreamQuality,
}

impl VideoTileState {
    /// Human-readable telemetry summary (`1080p60 · 6.2 Mbps`).
    pub fn stats_summary(&self) -> String {
        format_stream_stats(self.height, self.fps, self.bitrate_bps)
    }
}

mod trust_status_serde {
    use noxa_client::TrustStatus;
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(v: &TrustStatus, s: S) -> Result<S::Ok, S::Error> {
        let tag = match v {
            TrustStatus::Unknown => "unknown",
            TrustStatus::Ok => "ok",
            TrustStatus::Mismatch => "mismatch",
        };
        s.serialize_str(tag)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<TrustStatus, D::Error> {
        let raw = String::deserialize(d)?;
        match raw.as_str() {
            "ok" => Ok(TrustStatus::Ok),
            "mismatch" => Ok(TrustStatus::Mismatch),
            _ => Ok(TrustStatus::Unknown),
        }
    }
}

/// TOFU certificate verification prompt (`noxa_client::TrustStatus`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TofuPrompt {
    pub server_addr: String,
    pub fingerprint: String,
    pub previous_fingerprint: Option<String>,
    #[serde(with = "trust_status_serde")]
    pub trust_status: TrustStatus,
}

impl TofuPrompt {
    /// Returns `true` when the certificate fingerprint changed from a previously pinned value.
    pub const fn is_mismatch(&self) -> bool {
        matches!(self.trust_status, TrustStatus::Mismatch)
    }
}

/// Server rules acceptance prompt shown before entering a server.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RulesPrompt {
    pub server_name: String,
    pub version: String,
    pub rules_text: String,
    pub accepted_checked: bool,
}

/// Target field highlighted by a login validation/auth error (`login.css`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum LoginErrorField {
    Addr,
    Nickname,
    Password,
    ServerPassword,
}

/// Login / connect screen state.
///
/// `password` and `server_password` are excluded from serialization and redacted
/// in `Debug` output so credentials cannot leak into logs, snapshots, or crash reports.
#[derive(Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoginFormState {
    pub addr: String,
    pub nickname: String,
    pub display_name: String,
    #[serde(skip)]
    pub password: String,
    #[serde(skip)]
    pub server_password: String,
    pub remember_password: bool,
    pub has_saved_password: bool,
    pub password_hint: Option<String>,
    pub guest_mode: bool,
    pub connecting: bool,
    pub error: Option<String>,
    pub error_category: Option<String>,
    pub error_field: Option<LoginErrorField>,
    pub error_technical_details: Option<String>,
    pub error_details_expanded: bool,
    pub passkey_prompt: Option<String>,
    pub tofu_prompt: Option<TofuPrompt>,
    pub rules_prompt: Option<RulesPrompt>,
    pub bookmarks: Vec<Bookmark>,
    pub recents: Vec<RecentServer>,
    pub identity_uid_short: String,
    pub client_version: String,
    pub options_expanded: bool,
    pub motion_paused: bool,
    /// When `true`, the login view will request focus on `#login-addr` on the next frame.
    #[serde(skip)]
    pub focus_addr_requested: bool,
}

impl fmt::Debug for LoginFormState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LoginFormState")
            .field("addr", &self.addr)
            .field("nickname", &self.nickname)
            .field("display_name", &self.display_name)
            .field("password", &"[REDACTED]")
            .field("server_password", &"[REDACTED]")
            .field("remember_password", &self.remember_password)
            .field("has_saved_password", &self.has_saved_password)
            .field("password_hint", &self.password_hint)
            .field("guest_mode", &self.guest_mode)
            .field("connecting", &self.connecting)
            .field("error", &self.error)
            .field("error_category", &self.error_category)
            .field("error_field", &self.error_field)
            .field("error_technical_details", &self.error_technical_details)
            .field("error_details_expanded", &self.error_details_expanded)
            .field("passkey_prompt", &self.passkey_prompt)
            .field("tofu_prompt", &self.tofu_prompt)
            .field("rules_prompt", &self.rules_prompt)
            .field("bookmarks", &self.bookmarks)
            .field("recents", &self.recents)
            .field("identity_uid_short", &self.identity_uid_short)
            .field("client_version", &self.client_version)
            .field("options_expanded", &self.options_expanded)
            .field("motion_paused", &self.motion_paused)
            .finish()
    }
}

impl Drop for LoginFormState {
    fn drop(&mut self) {
        self.password.zeroize();
        self.server_password.zeroize();
    }
}

/// Connection-lost / reconnecting overlay state (`connection-overlay.css`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ConnectionOverlayState {
    Checking,
    Reconnecting {
        attempt: u32,
        next_retry_secs: Option<f32>,
    },
    Disconnected {
        reason: Option<String>,
    },
}

/// C04 full-screen connect splash state (`connect-splash.js` / `.css`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ConnectSplashState {
    pub host: String,
    pub elapsed_secs: f32,
    pub settled: bool,
    pub leaving: bool,
    pub leaving_elapsed_secs: f32,
    pub quip_order: Vec<usize>,
    pub quip_pos: usize,
    pub quip_timer_secs: f32,
    pub quip_swap_elapsed: f32,
    pub german: bool,
    pub seed: u64,
}

impl ConnectSplashState {
    /// Start a new C04 connect splash for `host`.
    pub fn start(host: impl Into<String>, german: bool, seed: u64) -> Self {
        Self {
            host: host.into(),
            elapsed_secs: 0.0,
            settled: false,
            leaving: false,
            leaving_elapsed_secs: 0.0,
            quip_order: shuffled_quip_indices(seed, None),
            quip_pos: 0,
            quip_timer_secs: 0.0,
            quip_swap_elapsed: 0.0,
            german,
            seed,
        }
    }

    /// Return the currently active playful quip string.
    pub fn current_quip(&self) -> &'static str {
        let idx = self.quip_order.get(self.quip_pos).copied().unwrap_or(0);
        connect_quip(idx, self.german)
    }

    /// Signal that the connection succeeded: stop orbiting comet, rest bars,
    /// wait until 3s min hold, then fade out over 260ms.
    pub fn settle(&mut self) {
        self.settled = true;
    }

    /// Advance splash timers; returns `false` when the splash has finished and should be removed.
    pub fn tick(&mut self, dt_secs: f32, reduce_motion: bool) -> bool {
        let dt = if dt_secs.is_finite() && dt_secs > 0.0 {
            dt_secs.min(0.25)
        } else {
            0.0
        };
        self.elapsed_secs += dt;
        self.quip_swap_elapsed = (self.quip_swap_elapsed + dt).min(CONNECT_QUIP_SWAP_SECS);

        if self.settled {
            if reduce_motion {
                return false;
            }
            if !self.leaving && self.elapsed_secs >= CONNECT_SPLASH_MIN_VISIBLE_SECS {
                self.leaving = true;
                self.leaving_elapsed_secs = 0.0;
            }
            if self.leaving {
                self.leaving_elapsed_secs += dt;
                if self.leaving_elapsed_secs >= CONNECT_SPLASH_OUT_SECS {
                    return false;
                }
            }
            return true;
        }

        // Rotate playful quips every 2400ms while connecting
        self.quip_timer_secs += dt;
        if self.quip_timer_secs >= CONNECT_SPLASH_QUIP_SECS {
            self.quip_timer_secs -= CONNECT_SPLASH_QUIP_SECS;
            self.quip_pos += 1;
            if self.quip_pos >= self.quip_order.len() {
                let last = self.quip_order.last().copied();
                self.seed = self.seed.wrapping_add(1);
                self.quip_order = shuffled_quip_indices(self.seed, last);
                self.quip_pos = 0;
            }
            self.quip_swap_elapsed = 0.0;
        }
        true
    }
}

/// C20 post-update intro overlay state (`update-intro.js` / `connect-splash.css`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UpdateIntroState {
    pub elapsed_secs: f32,
    pub leaving: bool,
    pub leaving_elapsed_secs: f32,
    pub duration_secs: f32,
}

impl UpdateIntroState {
    /// Start the 4.5s C20 post-update greeting.
    pub fn start() -> Self {
        Self {
            elapsed_secs: 0.0,
            leaving: false,
            leaving_elapsed_secs: 0.0,
            duration_secs: UPDATE_INTRO_DURATION_SECS,
        }
    }

    /// Begin the 260ms fade-out (instant under reduced motion).
    pub fn begin_leave(&mut self) {
        if !self.leaving {
            self.leaving = true;
            self.leaving_elapsed_secs = 0.0;
        }
    }

    /// Advance intro timers; returns `false` when the intro is complete.
    pub fn tick(&mut self, dt_secs: f32, reduce_motion: bool) -> bool {
        let dt = if dt_secs.is_finite() && dt_secs > 0.0 {
            dt_secs.min(0.25)
        } else {
            0.0
        };
        self.elapsed_secs += dt;
        let max_dur = if reduce_motion {
            self.duration_secs.min(UPDATE_INTRO_REDUCED_DURATION_SECS)
        } else {
            self.duration_secs
        };
        if !self.leaving && self.elapsed_secs >= max_dur {
            if reduce_motion {
                return false;
            }
            self.leaving = true;
            self.leaving_elapsed_secs = 0.0;
        }
        if self.leaving {
            if reduce_motion {
                return false;
            }
            self.leaving_elapsed_secs += dt;
            if self.leaving_elapsed_secs >= CONNECT_SPLASH_OUT_SECS {
                return false;
            }
        }
        true
    }
}

/// Active view mode for the center workspace pane.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CenterViewMode {
    #[default]
    ChannelChat,
    ChannelFiles,
    DirectMessages,
    Stage,
}

/// Scope target selector in the chat composer.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ComposerScope {
    #[default]
    Channel,
    Server,
    Direct,
}

impl ComposerScope {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Channel => "This channel",
            Self::Server => "Entire server",
            Self::Direct => "Direct message",
        }
    }
}

/// Sort column for the 5-column channel File Browser (`files.css`).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum FileSortColumn {
    #[default]
    Name,
    Kind,
    Size,
    Encrypted,
}

/// Active tab inside the collapsible Theater right panel (`arctic-stage.css`).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum StageSideTab {
    #[default]
    Chat,
    Viewers,
}

/// State of one connected (or connecting) server tab.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
pub struct ServerTabState {
    pub tab_id: String,
    pub label: String,
    pub addr: String,
    pub nickname: String,
    pub server_summary: String,
    pub server_version: String,
    pub connected: bool,
    pub reconnecting: bool,
    pub connection_overlay: Option<ConnectionOverlayState>,
    pub latency_ms: Option<u32>,
    pub unread_count: u32,
    pub has_mention: bool,
    pub center_mode: CenterViewMode,
    pub active_channel_id: i64,
    pub voice_channel_id: i64,
    pub active_dm_id: Option<String>,
    pub selected_member_uid: Option<String>,
    pub channel_filter: String,
    #[serde(default)]
    pub tree_tools_open: bool,
    pub dm_filter: String,
    pub file_search_query: String,
    pub file_sort_col: FileSortColumn,
    pub file_sort_desc: bool,
    pub chat_search_query: String,
    pub chat_search_open: bool,
    pub pinned_only: bool,
    pub saved_only: bool,
    pub active_thread_msg_id: Option<u64>,
    pub details_open: bool,
    pub composer_text: String,
    pub composer_scope: ComposerScope,
    pub reply_to: Option<ReplyPreview>,
    #[serde(default)]
    pub editing_msg_id: Option<u64>,
    #[serde(default)]
    pub editing_msg_text: String,
    #[serde(default)]
    pub highlighted_msg_id: Option<u64>,
    #[serde(default)]
    pub channel_typing_peers: Vec<String>,
    pub send_error: Option<String>,
    #[serde(skip)]
    pub last_submitted_draft: Option<(String, Option<ReplyPreview>)>,
    pub stage_layout: StageLayout,
    pub stage_fullscreen: bool,
    pub stage_split_ratio: f32,
    pub stage_side_panel_collapsed: bool,
    pub stage_side_tab: StageSideTab,
    pub channels: Vec<ChannelTreeItem>,
    pub members: Vec<MemberEntry>,
    pub messages: Vec<ChatMessageItem>,
    pub dm_conversations: Vec<DmConversationItem>,
    pub active_call: Option<ActiveCallState>,
    pub video_tiles: Vec<VideoTileState>,
}

impl ServerTabState {
    /// Connection quality derived from current RTT latency.
    pub const fn quality(&self) -> ConnectionQuality {
        ConnectionQuality::from_latency_ms(self.latency_ms)
    }

    /// Look up the currently open channel item.
    pub fn active_channel(&self) -> Option<&ChannelTreeItem> {
        self.channels
            .iter()
            .find(|c| c.id == self.active_channel_id)
    }

    /// Look up the currently selected DM conversation.
    pub fn active_dm(&self) -> Option<&DmConversationItem> {
        let id = self.active_dm_id.as_deref()?;
        self.dm_conversations.iter().find(|d| d.id == id)
    }

    /// Restore a failed message draft and reply target without overwriting text
    /// the user has already started typing since the failed submission.
    pub fn restore_failed_send(&mut self, text: String, reply_to: Option<ReplyPreview>) {
        if self.composer_text.trim().is_empty() {
            self.composer_text = text;
        }
        if self.reply_to.is_none() {
            self.reply_to = reply_to;
        }
    }
}

/// Settings dialog categories covering every noXa preference group.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SettingsTab {
    #[default]
    AccountIdentity,
    DevicesE2eeTrust,
    AudioVoice,
    VideoCapture,
    HotkeysPtt,
    AppearanceThemes,
    NotificationsSounds,
    GamingOverlay,
    NetworkDiagnostics,
    Updates,
}

impl SettingsTab {
    pub const ALL: &'static [SettingsTab] = &[
        Self::AccountIdentity,
        Self::DevicesE2eeTrust,
        Self::AudioVoice,
        Self::VideoCapture,
        Self::HotkeysPtt,
        Self::AppearanceThemes,
        Self::NotificationsSounds,
        Self::GamingOverlay,
        Self::NetworkDiagnostics,
        Self::Updates,
    ];

    pub const fn label(self) -> &'static str {
        match self {
            Self::AccountIdentity => "Account & Identity",
            Self::DevicesE2eeTrust => "Devices & E2EE Trust",
            Self::AudioVoice => "Audio & Voice",
            Self::VideoCapture => "Video & Capture",
            Self::HotkeysPtt => "Hotkeys & PTT",
            Self::AppearanceThemes => "Appearance & Themes",
            Self::NotificationsSounds => "Notifications & Sounds",
            Self::GamingOverlay => "Gaming Overlay",
            Self::NetworkDiagnostics => "Network & Diagnostics",
            Self::Updates => "Updates",
        }
    }

    pub const fn description(self) -> &'static str {
        match self {
            Self::AccountIdentity => {
                "Local cryptographic identity, display name, and key protection."
            }
            Self::DevicesE2eeTrust => {
                "Linked devices, verified contacts, and end-to-end encryption defaults."
            }
            Self::AudioVoice => {
                "Capture and playback devices, push-to-talk, VAD, and voice processing."
            }
            Self::VideoCapture => {
                "Camera selection, frame rate, background effects, and low-bandwidth mode."
            }
            Self::HotkeysPtt => {
                "Global push-to-talk, mute, deafen, compact, and whisper reply bindings."
            }
            Self::AppearanceThemes => {
                "Color theme, custom accent, typography, reduced motion, and chat layout."
            }
            Self::NotificationsSounds => {
                "Sound cues, spoken notifications (EN/DE), and do-not-disturb schedules."
            }
            Self::GamingOverlay => {
                "In-game HUD anchor position, opacity, scale, and safe-zone avoidance."
            }
            Self::NetworkDiagnostics => {
                "Transport recovery, QUIC preference, and connection benchmark tools."
            }
            Self::Updates => {
                "Signed update checks, automatic installation, and release channel status."
            }
        }
    }
}

/// Linked device summary shown in Settings -> Devices & E2EE Trust.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinkedDeviceEntry {
    pub device_id: String,
    pub label: String,
    pub fingerprint: String,
    pub is_current: bool,
    pub verified: bool,
    pub last_seen: String,
}

/// Editable settings draft bound to the Settings modal.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct SettingsDraft {
    pub settings: Settings,
    #[serde(skip)]
    pub committed_snapshot: Option<Settings>,
    pub active_tab: SettingsTab,
    pub search_query: String,
    pub dirty: bool,
    pub save_status: Option<String>,
    pub identity_uid: String,
    /// Passphrase entered in the Account & Identity tab for encrypted identity export.
    #[serde(skip)]
    pub export_passphrase: String,
    /// Optional destination path override for encrypted identity export.
    #[serde(skip)]
    pub export_path: String,
    pub capture_devices: Vec<String>,
    pub playback_devices: Vec<String>,
    pub camera_devices: Vec<String>,
    pub linked_devices: Vec<LinkedDeviceEntry>,
    pub speech_locale: SpeechLocale,
}

impl std::fmt::Debug for SettingsDraft {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SettingsDraft")
            .field("settings", &self.settings)
            .field("committed_snapshot", &self.committed_snapshot)
            .field("active_tab", &self.active_tab)
            .field("search_query", &self.search_query)
            .field("dirty", &self.dirty)
            .field("save_status", &self.save_status)
            .field("identity_uid", &self.identity_uid)
            .field(
                "export_passphrase",
                if self.export_passphrase.is_empty() {
                    &""
                } else {
                    &"[REDACTED]"
                },
            )
            .field("export_path", &self.export_path)
            .field("capture_devices", &self.capture_devices)
            .field("playback_devices", &self.playback_devices)
            .field("camera_devices", &self.camera_devices)
            .field("linked_devices", &self.linked_devices)
            .field("speech_locale", &self.speech_locale)
            .finish()
    }
}

impl Default for SettingsDraft {
    fn default() -> Self {
        Self::from_settings(Settings::default())
    }
}

impl SettingsDraft {
    pub fn from_settings(settings: Settings) -> Self {
        let speech_locale = SpeechLocale::from_code(&settings.speech_language);
        Self {
            settings,
            committed_snapshot: None,
            active_tab: SettingsTab::AccountIdentity,
            search_query: String::new(),
            dirty: false,
            save_status: None,
            identity_uid: String::new(),
            export_passphrase: String::new(),
            export_path: String::new(),
            capture_devices: vec!["System Default".to_owned()],
            playback_devices: vec!["System Default".to_owned()],
            camera_devices: vec!["System Default".to_owned()],
            linked_devices: Vec::new(),
            speech_locale,
        }
    }

    /// Snapshot the committed settings before opening the Settings modal so
    /// Cancel / Close / Escape can revert uncommitted edits cleanly.
    pub fn begin_edit(&mut self) {
        if self.committed_snapshot.is_none() {
            self.committed_snapshot = Some(self.settings.clone());
        }
    }

    /// Revert any uncommitted edits back to the pre-edit snapshot.
    pub fn cancel_edit(&mut self) {
        if let Some(snapshot) = self.committed_snapshot.take() {
            self.settings = snapshot;
            self.speech_locale = SpeechLocale::from_code(&self.settings.speech_language);
        }
        self.export_passphrase.zeroize();
        self.dirty = false;
    }

    /// Mark the current draft settings as committed.
    pub fn commit_edit(&mut self) {
        self.committed_snapshot = None;
        self.export_passphrase.zeroize();
        self.dirty = false;
    }
}

impl Drop for SettingsDraft {
    fn drop(&mut self) {
        self.export_passphrase.zeroize();
    }
}

/// Admin / server management modal tab.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AdminTab {
    #[default]
    Roles,
    Moderation,
    AuditLog,
    Webhooks,
    ChannelInvites,
}

impl AdminTab {
    pub const ALL: &'static [AdminTab] = &[
        Self::Roles,
        Self::Moderation,
        Self::AuditLog,
        Self::Webhooks,
        Self::ChannelInvites,
    ];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Roles => "Roles",
            Self::Moderation => "Moderation",
            Self::AuditLog => "Audit Log",
            Self::Webhooks => "Webhooks",
            Self::ChannelInvites => "Channel Invites",
        }
    }
}

/// Editable role summary in the Admin panel.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdminRoleEntry {
    pub id: String,
    pub name: String,
    pub color_hex: String,
    pub member_count: u32,
    pub capabilities: Vec<(String, bool)>,
}

/// Active ban entry in the Moderation tab.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BanEntry {
    pub id: String,
    pub target_name: String,
    pub reason: String,
    pub expires_at: String,
}

/// Audit log row in the Admin panel.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditLogEntry {
    pub timestamp: String,
    pub actor: String,
    pub action: String,
    pub detail: String,
}

/// Webhook summary in the Admin panel.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebhookEntry {
    pub id: String,
    pub name: String,
    pub channel_name: String,
    pub enabled: bool,
}

/// Admin / Roles / Moderation / Audit / Webhooks / Invites modal state.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdminPanelState {
    pub active_tab: AdminTab,
    pub roles: Vec<AdminRoleEntry>,
    pub selected_role_id: Option<String>,
    pub bans: Vec<BanEntry>,
    pub ban_filter: String,
    pub audit_entries: Vec<AuditLogEntry>,
    pub audit_filter: String,
    pub webhooks: Vec<WebhookEntry>,
    pub new_webhook_name: String,
    pub invite_channel_id: i64,
    pub invite_access_kind: String,
    pub invite_url: String,
    pub status_message: Option<String>,
}

/// Auto-updater lifecycle phase (`updater.css`, `noxa-client-updater`).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum UpdaterPhase {
    #[default]
    Idle,
    Checking,
    Available,
    Downloading,
    Verifying,
    Installing,
    ReadyToRestart,
    Error,
}

impl UpdaterPhase {
    /// Returns `true` while the updater modal must stay open and cannot be closed.
    pub const fn locks_modal_close(self) -> bool {
        matches!(self, Self::Downloading | Self::Verifying | Self::Installing)
    }

    /// Returns `true` when the L04 packet-assembly download view should be displayed.
    pub const fn is_download_view(self) -> bool {
        matches!(
            self,
            Self::Downloading | Self::Verifying | Self::Installing | Self::ReadyToRestart
        )
    }
}

/// Top-bar updater indicator and L04 updater progress/restart modal state.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
pub struct UpdaterBannerState {
    pub visible: bool,
    pub phase: UpdaterPhase,
    pub current_version: String,
    pub target_version: String,
    pub progress_pct: f32,
    pub downloaded_bytes: u64,
    pub total_bytes: u64,
    pub speed_bps: u64,
    pub is_patch: bool,
    pub patch_size_bytes: u64,
    pub cancelling: bool,
    pub countdown_secs: Option<f32>,
    pub auto_install_secs: Option<f32>,
    pub release_notes: String,
    pub error_message: Option<String>,
    /// Elapsed time of the `540ms` L04 download bloom animation.
    #[serde(skip)]
    pub download_bloom_elapsed: f32,
    /// Smoothed `[0.0, 1.0]` download ratio currently painted by the L04 packet logo.
    #[serde(skip)]
    pub shown_progress_ratio: Option<f32>,
    #[serde(skip)]
    pub tween_from_ratio: f32,
    #[serde(skip)]
    pub tween_target_ratio: Option<f32>,
    #[serde(skip)]
    pub tween_elapsed_secs: f32,
}

impl UpdaterBannerState {
    /// Measured download ratio `[0.0, 1.0]` when byte progress is known (`update-core.js`).
    pub fn measured_ratio(&self) -> Option<f32> {
        if matches!(
            self.phase,
            UpdaterPhase::Verifying | UpdaterPhase::Installing | UpdaterPhase::ReadyToRestart
        ) {
            return Some(1.0);
        }
        if self.total_bytes > 0 {
            Some(
                ((self.downloaded_bytes as f64) / (self.total_bytes as f64)).clamp(0.0, 1.0) as f32,
            )
        } else if self.progress_pct.is_finite() && self.progress_pct > 0.0 {
            Some((self.progress_pct / 100.0).clamp(0.0, 1.0))
        } else {
            None
        }
    }

    /// Tick L04 download bloom, 420ms cubic-out packet ratio tween, and countdowns.
    pub fn tick(&mut self, dt_secs: f32, reduce_motion: bool) {
        let dt = if dt_secs.is_finite() && dt_secs > 0.0 {
            dt_secs.min(0.25)
        } else {
            0.0
        };
        if self.phase.is_download_view() {
            if reduce_motion {
                self.download_bloom_elapsed = UPDATE_BLOOM_SECS;
            } else {
                self.download_bloom_elapsed =
                    (self.download_bloom_elapsed + dt).min(UPDATE_BLOOM_SECS);
            }
        } else {
            self.download_bloom_elapsed = 0.0;
        }

        let target = self.measured_ratio();
        if target != self.tween_target_ratio {
            match (self.shown_progress_ratio, target) {
                (Some(cur), Some(next)) if next > cur && !reduce_motion => {
                    self.tween_from_ratio = cur;
                    self.tween_target_ratio = Some(next);
                    self.tween_elapsed_secs = 0.0;
                }
                (None, Some(next)) if next > 0.0 && !reduce_motion => {
                    self.tween_from_ratio = 0.0;
                    self.shown_progress_ratio = Some(0.0);
                    self.tween_target_ratio = Some(next);
                    self.tween_elapsed_secs = 0.0;
                }
                _ => {
                    self.shown_progress_ratio = target;
                    self.tween_target_ratio = target;
                    self.tween_elapsed_secs = UPDATE_LOGO_TWEEN_SECS;
                }
            }
        }

        if let Some(goal) = self.tween_target_ratio
            && self
                .shown_progress_ratio
                .is_some_and(|s| (goal - s).abs() > 1e-4)
        {
            if reduce_motion {
                self.shown_progress_ratio = Some(goal);
                self.tween_elapsed_secs = UPDATE_LOGO_TWEEN_SECS;
            } else {
                self.tween_elapsed_secs =
                    (self.tween_elapsed_secs + dt).min(UPDATE_LOGO_TWEEN_SECS);
                let t = (self.tween_elapsed_secs / UPDATE_LOGO_TWEEN_SECS).clamp(0.0, 1.0);
                let eased = 1.0 - (1.0 - t).powi(3);
                self.shown_progress_ratio =
                    Some(self.tween_from_ratio + (goal - self.tween_from_ratio) * eased);
            }
        }

        if let Some(secs) = self.countdown_secs {
            if secs.is_finite() && secs > dt {
                self.countdown_secs = Some(secs - dt);
            } else {
                self.countdown_secs = None;
            }
        }
        if let Some(secs) = self.auto_install_secs {
            if secs.is_finite() && secs > dt {
                self.auto_install_secs = Some(secs - dt);
            } else {
                self.auto_install_secs = None;
            }
        }
    }

    /// Returns `true` when the L04 bloom or packet ratio tween is still animating.
    pub fn is_animating_l04(&self) -> bool {
        if self.phase.is_download_view() && self.download_bloom_elapsed < UPDATE_BLOOM_SECS {
            return true;
        }
        if let (Some(cur), Some(goal)) = (self.shown_progress_ratio, self.tween_target_ratio)
            && (goal - cur).abs() > 1e-4
        {
            return true;
        }
        false
    }
}

/// One search result in the Unified Search modal.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchHit {
    pub message_id: u64,
    pub channel_id: i64,
    pub channel_name: String,
    pub author_name: String,
    pub timestamp: String,
    pub snippet: String,
    pub has_attachment: bool,
}

/// Scope tab inside the 2-column Unified Search modal (`midnight.css .search-workspace`).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SearchScopeTab {
    #[default]
    All,
    Messages,
    Files,
    Members,
    Channels,
}

impl SearchScopeTab {
    pub const ALL: &'static [Self] = &[
        Self::All,
        Self::Messages,
        Self::Files,
        Self::Members,
        Self::Channels,
    ];

    pub const fn label(self) -> &'static str {
        match self {
            Self::All => "All",
            Self::Messages => "Messages",
            Self::Files => "Files",
            Self::Members => "Members",
            Self::Channels => "Channels",
        }
    }
}

/// Unified Search modal state (`midnight.css` `.search-workspace`).
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnifiedSearchState {
    pub scope_tab: SearchScopeTab,
    pub query: String,
    pub author_filter: String,
    pub channel_filter: Option<i64>,
    pub has_attachment: bool,
    pub hits: Vec<SearchHit>,
    pub selected_hit: Option<usize>,
}

/// Activity / Notifications Center entry.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotificationEntry {
    pub id: u64,
    pub title: String,
    pub body: String,
    pub timestamp: String,
    pub unread: bool,
}

/// Confirmation dialog payload.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfirmDialogState {
    pub id: String,
    pub title: String,
    pub body: String,
    pub confirm_label: String,
    pub danger: bool,
}

/// Target context for the E2EE Safety Number modal (`DialogState::SafetyNumber`).
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SafetyNumberTarget {
    #[default]
    Call,
    Device {
        device_id: String,
        return_to_settings: bool,
    },
}

/// One selectable display or application window in the screen-share picker modal.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScreenShareSourceItem {
    pub id: String,
    pub title: String,
    pub app_name: String,
    pub is_display: bool,
    pub primary: bool,
    pub width: u32,
    pub height: u32,
    /// Optional decoded RGBA8 thumbnail `(width, height, pixels)` for preview cards.
    #[serde(skip)]
    pub thumbnail_rgba: Option<(u32, u32, Vec<u8>)>,
}

/// State for the Screen Share source picker modal (`DialogState::ScreenSharePicker`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScreenSharePickerState {
    pub loading: bool,
    pub sources: Vec<ScreenShareSourceItem>,
    pub selected_source_id: Option<String>,
    pub include_audio: bool,
    pub quality: String,
    pub error: Option<String>,
    /// Generation counter incremented whenever the picker opens, refreshes, or closes
    /// so cached GPU thumbnail textures are invalidated cleanly.
    #[serde(skip)]
    pub scan_gen: u64,
}

impl Default for ScreenSharePickerState {
    fn default() -> Self {
        Self {
            loading: false,
            sources: Vec::new(),
            selected_source_id: None,
            include_audio: true,
            quality: "auto".to_owned(),
            error: None,
            scan_gen: 0,
        }
    }
}

/// Active modal dialog overlay (`Escape` closes).
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum DialogState {
    #[default]
    None,
    Settings,
    Admin,
    UnifiedSearch,
    QuickSwitcher {
        query: String,
    },
    Updater,
    Notifications,
    ScreenSharePicker,
    SafetyNumber {
        peer_name: String,
        fingerprint: String,
        verified: bool,
        target: SafetyNumberTarget,
    },
    Confirm(ConfirmDialogState),
    About,
}

/// Visual tone for toast notifications.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ToastTone {
    #[default]
    Info,
    Success,
    Warn,
    Error,
}

/// Transient toast notification item.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToastItem {
    pub id: u64,
    pub title: String,
    pub body: String,
    pub tone: ToastTone,
    pub age_secs: f32,
    pub duration_secs: f32,
    pub dismissing: bool,
}

/// Complete declarative UI state rendered each frame by `NoxaUiShell`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UiState {
    pub window_maximized: bool,
    pub compact_mode: bool,
    pub show_login: bool,
    pub alpha_badge: Option<String>,
    pub unread_notifications: u32,
    pub notifications: Vec<NotificationEntry>,
    pub servers: Vec<ServerTabState>,
    pub active_server_idx: usize,
    pub login: LoginFormState,
    pub settings_draft: SettingsDraft,
    pub admin_panel: AdminPanelState,
    pub unified_search: UnifiedSearchState,
    pub updater: UpdaterBannerState,
    pub screen_share_picker: ScreenSharePickerState,
    pub connect_splash: Option<ConnectSplashState>,
    pub update_intro: Option<UpdateIntroState>,
    pub update_transition_blocking: bool,
    pub dialog: DialogState,
    pub toasts: Vec<ToastItem>,
}

impl Default for UiState {
    fn default() -> Self {
        Self {
            window_maximized: false,
            compact_mode: false,
            show_login: true,
            alpha_badge: Some("ALPHA".to_owned()),
            unread_notifications: 0,
            notifications: Vec::new(),
            servers: Vec::new(),
            active_server_idx: 0,
            login: LoginFormState::default(),
            settings_draft: SettingsDraft::default(),
            admin_panel: AdminPanelState::default(),
            unified_search: UnifiedSearchState::default(),
            updater: UpdaterBannerState::default(),
            screen_share_picker: ScreenSharePickerState::default(),
            connect_splash: None,
            update_intro: None,
            update_transition_blocking: false,
            dialog: DialogState::None,
            toasts: Vec::new(),
        }
    }
}

impl UiState {
    /// Returns a shared reference to the currently active server tab, if any.
    pub fn active_server(&self) -> Option<&ServerTabState> {
        self.servers.get(self.active_server_idx)
    }

    /// Returns a mutable reference to the currently active server tab, if any.
    pub fn active_server_mut(&mut self) -> Option<&mut ServerTabState> {
        self.servers.get_mut(self.active_server_idx)
    }

    /// Returns `true` when the login screen, TOFU fingerprint check, or server
    /// rules acceptance gate is active and workspace actions must be suppressed.
    pub fn is_auth_gate_active(&self) -> bool {
        self.show_login
            || self.servers.is_empty()
            || self.login.tofu_prompt.is_some()
            || self.login.rules_prompt.is_some()
    }

    /// Push a transient toast notification (bounded to [`MAX_TOASTS`]).
    pub fn push_toast(
        &mut self,
        id: u64,
        title: impl Into<String>,
        body: impl Into<String>,
        tone: ToastTone,
    ) {
        while self.toasts.len() >= MAX_TOASTS {
            self.toasts.remove(0);
        }
        self.toasts.push(ToastItem {
            id,
            title: title.into(),
            body: body.into(),
            tone,
            age_secs: 0.0,
            duration_secs: 4.0,
            dismissing: false,
        });
    }

    /// Advance toast timers and prune expired toasts.
    pub fn tick_toasts(&mut self, dt_secs: f32) {
        let dt = if dt_secs.is_finite() && dt_secs > 0.0 {
            dt_secs
        } else {
            0.0
        };
        for toast in &mut self.toasts {
            let age = if toast.age_secs.is_finite() {
                toast.age_secs.max(0.0)
            } else {
                0.0
            };
            toast.age_secs = age + dt;
        }
        self.toasts.retain(|t| {
            let dur = if t.duration_secs.is_finite() {
                t.duration_secs.max(0.55)
            } else {
                4.0
            };
            !t.dismissing && t.age_secs.is_finite() && t.age_secs < dur
        });
    }

    /// Advance connect splash, post-update intro, L04 updater, and reconnect countdowns.
    ///
    /// Returns `true` when `update_intro` finished naturally on this tick so the
    /// shell can emit [`UiAction::DismissUpdateIntro`].
    pub fn tick_overlays(&mut self, dt_secs: f32, reduce_motion: bool) -> bool {
        if let Some(splash) = self.connect_splash.as_mut()
            && !splash.tick(dt_secs, reduce_motion)
        {
            self.connect_splash = None;
        }
        let mut intro_finished = false;
        if let Some(intro) = self.update_intro.as_mut()
            && !intro.tick(dt_secs, reduce_motion)
        {
            self.update_intro = None;
            intro_finished = true;
        }
        self.updater.tick(dt_secs, reduce_motion);

        let dt = if dt_secs.is_finite() && dt_secs > 0.0 {
            dt_secs.min(0.25)
        } else {
            0.0
        };
        for srv in &mut self.servers {
            if let Some(ConnectionOverlayState::Reconnecting {
                next_retry_secs: Some(secs),
                ..
            }) = srv.connection_overlay.as_mut()
                && secs.is_finite()
            {
                *secs = (*secs - dt).max(0.0);
            }
        }
        intro_finished
    }

    /// Earliest deadline (in seconds) at which a toast, overlay, or updater countdown
    /// needs a repaint even when reduced motion is enabled.
    pub fn next_timer_repaint_secs(&self) -> Option<f32> {
        let mut soonest: Option<f32> = None;
        let mut consider = |rem: f32| {
            let clamped = rem.max(0.016);
            soonest = Some(match soonest {
                Some(cur) => cur.min(clamped),
                None => clamped,
            });
        };
        for toast in &self.toasts {
            if toast.dismissing {
                continue;
            }
            let age = if toast.age_secs.is_finite() {
                toast.age_secs.max(0.0)
            } else {
                0.0
            };
            let dur = if toast.duration_secs.is_finite() {
                toast.duration_secs.max(0.55)
            } else {
                4.0
            };
            consider(dur - age);
        }
        if let Some(secs) = self.updater.countdown_secs
            && secs.is_finite()
            && secs > 0.0
        {
            consider(secs.min(0.25));
        }
        if let Some(secs) = self.updater.auto_install_secs
            && secs.is_finite()
            && secs > 0.0
        {
            consider(secs.min(0.25));
        }
        if self.connect_splash.is_some() {
            consider(0.25);
        }
        if self.update_intro.is_some() {
            consider(0.15);
        }
        if let Some(srv) = self.active_server()
            && matches!(
                srv.connection_overlay,
                Some(ConnectionOverlayState::Reconnecting {
                    next_retry_secs: Some(s),
                    ..
                }) if s.is_finite() && s > 0.0
            )
        {
            consider(0.25);
        }
        soonest
    }

    /// Returns `true` when any continuous visual animation needs frame repaints.
    pub fn has_active_animations(&self) -> bool {
        if self.connect_splash.is_some()
            || self.update_intro.is_some()
            || self.update_transition_blocking
        {
            return true;
        }
        let login_aurora = matches!(
            ThemeId::from_setting(&self.settings_draft.settings.theme),
            ThemeId::Midnight | ThemeId::ArcticDark | ThemeId::ConsoleDark
        );
        if login_aurora && (self.show_login || self.servers.is_empty()) && !self.login.motion_paused
        {
            return true;
        }
        if !self.toasts.is_empty() {
            return true;
        }
        if (self.dialog == DialogState::Updater && self.updater.is_animating_l04())
            || self
                .updater
                .countdown_secs
                .is_some_and(|s| s.is_finite() && s > 0.0)
            || self
                .updater
                .auto_install_secs
                .is_some_and(|s| s.is_finite() && s > 0.0)
        {
            return true;
        }
        if let Some(srv) = self.active_server()
            && (srv
                .members
                .iter()
                .any(|m| m.speaking || m.connecting || m.key_pending)
                || srv.active_call.as_ref().is_some_and(|c| {
                    c.ptt_active
                        || c.incoming_ringing
                        || ((srv.voice_channel_id > 0 || c.is_private_call)
                            && c.connection_phase == CallConnectionPhase::Connecting)
                }))
        {
            return true;
        }
        false
    }
}

/// Typed actions emitted by `NoxaUiShell::render` for the host runtime to handle.
///
/// Custom `Debug` redacts credential fields (`ConnectSubmit::password`).
#[derive(Clone, PartialEq)]
pub enum UiAction {
    // Window chrome (ADR-001)
    WindowMinimize,
    WindowToggleMaximize,
    WindowClose,
    Quit,
    WindowStartDrag,

    // Server tabs & navigation
    SelectServerTab(usize),
    CloseServerTab(usize),
    OpenAddServer,
    OpenNotifications,
    ClearNotifications,
    OpenQuickSwitcher,
    OpenUnifiedSearch,
    OpenSettings(SettingsTab),
    OpenAdminPanel(AdminTab),
    OpenUpdaterModal,
    OpenAbout,
    CloseDialog,

    // Login, TOFU & Rules
    ConnectSubmit {
        addr: String,
        nickname: String,
        display_name: String,
        password: String,
        server_password: String,
        remember_password: bool,
        guest_mode: bool,
    },
    SelectBookmark(usize),
    SelectRecentServer(usize),
    ToggleBookmark {
        addr: String,
        nickname: String,
    },
    RefreshSavedPasswordHint {
        addr: String,
        nickname: String,
    },
    TriggerPasskeyAuth,
    TofuAccept {
        server_addr: String,
        fingerprint: String,
    },
    TofuReject {
        server_addr: String,
    },
    AcceptServerRules {
        version: String,
    },
    DeclineServerRules,
    RetryTabConnection,
    StopTabReconnect,
    OpenTabConnectionSettings,

    // Channels & DMs
    SelectChannel(i64),
    JoinVoiceChannel(i64),
    ToggleChannelCollapse(i64),
    CollapseAllChannels(bool),
    CreateChannelPrompt,
    OpenDirectMessages,
    SelectDmConversation(String),
    StartNewDm,
    ToggleDetailsPanel,
    SelectMember(Option<String>),
    OpenMemberDm(String),
    PokeMember {
        client_id: String,
        nickname: String,
    },
    MoveMemberToMyChannel {
        client_id: String,
    },
    KickMemberFromChannel {
        client_id: String,
    },
    KickMemberFromServer {
        client_id: String,
        nickname: String,
    },
    ToggleServerMuteMember {
        client_id: String,
        muted: bool,
    },
    DeleteChannelPrompt {
        channel_id: i64,
        channel_name: String,
    },
    CopyText(String),
    ToggleCompactMode,
    ToggleDnd,
    ToggleAlwaysOnTop,
    DisconnectCurrentTab,

    // Voice & Stage controls
    ToggleMicMute,
    ToggleDeafen,
    SetPttActive(bool),
    ToggleCamera,
    ToggleScreenShare,
    RefreshScreenShareSources,
    StartScreenShare {
        source_id: String,
        include_audio: bool,
        quality: String,
    },
    StopScreenShare,
    ToggleLowBandwidth,
    DisconnectVoice,
    OpenVoiceDiagnostics,
    AcceptPrivateCall(String),
    DeclinePrivateCall(String),
    StartPrivateCall {
        peer_uid: String,
        video: bool,
    },
    SetStageLayout(StageLayout),
    OpenStage,
    ToggleStageFullscreen,
    FocusVideoTile(String),
    SetVideoTileQuality {
        tile_id: String,
        quality: StreamQuality,
    },
    SelectStageAudioSource(String),
    VerifyCallSafetyNumber,
    VerifyDeviceSafetyNumber {
        device_id: String,
        fingerprint: String,
    },

    // Chat & messages
    SetComposerScope(ComposerScope),
    LoadOlderMessages {
        channel_id: i64,
        before_id: i64,
    },
    SendMessage {
        channel_id: i64,
        dm_id: Option<String>,
        scope: ComposerScope,
        text: String,
        reply_to_id: Option<u64>,
    },
    CopyMessageText(u64),
    ReplyToMessage(u64),
    ToggleReaction {
        message_id: u64,
        emoji: String,
    },
    OpenThread(u64),
    TogglePinMessage(u64),
    ToggleSaveMessage(u64),
    EditMessage {
        message_id: u64,
        new_text: String,
    },
    DeleteMessage(u64),
    VotePoll {
        poll_id: String,
        option_id: String,
    },
    OpenAttachment(String),
    TriggerAttachFiles,
    TriggerVoiceNote,
    OpenCreatePoll,
    OpenEmojiPicker,
    OpenLinkUrl(String),
    JumpToSearchHit {
        channel_id: i64,
        message_id: u64,
    },

    // Settings
    ApplyTheme(ThemeId),
    SaveSettings(Box<Settings>),
    ResetSettingsDefaults,
    RunConnectionBenchmark,
    ExportIdentity,
    RevokeDevice(String),

    // Admin
    LoadAdminTab(AdminTab),
    SaveRolePermissions {
        role_id: String,
        capabilities: Vec<(String, bool)>,
    },
    RevokeBan(String),
    CreateWebhook {
        name: String,
    },
    RevokeWebhook(String),
    RegenerateChannelInvite {
        channel_id: i64,
        access_kind: String,
    },
    RevokeChannelInvite {
        channel_id: i64,
    },

    // Updater & Intro
    CheckForUpdates,
    StartUpdateDownload,
    CancelUpdateDownload,
    RestartToApplyUpdate,
    DismissUpdater,
    DismissUpdateIntro,

    // Dialogs & toasts
    ConfirmDialogResult {
        id: String,
        confirmed: bool,
    },
    DismissToast(u64),
}

impl fmt::Debug for UiAction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::WindowMinimize => f.write_str("WindowMinimize"),
            Self::WindowToggleMaximize => f.write_str("WindowToggleMaximize"),
            Self::WindowClose => f.write_str("WindowClose"),
            Self::Quit => f.write_str("Quit"),
            Self::WindowStartDrag => f.write_str("WindowStartDrag"),
            Self::SelectServerTab(v) => f.debug_tuple("SelectServerTab").field(v).finish(),
            Self::CloseServerTab(v) => f.debug_tuple("CloseServerTab").field(v).finish(),
            Self::OpenAddServer => f.write_str("OpenAddServer"),
            Self::OpenNotifications => f.write_str("OpenNotifications"),
            Self::ClearNotifications => f.write_str("ClearNotifications"),
            Self::OpenQuickSwitcher => f.write_str("OpenQuickSwitcher"),
            Self::OpenUnifiedSearch => f.write_str("OpenUnifiedSearch"),
            Self::OpenSettings(v) => f.debug_tuple("OpenSettings").field(v).finish(),
            Self::OpenAdminPanel(v) => f.debug_tuple("OpenAdminPanel").field(v).finish(),
            Self::OpenUpdaterModal => f.write_str("OpenUpdaterModal"),
            Self::OpenAbout => f.write_str("OpenAbout"),
            Self::CloseDialog => f.write_str("CloseDialog"),
            Self::ConnectSubmit {
                addr,
                nickname,
                display_name,
                password: _,
                server_password: _,
                remember_password,
                guest_mode,
            } => f
                .debug_struct("ConnectSubmit")
                .field("addr", addr)
                .field("nickname", nickname)
                .field("display_name", display_name)
                .field("password", &"[REDACTED]")
                .field("server_password", &"[REDACTED]")
                .field("remember_password", remember_password)
                .field("guest_mode", guest_mode)
                .finish(),
            Self::SelectBookmark(v) => f.debug_tuple("SelectBookmark").field(v).finish(),
            Self::SelectRecentServer(v) => f.debug_tuple("SelectRecentServer").field(v).finish(),
            Self::ToggleBookmark { addr, nickname } => f
                .debug_struct("ToggleBookmark")
                .field("addr", addr)
                .field("nickname", nickname)
                .finish(),
            Self::RefreshSavedPasswordHint { addr, nickname } => f
                .debug_struct("RefreshSavedPasswordHint")
                .field("addr", addr)
                .field("nickname", nickname)
                .finish(),
            Self::TriggerPasskeyAuth => f.write_str("TriggerPasskeyAuth"),
            Self::TofuAccept {
                server_addr,
                fingerprint,
            } => f
                .debug_struct("TofuAccept")
                .field("server_addr", server_addr)
                .field("fingerprint", fingerprint)
                .finish(),
            Self::TofuReject { server_addr } => f
                .debug_struct("TofuReject")
                .field("server_addr", server_addr)
                .finish(),
            Self::AcceptServerRules { version } => f
                .debug_struct("AcceptServerRules")
                .field("version", version)
                .finish(),
            Self::DeclineServerRules => f.write_str("DeclineServerRules"),
            Self::RetryTabConnection => f.write_str("RetryTabConnection"),
            Self::StopTabReconnect => f.write_str("StopTabReconnect"),
            Self::OpenTabConnectionSettings => f.write_str("OpenTabConnectionSettings"),
            Self::SelectChannel(v) => f.debug_tuple("SelectChannel").field(v).finish(),
            Self::JoinVoiceChannel(v) => f.debug_tuple("JoinVoiceChannel").field(v).finish(),
            Self::ToggleChannelCollapse(v) => {
                f.debug_tuple("ToggleChannelCollapse").field(v).finish()
            }
            Self::CollapseAllChannels(v) => f.debug_tuple("CollapseAllChannels").field(v).finish(),
            Self::CreateChannelPrompt => f.write_str("CreateChannelPrompt"),
            Self::OpenDirectMessages => f.write_str("OpenDirectMessages"),
            Self::SelectDmConversation(v) => {
                f.debug_tuple("SelectDmConversation").field(v).finish()
            }
            Self::StartNewDm => f.write_str("StartNewDm"),
            Self::ToggleDetailsPanel => f.write_str("ToggleDetailsPanel"),
            Self::SelectMember(v) => f.debug_tuple("SelectMember").field(v).finish(),
            Self::OpenMemberDm(v) => f.debug_tuple("OpenMemberDm").field(v).finish(),
            Self::PokeMember {
                client_id,
                nickname,
            } => f
                .debug_struct("PokeMember")
                .field("client_id", client_id)
                .field("nickname", nickname)
                .finish(),
            Self::MoveMemberToMyChannel { client_id } => f
                .debug_struct("MoveMemberToMyChannel")
                .field("client_id", client_id)
                .finish(),
            Self::KickMemberFromChannel { client_id } => f
                .debug_struct("KickMemberFromChannel")
                .field("client_id", client_id)
                .finish(),
            Self::KickMemberFromServer {
                client_id,
                nickname,
            } => f
                .debug_struct("KickMemberFromServer")
                .field("client_id", client_id)
                .field("nickname", nickname)
                .finish(),
            Self::ToggleServerMuteMember { client_id, muted } => f
                .debug_struct("ToggleServerMuteMember")
                .field("client_id", client_id)
                .field("muted", muted)
                .finish(),
            Self::DeleteChannelPrompt {
                channel_id,
                channel_name,
            } => f
                .debug_struct("DeleteChannelPrompt")
                .field("channel_id", channel_id)
                .field("channel_name", channel_name)
                .finish(),
            Self::CopyText(_) => f.write_str("CopyText([REDACTED])"),
            Self::ToggleCompactMode => f.write_str("ToggleCompactMode"),
            Self::ToggleDnd => f.write_str("ToggleDnd"),
            Self::ToggleAlwaysOnTop => f.write_str("ToggleAlwaysOnTop"),
            Self::DisconnectCurrentTab => f.write_str("DisconnectCurrentTab"),
            Self::ToggleMicMute => f.write_str("ToggleMicMute"),
            Self::ToggleDeafen => f.write_str("ToggleDeafen"),
            Self::SetPttActive(v) => f.debug_tuple("SetPttActive").field(v).finish(),
            Self::ToggleCamera => f.write_str("ToggleCamera"),
            Self::ToggleScreenShare => f.write_str("ToggleScreenShare"),
            Self::RefreshScreenShareSources => f.write_str("RefreshScreenShareSources"),
            Self::StartScreenShare {
                source_id,
                include_audio,
                quality,
            } => f
                .debug_struct("StartScreenShare")
                .field("source_id", source_id)
                .field("include_audio", include_audio)
                .field("quality", quality)
                .finish(),
            Self::StopScreenShare => f.write_str("StopScreenShare"),
            Self::ToggleLowBandwidth => f.write_str("ToggleLowBandwidth"),
            Self::DisconnectVoice => f.write_str("DisconnectVoice"),
            Self::OpenVoiceDiagnostics => f.write_str("OpenVoiceDiagnostics"),
            Self::AcceptPrivateCall(v) => f.debug_tuple("AcceptPrivateCall").field(v).finish(),
            Self::DeclinePrivateCall(v) => f.debug_tuple("DeclinePrivateCall").field(v).finish(),
            Self::StartPrivateCall { peer_uid, video } => f
                .debug_struct("StartPrivateCall")
                .field("peer_uid", peer_uid)
                .field("video", video)
                .finish(),
            Self::SetStageLayout(v) => f.debug_tuple("SetStageLayout").field(v).finish(),
            Self::OpenStage => f.write_str("OpenStage"),
            Self::ToggleStageFullscreen => f.write_str("ToggleStageFullscreen"),
            Self::FocusVideoTile(v) => f.debug_tuple("FocusVideoTile").field(v).finish(),
            Self::SetVideoTileQuality { tile_id, quality } => f
                .debug_struct("SetVideoTileQuality")
                .field("tile_id", tile_id)
                .field("quality", quality)
                .finish(),
            Self::SelectStageAudioSource(v) => {
                f.debug_tuple("SelectStageAudioSource").field(v).finish()
            }
            Self::VerifyCallSafetyNumber => f.write_str("VerifyCallSafetyNumber"),
            Self::VerifyDeviceSafetyNumber {
                device_id,
                fingerprint,
            } => f
                .debug_struct("VerifyDeviceSafetyNumber")
                .field("device_id", device_id)
                .field("fingerprint", fingerprint)
                .finish(),
            Self::SetComposerScope(v) => f.debug_tuple("SetComposerScope").field(v).finish(),
            Self::LoadOlderMessages {
                channel_id,
                before_id,
            } => f
                .debug_struct("LoadOlderMessages")
                .field("channel_id", channel_id)
                .field("before_id", before_id)
                .finish(),
            Self::SendMessage {
                channel_id,
                dm_id,
                scope,
                text,
                reply_to_id,
            } => f
                .debug_struct("SendMessage")
                .field("channel_id", channel_id)
                .field("dm_id", dm_id)
                .field("scope", scope)
                .field("text", text)
                .field("reply_to_id", reply_to_id)
                .finish(),
            Self::CopyMessageText(v) => f.debug_tuple("CopyMessageText").field(v).finish(),
            Self::ReplyToMessage(v) => f.debug_tuple("ReplyToMessage").field(v).finish(),
            Self::ToggleReaction { message_id, emoji } => f
                .debug_struct("ToggleReaction")
                .field("message_id", message_id)
                .field("emoji", emoji)
                .finish(),
            Self::OpenThread(v) => f.debug_tuple("OpenThread").field(v).finish(),
            Self::TogglePinMessage(v) => f.debug_tuple("TogglePinMessage").field(v).finish(),
            Self::ToggleSaveMessage(v) => f.debug_tuple("ToggleSaveMessage").field(v).finish(),
            Self::EditMessage {
                message_id,
                new_text,
            } => f
                .debug_struct("EditMessage")
                .field("message_id", message_id)
                .field("new_text", new_text)
                .finish(),
            Self::DeleteMessage(v) => f.debug_tuple("DeleteMessage").field(v).finish(),
            Self::VotePoll { poll_id, option_id } => f
                .debug_struct("VotePoll")
                .field("poll_id", poll_id)
                .field("option_id", option_id)
                .finish(),
            Self::OpenAttachment(v) => f.debug_tuple("OpenAttachment").field(v).finish(),
            Self::TriggerAttachFiles => f.write_str("TriggerAttachFiles"),
            Self::TriggerVoiceNote => f.write_str("TriggerVoiceNote"),
            Self::OpenCreatePoll => f.write_str("OpenCreatePoll"),
            Self::OpenEmojiPicker => f.write_str("OpenEmojiPicker"),
            Self::OpenLinkUrl(v) => f.debug_tuple("OpenLinkUrl").field(v).finish(),
            Self::JumpToSearchHit {
                channel_id,
                message_id,
            } => f
                .debug_struct("JumpToSearchHit")
                .field("channel_id", channel_id)
                .field("message_id", message_id)
                .finish(),
            Self::ApplyTheme(v) => f.debug_tuple("ApplyTheme").field(v).finish(),
            Self::SaveSettings(v) => f.debug_tuple("SaveSettings").field(v).finish(),
            Self::ResetSettingsDefaults => f.write_str("ResetSettingsDefaults"),
            Self::RunConnectionBenchmark => f.write_str("RunConnectionBenchmark"),
            Self::ExportIdentity => f.write_str("ExportIdentity"),
            Self::RevokeDevice(v) => f.debug_tuple("RevokeDevice").field(v).finish(),
            Self::LoadAdminTab(v) => f.debug_tuple("LoadAdminTab").field(v).finish(),
            Self::SaveRolePermissions {
                role_id,
                capabilities,
            } => f
                .debug_struct("SaveRolePermissions")
                .field("role_id", role_id)
                .field("capabilities", capabilities)
                .finish(),
            Self::RevokeBan(v) => f.debug_tuple("RevokeBan").field(v).finish(),
            Self::CreateWebhook { name } => {
                f.debug_struct("CreateWebhook").field("name", name).finish()
            }
            Self::RevokeWebhook(v) => f.debug_tuple("RevokeWebhook").field(v).finish(),
            Self::RegenerateChannelInvite {
                channel_id,
                access_kind,
            } => f
                .debug_struct("RegenerateChannelInvite")
                .field("channel_id", channel_id)
                .field("access_kind", access_kind)
                .finish(),
            Self::RevokeChannelInvite { channel_id } => f
                .debug_struct("RevokeChannelInvite")
                .field("channel_id", channel_id)
                .finish(),
            Self::CheckForUpdates => f.write_str("CheckForUpdates"),
            Self::StartUpdateDownload => f.write_str("StartUpdateDownload"),
            Self::CancelUpdateDownload => f.write_str("CancelUpdateDownload"),
            Self::RestartToApplyUpdate => f.write_str("RestartToApplyUpdate"),
            Self::DismissUpdater => f.write_str("DismissUpdater"),
            Self::DismissUpdateIntro => f.write_str("DismissUpdateIntro"),
            Self::ConfirmDialogResult { id, confirmed } => f
                .debug_struct("ConfirmDialogResult")
                .field("id", id)
                .field("confirmed", confirmed)
                .finish(),
            Self::DismissToast(v) => f.debug_tuple("DismissToast").field(v).finish(),
        }
    }
}
