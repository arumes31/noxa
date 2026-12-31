//! About dialog.

use egui::{Sense, vec2};

use crate::model::{DialogState, UiAction, UiState, sanitize_display_text};
use crate::theme::Theme;
use crate::widgets::{ButtonVariant, button, modal_frame, paint_noxa_logo_image};

pub(super) fn render_about_modal(
    ctx: &egui::Context,
    theme: &Theme,
    state: &mut UiState,
    actions: &mut Vec<UiAction>,
) {
    let server_ver = state
        .active_server()
        .map(|s| sanitize_display_text(&s.server_version))
        .filter(|v| !v.is_empty());
    let closed = modal_frame(
        ctx,
        theme,
        "about-modal",
        "About noXa",
        vec2(460.0, 290.0),
        |ui| {
            ui.horizontal(|ui| {
                let (logo_r, _) = ui.allocate_exact_size(vec2(42.0, 42.0), Sense::hover());
                paint_noxa_logo_image(ui, logo_r, theme.colors.accent);
                ui.add_space(10.0);
                ui.vertical(|ui| {
                    ui.label(
                        egui::RichText::new("noXa Desktop")
                            .font(theme.typography.semibold_font(theme.typography.lg))
                            .color(theme.colors.text),
                    );
                    ui.label(
                        egui::RichText::new(format!(
                            "Client version {}",
                            env!("CARGO_PKG_VERSION")
                        ))
                        .size(theme.typography.sm)
                        .color(theme.colors.text_dim),
                    );
                });
            });
            ui.add_space(8.0);
            if let Some(ref sv) = server_ver {
                ui.label(
                    egui::RichText::new(format!("Server version: {sv}"))
                        .size(theme.typography.sm)
                        .color(theme.colors.text_dim),
                );
            }
            if !state.login.identity_uid_short.is_empty() {
                ui.add_space(4.0);
                ui.label(
                    egui::RichText::new(format!(
                        "Identity: {}",
                        sanitize_display_text(&state.login.identity_uid_short)
                    ))
                    .font(theme.typography.mono_font(theme.typography.xs))
                    .color(theme.colors.text_faint),
                );
            }
            ui.add_space(14.0);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if button(ui, theme, "Close", ButtonVariant::Primary).clicked() {
                    state.dialog = DialogState::None;
                    actions.push(UiAction::CloseDialog);
                }
                if button(ui, theme, "Copy version", ButtonVariant::Secondary).clicked() {
                    let info = if let Some(ref sv) = server_ver {
                        format!("noXa {} (server {sv})", env!("CARGO_PKG_VERSION"))
                    } else {
                        format!("noXa {}", env!("CARGO_PKG_VERSION"))
                    };
                    ui.ctx().copy_text(info.clone());
                    actions.push(UiAction::CopyText(info));
                }
            });
        },
    );

    if closed {
        state.dialog = DialogState::None;
        actions.push(UiAction::CloseDialog);
    }
}
