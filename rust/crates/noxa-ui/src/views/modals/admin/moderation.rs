//! Administration tab: active bans.

use egui::{ScrollArea, Ui};

use crate::model::{UiAction, UiState, sanitize_display_text};
use crate::theme::Theme;
use crate::widgets::{ButtonVariant, button, search_input};

pub(super) fn render(
    ui: &mut Ui,
    theme: &Theme,
    state: &mut UiState,
    actions: &mut Vec<UiAction>,
    body_h: f32,
) {
    let c = &theme.colors;

    search_input(
        ui,
        theme,
        "admin-ban-filter",
        &mut state.admin_panel.ban_filter,
        "Filter bans by user or reason…",
        "Filter active bans",
    );
    ui.add_space(6.0);
    let bq = state.admin_panel.ban_filter.trim().to_ascii_lowercase();
    let mut revoke_ban = None;
    ScrollArea::vertical()
        .id_salt("admin-bans-scroll")
        .max_height((body_h - 42.0).max(80.0))
        .show(ui, |ui| {
            let mut any = false;
            for ban in &state.admin_panel.bans {
                if !bq.is_empty()
                    && !ban.target_name.to_ascii_lowercase().contains(&bq)
                    && !ban.reason.to_ascii_lowercase().contains(&bq)
                {
                    continue;
                }
                any = true;
                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new(sanitize_display_text(&ban.target_name)).strong());
                    ui.label(sanitize_display_text(&ban.reason));
                    ui.label(
                        egui::RichText::new(sanitize_display_text(&ban.expires_at))
                            .size(theme.typography.xs)
                            .color(c.text_faint),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if button(ui, theme, "Unban", ButtonVariant::Danger).clicked() {
                            revoke_ban = Some(ban.id.clone());
                        }
                    });
                });
                ui.separator();
            }
            if !any {
                let empty_msg = if state.admin_panel.bans.is_empty() {
                    "No active bans."
                } else {
                    "No bans match your filter."
                };
                ui.label(egui::RichText::new(empty_msg).color(c.text_faint));
            }
        });
    if let Some(id) = revoke_ban {
        actions.push(UiAction::RevokeBan(id));
    }
}
