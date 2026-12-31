//! Notifications dialog.

use std::time::{SystemTime, UNIX_EPOCH};

use egui::{CornerRadius, ScrollArea, vec2};

use crate::model::{DialogState, UiAction, UiState, sanitize_display_text};
use crate::theme::Theme;
use crate::widgets::{BadgeTone, ButtonVariant, badge_pill, button, modal_frame};

fn remaining_snooze_minutes(snooze_until_ms: i64) -> Option<i64> {
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64);
    if snooze_until_ms > now_ms {
        Some(
            snooze_until_ms
                .saturating_sub(now_ms)
                .saturating_add(59_999)
                / 60_000,
        )
    } else {
        None
    }
}

/// Activity / Notifications Center modal (`DialogState::Notifications`).
pub(super) fn render_notifications_modal(
    ctx: &egui::Context,
    theme: &Theme,
    state: &mut UiState,
    actions: &mut Vec<UiAction>,
) {
    let c = &theme.colors;
    let closed = modal_frame(
        ctx,
        theme,
        "notifications-modal",
        "Activity & Notifications",
        vec2(480.0, 440.0),
        |ui| {
            ui.horizontal(|ui| {
                ui.label(
                    egui::RichText::new(format!("{} notifications", state.notifications.len()))
                        .size(theme.typography.sm)
                        .color(c.text_dim),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if !state.notifications.is_empty()
                        && button(ui, theme, "Clear All", ButtonVariant::Ghost).clicked()
                    {
                        state.notifications.clear();
                        state.unread_notifications = 0;
                        actions.push(UiAction::ClearNotifications);
                    }
                });
            });
            ui.add_space(6.0);
            // Snooze bar (`INTERFACE-GAPS.md` #166): gated via `SETTINGS_FEATURES.notification_snooze`
            // until `bridge/notifications.rs` enforces `notification_snooze_until` on delivery.
            let snooze_avail = super::settings::SETTINGS_FEATURES.notification_snooze;
            let snooze_remaining = if snooze_avail {
                remaining_snooze_minutes(state.settings_draft.settings.notification_snooze_until)
            } else {
                None
            };
            egui::Frame::NONE
                .fill(c.bg_panel)
                .stroke(c.border_stroke())
                .corner_radius(CornerRadius::same(theme.radius.sm))
                .inner_margin(egui::Margin::symmetric(10, 6))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        if let Some(mins) = snooze_remaining {
                            badge_pill(
                                ui,
                                theme,
                                &format!("Snoozed ({mins} min left)"),
                                BadgeTone::Warn,
                            );
                        } else {
                            ui.label(
                                egui::RichText::new("Snooze alerts")
                                    .size(theme.typography.xs)
                                    .color(c.text_dim),
                            );
                            if !snooze_avail {
                                badge_pill(ui, theme, "Not available yet", BadgeTone::Neutral);
                            }
                        }
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.add_enabled_ui(snooze_avail, |ui| {
                                if button(
                                    ui,
                                    theme,
                                    "Off",
                                    if snooze_remaining.is_none() {
                                        ButtonVariant::Secondary
                                    } else {
                                        ButtonVariant::Ghost
                                    },
                                )
                                .clicked()
                                {
                                    actions.push(UiAction::SnoozeNotifications(0));
                                }
                                if button(ui, theme, "60 min", ButtonVariant::Ghost).clicked() {
                                    actions.push(UiAction::SnoozeNotifications(60));
                                }
                                if button(ui, theme, "30 min", ButtonVariant::Ghost).clicked() {
                                    actions.push(UiAction::SnoozeNotifications(30));
                                }
                            });
                        });
                    });
                });
            ui.add_space(6.0);
            ui.separator();
            ui.add_space(6.0);

            let list_h = ui.available_height().clamp(96.0, 320.0);
            ScrollArea::vertical()
                .id_salt("notifications-center-scroll")
                .max_height(list_h)
                .show(ui, |ui| {
                    if state.notifications.is_empty() {
                        ui.vertical_centered(|ui| {
                            ui.add_space(36.0);
                            ui.label(
                                egui::RichText::new("All caught up — no recent notifications.")
                                    .size(theme.typography.sm)
                                    .color(c.text_faint),
                            );
                        });
                        return;
                    }
                    for item in &state.notifications {
                        egui::Frame::NONE
                            .fill(if item.unread {
                                c.bg_panel.blend(c.accent.gamma_multiply(0.08))
                            } else {
                                c.bg_panel
                            })
                            .stroke(if item.unread {
                                c.accent_stroke()
                            } else {
                                c.border_stroke()
                            })
                            .corner_radius(CornerRadius::same(theme.radius.md))
                            .inner_margin(egui::Margin::same(10))
                            .show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    if item.unread {
                                        badge_pill(ui, theme, "New", BadgeTone::Accent);
                                    }
                                    ui.label(
                                        egui::RichText::new(sanitize_display_text(&item.title))
                                            .strong()
                                            .color(c.text),
                                    );
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            ui.label(
                                                egui::RichText::new(sanitize_display_text(
                                                    &item.timestamp,
                                                ))
                                                .font(theme.typography.mono_font(10.5))
                                                .color(c.text_faint),
                                            );
                                        },
                                    );
                                });
                                ui.label(
                                    egui::RichText::new(sanitize_display_text(&item.body))
                                        .size(theme.typography.sm)
                                        .color(c.text_dim),
                                );
                            });
                        ui.add_space(6.0);
                    }
                });
        },
    );

    if closed {
        for n in &mut state.notifications {
            n.unread = false;
        }
        state.dialog = DialogState::None;
        actions.push(UiAction::CloseDialog);
    }
}
