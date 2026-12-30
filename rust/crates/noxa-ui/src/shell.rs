//! Top-level `NoxaUiShell` orchestrating `egui::Context` frames, theme sync,
//! keyboard shortcuts, modal escape dismissal, and AccessKit landmarks.

use std::time::Duration;

use egui::{Id, Key, Modifiers, ScrollArea, Sense, Ui, accesskit::Role, vec2};

use crate::animations::{AnimationClock, PACED_FRAME_INTERVAL_SECS};
use crate::model::{
    CenterViewMode, DialogState, SettingsTab, UiAction, UiState, sanitize_display_text,
};
use crate::theme::{Theme, install_fonts, parse_hex_color};
use crate::views;
use crate::widgets::{
    BadgeTone, Icon, badge_pill, icon_button_sized, named_region, paint_avatar, toast_overlay,
};

type ThemeCacheSignature = (String, String, i32, String, i32, i32);

/// Top-level native `egui` desktop shell for noXa.
///
/// Designed to run deterministically in headless Linux CI (directly against
/// `egui::Context::run_ui`) and inside an `eframe::App` desktop window host.
#[derive(Debug, Clone)]
pub struct NoxaUiShell {
    theme: Theme,
    clock: AnimationClock,
    fonts_installed: bool,
    applied_theme_sig: Option<ThemeCacheSignature>,
    last_dialog_open: bool,
}

impl Default for NoxaUiShell {
    fn default() -> Self {
        Self::new(Theme::default())
    }
}

impl NoxaUiShell {
    /// Create a new shell initialized with the given design-system theme.
    pub fn new(theme: Theme) -> Self {
        Self {
            theme,
            clock: AnimationClock::new(false),
            fonts_installed: false,
            applied_theme_sig: None,
            last_dialog_open: false,
        }
    }

    /// Borrow the active resolved design-system theme.
    pub const fn theme(&self) -> &Theme {
        &self.theme
    }

    /// Borrow the deterministic animation clock.
    pub const fn clock(&self) -> &AnimationClock {
        &self.clock
    }

    /// Render one complete UI frame into `ctx` and return all emitted `UiAction`s.
    ///
    /// Host adapters holding only `&egui::Context` call this once per frame;
    /// callers inside `eframe::App::ui` or `ctx.run_ui` can call [`Self::render_ui`]
    /// directly on the root `&mut egui::Ui`.
    pub fn render(
        &mut self,
        ctx: &egui::Context,
        state: &mut UiState,
        dt_secs: f32,
    ) -> Vec<UiAction> {
        let screen = ctx.content_rect();
        let mut actions = Vec::new();
        egui::Area::new(Id::unique("noxa-shell-root"))
            .order(egui::Order::Background)
            .fixed_pos(screen.min)
            .default_size(screen.size())
            .constrain(false)
            .interactable(true)
            .show(ctx, |ui| {
                ui.set_min_size(screen.size());
                ui.set_max_size(screen.size());
                actions = self.render_ui(ui, state, dt_secs);
            });
        actions
    }

    /// Render one complete UI frame into a root `&mut egui::Ui` and return emitted `UiAction`s.
    pub fn render_ui(&mut self, ui: &mut Ui, state: &mut UiState, dt_secs: f32) -> Vec<UiAction> {
        let ctx = ui.ctx().clone();
        let mut actions = Vec::new();

        // Install bundled local fonts (`Outfit` + `JetBrains Mono`) once.
        if !self.fonts_installed {
            install_fonts(&ctx);
            self.fonts_installed = true;
        }

        // Sync theme and reduced-motion preference from settings draft.
        let s = &state.settings_draft.settings;
        let sig: ThemeCacheSignature = (
            s.theme.clone(),
            s.accent_color.clone(),
            s.ui_font_size,
            s.ui_font.clone(),
            s.sidebar_width,
            s.details_width,
        );
        if self.applied_theme_sig.as_ref() != Some(&sig) {
            self.theme = Theme::from_settings(s);
            self.theme.apply(&ctx);
            self.applied_theme_sig = Some(sig);
        }
        self.clock.set_reduce_motion(s.reduce_motion);
        crate::widgets::set_context_reduce_motion(&ctx, s.reduce_motion);
        self.clock.advance(dt_secs);
        state.tick_toasts(dt_secs);
        if state.tick_overlays(dt_secs, self.clock.reduce_motion()) {
            actions.push(UiAction::DismissUpdateIntro);
        }

        // Intercept full-screen splash/intro dismiss clicks/keys BEFORE underlying
        // login/workspace widgets can process them.
        views::overlays::handle_fullscreen_overlay_dismiss_input(
            &ctx,
            state,
            &mut actions,
            self.clock.reduce_motion(),
        );

        // Global keyboard shortcuts (Escape dismisses modals; Ctrl+K / Ctrl+, / Ctrl+F).
        if !state.update_transition_blocking {
            handle_shortcuts(&ctx, state, &mut actions);
        }

        // If a dialog just opened (via shortcut or state mutation), immediately
        // surrender any background widget focus so underlying TextEdits cannot
        // consume keystrokes or Enter on the opening frame before egui's modal
        // layer locks interaction.
        let dialog_open = state.dialog != DialogState::None;
        if dialog_open && !self.last_dialog_open {
            ctx.memory_mut(|m| {
                if let Some(fid) = m.focused() {
                    m.surrender_focus(fid);
                }
            });
        }
        self.last_dialog_open = dialog_open;

        // Release any mouse-owned PTT hold if the sidebar is hidden (login/auth gate)
        // or the pointer primary button was released while away.
        release_orphaned_ptt(&ctx, state, &mut actions);

        // 1. Frameless top bar (ADR-001): 36px minimal caption on standalone login, 44px in workspace
        let top_bar_h = if state.servers.is_empty() {
            views::top_bar::LOGIN_CAPTION_HEIGHT
        } else {
            self.theme.spacing.top_bar_height
        };
        egui::Panel::top("noxa-top-bar")
            .exact_size(top_bar_h)
            .frame(egui::Frame::NONE.fill(self.theme.colors.bg_raised))
            .show(ui, |ui| {
                views::top_bar::render(ui, &self.theme, state, &mut actions, &self.clock);
            });

        // 2. Main workspace vs Login screen
        if state.show_login || state.servers.is_empty() {
            egui::CentralPanel::default()
                .frame(egui::Frame::NONE.fill(self.theme.colors.login_bg))
                .show(ui, |ui| {
                    views::login::render(ui, &self.theme, state, &mut actions, &self.clock);
                });
        } else {
            let conn_overlay = state
                .active_server()
                .and_then(|srv| srv.connection_overlay.clone());

            // Left sidebar (channels, DMs, bottom voice dock; renders connection overlay
            // strictly over the disabled channel/DM region above the voice dock).
            egui::Panel::left("noxa-sidebar")
                .default_size(self.theme.spacing.sidebar_width)
                .size_range(210.0..=420.0)
                .frame(
                    egui::Frame::NONE
                        .fill(self.theme.colors.bg_raised)
                        .stroke(self.theme.colors.border_stroke()),
                )
                .show(ui, |ui| {
                    views::sidebar::render(ui, &self.theme, state, &mut actions, &self.clock);
                });

            // Optional right room/member details panel
            let details_open = state.active_server().is_some_and(|srv| srv.details_open);
            if details_open {
                egui::Panel::right("noxa-details")
                    .default_size(self.theme.spacing.details_width)
                    .size_range(220.0..=380.0)
                    .frame(
                        egui::Frame::NONE
                            .fill(self.theme.colors.bg_raised)
                            .stroke(self.theme.colors.border_stroke()),
                    )
                    .show(ui, |ui| {
                        let details_rect = ui.max_rect();
                        if conn_overlay.is_some() {
                            ui.disable();
                        }
                        render_details_panel(ui, &self.theme, state, &mut actions, &self.clock);
                        if conn_overlay.is_some() {
                            ui.painter().rect_filled(
                                details_rect,
                                egui::CornerRadius::ZERO,
                                self.theme.colors.bg_raised.gamma_multiply(0.68),
                            );
                        }
                    });
            }

            // Center pane (Stage or Channel Chat / Files / Direct Messages)
            egui::CentralPanel::default()
                .frame(egui::Frame::NONE.fill(self.theme.colors.bg))
                .show(ui, |ui| {
                    let is_stage = state
                        .active_server()
                        .is_some_and(|srv| srv.center_mode == CenterViewMode::Stage);
                    if is_stage {
                        views::stage::render(ui, &self.theme, state, &mut actions, &self.clock);
                    } else {
                        views::chat::render(ui, &self.theme, state, &mut actions, &self.clock);
                    }
                });
        }

        // 3. Active modal overlay
        views::modals::render(&ctx, &self.theme, state, &mut actions, &self.clock);

        // 4. Floating toast overlay
        let dismissed = toast_overlay(&ctx, &self.theme, &state.toasts, &self.clock);
        for id in dismissed {
            if let Some(t) = state.toasts.iter_mut().find(|t| t.id == id) {
                t.dismissing = true;
            }
            actions.push(UiAction::DismissToast(id));
        }

        // 5. Full-screen animated overlays: C04 Connect Splash, C20 Post-Update Intro,
        //    and "Completing update…" startup transition blocker.
        views::overlays::render_connect_splash(&ctx, &self.theme, state, &self.clock);
        views::overlays::render_update_intro(&ctx, &self.theme, state, &mut actions, &self.clock);
        views::overlays::render_update_transition_blocker(&ctx, &self.theme, state, &self.clock);

        // Schedule paced ambient repaints (30 FPS) when animations are active
        // (including explicit user Play override on login aurora even under reduce_motion),
        // and ALWAYS schedule timer-driven wakeups for toasts / updater countdowns.
        let manual_login_play = (state.show_login || state.servers.is_empty())
            && !state.login.motion_paused
            && matches!(
                crate::theme::ThemeId::from_setting(&state.settings_draft.settings.theme),
                crate::theme::ThemeId::Midnight
                    | crate::theme::ThemeId::ArcticDark
                    | crate::theme::ThemeId::ConsoleDark
            );
        if (!self.clock.reduce_motion() || manual_login_play) && state.has_active_animations() {
            ctx.request_repaint_after(Duration::from_secs_f64(PACED_FRAME_INTERVAL_SECS));
        } else if let Some(next_secs) = state.next_timer_repaint_secs() {
            ctx.request_repaint_after(Duration::from_secs_f32(next_secs.max(0.016)));
        }

        // Mirror immediate local dialog-opening actions if the host didn't intercept yet
        apply_local_navigation_actions(state, &actions);

        actions
    }
}

fn release_orphaned_ptt(ctx: &egui::Context, state: &mut UiState, actions: &mut Vec<UiAction>) {
    let primary_down = ctx.input(|i| i.pointer.primary_down());
    let sidebar_hidden = state.show_login || state.servers.is_empty();
    for (idx, srv) in state.servers.iter_mut().enumerate() {
        let ptt_id = Id::unique(("ptt-pointer-owned", srv.tab_id.as_str()));
        let owned = ctx.data(|d| d.get_temp::<bool>(ptt_id).unwrap_or(false));
        if !owned {
            continue;
        }
        let is_active_tab = !sidebar_hidden && idx == state.active_server_idx;
        let connected = srv.active_call.is_some();
        if !primary_down || !is_active_tab || !connected {
            ctx.data_mut(|d| d.insert_temp(ptt_id, false));
            if let Some(call) = srv.active_call.as_mut()
                && call.ptt_active
            {
                call.ptt_active = false;
                actions.push(UiAction::SetPttActive(false));
            }
        }
    }
}

fn handle_shortcuts(ctx: &egui::Context, state: &mut UiState, actions: &mut Vec<UiAction>) {
    let (escape, ctrl_k, ctrl_comma, ctrl_f) = ctx.input_mut(|i| {
        let esc = i.consume_key(Modifiers::NONE, Key::Escape);
        let k = i.consume_key(Modifiers::COMMAND, Key::K) || i.consume_key(Modifiers::CTRL, Key::K);
        let comma = i.consume_key(Modifiers::COMMAND, Key::Comma)
            || i.consume_key(Modifiers::CTRL, Key::Comma);
        let f = i.consume_key(Modifiers::COMMAND, Key::F) || i.consume_key(Modifiers::CTRL, Key::F);
        (esc, k, comma, f)
    });

    if escape && state.dialog != DialogState::None {
        // Updater modal cannot be dismissed while actively downloading/verifying/installing (`updater.js`).
        if state.dialog == DialogState::Updater && state.updater.phase.locks_modal_close() {
            return;
        }
        let prev = std::mem::replace(&mut state.dialog, DialogState::None);
        match prev {
            DialogState::Confirm(cfg) => {
                actions.push(UiAction::ConfirmDialogResult {
                    id: cfg.id,
                    confirmed: false,
                });
            }
            DialogState::Settings => {
                state.settings_draft.cancel_edit();
                actions.push(UiAction::CloseDialog);
            }
            _ => {
                actions.push(UiAction::CloseDialog);
            }
        }
        return;
    }

    // Suppress workspace shortcuts while login/TOFU/rules gate or another modal is active.
    if state.is_auth_gate_active() || state.dialog != DialogState::None {
        return;
    }

    if ctrl_k {
        state.dialog = DialogState::QuickSwitcher {
            query: String::new(),
        };
        actions.push(UiAction::OpenQuickSwitcher);
    } else if ctrl_comma {
        state.settings_draft.begin_edit();
        state.dialog = DialogState::Settings;
        actions.push(UiAction::OpenSettings(SettingsTab::AccountIdentity));
    } else if ctrl_f && let Some(srv) = state.active_server_mut() {
        srv.chat_search_open = true;
    }
}

fn apply_local_navigation_actions(state: &mut UiState, actions: &[UiAction]) {
    for act in actions {
        match act {
            UiAction::OpenSettings(tab) => {
                state.settings_draft.begin_edit();
                state.settings_draft.active_tab = *tab;
                state.dialog = DialogState::Settings;
            }
            UiAction::OpenAdminPanel(tab) => {
                state.admin_panel.active_tab = *tab;
                state.dialog = DialogState::Admin;
            }
            UiAction::OpenUnifiedSearch => {
                state.dialog = DialogState::UnifiedSearch;
            }
            UiAction::OpenQuickSwitcher => {
                if !matches!(state.dialog, DialogState::QuickSwitcher { .. }) {
                    state.dialog = DialogState::QuickSwitcher {
                        query: String::new(),
                    };
                }
            }
            UiAction::OpenUpdaterModal => {
                state.dialog = DialogState::Updater;
            }
            UiAction::OpenAbout => {
                state.dialog = DialogState::About;
            }
            UiAction::OpenVoiceDiagnostics => {
                state.settings_draft.begin_edit();
                state.settings_draft.active_tab = SettingsTab::NetworkDiagnostics;
                state.dialog = DialogState::Settings;
            }
            _ => {}
        }
    }
}

fn render_details_panel(
    ui: &mut Ui,
    theme: &Theme,
    state: &mut UiState,
    actions: &mut Vec<UiAction>,
    anim: &AnimationClock,
) {
    let c = &theme.colors;
    let Some(srv) = state.active_server_mut() else {
        return;
    };

    named_region(
        ui,
        "room-details",
        Role::Complementary,
        "Room details",
        |ui| {
            egui::Frame::NONE
                .inner_margin(egui::Margin::symmetric(14, 10))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(
                            egui::RichText::new("Room Details")
                                .size(theme.typography.md)
                                .strong()
                                .color(c.text),
                        );
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if icon_button_sized(
                                ui,
                                theme,
                                Icon::Close,
                                "Close room details",
                                vec2(26.0, 26.0),
                                false,
                                false,
                            )
                            .clicked()
                            {
                                srv.details_open = false;
                                actions.push(UiAction::ToggleDetailsPanel);
                            }
                        });
                    });
                });

            ui.separator();

            egui::Frame::NONE
                .inner_margin(egui::Margin::symmetric(14, 10))
                .show(ui, |ui| {
                    if let Some(ch) = srv.active_channel() {
                        let ch_name = sanitize_display_text(&ch.name);
                        ui.label(
                            egui::RichText::new(ch_name)
                                .size(theme.typography.lg)
                                .strong()
                                .color(c.text),
                        );
                        if !ch.topic.is_empty() {
                            ui.label(
                                egui::RichText::new(&ch.topic)
                                    .size(theme.typography.sm)
                                    .color(c.text_dim),
                            );
                        }
                        ui.add_space(8.0);
                        ui.separator();
                        ui.add_space(6.0);
                    }

                    ui.label(
                        egui::RichText::new(format!("Members ({})", srv.members.len()))
                            .size(theme.typography.sm)
                            .strong()
                            .color(c.text_dim),
                    );
                });

            // Virtualized member list for large servers.
            ScrollArea::vertical()
                .id_salt("details-members-scroll")
                .auto_shrink([false, false])
                .show_rows(ui, 42.0, srv.members.len(), |ui, row_range| {
                    egui::Frame::NONE
                        .inner_margin(egui::Margin::symmetric(14, 4))
                        .show(ui, |ui| {
                            for idx in row_range {
                                let member = &srv.members[idx];
                                let nick = sanitize_display_text(&member.nickname);
                                ui.horizontal(|ui| {
                                    let (av_rect, _) =
                                        ui.allocate_exact_size(vec2(32.0, 32.0), Sense::hover());
                                    let fill = parse_hex_color(&member.avatar_color_hex)
                                        .unwrap_or(c.text_faint);
                                    paint_avatar(
                                        ui,
                                        theme,
                                        av_rect.center(),
                                        14.0,
                                        fill,
                                        &member.avatar_initials,
                                        member.speaking.then_some(anim),
                                    );
                                    ui.vertical(|ui| {
                                        ui.horizontal(|ui| {
                                            ui.label(
                                                egui::RichText::new(nick)
                                                    .size(theme.typography.body)
                                                    .strong()
                                                    .color(c.text),
                                            );
                                            if !member.role_name.is_empty() {
                                                let role = sanitize_display_text(&member.role_name);
                                                badge_pill(ui, theme, &role, BadgeTone::Neutral);
                                            }
                                        });
                                        let status = if member.deafened {
                                            "Deafened"
                                        } else if member.muted {
                                            "Microphone muted"
                                        } else if member.voice_channel_id > 0 {
                                            "In voice"
                                        } else {
                                            "Online"
                                        };
                                        ui.label(
                                            egui::RichText::new(status)
                                                .size(theme.typography.xs)
                                                .color(if member.speaking {
                                                    c.accent
                                                } else {
                                                    c.text_faint
                                                }),
                                        );
                                    });
                                });
                                ui.add_space(4.0);
                            }
                        });
                });
        },
    );
}
