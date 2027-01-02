//! Active dialog, unified search, notifications, confirmations and toasts.

use noxa_client::app::{ContactVerification, SavedMessageReference};
use noxa_client::e2ee::E2eeDiagnostics;
use serde::{Deserialize, Serialize};

/// One search result in the Unified Search modal.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchHit {
    /// Where it is, for the jump.
    pub target: SavedMessageReference,
    pub channel_name: String,
    pub author_name: String,
    pub timestamp: String,
    pub sent_at_ms: i64,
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
    /// Only messages of the last days; 0 for all.
    pub days: u32,
    pub oldest_first: bool,
    /// The words the hits were searched for.
    pub searched: String,
    pub searching: bool,
    /// How far the search got, or why it failed.
    pub status: String,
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
    #[serde(default)]
    pub tab_id: String,
    /// Kind, as in the notification matrix (`mention`, `dm`, `poke`, ...).
    #[serde(default)]
    pub event: String,
    /// Channel message it is about; 0 for none.
    #[serde(default)]
    pub message_id: u64,
    /// Who caused it; blocking that person removes the entry.
    #[serde(default)]
    pub sender_uid: String,
}

/// One poke waiting to be read.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PokeEntry {
    pub tab_id: String,
    pub client_id: String,
    pub nickname: String,
    pub message: String,
    pub timestamp: String,
}

/// Confirmation dialog payload.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfirmDialogState {
    pub id: String,
    pub title: String,
    pub body: String,
    pub confirm_label: String,
    pub danger: bool,
    /// "Don't ask again" when deleting an own message; `None` hides it.
    #[serde(default)]
    pub dont_ask_again: Option<bool>,
}

/// What the moderation dialog does with the member.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ModerationKind {
    KickFromChannel {
        channel_id: i64,
    },
    #[default]
    KickFromServer,
    Ban,
}

/// Ban lengths in seconds and their labels; zero is permanent.
pub const BAN_DURATIONS: &[(i64, &str)] = &[
    (300, "5 minutes"),
    (3600, "1 hour"),
    (86_400, "1 day"),
    (0, "Permanent"),
];

/// The server rejects longer reasons.
pub const MAX_MODERATION_REASON_BYTES: usize = 4096;

/// Kick or ban dialog with the reason the user types.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModerationDialog {
    pub tab_id: String,
    pub client_id: String,
    pub nickname: String,
    pub kind: ModerationKind,
    pub reason: String,
    pub ban_seconds: i64,
}

/// Own status as the user picks it.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum OwnStatus {
    #[default]
    Online,
    Away,
    Busy,
    Invisible,
}

impl OwnStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Online => "online",
            Self::Away => "away",
            Self::Busy => "busy",
            Self::Invisible => "invisible",
        }
    }
}

/// When a status clears by itself.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum StatusExpiry {
    #[default]
    Never,
    HalfHour,
    Hour,
    FourHours,
    Today,
    Custom,
    /// The end the present status already has.
    Keep(i64),
}

/// The server refuses a longer text of a status or a poke.
pub const MAX_SHORT_MESSAGE_BYTES: usize = 200;

pub const MAX_STATUS_MINUTES: i64 = 7 * 24 * 60;

impl StatusExpiry {
    /// End of the status in Unix milliseconds, 0 for never. `None` when the
    /// custom number of minutes is not usable.
    pub fn expires_at(self, now_ms: i64, utc_offset_minutes: i64, custom: &str) -> Option<i64> {
        const DAY_MS: i64 = 24 * 60 * 60_000;
        let minutes = match self {
            Self::Never => return Some(0),
            Self::Keep(end) => return Some(end),
            Self::HalfHour => 30,
            Self::Hour => 60,
            Self::FourHours => 240,
            Self::Today => {
                let offset = utc_offset_minutes * 60_000;
                let today = (now_ms + offset).div_euclid(DAY_MS);
                return Some((today + 1) * DAY_MS - 1 - offset);
            }
            Self::Custom => custom.trim().parse().ok().filter(|m| *m > 0)?,
        };
        Some(now_ms + minutes.min(MAX_STATUS_MINUTES) * 60_000)
    }
}

/// Contents of the "My status" dialog.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatusDialog {
    pub tab_id: String,
    pub status: OwnStatus,
    pub message: String,
    pub expiry: StatusExpiry,
    /// When the present status clears (Unix milliseconds), 0 for never.
    pub current_end: i64,
    pub custom_minutes: String,
}

/// Choices for one channel. Each is `""` (as everywhere) or `"off"`.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChannelNotifyDialog {
    pub tab_id: String,
    pub channel_id: i64,
    pub channel_name: String,
    pub messages: String,
    pub mentions: String,
    pub joins: String,
    pub muted: bool,
    pub watch_threshold: i32,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PokeDialog {
    pub tab_id: String,
    pub client_id: String,
    pub nickname: String,
    pub message: String,
}

/// One row in the list of blocked people.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlockedPerson {
    pub unique_id: String,
    pub name: String,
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

/// The encryption of a conversation (`DialogState::Encryption`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EncryptionDialog {
    /// Which opening of the dialog this is; answers to earlier ones are dropped.
    pub request: u64,
    pub tab_id: String,
    /// Empty for channels and groups, which have no safety number.
    pub peer_uid: String,
    pub peer_name: String,
    pub details: EncryptionDetails,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum EncryptionDetails {
    Loading,
    Failed(String),
    /// The QR code is in `UiState::safety_qr`.
    Loaded(Box<E2eeDiagnostics>, ContactVerification),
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
        verification: ContactVerification,
        target: SafetyNumberTarget,
    },
    Confirm(ConfirmDialogState),
    Moderation(ModerationDialog),
    BlockedPeople,
    /// Person picker for a new private chat, with the contacts that are away.
    NewDirectMessage {
        query: String,
        contacts: Vec<BlockedPerson>,
    },
    /// Bookmarks, of one collection or of all.
    SavedMessages {
        collection: Option<String>,
    },
    PinnedMessages(PinnedMessages),
    Encryption(EncryptionDialog),
    Status(StatusDialog),
    ChannelNotify(ChannelNotifyDialog),
    Poke(PokeDialog),
    About,
    /// Contents in `UiState::channel_form`.
    ChannelForm,
    /// Contents in `UiState::server_info`.
    ServerInfo,
    /// Contents in `UiState::client_info`.
    ClientInfo,
    /// Contents in `UiState::device_link`.
    DeviceLink,
    /// Contents in `UiState::channel_access`.
    ChannelAccess,
    /// Contents in `ServerTabState::outbox`.
    Outbox,
}

/// Pinned messages of a channel; channel 0 is the server chat.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PinnedMessages {
    pub tab_id: String,
    pub channel_id: i64,
    /// Number and text of each message; `None` while the list is on its way.
    pub pins: Option<Result<Vec<(u64, String)>, String>>,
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
