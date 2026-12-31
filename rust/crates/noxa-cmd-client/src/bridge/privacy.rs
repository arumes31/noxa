//! Blocked people and hidden lobby presence.

use std::collections::HashSet;
use std::sync::Arc;

use noxa_ui::{
    BlockedPerson, ChatMessageItem, DialogState, ServerTabState, ToastTone, sanitize_display_text,
};
use serde_json::Value;

use super::chat::current_view_scope;
use super::direct_messages::item_preview;
use super::events::{BridgeAsyncOutcome, BridgeEvent, wake_repaint};
use super::helpers::{parse_json_payload, shorten_uid};
use super::{ChatScope, ClientUiBridge};

const HIDDEN_MESSAGE: &str = "Message hidden from blocked member";

fn hidden_copy(message: &ChatMessageItem) -> ChatMessageItem {
    ChatMessageItem {
        id: message.id,
        author_uid: message.author_uid.clone(),
        author_name: message.author_name.clone(),
        author_initials: message.author_initials.clone(),
        timestamp: message.timestamp.clone(),
        sent_at_ms: message.sent_at_ms,
        text: HIDDEN_MESSAGE.to_owned(),
        read_only: true,
        unquotable: true,
        ..Default::default()
    }
}

impl ClientUiBridge {
    /// Whether the user blocked `uid`. Every module asks this one function.
    pub(super) fn is_blocked(&self, uid: &str) -> bool {
        self.app.is_blocked(uid)
    }

    /// Whether a server event is something a blocked person wrote or did.
    /// Such events are dropped before any module sees them.
    pub(super) fn is_event_of_blocked(
        &self,
        origin_tab_id: Option<&str>,
        name: &str,
        payload: &Value,
    ) -> bool {
        if !matches!(
            name,
            "chat" | "chat_message" | "dm_message" | "poke" | "typing" | "conversation_typing"
        ) || self.app.blocked_users().is_empty()
        {
            return false;
        }
        let data = parse_json_payload(payload);
        let text = |key: &str| {
            data.get(key)
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        };
        let uid = text("from_unique_id")
            .or_else(|| text("author_uid"))
            .or_else(|| text("unique_id"));
        let client_id = text("from_client_id").or_else(|| text("client_id"));
        let tab_id = self.target_tab_id(origin_tab_id).unwrap_or_default();
        self.is_blocked(&self.resolve_member_uid(&tab_id, uid, client_id))
    }

    /// Applies the block list to everything on screen.
    pub(super) fn apply_privacy_view(&mut self) {
        let blocked: HashSet<String> = self.app.blocked_users().into_iter().collect();
        for srv in &mut self.ui_state.servers {
            for member in &mut srv.members {
                member.blocked =
                    !member.unique_id.is_empty() && blocked.contains(&member.unique_id);
            }
        }
        if blocked.is_empty() {
            return;
        }
        for srv in &mut self.ui_state.servers {
            for dm in &mut srv.dm_conversations {
                let last = self
                    .scoped_messages
                    .get(&(srv.tab_id.clone(), ChatScope::Dm(dm.id.clone())))
                    .and_then(|messages| messages.last());
                let author = last.map_or(dm.peer_uid.as_str(), |m| m.author_uid.as_str());
                if !dm.last_preview.is_empty() && blocked.contains(author) {
                    dm.last_preview = HIDDEN_MESSAGE.to_owned();
                }
            }
            let Some(scope) = current_view_scope(srv) else {
                continue;
            };
            let is_dm = matches!(scope, ChatScope::Dm(_));
            let hidden: HashSet<u64> = self
                .scoped_messages
                .get(&(srv.tab_id.clone(), scope))
                .into_iter()
                .flatten()
                .chain(&srv.messages)
                .filter(|m| blocked.contains(&m.author_uid))
                .map(|m| m.id)
                .collect();
            hide_messages(srv, &hidden, is_dm);
        }
    }

    pub(super) fn action_set_user_blocked(&mut self, uid: String, blocked: bool) {
        let is_self = self.ui_state.servers.iter().any(|s| {
            self.self_ids_for_tab(&s.tab_id, Some(&s.tab_id)).1 == uid
                || s.members.iter().any(|m| m.is_self && m.unique_id == uid)
        });
        if uid.is_empty() || (blocked && is_self) {
            return;
        }
        self.change_settings(|s| {
            s.blocked_users.retain(|b| *b != uid);
            if blocked {
                s.blocked_users.push(uid.clone());
            }
        });
        if self.is_blocked(&uid) != blocked {
            return; // Saving failed; the user has been told.
        }

        if blocked {
            self.forget_unread_of(&uid);
        } else {
            self.show_messages_again();
        }
        // The server lists group invitations again; those of blocked people are left out.
        for tab_id in std::mem::take(&mut self.conversations_loaded_tabs) {
            self.ensure_dm_and_conversations_loaded(&tab_id);
        }
        if self.ui_state.dialog == DialogState::BlockedPeople {
            self.list_blocked_people();
        }
        self.sync_voice_controllers();
        self.push_toast(
            "Block",
            if blocked {
                "Blocked. Chat is hidden and voice is muted for you only."
            } else {
                "Unblocked."
            },
            ToastTone::Success,
        );
    }

    fn forget_unread_of(&mut self, uid: &str) {
        let mut closed = Vec::new();
        for srv in &mut self.ui_state.servers {
            for dm in &mut srv.dm_conversations {
                if !dm.is_group && (dm.peer_uid == uid || dm.id == uid) {
                    srv.unread_count = srv.unread_count.saturating_sub(dm.unread_count);
                    dm.unread_count = 0;
                    closed.push(dm.id.clone());
                }
            }
        }
        // A group's native pop-up may show their words too.
        for ((_, scope), messages) in &self.scoped_messages {
            if let ChatScope::Dm(id) = scope
                && messages.iter().any(|m| m.author_uid == uid)
            {
                closed.push(id.clone());
            }
        }
        for id in closed {
            self.toasts.clear(&id);
        }
        self.forget_notifications_of(uid);
        self.sync_unread_tray();
    }

    fn forget_notifications_of(&mut self, uid: &str) {
        self.activity.forget_offline_of(uid);
        let pokes = std::mem::take(&mut self.ui_state.incoming_pokes);
        self.ui_state.incoming_pokes = pokes
            .into_iter()
            .filter(|p| self.resolve_member_uid(&p.tab_id, None, Some(&p.client_id)) != uid)
            .collect();
        let ui = &mut self.ui_state;
        // Entries keep `unread` after the list was opened; the newest ones count.
        let unread = ui
            .notifications
            .iter()
            .take(ui.unread_notifications as usize)
            .filter(|n| n.sender_uid == uid)
            .count();
        ui.unread_notifications = ui.unread_notifications.saturating_sub(unread as u32);
        let (removed, kept): (Vec<_>, Vec<_>) = std::mem::take(&mut ui.notifications)
            .into_iter()
            .partition(|n| n.sender_uid == uid);
        ui.notifications = kept;
        ui.toasts.retain(|t| {
            !removed
                .iter()
                .any(|n| n.title == t.title && n.body == sanitize_display_text(&t.body))
        });
    }

    /// Undoes [`Self::apply_privacy_view`]. Channel messages that arrived while
    /// their author was blocked were dropped, so channels load again.
    fn show_messages_again(&mut self) {
        let mut channels = Vec::new();
        for srv in &mut self.ui_state.servers {
            if let Some(scope) = current_view_scope(srv) {
                srv.messages = self
                    .scoped_messages
                    .get(&(srv.tab_id.clone(), scope))
                    .cloned()
                    .unwrap_or_default();
            }
            for dm in &mut srv.dm_conversations {
                if dm.last_preview == HIDDEN_MESSAGE {
                    dm.last_preview = self
                        .scoped_messages
                        .get(&(srv.tab_id.clone(), ChatScope::Dm(dm.id.clone())))
                        .and_then(|messages| messages.last())
                        .map(item_preview)
                        .unwrap_or_default();
                }
            }
            if srv.connected && srv.active_channel_id > 0 {
                channels.push((srv.tab_id.clone(), srv.active_channel_id));
            }
        }
        self.channel_history_loaded.clear();
        for (tab_id, channel_id) in channels {
            self.ensure_channel_history_loaded(&tab_id, channel_id);
        }
    }

    pub(super) fn action_open_blocked_people(&mut self) {
        self.list_blocked_people();
        self.ui_state.blocked_people_return_to_settings =
            self.ui_state.dialog == DialogState::Settings;
        self.ui_state.dialog = DialogState::BlockedPeople;
    }

    fn list_blocked_people(&mut self) {
        let settings = self.app.get_settings();
        let servers = &self.ui_state.servers;
        let name_of = |uid: &str| {
            let member = servers
                .iter()
                .flat_map(|s| &s.members)
                .find(|m| m.unique_id == uid)
                .map(|m| m.nickname.clone());
            let contact = || {
                let c = settings.contacts.iter().find(|c| c.unique_id == uid)?;
                Some(c.label.clone())
                    .filter(|l| !l.is_empty())
                    .or_else(|| c.nick_history.last().cloned())
            };
            let conversation = || {
                servers
                    .iter()
                    .flat_map(|s| &s.dm_conversations)
                    .find(|d| !d.is_group && d.peer_uid == uid)
                    .map(|d| d.title.clone())
            };
            member
                .filter(|n| !n.is_empty())
                .or_else(contact)
                .or_else(conversation)
                .unwrap_or_else(|| shorten_uid(uid))
        };
        let people = settings
            .blocked_users
            .iter()
            .map(|uid| BlockedPerson {
                unique_id: uid.clone(),
                name: sanitize_display_text(&name_of(uid)),
            })
            .collect();
        self.ui_state.blocked_people = people;
    }

    /// Tells every connected server whether the user hides in the lobby.
    /// Servers that already know the current choice get no request.
    pub(super) fn sync_lobby_privacy(&mut self) {
        let app = Arc::clone(&self.app);
        let tx = self.event_tx.clone();
        let repaint = Arc::clone(&self.repaint_ctx);
        let _ = self.spawn_task(async move {
            let result = loop {
                let hidden = app.get_settings().hide_lobby_presence;
                let result =
                    noxa_client::runtime::apply_lobby_privacy_many(&app.all_tab_managers(), hidden)
                        .await;
                // The choice may have changed again while the servers answered.
                if app.get_settings().hide_lobby_presence == hidden {
                    break result;
                }
            };
            if let Err(errors) = result {
                let _ = tx
                    .send(BridgeEvent::AsyncOutcome(
                        BridgeAsyncOutcome::MutationNotice {
                            title: "Lobby presence".to_owned(),
                            result: Err(errors.join("; ")),
                        },
                    ))
                    .await;
                wake_repaint(&repaint);
            }
        });
    }
}

/// Direct conversations keep a placeholder so that replies stay readable;
/// channels leave the messages out.
fn hide_messages(srv: &mut ServerTabState, hidden: &HashSet<u64>, is_dm: bool) {
    if hidden.is_empty() {
        return;
    }
    if srv
        .reply_to
        .as_ref()
        .is_some_and(|r| hidden.contains(&r.message_id))
    {
        srv.reply_to = None;
    }
    if !is_dm {
        srv.messages.retain(|m| !hidden.contains(&m.id));
    }
    for message in &mut srv.messages {
        if hidden.contains(&message.id) {
            *message = hidden_copy(message);
        } else if let Some(reply) = message.reply_to.as_mut()
            && hidden.contains(&reply.message_id)
        {
            reply.excerpt = HIDDEN_MESSAGE.to_owned();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bridge::BridgeConfig;
    use crate::host::HeadlessWindowHost;

    #[tokio::test]
    async fn a_reply_never_quotes_a_blocked_person() {
        let host = Arc::new(HeadlessWindowHost::default());
        let mut bridge = ClientUiBridge::new(BridgeConfig::with_host(host));
        let message = ChatMessageItem {
            id: 7,
            author_uid: "eve".to_owned(),
            text: "her words".to_owned(),
            ..Default::default()
        };
        bridge
            .scoped_messages
            .insert(("a".to_owned(), ChatScope::Channel(1)), vec![message]);
        for blocked in [false, true] {
            bridge.action_set_user_blocked("eve".to_owned(), blocked);
            let quote = bridge.quotable_message("a", ChatScope::Channel(1), 7);
            assert_eq!(quote.is_none(), blocked);
        }
        bridge.shutdown().await;
    }
}
