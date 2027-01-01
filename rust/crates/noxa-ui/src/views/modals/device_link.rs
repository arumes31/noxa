//! "PWA / Mobile login": links a phone by QR code or typed code
//! (`device-link-ui.js`).

use std::time::Duration;

use egui::{CornerRadius, RichText, ScrollArea, vec2};

use crate::model::{
    DEVICE_LINK_UNKNOWN, DeviceLinkAction, DeviceLinkOffer, DeviceLinkStep, DialogState, UiAction,
    UiState, number_lines, sanitize_display_text,
};
use crate::theme::Theme;
use crate::widgets::{ButtonVariant, button, button_enabled, modal_frame};

/// How long "Approve" stays off after the number appeared, in seconds.
const APPROVE_DELAY: f64 = 1.0;
const INTRO: &str = "Scan this code with your phone's camera. Or open the address on your phone \
    and type the hidden code.";
const NOT_SHARED: &str =
    "Do not do this while you share your screen: who sees the code can use it.";
const COMPARE: &str = "Look at that device: it shows \"Number of this device\". Compare all twelve \
    groups with the number below. Approve only if all are the same and the device is in front of \
    you.";
const NO_NUMBER: &str = "If the device shows no such number, or only two digits, deny it and \
    reload noXa there. An approved device can read your new private messages and write in your \
    name.";
const CLAIMED_TWICE: &str = "Stopped: two devices used this link. One of them is not yours, or the \
    server is not honest. Nothing was approved. Make sure that nobody else sees the code, then \
    create a new one.";

pub(super) fn render_device_link_modal(
    ctx: &egui::Context,
    theme: &Theme,
    state: &mut UiState,
    actions: &mut Vec<UiAction>,
) {
    let c = &theme.colors;
    let mut close = false;
    let step = &mut state.device_link.step;
    let closed = modal_frame(
        ctx,
        theme,
        "device-link-modal",
        "PWA / Mobile login",
        vec2(480.0, 680.0),
        |ui| {
            let hint = |text: &str| {
                RichText::new(text)
                    .size(theme.typography.sm)
                    .color(c.text_dim)
            };
            let status = |text: &str| RichText::new(text).strong().color(c.text);
            let body = (ui.available_height() - 48.0).max(160.0);
            ScrollArea::vertical().max_height(body).show(ui, |ui| {
                let new_code = match step {
                    DeviceLinkStep::Creating => {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label(hint("Creating the code…"));
                        });
                        false
                    }
                    DeviceLinkStep::Waiting(offer) => {
                        waiting(ui, theme, offer, actions);
                        false
                    }
                    DeviceLinkStep::Claimed {
                        number,
                        deciding,
                        shown_at,
                    } => {
                        let now = ui.input(|i| i.time);
                        let wait = *shown_at.get_or_insert(now) + APPROVE_DELAY - now;
                        if wait > 0.0 {
                            ui.ctx()
                                .request_repaint_after(Duration::from_secs_f64(wait));
                        }
                        ui.label(status("A new device wants to sign in to your account."));
                        ui.add_space(6.0);
                        ui.label(hint(COMPARE));
                        ui.add_space(8.0);
                        egui::Frame::NONE
                            .fill(c.bg_panel)
                            .stroke(c.border_stroke())
                            .corner_radius(CornerRadius::same(8))
                            .inner_margin(egui::Margin::same(10))
                            .show(ui, |ui| {
                                let number = RichText::new(number_lines(number))
                                    .font(theme.typography.mono_font(theme.typography.md))
                                    .color(c.accent);
                                ui.add(egui::Label::new(number).selectable(true));
                            });
                        ui.add_space(8.0);
                        ui.label(hint(NO_NUMBER));
                        ui.add_space(12.0);
                        // Own IDs: the focus of an earlier button must not land here.
                        ui.push_id("device-link-decision", |ui| {
                            ui.horizontal(|ui| {
                                let press = |ui: &mut egui::Ui, label, variant, enabled| {
                                    button_enabled(ui, theme, label, variant, enabled)
                                };
                                let deny = press(ui, "Deny", ButtonVariant::Secondary, !*deciding);
                                if deny.clicked() {
                                    actions.push(UiAction::DeviceLink(DeviceLinkAction::Deny));
                                }
                                // A stray Enter approves nobody; Space still works.
                                let ready = !*deciding && wait <= 0.0;
                                let approve = press(ui, "Approve", ButtonVariant::Primary, ready);
                                if approve.clicked()
                                    && !ui.input(|i| i.key_pressed(egui::Key::Enter))
                                {
                                    let shown = DeviceLinkAction::Approve(number.clone());
                                    actions.push(UiAction::DeviceLink(shown));
                                }
                                if *deciding {
                                    ui.spinner();
                                }
                            });
                        });
                        false
                    }
                    DeviceLinkStep::Expired => {
                        ui.label(status("This code expired."));
                        true
                    }
                    DeviceLinkStep::ClaimedTwice => {
                        ui.colored_label(c.danger, CLAIMED_TWICE);
                        true
                    }
                    DeviceLinkStep::Approved(name) => {
                        let name = sanitize_display_text(name);
                        ui.label(status(&format!(
                            "{name} is linked. It can now sign in on its own."
                        )));
                        true
                    }
                    DeviceLinkStep::Denied => {
                        ui.label(status("The sign-in was denied."));
                        true
                    }
                    DeviceLinkStep::Unknown => {
                        ui.colored_label(c.danger, DEVICE_LINK_UNKNOWN);
                        true
                    }
                    DeviceLinkStep::Unsupported => {
                        ui.label(status("This server does not offer the mobile web app yet."));
                        false
                    }
                    DeviceLinkStep::Failed(error) => {
                        let error = sanitize_display_text(error);
                        ui.colored_label(c.danger, format!("Device request failed: {error}"));
                        true
                    }
                };
                if new_code {
                    ui.add_space(12.0);
                    if button(ui, theme, "New code", ButtonVariant::Secondary).clicked() {
                        actions.push(UiAction::DeviceLink(DeviceLinkAction::NewCode));
                    }
                }
            });
            ui.add_space(10.0);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                close = button(ui, theme, "Close", ButtonVariant::Secondary).clicked();
            });
        },
    );
    // The bridge withdraws the link as soon as this window is gone.
    if closed || close {
        state.dialog = device_link_closed(state);
    }
}

/// Where the window goes when it closes.
pub(crate) fn device_link_closed(state: &UiState) -> DialogState {
    if state.device_link.return_to_settings {
        DialogState::Settings
    } else {
        DialogState::None
    }
}

fn waiting(
    ui: &mut egui::Ui,
    theme: &Theme,
    offer: &mut DeviceLinkOffer,
    actions: &mut Vec<UiAction>,
) {
    let c = &theme.colors;
    let hint = |text: &str| {
        RichText::new(text)
            .size(theme.typography.sm)
            .color(c.text_dim)
    };
    ui.label(hint(INTRO));
    ui.label(hint(NOT_SHARED));
    if let Some((link, server)) = &offer.other_host {
        let (link, server) = (sanitize_display_text(link), sanitize_display_text(server));
        ui.add_space(6.0);
        ui.colored_label(
            c.danger,
            format!(
                "This code opens {link}, but this desktop is connected to {server}. Only scan it \
                 if {link} really belongs to your server."
            ),
        );
    }
    ui.add_space(10.0);
    if let Some(code) = &offer.qr {
        ui.vertical_centered(|ui| {
            let id = egui::Id::unique("device-link-qr");
            let texture = crate::views::chat::texture(ui.ctx(), id, code);
            ui.add(
                egui::Image::new(&texture)
                    .fit_to_exact_size(vec2(260.0, 260.0))
                    .alt_text("QR code to link a phone"),
            );
        });
        ui.add_space(10.0);
    }
    ui.horizontal(|ui| {
        ui.label(hint("Hidden code"));
        let code = if offer.code_shown {
            offer.code.as_str()
        } else {
            "••••-••••"
        };
        let code = RichText::new(code)
            .font(theme.typography.mono_font(theme.typography.lg))
            .color(c.text);
        ui.add(egui::Label::new(code).selectable(offer.code_shown));
        let label = if offer.code_shown {
            "Hide code"
        } else {
            "Show code"
        };
        if button(ui, theme, label, ButtonVariant::Ghost).clicked() {
            offer.code_shown = !offer.code_shown;
        }
    });
    if !offer.web_app.is_empty() {
        ui.horizontal_wrapped(|ui| {
            if button(ui, theme, "Open PWA", ButtonVariant::Ghost).clicked() {
                actions.push(UiAction::OpenLinkUrl(offer.web_app.clone()));
            }
            ui.label(hint(&sanitize_display_text(&offer.web_app)));
        });
    }
    ui.add_space(6.0);
    ui.label(hint(&format!("Expires in {} s", offer.seconds_left)));
    ui.label(hint("Waiting for your phone…"));
    ui.ctx().request_repaint_after(Duration::from_secs(1));
}
