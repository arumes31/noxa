//! Frameless window top bar (ADR-001): brand, menus, server tabs, quality pill,
//! updater badge, notifications bell, and custom window controls.

use egui::{
    CornerRadius, ScrollArea, Sense, Stroke, StrokeKind, Ui, WidgetInfo, accesskit::Role,
    scroll_area::ScrollBarVisibility, vec2,
};

use crate::animations::AnimationClock;
use crate::model::{
    AdminTab, ConnectionQuality, SettingsTab, UiAction, UiState, UpdaterPhase, safe_clamp_f32,
    sanitize_display_text,
};
use crate::theme::Theme;
use crate::widgets::{
    BadgeTone, ButtonVariant, Icon, badge_pill, button, icon_button_sized, named_region,
    paint_glow, window_control_button,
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
    let standalone_login = state.servers.is_empty();
    let bar_fill = if standalone_login {
        c.login_bg
    } else {
        c.bg_raised
    };
    ui.painter()
        .rect_filled(bar_rect, CornerRadius::ZERO, bar_fill);
    ui.painter().hline(
        bar_rect.left()..=bar_rect.right(),
        bar_rect.bottom() - 0.5,
        if standalone_login {
            Stroke::new(1.0, c.login_border.gamma_multiply(0.45))
        } else {
            c.border_stroke()
        },
    );

    if standalone_login {
        named_region(ui, "top-bar", Role::Toolbar, "Top bar", |ui| {
            ui.horizontal_centered(|ui| {
                ui.add_space(12.0);
                let brand_resp = ui.add(
                    egui::Label::new(
                        egui::RichText::new("noXa")
                            .font(theme.typography.semibold_font(theme.typography.body))
                            .color(c.text),
                    )
                    .sense(Sense::click_and_drag()),
                );
                if brand_resp.double_clicked() {
                    state.window_maximized = !state.window_maximized;
                    actions.push(UiAction::WindowToggleMaximize);
                } else if brand_resp.drag_started() {
                    actions.push(UiAction::WindowStartDrag);
                }

                ui.add_space(8.0);
                if button(ui, theme, "Settings", ButtonVariant::Ghost).clicked() {
                    actions.push(UiAction::OpenSettings(SettingsTab::AccountIdentity));
                }
                if button(ui, theme, "About", ButtonVariant::Ghost).clicked() {
                    actions.push(UiAction::OpenAbout);
                }

                // Reserve deterministic right-side budget so window controls +
                // optional updater/alpha indicators are never clipped.
                let mut right_w = 148.0; // 3x42px window controls + spacing
                if state.updater.visible {
                    right_w += 148.0;
                }
                if state.alpha_badge.is_some() {
                    right_w += 68.0;
                }
                let drag_w = (ui.available_width() - right_w).max(0.0);
                if drag_w > 0.0 {
                    let (_, drag_resp) = ui.allocate_exact_size(
                        vec2(drag_w, bar_rect.height()),
                        Sense::click_and_drag(),
                    );
                    if drag_resp.double_clicked() {
                        state.window_maximized = !state.window_maximized;
                        actions.push(UiAction::WindowToggleMaximize);
                    } else if drag_resp.drag_started() {
                        actions.push(UiAction::WindowStartDrag);
                    }
                }

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if window_control_button(ui, theme, Icon::WindowClose, "Close window", true)
                        .clicked()
                    {
                        actions.push(UiAction::WindowClose);
                    }
                    let (max_icon, max_tip) = if state.window_maximized {
                        (Icon::WindowRestore, "Restore window")
                    } else {
                        (Icon::WindowMaximize, "Maximize window")
                    };
                    if window_control_button(ui, theme, max_icon, max_tip, false).clicked() {
                        state.window_maximized = !state.window_maximized;
                        actions.push(UiAction::WindowToggleMaximize);
                    }
                    if window_control_button(
                        ui,
                        theme,
                        Icon::WindowMinimize,
                        "Minimize window",
                        false,
                    )
                    .clicked()
                    {
                        actions.push(UiAction::WindowMinimize);
                    }

                    if state.updater.visible {
                        ui.add_space(6.0);
                        let upd_label = match state.updater.phase {
                            UpdaterPhase::Available => {
                                format!(
                                    "Update {}",
                                    sanitize_display_text(&state.updater.target_version)
                                )
                            }
                            UpdaterPhase::Downloading => {
                                format!(
                                    "Updating {}%",
                                    safe_clamp_f32(state.updater.progress_pct, 0.0, 100.0).round()
                                        as u32
                                )
                            }
                            UpdaterPhase::ReadyToRestart => "Restart to update".to_owned(),
                            UpdaterPhase::Checking => "Checking updates...".to_owned(),
                            UpdaterPhase::Verifying => "Verifying update...".to_owned(),
                            UpdaterPhase::Error => "Update failed".to_owned(),
                            UpdaterPhase::Idle => "Updates".to_owned(),
                        };
                        if button(ui, theme, &upd_label, ButtonVariant::Secondary).clicked() {
                            actions.push(UiAction::OpenUpdaterModal);
                        }
                    }

                    if let Some(badge) = &state.alpha_badge {
                        ui.add_space(6.0);
                        badge_pill(ui, theme, &sanitize_display_text(badge), BadgeTone::Warn);
                    }
                });
            });
        });
        return;
    }

    let auth_gate = state.is_auth_gate_active();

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

            // Compact top-level menus (Admin suppressed while auth/TOFU/rules gate is active)
            if button(ui, theme, "Settings", ButtonVariant::Ghost).clicked() {
                actions.push(UiAction::OpenSettings(SettingsTab::AccountIdentity));
            }
            if !auth_gate && button(ui, theme, "Admin", ButtonVariant::Ghost).clicked() {
                actions.push(UiAction::OpenAdminPanel(AdminTab::Roles));
            }
            if button(ui, theme, "About", ButtonVariant::Ghost).clicked() {
                actions.push(UiAction::OpenAbout);
            }

            ui.separator();

            // Reserve deterministic right-side budget so unbounded server tabs can NEVER
            // push window controls (minimize/maximize/close) outside the viewport.
            let mut right_budget = 148.0; // 3x42px window controls + spacing
            right_budget += 38.0; // Notifications bell
            if state
                .active_server()
                .and_then(|srv| srv.latency_ms)
                .is_some()
            {
                right_budget += 80.0;
            }
            if state.updater.visible {
                right_budget += 144.0;
            }
            if !auth_gate {
                right_budget += 136.0; // "Search  Ctrl+K"
            }
            if state.alpha_badge.is_some() {
                right_budget += 64.0;
            }

            let add_btn_reserve = 36.0;
            let tabs_budget = (ui.available_width() - right_budget - add_btn_reserve).max(48.0);

            // Bounded, horizontally scrollable multi-server tab strip
            let mut select_tab = None;
            let mut close_tab = None;
            if !state.servers.is_empty() {
                ui.allocate_ui(vec2(tabs_budget, bar_rect.height()), |ui| {
                    ScrollArea::horizontal()
                        .id_salt("top-bar-server-tabs")
                        .max_width(tabs_budget)
                        .scroll_bar_visibility(ScrollBarVisibility::AlwaysHidden)
                        .show(ui, |ui| {
                            ui.horizontal_centered(|ui| {
                                for (idx, srv) in state.servers.iter().enumerate() {
                                    let active =
                                        idx == state.active_server_idx && !state.show_login;
                                    let frame_fill = if active { c.bg_panel } else { c.bg_raised };
                                    let frame_border =
                                        if active { c.border_accent } else { c.border };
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
                                                let (dot_rect, _) = ui.allocate_exact_size(
                                                    vec2(8.0, 8.0),
                                                    Sense::hover(),
                                                );
                                                ui.painter().circle_filled(
                                                    dot_rect.center(),
                                                    3.5,
                                                    dot_color,
                                                );

                                                let clean_label = sanitize_display_text(&srv.label);
                                                let tab_label = if srv.unread_count > 0 {
                                                    format!("{clean_label} ({})", srv.unread_count)
                                                } else {
                                                    clean_label.clone()
                                                };
                                                let tab_resp = ui.add(
                                                    egui::Label::new(
                                                        egui::RichText::new(&tab_label)
                                                            .size(theme.typography.sm)
                                                            .strong()
                                                            .color(if active {
                                                                c.text
                                                            } else {
                                                                c.text_dim
                                                            }),
                                                    )
                                                    .truncate()
                                                    .sense(Sense::click()),
                                                );
                                                tab_resp.widget_info(|| {
                                                    WidgetInfo::selected(
                                                        Role::Tab,
                                                        true,
                                                        active,
                                                        &clean_label,
                                                    )
                                                });
                                                if tab_resp.clicked() {
                                                    select_tab = Some(idx);
                                                }

                                                if icon_button_sized(
                                                    ui,
                                                    theme,
                                                    Icon::Close,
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
                            });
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
                Icon::Plus,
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
                if window_control_button(ui, theme, Icon::WindowClose, "Close window", true)
                    .clicked()
                {
                    actions.push(UiAction::WindowClose);
                }
                let (max_icon, max_tip) = if state.window_maximized {
                    (Icon::WindowRestore, "Restore window")
                } else {
                    (Icon::WindowMaximize, "Maximize window")
                };
                if window_control_button(ui, theme, max_icon, max_tip, false).clicked() {
                    state.window_maximized = !state.window_maximized;
                    actions.push(UiAction::WindowToggleMaximize);
                }
                if window_control_button(ui, theme, Icon::WindowMinimize, "Minimize window", false)
                    .clicked()
                {
                    actions.push(UiAction::WindowMinimize);
                }

                ui.add_space(6.0);

                // Notifications bell (icon-only -> tooltip)
                let bell_tip = format!("Notifications ({} unread)", state.unread_notifications);
                if icon_button_sized(
                    ui,
                    theme,
                    Icon::Bell,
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
                        if resp.has_focus() {
                            ui.painter().rect_stroke(
                                rect.expand(1.0),
                                CornerRadius::same(theme.radius.sm.saturating_add(1)),
                                Stroke::new(2.0, c.border_accent),
                                StrokeKind::Outside,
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
                    let pct = safe_clamp_f32(state.updater.progress_pct, 0.0, 100.0);
                    let label = match state.updater.phase {
                        UpdaterPhase::Available => {
                            format!(
                                "Update {}",
                                sanitize_display_text(&state.updater.target_version)
                            )
                        }
                        UpdaterPhase::Downloading => format!("Updating {pct:.0}%"),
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

                // Quick search button (visible text -> NO hover tooltip!; suppressed during auth gate)
                if !auth_gate
                    && button(ui, theme, "Search  Ctrl+K", ButtonVariant::Secondary).clicked()
                {
                    actions.push(UiAction::OpenQuickSwitcher);
                }

                // Optional ALPHA badge
                if let Some(badge) = &state.alpha_badge {
                    badge_pill(ui, theme, &sanitize_display_text(badge), BadgeTone::Warn);
                }
            });
        });
    });
}
