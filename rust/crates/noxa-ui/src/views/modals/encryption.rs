//! Encryption state of a conversation and the safety number of a contact
//! (`openE2EEDiagnostics` in `chat-ui-views.js`).

use egui::{CornerRadius, RichText, ScrollArea, vec2};
use noxa_client::app::ContactVerification;
use noxa_client::e2ee::E2eeDiagnostics;

use crate::model::{
    DialogState, EncryptionDetails, EncryptionDialog, UiAction, UiState, sanitize_display_text,
};
use crate::theme::Theme;
use crate::widgets::{BadgeTone, ButtonVariant, badge_pill, button, modal_frame};

pub(super) fn render_encryption_modal(
    ctx: &egui::Context,
    theme: &Theme,
    state: &mut UiState,
    dialog: &EncryptionDialog,
    actions: &mut Vec<UiAction>,
) {
    let c = &theme.colors;
    let hint = |text: &str| {
        RichText::new(text)
            .size(theme.typography.sm)
            .color(c.text_dim)
    };
    let closed = modal_frame(
        ctx,
        theme,
        "encryption-modal",
        "End-to-end encryption",
        vec2(480.0, 680.0),
        |ui| {
            ScrollArea::vertical().show(ui, |ui| match &dialog.details {
                EncryptionDetails::Loading => {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label(hint("Checking the encryption…"));
                    });
                }
                EncryptionDetails::Failed(error) => {
                    let error = sanitize_display_text(error);
                    ui.colored_label(c.danger, format!("Encryption diagnostics failed: {error}"));
                    ui.add_space(10.0);
                    if button(ui, theme, "Try again", ButtonVariant::Secondary).clicked() {
                        actions.push(UiAction::OpenEncryptionDetails);
                    }
                }
                EncryptionDetails::Loaded(found, verification) => {
                    let (tone, status) = if dialog.peer_uid.is_empty() {
                        (BadgeTone::Neutral, "Channel-key diagnostics")
                    } else {
                        match verification {
                            ContactVerification::Verified => {
                                (BadgeTone::Success, "Safety number verified")
                            }
                            ContactVerification::Changed => {
                                (BadgeTone::Danger, "Safety number changed")
                            }
                            ContactVerification::Outdated => {
                                (BadgeTone::Warn, "Compare the safety number again")
                            }
                            ContactVerification::Unverified => {
                                (BadgeTone::Warn, "Safety number not verified")
                            }
                            ContactVerification::Unavailable => {
                                (BadgeTone::Neutral, "No key available")
                            }
                        }
                    };
                    badge_pill(ui, theme, status, tone);
                    ui.add_space(8.0);
                    if !dialog.peer_uid.is_empty() {
                        safety_number(ui, theme, state, dialog, found, *verification, actions);
                        ui.add_space(12.0);
                    }
                    technical_details(ui, theme, found);
                }
            });
        },
    );
    if closed {
        state.dialog = DialogState::None;
        actions.push(UiAction::CloseDialog);
    }
}

fn safety_number(
    ui: &mut egui::Ui,
    theme: &Theme,
    state: &UiState,
    dialog: &EncryptionDialog,
    found: &E2eeDiagnostics,
    verification: ContactVerification,
    actions: &mut Vec<UiAction>,
) {
    let c = &theme.colors;
    let name = sanitize_display_text(&dialog.peer_name);
    let explanation = match verification {
        ContactVerification::Verified => format!("You compared this number with {name}."),
        ContactVerification::Changed => format!(
            "This is not the number you compared before. {name} may have a new device or account \
             key, or somebody is in between. Compare it again before you trust it."
        ),
        ContactVerification::Outdated => format!(
            "Compare again: the number now covers more than the one you compared with {name} \
             before. It also proves who signed the keys."
        ),
        ContactVerification::Unverified => format!(
            "Compare this number with the one {name} sees, in person or in a call. \
             Mark it as verified only if they are the same."
        ),
        ContactVerification::Unavailable => {
            format!("The key of {name} is not known right now, so there is nothing to compare.")
        }
    };
    ui.label(
        RichText::new(explanation)
            .size(theme.typography.sm)
            .color(c.text_dim),
    );
    if verification == ContactVerification::Unavailable {
        return;
    }
    if verification != ContactVerification::Verified {
        let version = "You both need the newest version of noXa: older ones show another number.";
        ui.label(
            RichText::new(version)
                .size(theme.typography.sm)
                .color(c.text_dim),
        );
    }
    ui.add_space(8.0);
    egui::Frame::NONE
        .fill(c.bg_panel)
        .stroke(c.border_stroke())
        .corner_radius(CornerRadius::same(8))
        .inner_margin(egui::Margin::same(10))
        .show(ui, |ui| {
            ui.add(
                egui::Label::new(
                    RichText::new(&found.safety_number)
                        .font(theme.typography.mono_font(theme.typography.body))
                        .color(c.accent),
                )
                .wrap()
                .selectable(true),
            );
        });
    if verification != ContactVerification::Verified {
        ui.add_space(8.0);
        if button(ui, theme, "Mark verified", ButtonVariant::Primary).clicked() {
            actions.push(UiAction::VerifySafetyNumber);
        }
    }
    if let Some(code) = &state.safety_qr {
        ui.add_space(10.0);
        ui.vertical_centered(|ui| {
            let id = egui::Id::unique("safety-qr");
            let texture = crate::views::chat::texture(ui.ctx(), id, code);
            ui.add(
                egui::Image::new(&texture)
                    .fit_to_exact_size(vec2(180.0, 180.0))
                    .alt_text("QR code of the safety number"),
            );
            ui.label(
                RichText::new("Let your contact scan this code.")
                    .size(theme.typography.sm)
                    .color(c.text_dim),
            );
        });
    }
}

fn technical_details(ui: &mut egui::Ui, theme: &Theme, found: &E2eeDiagnostics) {
    let c = &theme.colors;
    let messaging = if found.active {
        "Active: Olm (double ratchet, one session per device pair)".to_owned()
    } else {
        format!(
            "Not active on this connection: {}. New direct messages cannot be sent until it is.",
            sanitize_display_text(&found.unavailable)
        )
    };
    let mut rows = vec![("Secure messaging", messaging)];
    if found.active {
        rows.push(("Cipher", found.cipher.clone()));
    }
    rows.extend([
        ("Cached peer keys", found.cached_peers.to_string()),
        ("Channel generations", found.scope_keys.to_string()),
        ("Missing/refused keys", found.refused_keys.to_string()),
        ("Handshakes in flight", found.pending_key_pulls.to_string()),
    ]);
    for (name, value) in rows {
        ui.horizontal_top(|ui| {
            let name = RichText::new(name)
                .size(theme.typography.sm)
                .color(c.text_faint);
            ui.allocate_ui(vec2(140.0, 0.0), |ui| {
                ui.set_min_width(140.0);
                ui.label(name);
            });
            let value = RichText::new(value).size(theme.typography.sm).color(c.text);
            ui.add(egui::Label::new(value).wrap());
        });
    }
}
