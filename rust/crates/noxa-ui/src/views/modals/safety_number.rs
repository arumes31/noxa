//! Safety number verification dialog.

use egui::{CornerRadius, vec2};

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
    verified: bool,
    target: &SafetyNumberTarget,
    actions: &mut Vec<UiAction>,
) {
    let c = &theme.colors;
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
        vec2(460.0, 320.0),
        |ui| {
            ui.vertical_centered(|ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        egui::RichText::new(&safe_peer)
                            .font(theme.typography.display_semibold_font(17.0))
                            .color(c.text),
                    );
                    badge_pill(
                        ui,
                        theme,
                        if verified { "Verified" } else { "Unverified" },
                        if verified {
                            BadgeTone::Success
                        } else {
                            BadgeTone::Warn
                        },
                    );
                });
                ui.add_space(10.0);

                ui.label(
                    egui::RichText::new(match target {
                        SafetyNumberTarget::Call => {
                            "Compare this number with the one the other side sees. You both need the \
                             newest version of noXa: older ones show another number."
                        }
                        SafetyNumberTarget::Device { .. } => {
                            "Compare this number with the one shown on that device itself. \
                             Confirm only if they are the same: a confirmed device can read \
                             your direct messages."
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
