//! Dialog closing and confirmation results shared by all areas.

use std::sync::Arc;

use noxa_authorization::ChannelChangeKind;
use noxa_netproto::RoleChannelChange;
use noxa_ui::DialogState;

use super::chat_tools::ChatOutcome;
use super::events::{BridgeAsyncOutcome, BridgeEvent, wake_repaint};
use super::voice_session::Command as VoiceCommand;
use super::{ClientUiBridge, PendingConfirmAction};

impl ClientUiBridge {
    pub(super) fn action_close_dialog(&mut self) {
        if self.ui_state.dialog == DialogState::BlockedPeople
            && std::mem::take(&mut self.ui_state.blocked_people_return_to_settings)
        {
            self.ui_state.dialog = DialogState::Settings;
            return;
        }
        self.ui_state.blocked_people_return_to_settings = false;
        if self.ui_state.dialog == DialogState::Settings {
            if self.ui_state.settings_draft.hotkeys_suspended {
                self.action_set_hotkey_recording(false);
            }
            self.recorded_ptt_guard_spec = None;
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
        self.cancel_update_countdown();
        self.ui_state.dialog = DialogState::None;
        self.forget_new_webhook();
    }

    pub(super) fn action_confirm_dialog_result(&mut self, id: String, confirmed: bool) {
        self.ui_state.dialog = DialogState::None;
        let mut pending = self.pending_confirm.take();
        if let Some((_, PendingConfirmAction::OpenInvite(invite))) = pending
            .take_if(|(pid, p)| *pid == id && matches!(p, PendingConfirmAction::OpenInvite(_)))
        {
            if confirmed {
                self.open_confirmed_invite(invite);
            }
            return;
        }
        if confirmed
            && let Some((pid, action)) = pending
            && pid == id
            && self.app.connected()
        {
            match action {
                // Handled above: it needs no connection.
                PendingConfirmAction::OpenInvite(_) => {}
                PendingConfirmAction::StartCall {
                    target,
                    conversation,
                } => self.voice.send(VoiceCommand::StartCall {
                    target,
                    conversation,
                }),
                PendingConfirmAction::AcceptCall { call_id } => {
                    self.voice.send(VoiceCommand::AcceptCall(call_id));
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
                    let (app, report) = (Arc::clone(&self.app), self.reporter());
                    self.spawn_task(async move {
                        let result = app
                            .chat_delete_message_for_tab(&tab_id, msg_id)
                            .await
                            .map(|_| ());
                        report
                            .send(ChatOutcome::Changed {
                                tab_id,
                                edit: None,
                                title: "Delete message",
                                result,
                            })
                            .await;
                    });
                }
                PendingConfirmAction::SecureRecovery { tab_id, cancel } => {
                    self.run_secure_recovery(tab_id, cancel);
                }
                PendingConfirmAction::SendWithDetails { upload } => {
                    self.send_with_details(&upload);
                }
                PendingConfirmAction::DeleteDirectMessage { tab_id, msg_id } => {
                    self.change_direct_message(tab_id, msg_id, None);
                }
            }
        }
    }
}
