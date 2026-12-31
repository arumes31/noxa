//! News of private groups and channel discussions, and their read positions.

use std::sync::Arc;

use noxa_netproto::{Conversation, ConversationMessage, ConversationRequest, DiscussionRequest};
use noxa_ui::sanitize_display_text;
use serde_json::Value;

use super::activity::{MAX_REMEMBERED, int_of, preview_line, str_of};
use super::cues::Notice;
use super::events::{BridgeAsyncOutcome, BridgeEvent, wake_repaint};
use super::helpers::{current_unix_ms, format_unix_ms_timestamp};
use super::{ChatScope, ClientUiBridge};

impl ClientUiBridge {
    pub(super) fn server_event_conversation_changed(&mut self, tab_id: Option<&str>, data: &Value) {
        let Some(tab_id) = self.target_tab_id(tab_id) else {
            return;
        };
        let id = str_of(data, "id").to_owned();
        let message_id = int_of(data, "message_id");
        let invitation = data.get("invitation").and_then(Value::as_bool) == Some(true);
        if id.is_empty() {
            return;
        }
        // Renames, joins and removals change the list without any news.
        if message_id == 0 && !invitation {
            self.conversations_loaded_tabs.remove(&tab_id);
            self.ensure_dm_and_conversations_loaded(&tab_id);
            return;
        }
        let key = (tab_id.clone(), id.clone(), message_id);
        if self.activity.seen_group_news.contains(&key) {
            return;
        }
        self.activity.seen_group_news.push_back(key);
        if self.activity.seen_group_news.len() > MAX_REMEMBERED {
            self.activity.seen_group_news.pop_front();
        }
        let app = Arc::clone(&self.app);
        let tx = self.event_tx.clone();
        let repaint = Arc::clone(&self.repaint_ctx);
        self.spawn_task(async move {
            // The event names nothing by itself: membership is checked first.
            let request = ConversationRequest {
                action: "get".to_owned(),
                id: id.clone(),
                ..Default::default()
            };
            let Ok(result) = app.conversation_for_tab(&tab_id, request).await else {
                return;
            };
            let Some(group) = result.conversations.into_iter().find(|c| c.id == id) else {
                return;
            };
            let mut messages = Vec::new();
            if message_id > 0 && !invitation {
                let request = ConversationRequest {
                    action: "history".to_owned(),
                    id,
                    before_id: message_id.saturating_add(1),
                    ..Default::default()
                };
                if let Ok(page) = app.conversation_for_tab(&tab_id, request).await {
                    messages = page.messages;
                }
            }
            let outcome = BridgeAsyncOutcome::GroupNewsLoaded {
                tab_id,
                group: Box::new(group),
                messages,
                message_id,
                invitation,
            };
            let _ = tx.send(BridgeEvent::AsyncOutcome(outcome)).await;
            wake_repaint(&repaint);
        });
    }

    pub(super) fn outcome_group_news_loaded(
        &mut self,
        tab_id: String,
        group: Conversation,
        messages: Vec<ConversationMessage>,
        message_id: i64,
        invitation: bool,
    ) {
        let (_, self_uid) = self.self_ids_for_tab(&tab_id, Some(&tab_id));
        let Some(member) = group.member(&self_uid) else {
            return;
        };
        if member.pending != invitation || (member.pending && self.is_blocked(&group.owner)) {
            return;
        }
        let id = group.id.clone();
        let name = sanitize_display_text(&group.name);
        let mut body = if invitation {
            format!("Invitation to {name}")
        } else {
            format!("New message in {name}")
        };
        let news = messages.iter().find(|m| m.id == message_id);
        let sender_uid = news.map_or_else(String::new, |m| m.from_unique_id.clone());
        let own = news.is_some_and(|m| m.from_unique_id == self_uid);
        if let Some(message) = news
            && message.enc_verified
            && !self.is_blocked(&message.from_unique_id)
        {
            let sender = self
                .member_name(&tab_id, "", &message.from_unique_id)
                .unwrap_or_else(|| "Unknown member".to_owned());
            body = format!("{sender}: {}", preview_line(&message.body));
        }
        if !member.pending {
            self.activity
                .caught_up
                .entry((tab_id.clone(), id.clone()))
                .and_modify(|seen| *seen = (*seen).max(message_id))
                .or_insert(message_id);
        }
        self.merge_conversations_list(&tab_id, vec![group]);
        self.merge_conversation_history(&tab_id, &id, messages);
        let reading = self.is_reading_dm(&tab_id, &id);
        if let Some(dm) = self
            .ui_state
            .servers
            .iter_mut()
            .find(|s| s.tab_id == tab_id)
            .and_then(|s| s.dm_conversations.iter_mut().find(|d| d.id == id))
        {
            dm.last_preview.clone_from(&body);
            dm.last_timestamp = format_unix_ms_timestamp(current_unix_ms());
            if reading {
                dm.unread_count = 0;
            }
        }
        self.sync_unread_tray();
        if own || self.is_conversation_muted(&id) || reading {
            return;
        }
        self.notify_message(&tab_id, &id, &name, &body, "", &sender_uid);
    }

    /// Sums up group messages that arrived while this client was away.
    pub(super) fn catch_up_groups(&mut self, tab_id: &str, groups: &[Conversation]) {
        let (_, self_uid) = self.self_ids_for_tab(tab_id, Some(tab_id));
        for group in groups {
            let member = group.member(&self_uid).is_some_and(|m| !m.pending);
            let key = (tab_id.to_owned(), group.id.clone());
            let seen = self.activity.caught_up.get(&key).copied().unwrap_or(0);
            if !member || group.unread_count <= 0 || group.latest_message_id <= seen {
                continue;
            }
            self.activity.caught_up.insert(key, group.latest_message_id);
            if self.is_conversation_muted(&group.id) || self.is_reading_dm(tab_id, &group.id) {
                continue;
            }
            let name = sanitize_display_text(&group.name);
            let body = format!("{} unread messages in {name}", group.unread_count);
            self.notify_message(tab_id, &group.id, &name, &body, "", "");
        }
    }

    pub(super) fn server_event_conversation_read(&mut self, tab_id: Option<&str>, data: &Value) {
        let (id, uid) = (str_of(data, "conversation_id"), str_of(data, "unique_id"));
        if let Some(idx) = self.resolve_target_tab_idx(tab_id)
            && !uid.is_empty()
            && let Some(dm) = self.ui_state.servers[idx]
                .dm_conversations
                .iter_mut()
                .find(|d| d.is_group && d.id == id)
        {
            let seen = dm.seen_message_ids.entry(uid.to_owned()).or_default();
            *seen = (*seen).max(int_of(data, "message_id"));
        }
    }

    /// Moves the own read position; `App` decides whether others may see it.
    pub(super) fn mark_group_read(&mut self, tab_id: &str, id: &str) {
        let key = (tab_id.to_owned(), id.to_owned());
        let newest = self
            .scoped_messages
            .get(&(tab_id.to_owned(), ChatScope::Dm(id.to_owned())))
            .and_then(|msgs| {
                msgs.iter()
                    .filter(|m| !m.is_system)
                    .filter_map(|m| i64::try_from(m.id).ok())
                    .max()
            })
            .unwrap_or(0);
        if newest <= self.activity.group_reads.get(&key).copied().unwrap_or(0) {
            return;
        }
        self.activity.group_reads.insert(key, newest);
        let app = Arc::clone(&self.app);
        let (tab, id) = (tab_id.to_owned(), id.to_owned());
        self.spawn_task(async move {
            let request = ConversationRequest {
                action: "mark_read".to_owned(),
                id,
                read_message_id: newest,
                ..Default::default()
            };
            let _ = app.conversation_for_tab(&tab, request).await;
        });
    }

    pub(super) fn server_event_discussion_changed(&mut self, tab_id: Option<&str>, data: &Value) {
        let Some(tab_id) = self.target_tab_id(tab_id) else {
            return;
        };
        let (channel_id, thread_id) = (int_of(data, "channel_id"), int_of(data, "thread_id"));
        let new_message = data.get("new_message").and_then(Value::as_bool) == Some(true);
        let (_, self_uid) = self.self_ids_for_tab(&tab_id, Some(&tab_id));
        if !new_message
            || thread_id <= 0
            || str_of(data, "author") == self_uid
            || self
                .activity
                .discussions_in_flight
                .contains(&(tab_id.clone(), thread_id))
            || self.replaying_tabs.contains(&tab_id)
        {
            return;
        }
        let app = Arc::clone(&self.app);
        let tx = self.event_tx.clone();
        let repaint = Arc::clone(&self.repaint_ctx);
        let key = (tab_id.clone(), thread_id);
        if self.spawn_task(async move {
            let request = DiscussionRequest {
                action: "state".to_owned(),
                channel_id,
                thread_id,
                ..Default::default()
            };
            let title = app
                .discussion_for_tab(&tab_id, request)
                .await
                .ok()
                .and_then(|r| r.threads.into_iter().next())
                .filter(|t| t.joined && t.subscribed && t.unread)
                .map(|t| t.title);
            let outcome = BridgeAsyncOutcome::DiscussionNewsLoaded {
                tab_id,
                channel_id,
                thread_id,
                title,
            };
            let _ = tx.send(BridgeEvent::AsyncOutcome(outcome)).await;
            wake_repaint(&repaint);
        }) {
            self.activity.discussions_in_flight.insert(key);
        }
    }

    pub(super) fn outcome_discussion_news_loaded(
        &mut self,
        tab_id: &str,
        channel_id: i64,
        thread_id: i64,
        title: Option<String>,
    ) {
        self.activity
            .discussions_in_flight
            .remove(&(tab_id.to_owned(), thread_id));
        if let Some(title) = title {
            self.notify(Notice {
                tab_id,
                event: "channel_message",
                title: "Discussion",
                body: &format!("New reply in {}", sanitize_display_text(&title)),
                channel_id,
                ..Default::default()
            });
        }
    }
}
