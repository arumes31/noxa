//! Frameless window top bar (ADR-001):
//! - Standalone login: minimal 36px native caption bar (`noXa` + drag area + `42x36` controls)
//! - Connected workspace: 44px Midnight top bar (`menu.js` 5 TS3 dropdown menus with exact
//!   210px Go popovers, scrollable server tabs with top-edge accent indicator, clickable ALPHA
//!   pill, `Search or jump to…  Ctrl K` pill, live `#voice-latency` pill, updater indicator,
//!   notifications bell with numbered `9+` badge, and `42x44` window controls).

use egui::{
    Align2, Color32, CornerRadius, CursorIcon, PopupCloseBehavior, Rect, ScrollArea, Sense, Stroke,
    StrokeKind, Ui, Vec2, WidgetInfo, accesskit::Role, pos2, scroll_area::ScrollBarVisibility,
    vec2,
};

use crate::animations::AnimationClock;
use crate::model::{
    AdminTab, ConnectionQuality, DeviceLinkAction, SettingsTab, UiAction, UiState, UpdaterPhase,
    safe_clamp_f32, sanitize_display_text,
};
use crate::theme::{Theme, rgb};
use crate::widgets::{
    ButtonVariant, Icon, button, named_region, paint_glow, paint_icon, paint_noxa_logo_image,
    window_control_button_sized,
};

/// Height of the minimal standalone login caption bar (`36px`, matching Go/Wails screenshot).
pub const LOGIN_CAPTION_HEIGHT: f32 = 36.0;

/// Age in seconds after which an unrefreshed RTT reading is marked stale (`connection-quality.js:34`).
pub const LATENCY_STALE_SECS: f64 = 15.0;

/// Render the frameless application top bar (`36px` minimal caption on standalone
/// login, `44px` full workspace chrome once connected).
pub fn render(
    ui: &mut Ui,
    theme: &Theme,
    state: &mut UiState,
    actions: &mut Vec<UiAction>,
    anim: &AnimationClock,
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
        // Minimal 36px native-style caption bar matching Go/Wails login (`window-controls.css:30`):
        // "noXa" 11.2px regular `#b5c4d1` + draggable titlebar + 42x36 window controls.
        named_region(ui, "top-bar", Role::Toolbar, "Top bar", |ui| {
            ui.horizontal_centered(|ui| {
                ui.spacing_mut().item_spacing.x = 0.0;
                ui.add_space(12.0);
                let brand_resp = ui.add(
                    egui::Label::new(
                        egui::RichText::new("noXa")
                            .font(theme.typography.body_font(11.2))
                            .color(c.text_dim),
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
    let narrow_bar = bar_rect.width() <= 1100.0;

    named_region(ui, "top-bar", Role::Toolbar, "Top bar", |ui| {
        ui.horizontal_centered(|ui| {
            ui.spacing_mut().item_spacing.x = 0.0;
            ui.add_space(12.0);

            // Original `icon-192.png` brand logo (22x22) + 8px gap + `noXa` wordmark + 20px gap
            let brand_resp = render_topbar_brand(ui, theme);
            if brand_resp.double_clicked() {
                state.window_maximized = !state.window_maximized;
                actions.push(UiAction::WindowToggleMaximize);
            } else if brand_resp.drag_started() {
                actions.push(UiAction::WindowStartDrag);
            }

            ui.add_space(if narrow_bar { 10.0 } else { 20.0 });

            // 5 TS3-style dropdown menus matching `client/frontend/src/menu.js`:
            // Connections, Settings, View, Tools, Help
            render_application_menubar(ui, theme, state, actions, auth_gate, narrow_bar);

            ui.add_space(8.0);
            // Subtle vertical divider between menubar and server tabs
            let (sep_rect, _) = ui.allocate_exact_size(vec2(1.0, 22.0), Sense::hover());
            ui.painter().vline(
                sep_rect.center().x,
                sep_rect.top()..=sep_rect.bottom(),
                c.border_stroke(),
            );
            ui.add_space(10.0);

            // Reserve deterministic right-side budget so unbounded server tabs can NEVER
            // push window controls (minimize/maximize/close) outside the viewport, and
            // progressively hide optional pills on narrow windows so tools never overlap tabs.
            let avail_after_menu = ui.available_width();
            let add_btn_reserve = 40.0;
            let min_tabs_w = if state.servers.is_empty() { 0.0 } else { 120.0 };
            let tools_gap = if narrow_bar { 5.0 } else { 9.0 };
            // Clear cached latency sample timestamps for any disconnected/reconnecting
            // tabs so reconnecting later never inherits an old stale timestamp.
            for srv in &state.servers {
                if !srv.connected || srv.reconnecting || srv.latency_ms.is_none() {
                    clear_latency_stale(ui.ctx(), &srv.tab_id);
                }
            }

            let controls_w = 126.0;
            let core_right = controls_w + 13.0 + 28.0 + tools_gap; // controls + 13px + 28px bell
            let mut right_budget = core_right;
            let has_updater = state.updater.visible;
            if has_updater {
                right_budget += 152.0;
            }
            let active_latency_info = state.active_server().and_then(|srv| {
                if srv.connected && !srv.reconnecting {
                    let now_secs = ui.ctx().input(|i| i.time);
                    let stale =
                        track_latency_stale(ui.ctx(), &srv.tab_id, srv.latency_ms, now_secs);
                    let quality = if srv.latency_ms.is_some() && !stale {
                        srv.quality()
                    } else {
                        ConnectionQuality::Unknown
                    };
                    Some((srv.latency_ms, quality, stale))
                } else {
                    None
                }
            });
            let latency_w = match active_latency_info {
                Some((Some(_), _, true)) => 124.0,
                _ => 78.0,
            };
            let show_latency = active_latency_info.is_some()
                && (avail_after_menu - right_budget - add_btn_reserve - min_tabs_w) >= latency_w;
            if show_latency {
                right_budget += latency_w + tools_gap;
            }
            let show_full_search = !auth_gate
                && !narrow_bar
                && (avail_after_menu - right_budget - add_btn_reserve - min_tabs_w) >= 216.0;
            let show_compact_search = !auth_gate
                && !show_full_search
                && (avail_after_menu - right_budget - add_btn_reserve - min_tabs_w) >= 56.0;
            if show_full_search {
                right_budget += 216.0 + tools_gap;
            } else if show_compact_search {
                right_budget += 56.0 + tools_gap;
            }
            let show_alpha = state.alpha_badge.is_some()
                && !narrow_bar
                && (avail_after_menu - right_budget - add_btn_reserve - min_tabs_w) >= 58.0;
            if show_alpha {
                right_budget += 58.0 + tools_gap;
            }

            let tabs_budget = (avail_after_menu - right_budget - add_btn_reserve).max(48.0);

            // Bounded, horizontally scrollable multi-server tab strip (`workspace.css:43-49`)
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
                                ui.spacing_mut().item_spacing.x = 4.0;
                                for (idx, srv) in state.servers.iter().enumerate() {
                                    let active =
                                        idx == state.active_server_idx && !state.show_login;
                                    let clean_label = sanitize_display_text(&srv.label);
                                    let (tab_clicked, tab_closed) = render_server_tab(
                                        ui,
                                        theme,
                                        &clean_label,
                                        srv.connected,
                                        srv.reconnecting,
                                        srv.unread_count,
                                        srv.has_mention,
                                        active,
                                        anim,
                                    );
                                    if tab_closed {
                                        close_tab = Some(idx);
                                    } else if tab_clicked {
                                        select_tab = Some(idx);
                                    }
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

            // `+` add server tab button (`style.css:2273`, `workspace.css:51`: 36x32, accent, no border)
            if render_add_tab_button(ui, theme).clicked() {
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
                ui.spacing_mut().item_spacing.x = 0.0;
                // Edge-to-edge window controls
                render_window_controls(ui, theme, state, actions, bar_rect.height());

                ui.add_space(13.0);

                // Notifications bell (`style.css:2405`: 28x28, constant `#13222c` fill,
                // `#20313e` border, radius 4, numbered `9+` cyan badge + unread pulse)
                let bell_resp = render_bell_button(ui, theme, state.unread_notifications, anim);
                ui.ctx().data_mut(|d| {
                    d.insert_temp(
                        egui::Id::unique("noxa-workspace-focus-fallback"),
                        bell_resp.id,
                    );
                });
                if bell_resp.clicked() {
                    actions.push(UiAction::OpenNotifications);
                }

                // Connection latency / quality pill (`#voice-latency`, `midnight.css:282-286`)
                // Shown whenever connected (displays "— ms" while awaiting first pong,
                // and transitions to stale after 15 s without a fresh sample).
                if show_latency && let Some((live_latency, quality, stale)) = active_latency_info {
                    ui.add_space(tools_gap);
                    if render_latency_pill(ui, theme, live_latency, quality, stale).clicked() {
                        actions.push(UiAction::OpenServerInfo);
                    }
                }

                // Update indicator button (visible text -> NO hover tooltip!)
                if state.updater.visible {
                    ui.add_space(tools_gap);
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

                // Search or jump to… [Ctrl K] pill (`#quick-switch-open`, `midnight.css:279-289`)
                if show_full_search {
                    ui.add_space(tools_gap);
                    if render_quick_switch_pill(ui, theme).clicked() {
                        actions.push(UiAction::OpenQuickSwitcher);
                    }
                } else if show_compact_search {
                    ui.add_space(tools_gap);
                    if render_compact_search_kbd(ui, theme).clicked() {
                        actions.push(UiAction::OpenQuickSwitcher);
                    }
                }

                // Clickable hollow ALPHA pill (`app-shell.css:41`, `notifications.js:432`)
                if show_alpha && let Some(badge) = &state.alpha_badge {
                    ui.add_space(tools_gap);
                    if render_alpha_pill(ui, theme, &sanitize_display_text(badge)).clicked() {
                        actions.push(UiAction::OpenAbout);
                    }
                }
            });
        });
    });
}

pub(crate) fn render_window_controls(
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

/// Render the `22x22` original embedded `icon-192.png` brand logo + `noXa` wordmark.
fn render_topbar_brand(ui: &mut Ui, theme: &Theme) -> egui::Response {
    let c = &theme.colors;
    let font = theme.typography.medium_font(14.0);
    let g_word = ui.painter().layout_no_wrap("noXa".to_owned(), font, c.text);
    let logo_sz = 22.0;
    let gap = 8.0;
    let w = logo_sz + gap + g_word.size().x;
    let h = logo_sz.max(g_word.size().y);
    let (rect, resp) = ui.allocate_exact_size(vec2(w, h), Sense::click_and_drag());
    if ui.is_rect_visible(rect) {
        let logo_rect = Rect::from_min_size(
            pos2(rect.left(), rect.center().y - logo_sz * 0.5),
            Vec2::splat(logo_sz),
        );
        paint_noxa_logo_image(ui, logo_rect, c.accent);
        let x = logo_rect.right() + gap;
        let y = rect.center().y - g_word.size().y * 0.5;
        ui.painter().galley(pos2(x, y), g_word, c.text);
    }
    resp
}

/// Server tab matching `workspace.css:43-49` & `style.css:1764,2239`:
/// - `32px` high, `min-width 120px`, `10px` horizontal padding, whole tab clickable
/// - Inactive: transparent, hover `#13222c` + `text_faint` border
/// - Active: `#0c141c` fill, `#20313e` border, 1.5px accent line on TOP edge only
/// - `8px` `#73c590` dot, `13.3px/500` text (50% opacity when offline), pill unread badge (`99+`),
///   `24x28` close button with red hover.
#[allow(clippy::too_many_arguments)]
fn render_server_tab(
    ui: &mut Ui,
    theme: &Theme,
    label: &str,
    connected: bool,
    reconnecting: bool,
    unread_count: u32,
    has_mention: bool,
    active: bool,
    anim: &AnimationClock,
) -> (bool, bool) {
    let c = &theme.colors;
    let font = theme
        .typography
        .medium_font(theme.typography.base_size * 0.95);
    let label_col = if active { c.text } else { c.text_dim };
    let label_col = if !connected {
        label_col.gamma_multiply(0.5)
    } else {
        label_col
    };
    let mut job = egui::text::LayoutJob::single_section(
        label.to_owned(),
        egui::TextFormat::simple(font, label_col),
    );
    job.wrap.max_width = 220.0;
    job.wrap.max_rows = 1;
    job.wrap.break_anywhere = true;
    let galley = ui.painter().layout_job(job);

    let badge_text = if unread_count > 0 {
        Some(if unread_count > 99 {
            "99+".to_owned()
        } else {
            unread_count.to_string()
        })
    } else {
        None
    };
    let badge_galley = badge_text.as_ref().map(|t| {
        let fg = if has_mention {
            rgb(0x06231a)
        } else {
            c.text_dim
        };
        ui.painter()
            .layout_no_wrap(t.clone(), theme.typography.mono_bold_font(10.0), fg)
    });
    let badge_w = badge_galley
        .as_ref()
        .map_or(0.0, |g| (g.size().x + 10.0).max(18.0) + 6.0);

    let close_w = 24.0;
    let content_w = 10.0 + 8.0 + 8.0 + galley.size().x.min(220.0) + badge_w + 6.0 + close_w + 4.0;
    let tab_w = content_w.clamp(120.0, 290.0);
    let (rect, resp) = ui.allocate_exact_size(vec2(tab_w, 32.0), Sense::click());
    resp.widget_info(|| WidgetInfo::selected(Role::Tab, true, active, label));

    let close_rect =
        Rect::from_center_size(pos2(rect.right() - 16.0, rect.center().y), vec2(24.0, 28.0));
    let close_resp = ui
        .interact(close_rect, resp.id.with("close"), Sense::click())
        .on_hover_cursor(CursorIcon::PointingHand)
        .on_hover_text("Disconnect and close server tab");
    close_resp
        .widget_info(|| WidgetInfo::labeled(Role::Button, true, "Disconnect and close server tab"));

    if ui.is_rect_visible(rect) {
        let hovered = resp.hovered() || close_resp.hovered();
        let dur = if anim.reduce_motion() { 0.0 } else { 0.15 };
        let active_t = ui
            .ctx()
            .animate_bool_with_time(resp.id.with("act"), active, dur);
        let hover_t = ui
            .ctx()
            .animate_bool_with_time(resp.id.with("hov"), hovered && !active, dur);
        let fill = if active_t > 0.01 {
            crate::theme::blend(c.bg_raised, c.bg_panel, active_t)
        } else if hover_t > 0.01 {
            crate::theme::blend(c.bg_raised, c.bg_hover, hover_t)
        } else {
            Color32::TRANSPARENT
        };
        let border = if active_t > 0.01 {
            c.border.gamma_multiply(active_t)
        } else if hover_t > 0.01 {
            c.text_faint.gamma_multiply(hover_t)
        } else {
            Color32::TRANSPARENT
        };
        ui.painter().rect(
            rect,
            CornerRadius::same(7),
            fill,
            Stroke::new(1.0, border),
            StrokeKind::Inside,
        );
        if resp.has_focus() {
            ui.painter().rect_stroke(
                rect.shrink(1.0),
                CornerRadius::same(7),
                Stroke::new(2.0, c.border_accent),
                StrokeKind::Inside,
            );
        }
        if close_resp.has_focus() {
            ui.painter().rect_stroke(
                close_rect.shrink(1.0),
                CornerRadius::same(4),
                Stroke::new(2.0, c.border_accent),
                StrokeKind::Inside,
            );
        }
        if active {
            // Top-edge accent line only (`workspace.css:46`)
            ui.painter().hline(
                (rect.left() + 5.0)..=(rect.right() - 5.0),
                rect.top() + 0.75,
                Stroke::new(1.5, c.accent),
            );
        }

        // 8px status dot (`#73c590` when connected)
        let dot_color = if connected {
            c.tab_online_dot
        } else if reconnecting {
            c.warn
        } else {
            c.text_faint
        };
        let dot_center = pos2(rect.left() + 14.0, rect.center().y);
        ui.painter().circle_filled(dot_center, 4.0, dot_color);

        // Label
        let text_x = rect.left() + 26.0;
        let text_y = rect.center().y - galley.size().y * 0.5;
        let label_clip = Rect::from_min_max(
            pos2(text_x, rect.top()),
            pos2(close_rect.left() - badge_w - 4.0, rect.bottom()),
        );
        ui.painter()
            .with_clip_rect(label_clip)
            .galley(pos2(text_x, text_y), galley, label_col);

        // Unread pill badge (`style.css:1764`: 10px mono 600, r8, `#13222c`; mentions `#34d9ef` / `#06231a`)
        if let Some(bg_galley) = badge_galley {
            let bw = (bg_galley.size().x + 10.0).max(18.0);
            let br = Rect::from_center_size(
                pos2(close_rect.left() - 4.0 - bw * 0.5, rect.center().y),
                vec2(bw, 17.0),
            );
            let badge_fill = if has_mention { c.accent } else { c.bg_hover };
            let badge_fg = if has_mention {
                rgb(0x06231a)
            } else {
                c.text_dim
            };
            if has_mention || unread_count > 0 {
                let pulse = anim.unread_pulse();
                let pulse_col = if has_mention { c.accent } else { c.text_dim };
                ui.painter().rect_stroke(
                    br.expand(1.5),
                    CornerRadius::same(9),
                    Stroke::new(1.5, pulse_col.gamma_multiply(pulse.glow_alpha)),
                    StrokeKind::Outside,
                );
            }
            ui.painter()
                .rect_filled(br, CornerRadius::same(8), badge_fill);
            ui.painter().galley(
                pos2(
                    br.center().x - bg_galley.size().x * 0.5,
                    br.center().y - bg_galley.size().y * 0.5,
                ),
                bg_galley,
                badge_fg,
            );
        }

        // Close button (`#8a9dad`, red on hover)
        let close_fg = if close_resp.hovered() {
            c.danger
        } else {
            c.text_faint
        };
        if close_resp.hovered() {
            ui.painter().rect_filled(
                close_rect,
                CornerRadius::same(4),
                c.danger.gamma_multiply(0.14),
            );
        }
        let x_rect = Rect::from_center_size(close_rect.center(), Vec2::splat(11.0));
        paint_icon(ui, Icon::Close, x_rect, close_fg);
    }

    let tab_clicked =
        resp.on_hover_cursor(CursorIcon::PointingHand).clicked() && !close_resp.clicked();
    (tab_clicked, close_resp.clicked())
}

fn render_add_tab_button(ui: &mut Ui, theme: &Theme) -> egui::Response {
    let c = &theme.colors;
    let (rect, resp) = ui.allocate_exact_size(vec2(36.0, 32.0), Sense::click());
    resp.widget_info(|| WidgetInfo::labeled(Role::Button, true, "Connect to another server"));
    if ui.is_rect_visible(rect) {
        if resp.hovered() || resp.has_focus() {
            ui.painter()
                .rect_filled(rect, CornerRadius::same(6), c.bg_hover);
        }
        let icon_r = Rect::from_center_size(rect.center(), Vec2::splat(14.0));
        paint_icon(ui, Icon::Plus, icon_r, c.accent);
    }
    resp.on_hover_cursor(CursorIcon::PointingHand)
        .on_hover_text("Connect to another server")
}

/// Hollow clickable `ALPHA` pill matching `app-shell.css:41`.
fn render_alpha_pill(ui: &mut Ui, theme: &Theme, label: &str) -> egui::Response {
    let c = &theme.colors;
    let font = theme.typography.medium_font(9.5);
    let galley = ui.painter().layout_no_wrap(label.to_owned(), font, c.warn);
    let w = (galley.size().x + 16.0).max(46.0);
    let (rect, resp) = ui.allocate_exact_size(vec2(w, 20.0), Sense::click());
    resp.widget_info(|| WidgetInfo::labeled(Role::Button, true, label));
    if ui.is_rect_visible(rect) {
        let fill = if resp.hovered() {
            c.bg_hover
        } else {
            Color32::TRANSPARENT
        };
        ui.painter().rect(
            rect,
            CornerRadius::same(10),
            fill,
            Stroke::new(1.0, c.border),
            StrokeKind::Inside,
        );
        if resp.has_focus() {
            ui.painter().rect_stroke(
                rect.shrink(1.0),
                CornerRadius::same(10),
                Stroke::new(2.0, c.border_accent),
                StrokeKind::Inside,
            );
        }
        ui.painter().galley(
            pos2(
                rect.center().x - galley.size().x * 0.5,
                rect.center().y - galley.size().y * 0.5,
            ),
            galley,
            c.warn,
        );
    }
    resp.on_hover_cursor(CursorIcon::PointingHand)
}

/// Notifications bell matching `style.css:2405,2040`:
/// 28x28 constant `#13222c` fill, `#20313e` border, radius 4, numbered `9+` cyan badge + unread pulse.
fn render_bell_button(
    ui: &mut Ui,
    theme: &Theme,
    unread: u32,
    anim: &AnimationClock,
) -> egui::Response {
    let c = &theme.colors;
    let tip = format!("Notifications ({unread} unread)");
    let (rect, resp) = ui.allocate_exact_size(vec2(28.0, 28.0), Sense::click());
    resp.widget_info(|| WidgetInfo::labeled(Role::Button, true, &tip));
    if ui.is_rect_visible(rect) {
        let fill = if resp.hovered() {
            c.bg_hover.lerp_to_gamma(Color32::WHITE, 0.06)
        } else {
            c.bg_hover
        };
        let border = if resp.hovered() {
            c.text_faint
        } else {
            c.border
        };
        ui.painter().rect(
            rect,
            CornerRadius::same(4),
            fill,
            Stroke::new(1.0, border),
            StrokeKind::Inside,
        );
        if resp.has_focus() {
            ui.painter().rect_stroke(
                rect.shrink(1.0),
                CornerRadius::same(4),
                Stroke::new(2.0, c.border_accent),
                StrokeKind::Inside,
            );
        }
        let icon_r = Rect::from_center_size(rect.center(), Vec2::splat(15.0));
        paint_icon(
            ui,
            Icon::Bell,
            icon_r,
            if resp.hovered() { c.text } else { c.text_dim },
        );
        if unread > 0 {
            let count_str = if unread > 9 {
                "9+".to_owned()
            } else {
                unread.to_string()
            };
            let g = ui.painter().layout_no_wrap(
                count_str,
                theme.typography.mono_bold_font(9.0),
                rgb(0x06231a),
            );
            let bw = (g.size().x + 6.0).max(14.0);
            let br =
                Rect::from_center_size(pos2(rect.right() - 2.0, rect.top() + 3.0), vec2(bw, 13.0));
            let pulse = anim.unread_pulse();
            paint_glow(
                ui,
                br.center(),
                6.5,
                4,
                c.accent.gamma_multiply(pulse.glow_alpha),
            );
            ui.painter()
                .rect_filled(br, CornerRadius::same(7), c.accent);
            ui.painter().galley(
                pos2(
                    br.center().x - g.size().x * 0.5,
                    br.center().y - g.size().y * 0.5,
                ),
                g,
                rgb(0x06231a),
            );
        }
    }
    resp.on_hover_cursor(CursorIcon::PointingHand)
        .on_hover_text(tip)
}

fn clear_latency_stale(ctx: &egui::Context, tab_id: &str) {
    let key = egui::Id::unique(("latency-sample-ts", tab_id));
    ctx.data_mut(|d| d.remove::<(u32, f64)>(key));
}

/// Track per-tab latency sample age against [`LATENCY_STALE_SECS`] (15 s) using
/// monotonic real elapsed seconds from `egui::InputState::time`.
// shortcut: refreshes timestamp on RTT value change until `ServerTabState::latency_sample_seq` lands from the parallel bridge split; upgrade once that field is added.
fn track_latency_stale(
    ctx: &egui::Context,
    tab_id: &str,
    latency_ms: Option<u32>,
    now_secs: f64,
) -> bool {
    let key = egui::Id::unique(("latency-sample-ts", tab_id));
    let Some(ms) = latency_ms else {
        ctx.data_mut(|d| d.remove::<(u32, f64)>(key));
        return false;
    };
    let last_ts = ctx.data_mut(|d| {
        let entry = d.get_temp_mut_or(key, (ms, now_secs));
        if entry.0 != ms || now_secs < entry.1 {
            entry.0 = ms;
            entry.1 = now_secs;
        }
        entry.1
    });
    let age = (now_secs - last_ts).max(0.0);
    if age >= LATENCY_STALE_SECS {
        true
    } else {
        let remaining = (LATENCY_STALE_SECS - age).max(0.05);
        ctx.request_repaint_after(std::time::Duration::from_secs_f64(remaining));
        false
    }
}

/// `#voice-latency` top-bar pill (`midnight.css:282-286`):
/// 12px mono, 7px colored dot, "— ms" while waiting, stale state after 15 s, hover fill + underline.
fn render_latency_pill(
    ui: &mut Ui,
    theme: &Theme,
    latency_ms: Option<u32>,
    quality: ConnectionQuality,
    stale: bool,
) -> egui::Response {
    let c = &theme.colors;
    let dot = if stale {
        c.text_faint
    } else {
        match quality {
            ConnectionQuality::Good => c.latency_good,
            ConnectionQuality::Fair => c.warn,
            ConnectionQuality::Poor => c.danger,
            ConnectionQuality::Unknown => c.text_faint,
        }
    };
    let base_text = match latency_ms {
        Some(ms) => format!("{ms} ms"),
        None => "— ms".to_owned(),
    };
    let visible_text = if stale && latency_ms.is_some() {
        format!("{base_text} stale")
    } else {
        base_text.clone()
    };
    let status_label = if stale { "stale" } else { quality.label() };
    let g_measure = ui.painter().layout_no_wrap(
        visible_text.clone(),
        theme.typography.mono_font(12.0),
        c.text_dim,
    );
    let w = (22.0 + g_measure.size().x + 8.0).max(64.0);
    let (rect, resp) = ui.allocate_exact_size(vec2(w, 26.0), Sense::click());
    resp.widget_info(|| {
        WidgetInfo::labeled(
            Role::Button,
            true,
            format!("Latency {base_text} ({status_label})"),
        )
    });
    if ui.is_rect_visible(rect) {
        if resp.hovered() {
            ui.painter()
                .rect_filled(rect, CornerRadius::same(4), c.bg_hover);
        }
        if resp.has_focus() {
            ui.painter().rect_stroke(
                rect.shrink(1.0),
                CornerRadius::same(4),
                Stroke::new(2.0, c.border_accent),
                StrokeKind::Inside,
            );
        }
        let dot_c = pos2(rect.left() + 10.0, rect.center().y);
        if !stale && quality != ConnectionQuality::Unknown {
            paint_glow(ui, dot_c, 3.5, 5, dot.gamma_multiply(0.45));
        }
        ui.painter().circle_filled(dot_c, 3.5, dot);
        let fg = if resp.hovered() {
            c.text
        } else if stale {
            c.text_faint
        } else {
            c.text_dim
        };
        let g = ui
            .painter()
            .layout_no_wrap(visible_text, theme.typography.mono_font(12.0), fg);
        let text_x = rect.left() + 20.0;
        let text_y = rect.center().y - g.size().y * 0.5;
        let text_w = g.size().x;
        let text_bottom = text_y + g.size().y;
        ui.painter().galley(pos2(text_x, text_y), g, fg);
        if resp.hovered() {
            ui.painter().hline(
                text_x..=(text_x + text_w),
                text_bottom,
                Stroke::new(1.0, fg),
            );
        }
    }
    resp.on_hover_cursor(CursorIcon::PointingHand)
}

/// Render the `#quick-switch-open` pill (`[🔍 Search or jump to…  Ctrl K]`) with NO tooltip (visible text).
fn render_quick_switch_pill(ui: &mut Ui, theme: &Theme) -> egui::Response {
    let c = &theme.colors;
    let label = "Search or jump to…";
    let g_lbl = ui.painter().layout_no_wrap(
        label.to_owned(),
        theme.typography.medium_font(12.0),
        c.text_dim,
    );
    let w = (30.0 + g_lbl.size().x + 56.0).max(204.0);
    let (rect, resp) = ui.allocate_exact_size(vec2(w, 30.0), Sense::click());
    resp.widget_info(|| WidgetInfo::labeled(Role::Button, true, "Search or jump to"));
    if ui.is_rect_visible(rect) {
        let hovered = resp.hovered() || resp.has_focus();
        ui.painter().rect(
            rect,
            CornerRadius::same(7),
            c.bg_panel,
            Stroke::new(1.0, c.border),
            StrokeKind::Inside,
        );
        if resp.has_focus() {
            ui.painter().rect_stroke(
                rect.expand(1.0),
                CornerRadius::same(8),
                Stroke::new(2.0, c.border_accent),
                StrokeKind::Outside,
            );
        }
        let fg = if hovered { c.text } else { c.text_dim };
        let icon_r =
            Rect::from_center_size(pos2(rect.left() + 16.0, rect.center().y), Vec2::splat(15.0));
        paint_icon(ui, Icon::Search, icon_r, c.text_faint);
        ui.painter().galley(
            pos2(rect.left() + 30.0, rect.center().y - g_lbl.size().y * 0.5),
            g_lbl,
            fg,
        );
        let kbd_r = Rect::from_min_max(
            pos2(rect.right() - 48.0, rect.top() + 5.0),
            pos2(rect.right() - 6.0, rect.bottom() - 5.0),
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

/// Compact `<= 1100px` search trigger showing only the `Ctrl K` badge (`midnight.css:289`).
fn render_compact_search_kbd(ui: &mut Ui, theme: &Theme) -> egui::Response {
    let c = &theme.colors;
    let (rect, resp) = ui.allocate_exact_size(vec2(52.0, 28.0), Sense::click());
    resp.widget_info(|| WidgetInfo::labeled(Role::Button, true, "Search or jump to (Ctrl+K)"));
    if ui.is_rect_visible(rect) {
        ui.painter().rect(
            rect,
            CornerRadius::same(5),
            if resp.hovered() {
                c.bg_hover
            } else {
                c.bg_panel
            },
            Stroke::new(1.0, c.border),
            StrokeKind::Inside,
        );
        if resp.has_focus() {
            ui.painter().rect_stroke(
                rect.shrink(1.0),
                CornerRadius::same(5),
                Stroke::new(2.0, c.border_accent),
                StrokeKind::Inside,
            );
        }
        ui.painter().text(
            rect.center(),
            Align2::CENTER_CENTER,
            "Ctrl K",
            theme.typography.mono_font(10.5),
            if resp.hovered() { c.text } else { c.text_faint },
        );
    }
    resp.on_hover_cursor(CursorIcon::PointingHand)
}

/// Go-exact menu bar trigger button (`style.css:420,2193`, `workspace.css:40`):
/// 13.3px (11.2px at <=1100px), padding 5x10 (5x6 narrow), radius 4, stays highlighted while open.
fn menu_trigger(ui: &mut Ui, theme: &Theme, label: &str, narrow: bool) -> egui::Response {
    let c = &theme.colors;
    let font_size = if narrow { 11.2 } else { 13.3 };
    let pad_x = if narrow { 6.0 } else { 10.0 };
    let font = theme.typography.body_font(font_size);
    let g = ui
        .painter()
        .layout_no_wrap(label.to_owned(), font, Color32::PLACEHOLDER);
    let desired = vec2(g.size().x + pad_x * 2.0, g.size().y + 10.0);
    let (rect, resp) = ui.allocate_exact_size(desired, Sense::click());
    resp.widget_info(|| WidgetInfo::labeled(Role::Button, true, label));
    let popup_id = egui::Popup::default_response_id(&resp);
    let is_open = egui::Popup::is_id_open(ui.ctx(), popup_id);
    if ui.is_rect_visible(rect) {
        let hot = is_open || resp.hovered() || resp.has_focus();
        if hot {
            ui.painter()
                .rect_filled(rect, CornerRadius::same(4), c.bg_hover);
        }
        let fg = if hot { c.text } else { c.text_dim };
        ui.painter().galley(
            pos2(rect.left() + pad_x, rect.center().y - g.size().y * 0.5),
            g,
            fg,
        );
    }
    resp.on_hover_cursor(CursorIcon::PointingHand)
}

/// Go-exact 210px popover menu (`style.css:431-445`, `workspace.css:41`, `midnight.css:16`):
/// `#0c141c` fill, 1px `#20313e` border, 5px radius, 5px padding, `0 12 36 #0007` shadow.
fn show_menu(trigger: &egui::Response, theme: &Theme, add: impl FnOnce(&mut Ui)) {
    let c = &theme.colors;
    egui::Popup::menu(trigger)
        .close_behavior(PopupCloseBehavior::CloseOnClick)
        .gap(4.0)
        .width(210.0)
        .frame(
            egui::Frame::NONE
                .fill(c.bg_panel)
                .stroke(c.border_stroke())
                .corner_radius(CornerRadius::same(5))
                .inner_margin(egui::Margin::same(5))
                .shadow(egui::Shadow {
                    offset: [0, 12],
                    blur: 36,
                    spread: 0,
                    color: Color32::from_black_alpha(0x77),
                }),
        )
        .show(|ui| {
            ui.spacing_mut().item_spacing = Vec2::ZERO;
            ui.set_min_width(198.0); // 210 - 2*(5 padding + 1 border)
            add(ui);
        });
}

/// Plain Go menu item row (`style.css:438-443`):
/// 13px `#b5c4d1` text, hover `#13222c` + `#edf4f8`, 6x10 padding, 5px radius, NO checkmarks or `<kbd>` badges.
fn menu_row(ui: &mut Ui, theme: &Theme, label: &str, enabled: bool) -> egui::Response {
    let c = &theme.colors;
    let font = theme
        .typography
        .body_font(theme.typography.base_size * 0.9286);
    let g = ui
        .painter()
        .layout_no_wrap(label.to_owned(), font, Color32::PLACEHOLDER);
    let want = g.size().x + 20.0;
    // `available_width()` is egui's 600px default during the sizing pass; never expand to it!
    let w = if ui.is_sizing_pass() {
        want
    } else {
        ui.available_width().max(want)
    };
    let sense = if enabled {
        Sense::click()
    } else {
        Sense::hover()
    };
    let (r, resp) = ui.allocate_exact_size(vec2(w, g.size().y + 12.0), sense);
    resp.widget_info(|| WidgetInfo::labeled(Role::MenuItem, enabled, label));
    if ui.is_rect_visible(r) {
        let hot = enabled && (resp.hovered() || resp.has_focus());
        if hot {
            ui.painter()
                .rect_filled(r, CornerRadius::same(5), c.bg_hover);
        }
        let fg = if !enabled {
            c.text_dim.gamma_multiply(0.4)
        } else if hot {
            c.text
        } else {
            c.text_dim
        };
        ui.painter().galley(r.min + vec2(10.0, 6.0), g, fg);
    }
    resp.on_hover_cursor(if enabled {
        CursorIcon::PointingHand
    } else {
        CursorIcon::NotAllowed
    })
}

/// 8px-inset 1px menu divider (`style.css:445`).
fn menu_divider(ui: &mut Ui, theme: &Theme) {
    let w = if ui.is_sizing_pass() {
        0.0
    } else {
        ui.available_width()
    };
    let (r, _) = ui.allocate_exact_size(vec2(w, 11.0), Sense::hover());
    if ui.is_rect_visible(r) && r.width() > 16.0 {
        ui.painter().hline(
            (r.left() + 8.0)..=(r.right() - 8.0),
            r.center().y,
            theme.colors.border_stroke(),
        );
    }
}

/// 10px uppercase muted section heading inside dropdowns (`style.css:1789`).
fn menu_section_label(ui: &mut Ui, theme: &Theme, label: &str) {
    let c = &theme.colors;
    let font = theme.typography.semibold_font(10.0);
    let g = ui
        .painter()
        .layout_no_wrap(label.to_ascii_uppercase(), font, c.text_faint);
    let want = g.size().x + 20.0;
    let w = if ui.is_sizing_pass() {
        want
    } else {
        ui.available_width().max(want)
    };
    let (r, _) = ui.allocate_exact_size(vec2(w, g.size().y + 6.0), Sense::hover());
    if ui.is_rect_visible(r) {
        ui.painter()
            .galley(r.min + vec2(10.0, 4.0), g, c.text_faint);
    }
}

/// 5 TS3-style dropdown menus matching `client/frontend/src/menu.js`:
/// `Connections`, `Settings`, `View`, `Tools`, `Help`.
fn render_application_menubar(
    ui: &mut Ui,
    theme: &Theme,
    state: &mut UiState,
    actions: &mut Vec<UiAction>,
    auth_gate: bool,
    narrow: bool,
) {
    ui.spacing_mut().item_spacing.x = 2.0;

    // 1. Connections
    let conn_resp = menu_trigger(ui, theme, "Connections", narrow);
    show_menu(&conn_resp, theme, |ui| {
        if menu_row(ui, theme, "Connect to server…", true).clicked() {
            state.show_login = true;
            actions.push(UiAction::OpenAddServer);
        }
        if !auth_gate && menu_row(ui, theme, "Disconnect", true).clicked() {
            actions.push(UiAction::DisconnectCurrentTab);
        }
        if !auth_gate && menu_row(ui, theme, "PWA / Mobile login…", true).clicked() {
            actions.push(UiAction::DeviceLink(DeviceLinkAction::Open));
        }
        if !state.login.bookmarks.is_empty() {
            menu_divider(ui, theme);
            menu_section_label(ui, theme, "Bookmarks");
            let bookmarks: Vec<(usize, String)> = state
                .login
                .bookmarks
                .iter()
                .enumerate()
                .take(12)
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
                if menu_row(ui, theme, &label, true).clicked() {
                    state.show_login = true;
                    actions.push(UiAction::SelectBookmark(idx));
                }
            }
        }
        menu_divider(ui, theme);
        if menu_row(ui, theme, "Quit noXa", true).clicked() {
            actions.push(UiAction::Quit);
        }
    });

    // 2. Settings
    let set_resp = menu_trigger(ui, theme, "Settings", narrow);
    show_menu(&set_resp, theme, |ui| {
        if menu_row(ui, theme, "Settings…", true).clicked() {
            actions.push(UiAction::OpenSettings(SettingsTab::AccountIdentity));
        }
        if menu_row(ui, theme, "Audio & Voice…", true).clicked() {
            actions.push(UiAction::OpenSettings(SettingsTab::AudioVoice));
        }
        if menu_row(ui, theme, "Hotkeys & Push-to-Talk…", true).clicked() {
            actions.push(UiAction::OpenSettings(SettingsTab::HotkeysPtt));
        }
        if menu_row(ui, theme, "Appearance & Themes…", true).clicked() {
            actions.push(UiAction::OpenSettings(SettingsTab::AppearanceThemes));
        }
        if !auth_gate {
            menu_divider(ui, theme);
            if menu_row(ui, theme, "Set status…", true).clicked() {
                actions.push(UiAction::OpenStatusDialog);
            }
            let muted = state
                .active_server()
                .and_then(|s| s.active_call.as_ref())
                .is_some_and(|c| c.mic_muted);
            let deaf = state
                .active_server()
                .and_then(|s| s.active_call.as_ref())
                .is_some_and(|c| c.deafened);
            if menu_row(
                ui,
                theme,
                if muted {
                    "Unmute microphone"
                } else {
                    "Toggle mute"
                },
                true,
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
            if menu_row(
                ui,
                theme,
                if deaf {
                    "Undeafen audio"
                } else {
                    "Toggle deafen"
                },
                true,
            )
            .clicked()
            {
                if let Some(call) = state
                    .active_server_mut()
                    .and_then(|s| s.active_call.as_mut())
                {
                    call.deafened = !call.deafened;
                }
                actions.push(UiAction::ToggleDeafen);
            }
        }
    });

    // 3. View
    let view_resp = menu_trigger(ui, theme, "View", narrow);
    show_menu(&view_resp, theme, |ui| {
        if !auth_gate {
            let details_open = state.active_server().is_some_and(|s| s.details_open);
            if menu_row(
                ui,
                theme,
                if details_open {
                    "Hide room details"
                } else {
                    "Show room details"
                },
                true,
            )
            .clicked()
            {
                if let Some(srv) = state.active_server_mut() {
                    srv.details_open = !srv.details_open;
                }
                actions.push(UiAction::ToggleDetailsPanel);
            }
            menu_divider(ui, theme);
        }
        if menu_row(
            ui,
            theme,
            if state.compact_mode {
                "Exit compact mode"
            } else {
                "Compact mode"
            },
            true,
        )
        .clicked()
        {
            state.compact_mode = !state.compact_mode;
            actions.push(UiAction::ToggleCompactMode);
        }
        let zen = if state.zen_mode {
            "Exit zen mode"
        } else {
            "Zen mode"
        };
        if menu_row(ui, theme, zen, true).clicked() {
            state.zen_mode = !state.zen_mode;
        }
        let dnd = state.settings_draft.settings.dnd_enabled;
        if menu_row(
            ui,
            theme,
            if dnd {
                "Disable Do Not Disturb"
            } else {
                "Do Not Disturb"
            },
            true,
        )
        .clicked()
        {
            actions.push(UiAction::ToggleDnd);
        }
        let aot = state.settings_draft.settings.always_on_top;
        if menu_row(
            ui,
            theme,
            if aot {
                "Disable Always on Top"
            } else {
                "Always on Top"
            },
            true,
        )
        .clicked()
        {
            actions.push(UiAction::ToggleAlwaysOnTop);
        }
    });

    // 4. Tools (suppressed while auth/TOFU/rules gate is active)
    if !auth_gate {
        let tools_resp = menu_trigger(ui, theme, "Tools", narrow);
        show_menu(&tools_resp, theme, |ui| {
            if menu_row(ui, theme, "Roles Manager…", true).clicked() {
                actions.push(UiAction::OpenAdminPanel(AdminTab::Roles));
            }
            if menu_row(ui, theme, "Ban List & Moderation…", true).clicked() {
                actions.push(UiAction::OpenAdminPanel(AdminTab::Moderation));
            }
            if menu_row(ui, theme, "Audit Log…", true).clicked() {
                actions.push(UiAction::OpenAdminPanel(AdminTab::AuditLog));
            }
            if menu_row(ui, theme, "Webhooks…", true).clicked() {
                actions.push(UiAction::OpenAdminPanel(AdminTab::Webhooks));
            }
            if menu_row(ui, theme, "Channel Invites…", true).clicked() {
                actions.push(UiAction::OpenAdminPanel(AdminTab::ChannelInvites));
            }
            menu_divider(ui, theme);
            if menu_row(ui, theme, "Unified Search…", true).clicked() {
                actions.push(UiAction::OpenUnifiedSearch);
            }
            if menu_row(ui, theme, "Server information…", true).clicked() {
                actions.push(UiAction::OpenServerInfo);
            }
        });
    }

    // 5. Help
    let help_resp = menu_trigger(ui, theme, "Help", narrow);
    show_menu(&help_resp, theme, |ui| {
        if menu_row(ui, theme, "Check for Updates…", true).clicked() {
            actions.push(UiAction::OpenUpdaterModal);
            actions.push(UiAction::CheckForUpdates);
        }
        if menu_row(ui, theme, "Devices & Mobile Setup…", true).clicked() {
            actions.push(UiAction::OpenSettings(SettingsTab::DevicesE2eeTrust));
        }
        menu_divider(ui, theme);
        if menu_row(ui, theme, "About noXa", true).clicked() {
            actions.push(UiAction::OpenAbout);
        }
    });
}
