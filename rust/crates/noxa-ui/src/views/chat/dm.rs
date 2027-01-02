//! 2-column Arctic DM view: conversation list, thread header and typing indicator.

use egui::{
    Align2, Color32, CornerRadius, CursorIcon, PopupCloseBehavior, Rect, ScrollArea, Sense, Stroke,
    StrokeKind, Ui, Vec2, WidgetInfo, accesskit::Role, pos2, vec2,
};

use super::body::render_chat_body_and_composer;
use super::header::{
    render_announcement_banner, render_inline_search_bar, render_recording_banner,
};
use super::message_row::render_e2ee_pill;
use crate::animations::AnimationClock;
use crate::model::{
    CenterViewMode, ComposerScope, DmConversationItem, E2eeBadgeState, PresenceStatus,
    ServerTabState, UiAction, sanitize_display_text, server_initial,
};
use crate::theme::{Theme, avatar_color_for_key};
use crate::widgets::{
    Icon, icon_button, icon_button_sized, inline_icon, paint_avatar, paint_icon, paint_status_dot,
    search_input,
};

/// 2-Column Arctic DM View (`arctic-dm.css`: 250-300px conversation list + right bubble thread).
pub(super) fn render_arctic_dm_workspace(
    ui: &mut Ui,
    theme: &Theme,
    srv: &mut ServerTabState,
    actions: &mut Vec<UiAction>,
    anim: &AnimationClock,
    announcement: bool,
) {
    let c = &theme.colors;
    let wide = ui.available_width() >= 680.0;
    if wide {
        let list_w = (ui.available_width() * 0.30).clamp(240.0, 308.0);
        egui::Panel::left("noxa-arctic-dm-list")
            .exact_size(list_w)
            .frame(
                egui::Frame::NONE
                    .fill(c.bg_raised)
                    .stroke(Stroke::new(1.0, c.border)),
            )
            .show(ui, |ui| {
                render_dm_list_column(ui, theme, srv, actions);
            });
    }

    // Right column: `.dm-thread-head` + bubble log + 3-dot typing indicator + DM composer
    render_dm_thread_header(ui, theme, srv, actions);
    ui.separator();
    if announcement {
        render_announcement_banner(ui, theme, srv, actions);
    }

    render_new_device_banner(ui, theme, srv, actions);

    if srv.chat_search_open {
        render_inline_search_bar(ui, theme, srv, actions);
    }

    render_recording_banner(ui, theme, srv);
    render_chat_body_and_composer(ui, theme, srv, actions, anim, true, false, false);
}

/// Says that the contact of the open chat added a device, until dismissed.
fn render_new_device_banner(
    ui: &mut Ui,
    theme: &Theme,
    srv: &ServerTabState,
    actions: &mut Vec<UiAction>,
) {
    let Some(dm) = srv.active_dm() else {
        return;
    };
    if !srv.contact_new_devices.contains_key(&dm.peer_uid) {
        return;
    }
    egui::Frame::NONE
        .fill(theme.colors.warn.gamma_multiply(0.14))
        .corner_radius(8)
        .inner_margin(egui::Margin::symmetric(12, 8))
        .outer_margin(egui::Margin::symmetric(16, 6))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                let text = format!(
                    "{} added a new device. It receives your new messages. If you doubt it, ask \
                     them in another way.",
                    sanitize_display_text(&dm.title)
                );
                ui.scope(|ui| {
                    ui.set_max_width((ui.available_width() - 40.0).max(80.0));
                    ui.add(
                        egui::Label::new(egui::RichText::new(text).size(theme.typography.sm))
                            .wrap(),
                    );
                });
                if icon_button(ui, theme, Icon::Close, "Dismiss", false, false).clicked() {
                    actions.push(UiAction::DismissNewDevices(dm.peer_uid.clone()));
                }
            });
        });
}

/// Left column of the 2-Column Arctic DM view (`arctic-dm.css .dm-list`).
fn render_dm_list_column(
    ui: &mut Ui,
    theme: &Theme,
    srv: &mut ServerTabState,
    actions: &mut Vec<UiAction>,
) {
    let c = &theme.colors;
    // 52px `.dm-list-head`
    egui::Frame::NONE
        .inner_margin(egui::Margin::symmetric(14, 10))
        .show(ui, |ui| {
            ui.set_min_height(32.0);
            ui.horizontal(|ui| {
                inline_icon(ui, Icon::Messages, 17.0, c.text);
                ui.label(
                    egui::RichText::new("Direct Messages")
                        .font(theme.typography.display_semibold_font(16.0))
                        .color(c.text),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if icon_button_sized(
                        ui,
                        theme,
                        Icon::Plus,
                        "Start new direct message",
                        vec2(28.0, 28.0),
                        false,
                        false,
                    )
                    .clicked()
                    {
                        actions.push(UiAction::StartNewDm);
                    }
                });
            });
        });
    ui.separator();

    // `.dm-search` input
    egui::Frame::NONE
        .inner_margin(egui::Margin::symmetric(10, 8))
        .show(ui, |ui| {
            search_input(
                ui,
                theme,
                "arctic-dm-search",
                &mut srv.dm_filter,
                "Search conversations…",
                "Filter direct message conversations",
            );
        });

    let query = srv.dm_filter.trim().to_ascii_lowercase();
    let mut selected_dm = None;

    ScrollArea::vertical()
        .id_salt("arctic-dm-rows-scroll")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            egui::Frame::NONE
                .inner_margin(egui::Margin::symmetric(8, 2))
                .show(ui, |ui| {
                    let mut rendered_any = false;
                    for dm in &srv.dm_conversations {
                        if !query.is_empty()
                            && !dm.title.to_ascii_lowercase().contains(&query)
                            && !dm.last_preview.to_ascii_lowercase().contains(&query)
                        {
                            continue;
                        }
                        rendered_any = true;
                        let is_current = srv.active_dm_id.as_deref() == Some(dm.id.as_str());
                        if render_arctic_dm_row(ui, theme, dm, is_current).clicked() {
                            selected_dm = Some(dm.id.clone());
                        }
                        ui.add_space(2.0);
                    }
                    if !rendered_any {
                        ui.add_space(12.0);
                        ui.label(
                            egui::RichText::new(if query.is_empty() {
                                "No direct conversations yet."
                            } else {
                                "No conversations match your search."
                            })
                            .size(theme.typography.sm)
                            .color(c.text_faint),
                        );
                    }
                });
        });

    if let Some(dm_id) = selected_dm {
        srv.active_dm_id = Some(dm_id.clone());
        srv.center_mode = CenterViewMode::DirectMessages;
        srv.composer_scope = ComposerScope::Direct;
        actions.push(UiAction::SelectDmConversation(dm_id));
    }
}

fn render_arctic_dm_row(
    ui: &mut Ui,
    theme: &Theme,
    dm: &DmConversationItem,
    is_current: bool,
) -> egui::Response {
    let c = &theme.colors;
    let safe_title = sanitize_display_text(&dm.title);
    let safe_preview = sanitize_display_text(&dm.last_preview);
    let safe_time = sanitize_display_text(&dm.last_timestamp);
    let row_w = ui.available_width().max(120.0);
    let (rect, resp) = ui.allocate_exact_size(vec2(row_w, 56.0), Sense::click());
    resp.widget_info(|| WidgetInfo::selected(Role::ListItem, true, is_current, &safe_title));

    if ui.is_rect_visible(rect) {
        let fill = if is_current {
            c.bg_panel
        } else if resp.hovered() {
            c.bg_hover
        } else {
            Color32::TRANSPARENT
        };
        let stroke = if is_current {
            c.border_stroke()
        } else {
            Stroke::NONE
        };
        ui.painter().rect(
            rect,
            CornerRadius::same(9),
            fill,
            stroke,
            StrokeKind::Inside,
        );
        if resp.has_focus() {
            ui.painter().rect_stroke(
                rect.shrink(1.0),
                CornerRadius::same(9),
                Stroke::new(2.0, c.border_accent),
                StrokeKind::Inside,
            );
        }

        // 38px circular avatar + 11px 4-shape presence badge
        let av_center = pos2(rect.left() + 27.0, rect.center().y);
        let init = server_initial(&safe_title);
        let av_col = avatar_color_for_key(if !dm.peer_uid.is_empty() {
            &dm.peer_uid
        } else {
            &dm.id
        });
        paint_avatar(ui, theme, av_center, 18.0, av_col, &init, None);
        paint_status_dot(
            ui,
            theme,
            av_center + vec2(13.0, 13.0),
            4.5,
            dm.presence,
            if is_current { c.bg_panel } else { c.bg_raised },
        );

        let text_left = rect.left() + 54.0;
        let text_right = rect.right() - 10.0;

        // Top line: title + E2EE icon + right-aligned timestamp
        let time_w = if safe_time.is_empty() { 0.0 } else { 44.0 };
        let enc_w = if dm.e2ee_state == E2eeBadgeState::None {
            0.0
        } else {
            16.0
        };
        let max_name_w = (text_right - text_left - time_w - enc_w - 6.0).max(40.0);
        let top_y = rect.top() + 10.0;
        let name_clip = Rect::from_min_max(
            pos2(text_left, rect.top() + 4.0),
            pos2(text_left + max_name_w, rect.top() + 28.0),
        );
        ui.painter().with_clip_rect(name_clip).text(
            pos2(text_left, top_y + 8.0),
            Align2::LEFT_CENTER,
            &safe_title,
            theme.typography.bold_font(theme.typography.body),
            c.text,
        );

        if dm.e2ee_state != E2eeBadgeState::None {
            let (icon, col) = match dm.e2ee_state {
                E2eeBadgeState::Verified => (Icon::Shield, c.accent),
                E2eeBadgeState::Warning => (Icon::Warning, c.warn),
                _ => (Icon::Lock, c.text_dim),
            };
            let enc_rect = Rect::from_center_size(
                pos2(text_right - time_w - 8.0, top_y + 8.0),
                Vec2::splat(12.0),
            );
            paint_icon(ui, icon, enc_rect, col);
        }

        if !safe_time.is_empty() {
            ui.painter().text(
                pos2(text_right, top_y + 8.0),
                Align2::RIGHT_CENTER,
                &safe_time,
                theme.typography.mono_font(10.5),
                c.text_faint,
            );
        }

        // Bottom line: preview + crimson `#ff5577` unread badge
        let unread_w = if dm.unread_count > 0 { 28.0 } else { 0.0 };
        let preview_text = if !dm.typing_peers.is_empty() {
            "typing…".to_owned()
        } else if safe_preview.is_empty() {
            "No messages yet".to_owned()
        } else {
            safe_preview
        };
        let preview_col = if !dm.typing_peers.is_empty() {
            c.accent
        } else if dm.unread_count > 0 {
            c.text
        } else {
            c.text_dim
        };
        let max_prev_w = (text_right - text_left - unread_w - 4.0).max(40.0);
        let prev_clip = Rect::from_min_max(
            pos2(text_left, rect.top() + 30.0),
            pos2(text_left + max_prev_w, rect.bottom() - 6.0),
        );
        ui.painter().with_clip_rect(prev_clip).text(
            pos2(text_left, rect.top() + 39.0),
            Align2::LEFT_CENTER,
            &preview_text,
            theme.typography.body_font(theme.typography.xs),
            preview_col,
        );

        if dm.unread_count > 0 {
            let badge_txt = if dm.unread_count > 99 {
                "99+".to_owned()
            } else {
                dm.unread_count.to_string()
            };
            let badge_rect = Rect::from_center_size(
                pos2(text_right - 12.0, rect.top() + 39.0),
                vec2(22.0, 17.0),
            );
            ui.painter()
                .rect_filled(badge_rect, CornerRadius::same(9), c.live_badge);
            ui.painter().text(
                badge_rect.center(),
                Align2::CENTER_CENTER,
                badge_txt,
                theme.typography.bold_font(10.0),
                Color32::WHITE,
            );
        }
    }

    resp.on_hover_cursor(CursorIcon::PointingHand)
}

/// 52px `.dm-thread-head` (`arctic-dm.css`): avatar, title, E2EE pill, Voice/Video call, Search, Details.
fn render_dm_thread_header(
    ui: &mut Ui,
    theme: &Theme,
    srv: &mut ServerTabState,
    actions: &mut Vec<UiAction>,
) {
    let c = &theme.colors;
    let active_dm = srv.active_dm().cloned();
    egui::Frame::NONE
        .inner_margin(egui::Margin::symmetric(16, 8))
        .show(ui, |ui| {
            ui.set_min_height(36.0);
            ui.horizontal(|ui| {
                if let Some(dm) = &active_dm {
                    let safe_title = sanitize_display_text(&dm.title);
                    let (av_rect, _) = ui.allocate_exact_size(vec2(32.0, 32.0), Sense::hover());
                    let av_col = avatar_color_for_key(if !dm.peer_uid.is_empty() {
                        &dm.peer_uid
                    } else {
                        &dm.id
                    });
                    paint_avatar(
                        ui,
                        theme,
                        av_rect.center(),
                        15.0,
                        av_col,
                        &server_initial(&safe_title),
                        None,
                    );
                    paint_status_dot(
                        ui,
                        theme,
                        av_rect.center() + vec2(11.0, 11.0),
                        4.0,
                        dm.presence,
                        c.bg,
                    );

                    let title_budget = (ui.available_width() - 299.0).clamp(80.0, 260.0);
                    ui.allocate_ui(vec2(title_budget, 34.0), |ui| {
                        ui.vertical(|ui| {
                            ui.add(
                                egui::Label::new(
                                    egui::RichText::new(&safe_title)
                                        .font(theme.typography.display_semibold_font(15.0))
                                        .color(c.text),
                                )
                                .truncate(),
                            );
                            let status = if !dm.typing_peers.is_empty() {
                                "typing…"
                            } else if dm.is_group {
                                "Encrypted private group"
                            } else {
                                match dm.presence {
                                    PresenceStatus::Online => "Online",
                                    PresenceStatus::Away => "Away",
                                    PresenceStatus::Busy => "Busy",
                                    PresenceStatus::Offline => "Offline",
                                }
                            };
                            ui.add(
                                egui::Label::new(
                                    egui::RichText::new(status).size(theme.typography.xs).color(
                                        if !dm.typing_peers.is_empty() {
                                            c.accent
                                        } else {
                                            c.text_faint
                                        },
                                    ),
                                )
                                .truncate(),
                            );
                        });
                    });

                    render_e2ee_pill(ui, theme, dm.e2ee_state);
                    if !dm.is_group {
                        let options = [
                            (0, "Off"),
                            (30, "30 seconds"),
                            (300, "5 minutes"),
                            (3600, "1 hour"),
                            (86400, "1 day"),
                            (604800, "1 week"),
                        ];
                        let label = match dm.disappearing_ttl_secs {
                            Some(seconds) if seconds > 0 => options
                                .iter()
                                .find(|(value, _)| *value as u64 == seconds)
                                .map_or_else(
                                    || format!("Timer · {seconds}s"),
                                    |(_, name)| format!("Timer · {name}"),
                                ),
                            _ => "Timer".to_owned(),
                        };
                        ui.menu_button(label, |ui| {
                            ui.label("Disappearing messages");
                            ui.label("Applies to new messages from both of you.");
                            for (seconds, name) in options {
                                let selected = dm.disappearing_ttl_secs == Some(seconds as u64);
                                if ui.selectable_label(selected, name).clicked() {
                                    actions.push(UiAction::SetDmTimer {
                                        peer: dm.id.clone(),
                                        seconds,
                                    });
                                    ui.close();
                                }
                            }
                        });
                    }
                } else {
                    ui.label(
                        egui::RichText::new("Direct Messages")
                            .font(theme.typography.display_semibold_font(15.5))
                            .color(c.text),
                    );
                }

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    // Groups keep their history on the server.
                    if let Some(dm) = active_dm.as_ref().filter(|dm| !dm.is_group) {
                        let more = icon_button_sized(
                            ui,
                            theme,
                            Icon::More,
                            "More conversation options",
                            vec2(30.0, 30.0),
                            false,
                            false,
                        );
                        egui::Popup::menu(&more)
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
                                if ui.button("Delete history…").clicked() {
                                    actions.push(UiAction::ClearDmHistory(dm.id.clone()));
                                }
                            });
                    }

                    if icon_button_sized(
                        ui,
                        theme,
                        Icon::Users,
                        "Toggle room details panel",
                        vec2(30.0, 30.0),
                        srv.details_open,
                        false,
                    )
                    .clicked()
                    {
                        srv.details_open = !srv.details_open;
                        actions.push(UiAction::ToggleDetailsPanel);
                    }

                    if icon_button_sized(
                        ui,
                        theme,
                        Icon::Search,
                        "Search direct messages",
                        vec2(30.0, 30.0),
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

                    if active_dm.is_some()
                        && icon_button_sized(
                            ui,
                            theme,
                            Icon::Shield,
                            "Encryption diagnostics",
                            vec2(30.0, 30.0),
                            false,
                            false,
                        )
                        .clicked()
                    {
                        actions.push(UiAction::OpenEncryptionDetails);
                    }

                    if let Some(dm) = &active_dm
                        && !dm.is_group
                    {
                        let target_uid = if !dm.peer_uid.is_empty() {
                            dm.peer_uid.clone()
                        } else {
                            dm.id.clone()
                        };
                        if icon_button_sized(
                            ui,
                            theme,
                            Icon::Camera,
                            "Start video call",
                            vec2(30.0, 30.0),
                            false,
                            false,
                        )
                        .clicked()
                        {
                            actions.push(UiAction::StartPrivateCall {
                                peer_uid: target_uid.clone(),
                                video: true,
                            });
                        }
                        if icon_button_sized(
                            ui,
                            theme,
                            Icon::Mic,
                            "Start voice call",
                            vec2(30.0, 30.0),
                            false,
                            false,
                        )
                        .clicked()
                        {
                            actions.push(UiAction::StartPrivateCall {
                                peer_uid: target_uid,
                                video: false,
                            });
                        }
                    }
                });
            });
        });
}

/// 3-dot Arctic DM typing indicator (`arctic-dm.css #chat-typing`).
pub(super) fn render_arctic_typing_bubble(ui: &mut Ui, theme: &Theme, typing_peers: &[String]) {
    let c = &theme.colors;
    let clean_peers: Vec<String> = typing_peers
        .iter()
        .map(|p| sanitize_display_text(p))
        .collect();
    let first_peer = clean_peers.first().map(String::as_str).unwrap_or("?");
    egui::Frame::NONE
        .inner_margin(egui::Margin::symmetric(16, 4))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                // 22px peer initial avatar
                let (av_r, _) = ui.allocate_exact_size(vec2(22.0, 22.0), Sense::hover());
                paint_avatar(
                    ui,
                    theme,
                    av_r.center(),
                    10.5,
                    avatar_color_for_key(first_peer),
                    &server_initial(first_peer),
                    None,
                );
                // 44x22 3-dot typing pill
                let (pill_r, _) = ui.allocate_exact_size(vec2(44.0, 22.0), Sense::hover());
                ui.painter().rect(
                    pill_r,
                    CornerRadius::same(11),
                    c.bg_panel,
                    c.border_stroke(),
                    StrokeKind::Inside,
                );
                let cy = pill_r.center().y;
                for (i, alpha) in [1.0_f32, 0.70, 0.45].into_iter().enumerate() {
                    let cx = pill_r.left() + 12.0 + (i as f32) * 10.0;
                    ui.painter()
                        .circle_filled(pos2(cx, cy), 2.6, c.accent.gamma_multiply(alpha));
                }
                ui.label(
                    egui::RichText::new(format!("{} is typing…", clean_peers.join(", ")))
                        .size(theme.typography.xs)
                        .color(c.text_faint),
                );
            });
        });
}
