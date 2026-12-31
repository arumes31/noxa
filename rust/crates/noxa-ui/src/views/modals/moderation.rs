//! Kick and ban dialog: reason, ban length, confirmation.

use egui::vec2;

use crate::model::{
    BAN_DURATIONS, DialogState, MAX_MODERATION_REASON_BYTES, ModerationDialog, ModerationKind,
    UiAction, UiState, sanitize_display_text,
};
use crate::theme::Theme;
use crate::widgets::{ButtonVariant, button, button_enabled, dropdown, modal_frame, text_input};

pub(super) fn render_moderation_modal(
    ctx: &egui::Context,
    theme: &Theme,
    state: &mut UiState,
    mut dialog: ModerationDialog,
    actions: &mut Vec<UiAction>,
) {
    let (title, confirm) = match dialog.kind {
        ModerationKind::KickFromChannel { .. } => ("Kick from channel", "Kick"),
        ModerationKind::KickFromServer => ("Kick from server", "Kick"),
        ModerationKind::Ban => ("Ban from server", "Ban"),
    };
    let mut submit = false;
    let mut cancel = false;
    let closed = modal_frame(
        ctx,
        theme,
        "moderation-modal",
        title,
        vec2(460.0, 320.0),
        |ui| {
            let note = |ui: &mut egui::Ui, text: &str| {
                ui.label(
                    egui::RichText::new(text)
                        .size(theme.typography.sm)
                        .color(theme.colors.text_dim),
                );
            };
            note(
                ui,
                &format!("Member: {}", sanitize_display_text(&dialog.nickname)),
            );
            ui.add_space(8.0);
            note(ui, "Reason (optional)");
            text_input(
                ui,
                theme,
                "moderation-reason",
                &mut dialog.reason,
                "Shown to the member",
                false,
                "Reason",
            );
            if dialog.kind == ModerationKind::Ban {
                ui.add_space(8.0);
                note(ui, "Duration");
                let options: Vec<i64> = BAN_DURATIONS.iter().map(|(secs, _)| *secs).collect();
                dropdown(
                    ui,
                    theme,
                    "moderation-duration",
                    &mut dialog.ban_seconds,
                    &options,
                    |secs| {
                        BAN_DURATIONS
                            .iter()
                            .find(|(s, _)| *s == secs)
                            .map_or("Custom", |(_, label)| *label)
                    },
                );
            }
            let too_long = dialog.reason.len() > MAX_MODERATION_REASON_BYTES;
            if too_long {
                ui.label(
                    egui::RichText::new("The reason is too long.")
                        .size(theme.typography.sm)
                        .color(theme.colors.danger),
                );
            }
            ui.add_space(14.0);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                submit =
                    button_enabled(ui, theme, confirm, ButtonVariant::Danger, !too_long).clicked();
                cancel = button(ui, theme, "Cancel", ButtonVariant::Secondary).clicked();
            });
        },
    );
    if submit {
        state.dialog = DialogState::None;
        actions.push(UiAction::SubmitModeration(dialog));
    } else if closed || cancel {
        state.dialog = DialogState::None;
        actions.push(UiAction::CloseDialog);
    } else {
        state.dialog = DialogState::Moderation(dialog);
    }
}
