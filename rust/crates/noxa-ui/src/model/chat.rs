//! Chat messages, attachments, polls, link previews and DM conversations.

use std::collections::BTreeMap;

use super::server::PresenceStatus;
use serde::{Deserialize, Serialize};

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

/// Decryption key of an attachment. Never shown, logged or saved.
#[derive(Default, Clone, PartialEq, Eq)]
pub struct FileKey(pub String);

impl std::fmt::Debug for FileKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("FileKey(..)")
    }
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
    #[serde(skip)]
    pub key: FileKey,
    /// Loudness of a voice message over time, 0 to 100.
    #[serde(default)]
    pub peaks: Vec<u8>,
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
    /// Unix seconds; 0 when unknown.
    #[serde(default)]
    pub closes_at: i64,
    /// Server state version; 0 until the first answer arrived.
    #[serde(default)]
    pub version: u64,
    /// A request runs: voting is disabled until it finishes.
    #[serde(default)]
    pub busy: bool,
    /// Why the last request failed, shown inside the card.
    #[serde(default)]
    pub error: Option<String>,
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
    /// The protocol of this message knows no edit or delete, such as private
    /// groups and direct messages from before the ratchet.
    #[serde(default)]
    pub read_only: bool,
    /// Deleted or disappearing: the text must not live on in a quote.
    #[serde(default)]
    pub unquotable: bool,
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

impl ChatMessageItem {
    pub fn can_delete(&self) -> bool {
        self.is_self && !self.is_system && !self.read_only
    }

    /// The text of a poll or an attachment is not all there is to the message.
    pub fn can_edit(&self) -> bool {
        self.can_delete() && self.poll.is_none() && self.attachments.is_empty()
    }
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
    /// Newest group message each member has seen, by unique ID.
    #[serde(default)]
    pub seen_message_ids: BTreeMap<String, i64>,
}
