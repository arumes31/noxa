//! Login, bookmarks, recents, guest/passkey auth, TOFU fingerprint verification,
//! and server rules acceptance screen (`login.css`).

use egui::{CornerRadius, ScrollArea, Stroke, Ui, accesskit::Role};

use crate::animations::AnimationClock;
use crate::model::{UiAction, UiState};
use crate::theme::Theme;
use crate::widgets::{
    BadgeTone, ButtonVariant, badge_pill, button, button_enabled, named_region, text_input,
    toggle_switch,
};

/// Render the login & connection onboarding screen.
pub fn render(
    ui: &mut Ui,
    theme: &Theme,
    state: &mut UiState,
    actions: &mut Vec<UiAction>,
    _anim: &AnimationClock,
) {
    let c = &theme.colors;
    ui.painter()
        .rect_filled(ui.max_rect(), CornerRadius::ZERO, c.login_bg);

    named_region(ui, "login-screen", Role::Main, "Connect to server", |ui| {
        ScrollArea::vertical().show(ui, |ui| {
            ui.vertical_centered(|ui| {
                ui.add_space(28.0);

                // Brand title
                ui.label(
                    egui::RichText::new("noXa")
                        .size(theme.typography.display)
                        .strong()
                        .color(c.login_accent),
                );
                ui.add_space(12.0);

                // Main card container
                let card_w = 430.0_f32.min((ui.available_width() - 32.0).max(280.0));
                egui::Frame::NONE
                    .fill(c.login_card)
                    .stroke(Stroke::new(1.0, c.login_border))
                    .corner_radius(CornerRadius::same(theme.radius.xl))
                    .inner_margin(egui::Margin::same(24))
                    .show(ui, |ui| {
                        ui.set_width(card_w);

                        // Active TOFU fingerprint verification gate takes priority
                        if let Some(tofu) = state.login.tofu_prompt.clone() {
                            render_tofu_card(ui, theme, &tofu, actions);
                            return;
                        }

                        // Active server rules acceptance gate
                        if state.login.rules_prompt.is_some() {
                            render_rules_card(ui, theme, state, actions);
                            return;
                        }

                        // Standard connect form
                        ui.vertical(|ui| {
                            ui.label(
                                egui::RichText::new("Server address")
                                    .size(theme.typography.sm)
                                    .color(c.text_dim),
                            );
                            text_input(
                                ui,
                                theme,
                                "login-addr",
                                &mut state.login.addr,
                                "voice.example.org:9443",
                                false,
                                "Server address",
                            );
                            ui.add_space(10.0);

                            ui.label(
                                egui::RichText::new("Nickname")
                                    .size(theme.typography.sm)
                                    .color(c.text_dim),
                            );
                            text_input(
                                ui,
                                theme,
                                "login-nick",
                                &mut state.login.nickname,
                                "Your nickname",
                                false,
                                "Nickname",
                            );
                            ui.add_space(10.0);

                            ui.label(
                                egui::RichText::new("Password (optional)")
                                    .size(theme.typography.sm)
                                    .color(c.text_dim),
                            );
                            let pwd_resp = text_input(
                                ui,
                                theme,
                                "login-password",
                                &mut state.login.password,
                                "Server or account password",
                                true,
                                "Server or account password",
                            );
                            ui.add_space(10.0);

                            // Collapsible extra options (display name, remember password, guest mode)
                            let toggle_label = if state.login.options_expanded {
                                "Hide connection options"
                            } else {
                                "More connection options"
                            };
                            if button(ui, theme, toggle_label, ButtonVariant::Ghost).clicked() {
                                state.login.options_expanded = !state.login.options_expanded;
                            }

                            if state.login.options_expanded {
                                ui.add_space(6.0);
                                ui.label(
                                    egui::RichText::new("Display name override")
                                        .size(theme.typography.sm)
                                        .color(c.text_dim),
                                );
                                text_input(
                                    ui,
                                    theme,
                                    "login-display-name",
                                    &mut state.login.display_name,
                                    "Shown in chat and voice roster",
                                    false,
                                    "Display name override",
                                );
                                ui.add_space(8.0);
                                ui.horizontal(|ui| {
                                    toggle_switch(
                                        ui,
                                        theme,
                                        &mut state.login.remember_password,
                                        "Remember password",
                                    );
                                    ui.label("Remember password locally");
                                });
                                ui.add_space(6.0);
                                ui.horizontal(|ui| {
                                    toggle_switch(
                                        ui,
                                        theme,
                                        &mut state.login.guest_mode,
                                        "Connect as guest",
                                    );
                                    ui.label("Connect as guest");
                                });
                            }

                            if let Some(prompt) = &state.login.passkey_prompt {
                                ui.add_space(10.0);
                                egui::Frame::NONE
                                    .fill(c.accent_dim)
                                    .stroke(c.accent_stroke())
                                    .corner_radius(CornerRadius::same(theme.radius.md))
                                    .inner_margin(egui::Margin::same(10))
                                    .show(ui, |ui| {
                                        ui.label(
                                            egui::RichText::new(prompt)
                                                .size(theme.typography.sm)
                                                .color(c.text),
                                        );
                                    });
                            }

                            if let Some(err) = &state.login.error {
                                ui.add_space(10.0);
                                if let Some(cat) = &state.login.error_category {
                                    badge_pill(ui, theme, cat, BadgeTone::Danger);
                                    ui.add_space(4.0);
                                }
                                ui.label(
                                    egui::RichText::new(err)
                                        .size(theme.typography.sm)
                                        .color(c.danger),
                                );
                            }

                            ui.add_space(14.0);

                            let can_connect =
                                !state.login.connecting && !state.login.addr.trim().is_empty();
                            let connect_label = if state.login.connecting {
                                "Connecting..."
                            } else {
                                "Connect"
                            };
                            let submitted_by_key = pwd_resp.lost_focus()
                                && ui.input(|i| i.key_pressed(egui::Key::Enter))
                                && can_connect;

                            ui.horizontal(|ui| {
                                if button_enabled(
                                    ui,
                                    theme,
                                    connect_label,
                                    ButtonVariant::Primary,
                                    can_connect,
                                )
                                .clicked()
                                    || submitted_by_key
                                {
                                    actions.push(UiAction::ConnectSubmit {
                                        addr: state.login.addr.trim().to_owned(),
                                        nickname: state.login.nickname.trim().to_owned(),
                                        display_name: state.login.display_name.trim().to_owned(),
                                        password: state.login.password.clone(),
                                        remember_password: state.login.remember_password,
                                        guest_mode: state.login.guest_mode,
                                    });
                                }

                                if button_enabled(
                                    ui,
                                    theme,
                                    "Sign in with Passkey",
                                    ButtonVariant::Secondary,
                                    !state.login.connecting,
                                )
                                .clicked()
                                {
                                    actions.push(UiAction::TriggerPasskeyAuth);
                                }

                                if !state.servers.is_empty()
                                    && button(ui, theme, "Back", ButtonVariant::Ghost).clicked()
                                {
                                    state.show_login = false;
                                }
                            });

                            // Saved bookmarks & recent servers
                            if !state.login.bookmarks.is_empty() {
                                ui.add_space(18.0);
                                ui.separator();
                                ui.add_space(8.0);
                                ui.label(
                                    egui::RichText::new("Saved Bookmarks")
                                        .size(theme.typography.sm)
                                        .strong()
                                        .color(c.text_dim),
                                );
                                ui.add_space(4.0);
                                let mut chosen_bm = None;
                                for (idx, bm) in state.login.bookmarks.iter().enumerate() {
                                    let text = if bm.name.is_empty() {
                                        bm.addr.clone()
                                    } else {
                                        format!("{}  —  {}", bm.name, bm.addr)
                                    };
                                    if button(ui, theme, &text, ButtonVariant::Ghost).clicked() {
                                        chosen_bm = Some(idx);
                                    }
                                }
                                if let Some(idx) = chosen_bm {
                                    if let Some(bm) = state.login.bookmarks.get(idx) {
                                        state.login.addr = bm.addr.clone();
                                        if !bm.nickname.is_empty() {
                                            state.login.nickname = bm.nickname.clone();
                                        }
                                    }
                                    actions.push(UiAction::SelectBookmark(idx));
                                }
                            }

                            if !state.login.recents.is_empty() {
                                ui.add_space(12.0);
                                ui.label(
                                    egui::RichText::new("Recent Servers")
                                        .size(theme.typography.sm)
                                        .strong()
                                        .color(c.text_dim),
                                );
                                ui.add_space(4.0);
                                let mut chosen_recent = None;
                                for (idx, rec) in state.login.recents.iter().enumerate() {
                                    let label = format!("{} ({})", rec.addr, rec.nickname);
                                    if button(ui, theme, &label, ButtonVariant::Ghost).clicked() {
                                        chosen_recent = Some(idx);
                                    }
                                }
                                if let Some(idx) = chosen_recent {
                                    if let Some(rec) = state.login.recents.get(idx) {
                                        state.login.addr = rec.addr.clone();
                                        state.login.nickname = rec.nickname.clone();
                                    }
                                    actions.push(UiAction::SelectRecentServer(idx));
                                }
                            }
                        });
                    });

                // Identity & version footnote
                ui.add_space(14.0);
                ui.horizontal(|ui| {
                    if !state.login.identity_uid_short.is_empty() {
                        ui.label(
                            egui::RichText::new(format!(
                                "Identity: {}",
                                state.login.identity_uid_short
                            ))
                            .font(theme.typography.mono_font(theme.typography.xs))
                            .color(c.text_faint),
                        );
                    }
                    if !state.login.client_version.is_empty() {
                        ui.label(
                            egui::RichText::new(&state.login.client_version)
                                .size(theme.typography.xs)
                                .color(c.text_faint),
                        );
                    }
                });
                ui.add_space(24.0);
            });
        });
    });
}

fn render_tofu_card(
    ui: &mut Ui,
    theme: &Theme,
    tofu: &crate::model::TofuPrompt,
    actions: &mut Vec<UiAction>,
) {
    let c = &theme.colors;
    let mismatch = tofu.is_mismatch();
    ui.vertical(|ui| {
        badge_pill(
            ui,
            theme,
            if mismatch {
                "CERTIFICATE CHANGED"
            } else {
                "VERIFY SERVER FINGERPRINT"
            },
            if mismatch {
                BadgeTone::Danger
            } else {
                BadgeTone::Warn
            },
        );
        ui.add_space(8.0);
        ui.label(
            egui::RichText::new(format!("Server: {}", tofu.server_addr))
                .strong()
                .color(c.text),
        );
        ui.add_space(6.0);
        ui.label(
            egui::RichText::new(if mismatch {
                "Warning: This server presented a different TLS certificate than the one previously pinned. Only accept if the server operator rotated certificates."
            } else {
                "First connection to this server. Verify the SHA-256 certificate fingerprint before trusting it."
            })
            .size(theme.typography.sm)
            .color(if mismatch { c.danger } else { c.text_dim }),
        );
        ui.add_space(8.0);
        ui.label(
            egui::RichText::new(&tofu.fingerprint)
                .font(theme.typography.mono_font(theme.typography.xs))
                .color(c.accent),
        );
        if let Some(prev) = &tofu.previous_fingerprint {
            ui.add_space(4.0);
            ui.label(
                egui::RichText::new(format!("Previous: {prev}"))
                    .font(theme.typography.mono_font(theme.typography.xs))
                    .color(c.text_faint),
            );
        }
        ui.add_space(14.0);
        ui.horizontal(|ui| {
            let accept_variant = if mismatch {
                ButtonVariant::Danger
            } else {
                ButtonVariant::Primary
            };
            if button(ui, theme, "Trust & Pin Fingerprint", accept_variant).clicked() {
                actions.push(UiAction::TofuAccept {
                    server_addr: tofu.server_addr.clone(),
                    fingerprint: tofu.fingerprint.clone(),
                });
            }
            if button(ui, theme, "Abort Connection", ButtonVariant::Secondary).clicked() {
                actions.push(UiAction::TofuReject {
                    server_addr: tofu.server_addr.clone(),
                });
            }
        });
    });
}

fn render_rules_card(ui: &mut Ui, theme: &Theme, state: &mut UiState, actions: &mut Vec<UiAction>) {
    let c = &theme.colors;
    let Some(rules) = state.login.rules_prompt.as_mut() else {
        return;
    };
    ui.vertical(|ui| {
        ui.label(
            egui::RichText::new(format!("{} — Server Rules", rules.server_name))
                .size(theme.typography.lg)
                .strong()
                .color(c.text),
        );
        ui.label(
            egui::RichText::new(format!("Version {}", rules.version))
                .size(theme.typography.xs)
                .color(c.text_faint),
        );
        ui.add_space(8.0);
        ScrollArea::vertical()
            .id_salt("server-rules-scroll")
            .max_height(220.0)
            .show(ui, |ui| {
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(&rules.rules_text)
                            .size(theme.typography.sm)
                            .color(c.text_dim),
                    )
                    .selectable(true),
                );
            });
        ui.add_space(10.0);
        ui.horizontal(|ui| {
            toggle_switch(
                ui,
                theme,
                &mut rules.accepted_checked,
                "I accept the server rules",
            );
            ui.label("I have read and accept the server rules");
        });
        ui.add_space(12.0);
        ui.horizontal(|ui| {
            if button_enabled(
                ui,
                theme,
                "Accept & Continue",
                ButtonVariant::Primary,
                rules.accepted_checked,
            )
            .clicked()
            {
                actions.push(UiAction::AcceptServerRules {
                    version: rules.version.clone(),
                });
            }
            if button(ui, theme, "Decline", ButtonVariant::Secondary).clicked() {
                actions.push(UiAction::DeclineServerRules);
            }
        });
    });
}
