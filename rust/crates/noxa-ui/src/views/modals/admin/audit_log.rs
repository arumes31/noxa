//! Administration tab: audit log.

use egui::{ScrollArea, Ui};

use crate::model::{UiAction, UiState, sanitize_display_text};
use crate::theme::Theme;
use crate::widgets::{BadgeTone, ButtonVariant, badge_pill, button_enabled, search_input};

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
        "admin-audit-filter",
        &mut state.admin_panel.audit_filter,
        "Filter audit log by actor, action, or detail…",
        "Filter audit log",
    );
    ui.add_space(6.0);
    let aq = state.admin_panel.audit_filter.trim().to_ascii_lowercase();
    let matching: Vec<usize> = state
        .admin_panel
        .audit_entries
        .iter()
        .enumerate()
        .filter(|(_, e)| {
            aq.is_empty()
                || e.actor.to_ascii_lowercase().contains(&aq)
                || e.action.to_ascii_lowercase().contains(&aq)
                || e.detail.to_ascii_lowercase().contains(&aq)
        })
        .map(|(i, _)| i)
        .collect();
    ScrollArea::vertical()
        .id_salt("admin-audit-scroll")
        .max_height((body_h - 42.0).max(80.0))
        .auto_shrink([false, false])
        .show(ui, |ui| {
            if matching.is_empty() {
                let empty_msg = if state.admin_panel.audit_loading {
                    "Loading…"
                } else if state.admin_panel.audit_entries.is_empty() {
                    "No audit log entries."
                } else {
                    "No audit entries match your filter."
                };
                ui.label(egui::RichText::new(empty_msg).color(c.text_faint));
            }
            for idx in matching {
                let entry = &state.admin_panel.audit_entries[idx];
                ui.horizontal_wrapped(|ui| {
                    ui.label(
                        egui::RichText::new(sanitize_display_text(&entry.timestamp))
                            .font(theme.typography.mono_font(theme.typography.xs))
                            .color(c.text_faint),
                    );
                    ui.label(egui::RichText::new(sanitize_display_text(&entry.actor)).strong());
                    badge_pill(
                        ui,
                        theme,
                        &sanitize_display_text(&entry.action),
                        BadgeTone::Accent,
                    );
                    ui.label(sanitize_display_text(&entry.detail));
                });
                ui.separator();
            }
            let panel = &state.admin_panel;
            // Also below an empty filter result: older entries can match.
            if !panel.audit_entries.is_empty() && !panel.audit_complete {
                let variant = ButtonVariant::Secondary;
                let enabled = !panel.audit_loading;
                if button_enabled(ui, theme, "Load older entries", variant, enabled).clicked() {
                    actions.push(UiAction::LoadOlderAuditLog);
                }
            }
        });
}
