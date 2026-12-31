//! Modal overlays: Settings (all 10 tabs), Admin/Roles/Moderation/Audit/Webhooks/Invites,
//! Unified Search, Quick Switcher, Updater progress/restart, Confirmation, and About.

mod about;
mod admin;
mod notifications;
mod quick_switcher;
mod safety_number;
mod screen_share;
mod search;
mod settings;
mod updater;

use egui::Id;

use crate::animations::AnimationClock;
use crate::model::{DialogState, UiAction, UiState};
use crate::theme::Theme;
use crate::widgets::confirm_dialog;
use about::render_about_modal;
use admin::render_admin_modal;
use notifications::render_notifications_modal;
use quick_switcher::render_quick_switcher_modal;
use safety_number::render_safety_number_modal;
use screen_share::{ScreenShareThumbCache, render_screen_share_picker_modal};
use search::render_unified_search_modal;
use settings::render_settings_modal;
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
    match state.dialog.clone() {
        DialogState::None => {}
        DialogState::Settings => render_settings_modal(ctx, theme, state, actions),
        DialogState::Admin => render_admin_modal(ctx, theme, state, actions),
        DialogState::UnifiedSearch => render_unified_search_modal(ctx, theme, state, actions),
        DialogState::QuickSwitcher { query } => {
            render_quick_switcher_modal(ctx, theme, state, query, actions);
        }
        DialogState::Updater => render_updater_modal(ctx, theme, state, actions, anim),
        DialogState::Notifications => render_notifications_modal(ctx, theme, state, actions),
        DialogState::ScreenSharePicker => {
            render_screen_share_picker_modal(ctx, theme, state, actions);
        }
        DialogState::SafetyNumber {
            peer_name,
            fingerprint,
            verified,
            target,
        } => render_safety_number_modal(
            ctx,
            theme,
            state,
            &peer_name,
            &fingerprint,
            verified,
            &target,
            actions,
        ),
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
        DialogState::About => render_about_modal(ctx, theme, state, actions),
    }
}
