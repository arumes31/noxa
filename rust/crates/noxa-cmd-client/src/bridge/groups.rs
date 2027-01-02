//! News of private groups and channel discussions, and their read positions.

use std::sync::Arc;

use noxa_netproto::{Conversation, ConversationMessage, ConversationRequest, DiscussionRequest};
use noxa_ui::{CenterViewMode, sanitize_display_text};
use serde_json::Value;

use super::activity::{MAX_REMEMBERED, RECEIPT_RETRY_MS, int_of, preview_line, str_of};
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
        let removals = self.group_removals(&tab_id, &id);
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
                removals,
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
        let blocked = news.is_some_and(|m| self.is_blocked(&m.from_unique_id));
        if let Some(message) = news
            && message.enc_verified
            && !blocked
        {
            let sender = self
                .member_name(&tab_id, "", &message.from_unique_id)
                .unwrap_or_else(|| "Unknown member".to_owned());
            body = format!("{sender}: {}", preview_line(&message.body));
        }
        // Answers may overtake each other; only the newest one describes the group.
        let mut newest = true;
        if !member.pending {
            let seen = self
                .activity
                .caught_up
                .entry((tab_id.clone(), id.clone()))
                .or_insert(message_id);
            newest = message_id >= *seen;
            *seen = (*seen).max(message_id);
        }
        if newest {
            self.merge_conversations_list(&tab_id, vec![group]);
        }
        self.merge_conversation_history(&tab_id, &id, messages);
        let reading = self.is_reading_dm(&tab_id, &id);
        if newest
            && let Some(srv) = self
                .ui_state
                .servers
                .iter_mut()
                .find(|s| s.tab_id == tab_id)
            && let Some(dm) = srv.dm_conversations.iter_mut().find(|d| d.id == id)
        {
            dm.last_preview.clone_from(&body);
            dm.last_timestamp = format_unix_ms_timestamp(current_unix_ms());
            if reading {
                srv.unread_count = srv.unread_count.saturating_sub(dm.take_unread());
            }
        }
        self.sync_unread_tray();
        if own || blocked || self.is_conversation_muted(&id) || reading {
            return;
        }
        self.notify_message(&tab_id, &id, &name, &body, "", &sender_uid);
    }

    /// How often the group left the list. News that were asked for before a
    /// removal must not bring it back.
    pub(super) fn group_removals(&self, tab_id: &str, id: &str) -> u32 {
        let key = (tab_id.to_owned(), id.to_owned());
        self.activity.group_removals.get(&key).copied().unwrap_or(0)
    }

    /// Drops the groups a complete list of the server no longer names.
    pub(super) fn drop_left_groups(&mut self, tab_id: &str, groups: &[Conversation]) {
        let Some(srv) = self
            .ui_state
            .servers
            .iter_mut()
            .find(|s| s.tab_id == tab_id)
        else {
            return;
        };
        let mut left = Vec::new();
        srv.dm_conversations.retain(|d| {
            let keep = !d.is_group || groups.iter().any(|g| g.id == d.id);
            if !keep {
                srv.unread_count = srv.unread_count.saturating_sub(d.counted_unread);
                left.push(d.id.clone());
            }
            keep
        });
        if left.is_empty() {
            return;
        }
        if srv
            .active_dm_id
            .as_ref()
            .is_some_and(|id| left.contains(id))
        {
            srv.active_dm_id = None;
            if srv.center_mode == CenterViewMode::DirectMessages {
                srv.messages.clear();
            }
        }
        for id in left {
            let key = (tab_id.to_owned(), id);
            self.conversation_history_loaded.remove(&key);
            self.activity.caught_up.remove(&key);
            self.activity.group_reads.remove(&key);
            *self.activity.group_removals.entry(key.clone()).or_default() += 1;
            self.scoped_messages.remove(&(key.0, ChatScope::Dm(key.1)));
        }
        self.sync_unread_tray();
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
        let now = self.cues.now();
        let read = self.activity.group_reads.entry(key.clone()).or_default();
        if newest <= read.accepted || read.in_flight || read.retry_at > now {
            return;
        }
        read.in_flight = true;
        let app = Arc::clone(&self.app);
        let tx = self.event_tx.clone();
        let repaint = Arc::clone(&self.repaint_ctx);
        let (tab_id, id) = key.clone();
        let spawned = self.spawn_task(async move {
            let request = ConversationRequest {
                action: "mark_read".to_owned(),
                id: id.clone(),
                read_message_id: newest,
                ..Default::default()
            };
            let accepted = app
                .conversation_for_tab(&tab_id, request)
                .await
                .is_ok()
                .then_some(newest);
            let outcome = BridgeAsyncOutcome::GroupReadSent {
                tab_id,
                id,
                accepted,
            };
            let _ = tx.send(BridgeEvent::AsyncOutcome(outcome)).await;
            wake_repaint(&repaint);
        });
        if !spawned && let Some(read) = self.activity.group_reads.get_mut(&key) {
            read.in_flight = false;
        }
    }

    /// `accepted` is the read position the server took, `None` when it failed.
    pub(super) fn outcome_group_read_sent(
        &mut self,
        tab_id: String,
        id: String,
        accepted: Option<i64>,
    ) {
        let retry_at = self.cues.now() + RECEIPT_RETRY_MS;
        if let Some(read) = self.activity.group_reads.get_mut(&(tab_id, id)) {
            read.in_flight = false;
            match accepted {
                Some(position) => read.accepted = read.accepted.max(position),
                None => read.retry_at = retry_at,
            }
        }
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

#[cfg(test)]
mod tests {
    use noxa_netproto::ConversationMember;

    use super::*;

    const TAB: &str = "t";

    fn bridge() -> ClientUiBridge {
        let host = Arc::new(crate::host::HeadlessWindowHost::default());
        let mut bridge = ClientUiBridge::new(crate::bridge::BridgeConfig::with_host(host));
        bridge.drain_events();
        bridge.ui_state.settings_draft.identity_uid = "me".to_owned();
        bridge.ui_state.servers = vec![noxa_ui::ServerTabState {
            tab_id: TAB.to_owned(),
            ..Default::default()
        }];
        bridge
    }

    fn group(id: &str, unread_count: i64) -> Conversation {
        Conversation {
            id: id.to_owned(),
            name: format!("Group {id}"),
            members: vec![ConversationMember {
                unique_id: "me".to_owned(),
                ..Default::default()
            }],
            unread_count,
            ..Default::default()
        }
    }

    fn message(id: i64, from: &str) -> ConversationMessage {
        ConversationMessage {
            id,
            from_unique_id: from.to_owned(),
            body: format!("text {id}"),
            enc_verified: true,
            ..Default::default()
        }
    }

    fn news(bridge: &mut ClientUiBridge, id: i64, from: &str, unread: i64) {
        let messages = vec![message(id, from)];
        bridge.outcome_group_news_loaded(TAB.to_owned(), group("g", unread), messages, id, false);
    }

    #[tokio::test]
    async fn a_blocked_person_in_a_group_is_no_news() {
        let mut bridge = bridge();
        let block = |s: &mut noxa_client::Settings| s.blocked_users = vec!["eve".to_owned()];
        bridge.app.update_settings(block).unwrap();
        news(&mut bridge, 1, "eve", 1);
        assert!(bridge.ui_state.notifications.is_empty());
        assert!(bridge.ui_state.toasts.is_empty());
        news(&mut bridge, 2, "bob", 2);
        assert_eq!(bridge.ui_state.notifications.len(), 1);
        bridge.shutdown().await;
    }

    #[tokio::test]
    async fn a_late_answer_does_not_replace_newer_news() {
        let mut bridge = bridge();
        news(&mut bridge, 6, "bob", 2);
        news(&mut bridge, 5, "bob", 1);
        let dm = &bridge.ui_state.servers[0].dm_conversations[0];
        assert!(dm.last_preview.ends_with("text 6"), "{}", dm.last_preview);
        assert_eq!(dm.unread_count, 2);
        let scope = (TAB.to_owned(), ChatScope::Dm("g".to_owned()));
        assert_eq!(bridge.scoped_messages[&scope].len(), 2);
        bridge.shutdown().await;
    }

    #[tokio::test]
    async fn a_group_the_server_no_longer_lists_disappears_with_its_messages() {
        let mut bridge = bridge();
        news(&mut bridge, 1, "bob", 1);
        bridge.merge_conversations_list(TAB, vec![group("other", 0)]);
        let srv = &mut bridge.ui_state.servers[0];
        srv.dm_conversations.push(noxa_ui::DmConversationItem {
            id: "bob".to_owned(),
            ..Default::default()
        });
        srv.active_dm_id = Some("g".to_owned());
        srv.center_mode = CenterViewMode::DirectMessages;
        bridge.refresh_active_server_messages();
        assert_eq!(bridge.ui_state.servers[0].messages.len(), 1);
        let list = noxa_netproto::ConversationResult {
            conversations: vec![group("other", 0)],
            ..Default::default()
        };
        bridge.outcome_conversations_loaded(TAB.to_owned(), Ok(list));
        let srv = &bridge.ui_state.servers[0];
        let ids: Vec<_> = srv.dm_conversations.iter().map(|d| d.id.as_str()).collect();
        assert_eq!(ids, ["other", "bob"]);
        assert_eq!(srv.active_dm_id, None);
        assert!(srv.messages.is_empty());
        let scope = (TAB.to_owned(), ChatScope::Dm("g".to_owned()));
        assert!(!bridge.scoped_messages.contains_key(&scope));
        bridge.shutdown().await;
    }

    #[tokio::test]
    async fn a_group_takes_only_its_own_part_out_of_the_count_of_the_server() {
        let mut bridge = bridge();
        let total = |b: &ClientUiBridge| b.ui_state.servers[0].unread_count;
        news(&mut bridge, 1, "bob", 3);
        bridge.ui_state.servers[0].clear_unread();
        // Two messages of other chats, then one more of the group.
        bridge.ui_state.servers[0].unread_count = 2;
        news(&mut bridge, 2, "bob", 4);
        assert_eq!(total(&bridge), 3);
        // Read on another device.
        bridge.merge_conversations_list(TAB, vec![group("g", 0)]);
        assert_eq!(total(&bridge), 2);
        news(&mut bridge, 3, "bob", 1);
        assert_eq!(total(&bridge), 3);
        bridge.ui_state.servers[0].clear_unread();
        bridge.ui_state.servers[0].unread_count = 2;
        bridge.drop_left_groups(TAB, &[]);
        assert_eq!(total(&bridge), 2);
        bridge.shutdown().await;
    }

    #[tokio::test]
    async fn an_answer_from_before_the_removal_does_not_bring_the_group_back() {
        let mut bridge = bridge();
        bridge.ui_state.servers[0].unread_count = 2;
        news(&mut bridge, 1, "bob", 3);
        assert_eq!(bridge.ui_state.servers[0].unread_count, 5);
        // The same number again is nothing new.
        bridge.merge_conversations_list(TAB, vec![group("g", 3)]);
        assert_eq!(bridge.ui_state.servers[0].unread_count, 5);
        let late = |removals| {
            BridgeEvent::AsyncOutcome(BridgeAsyncOutcome::GroupNewsLoaded {
                tab_id: TAB.to_owned(),
                group: Box::new(group("g", 4)),
                messages: vec![message(2, "bob")],
                message_id: 2,
                invitation: false,
                removals,
            })
        };
        let asked = bridge.group_removals(TAB, "g");
        let list = || Ok(noxa_netproto::ConversationResult::default());
        bridge.outcome_conversations_loaded(TAB.to_owned(), list());
        // Only what other chats left unread is still counted.
        assert_eq!(bridge.ui_state.servers[0].unread_count, 2);
        bridge.event_tx.send(late(asked)).await.unwrap();
        bridge.drain_events();
        assert!(bridge.ui_state.servers[0].dm_conversations.is_empty());
        // Invited again: news asked for since then count.
        let asked = bridge.group_removals(TAB, "g");
        bridge.event_tx.send(late(asked)).await.unwrap();
        bridge.drain_events();
        assert_eq!(bridge.ui_state.servers[0].dm_conversations.len(), 1);
        bridge.shutdown().await;
    }

    #[tokio::test]
    async fn a_chat_behind_the_zen_mode_is_not_being_read() {
        let mut bridge = bridge();
        news(&mut bridge, 1, "bob", 1);
        let srv = &mut bridge.ui_state.servers[0];
        srv.active_dm_id = Some("g".to_owned());
        srv.center_mode = CenterViewMode::DirectMessages;
        let ctx = egui::Context::default();
        ctx.run_ui(egui::RawInput::default(), |_| {})
            .textures_delta
            .clear();
        *bridge.repaint_ctx.lock().unwrap() = Some(ctx);
        assert!(bridge.is_reading_dm(TAB, "g"));
        bridge.ui_state.zen_mode = true;
        assert!(!bridge.is_reading_dm(TAB, "g"));
        bridge.pump_focus();
        news(&mut bridge, 2, "bob", 2);
        assert_eq!(bridge.ui_state.servers[0].unread_count, 2);
        bridge.ui_state.zen_mode = false;
        bridge.pump_focus();
        assert_eq!(bridge.ui_state.servers[0].unread_count, 0);
        assert_eq!(
            bridge.ui_state.servers[0].dm_conversations[0].unread_count,
            0
        );
        bridge.shutdown().await;
    }

    #[tokio::test]
    async fn a_read_position_counts_only_once_the_server_took_it() {
        let mut bridge = bridge();
        news(&mut bridge, 7, "bob", 1);
        let key = (TAB.to_owned(), "g".to_owned());
        // No connection: the request fails.
        bridge.mark_group_read(TAB, "g");
        assert!(bridge.activity.group_reads[&key].in_flight);
        while bridge.activity.group_reads[&key].in_flight {
            tokio::task::yield_now().await;
            bridge.drain_events();
        }
        let read = &bridge.activity.group_reads[&key];
        assert_eq!(read.accepted, 0);
        assert!(read.retry_at > bridge.cues.now(), "waits before it retries");
        bridge.mark_group_read(TAB, "g");
        assert!(!bridge.activity.group_reads[&key].in_flight);
        // A new session tries at once.
        bridge.session_ended(TAB);
        bridge.mark_group_read(TAB, "g");
        assert!(bridge.activity.group_reads[&key].in_flight);
        bridge.outcome_group_read_sent(TAB.to_owned(), "g".to_owned(), Some(7));
        bridge.mark_group_read(TAB, "g");
        assert!(!bridge.activity.group_reads[&key].in_flight);
        bridge.shutdown().await;
    }
}
