//! What one channel may announce, and when it is worth a look.

use egui::vec2;

use crate::model::{ChannelNotifyDialog, DialogState, UiAction, UiState, sanitize_display_text};
use crate::theme::Theme;
use crate::widgets::{ButtonVariant, button, dropdown, modal_frame};

pub(super) fn render_channel_notify_modal(
    ctx: &egui::Context,
    theme: &Theme,
    state: &mut UiState,
    mut dialog: ChannelNotifyDialog,
    actions: &mut Vec<UiAction>,
) {
    let title = format!(
        "Notifications: #{}",
        sanitize_display_text(&dialog.channel_name)
    );
    let mut save = false;
    let mut cancel = false;
    let size = vec2(460.0, 460.0);
    let closed = modal_frame(ctx, theme, "channel-notify-modal", &title, size, |ui| {
        let note = |ui: &mut egui::Ui, text: &str| {
            ui.label(
                egui::RichText::new(text)
                    .size(theme.typography.sm)
                    .color(theme.colors.text_dim),
            );
        };
        for (label, value) in [
            ("Messages", &mut dialog.messages),
            ("Mentions & keywords", &mut dialog.mentions),
            ("Joins & leaves", &mut dialog.joins),
        ] {
            note(ui, label);
            let mut choice = match value.as_str() {
                "on" => "on",
                "off" => "off",
                _ => "",
            };
            let changed = dropdown(
                ui,
                theme,
                ("channel-notify", label),
                &mut choice,
                &["", "on", "off"],
                |choice| match choice {
                    "on" => "On",
                    "off" => "Off",
                    _ => "Inherit",
                },
            );
            if changed {
                *value = choice.to_owned();
            }
            ui.add_space(6.0);
        }
        ui.checkbox(&mut dialog.muted, "Mute channel entirely");
        ui.add_space(6.0);
        let label = ui.label(
            egui::RichText::new("Watch: toast when user count reaches (0 = off)")
                .size(theme.typography.sm)
                .color(theme.colors.text_dim),
        );
        ui.add(egui::DragValue::new(&mut dialog.watch_threshold).range(0..=9999))
            .labelled_by(label.id);
        ui.add_space(14.0);
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            save = button(ui, theme, "Save", ButtonVariant::Primary).clicked();
            cancel = button(ui, theme, "Cancel", ButtonVariant::Secondary).clicked();
        });
    });
    if save {
        state.dialog = DialogState::None;
        actions.push(UiAction::SaveChannelNotify(dialog));
    } else if closed || cancel {
        state.dialog = DialogState::None;
        actions.push(UiAction::CloseDialog);
    } else {
        state.dialog = DialogState::ChannelNotify(dialog);
    }
}
