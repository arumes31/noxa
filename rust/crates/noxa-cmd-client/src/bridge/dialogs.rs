//! Dialog closing and confirmation results shared by all areas.

use std::sync::Arc;

use noxa_authorization::ChannelChangeKind;
use noxa_netproto::RoleChannelChange;
use noxa_ui::DialogState;

use super::events::{BridgeAsyncOutcome, BridgeEvent, wake_repaint};
use super::{ClientUiBridge, PendingConfirmAction};

impl ClientUiBridge {
    pub(super) fn action_close_dialog(&mut self) {
        if self.ui_state.dialog == DialogState::Settings {
            self.ui_state.settings_draft.cancel_edit();
        } else if self.ui_state.dialog == DialogState::Notifications {
            for n in &mut self.ui_state.notifications {
                n.unread = false;
            }
        } else if self.ui_state.dialog == DialogState::ScreenSharePicker {
            self.ui_state.screen_share_picker.sources.clear();
            self.ui_state.screen_share_picker.scan_gen =
                self.ui_state.screen_share_picker.scan_gen.wrapping_add(1);
        }
        // `noxa-ui` may clear `dialog` before emitting `CloseDialog` (Escape/backdrop),
        // so always disarm any pending auto-install countdown here.
        self.ui_state.updater.auto_install_secs = None;
        self.auto_install_download_active = false;
        self.ui_state.dialog = DialogState::None;
    }

    pub(super) fn action_confirm_dialog_result(&mut self, id: String, confirmed: bool) {
        self.ui_state.dialog = DialogState::None;
        let pending = self.pending_confirm.take();
        if confirmed
            && let Some((pid, action)) = pending
            && pid == id
            && self.app.connected()
        {
            match action {
                PendingConfirmAction::KickFromServer {
                    tab_id,
                    client_id,
                    nickname,
                } => {
                    let app = Arc::clone(&self.app);
                    let tx = self.event_tx.clone();
                    let repaint = Arc::clone(&self.repaint_ctx);
                    let _ = self.spawn_task(async move {
                        let result = app
                            .kick_client_for_tab(&tab_id, &client_id, true, false, "", 0)
                            .await
                            .map(|_| format!("Kicked {nickname} from server"));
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
                PendingConfirmAction::DeleteChannel {
                    tab_id,
                    channel_id,
                    channel_name,
                } => {
                    let cached_revision = self.role_policy_revision.get(&tab_id).copied();
                    let app = Arc::clone(&self.app);
                    let tx = self.event_tx.clone();
                    let repaint = Arc::clone(&self.repaint_ctx);
                    let _ = self.spawn_task(async move {
                        let expected_revision = match cached_revision {
                            Some(rev) if rev > 0 => Ok(rev),
                            _ => app
                                .role_state_for_tab(&tab_id, 0)
                                .await
                                .map(|state| state.policy.revision),
                        };
                        let (new_revision, result) = match expected_revision {
                            Ok(rev) => {
                                let change = RoleChannelChange {
                                    kind: ChannelChangeKind::DELETE,
                                    expected_revision: rev,
                                    channel_id,
                                    ..Default::default()
                                };
                                match app.change_role_channel_for_tab(&tab_id, &change).await {
                                    Ok(res) => (
                                        Some(res.revision),
                                        Ok(format!("Deleted channel \"{channel_name}\"")),
                                    ),
                                    Err(err) => (None, Err(err)),
                                }
                            }
                            Err(err) => (None, Err(err)),
                        };
                        let _ = tx
                            .send(BridgeEvent::AsyncOutcome(
                                BridgeAsyncOutcome::ChannelDeleted {
                                    tab_id,
                                    new_revision,
                                    result,
                                },
                            ))
                            .await;
                        wake_repaint(&repaint);
                    });
                }
                PendingConfirmAction::DeleteMessage { tab_id, msg_id } => {
                    let app = Arc::clone(&self.app);
                    let tx = self.event_tx.clone();
                    let repaint = Arc::clone(&self.repaint_ctx);
                    let _ = self.spawn_task(async move {
                        let result = app
                            .chat_delete_message_for_tab(&tab_id, msg_id)
                            .await
                            .map(|_| "Message deleted".to_owned());
                        let _ = tx
                            .send(BridgeEvent::AsyncOutcome(
                                BridgeAsyncOutcome::MutationNotice {
                                    title: "Delete message".to_owned(),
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
}
