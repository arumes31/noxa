//! Messages that wait: queued while the server is away, or held for the undo
//! time. The client core keeps and sends them; this shows them and asks it.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use noxa_client::app::App;
use noxa_client::app::chat_tools::{ChatOutboxEntry, ChatOutboxRequest, OutboxNotice};
use noxa_ui::{
    ComposerScope, ConfirmDialogState, ConversationKey, DialogState, OutboxItem, OutboxState,
    ReplyPreview, ServerTabState, ToastTone,
};
use tokio::sync::Notify;
use tokio::task::JoinSet;

use super::chat_tools::{ChatOutcome, Reporter};
use super::{ChatScope, ClientUiBridge, PendingConfirmAction, SentText};

/// How a text leaves.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Delivery {
    Now,
    /// After the undo time of the settings, if there is one.
    AfterUndoTime,
    /// The user chose to queue it while the server is away.
    WhenOnline,
}

#[derive(Default)]
pub(super) struct Outbox {
    running: bool,
    pub(super) previous_stage: Option<tokio::sync::oneshot::Receiver<()>>,
    /// Sends without waiting for the next round.
    wake: Arc<Notify>,
}

impl Outbox {
    pub(super) fn wake(&self) -> Arc<Notify> {
        Arc::clone(&self.wake)
    }
}

/// The answer of the core to one request of the user.
pub struct Answer {
    tab_id: String,
    /// The message to take out.
    cancel: Option<String>,
    /// Back into the composer with it.
    edit: Option<OutboxItem>,
    result: Result<Vec<ChatOutboxEntry>, String>,
}

/// What the outbox of the open tab was last shown with.
#[derive(Default)]
struct Shown {
    /// Skip repeated empty updates only while the same tab stays open.
    empty_tab: Option<String>,
    scan_failed: bool,
    /// Its file, and what waits under earlier certificates of the server.
    left: Option<(PathBuf, Vec<ChatOutboxEntry>)>,
}

/// Sends what is due once a second, each server on its own, and shows the
/// outbox of the open one.
async fn run(app: Arc<App>, wake: Arc<Notify>, report: Reporter) {
    let mut shown = Shown::default();
    let mut sending = JoinSet::new();
    let mut busy = HashSet::new();
    // Servers whose outbox could not be written; told once.
    let mut not_saved = HashSet::new();
    let (mut round, mut asked) = (true, false);
    loop {
        if round {
            for tab in app.list_tabs() {
                if let Some(cm) = app.tab_cm_by_id(&tab.id)
                    && busy.insert(tab.id.clone())
                {
                    let app = Arc::clone(&app);
                    sending.spawn(async move { (tab.id, app.pump_chat_outbox_for_cm(&cm).await) });
                }
            }
        }
        show(&app, &report, &mut shown, asked).await;
        (round, asked) = tokio::select! {
            () = wake.notified() => (true, true),
            () = tokio::time::sleep(Duration::from_secs(1)) => (true, false),
            Some(done) = sending.join_next() => {
                if let Ok((tab_id, notice)) = done {
                    busy.remove(&tab_id);
                    let told = if matches!(notice, Some(OutboxNotice::NotSaved(_))) {
                        !not_saved.insert(tab_id.clone())
                    } else {
                        not_saved.remove(&tab_id);
                        false
                    };
                    if let Some(notice) = notice.filter(|_| !told) {
                        report.send(ChatOutcome::OutboxNotice { tab_id, notice }).await;
                    }
                } else {
                    busy.clear();
                }
                (false, false)
            }
        };
    }
}

/// `asked`: the user changed the outbox since.
async fn show(app: &App, report: &Reporter, shown: &mut Shown, asked: bool) {
    let Some(tab) = app.list_tabs().into_iter().find(|tab| tab.active) else {
        return;
    };
    // Without a login there is no outbox of this account and server.
    let bound = app
        .tab_cm_by_id(&tab.id)
        .and_then(|cm| app.outbox_store(&cm).ok().map(|store| (cm, store.path)));
    let listed = if let Some((cm, path)) = bound {
        if shown.left.as_ref().is_some_and(|(of, _)| *of != path) {
            shown.left = None;
        }
        if asked || shown.left.is_none() || shown.scan_failed {
            match app.chat_outbox_left_behind(&cm) {
                Ok(left) => {
                    shown.left = Some((path, left));
                    shown.scan_failed = false;
                }
                Err(error) => {
                    if !shown.scan_failed {
                        report
                            .send(ChatOutcome::OutboxNotice {
                                tab_id: tab.id.clone(),
                                notice: OutboxNotice::NotSaved(error),
                            })
                            .await;
                    }
                    shown.scan_failed = true;
                }
            }
        }
        let request = ChatOutboxRequest {
            action: "list".to_owned(),
            ..Default::default()
        };
        let listed = app.chat_outbox_for_tab(&tab.id, request).await;
        listed.map(|result| result.entries)
    } else {
        shown.left = None;
        Ok(Vec::new())
    };
    let left = shown
        .left
        .as_ref()
        .map_or(Vec::new(), |(_, left)| left.clone());
    let empty = left.is_empty() && listed.as_ref().is_ok_and(Vec::is_empty);
    if empty && !asked && shown.empty_tab.as_ref() == Some(&tab.id) {
        return;
    }
    shown.empty_tab = empty.then(|| tab.id.clone());
    let (tab_id, left) = (tab.id, Some(left));
    report
        .send(ChatOutcome::Outbox {
            tab_id,
            listed,
            left,
        })
        .await;
}

impl ClientUiBridge {
    pub(super) fn start_outbox(&mut self) {
        if !self.outbox.running {
            let (app, wake) = (Arc::clone(&self.app), self.outbox.wake());
            self.outbox.running = self.spawn_task(run(app, wake, self.reporter()));
        }
    }

    /// Queues the text of the composer.
    pub(super) fn queue_when_online(&mut self) {
        let Some(srv) = self.ui_state.active_server_mut() else {
            return;
        };
        srv.sync_composer();
        if srv.composer_text.trim().is_empty() || !srv.pending_attachments.is_empty() {
            return;
        }
        let (channel_id, dm_id, scope) = match srv.visible_conversation() {
            ConversationKey::Channel(id) => (id, None, ComposerScope::Channel),
            ConversationKey::Server => (0, None, ComposerScope::Server),
            ConversationKey::Direct(id) => (0, Some(id), ComposerScope::Direct),
            ConversationKey::Nowhere => return,
        };
        let text = std::mem::take(&mut srv.composer_text);
        let reply = srv.reply_to.take();
        let reply_to_id = reply.as_ref().map(|r| r.message_id);
        srv.send_error = None;
        srv.last_submitted_draft = Some((text.clone(), reply));
        let tab_id = srv.tab_id.clone();
        let how = Delivery::WhenOnline;
        self.send_message_for_tab(tab_id, channel_id, dm_id, scope, text, reply_to_id, how);
    }

    pub(super) fn send_outbox(&mut self, id: String) {
        let request = ChatOutboxRequest {
            action: "send".to_owned(),
            id,
            ..Default::default()
        };
        self.ask_outbox(None, request, None);
    }

    pub(super) fn reset_outbox(&mut self) {
        let request = ChatOutboxRequest {
            action: "reset".to_owned(),
            ..Default::default()
        };
        self.ask_outbox(None, request, None);
    }

    /// Takes a message out. `anyway`: the user knows that it may still arrive.
    pub(super) fn cancel_outbox(&mut self, tab_id: String, id: String, edit: bool, anyway: bool) {
        let item = self.chat_tab_mut(&tab_id).and_then(|srv| {
            let mut items = srv.outbox.iter();
            items.find(|item| edit && item.id == id).cloned()
        });
        if edit && item.is_none() {
            return;
        }
        let request = ChatOutboxRequest {
            action: "cancel".to_owned(),
            id,
            acknowledge_undelivered: anyway,
            ..Default::default()
        };
        self.ask_outbox(Some(tab_id), request, item);
    }

    fn ask_outbox(
        &mut self,
        tab_id: Option<String>,
        request: ChatOutboxRequest,
        edit: Option<OutboxItem>,
    ) {
        let active = || self.ui_state.active_server().map(|s| s.tab_id.clone());
        let Some(tab_id) = tab_id.or_else(active) else {
            return;
        };
        let (app, report, wake) = (Arc::clone(&self.app), self.reporter(), self.outbox.wake());
        let cancel = (request.action == "cancel").then(|| request.id.clone());
        self.spawn_task(async move {
            let result = app.chat_outbox_for_tab(&tab_id, request).await;
            wake.notify_one();
            let answer = Answer {
                tab_id,
                cancel,
                edit,
                result: result.map(|result| result.entries),
            };
            let answer = ChatOutcome::OutboxAnswer(Box::new(answer));
            report.send(answer).await;
        });
    }

    pub(super) fn outcome_outbox_answer(&mut self, answer: Answer) {
        let Answer {
            tab_id,
            cancel,
            edit,
            result,
        } = answer;
        match (result, cancel) {
            (Ok(entries), _) => {
                self.outcome_outbox(&tab_id, Ok(entries), None);
                if let Some(item) = edit {
                    self.back_to_composer(&tab_id, item);
                }
            }
            (Err(error), Some(id))
                if error.contains("may still be delivered")
                    || error.contains("may still arrive") =>
            {
                self.ui_state.dialog = DialogState::Confirm(ConfirmDialogState {
                    id: id.clone(),
                    title: "Remove this message?".to_owned(),
                    body: "This secure message may already be on its way and may still be \
                           delivered. Remove it from the outbox anyway? It will not be sent again."
                        .to_owned(),
                    confirm_label: "Remove anyway".to_owned(),
                    danger: true,
                    ..Default::default()
                });
                let action = PendingConfirmAction::RemoveUndelivered {
                    edit: edit.is_some(),
                    tab_id,
                    id: id.clone(),
                };
                self.pending_confirm = Some((id, action));
            }
            (Err(error), _) => self.push_toast("Outbox", &error, ToastTone::Warn),
        }
    }

    /// Puts a text that was taken out of the outbox before what is typed now.
    fn back_to_composer(&mut self, tab_id: &str, item: OutboxItem) {
        let reply = match item.conversation {
            ConversationKey::Channel(id) => Some(id),
            ConversationKey::Server => Some(0),
            _ => None,
        }
        .zip(u64::try_from(item.reply_to_id).ok().filter(|id| *id > 0))
        .map(|(channel, id)| {
            match self.quotable_message(tab_id, ChatScope::Channel(channel), id) {
                Some(m) => ReplyPreview {
                    message_id: m.id,
                    author_name: m.author_name.clone(),
                    excerpt: m.text.chars().take(120).collect(),
                },
                None => ReplyPreview {
                    message_id: id,
                    author_name: "Message".to_owned(),
                    excerpt: format!("Reply to #{id}"),
                },
            }
        });
        // Sent again unchanged it keeps its number, as it may have arrived.
        let seq = self
            .next_send_seq
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let sent = SentText {
            tab_id: tab_id.to_owned(),
            conversation: item.conversation.clone(),
            body: item.text.clone(),
            reply_to_id: item.reply_to_id,
            operation_id: item.id,
            failed: true,
            arrived: false,
        };
        self.sent_texts.insert(seq, sent);
        let Some(srv) = self.chat_tab_mut(tab_id) else {
            return;
        };
        srv.with_draft(&item.conversation, |draft| {
            draft.text = if draft.text.trim().is_empty() {
                item.text
            } else {
                format!("{}\n{}", item.text, draft.text)
            };
            draft.reply_to = draft.reply_to.take().or(reply);
        });
        srv.composer_focus = true;
        if self.ui_state.dialog == DialogState::Outbox {
            self.ui_state.dialog = DialogState::None;
        }
    }

    pub(super) fn outcome_outbox(
        &mut self,
        tab_id: &str,
        listed: Result<Vec<ChatOutboxEntry>, String>,
        left: Option<Vec<ChatOutboxEntry>>,
    ) {
        let Some(srv) = self.chat_tab_mut(tab_id) else {
            return;
        };
        let is_left = |item: &OutboxItem| item.state == OutboxState::OldCertificate;
        let mut known: Vec<_> = srv.outbox.iter().filter(|i| is_left(i)).cloned().collect();
        let mut news = 0;
        if let Some(left) = left {
            if known.is_empty() {
                news = left.len();
            }
            known = left.into_iter().map(|e| item(srv, e)).collect();
        }
        match listed {
            Ok(entries) => {
                let waiting = entries.into_iter().map(|e| item(srv, e));
                known.extend(waiting);
                srv.outbox_error = None;
            }
            Err(error) => srv.outbox_error = Some(error),
        }
        srv.outbox = known;
        if news > 0 {
            let body = format!(
                "{news} waiting from before the certificate of {} changed. They are not sent. \
                 Open the outbox to copy or remove them.",
                srv.label
            );
            self.push_toast("Messages in the outbox", &body, ToastTone::Warn);
        }
    }

    pub(super) fn outcome_outbox_notice(&mut self, tab_id: &str, notice: OutboxNotice) {
        let srv = self.chat_tab_mut(tab_id);
        let server = srv.as_ref().map(|srv| srv.label.clone());
        let (title, reason) = match notice {
            OutboxNotice::GivenUp(all) => {
                let mut reasons: Vec<(String, Vec<String>)> = Vec::new();
                for given_up in all {
                    let place = srv
                        .as_ref()
                        .map(|srv| destination(srv, &given_up.scope, &given_up.target).1)
                        .unwrap_or_default();
                    match reasons.iter_mut().find(|(why, _)| *why == given_up.reason) {
                        Some((_, places)) if places.contains(&place) => {}
                        Some((_, places)) => places.push(place),
                        None => reasons.push((given_up.reason, vec![place])),
                    }
                }
                let lines = reasons
                    .iter()
                    .map(|(why, places)| format!("{}: {why}", places.join(", ")));
                ("Message not sent", lines.collect::<Vec<_>>().join("\n"))
            }
            OutboxNotice::SentNotSaved(reason) => (
                "Message sent",
                format!(
                    "It was sent, but the outbox could not be saved and may still show it. Do not \
                     write it again. ({reason})"
                ),
            ),
            OutboxNotice::Refused(reason) | OutboxNotice::NotSaved(reason) => {
                ("Message not sent", reason)
            }
            OutboxNotice::Unsure(reason) => ("Message not confirmed", reason),
        };
        let body = format!("{}: {reason}", server.unwrap_or_default());
        self.push_toast(title, &body, ToastTone::Error);
    }
}

/// Where a message goes, and the name of that place.
fn destination(srv: &ServerTabState, scope: &str, target: &str) -> (ConversationKey, String) {
    match scope {
        "global" => (ConversationKey::Server, "Server chat".to_owned()),
        "channel" => {
            let id = target.parse().unwrap_or(0);
            let name = srv.channels.iter().find(|c| c.id == id);
            let name = name.map_or_else(|| target.to_owned(), |c| c.name.clone());
            (ConversationKey::Channel(id), format!("#{name}"))
        }
        _ => {
            let chat = srv.dm_conversations.iter().find(|d| d.peer_uid == target);
            let member = srv.members.iter().find(|m| m.unique_id == target);
            let name = chat
                .map(|d| d.title.as_str())
                .or(member.map(|m| m.nickname.as_str()))
                .unwrap_or(target);
            let id = chat.map_or(target, |d| &d.id);
            (ConversationKey::Direct(id.to_owned()), name.to_owned())
        }
    }
}

fn item(srv: &ServerTabState, entry: ChatOutboxEntry) -> OutboxItem {
    let (conversation, destination) = destination(srv, &entry.scope, &entry.target);
    let state = match entry.state.as_str() {
        _ if entry.left_behind => OutboxState::OldCertificate,
        "sending" => OutboxState::Sending,
        "refused" => OutboxState::Refused,
        "queued" | "held" if !entry.waits() => OutboxState::Kept,
        "queued" => OutboxState::Queued,
        "held" => OutboxState::Held,
        _ => OutboxState::Uncertain,
    };
    OutboxItem {
        id: entry.id,
        conversation,
        destination,
        text: entry.text,
        reply_to_id: entry.reply_to_id,
        state,
        error: entry.error,
        due_at: entry.due_at,
    }
}
