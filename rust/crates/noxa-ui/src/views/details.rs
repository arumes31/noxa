//! Right-side Room Overview & Member Inspector panel ported 1:1 from
//! `client/frontend/src/room-overview.js`, `midnight.css` (`.room-hero`), and
//! `client/frontend/index.html` (`#details`).

use egui::{
    Align2, Color32, CornerRadius, CursorIcon, Rect, ScrollArea, Sense, Shape, Stroke, StrokeKind,
    Ui, Vec2, WidgetInfo, accesskit::Role, pos2, vec2,
};

use crate::animations::AnimationClock;
use crate::model::{
    AdminTab, CenterViewMode, ClientInfoDialogState, ComposerScope, MemberEntry, PresenceStatus,
    RolesAction, ServerTabState, UiAction, UiState, format_bytes, format_duration,
    format_transport, sanitize_display_text,
};
use crate::theme::{
    Theme, ThemeId, avatar_color_for_key, blend, parse_hex_color, readable_role_color, rgb,
};
use crate::voice_model::VoiceAction;
use crate::widgets::{
    BadgeTone, ButtonVariant, Icon, badge_pill, button, icon_button_sized, inline_icon,
    named_region, paint_avatar, paint_icon, paint_status_dot,
};

/// Render the right Room Details / Member Inspector panel (`#details`).
pub fn render(
    ui: &mut Ui,
    theme: &Theme,
    state: &mut UiState,
    actions: &mut Vec<UiAction>,
    anim: &AnimationClock,
) {
    let c = &theme.colors;
    // As saved; the slider reports what the user changes.
    let volumes = state.settings_draft.settings.user_volumes.clone();
    let muted_for_me = state.settings_draft.settings.muted_users.clone();
    let inspected_info = state.inspected_member_info.clone();
    let Some(srv) = state.active_server_mut() else {
        return;
    };

    let selected_member = srv.selected_member().cloned();
    if srv.selected_member_uid.is_some() && selected_member.is_none() {
        srv.selected_member_uid = None;
    }
    let in_member_mode = selected_member.is_some();

    named_region(
        ui,
        "room-details",
        Role::Complementary,
        if in_member_mode {
            "Member details"
        } else {
            "Room details"
        },
        |ui| {
            // Header strip (`#details .details-head`, min-height 58px)
            egui::Frame::NONE
                .inner_margin(egui::Margin::symmetric(14, 12))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        if in_member_mode
                            && icon_button_sized(
                                ui,
                                theme,
                                Icon::ChevronLeft,
                                "Back to room overview",
                                vec2(26.0, 26.0),
                                false,
                                false,
                            )
                            .clicked()
                        {
                            srv.selected_member_uid = None;
                            actions.push(UiAction::SelectMember(None));
                        }
                        ui.label(
                            egui::RichText::new(if in_member_mode {
                                "Member details"
                            } else {
                                "Room details"
                            })
                            .font(theme.typography.semibold_font(theme.typography.md))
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

            if let Some(member) = selected_member {
                let hearing = Hearing {
                    percent: volumes.get(&member.unique_id).copied().unwrap_or(100),
                    muted: muted_for_me.contains(&member.unique_id),
                };
                let matching_info = inspected_info.as_ref().filter(|info| {
                    srv.connected
                        && info.tab_id == srv.tab_id
                        && if !member.client_id.is_empty() {
                            info.client_id == member.client_id
                        } else {
                            !member.unique_id.is_empty() && info.unique_id == member.unique_id
                        }
                });
                render_member_inspector(
                    ui,
                    theme,
                    srv,
                    &member,
                    hearing,
                    matching_info,
                    actions,
                    anim,
                );
            } else {
                render_room_overview(ui, theme, srv, actions, anim);
            }
        },
    );
}

/// Paint the moonlit Arctic mountain silhouette hero banner (`midnight.css` `.room-hero`).
fn paint_room_hero(ui: &Ui, theme: &Theme, rect: Rect) {
    let p = ui.painter().with_clip_rect(rect);
    let (sky_top, sky_bot, moon_core, moon_halo, mtn_back, mtn_front) = match theme.id {
        ThemeId::Light => (
            rgb(0xd4ebf7),
            rgb(0xa9d2e8),
            rgb(0xffffff),
            Color32::from_rgba_unmultiplied(255, 255, 255, 76),
            rgb(0x6b9db8),
            rgb(0x477792),
        ),
        ThemeId::HighContrast => (
            rgb(0x0c0c0c),
            rgb(0x1f1f1f),
            Color32::WHITE,
            Color32::from_rgba_unmultiplied(255, 255, 255, 45),
            rgb(0x3a3a3a),
            rgb(0x1c1c1c),
        ),
        _ => (
            rgb(0x081224),
            rgb(0x203347),
            rgb(0xdcecf8),
            Color32::from_rgba_unmultiplied(191, 217, 239, 32),
            rgb(0x101d2b),
            rgb(0x080f18),
        ),
    };

    // Vertical gradient sky
    const BANDS: usize = 12;
    let band_h = rect.height() / BANDS as f32;
    for i in 0..BANDS {
        let t = i as f32 / (BANDS - 1) as f32;
        let r = Rect::from_min_size(
            pos2(rect.left(), rect.top() + i as f32 * band_h),
            vec2(rect.width(), band_h + 1.0),
        );
        p.rect_filled(r, CornerRadius::ZERO, blend(sky_top, sky_bot, t));
    }

    // Moon + soft halo at (75%, 28%)
    let moon_c = pos2(
        rect.left() + rect.width() * 0.75,
        rect.top() + rect.height() * 0.28,
    );
    p.circle_filled(moon_c, 22.0, moon_halo);
    p.circle_filled(moon_c, 11.0, moon_halo);
    p.circle_filled(moon_c, 5.0, moon_core);

    // Mountain silhouettes matching `.room-hero::before` & `::after`
    let ridge_back: &[(f32, f32)] = &[
        (-0.05, 0.84),
        (0.14, 0.52),
        (0.24, 0.72),
        (0.39, 0.26),
        (0.58, 0.69),
        (0.72, 0.38),
        (1.05, 0.80),
    ];
    paint_mountain_ridge(&p, rect, ridge_back, mtn_back);

    // Mirrored foreground ridge (`transform: scaleX(-1)`, inset top 42%)
    let ridge_front: &[(f32, f32)] = &[
        (-0.05, 0.86),
        (0.24, 0.55),
        (0.42, 0.78),
        (0.61, 0.46),
        (0.76, 0.80),
        (0.86, 0.65),
        (1.05, 0.90),
    ];
    paint_mountain_ridge(&p, rect, ridge_front, mtn_front);
}

fn paint_mountain_ridge(painter: &egui::Painter, rect: Rect, peaks: &[(f32, f32)], color: Color32) {
    let pt = |nx: f32, ny: f32| {
        pos2(
            rect.left() + nx * rect.width(),
            rect.top() + ny * rect.height(),
        )
    };
    let bottom = rect.bottom() + 1.0;
    for pair in peaks.windows(2) {
        let a = pt(pair[0].0, pair[0].1);
        let b = pt(pair[1].0, pair[1].1);
        painter.add(Shape::convex_polygon(
            vec![a, b, pos2(b.x, bottom), pos2(a.x, bottom)],
            color,
            Stroke::NONE,
        ));
    }
}

fn render_room_overview(
    ui: &mut Ui,
    theme: &Theme,
    srv: &mut ServerTabState,
    actions: &mut Vec<UiAction>,
    anim: &AnimationClock,
) {
    let c = &theme.colors;
    let active_ch_id = srv.active_channel_id;
    let ch_info = srv.active_channel().cloned();

    let in_room: Vec<MemberEntry> = srv
        .members
        .iter()
        .filter(|m| active_ch_id > 0 && m.voice_channel_id == active_ch_id)
        .cloned()
        .collect();
    let other_online: Vec<MemberEntry> = srv
        .members
        .iter()
        .filter(|m| active_ch_id <= 0 || m.voice_channel_id != active_ch_id)
        .cloned()
        .collect();

    let mut select_member: Option<(String, String)> = None;

    ScrollArea::vertical()
        .id_salt("details-room-scroll")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            // 1. Full-bleed 110px moonlit mountain hero banner (`.room-hero`)
            let (hero_rect, _) =
                ui.allocate_exact_size(vec2(ui.available_width(), 110.0), Sense::hover());
            if ui.is_rect_visible(hero_rect) {
                paint_room_hero(ui, theme, hero_rect);
            }

            egui::Frame::NONE
                .inner_margin(egui::Margin::symmetric(16, 14))
                .show(ui, |ui| {
                    // 2. Room name + topic + access summary (`INTERFACE-GAPS.md` #245)
                    let (room_name, topic, locked, recording) = match &ch_info {
                        Some(ch) => (
                            sanitize_display_text(&ch.name),
                            sanitize_display_text(&ch.topic),
                            ch.locked,
                            ch.recording,
                        ),
                        None => (
                            "Room details".to_owned(),
                            "Select a channel to inspect participants.".to_owned(),
                            false,
                            false,
                        ),
                    };

                    ui.horizontal_wrapped(|ui| {
                        ui.label(
                            egui::RichText::new(&room_name)
                                .font(theme.typography.display_semibold_font(21.0))
                                .color(c.text),
                        );
                        if locked {
                            inline_icon(ui, Icon::Lock, 14.0, c.text_faint);
                        }
                        if recording {
                            badge_pill(ui, theme, "REC", BadgeTone::Danger);
                        }
                    });
                    if let Some(ch) = &ch_info {
                        let mut access_tags: Vec<(String, BadgeTone)> = Vec::new();
                        if ch.kind == crate::model::ChannelKind::Text {
                            access_tags.push(("Text channel".to_owned(), BadgeTone::Neutral));
                        }
                        if ch.password_protected {
                            access_tags.push(("Password protected".to_owned(), BadgeTone::Warn));
                        }
                        if ch.locked {
                            access_tags.push(("Locked".to_owned(), BadgeTone::Neutral));
                        }
                        if ch.access_denied {
                            access_tags.push(("Access restricted".to_owned(), BadgeTone::Danger));
                        }
                        if ch.user_limit > 0 {
                            let tone = if in_room.len() >= ch.user_limit as usize {
                                BadgeTone::Warn
                            } else {
                                BadgeTone::Neutral
                            };
                            access_tags
                                .push((format!("Limit {}/{}", in_room.len(), ch.user_limit), tone));
                        }
                        if ch.slow_mode_secs > 0 {
                            access_tags.push((
                                format!("Slow mode {}s", ch.slow_mode_secs),
                                BadgeTone::Neutral,
                            ));
                        }
                        if !access_tags.is_empty() {
                            ui.add_space(6.0);
                            ui.horizontal_wrapped(|ui| {
                                ui.spacing_mut().item_spacing = vec2(6.0, 4.0);
                                for (tag, tone) in &access_tags {
                                    badge_pill(ui, theme, tag, *tone);
                                }
                            });
                        }
                    }
                    ui.add_space(6.0);
                    let subtitle = if !topic.is_empty() {
                        topic
                    } else if active_ch_id > 0 {
                        format!("{} in voice", in_room.len())
                    } else {
                        "No channel selected".to_owned()
                    };
                    ui.label(
                        egui::RichText::new(subtitle)
                            .size(theme.typography.sm)
                            .color(c.text_dim),
                    );

                    ui.add_space(14.0);

                    // 3. `.room-actions` bar (Chat, Files, Pins, access for those who may edit it)
                    let can_edit_access = active_ch_id > 0
                        && srv
                            .channels
                            .iter()
                            .any(|ch| ch.id == active_ch_id && ch.can_manage_access);
                    let tiles = if can_edit_access { 4.0 } else { 3.0 };
                    let btn_w = ((ui.available_width() - 8.0 * (tiles - 1.0)) / tiles).max(36.0);
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 8.0;
                        if room_action_tile(
                            ui,
                            theme,
                            Icon::Messages,
                            "Open channel chat",
                            btn_w,
                            srv.center_mode == CenterViewMode::ChannelChat,
                            active_ch_id > 0,
                        )
                        .clicked()
                        {
                            srv.center_mode = CenterViewMode::ChannelChat;
                            srv.composer_scope = ComposerScope::Channel;
                            actions.push(UiAction::SelectChannel(active_ch_id));
                        }
                        if room_action_tile(
                            ui,
                            theme,
                            Icon::Attach,
                            "Open channel files",
                            btn_w,
                            srv.center_mode == CenterViewMode::ChannelFiles,
                            active_ch_id > 0,
                        )
                        .clicked()
                        {
                            srv.center_mode = CenterViewMode::ChannelFiles;
                        }
                        if room_action_tile(
                            ui,
                            theme,
                            Icon::Pin,
                            "Show pinned messages",
                            btn_w,
                            false,
                            active_ch_id > 0,
                        )
                        .clicked()
                        {
                            if srv.center_mode != CenterViewMode::ChannelChat
                                || srv.composer_scope != ComposerScope::Channel
                            {
                                srv.center_mode = CenterViewMode::ChannelChat;
                                srv.composer_scope = ComposerScope::Channel;
                                actions.push(UiAction::SelectChannel(active_ch_id));
                            }
                            actions.push(UiAction::OpenPinnedMessages);
                        }
                        if can_edit_access
                            && room_action_tile(
                                ui,
                                theme,
                                Icon::Settings,
                                "Channel access & roles",
                                btn_w,
                                false,
                                true,
                            )
                            .clicked()
                        {
                            actions.push(UiAction::OpenChannelAccess(active_ch_id));
                        }
                    });

                    ui.add_space(14.0);
                    ui.separator();
                    ui.add_space(12.0);

                    // 4. Grouped member sections: In this channel + Online members
                    if active_ch_id > 0 {
                        render_member_group(
                            ui,
                            theme,
                            &format!("In this channel ({})", in_room.len()),
                            &in_room,
                            anim,
                            &mut select_member,
                        );
                        ui.add_space(14.0);
                    }

                    render_member_group(
                        ui,
                        theme,
                        &format!("Members ({})", other_online.len()),
                        &other_online,
                        anim,
                        &mut select_member,
                    );
                });
        });

    if let Some((uid, client)) = select_member {
        srv.selected_member_uid = Some(uid.clone());
        srv.selected_member_client = client;
        actions.push(UiAction::SelectMember(Some(uid)));
    }
}

fn room_action_tile(
    ui: &mut Ui,
    theme: &Theme,
    icon: Icon,
    tooltip: &str,
    width: f32,
    active: bool,
    enabled: bool,
) -> egui::Response {
    let c = &theme.colors;
    let sense = if enabled {
        Sense::click()
    } else {
        Sense::hover()
    };
    let (rect, resp) = ui.allocate_exact_size(vec2(width, 38.0), sense);
    resp.widget_info(|| WidgetInfo::selected(Role::Button, enabled, active, tooltip));
    if ui.is_rect_visible(rect) {
        let hovered = enabled && resp.hovered();
        let fill = if active {
            c.accent_dim
        } else if hovered {
            c.bg_hover
        } else {
            c.bg_panel
        };
        let border = if active || hovered {
            c.border_accent
        } else {
            c.border
        };
        let fg = if !enabled {
            c.text_faint.gamma_multiply(0.45)
        } else if active || hovered {
            c.accent
        } else {
            c.text
        };
        ui.painter().rect(
            rect,
            CornerRadius::same(9),
            fill,
            Stroke::new(1.0, border),
            StrokeKind::Inside,
        );
        if enabled && resp.has_focus() {
            ui.painter().rect_stroke(
                rect.expand(1.0),
                CornerRadius::same(10),
                Stroke::new(2.0, c.border_accent),
                StrokeKind::Outside,
            );
        }
        let icon_rect = Rect::from_center_size(rect.center(), Vec2::splat(16.0));
        paint_icon(ui, icon, icon_rect, fg);
    }
    let resp = if enabled {
        resp.on_hover_cursor(CursorIcon::PointingHand)
    } else {
        resp
    };
    resp.on_hover_text(tooltip)
}

fn render_member_group(
    ui: &mut Ui,
    theme: &Theme,
    heading: &str,
    members: &[MemberEntry],
    anim: &AnimationClock,
    select_member: &mut Option<(String, String)>,
) {
    let c = &theme.colors;
    ui.label(
        egui::RichText::new(heading)
            .font(theme.typography.semibold_font(theme.typography.sm))
            .color(c.text_dim),
    );
    ui.add_space(8.0);

    if members.is_empty() {
        ui.label(
            egui::RichText::new("No one here right now.")
                .size(theme.typography.xs)
                .color(c.text_faint),
        );
        return;
    }

    for member in members {
        let nick = sanitize_display_text(&member.nickname);
        let fill = parse_hex_color(&member.avatar_color_hex)
            .unwrap_or_else(|| avatar_color_for_key(&member.unique_id));
        let status = member_status_text(member);

        let row_h = 46.0;
        let row_w = ui.available_width();
        let (row_rect, row_resp) = ui.allocate_exact_size(vec2(row_w, row_h), Sense::click());
        row_resp.widget_info(|| {
            WidgetInfo::labeled(Role::Button, true, format!("Inspect member {nick}"))
        });

        if ui.is_rect_visible(row_rect) {
            if row_resp.hovered() {
                ui.painter()
                    .rect_filled(row_rect, CornerRadius::same(8), c.bg_hover);
            }
            if row_resp.has_focus() {
                ui.painter().rect_stroke(
                    row_rect.shrink(1.0),
                    CornerRadius::same(8),
                    Stroke::new(2.0, c.border_accent),
                    StrokeKind::Inside,
                );
            }
            let av_center = pos2(row_rect.left() + 21.0, row_rect.center().y);
            paint_avatar(
                ui,
                theme,
                av_center,
                16.0,
                fill,
                &member.avatar_initials,
                member.speaking.then_some(anim),
            );
            paint_status_dot(
                ui,
                theme,
                av_center + vec2(12.0, 12.0),
                4.0,
                member.presence,
                c.bg_raised,
            );

            let text_left = row_rect.left() + 46.0;
            let text_right = row_rect.right() - 26.0;
            let max_text_w = (text_right - text_left).max(40.0);

            let name_col = parse_hex_color(&member.role_color_hex)
                .map(|col| readable_role_color(col, theme))
                .unwrap_or(c.text);
            let mut name_job = egui::text::LayoutJob::single_section(
                nick,
                egui::TextFormat::simple(
                    theme.typography.semibold_font(theme.typography.body),
                    name_col,
                ),
            );
            name_job.wrap.max_width = max_text_w;
            name_job.wrap.max_rows = 1;
            name_job.wrap.break_anywhere = true;
            let name_g = ui.painter().layout_job(name_job);
            ui.painter().with_clip_rect(row_rect).galley(
                pos2(text_left, row_rect.top() + 6.0),
                name_g,
                name_col,
            );

            let st_col = if member.speaking {
                c.accent
            } else {
                c.text_faint
            };
            ui.painter().text(
                pos2(text_left, row_rect.bottom() - 12.0),
                Align2::LEFT_CENTER,
                status,
                theme.typography.body_font(theme.typography.xs),
                st_col,
            );

            // Trailing microphone state icon (`midnight.css .room-microphone`)
            let mic_icon = if member.deafened {
                Icon::HeadphonesOff
            } else if member.muted {
                Icon::MicOff
            } else {
                Icon::Mic
            };
            let mic_col = if member.speaking {
                c.accent
            } else if member.deafened {
                c.danger
            } else {
                c.text_faint
            };
            let mic_rect = Rect::from_center_size(
                pos2(row_rect.right() - 14.0, row_rect.center().y),
                Vec2::splat(14.0),
            );
            paint_icon(ui, mic_icon, mic_rect, mic_col);
        }

        if row_resp.on_hover_cursor(CursorIcon::PointingHand).clicked() {
            *select_member = Some((member.unique_id.clone(), member.client_id.clone()));
        }
    }
}

fn member_status_text(member: &MemberEntry) -> &'static str {
    if member.speaking {
        "Speaking"
    } else if member.server_deafened {
        "Server deafened"
    } else if member.deafened {
        "Deafened"
    } else if member.server_muted {
        "Server muted"
    } else if member.muted {
        "Microphone muted"
    } else if member.streaming {
        "Streaming live"
    } else if member.voice_channel_id > 0 {
        "In voice"
    } else {
        match member.presence {
            PresenceStatus::Online => "Online",
            PresenceStatus::Away => "Away",
            PresenceStatus::Busy => "Busy",
            PresenceStatus::Offline => "Offline",
        }
    }
}

/// How this user hears another person.
#[derive(Clone, Copy)]
pub(super) struct Hearing {
    pub percent: i32,
    pub muted: bool,
}

/// The volume and the switch for the sound `key`, and what the user changed.
/// While dragging the new value is only kept here, it is saved once.
pub(super) fn hearing_controls(
    ui: &mut Ui,
    key: impl std::hash::Hash + std::fmt::Debug,
    name: &'static str,
    mut hearing: Hearing,
) -> (Option<i32>, Option<bool>) {
    let id = egui::Id::unique(key);
    if let Some(dragged) = ui.data(|d| d.get_temp::<i32>(id)) {
        hearing.percent = dragged;
    }
    let slider = egui::Slider::new(&mut hearing.percent, 0..=200).suffix("%");
    let response = ui.add_enabled(!hearing.muted, slider);
    let percent = hearing.percent;
    response.widget_info(move || WidgetInfo::slider(true, f64::from(percent), name));
    let mut chosen = None;
    if response.dragged() {
        ui.data_mut(|d| d.insert_temp(id, percent));
    } else if response.changed() || response.drag_stopped() {
        ui.data_mut(|d| d.remove_temp::<i32>(id));
        chosen = Some(percent);
    }
    let switched = ui.checkbox(&mut hearing.muted, "Mute for me").changed();
    (chosen, switched.then_some(hearing.muted))
}

fn render_hearing(
    ui: &mut Ui,
    theme: &Theme,
    member: &MemberEntry,
    hearing: Hearing,
    actions: &mut Vec<UiAction>,
) {
    ui.add_space(10.0);
    ui.label(
        egui::RichText::new("Volume for you")
            .size(theme.typography.xs)
            .color(theme.colors.text_dim),
    );
    let key = ("user-volume", &member.unique_id);
    let (percent, muted) = hearing_controls(ui, key, "Volume of this person", hearing);
    if let Some(percent) = percent {
        actions.push(UiAction::Voice(VoiceAction::SetUserVolume {
            unique_id: member.unique_id.clone(),
            percent,
        }));
    }
    if let Some(muted) = muted {
        actions.push(UiAction::Voice(VoiceAction::SetUserMuted {
            unique_id: member.unique_id.clone(),
            muted,
        }));
    }
}

/// Member Inspector card (`#client-card` + collapsible Server connection / Roles sections).
#[allow(clippy::too_many_arguments)]
fn render_member_inspector(
    ui: &mut Ui,
    theme: &Theme,
    srv: &mut ServerTabState,
    member: &MemberEntry,
    hearing: Hearing,
    client_info: Option<&ClientInfoDialogState>,
    actions: &mut Vec<UiAction>,
    anim: &AnimationClock,
) {
    let c = &theme.colors;
    let nick = sanitize_display_text(&member.nickname);
    let uid = sanitize_display_text(&member.unique_id);
    let fill = parse_hex_color(&member.avatar_color_hex)
        .unwrap_or_else(|| avatar_color_for_key(&member.unique_id));

    ScrollArea::vertical()
        .id_salt("details-member-inspector-scroll")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            egui::Frame::NONE
                .inner_margin(egui::Margin::symmetric(16, 16))
                .show(ui, |ui| {
                    // Identity hero card
                    ui.vertical_centered(|ui| {
                        let (av_rect, _) = ui.allocate_exact_size(vec2(68.0, 68.0), Sense::hover());
                        paint_avatar(
                            ui,
                            theme,
                            av_rect.center(),
                            28.0,
                            fill,
                            &member.avatar_initials,
                            member.speaking.then_some(anim),
                        );
                        paint_status_dot(
                            ui,
                            theme,
                            av_rect.center() + vec2(20.0, 20.0),
                            6.0,
                            member.presence,
                            c.bg_raised,
                        );
                        ui.add_space(10.0);
                        ui.label(
                            egui::RichText::new(&nick)
                                .font(theme.typography.display_semibold_font(19.0))
                                .color(c.text),
                        );
                        if !member.role_name.is_empty() || member.streaming || member.is_self {
                            ui.add_space(4.0);
                            ui.horizontal_wrapped(|ui| {
                                if !member.role_name.is_empty() {
                                    render_role_chip(
                                        ui,
                                        theme,
                                        &sanitize_display_text(&member.role_name),
                                        &member.role_color_hex,
                                    );
                                }
                                if member.streaming {
                                    badge_pill(ui, theme, "LIVE", BadgeTone::Live);
                                }
                                if member.is_self {
                                    badge_pill(ui, theme, "You", BadgeTone::Neutral);
                                }
                            });
                        }
                        ui.add_space(4.0);
                        ui.label(
                            egui::RichText::new(member_status_text(member))
                                .size(theme.typography.xs)
                                .color(if member.speaking {
                                    c.accent
                                } else {
                                    c.text_dim
                                }),
                        );
                    });

                    ui.add_space(14.0);

                    // Quick member actions (visible text -> NO hover tooltips!)
                    ui.horizontal_wrapped(|ui| {
                        if !member.is_self
                            && button(ui, theme, "Message", ButtonVariant::Primary).clicked()
                        {
                            actions.push(UiAction::OpenMemberDm(member.unique_id.clone()));
                        }
                        if !member.client_id.is_empty()
                            && button(ui, theme, "Connection info…", ButtonVariant::Secondary)
                                .clicked()
                        {
                            actions.push(UiAction::OpenClientInfo {
                                client_id: member.client_id.clone(),
                                unique_id: member.unique_id.clone(),
                                nickname: member.nickname.clone(),
                            });
                        }
                        if button(ui, theme, "Copy User ID", ButtonVariant::Secondary).clicked() {
                            ui.ctx().copy_text(uid.clone());
                            actions.push(UiAction::CopyText(uid.clone()));
                        }
                        render_block_and_moderation(ui, theme, srv, member, actions);
                    });
                    if !member.is_self && !member.unique_id.is_empty() {
                        render_hearing(ui, theme, member, hearing, actions);
                    }

                    ui.add_space(14.0);
                    ui.separator();
                    ui.add_space(10.0);

                    // Collapsible "Server connection" section (`index.html` `.inspector-section`)
                    egui::CollapsingHeader::new(
                        egui::RichText::new("Server connection")
                            .font(theme.typography.semibold_font(theme.typography.sm))
                            .color(c.text),
                    )
                    .default_open(true)
                    .show(ui, |ui| {
                        ui.label(
                            egui::RichText::new(format!(
                                "Server: {}",
                                sanitize_display_text(&srv.label)
                            ))
                            .size(theme.typography.xs)
                            .color(c.text_dim),
                        );
                        if member.voice_channel_id > 0
                            && let Some(ch) = srv
                                .channels
                                .iter()
                                .find(|ch| ch.id == member.voice_channel_id)
                        {
                            ui.label(
                                egui::RichText::new(format!(
                                    "Channel: {}",
                                    sanitize_display_text(&ch.name)
                                ))
                                .size(theme.typography.xs)
                                .color(c.text_dim),
                            );
                        }
                        if member.server_deafened
                            || member.server_muted
                            || member.muted
                            || member.deafened
                        {
                            let audio_state = if member.server_deafened {
                                "Server deafened"
                            } else if member.deafened {
                                "Deafened"
                            } else if member.server_muted {
                                "Server muted"
                            } else {
                                "Microphone muted"
                            };
                            ui.label(
                                egui::RichText::new(format!("Audio: {audio_state}"))
                                    .size(theme.typography.xs)
                                    .color(
                                        if member.server_deafened
                                            || member.server_muted
                                            || member.deafened
                                        {
                                            c.danger
                                        } else {
                                            c.text_dim
                                        },
                                    ),
                            );
                        }
                        if let Some(info) = client_info {
                            if !info.client_version.is_empty() {
                                ui.label(
                                    egui::RichText::new(format!(
                                        "Client: {}",
                                        sanitize_display_text(&info.client_version)
                                    ))
                                    .font(theme.typography.mono_font(theme.typography.xs))
                                    .color(c.text_dim),
                                );
                            }
                            if !info.transport.is_empty() {
                                ui.label(
                                    egui::RichText::new(format!(
                                        "Transport: {}",
                                        format_transport(&info.transport)
                                    ))
                                    .size(theme.typography.xs)
                                    .color(c.text_dim),
                                );
                            }
                            if let Some(ping) = info.ping_ms.filter(|&v| v >= 0) {
                                ui.label(
                                    egui::RichText::new(format!("Ping: {ping} ms"))
                                        .font(theme.typography.mono_font(theme.typography.xs))
                                        .color(c.text_dim),
                                );
                            }
                            if let Some(idle) = info.idle_seconds.filter(|&v| v >= 0) {
                                ui.label(
                                    egui::RichText::new(format!(
                                        "Idle: {}",
                                        format_duration(Some(idle as u64))
                                    ))
                                    .font(theme.typography.mono_font(theme.typography.xs))
                                    .color(c.text_dim),
                                );
                            }
                            if let Some(addr) = info.formatted_address() {
                                ui.label(
                                    egui::RichText::new(format!(
                                        "Address: {}",
                                        sanitize_display_text(&addr)
                                    ))
                                    .font(theme.typography.mono_font(theme.typography.xs))
                                    .color(c.text_dim),
                                );
                            }
                            if info.bytes_in.is_some() || info.bytes_out.is_some() {
                                ui.label(
                                    egui::RichText::new(format!(
                                        "Traffic: {} in / {} out",
                                        format_bytes(info.bytes_in),
                                        format_bytes(info.bytes_out)
                                    ))
                                    .font(theme.typography.mono_font(theme.typography.xs))
                                    .color(c.text_dim),
                                );
                            }
                            if let Some(loss) = info
                                .voice_stats
                                .loss_percent
                                .filter(|v| v.is_finite() && *v >= 0.0)
                            {
                                let jitter = info
                                    .voice_stats
                                    .jitter_ms
                                    .filter(|v| v.is_finite() && *v >= 0.0)
                                    .map_or_else(String::new, |j| format!(" · jitter {j:.1} ms"));
                                ui.label(
                                    egui::RichText::new(format!("Voice loss: {loss:.1}%{jitter}"))
                                        .font(theme.typography.mono_font(theme.typography.xs))
                                        .color(c.text_dim),
                                );
                            }
                        } else if member.is_self
                            && srv.connected
                            && !srv.reconnecting
                            && let Some(ms) = srv.latency_ms
                        {
                            // Fallback for own card before `get_client_info_for_tab` responds;
                            // never attribute our own ping to another member (`INTERFACE-GAPS.md` #152).
                            ui.label(
                                egui::RichText::new(format!(
                                    "Latency: {ms} ms ({})",
                                    srv.quality().label()
                                ))
                                .font(theme.typography.mono_font(theme.typography.xs))
                                .color(c.text_dim),
                            );
                        }
                        if !uid.is_empty() {
                            ui.add_space(4.0);
                            ui.label(
                                egui::RichText::new(format!("UID: {uid}"))
                                    .font(theme.typography.mono_font(theme.typography.xs))
                                    .color(c.text_faint),
                            );
                        }
                    });

                    ui.add_space(8.0);

                    // Collapsible "Roles" section (`index.html` `.inspector-section`)
                    egui::CollapsingHeader::new(
                        egui::RichText::new("Roles")
                            .font(theme.typography.semibold_font(theme.typography.sm))
                            .color(c.text),
                    )
                    .default_open(true)
                    .show(ui, |ui| {
                        if member.role_name.is_empty() {
                            ui.label(
                                egui::RichText::new("Default member role")
                                    .size(theme.typography.xs)
                                    .color(c.text_faint),
                            );
                        } else {
                            render_role_chip(
                                ui,
                                theme,
                                &sanitize_display_text(&member.role_name),
                                &member.role_color_hex,
                            );
                        }
                        ui.add_space(6.0);
                        if button(ui, theme, "Manage Roles", ButtonVariant::Secondary).clicked() {
                            actions.push(if member.unique_id.is_empty() {
                                UiAction::OpenAdminPanel(AdminTab::Roles)
                            } else {
                                UiAction::Roles(RolesAction::ShowMember(member.unique_id.clone()))
                            });
                        }
                    });
                });
        });
}

fn render_block_and_moderation(
    ui: &mut Ui,
    theme: &Theme,
    srv: &ServerTabState,
    member: &MemberEntry,
    actions: &mut Vec<UiAction>,
) {
    if member.is_self {
        if button(ui, theme, "Blocked people", ButtonVariant::Secondary).clicked() {
            actions.push(UiAction::OpenBlockedPeople);
        }
        return;
    }
    let block = if member.blocked { "Unblock" } else { "Block" };
    if !member.unique_id.is_empty() && button(ui, theme, block, ButtonVariant::Secondary).clicked()
    {
        actions.push(UiAction::SetUserBlocked {
            unique_id: member.unique_id.clone(),
            blocked: !member.blocked,
        });
    }
    if member.client_id.is_empty() {
        return;
    }
    if srv.may_kick() && button(ui, theme, "Kick", ButtonVariant::Danger).clicked() {
        actions.push(UiAction::KickMemberFromServer {
            client_id: member.client_id.clone(),
            nickname: member.nickname.clone(),
        });
    }
    if srv.may_ban() && button(ui, theme, "Ban", ButtonVariant::Danger).clicked() {
        actions.push(UiAction::BanMember {
            client_id: member.client_id.clone(),
            nickname: member.nickname.clone(),
        });
    }
}

fn render_role_chip(ui: &mut Ui, theme: &Theme, role_name: &str, role_color_hex: &str) {
    let c = &theme.colors;
    let role_col = parse_hex_color(role_color_hex)
        .map(|col| readable_role_color(col, theme))
        .unwrap_or(c.accent);
    egui::Frame::NONE
        .fill(role_col.gamma_multiply(0.16))
        .stroke(Stroke::new(1.0, role_col.gamma_multiply(0.55)))
        .corner_radius(CornerRadius::same(9))
        .inner_margin(egui::Margin::symmetric(8, 2))
        .show(ui, |ui| {
            ui.label(
                egui::RichText::new(role_name)
                    .font(theme.typography.semibold_font(theme.typography.xs))
                    .color(role_col),
            );
        });
}
