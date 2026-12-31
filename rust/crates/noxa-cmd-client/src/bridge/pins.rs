//! Pinned messages: the mark on loaded messages and the list (`chat-ui-pins.js`).

use std::collections::HashSet;
use std::sync::Arc;

use noxa_client::app::App;
use noxa_netproto::ChatPinsResponse;
use noxa_ui::{DialogState, PinnedMessages, ToastTone, sanitize_display_text};

use super::activity::preview_line;
use super::chat::current_view_scope;
use super::chat_tools::ChatOutcome;
use super::helpers::shorten_uid;
use super::{ChatScope, ClientUiBridge};

async fn list_pins(app: &App, tab_id: String, channel_id: i64) -> ChatOutcome {
    let result = app.chat_pins_for_tab(&tab_id, channel_id).await;
    ChatOutcome::Pins {
        tab_id,
        channel_id,
        result,
    }
}

impl ClientUiBridge {
    pub(super) fn load_pins(&mut self, tab_id: &str, channel_id: i64) {
        let (app, report) = (Arc::clone(&self.app), self.reporter());
        let tab_id = tab_id.to_owned();
        self.spawn_task(async move {
            report.send(list_pins(&app, tab_id, channel_id).await).await;
        });
    }

    pub(super) fn action_open_pinned_messages(&mut self) {
        let Some(srv) = self.ui_state.active_server() else {
            return;
        };
        let Some(ChatScope::Channel(channel_id)) = current_view_scope(srv) else {
            return;
        };
        let tab_id = srv.tab_id.clone();
        self.load_pins(&tab_id, channel_id);
        self.ui_state.dialog = DialogState::PinnedMessages(PinnedMessages {
            tab_id,
            channel_id,
            pins: None,
        });
    }

    pub(super) fn action_unpin_message(&mut self, message_id: u64) {
        let DialogState::PinnedMessages(dialog) = &mut self.ui_state.dialog else {
            return;
        };
        let Ok(id) = i64::try_from(message_id) else {
            return;
        };
        dialog.pins = None;
        let (tab_id, channel_id) = (dialog.tab_id.clone(), dialog.channel_id);
        let (app, report) = (Arc::clone(&self.app), self.reporter());
        self.spawn_task(async move {
            let unpin = app.chat_pin_message_for_tab(&tab_id, channel_id, id, false);
            if let Err(error) = unpin.await {
                report.send(ChatOutcome::UnpinRefused(error)).await;
            }
            // Also after a refusal: the list shows what the server has.
            report.send(list_pins(&app, tab_id, channel_id).await).await;
        });
    }

    pub(super) fn outcome_unpin_refused(&mut self, error: &str) {
        let error = sanitize_display_text(error);
        self.push_toast("Pin not removed", &error, ToastTone::Error);
    }

    pub(super) fn outcome_pins(
        &mut self,
        tab_id: String,
        channel_id: i64,
        result: Result<ChatPinsResponse, String>,
    ) {
        let rows = result.map(|answer| {
            let rows = answer.pins.into_iter().filter_map(|pin| {
                let message = pin.message.unwrap_or_default();
                let author = if message.from_nickname.is_empty() {
                    shorten_uid(&message.from_unique_id)
                } else {
                    message.from_nickname
                };
                let text = if message.deleted {
                    "[Message deleted]".to_owned()
                } else {
                    preview_line(&message.body)
                };
                let id = u64::try_from(pin.message_id).ok()?;
                Some((id, sanitize_display_text(&format!("{author}: {text}"))))
            });
            rows.collect::<Vec<_>>()
        });
        match &rows {
            Ok(rows) if self.ui_state.servers.iter().any(|s| s.tab_id == tab_id) => {
                let key = (tab_id.clone(), ChatScope::Channel(channel_id));
                let pins: HashSet<u64> = rows.iter().map(|(id, _)| *id).collect();
                for msg in self.scoped_messages.get_mut(&key).into_iter().flatten() {
                    msg.pinned = pins.contains(&msg.id);
                }
                self.pins.insert((tab_id.clone(), channel_id), pins);
                self.refresh_active_server_messages();
            }
            Ok(_) => {}
            Err(error) => tracing::debug!(channel_id, %error, "reading the pins failed"),
        }
        if let DialogState::PinnedMessages(dialog) = &mut self.ui_state.dialog
            && dialog.tab_id == tab_id
            && dialog.channel_id == channel_id
        {
            dialog.pins = Some(rows.map_err(|error| sanitize_display_text(&error)));
        }
    }

    /// Somebody pinned or unpinned a message.
    pub(super) fn note_pin(&mut self, tab_id: &str, channel_id: i64, message_id: u64, on: bool) {
        if let Some(pins) = self.pins.get_mut(&(tab_id.to_owned(), channel_id)) {
            if on {
                pins.insert(message_id);
            } else {
                pins.remove(&message_id);
            }
        }
        if let DialogState::PinnedMessages(dialog) = &self.ui_state.dialog
            && dialog.tab_id == tab_id
            && dialog.channel_id == channel_id
        {
            self.load_pins(tab_id, channel_id);
        }
    }
}
