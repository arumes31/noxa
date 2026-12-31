//! Kick and ban with a reason, and the user's rights to do so.

use std::sync::Arc;

use noxa_authorization::Capability;
use noxa_netproto::{DiscussionRequest, RoleState};
use noxa_ui::{BAN_DURATIONS, DialogState, ModerationDialog, ModerationKind, ModerationRights};

use super::ClientUiBridge;
use super::chat_tools::ChatOutcome;
use super::events::{BridgeAsyncOutcome, BridgeEvent, wake_repaint};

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
    pub(super) fn load_message_rights(&mut self, tab_id: &str, channel_id: i64) {
        let asked = (tab_id.to_owned(), channel_id);
        if channel_id <= 0 || self.message_rights_asked.as_ref() == Some(&asked) {
            return;
        }
        self.message_rights_asked = Some(asked);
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
                    moderator: result.is_ok_and(|r| r.can_moderate),
                })
                .await;
        });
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
