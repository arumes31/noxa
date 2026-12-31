//! Active dialog, unified search, notifications, confirmations and toasts.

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
