//! Channel dialog: create, edit, and the password question before joining.

use std::sync::Arc;

use noxa_authorization::ChannelChangeKind;
use noxa_netproto::{RoleChannelChange, RoleChannelQuery, RoleChannelResult, RoleChannelState};
use noxa_ui::{ChannelFormKind, ChannelFormState, DialogState, PasswordChange, ToastTone};
use zeroize::{Zeroize as _, Zeroizing};

use super::ClientUiBridge;
use super::events::{BridgeAsyncOutcome, BridgeEvent, wake_repaint};

/// Parts of the channel dialog that the view does not need.
#[derive(Default)]
pub(super) struct ChannelFormContext {
    /// Grows with every opened dialog, so a late answer cannot change a newer one.
    seq: u64,
    /// Settings the dialog started from; what it does not show is sent back unchanged.
    base: Option<Box<RoleChannelState>>,
    /// The typed password on its way to the next join of this tab and channel.
    join_password: Option<(String, i64, Zeroizing<String>)>,
}

impl ClientUiBridge {
    fn show_channel_form(&mut self, form: ChannelFormState) -> u64 {
        self.ui_state.channel_form.password.zeroize();
        self.channel_form.seq += 1;
        self.channel_form.base = None;
        self.ui_state.channel_form = form;
        self.ui_state.dialog = DialogState::ChannelForm;
        self.channel_form.seq
    }

    fn channel_form_is_open(&self, seq: u64) -> bool {
        self.channel_form.seq == seq && self.ui_state.dialog == DialogState::ChannelForm
    }

    pub(super) fn action_open_channel_editor(&mut self, kind: ChannelFormKind, channel_id: i64) {
        let Some(tab_id) = self
            .ui_state
            .active_server()
            .filter(|s| s.connected)
            .map(|s| s.tab_id.clone())
        else {
            self.push_toast("Channels", "Not connected to a server.", ToastTone::Error);
            return;
        };
        let seq = self.show_channel_form(ChannelFormState {
            kind,
            tab_id: tab_id.clone(),
            channel_id,
            ..Default::default()
        });
        let query = RoleChannelQuery {
            kind: change_kind(kind),
            channel_id,
        };
        let app = Arc::clone(&self.app);
        let tx = self.event_tx.clone();
        let repaint = Arc::clone(&self.repaint_ctx);
        let _ = self.spawn_task(async move {
            let result = app
                .role_channel_state_for_tab(&tab_id, &query)
                .await
                .map(Box::new);
            let _ = tx
                .send(BridgeEvent::AsyncOutcome(
                    BridgeAsyncOutcome::ChannelFormLoaded { seq, result },
                ))
                .await;
            wake_repaint(&repaint);
        });
    }

    pub(super) fn outcome_channel_form_loaded(
        &mut self,
        seq: u64,
        result: Result<Box<RoleChannelState>, String>,
    ) {
        if !self.channel_form_is_open(seq) {
            return;
        }
        let form = &mut self.ui_state.channel_form;
        match result {
            Ok(state) => {
                if form.kind == ChannelFormKind::Edit {
                    form.name = state.settings.name.clone();
                    form.topic = state.settings.topic.clone();
                    form.description = state.settings.description.clone();
                    form.text_only = self.ui_state.servers.iter().any(|s| {
                        s.tab_id == form.tab_id
                            && s.channels.iter().any(|c| {
                                c.id == form.channel_id && c.kind == noxa_ui::ChannelKind::Text
                            })
                    });
                } else {
                    form.temporary = !state.can_create_permanent;
                    form.can_be_text = state.supports_text_channels && state.can_create_permanent;
                }
                form.loaded = true;
                self.channel_form.base = Some(state);
            }
            Err(error) => form.error = Some(error),
        }
    }

    pub(super) fn action_submit_channel_form(&mut self) {
        if self.ui_state.dialog != DialogState::ChannelForm
            || !self.ui_state.channel_form.can_submit()
        {
            return;
        }
        let form = &mut self.ui_state.channel_form;
        form.error = None;
        // The form keeps it: a second try after a refusal must not lose the protection.
        let password = Zeroizing::new(form.password.clone());
        let tab_id = form.tab_id.clone();
        let channel_id = form.channel_id;
        let kind = form.kind;
        if kind == ChannelFormKind::JoinPassword {
            if self
                .ui_state
                .active_server()
                .is_none_or(|s| s.tab_id != tab_id)
            {
                self.ui_state.channel_form.error =
                    Some("This channel is on another server than the one shown now.".to_owned());
                return;
            }
            self.ui_state.channel_form.password.zeroize();
            self.ui_state.dialog = DialogState::None;
            self.channel_form.join_password = Some((tab_id, channel_id, password));
            self.action_join_voice_channel(channel_id, false);
            return;
        }
        let Some(base) = self.channel_form.base.as_deref() else {
            return;
        };
        let mut settings = base.settings.clone();
        settings.name = form.name.trim().to_owned();
        settings.topic = form.topic.trim().to_owned();
        settings.description = form.description.trim().to_owned();
        let name = settings.name.clone();
        let mut change = RoleChannelChange {
            kind: change_kind(kind),
            expected_revision: base.revision,
            settings: Some(settings),
            ..Default::default()
        };
        if kind == ChannelFormKind::Create {
            change.parent_id = channel_id;
            change.channel_type = if form.temporary { 0 } else { 2 };
            change.text_only = form.text_only;
            if !form.text_only {
                change.password = (*password).clone();
            }
        } else {
            change.channel_id = channel_id;
            if !form.text_only && form.password_change != PasswordChange::Keep {
                change.set_password = true;
                if form.password_change == PasswordChange::Set {
                    change.password = (*password).clone();
                }
            }
        }
        form.busy = true;
        let seq = self.channel_form.seq;
        let app = Arc::clone(&self.app);
        let tx = self.event_tx.clone();
        let repaint = Arc::clone(&self.repaint_ctx);
        if !self.spawn_task(async move {
            let result = app.change_role_channel_for_tab(&tab_id, &change).await;
            change.password.zeroize();
            let _ = tx
                .send(BridgeEvent::AsyncOutcome(
                    BridgeAsyncOutcome::ChannelFormSaved {
                        seq,
                        tab_id,
                        name,
                        created: kind == ChannelFormKind::Create,
                        result,
                    },
                ))
                .await;
            wake_repaint(&repaint);
        }) {
            self.ui_state.channel_form.busy = false;
        }
    }

    pub(super) fn outcome_channel_form_saved(
        &mut self,
        seq: u64,
        tab_id: String,
        name: &str,
        created: bool,
        result: Result<RoleChannelResult, String>,
    ) {
        let open = self.channel_form_is_open(seq);
        match result {
            Ok(saved) => {
                if saved.revision > 0 {
                    self.role_policy_revision.insert(tab_id, saved.revision);
                }
                if open {
                    self.ui_state.channel_form.password.zeroize();
                    self.ui_state.dialog = DialogState::None;
                }
                let verb = if created { "Created" } else { "Saved" };
                self.push_toast(
                    "Channels",
                    &format!("{verb} channel \"{name}\""),
                    ToastTone::Success,
                );
            }
            Err(error) if open => {
                self.ui_state.channel_form.busy = false;
                self.ui_state.channel_form.error = Some(error);
            }
            Err(error) => self.push_toast("Channels", &error, ToastTone::Error),
        }
    }

    /// The password to join `channel_id` with, or `None` after asking the user for it.
    pub(super) fn password_for_join(
        &mut self,
        tab_id: &str,
        channel_id: i64,
    ) -> Option<Zeroizing<String>> {
        if let Some((tab, channel, password)) = self.channel_form.join_password.take()
            && tab == tab_id
            && channel == channel_id
        {
            return Some(password);
        }
        let connected = self
            .app
            .tab_cm_by_id(tab_id)
            .is_some_and(|cm| cm.connected());
        let srv = self
            .ui_state
            .servers
            .iter_mut()
            .find(|s| s.tab_id == tab_id)?;
        let ask = connected
            && srv
                .channels
                .iter()
                .any(|c| c.id == channel_id && c.password_protected && !c.is_current_voice);
        if !ask {
            return Some(Zeroizing::default());
        }
        // The sidebar already marks the clicked channel as joined.
        srv.voice_channel_id = srv
            .channels
            .iter()
            .find(|c| c.is_current_voice)
            .map_or(0, |c| c.id);
        self.ask_join_password(tab_id, channel_id, None);
        None
    }

    fn ask_join_password(&mut self, tab_id: &str, channel_id: i64, error: Option<String>) {
        let channel_name = self
            .ui_state
            .servers
            .iter()
            .filter(|s| s.tab_id == tab_id)
            .flat_map(|s| &s.channels)
            .find(|c| c.id == channel_id)
            .map_or_else(|| format!("Channel #{channel_id}"), |c| c.name.clone());
        self.show_channel_form(ChannelFormState {
            kind: ChannelFormKind::JoinPassword,
            tab_id: tab_id.to_owned(),
            channel_id,
            channel_name,
            error,
            ..Default::default()
        });
    }

    /// Asks again when the server refused a join because of the password.
    pub(super) fn ask_join_password_again(
        &mut self,
        tab_id: &str,
        channel_id: i64,
        error: &str,
    ) -> bool {
        let about_password = error.contains("channel password");
        let shown = self
            .ui_state
            .active_server()
            .is_some_and(|s| s.tab_id == tab_id);
        if !about_password || !shown || self.ui_state.dialog != DialogState::None {
            return false;
        }
        self.ask_join_password(tab_id, channel_id, Some(error.to_owned()));
        true
    }
}

fn change_kind(kind: ChannelFormKind) -> ChannelChangeKind {
    if kind == ChannelFormKind::Create {
        ChannelChangeKind::CREATE
    } else {
        ChannelChangeKind::EDIT
    }
}
