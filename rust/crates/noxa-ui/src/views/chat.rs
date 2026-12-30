//! Virtualized Midnight Channel Chat, 2-Column Arctic DM View (`arctic-dm.css`),
//! and 5-Column Sortable File Browser (`files.css`).
//!
//! Features variable-height row virtualization, grouped transparent hover-only
//! channel messages, floating hover action pills + right-click context menus,
//! inline markdown/code blocks/`@mention` pills, proportional progress-bar
//! Polls, Voice Note waveform players, 2-column YouTube/Video/X preview cards,
//! slide-over Thread drawer, multi-line Shift+Enter composer, and 2-column
//! Arctic DM split with left/right chat bubbles and 3-dot typing indicator.

use std::collections::HashMap;
use std::hash::{Hash, Hasher};

use egui::{
    Align2, Color32, CornerRadius, CursorIcon, Id, Key, PopupCloseBehavior, Rect, ScrollArea,
    Sense, Stroke, StrokeKind, TextEdit, Ui, Vec2, WidgetInfo, accesskit::Role, pos2, vec2,
};

use crate::animations::AnimationClock;
use crate::model::{
    AdminTab, AttachmentItem, CenterViewMode, ChatMessageItem, ComposerScope, DeliveryReceipt,
    DmConversationItem, E2eeBadgeState, FileSortColumn, LinkPreviewKind, PresenceStatus,
    ServerTabState, UiAction, UiState, is_safe_http_url, safe_unit_f32, sanitize_display_text,
    sanitize_multiline_text, server_initial,
};
use crate::theme::{Theme, avatar_color_for_key, parse_hex_color, rgb};
use crate::widgets::{
    BadgeTone, ButtonVariant, Icon, badge_pill, button, button_enabled, icon_button_sized,
    icon_button_sized_visible, inline_icon, named_region, paint_avatar, paint_icon,
    paint_status_dot, search_input,
};

/// Per-conversation measured row-height cache for variable-height virtualization.
#[derive(Clone, Default)]
struct ChatHeightCache {
    last_width: f32,
    heights: HashMap<u64, (u64, f32)>,
}

fn message_layout_fingerprint(msg: &ChatMessageItem, grouped: bool, bubble_mode: bool) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    msg.is_system.hash(&mut h);
    grouped.hash(&mut h);
    bubble_mode.hash(&mut h);
    msg.text.len().hash(&mut h);
    msg.edited.hash(&mut h);
    msg.pinned.hash(&mut h);
    msg.saved.hash(&mut h);
    msg.reply_to.is_some().hash(&mut h);
    msg.attachments.len().hash(&mut h);
    for a in &msg.attachments {
        (a.upload_progress.is_some() || a.download_progress.is_some()).hash(&mut h);
        a.is_voice_note.hash(&mut h);
    }
    msg.poll.as_ref().map(|p| p.options.len()).hash(&mut h);
    msg.link_preview.is_some().hash(&mut h);
    msg.reactions.len().hash(&mut h);
    (msg.thread_count > 0).hash(&mut h);
    h.finish()
}

fn estimate_message_height(
    msg: &ChatMessageItem,
    row_width: f32,
    theme: &Theme,
    grouped: bool,
    bubble_mode: bool,
) -> f32 {
    let gap = if grouped { 2.0 } else { theme.spacing.row_gap };
    if msg.is_system {
        return 24.0 + gap;
    }
    let effective_w = if bubble_mode {
        (row_width * 0.72).clamp(160.0, 580.0)
    } else {
        (row_width - 76.0).max(160.0)
    };
    let avg_char_w = (theme.typography.body * 0.52).max(5.5);
    let chars_per_line = (effective_w / avg_char_w).max(16.0);
    let line_h = theme.typography.body * 1.45;
    let explicit_lines = msg
        .text
        .split('\n')
        .map(|seg| ((seg.chars().count().max(1) as f32) / chars_per_line).ceil())
        .sum::<f32>()
        .max(1.0);

    let base_h = if bubble_mode {
        40.0
    } else if grouped {
        14.0
    } else {
        42.0
    };
    let mut h = base_h + explicit_lines * line_h;
    if msg.reply_to.is_some() {
        h += 24.0;
    }
    for att in &msg.attachments {
        h += if att.is_voice_note { 54.0 } else { 62.0 };
        if att.upload_progress.is_some() || att.download_progress.is_some() {
            h += 20.0;
        }
    }
    if let Some(poll) = &msg.poll {
        h += 44.0 + (poll.options.len() as f32) * 38.0;
    }
    if msg.link_preview.is_some() {
        h += 120.0;
    }
    if !msg.reactions.is_empty() || msg.thread_count > 0 {
        h += 36.0;
    }
    h + gap
}

/// Render the center chat / Arctic DM / 5-column files pane.
pub fn render(
    ui: &mut Ui,
    theme: &Theme,
    state: &mut UiState,
    actions: &mut Vec<UiAction>,
    anim: &AnimationClock,
) {
    let Some(srv) = state.active_server_mut() else {
        return;
    };

    named_region(ui, "chat-main", Role::Main, "Messages", |ui| {
        if srv.center_mode == CenterViewMode::DirectMessages {
            render_arctic_dm_workspace(ui, theme, srv, actions, anim);
            return;
        }

        // Channel header (`#chat-head`, 76px with painted bottom border)
        render_channel_header(ui, theme, srv, actions);

        // Midnight channel tabs (`#center-tabs`, 44px with 2px accent underline)
        render_channel_tab_strip(ui, theme, srv, actions);

        // Optional inline search bar
        if srv.chat_search_open {
            render_inline_search_bar(ui, theme, srv, actions);
        }

        // Recording notice banner
        render_recording_banner(ui, theme, srv);

        // 5-Column File Browser vs Virtualized Channel Chat (+ optional slide-over Thread drawer)
        if srv.center_mode == CenterViewMode::ChannelFiles {
            render_files_pane(ui, theme, srv, actions);
            return;
        }

        let can_open_thread_drawer = ui.available_width() >= 480.0;
        let thread_open = srv.active_thread_msg_id.is_some() && can_open_thread_drawer;
        if thread_open {
            let drawer_w = 290.0_f32.min(ui.available_width() * 0.42);
            egui::Panel::right("noxa-thread-drawer")
                .exact_size(drawer_w)
                .frame(
                    egui::Frame::NONE
                        .fill(theme.colors.bg_raised)
                        .stroke(Stroke::new(1.0, theme.colors.border)),
                )
                .show(ui, |ui| {
                    render_thread_drawer(ui, theme, srv, actions);
                });
        }

        render_chat_body_and_composer(
            ui,
            theme,
            srv,
            actions,
            anim,
            false,
            false,
            can_open_thread_drawer,
        );
    });
}

/// Compact embedded chat log + composer used by Split Stage and Theater side panel (`views/stage.rs`).
pub(crate) fn render_embedded_chat_pane(
    ui: &mut Ui,
    theme: &Theme,
    srv: &mut ServerTabState,
    actions: &mut Vec<UiAction>,
    anim: &AnimationClock,
) {
    render_chat_body_and_composer(ui, theme, srv, actions, anim, false, true, false);
}

/// 2-Column Arctic DM View (`arctic-dm.css`: 250-300px conversation list + right bubble thread).
fn render_arctic_dm_workspace(
    ui: &mut Ui,
    theme: &Theme,
    srv: &mut ServerTabState,
    actions: &mut Vec<UiAction>,
    anim: &AnimationClock,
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

    if srv.chat_search_open {
        render_inline_search_bar(ui, theme, srv, actions);
    }

    render_recording_banner(ui, theme, srv);
    render_chat_body_and_composer(ui, theme, srv, actions, anim, true, false, false);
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

                    let title_budget = (ui.available_width() - 230.0).clamp(80.0, 260.0);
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
                    if let Some(secs) = dm.disappearing_ttl_secs {
                        badge_pill(
                            ui,
                            theme,
                            &format!("Disappearing {secs}s"),
                            BadgeTone::Neutral,
                        );
                    }
                } else {
                    ui.label(
                        egui::RichText::new("Direct Messages")
                            .font(theme.typography.display_semibold_font(15.5))
                            .color(c.text),
                    );
                }

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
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

/// Midnight channel header (`#chat-head`, `workspace.css:99-112`, `midnight.css:36-37`):
/// 76px min height, plain 19.6px/650 name (no `#` prefix), 13px topic with tooltip,
/// `{n} in voice` plain label, Go action order (`details`, `search`, `•••`), painted 1px border.
fn render_channel_header(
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
fn render_channel_tab_strip(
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

fn render_inline_search_bar(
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

fn render_recording_banner(ui: &mut Ui, theme: &Theme, srv: &ServerTabState) {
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

/// Shared virtualized message list + typing indicator + send-error banner + composer.
#[allow(clippy::too_many_arguments)]
fn render_chat_body_and_composer(
    ui: &mut Ui,
    theme: &Theme,
    srv: &mut ServerTabState,
    actions: &mut Vec<UiAction>,
    anim: &AnimationClock,
    bubble_mode: bool,
    embedded: bool,
    allow_thread_drawer: bool,
) {
    let c = &theme.colors;

    // Reserve composer at the bottom via stable Panel::bottom ID so toggling Reply
    // or send errors never drops TextEdit focus, cursor, or undo state.
    let typing_active = bubble_mode
        && srv
            .active_dm()
            .is_some_and(|dm| !dm.typing_peers.is_empty());
    let composer_default_h = 76.0
        + if srv.reply_to.is_some() { 34.0 } else { 0.0 }
        + if srv.send_error.is_some() { 32.0 } else { 0.0 }
        + if typing_active { 30.0 } else { 0.0 };
    let composer_panel_id = Id::unique(("noxa-chat-composer-panel", embedded));
    egui::Panel::bottom(composer_panel_id)
        .default_size(composer_default_h)
        .frame(egui::Frame::NONE)
        .show(ui, |ui| {
            // 3-dot Arctic DM typing indicator (`arctic-dm.css #chat-typing`)
            if bubble_mode
                && let Some(dm) = srv.active_dm()
                && !dm.typing_peers.is_empty()
            {
                render_arctic_typing_bubble(ui, theme, &dm.typing_peers);
            }

            // Send-error banner with non-destructive Restore Draft
            if let Some(err) = srv.send_error.clone() {
                let safe_err = sanitize_display_text(&err);
                egui::Frame::NONE
                    .inner_margin(egui::Margin::symmetric(16, 4))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.label(
                                egui::RichText::new(&safe_err)
                                    .size(theme.typography.sm)
                                    .color(c.danger),
                            );
                            if srv.last_submitted_draft.is_some()
                                && button(ui, theme, "Restore Draft", ButtonVariant::Secondary)
                                    .clicked()
                                && let Some((draft_text, draft_reply)) =
                                    srv.last_submitted_draft.take()
                            {
                                srv.restore_failed_send(draft_text, draft_reply);
                                srv.send_error = None;
                            }
                        });
                    });
            }

            render_composer(ui, theme, srv, actions, embedded);
        });

    let log_height = ui.available_height().max(80.0);

    // Apply inline search query ONLY while the search bar is open, and scope channel
    // pinned/saved filters strictly to channel chat (never silently hiding DM messages).
    let active_query = if srv.chat_search_open && !embedded {
        srv.chat_search_query.trim().to_ascii_lowercase()
    } else {
        String::new()
    };
    let apply_pin_save_filters = !embedded && !bubble_mode;
    let needs_filter =
        (apply_pin_save_filters && (srv.pinned_only || srv.saved_only)) || !active_query.is_empty();

    let filtered_indices: Option<Vec<usize>> = if needs_filter {
        Some(
            srv.messages
                .iter()
                .enumerate()
                .filter(|(_, m)| {
                    if apply_pin_save_filters && srv.pinned_only && !m.pinned {
                        return false;
                    }
                    if apply_pin_save_filters && srv.saved_only && !m.saved {
                        return false;
                    }
                    if !active_query.is_empty()
                        && !m.text.to_ascii_lowercase().contains(&active_query)
                        && !m.author_name.to_ascii_lowercase().contains(&active_query)
                    {
                        return false;
                    }
                    true
                })
                .map(|(i, _)| i)
                .collect(),
        )
    } else {
        None
    };

    let visible_count = filtered_indices
        .as_ref()
        .map_or(srv.messages.len(), Vec::len);

    // Variable-height virtualized chat log with measured & cached per-row heights.
    let cache_id = Id::unique((
        "chat-row-heights",
        embedded,
        bubble_mode,
        srv.tab_id.as_str(),
        srv.active_channel_id,
        srv.active_dm_id.as_deref().unwrap_or(""),
    ));
    let h_margin: i8 = if embedded { 10 } else { 24 };
    let row_width = (ui.available_width() - f32::from(h_margin) * 2.0).max(160.0);
    let mut cache = ui
        .ctx()
        .data(|d| d.get_temp::<ChatHeightCache>(cache_id).unwrap_or_default());
    if (cache.last_width - row_width).abs() > 1.0 {
        cache.heights.clear();
        cache.last_width = row_width;
    }

    let is_grouped_at = |pos: usize| -> bool {
        if bubble_mode || pos == 0 {
            return false;
        }
        let cur_idx = filtered_indices.as_ref().map_or(pos, |v| v[pos]);
        let prev_idx = filtered_indices.as_ref().map_or(pos - 1, |v| v[pos - 1]);
        let cur = &srv.messages[cur_idx];
        let prev = &srv.messages[prev_idx];
        let same_window = if cur.sent_at_ms > 0 && prev.sent_at_ms > 0 {
            let delta = (cur.sent_at_ms - prev.sent_at_ms).abs();
            let same_day =
                cur.sent_at_ms.div_euclid(86_400_000) == prev.sent_at_ms.div_euclid(86_400_000);
            same_day && delta <= 300_000
        } else {
            !cur.timestamp.is_empty() && cur.timestamp == prev.timestamp
        };
        !cur.is_system
            && !prev.is_system
            && cur.reply_to.is_none()
            && !cur.author_uid.is_empty()
            && cur.author_uid == prev.author_uid
            && cur.e2ee_state == prev.e2ee_state
            && same_window
    };

    let mut offsets = Vec::with_capacity(visible_count + 1);
    offsets.push(0.0_f32);
    for pos in 0..visible_count {
        let msg_idx = filtered_indices.as_ref().map_or(pos, |v| v[pos]);
        let msg = &srv.messages[msg_idx];
        let grouped = is_grouped_at(pos);
        let fp = message_layout_fingerprint(msg, grouped, bubble_mode);
        let h = cache
            .heights
            .get(&msg.id)
            .and_then(|&(cached_fp, cached_h)| (cached_fp == fp).then_some(cached_h))
            .unwrap_or_else(|| {
                estimate_message_height(msg, row_width, theme, grouped, bubble_mode)
            });
        let next = offsets.last().copied().unwrap_or(0.0) + h;
        offsets.push(next);
    }
    let total_height = offsets.last().copied().unwrap_or(0.0);

    let list_builder = egui::UiBuilder::new()
        .id_salt(if embedded {
            "embedded-chat-log"
        } else {
            "virtual-chat-log"
        })
        .accessibility_role(Role::List)
        .accessibility_label("Message history");

    let mut height_changed = false;
    let mut open_thread_local: Option<u64> = None;

    ui.scope_builder(list_builder, |ui| {
        ScrollArea::vertical()
            .id_salt(if embedded {
                "embedded-chat-log-scroll"
            } else {
                "chat-log-scroll"
            })
            .max_height(log_height)
            .auto_shrink([false, false])
            .stick_to_bottom(true)
            .show_viewport(ui, |ui, viewport| {
                egui::Frame::NONE
                    .inner_margin(egui::Margin::symmetric(h_margin, 14))
                    .show(ui, |ui| {
                        ui.set_min_width(row_width);
                        if visible_count == 0 {
                            let has_filter = !srv.chat_search_query.trim().is_empty();
                            let empty_msg = if has_filter {
                                "No messages match your search."
                            } else if srv.center_mode == CenterViewMode::DirectMessages {
                                if srv.active_dm().is_none() {
                                    "Select a direct message conversation from the sidebar."
                                } else {
                                    "No messages in this conversation yet."
                                }
                            } else if srv.composer_scope == ComposerScope::Server {
                                "No server-wide messages yet."
                            } else if srv.active_channel_id <= 0 && srv.voice_channel_id <= 0 {
                                "Join a channel to see its chat — or pick Server below."
                            } else if srv
                                .active_channel()
                                .is_some_and(|ch| ch.system_kind == "home")
                            {
                                "Chat is disabled in the Lobby. Join a voice channel, use a text channel, or send a direct message."
                            } else {
                                "No messages in this channel yet."
                            };
                            ui.label(
                                egui::RichText::new(empty_msg)
                                    .size(13.0)
                                    .italics()
                                    .color(c.text_faint),
                            );
                            return;
                        }

                        let first = offsets
                            .partition_point(|&y| y < viewport.min.y)
                            .saturating_sub(2)
                            .min(visible_count);
                        let last = (offsets.partition_point(|&y| y <= viewport.max.y) + 1)
                            .min(visible_count);

                        let top_space = offsets[first];
                        if top_space > 0.0 {
                            ui.add_space(top_space);
                        }

                        let mut rendered_delta = 0.0_f32;
                        for pos in first..last {
                            let msg_idx = filtered_indices.as_ref().map_or(pos, |v| v[pos]);
                            let msg = &srv.messages[msg_idx];
                            let grouped = is_grouped_at(pos);
                            let est = offsets[pos + 1] - offsets[pos];
                            let y0 = ui.cursor().min.y;
                            if bubble_mode {
                                let is_group_dm = srv.active_dm().is_some_and(|dm| dm.is_group);
                                render_dm_bubble_row(
                                    ui,
                                    theme,
                                    msg,
                                    row_width,
                                    is_group_dm,
                                    actions,
                                );
                                ui.add_space(8.0);
                            } else {
                                render_channel_message_row(
                                    ui,
                                    theme,
                                    msg,
                                    grouped,
                                    allow_thread_drawer,
                                    actions,
                                    anim,
                                    &mut open_thread_local,
                                );
                                ui.add_space(if grouped { 2.0 } else { theme.spacing.row_gap });
                            }
                            let measured = (ui.cursor().min.y - y0).max(18.0);
                            let fp = message_layout_fingerprint(msg, grouped, bubble_mode);
                            let prev = cache.heights.insert(msg.id, (fp, measured));
                            if prev.map(|(_, h)| (h - measured).abs()).unwrap_or(10.0) > 0.5 {
                                height_changed = true;
                            }
                            rendered_delta += measured - est;
                        }

                        let bottom_space = (total_height - offsets[last] - rendered_delta).max(0.0);
                        if bottom_space > 0.0 {
                            ui.add_space(bottom_space);
                        }
                    });
            });
    });

    if let Some(tid) = open_thread_local {
        srv.active_thread_msg_id = Some(tid);
        actions.push(UiAction::OpenThread(tid));
    }

    ui.ctx().data_mut(|d| d.insert_temp(cache_id, cache));
    if height_changed {
        ui.ctx().request_repaint();
    }
}

/// 3-dot Arctic DM typing indicator (`arctic-dm.css #chat-typing`).
fn render_arctic_typing_bubble(ui: &mut Ui, theme: &Theme, typing_peers: &[String]) {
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

/// Resolve the root message ID of `msg_id` by walking `reply_to` links with a cycle guard.
fn resolve_thread_root(messages: &[ChatMessageItem], msg_id: u64) -> Option<u64> {
    let mut cur = msg_id;
    let mut hops = 0usize;
    let mut root = None;
    while hops < 64 {
        let Some(m) = messages.iter().find(|m| m.id == cur) else {
            break;
        };
        let Some(parent) = m.reply_to.as_ref().map(|r| r.message_id) else {
            break;
        };
        if parent == 0 || parent == cur {
            break;
        }
        root = Some(parent);
        cur = parent;
        hops += 1;
    }
    root
}

/// Slide-over Thread Drawer showing the root message and thread replies (`midnight.css`).
fn render_thread_drawer(
    ui: &mut Ui,
    theme: &Theme,
    srv: &mut ServerTabState,
    actions: &mut Vec<UiAction>,
) {
    let c = &theme.colors;
    let Some(root_id) = srv.active_thread_msg_id else {
        return;
    };
    let root_msg = srv.messages.iter().find(|m| m.id == root_id).cloned();
    let replies: Vec<ChatMessageItem> = srv
        .messages
        .iter()
        .filter(|m| m.id != root_id && resolve_thread_root(&srv.messages, m.id) == Some(root_id))
        .cloned()
        .collect();

    egui::Frame::NONE
        .inner_margin(egui::Margin::symmetric(12, 10))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                inline_icon(ui, Icon::Thread, 15.0, c.accent);
                ui.label(
                    egui::RichText::new("Thread")
                        .font(theme.typography.semibold_font(theme.typography.md))
                        .color(c.text),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if icon_button_sized(
                        ui,
                        theme,
                        Icon::Close,
                        "Close thread drawer",
                        vec2(24.0, 24.0),
                        false,
                        false,
                    )
                    .clicked()
                    {
                        srv.active_thread_msg_id = None;
                    }
                });
            });
        });
    ui.separator();

    ScrollArea::vertical()
        .id_salt(("thread-drawer-scroll", root_id))
        .auto_shrink([false, false])
        .show(ui, |ui| {
            egui::Frame::NONE
                .inner_margin(egui::Margin::same(12))
                .show(ui, |ui| {
                    if let Some(root) = &root_msg {
                        egui::Frame::NONE
                            .fill(c.bg_panel)
                            .stroke(c.border_stroke())
                            .corner_radius(CornerRadius::same(theme.radius.md))
                            .inner_margin(egui::Margin::same(10))
                            .show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    ui.label(
                                        egui::RichText::new(sanitize_display_text(
                                            &root.author_name,
                                        ))
                                        .strong()
                                        .color(c.accent),
                                    );
                                    ui.label(
                                        egui::RichText::new(sanitize_display_text(&root.timestamp))
                                            .font(theme.typography.mono_font(theme.typography.xs))
                                            .color(c.text_faint),
                                    );
                                });
                                ui.add_space(4.0);
                                ui.add(
                                    egui::Label::new(
                                        egui::RichText::new(sanitize_multiline_text(&root.text))
                                            .size(theme.typography.sm)
                                            .color(c.text),
                                    )
                                    .wrap()
                                    .selectable(true),
                                );
                            });
                        ui.add_space(8.0);
                        if button(ui, theme, "Reply in thread", ButtonVariant::Secondary).clicked()
                        {
                            actions.push(UiAction::ReplyToMessage(root.id));
                        }
                        ui.add_space(10.0);
                        ui.label(
                            egui::RichText::new(format!(
                                "{} {}",
                                replies.len(),
                                if replies.len() == 1 {
                                    "reply"
                                } else {
                                    "replies"
                                }
                            ))
                            .font(theme.typography.semibold_font(theme.typography.xs))
                            .color(c.text_faint),
                        );
                        ui.add_space(6.0);
                        for rep in &replies {
                            egui::Frame::NONE
                                .fill(c.bg_hover.gamma_multiply(0.45))
                                .corner_radius(CornerRadius::same(theme.radius.sm))
                                .inner_margin(egui::Margin::same(8))
                                .show(ui, |ui| {
                                    ui.horizontal(|ui| {
                                        ui.label(
                                            egui::RichText::new(sanitize_display_text(
                                                &rep.author_name,
                                            ))
                                            .size(theme.typography.sm)
                                            .strong()
                                            .color(c.text),
                                        );
                                        ui.label(
                                            egui::RichText::new(sanitize_display_text(
                                                &rep.timestamp,
                                            ))
                                            .font(theme.typography.mono_font(10.5))
                                            .color(c.text_faint),
                                        );
                                    });
                                    ui.add(
                                        egui::Label::new(
                                            egui::RichText::new(sanitize_multiline_text(&rep.text))
                                                .size(theme.typography.sm)
                                                .color(c.text),
                                        )
                                        .wrap()
                                        .selectable(true),
                                    );
                                });
                            ui.add_space(6.0);
                        }
                    } else {
                        ui.label(
                            egui::RichText::new("Original thread message is not loaded.")
                                .size(theme.typography.sm)
                                .color(c.text_faint),
                        );
                    }
                });
        });
}

fn render_e2ee_pill(ui: &mut Ui, theme: &Theme, state: E2eeBadgeState) {
    match state {
        E2eeBadgeState::None => {}
        E2eeBadgeState::Encrypted => {
            badge_pill(ui, theme, "E2EE", BadgeTone::Success);
        }
        E2eeBadgeState::Verified => {
            badge_pill(ui, theme, "E2EE Verified", BadgeTone::Accent);
        }
        E2eeBadgeState::Warning => {
            badge_pill(ui, theme, "Key Warning", BadgeTone::Warn);
        }
    }
}

#[derive(Clone, Copy, Default)]
struct MessageRowHoverState {
    rect: Option<Rect>,
    any_action_focused: bool,
}

/// Arctic DM left/right chat bubble (`arctic-dm.css .msg.rich` / `.msg.rich.own`).
fn render_dm_bubble_row(
    ui: &mut Ui,
    theme: &Theme,
    msg: &ChatMessageItem,
    row_width: f32,
    is_group_dm: bool,
    actions: &mut Vec<UiAction>,
) {
    let c = &theme.colors;
    let safe_body = sanitize_multiline_text(&msg.text);
    if msg.is_system {
        ui.vertical_centered(|ui| {
            ui.label(
                egui::RichText::new(sanitize_display_text(&msg.text))
                    .size(theme.typography.xs)
                    .italics()
                    .color(c.text_faint),
            );
        });
        return;
    }

    let safe_author = sanitize_display_text(&msg.author_name);
    let safe_ts = sanitize_display_text(&msg.timestamp);
    let bubble_max_w = (row_width * 0.74).clamp(160.0, 620.0);

    let row_builder = egui::UiBuilder::new()
        .id_salt(("dm-msg", msg.id))
        .accessibility_role(Role::ListItem)
        .accessibility_label(format!(
            "{safe_author}, {safe_ts}: {}",
            sanitize_display_text(&msg.text)
        ));

    ui.scope_builder(row_builder, |ui| {
        let align_layout = if msg.is_self {
            egui::Layout::right_to_left(egui::Align::TOP)
        } else {
            egui::Layout::left_to_right(egui::Align::TOP)
        };
        ui.with_layout(align_layout, |ui| {
            let fill = if msg.is_self {
                c.bg_panel.blend(c.accent.gamma_multiply(0.11))
            } else {
                c.bg_panel
            };
            let stroke = if msg.e2ee_state == E2eeBadgeState::Warning {
                Stroke::new(1.0, c.warn.gamma_multiply(0.55))
            } else if msg.is_self {
                Stroke::new(1.0, c.accent.gamma_multiply(0.28))
            } else {
                c.border_stroke()
            };

            let frame_resp = egui::Frame::NONE
                .fill(fill)
                .stroke(stroke)
                .corner_radius(CornerRadius::same(14))
                .inner_margin(egui::Margin::symmetric(14, 9))
                .show(ui, |ui| {
                    ui.set_max_width(bubble_max_w);
                    ui.with_layout(egui::Layout::top_down(egui::Align::Min), |ui| {
                        // Sender identity header inside incoming group DM bubbles
                        if is_group_dm && !msg.is_self && !safe_author.is_empty() {
                            ui.label(
                                egui::RichText::new(&safe_author)
                                    .size(theme.typography.xs)
                                    .strong()
                                    .color(c.accent),
                            );
                            ui.add_space(2.0);
                        }

                        // Reply chip if replying
                        if let Some(reply) = &msg.reply_to {
                            render_reply_chip(ui, theme, reply);
                            ui.add_space(4.0);
                        }

                        // Markdown / code / mentions body
                        render_rich_message_body(ui, theme, &safe_body, actions);

                        // Attachments (Arctic `.file-chip` or Voice Note waveform)
                        for att in &msg.attachments {
                            ui.add_space(4.0);
                            if att.is_voice_note {
                                render_voice_note_card(ui, theme, att, actions);
                            } else {
                                render_arctic_file_chip(ui, theme, att, actions);
                            }
                        }

                        // Inline poll inside DM bubble
                        if let Some(poll) = &msg.poll {
                            ui.add_space(4.0);
                            render_poll_card(ui, theme, poll, actions);
                        }

                        // Link previews
                        if let Some(preview) = &msg.link_preview {
                            ui.add_space(4.0);
                            render_link_preview(ui, theme, preview, actions);
                        }

                        // Reactions row (wrapped cleanly above metadata so narrow bubbles never crowd)
                        if !msg.reactions.is_empty() {
                            ui.add_space(4.0);
                            ui.horizontal_wrapped(|ui| {
                                for rx in &msg.reactions {
                                    let label = format!(
                                        "{} {}",
                                        sanitize_display_text(&rx.emoji),
                                        rx.count
                                    );
                                    if button(
                                        ui,
                                        theme,
                                        &label,
                                        if rx.reacted_by_self {
                                            ButtonVariant::Primary
                                        } else {
                                            ButtonVariant::Secondary
                                        },
                                    )
                                    .clicked()
                                    {
                                        actions.push(UiAction::ToggleReaction {
                                            message_id: msg.id,
                                            emoji: rx.emoji.clone(),
                                        });
                                    }
                                }
                            });
                        }

                        // Bottom-right metadata (edited + timestamp + E2EE lock + receipt)
                        ui.add_space(3.0);
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Min), |ui| {
                            if let Some(receipt) = msg.receipt {
                                render_receipt_icon(ui, theme, receipt);
                            }
                            match msg.e2ee_state {
                                E2eeBadgeState::None => {}
                                E2eeBadgeState::Encrypted => {
                                    inline_icon(ui, Icon::Lock, 11.5, c.online);
                                }
                                E2eeBadgeState::Verified => {
                                    inline_icon(ui, Icon::Shield, 11.5, c.accent);
                                }
                                E2eeBadgeState::Warning => {
                                    inline_icon(ui, Icon::Warning, 11.5, c.warn);
                                }
                            }
                            ui.label(
                                egui::RichText::new(&safe_ts)
                                    .font(theme.typography.mono_font(10.5))
                                    .color(c.text_faint),
                            );
                            if msg.edited {
                                ui.label(
                                    egui::RichText::new("(edited)")
                                        .size(10.5)
                                        .color(c.text_faint),
                                );
                            }
                        });
                    });
                })
                .response;

            // Right-click context menu on DM bubbles (no Open Thread in DM view)
            frame_resp.container_context_menu(|ui| {
                let mut ignored_thread = None;
                render_message_context_menu(ui, msg, false, actions, &mut ignored_thread);
            });
        });
    });
}

/// Midnight Channel message row (`midnight.css .msg.rich`): transparent resting surface,
/// subtle hover wash, consecutive message grouping, floating hover action bar, and
/// right-click context menu.
#[allow(clippy::too_many_arguments)]
fn render_channel_message_row(
    ui: &mut Ui,
    theme: &Theme,
    msg: &ChatMessageItem,
    grouped: bool,
    allow_thread_drawer: bool,
    actions: &mut Vec<UiAction>,
    _anim: &AnimationClock,
    open_thread_local: &mut Option<u64>,
) {
    let c = &theme.colors;
    let safe_body = sanitize_multiline_text(&msg.text);
    if msg.is_system {
        ui.vertical_centered(|ui| {
            ui.label(
                egui::RichText::new(sanitize_display_text(&msg.text))
                    .size(theme.typography.sm)
                    .italics()
                    .color(c.text_faint),
            );
        });
        return;
    }

    let safe_author = sanitize_display_text(&msg.author_name);
    let safe_ts = sanitize_display_text(&msg.timestamp);
    let row_builder = egui::UiBuilder::new()
        .id_salt(("msg", msg.id))
        .accessibility_role(Role::ListItem)
        .accessibility_label(format!(
            "{safe_author}, {safe_ts}: {}",
            sanitize_display_text(&msg.text)
        ));

    let state_id = Id::unique(("msg-row-hover-state", msg.id));
    let prev_state = ui.ctx().data(|d| {
        d.get_temp::<MessageRowHoverState>(state_id)
            .unwrap_or_default()
    });
    let row_hovered = prev_state.rect.is_some_and(|r| ui.rect_contains_pointer(r));
    let show_toolbar = row_hovered || prev_state.any_action_focused;
    let mut any_action_focused = false;

    ui.scope_builder(row_builder, |ui| {
        // Transparent at rest (`midnight.css`), solid `#070d12` (`bg_raised`) hover wash
        let fill = if row_hovered {
            c.bg_raised
        } else {
            Color32::TRANSPARENT
        };
        let frame_resp = egui::Frame::NONE
            .fill(fill)
            .corner_radius(CornerRadius::same(8))
            .inner_margin(egui::Margin::symmetric(10, if grouped { 3 } else { 8 }))
            .show(ui, |ui| {
                ui.horizontal_top(|ui| {
                    // Sender avatar column (34px wide; hidden on grouped continuations, shows faint hover timestamp)
                    if grouped {
                        let (ts_r, _) = ui.allocate_exact_size(vec2(34.0, 20.0), Sense::hover());
                        if show_toolbar {
                            ui.painter().text(
                                ts_r.center(),
                                Align2::CENTER_CENTER,
                                &safe_ts,
                                theme.typography.body_font(10.5),
                                c.text_faint,
                            );
                        }
                    } else {
                        let (av_rect, _) = ui.allocate_exact_size(vec2(34.0, 34.0), Sense::hover());
                        let av_color = parse_hex_color(&msg.author_color_hex)
                            .unwrap_or_else(|| avatar_color_for_key(&msg.author_uid));
                        let single_initial: String = msg.author_initials.chars().take(1).collect();
                        paint_avatar(
                            ui,
                            theme,
                            av_rect.center(),
                            16.0,
                            av_color,
                            &single_initial,
                            None,
                        );
                    }

                    ui.vertical(|ui| {
                        // Skip empty header row on grouped continuations (Audit #4)
                        if !grouped {
                            ui.horizontal(|ui| {
                                ui.set_min_height(20.0);
                                ui.label(
                                    egui::RichText::new(&safe_author)
                                        .font(theme.typography.semibold_font(14.0))
                                        .color(if msg.is_self { c.accent } else { c.text }),
                                );
                                ui.label(
                                    egui::RichText::new(&safe_ts)
                                        .font(theme.typography.body_font(11.2))
                                        .color(c.text_faint),
                                );
                                match msg.e2ee_state {
                                    E2eeBadgeState::None => {}
                                    E2eeBadgeState::Encrypted => {
                                        inline_icon(
                                            ui,
                                            Icon::Lock,
                                            13.0,
                                            c.text_dim.gamma_multiply(0.75),
                                        );
                                    }
                                    E2eeBadgeState::Verified => {
                                        inline_icon(
                                            ui,
                                            Icon::Shield,
                                            13.0,
                                            c.text_dim.gamma_multiply(0.85),
                                        );
                                    }
                                    E2eeBadgeState::Warning => {
                                        inline_icon(ui, Icon::Warning, 13.0, c.warn);
                                    }
                                }
                                if let Some(receipt) = msg.receipt {
                                    render_receipt_icon(ui, theme, receipt);
                                }
                            });
                        }

                        // Reply chip
                        if let Some(reply) = &msg.reply_to {
                            render_reply_chip(ui, theme, reply);
                        }

                        // Selectable body with markdown code blocks & @mention pills
                        render_rich_message_body(ui, theme, &safe_body, actions);

                        if msg.edited {
                            ui.label(
                                egui::RichText::new("(edited)")
                                    .size(10.0)
                                    .color(c.text_faint),
                            );
                        }

                        // Attachments & voice notes
                        for att in &msg.attachments {
                            ui.add_space(4.0);
                            if att.is_voice_note {
                                render_voice_note_card(ui, theme, att, actions);
                            } else {
                                render_attachment_card(ui, theme, att, actions);
                            }
                        }

                        // Proportional progress-bar Poll
                        if let Some(poll) = &msg.poll {
                            ui.add_space(4.0);
                            render_poll_card(ui, theme, poll, actions);
                        }

                        // 2-column Link / YouTube / X preview card
                        if let Some(preview) = &msg.link_preview {
                            ui.add_space(4.0);
                            render_link_preview(ui, theme, preview, actions);
                        }

                        // Reactions + thread count chip (Go-style pill chips: min 34x28, r14, 11.9px)
                        if !msg.reactions.is_empty() || msg.thread_count > 0 {
                            ui.add_space(4.0);
                            ui.horizontal_wrapped(|ui| {
                                ui.spacing_mut().item_spacing = vec2(6.0, 4.0);
                                for rx in &msg.reactions {
                                    let label = format!(
                                        "{} {}",
                                        sanitize_display_text(&rx.emoji),
                                        rx.count
                                    );
                                    let g = ui.painter().layout_no_wrap(
                                        label.clone(),
                                        theme.typography.body_font(11.9),
                                        if rx.reacted_by_self {
                                            c.accent
                                        } else {
                                            c.text_dim
                                        },
                                    );
                                    let pw = (g.size().x + 18.0).max(34.0);
                                    let (pr, presp) =
                                        ui.allocate_exact_size(vec2(pw, 26.0), Sense::click());
                                    presp.widget_info(|| {
                                        WidgetInfo::selected(
                                            Role::Button,
                                            true,
                                            rx.reacted_by_self,
                                            &label,
                                        )
                                    });
                                    if ui.is_rect_visible(pr) {
                                        let bg = if rx.reacted_by_self {
                                            c.accent_dim
                                        } else if presp.hovered() {
                                            c.bg_hover
                                        } else {
                                            c.bg_panel
                                        };
                                        let bd = if rx.reacted_by_self {
                                            c.border_accent
                                        } else {
                                            c.border
                                        };
                                        ui.painter().rect(
                                            pr,
                                            CornerRadius::same(13),
                                            bg,
                                            Stroke::new(1.0, bd),
                                            StrokeKind::Inside,
                                        );
                                        ui.painter().galley(
                                            pos2(
                                                pr.center().x - g.size().x * 0.5,
                                                pr.center().y - g.size().y * 0.5,
                                            ),
                                            g,
                                            if rx.reacted_by_self {
                                                c.accent
                                            } else {
                                                c.text_dim
                                            },
                                        );
                                    }
                                    if presp.on_hover_cursor(CursorIcon::PointingHand).clicked() {
                                        actions.push(UiAction::ToggleReaction {
                                            message_id: msg.id,
                                            emoji: rx.emoji.clone(),
                                        });
                                    }
                                }
                                if msg.thread_count > 0 {
                                    let thread_label = format!("{} replies", msg.thread_count);
                                    if button_enabled(
                                        ui,
                                        theme,
                                        &thread_label,
                                        ButtonVariant::Ghost,
                                        allow_thread_drawer,
                                    )
                                    .clicked()
                                    {
                                        *open_thread_local = Some(msg.id);
                                    }
                                }
                            });
                        }
                    });
                });
            })
            .response;

        // Floating overlay hover action bar (`midnight.css .msg-actions`, top-right of row, zero layout shift).
        // Buttons stay mounted for keyboard focus traversal; only visuals are gated on `show_toolbar`.
        let btn_count = 5 + usize::from(allow_thread_drawer) + usize::from(msg.is_self);
        let bar_w = (btn_count as f32) * 26.0 + 8.0;
        let bar_rect = Rect::from_min_size(
            pos2(
                (frame_resp.rect.right() - bar_w - 6.0).max(frame_resp.rect.left() + 4.0),
                (frame_resp.rect.top() - 6.0).max(ui.clip_rect().top()),
            ),
            vec2(bar_w, 26.0),
        );
        if show_toolbar {
            ui.painter().rect(
                bar_rect,
                CornerRadius::same(7),
                c.bg_panel,
                c.border_stroke(),
                StrokeKind::Inside,
            );
        }
        ui.scope_builder(
            egui::UiBuilder::new().max_rect(bar_rect.shrink(2.0)),
            |ui| {
                ui.horizontal_centered(|ui| {
                    ui.spacing_mut().item_spacing.x = 2.0;
                    let copy_r = icon_button_sized_visible(
                        ui,
                        theme,
                        Icon::Copy,
                        "Copy message text",
                        vec2(24.0, 22.0),
                        false,
                        false,
                        show_toolbar,
                    );
                    any_action_focused |= copy_r.has_focus();
                    if copy_r.clicked() {
                        ui.ctx().copy_text(safe_body.clone());
                        actions.push(UiAction::CopyMessageText(msg.id));
                    }

                    let react_r = icon_button_sized_visible(
                        ui,
                        theme,
                        Icon::Emoji,
                        "Quick react",
                        vec2(24.0, 22.0),
                        false,
                        false,
                        show_toolbar,
                    );
                    any_action_focused |= react_r.has_focus();
                    if react_r.clicked() {
                        actions.push(UiAction::ToggleReaction {
                            message_id: msg.id,
                            emoji: "👍".to_owned(),
                        });
                    }

                    let reply_r = icon_button_sized_visible(
                        ui,
                        theme,
                        Icon::Reply,
                        "Reply to message",
                        vec2(24.0, 22.0),
                        false,
                        false,
                        show_toolbar,
                    );
                    any_action_focused |= reply_r.has_focus();
                    if reply_r.clicked() {
                        actions.push(UiAction::ReplyToMessage(msg.id));
                    }

                    if allow_thread_drawer {
                        let thread_r = icon_button_sized_visible(
                            ui,
                            theme,
                            Icon::Thread,
                            "Open thread",
                            vec2(24.0, 22.0),
                            false,
                            false,
                            show_toolbar,
                        );
                        any_action_focused |= thread_r.has_focus();
                        if thread_r.clicked() {
                            *open_thread_local = Some(msg.id);
                        }
                    }

                    let pin_r = icon_button_sized_visible(
                        ui,
                        theme,
                        Icon::Pin,
                        if msg.pinned {
                            "Unpin message"
                        } else {
                            "Pin message"
                        },
                        vec2(24.0, 22.0),
                        msg.pinned,
                        false,
                        show_toolbar,
                    );
                    any_action_focused |= pin_r.has_focus();
                    if pin_r.clicked() {
                        actions.push(UiAction::TogglePinMessage(msg.id));
                    }

                    let save_r = icon_button_sized_visible(
                        ui,
                        theme,
                        Icon::Bookmark,
                        if msg.saved {
                            "Remove from saved"
                        } else {
                            "Save message"
                        },
                        vec2(24.0, 22.0),
                        msg.saved,
                        false,
                        show_toolbar,
                    );
                    any_action_focused |= save_r.has_focus();
                    if save_r.clicked() {
                        actions.push(UiAction::ToggleSaveMessage(msg.id));
                    }

                    if msg.is_self {
                        let del_r = icon_button_sized_visible(
                            ui,
                            theme,
                            Icon::Trash,
                            "Delete message",
                            vec2(24.0, 22.0),
                            false,
                            true,
                            show_toolbar,
                        );
                        any_action_focused |= del_r.has_focus();
                        if del_r.clicked() {
                            actions.push(UiAction::DeleteMessage(msg.id));
                        }
                    }
                });
            },
        );

        frame_resp.container_context_menu(|ui| {
            render_message_context_menu(ui, msg, allow_thread_drawer, actions, open_thread_local);
        });

        let now_hovered = ui.rect_contains_pointer(frame_resp.rect);
        let new_state = MessageRowHoverState {
            rect: Some(frame_resp.rect),
            any_action_focused,
        };
        ui.ctx().data_mut(|d| d.insert_temp(state_id, new_state));
        if (now_hovered != row_hovered) || (any_action_focused != prev_state.any_action_focused) {
            ui.ctx().request_repaint();
        }
    });
}

fn render_message_context_menu(
    ui: &mut Ui,
    msg: &ChatMessageItem,
    allow_thread_drawer: bool,
    actions: &mut Vec<UiAction>,
    open_thread_local: &mut Option<u64>,
) {
    ui.set_min_width(164.0);
    if ui.button("Reply").clicked() {
        actions.push(UiAction::ReplyToMessage(msg.id));
        ui.close();
    }
    if allow_thread_drawer && ui.button("Open Thread").clicked() {
        *open_thread_local = Some(msg.id);
        ui.close();
    }
    if ui.button("Copy Text").clicked() {
        ui.ctx().copy_text(sanitize_multiline_text(&msg.text));
        actions.push(UiAction::CopyMessageText(msg.id));
        ui.close();
    }
    ui.separator();
    if ui
        .button(if msg.pinned {
            "Unpin Message"
        } else {
            "Pin Message"
        })
        .clicked()
    {
        actions.push(UiAction::TogglePinMessage(msg.id));
        ui.close();
    }
    if ui
        .button(if msg.saved {
            "Remove from Saved"
        } else {
            "Save Message"
        })
        .clicked()
    {
        actions.push(UiAction::ToggleSaveMessage(msg.id));
        ui.close();
    }
    if msg.is_self {
        ui.separator();
        if ui.button("Delete Message").clicked() {
            actions.push(UiAction::DeleteMessage(msg.id));
            ui.close();
        }
    }
}

fn render_receipt_icon(ui: &mut Ui, theme: &Theme, receipt: DeliveryReceipt) {
    let c = &theme.colors;
    match receipt {
        DeliveryReceipt::Sending => {
            ui.label(
                egui::RichText::new("…")
                    .size(theme.typography.xs)
                    .color(c.text_faint),
            );
        }
        DeliveryReceipt::Sent => {
            inline_icon(ui, Icon::Check, 12.0, c.text_faint);
        }
        DeliveryReceipt::Delivered => {
            inline_icon(ui, Icon::DoubleCheck, 13.0, c.text_dim);
        }
        DeliveryReceipt::Read => {
            inline_icon(ui, Icon::DoubleCheck, 13.0, c.accent);
        }
        DeliveryReceipt::Failed => {
            inline_icon(ui, Icon::Warning, 12.0, c.danger);
        }
    }
}

fn render_reply_chip(ui: &mut Ui, theme: &Theme, reply: &crate::model::ReplyPreview) {
    let c = &theme.colors;
    let safe_reply_author = sanitize_display_text(&reply.author_name);
    let safe_excerpt = sanitize_display_text(&reply.excerpt);
    let frame = egui::Frame::NONE
        .fill(c.bg_panel)
        .corner_radius(CornerRadius::same(3))
        .inner_margin(egui::Margin::symmetric(8, 2))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                inline_icon(ui, Icon::Reply, 11.0, c.text_dim);
                ui.label(
                    egui::RichText::new(format!("{safe_reply_author}: {safe_excerpt}"))
                        .size(12.0)
                        .color(c.text_dim),
                );
            });
        });
    let r = frame.response.rect;
    ui.painter().vline(
        r.left() + 1.0,
        r.top()..=r.bottom(),
        Stroke::new(2.0, c.accent),
    );
}

/// Render selectable message text with fenced code blocks (with Copy button),
/// inline `` `code` ``, `**bold**`, and `@mention` accent pills.
fn render_rich_message_body(ui: &mut Ui, theme: &Theme, text: &str, actions: &mut Vec<UiAction>) {
    let c = &theme.colors;
    // Fast path for plain text without markdown syntax or mentions
    if !text.contains("```") && !text.contains('`') && !text.contains("**") && !text.contains('@') {
        ui.add(
            egui::Label::new(
                egui::RichText::new(text)
                    .size(theme.typography.body)
                    .color(c.text),
            )
            .wrap()
            .selectable(true),
        );
        return;
    }

    // Split by fenced code blocks (```lang\n...\n```)
    let mut rest = text;
    while !rest.is_empty() {
        if let Some(start) = rest.find("```") {
            let before = &rest[..start];
            if !before.trim().is_empty() {
                render_inline_formatted_text(ui, theme, before);
            }
            let after_open = &rest[start + 3..];
            if let Some(end) = after_open.find("```") {
                let raw_block = &after_open[..end];
                let (lang, code) = match raw_block.find('\n') {
                    Some(nl) => (raw_block[..nl].trim(), raw_block[nl + 1..].trim_end()),
                    None => ("", raw_block.trim()),
                };
                render_code_block(ui, theme, lang, code, actions);
                rest = &after_open[end + 3..];
                if let Some(stripped) = rest.strip_prefix('\n') {
                    rest = stripped;
                }
            } else {
                render_inline_formatted_text(ui, theme, &rest[start..]);
                break;
            }
        } else {
            render_inline_formatted_text(ui, theme, rest);
            break;
        }
    }
}

fn render_code_block(
    ui: &mut Ui,
    theme: &Theme,
    lang: &str,
    code: &str,
    actions: &mut Vec<UiAction>,
) {
    let c = &theme.colors;
    let safe_lang = sanitize_display_text(lang);
    egui::Frame::NONE
        .fill(c.bg)
        .stroke(c.border_stroke())
        .corner_radius(CornerRadius::same(theme.radius.md))
        .inner_margin(egui::Margin::symmetric(10, 8))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(
                    egui::RichText::new(if safe_lang.is_empty() {
                        "code"
                    } else {
                        &safe_lang
                    })
                    .font(theme.typography.mono_font(10.5))
                    .color(c.text_faint),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if icon_button_sized(
                        ui,
                        theme,
                        Icon::Copy,
                        "Copy code block",
                        vec2(22.0, 22.0),
                        false,
                        false,
                    )
                    .clicked()
                    {
                        ui.ctx().copy_text(code.to_owned());
                        actions.push(UiAction::CopyText(code.to_owned()));
                    }
                });
            });
            ui.add_space(4.0);
            ui.add(
                egui::Label::new(
                    egui::RichText::new(code)
                        .font(theme.typography.mono_font(theme.typography.sm))
                        .color(c.text),
                )
                .wrap()
                .selectable(true),
            );
        });
}

fn render_inline_formatted_text(ui: &mut Ui, theme: &Theme, text: &str) {
    let c = &theme.colors;
    let mut job = egui::text::LayoutJob::default();
    let normal_fmt = egui::TextFormat {
        font_id: theme.typography.body_font(theme.typography.body),
        color: c.text,
        ..Default::default()
    };
    let bold_fmt = egui::TextFormat {
        font_id: theme.typography.bold_font(theme.typography.body),
        color: c.text,
        ..Default::default()
    };
    let code_fmt = egui::TextFormat {
        font_id: theme.typography.mono_font(theme.typography.sm),
        color: c.accent,
        background: c.bg_panel,
        ..Default::default()
    };
    let mention_fmt = egui::TextFormat {
        font_id: theme.typography.semibold_font(theme.typography.body),
        color: c.accent,
        background: c.accent_dim,
        ..Default::default()
    };

    let bytes = text.as_bytes();
    let mut i = 0usize;
    let mut plain_start = 0usize;
    while i < bytes.len() {
        // Inline `code`
        if bytes[i] == b'`'
            && let Some(rel_end) = text[i + 1..].find('`')
            && rel_end > 0
        {
            if i > plain_start {
                job.append(&text[plain_start..i], 0.0, normal_fmt.clone());
            }
            job.append(&text[i + 1..i + 1 + rel_end], 0.0, code_fmt.clone());
            i = i + 2 + rel_end;
            plain_start = i;
            continue;
        }
        // Inline **bold**
        if bytes[i] == b'*'
            && i + 1 < bytes.len()
            && bytes[i + 1] == b'*'
            && let Some(rel_end) = text[i + 2..].find("**")
            && rel_end > 0
        {
            if i > plain_start {
                job.append(&text[plain_start..i], 0.0, normal_fmt.clone());
            }
            job.append(&text[i + 2..i + 2 + rel_end], 0.0, bold_fmt.clone());
            i = i + 4 + rel_end;
            plain_start = i;
            continue;
        }
        // @mention pill (preceded by start or whitespace)
        if bytes[i] == b'@' && (i == 0 || bytes[i - 1].is_ascii_whitespace()) {
            let mut end = i + 1;
            while end < bytes.len()
                && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_' || bytes[end] == b'-')
            {
                end += 1;
            }
            if end > i + 1 {
                if i > plain_start {
                    job.append(&text[plain_start..i], 0.0, normal_fmt.clone());
                }
                job.append(&text[i..end], 0.0, mention_fmt.clone());
                i = end;
                plain_start = i;
                continue;
            }
        }
        let ch_len = text[i..].chars().next().map_or(1, char::len_utf8);
        i += ch_len;
    }
    if plain_start < text.len() {
        job.append(&text[plain_start..], 0.0, normal_fmt);
    }

    ui.add(egui::Label::new(job).wrap().selectable(true));
}

/// Arctic DM `.file-chip` card (`40x46` icon tile + name + `size · encrypted` + download chevron).
fn render_arctic_file_chip(
    ui: &mut Ui,
    theme: &Theme,
    att: &AttachmentItem,
    actions: &mut Vec<UiAction>,
) {
    let c = &theme.colors;
    let safe_name = sanitize_display_text(&att.file_name);
    let mut meta = format_bytes(att.size_bytes);
    if att.encrypted {
        meta.push_str(" · encrypted");
    }
    let chip_w = ui.available_width().clamp(200.0, 360.0);
    let (rect, resp) = ui.allocate_exact_size(vec2(chip_w, 54.0), Sense::click());
    resp.widget_info(|| WidgetInfo::labeled(Role::Button, true, format!("Open {safe_name}")));

    if ui.is_rect_visible(rect) {
        let icon_r = Rect::from_min_size(pos2(rect.left(), rect.top() + 4.0), vec2(40.0, 46.0));
        ui.painter()
            .rect_filled(icon_r, CornerRadius::same(8), c.accent_dim);
        paint_icon(
            ui,
            Icon::Attach,
            Rect::from_center_size(icon_r.center(), Vec2::splat(18.0)),
            c.accent,
        );

        let dl_r = Rect::from_min_size(
            pos2(rect.right() - 32.0, rect.center().y - 16.0),
            vec2(32.0, 32.0),
        );
        ui.painter().rect_filled(
            dl_r,
            CornerRadius::same(8),
            if resp.hovered() {
                c.accent.gamma_multiply(0.28)
            } else {
                c.accent_dim
            },
        );
        paint_icon(
            ui,
            Icon::Download,
            Rect::from_center_size(dl_r.center(), Vec2::splat(16.0)),
            c.accent,
        );

        let text_clip = Rect::from_min_max(
            pos2(icon_r.right() + 10.0, rect.top()),
            pos2(dl_r.left() - 8.0, rect.bottom()),
        );
        ui.painter().with_clip_rect(text_clip).text(
            pos2(text_clip.left(), rect.top() + 18.0),
            Align2::LEFT_CENTER,
            &safe_name,
            theme.typography.bold_font(theme.typography.sm),
            c.text,
        );
        ui.painter().with_clip_rect(text_clip).text(
            pos2(text_clip.left(), rect.top() + 36.0),
            Align2::LEFT_CENTER,
            &meta,
            theme.typography.mono_font(10.5),
            c.text_faint,
        );
    }

    if resp.on_hover_cursor(CursorIcon::PointingHand).clicked() {
        actions.push(UiAction::OpenAttachment(att.id.clone()));
    }
    if let Some(p) = att.upload_progress.or(att.download_progress) {
        ui.add_space(4.0);
        ui.add(egui::ProgressBar::new(safe_unit_f32(p)).show_percentage());
    }
}

/// Voice Note player card with round play button, deterministic 22-bar waveform, and duration.
fn render_voice_note_card(
    ui: &mut Ui,
    theme: &Theme,
    att: &AttachmentItem,
    actions: &mut Vec<UiAction>,
) {
    let c = &theme.colors;
    let safe_name = sanitize_display_text(&att.file_name);
    let dur_text = att
        .duration_secs
        .filter(|d| d.is_finite() && *d >= 0.0)
        .map(|d| {
            let secs = d.round() as u32;
            format!("{}:{:02}", secs / 60, secs % 60)
        })
        .unwrap_or_else(|| "0:00".to_owned());

    egui::Frame::NONE
        .fill(c.bg_panel)
        .stroke(c.border_stroke())
        .corner_radius(CornerRadius::same(theme.radius.md))
        .inner_margin(egui::Margin::symmetric(10, 8))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                // Round play button (icon-only -> tooltip)
                let (play_r, play_resp) = ui.allocate_exact_size(vec2(34.0, 34.0), Sense::click());
                play_resp.widget_info(|| {
                    WidgetInfo::labeled(Role::Button, true, format!("Play voice note {safe_name}"))
                });
                if ui.is_rect_visible(play_r) {
                    ui.painter().circle(
                        play_r.center(),
                        16.5,
                        if play_resp.hovered() {
                            c.accent_dim
                        } else {
                            c.bg_hover
                        },
                        c.border_stroke(),
                    );
                    let ctr = play_r.center();
                    let tri = vec![
                        pos2(ctr.x - 4.0, ctr.y - 6.0),
                        pos2(ctr.x + 7.0, ctr.y),
                        pos2(ctr.x - 4.0, ctr.y + 6.0),
                    ];
                    ui.painter()
                        .add(egui::Shape::convex_polygon(tri, c.accent, Stroke::NONE));
                }
                if play_resp
                    .on_hover_cursor(CursorIcon::PointingHand)
                    .on_hover_text("Play voice note")
                    .clicked()
                {
                    actions.push(UiAction::OpenAttachment(att.id.clone()));
                }

                // 22-bar deterministic waveform
                let wave_w = (ui.available_width() - 62.0).clamp(110.0, 220.0);
                let (wave_r, _) = ui.allocate_exact_size(vec2(wave_w, 26.0), Sense::hover());
                if ui.is_rect_visible(wave_r) {
                    let bars = 22usize;
                    let step = wave_r.width() / bars as f32;
                    let bar_w = (step * 0.54).clamp(2.0, 4.0);
                    let mut h = std::collections::hash_map::DefaultHasher::new();
                    att.id.hash(&mut h);
                    let seed = h.finish();
                    for i in 0..bars {
                        let mix = seed
                            .wrapping_mul(6364136223846793005)
                            .wrapping_add((i as u64 + 1).wrapping_mul(1442695040888963407));
                        let amp = 0.24 + ((mix >> 48) as f32 / 65535.0) * 0.72;
                        let bh = (wave_r.height() * amp).max(4.0);
                        let bx = wave_r.left() + (i as f32 + 0.5) * step;
                        let r =
                            Rect::from_center_size(pos2(bx, wave_r.center().y), vec2(bar_w, bh));
                        ui.painter().rect_filled(
                            r,
                            CornerRadius::same(2),
                            c.accent.gamma_multiply(0.68),
                        );
                    }
                }

                ui.label(
                    egui::RichText::new(&dur_text)
                        .font(theme.typography.mono_font(theme.typography.xs))
                        .color(c.text_faint),
                );
            });
            if let Some(p) = att.upload_progress.or(att.download_progress) {
                ui.add_space(4.0);
                ui.add(egui::ProgressBar::new(safe_unit_f32(p)).show_percentage());
            }
        });
}

fn render_attachment_card(
    ui: &mut Ui,
    theme: &Theme,
    att: &AttachmentItem,
    actions: &mut Vec<UiAction>,
) {
    let c = &theme.colors;
    let safe_name = sanitize_display_text(&att.file_name);
    egui::Frame::NONE
        .fill(c.bg_panel)
        .stroke(c.border_stroke())
        .corner_radius(CornerRadius::same(theme.radius.md))
        .inner_margin(egui::Margin::symmetric(10, 8))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                badge_pill(ui, theme, file_kind_label(att), BadgeTone::Accent);
                let text_w = (ui.available_width() - 72.0).max(80.0);
                ui.allocate_ui(vec2(text_w, 34.0), |ui| {
                    ui.vertical(|ui| {
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(&safe_name)
                                    .size(theme.typography.sm)
                                    .strong()
                                    .color(c.text),
                            )
                            .truncate(),
                        );
                        let mut meta = format_bytes(att.size_bytes);
                        if att.encrypted {
                            meta.push_str(" · encrypted");
                        }
                        if let Some(dur) = att.duration_secs
                            && dur.is_finite()
                            && dur >= 0.0
                        {
                            meta.push_str(&format!(" · {dur:.1}s"));
                        }
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(meta)
                                    .font(theme.typography.mono_font(theme.typography.xs))
                                    .color(c.text_faint),
                            )
                            .truncate(),
                        );
                    });
                });
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if button(ui, theme, "Open", ButtonVariant::Secondary).clicked() {
                        actions.push(UiAction::OpenAttachment(att.id.clone()));
                    }
                });
            });
            if let Some(p) = att.upload_progress.or(att.download_progress) {
                ui.add_space(4.0);
                ui.add(egui::ProgressBar::new(safe_unit_f32(p)).show_percentage());
            }
        });
}

/// Proportional progress-bar Poll card (`midnight.css .poll-card`).
fn render_poll_card(
    ui: &mut Ui,
    theme: &Theme,
    poll: &crate::model::PollItem,
    actions: &mut Vec<UiAction>,
) {
    let c = &theme.colors;
    let safe_q = sanitize_display_text(&poll.question);
    egui::Frame::NONE
        .fill(c.bg_panel)
        .stroke(c.border_stroke())
        .corner_radius(CornerRadius::same(theme.radius.lg))
        .inner_margin(egui::Margin::same(12))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                inline_icon(ui, Icon::Poll, 15.0, c.accent);
                ui.label(
                    egui::RichText::new(&safe_q)
                        .size(theme.typography.body)
                        .strong()
                        .color(c.text),
                );
                if poll.closed {
                    badge_pill(ui, theme, "Closed", BadgeTone::Neutral);
                }
            });
            ui.add_space(6.0);

            let bar_w = ui.available_width().clamp(160.0, 460.0);
            for opt in &poll.options {
                let pct = if poll.total_votes > 0 {
                    safe_unit_f32(opt.votes as f32 / poll.total_votes as f32)
                } else {
                    0.0
                };
                let safe_opt = sanitize_display_text(&opt.label);
                let (rect, resp) = ui.allocate_exact_size(
                    vec2(bar_w, 32.0),
                    if poll.closed {
                        Sense::hover()
                    } else {
                        Sense::click()
                    },
                );
                resp.widget_info(|| {
                    WidgetInfo::selected(Role::Button, !poll.closed, opt.voted_by_self, &safe_opt)
                });
                if ui.is_rect_visible(rect) {
                    let base_bg = if resp.hovered() && !poll.closed {
                        c.bg_hover
                    } else {
                        c.bg_raised
                    };
                    let border = if opt.voted_by_self {
                        c.border_accent
                    } else {
                        c.border
                    };
                    ui.painter().rect(
                        rect,
                        CornerRadius::same(theme.radius.sm),
                        base_bg,
                        Stroke::new(1.0, border),
                        StrokeKind::Inside,
                    );
                    if pct > 0.0 {
                        let fill_w = (rect.width() * pct).max(4.0);
                        let fill_r =
                            Rect::from_min_size(rect.min, vec2(fill_w, rect.height())).shrink(1.0);
                        let bar_col = if opt.voted_by_self {
                            c.accent.gamma_multiply(0.32)
                        } else {
                            c.accent.gamma_multiply(0.16)
                        };
                        ui.painter().rect_filled(
                            fill_r,
                            CornerRadius::same(theme.radius.sm),
                            bar_col,
                        );
                    }
                    let stats = format!("{} ({:.0}%)", opt.votes, pct * 100.0);
                    ui.painter().text(
                        pos2(rect.right() - 10.0, rect.center().y),
                        Align2::RIGHT_CENTER,
                        &stats,
                        theme.typography.mono_font(theme.typography.xs),
                        c.text_dim,
                    );
                    let lbl_clip = Rect::from_min_max(
                        pos2(rect.left() + 10.0, rect.top()),
                        pos2((rect.right() - 84.0).max(rect.left() + 40.0), rect.bottom()),
                    );
                    ui.painter().with_clip_rect(lbl_clip).text(
                        pos2(rect.left() + 10.0, rect.center().y),
                        Align2::LEFT_CENTER,
                        &safe_opt,
                        if opt.voted_by_self {
                            theme.typography.semibold_font(theme.typography.sm)
                        } else {
                            theme.typography.body_font(theme.typography.sm)
                        },
                        c.text,
                    );
                }
                if !poll.closed && resp.on_hover_cursor(CursorIcon::PointingHand).clicked() {
                    actions.push(UiAction::VotePoll {
                        poll_id: poll.id.clone(),
                        option_id: opt.id.clone(),
                    });
                }
                ui.add_space(4.0);
            }

            ui.label(
                egui::RichText::new(format!(
                    "{} total {}",
                    poll.total_votes,
                    if poll.total_votes == 1 {
                        "vote"
                    } else {
                        "votes"
                    }
                ))
                .font(theme.typography.mono_font(theme.typography.xs))
                .color(c.text_faint),
            );
        });
}

/// 2-column YouTube / Video Portal / X Post / Generic preview card (`midnight.css`).
fn render_link_preview(
    ui: &mut Ui,
    theme: &Theme,
    preview: &crate::model::LinkPreviewCard,
    actions: &mut Vec<UiAction>,
) {
    let c = &theme.colors;
    let url_safe = is_safe_http_url(&preview.url);
    let safe_provider = sanitize_display_text(&preview.provider_label);
    let safe_site = sanitize_display_text(&preview.site);
    let safe_url = sanitize_display_text(&preview.url);
    let safe_title = sanitize_display_text(&preview.title);
    let safe_author = sanitize_display_text(&preview.author);
    let safe_desc = sanitize_display_text(&preview.description);

    let accent_bar = match preview.kind {
        LinkPreviewKind::YouTube => rgb(0xff385c),
        LinkPreviewKind::VideoPortal => rgb(0x70b7f5),
        LinkPreviewKind::XPost => c.text_dim,
        LinkPreviewKind::Generic => c.accent,
    };

    let card_w = ui.available_width().clamp(220.0, 544.0);
    let frame_resp = egui::Frame::NONE
        .fill(c.bg_panel)
        .stroke(c.border_stroke())
        .corner_radius(CornerRadius::same(10))
        .inner_margin(egui::Margin::same(12))
        .show(ui, |ui| {
            ui.set_max_width(card_w);
            let show_visual = matches!(
                preview.kind,
                LinkPreviewKind::YouTube | LinkPreviewKind::VideoPortal
            ) && ui.available_width() >= 340.0;

            ui.horizontal_top(|ui| {
                if show_visual {
                    // 144x84 video thumbnail placeholder (`midnight.css .portal-placeholder`)
                    let (thumb_r, _) = ui.allocate_exact_size(vec2(144.0, 84.0), Sense::hover());
                    ui.painter().rect(
                        thumb_r,
                        CornerRadius::same(7),
                        c.bg_hover,
                        c.border_stroke(),
                        StrokeKind::Inside,
                    );
                    if preview.image_blocked {
                        ui.painter().text(
                            thumb_r.center(),
                            Align2::CENTER_CENTER,
                            "Preview blocked",
                            theme.typography.semibold_font(11.0),
                            c.warn,
                        );
                    } else {
                        // Play triangle
                        let ctr = thumb_r.center();
                        ui.painter()
                            .circle_filled(ctr, 16.0, Color32::from_black_alpha(150));
                        ui.painter().add(egui::Shape::convex_polygon(
                            vec![
                                pos2(ctr.x - 4.0, ctr.y - 6.0),
                                pos2(ctr.x + 7.0, ctr.y),
                                pos2(ctr.x - 4.0, ctr.y + 6.0),
                            ],
                            accent_bar,
                            Stroke::NONE,
                        ));
                    }
                    ui.add_space(10.0);
                } else if preview.kind == LinkPreviewKind::XPost {
                    ui.label(
                        egui::RichText::new("X")
                            .font(theme.typography.display_bold_font(20.0))
                            .color(c.text),
                    );
                    ui.add_space(8.0);
                }

                ui.vertical(|ui| {
                    ui.horizontal(|ui| {
                        let tone = match preview.kind {
                            LinkPreviewKind::YouTube => BadgeTone::Danger,
                            LinkPreviewKind::XPost => BadgeTone::Neutral,
                            LinkPreviewKind::VideoPortal => BadgeTone::Accent,
                            LinkPreviewKind::Generic => BadgeTone::Neutral,
                        };
                        badge_pill(ui, theme, &safe_provider, tone);
                        if preview.image_blocked {
                            badge_pill(ui, theme, "Image blocked", BadgeTone::Warn);
                        }
                    });
                    if !safe_title.is_empty() {
                        ui.label(
                            egui::RichText::new(&safe_title)
                                .size(theme.typography.body)
                                .strong()
                                .color(c.text),
                        );
                    }
                    if !safe_author.is_empty() {
                        ui.label(
                            egui::RichText::new(&safe_author)
                                .size(theme.typography.sm)
                                .color(c.text_dim),
                        );
                    }
                    if !safe_desc.is_empty() {
                        ui.label(
                            egui::RichText::new(&safe_desc)
                                .size(theme.typography.sm)
                                .color(c.text_dim),
                        );
                    }
                    ui.horizontal_wrapped(|ui| {
                        let target_display = if !safe_url.is_empty() {
                            safe_url
                        } else {
                            safe_site
                        };
                        ui.label(
                            egui::RichText::new(target_display)
                                .font(theme.typography.mono_font(theme.typography.xs))
                                .color(c.text_faint),
                        );
                        if url_safe {
                            if button(ui, theme, "Open Link", ButtonVariant::Ghost).clicked() {
                                actions.push(UiAction::OpenLinkUrl(preview.url.clone()));
                            }
                        } else {
                            badge_pill(ui, theme, "Unsafe link blocked", BadgeTone::Danger);
                        }
                    });
                });
            });
        })
        .response;

    // 3px left provider accent stripe
    let bar_r = Rect::from_min_max(
        frame_resp.rect.min,
        pos2(frame_resp.rect.left() + 3.0, frame_resp.rect.bottom()),
    );
    ui.painter()
        .rect_filled(bar_r, CornerRadius::same(2), accent_bar);
}

/// 5-Column Sortable Channel File Browser (`files.css`):
/// Breadcrumbs, Upload toolbar, Search filter, Storage Quota bar, and sortable 5-column table.
fn render_files_pane(
    ui: &mut Ui,
    theme: &Theme,
    srv: &mut ServerTabState,
    actions: &mut Vec<UiAction>,
) {
    let c = &theme.colors;
    let ch_name = srv
        .active_channel()
        .map(|ch| sanitize_display_text(&ch.name))
        .unwrap_or_else(|| "lobby".to_owned());

    // Toolbar: breadcrumbs + filter + Upload button
    egui::Frame::NONE
        .inner_margin(egui::Margin::symmetric(16, 10))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                let crumb_w = (ui.available_width() - 360.0).clamp(90.0, 240.0);
                ui.allocate_ui_with_layout(
                    vec2(crumb_w, 24.0),
                    egui::Layout::left_to_right(egui::Align::Center),
                    |ui| {
                        ui.set_max_width(crumb_w);
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(format!("# {ch_name}  /  Files"))
                                    .font(theme.typography.semibold_font(theme.typography.sm))
                                    .color(c.text),
                            )
                            .truncate(),
                        );
                    },
                );
                ui.add_space(10.0);
                let search_w = (ui.available_width() - 120.0).clamp(110.0, 260.0);
                ui.allocate_ui(vec2(search_w, 28.0), |ui| {
                    search_input(
                        ui,
                        theme,
                        "files-browser-filter",
                        &mut srv.file_search_query,
                        "Filter files…",
                        "Filter channel files",
                    );
                });
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if button(ui, theme, "Upload File", ButtonVariant::Primary).clicked() {
                        actions.push(UiAction::TriggerAttachFiles);
                    }
                });
            });
        });

    let all_files: Vec<AttachmentItem> = srv
        .messages
        .iter()
        .flat_map(|m| m.attachments.iter().cloned())
        .collect();
    let total_bytes: u64 = all_files
        .iter()
        .fold(0_u64, |acc, a| acc.saturating_add(a.size_bytes));

    // Storage Quota summary bar
    egui::Frame::NONE
        .inner_margin(egui::Margin::symmetric(16, 4))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(
                    egui::RichText::new(format!(
                        "{} {} · {}",
                        all_files.len(),
                        if all_files.len() == 1 {
                            "file"
                        } else {
                            "files"
                        },
                        format_bytes(total_bytes)
                    ))
                    .font(theme.typography.mono_font(theme.typography.xs))
                    .color(c.text_dim),
                );
                let quota_limit = 250_u64 * 1_048_576; // 250 MiB visual bar scale
                let frac = safe_unit_f32((total_bytes as f64 / quota_limit as f64) as f32);
                let (bar_r, _) = ui.allocate_exact_size(vec2(120.0, 6.0), Sense::hover());
                ui.painter()
                    .rect_filled(bar_r, CornerRadius::same(3), c.bg_panel);
                if frac > 0.0 {
                    let fill = Rect::from_min_size(
                        bar_r.min,
                        vec2((bar_r.width() * frac).max(4.0), bar_r.height()),
                    );
                    ui.painter()
                        .rect_filled(fill, CornerRadius::same(3), c.accent);
                }
            });
        });

    ui.separator();

    let query = srv.file_search_query.trim().to_ascii_lowercase();
    let mut files: Vec<AttachmentItem> = all_files
        .into_iter()
        .filter(|a| {
            query.is_empty()
                || a.file_name.to_ascii_lowercase().contains(&query)
                || a.mime_type.to_ascii_lowercase().contains(&query)
        })
        .collect();

    let sort_col = srv.file_sort_col;
    let sort_desc = srv.file_sort_desc;
    files.sort_by(|a, b| {
        let ord = match sort_col {
            FileSortColumn::Name => a
                .file_name
                .to_ascii_lowercase()
                .cmp(&b.file_name.to_ascii_lowercase()),
            FileSortColumn::Kind => file_kind_label(a).cmp(file_kind_label(b)),
            FileSortColumn::Size => a.size_bytes.cmp(&b.size_bytes),
            FileSortColumn::Encrypted => a.encrypted.cmp(&b.encrypted),
        };
        if sort_desc { ord.reverse() } else { ord }
    });

    if files.is_empty() {
        egui::Frame::NONE
            .inner_margin(egui::Margin::same(18))
            .show(ui, |ui| {
                ui.label(
                    egui::RichText::new(if query.is_empty() {
                        "No shared files in this channel yet."
                    } else {
                        "No files match the current filter."
                    })
                    .color(c.text_faint)
                    .italics(),
                );
            });
        return;
    }

    // 5-column sortable header row: Name | Type | Size | Security | Action
    let total_w = (ui.available_width() - 32.0).max(320.0);
    let col_action = 72.0;
    let col_enc = 88.0;
    let col_size = 84.0;
    let col_kind = 68.0;
    let col_name = (total_w - col_action - col_enc - col_size - col_kind - 40.0).max(100.0);

    egui::Frame::NONE
        .fill(c.bg_raised)
        .inner_margin(egui::Margin::symmetric(16, 6))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                render_file_sort_header(ui, theme, "Name", FileSortColumn::Name, col_name, srv);
                render_file_sort_header(ui, theme, "Type", FileSortColumn::Kind, col_kind, srv);
                render_file_sort_header(ui, theme, "Size", FileSortColumn::Size, col_size, srv);
                render_file_sort_header(
                    ui,
                    theme,
                    "Security",
                    FileSortColumn::Encrypted,
                    col_enc,
                    srv,
                );
                ui.allocate_ui(vec2(col_action, 22.0), |ui| {
                    ui.label(
                        egui::RichText::new("Action")
                            .font(theme.typography.semibold_font(theme.typography.xs))
                            .color(c.text_faint),
                    );
                });
            });
        });
    ui.separator();

    ScrollArea::vertical()
        .id_salt("channel-files-scroll")
        .auto_shrink([false, false])
        .show_rows(ui, 44.0, files.len(), |ui, row_range| {
            egui::Frame::NONE
                .inner_margin(egui::Margin::symmetric(16, 4))
                .show(ui, |ui| {
                    for idx in row_range {
                        let att = &files[idx];
                        let safe_name = sanitize_display_text(&att.file_name);
                        let row_bg = if idx % 2 == 1 {
                            c.bg_raised.gamma_multiply(0.45)
                        } else {
                            Color32::TRANSPARENT
                        };
                        egui::Frame::NONE
                            .fill(row_bg)
                            .corner_radius(CornerRadius::same(theme.radius.sm))
                            .inner_margin(egui::Margin::symmetric(4, 6))
                            .show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    ui.allocate_ui_with_layout(
                                        vec2(col_name, 26.0),
                                        egui::Layout::left_to_right(egui::Align::Center),
                                        |ui| {
                                            ui.set_max_width(col_name);
                                            ui.add(
                                                egui::Label::new(
                                                    egui::RichText::new(&safe_name)
                                                        .size(theme.typography.sm)
                                                        .strong()
                                                        .color(c.text),
                                                )
                                                .truncate(),
                                            );
                                        },
                                    );
                                    ui.allocate_ui(vec2(col_kind, 26.0), |ui| {
                                        badge_pill(
                                            ui,
                                            theme,
                                            file_kind_label(att),
                                            BadgeTone::Neutral,
                                        );
                                    });
                                    ui.allocate_ui(vec2(col_size, 26.0), |ui| {
                                        ui.label(
                                            egui::RichText::new(format_bytes(att.size_bytes))
                                                .font(
                                                    theme.typography.mono_font(theme.typography.xs),
                                                )
                                                .color(c.text_dim),
                                        );
                                    });
                                    ui.allocate_ui(vec2(col_enc, 26.0), |ui| {
                                        if att.encrypted {
                                            ui.horizontal(|ui| {
                                                inline_icon(ui, Icon::Lock, 12.0, c.online);
                                                ui.label(
                                                    egui::RichText::new("E2EE")
                                                        .size(theme.typography.xs)
                                                        .color(c.online),
                                                );
                                            });
                                        } else {
                                            ui.label(
                                                egui::RichText::new("Standard")
                                                    .size(theme.typography.xs)
                                                    .color(c.text_faint),
                                            );
                                        }
                                    });
                                    ui.allocate_ui(vec2(col_action, 26.0), |ui| {
                                        if button(ui, theme, "Open", ButtonVariant::Secondary)
                                            .clicked()
                                        {
                                            actions.push(UiAction::OpenAttachment(att.id.clone()));
                                        }
                                    });
                                });
                                if let Some(p) = att.upload_progress.or(att.download_progress) {
                                    ui.add_space(4.0);
                                    ui.add(
                                        egui::ProgressBar::new(safe_unit_f32(p)).show_percentage(),
                                    );
                                }
                            });
                    }
                });
        });
}

fn render_file_sort_header(
    ui: &mut Ui,
    theme: &Theme,
    label: &str,
    col: FileSortColumn,
    width: f32,
    srv: &mut ServerTabState,
) {
    let c = &theme.colors;
    let active = srv.file_sort_col == col;
    let (rect, resp) = ui.allocate_exact_size(vec2(width, 22.0), Sense::click());
    resp.widget_info(|| WidgetInfo::labeled(Role::Button, true, format!("Sort by {label}")));
    if ui.is_rect_visible(rect) {
        let fg = if active || resp.hovered() {
            c.text
        } else {
            c.text_faint
        };
        let g = ui.painter().layout_no_wrap(
            label.to_owned(),
            theme.typography.semibold_font(theme.typography.xs),
            fg,
        );
        let text_w = g.size().x;
        ui.painter()
            .galley(pos2(rect.left(), rect.center().y - g.size().y * 0.5), g, fg);
        if active {
            let icon = if srv.file_sort_desc {
                Icon::ChevronDown
            } else {
                Icon::ChevronUp
            };
            paint_icon(
                ui,
                icon,
                Rect::from_center_size(
                    pos2(rect.left() + text_w + 10.0, rect.center().y),
                    Vec2::splat(11.0),
                ),
                c.accent,
            );
        }
    }
    if resp.on_hover_cursor(CursorIcon::PointingHand).clicked() {
        if srv.file_sort_col == col {
            srv.file_sort_desc = !srv.file_sort_desc;
        } else {
            srv.file_sort_col = col;
            srv.file_sort_desc = false;
        }
    }
}

fn file_kind_label(att: &AttachmentItem) -> &'static str {
    if att.is_voice_note {
        "VOICE"
    } else if att.mime_type.starts_with("image/") {
        "IMAGE"
    } else if att.mime_type.starts_with("video/") {
        "VIDEO"
    } else if att.mime_type == "application/pdf" || att.file_name.ends_with(".pdf") {
        "PDF"
    } else {
        "FILE"
    }
}

/// Multi-line Shift+Enter composer matching Go `workspace.css:171-202` (`go-workspace.png`):
/// Separate reply bar above; `[Scope ▾] [Message <name>…] [Attach] [Mic] [Poll] [Emoji] [Send icon]`.
fn render_composer(
    ui: &mut Ui,
    theme: &Theme,
    srv: &mut ServerTabState,
    actions: &mut Vec<UiAction>,
    embedded: bool,
) {
    let c = &theme.colors;
    let in_dm_mode = !embedded && srv.center_mode == CenterViewMode::DirectMessages;
    let direct_in_channel = !in_dm_mode && !embedded && srv.composer_scope == ComposerScope::Direct;
    let explicit_dm = if in_dm_mode || direct_in_channel {
        srv.active_dm()
            .map(|dm| (dm.id.clone(), sanitize_display_text(&dm.title)))
    } else {
        None
    };
    let active_dm_id = explicit_dm.as_ref().map(|(id, _)| id.clone());
    let can_compose = (!in_dm_mode && !direct_in_channel) || active_dm_id.is_some();

    // Separate reply preview bar above the composer (`style.css:327-382`)
    if let Some(reply) = srv.reply_to.clone() {
        egui::Frame::NONE
            .fill(c.bg_panel)
            .stroke(c.border_stroke())
            .corner_radius(CornerRadius::same(7))
            .outer_margin(egui::Margin {
                left: if embedded { 10 } else { 18 },
                right: if embedded { 10 } else { 18 },
                top: 4,
                bottom: 0,
            })
            .inner_margin(egui::Margin::symmetric(10, 5))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(format!(
                                "Replying to {}: {}",
                                sanitize_display_text(&reply.author_name),
                                sanitize_display_text(&reply.excerpt)
                            ))
                            .size(12.0)
                            .color(c.text_dim),
                        )
                        .truncate(),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if icon_button_sized(
                            ui,
                            theme,
                            Icon::Close,
                            "Cancel reply",
                            vec2(20.0, 20.0),
                            false,
                            false,
                        )
                        .clicked()
                        {
                            srv.reply_to = None;
                        }
                    });
                });
            });
    }

    let outer_h = if embedded { 10 } else { 18 };
    egui::Frame::NONE
        .fill(c.bg_panel)
        .stroke(c.border_stroke())
        .corner_radius(CornerRadius::same(12))
        .outer_margin(egui::Margin {
            left: outer_h,
            right: outer_h,
            top: 10,
            bottom: if embedded { 8 } else { 16 },
        })
        .inner_margin(egui::Margin::same(8))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 4.0;

                // 1. Scope selector on the left (`This channel`, `Entire server`)
                // Privacy guard: Direct messages are composed inside the Direct Messages
                // view with an explicit visible recipient, never silently from a channel.
                if !in_dm_mode && !embedded {
                    let prev_scope = srv.composer_scope;
                    egui::ComboBox::from_id_salt("composer-scope")
                        .selected_text(
                            egui::RichText::new(srv.composer_scope.label())
                                .size(12.0)
                                .color(c.text),
                        )
                        .width(126.0)
                        .show_ui(ui, |ui| {
                            for scope in [ComposerScope::Channel, ComposerScope::Server] {
                                ui.selectable_value(&mut srv.composer_scope, scope, scope.label());
                            }
                        });
                    if srv.composer_scope != prev_scope {
                        actions.push(UiAction::SetComposerScope(srv.composer_scope));
                    }
                    // If `ComposerScope::Direct` was set externally while in channel view,
                    // show an explicit visible recipient indicator so no DM can be sent blindly.
                    if direct_in_channel {
                        let recip_label = explicit_dm
                            .as_ref()
                            .map(|(_, title)| format!("To: {title}"))
                            .unwrap_or_else(|| "To: Select recipient…".to_owned());
                        ui.label(egui::RichText::new(recip_label).size(12.0).color(
                            if active_dm_id.is_some() {
                                c.accent
                            } else {
                                c.warn
                            },
                        ));
                    }
                }

                // 2. Frameless text input in the center (`Message <name>…`)
                let channel_name = srv
                    .active_channel()
                    .map(|ch| sanitize_display_text(&ch.name))
                    .unwrap_or_else(|| "channel".to_owned());
                let placeholder = if !can_compose {
                    "Select a conversation to send a direct message…".to_owned()
                } else if in_dm_mode {
                    "Message (end-to-end encrypted)…".to_owned()
                } else if embedded {
                    format!("Message {channel_name}…")
                } else {
                    match srv.composer_scope {
                        ComposerScope::Server => "Message everyone…".to_owned(),
                        ComposerScope::Direct => explicit_dm
                            .as_ref()
                            .map(|(_, title)| format!("Direct message {title}…"))
                            .unwrap_or_else(|| {
                                "Select a conversation to send a direct message…".to_owned()
                            }),
                        ComposerScope::Channel => format!("Message {channel_name}…"),
                    }
                };

                let composer_id = ui.make_persistent_id(if embedded {
                    "stage-chat-composer-input"
                } else {
                    "chat-composer-input"
                });
                let is_focused = ui.memory(|m| m.has_focus(composer_id));
                // Consume plain Enter (never Shift+Enter!) using the modifiers
                // recorded on the Enter key event itself so a Shift change before
                // the frame runs never misclassifies plain Enter vs Shift+Enter.
                let plain_enter_pressed = can_compose
                    && is_focused
                    && ui.input_mut(|i| {
                        if let Some(pos) = i.events.iter().position(|ev| {
                            matches!(
                                ev,
                                egui::Event::Key {
                                    key: Key::Enter,
                                    pressed: true,
                                    modifiers,
                                    ..
                                } if !modifiers.shift
                                    && !modifiers.ctrl
                                    && !modifiers.alt
                                    && !modifiers.command
                                    && !modifiers.mac_cmd
                            )
                        }) {
                            i.events.remove(pos);
                            true
                        } else {
                            false
                        }
                    });

                let char_count = srv.composer_text.chars().count();
                let show_counter = char_count > 1200;
                let right_icons_w = if embedded {
                    72.0
                } else if in_dm_mode {
                    152.0
                } else {
                    188.0
                };
                let right_reserve = right_icons_w + if show_counter { 46.0 } else { 0.0 };
                let input_w = (ui.available_width() - right_reserve).max(96.0);
                let max_composer_h = (ui.ctx().content_rect().height() * 0.33).clamp(96.0, 260.0);
                let resp = ScrollArea::vertical()
                    .id_salt(if embedded {
                        "stage-chat-composer-scroll"
                    } else {
                        "chat-composer-scroll"
                    })
                    .max_height(max_composer_h)
                    .show(ui, |ui| {
                        ui.add_enabled(
                            can_compose,
                            TextEdit::multiline(&mut srv.composer_text)
                                .id(composer_id)
                                .frame(egui::Frame::NONE)
                                .desired_rows(1)
                                .hint_text(&placeholder)
                                .desired_width(input_w)
                                .font(theme.typography.body_font(theme.typography.body)),
                        )
                    })
                    .inner;
                resp.widget_info(|| {
                    let mut info = WidgetInfo::text_edit(
                        can_compose,
                        &srv.composer_text,
                        &srv.composer_text,
                        &placeholder,
                    );
                    info.label = Some("Message composer".to_owned());
                    info
                });

                if show_counter {
                    ui.label(
                        egui::RichText::new(format!("{char_count}"))
                            .font(theme.typography.mono_font(10.5))
                            .color(if char_count > 3800 {
                                c.danger
                            } else {
                                c.text_faint
                            }),
                    );
                }

                // 3. Right-side action icons (Attach, Voice, Poll, Emoji) + Cyan Send Icon
                if icon_button_sized(
                    ui,
                    theme,
                    if in_dm_mode { Icon::Plus } else { Icon::Attach },
                    "Attach files",
                    vec2(32.0, 34.0),
                    false,
                    false,
                )
                .clicked()
                    && can_compose
                {
                    actions.push(UiAction::TriggerAttachFiles);
                }

                if !embedded {
                    if icon_button_sized(
                        ui,
                        theme,
                        Icon::Mic,
                        "Record voice message",
                        vec2(32.0, 34.0),
                        false,
                        false,
                    )
                    .clicked()
                        && can_compose
                    {
                        actions.push(UiAction::TriggerVoiceNote);
                    }
                    if !in_dm_mode
                        && icon_button_sized(
                            ui,
                            theme,
                            Icon::Poll,
                            "Create poll",
                            vec2(32.0, 34.0),
                            false,
                            false,
                        )
                        .clicked()
                    {
                        actions.push(UiAction::OpenCreatePoll);
                    }
                    if icon_button_sized(
                        ui,
                        theme,
                        Icon::Emoji,
                        "Open emoji picker",
                        vec2(32.0, 34.0),
                        false,
                        false,
                    )
                    .clicked()
                        && can_compose
                    {
                        actions.push(UiAction::OpenEmojiPicker);
                    }
                }

                let can_send = can_compose && !srv.composer_text.trim().is_empty();
                let enter_submit = plain_enter_pressed && can_send;
                let (send_rect, send_resp) = ui.allocate_exact_size(
                    vec2(32.0, 34.0),
                    if can_send {
                        Sense::click()
                    } else {
                        Sense::hover()
                    },
                );
                send_resp.widget_info(|| WidgetInfo::labeled(Role::Button, can_send, "Send"));
                if ui.is_rect_visible(send_rect) {
                    if can_send && send_resp.hovered() {
                        ui.painter()
                            .rect_filled(send_rect, CornerRadius::same(6), c.bg_hover);
                    }
                    let icon_col = if can_send {
                        c.accent
                    } else {
                        c.accent.gamma_multiply(0.4)
                    };
                    paint_icon(
                        ui,
                        Icon::Send,
                        Rect::from_center_size(send_rect.center(), Vec2::splat(19.0)),
                        icon_col,
                    );
                }
                let send_clicked = send_resp
                    .on_hover_cursor(if can_send {
                        CursorIcon::PointingHand
                    } else {
                        CursorIcon::Default
                    })
                    .on_hover_text("Send message")
                    .clicked()
                    && can_send;

                if enter_submit || send_clicked {
                    let text = std::mem::take(&mut srv.composer_text);
                    let reply_preview = srv.reply_to.take();
                    let reply_to_id = reply_preview.as_ref().map(|r| r.message_id);
                    srv.last_submitted_draft = Some((text.clone(), reply_preview));

                    if in_dm_mode || direct_in_channel {
                        if let Some(dm_id) = active_dm_id {
                            actions.push(UiAction::SendMessage {
                                channel_id: 0,
                                dm_id: Some(dm_id),
                                scope: ComposerScope::Direct,
                                text,
                                reply_to_id,
                            });
                        }
                    } else {
                        let scope = if embedded {
                            ComposerScope::Channel
                        } else {
                            srv.composer_scope
                        };
                        actions.push(UiAction::SendMessage {
                            channel_id: srv.active_channel_id,
                            dm_id: None,
                            scope,
                            text,
                            reply_to_id,
                        });
                    }
                    if enter_submit {
                        resp.request_focus();
                    }
                }
            });
        });
}

fn format_bytes(bytes: u64) -> String {
    if bytes >= 1_048_576 {
        format!("{:.1} MiB", bytes as f64 / 1_048_576.0)
    } else if bytes >= 1024 {
        format!("{:.1} KiB", bytes as f64 / 1024.0)
    } else {
        format!("{bytes} B")
    }
}
