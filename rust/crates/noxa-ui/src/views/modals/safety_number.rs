//! Safety number verification dialog.

use egui::{CornerRadius, vec2};
use noxa_client::app::ContactVerification;

use super::encryption::{NEWEST_VERSION, verification_status, verification_text};
use crate::model::{DialogState, SafetyNumberTarget, UiAction, UiState, sanitize_display_text};
use crate::theme::Theme;
use crate::widgets::{BadgeTone, ButtonVariant, badge_pill, button, modal_frame};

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
                            "Compare this number with the one shown on that device itself. \
                             Confirm only if they are the same: a confirmed device can read \
                             your direct messages."
                                .to_owned()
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
                                egui::RichText::new(&safe_fp)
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
