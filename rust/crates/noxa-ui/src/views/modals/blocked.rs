//! List of blocked people with removal.

use egui::{ScrollArea, vec2};

use crate::model::{DialogState, UiAction, UiState, sanitize_display_text};
use crate::theme::Theme;
use crate::widgets::{ButtonVariant, button, modal_frame};

pub(super) fn render_blocked_people_modal(
    ctx: &egui::Context,
    theme: &Theme,
    state: &mut UiState,
    actions: &mut Vec<UiAction>,
) {
    let closed = modal_frame(
        ctx,
        theme,
        "blocked-people-modal",
        "Blocked people",
        vec2(480.0, 420.0),
        |ui| {
            if state.blocked_people.is_empty() {
                ui.label(
                    egui::RichText::new("You have not blocked anybody.")
                        .size(theme.typography.sm)
                        .color(theme.colors.text_dim),
                );
                return;
            }
            ScrollArea::vertical()
                .id_salt("blocked-people-scroll")
                .show(ui, |ui| {
                    for person in &state.blocked_people {
                        ui.push_id(&person.unique_id, |ui| {
                            ui.horizontal(|ui| {
                                if button(ui, theme, "Unblock", ButtonVariant::Secondary).clicked()
                                {
                                    actions.push(UiAction::SetUserBlocked {
                                        unique_id: person.unique_id.clone(),
                                        blocked: false,
                                    });
                                }
                                ui.vertical(|ui| {
                                    ui.label(
                                        egui::RichText::new(sanitize_display_text(&person.name))
                                            .font(
                                                theme.typography.semibold_font(theme.typography.sm),
                                            )
                                            .color(theme.colors.text),
                                    );
                                    ui.add(
                                        egui::Label::new(
                                            egui::RichText::new(sanitize_display_text(
                                                &person.unique_id,
                                            ))
                                            .font(theme.typography.mono_font(theme.typography.xs))
                                            .color(theme.colors.text_faint),
                                        )
                                        .truncate(),
                                    );
                                });
                            });
                            ui.add_space(6.0);
                        });
                    }
                });
        },
    );
    if closed {
        if std::mem::take(&mut state.blocked_people_return_to_settings) {
            state.dialog = DialogState::Settings;
        } else {
            state.dialog = DialogState::None;
            actions.push(UiAction::CloseDialog);
        }
    }
}
