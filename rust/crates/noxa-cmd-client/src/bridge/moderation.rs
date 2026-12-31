//! Kick and ban with a reason, and the user's rights to do so.

use std::sync::Arc;

use noxa_authorization::Capability;
use noxa_netproto::{DiscussionRequest, RoleState};
use noxa_ui::{BAN_DURATIONS, DialogState, ModerationDialog, ModerationKind, ModerationRights};

use super::chat::current_view_scope;
use super::chat_tools::ChatOutcome;
use super::events::{BridgeAsyncOutcome, BridgeEvent, wake_repaint};
use super::{ChatScope, ClientUiBridge};

/// How long a question about rights rests after it failed.
const RIGHTS_RETRY_MS: u64 = 30_000;

/// What was asked about one channel of a tab.
pub(super) struct RightsQuestion {
    /// Tells its answer from one to an older question.
    id: u64,
    /// From when on it may be repeated.
    again: u64,
    answered: bool,
}

impl ClientUiBridge {
    /// Asks for the rights on `tab_id`. The server refuses people who may not
    /// manage roles; their rights stay unknown, which is not an error.
    pub(super) fn load_moderation_rights(&mut self, tab_id: &str) {
        let Some(cm) = self.app.tab_cm_by_id(tab_id) else {
            return;
        };
        if let Some(srv) = self.server_mut(tab_id) {
            srv.moderation_rights = None;
        }
        if !cm.uses_role_authorization() {
            return;
        }
        let app = Arc::clone(&self.app);
        let tx = self.event_tx.clone();
        let repaint = Arc::clone(&self.repaint_ctx);
        let tab_id = tab_id.to_owned();
        let _ = self.spawn_task(async move {
            if let Ok(state) = app.role_state_for_tab(&tab_id, 0).await {
                let _ = tx
                    .send(BridgeEvent::AsyncOutcome(
                        BridgeAsyncOutcome::RoleStateLoaded {
                            tab_id,
                            result: Ok(state),
                        },
                    ))
                    .await;
                wake_repaint(&repaint);
            }
        });
    }

    /// Asks whether the user may delete the messages of others in a channel. The
    /// answer comes with its list of threads, for everybody who may read it.
    /// shortcut: a moderator without READ_HISTORY gets no answer and so no
    /// button, until the server names the rights per channel.
    pub(super) fn load_message_rights(&mut self, tab_id: &str, channel_id: i64) {
        let now = self.cues.now();
        if channel_id <= 0 {
            return;
        }
        // Who comes back to a channel asks again.
        self.message_rights_asked
            .retain(|(tab, channel), q| tab != tab_id || *channel == channel_id || !q.answered);
        let key = (tab_id.to_owned(), channel_id);
        let asked = self.message_rights_asked.get(&key);
        if asked.is_some_and(|q| now < q.again) {
            return;
        }
        let question = self.next_tool_id();
        self.message_rights_asked.insert(
            key,
            RightsQuestion {
                id: question,
                again: u64::MAX,
                answered: false,
            },
        );
        let (app, report) = (Arc::clone(&self.app), self.reporter());
        let tab_id = tab_id.to_owned();
        self.spawn_task(async move {
            let request = DiscussionRequest {
                action: "list".to_owned(),
                channel_id,
                ..Default::default()
            };
            let result = app.discussion_for_tab(&tab_id, request).await;
            report
                .send(ChatOutcome::MessageRights {
                    tab_id,
                    channel_id,
                    question,
                    moderator: result.map(|r| r.can_moderate),
                })
                .await;
        });
    }

    pub(super) fn outcome_message_rights(
        &mut self,
        tab_id: &str,
        channel_id: i64,
        question: u64,
        moderator: Result<bool, String>,
    ) {
        let again = self.cues.now() + RIGHTS_RETRY_MS;
        let key = (tab_id.to_owned(), channel_id);
        let asked = self.message_rights_asked.get_mut(&key);
        let Some(asked) = asked.filter(|q| q.id == question) else {
            // Roles changed: that asks again.
            return;
        };
        match moderator {
            Ok(moderator) => {
                asked.answered = true;
                if let Some(srv) = self.server_mut(tab_id) {
                    if moderator {
                        srv.moderated_channels.insert(channel_id);
                    } else {
                        srv.moderated_channels.remove(&channel_id);
                    }
                }
            }
            Err(error) => {
                tracing::debug!(tab_id, channel_id, %error, "no answer about moderating");
                asked.again = again;
            }
        }
    }

    /// Roles changed: what the server said before counts no more.
    pub(super) fn message_rights_changed(&mut self, tab_id: &str) {
        if let Some(srv) = self.server_mut(tab_id) {
            srv.moderated_channels.clear();
        }
        self.message_rights_asked.retain(|(t, _), _| t != tab_id);
        let shown = self.ui_state.active_server().filter(|s| s.tab_id == tab_id);
        if let Some(ChatScope::Channel(channel_id)) = shown.and_then(current_view_scope) {
            self.load_message_rights(tab_id, channel_id);
        }
    }

    pub(super) fn apply_moderation_rights(&mut self, tab_id: &str, state: &RoleState) {
        let rights = ModerationRights {
            kick: state
                .grantable_capabilities
                .contains(&Capability::KICK_MEMBERS),
            ban: state
                .grantable_capabilities
                .contains(&Capability::BAN_MEMBERS),
        };
        if let Some(srv) = self.server_mut(tab_id) {
            srv.moderation_rights = Some(rights);
        }
    }

    fn server_mut(&mut self, tab_id: &str) -> Option<&mut noxa_ui::ServerTabState> {
        self.ui_state
            .servers
            .iter_mut()
            .find(|s| s.tab_id == tab_id)
    }

    pub(super) fn action_kick_member_from_channel(&mut self, client_id: String) {
        let Some(member) = self
            .ui_state
            .active_server()
            .and_then(|s| s.members.iter().find(|m| m.client_id == client_id))
        else {
            return;
        };
        let (channel_id, nickname) = (member.voice_channel_id, member.nickname.clone());
        self.open_moderation(
            client_id,
            nickname,
            ModerationKind::KickFromChannel { channel_id },
        );
    }

    pub(super) fn action_kick_member_from_server(&mut self, client_id: String, nickname: String) {
        self.open_moderation(client_id, nickname, ModerationKind::KickFromServer);
    }

    pub(super) fn action_ban_member(&mut self, client_id: String, nickname: String) {
        self.open_moderation(client_id, nickname, ModerationKind::Ban);
    }

    fn open_moderation(&mut self, client_id: String, nickname: String, kind: ModerationKind) {
        let Some(srv) = self.ui_state.active_server() else {
            return;
        };
        if client_id.is_empty() {
            return;
        }
        self.ui_state.dialog = DialogState::Moderation(ModerationDialog {
            tab_id: srv.tab_id.clone(),
            client_id,
            nickname,
            kind,
            reason: String::new(),
            ban_seconds: BAN_DURATIONS[0].0,
        });
    }

    pub(super) fn action_submit_moderation(&mut self, dialog: ModerationDialog) {
        self.ui_state.dialog = DialogState::None;
        // Old servers without roles do not confirm a removal.
        let confirmed = self
            .app
            .tab_cm_by_id(&dialog.tab_id)
            .is_some_and(|cm| cm.uses_role_authorization());
        let app = Arc::clone(&self.app);
        let tx = self.event_tx.clone();
        let repaint = Arc::clone(&self.repaint_ctx);
        let _ = self.spawn_task(async move {
            let ModerationDialog {
                tab_id,
                client_id,
                nickname,
                kind,
                reason,
                ban_seconds,
            } = dialog;
            let reason = reason.trim();
            let (result, done) = match kind {
                ModerationKind::KickFromChannel { channel_id } => (
                    app.disconnect_member_for_tab(&tab_id, &client_id, channel_id, reason)
                        .await,
                    format!("Kicked {nickname} from the channel"),
                ),
                ModerationKind::KickFromServer => (
                    app.kick_client_for_tab(&tab_id, &client_id, true, false, reason, 0)
                        .await,
                    format!("Kicked {nickname} from the server"),
                ),
                ModerationKind::Ban => (
                    app.kick_client_for_tab(&tab_id, &client_id, true, true, reason, ban_seconds)
                        .await,
                    format!("Banned {nickname}"),
                ),
            };
            let result = result.map(|()| {
                if confirmed {
                    done
                } else {
                    format!("Asked the server to remove {nickname}; it does not confirm this")
                }
            });
            let _ = tx
                .send(BridgeEvent::AsyncOutcome(
                    BridgeAsyncOutcome::MutationNotice {
                        title: "Moderation".to_owned(),
                        result,
                    },
                ))
                .await;
            wake_repaint(&repaint);
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failed_question_about_rights_is_asked_again_later() {
        let host = Arc::new(crate::host::HeadlessWindowHost::default());
        let mut bridge = ClientUiBridge::new(crate::bridge::BridgeConfig::with_host(host));
        bridge.ui_state.servers = vec![noxa_ui::ServerTabState {
            tab_id: "a".to_owned(),
            moderated_channels: [5].into(),
            ..Default::default()
        }];
        let key = || ("a".to_owned(), 5);
        let ask = |bridge: &mut ClientUiBridge, id| {
            let question = RightsQuestion {
                id,
                again: u64::MAX,
                answered: false,
            };
            bridge.message_rights_asked.insert(key(), question);
        };
        ask(&mut bridge, 1);
        bridge.outcome_message_rights("a", 5, 1, Err("timeout".to_owned()));
        let again = bridge.message_rights_asked[&key()].again;
        assert!(again <= bridge.cues.now() + RIGHTS_RETRY_MS);
        let known = &bridge.ui_state.servers[0].moderated_channels;
        assert!(known.contains(&5), "an error is no answer");
        bridge.outcome_message_rights("a", 5, 1, Ok(false));
        assert!(bridge.ui_state.servers[0].moderated_channels.is_empty());

        // The answer from before a change of roles comes late.
        bridge.message_rights_changed("a");
        ask(&mut bridge, 2);
        bridge.outcome_message_rights("a", 5, 1, Ok(true));
        assert!(bridge.ui_state.servers[0].moderated_channels.is_empty());

        // A question for a tab in the background leaves this one open.
        bridge.load_message_rights("b", 5);
        bridge.load_message_rights("a", 6);
        bridge.outcome_message_rights("a", 5, 2, Ok(true));
        let known = &bridge.ui_state.servers[0].moderated_channels;
        assert!(known.contains(&5));
        bridge.load_message_rights("a", 6);
        assert!(!bridge.message_rights_asked.contains_key(&key()));
        bridge.dispatch_ui_action(noxa_ui::UiAction::CloseServerTab(0));
        let mut left = bridge.message_rights_asked.keys();
        assert!(left.all(|(tab, _)| tab == "b"), "a closed tab is forgotten");
    }
}
