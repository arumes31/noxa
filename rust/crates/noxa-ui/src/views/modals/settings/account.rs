//! Settings page: account and identity.

use egui::Ui;

use super::{labeled_slider, setting_row};
use crate::model::{UiAction, UiState, sanitize_display_text};
use crate::theme::Theme;
use crate::widgets::{ButtonVariant, button, dropdown, text_input_with_width, toggle_switch};

/// Supported identity key protection modes (`OPT-136`).
const KEY_PROTECTION_MODES: &[&str] = &["auto", "off"];

fn key_protection_label(mode: &str) -> &'static str {
    if mode.eq_ignore_ascii_case("off") {
        "Off (unprotected local file)"
    } else {
        "Auto (OS account protection / DPAPI)"
    }
}

/// Resets the settings owned by this page to their defaults while keeping the
/// user's chosen `display_name` intact (`INTERFACE-GAPS.md` #54).
pub(super) fn reset_defaults(s: &mut noxa_client::Settings, def: noxa_client::Settings) {
    s.auto_away_minutes = def.auto_away_minutes;
    s.auto_away_message = def.auto_away_message;
    s.hide_lobby_presence = def.hide_lobby_presence;
    s.identity_key_protection = def.identity_key_protection;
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
        "Identity key protection",
        "Protect private identity keys written after the next restart with your OS user account (applies to later identity writes).",
        |ui| {
            let mut mode = if s.identity_key_protection.eq_ignore_ascii_case("off") {
                "off"
            } else {
                "auto"
            };
            if dropdown(
                ui,
                theme,
                "set-identity-key-protection",
                &mut mode,
                KEY_PROTECTION_MODES,
                key_protection_label,
            ) {
                s.identity_key_protection = if mode == "auto" {
                    String::new()
                } else {
                    mode.to_owned()
                };
                draft.dirty = true;
            }
        },
    );
    setting_row(
        ui,
        theme,
        "Hide my presence in the lobby",
        "Hide your presence while in the server lobby (applied on next connect).",
        |ui| {
            if toggle_switch(
                ui,
                theme,
                &mut s.hide_lobby_presence,
                "Hide my presence in the lobby",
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
        "Auto-away (minutes)",
        "0 disables automatic away status (0-240 min).",
        |ui| {
            if labeled_slider(
                ui,
                &mut s.auto_away_minutes,
                0..=240,
                "Auto-away minutes",
                Some(" min"),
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
        "Auto-away status message",
        "Status line shown to others while automatically away.",
        |ui| {
            if text_input_with_width(
                ui,
                theme,
                "set-auto-away-message",
                &mut s.auto_away_message,
                noxa_client::DEFAULT_AUTO_AWAY_MESSAGE,
                false,
                "Auto-away status message",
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
