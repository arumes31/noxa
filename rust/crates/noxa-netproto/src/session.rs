//! Session lifecycle, presence, webhooks, media limits, media E2EE, chat ack,
//! moderation filters, member ack/removal, position and relay types
//! (port of `goodbye.go`, `presence.go`, `voice_queue.go`, `webhook.go`,
//! `media_e2ee.go`, `media_limits.go`, `link_preview.go`, `media_control.go`,
//! `member_removal.go`, `member_ack.go`, `chat_send.go`, `chat_filters.go`,
//! `position.go`, `relay.go`).

use std::fmt;
use std::time::Duration;

use crate::text::is_unicode_cf;
use crate::{DmCopy, MessageType};

// --- goodbye.go ---

pub const GOODBYE_REASON_UPDATE: &str = "update";
pub const CLIENT_FEATURE_GOODBYE: &str = "goodbye-v1";

pub const DEPARTURE_CONNECTION_LOST: &str = "connection_lost";
pub const DEPARTURE_REPLACED: &str = "replaced";
pub const DEPARTURE_UPDATING: &str = "updating";
pub const DEPARTURE_DISCONNECTED: &str = "disconnected";
pub const DEPARTURE_RECONNECTING: &str = "reconnecting";

pub const CLIENT_FEATURE_RESUME: &str = "resume-v1";
pub const CLIENT_FEATURE_HANDOVER: &str = "handover-v1";
pub const CAPABILITY_HANDOVER: &str = "handover_v1";
pub const REASON_HANDOVER_UNAVAILABLE: &str = "update handover unavailable";
pub const REASON_NO_SERVER_BINDING: &str = "this server runs without TLS, so signing in with an identity key is unavailable; use an account password or ask the administrator to enable TLS";

pub const CLIENT_FEATURE_FAST_HEARTBEAT: &str = "heartbeat-fast-v1";
pub const CAPABILITY_FAST_HEARTBEAT: &str = "heartbeat_fast_v1";
pub const FAST_HEARTBEAT_INTERVAL: Duration = Duration::from_millis(1500);
pub const FAST_HEARTBEAT_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Goodbye {
    pub reason: String,
}

// --- presence.go ---

pub const CAPABILITY_LOBBY_PRIVACY: &str = "lobby_privacy_v1";

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StatusSaved {
    pub hide_lobby_presence: Option<bool>,
    pub client_id: String,
    pub status: String,
    pub message: String,
}

// --- voice_queue.go ---

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VoiceQueueRequest {
    pub action: String,
    pub channel_id: i64,
    pub client_id: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VoiceQueueResult {
    pub channel_id: i64,
    pub action: String,
    pub client_id: String,
}

// --- webhook.go ---

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WebhookRequest {
    pub action: String,
    pub channel_id: i64,
    pub id: i64,
    pub name: String,
}

impl WebhookRequest {
    pub fn valid(&self) -> bool {
        if self.channel_id <= 0 {
            return false;
        }
        match self.action.as_str() {
            "list" => self.id == 0,
            "revoke" => self.id > 0,
            "create" => {
                if self.id != 0
                    || self.name.trim() != self.name
                    || self.name.is_empty()
                    || self.name.chars().count() > 60
                {
                    return false;
                }
                !self
                    .name
                    .chars()
                    .any(|c| c.is_control() || is_unicode_cf(c))
            }
            _ => false,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WebhookEntry {
    pub id: i64,
    pub channel_id: i64,
    pub name: String,
    pub created_at: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WebhookResult {
    pub action: String,
    pub channel_id: i64,
    pub hooks: Vec<WebhookEntry>,
    pub id: i64,
    pub token: String,
    pub health_port: i64,
}

// --- media_e2ee.go ---

pub const CAPABILITY_MEDIA_E2EE: &str = "noxa-media-e2ee-v1";
pub const MEDIA_E2EE_VERSION: &str = CAPABILITY_MEDIA_E2EE;
pub const MEDIA_E2EE_CODEC_VERSION: &str = "noxa-media-e2ee-h264-v1";

pub const MEDIA_E2EE_REASON_CLIENT_OUTDATED: &str = "media_e2ee_client_outdated";
pub const MEDIA_E2EE_REASON_KEYLESS_GUEST: &str = "media_e2ee_keyless_guest";
pub const MEDIA_E2EE_REASON_UNAVAILABLE: &str = "media_e2ee_unavailable";
pub const MEDIA_E2EE_REASON_RECORDING: &str = "server_recording_disabled_e2ee";
pub const MEDIA_E2EE_REASON_WHISPER: &str = "whisper_unavailable_e2ee";
pub const MEDIA_E2EE_REASON_PREVIEW: &str = "stream_preview_disabled_e2ee";
pub const MEDIA_E2EE_REASON_CODEC_UNSUPPORTED: &str = "media_e2ee_codec_unsupported";
pub const MEDIA_E2EE_REASON_INVISIBLE: &str = "media_e2ee_invisible";
pub const MEDIA_E2EE_REASON_CHANNEL_FULL: &str = "media_e2ee_channel_full";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MediaE2eeChannelFull;

impl fmt::Display for MediaE2eeChannelFull {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{MEDIA_E2EE_REASON_CHANNEL_FULL}: this encrypted voice channel is full"
        )
    }
}

impl std::error::Error for MediaE2eeChannelFull {}

// --- media_limits.go ---

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MediaLimits {
    pub video_max_bitrate: i64,
    pub video_max_width: i64,
    pub video_max_height: i64,
}

impl MediaLimits {
    pub fn valid(&self) -> bool {
        (0..=100_000_000).contains(&self.video_max_bitrate)
            && ((self.video_max_width == 0 && self.video_max_height == 0)
                || ((1..=16383).contains(&self.video_max_width)
                    && (1..=16383).contains(&self.video_max_height)))
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MediaLimitsChanged {
    pub revision: u64,
    pub limits: MediaLimits,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MediaLimitsSet {
    pub video_max_bitrate: Option<i64>,
    pub video_max_width: Option<i64>,
    pub video_max_height: Option<i64>,
}

impl MediaLimitsSet {
    /// Returns `(limits, valid)` matching Go's `MediaLimitsSet.Limits()`.
    pub fn limits(&self) -> (MediaLimits, bool) {
        let (Some(video_max_bitrate), Some(video_max_width), Some(video_max_height)) = (
            self.video_max_bitrate,
            self.video_max_width,
            self.video_max_height,
        ) else {
            return (MediaLimits::default(), false);
        };
        let limits = MediaLimits {
            video_max_bitrate,
            video_max_width,
            video_max_height,
        };
        (limits, limits.valid())
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MediaLimitsSaved {
    pub revision: u64,
    pub limits: MediaLimits,
}

// --- link_preview.go ---

pub const CAPABILITY_LINK_PREVIEW: &str = "server_link_previews_v1";

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LinkPreviewRequest {
    pub provider: String,
    pub resource: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LinkPreviewResult {
    pub title: String,
    pub author: String,
    pub text: String,
    pub description: String,
    pub thumbnail: String,
    pub live_state: String,
    pub category: String,
    pub starts_at: String,
}

// --- media_control.go ---

pub const CAPABILITY_STREAM_VIDEO_QUALITY: &str = "stream_video_quality_v1";

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MediaControlSaved {
    pub operation: MessageType,
    pub client_id: String,
    pub active: bool,
    pub max_height: i64,
    pub quality: String,
    pub unique_ids: Vec<String>,
    pub channel_ids: Vec<i64>,
    pub publisher_id: String,
    pub slot: String,
    pub generation: u64,
    pub session: u64,
}

// --- member_removal.go ---

pub const MAX_BAN_DURATION_SECONDS: i64 = 9_223_372_036;

pub const BAN_SAVED: &str = "saved";
pub const BAN_UNCONFIRMED: &str = "unconfirmed";

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MemberKick {
    pub client_id: String,
    pub reason: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MemberKickResult {
    pub client_id: String,
    pub cleanup_pending: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MemberBan {
    pub client_id: String,
    pub reason: String,
    pub duration_seconds: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MemberBanResult {
    pub unique_id: String,
    pub persistence: String,
    pub expires_at: i64,
    pub cleanup_pending: bool,
}

// --- member_ack.go ---

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct KickClient {
    pub ack_requested: bool,
    pub expected_channel_id: i64,
    pub client_id: String,
    pub from_server: bool,
    pub ban: bool,
    pub reason: String,
    pub duration_seconds: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ClientMoved {
    pub client_id: String,
    pub channel_id: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ClientRemoved {
    pub client_id: String,
    pub from_server: bool,
    pub ban: bool,
    pub channel_id: i64,
    pub persistence: String,
    pub cleanup_pending: bool,
}

impl ClientRemoved {
    pub fn matches(&self, msg: &KickClient) -> bool {
        if msg.client_id.is_empty()
            || self.client_id != msg.client_id
            || self.from_server != msg.from_server
            || self.ban != msg.ban
        {
            return false;
        }
        if msg.ban {
            return msg.expected_channel_id == 0
                && self.channel_id == 0
                && (self.persistence == BAN_SAVED || self.persistence == BAN_UNCONFIRMED);
        }
        if !self.persistence.is_empty() {
            return false;
        }
        if msg.from_server {
            return msg.expected_channel_id == 0 && self.channel_id == 0;
        }
        msg.expected_channel_id > 0
            && self.channel_id == msg.expected_channel_id
            && !self.cleanup_pending
    }
}

// --- chat_send.go ---

pub const CHAT_STORED: &str = "stored";
pub const CHAT_RELAYED: &str = "relayed";
pub const CHAT_QUEUED: &str = "queued";

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChatSend {
    pub ack_requested: bool,
    pub channel_id: String,
    pub to_client_id: String,
    pub to_unique_id: String,
    pub text: String,
    pub enc: bool,
    pub key_id: u32,
    pub reply_to_id: i64,
    pub client_msg_id: String,
    pub recipient_public_key: String,
    pub copies: Vec<DmCopy>,
    pub dm_action: String,
    pub ref_client_msg_id: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChatAccepted {
    pub client_msg_id: String,
    pub channel_id: String,
    pub to_unique_id: String,
    pub to_client_id: String,
    pub disposition: String,
    pub message_id: i64,
}

impl ChatAccepted {
    pub fn matches(&self, msg: &ChatSend) -> bool {
        if msg.client_msg_id.is_empty()
            || self.client_msg_id != msg.client_msg_id
            || self.channel_id != msg.channel_id
            || self.to_unique_id != msg.to_unique_id
            || self.to_client_id != msg.to_client_id
        {
            return false;
        }
        if msg.to_unique_id.is_empty() && msg.to_client_id.is_empty() {
            return self.disposition == CHAT_STORED && self.message_id > 0;
        }
        self.message_id == 0
            && (self.disposition == CHAT_RELAYED
                || (self.disposition == CHAT_QUEUED && !msg.to_unique_id.is_empty()))
    }
}

// --- chat_filters.go ---

pub const MAX_CHAT_FILTER_LIST_BYTES: usize = 4096;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChatFilterSet {
    pub word_filter: Option<String>,
    pub link_blacklist: Option<String>,
    pub link_whitelist: Option<String>,
}

impl ChatFilterSet {
    pub fn valid_lists(&self) -> bool {
        [
            &self.word_filter,
            &self.link_blacklist,
            &self.link_whitelist,
        ]
        .into_iter()
        .all(|v| {
            v.as_ref()
                .is_none_or(|s| s.len() <= MAX_CHAT_FILTER_LIST_BYTES)
        })
    }
}

// --- position.go ---

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct PositionUpdate<'a> {
    pub channel_id: i64,
    pub context: &'a str,
    pub x: f64,
    pub y: f64,
    pub z: f64,
}

impl PositionUpdate<'_> {
    pub fn valid_position(&self) -> bool {
        if self.context.is_empty() || self.context.len() > 128 {
            return false;
        }
        [self.x, self.y, self.z]
            .into_iter()
            .all(|v| v.is_finite() && v.abs() <= 1_000_000.0)
    }
}

// --- relay.go ---

pub const CAPABILITY_MANAGED_RELAY: &str = "managed-relay-v1";

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IceServer {
    pub urls: Vec<String>,
    pub username: String,
    pub credential: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RelayRequest {
    pub action: String,
    pub session_id: String,
    pub all_sessions: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RelayResponse {
    pub action: String,
    pub session_id: String,
    pub generation: u64,
    pub server_time: i64,
    pub issued_at: i64,
    pub refresh_at: i64,
    pub expires_at: i64,
    pub ice_servers: Vec<IceServer>,
}

// --- codec.go (ServerConfig) ---

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ServerConfig {
    pub max_clients: i64,
    pub client_timeout_seconds: i64,
    pub opus_bitrate: i64,
    pub opus_fec: bool,
    pub opus_dtx: bool,
    pub opus_stereo: bool,
    pub media_limits_management: bool,
}

impl ServerConfig {
    /// Reports whether this complete configuration fits runtime limits.
    pub fn valid_limits(&self) -> bool {
        (0..=100_000).contains(&self.max_clients)
            && (30..=86_400).contains(&self.client_timeout_seconds)
            && (6_000..=510_000).contains(&self.opus_bitrate)
    }
}
