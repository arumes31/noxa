//! Dialog closing and confirmation results shared by all areas.

use std::sync::Arc;

use noxa_authorization::ChannelChangeKind;
use noxa_client::security::srv::canonical_server_destination;
use noxa_netproto::RoleChannelChange;
use noxa_ui::{ConfirmDialogState, DialogState, ToastTone, sanitize_display_text};

use super::chat_tools::ChatOutcome;
use super::events::{BridgeAsyncOutcome, BridgeEvent, wake_repaint};
use super::helpers::shorten_uid;
use super::voice_session::Command as VoiceCommand;
use super::{ClientUiBridge, PendingConfirmAction};

impl ClientUiBridge {
    /// Shows the oldest contact whose key changed. It stays blocked until the
    /// user trusts the new key here (`openContactKeyChangeDialog`).
    pub(super) fn show_contact_key_change(&mut self) {
        if self.ui_state.dialog != DialogState::None {
            return;
        }
        let Some(change) = self
            .e2ee_hooks
            .as_ref()
            .and_then(|hooks| hooks.trust_store().confirmations().first())
        else {
            return;
        };
        // The same ID can be somebody else on another server.
        let name = self
            .ui_state
            .servers
            .iter()
            .filter(|s| canonical_server_destination(&s.addr).is_ok_and(|a| a == change.server))
            .flat_map(|s| &s.members)
            .find(|m| m.unique_id == change.contact)
            .map_or_else(
                || shorten_uid(&change.contact),
                |m| sanitize_display_text(&m.nickname),
            );
        let id = format!("contact-key-{}", change.request_id);
        self.ui_state.dialog = DialogState::Confirm(ConfirmDialogState {
            id: id.clone(),
            title: format!("Security key of {name} changed"),
            body: format!(
                "The key that {name} uses to sign encrypted messages on {} is not the one you \
                 trusted before. Until you decide, messages and calls with this contact stay \
                 blocked.\n\nUsually this is harmless: {name} reinstalled noXa or reset their \
                 keys. It can also mean that someone sits between you and {name} and is trying \
                 to read or change your conversation.\n\nCompare the new safety number with \
                 {name} in person, by phone or on a video call. {name} finds it behind the \
                 shield button of the private chat with you. Trust it only when you both see \
                 the same. {name} needs the newest version of noXa for it.\n\nPrevious safety \
                 number: {}\nNew safety number: {}",
                change.server, change.old_number, change.new_number,
            ),
            confirm_label: "I compared it, trust the new key".to_owned(),
            danger: true,
            ..Default::default()
        });
        self.pending_confirm = Some((
            id,
            PendingConfirmAction::TrustContactKey {
                request_id: change.request_id,
            },
        ));
    }

    fn answer_contact_key_change(&mut self, request_id: &str, trust: bool) {
        let answered = self.e2ee_hooks.as_ref().is_some_and(|hooks| {
            hooks
                .trust_store()
                .confirmations()
                .answer(request_id, trust)
        });
        if trust && !answered {
            self.push_toast(
                "Contact key",
                "This key change is no longer waiting for a decision. Message or call the \
                 contact again to retry.",
                ToastTone::Warn,
            );
        }
    }

    pub(super) fn action_close_dialog(&mut self) {
        if let Some((_, PendingConfirmAction::TrustContactKey { request_id })) = self
            .pending_confirm
            .take_if(|(_, a)| matches!(a, PendingConfirmAction::TrustContactKey { .. }))
        {
            self.answer_contact_key_change(&request_id, false);
        }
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
            self.forget_share_sources();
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
        if let Some((pid, PendingConfirmAction::TrustContactKey { request_id })) = &pending {
            self.answer_contact_key_change(request_id, confirmed && *pid == id);
            return;
        }
        if let Some((pid, PendingConfirmAction::StopVideo { slot })) = &pending {
            if confirmed && *pid == id {
                self.share_video(*slot, None);
            }
            return;
        }
        if confirmed
            && let Some((pid, action)) = pending
            && pid == id
        {
            match action {
                // The other requests answer for their own server.
                PendingConfirmAction::StartCall { .. }
                | PendingConfirmAction::AcceptCall { .. }
                    if !self.app.connected() =>
                {
                    self.push_answer_toast("Private call", "Not connected.", ToastTone::Error);
                }
                // Handled above: they need no connection.
                PendingConfirmAction::OpenInvite(_) | PendingConfirmAction::StopVideo { .. } => {}
                PendingConfirmAction::StartCall {
                    camera,
                    target,
                    conversation,
                } => self.voice.send(VoiceCommand::StartCall {
                    camera,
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
                PendingConfirmAction::TrustContactKey { .. } => {}
                PendingConfirmAction::SecureRecovery { tab_id, cancel } => {
                    self.run_secure_recovery(tab_id, cancel);
                }
                PendingConfirmAction::RemoveUndelivered { tab_id, id, edit } => {
                    self.ui_state.dialog = DialogState::Outbox;
                    self.cancel_outbox(tab_id, id, edit, true);
                }
                PendingConfirmAction::SendWithDetails { upload } => {
                    self.send_with_details(&upload);
                }
                PendingConfirmAction::DeleteDirectMessage { tab_id, msg_id } => {
                    self.change_direct_message(tab_id, msg_id, None);
                }
                PendingConfirmAction::DeleteDmHistory { owner, peer, name } => {
                    self.clear_dm_history(owner, peer, name);
                }
            }
        }
    }
}
