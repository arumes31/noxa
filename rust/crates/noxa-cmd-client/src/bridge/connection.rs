//! Connect, TOFU, server rules, reconnect, and connection health.

use std::sync::Arc;
use std::sync::atomic::Ordering;

use noxa_client::app::ConnectTabResult;
use noxa_client::e2ee::signed_e2e_key_record;
use noxa_client::login_passwords::LoginPasswords;
use noxa_client::security::srv::canonical_server_destination;
use noxa_client::settings::RecentServer;
use noxa_client::tofu::{KnownServers, TrustStatus, normalize_fingerprint};
use noxa_netproto::{KeyPublish, MSG_KEY_PUBLISH};
use noxa_ui::{
    ConnectSplashState, ConnectionOverlayState, LoginErrorField, RulesPrompt, ServerTabState,
    ToastTone, TofuPrompt, sanitize_display_text,
};
use serde_json::Value;
use zeroize::{Zeroize as _, Zeroizing};

use super::chat::extract_message_text;
use super::events::{BridgeAsyncOutcome, BridgeEvent, wake_repaint};
use super::helpers::{current_unix_ms, parse_json_payload, redact_deep_link_target};
use super::invite_links::Invite;
use super::{ClientUiBridge, PendingConnectContext, PendingReconnectTofu};
use crate::cli::parse_protocol_url;

/// The server of a pasted invite; any other address stays as it is.
fn server_of_invite(addr: &str) -> String {
    let link = addr.trim();
    if link.to_ascii_lowercase().starts_with("noxa://") {
        redact_deep_link_target(link)
    } else {
        addr.to_owned()
    }
}

/// Checks whether `addr` already has a pinned certificate in `known_servers`.
pub fn known_server_status(
    known_servers: &KnownServers,
    addr: &str,
    fingerprint: &str,
) -> Result<TrustStatus, String> {
    known_servers
        .verify(addr, fingerprint)
        .map_err(|e| e.to_string())
}

fn extract_presented_fingerprint(error: &str) -> Option<String> {
    if !error
        .to_ascii_lowercase()
        .contains("tls fingerprint mismatch")
    {
        return None;
    }
    let marker = "(presented: ";
    let start = error.find(marker)? + marker.len();
    let rest = &error[start..];
    let end = rest.find(')')?;
    let fp = rest[..end].trim();
    normalize_fingerprint(fp).ok()
}

impl ClientUiBridge {
    pub(super) fn event_auth_ok(&mut self, origin_tab_id: Option<&str>) {
        self.ui_state.login.connecting = false;
        self.ui_state.login.error = None;
        self.ui_state.login.error_category = None;
        self.ui_state.login.error_field = None;
        self.ui_state.login.tofu_prompt = None;
        if let Some(splash) = self.ui_state.connect_splash.as_mut() {
            splash.settle();
        }
        let mut was_reconnecting = false;
        if let Some(idx) = self.resolve_target_tab_idx(origin_tab_id) {
            let srv = &mut self.ui_state.servers[idx];
            was_reconnecting =
                srv.reconnecting || (!srv.connected && srv.connection_overlay.is_some());
            srv.connected = true;
            srv.reconnecting = false;
            srv.connection_overlay = None;
        }
        if self.ui_state.login.rules_prompt.is_none() && self.ui_state.login.tofu_prompt.is_none() {
            self.ui_state.show_login = false;
        }
        self.pending_connect = None;
        let mut server_recommends_update = false;
        if let Some(cm) = self.cm_for_origin(origin_tab_id) {
            self.app.notify_authenticated(&cm);
            let snap = cm.session_snapshot();
            server_recommends_update = !noxa_client::runtime::recommended_update(
                &snap.recommended_version,
                &noxa_version::string(),
            )
            .is_empty();
            if cm.capabilities().devices && !snap.keyless {
                let tab_id = origin_tab_id.map_or_else(|| self.active_tab_id(), str::to_owned);
                self.check_linked_devices(tab_id);
            }
        }
        self.tray.set_connected(true);
        let settings = self.app.get_settings();
        if server_recommends_update && settings.updates_auto_install && !self.update_restored {
            self.trigger_recommended_update();
        } else if was_reconnecting && settings.updates_check_on_reconnect {
            let _ = self.trigger_quiet_update_check();
        }
    }

    pub(super) fn event_auth_error(&mut self, name: &str, payload: &Value) {
        let msg = extract_message_text(payload);
        self.ui_state.login.connecting = false;
        self.ui_state.connect_splash = None;
        self.pending_connect = None;
        self.ui_state.login.error = Some(msg.clone());
        self.ui_state.login.error_category = Some(name.to_owned());
        self.push_toast("Server error", &msg, ToastTone::Error);
    }

    /// The server refused an action; the connection itself is fine.
    pub(super) fn event_server_error(&mut self, origin_tab_id: Option<&str>, payload: &Value) {
        if self.ui_state.show_login && self.ui_state.login.connecting {
            self.event_auth_error("servererror", payload);
            return;
        }
        let msg = extract_message_text(payload);
        let digits = msg.trim_start_matches(|c: char| c.is_ascii_digit());
        let text = match digits.strip_prefix(':') {
            Some(rest) if digits.len() < msg.len() => rest.trim_start(),
            _ => msg.as_str(),
        };
        let body = if text.is_empty() {
            "The server rejected the action."
        } else {
            text
        };
        self.push_toast("Server error", body, ToastTone::Warn);
        let tab_id = self.target_tab_id(origin_tab_id).unwrap_or_default();
        if tab_id != self.active_tab_id() {
            return;
        }
        let lower = text.to_ascii_lowercase();
        let denied = lower
            .strip_prefix("insufficient permission")
            .is_some_and(|rest| rest.starts_with([':', ' ']))
            || lower
                .strip_prefix("permission denied")
                .is_some_and(|rest| !rest.starts_with(|c: char| c.is_alphanumeric() || c == '_'));
        if denied {
            self.say("permission_denied");
        } else {
            self.cue("server_error");
        }
    }

    pub(super) fn event_intentional_disconnect(
        &mut self,
        origin_tab_id: Option<&str>,
        payload: &Value,
    ) {
        if let Some(tid) = payload.as_str().filter(|s| !s.is_empty()).or(origin_tab_id) {
            self.cancel_tab_reconnect(tid);
        }
        self.clear_speech();
        self.push_connection_toast("Disconnected", "You left the server.", ToastTone::Info);
        // Spoken once the tab that takes over has replayed its history.
        self.cues.farewell = true;
    }

    pub(super) fn event_tab_reconnect_disabled(
        &mut self,
        origin_tab_id: Option<&str>,
        payload: &Value,
    ) {
        let target_tab = payload
            .as_str()
            .filter(|s| !s.is_empty())
            .or_else(|| payload.get("tab_id").and_then(Value::as_str))
            .or(origin_tab_id);
        let reason = payload
            .get("reason")
            .and_then(Value::as_str)
            .map(str::to_owned);
        if let Some(tid) = target_tab.map(str::to_owned) {
            self.reconnect_disabled_tabs.insert(tid.clone());
            self.cancel_tab_reconnect(&tid);
            self.in_flight_reconnect_creds.remove(&tid);
            if let Some(srv) = self.ui_state.servers.iter_mut().find(|s| s.tab_id == tid) {
                srv.reconnecting = false;
                if !srv.connected {
                    srv.connection_overlay = Some(ConnectionOverlayState::Disconnected { reason });
                }
            }
        }
    }

    pub(super) fn event_tab_shutdown_hint(&mut self, origin_tab_id: Option<&str>, payload: &Value) {
        let obj = parse_json_payload(payload);
        let tid = obj
            .get("tab_id")
            .and_then(Value::as_str)
            .or(origin_tab_id)
            .unwrap_or("")
            .to_owned();
        let jitter = obj
            .get("reconnect_jitter")
            .and_then(Value::as_i64)
            .unwrap_or(0)
            .clamp(0, 60) as u64;
        if !tid.is_empty() && jitter > 0 {
            self.shutdown_jitter_by_tab.insert(tid, jitter);
        }
    }

    pub(super) fn event_latency(&mut self, origin_tab_id: Option<&str>, payload: &Value) {
        let obj = parse_json_payload(payload);
        if let Some(ms) = obj.get("rtt_ms").and_then(Value::as_u64) {
            let ms_u32 = u32::try_from(ms).unwrap_or(u32::MAX);
            if let Some(idx) = self.resolve_target_tab_idx(origin_tab_id) {
                let srv = &mut self.ui_state.servers[idx];
                srv.latency_ms = Some(ms_u32);
                srv.latency_sample_seq = srv.latency_sample_seq.wrapping_add(1);
                if let Some(call) = srv.active_call.as_mut() {
                    call.diagnostics.rtt_ms = ms_u32;
                }
            }
        }
    }

    pub(super) fn event_disconnected(
        &mut self,
        origin_tab_id: Option<&str>,
        name: &str,
        payload: &Value,
    ) {
        let target_tab = payload.as_str().filter(|s| !s.is_empty()).or(origin_tab_id);
        let reason = payload
            .get("reason")
            .or_else(|| payload.get("error"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        let refused = target_tab.is_some_and(|tid| self.reconnect_disabled_tabs.contains(tid));
        let auto_reconnect =
            name == "tab_disconnected" && !refused && self.app.get_settings().reconnect_on_loss;
        let mut first_attempt = false;
        let disconnected_tab_id = if let Some(idx) = self.resolve_target_tab_idx(target_tab) {
            let srv = &mut self.ui_state.servers[idx];
            let tid = srv.tab_id.clone();
            srv.connected = false;
            srv.latency_ms = None;
            srv.active_call = None;
            srv.voice_channel_id = 0;
            // The next session may be with a server that counts from zero.
            for member in &mut srv.members {
                member.voice_revision = 0;
            }
            // `disconnected` follows `tab_disconnected`; the attempt counter and
            // countdown already on screen must survive it.
            if !auto_reconnect && !srv.reconnecting {
                let known = match srv.connection_overlay.take() {
                    Some(ConnectionOverlayState::Disconnected { reason }) => reason,
                    _ => None,
                };
                srv.connection_overlay = Some(ConnectionOverlayState::Disconnected {
                    reason: reason.or(known),
                });
            }
            Some(tid)
        } else {
            None
        };
        if let Some(ref tid) = disconnected_tab_id {
            self.saved.forget_refs(tid);
            self.record_committed_voice(tid, 0, None);
            self.channel_history_loaded.retain(|(t, _)| t != tid);
            self.subscriptions_asked.retain(|(t, _)| t != tid);
            self.message_rights_asked.retain(|(t, _), _| t != tid);
            self.conversation_history_loaded.retain(|(t, _)| t != tid);
            self.conversations_loaded_tabs.remove(tid);
            if auto_reconnect && !self.reconnect_attempt_by_tab.contains_key(tid) {
                self.schedule_tab_reconnect(tid.clone(), 1);
                first_attempt = true;
            }
        }
        self.sync_voice_controllers();
        // `tabs.rs` emits both `tab_disconnected` and `disconnected` for the active
        // tab; announce the loss once.
        if name == "tab_disconnected"
            && let Some(tid) = disconnected_tab_id
        {
            self.connection_dropped(&tid, first_attempt);
        }
    }

    pub(super) fn server_event_server_shutdown_scheduled(
        &mut self,
        origin_tab_id: Option<&str>,
        data: &Value,
    ) {
        let secs = data.get("seconds").and_then(Value::as_i64).unwrap_or(0);
        let jitter = data
            .get("reconnect_jitter")
            .and_then(Value::as_i64)
            .unwrap_or(0)
            .clamp(0, 60) as u64;
        if jitter > 0
            && let Some(tid) = self.target_tab_id(origin_tab_id)
        {
            self.shutdown_jitter_by_tab.insert(tid, jitter);
        }
        let secs = secs.max(1);
        // Minutes only when exact, so the warning never overstates the time left.
        let when = if secs % 60 == 0 {
            format!("The server shuts down in {} min.", secs / 60)
        } else {
            format!("The server shuts down in {secs} s.")
        };
        self.push_connection_toast("Server maintenance", &when, ToastTone::Warn);
    }

    pub(super) fn server_event_server_shutdown(&mut self, origin_tab_id: Option<&str>) {
        let Some(tab_id) = self.target_tab_id(origin_tab_id) else {
            return;
        };
        if self.replaying_tabs.contains(&tab_id) {
            return;
        }
        if tab_id == self.active_tab_id() {
            self.say("server_shutdown");
        }
        self.push_connection_toast(
            "Server maintenance",
            "The server is shutting down.",
            ToastTone::Warn,
        );
        self.arm_shutdown_notice(&tab_id);
    }

    fn connection_dropped(&mut self, tab_id: &str, reconnecting: bool) {
        let announced = self.take_shutdown_notice(tab_id);
        self.presence_mut(tab_id).connection_lost();
        self.session_ended(tab_id);
        if announced || tab_id != self.active_tab_id() {
            return;
        }
        self.push_connection_toast(
            "Connection lost",
            "The connection to the server was lost.",
            ToastTone::Warn,
        );
        self.connection_cue(tab_id, "connection_lost");
        if reconnecting && !self.reconnect_disabled_tabs.contains(tab_id) {
            self.connection_cue(tab_id, "connection_reconnecting");
        }
        self.push_system_line(tab_id, "disconnected from server");
    }

    pub(super) fn project_tofu_prompt(&mut self, payload: &Value, trust_status: TrustStatus) {
        let obj = parse_json_payload(payload);
        let server_addr = obj
            .get("server_addr")
            .or_else(|| obj.get("addr"))
            .and_then(Value::as_str)
            .unwrap_or(&self.ui_state.login.addr)
            .to_owned();
        let fingerprint = obj
            .get("fingerprint")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let previous_fingerprint = obj
            .get("previous_fingerprint")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .or_else(|| self.lookup_previous_fingerprint(&server_addr));
        self.ui_state.login.connecting = false;
        self.ui_state.connect_splash = None;
        self.ui_state.login.tofu_prompt = Some(TofuPrompt {
            server_addr,
            fingerprint,
            previous_fingerprint,
            trust_status,
        });
        self.ui_state.show_login = true;
    }

    pub(super) fn project_server_rules(&mut self, origin_tab_id: Option<&str>, payload: &Value) {
        let obj = parse_json_payload(payload);
        let accepted = obj
            .get("accepted")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let text = obj
            .get("text")
            .or_else(|| obj.get("rules_text"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let version = obj
            .get("hash")
            .or_else(|| obj.get("version"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let target_tab_id = origin_tab_id
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .or_else(|| self.ui_state.active_server().map(|s| s.tab_id.clone()));
        if accepted || text.is_empty() {
            let tab_matches = match (&self.rules_prompt_tab_id, &target_tab_id) {
                (Some(cur), Some(tgt)) => cur == tgt,
                _ => true,
            };
            if tab_matches {
                let had_rules = self.ui_state.login.rules_prompt.take().is_some();
                self.rules_prompt_tab_id = None;
                if had_rules
                    && !self.ui_state.servers.is_empty()
                    && self.ui_state.login.tofu_prompt.is_none()
                {
                    self.ui_state.show_login = false;
                }
            }
            return;
        }
        let server_name = target_tab_id
            .as_deref()
            .and_then(|tid| self.ui_state.servers.iter().find(|s| s.tab_id == tid))
            .or_else(|| self.ui_state.active_server())
            .map(|s| s.label.clone())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| self.ui_state.login.addr.clone());
        self.rules_prompt_tab_id = target_tab_id;
        self.ui_state.connect_splash = None;
        self.ui_state.login.rules_prompt = Some(RulesPrompt {
            server_name,
            version,
            rules_text: text.to_owned(),
            accepted_checked: false,
        });
        self.ui_state.show_login = true;
    }

    pub(super) fn outcome_connect_completed(
        &mut self,
        attempt_id: u64,
        reconnect_tab_id: Option<String>,
        addr: String,
        nickname: String,
        result: ConnectTabResult,
    ) {
        let matches_pending = self
            .pending_connect
            .as_ref()
            .is_some_and(|p| p.attempt_id == attempt_id);
        let owns_login_form =
            matches_pending || (reconnect_tab_id.is_none() && self.pending_connect.is_none());
        if owns_login_form {
            self.ui_state.login.connecting = false;
        }
        let reconnect_creds = reconnect_tab_id
            .as_ref()
            .and_then(|rt| self.in_flight_reconnect_creds.remove(rt));
        if result.error.is_empty() {
            let completed_pending = if matches_pending {
                self.pending_connect.take()
            } else {
                None
            };
            let completed_display_name = completed_pending.as_ref().map(|p| p.display_name.clone());
            if !result.tab_id.is_empty() && self.closed_tab_ids.contains(&result.tab_id) {
                if matches_pending {
                    self.ui_state.connect_splash = None;
                }
                // Stale connect completion for a tab already closed by the user:
                // drop it cleanly instead of resurrecting a ghost tab.
                if self.app.tab_cm_by_id(&result.tab_id).is_some() {
                    let app = Arc::clone(&self.app);
                    let stale_tab = result.tab_id;
                    let _ = self.spawn_task(async move {
                        app.disconnect_tab(&stale_tab).await;
                    });
                }
                return;
            }
            let reconnected_tab_id = reconnect_tab_id.or_else(|| {
                completed_pending
                    .as_ref()
                    .and_then(|p| p.reconnect_tab_id.clone())
            });
            if let Some(pending) = completed_pending
                && !pending.guest_mode
                && pending.remember_password
                && (!pending.password.is_empty() || !pending.server_password.is_empty())
                && pending.addr == addr
                && pending.nickname == nickname
                && let Some(ref store) = self.login_password_store
                && store.is_available()
            {
                let creds = LoginPasswords {
                    password: (*pending.password).clone(),
                    server_password: (*pending.server_password).clone(),
                };
                let save_err = store.save(&addr, &nickname, &creds).err();
                if let Some(err) = save_err {
                    self.push_toast(
                        "Saved password",
                        &format!("Could not save password: {err}"),
                        ToastTone::Warn,
                    );
                }
            }
            if owns_login_form {
                self.ui_state.login.error = None;
                self.ui_state.login.error_category = None;
                self.ui_state.login.error_field = None;
                self.ui_state.login.error_technical_details = None;
                self.ui_state.login.tofu_prompt = None;
                if matches_pending {
                    if self.ui_state.login.rules_prompt.is_some() {
                        self.ui_state.connect_splash = None;
                    } else if let Some(splash) = self.ui_state.connect_splash.as_mut() {
                        splash.settle();
                    }
                }
                if self.ui_state.login.rules_prompt.is_none()
                    && self.ui_state.login.tofu_prompt.is_none()
                {
                    self.ui_state.show_login = false;
                }
            }
            let existing_tab = self.ui_state.servers.iter_mut().find(|s| {
                s.tab_id == result.tab_id
                    || reconnected_tab_id
                        .as_deref()
                        .is_some_and(|rt| s.tab_id == rt)
            });
            // `App::reconnect_tab` emits `snapshot` (which clears `srv.reconnecting`)
            // before returning `ConnectCompleted`, so include `reconnected_tab_id`.
            let mut was_reconnecting = reconnected_tab_id.is_some();
            if let Some(existing) = existing_tab {
                was_reconnecting = was_reconnecting
                    || existing.reconnecting
                    || (!existing.connected && existing.connection_overlay.is_some());
                if !result.tab_id.is_empty() {
                    existing.tab_id = result.tab_id.clone();
                }
                existing.connected = true;
                existing.reconnecting = false;
                existing.connection_overlay = None;
            } else {
                self.ui_state.servers.push(ServerTabState {
                    tab_id: result.tab_id.clone(),
                    label: sanitize_display_text(&addr),
                    addr: addr.clone(),
                    nickname: nickname.clone(),
                    connected: true,
                    ..Default::default()
                });
                self.ui_state.active_server_idx = self.ui_state.servers.len() - 1;
            }
            self.tray.set_connected(true);
            self.cancel_tab_reconnect(&result.tab_id);
            self.reconnect_disabled_tabs.remove(&result.tab_id);
            if let Some(ref rtid) = reconnected_tab_id {
                self.reconnect_disabled_tabs.remove(rtid);
            }
            let now = self.cues.now();
            if was_reconnecting {
                self.presence_mut(&result.tab_id).connection_restored(now);
            }
            self.reset_watches(&result.tab_id);
            self.connection_cue(
                &result.tab_id,
                if was_reconnecting {
                    "connection_reconnected"
                } else {
                    "connection_connected"
                },
            );
            self.session_started(&result.tab_id);
            // Ensure the Olm ratchet session initializes on authenticated
            // Olm-capable tabs (even before any inbox doorbell arrives)
            // and that the global chat scope key (0) is published.
            let mut server_recommends_update = false;
            if let Some(cm) = self
                .app
                .tab_cm_by_id(&result.tab_id)
                .or_else(|| self.app.cm_load())
            {
                self.app.notify_authenticated(&cm);
                let snap = cm.session_snapshot();
                if cm.capabilities().devices && !snap.keyless {
                    self.check_linked_devices(result.tab_id.clone());
                }
                server_recommends_update = !noxa_client::runtime::recommended_update(
                    &snap.recommended_version,
                    &noxa_version::string(),
                )
                .is_empty();
                if cm.scope_keys().current(0).is_none() {
                    let _ = self.spawn_task(async move {
                        let snap = cm.session_snapshot();
                        if !snap.unique_id.is_empty()
                            && let Ok(id) = cm.identity()
                            && let Ok(record) = signed_e2e_key_record(&id, &snap.unique_id)
                        {
                            let _ = cm
                                .write(MSG_KEY_PUBLISH, &KeyPublish { public_key: record })
                                .await;
                        }
                    });
                }
            }
            let update_settings = self.app.get_settings();
            if server_recommends_update
                && update_settings.updates_auto_install
                && !self.update_restored
            {
                self.trigger_recommended_update();
            } else if was_reconnecting && update_settings.updates_check_on_reconnect {
                let _ = self.trigger_quiet_update_check();
            }
            if !result.tab_id.is_empty() {
                if was_reconnecting {
                    self.channel_history_loaded
                        .retain(|(t, _)| t != &result.tab_id);
                    self.conversation_history_loaded
                        .retain(|(t, _)| t != &result.tab_id);
                    self.conversations_loaded_tabs.remove(&result.tab_id);
                }
                if let Some(ch_id) = self
                    .ui_state
                    .servers
                    .iter()
                    .find(|s| s.tab_id == result.tab_id)
                    .map(|s| s.active_channel_id)
                    && ch_id > 0
                {
                    self.ensure_channel_history_loaded(&result.tab_id, ch_id);
                }
                self.ensure_dm_and_conversations_loaded(&result.tab_id);
                self.restore_update_view(&result.tab_id);
            }
            if owns_login_form {
                self.invite_connected(&addr, &result.tab_id);
            }
            let now_sec = current_unix_ms().div_euclid(1000);
            if let Ok(updated) = self.app.update_settings(|s| {
                let recent_display_name = completed_display_name.clone().unwrap_or_else(|| {
                    s.recents
                        .iter()
                        .find(|r| r.addr == addr && r.nickname == nickname)
                        .map(|r| r.display_name.clone())
                        .unwrap_or_default()
                });
                s.recents
                    .retain(|r| !(r.addr == addr && r.nickname == nickname));
                s.recents.insert(
                    0,
                    RecentServer {
                        addr: addr.clone(),
                        nickname: nickname.clone(),
                        display_name: recent_display_name,
                        last_used: now_sec,
                    },
                );
                s.recents.truncate(10);
            }) {
                *self
                    .settings_snapshot
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) = updated.clone();
                self.ui_state.login.recents = updated.recents.clone();
                self.ui_state.settings_draft.settings.recents = updated.recents.clone();
                if let Some(ref mut committed) = self.ui_state.settings_draft.committed_snapshot {
                    committed.recents = updated.recents;
                }
            }
        } else if let Some(fp) = extract_presented_fingerprint(&result.error) {
            let previous_fingerprint = self.lookup_previous_fingerprint(&addr);
            if matches_pending {
                self.ui_state.connect_splash = None;
            }
            if owns_login_form
                || (self.pending_connect.is_none() && self.ui_state.login.tofu_prompt.is_none())
            {
                if let Some(creds) = reconnect_creds {
                    self.pending_reconnect_tofu = Some(creds);
                }
                self.ui_state.login.error = Some(result.error);
                self.ui_state.login.tofu_prompt = Some(TofuPrompt {
                    server_addr: addr,
                    fingerprint: fp,
                    previous_fingerprint,
                    trust_status: TrustStatus::Mismatch,
                });
                self.ui_state.show_login = true;
            } else if let Some(rtab) = reconnect_tab_id {
                if let Some(srv) = self.ui_state.servers.iter_mut().find(|s| s.tab_id == rtab) {
                    srv.connected = false;
                    srv.reconnecting = false;
                    srv.connection_overlay = Some(ConnectionOverlayState::Disconnected {
                        reason: Some(result.error.clone()),
                    });
                }
                self.push_toast("Certificate changed", &result.error, ToastTone::Error);
                self.connection_cue(&rtab, "reconnect_failed");
                return;
            }
            self.say("connection_failed");
        } else {
            let pending_reconnect = if matches_pending {
                self.ui_state.connect_splash = None;
                self.pending_connect.take().and_then(|p| p.reconnect_tab_id)
            } else {
                None
            };
            let failed_reconnect_tab = reconnect_tab_id.or(pending_reconnect);
            if let Some(rtab) = failed_reconnect_tab {
                let should_retry = !result.terminal
                    && !self.reconnect_disabled_tabs.contains(&rtab)
                    && self.app.get_settings().reconnect_on_loss
                    && self
                        .ui_state
                        .servers
                        .iter()
                        .any(|s| s.tab_id == rtab && !s.connected && s.reconnecting);
                if should_retry {
                    let next_attempt = self
                        .reconnect_attempt_by_tab
                        .get(&rtab)
                        .copied()
                        .unwrap_or(1)
                        .saturating_add(1);
                    self.schedule_tab_reconnect(rtab, next_attempt);
                } else if let Some(srv) =
                    self.ui_state.servers.iter_mut().find(|s| s.tab_id == rtab)
                {
                    srv.connected = false;
                    srv.reconnecting = false;
                    srv.connection_overlay = Some(ConnectionOverlayState::Disconnected {
                        reason: Some(result.error.clone()),
                    });
                    self.connection_cue(&rtab, "reconnect_failed");
                }
                self.push_connection_toast("Connection failed", &result.error, ToastTone::Error);
            } else {
                self.ui_state.login.error = Some(result.error.clone());
                self.say("connection_failed");
                self.push_toast("Connection failed", &result.error, ToastTone::Error);
            }
        }
    }

    pub(super) fn outcome_rules_accept_result(
        &mut self,
        tab_id: String,
        version: String,
        result: Result<(), String>,
    ) {
        let matches_prompt = self
            .ui_state
            .login
            .rules_prompt
            .as_ref()
            .is_some_and(|p| p.version == version)
            && self.rules_prompt_tab_id.as_deref().unwrap_or("") == tab_id;
        if !matches_prompt {
            return;
        }
        match result {
            Ok(()) => {
                self.ui_state.login.rules_prompt = None;
                self.rules_prompt_tab_id = None;
                if !self.ui_state.servers.is_empty() && self.ui_state.login.tofu_prompt.is_none() {
                    self.ui_state.show_login = false;
                }
                self.push_toast("Server rules", "Accepted server rules.", ToastTone::Success);
                // Before that the server refused to send any channel.
                self.subscriptions_asked.retain(|(t, _)| *t != tab_id);
                self.message_rights_asked.retain(|(t, _), _| *t != tab_id);
                let shown = self.ui_state.servers.iter().find(|s| s.tab_id == tab_id);
                if let Some(channel_id) = shown.map(|s| s.active_channel_id).filter(|c| *c > 0) {
                    self.ensure_channel_history_loaded(&tab_id, channel_id);
                }
                self.resolve_invite(&tab_id);
            }
            Err(err) => {
                self.push_toast("Server rules", &err, ToastTone::Error);
            }
        }
    }

    pub(super) fn outcome_reconnect_timer_fired(&mut self, tab_id: String, attempt: u32) {
        self.reconnect_tasks_by_tab.remove(&tab_id);
        if !self.app.get_settings().reconnect_on_loss {
            return;
        }
        let target = self
            .ui_state
            .servers
            .iter_mut()
            .find(|s| s.tab_id == tab_id && !s.connected && s.reconnecting)
            .map(|srv| {
                srv.connection_overlay = Some(ConnectionOverlayState::Reconnecting {
                    attempt,
                    next_retry_secs: None,
                });
                (srv.addr.clone(), srv.nickname.clone())
            });
        if let Some((addr, nick)) = target {
            let (pwd, server_pwd) = self
                .login_password_store
                .as_ref()
                .filter(|s| s.is_available())
                .and_then(|s| s.load(&addr, &nick).ok())
                .map(|p| {
                    (
                        Zeroizing::new(p.password.clone()),
                        Zeroizing::new(p.server_password.clone()),
                    )
                })
                .unwrap_or_else(|| (Zeroizing::new(String::new()), Zeroizing::new(String::new())));
            self.start_reconnect_tab(tab_id, addr, nick, pwd, server_pwd);
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn action_connect_submit(
        &mut self,
        addr: String,
        nickname: String,
        display_name: String,
        password: String,
        server_password: String,
        mut remember_password: bool,
        guest_mode: bool,
    ) {
        // Zeroize raw passwords from LoginFormState immediately after submission.
        self.ui_state.login.password.zeroize();
        self.ui_state.login.server_password.zeroize();
        let mut effective_password = Zeroizing::new(password);
        let mut effective_server_password = Zeroizing::new(server_password);
        let addr = if addr.trim().to_ascii_lowercase().starts_with("noxa://") {
            let invite = parse_protocol_url(addr.trim())
                .ok()
                .and_then(|link| Invite::from_link(&link));
            let Some(invite) = invite else {
                self.ui_state.login.error = Some("This invite link is not valid.".to_owned());
                self.ui_state.login.error_field = Some(LoginErrorField::Addr);
                return;
            };
            // From here on only the address: the token must not reach recents or messages.
            let addr = invite.addr.clone();
            self.ui_state.login.addr = addr.clone();
            self.expect_invite(invite);
            // An unticked box deletes saved passwords, but only if it was shown for this server.
            if self.remember_hint.0 != addr.to_ascii_lowercase() {
                self.sync_saved_password_hint(&addr, &nickname, false);
                remember_password |= self.ui_state.login.has_saved_password;
            }
            addr
        } else {
            addr
        };
        if !guest_mode {
            let remove_err = if let Some(ref store) = self.login_password_store {
                if !remember_password {
                    store.remove(&addr, &nickname).err()
                } else {
                    if store.is_available()
                        && (effective_password.is_empty() || effective_server_password.is_empty())
                        && let Ok(saved) = store.load(&addr, &nickname)
                    {
                        if effective_password.is_empty() && !saved.password.is_empty() {
                            effective_password = Zeroizing::new(saved.password.clone());
                        }
                        if effective_server_password.is_empty() && !saved.server_password.is_empty()
                        {
                            effective_server_password =
                                Zeroizing::new(saved.server_password.clone());
                        }
                    }
                    None
                }
            } else {
                None
            };
            if let Some(err) = remove_err {
                self.push_toast(
                    "Saved password",
                    &format!("Could not remove saved password: {err}"),
                    ToastTone::Warn,
                );
            }
        }
        self.start_connect(
            addr,
            nickname,
            display_name,
            effective_password,
            effective_server_password,
            remember_password,
            guest_mode,
        );
    }

    pub(super) fn action_select_bookmark(&mut self, idx: usize) {
        if let Some(bm) = self.ui_state.login.bookmarks.get(idx).cloned() {
            self.pending_connect = None;
            self.ui_state.login.password.zeroize();
            self.ui_state.login.server_password.zeroize();
            self.ui_state.login.addr = bm.addr.clone();
            if !bm.nickname.is_empty() {
                self.ui_state.login.nickname = bm.nickname.clone();
            }
            self.ui_state.login.display_name = bm.nickname_override.clone();
            self.sync_saved_password_hint(&bm.addr, &self.ui_state.login.nickname.clone(), false);
            self.ui_state.login.error = None;
            self.ui_state.login.error_field = None;
            self.ui_state.login.tofu_prompt = None;
            self.ui_state.login.rules_prompt = None;
        }
    }

    pub(super) fn action_select_recent_server(&mut self, idx: usize) {
        if let Some(rec) = self.ui_state.login.recents.get(idx).cloned() {
            self.pending_connect = None;
            self.ui_state.login.password.zeroize();
            self.ui_state.login.server_password.zeroize();
            self.ui_state.login.addr = rec.addr.clone();
            if !rec.nickname.is_empty() {
                self.ui_state.login.nickname = rec.nickname.clone();
            }
            self.ui_state.login.display_name = rec.display_name.clone();
            self.sync_saved_password_hint(&rec.addr, &self.ui_state.login.nickname.clone(), false);
            self.ui_state.login.error = None;
            self.ui_state.login.error_field = None;
        }
    }

    pub(super) fn action_toggle_bookmark(&mut self, addr: String, nickname: String) {
        // A pasted invite is saved as its server, without the secret token.
        let addr = server_of_invite(&addr);
        let addr_norm = addr.trim().to_ascii_lowercase();
        let nick_trim = nickname.trim().to_owned();
        if let Ok(updated) = self.app.update_settings(|s| {
            let existing = s.bookmarks.iter().position(|b| {
                b.addr.trim().to_ascii_lowercase() == addr_norm && b.nickname.trim() == nick_trim
            });
            if let Some(pos) = existing {
                s.bookmarks.remove(pos);
            } else {
                s.bookmarks.insert(
                    0,
                    noxa_client::Bookmark {
                        name: addr.clone(),
                        addr: addr.clone(),
                        nickname: nick_trim.clone(),
                        ..Default::default()
                    },
                );
            }
        }) {
            *self
                .settings_snapshot
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = updated.clone();
            self.ui_state.login.bookmarks = updated.bookmarks.clone();
            self.ui_state.settings_draft.settings.bookmarks = updated.bookmarks.clone();
            if let Some(ref mut committed) = self.ui_state.settings_draft.committed_snapshot {
                committed.bookmarks = updated.bookmarks;
            }
        }
    }

    pub(super) fn action_tofu_accept(&mut self, server_addr: String, fingerprint: String) {
        match self
            .app
            .trust_server_fingerprint(&server_addr, &fingerprint)
        {
            Ok(()) => {
                self.ui_state.login.tofu_prompt = None;
                self.ui_state.login.error = None;
                self.push_toast(
                    "Certificate trusted",
                    &format!("Pinned TLS fingerprint for {server_addr}"),
                    ToastTone::Success,
                );
                if let Some(pending) = self.pending_connect.take()
                    && pending.addr == server_addr
                {
                    self.pending_reconnect_tofu = None;
                    self.start_connect(
                        pending.addr,
                        pending.nickname,
                        pending.display_name,
                        pending.password,
                        pending.server_password,
                        pending.remember_password,
                        pending.guest_mode,
                    );
                } else if let Some(cont) = self.pending_reconnect_tofu.take()
                    && cont.addr == server_addr
                {
                    if let Some(srv) = self
                        .ui_state
                        .servers
                        .iter_mut()
                        .find(|s| s.tab_id == cont.tab_id)
                    {
                        srv.reconnecting = true;
                        srv.connection_overlay = Some(ConnectionOverlayState::Checking);
                    }
                    self.ui_state.show_login = false;
                    self.start_reconnect_tab(
                        cont.tab_id,
                        cont.addr,
                        cont.nickname,
                        cont.password,
                        cont.server_password,
                    );
                }
            }
            Err(err) => {
                self.pending_connect = None;
                self.pending_reconnect_tofu = None;
                self.ui_state.login.error = Some(err.clone());
                self.push_toast("Trust failed", &err, ToastTone::Error);
            }
        }
    }

    pub(super) fn action_tofu_reject(&mut self, server_addr: String) {
        self.pending_connect = None;
        // The tab that asked would show "Checking" for ever.
        if let Some(refused) = self.pending_reconnect_tofu.take() {
            self.cancel_tab_reconnect(&refused.tab_id);
            let mut servers = self.ui_state.servers.iter_mut();
            if let Some(srv) = servers.find(|s| s.tab_id == refused.tab_id) {
                srv.connected = false;
                srv.reconnecting = false;
                srv.connection_overlay = Some(ConnectionOverlayState::Disconnected {
                    reason: Some("The certificate was not trusted.".to_owned()),
                });
            }
        }
        self.ui_state.login.password.zeroize();
        self.ui_state.login.server_password.zeroize();
        self.ui_state.login.tofu_prompt = None;
        self.ui_state.login.connecting = false;
        self.ui_state.connect_splash = None;
        self.ui_state.login.error = Some(format!(
            "Connection aborted: certificate for {server_addr} was not trusted."
        ));
    }

    pub(super) fn action_retry_tab_connection(&mut self) {
        if let Some((tab_id, addr, nick)) = self.ui_state.active_server_mut().map(|srv| {
            srv.reconnecting = true;
            srv.connection_overlay = Some(ConnectionOverlayState::Checking);
            (srv.tab_id.clone(), srv.addr.clone(), srv.nickname.clone())
        }) {
            self.reconnect_disabled_tabs.remove(&tab_id);
            let (pwd, server_pwd) = self
                .login_password_store
                .as_ref()
                .filter(|s| s.is_available())
                .and_then(|s| s.load(&addr, &nick).ok())
                .map(|p| {
                    (
                        Zeroizing::new(p.password.clone()),
                        Zeroizing::new(p.server_password.clone()),
                    )
                })
                .unwrap_or_else(|| (Zeroizing::new(String::new()), Zeroizing::new(String::new())));
            self.start_reconnect_tab(tab_id, addr, nick, pwd, server_pwd);
        }
    }

    pub(super) fn action_stop_tab_reconnect(&mut self) {
        let tab_id = self.ui_state.active_server().map(|s| s.tab_id.clone());
        if let Some(tid) = tab_id {
            self.cancel_tab_reconnect(&tid);
        }
        if let Some(srv) = self.ui_state.active_server_mut() {
            srv.reconnecting = false;
            srv.connection_overlay = Some(ConnectionOverlayState::Disconnected {
                reason: Some("Automatic reconnect stopped.".to_owned()),
            });
        }
    }

    pub(super) fn action_open_tab_connection_settings(&mut self) {
        self.pending_connect = None;
        self.ui_state.login.password.zeroize();
        self.ui_state.login.server_password.zeroize();
        self.ui_state.show_login = true;
        if let Some((addr, nick)) = self
            .ui_state
            .active_server()
            .map(|srv| (srv.addr.clone(), srv.nickname.clone()))
        {
            self.ui_state.login.addr = addr.clone();
            self.ui_state.login.nickname = nick.clone();
            self.sync_saved_password_hint(&addr, &nick, false);
            self.ui_state.login.focus_addr_requested = true;
        }
    }

    pub(super) fn action_accept_server_rules(&mut self, version: String) {
        let app = Arc::clone(&self.app);
        let tx = self.event_tx.clone();
        let tab_id = self
            .rules_prompt_tab_id
            .clone()
            .or_else(|| self.ui_state.active_server().map(|s| s.tab_id.clone()))
            .unwrap_or_default();
        // Another tab being offline must not pass for an acceptance here.
        if self.app.connected() || self.rules_prompt_tab_id.is_some() {
            let req_tab_id = tab_id.clone();
            let req_version = version.clone();
            if !self.spawn_task(async move {
                let result = if !req_tab_id.is_empty() {
                    app.accept_server_rules_for_tab(&req_tab_id, &req_version)
                        .await
                } else {
                    app.accept_server_rules(&req_version).await
                };
                let _ = tx
                    .send(BridgeEvent::AsyncOutcome(
                        BridgeAsyncOutcome::RulesAcceptResult {
                            tab_id: req_tab_id,
                            version: req_version,
                            result,
                        },
                    ))
                    .await;
            }) {
                self.push_toast(
                    "Server rules",
                    "Cannot accept rules: async runtime is unavailable.",
                    ToastTone::Error,
                );
            }
        } else {
            // Offline/unit-test state transition clears prompt locally.
            self.ui_state.login.rules_prompt = None;
            self.rules_prompt_tab_id = None;
            if !self.ui_state.servers.is_empty() && self.ui_state.login.tofu_prompt.is_none() {
                self.ui_state.show_login = false;
            }
        }
    }

    pub(super) fn action_decline_server_rules(&mut self) {
        self.pending_connect = None;
        self.ui_state.login.password.zeroize();
        self.ui_state.login.rules_prompt = None;
        self.ui_state.show_login = true;
        // The prompt can belong to a background tab; never disconnect another server.
        let tab_id = self
            .rules_prompt_tab_id
            .take()
            .or_else(|| self.ui_state.active_server().map(|s| s.tab_id.clone()))
            .unwrap_or_default();
        let app = Arc::clone(&self.app);
        let _ = self.spawn_task(async move {
            if !tab_id.is_empty() {
                app.disconnect_tab(&tab_id).await;
            } else {
                app.disconnect().await;
            }
        });
    }

    pub(super) fn sync_saved_password_hint(&mut self, addr: &str, nickname: &str, typing: bool) {
        let addr = &server_of_invite(addr);
        let has_saved = self.login_password_store.as_ref().is_some_and(|store| {
            store.is_available()
                && store
                    .load(addr, nickname)
                    .is_ok_and(|p| !p.password.is_empty() || !p.server_password.is_empty())
        });
        self.ui_state.login.has_saved_password = has_saved;
        // The box differs from what this method last wrote only when the user
        // ticked or unticked it. Typing passes through partial addresses, so
        // that choice also survives them until a server with saved passwords
        // is reached: an unticked box deletes saved passwords on connect.
        let server = addr.trim().to_ascii_lowercase();
        let chosen = self.ui_state.login.remember_password != self.remember_hint.1;
        let same_server = server == self.remember_hint.0;
        if !(chosen && (same_server || (typing && !has_saved))) {
            self.ui_state.login.remember_password = has_saved;
            self.remember_hint.1 = has_saved;
        }
        self.remember_hint.0 = server;
        self.ui_state.login.password_hint = if has_saved {
            Some("Saved passwords will be used automatically if left blank.".to_owned())
        } else {
            None
        };
    }

    fn start_reconnect_tab(
        &mut self,
        tab_id: String,
        addr: String,
        nickname: String,
        password: Zeroizing<String>,
        server_password: Zeroizing<String>,
    ) {
        let attempt_id = self.next_connect_attempt_id.fetch_add(1, Ordering::Relaxed);
        let app = Arc::clone(&self.app);
        let tx = self.event_tx.clone();
        let reconnect_tid = tab_id.clone();
        self.in_flight_reconnect_creds.insert(
            tab_id.clone(),
            PendingReconnectTofu {
                tab_id: tab_id.clone(),
                addr: addr.clone(),
                nickname: nickname.clone(),
                password: Zeroizing::new((*password).clone()),
                server_password: Zeroizing::new((*server_password).clone()),
            },
        );
        if !self.spawn_task(async move {
            let result = app
                .reconnect_tab(
                    &reconnect_tid,
                    (*password).clone(),
                    (*server_password).clone(),
                )
                .await;
            let _ = tx
                .send(BridgeEvent::AsyncOutcome(
                    BridgeAsyncOutcome::ConnectCompleted {
                        attempt_id,
                        reconnect_tab_id: Some(reconnect_tid),
                        addr,
                        nickname,
                        result,
                    },
                ))
                .await;
        }) {
            self.in_flight_reconnect_creds.remove(&tab_id);
            let err = "Cannot reconnect: async runtime is unavailable.".to_owned();
            if let Some(srv) = self
                .ui_state
                .servers
                .iter_mut()
                .find(|s| s.tab_id == tab_id)
            {
                srv.reconnecting = false;
                srv.connection_overlay = Some(ConnectionOverlayState::Disconnected {
                    reason: Some(err.clone()),
                });
            }
            self.push_connection_toast("Reconnect failed", &err, ToastTone::Error);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn start_connect(
        &mut self,
        addr: String,
        nickname: String,
        display_name: String,
        password: Zeroizing<String>,
        server_password: Zeroizing<String>,
        remember_password: bool,
        guest_mode: bool,
    ) {
        self.ui_state.login.connecting = true;
        self.ui_state.login.error = None;
        self.ui_state.login.error_field = None;
        self.ui_state.login.error_technical_details = None;
        self.ui_state.login.tofu_prompt = None;
        let attempt_id = self.next_connect_attempt_id.fetch_add(1, Ordering::Relaxed);
        let german = self
            .ui_state
            .settings_draft
            .settings
            .speech_language
            .eq_ignore_ascii_case("de");
        self.ui_state.connect_splash = Some(ConnectSplashState::start(&addr, german, attempt_id));
        self.pending_connect = Some(PendingConnectContext {
            attempt_id,
            reconnect_tab_id: None,
            addr: addr.clone(),
            nickname: nickname.clone(),
            display_name: display_name.clone(),
            password: password.clone(),
            server_password: server_password.clone(),
            remember_password,
            guest_mode,
        });

        let app = Arc::clone(&self.app);
        let tx = self.event_tx.clone();
        if !self.spawn_task(async move {
            let result = if guest_mode && server_password.is_empty() {
                app.connect_guest_bookmark_tab_with_id("", &addr, &nickname)
                    .await
            } else if guest_mode {
                // Guest auth uses empty account password while still passing server_password.
                app.connect_named_bookmark_tab_with_id(
                    "",
                    &addr,
                    &nickname,
                    "",
                    "",
                    server_password.as_str(),
                )
                .await
            } else {
                app.connect_named_bookmark_tab_with_id(
                    "",
                    &addr,
                    &nickname,
                    &display_name,
                    password.as_str(),
                    server_password.as_str(),
                )
                .await
            };
            let _ = tx
                .send(BridgeEvent::AsyncOutcome(
                    BridgeAsyncOutcome::ConnectCompleted {
                        attempt_id,
                        reconnect_tab_id: None,
                        addr,
                        nickname,
                        result,
                    },
                ))
                .await;
        }) {
            self.ui_state.login.connecting = false;
            self.ui_state.connect_splash = None;
            self.pending_connect = None;
            let err = "Cannot connect: async runtime is unavailable.".to_owned();
            self.ui_state.login.error = Some(err.clone());
            self.push_toast("Connection failed", &err, ToastTone::Error);
        }
    }

    fn lookup_previous_fingerprint(&self, addr: &str) -> Option<String> {
        let ks = self.known_servers.as_ref()?;
        let canonical = canonical_server_destination(addr).ok()?;
        ks.servers().get(&canonical).cloned()
    }

    pub(super) fn cancel_tab_reconnect(&mut self, tab_id: &str) {
        self.reconnect_attempt_by_tab.remove(tab_id);
        if let Some(handle) = self.reconnect_tasks_by_tab.remove(tab_id) {
            handle.abort();
        }
    }

    fn schedule_tab_reconnect(&mut self, tab_id: String, attempt: u32) {
        if let Some(old) = self.reconnect_tasks_by_tab.remove(&tab_id) {
            old.abort();
        }
        self.reconnect_attempt_by_tab
            .insert(tab_id.clone(), attempt);
        // Go's reconnect schedule: 5s first, then min(30s, 10s * 2^min(2, n-2)),
        // plus optional server shutdown jitter on attempt 1.
        let base_secs: u64 = if attempt <= 1 {
            5 + self.shutdown_jitter_by_tab.remove(&tab_id).unwrap_or(0)
        } else {
            let exp = (attempt - 2).min(2);
            (10u64 << exp).min(30)
        };
        if let Some(srv) = self
            .ui_state
            .servers
            .iter_mut()
            .find(|s| s.tab_id == tab_id)
        {
            srv.reconnecting = true;
            srv.connection_overlay = Some(ConnectionOverlayState::Reconnecting {
                attempt,
                next_retry_secs: Some(base_secs as f32),
            });
        }
        let Ok(rt) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let tx = self.event_tx.clone();
        let repaint = Arc::clone(&self.repaint_ctx);
        let tid = tab_id.clone();
        let handle = rt.spawn(async move {
            tokio::time::sleep(std::time::Duration::from_secs(base_secs)).await;
            let _ = tx
                .send(BridgeEvent::AsyncOutcome(
                    BridgeAsyncOutcome::ReconnectTimerFired {
                        tab_id: tid,
                        attempt,
                    },
                ))
                .await;
            wake_repaint(&repaint);
        });
        self.reconnect_tasks_by_tab.insert(tab_id, handle);
    }
}
