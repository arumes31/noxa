//! Top-level `NoxaUiShell` orchestrating `egui::Context` frames, theme sync,
//! keyboard shortcuts, modal escape dismissal, and AccessKit landmarks.

use egui::{Id, Key, Modifiers, ScrollArea, Sense, Ui, accesskit::Role, vec2};

use crate::animations::AnimationClock;
use crate::model::{CenterViewMode, DialogState, SettingsTab, UiAction, UiState};
use crate::theme::{Theme, install_fonts, parse_hex_color};
use crate::views;
use crate::widgets::{
    BadgeTone, badge_pill, icon_button_sized, named_region, paint_avatar, toast_overlay,
};

/// Top-level native `egui` desktop shell for noXa.
///
/// Designed to run deterministically in headless Linux CI (directly against
/// `egui::Context::run_ui`) and inside an `eframe::App` desktop window host.
#[derive(Debug, Clone)]
pub struct NoxaUiShell {
    theme: Theme,
    clock: AnimationClock,
    fonts_installed: bool,
    applied_theme_sig: Option<(String, String, i32, String)>,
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
        let sig = (
            s.theme.clone(),
            s.accent_color.clone(),
            s.ui_font_size,
            s.ui_font.clone(),
        );
        if self.applied_theme_sig.as_ref() != Some(&sig) {
            self.theme = Theme::from_settings(s);
            self.theme.apply(&ctx);
            self.applied_theme_sig = Some(sig);
        }
        self.clock.set_reduce_motion(s.reduce_motion);
        self.clock.advance(dt_secs);
        state.tick_toasts(dt_secs);

        // Global keyboard shortcuts (Escape dismisses modals; Ctrl+K / Ctrl+, / Ctrl+F).
        handle_shortcuts(&ctx, state, &mut actions);

        // 1. Frameless top bar (ADR-001)
        egui::Panel::top("noxa-top-bar")
            .exact_size(self.theme.spacing.top_bar_height)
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
            // Left sidebar (channels, DMs, bottom voice dock)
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
                        render_details_panel(ui, &self.theme, state, &mut actions, &self.clock);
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

        // Request next repaint only when animations are active and motion is enabled.
        if !self.clock.reduce_motion() && state.has_active_animations() {
            ctx.request_repaint();
        }

        // Mirror immediate local dialog-opening actions if the host didn't intercept yet
        apply_local_navigation_actions(state, &actions);

        actions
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
        state.dialog = DialogState::None;
        actions.push(UiAction::CloseDialog);
        return;
    }

    if ctrl_k {
        state.dialog = DialogState::QuickSwitcher {
            query: String::new(),
        };
        actions.push(UiAction::OpenQuickSwitcher);
    } else if ctrl_comma {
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
                                "×",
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

            ScrollArea::vertical()
                .id_salt("details-members-scroll")
                .show(ui, |ui| {
                    egui::Frame::NONE
                        .inner_margin(egui::Margin::same(14))
                        .show(ui, |ui| {
                            if let Some(ch) = srv.active_channel() {
                                ui.label(
                                    egui::RichText::new(&ch.name)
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
                                ui.add_space(10.0);
                                ui.separator();
                                ui.add_space(8.0);
                            }

                            ui.label(
                                egui::RichText::new(format!("Members ({})", srv.members.len()))
                                    .size(theme.typography.sm)
                                    .strong()
                                    .color(c.text_dim),
                            );
                            ui.add_space(6.0);

                            for member in &srv.members {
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
                                                egui::RichText::new(&member.nickname)
                                                    .size(theme.typography.body)
                                                    .strong()
                                                    .color(c.text),
                                            );
                                            if !member.role_name.is_empty() {
                                                badge_pill(
                                                    ui,
                                                    theme,
                                                    &member.role_name,
                                                    BadgeTone::Neutral,
                                                );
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
