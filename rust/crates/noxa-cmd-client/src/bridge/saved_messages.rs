//! Bookmarked messages and the jump to one message (`message-tools.js`).

use std::collections::HashMap;

use noxa_client::app::{SavedMessageReference, SavedMessageRequest};
use noxa_netproto::DiscussionRequest;
use noxa_ui::{ComposerScope, DialogState, OlderMessages, ServerTabState, ToastTone};

use super::chat::current_view_scope;
use super::events::{
    LOCAL_DM_HISTORY_MSG_ID_BASE, LOCAL_MSG_ID_SEQ_MASK, LOCAL_RATCHET_MSG_ID_BASE,
};
use super::helpers::shorten_uid;
use super::{ChatScope, ClientUiBridge};

/// shortcut: a jump looks at most this many pages back, use the history
/// window around a message when older bookmarks matter.
pub(super) const JUMP_PAGES: u32 = 40;

#[derive(Debug, Default)]
pub(super) struct SavedMessages {
    /// Bookmarks of each connected tab, read once.
    refs: HashMap<String, Vec<SavedMessageReference>>,
    /// The ID both sides know a direct message by.
    pub(super) client_ids: HashMap<(String, u64), String>,
    jump: Option<Jump>,
}

#[derive(Debug)]
struct Jump {
    tab_id: String,
    scope: ChatScope,
    to: SavedMessageReference,
    pages: u32,
}

impl SavedMessages {
    pub(super) fn forget_refs(&mut self, tab_id: &str) {
        self.refs.remove(tab_id);
    }

    pub(super) fn forget_tab(&mut self, tab_id: &str) {
        self.forget_refs(tab_id);
        self.client_ids.retain(|(tab, _), _| tab != tab_id);
        self.jump.take_if(|jump| jump.tab_id == tab_id);
    }

    /// Reference to a shown message; `None` when nothing lasting names it.
    fn reference(
        &self,
        tab_id: &str,
        scope: &ChatScope,
        is_group: bool,
        msg_id: u64,
    ) -> Option<SavedMessageReference> {
        let mut to = SavedMessageReference::default();
        match scope {
            ChatScope::Dm(peer) if !is_group => {
                to.kind = "dm".to_owned();
                to.peer_id.clone_from(peer);
                if let Some(id) = self.client_ids.get(&(tab_id.to_owned(), msg_id)) {
                    to.client_message_id.clone_from(id);
                }
                if msg_id & !LOCAL_MSG_ID_SEQ_MASK == LOCAL_DM_HISTORY_MSG_ID_BASE {
                    to.local_seq = i64::try_from(msg_id & LOCAL_MSG_ID_SEQ_MASK).ok()?;
                }
            }
            _ if msg_id >= LOCAL_RATCHET_MSG_ID_BASE => return None,
            ChatScope::Dm(group) => {
                to.kind = "group".to_owned();
                to.group_id.clone_from(group);
                to.message_id = i64::try_from(msg_id).ok()?;
            }
            ChatScope::Channel(id) => {
                to.kind = "channel".to_owned();
                to.channel_id = *id;
                to.message_id = i64::try_from(msg_id).ok()?;
            }
        }
        to.valid().then_some(to)
    }
}

fn is_group(srv: &ServerTabState, scope: &ChatScope) -> bool {
    matches!(scope, ChatScope::Dm(id)
        if srv.dm_conversations.iter().any(|dm| dm.is_group && dm.id == *id))
}

/// "name · Message id", as the list shows it (`messages.reference`).
fn reference_label(srv: &ServerTabState, to: &SavedMessageReference) -> String {
    let channel = |id: i64| match srv.channels.iter().find(|c| c.id == id) {
        Some(channel) => channel.name.clone(),
        None if id == 0 => "Server".to_owned(),
        None => format!("#{id}"),
    };
    let chat = |id: &str| {
        srv.dm_conversations
            .iter()
            .find(|dm| dm.id == id)
            .map_or_else(|| shorten_uid(id), |dm| dm.title.clone())
    };
    let name = match to.kind.as_str() {
        "dm" => chat(&to.peer_id),
        "group" => chat(&to.group_id),
        "thread" => format!("{} / {}", channel(to.channel_id), to.thread_id),
        _ => channel(to.channel_id),
    };
    let id = if to.kind != "dm" {
        to.message_id.to_string()
    } else if to.local_seq > 0 {
        to.local_seq.to_string()
    } else {
        shorten_uid(&to.client_message_id)
    };
    noxa_ui::sanitize_display_text(&format!("{name} · Message {id}"))
}

impl ClientUiBridge {
    fn change_saved_messages(
        &mut self,
        tab_id: &str,
        action: &str,
        reference: SavedMessageReference,
    ) -> Result<(), String> {
        let dm_owner = (reference.kind == "dm")
            .then(|| self.app.dm_history_context_for_tab(tab_id))
            .transpose()?;
        let request = SavedMessageRequest {
            action: action.to_owned(),
            reference,
            dm_owner,
        };
        let result = self.app.saved_messages_for_tab(tab_id, request)?;
        self.saved.refs.insert(tab_id.to_owned(), result.references);
        self.list_saved_messages();
        self.refresh_active_server_messages();
        Ok(())
    }

    /// Marks the bookmarked ones of the messages that are about to be shown.
    pub(super) fn mark_saved_messages(&mut self) {
        let Some(srv) = self.ui_state.active_server() else {
            return;
        };
        let (tab_id, connected) = (srv.tab_id.clone(), srv.connected);
        if connected && !self.saved.refs.contains_key(&tab_id) {
            let list = SavedMessageRequest {
                action: "list".to_owned(),
                ..Default::default()
            };
            let refs = match self.app.saved_messages_for_tab(&tab_id, list) {
                Ok(result) => result.references,
                Err(error) => {
                    tracing::debug!(%error, "reading the saved messages failed");
                    return;
                }
            };
            self.saved.refs.insert(tab_id.clone(), refs);
        }
        let saved = &self.saved;
        let refs = saved.refs.get(&tab_id).map_or(&[][..], Vec::as_slice);
        let Some(srv) = self.ui_state.active_server_mut() else {
            return;
        };
        let Some(scope) = current_view_scope(srv) else {
            return;
        };
        let group = is_group(srv, &scope);
        for msg in &mut srv.messages {
            msg.saved = !refs.is_empty()
                && saved
                    .reference(&tab_id, &scope, group, msg.id)
                    .is_some_and(|this| refs.iter().any(|r| r.same(&this)));
        }
    }

    pub(super) fn action_toggle_save_message(&mut self, msg_id: u64) {
        let Some(srv) = self.ui_state.active_server() else {
            return;
        };
        let tab_id = srv.tab_id.clone();
        let Some(scope) = current_view_scope(srv) else {
            return;
        };
        let remove = srv.messages.iter().any(|m| m.id == msg_id && m.saved);
        let reference = self
            .saved
            .reference(&tab_id, &scope, is_group(srv, &scope), msg_id);
        let Some(reference) = reference else {
            let text = "This message has no lasting number yet. Try again after the next start.";
            self.push_answer_toast("Message not saved", text, ToastTone::Warn);
            return;
        };
        let action = if remove { "remove" } else { "save" };
        match self.change_saved_messages(&tab_id, action, reference) {
            Ok(()) if remove => {}
            Ok(()) => self.push_answer_toast(
                "Saved messages",
                "Message saved privately",
                ToastTone::Success,
            ),
            Err(error) => {
                self.push_answer_toast("Saved messages", &error, ToastTone::Error);
            }
        }
    }

    pub(super) fn action_open_saved_messages(&mut self) {
        self.mark_saved_messages();
        self.list_saved_messages();
        self.ui_state.dialog = DialogState::SavedMessages { collection: None };
    }

    fn list_saved_messages(&mut self) {
        self.ui_state.saved_messages = self
            .ui_state
            .active_server()
            .and_then(|srv| {
                let refs = self.saved.refs.get(&srv.tab_id)?;
                let rows = refs.iter().map(|r| (reference_label(srv, r), r.clone()));
                Some(rows.collect())
            })
            .unwrap_or_default();
    }

    /// Moves a bookmark to another collection or removes it.
    pub(super) fn action_edit_saved_message(
        &mut self,
        action: &str,
        reference: SavedMessageReference,
    ) {
        let tab_id = self.active_tab_id();
        if let Err(error) = self.change_saved_messages(&tab_id, action, reference) {
            self.push_answer_toast("Saved messages", &error, ToastTone::Error);
        }
    }

    pub(super) fn jump_to_message(&mut self, to: SavedMessageReference) {
        self.ui_state.dialog = DialogState::None;
        let tab_id = self.active_tab_id();
        let scope = match to.kind.as_str() {
            "dm" => ChatScope::Dm(to.peer_id.clone()),
            "group" => ChatScope::Dm(to.group_id.clone()),
            "thread" => {
                self.action_select_channel(to.channel_id);
                self.open_thread(DiscussionRequest {
                    action: "get".to_owned(),
                    channel_id: to.channel_id,
                    thread_id: to.thread_id,
                    ..Default::default()
                });
                return;
            }
            _ => ChatScope::Channel(to.channel_id),
        };
        if let Some(srv) = self.ui_state.active_server_mut() {
            srv.chat_search_open = false;
            srv.chat_search_query.clear();
        }
        self.saved.jump = Some(Jump {
            tab_id,
            scope: scope.clone(),
            to,
            pages: JUMP_PAGES,
        });
        match scope {
            ChatScope::Channel(0) => {
                if let Some(srv) = self.ui_state.active_server_mut() {
                    srv.center_mode = noxa_ui::CenterViewMode::ChannelChat;
                    srv.composer_scope = ComposerScope::Server;
                }
                self.refresh_active_server_messages();
                let tab_id = self.active_tab_id();
                self.ensure_channel_history_loaded(&tab_id, 0);
            }
            ChatScope::Channel(id) => self.action_select_channel(id),
            ChatScope::Dm(id) => self.action_select_dm_conversation(id),
        }
    }

    /// Goes on with a jump: shows the message, or loads the page before.
    pub(super) fn continue_jump(&mut self) {
        let Some(jump) = self.saved.jump.take() else {
            return;
        };
        let Some(srv) = self.ui_state.active_server_mut() else {
            return;
        };
        if srv.tab_id != jump.tab_id || current_view_scope(srv).as_ref() != Some(&jump.scope) {
            return; // the user went elsewhere
        }
        let group = is_group(srv, &jump.scope);
        let found = srv.messages.iter().rev().find(|m| {
            self.saved
                .reference(&jump.tab_id, &jump.scope, group, m.id)
                .is_some_and(|this| jump.to.same(&this))
        });
        if let Some(msg) = found {
            srv.highlighted_msg_id = Some(msg.id);
            return;
        }
        match srv.older_messages {
            OlderMessages::More if jump.pages > 0 => {
                let pages = jump.pages - 1;
                self.saved.jump = Some(Jump { pages, ..jump });
                self.action_load_older_messages();
            }
            OlderMessages::Loading => self.saved.jump = Some(jump),
            OlderMessages::Unknown if srv.connected => self.saved.jump = Some(jump),
            _ => self.push_answer_toast(
                "Message not found",
                "It was deleted, is too old, or you can no longer see it.",
                ToastTone::Info,
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use noxa_ui::{CenterViewMode, ChatMessageItem};

    #[test]
    fn references_name_only_lasting_messages() {
        let mut saved = SavedMessages::default();
        let channel = saved
            .reference("a", &ChatScope::Channel(3), false, 9)
            .unwrap();
        assert_eq!((channel.kind.as_str(), channel.message_id), ("channel", 9));
        let group = ChatScope::Dm("g".to_owned());
        assert_eq!(saved.reference("a", &group, true, 9).unwrap().group_id, "g");
        let live = LOCAL_RATCHET_MSG_ID_BASE | 4;
        assert_eq!(saved.reference("a", &group, true, live), None);

        // The same private message before and after a restart.
        let peer = ChatScope::Dm("bob".to_owned());
        assert_eq!(saved.reference("a", &peer, false, live), None);
        let stored = LOCAL_DM_HISTORY_MSG_ID_BASE | 12;
        for id in [live, stored] {
            saved
                .client_ids
                .insert(("a".to_owned(), id), "x1".to_owned());
        }
        let before = saved.reference("a", &peer, false, live).unwrap();
        let after = saved.reference("a", &peer, false, stored).unwrap();
        assert!(before.same(&after));
        assert_eq!(after.local_seq, 12);
    }

    #[test]
    fn a_jump_waits_for_the_page_with_the_message() {
        let host = std::sync::Arc::new(crate::host::HeadlessWindowHost::default());
        let mut bridge = ClientUiBridge::new(crate::bridge::BridgeConfig::with_host(host));
        bridge.ui_state.servers = vec![ServerTabState {
            tab_id: "a".to_owned(),
            connected: true,
            active_channel_id: 1,
            center_mode: CenterViewMode::ChannelChat,
            ..Default::default()
        }];
        bridge.ui_state.active_server_idx = 0;
        bridge.ui_state.toasts.clear();
        let key = ("a".to_owned(), ChatScope::Channel(1));
        bridge
            .older_messages
            .insert(key.clone(), OlderMessages::Loading);
        let target = |message_id| SavedMessageReference {
            kind: "channel".to_owned(),
            channel_id: 1,
            message_id,
            ..Default::default()
        };
        bridge.jump_to_message(target(5));
        let mark = |b: &ClientUiBridge| b.ui_state.active_server().unwrap().highlighted_msg_id;
        assert_eq!(mark(&bridge), None);

        let msg = ChatMessageItem {
            id: 5,
            ..Default::default()
        };
        bridge.scoped_messages.insert(key.clone(), vec![msg]);
        bridge.older_messages.insert(key, OlderMessages::None);
        bridge.refresh_active_server_messages();
        assert_eq!(mark(&bridge), Some(5));
        assert!(bridge.ui_state.toasts.is_empty());

        bridge.jump_to_message(target(4));
        assert_eq!(bridge.ui_state.toasts[0].title, "Message not found");
    }
}
