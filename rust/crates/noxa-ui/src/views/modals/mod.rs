//! Modal overlays: Settings (all 10 tabs), Admin/Roles/Moderation/Audit/Webhooks/Invites,
//! Unified Search, Quick Switcher, Updater progress/restart, Confirmation, and About.

mod about;
mod admin;
mod blocked;
mod channel_access;
mod channel_form;
mod channel_notify;
mod client_info;
mod device_link;
mod encryption;
mod moderation;
mod notifications;
mod outbox;
mod pinned_messages;
mod poke;
mod pokes;
mod quick_switcher;
mod safety_number;
mod saved_messages;
mod screen_share;
mod search;
mod server_info;
mod settings;
mod status;
mod updater;

use egui::Id;
use zeroize::Zeroize as _;

use crate::animations::AnimationClock;
use crate::model::{
    ChannelNotifyDialog, ChatToolAction, ConfirmDialogState, DialogState, PokeDialog, StatusDialog,
    UiAction, UiState,
};
use crate::theme::Theme;
use crate::widgets::{ButtonVariant, button, confirm_dialog, modal_frame};
use about::render_about_modal;
use admin::render_admin_modal;
use blocked::render_blocked_people_modal;
use channel_access::render_channel_access_modal;
use channel_form::render_channel_form_modal;
use channel_notify::render_channel_notify_modal;
use client_info::render_client_info_modal;
pub(crate) use device_link::device_link_closed;
use device_link::render_device_link_modal;
use encryption::render_encryption_modal;
use moderation::render_moderation_modal;
use notifications::render_notifications_modal;
use outbox::render_outbox_modal;
use pinned_messages::render_pinned_messages_modal;
use poke::render_poke_modal;
pub(crate) use pokes::render_pokes;
use quick_switcher::render_quick_switcher_modal;
use safety_number::render_safety_number_modal;
use saved_messages::render_saved_messages_modal;
use screen_share::{ScreenShareThumbCache, render_screen_share_picker_modal};
use search::render_unified_search_modal;
use server_info::render_server_info_modal;
use settings::render_settings_modal;
use status::render_status_modal;
use updater::render_updater_modal;

/// Render whichever modal dialog is currently active in `state.dialog`.
pub fn render(
    ctx: &egui::Context,
    theme: &Theme,
    state: &mut UiState,
    actions: &mut Vec<UiAction>,
    anim: &AnimationClock,
) {
    if state.dialog != DialogState::ScreenSharePicker {
        ctx.data_mut(|d| {
            d.remove::<ScreenShareThumbCache>(Id::unique("screen_share_picker_thumbs"));
        });
    }
    if state.dialog == DialogState::None
        && let Some(srv) = state.active_server_mut()
    {
        crate::views::chat::render_overlays(ctx, theme, srv, actions);
    }
    if state.dialog != DialogState::ChannelForm {
        state.channel_form.password.zeroize();
    }
    match state.dialog.clone() {
        DialogState::None => {}
        DialogState::Settings => render_settings_modal(ctx, theme, state, actions),
        DialogState::Admin => render_admin_modal(ctx, theme, state, actions),
        DialogState::UnifiedSearch => render_unified_search_modal(ctx, theme, state, actions),
        DialogState::QuickSwitcher { query } => {
            render_quick_switcher_modal(ctx, theme, state, query, None, actions);
        }
        DialogState::NewDirectMessage { query, contacts } => {
            render_quick_switcher_modal(ctx, theme, state, query, Some(contacts), actions);
        }
        DialogState::Updater => render_updater_modal(ctx, theme, state, actions, anim),
        DialogState::Notifications => render_notifications_modal(ctx, theme, state, actions),
        DialogState::ScreenSharePicker => {
            render_screen_share_picker_modal(ctx, theme, state, actions);
        }
        DialogState::SafetyNumber {
            peer_name,
            fingerprint,
            verification,
            target,
        } => render_safety_number_modal(
            ctx,
            theme,
            state,
            &peer_name,
            &fingerprint,
            verification,
            &target,
            actions,
        ),
        DialogState::Confirm(mut cfg) if cfg.dont_ask_again.is_some() => {
            if let Some(confirmed) = delete_message_dialog(ctx, theme, &mut cfg) {
                state.dialog = DialogState::None;
                if confirmed && cfg.dont_ask_again == Some(true) {
                    actions.push(UiAction::ChatTool(ChatToolAction::StopAskingToDelete));
                }
                actions.push(UiAction::ConfirmDialogResult {
                    id: cfg.id,
                    confirmed,
                });
            } else {
                state.dialog = DialogState::Confirm(cfg);
            }
        }
        DialogState::Confirm(cfg) => {
            if let Some(confirmed) = confirm_dialog(
                ctx,
                theme,
                &cfg.id,
                &cfg.title,
                &cfg.body,
                &cfg.confirm_label,
                cfg.danger,
            ) {
                state.dialog = DialogState::None;
                actions.push(UiAction::ConfirmDialogResult {
                    id: cfg.id,
                    confirmed,
                });
            }
        }
        DialogState::Moderation(dialog) => {
            render_moderation_modal(ctx, theme, state, dialog, actions);
        }
        DialogState::SavedMessages { collection } => {
            render_saved_messages_modal(ctx, theme, state, collection, actions);
        }
        DialogState::Status(StatusDialog { tab_id, .. })
        | DialogState::ChannelNotify(ChannelNotifyDialog { tab_id, .. })
        | DialogState::Poke(PokeDialog { tab_id, .. })
            if state.active_server().map(|s| &s.tab_id) != Some(&tab_id) =>
        {
            // It belongs to a server the user has left.
            state.dialog = DialogState::None;
            actions.push(UiAction::CloseDialog);
        }
        DialogState::Status(dialog) => render_status_modal(ctx, theme, state, dialog, actions),
        DialogState::ChannelNotify(dialog) => {
            render_channel_notify_modal(ctx, theme, state, dialog, actions);
        }
        DialogState::Poke(dialog) => render_poke_modal(ctx, theme, state, dialog, actions),
        DialogState::PinnedMessages(dialog) => {
            render_pinned_messages_modal(ctx, theme, state, &dialog, actions);
        }
        DialogState::BlockedPeople => render_blocked_people_modal(ctx, theme, state, actions),
        DialogState::Encryption(dialog) => {
            render_encryption_modal(ctx, theme, state, &dialog, actions);
        }
        DialogState::About => render_about_modal(ctx, theme, state, actions),
        DialogState::ChannelForm => render_channel_form_modal(ctx, theme, state, actions),
        DialogState::ServerInfo => render_server_info_modal(ctx, theme, state, actions),
        DialogState::ClientInfo => render_client_info_modal(ctx, theme, state, actions),
        DialogState::DeviceLink => render_device_link_modal(ctx, theme, state, actions),
        DialogState::ChannelAccess => render_channel_access_modal(ctx, theme, state, actions),
        DialogState::Outbox => render_outbox_modal(ctx, theme, state, actions),
    }
}

/// Like [`confirm_dialog`], with the choice not to be asked again.
fn delete_message_dialog(
    ctx: &egui::Context,
    theme: &Theme,
    cfg: &mut ConfirmDialogState,
) -> Option<bool> {
    let mut result = None;
    let size = egui::vec2(440.0, 250.0);
    let closed = modal_frame(ctx, theme, &cfg.id, &cfg.title, size, |ui| {
        ui.label(
            egui::RichText::new(&cfg.body)
                .size(theme.typography.body)
                .color(theme.colors.text_dim),
        );
        ui.add_space(10.0);
        if let Some(dont_ask) = &mut cfg.dont_ask_again {
            ui.checkbox(dont_ask, "Don't ask again for my messages");
        }
        ui.add_space(16.0);
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if button(ui, theme, &cfg.confirm_label, ButtonVariant::Danger).clicked() {
                result = Some(true);
            }
            if button(ui, theme, "Cancel", ButtonVariant::Secondary).clicked() {
                result = Some(false);
            }
        });
    });
    result.or(closed.then_some(false))
}
