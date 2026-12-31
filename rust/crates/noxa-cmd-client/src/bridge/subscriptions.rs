//! Following the channels the user reads (`chat_subscriptions.go`). The server
//! sends keys and new messages only for the joined channel and for these.

use std::sync::Arc;
use std::time::Duration;

use noxa_client::App;
use serde_json::Value;

use super::ChatScope;
use super::ClientUiBridge;
use super::chat::current_view_scope;
use super::events::BridgeEvent;

/// Longer than the server's default window of three seconds.
const RETRY_AFTER: Duration = Duration::from_secs(4);

/// Asks for one channel; the server answers with the new set.
pub(super) async fn subscribe(app: &App, tab_id: &str, channel_id: i64) {
    let result = app.subscribe_channels_for_tab(tab_id, vec![channel_id], true);
    if let Err(error) = result.await {
        tracing::warn!(tab_id, channel_id, %error, "following a channel failed");
    }
}

impl ClientUiBridge {
    /// Whether to ask the server for this channel now. A refused channel is not
    /// asked for again until the user selects it.
    pub(super) fn wants_subscription(&mut self, tab_id: &str, channel_id: i64) -> bool {
        let readable = self.ui_state.servers.iter().any(|srv| {
            srv.tab_id == tab_id
                && srv.connected
                && srv
                    .channels
                    .iter()
                    .any(|c| c.id == channel_id && c.system_kind != "home")
        });
        readable
            && self
                .app
                .subscriptions_for_tab(tab_id)
                .is_ok_and(|held| !held.contains(&channel_id))
            && self
                .subscriptions_asked
                .insert((tab_id.to_owned(), channel_id))
    }

    pub(super) fn follow_channel(&mut self, tab_id: &str, channel_id: i64) {
        if self.wants_subscription(tab_id, channel_id) {
            let (app, tab_id) = (Arc::clone(&self.app), tab_id.to_owned());
            self.spawn_task(async move { subscribe(&app, &tab_id, channel_id).await });
        }
    }

    /// The server's set after a change. Leaving a voice channel ends following
    /// it, although it may still be the one on screen.
    pub(super) fn event_subscriptions(&mut self, origin_tab_id: Option<&str>) {
        let Some(tab_id) = origin_tab_id else {
            return;
        };
        let held = self.app.subscriptions_for_tab(tab_id).unwrap_or_default();
        self.subscriptions_asked
            .retain(|(tab, id)| tab != tab_id || !held.contains(id));
        let shown = self.ui_state.active_server().filter(|s| s.tab_id == tab_id);
        if let Some(ChatScope::Channel(id @ 1..)) = shown.and_then(current_view_scope) {
            self.follow_channel(tab_id, id);
        }
    }

    /// Changing channels quickly runs into the server's limit; then the channel
    /// on screen is asked for once more. Every other refusal is final.
    pub(super) fn event_subscription_refused(&mut self, origin_tab_id: Option<&str>, why: &str) {
        let tab_id = origin_tab_id.unwrap_or_default().to_owned();
        tracing::warn!(tab_id, why, "the server refused to send a channel");
        let shown = self.ui_state.active_server().filter(|s| s.tab_id == tab_id);
        let Some(ChatScope::Channel(id)) = shown.and_then(current_view_scope) else {
            return;
        };
        // Several refusals at once lead to one new request.
        if !why.contains("rate limit") || !self.subscriptions_asked.remove(&(tab_id.clone(), id)) {
            return;
        }
        let tx = self.event_tx.clone();
        self.spawn_task(async move {
            tokio::time::sleep(RETRY_AFTER).await;
            let again = BridgeEvent::AppEvent {
                origin_tab_id: Some(tab_id),
                name: "subscriptions".to_owned(),
                payload: Value::Null,
            };
            let _ = tx.send(again).await;
        });
    }
}
