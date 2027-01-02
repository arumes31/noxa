//! Direct messages: Olm ratchet records, DM history, and conversations.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use noxa_client::e2ee::{DECRYPT_FAILED_TEXT, DmEntry, DmHistoryContext, DmPeer, MISSING_KEY_TEXT};
use noxa_client::ratchet::{
    RATCHET_PROTOCOL, RatchetRecord, ratchet_body_text, ratchet_semantic_key,
};
use noxa_netproto::{ConversationMessage, ConversationRequest, ConversationResult};
use noxa_ui::{
    BlockedPerson, CenterViewMode, ChatMessageItem, ComposerScope, ConfirmDialogState, DialogState,
    DmConversationItem, E2eeBadgeState, OlderMessages, ToastTone, UiAction, sanitize_display_text,
};
use serde_json::Value;

use super::activity::preview_line;
use super::channels::initials_of;
use super::chat::current_view_scope;
use super::chat_tools::{ChatOutcome, message_preview};
use super::cues::Notice;
use super::disappearing::GONE;
use super::events::{
    BridgeAsyncOutcome, BridgeEvent, LOCAL_DM_HISTORY_MSG_ID_BASE, LOCAL_MSG_ID_SEQ_MASK,
    LOCAL_RATCHET_MSG_ID_BASE, wake_repaint,
};
use super::files::extract_file_attachments;
use super::helpers::{
    current_unix_ms, format_unix_ms_timestamp, json_u64, normalize_unix_ms, parse_json_payload,
    shorten_uid,
};
use super::{ChatScope, ClientUiBridge, PendingConfirmAction};
use crate::e2ee_hooks::PURPOSE_UNREADABLE;

/// Messages that the server returns for one request of a group's history.
const GROUP_PAGE: usize = 25;

/// Text of a message in the list of conversations.
pub(super) fn item_preview(item: &ChatMessageItem) -> String {
    match item.attachments.first() {
        Some(file) if item.text.is_empty() && file.is_voice_note => "Voice message".to_owned(),
        Some(file) if item.text.is_empty() => file.file_name.clone(),
        _ => item.text.clone(),
    }
}

/// What a line for unreadable messages says.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Unreadable {
    Own,
    Key,
    Group,
    Person,
}

impl Unreadable {
    fn text(self, count: usize) -> String {
        let (one, many) = match self {
            Self::Own => (
                "A message you sent from another device could not be read here.",
                "messages you sent from another device could not be read here.",
            ),
            Self::Key => (
                "A message cannot be read yet: a security key changed or a device is not \
                 confirmed. Compare the safety number before you trust it.",
                "messages cannot be read yet: a security key changed or a device is not \
                 confirmed. Compare the safety number before you trust it.",
            ),
            Self::Group => (
                "A message in this group could not be read. Ask the group to send it again.",
                "messages in this group could not be read. Ask the group to send them again.",
            ),
            Self::Person => (
                "A message could not be read. Ask this person to send it again.",
                "messages could not be read. Ask this person to send them again.",
            ),
        };
        if count == 1 {
            one.to_owned()
        } else {
            format!("{count} {many}")
        }
    }
}

/// Puts `item` where its time is; what just arrived is the last.
fn place(messages: &mut Vec<ChatMessageItem>, item: ChatMessageItem, is_new: bool) {
    let at = if is_new {
        messages.len()
    } else {
        let before = messages
            .iter()
            .rposition(|m| m.sent_at_ms <= item.sent_at_ms);
        before.map_or(0, |before| before + 1)
    };
    messages.insert(at, item);
}

impl ClientUiBridge {
    pub(super) fn event_local_ratchet_message(
        &mut self,
        origin_tab_id: Option<&str>,
        payload: &Value,
    ) {
        let obj = parse_json_payload(payload);
        if let Some(rec_val) = obj.get("record")
            && let Ok(rec) = serde_json::from_value::<RatchetRecord>(rec_val.clone())
        {
            let is_new = obj.get("is_new").and_then(Value::as_bool).unwrap_or(true);
            self.project_local_ratchet_message(origin_tab_id, rec, is_new);
        } else if let Ok(rec) = serde_json::from_value::<RatchetRecord>(obj) {
            self.project_local_ratchet_message(origin_tab_id, rec, true);
        }
    }

    pub(super) fn event_olm_pending(&mut self, origin_tab_id: Option<&str>) {
        let tab_id = self.target_tab_id(origin_tab_id).unwrap_or_default();
        if let Some(cm) = self.cm_for_tab(&tab_id, origin_tab_id) {
            self.app.notify_olm_pending(&cm);
        }
    }

    pub(super) fn project_local_ratchet_message(
        &mut self,
        origin_tab_id: Option<&str>,
        rec: RatchetRecord,
        is_new: bool,
    ) {
        if rec.protocol != RATCHET_PROTOCOL {
            return;
        }
        let target_idx = if let Some(tid) = origin_tab_id.filter(|s| !s.is_empty()) {
            let Some(pos) = self.ui_state.servers.iter().position(|s| s.tab_id == tid) else {
                return;
            };
            pos
        } else {
            let _ = self.ensure_active_server_mut();
            self.ui_state
                .active_server_idx
                .min(self.ui_state.servers.len() - 1)
        };
        let tab_id = self.ui_state.servers[target_idx].tab_id.clone();

        let changes = if rec.purpose == "chat" {
            &rec.logical_id
        } else {
            &rec.reference
        };
        let message = ratchet_semantic_key(&rec.sender, changes);
        if rec.purpose != "delete" && self.disappearing.is_gone(&message) {
            return;
        }
        if rec.purpose == "edit" || rec.purpose == "delete" {
            // Skip unaccepted (`pending`/`rejected`/`aborted`) outbound self
            // mutations before marking `rec.key` seen, matching
            // `apply_ratchet_record` in `noxa-client/src/ratchet/session.rs`.
            if rec.is_self && !rec.status.is_empty() && rec.status != "accepted" {
                return;
            }
            if !rec.key.is_empty() {
                let seen = self.seen_ratchet_keys.entry(tab_id.clone()).or_default();
                if !seen.insert(rec.key.clone()) {
                    return;
                }
            }
            let target_lookup = if !rec.reference_key.is_empty() {
                self.ratchet_msg_lookup
                    .get(&(tab_id.clone(), rec.reference_key.clone()))
                    .cloned()
            } else if !rec.reference.is_empty() {
                let sem = ratchet_semantic_key(&rec.sender, &rec.reference);
                self.ratchet_msg_lookup
                    .get(&(tab_id.clone(), sem))
                    .or_else(|| {
                        self.ratchet_msg_lookup
                            .get(&(tab_id.clone(), rec.reference.clone()))
                    })
                    .cloned()
            } else {
                None
            };
            let Some((scope, msg_id)) = target_lookup else {
                // Out-of-order replay (e.g. sender clock skew where delete/edit
                // sorts before the original chat message): retain the change
                // until the target message is projected.
                let queue_key = if !rec.reference_key.is_empty() {
                    Some(rec.reference_key.clone())
                } else if !rec.reference.is_empty() {
                    Some(ratchet_semantic_key(&rec.sender, &rec.reference))
                } else {
                    None
                };
                if let Some(ref_key) = queue_key
                    && (self.pending_ratchet_changes.len() < 1024
                        || self
                            .pending_ratchet_changes
                            .contains_key(&(tab_id.clone(), ref_key.clone())))
                {
                    let list = self
                        .pending_ratchet_changes
                        .entry((tab_id, ref_key))
                        .or_default();
                    if list.len() < 64 {
                        list.push(rec);
                    }
                }
                return;
            };
            self.apply_ratchet_change_to_target(target_idx, &tab_id, &scope, msg_id, &rec);
            return;
        }

        if rec.purpose == PURPOSE_UNREADABLE {
            self.project_unreadable_message(target_idx, &rec, is_new);
            return;
        }
        if rec.purpose != "chat" {
            return;
        }
        let (ttl, timer, expired) = noxa_client::ratchet::ratchet_body_disappearing(&rec.body);
        if timer.is_some() && rec.scope == "direct" {
            self.disappearing.refresh_timer(&rec.peer);
        }
        if expired {
            // Its text was erased, there is nothing to show.
            return;
        }
        // Messages of blocked people are kept but do not alert.
        let is_new = is_new && !self.is_blocked(&rec.sender);
        let plain = ratchet_body_text(&rec.body);
        let is_group = rec.scope == "group";
        let dm_id = if is_group {
            if !rec.conversation.is_empty() {
                rec.conversation.clone()
            } else if !rec.peer.is_empty() {
                rec.peer.clone()
            } else {
                rec.sender.clone()
            }
        } else if !rec.peer.is_empty() {
            rec.peer.clone()
        } else if !rec.conversation.is_empty() {
            rec.conversation.clone()
        } else {
            rec.sender.clone()
        };
        if !rec.key.is_empty() {
            let seen = self.seen_ratchet_keys.entry(tab_id.clone()).or_default();
            if !seen.insert(rec.key.clone()) {
                return;
            }
        }
        let (_, local_uid) = self.self_ids_for_tab(&tab_id, origin_tab_id);
        let author_name = self.ui_state.servers[target_idx]
            .members
            .iter()
            .find(|m| m.unique_id == rec.sender)
            .map(|m| m.nickname.clone())
            .unwrap_or_else(|| shorten_uid(&rec.sender));
        let local_seq = self
            .next_local_ratchet_msg_id
            .fetch_add(1, Ordering::Relaxed);
        let id = LOCAL_RATCHET_MSG_ID_BASE | (local_seq & LOCAL_MSG_ID_SEQ_MASK);
        let sent_at_ms =
            normalize_unix_ms(rec.sent_at.round() as i64).unwrap_or_else(current_unix_ms);
        let timestamp = format_unix_ms_timestamp(sent_at_ms);
        let (clean_text, attachments) = extract_file_attachments(&plain);
        let mut preview = message_preview(&plain);
        let editable = rec.is_self && !is_group && !rec.logical_id.is_empty();
        let item = ChatMessageItem {
            id,
            author_uid: rec.sender.clone(),
            author_name: sanitize_display_text(&author_name),
            author_initials: initials_of(&author_name),
            timestamp,
            sent_at_ms,
            text: clean_text,
            is_self: rec.is_self,
            e2ee_state: E2eeBadgeState::Encrypted,
            attachments,
            read_only: !editable,
            unquotable: ttl > 0,
            ..Default::default()
        };
        let msg_scope = ChatScope::Dm(dm_id.clone());
        if !is_group && !rec.logical_id.is_empty() {
            self.saved
                .client_ids
                .insert((tab_id.clone(), id), rec.logical_id.clone());
        }
        if ttl > 0 && !rec.is_self && !is_group {
            self.disappearing.note_unseen(&tab_id, &dm_id);
        }
        if editable {
            self.chat_tools
                .logical_ids
                .insert((tab_id.clone(), id), rec.logical_id.clone());
        }
        if !rec.key.is_empty() {
            self.ratchet_msg_lookup
                .insert((tab_id.clone(), rec.key.clone()), (msg_scope.clone(), id));
        }
        if !rec.logical_id.is_empty() {
            let sem = ratchet_semantic_key(&rec.sender, &rec.logical_id);
            self.ratchet_msg_lookup
                .entry((tab_id.clone(), sem))
                .or_insert_with(|| (msg_scope.clone(), id));
            self.ratchet_msg_lookup
                .entry((tab_id.clone(), rec.logical_id.clone()))
                .or_insert_with(|| (msg_scope.clone(), id));
        }
        let is_active_tab = target_idx == self.ui_state.active_server_idx;
        let view_matches = {
            let srv = &mut self.ui_state.servers[target_idx];
            let matches = current_view_scope(srv).as_ref() == Some(&msg_scope);
            if matches {
                place(&mut srv.messages, item.clone(), is_new);
            }
            matches && is_active_tab && !self.ui_state.zen_mode
        };
        let messages = self
            .scoped_messages
            .entry((tab_id.clone(), msg_scope))
            .or_default();
        place(messages, item, is_new);
        if !is_new {
            preview = messages.last().map(item_preview).unwrap_or_default();
        }

        let srv = &mut self.ui_state.servers[target_idx];
        if let Some(dm) = srv.dm_conversations.iter_mut().find(|d| d.id == dm_id) {
            dm.last_preview = preview.clone();
            dm.e2ee_state = E2eeBadgeState::Encrypted;
            if is_group {
                dm.is_group = true;
                dm.peer_uid.clear();
            }
            if is_new && !rec.is_self && !view_matches {
                dm.unread_count = dm.unread_count.saturating_add(1);
                dm.counted_unread = dm.counted_unread.saturating_add(1);
            }
        } else {
            let conv_title = if is_group
                || rec.is_self
                || rec.sender.is_empty()
                || (!local_uid.is_empty() && rec.sender == local_uid)
            {
                dm_id.clone()
            } else {
                author_name.clone()
            };
            srv.dm_conversations.push(DmConversationItem {
                id: dm_id.clone(),
                peer_uid: if is_group {
                    String::new()
                } else {
                    dm_id.clone()
                },
                title: sanitize_display_text(&conv_title),
                is_group,
                last_preview: preview.clone(),
                last_timestamp: String::new(),
                unread_count: u32::from(is_new && !rec.is_self && !view_matches),
                counted_unread: u32::from(is_new && !rec.is_self && !view_matches),
                e2ee_state: E2eeBadgeState::Encrypted,
                ..Default::default()
            });
        }
        if is_new && !rec.is_self {
            if !view_matches {
                srv.unread_count = srv.unread_count.saturating_add(1);
            }
            let title = sanitize_display_text(&author_name);
            if !is_group || !self.is_conversation_muted(&dm_id) {
                let preview = preview_line(&plain);
                self.note_unseen(&tab_id, ChatScope::Dm(dm_id.clone()), &rec.sender);
                self.notify(Notice {
                    tab_id: &tab_id,
                    event: "dm",
                    title: &title,
                    body: &preview,
                    // Deleting the message finds its notification by this id.
                    message_id: id,
                    sender_uid: &rec.sender,
                    conversation: &dm_id,
                    replyable: true,
                    ..Default::default()
                });
            }
            self.clear_typing(&tab_id, &rec.sender);
        }
        if is_new {
            self.sync_unread_tray();
        }
        // Apply any authenticated edit/delete records that arrived before this
        // target chat message (e.g. due to clock skew during history replay).
        let mut names = vec![rec.key.clone()];
        if !rec.logical_id.is_empty() {
            names.push(ratchet_semantic_key(&rec.sender, &rec.logical_id));
            names.push(rec.logical_id.clone());
        }
        self.apply_waiting_ratchet_changes(target_idx, &tab_id, &ChatScope::Dm(dm_id), id, names);
    }

    /// Applies the changes that came before their message, which now is shown
    /// as `id`. `names` are what they may call it.
    fn apply_waiting_ratchet_changes(
        &mut self,
        target_idx: usize,
        tab_id: &str,
        scope: &ChatScope,
        id: u64,
        names: Vec<String>,
    ) {
        for name in names.into_iter().filter(|name| !name.is_empty()) {
            let changes = self
                .pending_ratchet_changes
                .remove(&(tab_id.to_owned(), name));
            for change in changes.into_iter().flatten() {
                self.apply_ratchet_change_to_target(target_idx, tab_id, scope, id, &change);
            }
        }
    }

    /// A line for messages that this device could not decrypt; those in a row
    /// share one. Who sent them is only what the server says, so the line
    /// names nobody.
    fn project_unreadable_message(&mut self, target_idx: usize, rec: &RatchetRecord, is_new: bool) {
        let tab_id = self.ui_state.servers[target_idx].tab_id.clone();
        let lookup = (tab_id.clone(), rec.key.clone());
        let seen = self.seen_ratchet_keys.entry(tab_id.clone()).or_default();
        if rec.status == "readable" {
            if seen.remove(&rec.key)
                && let Some((scope, id)) = self.ratchet_msg_lookup.remove(&lookup)
            {
                self.forget_unreadable_message(target_idx, &tab_id, &scope, id);
            }
            return;
        }
        let is_group = rec.scope == "group";
        let dm_id = if is_group {
            &rec.conversation
        } else {
            &rec.peer
        };
        if dm_id.is_empty() || !seen.insert(rec.key.clone()) {
            return;
        }
        let kind = match (rec.is_self, is_group, rec.reason.as_str()) {
            (true, ..) => Unreadable::Own,
            (_, _, "identity_changed" | "account_changed" | "untrusted_device") => Unreadable::Key,
            (_, true, _) => Unreadable::Group,
            _ => Unreadable::Person,
        };
        let sent_at_ms =
            normalize_unix_ms(rec.sent_at.round() as i64).unwrap_or_else(current_unix_ms);
        let scope = ChatScope::Dm(dm_id.clone());
        let messages = self
            .scoped_messages
            .entry((tab_id.clone(), scope.clone()))
            .or_default();
        let before = messages.iter().rposition(|m| m.sent_at_ms <= sent_at_ms);
        let at = before.map_or(0, |before| before + 1);
        // The lines without a normal message between them and this one.
        let line = |m: &ChatMessageItem| {
            let (kind, _) = self.unreadable_lines.get(&(tab_id.clone(), m.id))?;
            Some((m.id, *kind))
        };
        let earlier = messages[..at].iter().rev().map_while(line);
        let later = messages[at..].iter().map_while(line);
        let joined = earlier.chain(later).find(|(_, other)| *other == kind);
        let id = joined.map_or_else(
            || {
                let seq = self
                    .next_local_ratchet_msg_id
                    .fetch_add(1, Ordering::Relaxed);
                LOCAL_RATCHET_MSG_ID_BASE | (seq & LOCAL_MSG_ID_SEQ_MASK)
            },
            |(id, _)| id,
        );
        let (_, count) = self
            .unreadable_lines
            .entry((tab_id.clone(), id))
            .or_insert((kind, 0));
        *count += 1;
        let text = kind.text(*count);
        let put = |messages: &mut Vec<ChatMessageItem>| {
            if let Some(line) = messages.iter_mut().find(|m| m.id == id) {
                line.text.clone_from(&text);
                if sent_at_ms > line.sent_at_ms {
                    line.sent_at_ms = sent_at_ms;
                    line.timestamp = format_unix_ms_timestamp(sent_at_ms);
                }
                return;
            }
            let before = messages.iter().rposition(|m| m.sent_at_ms <= sent_at_ms);
            let item = ChatMessageItem {
                id,
                timestamp: format_unix_ms_timestamp(sent_at_ms),
                sent_at_ms,
                text: text.clone(),
                is_system: true,
                ..Default::default()
            };
            messages.insert(before.map_or(0, |before| before + 1), item);
        };
        put(messages);
        let preview = messages.last().map(item_preview).unwrap_or_default();
        self.ratchet_msg_lookup.insert(lookup, (scope.clone(), id));

        let is_active_tab = target_idx == self.ui_state.active_server_idx;
        let blocked = self.is_blocked(if is_group { &rec.sender } else { dm_id });
        let srv = &mut self.ui_state.servers[target_idx];
        let open = current_view_scope(srv).as_ref() == Some(&scope);
        if open {
            put(&mut srv.messages);
        }
        let at = srv.dm_conversations.iter().position(|d| &d.id == dm_id);
        let at = at.unwrap_or_else(|| {
            let title = if is_group {
                dm_id.clone()
            } else {
                srv.members
                    .iter()
                    .find(|m| &m.unique_id == dm_id)
                    .map_or_else(|| shorten_uid(dm_id), |m| m.nickname.clone())
            };
            srv.dm_conversations.push(DmConversationItem {
                id: dm_id.clone(),
                peer_uid: if is_group {
                    String::new()
                } else {
                    dm_id.clone()
                },
                title: sanitize_display_text(&title),
                is_group,
                ..Default::default()
            });
            srv.dm_conversations.len() - 1
        });
        let dm = &mut srv.dm_conversations[at];
        dm.last_preview = preview;
        // However many there are, they are one unread message of the chat.
        let viewed = open && is_active_tab;
        let told = if viewed {
            joined.is_some()
        } else {
            dm.unreadable_counted && dm.unread_count > 0
        };
        let alerts = is_new && !rec.is_self && !blocked && !told;
        if alerts && !viewed {
            dm.unreadable_counted = true;
            dm.unread_count = dm.unread_count.saturating_add(1);
            dm.counted_unread = dm.counted_unread.saturating_add(1);
            srv.unread_count = srv.unread_count.saturating_add(1);
        }
        if alerts && !(is_group && self.is_conversation_muted(dm_id)) {
            self.note_unseen(&tab_id, scope, &rec.sender);
        }
        self.sync_unread_tray();
    }

    /// One message of the line can be read after all.
    fn forget_unreadable_message(
        &mut self,
        target_idx: usize,
        tab_id: &str,
        scope: &ChatScope,
        id: u64,
    ) {
        let key = (tab_id.to_owned(), id);
        let Some((kind, count)) = self.unreadable_lines.get_mut(&key) else {
            return;
        };
        *count -= 1;
        if *count == 0 {
            self.unreadable_lines.remove(&key);
            let delete = RatchetRecord::default();
            self.apply_ratchet_change_to_target(target_idx, tab_id, scope, id, &delete);
            return;
        }
        let text = kind.text(*count);
        let srv = &mut self.ui_state.servers[target_idx];
        let stored = self
            .scoped_messages
            .get_mut(&(tab_id.to_owned(), scope.clone()));
        let last = stored.as_ref().and_then(|messages| messages.last());
        let is_last = last.is_some_and(|m| m.id == id);
        for messages in stored.into_iter().chain([&mut srv.messages]) {
            if let Some(line) = messages.iter_mut().find(|m| m.id == id) {
                line.text.clone_from(&text);
            }
        }
        if let ChatScope::Dm(dm_id) = scope
            && is_last
            && let Some(dm) = srv.dm_conversations.iter_mut().find(|d| &d.id == dm_id)
        {
            dm.last_preview = message_preview(&text);
        }
    }

    fn apply_ratchet_change_to_target(
        &mut self,
        target_idx: usize,
        tab_id: &str,
        scope: &ChatScope,
        msg_id: u64,
        rec: &RatchetRecord,
    ) {
        // Verify sender ownership so only the original author can mutate
        // their ratchet message.
        if !rec.sender.is_empty() {
            let sender_matches = self
                .scoped_messages
                .get(&(tab_id.to_owned(), scope.clone()))
                .and_then(|msgs| msgs.iter().find(|m| m.id == msg_id))
                .is_some_and(|m| m.author_uid.is_empty() || m.author_uid == rec.sender);
            if !sender_matches {
                return;
            }
        }
        if rec.purpose == "edit" {
            // An edit may have waited in the queue while its target expired.
            if self
                .disappearing
                .is_gone(&ratchet_semantic_key(&rec.sender, &rec.reference))
            {
                return;
            }
            let new_text = ratchet_body_text(&rec.body);
            if new_text.trim().is_empty() {
                return;
            }
            let (clean_text, attachments) = extract_file_attachments(&new_text);
            if let Some(msgs) = self
                .scoped_messages
                .get_mut(&(tab_id.to_owned(), scope.clone()))
                && let Some(m) = msgs.iter_mut().find(|m| m.id == msg_id)
            {
                m.text = clean_text.clone();
                m.attachments = attachments.clone();
                m.edited = true;
            }
            let srv = &mut self.ui_state.servers[target_idx];
            if let Some(m) = srv.messages.iter_mut().find(|m| m.id == msg_id) {
                m.text = clean_text;
                m.attachments = attachments;
                m.edited = true;
            }
            if let ChatScope::Dm(ref dm_id) = *scope {
                let preview = self
                    .scoped_messages
                    .get(&(tab_id.to_owned(), scope.clone()))
                    .and_then(|msgs| msgs.last())
                    .map(item_preview)
                    .unwrap_or_default();
                if let Some(dm) = srv.dm_conversations.iter_mut().find(|d| &d.id == dm_id) {
                    dm.last_preview = preview;
                }
            }
        } else {
            if let Some(msgs) = self
                .scoped_messages
                .get_mut(&(tab_id.to_owned(), scope.clone()))
            {
                msgs.retain(|m| m.id != msg_id);
            }
            self.forget_notification(tab_id, msg_id, true);
            let srv = &mut self.ui_state.servers[target_idx];
            srv.messages.retain(|m| m.id != msg_id);
            self.ratchet_msg_lookup
                .retain(|(tid, _), (_, id)| !(tid == tab_id && *id == msg_id));
            if let ChatScope::Dm(ref dm_id) = *scope {
                let preview = self
                    .scoped_messages
                    .get(&(tab_id.to_owned(), scope.clone()))
                    .and_then(|msgs| msgs.last())
                    .map(item_preview)
                    .unwrap_or_default();
                if let Some(dm) = srv.dm_conversations.iter_mut().find(|d| &d.id == dm_id) {
                    dm.last_preview = preview;
                }
            }
        }
    }

    pub(super) fn project_decrypted_multidevice_dm(
        &mut self,
        tab_id: &str,
        obj: &Value,
        result: Result<String, String>,
    ) {
        let Some(target_idx) = self
            .ui_state
            .servers
            .iter()
            .position(|s| s.tab_id == tab_id)
        else {
            return;
        };
        let (text, e2ee_state) = match result {
            Ok(plain) => (plain, E2eeBadgeState::Encrypted),
            Err(err) if err.contains("unavailable") || err.contains("untrusted") => {
                (MISSING_KEY_TEXT.to_owned(), E2eeBadgeState::Warning)
            }
            Err(_) => (DECRYPT_FAILED_TEXT.to_owned(), E2eeBadgeState::Warning),
        };
        let (clean_text, attachments) = extract_file_attachments(&text);
        let text = message_preview(&text);
        let author_name = obj
            .get("from")
            .or_else(|| obj.get("author_name"))
            .and_then(Value::as_str)
            .unwrap_or("Unknown");
        let author_uid = obj
            .get("from_unique_id")
            .or_else(|| obj.get("author_uid"))
            .or_else(|| obj.get("from_client_id"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let (self_cid, self_uid) = self.self_ids_for_tab(tab_id, Some(tab_id));
        let is_self = (!self_uid.is_empty() && author_uid == self_uid)
            || (!self_cid.is_empty()
                && obj.get("from_client_id").and_then(Value::as_str) == Some(self_cid.as_str()));
        // The sender may have been blocked while the message was decrypted.
        let silent = is_self || self.is_event_of_blocked(Some(tab_id), "dm_message", obj);
        let id =
            self.allocate_server_msg_id(json_u64(obj.get("id").or_else(|| obj.get("message_id"))));
        let timestamp = obj
            .get("timestamp")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let peer_uid = if is_self {
            obj.get("to_unique_id")
                .and_then(Value::as_str)
                .unwrap_or(author_uid)
        } else {
            author_uid
        };
        let dm_id = obj
            .get("dm_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(if !peer_uid.is_empty() {
                peer_uid
            } else {
                author_name
            })
            .to_owned();
        let msg_scope = ChatScope::Dm(dm_id.clone());
        let item = ChatMessageItem {
            id,
            author_uid: author_uid.to_owned(),
            author_name: sanitize_display_text(author_name),
            author_initials: initials_of(author_name),
            timestamp: timestamp.clone(),
            text: clean_text,
            is_self,
            e2ee_state,
            attachments,
            read_only: true,
            ..Default::default()
        };
        let already_seen = self
            .scoped_messages
            .get(&(tab_id.to_owned(), msg_scope.clone()))
            .is_some_and(|msgs| msgs.iter().any(|m| m.id == item.id));
        let is_active_tab = target_idx == self.ui_state.active_server_idx;
        let view_matches = {
            let srv = &mut self.ui_state.servers[target_idx];
            let matches = current_view_scope(srv).as_ref() == Some(&msg_scope);
            if matches && !srv.messages.iter().any(|m| m.id == item.id) {
                srv.messages.push(item.clone());
            }
            matches && is_active_tab && !self.ui_state.zen_mode
        };
        if already_seen {
            return;
        }
        self.scoped_messages
            .entry((tab_id.to_owned(), msg_scope))
            .or_default()
            .push(item);
        let srv = &mut self.ui_state.servers[target_idx];
        if let Some(dm) = srv.dm_conversations.iter_mut().find(|d| d.id == dm_id) {
            dm.last_preview = text.clone();
            dm.last_timestamp = timestamp;
            if !silent && !view_matches {
                dm.unread_count = dm.unread_count.saturating_add(1);
            }
        } else {
            srv.dm_conversations.push(DmConversationItem {
                id: dm_id.clone(),
                peer_uid: peer_uid.to_owned(),
                title: sanitize_display_text(author_name),
                last_preview: text.clone(),
                last_timestamp: timestamp,
                unread_count: u32::from(!silent && !view_matches),
                e2ee_state,
                ..Default::default()
            });
        }
        let client_msg_id = obj
            .get("client_msg_id")
            .and_then(Value::as_str)
            .unwrap_or("");
        if is_self {
            self.track_own_dm(tab_id, client_msg_id, id);
        } else if !silent {
            if !view_matches {
                srv.unread_count = srv.unread_count.saturating_add(1);
            }
            let title = sanitize_display_text(author_name);
            let ts_label = srv
                .dm_conversations
                .iter()
                .find(|d| d.id == dm_id)
                .map(|d| d.last_timestamp.clone())
                .unwrap_or_default();
            self.dm_received(tab_id, author_uid, client_msg_id);
            if obj.get("offline").and_then(Value::as_bool) == Some(true) {
                self.batch_offline_dm(tab_id, &dm_id, &title);
            } else {
                let preview = preview_line(&text);
                self.notify_message(tab_id, &dm_id, &title, &preview, &ts_label, author_uid);
            }
        }
        self.sync_unread_tray();
    }

    pub(super) fn outcome_local_dm_history_loaded(
        &mut self,
        tab_id: String,
        result: Result<Vec<(DmPeer, Vec<DmEntry>)>, String>,
    ) {
        match result {
            Ok(peers) => {
                self.merge_local_dm_history(&tab_id, peers);
            }
            Err(err) => {
                self.dm_history_loaded_tabs.remove(&tab_id);
                tracing::debug!(
                    tab_id = %tab_id,
                    error = %err,
                    "local DM history context changed before load finished"
                );
            }
        }
    }

    pub(super) fn outcome_conversations_loaded(
        &mut self,
        tab_id: String,
        result: Result<ConversationResult, String>,
    ) {
        match result {
            Ok(res) => {
                self.drop_left_groups(&tab_id, &res.conversations);
                self.catch_up_groups(&tab_id, &res.conversations);
                self.merge_conversations_list(&tab_id, res.conversations);
            }
            Err(err) => {
                self.conversations_loaded_tabs.remove(&tab_id);
                tracing::debug!(
                    tab_id = %tab_id,
                    error = %err,
                    "loading private conversations failed"
                );
            }
        }
    }

    pub(super) fn outcome_conversation_history_loaded(
        &mut self,
        tab_id: String,
        conversation_id: String,
        before_id: i64,
        result: Result<ConversationResult, String>,
    ) {
        if !self.ui_state.servers.iter().any(|s| s.tab_id == tab_id) {
            return;
        }
        match result {
            Ok(res) => {
                self.conversation_history_loaded
                    .insert((tab_id.clone(), conversation_id.clone()));
                let scope = ChatScope::Dm(conversation_id.clone());
                let ids: Vec<i64> = res.messages.iter().map(|m| m.id).collect();
                self.note_history_page(&tab_id, scope, before_id, &ids, GROUP_PAGE);
                self.merge_conversation_history(&tab_id, &conversation_id, res.messages);
            }
            Err(err) => {
                if before_id > 0 {
                    let scope = ChatScope::Dm(conversation_id.clone());
                    self.set_older_messages(&tab_id, scope, OlderMessages::Failed);
                }
                tracing::warn!(
                    tab_id = %tab_id,
                    conversation_id = %conversation_id,
                    error = %err,
                    "loading private group history failed"
                );
            }
        }
    }

    pub(super) fn action_open_direct_messages(&mut self) {
        if !self.dm_e2ee_supported {
            let msg = "E2EE direct-message encryption hooks are not configured in this headless host build.";
            if let Some(srv) = self.ui_state.active_server_mut() {
                srv.send_error = Some(msg.to_owned());
            }
            self.push_toast("Direct messages unavailable", msg, ToastTone::Error);
            return;
        }
        let mut opened_tab = String::new();
        let mut selected_group_id: Option<String> = None;
        if let Some(srv) = self.ui_state.active_server_mut() {
            opened_tab = srv.tab_id.clone();
            srv.center_mode = CenterViewMode::DirectMessages;
            srv.composer_scope = ComposerScope::Direct;
            if srv.active_dm_id.is_none()
                && let Some(first) = srv.dm_conversations.first()
            {
                srv.active_dm_id = Some(first.id.clone());
            }
            if let Some(ref active_id) = srv.active_dm_id
                && srv
                    .dm_conversations
                    .iter()
                    .any(|d| &d.id == active_id && d.is_group)
            {
                selected_group_id = Some(active_id.clone());
            }
        }
        self.refresh_active_server_messages();
        if !opened_tab.is_empty() {
            self.ensure_dm_and_conversations_loaded(&opened_tab);
            if let Some(gid) = selected_group_id {
                self.ensure_conversation_history_loaded(&opened_tab, &gid);
            }
        }
    }

    pub(super) fn action_select_dm_conversation(&mut self, dm_id: String) {
        let dm_supported = self.dm_e2ee_supported;
        let mut selected_tab = String::new();
        let mut is_group = false;
        if let Some(srv) = self.ui_state.active_server_mut() {
            selected_tab = srv.tab_id.clone();
            srv.center_mode = CenterViewMode::DirectMessages;
            srv.active_thread_msg_id = None;
            if dm_supported {
                srv.composer_scope = ComposerScope::Direct;
            } else {
                srv.send_error = Some(
                    "E2EE direct-message encryption hooks are not configured in this headless host build."
                        .to_owned(),
                );
            }
            srv.active_dm_id = Some(dm_id.clone());
            if let Some(dm) = srv.dm_conversations.iter_mut().find(|d| d.id == dm_id) {
                srv.unread_count = srv.unread_count.saturating_sub(dm.take_unread());
                is_group = dm.is_group;
            }
        }
        self.refresh_active_server_messages();
        self.clear_direct_toast(&selected_tab, &dm_id);
        self.sync_unread_tray();
        if !selected_tab.is_empty() && is_group && self.app.connected() {
            self.ensure_conversation_history_loaded(&selected_tab, &dm_id);
        }
        if !dm_supported {
            self.push_toast(
                "Direct messages read-only",
                "E2EE direct-message encryption hooks are not configured in this headless host build.",
                ToastTone::Warn,
            );
        }
    }

    /// The only way to delete the stored history of a private chat
    /// (`clearPMHistory`).
    pub(super) fn action_clear_dm_history(&mut self, dm_id: &str) {
        let Some(srv) = self.ui_state.active_server() else {
            return;
        };
        let dm = srv.dm_conversations.iter().find(|d| d.id == dm_id);
        let Some(dm) = dm.filter(|d| !d.is_group) else {
            return;
        };
        let name = sanitize_display_text(&dm.title);
        let owner = match self.app.dm_history_context_for_tab(&srv.tab_id) {
            Ok(owner) => owner,
            Err(error) => {
                self.dm_history_not_cleared(&error);
                return;
            }
        };
        let id = format!("delete-history-{dm_id}");
        self.ui_state.dialog = DialogState::Confirm(ConfirmDialogState {
            id: id.clone(),
            title: "Delete stored conversation?".to_owned(),
            body: format!(
                "This permanently deletes the stored history with {name}. This cannot be undone: \
                 these messages are end-to-end encrypted and the server has no copy.\n\n\
                 Only this computer is cleared. Your other devices and {name} keep their copies. \
                 A message that still waits to be sent stays and is sent later."
            ),
            confirm_label: "Delete history".to_owned(),
            danger: true,
            ..Default::default()
        });
        let peer = dm_id.to_owned();
        let action = PendingConfirmAction::DeleteDmHistory { owner, peer, name };
        self.pending_confirm = Some((id, action));
    }

    pub(super) fn clear_dm_history(&mut self, owner: DmHistoryContext, peer: String, name: String) {
        let confirmed = std::time::SystemTime::now();
        let tab_id = owner.tab_id.clone();
        let key = (tab_id.clone(), ChatScope::Dm(peer.clone()));
        let messages = self.scoped_messages.get(&key);
        let shown = messages.map_or_else(Vec::new, |m| m.iter().map(|m| m.id).collect());
        let (app, report) = (Arc::clone(&self.app), self.reporter());
        self.spawn_task(async move {
            let target = peer.clone();
            let confirmed_owner = owner.clone();
            let cleared = tokio::task::spawn_blocking(move || {
                app.dm_history_clear_confirmed(&confirmed_owner, &target, confirmed)
            });
            let result = cleared.await.unwrap_or_else(|e| Err(e.to_string()));
            report
                .send(ChatOutcome::DmHistoryCleared {
                    owner,
                    peer,
                    name,
                    shown,
                    result,
                })
                .await;
        });
    }

    /// Messages that arrived after the confirmation stay.
    pub(super) fn outcome_dm_history_cleared(
        &mut self,
        owner: &DmHistoryContext,
        peer: &str,
        name: &str,
        shown: &[u64],
        result: Result<(), String>,
    ) {
        if let Err(error) = result {
            self.dm_history_not_cleared(&error);
            return;
        }
        self.dm_history_revision = self.dm_history_revision.wrapping_add(1);
        let tab_id = owner.tab_id.as_str();
        if !self
            .app
            .dm_history_context_for_tab(tab_id)
            .is_ok_and(|now| now.identity_uid == owner.identity_uid)
        {
            return;
        }
        let key = (tab_id.to_owned(), ChatScope::Dm(peer.to_owned()));
        let mut empty = true;
        if let Some(messages) = self.scoped_messages.get_mut(&key) {
            messages.retain(|m| !shown.contains(&m.id));
            empty = messages.is_empty();
        }
        for &id in shown {
            self.forget_notification(tab_id, id, true);
        }
        if empty {
            self.clear_direct_toast(tab_id, peer);
        }
        if empty
            && let Some(srv) = self.chat_tab_mut(tab_id)
            && let Some(dm) = srv.dm_conversations.iter_mut().find(|d| d.id == peer)
        {
            dm.last_preview.clear();
            dm.last_timestamp.clear();
        }
        self.refresh_active_server_messages();
        let text = format!("Stored history with {name} deleted");
        self.push_answer_toast("Direct messages", &text, ToastTone::Info);
    }

    fn dm_history_not_cleared(&mut self, error: &str) {
        let error = sanitize_display_text(error);
        let text = format!("Could not clear DM history: {error}");
        self.push_answer_toast("Direct messages", &text, ToastTone::Warn);
    }

    pub(super) fn action_start_new_dm(&mut self) {
        let settings = self.app.get_settings();
        let blocked = &settings.blocked_users;
        let contacts = settings
            .contacts
            .iter()
            .filter(|c| !blocked.contains(&c.unique_id))
            .map(|c| BlockedPerson {
                unique_id: c.unique_id.clone(),
                name: [Some(&c.label), c.nick_history.last()]
                    .into_iter()
                    .flatten()
                    .find(|name| !name.is_empty())
                    .map_or_else(|| shorten_uid(&c.unique_id), Clone::clone),
            })
            .collect();
        self.ui_state.dialog = DialogState::NewDirectMessage {
            query: String::new(),
            contacts,
        };
    }

    pub(super) fn action_open_member_dm(&mut self, peer_uid: String) {
        let raw_title = self
            .ui_state
            .active_server()
            .and_then(|s| s.members.iter().find(|m| m.unique_id == peer_uid))
            .map(|m| m.nickname.clone())
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| peer_uid.clone());
        let title = noxa_ui::sanitize_display_text(&raw_title);
        let mut dm_id = None;
        if let Some(srv) = self.ui_state.active_server_mut() {
            if let Some(existing) = srv
                .dm_conversations
                .iter()
                .find(|d| !d.is_group && (d.peer_uid == peer_uid || d.id == peer_uid))
            {
                dm_id = Some(existing.id.clone());
            } else {
                srv.dm_conversations.insert(
                    0,
                    DmConversationItem {
                        id: peer_uid.clone(),
                        peer_uid: peer_uid.clone(),
                        title,
                        ..Default::default()
                    },
                );
                dm_id = Some(peer_uid);
            }
        }
        if let Some(id) = dm_id {
            self.dispatch_ui_action(UiAction::SelectDmConversation(id));
        }
    }

    pub(super) fn ensure_dm_and_conversations_loaded(&mut self, tab_id: &str) {
        // 1. Load persisted local encrypted `.vcxdm` 1:1 DM peers & history strictly
        //    under this tab's captured identity context so multi-tab identities never cross-contaminate.
        if !self.dm_history_loaded_tabs.contains(tab_id)
            && let Ok(dm_ctx) = self.app.dm_history_context_for_tab(tab_id)
            && self.dm_history_loaded_tabs.insert(tab_id.to_owned())
        {
            let app_local = Arc::clone(&self.app);
            let tx_local = self.event_tx.clone();
            let repaint_local = Arc::clone(&self.repaint_ctx);
            let tid_local = tab_id.to_owned();
            let revision = self.dm_history_revision;
            if !self.spawn_task(async move {
                let result = tokio::task::spawn_blocking(move || {
                    let peers = app_local.dm_history_peers_for_context(&dm_ctx)?;
                    let mut loaded = Vec::with_capacity(peers.len());
                    for peer in peers {
                        let entries = app_local
                            .dm_history_load_for_context(&dm_ctx, &peer.unique_id)
                            .unwrap_or_default();
                        loaded.push((peer, entries));
                    }
                    Ok::<_, String>(loaded)
                })
                .await
                .unwrap_or_else(|e| Err(e.to_string()));
                let _ = tx_local
                    .send(BridgeEvent::AsyncOutcome(
                        BridgeAsyncOutcome::LocalDmHistoryLoaded {
                            revision,
                            tab_id: tid_local,
                            result,
                        },
                    ))
                    .await;
                wake_repaint(&repaint_local);
            }) {
                self.dm_history_loaded_tabs.remove(tab_id);
            }
        }

        // 2. Fetch server-side private group conversations list when this specific tab is connected.
        if self
            .app
            .tab_cm_by_id(tab_id)
            .is_some_and(|cm| cm.connected())
            && self.conversations_loaded_tabs.insert(tab_id.to_owned())
        {
            let app_srv = Arc::clone(&self.app);
            let tx_srv = self.event_tx.clone();
            let repaint_srv = Arc::clone(&self.repaint_ctx);
            let tid_srv = tab_id.to_owned();
            if !self.spawn_task(async move {
                let result = app_srv
                    .conversation_for_tab(
                        &tid_srv,
                        ConversationRequest {
                            action: "list".to_owned(),
                            ..Default::default()
                        },
                    )
                    .await;
                let _ = tx_srv
                    .send(BridgeEvent::AsyncOutcome(
                        BridgeAsyncOutcome::ConversationsLoaded {
                            tab_id: tid_srv,
                            result,
                        },
                    ))
                    .await;
                wake_repaint(&repaint_srv);
            }) {
                self.conversations_loaded_tabs.remove(tab_id);
            }
        }
    }

    fn ensure_conversation_history_loaded(&mut self, tab_id: &str, conversation_id: &str) {
        let key = (tab_id.to_owned(), conversation_id.to_owned());
        if self.conversation_history_loaded.contains(&key) {
            return;
        }
        self.fetch_conversation_history(tab_id, conversation_id, 0);
    }

    pub(super) fn fetch_conversation_history(
        &mut self,
        tab_id: &str,
        conversation_id: &str,
        before_id: i64,
    ) {
        let app = Arc::clone(&self.app);
        let tx = self.event_tx.clone();
        let repaint = Arc::clone(&self.repaint_ctx);
        let tid = tab_id.to_owned();
        let cid = conversation_id.to_owned();
        let _ = self.spawn_task(async move {
            let result = app
                .conversation_for_tab(
                    &tid,
                    ConversationRequest {
                        action: "history".to_owned(),
                        id: cid.clone(),
                        before_id,
                        ..Default::default()
                    },
                )
                .await;
            let _ = tx
                .send(BridgeEvent::AsyncOutcome(
                    BridgeAsyncOutcome::ConversationHistoryLoaded {
                        tab_id: tid,
                        conversation_id: cid,
                        before_id,
                        result,
                    },
                ))
                .await;
            wake_repaint(&repaint);
        });
    }

    fn merge_local_dm_history(&mut self, tab_id: &str, peers: Vec<(DmPeer, Vec<DmEntry>)>) {
        let Some(target_idx) = self
            .ui_state
            .servers
            .iter()
            .position(|s| s.tab_id == tab_id)
        else {
            return;
        };
        for (peer, entries) in peers {
            if peer.unique_id.is_empty() {
                continue;
            }
            let dm_id = peer.unique_id.clone();
            let title = if !peer.nickname.is_empty() {
                sanitize_display_text(&peer.nickname)
            } else {
                self.ui_state.servers[target_idx]
                    .members
                    .iter()
                    .find(|m| m.unique_id == dm_id)
                    .map(|m| m.nickname.clone())
                    .unwrap_or_else(|| shorten_uid(&dm_id))
            };
            let last_preview = peer
                .last
                .as_ref()
                .map(|l| {
                    let key = ratchet_semantic_key(&l.from_unique_id, &l.client_msg_id);
                    if l.expired || self.disappearing.is_gone(&key) {
                        GONE.to_owned()
                    } else {
                        message_preview(&l.body)
                    }
                })
                .unwrap_or_default();
            let last_ts = normalize_unix_ms(peer.last_at)
                .map(format_unix_ms_timestamp)
                .unwrap_or_default();
            {
                let srv = &mut self.ui_state.servers[target_idx];
                if let Some(existing) = srv.dm_conversations.iter_mut().find(|d| d.id == dm_id) {
                    if existing.last_preview.is_empty() && !last_preview.is_empty() {
                        existing.last_preview = last_preview;
                        existing.last_timestamp = last_ts;
                    }
                    if existing.title.is_empty() || existing.title == dm_id {
                        existing.title = title.clone();
                    }
                } else {
                    srv.dm_conversations.push(DmConversationItem {
                        id: dm_id.clone(),
                        peer_uid: dm_id.clone(),
                        title: title.clone(),
                        is_group: false,
                        last_preview,
                        last_timestamp: last_ts,
                        e2ee_state: E2eeBadgeState::Encrypted,
                        ..Default::default()
                    });
                }
            }
            let scoped = self
                .scoped_messages
                .entry((tab_id.to_owned(), ChatScope::Dm(dm_id.clone())))
                .or_default();
            let mut logged = Vec::new();
            for entry in entries {
                // The archive shows the same message: whichever comes first.
                let secure = entry.protocol == RATCHET_PROTOCOL && !entry.client_msg_id.is_empty();
                let semantic = ratchet_semantic_key(&entry.from_unique_id, &entry.client_msg_id);
                let key = if entry.key.is_empty() {
                    semantic.clone()
                } else {
                    entry.key.clone()
                };
                if secure {
                    let seen = self.seen_ratchet_keys.entry(tab_id.to_owned()).or_default();
                    if !seen.insert(key.clone()) || (entry.deleted && !entry.expired) {
                        continue;
                    }
                }
                // It can have disappeared since the log was read.
                let gone = entry.expired || self.disappearing.is_gone(&semantic);
                if gone && secure {
                    self.disappearing.note_gone(semantic.clone());
                } else if !gone && !entry.is_self && entry.ttl > 0 && entry.expires_at == 0 {
                    self.disappearing.note_unseen(tab_id, &dm_id);
                }
                let sent_at_ms = normalize_unix_ms(entry.sent_at).unwrap_or(0);
                let timestamp = if sent_at_ms > 0 {
                    format_unix_ms_timestamp(sent_at_ms)
                } else {
                    String::new()
                };
                let unquotable = gone || entry.deleted || entry.redacted || entry.ttl > 0;
                let raw_body = if gone {
                    GONE.to_owned()
                } else if entry.deleted || entry.redacted {
                    "[Message deleted]".to_owned()
                } else {
                    entry.body
                };
                let (clean_text, attachments) = extract_file_attachments(&raw_body);
                let author_name = if !entry.from_nickname.is_empty() {
                    sanitize_display_text(&entry.from_nickname)
                } else if entry.is_self {
                    self.ui_state.servers[target_idx].nickname.clone()
                } else {
                    title.clone()
                };
                let msg_id = if secure {
                    let seq = self
                        .next_local_ratchet_msg_id
                        .fetch_add(1, Ordering::Relaxed);
                    LOCAL_RATCHET_MSG_ID_BASE | (seq & LOCAL_MSG_ID_SEQ_MASK)
                } else if entry.seq > 0 {
                    LOCAL_DM_HISTORY_MSG_ID_BASE
                        | (u64::try_from(entry.seq).unwrap_or(1) & LOCAL_MSG_ID_SEQ_MASK)
                } else {
                    let seq = self
                        .next_local_ratchet_msg_id
                        .fetch_add(1, Ordering::Relaxed);
                    LOCAL_DM_HISTORY_MSG_ID_BASE | (seq & LOCAL_MSG_ID_SEQ_MASK)
                };
                if !secure
                    && scoped.iter().any(|m| {
                        m.id == msg_id
                            || (sent_at_ms > 0
                                && m.sent_at_ms == sent_at_ms
                                && m.author_uid == entry.from_unique_id
                                && m.text == clean_text)
                    })
                {
                    continue;
                }
                if secure {
                    let names = vec![key, semantic, entry.client_msg_id.clone()];
                    for name in &names {
                        self.ratchet_msg_lookup
                            .entry((tab_id.to_owned(), name.clone()))
                            .or_insert_with(|| (ChatScope::Dm(dm_id.clone()), msg_id));
                    }
                    logged.push((msg_id, names));
                    if entry.is_self && !gone {
                        self.chat_tools
                            .logical_ids
                            .insert((tab_id.to_owned(), msg_id), entry.client_msg_id.clone());
                    }
                }
                if !entry.client_msg_id.is_empty() {
                    self.saved
                        .client_ids
                        .insert((tab_id.to_owned(), msg_id), entry.client_msg_id);
                }
                scoped.push(ChatMessageItem {
                    id: msg_id,
                    author_uid: entry.from_unique_id,
                    author_name: author_name.clone(),
                    author_initials: initials_of(&author_name),
                    timestamp,
                    sent_at_ms,
                    text: clean_text,
                    edited: !gone && (entry.edited || entry.edited_at > 0),
                    is_self: entry.is_self,
                    e2ee_state: if entry.enc_verified {
                        E2eeBadgeState::Encrypted
                    } else {
                        E2eeBadgeState::None
                    },
                    attachments,
                    read_only: gone || !(secure && entry.is_self),
                    unquotable,
                    ..Default::default()
                });
            }
            scoped.sort_by_key(|m| (m.sent_at_ms, m.id));
            let scope = ChatScope::Dm(dm_id);
            for (id, names) in logged {
                self.apply_waiting_ratchet_changes(target_idx, tab_id, &scope, id, names);
            }
        }
        self.refresh_active_server_messages();
    }

    pub(super) fn merge_conversations_list(
        &mut self,
        tab_id: &str,
        conversations: Vec<noxa_netproto::Conversation>,
    ) {
        let Some(target_idx) = self
            .ui_state
            .servers
            .iter()
            .position(|s| s.tab_id == tab_id)
        else {
            return;
        };
        let (_, self_uid) = self.self_ids_for_tab(tab_id, Some(tab_id));
        let app = Arc::clone(&self.app);
        let srv = &mut self.ui_state.servers[target_idx];
        for conv in conversations {
            if conv.id.is_empty() {
                continue;
            }
            // An invitation from a blocked person stays invisible.
            if conv.member(&self_uid).is_some_and(|m| m.pending) && app.is_blocked(&conv.owner) {
                srv.dm_conversations.retain(|d| {
                    let keep = d.id != conv.id;
                    if !keep {
                        srv.unread_count = srv.unread_count.saturating_sub(d.counted_unread);
                    }
                    keep
                });
                continue;
            }
            let title = if !conv.name.is_empty() {
                sanitize_display_text(&conv.name)
            } else {
                format!("Group {}", shorten_uid(&conv.id))
            };
            let member_count = u32::try_from(conv.members.len()).unwrap_or(u32::MAX);
            let unread = u32::try_from(conv.unread_count.max(0)).unwrap_or(0);
            // Whoever opens or leaves the group takes its part out of the server's
            // count, so only what was added there may be remembered.
            let before = srv.dm_conversations.iter().find(|d| d.id == conv.id);
            let (before, counted) = before.map_or((0, 0), |d| (d.unread_count, d.counted_unread));
            let counted_unread = counted
                .saturating_add(unread.saturating_sub(before))
                .min(unread);
            srv.unread_count = srv
                .unread_count
                .saturating_add(counted_unread)
                .saturating_sub(counted);
            if let Some(existing) = srv.dm_conversations.iter_mut().find(|d| d.id == conv.id) {
                existing.title = title;
                existing.is_group = true;
                existing.member_count = member_count;
                existing.unread_count = unread;
                existing.counted_unread = counted_unread;
                existing.e2ee_state = E2eeBadgeState::Encrypted;
            } else {
                srv.dm_conversations.push(DmConversationItem {
                    id: conv.id,
                    peer_uid: String::new(),
                    title,
                    is_group: true,
                    member_count,
                    unread_count: unread,
                    counted_unread,
                    e2ee_state: E2eeBadgeState::Encrypted,
                    ..Default::default()
                });
            }
        }
    }

    pub(super) fn merge_conversation_history(
        &mut self,
        tab_id: &str,
        conversation_id: &str,
        messages: Vec<ConversationMessage>,
    ) {
        let (_, self_uid) = self.self_ids_for_tab(tab_id, Some(tab_id));
        let Some(target_idx) = self
            .ui_state
            .servers
            .iter()
            .position(|s| s.tab_id == tab_id)
        else {
            return;
        };
        let member_names: HashMap<String, String> = self.ui_state.servers[target_idx]
            .members
            .iter()
            .map(|m| (m.unique_id.clone(), m.nickname.clone()))
            .collect();
        for msg in messages.iter().filter(|m| m.from_unique_id == self_uid) {
            self.text_arrived(&msg.reference);
        }
        let scoped = self
            .scoped_messages
            .entry((tab_id.to_owned(), ChatScope::Dm(conversation_id.to_owned())))
            .or_default();
        for msg in messages {
            let msg_id = u64::try_from(msg.id).unwrap_or(0);
            if msg_id == 0 || scoped.iter().any(|m| m.id == msg_id) {
                continue;
            }
            let sent_at_ms = normalize_unix_ms(msg.created_at).unwrap_or(0);
            let timestamp = if sent_at_ms > 0 {
                format_unix_ms_timestamp(sent_at_ms)
            } else {
                String::new()
            };
            let (clean_text, attachments) = extract_file_attachments(&msg.body);
            let author_name = member_names
                .get(&msg.from_unique_id)
                .cloned()
                .unwrap_or_else(|| shorten_uid(&msg.from_unique_id));
            scoped.push(ChatMessageItem {
                id: msg_id,
                author_uid: msg.from_unique_id.clone(),
                author_name: author_name.clone(),
                author_initials: initials_of(&author_name),
                timestamp,
                sent_at_ms,
                text: clean_text,
                is_self: !self_uid.is_empty() && msg.from_unique_id == self_uid,
                e2ee_state: if msg.enc_verified {
                    E2eeBadgeState::Encrypted
                } else {
                    E2eeBadgeState::Warning
                },
                attachments,
                read_only: true,
                ..Default::default()
            });
        }
        scoped.sort_by_key(|m| (m.sent_at_ms, m.id));
        self.refresh_active_server_messages();
    }
}
