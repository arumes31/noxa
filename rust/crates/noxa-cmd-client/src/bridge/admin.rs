//! Admin panel: roles, bans, audit log, webhooks, and channel invites.

use std::collections::HashMap;
use std::sync::Arc;

use noxa_authorization::{Capability, Role, RoleChange, RoleChangeKind};
use noxa_netproto::{
    AuditLogResponse, BanListResponse, ChannelInviteRequest, ChannelInviteResult, RoleState,
    WebhookRequest, WebhookResult,
};
use noxa_ui::{
    AdminRoleEntry, AdminTab, AuditLogEntry, BanEntry, DialogState, NewWebhook, ToastTone,
    WebhookEntry, sanitize_display_text,
};
use serde_json::Value;

use super::ClientUiBridge;
use super::events::{BridgeAsyncOutcome, BridgeEvent, wake_repaint};
use super::helpers::{format_unix_ms_timestamp, normalize_unix_ms, parse_json_payload};
use super::roles;

impl ClientUiBridge {
    /// Applies a loaded [`RoleState`] for `tab_id`, caching its policy revision
    /// and existing [`Role`] records so subsequent role updates preserve all
    /// server fields and send the current `expected_revision`.
    pub fn apply_role_state(&mut self, tab_id: &str, state: &RoleState) {
        if tab_id.is_empty() {
            return;
        }
        let before = self
            .role_policy_revision
            .insert(tab_id.to_owned(), state.policy.revision);
        if before.is_some_and(|before| before != state.policy.revision) {
            self.message_rights_changed(tab_id);
        }
        self.apply_moderation_rights(tab_id, state);
        let mut by_id = HashMap::with_capacity(state.policy.roles.len());
        let mut entries = Vec::with_capacity(state.policy.roles.len());
        for role in &state.policy.roles {
            by_id.insert(role.id, role.clone());
            let mut caps: Vec<(String, bool)> = state
                .capabilities
                .iter()
                .map(|ci| {
                    let enabled = role.permissions.iter().any(|p| p == &ci.key);
                    (ci.key.as_str().to_owned(), enabled)
                })
                .collect();
            if caps.is_empty() {
                caps = role
                    .permissions
                    .iter()
                    .map(|p| (p.as_str().to_owned(), true))
                    .collect();
            }
            entries.push(AdminRoleEntry {
                id: role.id.to_string(),
                name: sanitize_display_text(&role.name),
                color_hex: role.color.clone(),
                member_count: u32::try_from(
                    state
                        .policy
                        .members
                        .iter()
                        .filter(|m| m.role_ids.contains(&role.id))
                        .count(),
                )
                .unwrap_or(u32::MAX),
                capabilities: caps,
                ..Default::default()
            });
        }
        roles::finish_entries(state, &mut entries);
        self.server_roles_by_tab.insert(tab_id.to_owned(), by_id);
        if self
            .ui_state
            .active_server()
            .is_some_and(|s| s.tab_id == tab_id)
        {
            self.admin_roles_tab_id = Some(tab_id.to_owned());
            self.ui_state.admin_panel.roles = entries;
            self.show_roles_panel(state);
        }
    }

    pub(super) fn project_role_state_event(
        &mut self,
        origin_tab_id: Option<&str>,
        payload: &Value,
    ) {
        let obj = parse_json_payload(payload);
        let Some(tab_id) = self.target_tab_id(origin_tab_id) else {
            return;
        };
        let Ok(raw_bytes) = serde_json::to_vec(&obj) else {
            return;
        };
        let mut state = RoleState::default();
        if noxa_netproto::WireDecode::wire_decode(&mut state, &raw_bytes).is_ok()
            && (state.policy.revision != 0 || !state.policy.roles.is_empty())
        {
            self.apply_role_state(&tab_id, &state);
        }
    }

    pub(super) fn outcome_role_state_loaded(
        &mut self,
        tab_id: String,
        result: Result<RoleState, String>,
    ) {
        match result {
            Ok(state) => {
                if self.ui_state.servers.iter().any(|s| s.tab_id == tab_id) {
                    self.apply_role_state(&tab_id, &state);
                    self.search_shown_member();
                }
            }
            Err(err) => {
                self.ui_state.admin_panel.status_message = Some(err.clone());
                self.push_toast("Roles", &err, ToastTone::Error);
            }
        }
    }

    pub(super) fn outcome_role_update_completed(
        &mut self,
        tab_id: String,
        role_id: String,
        updated_role: Role,
        previous_capabilities: Vec<(String, bool)>,
        result: Result<i64, String>,
    ) {
        self.role_saves.remove(&(tab_id.clone(), role_id.clone()));
        match result {
            Ok(new_revision) => {
                if self.ui_state.servers.iter().any(|s| s.tab_id == tab_id) {
                    self.role_was_saved(&tab_id, &updated_role);
                    self.role_policy_revision
                        .insert(tab_id.clone(), new_revision);
                    self.server_roles_by_tab
                        .entry(tab_id)
                        .or_default()
                        .insert(updated_role.id, updated_role);
                }
                let msg = "Role permissions updated".to_owned();
                self.ui_state.admin_panel.status_message = Some(msg.clone());
                self.push_toast("Roles", &msg, ToastTone::Success);
            }
            Err(err) => {
                // The roles may have been loaded again since the save.
                let confirmed = role_id
                    .parse()
                    .ok()
                    .and_then(|id: i64| self.server_roles_by_tab.get(&tab_id)?.get(&id));
                let previous_capabilities = previous_capabilities
                    .into_iter()
                    .map(|(name, was)| {
                        let granted = confirmed.map_or(was, |role| {
                            role.permissions.iter().any(|p| p.as_str() == name)
                        });
                        (name, granted)
                    })
                    .collect();
                if self
                    .ui_state
                    .active_server()
                    .is_some_and(|s| s.tab_id == tab_id)
                    && let Some(role) = self
                        .ui_state
                        .admin_panel
                        .roles
                        .iter_mut()
                        .find(|r| r.id == role_id)
                {
                    role.capabilities = previous_capabilities;
                    if let Some(confirmed) = confirmed {
                        roles::show_details(role, confirmed);
                    }
                }
                self.ui_state.admin_panel.status_message = Some(err.clone());
                self.push_toast("Roles", &err, ToastTone::Error);
            }
        }
    }

    pub(super) fn outcome_bans_loaded(
        &mut self,
        tab_id: String,
        result: Result<BanListResponse, String>,
    ) {
        if !self
            .ui_state
            .active_server()
            .is_some_and(|s| s.tab_id == tab_id)
        {
            return;
        }
        match result {
            Ok(resp) => {
                self.ui_state.admin_panel.bans = resp
                    .bans
                    .into_iter()
                    .map(|b| BanEntry {
                        id: b.id.to_string(),
                        target_name: sanitize_display_text(&b.value),
                        reason: sanitize_display_text(&b.reason),
                        expires_at: if b.expires_at > 0 {
                            format_unix_ms_timestamp(normalize_unix_ms(b.expires_at).unwrap_or(0))
                        } else {
                            "Permanent".to_owned()
                        },
                    })
                    .collect();
            }
            Err(err) => {
                self.ui_state.admin_panel.status_message = Some(err);
            }
        }
    }

    pub(super) fn outcome_audit_log_loaded(
        &mut self,
        serial: u64,
        before_id: i64,
        tab_id: &str,
        result: Result<AuditLogResponse, String>,
    ) {
        if serial != self.audit_serial
            || !self
                .ui_state
                .active_server()
                .is_some_and(|s| s.tab_id == tab_id)
        {
            return;
        }
        let panel = &mut self.ui_state.admin_panel;
        if before_id != 0 && panel.audit_entries.last().map(|e| e.id) != Some(before_id) {
            return; // the list was loaded anew meanwhile
        }
        panel.audit_loading = false;
        match result {
            Ok(resp) => {
                if before_id == 0 {
                    panel.audit_entries.clear();
                }
                panel.audit_complete = resp.entries.is_empty();
                let page = resp.entries.into_iter().map(|e| AuditLogEntry {
                    id: e.id,
                    timestamp: if e.created_at > 0 {
                        format_unix_ms_timestamp(normalize_unix_ms(e.created_at).unwrap_or(0))
                    } else {
                        String::new()
                    },
                    actor: sanitize_display_text(&e.actor),
                    action: sanitize_display_text(&e.action),
                    detail: if e.target.is_empty() {
                        sanitize_display_text(&e.detail)
                    } else if e.detail.is_empty() {
                        sanitize_display_text(&e.target)
                    } else {
                        format!(
                            "{} — {}",
                            sanitize_display_text(&e.target),
                            sanitize_display_text(&e.detail)
                        )
                    },
                });
                panel.audit_entries.extend(page);
            }
            Err(err) => {
                panel.status_message = Some(err);
            }
        }
    }

    pub(super) fn action_load_older_audit_log(&mut self) {
        let panel = &self.ui_state.admin_panel;
        if let Some(oldest) = panel
            .audit_entries
            .last()
            .filter(|_| !panel.audit_loading && !panel.audit_complete)
        {
            self.load_audit_log(oldest.id);
        }
    }

    fn load_audit_log(&mut self, before_id: i64) {
        let Some(tab_id) = self.ui_state.active_server().map(|s| s.tab_id.clone()) else {
            return;
        };
        self.audit_serial += 1;
        let serial = self.audit_serial;
        let app = Arc::clone(&self.app);
        let tx = self.event_tx.clone();
        let repaint = Arc::clone(&self.repaint_ctx);
        self.ui_state.admin_panel.audit_loading = self.spawn_task(async move {
            let result = app.audit_log_for_tab(&tab_id, before_id, 100).await;
            let outcome = BridgeAsyncOutcome::AuditLogLoaded {
                serial,
                before_id,
                tab_id,
                result,
            };
            let _ = tx.send(BridgeEvent::AsyncOutcome(outcome)).await;
            wake_repaint(&repaint);
        });
    }

    pub(super) fn outcome_webhooks_loaded(
        &mut self,
        tab_id: String,
        channel_id: i64,
        result: Result<WebhookResult, String>,
    ) {
        self.sync_admin_panel_active_tab();
        if !self
            .ui_state
            .active_server()
            .is_some_and(|s| s.tab_id == tab_id)
            || self.webhooks_channel_id != channel_id
        {
            return;
        }
        match result {
            Ok(resp) => {
                let ch_names: HashMap<i64, String> = self
                    .ui_state
                    .active_server()
                    .map(|s| s.channels.iter().map(|c| (c.id, c.name.clone())).collect())
                    .unwrap_or_default();
                self.webhook_channel_by_id.clear();
                self.ui_state.admin_panel.webhooks = resp
                    .hooks
                    .into_iter()
                    .map(|h| {
                        let id_str = h.id.to_string();
                        self.webhook_channel_by_id
                            .insert(id_str.clone(), h.channel_id);
                        WebhookEntry {
                            id: id_str,
                            name: sanitize_display_text(&h.name),
                            channel_name: ch_names
                                .get(&h.channel_id)
                                .cloned()
                                .unwrap_or_else(|| format!("channel-{}", h.channel_id)),
                            enabled: true,
                        }
                    })
                    .collect();
            }
            Err(err) => {
                self.webhook_channel_by_id.clear();
                self.ui_state.admin_panel.webhooks.clear();
                self.ui_state.admin_panel.status_message = Some(err);
            }
        }
    }

    pub(super) fn outcome_channel_invite_loaded(
        &mut self,
        tab_id: String,
        channel_id: i64,
        notify_on_success: bool,
        result: Result<ChannelInviteResult, String>,
    ) {
        self.sync_admin_panel_active_tab();
        match result {
            Ok(res) => {
                // Cache regenerated invite URL keyed by (tab_id, channel_id) even if the
                // user switched tabs or channels while the request was in flight, because
                // subsequent `get` responses cannot recover the plaintext token.
                if !res.token.is_empty() {
                    let host = self
                        .ui_state
                        .servers
                        .iter()
                        .find(|s| s.tab_id == tab_id)
                        .map(|s| s.addr.as_str())
                        .unwrap_or("");
                    let url = format!("noxa://{host}/invite/{channel_id}#{}", res.token);
                    self.invite_url_cache
                        .insert((tab_id.clone(), channel_id), url);
                } else if !res.active {
                    self.invite_url_cache.remove(&(tab_id.clone(), channel_id));
                }
                if self
                    .ui_state
                    .active_server()
                    .is_some_and(|s| s.tab_id == tab_id)
                    && self.ui_state.admin_panel.invite_channel_id == channel_id
                {
                    if !res.access.is_empty() {
                        self.ui_state.admin_panel.invite_link_access = res.access.clone();
                        self.ui_state.admin_panel.invite_access_kind = res.access;
                    }
                    self.ui_state.admin_panel.invite_active = res.active || !res.token.is_empty();
                    if self.ui_state.admin_panel.invite_active {
                        self.ui_state.admin_panel.invite_url = self
                            .invite_url_cache
                            .get(&(tab_id, channel_id))
                            .cloned()
                            .unwrap_or_default();
                    } else {
                        self.ui_state.admin_panel.invite_url.clear();
                        self.ui_state.admin_panel.invite_link_access.clear();
                    }
                }
                if notify_on_success {
                    self.push_toast(
                        "Channel invite",
                        "Channel invite link regenerated.",
                        ToastTone::Success,
                    );
                }
            }
            Err(err) => {
                if !notify_on_success
                    && self
                        .ui_state
                        .active_server()
                        .is_some_and(|s| s.tab_id == tab_id)
                    && self.ui_state.admin_panel.invite_channel_id == channel_id
                {
                    self.ui_state.admin_panel.invite_url.clear();
                    self.ui_state.admin_panel.invite_active = false;
                    self.ui_state.admin_panel.status_message = Some(err.clone());
                }
                if notify_on_success {
                    let clean_err = sanitize_display_text(&err);
                    self.push_toast("Channel invite", &clean_err, ToastTone::Error);
                }
            }
        }
    }

    pub(super) fn outcome_ban_revoked(
        &mut self,
        tab_id: &str,
        ban_id: &str,
        result: Result<String, String>,
    ) {
        match result {
            Ok(msg) => {
                if self
                    .ui_state
                    .active_server()
                    .is_some_and(|s| s.tab_id == tab_id)
                {
                    self.ui_state.admin_panel.bans.retain(|b| b.id != ban_id);
                }
                self.push_toast("Moderation", &msg, ToastTone::Success);
            }
            Err(err) => self.push_toast("Moderation", &err, ToastTone::Error),
        }
    }

    pub(super) fn outcome_webhook_created(
        &mut self,
        tab_id: String,
        name: String,
        result: Result<WebhookResult, String>,
    ) {
        self.sync_admin_panel_active_tab();
        self.webhook_creations.remove(&tab_id);
        if self.admin_panel_tab_id.as_ref() == Some(&tab_id) {
            self.ui_state.admin_panel.creating_webhook = false;
        }
        let hook = match result {
            Ok(res) => NewWebhook {
                id: res.id,
                name,
                token: res.token.into(),
                health_port: res.health_port,
            },
            Err(err) => return self.outcome_mutation_notice("Webhooks".to_owned(), Err(err)),
        };
        if self.ui_state.dialog != DialogState::Admin || self.admin_panel_tab_id != Some(tab_id) {
            let text = format!(
                "Created webhook {}, but its token was not shown because the dialog was closed. \
                 Revoke it and create a new one.",
                hook.name
            );
            self.push_toast("Webhooks", &text, ToastTone::Warn);
            return;
        }
        let text = format!("Created webhook {}", hook.name);
        self.ui_state.admin_panel.new_webhook = Some(hook);
        self.outcome_mutation_notice("Webhooks".to_owned(), Ok(text));
    }

    /// The token of a new webhook is gone once its dialog is.
    pub(super) fn forget_new_webhook(&mut self) {
        if self.ui_state.dialog != DialogState::Admin {
            self.ui_state.admin_panel.new_webhook = None;
        }
    }

    pub(super) fn outcome_webhook_revoked(
        &mut self,
        tab_id: String,
        hook_id: String,
        result: Result<String, String>,
    ) {
        match result {
            Ok(msg) => {
                if self
                    .ui_state
                    .active_server()
                    .is_some_and(|s| s.tab_id == tab_id)
                {
                    self.ui_state
                        .admin_panel
                        .webhooks
                        .retain(|h| h.id != hook_id);
                    self.webhook_channel_by_id.remove(&hook_id);
                    self.ui_state
                        .admin_panel
                        .new_webhook
                        .take_if(|h| h.id.to_string() == hook_id);
                }
                self.push_toast("Webhooks", &msg, ToastTone::Success);
            }
            Err(err) => {
                self.push_toast("Webhooks", &err, ToastTone::Error);
            }
        }
    }

    pub(super) fn action_open_admin_panel(&mut self, tab: AdminTab) {
        self.sync_admin_panel_active_tab();
        if tab == AdminTab::ChannelInvites
            && let Some((tab_id, ch_id)) = self
                .ui_state
                .active_server()
                .map(|s| (s.tab_id.clone(), s.active_channel_id))
                .filter(|(_, id)| *id > 0)
            && self.ui_state.admin_panel.invite_channel_id != ch_id
        {
            self.ui_state.admin_panel.invite_channel_id = ch_id;
            self.ui_state.admin_panel.invite_url = self
                .invite_url_cache
                .get(&(tab_id, ch_id))
                .cloned()
                .unwrap_or_default();
            self.ui_state.admin_panel.invite_active =
                !self.ui_state.admin_panel.invite_url.is_empty();
            self.ui_state.admin_panel.invite_access_kind.clear();
            self.ui_state.admin_panel.invite_link_access.clear();
        }
        self.ui_state.admin_panel.active_tab = tab;
        self.ui_state.dialog = DialogState::Admin;
        self.load_admin_tab_data(tab);
        if tab != AdminTab::Roles
            && self.app.connected()
            && let Some(tab_id) = self.ui_state.active_server().map(|s| s.tab_id.clone())
            && (!self.role_policy_revision.contains_key(&tab_id)
                || self.admin_roles_tab_id.as_deref() != Some(tab_id.as_str()))
        {
            self.fetch_role_state_for_tab(&tab_id);
        }
    }

    pub(super) fn action_save_role_permissions(
        &mut self,
        role_id: String,
        capabilities: Vec<(String, bool)>,
    ) {
        let tab_id = self
            .ui_state
            .active_server()
            .map(|s| s.tab_id.clone())
            .unwrap_or_default();
        let Ok(parsed_id) = role_id.parse::<i64>() else {
            let err = format!("Invalid role id: {role_id}");
            self.ui_state.admin_panel.status_message = Some(err.clone());
            self.push_toast("Roles", &err, ToastTone::Error);
            return;
        };

        if self.admin_roles_tab_id.is_some()
            && self.admin_roles_tab_id.as_deref() != Some(tab_id.as_str())
        {
            let err =
                "Role list belongs to a different server tab; refreshing roles before saving."
                    .to_owned();
            self.ui_state.admin_panel.status_message = Some(err.clone());
            self.push_toast("Roles", &err, ToastTone::Warn);
            if self.app.connected() && !tab_id.is_empty() {
                self.fetch_role_state_for_tab(&tab_id);
            }
            return;
        }
        if self.ui_state.admin_panel.role_tools.busy
            || self.role_saves.contains(&(tab_id.clone(), role_id.clone()))
        {
            let msg = "This role is still being saved. Save again when that is done.";
            self.push_toast("Roles", msg, ToastTone::Warn);
            return;
        }
        let Some(expected_revision) = self.role_policy_revision.get(&tab_id).copied() else {
            let err = "Role policy has not been loaded for this server yet; refresh the Roles tab before saving.".to_owned();
            self.ui_state.admin_panel.status_message = Some(err.clone());
            self.push_toast("Roles", &err, ToastTone::Error);
            if self.app.connected() && !tab_id.is_empty() {
                self.fetch_role_state_for_tab(&tab_id);
            }
            return;
        };
        let Some(existing_role) = self
            .server_roles_by_tab
            .get(&tab_id)
            .and_then(|roles| roles.get(&parsed_id))
            .cloned()
        else {
            let err = format!(
                "Role #{parsed_id} is not present in the loaded policy; refresh the Roles tab before saving."
            );
            self.ui_state.admin_panel.status_message = Some(err.clone());
            self.push_toast("Roles", &err, ToastTone::Error);
            if self.app.connected() && !tab_id.is_empty() {
                self.fetch_role_state_for_tab(&tab_id);
            }
            return;
        };

        // The switches already changed the row, so undo to what the server last confirmed.
        let previous_capabilities: Vec<(String, bool)> = capabilities
            .iter()
            .map(|(name, _)| {
                let granted = existing_role.permissions.iter().any(|p| p.as_str() == name);
                (name.clone(), granted)
            })
            .collect();
        if let Some(role) = self
            .ui_state
            .admin_panel
            .roles
            .iter_mut()
            .find(|r| r.id == role_id)
        {
            role.capabilities = capabilities.clone();
        }

        let caps: Vec<Capability> = capabilities
            .into_iter()
            .filter_map(|(name, enabled)| enabled.then_some(Capability::from(name)))
            .collect();
        let mut updated_role = existing_role;
        updated_role.permissions = caps;
        let mut shown = self.ui_state.admin_panel.roles.iter();
        if let Some(entry) = shown.find(|r| r.id == role_id) {
            roles::edit_details(&mut updated_role, entry);
        }
        let change = RoleChange {
            kind: RoleChangeKind::ROLE_UPDATE,
            expected_revision,
            role_id: parsed_id,
            role: updated_role.clone(),
            ..Default::default()
        };

        if self.app.connected() {
            let app = Arc::clone(&self.app);
            let tx = self.event_tx.clone();
            let req_tab_id = tab_id.clone();
            let req_role_id = role_id.clone();
            let req_role = updated_role.clone();
            let prev_caps = previous_capabilities.clone();
            let save = (tab_id.clone(), role_id.clone());
            self.role_saves.insert(save.clone());
            if !self.spawn_task(async move {
                let result = if !req_tab_id.is_empty() {
                    app.role_change_for_tab(&req_tab_id, &change).await
                } else {
                    app.role_change(&change).await
                }
                .map(|res| res.revision);
                let _ = tx
                    .send(BridgeEvent::AsyncOutcome(
                        BridgeAsyncOutcome::RoleUpdateCompleted {
                            tab_id: req_tab_id,
                            role_id: req_role_id,
                            updated_role: req_role,
                            previous_capabilities: prev_caps,
                            result,
                        },
                    ))
                    .await;
            }) {
                self.role_saves.remove(&save);
                if let Some(role) = self
                    .ui_state
                    .admin_panel
                    .roles
                    .iter_mut()
                    .find(|r| r.id == role_id)
                {
                    role.capabilities = previous_capabilities;
                }
                let err = "Cannot save role permissions: async runtime is unavailable.".to_owned();
                self.ui_state.admin_panel.status_message = Some(err.clone());
                self.push_toast("Roles", &err, ToastTone::Error);
            }
        } else {
            self.outcome_role_update_completed(
                tab_id,
                role_id,
                updated_role,
                previous_capabilities,
                Err("Not connected.".to_owned()),
            );
        }
    }

    /// Tab the open admin panel acts on; tells the user when it is offline.
    fn connected_admin_tab(&mut self, title: &str) -> Option<String> {
        let tab_id = self
            .app
            .connected()
            .then(|| self.ui_state.active_server().map(|s| s.tab_id.clone()))
            .flatten();
        if tab_id.is_none() {
            self.push_toast(title, "Not connected.", ToastTone::Error);
        }
        tab_id
    }

    /// Lifts a ban. The row stays until the server has confirmed the removal.
    pub(super) fn action_revoke_ban(&mut self, ban_id: String) {
        let Ok(parsed_id) = ban_id.parse::<i64>() else {
            self.push_toast("Moderation", "Invalid ban.", ToastTone::Error);
            return;
        };
        let Some(tab_id) = self.connected_admin_tab("Moderation") else {
            return;
        };
        let app = Arc::clone(&self.app);
        let tx = self.event_tx.clone();
        let repaint = Arc::clone(&self.repaint_ctx);
        let _ = self.spawn_task(async move {
            let result = app
                .remove_role_ban_for_tab(&tab_id, parsed_id)
                .await
                .map(|_| format!("Revoked ban #{parsed_id}"));
            let removed = result.is_ok();
            let _ = tx
                .send(BridgeEvent::AsyncOutcome(BridgeAsyncOutcome::BanRevoked {
                    tab_id: tab_id.clone(),
                    ban_id,
                    result,
                }))
                .await;
            if removed {
                let result = app.ban_list_for_tab(&tab_id).await;
                let _ = tx
                    .send(BridgeEvent::AsyncOutcome(BridgeAsyncOutcome::BansLoaded {
                        tab_id,
                        result,
                    }))
                    .await;
            }
            wake_repaint(&repaint);
        });
    }

    pub(super) fn action_create_webhook(&mut self, name: String) {
        let Some(tab_id) = self.connected_admin_tab("Webhooks") else {
            return;
        };
        // The list on screen belongs to this channel, even if another one was opened since.
        let channel_id = self.webhooks_channel_id;
        if channel_id <= 0 {
            self.push_toast(
                "Webhooks",
                "Select a channel before creating a webhook.",
                ToastTone::Warn,
            );
            return;
        }
        if self.webhook_creations.contains(&tab_id)
            || !self.ui_state.admin_panel.can_create_webhook()
        {
            self.push_toast(
                "Webhooks",
                "Save the token of the last webhook first.",
                ToastTone::Warn,
            );
            return;
        }
        self.webhook_creations.insert(tab_id.clone());
        self.ui_state.admin_panel.creating_webhook = true;
        let app = Arc::clone(&self.app);
        let tx = self.event_tx.clone();
        let repaint = Arc::clone(&self.repaint_ctx);
        let _ = self.spawn_task(async move {
            let result = app
                .webhook_for_tab(
                    &tab_id,
                    WebhookRequest {
                        action: "create".to_owned(),
                        channel_id,
                        id: 0,
                        name: name.clone(),
                    },
                )
                .await;
            let created = result.is_ok();
            let _ = tx
                .send(BridgeEvent::AsyncOutcome(
                    BridgeAsyncOutcome::WebhookCreated {
                        tab_id: tab_id.clone(),
                        name,
                        result,
                    },
                ))
                .await;
            if created {
                let result = app
                    .webhook_for_tab(
                        &tab_id,
                        WebhookRequest {
                            action: "list".to_owned(),
                            channel_id,
                            id: 0,
                            name: String::new(),
                        },
                    )
                    .await;
                let _ = tx
                    .send(BridgeEvent::AsyncOutcome(
                        BridgeAsyncOutcome::WebhooksLoaded {
                            tab_id,
                            channel_id,
                            result,
                        },
                    ))
                    .await;
            }
            wake_repaint(&repaint);
        });
    }

    pub(super) fn action_revoke_webhook(&mut self, hook_id: String) {
        if self.connected_admin_tab("Webhooks").is_none() {
            return;
        }
        if let Ok(parsed_id) = hook_id.parse::<i64>()
            && self.app.connected()
            && let Some(tab_id) = self.ui_state.active_server().map(|s| s.tab_id.clone())
        {
            let channel_id = self
                .webhook_channel_by_id
                .get(&hook_id)
                .copied()
                .filter(|&id| id > 0)
                .unwrap_or(self.webhooks_channel_id);
            if channel_id <= 0 {
                self.push_toast(
                    "Webhooks",
                    "Select a channel before revoking a webhook.",
                    ToastTone::Warn,
                );
                return;
            }
            let app = Arc::clone(&self.app);
            let tx = self.event_tx.clone();
            let repaint = Arc::clone(&self.repaint_ctx);
            let _ = self.spawn_task(async move {
                let result = app
                    .webhook_for_tab(
                        &tab_id,
                        WebhookRequest {
                            action: "revoke".to_owned(),
                            channel_id,
                            id: parsed_id,
                            name: String::new(),
                        },
                    )
                    .await
                    .map(|_| format!("Revoked webhook #{parsed_id}"));
                let _ = tx
                    .send(BridgeEvent::AsyncOutcome(
                        BridgeAsyncOutcome::WebhookRevoked {
                            tab_id,
                            hook_id,
                            result,
                        },
                    ))
                    .await;
                wake_repaint(&repaint);
            });
        }
    }

    pub(super) fn action_regenerate_channel_invite(
        &mut self,
        channel_id: i64,
        access_kind: String,
    ) {
        let Some(tab_id) = self.connected_admin_tab("Channel invite") else {
            return;
        };
        let normalized_access = match access_kind.as_str() {
            "guest" => "guest".to_owned(),
            _ => "member".to_owned(),
        };
        let app = Arc::clone(&self.app);
        let tx = self.event_tx.clone();
        let repaint = Arc::clone(&self.repaint_ctx);
        let _ = self.spawn_task(async move {
            let result = app
                .channel_invite_for_tab(
                    &tab_id,
                    ChannelInviteRequest {
                        action: "regenerate".to_owned(),
                        channel_id,
                        access: normalized_access,
                        token: String::new(),
                    },
                )
                .await;
            let _ = tx
                .send(BridgeEvent::AsyncOutcome(
                    BridgeAsyncOutcome::ChannelInviteLoaded {
                        tab_id,
                        channel_id,
                        notify_on_success: true,
                        result,
                    },
                ))
                .await;
            wake_repaint(&repaint);
        });
    }

    /// Revokes the invite. The link stays visible until the server has confirmed.
    pub(super) fn action_revoke_channel_invite(&mut self, channel_id: i64) {
        let Some(tab_id) = self.connected_admin_tab("Channel invite") else {
            return;
        };
        let app = Arc::clone(&self.app);
        let tx = self.event_tx.clone();
        let repaint = Arc::clone(&self.repaint_ctx);
        let _ = self.spawn_task(async move {
            let result = app
                .channel_invite_for_tab(
                    &tab_id,
                    ChannelInviteRequest {
                        action: "revoke".to_owned(),
                        channel_id,
                        access: String::new(),
                        token: String::new(),
                    },
                )
                .await;
            let notice = result
                .as_ref()
                .map(|_| "Channel invite revoked".to_owned())
                .map_err(Clone::clone);
            if result.is_ok() {
                let _ = tx
                    .send(BridgeEvent::AsyncOutcome(
                        BridgeAsyncOutcome::ChannelInviteLoaded {
                            tab_id,
                            channel_id,
                            notify_on_success: false,
                            result,
                        },
                    ))
                    .await;
            }
            let _ = tx
                .send(BridgeEvent::AsyncOutcome(
                    BridgeAsyncOutcome::MutationNotice {
                        title: "Channel invite".to_owned(),
                        result: notice,
                    },
                ))
                .await;
            wake_repaint(&repaint);
        });
    }

    pub(super) fn sync_admin_panel_active_tab(&mut self) {
        let cur_tab = self.ui_state.active_server().map(|s| s.tab_id.clone());
        if self.admin_panel_tab_id != cur_tab {
            self.clear_admin_panel_tab_data();
            self.admin_panel_tab_id = cur_tab;
        }
    }

    pub(super) fn clear_admin_panel_tab_data(&mut self) {
        self.admin_roles_tab_id = None;
        self.webhooks_channel_id = 0;
        self.webhook_channel_by_id.clear();
        let ap = &mut self.ui_state.admin_panel;
        ap.roles.clear();
        ap.selected_role_id = None;
        ap.role_tools = Default::default();
        self.roles_serial += 1;
        self.audit_serial += 1;
        ap.bans.clear();
        ap.audit_entries.clear();
        ap.audit_loading = false;
        ap.audit_complete = false;
        ap.webhooks.clear();
        ap.new_webhook = None;
        ap.creating_webhook = false;
        ap.invite_url.clear();
        ap.invite_active = false;
        ap.invite_access_kind.clear();
        ap.invite_link_access.clear();
        ap.invite_channel_id = 0;
        ap.status_message = None;
    }

    pub(super) fn load_admin_tab_data(&mut self, tab: AdminTab) {
        self.sync_admin_panel_active_tab();
        let Some(tab_id) = self.ui_state.active_server().map(|s| s.tab_id.clone()) else {
            return;
        };
        if !self.app.connected() || tab_id.is_empty() {
            self.ui_state.admin_panel.status_message = Some("Not connected.".to_owned());
            return;
        }
        let status = &mut self.ui_state.admin_panel.status_message;
        status.take_if(|text| text == "Not connected.");
        match tab {
            AdminTab::Roles => {
                self.fetch_role_state_for_tab(&tab_id);
            }
            AdminTab::Moderation => {
                let app = Arc::clone(&self.app);
                let tx = self.event_tx.clone();
                let repaint = Arc::clone(&self.repaint_ctx);
                let _ = self.spawn_task(async move {
                    let result = app.ban_list_for_tab(&tab_id).await;
                    let _ = tx
                        .send(BridgeEvent::AsyncOutcome(BridgeAsyncOutcome::BansLoaded {
                            tab_id,
                            result,
                        }))
                        .await;
                    wake_repaint(&repaint);
                });
            }
            AdminTab::AuditLog => self.load_audit_log(0),
            AdminTab::Webhooks => {
                let ch_id = self
                    .ui_state
                    .active_server()
                    .map_or(0, |s| s.active_channel_id);
                if self.webhooks_channel_id != ch_id {
                    self.ui_state.admin_panel.webhooks.clear();
                    self.webhook_channel_by_id.clear();
                    self.webhooks_channel_id = ch_id;
                }
                if ch_id <= 0 {
                    return;
                }
                let app = Arc::clone(&self.app);
                let tx = self.event_tx.clone();
                let repaint = Arc::clone(&self.repaint_ctx);
                let _ = self.spawn_task(async move {
                    let result = app
                        .webhook_for_tab(
                            &tab_id,
                            WebhookRequest {
                                action: "list".to_owned(),
                                channel_id: ch_id,
                                id: 0,
                                name: String::new(),
                            },
                        )
                        .await;
                    let _ = tx
                        .send(BridgeEvent::AsyncOutcome(
                            BridgeAsyncOutcome::WebhooksLoaded {
                                tab_id,
                                channel_id: ch_id,
                                result,
                            },
                        ))
                        .await;
                    wake_repaint(&repaint);
                });
            }
            AdminTab::ChannelInvites => {
                let ch_id = self
                    .ui_state
                    .active_server()
                    .map_or(0, |s| s.active_channel_id);
                if ch_id > 0 {
                    if self.ui_state.admin_panel.invite_channel_id != ch_id {
                        self.ui_state.admin_panel.invite_channel_id = ch_id;
                        self.ui_state.admin_panel.invite_url = self
                            .invite_url_cache
                            .get(&(tab_id.clone(), ch_id))
                            .cloned()
                            .unwrap_or_default();
                        self.ui_state.admin_panel.invite_active =
                            !self.ui_state.admin_panel.invite_url.is_empty();
                        self.ui_state.admin_panel.invite_access_kind.clear();
                        self.ui_state.admin_panel.invite_link_access.clear();
                    }
                    let app = Arc::clone(&self.app);
                    let tx = self.event_tx.clone();
                    let repaint = Arc::clone(&self.repaint_ctx);
                    let _ = self.spawn_task(async move {
                        let result = app
                            .channel_invite_for_tab(
                                &tab_id,
                                ChannelInviteRequest {
                                    action: "get".to_owned(),
                                    channel_id: ch_id,
                                    access: String::new(),
                                    token: String::new(),
                                },
                            )
                            .await;
                        let _ = tx
                            .send(BridgeEvent::AsyncOutcome(
                                BridgeAsyncOutcome::ChannelInviteLoaded {
                                    tab_id,
                                    channel_id: ch_id,
                                    notify_on_success: false,
                                    result,
                                },
                            ))
                            .await;
                        wake_repaint(&repaint);
                    });
                }
            }
        }
    }

    fn fetch_role_state_for_tab(&mut self, tab_id: &str) {
        if tab_id.is_empty() {
            return;
        }
        let app = Arc::clone(&self.app);
        let tx = self.event_tx.clone();
        let tid = tab_id.to_owned();
        let _ = self.spawn_task(async move {
            let result = app.role_state_for_tab(&tid, 0).await;
            let _ = tx
                .send(BridgeEvent::AsyncOutcome(
                    BridgeAsyncOutcome::RoleStateLoaded {
                        tab_id: tid,
                        result,
                    },
                ))
                .await;
        });
    }
}

#[cfg(test)]
mod tests {
    use noxa_netproto::AuditEntry;
    use noxa_ui::ServerTabState;

    use super::*;
    use crate::bridge::BridgeConfig;
    use crate::host::HeadlessWindowHost;

    fn page(ids: &[i64]) -> Result<AuditLogResponse, String> {
        let entry = |&id| AuditEntry {
            id,
            ..Default::default()
        };
        Ok(AuditLogResponse {
            entries: ids.iter().map(entry).collect(),
            ..Default::default()
        })
    }

    #[test]
    fn older_audit_entries_follow_the_newer_ones() {
        let host = Arc::new(HeadlessWindowHost::default());
        let mut bridge = ClientUiBridge::new(BridgeConfig::with_host(host));
        bridge.ui_state_mut().servers.push(ServerTabState {
            tab_id: "tab".to_owned(),
            ..Default::default()
        });
        let mut answer = |before_id, tab_id: &str, result| {
            bridge.ui_state_mut().admin_panel.audit_loading = true;
            bridge.outcome_audit_log_loaded(bridge.audit_serial, before_id, tab_id, result);
            let panel = &bridge.ui_state().admin_panel;
            let ids: Vec<i64> = panel.audit_entries.iter().map(|e| e.id).collect();
            (ids, panel.audit_loading, panel.audit_complete)
        };
        assert_eq!(answer(0, "tab", page(&[9, 8])), (vec![9, 8], false, false));
        assert_eq!(
            answer(8, "tab", page(&[7, 6])),
            (vec![9, 8, 7, 6], false, false)
        );
        // A repeated answer, and one of another server.
        assert_eq!(answer(8, "tab", page(&[7, 6])).0, [9, 8, 7, 6]);
        assert_eq!(answer(6, "other", page(&[5])).0, [9, 8, 7, 6]);
        // After an error the same page can be asked for again.
        let failed = answer(6, "tab", Err("offline".to_owned()));
        assert_eq!(failed, (vec![9, 8, 7, 6], false, false));
        assert_eq!(answer(6, "tab", page(&[])), (vec![9, 8, 7, 6], false, true));
        // Loaded anew.
        assert_eq!(answer(0, "tab", page(&[10])), (vec![10], false, false));
        // A slower refresh from before the latest one cannot replace it.
        bridge.audit_serial += 1;
        bridge.outcome_audit_log_loaded(bridge.audit_serial - 1, 0, "tab", page(&[9]));
        assert_eq!(bridge.ui_state().admin_panel.audit_entries[0].id, 10);
        // No runtime in this test, so no task can deliver a result.
        bridge.action_load_older_audit_log();
        assert!(!bridge.ui_state().admin_panel.audit_loading);
    }
}
