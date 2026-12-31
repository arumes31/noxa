//! Channel header, center tabs, inline search bar, announcement and recording banner.

use egui::{
    Color32, CornerRadius, CursorIcon, PopupCloseBehavior, Rect, Sense, Stroke, StrokeKind, Ui,
    Vec2, WidgetInfo, accesskit::Role, pos2, vec2,
};

use crate::model::{
    AdminTab, CenterViewMode, ComposerScope, ServerTabState, UiAction, sanitize_display_text,
};
use crate::theme::Theme;
use crate::widgets::{
    BadgeTone, ButtonVariant, Icon, badge_pill, button, icon_button, icon_button_sized, paint_icon,
    search_input,
};

/// Midnight channel header (`#chat-head`, `workspace.css:99-112`, `midnight.css:36-37`):
/// 76px min height, plain 19.6px/650 name (no `#` prefix), 13px topic with tooltip,
/// `{n} in voice` plain label, Go action order (`details`, `search`, `•••`), painted 1px border.
pub(super) fn render_channel_header(
    ui: &mut Ui,
    theme: &Theme,
    srv: &mut ServerTabState,
    actions: &mut Vec<UiAction>,
) {
    let c = &theme.colors;
    let active_ch_id = srv.active_channel_id;
    let voice_count_ch = if srv.voice_channel_id > 0 {
        srv.voice_channel_id
    } else {
        active_ch_id
    };
    let voice_member_count = srv
        .members
        .iter()
        .filter(|m| m.voice_channel_id == voice_count_ch && voice_count_ch > 0)
        .count();

    let frame = egui::Frame::NONE
        .inner_margin(egui::Margin::symmetric(20, 14))
        .show(ui, |ui| {
            ui.allocate_ui(vec2(ui.available_width(), 48.0), |ui| {
                ui.horizontal_centered(|ui| {
                    let (title, raw_name, topic, slow_mode, is_recording) =
                        match srv.active_channel() {
                            Some(ch) => {
                                let safe = sanitize_display_text(&ch.name);
                                (
                                    safe.clone(),
                                    safe,
                                    sanitize_display_text(&ch.topic),
                                    ch.slow_mode_secs,
                                    ch.recording,
                                )
                            }
                            None => (
                                "Lobby".to_owned(),
                                "Lobby".to_owned(),
                                String::new(),
                                0,
                                false,
                            ),
                        };

                    let right_reserve = 220.0;
                    let left_w = (ui.available_width() - right_reserve).max(100.0);
                    ui.allocate_ui(vec2(left_w, 44.0), |ui| {
                        ui.vertical(|ui| {
                            ui.spacing_mut().item_spacing.y = 4.0;
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 8.0;
                                ui.add(
                                    egui::Label::new(
                                        egui::RichText::new(&title)
                                            .font(theme.typography.semibold_font(19.6))
                                            .color(c.text),
                                    )
                                    .truncate(),
                                );
                                if slow_mode > 0 {
                                    let label = format!("{slow_mode}s slow");
                                    let g = ui.painter().layout_no_wrap(
                                        label,
                                        theme.typography.mono_font(10.0),
                                        c.warn,
                                    );
                                    let (r, _) = ui.allocate_exact_size(
                                        vec2(g.size().x + 14.0, 18.0),
                                        Sense::hover(),
                                    );
                                    ui.painter().rect(
                                        r,
                                        CornerRadius::same(9),
                                        c.warn.gamma_multiply(0.14),
                                        Stroke::new(1.0, c.warn.gamma_multiply(0.30)),
                                        StrokeKind::Inside,
                                    );
                                    ui.painter().galley(
                                        pos2(
                                            r.center().x - g.size().x * 0.5,
                                            r.center().y - g.size().y * 0.5,
                                        ),
                                        g,
                                        c.warn,
                                    );
                                }
                                if is_recording {
                                    ui.label(
                                        egui::RichText::new("● Recording")
                                            .font(theme.typography.semibold_font(11.0))
                                            .color(c.recording),
                                    );
                                }
                            });
                            if !topic.is_empty() {
                                let resp = ui.add(
                                    egui::Label::new(
                                        egui::RichText::new(&topic).size(13.0).color(c.text_dim),
                                    )
                                    .truncate(),
                                );
                                resp.on_hover_text(&topic);
                            }
                        });
                    });

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 4.0;
                        // `•••` channel actions menu (`#chat-more`)
                        let more_resp = icon_button_sized(
                            ui,
                            theme,
                            Icon::More,
                            "More channel options",
                            vec2(30.0, 32.0),
                            false,
                            false,
                        );
                        egui::Popup::menu(&more_resp)
                            .close_behavior(PopupCloseBehavior::CloseOnClick)
                            .gap(4.0)
                            .width(225.0)
                            .frame(
                                egui::Frame::NONE
                                    .fill(c.bg_panel)
                                    .stroke(c.border_stroke())
                                    .corner_radius(CornerRadius::same(5))
                                    .inner_margin(egui::Margin::same(6)),
                            )
                            .show(|ui| {
                                ui.set_min_width(210.0);
                                if active_ch_id > 0 && ui.button("Invite others…").clicked() {
                                    actions
                                        .push(UiAction::OpenAdminPanel(AdminTab::ChannelInvites));
                                }
                                if ui
                                    .button(if srv.pinned_only {
                                        "Show all messages"
                                    } else {
                                        "Pinned messages"
                                    })
                                    .clicked()
                                {
                                    srv.pinned_only = !srv.pinned_only;
                                }
                                if ui
                                    .button(if srv.saved_only {
                                        "Hide saved filter"
                                    } else {
                                        "Saved messages"
                                    })
                                    .clicked()
                                {
                                    srv.saved_only = !srv.saved_only;
                                }
                                if ui.button("Copy channel name").clicked() {
                                    ui.ctx().copy_text(raw_name.clone());
                                    actions.push(UiAction::CopyText(raw_name));
                                }
                                if (srv.pinned_only || srv.saved_only || srv.chat_search_open)
                                    && ui.button("Clear message filters").clicked()
                                {
                                    srv.pinned_only = false;
                                    srv.saved_only = false;
                                    srv.chat_search_open = false;
                                    srv.chat_search_query.clear();
                                }
                            });

                        if icon_button_sized(
                            ui,
                            theme,
                            Icon::Search,
                            "Search chat messages",
                            vec2(30.0, 32.0),
                            srv.chat_search_open,
                            false,
                        )
                        .clicked()
                        {
                            srv.chat_search_open = !srv.chat_search_open;
                            if !srv.chat_search_open {
                                srv.chat_search_query.clear();
                            }
                        }

                        if icon_button_sized(
                            ui,
                            theme,
                            Icon::Users,
                            "Toggle room details panel",
                            vec2(30.0, 32.0),
                            srv.details_open,
                            false,
                        )
                        .clicked()
                        {
                            srv.details_open = !srv.details_open;
                            actions.push(UiAction::ToggleDetailsPanel);
                        }

                        ui.add_space(6.0);
                        ui.label(
                            egui::RichText::new(format!("{voice_member_count} in voice"))
                                .size(11.9)
                                .color(c.text_dim),
                        );
                    });
                });
            });
        });
    let r = frame.response.rect;
    ui.painter()
        .hline(r.left()..=r.right(), r.bottom() - 0.5, c.border_stroke());
}

/// Go-exact `#center-tabs` (`workspace.css:113-115`, `midnight.css:38-39,355`):
/// 44px height, 18px horizontal padding, icon + 14px/500 label, 2px cyan bottom underline
/// when active (no solid fill box), right-aligned transfers & permissions buttons.
pub(super) fn render_channel_tab_strip(
    ui: &mut Ui,
    theme: &Theme,
    srv: &mut ServerTabState,
    actions: &mut Vec<UiAction>,
) {
    let c = &theme.colors;
    let strip = egui::Frame::NONE
        .inner_margin(egui::Margin::symmetric(18, 0))
        .show(ui, |ui| {
            ui.allocate_ui(vec2(ui.available_width(), 44.0), |ui| {
                ui.horizontal_centered(|ui| {
                    ui.spacing_mut().item_spacing.x = 2.0;

                    let chat_sel = srv.center_mode == CenterViewMode::ChannelChat;
                    if render_center_tab(ui, theme, Icon::Messages, "Chat", chat_sel).clicked() {
                        srv.center_mode = CenterViewMode::ChannelChat;
                    }

                    let files_sel = srv.center_mode == CenterViewMode::ChannelFiles;
                    if render_center_tab(ui, theme, Icon::File, "Files", files_sel).clicked() {
                        srv.center_mode = CenterViewMode::ChannelFiles;
                    }

                    if !srv.video_tiles.is_empty() || srv.active_call.is_some() {
                        let stage_sel = srv.center_mode == CenterViewMode::Stage;
                        if render_center_tab(ui, theme, Icon::Screen, "Stage", stage_sel).clicked()
                        {
                            srv.center_mode = CenterViewMode::Stage;
                            if srv.composer_scope != ComposerScope::Channel {
                                srv.composer_scope = ComposerScope::Channel;
                                actions.push(UiAction::SetComposerScope(ComposerScope::Channel));
                            }
                        }
                    }

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 4.0;
                        if icon_button_sized(
                            ui,
                            theme,
                            Icon::Transfer,
                            "File transfers",
                            vec2(32.0, 32.0),
                            srv.center_mode == CenterViewMode::ChannelFiles,
                            false,
                        )
                        .clicked()
                        {
                            srv.center_mode = CenterViewMode::ChannelFiles;
                        }
                        if srv.active_channel_id > 0
                            && icon_button_sized(
                                ui,
                                theme,
                                Icon::Shield,
                                "Channel permissions & invites",
                                vec2(30.0, 30.0),
                                false,
                                false,
                            )
                            .clicked()
                        {
                            actions.push(UiAction::OpenAdminPanel(AdminTab::ChannelInvites));
                        }
                    });
                });
            });
        });
    let sr = strip.response.rect;
    ui.painter()
        .hline(sr.left()..=sr.right(), sr.bottom() - 0.5, c.border_stroke());
}

fn render_center_tab(
    ui: &mut Ui,
    theme: &Theme,
    icon: Icon,
    label: &str,
    active: bool,
) -> egui::Response {
    let c = &theme.colors;
    let fg = if active { c.accent } else { c.text_dim };
    let font = theme.typography.medium_font(14.0);
    let g = ui
        .painter()
        .layout_no_wrap(label.to_owned(), font, Color32::PLACEHOLDER);
    let w = 14.0 + 16.0 + 8.0 + g.size().x + 14.0;
    let (rect, resp) = ui.allocate_exact_size(vec2(w, 44.0), Sense::click());
    resp.widget_info(|| WidgetInfo::selected(Role::Tab, true, active, label));
    if ui.is_rect_visible(rect) {
        let col = if active {
            c.accent
        } else if resp.hovered() {
            c.text
        } else {
            fg
        };
        let icon_r =
            Rect::from_center_size(pos2(rect.left() + 22.0, rect.center().y), Vec2::splat(16.0));
        paint_icon(ui, icon, icon_r, col);
        ui.painter().galley(
            pos2(rect.left() + 38.0, rect.center().y - g.size().y * 0.5),
            g,
            col,
        );
        if active {
            ui.painter().hline(
                rect.left()..=rect.right(),
                rect.bottom() - 1.0,
                Stroke::new(2.0, c.accent),
            );
        }
    }
    resp.on_hover_cursor(CursorIcon::PointingHand)
}

pub(super) fn render_inline_search_bar(
    ui: &mut Ui,
    theme: &Theme,
    srv: &mut ServerTabState,
    actions: &mut Vec<UiAction>,
) {
    egui::Frame::NONE
        .inner_margin(egui::Margin::symmetric(16, 6))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                let search_w = (ui.available_width() - 122.0).max(120.0);
                ui.allocate_ui(vec2(search_w, 30.0), |ui| {
                    search_input(
                        ui,
                        theme,
                        "chat-inline-search",
                        &mut srv.chat_search_query,
                        "Search messages in this conversation…",
                        "Search messages",
                    );
                });
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if button(ui, theme, "All Servers", ButtonVariant::Secondary).clicked() {
                        actions.push(UiAction::OpenUnifiedSearch);
                    }
                });
            });
        });
}

/// Announcement of the server, until the user dismisses it.
pub(crate) fn render_announcement_banner(
    ui: &mut Ui,
    theme: &Theme,
    srv: &mut ServerTabState,
    actions: &mut Vec<UiAction>,
) {
    let Some(text) = &srv.announcement else {
        return;
    };
    let c = &theme.colors;
    let text = format!("📢 {}", sanitize_display_text(text));
    let mut dismissed = false;
    egui::Frame::NONE
        .fill(c.accent.gamma_multiply(0.14))
        .stroke(c.accent_stroke())
        .corner_radius(CornerRadius::same(8))
        .inner_margin(egui::Margin::symmetric(12, 8))
        .outer_margin(egui::Margin::symmetric(16, 6))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                let text_width = (ui.available_width() - 40.0).max(80.0);
                // A long announcement scrolls instead of pushing the chat away.
                egui::ScrollArea::vertical()
                    .id_salt("announcement")
                    .max_height(120.0)
                    .max_width(text_width)
                    .show(ui, |ui| {
                        ui.set_width(text_width);
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(text)
                                    .size(theme.typography.sm)
                                    .color(c.accent),
                            )
                            .wrap(),
                        );
                    });
                dismissed = icon_button(ui, theme, Icon::Close, "Dismiss", false, false).clicked();
            });
        });
    if dismissed {
        actions.push(UiAction::DismissAnnouncement);
    }
}

pub(super) fn render_recording_banner(ui: &mut Ui, theme: &Theme, srv: &ServerTabState) {
    let c = &theme.colors;
    let is_recording = srv.active_channel().is_some_and(|ch| ch.recording)
        || srv.active_call.as_ref().is_some_and(|c| c.recording_active);
    if is_recording {
        egui::Frame::NONE
            .fill(c.danger.gamma_multiply(0.14))
            .inner_margin(egui::Margin::symmetric(16, 6))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    badge_pill(ui, theme, "RECORDING", BadgeTone::Danger);
                    ui.label(
                        egui::RichText::new("This channel session is currently being recorded.")
                            .size(theme.typography.sm)
                            .color(c.danger),
                    );
                });
            });
    }
}
