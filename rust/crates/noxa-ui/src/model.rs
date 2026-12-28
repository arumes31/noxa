//! Declarative UI state and action model bridging `noxa-ui` to `noxa-client`.
//!
//! Every view renders purely from `&mut UiState` and emits typed `UiAction`
//! values for the host/runtime layer to execute asynchronously.

use noxa_client::{Bookmark, RecentServer, Settings, TrustStatus};
use serde::{Deserialize, Serialize};

use crate::audio_catalog::SpeechLocale;
use crate::theme::ThemeId;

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
}

/// One member in the server roster.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemberEntry {
    pub unique_id: String,
    pub nickname: String,
    pub avatar_initials: String,
    pub avatar_color_hex: String,
    pub presence: PresenceStatus,
    pub voice_channel_id: i64,
    pub muted: bool,
    pub deafened: bool,
    pub speaking: bool,
    pub streaming: bool,
    pub watching_stream: bool,
    pub connecting: bool,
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

/// Active voice channel or private-call state.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
pub struct ActiveCallState {
    pub call_id: String,
    pub label: String,
    pub is_private_call: bool,
    pub incoming_ringing: bool,
    pub duration_secs: u64,
    pub mic_muted: bool,
    pub deafened: bool,
    pub ptt_mode: bool,
    pub ptt_active: bool,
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

/// Login / connect screen state.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoginFormState {
    pub addr: String,
    pub nickname: String,
    pub display_name: String,
    pub password: String,
    pub remember_password: bool,
    pub guest_mode: bool,
    pub connecting: bool,
    pub error: Option<String>,
    pub error_category: Option<String>,
    pub passkey_prompt: Option<String>,
    pub tofu_prompt: Option<TofuPrompt>,
    pub rules_prompt: Option<RulesPrompt>,
    pub bookmarks: Vec<Bookmark>,
    pub recents: Vec<RecentServer>,
    pub identity_uid_short: String,
    pub client_version: String,
    pub options_expanded: bool,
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
            Self::Channel => "Channel",
            Self::Server => "Server",
            Self::Direct => "Direct",
        }
    }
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
    pub latency_ms: Option<u32>,
    pub unread_count: u32,
    pub has_mention: bool,
    pub center_mode: CenterViewMode,
    pub active_channel_id: i64,
    pub voice_channel_id: i64,
    pub active_dm_id: Option<String>,
    pub channel_filter: String,
    pub dm_filter: String,
    pub chat_search_query: String,
    pub chat_search_open: bool,
    pub pinned_only: bool,
    pub saved_only: bool,
    pub details_open: bool,
    pub composer_text: String,
    pub composer_scope: ComposerScope,
    pub reply_to: Option<ReplyPreview>,
    pub send_error: Option<String>,
    pub stage_layout: StageLayout,
    pub stage_fullscreen: bool,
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
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SettingsDraft {
    pub settings: Settings,
    pub active_tab: SettingsTab,
    pub search_query: String,
    pub dirty: bool,
    pub save_status: Option<String>,
    pub identity_uid: String,
    pub capture_devices: Vec<String>,
    pub playback_devices: Vec<String>,
    pub camera_devices: Vec<String>,
    pub linked_devices: Vec<LinkedDeviceEntry>,
    pub speech_locale: SpeechLocale,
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
            active_tab: SettingsTab::AccountIdentity,
            search_query: String::new(),
            dirty: false,
            save_status: None,
            identity_uid: String::new(),
            capture_devices: vec!["System Default".to_owned()],
            playback_devices: vec!["System Default".to_owned()],
            camera_devices: vec!["System Default".to_owned()],
            linked_devices: Vec::new(),
            speech_locale,
        }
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
    pub audit_entries: Vec<AuditLogEntry>,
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
    ReadyToRestart,
    Error,
}

/// Top-bar updater indicator and updater progress/restart modal state.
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
    pub countdown_secs: Option<f32>,
    pub release_notes: String,
    pub error_message: Option<String>,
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

/// Unified Search modal state (`midnight.css` `.search-workspace`).
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnifiedSearchState {
    pub query: String,
    pub author_filter: String,
    pub channel_filter: Option<i64>,
    pub has_attachment: bool,
    pub hits: Vec<SearchHit>,
    pub selected_hit: Option<usize>,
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
    pub show_login: bool,
    pub alpha_badge: Option<String>,
    pub unread_notifications: u32,
    pub servers: Vec<ServerTabState>,
    pub active_server_idx: usize,
    pub login: LoginFormState,
    pub settings_draft: SettingsDraft,
    pub admin_panel: AdminPanelState,
    pub unified_search: UnifiedSearchState,
    pub updater: UpdaterBannerState,
    pub dialog: DialogState,
    pub toasts: Vec<ToastItem>,
}

impl Default for UiState {
    fn default() -> Self {
        Self {
            window_maximized: false,
            show_login: true,
            alpha_badge: Some("ALPHA".to_owned()),
            unread_notifications: 0,
            servers: Vec::new(),
            active_server_idx: 0,
            login: LoginFormState::default(),
            settings_draft: SettingsDraft::default(),
            admin_panel: AdminPanelState::default(),
            unified_search: UnifiedSearchState::default(),
            updater: UpdaterBannerState::default(),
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

    /// Push a transient toast notification.
    pub fn push_toast(
        &mut self,
        id: u64,
        title: impl Into<String>,
        body: impl Into<String>,
        tone: ToastTone,
    ) {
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
            toast.age_secs += dt;
        }
        self.toasts
            .retain(|t| !t.dismissing && t.age_secs < t.duration_secs.max(0.55));
    }

    /// Returns `true` when any continuous visual animation needs frame repaints.
    pub fn has_active_animations(&self) -> bool {
        if !self.toasts.is_empty() {
            return true;
        }
        if matches!(
            self.updater.phase,
            UpdaterPhase::Checking | UpdaterPhase::Downloading | UpdaterPhase::Verifying
        ) || self.updater.countdown_secs.is_some()
        {
            return true;
        }
        if let Some(srv) = self.active_server()
            && (srv.members.iter().any(|m| m.speaking || m.connecting)
                || srv
                    .active_call
                    .as_ref()
                    .is_some_and(|c| c.ptt_active || c.incoming_ringing))
        {
            return true;
        }
        false
    }
}

/// Typed actions emitted by `NoxaUiShell::render` for the host runtime to handle.
#[derive(Debug, Clone, PartialEq)]
pub enum UiAction {
    // Window chrome (ADR-001)
    WindowMinimize,
    WindowToggleMaximize,
    WindowClose,
    WindowStartDrag,

    // Server tabs & navigation
    SelectServerTab(usize),
    CloseServerTab(usize),
    OpenAddServer,
    OpenNotifications,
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
        remember_password: bool,
        guest_mode: bool,
    },
    SelectBookmark(usize),
    SelectRecentServer(usize),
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

    // Channels & DMs
    SelectChannel(i64),
    JoinVoiceChannel(i64),
    ToggleChannelCollapse(i64),
    CreateChannelPrompt,
    OpenDirectMessages,
    SelectDmConversation(String),
    StartNewDm,
    ToggleDetailsPanel,

    // Voice & Stage controls
    ToggleMicMute,
    ToggleDeafen,
    SetPttActive(bool),
    ToggleCamera,
    ToggleScreenShare,
    ToggleLowBandwidth,
    DisconnectVoice,
    OpenVoiceDiagnostics,
    AcceptPrivateCall(String),
    DeclinePrivateCall(String),
    SetStageLayout(StageLayout),
    ToggleStageFullscreen,
    FocusVideoTile(String),
    SetVideoTileQuality {
        tile_id: String,
        quality: StreamQuality,
    },
    SelectStageAudioSource(String),
    VerifyCallSafetyNumber,

    // Chat & messages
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
    SaveRolePermissions {
        role_id: String,
        capabilities: Vec<(String, bool)>,
    },
    RevokeBan(String),
    CreateWebhook {
        name: String,
    },
    RegenerateChannelInvite {
        channel_id: i64,
        access_kind: String,
    },
    RevokeChannelInvite {
        channel_id: i64,
    },

    // Updater
    CheckForUpdates,
    StartUpdateDownload,
    RestartToApplyUpdate,
    DismissUpdater,

    // Dialogs & toasts
    ConfirmDialogResult {
        id: String,
        confirmed: bool,
    },
    DismissToast(u64),
}
