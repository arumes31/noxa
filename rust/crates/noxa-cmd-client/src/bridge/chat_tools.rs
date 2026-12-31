//! Tools of the message composer: files with upload progress, voice messages,
//! polls, emoji and threads.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use noxa_client::Settings;
use noxa_client::app::App;
use noxa_client::app::chat_attachments::{
    AttachmentMeta, MAX_CHAT_ATTACHMENT_BYTES, format_file_ref, split_file_ref,
};
use noxa_client::app::chat_tools::{ChatOutboxEntry, OutboxNotice};
use noxa_client::ratchet::new_client_msg_id;
use noxa_client_audio::{
    CaptureSettings, ChannelAudio, PlaybackSettings, Recording, VoiceNoteEvent, VoiceNotes,
};
use noxa_client_win32::{FileDialogs, FileKind};
use noxa_netproto::{ChatPinsResponse, DiscussionRequest, DiscussionResult};
use noxa_ui::{
    AttachmentSource, ChatToolAction, ComposerPanel, ConfirmDialogState, ConversationKey,
    DialogState, DiscussionsPanel, EmojiPanel, PendingAttachment, RecorderPhase, ReplyPreview,
    ServerEmoji, ServerTabState, ToastTone, UploadItem, VoicePlayback, VoiceRecorder,
    record_emoji_use, sanitize_display_text,
};
use tokio::sync::mpsc;

use super::chat::{Mark, quote_reply};
use super::encryption::EncryptionAnswer;
use super::events::{BridgeAsyncOutcome, BridgeEvent, wake_repaint};
use super::files::{decode_image, friendly_file_error};
use super::outbox::Delivery;
use super::search::SearchPart;
use super::{ClientUiBridge, PendingConfirmAction};
use crate::picture_details::remove_picture_details;

/// Files staged for one message.
const MAX_STAGED: usize = 20;
/// `attachment-meta.js` ALPHABET.
const PEAK_ALPHABET: &[u8; 64] =
    b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

/// Loudness values 0..=100 of a stored waveform.
pub(super) fn decode_peaks(text: &str) -> Vec<u8> {
    text.bytes()
        .filter_map(|b| PEAK_ALPHABET.iter().position(|a| *a == b))
        .map(|level| ((level as f32 / 63.0 * 100.0).round() as u8).max(12))
        .collect()
}

fn encode_peaks(peaks: &[f32]) -> String {
    peaks
        .iter()
        .take(64)
        .map(|p| char::from(PEAK_ALPHABET[(p.clamp(0.0, 1.0) * 63.0).round() as usize]))
        .collect()
}

/// Where a file or its message goes.
#[derive(Clone)]
enum Target {
    Channel(i64),
    Server,
    Peer(String),
    Group(String),
}

/// One file on its way. It keeps what a retry needs, also the finished upload
/// when only its message could not be sent.
#[derive(Clone)]
pub(super) struct UploadJob {
    id: String,
    tab_id: String,
    conversation: ConversationKey,
    target: Target,
    name: String,
    source: AttachmentSource,
    /// The user agreed to send a picture that could not be cleaned.
    keep_details: bool,
    /// Duration and waveform of a voice message.
    voice: Option<(i64, String)>,
    token: Option<String>,
    /// The message this file answers.
    reply: Option<ReplyPreview>,
    operation_id: String,
    canceled: Arc<AtomicBool>,
}

/// The text that follows the files it was sent with.
pub struct TextAfterFiles {
    tab_id: String,
    channel_id: i64,
    dm_id: Option<String>,
    scope: noxa_ui::ComposerScope,
    text: String,
    reply_to_id: Option<u64>,
}

impl ChatTools {
    pub(super) fn new(dialogs: Option<Arc<dyn FileDialogs>>) -> Self {
        Self {
            dialogs,
            ..Default::default()
        }
    }
}

#[derive(Default)]
pub(super) struct ChatTools {
    pub(super) dialogs: Option<Arc<dyn FileDialogs>>,
    next_id: u64,
    jobs: HashMap<String, UploadJob>,
    /// Tabs whose size limit was asked for.
    info_loaded: HashSet<String>,
    emoji_loaded: HashSet<String>,
    voice: VoiceNotes,
    /// Ends of recordings and playbacks, which must arrive even when the event
    /// queue is full.
    audio_ends: Arc<Mutex<Vec<ChatOutcome>>>,
    /// Tells late events of an ended recording or playback from current ones.
    recording_run: u64,
    playback_run: u64,
    recording: Option<Recording>,
    /// Tab and conversation that the running or finished recording belongs to.
    recording_place: Option<(String, ConversationKey)>,
    /// Ratchet IDs of own direct messages, which an edit or delete names.
    pub(super) logical_ids: HashMap<(String, u64), String>,
    /// The voice message last played: tab, attachment, file.
    clip: Option<(String, String, Arc<[u8]>)>,
    /// The opened attachment's bytes, so saving needs no second download.
    pub(super) opened: Option<(String, String, Arc<[u8]>)>,
}

/// What background work of the chat reports back.
pub enum ChatOutcome {
    Search(SearchPart),
    MarkAnswered {
        tab_id: String,
        message_id: u64,
        mark: Mark,
        result: Result<(), String>,
    },
    /// Without the picture when it cannot be shown.
    PictureLoaded {
        tab_id: String,
        place: ConversationKey,
        id: String,
        picture: Option<noxa_ui::Picture>,
    },
    Encryption {
        request: u64,
        answer: EncryptionAnswer,
    },
    Pins {
        tab_id: String,
        channel_id: i64,
        result: Result<ChatPinsResponse, String>,
    },
    UnpinRefused(String),
    MessageRights {
        tab_id: String,
        channel_id: i64,
        question: u64,
        moderator: Result<bool, String>,
    },
    Staged {
        tab_id: String,
        conversation: ConversationKey,
        files: Vec<PendingAttachment>,
        problem: Option<String>,
    },
    FileSent {
        tab_id: String,
        id: String,
    },
    FileFailed {
        tab_id: String,
        id: String,
        /// Set when the file is on the server and only its message is missing.
        token: Option<String>,
        error: String,
    },
    /// The files of a message are through; its text follows.
    FilesDone(TextAfterFiles),
    /// A message was edited or deleted, or not.
    Changed {
        tab_id: String,
        /// Conversation, message and new text of an edit.
        edit: Option<(ConversationKey, u64, String)>,
        title: &'static str,
        result: Result<(), String>,
    },
    /// The stored history of a private chat was deleted, or not.
    DmHistoryCleared {
        owner: noxa_client::e2ee::DmHistoryContext,
        peer: String,
        name: String,
        /// What the chat held when the user confirmed.
        shown: Vec<u64>,
        result: Result<(), String>,
    },
    SizeLimit {
        tab_id: String,
        bytes: usize,
    },
    EmojiNames {
        tab_id: String,
        names: Result<Vec<String>, String>,
    },
    EmojiImage {
        tab_id: String,
        name: String,
        image: Arc<egui::ColorImage>,
    },
    EmojiChanged {
        tab_id: String,
        uploaded: bool,
        result: Result<(), String>,
    },
    PollCreated {
        tab_id: String,
        submission: u64,
        result: Result<(), String>,
    },
    Discussion {
        tab_id: String,
        channel_id: i64,
        action: String,
        append: bool,
        result: Result<DiscussionResult, String>,
    },
    Recording {
        run: u64,
        event: VoiceNoteEvent,
    },
    Playback {
        run: u64,
        tab_id: String,
        event: VoiceNoteEvent,
    },
    ClipLoaded {
        tab_id: String,
        id: String,
        result: Result<Arc<[u8]>, String>,
    },
    /// Bytes received so far of the opened or saved attachment.
    FetchProgress {
        tab_id: String,
        id: String,
        received: i64,
    },
    Opened {
        tab_id: String,
        id: String,
        content: noxa_ui::AttachmentContent,
        bytes: Option<Arc<[u8]>>,
    },
    SavePath {
        tab_id: String,
        id: String,
        path: Option<PathBuf>,
    },
    Saved {
        tab_id: String,
        id: String,
        result: Result<PathBuf, String>,
    },
    OpenedFile(Result<(), String>),
    /// The outbox of a tab, or why it cannot be read.
    Outbox {
        tab_id: String,
        listed: Result<Vec<ChatOutboxEntry>, String>,
        /// Those for earlier certificates of the server, if they were read.
        left: Option<Vec<ChatOutboxEntry>>,
    },
    OutboxNotice {
        tab_id: String,
        notice: OutboxNotice,
    },
    OutboxAnswer(Box<super::outbox::Answer>),
}

impl std::fmt::Debug for ChatOutcome {
    /// Names, texts and keys stay out of logs.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ChatOutcome(..)")
    }
}

/// Hands results of background work to the UI thread.
#[derive(Clone)]
pub(super) struct Reporter {
    tx: mpsc::Sender<BridgeEvent>,
    audio_ends: Arc<Mutex<Vec<ChatOutcome>>>,
    repaint: Arc<Mutex<Option<egui::Context>>>,
}

impl Reporter {
    pub(super) async fn send(&self, outcome: ChatOutcome) {
        let event = BridgeEvent::AsyncOutcome(BridgeAsyncOutcome::Chat(outcome));
        let _ = self.tx.send(event).await;
        wake_repaint(&self.repaint);
    }

    /// For progress and audio threads, which the UI thread may be joining:
    /// waiting here could hang the window.
    pub(super) fn try_send(&self, outcome: ChatOutcome) {
        let event = BridgeEvent::AsyncOutcome(BridgeAsyncOutcome::Chat(outcome));
        let _ = self.tx.try_send(event);
        wake_repaint(&self.repaint);
    }

    /// Reports from an audio thread. Levels and positions may get lost, the end
    /// of a recording or playback may not.
    fn audio(&self, event: VoiceNoteEvent, outcome: impl Fn(VoiceNoteEvent) -> ChatOutcome) {
        if matches!(
            event,
            VoiceNoteEvent::Level { .. } | VoiceNoteEvent::Position { .. }
        ) {
            self.try_send(outcome(event));
            return;
        }
        let mut ends = self
            .audio_ends
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        ends.push(outcome(event));
        drop(ends);
        wake_repaint(&self.repaint);
    }
}

/// Shown at a picture or video that waits for the user's answer.
const DETAILS_STAY: &str = "The place and other details in this file cannot be removed.";

/// What is sent of a file: pictures and videos go without the
/// place they were taken at.
fn read_source(source: AttachmentSource, keep_details: bool) -> Result<Vec<u8>, String> {
    let bytes = match source {
        AttachmentSource::Path(path) => {
            let size = std::fs::metadata(&path).map_err(|e| e.to_string())?.len();
            if size > MAX_CHAT_ATTACHMENT_BYTES as u64 {
                return Err("attachment exceeds 25 MiB limit".to_owned());
            }
            std::fs::read(&path).map_err(|e| e.to_string())?
        }
        AttachmentSource::Bytes(bytes) => bytes.to_vec(),
    };
    if keep_details {
        return Ok(bytes);
    }
    remove_picture_details(bytes).map_err(|_| DETAILS_STAY.to_owned())
}

async fn upload(app: &App, job: &UploadJob) -> Result<String, String> {
    let (source, keep_details) = (job.source.clone(), job.keep_details);
    let data = tokio::task::spawn_blocking(move || {
        read_source(source, keep_details).map(|bytes| BASE64.encode(bytes))
    })
    .await
    .map_err(|e| e.to_string())??;
    let (tab, id, name) = (&job.tab_id, &job.id, &job.name);
    let token = match &job.target {
        Target::Group(group) => {
            app.upload_conversation_attachment_progress_for_tab(tab, id, group, name, &data)
                .await?
        }
        other => {
            let channel = if let Target::Channel(id) = other {
                *id
            } else {
                0
            };
            app.upload_chat_attachment_progress_for_tab(tab, id, channel, name, &data)
                .await?
        }
    };
    let Some((duration_ms, peaks)) = job.voice.clone() else {
        return Ok(token);
    };
    let capture = token
        .strip_prefix("[file:")
        .and_then(|t| t.strip_suffix(']'))
        .ok_or("invalid attachment reference")?;
    let (storage, key, name, meta) = split_file_ref(capture);
    let meta = AttachmentMeta {
        duration_ms,
        peaks,
        ..meta
    };
    Ok(format_file_ref(storage, key, &meta, name))
}

/// The message that carries an uploaded file, and the message it answers.
fn token_message(job: &UploadJob, token: &str) -> (String, i64) {
    match (&job.reply, &job.target) {
        (None, _) => (token.to_owned(), 0),
        // No reply field on the wire: the reference travels inside the encrypted text.
        (Some(reply), Target::Peer(_) | Target::Group(_)) => (quote_reply(reply, token), 0),
        (Some(reply), _) => (
            token.to_owned(),
            i64::try_from(reply.message_id).unwrap_or(0),
        ),
    }
}

async fn send_token(app: &App, job: &UploadJob, token: &str) -> Result<(), String> {
    let (text, reply_to) = token_message(job, token);
    let (scope, target) = match &job.target {
        Target::Group(group) => {
            return app
                .send_conversation_for_tab(&job.tab_id, group, &text, &job.operation_id)
                .await
                .map(|_| ());
        }
        Target::Channel(id) => ("channel", id.to_string()),
        Target::Server => ("global", String::new()),
        Target::Peer(uid) => ("direct", uid.clone()),
    };
    app.send_chat_operation_for_tab(
        &job.tab_id,
        scope,
        &target,
        &text,
        reply_to,
        &job.operation_id,
    )
    .await
}

/// Reads names and sizes of chosen files.
fn stage_paths(paths: Vec<PathBuf>) -> (Vec<PendingAttachment>, Option<String>) {
    let mut files = Vec::new();
    let mut problem = None;
    for path in paths {
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        match std::fs::metadata(&path) {
            Ok(meta) if meta.is_dir() => problem = Some(format!("{name} is a folder.")),
            Ok(meta) if meta.len() > MAX_CHAT_ATTACHMENT_BYTES as u64 => {
                problem = Some(format!("{name} is larger than 25 MB."));
            }
            Ok(meta) if meta.len() == 0 => problem = Some(format!("{name} is empty.")),
            Ok(meta) => files.push(PendingAttachment {
                id: 0,
                // These characters end the file reference inside a message.
                name: name.replace(['[', ']', '#'], "_"),
                size_bytes: meta.len(),
                source: AttachmentSource::Path(path),
            }),
            Err(e) => problem = Some(format!("{name}: {}", friendly_file_error(&e.to_string()))),
        }
    }
    (files, problem)
}

pub(super) fn encode_png(image: &egui::ColorImage) -> Result<Vec<u8>, String> {
    let [width, height] = image.resolution();
    let pixels: Vec<u8> = image
        .pixels()
        .iter()
        .flat_map(|p| p.to_srgba_unmultiplied())
        .collect();
    let mut out = std::io::Cursor::new(Vec::new());
    image::write_buffer_with_format(
        &mut out,
        &pixels,
        width as u32,
        height as u32,
        image::ColorType::Rgba8,
        image::ImageFormat::Png,
    )
    .map_err(|e| e.to_string())?;
    Ok(out.into_inner())
}

/// A picture as the server takes it for an emoji: at most 128 px, PNG.
fn emoji_png(bytes: &[u8]) -> Result<Vec<u8>, String> {
    encode_png(&decode_image(bytes, 128)?)
}

impl ClientUiBridge {
    pub(super) fn reporter(&self) -> Reporter {
        Reporter {
            tx: self.event_tx.clone(),
            audio_ends: Arc::clone(&self.chat_tools.audio_ends),
            repaint: Arc::clone(&self.repaint_ctx),
        }
    }

    pub(super) fn chat_tab_mut(&mut self, tab_id: &str) -> Option<&mut ServerTabState> {
        self.ui_state
            .servers
            .iter_mut()
            .find(|s| s.tab_id == tab_id)
    }

    /// Active tab and the conversation in view, when it can be written to.
    fn visible_target(&self) -> Option<(String, ConversationKey)> {
        let srv = self.ui_state.active_server()?;
        let conversation = srv.visible_conversation();
        self.target(srv, &conversation)?;
        Some((srv.tab_id.clone(), conversation))
    }

    fn target(&self, srv: &ServerTabState, conversation: &ConversationKey) -> Option<Target> {
        match conversation {
            ConversationKey::Channel(id) => (*id > 0).then_some(Target::Channel(*id)),
            ConversationKey::Server => Some(Target::Server),
            ConversationKey::Direct(id) => {
                let dm = srv.dm_conversations.iter().find(|d| d.id == *id);
                Some(match dm {
                    Some(dm) if dm.is_group => Target::Group(id.clone()),
                    Some(dm) if !dm.peer_uid.is_empty() => Target::Peer(dm.peer_uid.clone()),
                    _ => Target::Peer(id.clone()),
                })
            }
            ConversationKey::Nowhere => None,
        }
    }

    pub(super) fn action_chat_tool(&mut self, action: ChatToolAction) {
        match action {
            ChatToolAction::Typing => self.typing(),
            ChatToolAction::AttachGif => self.pick_attachments(FileKind::Gif),
            ChatToolAction::StageFiles(paths) => {
                self.stage(move || stage_paths(paths));
            }
            ChatToolAction::StageImage(image) => self.stage(move || match encode_png(&image) {
                Ok(png) => (
                    vec![PendingAttachment {
                        id: 0,
                        name: "pasted-image.png".to_owned(),
                        size_bytes: png.len() as u64,
                        source: AttachmentSource::Bytes(png.into()),
                    }],
                    None,
                ),
                Err(error) => (Vec::new(), Some(error)),
            }),
            ChatToolAction::CancelUpload(id) => self.cancel_upload(&id),
            ChatToolAction::RetryUpload(id) => self.retry_upload(&id),
            ChatToolAction::EmojiUsed(emoji) => self.change_emoji(|s| {
                record_emoji_use(&mut s.emoji_recents, &emoji);
            }),
            ChatToolAction::ToggleEmojiFavorite(emoji) => {
                self.change_emoji(
                    |s| match s.emoji_favorites.iter().position(|e| *e == emoji) {
                        Some(at) => {
                            s.emoji_favorites.remove(at);
                        }
                        None => {
                            s.emoji_favorites.insert(0, emoji);
                            s.emoji_favorites.truncate(48);
                        }
                    },
                );
            }
            ChatToolAction::UploadServerEmoji(name) => self.upload_emoji(name),
            ChatToolAction::RenameServerEmoji { name, new_name } => {
                self.change_server_emoji(name, Some(new_name));
            }
            ChatToolAction::DeleteServerEmoji(name) => self.change_server_emoji(name, None),
            ChatToolAction::CreatePoll => self.create_poll(),
            ChatToolAction::StartRecording => self.start_recording(),
            ChatToolAction::StopRecording => self.chat_tools.voice.finish_recording(),
            ChatToolAction::ToggleRecordingPreview => self.toggle_recording_preview(),
            ChatToolAction::SendRecording => self.send_recording(),
            ChatToolAction::DiscardRecording => self.discard_recording(),
            ChatToolAction::ToggleVoice(id) => self.toggle_voice(id),
            ChatToolAction::SeekVoice(share) => self.seek_voice(share),
            ChatToolAction::SaveAttachment(id) => self.save_attachment(id),
            ChatToolAction::CancelAttachment => self.cancel_attachment(),
            ChatToolAction::OpenSavedFile { confirmed } => self.open_saved_file(confirmed),
            ChatToolAction::ShowSavedFile => self.show_saved_file(),
            ChatToolAction::CloseAttachment => self.close_attachment(),
            ChatToolAction::StopAskingToDelete => {
                self.change_settings(|s| s.skip_own_delete_confirm = true);
            }
            ChatToolAction::OpenDiscussions => self.open_discussions(),
            ChatToolAction::OpenOutbox => self.ui_state.dialog = DialogState::Outbox,
            ChatToolAction::QueueWhenOnline => self.queue_when_online(),
            ChatToolAction::SendOutbox(id) => self.send_outbox(id),
            ChatToolAction::CancelOutbox { id, edit } => {
                if let Some(tab_id) = self.ui_state.active_server().map(|s| s.tab_id.clone()) {
                    self.cancel_outbox(tab_id, id, edit, false);
                }
            }
            ChatToolAction::ResetOutbox => self.reset_outbox(),
            ChatToolAction::Discussion { request, append } => self.discussion(*request, append),
        }
    }

    pub(super) fn outcome_chat(&mut self, outcome: ChatOutcome) {
        match outcome {
            ChatOutcome::Search(part) => self.outcome_search(part),
            ChatOutcome::Encryption { request, answer } => {
                self.outcome_encryption(request, answer);
            }
            ChatOutcome::MarkAnswered {
                tab_id,
                message_id,
                mark,
                result,
            } => self.outcome_mark_answered(tab_id, message_id, mark, result),
            ChatOutcome::Pins {
                tab_id,
                channel_id,
                result,
            } => self.outcome_pins(tab_id, channel_id, result),
            ChatOutcome::UnpinRefused(error) => self.outcome_unpin_refused(&error),
            ChatOutcome::MessageRights {
                tab_id,
                channel_id,
                question,
                moderator,
            } => self.outcome_message_rights(&tab_id, channel_id, question, moderator),
            ChatOutcome::Staged {
                tab_id,
                conversation,
                files,
                problem,
            } => self.staged(&tab_id, &conversation, files, problem),
            ChatOutcome::FileSent { tab_id, id } => {
                self.chat_tools.jobs.remove(&id);
                if let Some(srv) = self.chat_tab_mut(&tab_id) {
                    srv.uploads.retain(|u| u.id != id);
                }
            }
            ChatOutcome::FileFailed {
                tab_id,
                id,
                token,
                error,
            } => {
                if let Some(job) = self.chat_tools.jobs.get_mut(&id) {
                    job.token = token;
                    if let Some(srv) = self.chat_tab_mut(&tab_id)
                        && let Some(upload) = srv.uploads.iter_mut().find(|u| u.id == id)
                    {
                        upload.error = Some(friendly_file_error(&error));
                        if error == DETAILS_STAY {
                            self.ask_about_details(id);
                        }
                    }
                }
            }
            ChatOutcome::FilesDone(after) => {
                let TextAfterFiles {
                    tab_id,
                    channel_id,
                    dm_id,
                    scope,
                    text,
                    reply_to_id,
                } = after;
                // The user may look at something else by now; stay there.
                let view = self.chat_tab_mut(&tab_id).map(|s| s.composer_scope);
                let tab = tab_id.clone();
                let now = Delivery::Now;
                self.send_message_for_tab(tab, channel_id, dm_id, scope, text, reply_to_id, now);
                if let (Some(view), Some(srv)) = (view, self.chat_tab_mut(&tab_id))
                    && srv.composer_scope != view
                {
                    srv.composer_scope = view;
                    self.refresh_active_server_messages();
                }
            }
            ChatOutcome::Changed {
                tab_id,
                edit,
                title,
                result,
            } => {
                let Err(error) = result else {
                    return;
                };
                // The new text goes back into the edit field.
                if let (Some((conversation, id, text)), Some(srv)) =
                    (edit, self.chat_tab_mut(&tab_id))
                {
                    if srv.composer_key.as_ref() != Some(&conversation) {
                        let draft = srv.drafts.entry(conversation).or_default();
                        draft.editing.get_or_insert((id, text));
                    } else if srv.editing_msg_id.is_none() {
                        srv.editing_msg_id = Some(id);
                        srv.editing_msg_text = text;
                    }
                }
                let text = sanitize_display_text(&error);
                self.push_toast(title, &text, ToastTone::Error);
            }
            ChatOutcome::DmHistoryCleared {
                owner,
                peer,
                name,
                shown,
                result,
            } => self.outcome_dm_history_cleared(&owner, &peer, &name, &shown, result),
            ChatOutcome::SizeLimit { tab_id, bytes } => {
                if let Some(srv) = self.chat_tab_mut(&tab_id) {
                    srv.chat_max_bytes = bytes;
                }
            }
            ChatOutcome::EmojiNames { tab_id, names } => {
                if names.is_err() {
                    self.chat_tools.emoji_loaded.remove(&tab_id);
                }
                let Some(srv) = self.chat_tab_mut(&tab_id) else {
                    return;
                };
                match names {
                    Ok(names) => {
                        let old = std::mem::take(&mut srv.server_emoji);
                        srv.server_emoji = names
                            .into_iter()
                            .map(|name| ServerEmoji {
                                image: old
                                    .iter()
                                    .find(|e| e.name == name)
                                    .and_then(|e| e.image.clone()),
                                name,
                            })
                            .collect();
                    }
                    Err(error) => {
                        if let ComposerPanel::Emoji(panel) = &mut srv.composer_panel {
                            panel.error = Some(error);
                        }
                    }
                }
            }
            ChatOutcome::EmojiImage {
                tab_id,
                name,
                image,
            } => {
                if let Some(srv) = self.chat_tab_mut(&tab_id)
                    && let Some(emoji) = srv.server_emoji.iter_mut().find(|e| e.name == name)
                {
                    emoji.image = Some(image);
                }
            }
            ChatOutcome::EmojiChanged {
                tab_id,
                uploaded,
                result,
            } => {
                if result.is_ok() {
                    self.chat_tools.emoji_loaded.remove(&tab_id);
                    self.load_server_emoji(&tab_id);
                }
                if let Some(srv) = self.chat_tab_mut(&tab_id)
                    && let ComposerPanel::Emoji(panel) = &mut srv.composer_panel
                {
                    if uploaded {
                        if result.is_ok() {
                            panel.upload_name.clear();
                        }
                    } else {
                        panel.busy = false;
                        if result.is_ok() {
                            panel.renaming = None;
                            panel.deleting = None;
                        }
                    }
                    panel.error = result.err();
                }
            }
            ChatOutcome::PollCreated {
                tab_id,
                submission,
                result,
            } => {
                if let Some(srv) = self.chat_tab_mut(&tab_id)
                    && let ComposerPanel::Poll(form) = &mut srv.composer_panel
                    && form.submission == submission
                {
                    form.busy = false;
                    form.error = result.err();
                    if form.error.is_none() {
                        srv.composer_panel = ComposerPanel::None;
                        srv.composer_focus = true;
                    }
                } else if let Err(error) = result {
                    self.push_toast("Poll not created", &error, ToastTone::Error);
                }
            }
            ChatOutcome::Discussion {
                tab_id,
                channel_id,
                action,
                append,
                result,
            } => {
                if let Some(srv) = self.chat_tab_mut(&tab_id)
                    && let ComposerPanel::Discussions(panel) = &mut srv.composer_panel
                    && panel.channel_id == channel_id
                {
                    match result {
                        Ok(result) => panel.apply(&action, result, append),
                        Err(error) => {
                            panel.busy = false;
                            panel.status = error;
                        }
                    }
                }
            }
            ChatOutcome::Recording { run, event } => self.recording_event(run, event),
            ChatOutcome::Playback { run, tab_id, event } => {
                self.playback_event(run, &tab_id, event);
            }
            ChatOutcome::ClipLoaded { tab_id, id, result } => {
                self.clip_loaded(&tab_id, &id, result);
            }
            ChatOutcome::FetchProgress {
                tab_id,
                id,
                received,
            } => self.fetch_progress(&tab_id, &id, received),
            ChatOutcome::PictureLoaded {
                tab_id,
                place,
                id,
                picture,
            } => {
                if let Some(srv) = self.chat_tab_mut(&tab_id) {
                    srv.pictures.finish(&place, &id, picture);
                }
            }
            ChatOutcome::Opened {
                tab_id,
                id,
                content,
                bytes,
            } => self.attachment_opened(tab_id, id, content, bytes),
            ChatOutcome::SavePath { tab_id, id, path } => self.save_to(&tab_id, &id, path),
            ChatOutcome::Saved { tab_id, id, result } => self.saved(&tab_id, &id, result),
            ChatOutcome::Outbox {
                tab_id,
                listed,
                left,
            } => self.outcome_outbox(&tab_id, listed, left),
            ChatOutcome::OutboxNotice { tab_id, notice } => {
                self.outcome_outbox_notice(&tab_id, notice);
            }
            ChatOutcome::OutboxAnswer(answer) => self.outcome_outbox_answer(*answer),
            ChatOutcome::OpenedFile(result) => {
                if let Err(error) = result {
                    self.push_toast("Open file", &error, ToastTone::Error);
                }
            }
        }
    }

    // --- Typing and server limits ---

    /// The signal to the others is sent by `pump_typing_out`.
    fn typing(&mut self) {
        if let Some((tab_id, _)) = self.visible_target() {
            self.load_size_limit(&tab_id);
        }
    }

    fn load_size_limit(&mut self, tab_id: &str) {
        if !self.chat_tools.info_loaded.insert(tab_id.to_owned()) {
            return;
        }
        let (app, report) = (Arc::clone(&self.app), self.reporter());
        let tab_id = tab_id.to_owned();
        self.spawn_task(async move {
            if let Ok(info) = app.server_info_for_tab(&tab_id).await {
                let bytes = usize::try_from(info.chat_max_bytes).unwrap_or(0);
                report.send(ChatOutcome::SizeLimit { tab_id, bytes }).await;
            }
        });
    }

    // --- Settings ---

    pub(super) fn change_settings(&mut self, change: impl Fn(&mut Settings)) {
        if let Err(error) = self.try_change_settings(change) {
            self.push_toast("Settings not saved", &error, ToastTone::Error);
        }
    }

    // --- Files ---

    pub(super) fn next_tool_id(&mut self) -> u64 {
        self.chat_tools.next_id += 1;
        self.chat_tools.next_id
    }

    pub(super) fn file_dialogs(&mut self) -> Option<Arc<dyn FileDialogs>> {
        let dialogs = self.chat_tools.dialogs.clone();
        if dialogs.is_none() {
            let text = "This build has no file dialog.";
            self.push_toast("Choose files", text, ToastTone::Error);
        }
        dialogs
    }

    pub(super) fn pick_attachments(&mut self, kind: FileKind) {
        let Some(dialogs) = self.file_dialogs() else {
            return;
        };
        self.stage(move || match dialogs.pick_files("Attach files", kind) {
            Ok(paths) => stage_paths(paths),
            Err(error) => (Vec::new(), Some(error)),
        });
    }

    /// Prepares files off the UI thread. They belong to the conversation that
    /// is visible now, whatever the user opens in the meantime.
    fn stage(
        &mut self,
        prepare: impl FnOnce() -> (Vec<PendingAttachment>, Option<String>) + Send + 'static,
    ) {
        let Some((tab_id, conversation)) = self.visible_target() else {
            let text = "Open a conversation first.";
            self.push_toast("Attach files", text, ToastTone::Warn);
            return;
        };
        let report = self.reporter();
        self.spawn_task(async move {
            let (files, problem) = tokio::task::spawn_blocking(prepare)
                .await
                .unwrap_or_else(|e| (Vec::new(), Some(e.to_string())));
            report
                .send(ChatOutcome::Staged {
                    tab_id,
                    conversation,
                    files,
                    problem,
                })
                .await;
        });
    }

    fn staged(
        &mut self,
        tab_id: &str,
        conversation: &ConversationKey,
        mut files: Vec<PendingAttachment>,
        mut problem: Option<String>,
    ) {
        for file in &mut files {
            file.id = self.next_tool_id();
        }
        if let Some(srv) = self.chat_tab_mut(tab_id) {
            let left = srv.with_draft(conversation, |draft| {
                let room = MAX_STAGED.saturating_sub(draft.attachments.len());
                let left = files.len().saturating_sub(room);
                draft.attachments.extend(files.drain(..).take(room));
                left
            });
            srv.composer_focus = true;
            if left > 0 {
                problem = Some(format!("A message can carry {MAX_STAGED} files."));
            }
        }
        if let Some(problem) = problem {
            let text = sanitize_display_text(&problem);
            self.push_toast("File not attached", &text, ToastTone::Error);
        }
    }

    /// Sends the files of a message one after the other, then its text.
    /// Returns the text when there are no files to wait for.
    pub(super) fn send_files_first(
        &mut self,
        channel_id: i64,
        dm_id: Option<String>,
        scope: noxa_ui::ComposerScope,
        text: String,
        reply_to_id: Option<u64>,
    ) -> Option<String> {
        let conversation = ConversationKey::for_send(channel_id, dm_id.as_deref(), scope);
        let srv = self.ui_state.active_server_mut()?;
        let files = std::mem::take(&mut srv.outgoing_attachments);
        if files.is_empty() {
            return Some(text);
        }
        let tab_id = srv.tab_id.clone();
        // Without text the first file is the answer.
        let reply = text
            .trim()
            .is_empty()
            .then(|| srv.last_submitted_draft.take())
            .flatten()
            .and_then(|(_, reply)| reply);
        let mut jobs = Vec::new();
        for file in files {
            if let Some(job) = self.new_job(&tab_id, &conversation, file.name, file.source, None) {
                jobs.push(job);
            }
        }
        if let Some(first) = jobs.first_mut() {
            first.reply = reply;
            self.chat_tools.jobs.insert(first.id.clone(), first.clone());
        }
        let after = TextAfterFiles {
            tab_id,
            channel_id,
            dm_id,
            scope,
            text,
            reply_to_id,
        };
        self.run_jobs(jobs, Some(after));
        None
    }

    fn new_job(
        &mut self,
        tab_id: &str,
        conversation: &ConversationKey,
        name: String,
        source: AttachmentSource,
        voice: Option<(i64, String)>,
    ) -> Option<UploadJob> {
        let srv = self.ui_state.servers.iter().find(|s| s.tab_id == tab_id)?;
        let target = self.target(srv, conversation)?;
        let job = UploadJob {
            id: format!("chat-upload-{}", self.next_tool_id()),
            tab_id: tab_id.to_owned(),
            conversation: conversation.clone(),
            target,
            name,
            source,
            keep_details: false,
            voice,
            token: None,
            reply: None,
            operation_id: new_client_msg_id(),
            canceled: Arc::default(),
        };
        self.chat_tools.jobs.insert(job.id.clone(), job.clone());
        self.chat_tab_mut(tab_id)?.uploads.push(UploadItem {
            id: job.id.clone(),
            conversation: job.conversation.clone(),
            name: job.name.clone(),
            progress: None,
            error: None,
        });
        Some(job)
    }

    fn run_jobs(&mut self, jobs: Vec<UploadJob>, after: Option<TextAfterFiles>) {
        let (app, report) = (Arc::clone(&self.app), self.reporter());
        self.spawn_task(async move {
            for job in jobs {
                if job.canceled.load(Ordering::Relaxed) {
                    continue;
                }
                let token = match &job.token {
                    Some(token) => Ok(token.clone()),
                    None => upload(&app, &job).await,
                };
                let canceled = job.canceled.load(Ordering::Relaxed);
                let (tab_id, id) = (job.tab_id.clone(), job.id.clone());
                let outcome = match token {
                    _ if canceled => continue,
                    Ok(token) => match send_token(&app, &job, &token).await {
                        Ok(()) => ChatOutcome::FileSent { tab_id, id },
                        Err(error) => ChatOutcome::FileFailed {
                            tab_id,
                            id,
                            token: Some(token),
                            error,
                        },
                    },
                    Err(error) => ChatOutcome::FileFailed {
                        tab_id,
                        id,
                        token: None,
                        error,
                    },
                };
                report.send(outcome).await;
            }
            if let Some(after) = after {
                report.send(ChatOutcome::FilesDone(after)).await;
            }
        });
    }

    fn cancel_upload(&mut self, id: &str) {
        if let Some(job) = self.chat_tools.jobs.remove(id) {
            job.canceled.store(true, Ordering::Relaxed);
            let _ = self.app.cancel_transfer_for_tab(&job.tab_id, id);
            if let Some(srv) = self.chat_tab_mut(&job.tab_id) {
                srv.uploads.retain(|u| u.id != id);
            }
        }
    }

    fn retry_upload(&mut self, id: &str) {
        let Some(job) = self.chat_tools.jobs.get(id).cloned() else {
            return;
        };
        if let Some(srv) = self.chat_tab_mut(&job.tab_id)
            && let Some(upload) = srv.uploads.iter_mut().find(|u| u.id == id)
        {
            // A click while the retry runs already must not send it twice.
            if upload.error.take().is_none() {
                return;
            }
            upload.progress = None;
            self.run_jobs(vec![job], None);
        }
    }

    /// One question at a time; "Try again" at the other pictures asks for them.
    fn ask_about_details(&mut self, upload: String) {
        let Some(job) = self.chat_tools.jobs.get(&upload) else {
            return;
        };
        if self.ui_state.dialog != DialogState::None {
            return;
        }
        let id = format!("send-details-{upload}");
        self.ui_state.dialog = DialogState::Confirm(ConfirmDialogState {
            id: id.clone(),
            title: "Send this with its details?".to_owned(),
            body: format!(
                "{} may say where and when it was taken. This kind of file cannot be cleaned, or \
                 it is damaged. Everyone who gets it can read these details.",
                sanitize_display_text(&job.name)
            ),
            confirm_label: "Send anyway".to_owned(),
            danger: true,
            dont_ask_again: None,
        });
        self.pending_confirm = Some((id, PendingConfirmAction::SendWithDetails { upload }));
    }

    pub(super) fn send_with_details(&mut self, upload: &str) {
        if let Some(job) = self.chat_tools.jobs.get_mut(upload) {
            job.keep_details = true;
            self.retry_upload(upload);
        }
    }

    // --- Emoji ---

    fn change_emoji(&mut self, change: impl FnOnce(&mut Settings)) {
        let mut lists = self.app.get_settings();
        change(&mut lists);
        let (recents, favorites) = (lists.emoji_recents, lists.emoji_favorites);
        self.change_settings(|s| {
            s.emoji_recents.clone_from(&recents);
            s.emoji_favorites.clone_from(&favorites);
        });
        if let Some(srv) = self.ui_state.active_server_mut()
            && let ComposerPanel::Emoji(panel) = &mut srv.composer_panel
        {
            panel.recents = recents;
            panel.favorites = favorites;
        }
    }

    pub(super) fn open_emoji_picker(&mut self) {
        let settings = self.app.get_settings();
        let Some(srv) = self.ui_state.active_server_mut() else {
            return;
        };
        srv.composer_panel = ComposerPanel::Emoji(EmojiPanel {
            recents: settings.emoji_recents,
            favorites: settings.emoji_favorites,
            focus_search: true,
            just_opened: true,
            ..Default::default()
        });
        let tab_id = srv.tab_id.clone();
        self.load_server_emoji(&tab_id);
    }

    /// Another user changed the list; it is loaded once the picker needs it.
    pub(super) fn reload_server_emoji(&mut self, tab_id: &str) {
        if self.chat_tools.emoji_loaded.remove(tab_id) {
            self.load_server_emoji(tab_id);
        }
    }

    fn load_server_emoji(&mut self, tab_id: &str) {
        if !self.chat_tools.emoji_loaded.insert(tab_id.to_owned()) {
            return;
        }
        let (app, report) = (Arc::clone(&self.app), self.reporter());
        let tab_id = tab_id.to_owned();
        self.spawn_task(async move {
            let names = app.emoji_list_for_tab(&tab_id).await.map(|list| {
                let names = list.emojis.into_iter().map(|e| e.name);
                names.collect::<Vec<_>>()
            });
            let images = names.clone().unwrap_or_default();
            report
                .send(ChatOutcome::EmojiNames {
                    tab_id: tab_id.clone(),
                    names,
                })
                .await;
            for name in images {
                let Ok(data) = app.emoji_get_for_tab(&tab_id, &name).await else {
                    continue;
                };
                let image = tokio::task::spawn_blocking(move || {
                    let bytes = BASE64.decode(data.data_base64).map_err(|e| e.to_string())?;
                    decode_image(&bytes, 128)
                })
                .await;
                if let Ok(Ok(image)) = image {
                    report
                        .send(ChatOutcome::EmojiImage {
                            tab_id: tab_id.clone(),
                            name,
                            image: Arc::new(image),
                        })
                        .await;
                }
            }
        });
    }

    /// Renames an emoji of the server, or deletes it without a new name.
    fn change_server_emoji(&mut self, name: String, new_name: Option<String>) {
        let tab_id = self.active_tab_id();
        let (app, report) = (Arc::clone(&self.app), self.reporter());
        self.spawn_task(async move {
            let result = match new_name {
                Some(new) => app.emoji_rename_for_tab(&tab_id, &name, &new).await,
                None => app.emoji_delete_for_tab(&tab_id, &name).await,
            };
            report
                .send(ChatOutcome::EmojiChanged {
                    tab_id,
                    uploaded: false,
                    result,
                })
                .await;
        });
    }

    fn upload_emoji(&mut self, name: String) {
        let Some(dialogs) = self.file_dialogs() else {
            return;
        };
        let Some(tab_id) = self.ui_state.active_server().map(|s| s.tab_id.clone()) else {
            return;
        };
        let (app, report) = (Arc::clone(&self.app), self.reporter());
        self.spawn_task(async move {
            let picture = tokio::task::spawn_blocking(move || {
                let picked = dialogs.pick_files("Server emoji", FileKind::Image)?;
                let Some(path) = picked.into_iter().next() else {
                    return Ok(None);
                };
                let size = std::fs::metadata(&path).map_err(|e| e.to_string())?.len();
                if size > MAX_CHAT_ATTACHMENT_BYTES as u64 {
                    return Err("The picture is too large.".to_owned());
                }
                let bytes = std::fs::read(&path).map_err(|e| e.to_string())?;
                emoji_png(&bytes).map(Some)
            })
            .await
            .unwrap_or_else(|e| Err(e.to_string()));
            let result = match picture {
                Ok(None) => return,
                Ok(Some(png)) => {
                    let data = BASE64.encode(png);
                    app.emoji_upload_for_tab(&tab_id, &name, &data).await
                }
                Err(error) => Err(error),
            };
            report
                .send(ChatOutcome::EmojiChanged {
                    tab_id,
                    uploaded: true,
                    result,
                })
                .await;
        });
    }

    // --- Threads ---

    fn open_discussions(&mut self) {
        let Some(srv) = self.ui_state.active_server_mut() else {
            return;
        };
        let ConversationKey::Channel(channel_id @ 1..) = srv.visible_conversation() else {
            let text = "Open a channel to browse its threads.";
            self.push_toast("Threads and forum", text, ToastTone::Info);
            return;
        };
        let panel = DiscussionsPanel {
            channel_id,
            busy: true,
            status: "Loading…".to_owned(),
            ..Default::default()
        };
        let request = panel.refresh();
        srv.composer_panel = ComposerPanel::Discussions(Box::new(panel));
        self.discussion(request, false);
    }

    /// Opens one thread of a channel.
    pub(super) fn open_thread(&mut self, request: DiscussionRequest) {
        if let Some(srv) = self.ui_state.active_server_mut() {
            srv.composer_panel = ComposerPanel::Discussions(Box::new(DiscussionsPanel {
                channel_id: request.channel_id,
                selected: request.thread_id,
                busy: true,
                status: "Loading…".to_owned(),
                ..Default::default()
            }));
        }
        self.discussion(request, false);
    }

    fn discussion(&mut self, mut request: DiscussionRequest, append: bool) {
        let Some(srv) = self.ui_state.active_server_mut() else {
            return;
        };
        let tab_id = srv.tab_id.clone();
        if let ComposerPanel::Discussions(panel) = &mut srv.composer_panel
            && matches!(request.action.as_str(), "create" | "send")
        {
            // The same ID for another try, so the server drops the duplicate.
            if panel.request_id.is_empty() {
                panel.request_id = new_client_msg_id();
            }
            request.request_id.clone_from(&panel.request_id);
        }
        let (app, report) = (Arc::clone(&self.app), self.reporter());
        self.spawn_task(async move {
            let (channel_id, action) = (request.channel_id, request.action.clone());
            let result = app.discussion_for_tab(&tab_id, request).await;
            report
                .send(ChatOutcome::Discussion {
                    tab_id,
                    channel_id,
                    action,
                    append,
                    result,
                })
                .await;
        });
    }

    // --- Voice messages ---

    fn recorder(&mut self) -> Option<&mut VoiceRecorder> {
        match &mut self.ui_state.active_server_mut()?.composer_panel {
            ComposerPanel::Voice(recorder) => Some(recorder),
            _ => None,
        }
    }

    pub(super) fn open_voice_recorder(&mut self) {
        self.discard_recording();
        if let Some(srv) = self.ui_state.active_server_mut() {
            srv.composer_panel = ComposerPanel::Voice(VoiceRecorder::default());
        }
    }

    /// A recording belongs to the conversation where it was made. Leaving that
    /// conversation, its dialog or its server ends and deletes it, so nothing
    /// is recorded unseen or sent to another place.
    pub(super) fn end_left_recording(&mut self) {
        let Some(place) = &self.chat_tools.recording_place else {
            return;
        };
        if self.recorder_open() && self.visible_target().as_ref() == Some(place) {
            return;
        }
        let tab_id = place.0.clone();
        self.discard_recording();
        if let Some(srv) = self.chat_tab_mut(&tab_id)
            && matches!(srv.composer_panel, ComposerPanel::Voice(_))
        {
            srv.composer_panel = ComposerPanel::None;
        }
        self.push_toast(
            "Voice message discarded",
            "You left the conversation while recording.",
            ToastTone::Info,
        );
    }

    /// Applies the ends of recordings and playbacks and returns how many there were.
    pub(super) fn drain_audio_ends(&mut self) -> usize {
        let ends = std::mem::take(
            &mut *self
                .chat_tools
                .audio_ends
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
        );
        let count = ends.len();
        for outcome in ends {
            self.outcome_chat(outcome);
        }
        count
    }

    fn recorder_open(&self) -> bool {
        self.ui_state
            .active_server()
            .is_some_and(|s| matches!(s.composer_panel, ComposerPanel::Voice(_)))
    }

    fn start_recording(&mut self) {
        let Some(place) = self.visible_target() else {
            return;
        };
        self.discard_recording();
        self.stop_voice();
        let run = self.chat_tools.recording_run;
        let settings =
            CaptureSettings::from_settings(&self.app.get_settings(), ChannelAudio::default());
        let report = self.reporter();
        let started = self.chat_tools.voice.record(settings, move |event| {
            report.audio(event, |event| ChatOutcome::Recording { run, event });
        });
        self.chat_tools.recording_place = started.is_ok().then_some(place);
        if let Some(recorder) = self.recorder() {
            *recorder = match started {
                Ok(()) => VoiceRecorder {
                    phase: RecorderPhase::Recording,
                    level_db: -60.0,
                    ..Default::default()
                },
                Err(error) => VoiceRecorder {
                    error: Some(error),
                    ..Default::default()
                },
            };
        }
    }

    fn recording_event(&mut self, run: u64, event: VoiceNoteEvent) {
        self.end_left_recording();
        if run != self.chat_tools.recording_run {
            return;
        }
        let mut finished = None;
        if let Some(recorder) = self.recorder() {
            match event {
                // A level may arrive after the end, which does not wait in the queue.
                VoiceNoteEvent::Level { elapsed_ms, db }
                    if recorder.phase == RecorderPhase::Recording =>
                {
                    recorder.elapsed_ms = elapsed_ms;
                    recorder.level_db = db;
                }
                VoiceNoteEvent::Recorded(recording) => {
                    recorder.phase = RecorderPhase::Ready;
                    recorder.elapsed_ms = recording.duration_ms;
                    finished = Some(recording);
                }
                VoiceNoteEvent::RecordingFailed(error) => {
                    recorder.phase = RecorderPhase::Idle;
                    recorder.error = Some(format!("Voice message failed: {error}"));
                }
                VoiceNoteEvent::Finished => recorder.phase = RecorderPhase::Ready,
                VoiceNoteEvent::PlaybackFailed(error) => {
                    recorder.phase = RecorderPhase::Ready;
                    recorder.error = Some(error);
                }
                VoiceNoteEvent::Level { .. } | VoiceNoteEvent::Position { .. } => {}
            }
        }
        if finished.is_some() {
            self.chat_tools.recording = finished;
        }
    }

    fn discard_recording(&mut self) {
        self.chat_tools.recording_run += 1;
        self.chat_tools.recording_place = None;
        self.chat_tools.voice.discard();
        if self.chat_tools.recording.take().is_some() {
            self.chat_tools.voice.stop_playback();
        }
    }

    fn toggle_recording_preview(&mut self) {
        let Some(file) = self.chat_tools.recording.as_ref().map(|r| r.ogg.clone()) else {
            return;
        };
        self.stop_voice();
        let run = self.chat_tools.recording_run;
        let playing = self
            .recorder()
            .is_some_and(|r| r.phase == RecorderPhase::Playing);
        if playing {
            if let Some(recorder) = self.recorder() {
                recorder.phase = RecorderPhase::Ready;
            }
            return;
        }
        let output = PlaybackSettings::from_settings(&self.app.get_settings());
        let report = self.reporter();
        let result =
            self.chat_tools
                .voice
                .play(file, 0, &output.device_id, output.volume, move |event| {
                    if !matches!(event, VoiceNoteEvent::Position { .. }) {
                        report.audio(event, |event| ChatOutcome::Recording { run, event });
                    }
                });
        if let Some(recorder) = self.recorder() {
            match result {
                Ok(()) => recorder.phase = RecorderPhase::Playing,
                Err(error) => recorder.error = Some(error),
            }
        }
    }

    /// The recording leaves like any other file, with progress and retry.
    fn send_recording(&mut self) {
        self.end_left_recording();
        let Some(recording) = self.chat_tools.recording.take() else {
            return;
        };
        let Some((tab_id, conversation)) = self.chat_tools.recording_place.take() else {
            return;
        };
        self.chat_tools.voice.stop_playback();
        self.chat_tools.recording_run += 1;
        let voice = (
            i64::try_from(recording.duration_ms).unwrap_or(0),
            encode_peaks(&recording.peaks),
        );
        let name = format!("voice-{}.ogg", new_client_msg_id());
        let source = AttachmentSource::Bytes(recording.ogg);
        if let Some(job) = self.new_job(&tab_id, &conversation, name, source, Some(voice)) {
            self.run_jobs(vec![job], None);
        }
        if let Some(srv) = self.chat_tab_mut(&tab_id) {
            srv.composer_panel = ComposerPanel::None;
            srv.composer_focus = true;
        }
    }

    /// Ends playback of a received voice message.
    fn stop_voice(&mut self) {
        self.chat_tools.playback_run += 1;
        self.chat_tools.voice.stop_playback();
        for srv in &mut self.ui_state.servers {
            srv.voice_playback = None;
        }
    }

    fn toggle_voice(&mut self, id: String) {
        let Some(srv) = self.ui_state.active_server_mut() else {
            return;
        };
        let tab_id = srv.tab_id.clone();
        let current = srv
            .voice_playback
            .as_mut()
            .filter(|p| p.attachment_id == id && p.error.is_none());
        if let Some(playback) = current {
            if playback.loading {
                return;
            }
            if playback.playing {
                playback.playing = false;
                self.chat_tools.playback_run += 1;
                self.chat_tools.voice.stop_playback();
                return;
            }
            let (position, duration) = (playback.position_ms, playback.duration_ms);
            if self.has_clip(&tab_id, &id) {
                let from = if position >= duration { 0 } else { position };
                self.play_clip(from);
                return;
            }
        }
        self.stop_voice();
        if let Some(srv) = self.chat_tab_mut(&tab_id) {
            srv.voice_playback = Some(VoicePlayback {
                attachment_id: id.clone(),
                loading: true,
                ..Default::default()
            });
        }
        if self.has_clip(&tab_id, &id) {
            self.play_clip(0);
            return;
        }
        let Some(fetch) = self.attachment_fetch(&tab_id, &id) else {
            self.clip_loaded(
                &tab_id,
                &id,
                Err("This file is no longer in view.".to_owned()),
            );
            return;
        };
        let (app, report) = (Arc::clone(&self.app), self.reporter());
        self.spawn_task(async move {
            let result = fetch.run(&app, "voice", &|_| {}).await;
            report
                .send(ChatOutcome::ClipLoaded { tab_id, id, result })
                .await;
        });
    }

    fn has_clip(&self, tab_id: &str, id: &str) -> bool {
        self.chat_tools
            .clip
            .as_ref()
            .is_some_and(|(tab, clip, _)| tab == tab_id && clip == id)
    }

    fn clip_loaded(&mut self, tab_id: &str, id: &str, result: Result<Arc<[u8]>, String>) {
        let playback = self
            .chat_tab_mut(tab_id)
            .and_then(|s| s.voice_playback.as_mut())
            .filter(|p| p.attachment_id == id && p.loading);
        let Some(playback) = playback else {
            return;
        };
        match result {
            Ok(bytes) => {
                self.chat_tools.clip = Some((tab_id.to_owned(), id.to_owned(), bytes));
                self.play_clip(0);
            }
            Err(error) => {
                playback.loading = false;
                playback.error = Some(friendly_file_error(&error));
            }
        }
    }

    fn play_clip(&mut self, from_ms: u64) {
        let Some((tab_id, _, bytes)) = self.chat_tools.clip.clone() else {
            return;
        };
        self.chat_tools.playback_run += 1;
        let run = self.chat_tools.playback_run;
        let output = PlaybackSettings::from_settings(&self.app.get_settings());
        let report = self.reporter();
        let tab = tab_id.clone();
        let result = self.chat_tools.voice.play(
            bytes,
            from_ms,
            &output.device_id,
            output.volume,
            move |event| {
                report.audio(event, |event| ChatOutcome::Playback {
                    run,
                    tab_id: tab.clone(),
                    event,
                });
            },
        );
        if let Some(playback) = self
            .chat_tab_mut(&tab_id)
            .and_then(|s| s.voice_playback.as_mut())
        {
            playback.loading = false;
            playback.playing = result.is_ok();
            playback.position_ms = from_ms;
            playback.error = result.err();
        }
    }

    fn seek_voice(&mut self, share: f32) {
        let Some(playback) = self
            .ui_state
            .active_server_mut()
            .and_then(|s| s.voice_playback.as_mut())
        else {
            return;
        };
        let to = (playback.duration_ms as f64 * f64::from(share)) as u64;
        playback.position_ms = to;
        if playback.playing {
            self.play_clip(to);
        }
    }

    fn playback_event(&mut self, run: u64, tab_id: &str, event: VoiceNoteEvent) {
        if run != self.chat_tools.playback_run {
            return;
        }
        if !matches!(event, VoiceNoteEvent::Position { .. }) {
            // The run is over; a position still in the queue must not move it again.
            self.chat_tools.playback_run += 1;
        }
        let playback = self
            .chat_tab_mut(tab_id)
            .and_then(|s| s.voice_playback.as_mut());
        let Some(playback) = playback else {
            self.stop_voice();
            return;
        };
        match event {
            VoiceNoteEvent::Position {
                position_ms,
                duration_ms,
            } => {
                playback.position_ms = position_ms;
                playback.duration_ms = duration_ms;
            }
            VoiceNoteEvent::Finished => {
                playback.playing = false;
                playback.position_ms = 0;
            }
            VoiceNoteEvent::PlaybackFailed(error) => {
                playback.playing = false;
                playback.error = Some(error);
            }
            _ => {}
        }
    }

    /// Forgets everything that belongs to a closed tab.
    pub(super) fn close_chat_tools(&mut self, tab_id: &str) {
        let tools = &mut self.chat_tools;
        tools.jobs.retain(|_, job| {
            if job.tab_id == tab_id {
                job.canceled.store(true, Ordering::Relaxed);
            }
            job.tab_id != tab_id
        });
        tools.logical_ids.retain(|(tab, _), _| tab != tab_id);
        tools.info_loaded.remove(tab_id);
        tools.emoji_loaded.remove(tab_id);
        if tools.clip.as_ref().is_some_and(|(tab, ..)| tab == tab_id) {
            tools.clip = None;
            tools.playback_run += 1;
            tools.voice.stop_playback();
        }
        if tools.opened.as_ref().is_some_and(|(tab, ..)| tab == tab_id) {
            tools.opened = None;
        }
    }

    /// Progress of a file on its way to a conversation.
    pub(super) fn upload_progress(&mut self, tab_id: &str, id: &str, share: Option<f32>) {
        if let Some(srv) = self.chat_tab_mut(tab_id)
            && let Some(upload) = srv.uploads.iter_mut().find(|u| u.id == id)
        {
            upload.progress = share;
        }
    }
}

/// Text shown for a message that carries files, such as in the list of
/// conversations; the file references hold keys and must not be shown.
pub(super) fn message_preview(text: &str) -> String {
    let (clean, files) = super::files::extract_file_attachments(text);
    let names = files.into_iter().map(|f| {
        if f.is_voice_note {
            "Voice message".to_owned()
        } else {
            f.file_name
        }
    });
    let clean = (!clean.is_empty()).then_some(clean);
    clean.into_iter().chain(names).collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_photo_is_sent_without_its_place() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/data/photo-with-place.jpg");
        let place = |bytes: &[u8]| bytes.windows(13).any(|w| w == b"PLACE-IN-EXIF");
        let source = AttachmentSource::Path(path);
        assert!(place(&read_source(source.clone(), true).unwrap()));
        assert!(!place(&read_source(source, false).unwrap()));
    }

    #[test]
    fn waveforms_survive_the_reference() {
        let text = encode_peaks(&[0.0, 0.5, 1.0, 2.0]);
        assert_eq!(text, "Ag__");
        assert_eq!(decode_peaks(&text), [12, 51, 100, 100]);
    }

    impl ClientUiBridge {
        /// A finished recording in the visible conversation, without a microphone.
        pub(in crate::bridge) fn set_recording(&mut self, ogg: &[u8]) {
            self.chat_tools.recording_place = self.visible_target();
            self.chat_tools.recording = Some(Recording {
                ogg: Arc::from(ogg),
                duration_ms: 1500,
                peaks: vec![1.0],
            });
            self.ui_state.active_server_mut().unwrap().composer_panel =
                ComposerPanel::Voice(VoiceRecorder {
                    phase: RecorderPhase::Ready,
                    ..Default::default()
                });
        }
    }

    fn bridge_with_recording() -> ClientUiBridge {
        let host = Arc::new(crate::host::HeadlessWindowHost::default());
        let mut bridge = ClientUiBridge::new(crate::bridge::BridgeConfig::with_host(host));
        bridge.ui_state.servers = ["a", "b"]
            .map(|id| ServerTabState {
                tab_id: id.to_owned(),
                active_channel_id: 1,
                composer_panel: ComposerPanel::Voice(VoiceRecorder {
                    phase: RecorderPhase::Ready,
                    ..Default::default()
                }),
                ..Default::default()
            })
            .into();
        bridge.ui_state.active_server_idx = 0;
        let conversation = ConversationKey::Channel(1);
        bridge.chat_tools.recording_place = Some(("a".to_owned(), conversation));
        bridge.set_recording(b"OggS");
        bridge
    }

    #[tokio::test]
    async fn a_voice_message_only_goes_where_it_was_recorded() {
        let mut bridge = bridge_with_recording();
        bridge.action_chat_tool(ChatToolAction::SendRecording);
        let sent = &bridge.ui_state.servers[0].uploads;
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].conversation, ConversationKey::Channel(1));

        // Another server, with its own recorder open.
        let mut bridge = bridge_with_recording();
        bridge.ui_state.active_server_idx = 1;
        bridge.action_chat_tool(ChatToolAction::SendRecording);
        assert!(bridge.ui_state.servers.iter().all(|s| s.uploads.is_empty()));

        // Another channel of the same server.
        let mut bridge = bridge_with_recording();
        bridge.ui_state.servers[0].active_channel_id = 2;
        bridge.action_chat_tool(ChatToolAction::SendRecording);
        assert!(bridge.ui_state.servers[0].uploads.is_empty());
    }

    #[tokio::test]
    async fn leaving_the_conversation_ends_the_recording() {
        type Leave = fn(&mut ClientUiBridge);
        let ways: [Leave; 4] = [
            |b| b.ui_state.active_server_idx = 1,
            |b| b.ui_state.servers[0].active_channel_id = 2,
            |b| b.ui_state.servers[0].composer_panel = ComposerPanel::None,
            |b| drop(b.ui_state.servers.remove(0)),
        ];
        for leave in ways {
            let mut bridge = bridge_with_recording();
            bridge.drain_events();
            assert!(bridge.chat_tools.recording.is_some());
            let run = bridge.chat_tools.recording_run;
            leave(&mut bridge);
            bridge.drain_events();
            assert!(bridge.chat_tools.recording.is_none());
            // Late events of the ended recording change nothing.
            assert_ne!(bridge.chat_tools.recording_run, run);
            // Back at the first server, nothing is left to send.
            bridge.ui_state.active_server_idx = 0;
            bridge.action_chat_tool(ChatToolAction::SendRecording);
            assert!(bridge.ui_state.servers.iter().all(|s| s.uploads.is_empty()));
        }
    }

    #[tokio::test]
    async fn the_end_of_a_recording_arrives_through_a_full_queue() {
        let mut bridge = bridge_with_recording();
        bridge.chat_tools.recording = None;
        let report = bridge.reporter();
        let run = bridge.chat_tools.recording_run;
        let level = VoiceNoteEvent::Level {
            elapsed_ms: 1,
            db: -9.0,
        };
        for _ in 0..=super::super::BRIDGE_EVENT_CHANNEL_CAPACITY {
            report.audio(level.clone(), |event| ChatOutcome::Recording { run, event });
        }
        let end = VoiceNoteEvent::RecordingFailed("unplugged".to_owned());
        report.audio(end, |event| ChatOutcome::Recording { run, event });
        bridge.drain_events();
        let recorder = bridge.recorder().unwrap();
        assert_eq!(recorder.phase, RecorderPhase::Idle);
        assert!(recorder.error.as_ref().unwrap().contains("unplugged"));
    }

    #[tokio::test]
    async fn progress_after_the_end_changes_nothing() {
        let mut bridge = bridge_with_recording();
        let run = bridge.chat_tools.playback_run;
        let playback = |event| ChatOutcome::Playback {
            run,
            tab_id: "a".to_owned(),
            event,
        };
        bridge.ui_state.servers[0].voice_playback = Some(VoicePlayback {
            playing: true,
            position_ms: 800,
            ..Default::default()
        });
        while bridge.drain_events() > 0 {}
        bridge.reporter().audio(VoiceNoteEvent::Finished, playback);
        assert_eq!(bridge.drain_events(), 1, "the window must repaint");
        bridge.outcome_chat(playback(VoiceNoteEvent::Position {
            position_ms: 900,
            duration_ms: 900,
        }));
        let shown = bridge.ui_state.servers[0].voice_playback.as_ref().unwrap();
        assert_eq!((shown.playing, shown.position_ms), (false, 0));

        let run = bridge.chat_tools.recording_run;
        let elapsed = bridge.recorder().unwrap().elapsed_ms;
        let event = VoiceNoteEvent::Level {
            elapsed_ms: elapsed + 5,
            db: -9.0,
        };
        bridge.outcome_chat(ChatOutcome::Recording { run, event });
        assert_eq!(bridge.recorder().unwrap().elapsed_ms, elapsed);
    }

    #[tokio::test]
    async fn a_late_poll_answer_leaves_a_newer_form_alone() {
        let mut bridge = bridge_with_recording();
        let form = |submission| {
            ComposerPanel::Poll(noxa_ui::PollForm {
                submission,
                question: "newer".to_owned(),
                ..Default::default()
            })
        };
        let created = |submission, result| ChatOutcome::PollCreated {
            tab_id: "a".to_owned(),
            submission,
            result,
        };
        bridge.ui_state.servers[0].composer_panel = form(2);
        bridge.outcome_chat(created(1, Ok(())));
        bridge.outcome_chat(created(1, Err("late".to_owned())));
        assert_eq!(bridge.ui_state.servers[0].composer_panel, form(2));
        bridge.outcome_chat(created(2, Ok(())));
        assert_eq!(
            bridge.ui_state.servers[0].composer_panel,
            ComposerPanel::None
        );
    }

    #[tokio::test]
    async fn a_reply_without_text_goes_with_the_first_file() {
        let mut bridge = bridge_with_recording();
        let reply = ReplyPreview {
            message_id: 7,
            author_name: "Bob".to_owned(),
            excerpt: "hi".to_owned(),
        };
        let mut send = |text: &str| {
            let srv = &mut bridge.ui_state.servers[0];
            srv.last_submitted_draft = Some((text.to_owned(), Some(reply.clone())));
            srv.outgoing_attachments = ["a.txt", "b.txt"]
                .map(|name| PendingAttachment {
                    id: 1,
                    name: name.to_owned(),
                    size_bytes: 1,
                    source: AttachmentSource::Bytes(Arc::from(&b"x"[..])),
                })
                .into();
            bridge.chat_tools.jobs.clear();
            let scope = noxa_ui::ComposerScope::Channel;
            bridge.send_files_first(1, None, scope, text.to_owned(), Some(7));
            let mut jobs: Vec<_> = bridge.chat_tools.jobs.values().cloned().collect();
            jobs.sort_by(|a, b| a.name.cmp(&b.name));
            jobs
        };
        let mut jobs = send("");
        assert_eq!(token_message(&jobs[0], "T"), ("T".to_owned(), 7));
        assert_eq!(token_message(&jobs[1], "T"), ("T".to_owned(), 0));
        jobs[0].target = Target::Peer("bob".to_owned());
        assert_eq!(token_message(&jobs[0], "T").0, "> Bob: hi\n\nT");
        // With text the text is the answer.
        assert_eq!(token_message(&send("yes")[0], "T"), ("T".to_owned(), 0));
    }

    #[test]
    fn previews_never_show_file_keys() {
        let text =
            "look [file:abc.vcx#c2VjcmV0#nx1;s=5#plan.pdf] [file:d.vcx#c2VjcmV0#nx1;d=900#v.ogg]";
        assert_eq!(message_preview(text), "look plan.pdf Voice message");
    }

    #[test]
    fn unusable_files_are_named() {
        let dir = std::env::temp_dir().join(format!("noxa-stage-{}", new_client_msg_id()));
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join("a[1]#.txt"), b"hi").unwrap();
        std::fs::write(dir.join("empty.txt"), b"").unwrap();
        let (files, problem) = stage_paths(vec![dir.join("a[1]#.txt"), dir.join("empty.txt")]);
        assert_eq!(files.len(), 1);
        assert_eq!(
            (files[0].name.as_str(), files[0].size_bytes),
            ("a_1__.txt", 2)
        );
        assert_eq!(problem.as_deref(), Some("empty.txt is empty."));
        assert!(
            stage_paths(vec![dir.clone()])
                .1
                .unwrap()
                .ends_with("is a folder.")
        );
        assert!(stage_paths(vec![dir.join("gone")]).1.is_some());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
