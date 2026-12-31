//! Settings page: account and identity.

use egui::Ui;

use super::setting_row;
use crate::model::{UiAction, UiState, sanitize_display_text};
use crate::theme::Theme;
use crate::widgets::{ButtonVariant, button, text_input_with_width};

/// Resets the settings owned by this page to their defaults.
pub(super) fn reset_defaults(s: &mut noxa_client::Settings, def: noxa_client::Settings) {
    s.display_name = def.display_name;
    s.auto_away_minutes = def.auto_away_minutes;
}

pub(super) fn render(ui: &mut Ui, theme: &Theme, state: &mut UiState, actions: &mut Vec<UiAction>) {
    let c = &theme.colors;
    let draft = &mut state.settings_draft;
    let s = &mut draft.settings;

    setting_row(
        ui,
        theme,
        "Display name",
        "Shown alongside your nickname.",
        |ui| {
            if text_input_with_width(
                ui,
                theme,
                "set-display-name",
                &mut s.display_name,
                "Optional display name",
                false,
                "Display name",
                220.0,
            )
            .changed()
            {
                draft.dirty = true;
            }
        },
    );
    setting_row(
        ui,
        theme,
        "Active identity UID",
        "Ed25519 fingerprint for this profile.",
        |ui| {
            let uid = if draft.identity_uid.is_empty() {
                "Local identity not loaded".to_owned()
            } else {
                sanitize_display_text(&draft.identity_uid)
            };
            ui.label(
                egui::RichText::new(uid)
                    .font(theme.typography.mono_font(theme.typography.xs))
                    .color(c.accent),
            );
        },
    );
    setting_row(
        ui,
        theme,
        "Auto-away (minutes)",
        "0 disables automatic away status.",
        |ui| {
            if ui
                .add(egui::Slider::new(&mut s.auto_away_minutes, 0..=120))
                .changed()
            {
                draft.dirty = true;
            }
        },
    );
    setting_row(
        ui,
        theme,
        "Export identity backup",
        "Enter a backup passphrase to save an encrypted identity file.",
        |ui| {
            ui.horizontal(|ui| {
                ui.add(
                    egui::TextEdit::singleline(&mut draft.export_passphrase)
                        .password(true)
                        .desired_width(180.0)
                        .hint_text("Backup passphrase"),
                );
                if button(ui, theme, "Export Identity", ButtonVariant::Secondary).clicked() {
                    actions.push(UiAction::ExportIdentity);
                }
            });
        },
    );
}
