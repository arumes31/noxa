//! One server tab: connection, channel tree, members and per-tab view state.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use super::call::{ActiveCallState, StageLayout, StageSideTab, VideoTileState};
use super::chat::{ChatMessageItem, DmConversationItem, ReplyPreview};
use super::chat_tools::{
    AttachmentView, ComposerPanel, OutboxItem, ServerEmoji, UploadItem, VoicePlayback,
};
use super::draft::{ComposerDraft, ConversationKey, FailedSend, PendingAttachment};
use super::pictures::Pictures;
use super::previews::LinkPreviews;
use noxa_client::e2ee::DmTrustedDevice;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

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
    /// Whether the local user may change who has access.
    #[serde(default)]
    pub can_manage_access: bool,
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
    pub self_muted: bool,
    #[serde(default)]
    pub server_muted: bool,
    pub deafened: bool,
    #[serde(default)]
    pub self_deafened: bool,
    #[serde(default)]
    pub server_deafened: bool,
    #[serde(default)]
    pub voice_revision: i64,
    pub speaking: bool,
    pub streaming: bool,
    pub watching_stream: bool,
    pub connecting: bool,
    pub key_pending: bool,
    pub role_name: String,
    pub role_color_hex: String,
    pub is_self: bool,
    #[serde(default)]
    pub status_message: String,
    /// Restarting into a new version; its place is kept.
    #[serde(default)]
    pub updating: bool,
    /// Lost the connection; its place is kept for a while.
    #[serde(default)]
    pub reconnecting: bool,
    #[serde(default)]
    pub on_mobile: bool,
    #[serde(default)]
    pub priority_speaker: bool,
    #[serde(default)]
    pub whispering: bool,
    /// The user blocked this person.
    #[serde(default)]
    pub blocked: bool,
}

/// Server-wide moderation rights of the user, as reported by the server.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModerationRights {
    pub kick: bool,
    pub ban: bool,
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

/// What lies before the oldest loaded message of a conversation.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum OlderMessages {
    /// Not even the newest page has arrived.
    #[default]
    Unknown,
    More,
    Loading,
    Failed,
    /// The first message is loaded.
    None,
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
    /// Bumped on every latency event, so equal readings still count as fresh.
    #[serde(default)]
    pub latency_sample_seq: u64,
    pub unread_count: u32,
    pub has_mention: bool,
    /// Whether the local user holds permission to edit channel access & roles on this server.
    #[serde(default)]
    pub can_manage_access: bool,
    pub center_mode: CenterViewMode,
    pub active_channel_id: i64,
    pub voice_channel_id: i64,
    pub active_dm_id: Option<String>,
    pub selected_member_uid: Option<String>,
    /// Which session of that account; one that left gives way to another.
    #[serde(default)]
    pub selected_member_client: String,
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
    pub active_thread_msg_id: Option<u64>,
    pub details_open: bool,
    pub composer_scope: ComposerScope,
    /// Unsent text of the visible conversation. Drafts stay in memory only.
    #[serde(skip)]
    pub composer_text: String,
    #[serde(skip)]
    pub reply_to: Option<ReplyPreview>,
    #[serde(skip)]
    pub pending_attachments: Vec<PendingAttachment>,
    /// Conversation that `composer_text`, `reply_to` and `pending_attachments`
    /// belong to; `sync_composer` swaps them when the view moved on.
    #[serde(skip)]
    pub composer_key: Option<ConversationKey>,
    /// Drafts of the conversations that are not visible.
    #[serde(skip)]
    pub drafts: HashMap<ConversationKey, ComposerDraft>,
    /// Messages of the visible conversation that could not be sent.
    #[serde(skip)]
    pub failed_sends: Vec<FailedSend>,
    /// Messages that wait or were not confirmed, oldest first.
    #[serde(skip)]
    pub outbox: Vec<OutboxItem>,
    /// Why the outbox cannot be read.
    #[serde(skip)]
    pub outbox_error: Option<String>,
    #[serde(skip)]
    pub composer_panel: ComposerPanel,
    /// Files that leave with the message just sent.
    #[serde(skip)]
    pub outgoing_attachments: Vec<PendingAttachment>,
    #[serde(skip)]
    pub uploads: Vec<UploadItem>,
    #[serde(skip)]
    pub server_emoji: Vec<ServerEmoji>,
    #[serde(skip)]
    pub voice_playback: Option<VoicePlayback>,
    #[serde(skip)]
    pub attachment_view: Option<AttachmentView>,
    /// Texts sent from each conversation, for the arrow keys.
    #[serde(skip)]
    pub sent_history: HashMap<ConversationKey, Vec<String>>,
    /// Position in `sent_history` and the unsent text to return to.
    #[serde(skip)]
    pub sent_recall: Option<(usize, String)>,
    /// Text to put at the caret with the next frame.
    #[serde(skip)]
    pub composer_insert: Option<String>,
    /// Focus the message field with the next frame.
    #[serde(skip)]
    pub composer_focus: bool,
    /// Largest channel or server message in UTF-8 bytes; 0 while unknown.
    #[serde(skip)]
    pub chat_max_bytes: usize,
    #[serde(skip)]
    pub editing_msg_id: Option<u64>,
    #[serde(skip)]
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
    #[serde(skip)]
    pub older_messages: OlderMessages,
    #[serde(skip)]
    pub link_previews: LinkPreviews,
    /// Decrypted pictures of messages.
    #[serde(skip)]
    pub pictures: Pictures,
    pub dm_conversations: Vec<DmConversationItem>,
    pub active_call: Option<ActiveCallState>,
    pub video_tiles: Vec<VideoTileState>,
    /// Server announcement shown as a banner until dismissed.
    #[serde(default)]
    pub announcement: Option<String>,
    /// Devices a contact added, by unique ID, until the user dismisses the notice.
    #[serde(default)]
    pub contact_new_devices: BTreeMap<String, Vec<DmTrustedDevice>>,
    /// Encoded avatar images by unique ID.
    #[serde(skip)]
    pub avatars: BTreeMap<String, Arc<[u8]>>,
    /// `None` until the server reports them. It reports them only to people who
    /// may manage roles, so everybody else gets the answer when they try.
    #[serde(default)]
    pub moderation_rights: Option<ModerationRights>,
    /// Channels in which the user may delete the messages of others.
    #[serde(default)]
    pub moderated_channels: BTreeSet<i64>,
    /// The server lets the user appear offline.
    #[serde(default)]
    pub can_set_invisible: bool,
}

impl ServerTabState {
    pub fn selected_member(&self) -> Option<&MemberEntry> {
        let uid = self.selected_member_uid.as_deref()?;
        let mut sessions = self.members.iter().filter(|m| m.unique_id == uid);
        let first = sessions.clone().next();
        sessions
            .find(|m| m.client_id == self.selected_member_client)
            .or(first)
    }

    /// The tab came into view: its badge starts again from zero.
    pub fn clear_unread(&mut self) {
        self.unread_count = 0;
        self.has_mention = false;
        for dm in &mut self.dm_conversations {
            dm.counted_unread = 0;
        }
    }

    /// `false` only when the server said that the user may not kick.
    pub const fn may_kick(&self) -> bool {
        match self.moderation_rights {
            Some(rights) => rights.kick,
            None => true,
        }
    }

    /// `false` only when the server said that the user may not ban.
    pub const fn may_ban(&self) -> bool {
        match self.moderation_rights {
            Some(rights) => rights.ban,
            None => true,
        }
    }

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
