//! Active dialog, unified search, notifications, confirmations and toasts.

use noxa_client::app::ContactVerification;
use noxa_client::e2ee::E2eeDiagnostics;
use serde::{Deserialize, Serialize};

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
    Encryption(EncryptionDialog),
    About,
    /// Contents in `UiState::channel_form`.
    ChannelForm,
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
