//! Server tab lifecycle and tab / `ConnManager` lookup.

use std::sync::Arc;

use noxa_client::app::TabInfo;
use noxa_ui::{ServerTabState, sanitize_display_text};
use serde_json::Value;
use zeroize::Zeroize as _;

use super::ClientUiBridge;
use super::helpers::shorten_uid;
use super::presence::Presence;

pub(super) fn extract_payload_tab_id(payload: &Value) -> Option<String> {
    let from_obj = |v: &Value| {
        v.get("tab_id")
            .or_else(|| v.get("tabId"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    };
    if let Some(tid) = from_obj(payload) {
        return Some(tid);
    }
    if let Value::String(s) = payload
        && s.starts_with('{')
        && let Ok(parsed) = serde_json::from_str::<Value>(s)
    {
        return from_obj(&parsed);
    }
    None
}

impl ClientUiBridge {
    pub(super) fn event_tab_activated(&mut self, payload: &Value) {
        if let Some(tab_id) = payload
            .as_str()
            .or_else(|| payload.get("tab_id").and_then(Value::as_str))
            && let Some(idx) = self
                .ui_state
                .servers
                .iter()
                .position(|s| s.tab_id == tab_id)
        {
            if self.ui_state.active_server_idx != idx {
                self.ui_state.settings_draft.clear_linked_devices();
            }
            self.ui_state.active_server_idx = idx;
            if self.ui_state.login.rules_prompt.is_none()
                && self.ui_state.login.tofu_prompt.is_none()
            {
                self.ui_state.show_login = false;
            }
            if let Some(srv) = self.ui_state.servers.get_mut(idx) {
                srv.clear_unread();
            }
            self.sync_unread_tray();
            self.sync_voice_controllers();
        }
    }

    pub(super) fn event_tab_closed(&mut self, payload: &Value) {
        if let Some(tab_id) = payload.as_str() {
            self.record_closed_tab(tab_id);
            if let Some(ref hooks) = self.e2ee_hooks {
                hooks.close_tab_nonblocking(tab_id);
            }
            self.seen_ratchet_keys.remove(tab_id);
            self.ratchet_msg_lookup.retain(|(tid, _), _| tid != tab_id);
            self.unreadable_lines.retain(|(tid, _), _| tid != tab_id);
            self.pending_ratchet_changes
                .retain(|(tid, _), _| tid != tab_id);
            if let Some(idx) = self
                .ui_state
                .servers
                .iter()
                .position(|s| s.tab_id == tab_id)
            {
                let _ = self.remove_server_tab(idx);
                self.sync_unread_tray();
                self.sync_voice_controllers();
            } else {
                self.ui_state.settings_draft.clear_linked_devices();
            }
        }
    }

    pub(super) fn event_tab_reset(&mut self, origin_tab_id: Option<&str>, payload: &Value) {
        self.ui_state.login.rules_prompt = None;
        self.rules_prompt_tab_id = None;
        if let Some(tid) = payload.as_str().filter(|s| !s.is_empty()).or(origin_tab_id) {
            let known = self.ui_state.servers.iter().any(|s| s.tab_id == tid);
            self.replaying_tabs.insert(tid.to_owned());
            self.cues
                .presence
                .insert(tid.to_owned(), Presence::replaying(!known));
            self.clear_speech();
        }
        if let Some(tab_id) = payload.as_str()
            && !tab_id.is_empty()
            && !self.closed_tab_ids.contains(tab_id)
        {
            if let Some(idx) = self
                .ui_state
                .servers
                .iter()
                .position(|s| s.tab_id == tab_id)
            {
                self.ui_state.active_server_idx = idx;
            } else {
                let label = if !self.ui_state.login.addr.is_empty() {
                    sanitize_display_text(&self.ui_state.login.addr)
                } else {
                    "noXa".to_owned()
                };
                self.ui_state.servers.push(ServerTabState {
                    tab_id: tab_id.to_owned(),
                    label,
                    addr: self.ui_state.login.addr.clone(),
                    nickname: self.ui_state.login.nickname.clone(),
                    connected: true,
                    ..Default::default()
                });
                self.ui_state.active_server_idx = self.ui_state.servers.len() - 1;
            }
        }
    }

    pub(super) fn event_tab_identity(&mut self, payload: &Value) {
        if let Some(uid) = payload.get("identity_uid").and_then(Value::as_str) {
            self.ui_state.settings_draft.identity_uid = uid.to_owned();
            self.ui_state.login.identity_uid_short = shorten_uid(uid);
        }
    }

    pub(super) fn event_tab_replay_done(&mut self, origin_tab_id: Option<&str>, payload: &Value) {
        if let Some(tid) = payload.as_str().filter(|s| !s.is_empty()).or(origin_tab_id) {
            self.replaying_tabs.remove(tid);
            self.finish_replay(tid);
        } else {
            for tid in std::mem::take(&mut self.replaying_tabs) {
                self.finish_replay(&tid);
            }
        }
    }

    fn finish_replay(&mut self, tab_id: &str) {
        let news = self.presence_mut(tab_id).replay_done();
        self.announce_presence(tab_id, news);
    }

    pub(super) fn project_tab_update(&mut self, payload: &Value) {
        let Ok(tabs) = serde_json::from_value::<Vec<TabInfo>>(payload.clone()) else {
            return;
        };
        let mut next_servers = Vec::with_capacity(tabs.len());
        let mut active_idx = 0usize;
        for (i, t) in tabs.into_iter().enumerate() {
            if t.active {
                active_idx = i;
            }
            let existing = self
                .ui_state
                .servers
                .iter()
                .find(|s| s.tab_id == t.id)
                .cloned();
            let mut srv = existing.unwrap_or_else(|| ServerTabState {
                tab_id: t.id.clone(),
                label: if !t.display_name.is_empty() {
                    sanitize_display_text(&t.display_name)
                } else {
                    sanitize_display_text(&t.addr)
                },
                addr: t.addr.clone(),
                nickname: t.nickname.clone(),
                ..Default::default()
            });
            srv.addr = t.addr;
            srv.nickname = t.nickname;
            srv.connected = t.connected;
            // The core counts chat messages only, not those of groups.
            let groups = srv.dm_conversations.iter().filter(|d| d.is_group);
            let groups = groups.fold(0, |n: u32, d| n.saturating_add(d.counted_unread));
            srv.unread_count = u32::try_from(t.unread)
                .unwrap_or(u32::MAX)
                .saturating_add(groups);
            srv.has_mention = t.mentions > 0;
            next_servers.push(srv);
        }
        self.ui_state.servers = next_servers;
        if self.ui_state.servers.is_empty() {
            self.ui_state.active_server_idx = 0;
            self.ui_state.show_login = true;
        } else {
            self.ui_state.active_server_idx = active_idx.min(self.ui_state.servers.len() - 1);
        }
        self.sync_unread_tray();
    }

    pub(super) fn action_select_server_tab(&mut self, idx: usize) {
        if let Some(srv) = self.ui_state.servers.get_mut(idx) {
            let tab_id = srv.tab_id.clone();
            let active_ch = srv.active_channel_id;
            srv.clear_unread();
            self.ui_state.active_server_idx = idx;
            self.ui_state.settings_draft.clear_linked_devices();
            self.clear_admin_panel_tab_data();
            self.pending_connect = None;
            self.ui_state.login.password.zeroize();
            self.ui_state.login.tofu_prompt = None;
            self.ui_state.login.rules_prompt = None;
            self.rules_prompt_tab_id = None;
            self.ui_state.show_login = false;
            self.app.set_active_tab(&tab_id);
            self.sync_unread_tray();
            self.sync_voice_controllers();
            if self.app.connected() && !tab_id.is_empty() {
                if active_ch > 0 {
                    self.ensure_channel_history_loaded(&tab_id, active_ch);
                }
                self.ensure_dm_and_conversations_loaded(&tab_id);
            }
        }
    }

    pub(super) fn action_close_server_tab(&mut self, idx: usize) {
        if let Some((removed, detached_mgr)) = self.remove_server_tab_detached(idx) {
            let tab_id = removed.tab_id;
            self.record_closed_tab(&tab_id);
            let app = Arc::clone(&self.app);
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                self.in_flight_tasks.push(handle.spawn(async move {
                    app.disconnect_tab(&tab_id).await;
                    if let Some(mgr) = detached_mgr {
                        let _ = tokio::task::spawn_blocking(move || mgr.close()).await;
                    }
                }));
            } else if let Some(mgr) = detached_mgr {
                mgr.close();
            }
            self.sync_unread_tray();
            self.sync_voice_controllers();
        }
    }

    pub(super) fn action_open_add_server(&mut self) {
        self.pending_connect = None;
        self.pending_invite = None;
        self.ui_state.login.password.zeroize();
        self.ui_state.login.server_password.zeroize();
        self.ui_state.show_login = true;
        self.ui_state.login.error = None;
        self.ui_state.login.error_field = None;
        self.ui_state.login.tofu_prompt = None;
        if let Some(rules) = self.ui_state.login.rules_prompt.take() {
            self.parked_rules = Some(rules);
        }
    }

    /// Going back from the form for another server returns to the rules the
    /// open server still waits for. Every other way there replays them.
    pub(super) fn restore_parked_rules(&mut self) {
        if self.ui_state.show_login {
            return;
        }
        let Some(rules) = self.parked_rules.take() else {
            return;
        };
        let waiting = self
            .ui_state
            .active_server()
            .is_some_and(|s| s.connected && Some(&s.tab_id) == self.rules_prompt_tab_id.as_ref());
        if waiting && self.ui_state.login.rules_prompt.is_none() {
            self.ui_state.login.rules_prompt = Some(rules);
            self.ui_state.show_login = true;
        }
    }

    pub(super) fn tab_or_active_cm(&self, tab_id: &str) -> Option<Arc<noxa_client::ConnManager>> {
        if !tab_id.is_empty() {
            self.app.tab_cm_by_id(tab_id).or_else(|| self.app.cm_load())
        } else {
            self.app.cm_load()
        }
    }

    fn remove_server_tab(&mut self, idx: usize) -> Option<ServerTabState> {
        let (removed, detached_mgr) = self.remove_server_tab_detached(idx)?;
        if let Some(mgr) = detached_mgr {
            if let Ok(rt) = tokio::runtime::Handle::try_current() {
                rt.spawn_blocking(move || mgr.close());
            } else {
                mgr.close();
            }
        }
        Some(removed)
    }

    fn remove_server_tab_detached(
        &mut self,
        idx: usize,
    ) -> Option<(
        ServerTabState,
        Option<Arc<noxa_client::ratchet::RatchetSessionManager>>,
    )> {
        if idx >= self.ui_state.servers.len() {
            return None;
        }
        let removed = self.ui_state.servers.remove(idx);
        self.close_chat_tools(&removed.tab_id);
        let detached_mgr = self
            .e2ee_hooks
            .as_ref()
            .and_then(|hooks| hooks.detach_tab(&removed.tab_id));
        self.scoped_messages
            .retain(|(tid, _), _| tid != &removed.tab_id);
        self.own_roles.remove(&removed.tab_id);
        self.subscriptions_asked
            .retain(|(tid, _)| tid != &removed.tab_id);
        self.message_rights_asked
            .retain(|(tid, _), _| tid != &removed.tab_id);
        self.older_messages
            .retain(|(tid, _), _| tid != &removed.tab_id);
        self.saved.forget_tab(&removed.tab_id);
        self.pins.retain(|(tid, _), _| tid != &removed.tab_id);
        self.channel_history_loaded
            .retain(|(tid, _)| tid != &removed.tab_id);
        self.channel_history_in_flight
            .retain(|(tid, _)| tid != &removed.tab_id);
        self.dm_history_loaded_tabs.remove(&removed.tab_id);
        self.conversations_loaded_tabs.remove(&removed.tab_id);
        self.poll_in_flight
            .retain(|(tid, _), _| tid != &removed.tab_id);
        self.conversation_history_loaded
            .retain(|(tid, _)| tid != &removed.tab_id);
        self.replaying_tabs.remove(&removed.tab_id);
        self.cues.forget_tab(&removed.tab_id);
        self.activity.forget_tab(&removed.tab_id);
        self.pre_deafen_muted.remove(&removed.tab_id);
        self.tab_muted_fallback.remove(&removed.tab_id);
        self.cancel_tab_reconnect(&removed.tab_id);
        self.reconnect_disabled_tabs.remove(&removed.tab_id);
        self.in_flight_reconnect_creds.remove(&removed.tab_id);
        if self
            .pending_reconnect_tofu
            .as_ref()
            .is_some_and(|p| p.tab_id == removed.tab_id)
        {
            self.pending_reconnect_tofu = None;
        }
        self.shutdown_jitter_by_tab.remove(&removed.tab_id);
        self.invite_url_cache
            .retain(|(tid, _), _| tid != &removed.tab_id);
        if idx == self.ui_state.active_server_idx
            || self.admin_roles_tab_id.as_deref() == Some(removed.tab_id.as_str())
            || self.admin_panel_tab_id.as_deref() == Some(removed.tab_id.as_str())
        {
            self.clear_admin_panel_tab_data();
            self.admin_panel_tab_id = None;
        }
        self.seen_ratchet_keys.remove(&removed.tab_id);
        self.ratchet_msg_lookup
            .retain(|(tid, _), _| tid != &removed.tab_id);
        self.unreadable_lines
            .retain(|(tid, _), _| tid != &removed.tab_id);
        self.pending_ratchet_changes
            .retain(|(tid, _), _| tid != &removed.tab_id);
        self.client_id_to_uid.remove(&removed.tab_id);
        self.role_policy_revision.remove(&removed.tab_id);
        self.server_roles_by_tab.remove(&removed.tab_id);
        self.committed_voice.remove(&removed.tab_id);
        self.voice_seq_by_tab.remove(&removed.tab_id);
        self.latest_send_seq_by_tab.remove(&removed.tab_id);
        self.ui_state.settings_draft.clear_linked_devices();
        if self.rules_prompt_tab_id.as_deref() == Some(removed.tab_id.as_str()) {
            self.rules_prompt_tab_id = None;
            self.ui_state.login.rules_prompt = None;
        }

        if self.ui_state.servers.is_empty() {
            self.ui_state.active_server_idx = 0;
            self.ui_state.show_login = true;
            self.tray.set_connected(false);
        } else if idx < self.ui_state.active_server_idx {
            self.ui_state.active_server_idx -= 1;
        } else if self.ui_state.active_server_idx >= self.ui_state.servers.len() {
            self.ui_state.active_server_idx = self.ui_state.servers.len() - 1;
        }
        if let Some(active) = self.ui_state.active_server() {
            self.app.set_active_tab(&active.tab_id);
        }
        Some((removed, detached_mgr))
    }

    fn record_closed_tab(&mut self, tab_id: &str) {
        if tab_id.is_empty() {
            return;
        }
        if self.closed_tab_ids.insert(tab_id.to_owned()) {
            self.closed_tab_order.push_back(tab_id.to_owned());
            while self.closed_tab_order.len() > 256 {
                if let Some(evicted) = self.closed_tab_order.pop_front() {
                    self.closed_tab_ids.remove(&evicted);
                }
            }
        }
    }

    pub(super) fn resolve_target_tab_idx(&self, origin_tab_id: Option<&str>) -> Option<usize> {
        if let Some(tid) = origin_tab_id.filter(|s| !s.is_empty()) {
            self.ui_state.servers.iter().position(|s| s.tab_id == tid)
        } else if !self.ui_state.servers.is_empty() {
            Some(
                self.ui_state
                    .active_server_idx
                    .min(self.ui_state.servers.len() - 1),
            )
        } else {
            None
        }
    }

    pub(super) fn target_tab_id(&self, origin_tab_id: Option<&str>) -> Option<String> {
        self.resolve_target_tab_idx(origin_tab_id)
            .and_then(|idx| self.ui_state.servers.get(idx).map(|s| s.tab_id.clone()))
    }

    pub(super) fn cm_for_origin(
        &self,
        origin_tab_id: Option<&str>,
    ) -> Option<Arc<noxa_client::ConnManager>> {
        if let Some(tid) = origin_tab_id.filter(|s| !s.is_empty()) {
            self.app.tab_cm_by_id(tid)
        } else {
            self.app.cm_load()
        }
    }

    pub(super) fn cm_for_tab(
        &self,
        tab_id: &str,
        origin_tab_id: Option<&str>,
    ) -> Option<Arc<noxa_client::ConnManager>> {
        if !tab_id.is_empty() {
            self.app.tab_cm_by_id(tab_id).or_else(|| {
                if origin_tab_id.is_none() {
                    self.app.cm_load()
                } else {
                    None
                }
            })
        } else if origin_tab_id.is_none() {
            self.app.cm_load()
        } else {
            None
        }
    }

    pub(super) fn self_ids_for_tab(
        &self,
        tab_id: &str,
        origin_tab_id: Option<&str>,
    ) -> (String, String) {
        let (mut cid, mut uid) = if let Some(cm) = self.cm_for_tab(tab_id, origin_tab_id) {
            let snap = cm.session_snapshot();
            let uid = if !snap.unique_id.is_empty() {
                snap.unique_id
            } else {
                self.app.identity_uid()
            };
            (snap.client_id, uid)
        } else {
            (self.app.client_id(), self.app.identity_uid())
        };
        if uid.is_empty() {
            uid = self.ui_state.settings_draft.identity_uid.clone();
        }
        // The session is gone after a disconnect; the last roster still knows.
        if cid.is_empty()
            && let Some(presence) = self.cues.presence.get(tab_id)
        {
            cid.clone_from(&presence.self_id);
        }
        (cid, uid)
    }

    pub(super) fn ensure_active_server_mut(&mut self) -> &mut ServerTabState {
        if self.ui_state.servers.is_empty() {
            let tab_id = self
                .app
                .list_tabs()
                .into_iter()
                .find(|t| t.active)
                .map(|t| t.id)
                .unwrap_or_else(|| "tab-1".to_owned());
            let label = if !self.ui_state.login.addr.is_empty() {
                sanitize_display_text(&self.ui_state.login.addr)
            } else {
                "noXa".to_owned()
            };
            self.ui_state.servers.push(ServerTabState {
                tab_id,
                label,
                addr: self.ui_state.login.addr.clone(),
                nickname: self.ui_state.login.nickname.clone(),
                connected: true,
                ..Default::default()
            });
            self.ui_state.active_server_idx = 0;
        }
        let idx = self
            .ui_state
            .active_server_idx
            .min(self.ui_state.servers.len() - 1);
        &mut self.ui_state.servers[idx]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    use crate::bridge::BridgeConfig;
    use crate::host::HeadlessWindowHost;

    #[tokio::test]
    async fn closing_a_tab_forgets_its_loaded_conversations_only() {
        let host = Arc::new(HeadlessWindowHost::default());
        let mut bridge = ClientUiBridge::new(BridgeConfig::with_host(host));
        for tab in ["a", "b"] {
            bridge.ui_state.servers.push(ServerTabState {
                tab_id: tab.to_owned(),
                ..Default::default()
            });
            bridge.conversations_loaded_tabs.insert(tab.to_owned());
            bridge
                .conversation_history_loaded
                .insert((tab.to_owned(), "group".to_owned()));
        }
        bridge.event_tab_closed(&Value::String("a".to_owned()));
        let open = HashSet::from(["b".to_owned()]);
        assert_eq!(bridge.conversations_loaded_tabs, open);
        let histories = HashSet::from([("b".to_owned(), "group".to_owned())]);
        assert_eq!(bridge.conversation_history_loaded, histories);
        bridge.shutdown().await;
    }
}
