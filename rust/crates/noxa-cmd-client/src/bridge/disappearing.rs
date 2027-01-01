//! Disappearing private messages on screen: starts their time when they are
//! seen, and takes them away when it is up.

use std::collections::{BTreeSet, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use noxa_client::app::App;
use noxa_client::e2ee::{DM_DISAPPEAR_SWEEP_INTERVAL, DmExpiredMessage};
use noxa_client::ratchet::ratchet_semantic_key;
use noxa_ui::ChatMessageItem;
use tokio::sync::mpsc;

use super::events::wake_repaint;
use super::helpers::current_unix_ms;
use super::{ChatScope, ClientUiBridge};

pub(super) const GONE: &str = "This message disappeared";

const START_RETRY: Duration = Duration::from_secs(5);

enum Note {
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

    pub(super) fn note_unseen(&mut self, tab_id: &str, peer: &str) {
        self.unseen.insert((tab_id.to_owned(), peer.to_owned()));
    }
}

impl ClientUiBridge {
    pub(super) fn poll_disappearing(&mut self) {
        while let Ok(note) = self.disappearing.rx.try_recv() {
            match note {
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
