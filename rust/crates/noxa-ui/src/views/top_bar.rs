//! Frameless window top bar (ADR-001):
//! - Standalone login: minimal 36px native caption bar (`noXa` + drag area + `42x36` controls)
//! - Connected workspace: 44px Midnight top bar (`menu.js` 5 TS3 dropdown menus,
//!   scrollable server tabs, `Search or jump to…  Ctrl K` pill, latency quality dot,
//!   updater pill, notifications bell with unread badge, ALPHA pill, and `42x44` controls).

use egui::{
    Align2, CornerRadius, CursorIcon, PopupCloseBehavior, Rect, ScrollArea, Sense, Stroke,
    StrokeKind, Ui, Vec2, WidgetInfo, accesskit::Role, pos2, scroll_area::ScrollBarVisibility,
    vec2,
};

use crate::animations::AnimationClock;
use crate::model::{
    AdminTab, ConnectionQuality, SettingsTab, UiAction, UiState, UpdaterPhase, safe_clamp_f32,
    sanitize_display_text,
};
use crate::theme::Theme;
use crate::widgets::{
    BadgeTone, ButtonVariant, Icon, badge_pill, button, icon_button_sized, named_region,
    paint_glow, paint_icon, paint_noxa_logo_mark, window_control_button_sized,
};

/// Height of the minimal standalone login caption bar (`36px`, matching Go/Wails screenshot).
pub const LOGIN_CAPTION_HEIGHT: f32 = 36.0;

/// Render the frameless application top bar (`36px` minimal caption on standalone
/// login, `44px` full workspace chrome once connected).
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
    let bar_fill = c.bg_raised;
    ui.painter()
        .rect_filled(bar_rect, CornerRadius::ZERO, bar_fill);
    if !standalone_login {
        ui.painter().hline(
            bar_rect.left()..=bar_rect.right(),
            bar_rect.bottom() - 0.5,
            c.border_stroke(),
        );
    }

    if standalone_login {
        // Minimal 36px native-style caption bar matching Go/Wails login:
        // ONLY "noXa" brand label + full-width draggable titlebar + 42x36 window controls.
        named_region(ui, "top-bar", Role::Toolbar, "Top bar", |ui| {
            ui.horizontal_centered(|ui| {
                ui.spacing_mut().item_spacing.x = 0.0;
                ui.add_space(12.0);
                let brand_resp = ui.add(
                    egui::Label::new(
                        egui::RichText::new("noXa")
                            .font(theme.typography.semibold_font(theme.typography.sm))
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

                let controls_w = 126.0; // 3 x 42px edge-to-edge window controls (0px gap)
                let drag_w = (ui.available_width() - controls_w).max(0.0);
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
                    ui.spacing_mut().item_spacing.x = 0.0;
                    render_window_controls(ui, theme, state, actions, bar_rect.height());
                });
            });
        });
        return;
    }

    let auth_gate = state.is_auth_gate_active();

    named_region(ui, "top-bar", Role::Toolbar, "Top bar", |ui| {
        ui.horizontal_centered(|ui| {
            ui.add_space(10.0);

            // Brand logo mark (22x22) + "noXa" wordmark (with accented 'X', matching `index.html`)
            let brand_resp = render_topbar_brand(ui, theme);
            if brand_resp.double_clicked() {
                state.window_maximized = !state.window_maximized;
                actions.push(UiAction::WindowToggleMaximize);
            } else if brand_resp.drag_started() {
                actions.push(UiAction::WindowStartDrag);
            }

            ui.add_space(6.0);

            // 5 TS3-style dropdown menus matching `client/frontend/src/menu.js`:
            // Connections, Settings, View, Tools, Help
            render_application_menubar(ui, theme, state, actions, auth_gate);

            ui.separator();

            // Reserve deterministic right-side budget so unbounded server tabs can NEVER
            // push window controls (minimize/maximize/close) outside the viewport, and
            // progressively hide optional pills on narrow windows so tools never overlap tabs.
            let avail_after_menu = ui.available_width();
            let add_btn_reserve = 36.0;
            let min_tabs_w = if state.servers.is_empty() { 0.0 } else { 72.0 };
            let core_right = 134.0 + 36.0; // 3x42px edge-to-edge controls + notifications bell
            let mut right_budget = core_right;
            let has_updater = state.updater.visible;
            if has_updater {
                right_budget += 148.0;
            }
            let has_latency = state
                .active_server()
                .and_then(|srv| srv.latency_ms)
                .is_some();
            let show_latency = has_latency
                && (avail_after_menu - right_budget - add_btn_reserve - min_tabs_w) >= 80.0;
            if show_latency {
                right_budget += 80.0;
            }
            let show_full_search = !auth_gate
                && bar_rect.width() >= 1100.0
                && (avail_after_menu - right_budget - add_btn_reserve - min_tabs_w) >= 196.0;
            let show_compact_search = !auth_gate
                && !show_full_search
                && (avail_after_menu - right_budget - add_btn_reserve - min_tabs_w) >= 42.0;
            if show_full_search {
                right_budget += 196.0;
            } else if show_compact_search {
                right_budget += 42.0;
            }
            let show_alpha = state.alpha_badge.is_some()
                && bar_rect.width() >= 1100.0
                && (avail_after_menu - right_budget - add_btn_reserve - min_tabs_w) >= 64.0;
            if show_alpha {
                right_budget += 64.0;
            }

            let tabs_budget = (avail_after_menu - right_budget - add_btn_reserve).max(48.0);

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
                                        .corner_radius(CornerRadius::same(7))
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
                                                let tab_resp = ui
                                                    .allocate_ui_with_layout(
                                                        vec2(220.0, 20.0),
                                                        egui::Layout::left_to_right(
                                                            egui::Align::Center,
                                                        ),
                                                        |ui| {
                                                            ui.set_max_width(220.0);
                                                            ui.add(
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
                                                            )
                                                        },
                                                    )
                                                    .inner;
                                                tab_resp.widget_info(|| {
                                                    WidgetInfo::selected(
                                                        Role::Tab,
                                                        true,
                                                        active,
                                                        &clean_label,
                                                    )
                                                });
                                                if tab_resp
                                                    .on_hover_cursor(CursorIcon::PointingHand)
                                                    .clicked()
                                                {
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

            // Draggable empty titlebar strip between `+` and right-side tools
            let drag_w = (ui.available_width() - right_budget).max(0.0);
            if drag_w >= 12.0 {
                let (_, drag_resp) = ui
                    .allocate_exact_size(vec2(drag_w, bar_rect.height()), Sense::click_and_drag());
                if drag_resp.double_clicked() {
                    state.window_maximized = !state.window_maximized;
                    actions.push(UiAction::WindowToggleMaximize);
                } else if drag_resp.drag_started() {
                    actions.push(UiAction::WindowStartDrag);
                }
            }

            // Right-aligned tools & full-height 44px frameless window buttons
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                // Edge-to-edge 42x44 window controls
                ui.scope(|ui| {
                    ui.spacing_mut().item_spacing.x = 0.0;
                    render_window_controls(ui, theme, state, actions, bar_rect.height());
                });

                ui.add_space(6.0);

                // Notifications bell (icon-only -> tooltip) with unread badge counter
                let bell_tip = format!("Notifications ({} unread)", state.unread_notifications);
                let bell_resp = icon_button_sized(
                    ui,
                    theme,
                    Icon::Bell,
                    &bell_tip,
                    vec2(28.0, 28.0),
                    state.unread_notifications > 0,
                    false,
                );
                if state.unread_notifications > 0 {
                    let dot_c = pos2(bell_resp.rect.right() - 5.0, bell_resp.rect.top() + 6.0);
                    ui.painter().circle_filled(dot_c, 4.0, c.live_badge);
                }
                if bell_resp.clicked() {
                    actions.push(UiAction::OpenNotifications);
                }

                // Connection latency / quality pill (`#voice-latency`)
                if show_latency
                    && let Some(srv) = state.active_server()
                    && let Some(ms) = srv.latency_ms
                {
                    let quality = srv.quality();
                    let dot = match quality {
                        ConnectionQuality::Good => c.latency_good,
                        ConnectionQuality::Fair => c.warn,
                        ConnectionQuality::Poor => c.danger,
                        ConnectionQuality::Unknown => c.text_faint,
                    };
                    let (rect, resp) = ui.allocate_exact_size(vec2(72.0, 26.0), Sense::click());
                    resp.widget_info(|| {
                        WidgetInfo::labeled(
                            Role::Button,
                            true,
                            format!("Latency {ms} ms ({})", quality.label()),
                        )
                    });
                    if ui.is_rect_visible(rect) {
                        if resp.hovered() {
                            ui.painter()
                                .rect_filled(rect, CornerRadius::same(6), c.bg_hover);
                        }
                        if resp.has_focus() {
                            ui.painter().rect_stroke(
                                rect.expand(1.0),
                                CornerRadius::same(7),
                                Stroke::new(2.0, c.border_accent),
                                StrokeKind::Outside,
                            );
                        }
                        let center = pos2(rect.left() + 10.0, rect.center().y);
                        if quality != ConnectionQuality::Unknown {
                            paint_glow(ui, center, 3.5, 6, dot.gamma_multiply(0.45));
                        }
                        ui.painter().circle_filled(center, 3.5, dot);
                        let g = ui.painter().layout_no_wrap(
                            format!("{ms} ms"),
                            theme.typography.mono_font(theme.typography.sm),
                            if resp.hovered() { c.text } else { c.text_dim },
                        );
                        ui.painter().galley(
                            pos2(rect.left() + 20.0, rect.center().y - g.size().y * 0.5),
                            g,
                            c.text_dim,
                        );
                    }
                    if resp.on_hover_cursor(CursorIcon::PointingHand).clicked() {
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
                        UpdaterPhase::Verifying => "Verifying update…".to_owned(),
                        UpdaterPhase::Installing => "Installing update…".to_owned(),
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

                // Search or jump to… [Ctrl K] pill (`#quick-switch-open`, suppressed during auth gate)
                if show_full_search {
                    if render_quick_switch_pill(ui, theme).clicked() {
                        actions.push(UiAction::OpenQuickSwitcher);
                    }
                } else if show_compact_search
                    && icon_button_sized(
                        ui,
                        theme,
                        Icon::Search,
                        "Search or jump to (Ctrl+K)",
                        vec2(30.0, 30.0),
                        false,
                        false,
                    )
                    .clicked()
                {
                    actions.push(UiAction::OpenQuickSwitcher);
                }

                // Optional ALPHA pill (`#alpha-badge`)
                if show_alpha && let Some(badge) = &state.alpha_badge {
                    badge_pill(ui, theme, &sanitize_display_text(badge), BadgeTone::Warn);
                }
            });
        });
    });
}

fn render_window_controls(
    ui: &mut Ui,
    theme: &Theme,
    state: &mut UiState,
    actions: &mut Vec<UiAction>,
    height: f32,
) {
    if window_control_button_sized(ui, theme, Icon::WindowClose, "Close window", true, height)
        .clicked()
    {
        actions.push(UiAction::WindowClose);
    }
    let (max_icon, max_tip) = if state.window_maximized {
        (Icon::WindowRestore, "Restore window")
    } else {
        (Icon::WindowMaximize, "Maximize window")
    };
    if window_control_button_sized(ui, theme, max_icon, max_tip, false, height).clicked() {
        state.window_maximized = !state.window_maximized;
        actions.push(UiAction::WindowToggleMaximize);
    }
    if window_control_button_sized(
        ui,
        theme,
        Icon::WindowMinimize,
        "Minimize window",
        false,
        height,
    )
    .clicked()
    {
        actions.push(UiAction::WindowMinimize);
    }
}

/// Render the `22x22` circular logo + `noXa` wordmark (with accented `X`) matching `.topbar-brand`.
fn render_topbar_brand(ui: &mut Ui, theme: &Theme) -> egui::Response {
    let c = &theme.colors;
    let font = theme.typography.display_semibold_font(theme.typography.md);
    let g_no = ui
        .painter()
        .layout_no_wrap("no".to_owned(), font.clone(), c.text);
    let g_x = ui
        .painter()
        .layout_no_wrap("X".to_owned(), font.clone(), c.accent);
    let g_a = ui.painter().layout_no_wrap("a".to_owned(), font, c.text);
    let logo_sz = 22.0;
    let gap = 7.0;
    let w = logo_sz + gap + g_no.size().x + g_x.size().x + g_a.size().x;
    let h = logo_sz.max(g_no.size().y);
    let (rect, resp) = ui.allocate_exact_size(vec2(w, h), Sense::click_and_drag());
    if ui.is_rect_visible(rect) {
        let logo_rect = Rect::from_min_size(
            pos2(rect.left(), rect.center().y - logo_sz * 0.5),
            Vec2::splat(logo_sz),
        );
        paint_noxa_logo_mark(ui.painter(), logo_rect, c.accent);
        let mut x = logo_rect.right() + gap;
        let y = rect.center().y - g_no.size().y * 0.5;
        let w_no = g_no.size().x;
        let w_x = g_x.size().x;
        ui.painter().galley(pos2(x, y), g_no, c.text);
        x += w_no;
        ui.painter().galley(pos2(x, y), g_x, c.accent);
        x += w_x;
        ui.painter().galley(pos2(x, y), g_a, c.text);
    }
    resp
}

/// Render the `#quick-switch-open` pill (`[🔍 Search or jump to…  Ctrl K]`) with NO tooltip (visible text).
fn render_quick_switch_pill(ui: &mut Ui, theme: &Theme) -> egui::Response {
    let c = &theme.colors;
    let desired = vec2(186.0, 30.0);
    let (rect, resp) = ui.allocate_exact_size(desired, Sense::click());
    resp.widget_info(|| WidgetInfo::labeled(Role::Button, true, "Search or jump to"));
    if ui.is_rect_visible(rect) {
        let hovered = resp.hovered() || resp.has_focus();
        ui.painter().rect(
            rect,
            CornerRadius::same(8),
            c.bg_panel,
            Stroke::new(1.0, if hovered { c.border_accent } else { c.border }),
            StrokeKind::Inside,
        );
        if resp.has_focus() {
            ui.painter().rect_stroke(
                rect.expand(1.0),
                CornerRadius::same(9),
                Stroke::new(2.0, c.border_accent),
                StrokeKind::Outside,
            );
        }
        let fg = if hovered { c.text } else { c.text_dim };
        let icon_r =
            Rect::from_center_size(pos2(rect.left() + 16.0, rect.center().y), Vec2::splat(13.0));
        paint_icon(ui, Icon::Search, icon_r, fg);
        ui.painter().text(
            pos2(rect.left() + 28.0, rect.center().y),
            Align2::LEFT_CENTER,
            "Search…",
            theme.typography.body_font(theme.typography.sm),
            fg,
        );
        let kbd_r = Rect::from_min_max(
            pos2(rect.right() - 52.0, rect.top() + 5.0),
            pos2(rect.right() - 7.0, rect.bottom() - 5.0),
        );
        ui.painter().rect(
            kbd_r,
            CornerRadius::same(4),
            c.bg_hover,
            Stroke::new(1.0, c.border),
            StrokeKind::Inside,
        );
        ui.painter().text(
            kbd_r.center(),
            Align2::CENTER_CENTER,
            "Ctrl K",
            theme.typography.mono_font(10.5),
            c.text_faint,
        );
    }
    resp.on_hover_cursor(CursorIcon::PointingHand)
}

/// 5 TS3-style dropdown menus matching `client/frontend/src/menu.js`:
/// `Connections`, `Settings`, `View`, `Tools`, `Help`.
fn render_application_menubar(
    ui: &mut Ui,
    theme: &Theme,
    state: &mut UiState,
    actions: &mut Vec<UiAction>,
    auth_gate: bool,
) {
    let menu_btn = |ui: &mut Ui, label: &str| button(ui, theme, label, ButtonVariant::Ghost);

    // 1. Connections
    let conn_resp = menu_btn(ui, "Connections");
    egui::Popup::menu(&conn_resp)
        .close_behavior(PopupCloseBehavior::CloseOnClick)
        .show(|ui| {
            ui.set_min_width(196.0);
            if ui.button("Connect to server…").clicked() {
                state.show_login = true;
                actions.push(UiAction::OpenAddServer);
            }
            if !auth_gate && ui.button("Disconnect").clicked() {
                actions.push(UiAction::DisconnectCurrentTab);
            }
            if !state.login.bookmarks.is_empty() {
                ui.separator();
                ui.label(
                    egui::RichText::new("BOOKMARKS")
                        .size(theme.typography.xs)
                        .color(theme.colors.text_faint),
                );
                let bookmarks: Vec<(usize, String)> = state
                    .login
                    .bookmarks
                    .iter()
                    .enumerate()
                    .take(8)
                    .map(|(i, b)| {
                        let label = if !b.name.is_empty() {
                            sanitize_display_text(&b.name)
                        } else {
                            sanitize_display_text(&b.addr)
                        };
                        (i, label)
                    })
                    .collect();
                for (idx, label) in bookmarks {
                    if ui.button(label).clicked() {
                        state.show_login = true;
                        actions.push(UiAction::SelectBookmark(idx));
                    }
                }
            }
            ui.separator();
            if ui.button("Quit noXa").clicked() {
                actions.push(UiAction::WindowClose);
            }
        });

    // 2. Settings
    let set_resp = menu_btn(ui, "Settings");
    egui::Popup::menu(&set_resp)
        .close_behavior(PopupCloseBehavior::CloseOnClick)
        .show(|ui| {
            ui.set_min_width(196.0);
            if ui.button("Application Settings   Ctrl+,").clicked() {
                actions.push(UiAction::OpenSettings(SettingsTab::AccountIdentity));
            }
            if ui.button("Audio & Voice").clicked() {
                actions.push(UiAction::OpenSettings(SettingsTab::AudioVoice));
            }
            if ui.button("Hotkeys & Push-to-Talk").clicked() {
                actions.push(UiAction::OpenSettings(SettingsTab::HotkeysPtt));
            }
            if ui.button("Appearance & Themes").clicked() {
                actions.push(UiAction::OpenSettings(SettingsTab::AppearanceThemes));
            }
            if !auth_gate {
                ui.separator();
                let muted = state
                    .active_server()
                    .and_then(|s| s.active_call.as_ref())
                    .is_some_and(|c| c.mic_muted);
                let deaf = state
                    .active_server()
                    .and_then(|s| s.active_call.as_ref())
                    .is_some_and(|c| c.deafened);
                if menu_check_item(
                    ui,
                    theme,
                    muted,
                    if muted {
                        "Microphone Muted"
                    } else {
                        "Mute Microphone"
                    },
                )
                .clicked()
                {
                    if let Some(call) = state
                        .active_server_mut()
                        .and_then(|s| s.active_call.as_mut())
                    {
                        call.mic_muted = !call.mic_muted;
                    }
                    actions.push(UiAction::ToggleMicMute);
                }
                if menu_check_item(
                    ui,
                    theme,
                    deaf,
                    if deaf { "Deafened" } else { "Deafen Audio" },
                )
                .clicked()
                {
                    if let Some(call) = state
                        .active_server_mut()
                        .and_then(|s| s.active_call.as_mut())
                    {
                        call.deafened = !call.deafened;
                        if call.deafened {
                            call.mic_muted = true;
                        }
                    }
                    actions.push(UiAction::ToggleDeafen);
                }
            }
        });

    // 3. View
    let view_resp = menu_btn(ui, "View");
    egui::Popup::menu(&view_resp)
        .close_behavior(PopupCloseBehavior::CloseOnClick)
        .show(|ui| {
            ui.set_min_width(196.0);
            if !auth_gate {
                let details_open = state.active_server().is_some_and(|s| s.details_open);
                if menu_check_item(ui, theme, details_open, "Room Details Panel").clicked() {
                    if let Some(srv) = state.active_server_mut() {
                        srv.details_open = !srv.details_open;
                    }
                    actions.push(UiAction::ToggleDetailsPanel);
                }
                ui.separator();
            }
            if menu_check_item(ui, theme, state.compact_mode, "Compact Mode").clicked() {
                state.compact_mode = !state.compact_mode;
                actions.push(UiAction::ToggleCompactMode);
            }
            let dnd = state.settings_draft.settings.dnd_enabled;
            if menu_check_item(ui, theme, dnd, "Do Not Disturb").clicked() {
                actions.push(UiAction::ToggleDnd);
            }
            let aot = state.settings_draft.settings.always_on_top;
            if menu_check_item(ui, theme, aot, "Always on Top").clicked() {
                actions.push(UiAction::ToggleAlwaysOnTop);
            }
        });

    // 4. Tools (suppressed while auth/TOFU/rules gate is active)
    if !auth_gate {
        let tools_resp = menu_btn(ui, "Tools");
        egui::Popup::menu(&tools_resp)
            .close_behavior(PopupCloseBehavior::CloseOnClick)
            .show(|ui| {
                ui.set_min_width(196.0);
                if ui.button("Roles Manager").clicked() {
                    actions.push(UiAction::OpenAdminPanel(AdminTab::Roles));
                }
                if ui.button("Ban List & Moderation").clicked() {
                    actions.push(UiAction::OpenAdminPanel(AdminTab::Moderation));
                }
                if ui.button("Audit Log").clicked() {
                    actions.push(UiAction::OpenAdminPanel(AdminTab::AuditLog));
                }
                if ui.button("Webhooks").clicked() {
                    actions.push(UiAction::OpenAdminPanel(AdminTab::Webhooks));
                }
                if ui.button("Channel Invites").clicked() {
                    actions.push(UiAction::OpenAdminPanel(AdminTab::ChannelInvites));
                }
                ui.separator();
                if ui.button("Unified Search").clicked() {
                    actions.push(UiAction::OpenUnifiedSearch);
                }
                if ui.button("Connection Diagnostics").clicked() {
                    actions.push(UiAction::OpenVoiceDiagnostics);
                }
            });
    }

    // 5. Help
    let help_resp = menu_btn(ui, "Help");
    egui::Popup::menu(&help_resp)
        .close_behavior(PopupCloseBehavior::CloseOnClick)
        .show(|ui| {
            ui.set_min_width(196.0);
            if ui.button("Check for Updates…").clicked() {
                actions.push(UiAction::OpenUpdaterModal);
                actions.push(UiAction::CheckForUpdates);
            }
            if ui.button("Devices & Mobile Setup").clicked() {
                actions.push(UiAction::OpenSettings(SettingsTab::DevicesE2eeTrust));
            }
            ui.separator();
            if ui.button("About noXa").clicked() {
                actions.push(UiAction::OpenAbout);
            }
        });
}

/// Menu row with a vector `Icon::Check` indicator (never uses Unicode `✓` which is
/// absent from our embedded Latin font subsets).
fn menu_check_item(ui: &mut Ui, theme: &Theme, checked: bool, label: &str) -> egui::Response {
    let c = &theme.colors;
    let w = ui.available_width().max(180.0);
    let (rect, resp) = ui.allocate_exact_size(vec2(w, 26.0), Sense::click());
    resp.widget_info(|| WidgetInfo::selected(Role::CheckBox, true, checked, label));
    if ui.is_rect_visible(rect) {
        if resp.hovered() {
            ui.painter()
                .rect_filled(rect, CornerRadius::same(5), c.bg_hover);
        }
        if checked {
            let icon_r = Rect::from_center_size(
                pos2(rect.left() + 12.0, rect.center().y),
                Vec2::splat(13.0),
            );
            crate::widgets::paint_icon(ui, Icon::Check, icon_r, c.accent);
        }
        ui.painter().text(
            pos2(rect.left() + 26.0, rect.center().y),
            Align2::LEFT_CENTER,
            label,
            theme.typography.body_font(theme.typography.sm),
            if checked || resp.hovered() {
                c.text
            } else {
                c.text_dim
            },
        );
    }
    resp.on_hover_cursor(CursorIcon::PointingHand)
}
