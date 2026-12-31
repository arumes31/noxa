//! Settings page: linked devices, E2EE and trust.

use egui::{CornerRadius, Ui};

use noxa_client::app::ContactVerification;

use super::{SETTINGS_FEATURES, setting_row, setting_row_gated};
use crate::model::{DialogState, SafetyNumberTarget, UiAction, UiState, sanitize_display_text};
use crate::theme::Theme;
use crate::widgets::{BadgeTone, ButtonVariant, badge_pill, button, toggle_switch};

fn own_key_warning_text(number: &str) -> String {
    format!(
        "Warning: the server does not list this device with its real key. Somebody may be trying \
         to read your messages. No device can be confirmed until this is solved. The real number \
         of this device is {}. Reconnect and open this page again. If the warning stays, do not \
         write private messages on this server and ask its administrator in another way.",
        sanitize_display_text(number)
    )
}

/// Resets the settings owned by this page to their defaults.
pub(super) fn reset_defaults(s: &mut noxa_client::Settings, def: noxa_client::Settings) {
    s.allow_plaintext = def.allow_plaintext;
    s.hide_chat_activity = def.hide_chat_activity;
    s.link_previews = def.link_previews;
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
    setting_row_gated(
        ui,
        theme,
        "Send read receipts and typing indicators",
        "Share read marks and typing activity in direct messages and private groups.",
        SETTINGS_FEATURES.read_receipts_and_typing,
        |ui| {
            let mut share_activity = !s.hide_chat_activity;
            if toggle_switch(
                ui,
                theme,
                &mut share_activity,
                "Send read receipts and typing indicators",
            )
            .changed()
            {
                s.hide_chat_activity = !share_activity;
                draft.dirty = true;
            }
        },
    );
    setting_row_gated(
        ui,
        theme,
        "Link and YouTube previews",
        "Fetch link preview cards for URLs posted in chat.",
        SETTINGS_FEATURES.link_previews,
        |ui| {
            let mut previews = s.link_previews.unwrap_or(true);
            if toggle_switch(ui, theme, &mut previews, "Link and YouTube previews").changed() {
                s.link_previews = Some(previews);
                draft.dirty = true;
            }
        },
    );
    setting_row(
        ui,
        theme,
        "Secure messaging recovery",
        "Use this after restoring an identity backup or when secure messages on this device stopped \
         working because its message store was lost. This device gets new message keys, signed with \
         your identity. Your readable history stays; messages sent to the lost keys stay unreadable.",
        |ui| {
            if button(ui, theme, "Recover...", ButtonVariant::Secondary).clicked() {
                actions.push(UiAction::RecoverSecureMessaging);
            }
            if button(ui, theme, "Cancel pending...", ButtonVariant::Ghost).clicked() {
                actions.push(UiAction::CancelSecureMessagingRecovery);
            }
        },
    );
    ui.add_space(8.0);
    ui.label(
        egui::RichText::new(format!("Linked Devices ({})", draft.linked_devices.len()))
            .strong()
            .color(c.text),
    );
    if let Some(number) = &draft.own_key_warning {
        ui.add(
            egui::Label::new(
                egui::RichText::new(own_key_warning_text(number))
                    .strong()
                    .color(c.danger),
            )
            .wrap(),
        );
    }
    let mut revoke_id = None;
    let mut verify_device: Option<(String, String, String, bool)> = None;
    for dev in &draft.linked_devices {
        let safe_label = sanitize_display_text(&dev.label);
        let safe_fp = sanitize_display_text(&dev.fingerprint);
        egui::Frame::NONE
            .fill(if dev.is_current {
                c.bg_panel.blend(c.accent.gamma_multiply(0.06))
            } else {
                c.bg_panel
            })
            .stroke(if dev.is_current {
                c.accent_stroke()
            } else {
                c.border_stroke()
            })
            .corner_radius(CornerRadius::same(theme.radius.sm))
            .inner_margin(egui::Margin::same(8))
            .show(ui, |ui| {
                ui.push_id(("linked-device-row", &dev.device_id), |ui| {
                    ui.horizontal(|ui| {
                        ui.label(egui::RichText::new(&safe_label).strong().color(c.text));
                        if dev.is_current {
                            badge_pill(ui, theme, "This device", BadgeTone::Accent);
                        }
                        if dev.verified {
                            badge_pill(ui, theme, "Verified", BadgeTone::Success);
                        }
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if !dev.is_current
                                && button(ui, theme, "Revoke", ButtonVariant::Danger).clicked()
                            {
                                revoke_id = Some(dev.device_id.clone());
                            }
                            if !safe_fp.is_empty()
                                && draft.own_key_warning.is_none()
                                && button(ui, theme, "Safety #", ButtonVariant::Ghost).clicked()
                            {
                                verify_device = Some((
                                    dev.device_id.clone(),
                                    safe_label.clone(),
                                    safe_fp.clone(),
                                    dev.verified,
                                ));
                            }
                        });
                    });
                    if !safe_fp.is_empty() {
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(&safe_fp)
                                    .font(theme.typography.mono_font(theme.typography.xs))
                                    .color(c.text_dim),
                            )
                            .wrap(),
                        );
                    }
                });
            });
        ui.add_space(4.0);
    }
    if let Some(id) = revoke_id {
        actions.push(UiAction::RevokeDevice(id));
    }
    if let Some((device_id, peer_name, fingerprint, verified)) = verify_device {
        state.dialog = DialogState::SafetyNumber {
            peer_name,
            fingerprint,
            verification: if verified {
                ContactVerification::Verified
            } else {
                ContactVerification::Unverified
            },
            target: SafetyNumberTarget::Device {
                device_id,
                return_to_settings: true,
            },
        };
    }
}
