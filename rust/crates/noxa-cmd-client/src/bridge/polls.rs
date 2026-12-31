//! Inline polls: definitions in messages, server state, and voting.

use std::sync::Arc;

use noxa_netproto::{PollDefinition, PollRequest, PollState, decode_poll};
use noxa_ui::{
    ComposerPanel, ConversationKey, PollForm, PollItem, PollOptionItem, poll_options,
    sanitize_display_text,
};
use serde_json::Value;

use super::ChatScope;
use super::ClientUiBridge;
use super::chat_tools::ChatOutcome;
use super::events::{BridgeAsyncOutcome, BridgeEvent, wake_repaint};
use super::helpers::{current_unix_ms, json_u64};

/// Builds the poll card of a channel message, or `None` for ordinary text.
pub(super) fn poll_from_text(message_id: u64, text: &str) -> Option<PollItem> {
    let def = decode_poll(text).ok().flatten()?;
    if !(2..=10).contains(&def.options.len())
        || def.question.chars().count() > 300
        || def.options.iter().any(|o| o.chars().count() > 80)
    {
        return None;
    }
    Some(PollItem {
        id: message_id.to_string(),
        question: sanitize_display_text(&def.question),
        options: def
            .options
            .iter()
            .enumerate()
            .map(|(i, label)| PollOptionItem {
                id: i.to_string(),
                label: sanitize_display_text(label),
                ..Default::default()
            })
            .collect(),
        multi_select: def.multiple,
        closed: def.closes_at.saturating_mul(1000) <= current_unix_ms(),
        closes_at: def.closes_at,
        ..Default::default()
    })
}

/// The full choice list to send after a click on `choice`.
fn toggle_choice(poll: &PollItem, choice: i64) -> Vec<i64> {
    let mut choices: Vec<i64> = (0i64..)
        .zip(&poll.options)
        .filter(|(_, o)| o.voted_by_self)
        .map(|(i, _)| i)
        .collect();
    if choices.contains(&choice) {
        choices.retain(|c| *c != choice);
    } else if poll.multi_select {
        choices.push(choice);
        choices.sort_unstable();
    } else {
        choices = vec![choice];
    }
    choices
}

fn apply_state(poll: &mut PollItem, state: &PollState) {
    if state.counts.len() != poll.options.len() {
        poll.error = Some("The server sent an unusable poll result.".to_owned());
        return;
    }
    poll.error = None;
    // A slow answer must not undo a newer one.
    if state.version < poll.version {
        return;
    }
    for ((i, option), count) in (0i64..).zip(&mut poll.options).zip(&state.counts) {
        option.votes = u32::try_from((*count).max(0)).unwrap_or(u32::MAX);
        option.voted_by_self = state.choices.contains(&i);
    }
    poll.total_votes = u32::try_from(state.total_voters.max(0)).unwrap_or(u32::MAX);
    poll.closed = state.closed;
    if state.closes_at > 0 {
        poll.closes_at = state.closes_at;
    }
    poll.version = state.version;
}

impl ClientUiBridge {
    pub(super) fn open_poll_form(&mut self) {
        if let Some(srv) = self.ui_state.active_server_mut() {
            srv.composer_panel = ComposerPanel::Poll(PollForm::default());
        }
    }

    pub(super) fn create_poll(&mut self) {
        let submission = self.next_tool_id();
        let Some(srv) = self.ui_state.active_server_mut() else {
            return;
        };
        let (scope, target) = match srv.visible_conversation() {
            ConversationKey::Channel(id) if id > 0 => ("channel", id.to_string()),
            ConversationKey::Server => ("global", String::new()),
            _ => return,
        };
        let tab_id = srv.tab_id.clone();
        let ComposerPanel::Poll(form) = &mut srv.composer_panel else {
            return;
        };
        let options = match poll_options(form) {
            Ok(options) => options,
            Err(error) => {
                form.error = Some(error.to_owned());
                return;
            }
        };
        form.busy = true;
        form.submission = submission;
        form.error = None;
        let poll = PollDefinition {
            question: form.question.trim().to_owned(),
            options,
            multiple: form.multiple,
            closes_at: current_unix_ms() / 1000 + form.duration.seconds(),
        };
        let (app, report) = (Arc::clone(&self.app), self.reporter());
        self.spawn_task(async move {
            let result = app
                .create_poll_for_tab(&tab_id, scope, &target, &poll)
                .await;
            report
                .send(ChatOutcome::PollCreated {
                    tab_id,
                    submission,
                    result,
                })
                .await;
        });
    }

    pub(super) fn server_event_poll_changed(&mut self, origin_tab_id: Option<&str>, data: &Value) {
        let id = json_u64(data.get("message_id"));
        if let Some(tab_id) = self.target_tab_id(origin_tab_id) {
            self.request_poll(&tab_id, id, "get", Vec::new());
        }
    }

    pub(super) fn action_vote_poll(&mut self, poll_id: &str, option_id: &str) {
        let (Ok(message_id), Ok(choice)) = (poll_id.parse::<u64>(), option_id.parse::<i64>())
        else {
            return;
        };
        let Some(tab_id) = self.ui_state.active_server().map(|s| s.tab_id.clone()) else {
            return;
        };
        let Some(poll) = self.find_poll(&tab_id, message_id) else {
            return;
        };
        let expired = poll.closes_at > 0 && poll.closes_at * 1000 <= current_unix_ms();
        if poll.busy || poll.closed || expired || poll.options.get(choice as usize).is_none() {
            return;
        }
        // Without the saved choices a vote would silently drop earlier ones.
        if poll.version == 0 {
            self.request_poll(&tab_id, message_id, "get", Vec::new());
            return;
        }
        let choices = toggle_choice(&poll, choice);
        self.request_poll(&tab_id, message_id, "vote", choices);
    }

    fn find_poll(&self, tab_id: &str, message_id: u64) -> Option<PollItem> {
        self.scoped_messages
            .iter()
            .filter(|((tid, scope), _)| tid == tab_id && scope.is_channel())
            .find_map(|(_, msgs)| msgs.iter().find(|m| m.id == message_id))
            .and_then(|m| m.poll.clone())
    }

    fn update_poll(&mut self, tab_id: &str, message_id: u64, f: impl Fn(&mut PollItem)) {
        self.mutate_tab_message(tab_id, ChatScope::is_channel, message_id, |m| {
            if let Some(poll) = m.poll.as_mut() {
                f(poll);
            }
        });
    }

    /// Runs one poll request per message at a time; a refresh that arrives while
    /// one runs is repeated afterwards.
    pub(super) fn request_poll(
        &mut self,
        tab_id: &str,
        message_id: u64,
        action: &'static str,
        choices: Vec<i64>,
    ) {
        let Ok(wire_id) = i64::try_from(message_id) else {
            return;
        };
        if wire_id == 0 || self.find_poll(tab_id, message_id).is_none() {
            return;
        }
        let key = (tab_id.to_owned(), message_id);
        if let Some(refresh_again) = self.poll_in_flight.get_mut(&key) {
            *refresh_again |= action == "get";
            return;
        }
        let app = Arc::clone(&self.app);
        let tx = self.event_tx.clone();
        let repaint = Arc::clone(&self.repaint_ctx);
        let tid = tab_id.to_owned();
        if self.spawn_task(async move {
            let request = PollRequest {
                message_id: wire_id,
                action: action.to_owned(),
                choices,
            };
            let result = app.poll_for_tab(&tid, request).await;
            let _ = tx
                .send(BridgeEvent::AsyncOutcome(BridgeAsyncOutcome::PollLoaded {
                    tab_id: tid,
                    message_id,
                    result,
                }))
                .await;
            wake_repaint(&repaint);
        }) {
            self.poll_in_flight.insert(key, false);
            self.update_poll(tab_id, message_id, |p| p.busy = true);
        }
    }

    pub(super) fn outcome_poll_loaded(
        &mut self,
        tab_id: &str,
        message_id: u64,
        result: &Result<PollState, String>,
    ) {
        let again = self
            .poll_in_flight
            .remove(&(tab_id.to_owned(), message_id))
            .unwrap_or(false);
        self.update_poll(tab_id, message_id, |poll| {
            poll.busy = false;
            match result {
                Ok(state) => apply_state(poll, state),
                Err(err) => poll.error = Some(format!("Poll failed: {err}")),
            }
        });
        if again {
            self.request_poll(tab_id, message_id, "get", Vec::new());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn poll(multiple: bool) -> PollItem {
        poll_from_text(
            5,
            &format!(
                r#"[noxa-poll:v1]{{"question":"Q","options":["a","b","c"],"multiple":{multiple},"closes_at":9999999999}}"#
            ),
        )
        .expect("poll")
    }

    fn state(version: u64, choices: &[i64]) -> PollState {
        PollState {
            counts: vec![3, 1, 0],
            choices: choices.to_vec(),
            total_voters: 4,
            version,
            ..Default::default()
        }
    }

    #[test]
    fn choices_toggle_and_multiple_polls_keep_earlier_votes() {
        let mut multi = poll(true);
        apply_state(&mut multi, &state(1, &[1]));
        assert_eq!(toggle_choice(&multi, 0), [0, 1]);
        assert_eq!(toggle_choice(&multi, 1), [0i64; 0]);
        let mut single = poll(false);
        apply_state(&mut single, &state(1, &[1]));
        assert_eq!(toggle_choice(&single, 2), [2]);
    }

    #[test]
    fn older_or_malformed_states_do_not_replace_newer_ones() {
        let mut p = poll(true);
        apply_state(&mut p, &state(3, &[0]));
        apply_state(&mut p, &state(2, &[1, 2]));
        assert!(p.options[0].voted_by_self && !p.options[1].voted_by_self);
        assert_eq!((p.options[0].votes, p.total_votes, p.version), (3, 4, 3));
        let mut bad = state(4, &[1]);
        bad.counts.pop();
        apply_state(&mut p, &bad);
        assert!(p.error.is_some() && p.version == 3);
    }
}
