//! Top-level `NoxaUiShell` orchestrating `egui::Context` frames, theme sync,
//! keyboard shortcuts, modal escape dismissal, and AccessKit landmarks.

use std::time::Duration;

use egui::{Id, Key, Modifiers, Ui};

use crate::animations::{AnimationClock, PACED_FRAME_INTERVAL_SECS};
use crate::model::{
    AccessAction, CenterViewMode, ComposerPanel, DialogState, SettingsTab, UiAction, UiState,
};
use crate::theme::{Theme, install_fonts};
use crate::views;
use crate::widgets::{ButtonVariant, button, toast_overlay};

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
    dialog_opener_focus: Option<Id>,
    pending_focus_restore: Option<Id>,
    verify_restored_focus: Option<Id>,
    last_in_login: Option<bool>,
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
            dialog_opener_focus: None,
            pending_focus_restore: None,
            verify_restored_focus: None,
            last_in_login: None,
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
        let effective_reduce_motion = s.reduce_motion || crate::theme::os_prefers_reduced_motion();
        self.clock.set_reduce_motion(effective_reduce_motion);
        crate::widgets::set_context_reduce_motion(&ctx, effective_reduce_motion);
        self.clock.advance(dt_secs);
        views::stage::begin_frame(&ctx, state);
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

        // Explicit focus handoff between Login and Connected Workspace (`A11Y-015`).
        let in_login = state.show_login || state.servers.is_empty();
        if let Some(was_in_login) = self.last_in_login
            && was_in_login != in_login
        {
            self.dialog_opener_focus = None;
            self.pending_focus_restore = None;
            self.verify_restored_focus = None;
            ctx.memory_mut(|m| {
                if let Some(fid) = m.focused() {
                    m.surrender_focus(fid);
                }
            });
            if in_login {
                state.login.focus_addr_requested = true;
            } else {
                // Move focus into the connected workspace's primary landmark control
                // right after its first frame registers `noxa-workspace-focus-fallback`
                // (`REVIEW-581.md` #11).
                self.verify_restored_focus = Some(Id::unique("login-to-workspace-handoff"));
            }
        }
        self.last_in_login = Some(in_login);

        // Dialog focus stack (`A11Y-003`): save the opener's focus ID when a modal
        // opens and surrender background focus immediately so hidden TextEdits cannot
        // consume keystrokes. When the modal closes, defer `request_focus` by ONE frame
        // so egui has already dropped the previous modal layer (otherwise egui's
        // `ignore_focus` discards requests targeting background layers on the closing
        // frame). If the opener was transient (e.g. a closed menu item), fall back to
        // a persistent landmark control after the restore frame renders.
        let dialog_open = state.dialog != DialogState::None || state.shows_pokes();
        if dialog_open && !self.last_dialog_open {
            self.pending_focus_restore = None;
            self.verify_restored_focus = None;
            ctx.memory_mut(|m| {
                self.dialog_opener_focus = m.focused();
                if let Some(fid) = self.dialog_opener_focus {
                    m.surrender_focus(fid);
                }
            });
        } else if !dialog_open && self.last_dialog_open {
            self.pending_focus_restore = self.dialog_opener_focus.take();
            self.verify_restored_focus = None;
            if self.pending_focus_restore.is_some() {
                ctx.request_repaint();
            }
        } else if !dialog_open && let Some(opener) = self.pending_focus_restore.take() {
            ctx.memory_mut(|m| m.request_focus(opener));
            self.verify_restored_focus = Some(opener);
            ctx.request_repaint();
        }
        self.last_dialog_open = dialog_open;

        // Release any mouse-owned PTT hold if the sidebar is hidden (login/auth gate)
        // or the pointer primary button was released while away.
        release_orphaned_ptt(&ctx, state, &mut actions);

        // 1. Frameless top bar (ADR-001): hidden in compact mode (`midnight.css body.compact #topbar`),
        //    36px minimal caption on standalone login, 44px in workspace.
        let show_top_bar = !state.compact_mode || state.show_login || state.servers.is_empty();
        if show_top_bar {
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
        } else if !dialog_open
            && !state.update_transition_blocking
            && state.connect_splash.is_none()
            && state.update_intro.is_none()
        {
            // Compact-mode 36px draggable caption strip with native window controls
            // plus "Exit compact mode" (`index.html #compact-exit`, Audit #2).
            egui::Panel::top("noxa-compact-exit-bar")
                .exact_size(36.0)
                .frame(egui::Frame::NONE.fill(self.theme.colors.bg_raised))
                .show(ui, |ui| {
                    let bar_rect = ui.max_rect();
                    ui.painter().hline(
                        bar_rect.left()..=bar_rect.right(),
                        bar_rect.bottom() - 0.5,
                        self.theme.colors.border_stroke(),
                    );
                    ui.horizontal_centered(|ui| {
                        ui.spacing_mut().item_spacing.x = 0.0;
                        ui.add_space(12.0);
                        let brand_resp = ui.add(
                            egui::Label::new(
                                egui::RichText::new("noXa")
                                    .size(11.2)
                                    .color(self.theme.colors.text_dim),
                            )
                            .sense(egui::Sense::click_and_drag()),
                        );
                        if brand_resp.double_clicked() {
                            state.window_maximized = !state.window_maximized;
                            actions.push(UiAction::WindowToggleMaximize);
                        } else if brand_resp.drag_started() {
                            actions.push(UiAction::WindowStartDrag);
                        }

                        let right_reserve = 264.0;
                        let drag_w = (ui.available_width() - right_reserve).max(0.0);
                        if drag_w > 0.0 {
                            let (_, drag_resp) = ui.allocate_exact_size(
                                egui::vec2(drag_w, bar_rect.height()),
                                egui::Sense::click_and_drag(),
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
                            views::top_bar::render_window_controls(
                                ui,
                                &self.theme,
                                state,
                                &mut actions,
                                bar_rect.height(),
                            );
                            ui.add_space(8.0);
                            let exit_resp = button(
                                ui,
                                &self.theme,
                                "Exit compact mode",
                                ButtonVariant::Secondary,
                            );
                            ctx.data_mut(|d| {
                                d.insert_temp(
                                    Id::unique("noxa-workspace-focus-fallback"),
                                    exit_resp.id,
                                );
                            });
                            if exit_resp.clicked() {
                                state.compact_mode = false;
                                actions.push(UiAction::ToggleCompactMode);
                            }
                        });
                    });
                });
        }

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
            // Single right-edge divider facing the center matching `midnight.css:22`.
            egui::Panel::left("noxa-sidebar")
                .default_size(self.theme.spacing.sidebar_width)
                .size_range(210.0..=420.0)
                .frame(egui::Frame::NONE.fill(self.theme.colors.bg_raised))
                .show(ui, |ui| {
                    let panel_rect = ui.max_rect();
                    views::sidebar::render(ui, &self.theme, state, &mut actions, &self.clock);
                    ui.painter().vline(
                        panel_rect.right() - 0.5,
                        panel_rect.top()..=panel_rect.bottom(),
                        self.theme.colors.border_stroke(),
                    );
                });

            // Optional right room/member details panel (single left-edge divider facing center)
            let details_open =
                !state.zen_mode && state.active_server().is_some_and(|srv| srv.details_open);
            if details_open {
                egui::Panel::right("noxa-details")
                    .default_size(self.theme.spacing.details_width)
                    .size_range(220.0..=380.0)
                    .frame(egui::Frame::NONE.fill(self.theme.colors.bg_raised))
                    .show(ui, |ui| {
                        let details_rect = ui.max_rect();
                        if conn_overlay.is_some() {
                            ui.disable();
                        }
                        views::details::render(ui, &self.theme, state, &mut actions, &self.clock);
                        if conn_overlay.is_some() {
                            ui.painter().rect_filled(
                                details_rect,
                                egui::CornerRadius::ZERO,
                                self.theme.colors.bg_raised.gamma_multiply(0.68),
                            );
                        }
                        ui.painter().vline(
                            details_rect.left() + 0.5,
                            details_rect.top()..=details_rect.bottom(),
                            self.theme.colors.border_stroke(),
                        );
                    });
            }

            // Center pane (Stage or Channel Chat / Files / Direct Messages)
            egui::CentralPanel::default()
                .frame(egui::Frame::NONE.fill(self.theme.colors.bg))
                .show(ui, |ui| {
                    if state.zen_mode {
                        ui.with_layout(egui::Layout::bottom_up(egui::Align::Center), |ui| {
                            ui.add_space(12.0);
                            let variant = ButtonVariant::Secondary;
                            if button(ui, &self.theme, "Exit zen mode", variant).clicked() {
                                state.zen_mode = false;
                            }
                        });
                        return;
                    }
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
        views::modals::render_pokes(&ctx, &self.theme, state, &mut actions);

        // 3b. Floating Private Call panel (visible globally outside Stage,
        //     suppressed while modals, connection overlays, or startup/update overlays are open)
        let conn_overlay_active = state
            .active_server()
            .is_some_and(|s| s.connection_overlay.is_some());
        if state.dialog == DialogState::None
            && !conn_overlay_active
            && !state.update_transition_blocking
            && state.connect_splash.is_none()
            && state.update_intro.is_none()
            && !state.show_login
            && !state.servers.is_empty()
        {
            views::stage::render_floating_call_panel(
                &ctx,
                &self.theme,
                state,
                &mut actions,
                &self.clock,
            );
        }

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
        let has_unread_pulse = !state.show_login
            && !state.servers.is_empty()
            && (state.unread_notifications > 0
                || state
                    .servers
                    .iter()
                    .any(|s| s.unread_count > 0 || s.has_mention));
        if (!self.clock.reduce_motion() || manual_login_play)
            && (state.has_active_animations() || has_unread_pulse)
        {
            ctx.request_repaint_after(Duration::from_secs_f64(PACED_FRAME_INTERVAL_SECS));
        } else if let Some(next_secs) = state.next_timer_repaint_secs() {
            ctx.request_repaint_after(Duration::from_secs_f32(next_secs.max(0.016)));
        }

        // If a deferred dialog-close focus restore targeted a transient widget (such as a
        // menu item that no longer exists on screen), fall back to a live landmark control.
        if !dialog_open && let Some(target) = self.verify_restored_focus.take() {
            let target_alive =
                ctx.read_response(target).is_some() && ctx.memory(|m| m.has_focus(target));
            if !target_alive {
                if in_login {
                    state.login.focus_addr_requested = true;
                } else if let Some(fallback_id) =
                    ctx.data(|d| d.get_temp::<Id>(Id::unique("noxa-workspace-focus-fallback")))
                {
                    ctx.memory_mut(|m| m.request_focus(fallback_id));
                }
                ctx.request_repaint();
            }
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
    // While capturing a hotkey (or waiting for key release right after capture) in
    // Settings -> Hotkeys & PTT, suppress workspace shortcuts so held key repeats
    // (e.g. Escape auto-repeat) cannot close Settings or discard edits.
    if state.dialog == DialogState::Settings
        && (state.settings_draft.recording_hotkey_id.is_some()
            || state.settings_draft.awaiting_hotkey_release)
    {
        return;
    }

    let (ctrl_k, ctrl_comma, ctrl_f) = ctx.input_mut(|i| {
        let k = i.consume_key(Modifiers::COMMAND, Key::K) || i.consume_key(Modifiers::CTRL, Key::K);
        let comma = i.consume_key(Modifiers::COMMAND, Key::Comma)
            || i.consume_key(Modifiers::CTRL, Key::Comma);
        let f = i.consume_key(Modifiers::COMMAND, Key::F) || i.consume_key(Modifiers::CTRL, Key::F);
        (k, comma, f)
    });
    // Taken only where it does something, so that popups and chat tools see it too.
    // The picture viewer closes with Escape by itself.
    let viewer_open = !state.zen_mode
        && state
            .active_server()
            .is_some_and(|srv| srv.link_previews.lightbox.is_some());
    let take_escape =
        || !viewer_open && ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape));

    // The poke pop-up lies above every other dialog.
    if state.shows_pokes() {
        if take_escape() {
            state.incoming_pokes.clear();
            actions.push(UiAction::DismissPokes);
        }
        return;
    }

    if state.dialog != DialogState::None && take_escape() {
        // Updater modal cannot be dismissed while actively downloading/verifying/installing (`updater.js`).
        if state.dialog == DialogState::Updater && state.updater.phase.locks_modal_close() {
            return;
        }
        // Unsaved access rules are not dropped without a question.
        if state.dialog == DialogState::ChannelAccess {
            actions.push(UiAction::ChannelAccess(AccessAction::Close));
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
            DialogState::Updater => {
                state.updater.auto_install_secs = None;
                actions.push(UiAction::CloseDialog);
            }
            DialogState::BlockedPeople
                if std::mem::take(&mut state.blocked_people_return_to_settings) =>
            {
                state.dialog = DialogState::Settings;
            }
            DialogState::DeviceLink => {
                state.dialog = crate::views::modals::device_link_closed(state);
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

    let chat_tool_open = state
        .active_server()
        .is_some_and(|s| s.attachment_view.is_some() || s.composer_panel != ComposerPanel::None);
    if state.zen_mode
        && !ctx.egui_wants_keyboard_input()
        && !egui::Popup::is_any_open(ctx)
        && take_escape()
    {
        state.zen_mode = false;
        return;
    }

    if !chat_tool_open
        && let Some(srv) = state.active_server_mut()
        && srv.center_mode == CenterViewMode::Stage
        && srv.stage_fullscreen
        && take_escape()
    {
        srv.stage_fullscreen = false;
        actions.push(UiAction::ToggleStageFullscreen);
        return;
    }

    if !chat_tool_open
        && state.compact_mode
        && !ctx.egui_wants_keyboard_input()
        && !egui::Popup::is_any_open(ctx)
        && take_escape()
    {
        state.compact_mode = false;
        actions.push(UiAction::ToggleCompactMode);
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
            UiAction::SelectServerTab(_) => {
                // Switching server tabs explicitly cancels an active connect splash (`CONN-019`).
                state.connect_splash = None;
            }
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
            UiAction::OpenNotifications => {
                state.unread_notifications = 0;
                state.dialog = DialogState::Notifications;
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
