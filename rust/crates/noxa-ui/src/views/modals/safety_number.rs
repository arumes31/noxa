//! Safety number verification dialog.

use egui::{CornerRadius, vec2};
use noxa_client::app::ContactVerification;

use super::encryption::{NEWEST_VERSION, verification_status, verification_text};
use crate::model::{
    DialogState, SafetyNumberTarget, UiAction, UiState, number_lines, sanitize_display_text,
};
use crate::theme::Theme;
use crate::widgets::{BadgeTone, ButtonVariant, badge_pill, button, modal_frame};

const COMPARE_DEVICE: &str = "First reload or update noXa on the other device. Then open the page \
    with its devices there (web app: You, desktop: Settings → Devices & E2EE Trust) and look only \
    at the block \"Number of this device\". Names and other numbers there do not count. Compare all \
    twelve groups.";

/// Dialog to compare the fingerprint of a device or call (`DialogState::SafetyNumber`).
#[allow(clippy::too_many_arguments)]
pub(super) fn render_safety_number_modal(
    ctx: &egui::Context,
    theme: &Theme,
    state: &mut UiState,
    peer_name: &str,
    fingerprint: &str,
    verification: ContactVerification,
    target: &SafetyNumberTarget,
    actions: &mut Vec<UiAction>,
) {
    let c = &theme.colors;
    let verified = verification == ContactVerification::Verified;
    // Of a device: signed by this account, but not listed as such (DeviceWarning).
    let other_key = matches!(target, SafetyNumberTarget::Device { .. })
        && verification == ContactVerification::Changed;
    let safe_peer = sanitize_display_text(peer_name);
    let safe_fp = sanitize_display_text(fingerprint);
    let return_to_settings = matches!(
        target,
        SafetyNumberTarget::Device {
            return_to_settings: true,
            ..
        }
    );
    let closed = modal_frame(
        ctx,
        theme,
        "safety-number-modal",
        "E2EE Safety Number",
        vec2(460.0, 380.0),
        |ui| {
            ui.vertical_centered(|ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        egui::RichText::new(&safe_peer)
                            .font(theme.typography.display_semibold_font(17.0))
                            .color(c.text),
                    );
                    let (tone, status) = match target {
                        SafetyNumberTarget::Call => verification_status(verification),
                        SafetyNumberTarget::Device { .. } if verified => {
                            (BadgeTone::Success, "Verified")
                        }
                        SafetyNumberTarget::Device { .. } if other_key => {
                            (BadgeTone::Danger, "Warning")
                        }
                        SafetyNumberTarget::Device { .. } => (BadgeTone::Warn, "Unverified"),
                    };
                    badge_pill(ui, theme, status, tone);
                });
                ui.add_space(10.0);

                ui.label(
                    egui::RichText::new(match target {
                        SafetyNumberTarget::Call => {
                            let mut text = verification_text(verification, &safe_peer);
                            if !verified {
                                text.push(' ');
                                text.push_str(NEWEST_VERSION);
                            }
                            text
                        }
                        SafetyNumberTarget::Device { .. } => {
                            format!("{COMPARE_DEVICE} {}", if verified || other_key {
                                "If one group differs, revoke the device: it can read your direct \
                                 messages."
                            } else {
                                "Confirm only if all are the same: a confirmed device can read \
                                 your direct messages. If there is no such block, do not confirm."
                            })
                        }
                    })
                    .color(c.text_dim),
                );
                ui.add_space(12.0);
                egui::Frame::NONE
                    .fill(c.bg_panel)
                    .stroke(c.border_stroke())
                    .corner_radius(CornerRadius::same(8))
                    .inner_margin(egui::Margin::same(10))
                    .show(ui, |ui| {
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(number_lines(&safe_fp))
                                    .font(theme.typography.mono_font(theme.typography.sm))
                                    .color(c.accent),
                            )
                            .wrap()
                            .selectable(true),
                        );
                    });

                ui.add_space(14.0);
                ui.horizontal(|ui| {
                    if button(ui, theme, "Copy Fingerprint", ButtonVariant::Secondary).clicked() {
                        actions.push(UiAction::CopyText(safe_fp.clone()));
                    }
                    if !verified
                        && !other_key
                        && button(ui, theme, "Mark Verified", ButtonVariant::Primary).clicked()
                    {
                        match target {
                            SafetyNumberTarget::Call => {
                                actions.push(UiAction::VerifyCallSafetyNumber);
                                state.dialog = DialogState::None;
                            }
                            SafetyNumberTarget::Device {
                                device_id,
                                return_to_settings,
                            } => {
                                actions.push(UiAction::VerifyDeviceSafetyNumber {
                                    device_id: device_id.clone(),
                                    fingerprint: safe_fp.clone(),
                                });
                                state.dialog = if *return_to_settings {
                                    DialogState::Settings
                                } else {
                                    DialogState::None
                                };
                            }
                        }
                    }
                });
            });
        },
    );

    if closed {
        state.dialog = if return_to_settings {
            DialogState::Settings
        } else {
            DialogState::None
        };
        if !return_to_settings {
            actions.push(UiAction::CloseDialog);
        }
    }
}
