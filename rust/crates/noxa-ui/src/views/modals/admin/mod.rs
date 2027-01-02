//! Server administration dialog: tab bar and status line. One file per tab.

mod audit_log;
mod invites;
mod moderation;
mod role_tools;
mod roles;
mod webhooks;

use egui::vec2;

use crate::model::{AdminTab, DialogState, UiAction, UiState, sanitize_display_text};
use crate::theme::Theme;
use crate::widgets::{ButtonVariant, button, modal_frame};

pub(super) fn render_admin_modal(
    ctx: &egui::Context,
    theme: &Theme,
    state: &mut UiState,
    actions: &mut Vec<UiAction>,
) {
    let c = &theme.colors;
    let active_ch_id = state
        .active_server()
        .map(|s| s.active_channel_id)
        .filter(|&id| id > 0)
        .unwrap_or(0);
    let active_ch_name = state
        .active_server()
        .and_then(|s| s.active_channel())
        .map(|ch| sanitize_display_text(&ch.name))
        .unwrap_or_else(|| "Current channel".to_owned());

    let closed = modal_frame(
        ctx,
        theme,
        "admin-modal",
        "Server Administration",
        vec2(920.0, 640.0),
        |ui| {
            ui.horizontal(|ui| {
                for &tab in AdminTab::ALL {
                    let active = state.admin_panel.active_tab == tab;
                    if button(
                        ui,
                        theme,
                        tab.label(),
                        if active {
                            ButtonVariant::Primary
                        } else {
                            ButtonVariant::Ghost
                        },
                    )
                    .clicked()
                    {
                        state.admin_panel.active_tab = tab;
                        if tab == AdminTab::ChannelInvites
                            && active_ch_id > 0
                            && state.admin_panel.invite_channel_id != active_ch_id
                        {
                            state.admin_panel.invite_channel_id = active_ch_id;
                            state.admin_panel.invite_url.clear();
                            state.admin_panel.invite_active = false;
                        }
                        actions.push(UiAction::LoadAdminTab(tab));
                    }
                }
            });
            ui.separator();

            let status_reserve = if state.admin_panel.status_message.is_some() {
                28.0
            } else {
                8.0
            };
            let body_h = (ui.available_height() - status_reserve).clamp(120.0, 480.0);

            match state.admin_panel.active_tab {
                AdminTab::Roles => roles::render(ui, theme, state, actions, body_h),
                AdminTab::Moderation => moderation::render(ui, theme, state, actions, body_h),
                AdminTab::AuditLog => audit_log::render(ui, theme, state, actions, body_h),
                AdminTab::Webhooks => webhooks::render(ui, theme, state, actions, body_h),
                AdminTab::ChannelInvites => {
                    invites::render(ui, theme, state, actions, active_ch_id, active_ch_name)
                }
            }

            if let Some(status) = &state.admin_panel.status_message {
                ui.add_space(6.0);
                ui.label(
                    egui::RichText::new(sanitize_display_text(status))
                        .size(theme.typography.sm)
                        .color(c.accent),
                );
            }
        },
    );

    if closed {
        state.dialog = DialogState::None;
        actions.push(UiAction::CloseDialog);
    }
}
