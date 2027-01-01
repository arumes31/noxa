//! Unsent message drafts, one per conversation, kept in memory only.
//! A restart into an update takes them along in an encrypted file.

use std::path::PathBuf;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use super::chat::ReplyPreview;
use super::chat_tools::ComposerPanel;
use super::server::{CenterViewMode, ComposerScope, ServerTabState};

/// The conversation of a server tab that the composer currently writes to.
#[derive(Debug, Default, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ConversationKey {
    /// Nothing to write to, such as the direct-message view without a selection.
    #[default]
    Nowhere,
    Channel(i64),
    Server,
    /// Direct message or private group, by conversation ID.
    Direct(String),
}

impl ConversationKey {
    /// The conversation a `UiAction::SendMessage` is addressed to.
    pub fn for_send(channel_id: i64, dm_id: Option<&str>, scope: ComposerScope) -> Self {
        match scope {
            ComposerScope::Server => Self::Server,
            ComposerScope::Channel => Self::Channel(channel_id),
            ComposerScope::Direct => {
                dm_id.map_or(Self::Nowhere, |id| Self::Direct(id.trim().to_owned()))
            }
        }
    }
}

/// Where the bytes of a staged file come from.
#[derive(Clone, PartialEq, Eq)]
pub enum AttachmentSource {
    Path(PathBuf),
    /// Pasted images.
    Bytes(Arc<[u8]>),
}

impl std::fmt::Debug for AttachmentSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Path(_) => "Path(..)",
            Self::Bytes(_) => "Bytes(..)",
        })
    }
}

/// A file staged in the composer, sent together with the message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingAttachment {
    pub id: u64,
    pub name: String,
    pub size_bytes: u64,
    pub source: AttachmentSource,
}

/// A message that could not be sent while the composer already held newer text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FailedSend {
    pub text: String,
    pub reply_to: Option<ReplyPreview>,
    pub error: String,
}

/// Everything the composer holds for one conversation.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct ComposerDraft {
    pub text: String,
    pub reply_to: Option<ReplyPreview>,
    pub attachments: Vec<PendingAttachment>,
    pub send_error: Option<String>,
    pub failed_sends: Vec<FailedSend>,
    pub editing: Option<(u64, String)>,
    /// `sent_recall`: without it the text before the arrow keys would be lost.
    pub recall: Option<(usize, String)>,
}

impl ServerTabState {
    /// The conversation a message sent from the visible composer goes to.
    pub fn visible_conversation(&self) -> ConversationKey {
        let direct = || {
            self.active_dm_id
                .clone()
                .map_or(ConversationKey::Nowhere, ConversationKey::Direct)
        };
        match (self.center_mode, self.composer_scope) {
            (CenterViewMode::DirectMessages, _) => direct(),
            (_, ComposerScope::Channel) => ConversationKey::Channel(self.active_channel_id),
            (_, ComposerScope::Server) => ConversationKey::Server,
            (_, ComposerScope::Direct) => direct(),
        }
    }

    /// Swaps the composer content when the visible conversation changed, so a
    /// draft never follows the user into another conversation. Every path that
    /// switches conversations ends here: the composer calls this before it draws.
    pub fn sync_composer(&mut self) {
        let key = self.visible_conversation();
        if self.composer_key.as_ref() == Some(&key) {
            return;
        }
        self.composer_focus = true;
        // Without an earlier key nothing was typed for another conversation yet.
        let Some(old) = self.composer_key.replace(key.clone()) else {
            return;
        };
        let draft = ComposerDraft {
            text: std::mem::take(&mut self.composer_text),
            reply_to: self.reply_to.take(),
            attachments: std::mem::take(&mut self.pending_attachments),
            send_error: self.send_error.take(),
            failed_sends: std::mem::take(&mut self.failed_sends),
            editing: self
                .editing_msg_id
                .take()
                .map(|id| (id, std::mem::take(&mut self.editing_msg_text))),
            recall: self.sent_recall.take(),
        };
        self.last_submitted_draft = None;
        self.active_thread_msg_id = None;
        self.composer_insert = None;
        self.composer_panel = ComposerPanel::None;
        if draft != ComposerDraft::default() {
            self.drafts.insert(old, draft);
        }
        let next = self.drafts.remove(&key).unwrap_or_default();
        self.composer_text = next.text;
        self.reply_to = next.reply_to;
        self.pending_attachments = next.attachments;
        self.send_error = next.send_error;
        self.failed_sends = next.failed_sends;
        self.sent_recall = next.recall;
        if let Some((id, text)) = next.editing {
            self.editing_msg_id = Some(id);
            self.editing_msg_text = text;
        }
    }

    /// Keeps a sent text for the arrow keys, per conversation and in memory only.
    pub fn remember_sent(&mut self, text: &str) {
        let text = text.trim();
        self.sent_recall = None;
        let key = self.visible_conversation();
        let sent = self.sent_history.entry(key).or_default();
        if text.is_empty() || sent.last().is_some_and(|last| last == text) {
            return;
        }
        sent.push(text.to_owned());
        if sent.len() > 100 {
            sent.remove(0);
        }
    }

    /// Shows the previous (`older`) or next text sent here; the unsent text
    /// comes back after the newest one. Returns whether the text changed.
    pub fn recall_sent(&mut self, older: bool) -> bool {
        let key = self.visible_conversation();
        let Some(sent) = self.sent_history.get(&key) else {
            return false;
        };
        let (pos, unsent) = self
            .sent_recall
            .take()
            .unwrap_or_else(|| (sent.len(), self.composer_text.clone()));
        let next = if older {
            pos.checked_sub(1)
        } else {
            Some(pos + 1)
        };
        let Some(next) = next.filter(|n| *n <= sent.len()) else {
            if pos < sent.len() {
                self.sent_recall = Some((pos, unsent));
            }
            return false;
        };
        if let Some(text) = sent.get(next) {
            self.composer_text.clone_from(text);
            self.sent_recall = Some((next, unsent));
        } else {
            self.composer_text = unsent;
        }
        true
    }

    /// Runs `f` on the draft of `key`, whether that conversation is visible or not.
    pub fn with_draft<R>(
        &mut self,
        key: &ConversationKey,
        f: impl FnOnce(&mut ComposerDraft) -> R,
    ) -> R {
        self.sync_composer();
        if self.composer_key.as_ref() != Some(key) {
            let result = f(self.drafts.entry(key.clone()).or_default());
            if self.drafts.get(key) == Some(&ComposerDraft::default()) {
                self.drafts.remove(key);
            }
            return result;
        }
        let mut draft = ComposerDraft {
            text: std::mem::take(&mut self.composer_text),
            reply_to: self.reply_to.take(),
            attachments: std::mem::take(&mut self.pending_attachments),
            send_error: self.send_error.take(),
            failed_sends: std::mem::take(&mut self.failed_sends),
            editing: None,
            recall: None,
        };
        let result = f(&mut draft);
        self.composer_text = draft.text;
        self.reply_to = draft.reply_to;
        self.pending_attachments = draft.attachments;
        self.send_error = draft.send_error;
        self.failed_sends = draft.failed_sends;
        result
    }

    /// Returns a message that could not be sent to the conversation it was written
    /// in. Newer text there is kept; the failed message is then listed beside it.
    pub fn restore_failed_send(
        &mut self,
        key: &ConversationKey,
        text: String,
        reply_to: Option<ReplyPreview>,
        error: String,
    ) {
        self.with_draft(key, |draft| {
            if text.is_empty() || draft.text == text {
                draft.send_error = Some(error);
            } else if draft.text.trim().is_empty() {
                draft.text = text;
                draft.reply_to = draft.reply_to.take().or(reply_to);
                draft.send_error = Some(error);
            } else {
                draft.failed_sends.push(FailedSend {
                    text,
                    reply_to,
                    error,
                });
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reply(id: u64) -> ReplyPreview {
        ReplyPreview {
            message_id: id,
            ..Default::default()
        }
    }

    fn tab() -> ServerTabState {
        let mut srv = ServerTabState {
            active_channel_id: 1,
            active_dm_id: Some("alice".to_owned()),
            center_mode: CenterViewMode::DirectMessages,
            ..Default::default()
        };
        srv.sync_composer();
        srv.composer_text = "secret".to_owned();
        srv.reply_to = Some(reply(7));
        srv.pending_attachments.push(PendingAttachment {
            id: 1,
            name: "a.txt".to_owned(),
            size_bytes: 3,
            source: AttachmentSource::Bytes(Arc::from(&b"abc"[..])),
        });
        srv
    }

    fn assert_empty(srv: &ServerTabState) {
        assert_eq!(srv.composer_text, "");
        assert_eq!(srv.reply_to, None);
        assert!(srv.pending_attachments.is_empty());
    }

    #[test]
    fn dm_draft_never_reaches_another_conversation() {
        type Switch = fn(&mut ServerTabState);
        let switches: [(&str, Switch); 7] = [
            ("channel view", |s| {
                s.center_mode = CenterViewMode::ChannelChat
            }),
            ("files", |s| s.center_mode = CenterViewMode::ChannelFiles),
            ("stage", |s| s.center_mode = CenterViewMode::Stage),
            ("server scope", |s| {
                s.center_mode = CenterViewMode::ChannelChat;
                s.composer_scope = ComposerScope::Server;
            }),
            ("other peer", |s| s.active_dm_id = Some("bob".to_owned())),
            ("group", |s| s.active_dm_id = Some("group-1".to_owned())),
            ("no conversation", |s| s.active_dm_id = None),
        ];
        for (name, switch) in switches {
            let mut srv = tab();
            switch(&mut srv);
            srv.sync_composer();
            assert_empty(&srv);
            srv.composer_text = "public".to_owned();
            srv.center_mode = CenterViewMode::DirectMessages;
            srv.composer_scope = ComposerScope::Direct;
            srv.active_dm_id = Some("alice".to_owned());
            srv.sync_composer();
            assert_eq!(srv.composer_text, "secret", "{name}");
            assert_eq!(srv.reply_to, Some(reply(7)), "{name}");
            assert_eq!(srv.pending_attachments.len(), 1, "{name}");
        }
    }

    #[test]
    fn unsent_text_survives_a_switch_during_recall() {
        let mut srv = tab();
        srv.remember_sent("sent before");
        srv.composer_text = "unsent".to_owned();
        assert!(srv.recall_sent(true));
        srv.active_dm_id = Some("bob".to_owned());
        srv.sync_composer();
        assert_eq!(srv.sent_recall, None);
        srv.active_dm_id = Some("alice".to_owned());
        srv.sync_composer();
        assert_eq!(srv.composer_text, "sent before");
        assert!(srv.recall_sent(false));
        assert_eq!(srv.composer_text, "unsent");
    }

    #[test]
    fn deleted_channel_draft_does_not_move_to_the_next_channel() {
        let mut srv = tab();
        srv.center_mode = CenterViewMode::ChannelChat;
        srv.sync_composer();
        srv.composer_text = "for channel 1".to_owned();
        srv.active_channel_id = 2;
        srv.sync_composer();
        assert_empty(&srv);
    }

    #[test]
    fn failed_text_returns_to_its_own_conversation() {
        let mut srv = tab();
        let dm = ConversationKey::Direct("alice".to_owned());
        srv.composer_text.clear();
        srv.reply_to = None;
        srv.center_mode = CenterViewMode::ChannelChat;
        srv.restore_failed_send(&dm, "lost".to_owned(), Some(reply(9)), "offline".to_owned());
        assert_empty(&srv);
        assert_eq!(srv.send_error, None);
        srv.center_mode = CenterViewMode::DirectMessages;
        srv.sync_composer();
        assert_eq!(srv.composer_text, "lost");
        assert_eq!(srv.reply_to, Some(reply(9)));
        assert_eq!(srv.send_error.as_deref(), Some("offline"));

        // Newer text stays, and the failed message is not lost either.
        srv.composer_text = "newer".to_owned();
        srv.restore_failed_send(&dm, "second".to_owned(), None, "offline".to_owned());
        assert_eq!(srv.composer_text, "newer");
        assert_eq!(srv.failed_sends[0].text, "second");
    }

    #[test]
    fn drafts_are_never_serialized() {
        let mut srv = tab();
        srv.composer_text = "topsecret".to_owned();
        srv.active_dm_id = Some("bob".to_owned());
        srv.sync_composer();
        srv.composer_text = "alsosecret".to_owned();
        let json = serde_json::to_string(&srv).unwrap();
        assert!(!json.contains("secret"), "{json}");
    }
}
