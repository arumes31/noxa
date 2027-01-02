//! Disappearing private messages on screen: starts their time when they are
//! seen, and takes them away when it is up.

use std::collections::{BTreeSet, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use noxa_client::app::App;
use noxa_client::e2ee::{DM_DISAPPEAR_SWEEP_INTERVAL, DmDisappearState, DmExpiredMessage};
use noxa_client::ratchet::ratchet_semantic_key;
use noxa_ui::{CenterViewMode, ChatMessageItem, ToastTone};
use tokio::sync::mpsc;

use super::events::wake_repaint;
use super::helpers::current_unix_ms;
use super::{ChatScope, ClientUiBridge};

pub(super) const GONE: &str = "This message disappeared";

const START_RETRY: Duration = Duration::from_secs(5);

enum Note {
    TimerRead(Option<u64>),
    TimerSent(Result<(), String>),
    Expired {
        peer: String,
        messages: Vec<DmExpiredMessage>,
    },
    NotStarted {
        tab_id: String,
        peer: String,
    },
}

pub(super) struct Disappearing {
    /// What disappeared, by [`ratchet_semantic_key`]. Something that was still
    /// on its way to the screen must not show it again.
    gone: HashSet<String>,
    timer_chat: Option<(String, String)>,
    reading_timer: bool,
    pub(super) sending_timer: Option<(String, String)>,
    /// Chats with received messages whose time starts when they are seen.
    unseen: HashSet<(String, String)>,
    retry_at: Option<Instant>,
    tx: mpsc::UnboundedSender<Note>,
    rx: mpsc::UnboundedReceiver<Note>,
}

fn unix_now() -> i64 {
    current_unix_ms() / 1000
}

impl Disappearing {
    /// Looks for messages that are due, now and every few seconds, until the
    /// window is closed (`runDisappearingSweeper`).
    pub(super) fn start(app: &Arc<App>, repaint: Arc<Mutex<Option<egui::Context>>>) -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        let (app, notes) = (Arc::downgrade(app), tx.clone());
        let sweep = move || {
            while !notes.is_closed() {
                let Some(app) = app.upgrade() else { return };
                app.sweep_disappearing(unix_now(), Instant::now(), |peer, messages| {
                    let _ = notes.send(Note::Expired {
                        peer: peer.to_owned(),
                        messages: messages.to_vec(),
                    });
                    wake_repaint(&repaint);
                });
                drop(app);
                std::thread::sleep(DM_DISAPPEAR_SWEEP_INTERVAL);
            }
        };
        let sweeping = std::thread::Builder::new()
            .name("disappearing".to_owned())
            .spawn(sweep);
        if let Err(error) = sweeping {
            tracing::error!(%error, "disappearing messages stay");
        }
        Self {
            gone: HashSet::new(),
            timer_chat: None,
            reading_timer: false,
            sending_timer: None,
            unseen: HashSet::new(),
            retry_at: None,
            tx,
            rx,
        }
    }

    pub(super) fn is_gone(&self, semantic_key: &str) -> bool {
        self.gone.contains(semantic_key)
    }

    pub(super) fn note_gone(&mut self, semantic_key: String) {
        self.gone.insert(semantic_key);
    }

    pub(super) fn refresh_timer(&mut self, peer: &str) {
        if self.timer_chat.as_ref().is_some_and(|(_, id)| id == peer) {
            self.timer_chat = None;
        }
    }

    pub(super) fn note_unseen(&mut self, tab_id: &str, peer: &str) {
        self.unseen.insert((tab_id.to_owned(), peer.to_owned()));
    }
}

impl ClientUiBridge {
    fn timer_chat(&self) -> Option<(String, String)> {
        let srv = self.ui_state.active_server()?;
        let dm = srv.active_dm()?;
        (srv.center_mode == CenterViewMode::DirectMessages && !dm.is_group)
            .then(|| (srv.tab_id.clone(), dm.id.clone()))
    }

    pub(super) fn set_dm_timer(&mut self, peer: String, seconds: i64) {
        let Some((tab, current)) = self.timer_chat() else {
            return;
        };
        if peer != current {
            return;
        }
        if self.disappearing.sending_timer.is_some() {
            self.push_answer_toast(
                "Disappearing messages",
                "A timer change is still pending. Try again in a moment.",
                ToastTone::Warn,
            );
            return;
        }
        let consumer = self
            .app
            .tab_cm_by_id(&tab)
            .and_then(|cm| self.e2ee_hooks.as_ref()?.active_ratchet_consumer(&cm));
        let Some(consumer) = consumer else {
            self.push_answer_toast(
                "Disappearing messages",
                "Wait for a secure connection and try again.",
                ToastTone::Warn,
            );
            return;
        };
        let notes = self.disappearing.tx.clone();
        let pending = (tab, peer.clone());
        let started = self.spawn_task(async move {
            let result = tokio::task::spawn_blocking(move || {
                let notice = if seconds == 0 {
                    "Disappearing messages turned off".to_owned()
                } else {
                    format!("Disappearing messages set to {seconds} seconds")
                };
                DmDisappearState::set_direct_disappearing(
                    &consumer,
                    &peer,
                    seconds,
                    &notice,
                    current_unix_ms() as f64 / 1000.0,
                )
            })
            .await
            .unwrap_or_else(|e| Err(e.to_string()));
            let _ = notes.send(Note::TimerSent(result));
        });
        self.disappearing.sending_timer = started.then_some(pending);
    }

    // Read the saved timer once per open chat. Older notices can replay out of order.
    fn read_dm_timer(&mut self) {
        let current = self.timer_chat();
        if self.disappearing.timer_chat == current {
            return;
        }
        self.disappearing.timer_chat = None;
        if self.disappearing.reading_timer {
            return;
        }
        let Some((tab, peer)) = current else { return };
        let Some(cm) = self.app.tab_cm_by_id(&tab) else {
            return;
        };
        let Some(hooks) = self.e2ee_hooks.clone() else {
            return;
        };
        self.disappearing.timer_chat = Some((tab, peer.clone()));
        let notes = self.disappearing.tx.clone();
        self.disappearing.reading_timer = self.spawn_task(async move {
            let ttl = tokio::task::spawn_blocking(move || {
                let log = hooks.dm_log_store(&cm).ok()?.load(&peer).ok()?;
                u64::try_from(log.disappearing).ok()
            })
            .await
            .unwrap_or_default();
            let _ = notes.send(Note::TimerRead(ttl));
        });
    }

    pub(super) fn poll_disappearing(&mut self) {
        self.read_dm_timer();
        while let Ok(note) = self.disappearing.rx.try_recv() {
            match note {
                Note::TimerRead(ttl) => {
                    self.disappearing.reading_timer = false;
                    if let Some((tab, peer)) = &self.disappearing.timer_chat
                        && let Some(srv) = self.ui_state.active_server_mut()
                        && srv.tab_id == *tab
                        && let Some(dm) = srv.dm_conversations.iter_mut().find(|dm| dm.id == *peer)
                    {
                        dm.disappearing_ttl_secs = ttl;
                    }
                }
                Note::TimerSent(result) => {
                    self.disappearing.sending_timer = None;
                    self.disappearing.timer_chat = None;
                    if result.is_err() {
                        self.push_answer_toast(
                            "Disappearing messages",
                            "Could not confirm the timer change. Check the chat before sending.",
                            ToastTone::Warn,
                        );
                    }
                }
                Note::Expired { peer, messages } => self.show_expired(&peer, &messages),
                Note::NotStarted { tab_id, peer } => {
                    self.disappearing.note_unseen(&tab_id, &peer);
                    self.disappearing.retry_at = Some(Instant::now() + START_RETRY);
                }
            }
        }
        let later = self.disappearing.retry_at;
        if self.disappearing.unseen.is_empty() || later.is_some_and(|at| Instant::now() < at) {
            return;
        }
        let seen = self
            .disappearing
            .unseen
            .iter()
            .find(|(tab_id, peer)| self.is_reading_dm(tab_id, peer))
            .cloned();
        let Some(seen) = seen else { return };
        let (tab_id, peer) = seen.clone();
        let key = (tab_id.clone(), ChatScope::Dm(peer.clone()));
        let shown: BTreeSet<String> = self
            .scoped_messages
            .get(&key)
            .into_iter()
            .flatten()
            .filter_map(|m| {
                let id = self.saved.client_ids.get(&(tab_id.clone(), m.id))?;
                Some(ratchet_semantic_key(&m.author_uid, id))
            })
            .collect();
        let (app, notes) = (Arc::clone(&self.app), self.disappearing.tx.clone());
        if self.spawn_task(async move {
            let _ = tokio::task::spawn_blocking(move || {
                let now = Instant::now();
                let started =
                    app.start_disappearing_for_tab(&tab_id, &peer, &shown, unix_now(), now);
                if let Err(error) = started {
                    tracing::warn!(%error, "the time of disappearing messages did not start");
                    let _ = notes.send(Note::NotStarted { tab_id, peer });
                }
            })
            .await;
        }) {
            self.disappearing.unseen.remove(&seen);
            self.disappearing.retry_at = None;
        } else {
            self.disappearing.retry_at = Some(Instant::now() + START_RETRY);
        }
    }

    fn show_expired(&mut self, peer: &str, messages: &[DmExpiredMessage]) {
        let keys: HashSet<String> = messages
            .iter()
            .filter(|m| !m.client_msg_id.is_empty())
            .map(|m| ratchet_semantic_key(&m.from, &m.client_msg_id))
            .collect();
        let scope = ChatScope::Dm(peer.to_owned());
        for idx in 0..self.ui_state.servers.len() {
            let tab_id = self.ui_state.servers[idx].tab_id.clone();
            let shown = self
                .scoped_messages
                .entry((tab_id.clone(), scope.clone()))
                .or_default();
            let mut ids = HashSet::new();
            let mut files = HashSet::new();
            for m in shown.iter_mut() {
                let known = self.saved.client_ids.get(&(tab_id.clone(), m.id));
                if known.is_some_and(|id| keys.contains(&ratchet_semantic_key(&m.author_uid, id))) {
                    ids.insert(m.id);
                    files.extend(m.attachments.iter().map(|a| a.id.clone()));
                    erase(m);
                }
            }
            if ids.is_empty() {
                continue;
            }
            let last = shown.last().map(super::direct_messages::item_preview);
            let srv = &mut self.ui_state.servers[idx];
            for m in srv.messages.iter_mut().filter(|m| ids.contains(&m.id)) {
                erase(m);
            }
            if let Some(dm) = srv.dm_conversations.iter_mut().find(|d| d.id == peer) {
                dm.last_preview = last.unwrap_or_default();
            }
            if srv.editing_msg_id.is_some_and(|id| ids.contains(&id)) {
                srv.editing_msg_id = None;
                srv.editing_msg_text.clear();
            }
            srv.reply_to.take_if(|r| ids.contains(&r.message_id));
            for draft in srv.drafts.values_mut() {
                draft.editing.take_if(|(id, _)| ids.contains(id));
                draft.reply_to.take_if(|r| ids.contains(&r.message_id));
            }
            srv.pictures.forget(&files);
            srv.attachment_view.take_if(|v| files.contains(&v.id));
            self.chat_tools
                .opened
                .take_if(|(tab, id, _)| *tab == tab_id && files.contains(id));
            for id in ids {
                self.forget_notification(&tab_id, id, true);
            }
            self.clear_direct_toast(&tab_id, peer);
        }
        self.disappearing.gone.extend(keys);
    }
}

/// Leaves only who wrote something, and when.
fn erase(m: &mut ChatMessageItem) {
    *m = ChatMessageItem {
        id: m.id,
        author_uid: std::mem::take(&mut m.author_uid),
        author_name: std::mem::take(&mut m.author_name),
        author_initials: std::mem::take(&mut m.author_initials),
        author_color_hex: std::mem::take(&mut m.author_color_hex),
        timestamp: std::mem::take(&mut m.timestamp),
        sent_at_ms: m.sent_at_ms,
        is_self: m.is_self,
        e2ee_state: m.e2ee_state,
        text: GONE.to_owned(),
        read_only: true,
        unquotable: true,
        ..Default::default()
    };
}
