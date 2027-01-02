//! Settings page: linked devices, E2EE and trust.

use egui::{CornerRadius, Ui};

use noxa_client::app::ContactVerification;
use noxa_client::e2ee::DeviceWarning;

use super::{SETTINGS_FEATURES, setting_row, setting_row_gated};
use crate::model::{
    DeviceLinkAction, DialogState, SafetyNumberTarget, UiAction, UiState, number_lines,
    sanitize_display_text,
};
use crate::theme::Theme;
use crate::widgets::{
    BadgeTone, ButtonVariant, badge_pill, button, dropdown, text_input_with_width, toggle_switch,
};

/// The same words as `acct.otherKey` and `acct.hidden.*` of the web app.
fn warning_text(warning: DeviceWarning) -> &'static str {
    match warning {
        DeviceWarning::OtherKey => {
            "Warning: the server lists another key for this device than the one your account \
             confirmed. Compare its number first. If it is the same, the device is fine and the \
             server is wrong. Revoke the device only if its number differs."
        }
        DeviceWarning::Hidden => {
            "This device was confirmed for your account and still receives your private messages, \
             but the server does not list it. Revoke it if you do not know it."
        }
        DeviceWarning::HiddenUnclear => {
            "This device was confirmed for your account, but the server does not list it. The \
             signed device directory could not be loaded, so this device may still receive your \
             private messages. Open this page again later. Revoke the device if you do not know it."
        }
        DeviceWarning::HiddenRekeyed => {
            "This device was confirmed for your account. The server now lists it with another key. \
             Revoke it if you did not set it up again."
        }
        DeviceWarning::HiddenGone => {
            "This device was confirmed for your account. The server no longer lists it and shows \
             no signed removal, so contacts may still send to it. If you removed it, or did not \
             use it for half a year, revoke it here to finish that. If you still use this device, \
             do not revoke it."
        }
    }
}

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
    s.chat_undo_seconds = def.chat_undo_seconds;
}

pub(super) fn render(ui: &mut Ui, theme: &Theme, state: &mut UiState, actions: &mut Vec<UiAction>) {
    let c = &theme.colors;
    let copying = &state.history_copy;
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
    // Nothing from the server belongs into or beside this block. The list is
    // empty until this server's answer has set the number.
    if !draft.own_device_number.is_empty()
        && (!draft.linked_devices.is_empty() || draft.own_key_warning.is_some())
    {
        egui::Frame::NONE
            .fill(c.bg_panel)
            .stroke(c.accent_stroke())
            .corner_radius(CornerRadius::same(theme.radius.sm))
            .inner_margin(egui::Margin::same(10))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(
                    egui::RichText::new("Number of this device")
                        .strong()
                        .color(c.text),
                );
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(number_lines(&draft.own_device_number))
                            .font(theme.typography.mono_font(theme.typography.md))
                            .color(c.accent),
                    )
                    .selectable(true),
                );
                ui.label(
                    egui::RichText::new(
                        "Calculated from this device's own key. Compare all twelve groups when \
                         another device asks for them.",
                    )
                    .color(c.text_dim),
                );
            });
        ui.add_space(8.0);
    }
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
    if draft.hidden_devices_unknown {
        ui.add(
            egui::Label::new(
                egui::RichText::new(
                    "The devices you confirmed earlier cannot be read on this device. Check on \
                     another device whether the list is complete.",
                )
                .color(c.danger),
            )
            .wrap(),
        );
    }
    // Only a device that is confirmed itself, by its own check, compares numbers:
    // a new one would show a foreign number where the user looks for its own.
    let may_compare = draft.own_key_warning.is_none()
        && draft
            .linked_devices
            .iter()
            .any(|d| d.is_current && d.verified);
    let mut revoke_id = None;
    let mut rename = draft.device_rename.take();
    let mut verify_device: Option<(String, String, String, ContactVerification)> = None;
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
                        if dev.warning.is_some() {
                            badge_pill(ui, theme, "Warning", BadgeTone::Danger);
                        }
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if !dev.is_current
                                && button(ui, theme, "Revoke", ButtonVariant::Danger).clicked()
                            {
                                revoke_id = Some(dev.device_id.clone());
                            }
                            if dev.warning.is_none()
                                && button(ui, theme, "Rename", ButtonVariant::Ghost).clicked()
                            {
                                rename = Some((dev.device_id.clone(), safe_label.clone()));
                            }
                            // The number shows only in the dialog: here it could
                            // be taken for the number of this device.
                            if !safe_fp.is_empty()
                                && !dev.is_current
                                && may_compare
                                && button(ui, theme, "Compare number", ButtonVariant::Ghost)
                                    .clicked()
                            {
                                verify_device = Some((
                                    dev.device_id.clone(),
                                    safe_label.clone(),
                                    safe_fp.clone(),
                                    match (dev.warning, dev.verified) {
                                        (Some(_), _) => ContactVerification::Changed,
                                        (_, true) => ContactVerification::Verified,
                                        _ => ContactVerification::Unverified,
                                    },
                                ));
                            }
                            // Only to a device whose key this account signed.
                            if dev.verified
                                && dev.warning.is_none()
                                && !dev.is_current
                                && may_compare
                                && copying.is_none()
                            {
                                let menu = button(ui, theme, "Copy history", ButtonVariant::Ghost);
                                let menu = egui::Popup::menu(&menu)
                                    .close_behavior(egui::PopupCloseBehavior::CloseOnClick);
                                menu.show(|ui| {
                                    ui.set_max_width(260.0);
                                    ui.label(
                                        "Your direct messages on this computer are encrypted for \
                                         that device only. Which messages?",
                                    );
                                    for (label, days) in [
                                        ("Last 7 days", 7),
                                        ("Last 30 days", 30),
                                        ("Last 90 days", 90),
                                        ("Everything", -1),
                                    ] {
                                        if ui.button(label).clicked() {
                                            actions.push(UiAction::CopyHistoryToDevice {
                                                device_id: dev.device_id.clone(),
                                                days,
                                            });
                                        }
                                    }
                                });
                            }
                        });
                    });
                    if let Some((_, sent, total)) =
                        copying.as_ref().filter(|(id, ..)| *id == dev.device_id)
                    {
                        let text = if *total == 0 {
                            "Copying history…".to_owned()
                        } else {
                            format!("Copying history… {sent}/{total}")
                        };
                        ui.label(egui::RichText::new(text).color(c.text_dim));
                    }
                    if let Some((_, name)) = rename
                        .as_mut()
                        .filter(|(id, _)| dev.warning.is_none() && *id == dev.device_id)
                    {
                        let mut done = false;
                        ui.horizontal(|ui| {
                            let field = text_input_with_width(
                                ui,
                                theme,
                                "device-name",
                                name,
                                "Device name",
                                false,
                                "Device name",
                                260.0,
                            );
                            let enter =
                                field.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                            if button(ui, theme, "Save name", ButtonVariant::Secondary).clicked()
                                || enter
                            {
                                // An unchanged name can be one with hidden digits.
                                done = *name == safe_label;
                                if !done {
                                    actions.push(UiAction::RenameDevice {
                                        device_id: dev.device_id.clone(),
                                        name: name.clone(),
                                    });
                                }
                            }
                            done |= button(ui, theme, "Cancel", ButtonVariant::Ghost).clicked();
                        });
                        if done {
                            rename = None;
                        }
                    }
                    if let Some(warning) = dev.warning {
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(warning_text(warning)).color(c.danger),
                            )
                            .wrap(),
                        );
                    }
                });
            });
        ui.add_space(4.0);
    }
    draft.device_rename = rename;
    ui.add_space(4.0);
    setting_row(
        ui,
        theme,
        "PWA / Mobile login",
        "Link a phone or browser to your account with a QR code or a typed code.",
        |ui| {
            if button(ui, theme, "Link a device...", ButtonVariant::Secondary).clicked() {
                actions.push(UiAction::DeviceLink(DeviceLinkAction::Open));
            }
        },
    );
    setting_row(
        ui,
        theme,
        "Undo send window",
        "How long a text message waits before it is sent. Applies to channels, the server chat and \
         direct messages. Attachments and recordings are sent immediately.",
        |ui| {
            if dropdown(
                ui,
                theme,
                "set-undo-send",
                &mut s.chat_undo_seconds,
                &[0, 5, 10, 30],
                |seconds| match seconds {
                    0 => "Off",
                    5 => "5 seconds",
                    10 => "10 seconds",
                    30 => "30 seconds",
                    _ => "Custom",
                },
            ) {
                draft.dirty = true;
            }
        },
    );
    if let Some(id) = revoke_id {
        actions.push(UiAction::RevokeDevice(id));
    }
    if let Some((device_id, peer_name, fingerprint, verification)) = verify_device {
        state.dialog = DialogState::SafetyNumber {
            peer_name,
            fingerprint,
            verification,
            target: SafetyNumberTarget::Device {
                device_id,
                return_to_settings: true,
            },
        };
    }
}
