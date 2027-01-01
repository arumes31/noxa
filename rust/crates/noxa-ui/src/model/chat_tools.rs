//! What the composer buttons and attachments open: uploads, emoji picker, poll
//! form, voice recorder, discussions and the attachment view. Memory only.

use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;

use egui::ColorImage;
use noxa_netproto::{ChatHistoryEntry, DiscussionRequest, DiscussionResult, DiscussionThread};

use super::draft::ConversationKey;
use super::pictures::Picture;

/// Actions of the chat tools, handled together by `bridge/chat_tools.rs`.
#[derive(Clone, PartialEq)]
pub enum ChatToolAction {
    Typing,
    AttachGif,
    StageImage(Arc<ColorImage>),
    StageFiles(Vec<PathBuf>),
    CancelUpload(String),
    RetryUpload(String),
    EmojiUsed(String),
    ToggleEmojiFavorite(String),
    UploadServerEmoji(String),
    /// For everyone; sent messages keep the old name.
    RenameServerEmoji {
        name: String,
        new_name: String,
    },
    DeleteServerEmoji(String),
    CreatePoll,
    StartRecording,
    StopRecording,
    ToggleRecordingPreview,
    SendRecording,
    DiscardRecording,
    /// Play or pause the voice message with this attachment ID.
    ToggleVoice(String),
    SeekVoice(f32),
    SaveAttachment(String),
    CancelAttachment,
    OpenSavedFile {
        confirmed: bool,
    },
    ShowSavedFile,
    CloseAttachment,
    /// "Don't ask again" of the delete confirmation.
    StopAskingToDelete,
    OpenDiscussions,
    Discussion {
        request: Box<DiscussionRequest>,
        /// Adds the result to the shown page instead of replacing it.
        append: bool,
    },
    OpenOutbox,
    /// Queues the text of the composer until the server is back.
    QueueWhenOnline,
    /// Sends a waiting or unconfirmed message of the outbox now.
    SendOutbox(String),
    /// Takes a message out of the outbox; `edit` puts it back into the composer.
    CancelOutbox {
        id: String,
        edit: bool,
    },
    /// Sets an outbox that cannot be read aside and starts an empty one.
    ResetOutbox,
}

impl fmt::Debug for ChatToolAction {
    /// Texts, file names and images stay out of logs.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Typing => "Typing",
            Self::AttachGif => "AttachGif",
            Self::StageImage(_) => "StageImage",
            Self::StageFiles(_) => "StageFiles",
            Self::CancelUpload(_) => "CancelUpload",
            Self::RetryUpload(_) => "RetryUpload",
            Self::EmojiUsed(_) => "EmojiUsed",
            Self::ToggleEmojiFavorite(_) => "ToggleEmojiFavorite",
            Self::UploadServerEmoji(_) => "UploadServerEmoji",
            Self::RenameServerEmoji { .. } => "RenameServerEmoji",
            Self::DeleteServerEmoji(_) => "DeleteServerEmoji",
            Self::CreatePoll => "CreatePoll",
            Self::StartRecording => "StartRecording",
            Self::StopRecording => "StopRecording",
            Self::ToggleRecordingPreview => "ToggleRecordingPreview",
            Self::SendRecording => "SendRecording",
            Self::DiscardRecording => "DiscardRecording",
            Self::ToggleVoice(_) => "ToggleVoice",
            Self::SeekVoice(_) => "SeekVoice",
            Self::SaveAttachment(_) => "SaveAttachment",
            Self::CancelAttachment => "CancelAttachment",
            Self::OpenSavedFile { .. } => "OpenSavedFile",
            Self::ShowSavedFile => "ShowSavedFile",
            Self::CloseAttachment => "CloseAttachment",
            Self::StopAskingToDelete => "StopAskingToDelete",
            Self::OpenDiscussions => "OpenDiscussions",
            Self::Discussion { .. } => "Discussion",
            Self::OpenOutbox => "OpenOutbox",
            Self::QueueWhenOnline => "QueueWhenOnline",
            Self::SendOutbox(_) => "SendOutbox",
            Self::CancelOutbox { .. } => "CancelOutbox",
            Self::ResetOutbox => "ResetOutbox",
        })
    }
}

/// How far a message of the outbox is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutboxState {
    /// Waits for the connection.
    Queued,
    /// Waits for the end of the undo time.
    Held,
    Sending,
    /// Sent without an answer; only the user sends it again.
    Uncertain,
    /// Certain not to have been sent; only the user sends it again.
    Refused,
    /// Left by an earlier version or held back for hours; only the user sends it.
    Kept,
    /// For an earlier certificate of the server; it cannot be sent.
    OldCertificate,
}

/// A message in the outbox of a server.
#[derive(Clone, PartialEq, Eq)]
pub struct OutboxItem {
    pub id: String,
    pub conversation: ConversationKey,
    pub destination: String,
    pub text: String,
    pub reply_to_id: i64,
    pub state: OutboxState,
    pub error: String,
    /// Unix time in milliseconds.
    pub due_at: i64,
}

impl fmt::Debug for OutboxItem {
    /// The text and the recipient stay out of logs.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OutboxItem")
            .field("id", &self.id)
            .field("state", &self.state)
            .finish_non_exhaustive()
    }
}

/// A file on its way to a conversation, or stuck on the way there.
#[derive(Debug, Clone, PartialEq)]
pub struct UploadItem {
    pub id: String,
    pub conversation: ConversationKey,
    pub name: String,
    pub progress: Option<f32>,
    pub error: Option<String>,
}

/// A custom emoji of the server; `image` arrives after the name.
#[derive(Debug, Clone, PartialEq)]
pub struct ServerEmoji {
    pub name: String,
    pub image: Option<Arc<ColorImage>>,
}

/// The tool that is open for the visible conversation.
#[derive(Debug, Default, Clone, PartialEq)]
pub enum ComposerPanel {
    #[default]
    None,
    Emoji(EmojiPanel),
    Poll(PollForm),
    Voice(VoiceRecorder),
    Discussions(Box<DiscussionsPanel>),
}

#[derive(Debug, Default, Clone, PartialEq)]
pub struct EmojiPanel {
    pub query: String,
    /// Shortcode for the next upload.
    pub upload_name: String,
    /// Shows the list to rename and delete server emoji.
    pub managing: bool,
    /// The emoji that gets a new name, and that name.
    pub renaming: Option<(String, String)>,
    /// The emoji the user is asked about before it is deleted.
    pub deleting: Option<String>,
    /// A change waits for its answer.
    pub busy: bool,
    pub error: Option<String>,
    pub recents: Vec<String>,
    pub favorites: Vec<String>,
    /// Set when the picker opens.
    pub focus_search: bool,
    pub just_opened: bool,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum PollDuration {
    Hour,
    #[default]
    Day,
    Week,
}

impl PollDuration {
    pub const ALL: [Self; 3] = [Self::Hour, Self::Day, Self::Week];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Hour => "1 hour",
            Self::Day => "1 day",
            Self::Week => "7 days",
        }
    }

    pub const fn seconds(self) -> i64 {
        match self {
            Self::Hour => 3_600,
            Self::Day => 86_400,
            Self::Week => 7 * 86_400,
        }
    }
}

#[derive(Debug, Default, Clone, PartialEq)]
pub struct PollForm {
    /// The last try to create this poll; its answer names it.
    pub submission: u64,
    pub question: String,
    /// One option per line.
    pub options: String,
    pub multiple: bool,
    pub duration: PollDuration,
    pub busy: bool,
    pub error: Option<String>,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum RecorderPhase {
    #[default]
    Idle,
    Recording,
    /// Recorded, waiting to be sent or discarded.
    Ready,
    Playing,
}

#[derive(Debug, Default, Clone, PartialEq)]
pub struct VoiceRecorder {
    pub phase: RecorderPhase,
    pub elapsed_ms: u64,
    /// Loudest sample of the last moments in dBFS, -60 to 0.
    pub level_db: f32,
    pub error: Option<String>,
}

/// The voice message that is loading, playing or paused.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct VoicePlayback {
    pub attachment_id: String,
    pub loading: bool,
    pub playing: bool,
    pub position_ms: u64,
    pub duration_ms: u64,
    pub error: Option<String>,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum DiscussionMode {
    #[default]
    List,
    Thread,
    Create,
    Edit,
    Configure,
}

/// Threads and forum of one channel (`discussions.js`).
#[derive(Debug, Default, Clone, PartialEq)]
pub struct DiscussionsPanel {
    pub channel_id: i64,
    pub mode: DiscussionMode,
    /// Open thread; 0 for the list.
    pub selected: i64,
    /// Last answer of the server: tags, rights and the open thread.
    pub data: DiscussionResult,
    pub posts: Vec<DiscussionThread>,
    pub messages: Vec<ChatHistoryEntry>,
    pub archived: bool,
    pub tag: String,
    pub following: bool,
    pub busy: bool,
    pub status: String,
    pub reply: String,
    /// Form of the create, edit and configure pages.
    pub title: String,
    pub body: String,
    pub tags: Vec<String>,
    pub forum: bool,
    pub auto_archive_hours: i64,
    /// Same ID for repeated tries of one post, so none is created twice.
    pub request_id: String,
    /// Asks before deleting: a message ID, or 0 for the whole thread.
    pub confirm_delete: Option<i64>,
}

impl DiscussionsPanel {
    /// Takes over a server answer (`discussions.js request`).
    pub fn apply(&mut self, action: &str, result: DiscussionResult, append: bool) {
        match action {
            "create" => {
                self.selected = result.thread_id;
                self.request_id.clear();
            }
            "send" => {
                self.reply.clear();
                self.request_id.clear();
            }
            "delete" => {
                self.selected = 0;
                self.messages.clear();
            }
            _ => {}
        }
        if self.selected > 0 {
            self.mode = DiscussionMode::Thread;
            if !append {
                self.messages.clear();
            }
            self.messages.extend(result.messages.iter().cloned());
            self.messages.sort_by_key(|m| m.id);
            self.messages.dedup_by_key(|m| m.id);
        } else {
            self.mode = DiscussionMode::List;
            if !append {
                self.posts.clear();
            }
            self.posts.extend(result.threads.iter().cloned());
        }
        self.data = result;
        self.busy = false;
        self.status.clear();
    }

    /// The request that shows the current page again.
    pub fn refresh(&self) -> DiscussionRequest {
        let mut request = DiscussionRequest {
            action: "list".to_owned(),
            channel_id: self.channel_id,
            ..Default::default()
        };
        if self.selected > 0 {
            request.action = "get".to_owned();
            request.thread_id = self.selected;
        } else {
            request.archived = self.archived;
            if !self.tag.is_empty() {
                request.tags = vec![self.tag.clone()];
            }
        }
        request
    }
}

/// Content of an opened attachment.
#[derive(Debug, Default, Clone, PartialEq)]
pub enum AttachmentContent {
    /// Fetching, with the share done when it is known.
    Loading(Option<f32>),
    Image(Picture),
    Text(String),
    /// No preview for this type or size; the file can still be saved.
    #[default]
    Unsupported,
    Failed(String),
}

#[derive(Debug, Default, Clone, PartialEq)]
pub enum SaveState {
    #[default]
    Idle,
    /// The share downloaded, when the size is known.
    Saving(Option<f32>),
    Saved(PathBuf),
    /// The user has to agree to open this type of file.
    ConfirmOpen(PathBuf),
    Failed(String),
}

/// The attachment opened from a message, the file pane or a search result.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct AttachmentView {
    pub id: String,
    pub name: String,
    pub size_bytes: u64,
    pub encrypted: bool,
    pub content: AttachmentContent,
    pub save: SaveState,
}
