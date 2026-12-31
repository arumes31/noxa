//! Safety number verification dialog.

use egui::{Color32, CornerRadius, Rect, Sense, Vec2, pos2, vec2};

use crate::model::{DialogState, SafetyNumberTarget, UiAction, UiState, sanitize_display_text};
use crate::theme::{Theme, rgb};
use crate::widgets::{BadgeTone, ButtonVariant, badge_pill, button, modal_frame};

/// Cross-platform deterministic 64-bit FNV-1a hash for Safety Number visual fingerprints.
fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

/// SplitMix64 mixing function for uniform per-cell QR grid bits without banding.
fn splitmix64(mut z: u64) -> u64 {
    z = z.wrapping_add(0x9e37_79b9_7f4a_7c15);
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

/// E2EE Safety Number & deterministic 21x21 QR verification modal (`DialogState::SafetyNumber`).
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
        vec2(460.0, 480.0),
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

                // Deterministic 21x21 QR-style visual verification grid (FNV-1a + SplitMix64)
                let qr_sz = 168.0;
                let (qr_r, _) = ui.allocate_exact_size(vec2(qr_sz, qr_sz), Sense::hover());
                if ui.is_rect_visible(qr_r) {
                    ui.painter()
                        .rect_filled(qr_r, CornerRadius::same(10), Color32::WHITE);
                    let inner = qr_r.shrink(12.0);
                    let cells = 21usize;
                    let cell = inner.width() / cells as f32;
                    let seed = fnv1a_64(safe_fp.as_bytes());
                    let is_finder = |x: usize, y: usize| -> Option<bool> {
                        let check_box = |ox: usize, oy: usize| -> Option<bool> {
                            if x >= ox && x < ox + 7 && y >= oy && y < oy + 7 {
                                let lx = x - ox;
                                let ly = y - oy;
                                let border = lx == 0 || lx == 6 || ly == 0 || ly == 6;
                                let core = (2..=4).contains(&lx) && (2..=4).contains(&ly);
                                Some(border || core)
                            } else {
                                None
                            }
                        };
                        check_box(0, 0)
                            .or_else(|| check_box(cells - 7, 0))
                            .or_else(|| check_box(0, cells - 7))
                    };
                    for y in 0..cells {
                        for x in 0..cells {
                            let on = match is_finder(x, y) {
                                Some(v) => v,
                                None => {
                                    let idx = (y * cells + x) as u64;
                                    splitmix64(seed ^ idx.wrapping_mul(0x9e37_79b9_7f4a_7c15)) & 1
                                        == 1
                                }
                            };
                            if on {
                                let cr = Rect::from_min_size(
                                    pos2(
                                        inner.left() + x as f32 * cell,
                                        inner.top() + y as f32 * cell,
                                    ),
                                    Vec2::splat(cell),
                                );
                                ui.painter()
                                    .rect_filled(cr, CornerRadius::ZERO, rgb(0x09131d));
                            }
                        }
                    }
                }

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
                                for dev in &mut state.settings_draft.linked_devices {
                                    if dev.device_id == *device_id {
                                        dev.verified = true;
                                    }
                                }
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
