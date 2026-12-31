//! Notifications, toasts, sound and speech cues, unread state, and search.

use std::sync::atomic::Ordering;
use std::time::Instant;

use noxa_client::desktop::{NativeToastActivation, NativeToastRequest};
use noxa_ui::{CenterViewMode, ComposerScope, DialogState, ToastTone};
use serde_json::Value;

use super::ClientUiBridge;
use super::cues::dnd_active;
use super::helpers::current_unix_ms;

fn generate_toast_token(seq: u64) -> String {
    use std::collections::hash_map::RandomState;
    use std::hash::BuildHasher as _;
    let h1 = RandomState::new().hash_one((seq, std::process::id(), 1u8));
    let h2 = RandomState::new().hash_one((seq, std::process::id(), 2u8));
    format!("{h1:016x}{h2:016x}")
}

impl ClientUiBridge {
    pub(super) fn event_toast(&mut self, origin_tab_id: Option<&str>, payload: &Value) {
        let title = payload
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or("Notification");
        let body = payload
            .get("body")
            .or_else(|| payload.get("message"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let tone = match payload.get("tone").and_then(Value::as_str) {
            Some("success") => ToastTone::Success,
            Some("warn" | "warning") => ToastTone::Warn,
            Some("error") => ToastTone::Error,
            _ => ToastTone::Info,
        };
        self.push_toast(title, body, tone);
        let tab_id = self.target_tab_id(origin_tab_id).unwrap_or_default();
        self.maybe_show_native_toast(&tab_id, "general", title, body, false);
    }

    pub(super) fn apply_toast_activation(&mut self, activation: NativeToastActivation) {
        let Some((origin_tab_id, origin_conv)) = self.toast_origins.remove(&activation.token)
        else {
            self.push_answer_toast(
                "Notification expired",
                "Could not match notification to an active server tab.",
                ToastTone::Error,
            );
            return;
        };
        let Some(tab_idx) = self
            .ui_state
            .servers
            .iter()
            .position(|s| s.tab_id == origin_tab_id)
        else {
            self.push_answer_toast(
                "Notification expired",
                "The originating server tab is no longer open; notification action ignored.",
                ToastTone::Error,
            );
            return;
        };

        let conv = if !origin_conv.is_empty() {
            origin_conv
        } else {
            activation.conversation
        };

        if activation.action == "read" {
            if !conv.is_empty()
                && let Some(srv) = self.ui_state.servers.get_mut(tab_idx)
                && let Some(dm) = srv.dm_conversations.iter_mut().find(|d| d.id == conv)
            {
                srv.unread_count = srv.unread_count.saturating_sub(dm.unread_count);
                dm.unread_count = 0;
            }
            self.sync_unread_tray();
            return;
        }

        if activation.action == "reply" && !activation.reply.trim().is_empty() {
            if !self.dm_e2ee_supported {
                let err = "E2EE direct-message encryption hooks are not configured in this headless host build.";
                if let Some(srv) = self.ui_state.servers.get_mut(tab_idx) {
                    srv.send_error = Some(err.to_owned());
                }
                self.push_toast("Direct messages unavailable", err, ToastTone::Error);
                return;
            }
            self.ui_state.active_server_idx = tab_idx;
            self.app.set_active_tab(&origin_tab_id);
            if !conv.is_empty()
                && let Some(srv) = self.ui_state.servers.get_mut(tab_idx)
            {
                srv.center_mode = CenterViewMode::DirectMessages;
                srv.composer_scope = ComposerScope::Direct;
                srv.active_dm_id = Some(conv.clone());
                if let Some(dm) = srv.dm_conversations.iter_mut().find(|d| d.id == conv) {
                    srv.unread_count = srv.unread_count.saturating_sub(dm.unread_count);
                    dm.unread_count = 0;
                }
            }
            self.refresh_active_server_messages();
            self.sync_unread_tray();
            self.send_message_for_tab(
                origin_tab_id,
                0,
                Some(conv),
                ComposerScope::Direct,
                activation.reply,
                None,
            );
            return;
        }

        self.ui_state.active_server_idx = tab_idx;
        self.app.set_active_tab(&origin_tab_id);
        if !conv.is_empty()
            && conv != "general"
            && let Some(srv) = self.ui_state.servers.get_mut(tab_idx)
        {
            srv.center_mode = CenterViewMode::DirectMessages;
            if self.dm_e2ee_supported {
                srv.composer_scope = ComposerScope::Direct;
            }
            srv.active_dm_id = Some(conv.clone());
            if let Some(dm) = srv.dm_conversations.iter_mut().find(|d| d.id == conv) {
                srv.unread_count = srv.unread_count.saturating_sub(dm.unread_count);
                dm.unread_count = 0;
            }
            self.refresh_active_server_messages();
            self.sync_unread_tray();
        }
    }

    pub(super) fn outcome_mutation_notice(
        &mut self,
        title: String,
        result: Result<String, String>,
    ) {
        match result {
            Ok(msg) => {
                self.ui_state.admin_panel.status_message = Some(msg.clone());
                self.push_toast(&title, &msg, ToastTone::Success);
            }
            Err(err) => {
                self.ui_state.admin_panel.status_message = Some(err.clone());
                self.push_toast(&title, &err, ToastTone::Error);
            }
        }
    }

    pub(super) fn action_open_notifications(&mut self) {
        self.ui_state.unread_notifications = 0;
        self.ui_state.dialog = DialogState::Notifications;
        self.tray.clear_mentions();
        self.sync_unread_tray();
    }

    pub(super) fn action_clear_notifications(&mut self) {
        self.ui_state.notifications.clear();
        self.ui_state.unread_notifications = 0;
        self.tray.clear_mentions();
        self.sync_unread_tray();
    }

    pub(super) fn action_open_quick_switcher(&mut self) {
        self.ui_state.dialog = DialogState::QuickSwitcher {
            query: String::new(),
        };
    }

    pub(super) fn action_toggle_dnd(&mut self) {
        let next = !self.ui_state.settings_draft.settings.dnd_enabled;
        match self.app.update_settings(|s| {
            s.dnd_enabled = next;
        }) {
            Ok(updated) => {
                *self
                    .settings_snapshot
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) = updated.clone();
                self.ui_state.settings_draft.settings.dnd_enabled = updated.dnd_enabled;
                if let Some(ref mut committed) = self.ui_state.settings_draft.committed_snapshot {
                    committed.dnd_enabled = updated.dnd_enabled;
                }
                self.push_answer_toast(
                    "Do Not Disturb",
                    if updated.dnd_enabled {
                        "Do Not Disturb enabled."
                    } else {
                        "Do Not Disturb disabled."
                    },
                    ToastTone::Info,
                );
            }
            Err(err) => {
                self.push_answer_toast(
                    "Do Not Disturb",
                    &format!("Failed to save setting: {err}"),
                    ToastTone::Warn,
                );
            }
        }
    }

    pub(super) fn action_jump_to_search_hit(&mut self, channel_id: i64) {
        self.ui_state.dialog = DialogState::None;
        if let Some(srv) = self.ui_state.active_server_mut() {
            srv.active_channel_id = channel_id;
            srv.active_thread_msg_id = None;
            srv.center_mode = CenterViewMode::ChannelChat;
            srv.composer_scope = ComposerScope::Channel;
        }
        self.refresh_active_server_messages();
    }

    /// Shows a pop-up; do not disturb only lists it in the notification center.
    pub(super) fn push_toast(&mut self, title: &str, body: &str, tone: ToastTone) {
        if dnd_active(&self.app.get_settings(), current_unix_ms()) {
            let tab_id = self.active_tab_id();
            let body = match tone {
                ToastTone::Error | ToastTone::Warn => noxa_ui::redact_error_secrets(body),
                _ => body.to_owned(),
            };
            self.record_only(&tab_id, "toast", title, &body);
            return;
        }
        self.push_answer_toast(title, body, tone);
    }

    /// Answers something the user just did, so it shows in do not disturb too.
    pub(super) fn push_answer_toast(&mut self, title: &str, body: &str, tone: ToastTone) {
        let id = self.next_toast_id.fetch_add(1, Ordering::Relaxed);
        self.ui_state.push_toast(id, title, body, tone);
    }

    /// A pop-up about the connection, which has its own switch.
    pub(super) fn push_connection_toast(&mut self, title: &str, body: &str, tone: ToastTone) {
        if self.app.get_settings().notify_connection {
            self.push_toast(title, body, tone);
        }
    }

    pub(super) fn maybe_show_native_toast(
        &mut self,
        tab_id: &str,
        conversation: &str,
        title: &str,
        body: &str,
        replyable: bool,
    ) {
        let settings = self.app.get_settings();
        if dnd_active(&settings, current_unix_ms()) || settings.windows_notifications == Some(false)
        {
            return;
        }
        let show_previews = settings.native_notification_previews != Some(false);
        let (effective_title, effective_body) = if show_previews {
            (title, body)
        } else {
            ("noXa", "New message")
        };
        if !self.toasts.available() {
            let _ = self
                .balloon_notifier
                .notify(effective_title, effective_body);
            return;
        }
        let seq = self.next_native_toast_seq.fetch_add(1, Ordering::Relaxed);
        let token = generate_toast_token(seq);
        let req = NativeToastRequest {
            token: token.clone(),
            conversation: conversation.to_owned(),
            title: effective_title.to_owned(),
            body: effective_body.to_owned(),
            replyable,
            placeholder: if replyable {
                "Reply...".to_owned()
            } else {
                String::new()
            },
            reply_label: if replyable {
                "Send".to_owned()
            } else {
                String::new()
            },
            read_label: "Mark read".to_owned(),
        };
        if self.toasts.show(&req, Instant::now()).is_ok() {
            self.toast_origins
                .insert(token.clone(), (tab_id.to_owned(), conversation.to_owned()));
            self.toast_origin_order.push_back(token);
            while self.toast_origin_order.len() > 256 {
                if let Some(evicted) = self.toast_origin_order.pop_front() {
                    self.toast_origins.remove(&evicted);
                }
            }
        } else {
            // Fall back to text-only balloon notification when native toast
            // delivery fails or does not support actionable/replyable toasts.
            let _ = self
                .balloon_notifier
                .notify(effective_title, effective_body);
        }
    }

    pub(super) fn sync_unread_tray(&self) {
        let total: u32 = self
            .ui_state
            .servers
            .iter()
            .map(|s| s.unread_count)
            .fold(0u32, u32::saturating_add);
        let clamped = i32::try_from(total).unwrap_or(i32::MAX);
        self.tray.set_unread(clamped);
    }
}
