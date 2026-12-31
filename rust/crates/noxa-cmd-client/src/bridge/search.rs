//! Search for messages (`searchAll` in `chat-ui.js`). The server has only
//! encrypted text, so this client reads the history and looks itself.

use std::sync::Arc;
use std::sync::atomic::Ordering;

use noxa_client::app::{ChatSearchResult, SavedMessageReference};
use noxa_ui::{SearchHit, sanitize_display_text};

use super::chat::current_view_scope;
use super::chat_tools::ChatOutcome;
use super::files::extract_file_attachments;
use super::helpers::{format_unix_ms_timestamp, normalize_unix_ms, shorten_uid};
use super::{ChatScope, ClientUiBridge};

/// Messages one search reads at most (`SEARCH_MAX`).
const SEARCH_MAX: usize = 2000;

/// What a running search found in one conversation.
pub struct SearchPart {
    run: u64,
    /// Channel, or peer of a private conversation.
    from: Result<i64, String>,
    result: Result<ChatSearchResult, String>,
    progress: Progress,
}

#[derive(Debug, Default, Clone, Copy)]
struct Progress {
    read: usize,
    locked: usize,
    failed: usize,
    capped: bool,
    done: bool,
}

impl Progress {
    fn add(&mut self, result: &Result<ChatSearchResult, String>) {
        match result {
            Ok(page) => {
                self.read += page.scanned;
                self.locked += page.undecryptable;
                self.capped |= !page.complete;
            }
            Err(_) => self.failed += 1,
        }
    }

    fn text(self, hits: usize) -> String {
        let mut text = if self.done {
            format!("{hits} found in {} messages", self.read)
        } else {
            format!("Searching… {} messages read", self.read)
        };
        if self.locked > 0 {
            text += &format!(", {} could not be read", self.locked);
        }
        if self.failed > 0 {
            text += &format!(", {} channels did not answer", self.failed);
        }
        if self.done && self.capped {
            text += ". Older messages were not searched.";
        }
        text
    }
}

impl ClientUiBridge {
    fn current_search_owner(&self) -> Option<(String, String, String, Option<ChatScope>)> {
        let srv = self.ui_state.active_server()?;
        let uid = self.self_ids_for_tab(&srv.tab_id, Some(&srv.tab_id)).1;
        Some((
            srv.tab_id.clone(),
            srv.addr.clone(),
            uid,
            current_view_scope(srv),
        ))
    }

    pub(super) fn sync_search_owner(&mut self) {
        if self.search_owner.is_some() && self.search_owner != self.current_search_owner() {
            self.search_run.store(0, Ordering::Relaxed);
            self.search_owner = None;
            self.ui_state.unified_search = Default::default();
        }
    }

    pub(super) fn action_search_messages(&mut self) {
        self.search_owner = self.current_search_owner();
        let run = self.next_tool_id();
        self.search_run.store(run, Ordering::Relaxed);
        let search = &self.ui_state.unified_search;
        let query = search.query.trim().to_owned();
        let filter = search.channel_filter;
        let Some(srv) = self.ui_state.active_server().filter(|_| !query.is_empty()) else {
            return;
        };
        let tab_id = srv.tab_id.clone();
        let scope = current_view_scope(srv);
        let is_group = |id: &String| {
            let mut chats = srv.dm_conversations.iter();
            chats.any(|chat| chat.is_group && chat.id == *id)
        };
        let peer = match (&scope, filter) {
            (Some(ChatScope::Dm(id)), None) if !is_group(id) => Some(id.clone()),
            _ => None,
        };
        let mut channels = Vec::new();
        if let Some(id) = filter {
            channels.push(id);
        } else {
            let shown = match scope {
                Some(ChatScope::Channel(id)) => id,
                _ => 0,
            };
            // The open channel first, then the chat of the whole server.
            for id in [shown, 0]
                .into_iter()
                .chain(srv.channels.iter().map(|c| c.id))
            {
                if !channels.contains(&id) {
                    channels.push(id);
                }
            }
        }
        let search = &mut self.ui_state.unified_search;
        search.searched.clone_from(&query);
        search.hits.clear();
        search.selected_hit = None;
        search.searching = true;
        search.status = Progress::default().text(0);

        let (app, report) = (Arc::clone(&self.app), self.reporter());
        let current = Arc::clone(&self.search_run);
        self.spawn_task(async move {
            let mut progress = Progress::default();
            if let Some(peer) = peer {
                let from = Err(peer.clone());
                let look = move || {
                    let owner = app.dm_history_context_for_tab(&tab_id)?;
                    app.dm_search_for_context(&owner, &peer, &query, SEARCH_MAX)
                };
                let result = tokio::task::spawn_blocking(look).await;
                let result = result.map_err(|e| e.to_string()).flatten();
                let result = result.map(|page| ChatSearchResult {
                    messages: page.messages,
                    scanned: page.scanned,
                    undecryptable: page.undecryptable,
                    complete: page.complete,
                });
                progress.add(&result);
                progress.done = true;
                let part = SearchPart {
                    run,
                    from,
                    result,
                    progress,
                };
                report.send(ChatOutcome::Search(part)).await;
                return;
            }
            let last = channels.len() - 1;
            for (at, channel_id) in channels.into_iter().enumerate() {
                if current.load(Ordering::Relaxed) != run {
                    return;
                }
                let left = SEARCH_MAX - progress.read;
                let request = format!("search-{run}");
                let result = app
                    .chat_search_for_tab(&tab_id, &request, channel_id, &query, left)
                    .await;
                progress.add(&result);
                let full = progress.read >= SEARCH_MAX;
                progress.capped |= full && at < last;
                progress.done = full || at == last;
                let part = SearchPart {
                    run,
                    from: Ok(channel_id),
                    result,
                    progress,
                };
                report.send(ChatOutcome::Search(part)).await;
                if full {
                    return;
                }
            }
        });
    }

    pub(super) fn outcome_search(&mut self, part: SearchPart) {
        self.sync_search_owner();
        if part.run != self.search_run.load(Ordering::Relaxed) {
            return;
        }
        let Some(srv) = self.ui_state.active_server() else {
            return;
        };
        let place = match &part.from {
            Ok(0) => "Server".to_owned(),
            Ok(id) => {
                let channel = srv.channels.iter().find(|c| c.id == *id);
                channel.map_or_else(|| id.to_string(), |c| c.name.clone())
            }
            Err(peer) => {
                let chat = srv.dm_conversations.iter().find(|dm| dm.id == *peer);
                chat.map_or_else(|| shorten_uid(peer), |dm| dm.title.clone())
            }
        };
        let hit = |entry: noxa_netproto::ChatHistoryEntry| {
            let mut target = SavedMessageReference::default();
            match &part.from {
                Ok(id) => {
                    target.kind = "channel".to_owned();
                    target.channel_id = *id;
                    target.message_id = entry.id;
                }
                Err(peer) => {
                    target.kind = "dm".to_owned();
                    target.peer_id.clone_from(peer);
                    target.local_seq = entry.id;
                }
            }
            let (text, files) = extract_file_attachments(&entry.body);
            let names = files.iter().map(|file| format!("📎 {}", file.file_name));
            let lines = names.chain((!text.is_empty()).then_some(text.clone()));
            let sent_at_ms = normalize_unix_ms(entry.sent_at).unwrap_or(0);
            SearchHit {
                target,
                channel_name: place.clone(),
                author_name: if entry.from_nickname.is_empty() {
                    shorten_uid(&entry.from_unique_id)
                } else {
                    entry.from_nickname
                },
                timestamp: format_unix_ms_timestamp(sent_at_ms),
                sent_at_ms,
                snippet: lines.collect::<Vec<_>>().join("\n"),
                has_attachment: !files.is_empty(),
            }
        };
        let search = &mut self.ui_state.unified_search;
        let error = match part.result {
            Ok(page) => {
                search.hits.extend(page.messages.into_iter().map(hit));
                None
            }
            Err(error) => Some(error),
        };
        search.searching = !part.progress.done;
        search.status = match error {
            Some(error) if part.progress.read == 0 && part.progress.done => {
                format!("Search failed: {}", sanitize_display_text(&error))
            }
            _ => part.progress.text(search.hits.len()),
        };
    }
}
