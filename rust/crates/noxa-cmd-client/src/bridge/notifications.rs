//! Notifications, toasts, sound and speech cues, unread state, and search.

use std::sync::atomic::Ordering;
use std::time::Instant;

use noxa_client::desktop::{NativeToastActivation, NativeToastRequest};
use noxa_ui::{ComposerScope, DialogState, ToastTone, UiAction};
use serde_json::Value;

use super::chat::current_view_scope;
use super::cues::{Notice, dnd_active};
use super::helpers::current_unix_ms;
use super::{ChatScope, ClientUiBridge};

fn generate_toast_token(seq: u64) -> String {
    use std::collections::hash_map::RandomState;
    use std::hash::BuildHasher as _;
    let h1 = RandomState::new().hash_one((seq, std::process::id(), 1u8));
    let h2 = RandomState::new().hash_one((seq, std::process::id(), 2u8));
    format!("{h1:016x}{h2:016x}")
}

/// Where a click or an answer on a Windows notification goes.
pub(super) struct ToastOrigin {
    tab_id: String,
    /// Identity that was signed in; another one must not answer for it.
    uid: String,
    target: ToastTarget,
}

enum ToastTarget {
    Tab,
    Direct(String),
    Channel(i64),
    Call(String),
}

/// One Windows notification is shown per key.
fn toast_key(tab_id: &str, target: &ToastTarget, event: &str) -> String {
    match target {
        ToastTarget::Tab => format!("{tab_id}|{event}"),
        ToastTarget::Direct(id) => format!("{tab_id}|dm:{id}"),
        ToastTarget::Channel(id) => format!("{tab_id}|ch:{id}"),
        ToastTarget::Call(id) => format!("{tab_id}|call:{id}"),
    }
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
        self.maybe_show_native_toast(&Notice {
            tab_id: &tab_id,
            event: "toast",
            title,
            body,
            ..Default::default()
        });
    }

    pub(super) fn apply_toast_activation(&mut self, activation: NativeToastActivation) {
        let origin = self.toast_origins.remove(&activation.token);
        let tab = origin.as_ref().and_then(|o| {
            let idx = self
                .ui_state
                .servers
                .iter()
                .position(|s| s.tab_id == o.tab_id)?;
            (self.self_ids_for_tab(&o.tab_id, Some(&o.tab_id)).1 == o.uid).then_some(idx)
        });
        let (Some(ToastOrigin { tab_id, target, .. }), Some(tab_idx)) = (origin, tab) else {
            self.push_answer_toast(
                "Notification expired",
                "The server tab of this notification is no longer open.",
                ToastTone::Error,
            );
            return;
        };
        if activation.action == "read" {
            self.mark_toast_target_read(tab_idx, &tab_id, &target);
            return;
        }
        if self.ui_state.active_server_idx != tab_idx {
            self.ui_state.active_server_idx = tab_idx;
            self.app.set_active_tab(&tab_id);
        }
        // An answer is sent like one typed in the open conversation.
        let (channel_id, dm_id, scope) = match target {
            ToastTarget::Tab => return,
            ToastTarget::Call(id) => {
                if activation.action == "open" {
                    return;
                }
                if !self.call_rings(&tab_id, &id) {
                    self.push_answer_toast("Private call", "This call is over.", ToastTone::Info);
                } else if activation.action == "answer" {
                    self.dispatch_ui_action(UiAction::AcceptPrivateCall(id));
                } else {
                    self.dispatch_ui_action(UiAction::DeclinePrivateCall(id));
                }
                return;
            }
            ToastTarget::Direct(id) => {
                self.action_select_dm_conversation(id.clone());
                (0, Some(id), ComposerScope::Direct)
            }
            ToastTarget::Channel(id) => {
                self.action_select_channel(id);
                (id, None, ComposerScope::Channel)
            }
        };
        if activation.action == "reply" {
            let (text, now) = (activation.reply, super::outbox::Delivery::AfterUndoTime);
            self.send_message_for_tab(tab_id, channel_id, dm_id, scope, text, None, now);
        }
    }

    fn mark_toast_target_read(&mut self, tab_idx: usize, tab_id: &str, target: &ToastTarget) {
        let scope = match target {
            ToastTarget::Direct(id) => Some(ChatScope::Dm(id.clone())),
            ToastTarget::Channel(id) => Some(ChatScope::Channel(*id)),
            ToastTarget::Tab | ToastTarget::Call(_) => None,
        };
        self.forget_unseen(|tab, seen, _| tab == tab_id && Some(seen) == scope.as_ref());
        let srv = &mut self.ui_state.servers[tab_idx];
        let mut group = None;
        match target {
            ToastTarget::Tab | ToastTarget::Call(_) => {}
            ToastTarget::Direct(id) => {
                if let Some(dm) = srv.dm_conversations.iter_mut().find(|d| d.id == *id) {
                    srv.unread_count = srv.unread_count.saturating_sub(dm.take_unread());
                    group = dm.is_group.then(|| id.clone());
                }
            }
            ToastTarget::Channel(id) => {
                if let Some(ch) = srv.channels.iter_mut().find(|c| c.id == *id) {
                    srv.unread_count = srv.unread_count.saturating_sub(ch.unread_count);
                    ch.unread_count = 0;
                    ch.mention_count = 0;
                }
                srv.has_mention &= srv.channels.iter().any(|c| c.mention_count > 0);
            }
        }
        if let Some(id) = group {
            self.mark_group_read(tab_id, &id);
        }
        self.sync_unread_tray();
    }

    /// Takes down the Windows notification of a conversation that was opened.
    pub(super) fn clear_direct_toast(&self, tab_id: &str, dm_id: &str) {
        let target = ToastTarget::Direct(dm_id.to_owned());
        self.toasts.clear(&toast_key(tab_id, &target, ""));
    }

    pub(super) fn clear_channel_toast(&self, tab_id: &str, channel_id: i64) {
        let target = ToastTarget::Channel(channel_id);
        self.toasts.clear(&toast_key(tab_id, &target, ""));
    }

    /// The window came to the front: the user sees what the badges counted.
    pub(super) fn pump_focus(&mut self) {
        let focused = self.is_window_focused();
        if self.ui_state.zen_mode {
            self.cues.was_zen = true;
        } else if focused
            && std::mem::take(&mut self.cues.was_zen)
            && let Some(srv) = self.ui_state.active_server()
            && let Some(scope) = current_view_scope(srv)
        {
            let target = match scope {
                ChatScope::Dm(id) => ToastTarget::Direct(id),
                ChatScope::Channel(id) => ToastTarget::Channel(id),
            };
            let tab_id = srv.tab_id.clone();
            self.mark_toast_target_read(self.ui_state.active_server_idx, &tab_id, &target);
        }
        if focused && !self.cues.was_focused {
            self.cues.unseen.clear();
            self.tray.clear_mentions();
            self.sync_unread_tray();
        }
        self.cues.was_focused = focused;
        // Answered, declined or given up: nothing may go on ringing in Windows.
        if let Some((tab_id, id)) = self.cues.call_toast.take() {
            if self.call_rings(&tab_id, &id) {
                self.cues.call_toast = Some((tab_id, id));
            } else {
                let target = ToastTarget::Call(id);
                self.toasts.clear(&toast_key(&tab_id, &target, ""));
            }
        }
    }

    fn call_rings(&self, tab_id: &str, id: &str) -> bool {
        self.ui_state.servers.iter().any(|s| {
            let call = s.active_call.as_ref();
            s.tab_id == tab_id && call.is_some_and(|c| c.call_id == id && c.incoming_ringing)
        })
    }

    /// Counts a message that arrived while the window was in the background.
    pub(super) fn note_unseen(&mut self, tab_id: &str, scope: ChatScope, author: &str) {
        let Some(srv) = self.ui_state.active_server().filter(|s| s.tab_id == tab_id) else {
            return;
        };
        let open = !self.ui_state.zen_mode && current_view_scope(srv).as_ref() == Some(&scope);
        let direct = matches!(scope, ChatScope::Dm(_));
        if !(open || direct) || self.is_window_focused() || self.replaying_tabs.contains(tab_id) {
            return;
        }
        let key = (tab_id.to_owned(), scope, author.to_owned());
        let unseen = self.cues.unseen.entry(key).or_default();
        unseen.open += u32::from(open);
        unseen.mentions += i32::from(direct);
        if direct {
            self.tray.add_mention();
        }
        self.sync_unread_tray();
    }

    /// Takes messages out of the badges that were read or hidden.
    pub(super) fn forget_unseen(&mut self, gone: impl Fn(&str, &ChatScope, &str) -> bool) {
        let mut mentions = 0;
        self.cues.unseen.retain(|(tab, scope, author), unseen| {
            let gone = gone(tab, scope, author);
            mentions += if gone { unseen.mentions } else { 0 };
            !gone
        });
        self.tray.remove_mentions(mentions);
        self.sync_unread_tray();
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

    pub(super) fn action_jump_to_search_hit(&mut self, channel_id: i64, message_id: u64) {
        self.jump_to_message(noxa_client::app::SavedMessageReference {
            kind: "channel".to_owned(),
            channel_id,
            message_id: i64::try_from(message_id).unwrap_or(0),
            ..Default::default()
        });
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

    pub(super) fn maybe_show_native_toast(&mut self, notice: &Notice<'_>) {
        let (title, body) = (notice.title, notice.body);
        let message = matches!(notice.event, "channel_message" | "mention" | "keyword");
        let target = if !notice.call.is_empty() {
            ToastTarget::Call(notice.call.to_owned())
        } else if !notice.conversation.is_empty() {
            ToastTarget::Direct(notice.conversation.to_owned())
        } else if message && notice.channel_id > 0 {
            ToastTarget::Channel(notice.channel_id)
        } else {
            ToastTarget::Tab
        };
        // A notice without a message (news in a discussion) has nothing to answer.
        let replyable = match target {
            ToastTarget::Direct(_) => notice.replyable,
            ToastTarget::Channel(_) => notice.message_id > 0,
            ToastTarget::Tab | ToastTarget::Call(_) => false,
        };
        let call = matches!(target, ToastTarget::Call(_));
        let settings = self.app.get_settings();
        if dnd_active(&settings, current_unix_ms()) || settings.windows_notifications == Some(false)
        {
            return;
        }
        let show_previews = settings.native_notification_previews != Some(false);
        let (effective_title, effective_body) = if show_previews {
            (title, body)
        } else if call {
            ("noXa", "Incoming private call")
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
            conversation: toast_key(notice.tab_id, &target, notice.event),
            title: effective_title.to_owned(),
            body: effective_body.to_owned(),
            replyable,
            call,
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
            if call {
                self.cues.call_toast = Some((notice.tab_id.to_owned(), notice.call.to_owned()));
            }
            let origin = ToastOrigin {
                tab_id: notice.tab_id.to_owned(),
                uid: self.self_ids_for_tab(notice.tab_id, Some(notice.tab_id)).1,
                target,
            };
            self.toast_origins.insert(token.clone(), origin);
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
            .chain(self.cues.unseen.values().map(|u| u.open))
            .fold(0, u32::saturating_add);
        let clamped = i32::try_from(total).unwrap_or(i32::MAX);
        self.tray.set_unread(clamped);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use noxa_client::desktop::{
        ToastActivationCallback, ToastBackend, WinToast, WinToastAppData, WinToastError,
    };

    use super::*;
    use crate::bridge::BridgeConfig;

    /// What Windows shows now: tag and content.
    #[derive(Default)]
    struct Screen(Mutex<Vec<(String, String)>>);

    impl ToastBackend for Screen {
        fn set_callback(&self, _: Option<ToastActivationCallback>) {}
        fn register(&self, _: &WinToastAppData) -> Result<(), WinToastError> {
            Ok(())
        }
        fn show(&self, _: &str, toast: &WinToast) -> Result<(), WinToastError> {
            let toast = (toast.tag.clone(), toast.xml.clone());
            self.0.lock().unwrap().push(toast);
            Ok(())
        }
        fn remove(&self, _: &str, _: &str, tag: &str) -> Result<(), WinToastError> {
            self.0.lock().unwrap().retain(|(shown, _)| shown != tag);
            Ok(())
        }
        fn clear(&self, _: &str) -> Result<(), WinToastError> {
            Ok(())
        }
    }

    #[test]
    fn the_notification_of_a_call_goes_when_it_stops_ringing() {
        // Answering needs a connection: tests/voice_e2e.rs.
        for button in ["decline", "given up"] {
            let screen = Arc::new(Screen::default());
            let host = Arc::new(crate::host::HeadlessWindowHost::default());
            let mut cfg = BridgeConfig::with_host(host);
            cfg.toast_backend = Some(Arc::clone(&screen) as Arc<dyn ToastBackend>);
            let mut bridge = ClientUiBridge::new(cfg);
            assert!(bridge.toasts().init("noxa-client", ""));
            bridge.ui_state.servers = vec![noxa_ui::ServerTabState {
                tab_id: "t".to_owned(),
                connected: true,
                active_call: Some(noxa_ui::ActiveCallState {
                    call_id: "c1".to_owned(),
                    is_private_call: true,
                    incoming_ringing: true,
                    ..Default::default()
                }),
                ..Default::default()
            }];
            bridge.maybe_show_native_toast(&Notice {
                tab_id: "t",
                event: "poke",
                title: "Private call",
                body: "Incoming private call from Ann",
                conversation: "ann-uid",
                call: "c1",
                ..Default::default()
            });
            bridge.drain_events();
            let shown = screen.0.lock().unwrap().clone();
            let [(_, xml)] = &shown[..] else {
                panic!("the call is on the screen as long as it rings: {shown:?}");
            };
            assert!(
                xml.contains("incomingCall") && xml.contains("from Ann"),
                "{xml}"
            );

            if button == "given up" {
                bridge.ui_state.servers[0].active_call = None;
            } else {
                let start = format!("noxa-toast:v1:{button}:");
                let at = xml.find(&start).unwrap();
                let arguments = &xml[at..at + start.len() + 32];
                bridge
                    .toasts()
                    .handle_activation(arguments, &[], Instant::now());
            }
            bridge.drain_events();
            bridge.drain_events();
            let call = bridge.ui_state.servers[0].active_call.as_ref();
            assert!(call.is_none(), "{button}");
            assert!(screen.0.lock().unwrap().is_empty(), "{button}");
        }
    }
}
