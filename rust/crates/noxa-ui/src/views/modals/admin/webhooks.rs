//! Administration tab: webhooks.

use egui::{ScrollArea, Ui};

use crate::model::{NewWebhook, UiAction, UiState, sanitize_display_text};
use crate::theme::Theme;
use crate::widgets::{
    BadgeTone, ButtonVariant, badge_pill, button, button_enabled, text_input_with_width,
};

pub(super) fn render(
    ui: &mut Ui,
    theme: &Theme,
    state: &mut UiState,
    actions: &mut Vec<UiAction>,
    body_h: f32,
) {
    ScrollArea::vertical()
        .id_salt("admin-webhooks-scroll")
        .max_height(body_h)
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                let input_w = (ui.available_width() - 154.0).max(160.0);
                text_input_with_width(
                    ui,
                    theme,
                    "new-webhook-name",
                    &mut state.admin_panel.new_webhook_name,
                    "New webhook name",
                    false,
                    "New webhook name",
                    input_w,
                );
                if button_enabled(
                    ui,
                    theme,
                    "Create Webhook",
                    ButtonVariant::Primary,
                    state.admin_panel.can_create_webhook()
                        && !state.admin_panel.new_webhook_name.trim().is_empty(),
                )
                .clicked()
                {
                    let name = std::mem::take(&mut state.admin_panel.new_webhook_name);
                    actions.push(UiAction::CreateWebhook { name });
                }
            });
            ui.add_space(8.0);
            if let Some(hook) = &state.admin_panel.new_webhook {
                if render_new_webhook(ui, theme, hook, actions) {
                    state.admin_panel.new_webhook = None;
                }
                ui.add_space(8.0);
            }
            for hook in &state.admin_panel.webhooks {
                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new(sanitize_display_text(&hook.name)).strong());
                    ui.label(format!("#{}", sanitize_display_text(&hook.channel_name)));
                    badge_pill(
                        ui,
                        theme,
                        if hook.enabled { "Enabled" } else { "Disabled" },
                        if hook.enabled {
                            BadgeTone::Success
                        } else {
                            BadgeTone::Neutral
                        },
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if button(ui, theme, "Revoke", ButtonVariant::Danger).clicked() {
                            actions.push(UiAction::RevokeWebhook(hook.id.clone()));
                        }
                    });
                });
            }
        });
}

/// Returns whether the token is no longer needed.
fn render_new_webhook(
    ui: &mut Ui,
    theme: &Theme,
    hook: &NewWebhook,
    actions: &mut Vec<UiAction>,
) -> bool {
    let c = &theme.colors;
    egui::Frame::NONE
        .fill(c.bg_panel)
        .stroke(c.border_stroke())
        .corner_radius(egui::CornerRadius::same(theme.radius.md))
        .inner_margin(egui::Margin::same(12))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(
                egui::RichText::new(format!(
                    "Copy the token of \"{}\" now. It is shown only once.",
                    sanitize_display_text(&hook.name)
                ))
                .strong()
                .color(c.text),
            );
            let path = format!("/hooks/{}", hook.id);
            for (title, value, copy) in [
                ("Endpoint path", path.as_str(), "Copy path"),
                ("Bearer token", hook.token.as_str(), "Copy token"),
            ] {
                ui.add_space(6.0);
                ui.label(
                    egui::RichText::new(title)
                        .size(theme.typography.xs)
                        .color(c.text_faint),
                );
                ui.horizontal_wrapped(|ui| {
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(value)
                                .font(theme.typography.mono_font(theme.typography.sm))
                                .color(c.text),
                        )
                        .selectable(true),
                    );
                    if button(ui, theme, copy, ButtonVariant::Secondary).clicked() {
                        actions.push(UiAction::CopyText(value.to_owned()));
                    }
                });
            }
            ui.add_space(6.0);
            ui.label(
                egui::RichText::new(format!(
                    "Send POST with Content-Type: application/json, Authorization: Bearer <token>, \
                     and {{\"content\":\"Your message\"}}. Use your server's HTTPS reverse proxy for \
                     remote requests; the internal HTTP listener uses port {}.",
                    hook.health_port
                ))
                .size(theme.typography.sm)
                .color(c.text_dim),
            );
            ui.add_space(6.0);
            button(ui, theme, "Token saved", ButtonVariant::Primary).clicked()
        })
        .inner
}
