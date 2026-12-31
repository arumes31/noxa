//! Settings page: linked devices, E2EE and trust.

use egui::Ui;

use super::setting_row;
use crate::model::{DialogState, SafetyNumberTarget, UiAction, UiState, sanitize_display_text};
use crate::theme::Theme;
use crate::widgets::{BadgeTone, ButtonVariant, badge_pill, button, toggle_switch};

/// Resets the settings owned by this page to their defaults.
pub(super) fn reset_defaults(s: &mut noxa_client::Settings, def: noxa_client::Settings) {
    s.allow_plaintext = def.allow_plaintext;
}

pub(super) fn render(ui: &mut Ui, theme: &Theme, state: &mut UiState, actions: &mut Vec<UiAction>) {
    let c = &theme.colors;
    let draft = &mut state.settings_draft;
    let s = &mut draft.settings;

    setting_row(
        ui,
        theme,
        "Allow plaintext fallback",
        "Disabled by default; keep off for strict TLS/E2EE enforcement.",
        |ui| {
            if toggle_switch(
                ui,
                theme,
                &mut s.allow_plaintext,
                "Allow plaintext fallback",
            )
            .changed()
            {
                draft.dirty = true;
            }
        },
    );
    ui.add_space(8.0);
    ui.label(
        egui::RichText::new(format!("Linked Devices ({})", draft.linked_devices.len()))
            .strong()
            .color(c.text),
    );
    let mut revoke_id = None;
    let mut verify_device: Option<(String, String, String, bool)> = None;
    for dev in &draft.linked_devices {
        ui.horizontal(|ui| {
            ui.label(sanitize_display_text(&dev.label));
            if dev.is_current {
                badge_pill(ui, theme, "This device", BadgeTone::Accent);
            }
            if dev.verified {
                badge_pill(ui, theme, "Verified", BadgeTone::Success);
            }
            ui.label(
                egui::RichText::new(sanitize_display_text(&dev.fingerprint))
                    .font(theme.typography.mono_font(theme.typography.xs))
                    .color(c.text_faint),
            );
            if !dev.fingerprint.is_empty()
                && button(ui, theme, "Safety #", ButtonVariant::Ghost).clicked()
            {
                verify_device = Some((
                    dev.device_id.clone(),
                    sanitize_display_text(&dev.label),
                    sanitize_display_text(&dev.fingerprint),
                    dev.verified,
                ));
            }
            if !dev.is_current && button(ui, theme, "Revoke", ButtonVariant::Danger).clicked() {
                revoke_id = Some(dev.device_id.clone());
            }
        });
    }
    if let Some(id) = revoke_id {
        actions.push(UiAction::RevokeDevice(id));
    }
    if let Some((device_id, peer_name, fingerprint, verified)) = verify_device {
        state.dialog = DialogState::SafetyNumber {
            peer_name,
            fingerprint,
            verified,
            target: SafetyNumberTarget::Device {
                device_id,
                return_to_settings: true,
            },
        };
    }
}
