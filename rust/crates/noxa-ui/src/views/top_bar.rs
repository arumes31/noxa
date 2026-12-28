//! Frameless window top bar (ADR-001): brand, menus, server tabs, quality pill,
//! updater badge, notifications bell, and custom window controls.

use egui::{CornerRadius, Sense, Stroke, Ui, WidgetInfo, accesskit::Role, vec2};

use crate::animations::AnimationClock;
use crate::model::{AdminTab, ConnectionQuality, SettingsTab, UiAction, UiState, UpdaterPhase};
use crate::theme::Theme;
use crate::widgets::{
    BadgeTone, ButtonVariant, badge_pill, button, icon_button_sized, named_region, paint_glow,
    window_control_button,
};

/// Render the 44px frameless application top bar.
pub fn render(
    ui: &mut Ui,
    theme: &Theme,
    state: &mut UiState,
    actions: &mut Vec<UiAction>,
    _anim: &AnimationClock,
) {
    let c = &theme.colors;
    let bar_rect = ui.max_rect();
    ui.painter()
        .rect_filled(bar_rect, CornerRadius::ZERO, c.bg_raised);
    ui.painter().hline(
        bar_rect.left()..=bar_rect.right(),
        bar_rect.bottom() - 0.5,
        c.border_stroke(),
    );

    named_region(ui, "top-bar", Role::Toolbar, "Top bar", |ui| {
        ui.horizontal_centered(|ui| {
            ui.add_space(10.0);

            // Brand wordmark (also acts as double-click/drag area for frameless window)
            let brand_resp = ui.add(
                egui::Label::new(
                    egui::RichText::new("noXa")
                        .size(theme.typography.md)
                        .strong()
                        .color(c.accent),
                )
                .sense(Sense::click_and_drag()),
            );
            if brand_resp.double_clicked() {
                actions.push(UiAction::WindowToggleMaximize);
            } else if brand_resp.drag_started() {
                actions.push(UiAction::WindowStartDrag);
            }

            ui.add_space(6.0);

            // Compact top-level menus
            if button(ui, theme, "Settings", ButtonVariant::Ghost).clicked() {
                actions.push(UiAction::OpenSettings(SettingsTab::AccountIdentity));
            }
            if button(ui, theme, "Admin", ButtonVariant::Ghost).clicked() {
                actions.push(UiAction::OpenAdminPanel(AdminTab::Roles));
            }
            if button(ui, theme, "About", ButtonVariant::Ghost).clicked() {
                actions.push(UiAction::OpenAbout);
            }

            ui.separator();

            // Multi-server tab strip
            let mut select_tab = None;
            let mut close_tab = None;
            for (idx, srv) in state.servers.iter().enumerate() {
                let active = idx == state.active_server_idx && !state.show_login;
                let frame_fill = if active { c.bg_panel } else { c.bg_raised };
                let frame_border = if active { c.border_accent } else { c.border };
                egui::Frame::NONE
                    .fill(frame_fill)
                    .stroke(Stroke::new(1.0, frame_border))
                    .corner_radius(CornerRadius::same(theme.radius.md))
                    .inner_margin(egui::Margin::symmetric(8, 4))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            let dot_color = if srv.connected {
                                c.online
                            } else if srv.reconnecting {
                                c.warn
                            } else {
                                c.text_faint
                            };
                            let (dot_rect, _) =
                                ui.allocate_exact_size(vec2(8.0, 8.0), Sense::hover());
                            ui.painter()
                                .circle_filled(dot_rect.center(), 3.5, dot_color);

                            let tab_label = if srv.unread_count > 0 {
                                format!("{} ({})", srv.label, srv.unread_count)
                            } else {
                                srv.label.clone()
                            };
                            let tab_resp = ui.add(
                                egui::Label::new(
                                    egui::RichText::new(&tab_label)
                                        .size(theme.typography.sm)
                                        .strong()
                                        .color(if active { c.text } else { c.text_dim }),
                                )
                                .sense(Sense::click()),
                            );
                            tab_resp.widget_info(|| {
                                WidgetInfo::selected(Role::Tab, true, active, &srv.label)
                            });
                            if tab_resp.clicked() {
                                select_tab = Some(idx);
                            }

                            if icon_button_sized(
                                ui,
                                theme,
                                "×",
                                "Disconnect and close server tab",
                                vec2(20.0, 20.0),
                                false,
                                false,
                            )
                            .clicked()
                            {
                                close_tab = Some(idx);
                            }
                        });
                    });
            }

            if let Some(idx) = select_tab {
                state.active_server_idx = idx;
                state.show_login = false;
                actions.push(UiAction::SelectServerTab(idx));
            }
            if let Some(idx) = close_tab {
                actions.push(UiAction::CloseServerTab(idx));
            }

            if icon_button_sized(
                ui,
                theme,
                "+",
                "Connect to another server",
                vec2(28.0, 28.0),
                false,
                false,
            )
            .clicked()
            {
                state.show_login = true;
                actions.push(UiAction::OpenAddServer);
            }

            // Right-aligned tools & frameless window buttons
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                // Close / Maximize-or-Restore / Minimize (right-to-left order!)
                if window_control_button(ui, theme, "×", "Close window", true).clicked() {
                    actions.push(UiAction::WindowClose);
                }
                let (max_glyph, max_tip) = if state.window_maximized {
                    ("❐", "Restore window")
                } else {
                    ("□", "Maximize window")
                };
                if window_control_button(ui, theme, max_glyph, max_tip, false).clicked() {
                    state.window_maximized = !state.window_maximized;
                    actions.push(UiAction::WindowToggleMaximize);
                }
                if window_control_button(ui, theme, "—", "Minimize window", false).clicked() {
                    actions.push(UiAction::WindowMinimize);
                }

                ui.add_space(6.0);

                // Notifications bell (icon-only -> tooltip)
                let bell_tip = format!("Notifications ({} unread)", state.unread_notifications);
                if icon_button_sized(
                    ui,
                    theme,
                    "🔔",
                    &bell_tip,
                    vec2(28.0, 28.0),
                    state.unread_notifications > 0,
                    false,
                )
                .clicked()
                {
                    actions.push(UiAction::OpenNotifications);
                }

                // Connection latency / quality pill
                if let Some(srv) = state.active_server()
                    && let Some(ms) = srv.latency_ms
                {
                    let quality = srv.quality();
                    let dot = match quality {
                        ConnectionQuality::Good => c.latency_good,
                        ConnectionQuality::Fair => c.warn,
                        ConnectionQuality::Poor => c.danger,
                        ConnectionQuality::Unknown => c.text_faint,
                    };
                    let (rect, resp) = ui.allocate_exact_size(vec2(72.0, 24.0), Sense::click());
                    resp.widget_info(|| {
                        WidgetInfo::labeled(
                            Role::Button,
                            true,
                            format!("Latency {ms} ms ({})", quality.label()),
                        )
                    });
                    if ui.is_rect_visible(rect) {
                        if resp.hovered() {
                            ui.painter().rect_filled(
                                rect,
                                CornerRadius::same(theme.radius.sm),
                                c.bg_hover,
                            );
                        }
                        let center = egui::pos2(rect.left() + 10.0, rect.center().y);
                        if quality == ConnectionQuality::Good {
                            paint_glow(ui, center, 3.5, 6, dot.gamma_multiply(0.4));
                        }
                        ui.painter().circle_filled(center, 3.5, dot);
                        let g = ui.painter().layout_no_wrap(
                            format!("{ms} ms"),
                            theme.typography.mono_font(theme.typography.sm),
                            c.text_dim,
                        );
                        ui.painter().galley(
                            egui::pos2(rect.left() + 20.0, rect.center().y - g.size().y * 0.5),
                            g,
                            c.text_dim,
                        );
                    }
                    if resp.clicked() {
                        actions.push(UiAction::OpenVoiceDiagnostics);
                    }
                }

                // Update indicator button (visible text -> NO hover tooltip!)
                if state.updater.visible {
                    let label = match state.updater.phase {
                        UpdaterPhase::Available => {
                            format!("Update {}", state.updater.target_version)
                        }
                        UpdaterPhase::Downloading => {
                            format!("Updating {:.0}%", state.updater.progress_pct)
                        }
                        UpdaterPhase::ReadyToRestart => "Restart to update".to_owned(),
                        UpdaterPhase::Error => "Update error".to_owned(),
                        _ => "Updater".to_owned(),
                    };
                    let variant = if matches!(state.updater.phase, UpdaterPhase::Error) {
                        ButtonVariant::Danger
                    } else {
                        ButtonVariant::Primary
                    };
                    if button(ui, theme, &label, variant).clicked() {
                        actions.push(UiAction::OpenUpdaterModal);
                    }
                }

                // Quick search button (visible text -> NO hover tooltip!)
                if button(ui, theme, "Search  Ctrl+K", ButtonVariant::Secondary).clicked() {
                    actions.push(UiAction::OpenQuickSwitcher);
                }

                // Optional ALPHA badge
                if let Some(badge) = &state.alpha_badge {
                    badge_pill(ui, theme, badge, BadgeTone::Warn);
                }
            });
        });
    });
}
