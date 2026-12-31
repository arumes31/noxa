//! `noxa://host/invite/<channel>#<token>`: connect to the server, then join the channel.

use std::fmt;
use std::sync::Arc;

use noxa_netproto::{ChannelInviteRequest, valid_invite_token};
use noxa_ui::{ChannelKind, ConfirmDialogState, DialogState, ToastTone, sanitize_display_text};
use zeroize::Zeroizing;

use super::events::{BridgeAsyncOutcome, BridgeEvent, wake_repaint};
use super::{ClientUiBridge, PendingConfirmAction};
use crate::cli::ProtocolUrl;

/// A valid invite. The token is a secret and must not reach logs, messages or `UiState`.
#[derive(Clone)]
pub(super) struct Invite {
    pub(super) addr: String,
    channel_id: i64,
    token: Zeroizing<String>,
}

impl fmt::Debug for Invite {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Invite")
            .field("addr", &self.addr)
            .field("channel_id", &self.channel_id)
            .finish_non_exhaustive()
    }
}

impl Invite {
    pub(super) fn from_link(link: &ProtocolUrl) -> Option<Self> {
        let id = link.path.strip_prefix("/invite/")?;
        if !id.bytes().all(|b| b.is_ascii_digit()) || id.starts_with('0') || link.raw.contains('?')
        {
            return None;
        }
        let token = link.fragment.clone().map(Zeroizing::new)?;
        Some(Self {
            addr: link.server_addr.clone(),
            channel_id: id.parse().ok()?,
            token: valid_invite_token(&token).then_some(token)?,
        })
    }
}

/// Invite waiting for its connection, then for its server's answer.
pub(super) struct PendingInvite {
    invite: Invite,
    tab_id: Option<String>,
    /// Valid, but the server has not sent its channels yet.
    needs_channels: bool,
}

impl ClientUiBridge {
    /// Handles a link from the operating system. Returns whether it was an invite;
    /// nothing is joined before the user confirms.
    pub fn open_protocol_link(&mut self, link: &ProtocolUrl) -> bool {
        let Some(invite) = Invite::from_link(link) else {
            return false;
        };
        let id = "open-invite".to_owned();
        self.ui_state.dialog = DialogState::Confirm(ConfirmDialogState {
            id: id.clone(),
            title: "Open invite link?".to_owned(),
            body: format!(
                "Connect to {} and join channel #{}?",
                sanitize_display_text(&invite.addr),
                invite.channel_id
            ),
            confirm_label: "Connect and join".to_owned(),
            danger: false,
            dont_ask_again: None,
        });
        self.pending_confirm = Some((id, PendingConfirmAction::OpenInvite(invite)));
        true
    }

    pub(super) fn open_confirmed_invite(&mut self, invite: Invite) {
        if self.ui_state.login.connecting {
            self.push_toast(
                "Invite link",
                "A login is still running. Open the link again when it is done.",
                ToastTone::Warn,
            );
            return;
        }
        // Clears typed passwords, so none meant for another server is sent to this one.
        self.action_open_add_server();
        let login = &mut self.ui_state.login;
        login.addr = invite.addr.clone();
        login.guest_mode = false;
        let nickname = login.nickname.trim().to_owned();
        let display_name = login.display_name.trim().to_owned();
        let addr = invite.addr.clone();
        self.sync_saved_password_hint(&addr, &nickname, false);
        self.expect_invite(invite);
        if nickname.is_empty() {
            self.ui_state.login.error =
                Some("Enter a nickname and connect to join with the invite.".to_owned());
            return;
        }
        let remember = self.ui_state.login.has_saved_password;
        self.action_connect_submit(
            addr,
            nickname,
            display_name,
            String::new(),
            String::new(),
            remember,
            false,
        );
    }

    pub(super) fn expect_invite(&mut self, invite: Invite) {
        self.pending_invite = Some(PendingInvite {
            invite,
            tab_id: None,
            needs_channels: false,
        });
    }

    /// A login for `addr` succeeded on `tab_id`.
    pub(super) fn invite_connected(&mut self, addr: &str, tab_id: &str) {
        match self.pending_invite.as_mut() {
            Some(pending) if pending.tab_id.is_none() && pending.invite.addr == addr => {
                pending.tab_id = Some(tab_id.to_owned());
                self.resolve_invite(tab_id);
            }
            // The user went to another server instead.
            Some(pending) if pending.tab_id.is_none() => self.pending_invite = None,
            _ => {}
        }
    }

    /// Asks the server for the invite of `tab_id`, once connected and again after the rules.
    pub(super) fn resolve_invite(&mut self, tab_id: &str) {
        let Some(pending) = self
            .pending_invite
            .as_ref()
            .filter(|p| p.tab_id.as_deref() == Some(tab_id))
        else {
            return;
        };
        let channel_id = pending.invite.channel_id;
        let request = ChannelInviteRequest {
            action: "resolve".to_owned(),
            channel_id,
            token: (*pending.invite.token).clone(),
            ..Default::default()
        };
        let tab_id = tab_id.to_owned();
        let app = Arc::clone(&self.app);
        let tx = self.event_tx.clone();
        let repaint = Arc::clone(&self.repaint_ctx);
        let _ = self.spawn_task(async move {
            let result = app
                .channel_invite_for_tab(&tab_id, request)
                .await
                .map(|answer| answer.active && answer.channel_id == channel_id);
            let _ = tx
                .send(BridgeEvent::AsyncOutcome(
                    BridgeAsyncOutcome::InviteResolved { tab_id, result },
                ))
                .await;
            wake_repaint(&repaint);
        });
    }

    /// The channels of `tab_id` arrived.
    pub(super) fn invite_channels_known(&mut self, tab_id: &str) {
        if let Some(pending) = &mut self.pending_invite
            && pending.tab_id.as_deref() == Some(tab_id)
            && std::mem::take(&mut pending.needs_channels)
        {
            self.outcome_invite_resolved(tab_id, Ok(true));
        }
    }

    pub(super) fn outcome_invite_resolved(&mut self, tab_id: &str, result: Result<bool, String>) {
        let Some(mut pending) = self
            .pending_invite
            .take_if(|p| p.tab_id.as_deref() == Some(tab_id))
        else {
            return;
        };
        let shown = self.ui_state.active_server().filter(|s| s.tab_id == tab_id);
        let channel_id = pending.invite.channel_id;
        match result {
            Ok(true) if shown.is_some_and(|s| s.channels.is_empty()) => {
                pending.needs_channels = true;
                self.pending_invite = Some(pending);
            }
            Ok(true) if shown.is_some() => {
                let is_text = shown.is_some_and(|s| {
                    s.channels
                        .iter()
                        .any(|c| c.id == channel_id && c.kind == ChannelKind::Text)
                });
                if is_text {
                    self.action_select_channel(channel_id);
                } else {
                    self.action_join_voice_channel(channel_id, false);
                }
            }
            // The user moved to another server while it was checked.
            Ok(true) => {}
            // The server answers nothing before its rules are accepted.
            Err(_)
                if self.ui_state.login.rules_prompt.is_some()
                    && self.rules_prompt_tab_id.as_deref() == Some(tab_id) =>
            {
                self.pending_invite = Some(pending);
            }
            Ok(false) => self.push_toast(
                "Invite link",
                "This invite is no longer valid.",
                ToastTone::Warn,
            ),
            Err(error) => self.push_toast(
                "Invite link",
                &format!("Could not join with this invite: {error}"),
                ToastTone::Warn,
            ),
        }
    }
}
