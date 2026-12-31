//! Pop-up with the pokes received since it was last closed (`poke-ui.js`).

use egui::{Id, ScrollArea, vec2};

use crate::model::{UiAction, UiState, sanitize_display_text};
use crate::theme::Theme;
use crate::widgets::{ButtonVariant, button, modal_frame};

/// Lists all pokes in one dialog, the newest at the bottom.
pub(crate) fn render_pokes(
    ctx: &egui::Context,
    theme: &Theme,
    state: &mut UiState,
    actions: &mut Vec<UiAction>,
) {
    let focused = Id::unique("noxa-pokes-focused");
    if !state.shows_pokes() {
        ctx.data_mut(|d| d.remove::<bool>(focused));
        return;
    }
    let height = ctx.content_rect().height();
    let mut ok = false;
    let closed = modal_frame(
        ctx,
        theme,
        "noxa-pokes",
        "You were poked",
        vec2(480.0, height),
        |ui| {
            ScrollArea::vertical()
                .max_height(height * 0.5)
                .auto_shrink([false, true])
                .stick_to_bottom(true)
                .show(ui, |ui| {
                    for (i, poke) in state.incoming_pokes.iter().enumerate() {
                        if i > 0 {
                            ui.add_space(12.0);
                            ui.separator();
                            ui.add_space(12.0);
                        }
                        let name = sanitize_display_text(&poke.nickname);
                        let name = if name.trim().is_empty() {
                            "Someone"
                        } else {
                            &name
                        };
                        ui.label(
                            egui::RichText::new(format!("{name} poked you"))
                                .size(theme.typography.body)
                                .strong()
                                .color(theme.colors.text),
                        );
                        let message = sanitize_display_text(&poke.message);
                        let message = if message.trim().is_empty() {
                            "No message included."
                        } else {
                            &message
                        };
                        ui.label(
                            egui::RichText::new(message)
                                .size(theme.typography.body)
                                .color(theme.colors.text_dim),
                        );
                    }
                });
            ui.add_space(16.0);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let resp = button(ui, theme, "OK", ButtonVariant::Primary);
                if !ctx.data(|d| d.get_temp(focused).unwrap_or(false)) {
                    resp.request_focus();
                    ctx.data_mut(|d| d.insert_temp(focused, true));
                }
                ok = resp.clicked();
            });
        },
    );
    if ok || closed {
        state.incoming_pokes.clear();
        actions.push(UiAction::DismissPokes);
    }
}
