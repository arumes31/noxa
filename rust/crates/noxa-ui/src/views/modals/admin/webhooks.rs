//! Administration tab: webhooks.

use egui::{ScrollArea, Ui};

use crate::model::{UiAction, UiState, sanitize_display_text};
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
                    !state.admin_panel.new_webhook_name.trim().is_empty(),
                )
                .clicked()
                {
                    let name = std::mem::take(&mut state.admin_panel.new_webhook_name);
                    actions.push(UiAction::CreateWebhook { name });
                }
            });
            ui.add_space(8.0);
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
