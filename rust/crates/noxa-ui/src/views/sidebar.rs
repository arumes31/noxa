//! Left navigation sidebar: server header, Direct Messages list, collapsible
//! voice/text channel tree with live speaking avatars & `.channel.mine` accent
//! rail, search filter, and Midnight voice-status dock (`midnight.css`, `app-shell.css`).

use std::collections::HashMap;

use egui::{
    Align2, Color32, CornerRadius, CursorIcon, Id, Rect, ScrollArea, Sense, Stroke, StrokeKind, Ui,
    Vec2, WidgetInfo, accesskit::Role, pos2, vec2,
};

use crate::animations::AnimationClock;
use crate::model::{
    CenterViewMode, ChannelKind, E2eeBadgeState, MemberEntry, ServerTabState, UiAction, UiState,
    sanitize_display_text, server_initial,
};
use crate::theme::{Theme, avatar_color_for_key, parse_hex_color, rgb};
use crate::widgets::{
    BadgeTone, ButtonVariant, Icon, badge_pill, button, icon_button_sized, inline_icon,
    named_region, paint_avatar, paint_icon, paint_status_dot, search_input,
};

const LEAVE_VOICE_BG: Color32 = rgb(0x8a2635);
const LEAVE_VOICE_HOVER: Color32 = rgb(0xac3043);
const LEAVE_VOICE_BORDER: Color32 = rgb(0xb43d50);

/// Render the left sidebar panel for the active server tab.
pub fn render(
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
        "sidebar",
        Role::Navigation,
        "Channels and Direct Messages",
        |ui| {
            // Bottom Midnight voice-status dock laid out FIRST via Panel::bottom so it
            // ALWAYS receives its full natural height (including incoming ringing banner &
            // crimson Leave voice bar) and never clips off-screen at any viewport height.
            let incoming_ring = srv.active_call.as_ref().is_some_and(|c| c.incoming_ringing);
            let in_voice = srv.active_call.is_some();
            let default_dock_h = if incoming_ring {
                320.0
            } else if in_voice {
                252.0
            } else {
                184.0
            };
            egui::Panel::bottom(Id::unique((
                "noxa-sidebar-voice-dock",
                incoming_ring,
                in_voice,
            )))
            .default_size(default_dock_h)
            .frame(egui::Frame::NONE)
            .show(ui, |ui| {
                render_voice_dock(ui, theme, srv, actions, anim);
            });

            let conn_overlay = srv.connection_overlay.clone();
            let top_before_channels = ui.cursor().top();
            ui.add_enabled_ui(conn_overlay.is_none(), |ui| {
                // 1. Server header (`midnight.css #sidebar .brand`, ~70px)
                egui::Frame::NONE
                    .inner_margin(egui::Margin::symmetric(14, 12))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            let safe_srv_label = sanitize_display_text(&srv.label);
                            let initial = server_initial(&safe_srv_label);
                            let (badge_rect, _) =
                                ui.allocate_exact_size(vec2(34.0, 34.0), Sense::hover());
                            ui.painter().rect(
                                badge_rect,
                                CornerRadius::same(8),
                                c.bg_panel,
                                c.border_stroke(),
                                StrokeKind::Inside,
                            );
                            let g = ui.painter().layout_no_wrap(
                                initial,
                                theme.typography.display_semibold_font(theme.typography.md),
                                c.accent,
                            );
                            ui.painter().galley(
                                Align2::CENTER_CENTER
                                    .align_size_within_rect(g.size(), badge_rect)
                                    .min,
                                g,
                                c.accent,
                            );

                            let text_w = (ui.available_width() - 36.0).max(60.0);
                            ui.allocate_ui(vec2(text_w, 34.0), |ui| {
                                ui.vertical(|ui| {
                                    ui.add(
                                        egui::Label::new(
                                            egui::RichText::new(&safe_srv_label)
                                                .font(
                                                    theme
                                                        .typography
                                                        .semibold_font(theme.typography.md),
                                                )
                                                .color(c.text),
                                        )
                                        .truncate(),
                                    );
                                    let summary = if !srv.server_summary.is_empty() {
                                        sanitize_display_text(&srv.server_summary)
                                    } else if srv.connected {
                                        format!("{} online", srv.members.len())
                                    } else {
                                        "Offline".to_owned()
                                    };
                                    ui.add(
                                        egui::Label::new(
                                            egui::RichText::new(summary)
                                                .size(theme.typography.xs)
                                                .color(c.text_dim),
                                        )
                                        .truncate(),
                                    );
                                });
                            });

                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    if icon_button_sized(
                                        ui,
                                        theme,
                                        Icon::Info,
                                        "Toggle room details",
                                        vec2(26.0, 26.0),
                                        srv.details_open,
                                        false,
                                    )
                                    .clicked()
                                    {
                                        srv.details_open = !srv.details_open;
                                        actions.push(UiAction::ToggleDetailsPanel);
                                    }
                                },
                            );
                        });
                    });

                ui.separator();

                // 2. Filter search box + Collapse all / Expand all (`#tree-tools`)
                egui::Frame::NONE
                    .inner_margin(egui::Margin::symmetric(10, 6))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            let tools_w = 2.0 * 22.0 + 2.0 * ui.spacing().item_spacing.x;
                            let search_w = (ui.available_width() - tools_w).max(80.0);
                            ui.allocate_ui(vec2(search_w, 28.0), |ui| {
                                search_input(
                                    ui,
                                    theme,
                                    "channel-filter",
                                    &mut srv.channel_filter,
                                    "Find channels or people…",
                                    "Filter channels or people",
                                );
                            });
                            if icon_button_sized(
                                ui,
                                theme,
                                Icon::ChevronDown,
                                "Collapse all channels",
                                vec2(22.0, 24.0),
                                false,
                                false,
                            )
                            .clicked()
                            {
                                for ch in &mut srv.channels {
                                    ch.collapsed = true;
                                }
                                actions.push(UiAction::CollapseAllChannels(true));
                            }
                            if icon_button_sized(
                                ui,
                                theme,
                                Icon::ChevronRight,
                                "Expand all channels",
                                vec2(22.0, 24.0),
                                false,
                                false,
                            )
                            .clicked()
                            {
                                for ch in &mut srv.channels {
                                    ch.collapsed = false;
                                }
                                actions.push(UiAction::CollapseAllChannels(false));
                            }
                        });
                    });

                let tree_height = ui.available_height().max(80.0);

                ScrollArea::vertical()
                    .id_salt("sidebar-scroll")
                    .max_height(tree_height)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        egui::Frame::NONE
                            .inner_margin(egui::Margin::symmetric(8, 4))
                            .show(ui, |ui| {
                                let filter = srv.channel_filter.trim().to_ascii_lowercase();

                                // 3. DIRECT section (`#direct-section`)
                                ui.horizontal(|ui| {
                                    ui.label(
                                        egui::RichText::new("DIRECT")
                                            .font(theme.typography.semibold_font(theme.typography.xs))
                                            .color(c.text_faint),
                                    );
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            if icon_button_sized(
                                                ui,
                                                theme,
                                                Icon::Plus,
                                                "New direct message",
                                                vec2(22.0, 22.0),
                                                false,
                                                false,
                                            )
                                            .clicked()
                                            {
                                                actions.push(UiAction::StartNewDm);
                                            }
                                        },
                                    );
                                });

                                let dm_unread: u32 = srv
                                    .dm_conversations
                                    .iter()
                                    .fold(0u32, |acc, d| acc.saturating_add(d.unread_count));
                                let dm_active = srv.center_mode == CenterViewMode::DirectMessages;
                                if render_messages_nav_row(ui, theme, dm_active, dm_unread)
                                    .clicked()
                                {
                                    srv.center_mode = CenterViewMode::DirectMessages;
                                    actions.push(UiAction::OpenDirectMessages);
                                }

                                // Compact DM list preview with presence shapes, E2EE, & typing
                                let mut select_dm = None;
                                for dm in &srv.dm_conversations {
                                    if !filter.is_empty()
                                        && !dm.title.to_ascii_lowercase().contains(&filter)
                                    {
                                        continue;
                                    }
                                    let is_open = dm_active
                                        && srv.active_dm_id.as_deref() == Some(dm.id.as_str());
                                    let safe_title = sanitize_display_text(&dm.title);
                                    ui.horizontal(|ui| {
                                        ui.add_space(6.0);
                                        let (dot_rect, _) = ui.allocate_exact_size(
                                            vec2(10.0, 10.0),
                                            Sense::hover(),
                                        );
                                        paint_status_dot(
                                            ui,
                                            theme,
                                            dot_rect.center(),
                                            3.5,
                                            dm.presence,
                                            c.bg_raised,
                                        );
                                        let mut dm_trailing = 0.0_f32;
                                        if dm.unread_count > 0 {
                                            dm_trailing += 32.0;
                                        }
                                        if dm.e2ee_state != E2eeBadgeState::None {
                                            dm_trailing += 18.0;
                                        }
                                        let dm_label_w =
                                            (ui.available_width() - dm_trailing).max(40.0);
                                        let row_resp = ui
                                            .allocate_ui_with_layout(
                                                vec2(dm_label_w, 20.0),
                                                egui::Layout::left_to_right(egui::Align::Center),
                                                |ui| {
                                                    ui.set_max_width(dm_label_w);
                                                    ui.add(
                                                        egui::Label::new(
                                                            egui::RichText::new(&safe_title)
                                                                .size(theme.typography.sm)
                                                                .color(if is_open {
                                                                    c.accent
                                                                } else if dm.unread_count > 0 {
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
                                        row_resp.widget_info(|| {
                                            WidgetInfo::selected(
                                                Role::ListItem,
                                                true,
                                                is_open,
                                                &safe_title,
                                            )
                                        });
                                        if row_resp
                                            .on_hover_cursor(CursorIcon::PointingHand)
                                            .clicked()
                                        {
                                            select_dm = Some(dm.id.clone());
                                        }
                                        ui.with_layout(
                                            egui::Layout::right_to_left(egui::Align::Center),
                                            |ui| {
                                                if dm.unread_count > 0 {
                                                    badge_pill(
                                                        ui,
                                                        theme,
                                                        &dm.unread_count.to_string(),
                                                        BadgeTone::Live,
                                                    );
                                                }
                                                match dm.e2ee_state {
                                                    E2eeBadgeState::Verified => {
                                                        inline_icon(
                                                            ui,
                                                            Icon::Shield,
                                                            12.0,
                                                            c.online,
                                                        );
                                                    }
                                                    E2eeBadgeState::Encrypted => {
                                                        inline_icon(
                                                            ui,
                                                            Icon::Lock,
                                                            12.0,
                                                            c.accent,
                                                        );
                                                    }
                                                    E2eeBadgeState::Warning => {
                                                        inline_icon(
                                                            ui,
                                                            Icon::Warning,
                                                            12.0,
                                                            c.warn,
                                                        );
                                                    }
                                                    E2eeBadgeState::None => {}
                                                }
                                            },
                                        );
                                    });
                                }
                                if let Some(dm_id) = select_dm {
                                    srv.active_dm_id = Some(dm_id.clone());
                                    srv.center_mode = CenterViewMode::DirectMessages;
                                    actions.push(UiAction::SelectDmConversation(dm_id));
                                }

                                ui.add_space(10.0);

                                // 4. VOICE CHANNELS section (`#channel-tree`)
                                ui.horizontal(|ui| {
                                    ui.label(
                                        egui::RichText::new("VOICE CHANNELS")
                                            .font(theme.typography.semibold_font(theme.typography.xs))
                                            .color(c.text_faint),
                                    );
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            if icon_button_sized(
                                                ui,
                                                theme,
                                                Icon::Plus,
                                                "Create channel",
                                                vec2(22.0, 22.0),
                                                false,
                                                false,
                                            )
                                            .clicked()
                                            {
                                                actions.push(UiAction::CreateChannelPrompt);
                                            }
                                        },
                                    );
                                });

                                let mut voice_members: HashMap<i64, Vec<&MemberEntry>> =
                                    HashMap::new();
                                for m in &srv.members {
                                    if m.voice_channel_id > 0 {
                                        voice_members.entry(m.voice_channel_id).or_default().push(m);
                                    }
                                }

                                let mut toggle_collapse = None;
                                let mut join_voice = None;
                                let mut select_channel = None;
                                let mut inspect_member = None;

                                for ch in &srv.channels {
                                    if ch.kind != ChannelKind::Voice {
                                        continue;
                                    }
                                    let members_here =
                                        voice_members.get(&ch.id).map(Vec::as_slice).unwrap_or(&[]);
                                    let matches_filter = filter.is_empty()
                                        || ch.name.to_ascii_lowercase().contains(&filter)
                                        || members_here.iter().any(|m| {
                                            m.nickname.to_ascii_lowercase().contains(&filter)
                                        });
                                    if !matches_filter {
                                        continue;
                                    }

                                    let depth = ch.depth.min(8);
                                    let safe_ch_name = sanitize_display_text(&ch.name);
                                    let is_mine =
                                        ch.is_current_voice || srv.voice_channel_id == ch.id;
                                    let is_selected = !dm_active
                                        && srv.center_mode != CenterViewMode::Stage
                                        && srv.active_channel_id == ch.id;

                                    // Channel row with `.channel.mine` 3px cyan left bar + `accent_dim` fill
                                    let row_fill = if is_mine {
                                        c.accent_dim
                                    } else if is_selected {
                                        c.bg_hover
                                    } else {
                                        Color32::TRANSPARENT
                                    };
                                    let row_frame = egui::Frame::NONE
                                        .fill(row_fill)
                                        .corner_radius(CornerRadius::same(4))
                                        .inner_margin(egui::Margin::symmetric(6, 4))
                                        .show(ui, |ui| {
                                            ui.horizontal(|ui| {
                                                ui.add_space(f32::from(depth) * 12.0);
                                                let chevron_icon = if ch.collapsed {
                                                    Icon::ChevronRight
                                                } else {
                                                    Icon::ChevronDown
                                                };
                                                if icon_button_sized(
                                                    ui,
                                                    theme,
                                                    chevron_icon,
                                                    if ch.collapsed {
                                                        "Expand channel"
                                                    } else {
                                                        "Collapse channel"
                                                    },
                                                    vec2(18.0, 18.0),
                                                    false,
                                                    false,
                                                )
                                                .clicked()
                                                {
                                                    toggle_collapse = Some(ch.id);
                                                }

                                                let ch_icon = if ch.locked {
                                                    Icon::Lock
                                                } else if ch.password_protected {
                                                    Icon::Key
                                                } else {
                                                    Icon::Speaker
                                                };
                                                inline_icon(
                                                    ui,
                                                    ch_icon,
                                                    14.0,
                                                    if is_mine { c.accent } else { c.text_dim },
                                                );
                                                let ch_trailing =
                                                    if ch.recording { 68.0 } else { 32.0 };
                                                let ch_label_w =
                                                    (ui.available_width() - ch_trailing).max(40.0);
                                                let resp = ui
                                                    .allocate_ui_with_layout(
                                                        vec2(ch_label_w, 20.0),
                                                        egui::Layout::left_to_right(
                                                            egui::Align::Center,
                                                        ),
                                                        |ui| {
                                                            ui.set_max_width(ch_label_w);
                                                            ui.add(
                                                                egui::Label::new(
                                                                    egui::RichText::new(
                                                                        &safe_ch_name,
                                                                    )
                                                                    .size(theme.typography.body)
                                                                    .strong()
                                                                    .color(if is_mine {
                                                                        c.accent
                                                                    } else {
                                                                        c.text
                                                                    }),
                                                                )
                                                                .truncate()
                                                                .sense(Sense::click()),
                                                            )
                                                        },
                                                    )
                                                    .inner;
                                                resp.widget_info(|| {
                                                    WidgetInfo::labeled(
                                                        Role::TreeItem,
                                                        true,
                                                        format!(
                                                            "Voice channel {safe_ch_name}, {} members",
                                                            members_here.len()
                                                        ),
                                                    )
                                                });
                                                let resp =
                                                    resp.on_hover_cursor(CursorIcon::PointingHand);
                                                if resp.double_clicked() {
                                                    join_voice = Some(ch.id);
                                                } else if resp.clicked() {
                                                    select_channel = Some(ch.id);
                                                }

                                                ui.with_layout(
                                                    egui::Layout::right_to_left(
                                                        egui::Align::Center,
                                                    ),
                                                    |ui| {
                                                        if ch.recording {
                                                            badge_pill(
                                                                ui,
                                                                theme,
                                                                "REC",
                                                                BadgeTone::Danger,
                                                            );
                                                        }
                                                        let occ = if ch.user_limit > 0 {
                                                            format!(
                                                                "{}/{}",
                                                                members_here.len(),
                                                                ch.user_limit
                                                            )
                                                        } else {
                                                            members_here.len().to_string()
                                                        };
                                                        ui.label(
                                                            egui::RichText::new(occ)
                                                                .size(theme.typography.xs)
                                                                .color(c.text_faint),
                                                        );
                                                    },
                                                );
                                            });
                                        });
                                    if is_mine {
                                        let bar_r = Rect::from_min_max(
                                            row_frame.response.rect.min,
                                            pos2(
                                                row_frame.response.rect.left() + 3.0,
                                                row_frame.response.rect.bottom(),
                                            ),
                                        );
                                        ui.painter().rect_filled(
                                            bar_r,
                                            CornerRadius::same(2),
                                            c.accent,
                                        );
                                    }

                                    // Render connected voice members beneath channel
                                    if !ch.collapsed {
                                        for member in members_here {
                                            let safe_nick = sanitize_display_text(&member.nickname);
                                            let is_inspected = srv
                                                .selected_member_uid
                                                .as_deref()
                                                == Some(member.unique_id.as_str());
                                            egui::Frame::NONE
                                                .fill(if is_inspected {
                                                    c.bg_hover
                                                } else {
                                                    Color32::TRANSPARENT
                                                })
                                                .corner_radius(CornerRadius::same(5))
                                                .inner_margin(egui::Margin::symmetric(4, 3))
                                                .show(ui, |ui| {
                                                    ui.horizontal(|ui| {
                                                        ui.add_space(f32::from(depth) * 12.0 + 18.0);
                                                        let (av_rect, av_resp) = ui
                                                            .allocate_exact_size(
                                                                vec2(26.0, 26.0),
                                                                Sense::click(),
                                                            );
                                                        if av_resp
                                                            .on_hover_cursor(
                                                                CursorIcon::PointingHand,
                                                            )
                                                            .clicked()
                                                        {
                                                            inspect_member =
                                                                Some(member.unique_id.clone());
                                                        }
                                                        let fill = parse_hex_color(
                                                            &member.avatar_color_hex,
                                                        )
                                                        .unwrap_or_else(|| {
                                                            avatar_color_for_key(&member.unique_id)
                                                        });
                                                        paint_avatar(
                                                            ui,
                                                            theme,
                                                            av_rect.center(),
                                                            11.0,
                                                            fill,
                                                            &member.avatar_initials,
                                                            member.speaking.then_some(anim),
                                                        );
                                                        paint_status_dot(
                                                            ui,
                                                            theme,
                                                            av_rect.right_bottom() - vec2(3.0, 3.0),
                                                            3.0,
                                                            member.presence,
                                                            c.bg_raised,
                                                        );

                                                        let name_color = if member.speaking {
                                                            c.text
                                                        } else if member.connecting {
                                                            let pulse = 0.55
                                                                + 0.35 * anim.connecting_wave_phase();
                                                            c.text_dim.gamma_multiply(pulse)
                                                        } else {
                                                            parse_hex_color(&member.role_color_hex)
                                                                .unwrap_or(c.text_dim)
                                                        };
                                                        let mut mem_trailing = 0.0_f32;
                                                        if member.key_pending {
                                                            mem_trailing += 18.0;
                                                        }
                                                        if member.streaming {
                                                            mem_trailing += 50.0;
                                                        }
                                                        if member.deafened || member.muted {
                                                            mem_trailing += 18.0;
                                                        }
                                                        let nick_w = (ui.available_width()
                                                            - mem_trailing)
                                                            .max(40.0);
                                                        let nick_resp = ui
                                                            .allocate_ui_with_layout(
                                                                vec2(nick_w, 20.0),
                                                                egui::Layout::left_to_right(
                                                                    egui::Align::Center,
                                                                ),
                                                                |ui| {
                                                                    ui.set_max_width(nick_w);
                                                                    ui.add(
                                                                        egui::Label::new(
                                                                            egui::RichText::new(
                                                                                &safe_nick,
                                                                            )
                                                                            .size(
                                                                                theme.typography.sm,
                                                                            )
                                                                            .color(name_color),
                                                                        )
                                                                        .truncate()
                                                                        .sense(Sense::click()),
                                                                    )
                                                                },
                                                            )
                                                            .inner;
                                                        if nick_resp
                                                            .on_hover_cursor(
                                                                CursorIcon::PointingHand,
                                                            )
                                                            .clicked()
                                                        {
                                                            inspect_member =
                                                                Some(member.unique_id.clone());
                                                        }

                                                        ui.with_layout(
                                                            egui::Layout::right_to_left(
                                                                egui::Align::Center,
                                                            ),
                                                            |ui| {
                                                                if member.key_pending {
                                                                    let (kr, _) =
                                                                        ui.allocate_exact_size(
                                                                            vec2(14.0, 14.0),
                                                                            Sense::hover(),
                                                                        );
                                                                    let angle =
                                                                        crate::animations::member_key_spin_angle(
                                                                            anim.elapsed_secs(),
                                                                            anim.reduce_motion(),
                                                                        );
                                                                    crate::views::overlays::paint_spinning_ring(
                                                                        ui,
                                                                        kr.center(),
                                                                        5.0,
                                                                        1.4,
                                                                        c.accent,
                                                                        angle,
                                                                    );
                                                                }
                                                                if member.streaming {
                                                                    render_live_member_badge(
                                                                        ui,
                                                                        theme,
                                                                        member.watching_stream,
                                                                    );
                                                                }
                                                                if member.deafened {
                                                                    inline_icon(
                                                                        ui,
                                                                        Icon::HeadphonesOff,
                                                                        13.0,
                                                                        c.danger,
                                                                    );
                                                                } else if member.muted {
                                                                    inline_icon(
                                                                        ui,
                                                                        Icon::MicOff,
                                                                        13.0,
                                                                        c.text_faint,
                                                                    );
                                                                }
                                                            },
                                                        );
                                                    });
                                                });
                                        }
                                    }
                                }

                                ui.add_space(10.0);

                                // 5. TEXT CHANNELS section (`#text-section`)
                                let has_explicit_text =
                                    srv.channels.iter().any(|ch| ch.kind == ChannelKind::Text);
                                ui.label(
                                    egui::RichText::new("TEXT CHANNELS")
                                        .font(theme.typography.semibold_font(theme.typography.xs))
                                        .color(c.text_faint),
                                );
                                for ch in &srv.channels {
                                    if has_explicit_text && ch.kind != ChannelKind::Text {
                                        continue;
                                    }
                                    if !filter.is_empty()
                                        && !ch.name.to_ascii_lowercase().contains(&filter)
                                    {
                                        continue;
                                    }
                                    let safe_ch_name = sanitize_display_text(&ch.name);
                                    let selected = !matches!(
                                        srv.center_mode,
                                        CenterViewMode::DirectMessages | CenterViewMode::Stage
                                    ) && srv.active_channel_id == ch.id;
                                    ui.horizontal(|ui| {
                                        ui.add_space(4.0);
                                        let tc_trailing =
                                            if ch.mention_count > 0 || ch.unread_count > 0 {
                                                36.0
                                            } else {
                                                0.0
                                            };
                                        let tc_w = (ui.available_width() - tc_trailing).max(40.0);
                                        let row_resp = ui
                                            .allocate_ui_with_layout(
                                                vec2(tc_w, 20.0),
                                                egui::Layout::left_to_right(egui::Align::Center),
                                                |ui| {
                                                    ui.set_max_width(tc_w);
                                                    ui.add(
                                                        egui::Label::new(
                                                            egui::RichText::new(format!(
                                                                "# {safe_ch_name}"
                                                            ))
                                                            .size(theme.typography.sm)
                                                            .color(if selected {
                                                                c.accent
                                                            } else if ch.unread_count > 0 {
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
                                        row_resp.widget_info(|| {
                                            WidgetInfo::selected(
                                                Role::Tab,
                                                true,
                                                selected,
                                                format!("Text channel {safe_ch_name}"),
                                            )
                                        });
                                        if row_resp
                                            .on_hover_cursor(CursorIcon::PointingHand)
                                            .clicked()
                                        {
                                            select_channel = Some(ch.id);
                                        }
                                        ui.with_layout(
                                            egui::Layout::right_to_left(egui::Align::Center),
                                            |ui| {
                                                if ch.mention_count > 0 {
                                                    badge_pill(
                                                        ui,
                                                        theme,
                                                        &format!("@{}", ch.mention_count),
                                                        BadgeTone::Danger,
                                                    );
                                                } else if ch.unread_count > 0 {
                                                    badge_pill(
                                                        ui,
                                                        theme,
                                                        &ch.unread_count.to_string(),
                                                        BadgeTone::Accent,
                                                    );
                                                }
                                            },
                                        );
                                    });
                                }

                                if let Some(id) = toggle_collapse {
                                    if let Some(ch) = srv.channels.iter_mut().find(|c| c.id == id) {
                                        ch.collapsed = !ch.collapsed;
                                    }
                                    actions.push(UiAction::ToggleChannelCollapse(id));
                                }
                                if let Some(id) = join_voice {
                                    srv.voice_channel_id = id;
                                    actions.push(UiAction::JoinVoiceChannel(id));
                                }
                                if let Some(id) = select_channel {
                                    srv.active_channel_id = id;
                                    srv.selected_member_uid = None;
                                    if matches!(
                                        srv.center_mode,
                                        CenterViewMode::DirectMessages | CenterViewMode::Stage
                                    ) {
                                        srv.center_mode = CenterViewMode::ChannelChat;
                                    }
                                    actions.push(UiAction::SelectChannel(id));
                                }
                                if let Some(uid) = inspect_member {
                                    srv.selected_member_uid = Some(uid.clone());
                                    srv.details_open = true;
                                    actions.push(UiAction::SelectMember(Some(uid)));
                                }
                            });
                    });
            });

            if let Some(ref overlay) = conn_overlay {
                let channels_bottom = ui.cursor().top();
                let overlay_rect = Rect::from_min_max(
                    pos2(ui.max_rect().left(), top_before_channels),
                    pos2(ui.max_rect().right(), channels_bottom),
                );
                ui.painter().rect_filled(
                    overlay_rect,
                    CornerRadius::ZERO,
                    c.bg_raised.gamma_multiply(0.68),
                );
                crate::views::overlays::render_connection_overlay(
                    ui,
                    theme,
                    overlay,
                    overlay_rect,
                    actions,
                );
            }
        },
    );
}

/// Full-width `#direct-messages` row (`app-shell.css .side-row`).
fn render_messages_nav_row(
    ui: &mut Ui,
    theme: &Theme,
    active: bool,
    unread: u32,
) -> egui::Response {
    let c = &theme.colors;
    let w = ui.available_width();
    let (rect, resp) = ui.allocate_exact_size(vec2(w, 30.0), Sense::click());
    resp.widget_info(|| WidgetInfo::selected(Role::Button, true, active, "Messages"));
    if ui.is_rect_visible(rect) {
        let fill = if active {
            c.accent_dim
        } else if resp.hovered() {
            c.bg_hover
        } else {
            Color32::TRANSPARENT
        };
        ui.painter().rect_filled(rect, CornerRadius::same(6), fill);
        if resp.has_focus() {
            ui.painter().rect_stroke(
                rect.shrink(1.0),
                CornerRadius::same(6),
                Stroke::new(2.0, c.border_accent),
                StrokeKind::Inside,
            );
        }
        let fg = if active || resp.hovered() {
            c.text
        } else {
            c.text_dim
        };
        let icon_r =
            Rect::from_center_size(pos2(rect.left() + 14.0, rect.center().y), Vec2::splat(15.0));
        paint_icon(
            ui,
            Icon::Messages,
            icon_r,
            if active { c.accent } else { c.text_faint },
        );
        ui.painter().text(
            pos2(rect.left() + 28.0, rect.center().y),
            Align2::LEFT_CENTER,
            "Messages",
            theme.typography.medium_font(theme.typography.body),
            fg,
        );
        if unread > 0 {
            ui.painter().text(
                pos2(rect.right() - 8.0, rect.center().y),
                Align2::RIGHT_CENTER,
                unread.to_string(),
                theme.typography.bold_font(theme.typography.xs),
                c.live_badge,
            );
        }
    }
    resp.on_hover_cursor(CursorIcon::PointingHand)
}

/// Full-width `#ptt-btn` hold button (`midnight.css #voice-bar > #ptt-btn`, height 28px).
/// Visible text -> NO hover tooltip.
fn render_full_width_ptt_button(
    ui: &mut Ui,
    theme: &Theme,
    label: &str,
    active: bool,
    enabled: bool,
) -> egui::Response {
    let c = &theme.colors;
    let w = ui.available_width().max(80.0);
    let sense = if enabled {
        Sense::click_and_drag()
    } else {
        Sense::hover()
    };
    let (rect, resp) = ui.allocate_exact_size(vec2(w, 28.0), sense);
    resp.widget_info(|| WidgetInfo::labeled(Role::Button, enabled, label));
    if ui.is_rect_visible(rect) {
        let hovered = enabled && resp.hovered();
        let (fill, text_color, border) = if active {
            (c.accent, c.on_accent, c.accent)
        } else {
            (c.bg_panel, c.text, c.border)
        };
        let bg = if !enabled {
            fill.gamma_multiply(0.55)
        } else if hovered {
            if active {
                c.accent.lerp_to_gamma(Color32::WHITE, 0.12)
            } else {
                c.bg_hover
            }
        } else {
            fill
        };
        let stroke = if hovered {
            Stroke::new(1.0, c.border_accent)
        } else {
            Stroke::new(1.0, border)
        };
        ui.painter().rect(
            rect,
            CornerRadius::same(theme.radius.sm),
            bg,
            stroke,
            StrokeKind::Inside,
        );
        if resp.has_focus() {
            ui.painter().rect_stroke(
                rect.expand(1.0),
                CornerRadius::same(theme.radius.sm.saturating_add(1)),
                Stroke::new(2.0, c.border_accent),
                StrokeKind::Outside,
            );
        }
        ui.painter().text(
            rect.center(),
            Align2::CENTER_CENTER,
            label,
            if active {
                theme.typography.semibold_font(theme.typography.sm)
            } else {
                theme.typography.body_font(theme.typography.sm)
            },
            if enabled { text_color } else { c.text_faint },
        );
    }
    if enabled {
        resp.on_hover_cursor(CursorIcon::PointingHand)
    } else {
        resp
    }
}

/// `"● LIVE"` pill badge matching `app-shell.css .client-stream-state.client-live`
/// (with cyan outline ring when `watching_stream == true`).
fn render_live_member_badge(ui: &mut Ui, theme: &Theme, watching: bool) {
    let c = &theme.colors;
    let (rect, _) = ui.allocate_exact_size(vec2(44.0, 18.0), Sense::hover());
    if ui.is_rect_visible(rect) {
        ui.painter()
            .rect_filled(rect, CornerRadius::same(5), c.live_badge);
        if watching {
            ui.painter().rect_stroke(
                rect.expand(1.5),
                CornerRadius::same(6),
                Stroke::new(1.5, c.accent),
                StrokeKind::Outside,
            );
        }
        ui.painter().circle_filled(
            pos2(rect.left() + 8.0, rect.center().y),
            2.5,
            Color32::WHITE,
        );
        ui.painter().text(
            pos2(rect.left() + 14.0, rect.center().y),
            Align2::LEFT_CENTER,
            "LIVE",
            theme.typography.bold_font(9.5),
            Color32::WHITE,
        );
    }
}

fn render_voice_dock(
    ui: &mut Ui,
    theme: &Theme,
    srv: &mut ServerTabState,
    actions: &mut Vec<UiAction>,
    anim: &AnimationClock,
) {
    let c = &theme.colors;
    egui::Frame::NONE
        .fill(c.bg_panel)
        .stroke(Stroke::new(1.0, c.border))
        .corner_radius(CornerRadius::same(12))
        .outer_margin(egui::Margin::same(10))
        .inner_margin(egui::Margin::same(12))
        .show(ui, |ui| {
            // Incoming private call ringing banner (`Accept` / `Decline`)
            if let Some(call) = srv.active_call.as_ref().filter(|c| c.incoming_ringing) {
                let call_id = call.call_id.clone();
                let caller = sanitize_display_text(&call.label);
                let pulse = anim.unread_pulse();
                egui::Frame::NONE
                    .fill(c.accent_dim)
                    .stroke(Stroke::new(
                        1.2,
                        c.accent.gamma_multiply(0.6 + 0.4 * pulse.factor),
                    ))
                    .corner_radius(CornerRadius::same(8))
                    .inner_margin(egui::Margin::same(8))
                    .show(ui, |ui| {
                        ui.label(
                            egui::RichText::new(format!("Incoming call: {caller}"))
                                .font(theme.typography.semibold_font(theme.typography.sm))
                                .color(c.text),
                        );
                        ui.add_space(4.0);
                        ui.horizontal(|ui| {
                            if button(ui, theme, "Accept", ButtonVariant::Primary).clicked() {
                                actions.push(UiAction::AcceptPrivateCall(call_id.clone()));
                            }
                            if button(ui, theme, "Decline", ButtonVariant::Danger).clicked() {
                                actions.push(UiAction::DeclinePrivateCall(call_id));
                            }
                        });
                    });
                ui.add_space(6.0);
            }

            let (
                connected_voice,
                mic_muted,
                deafened,
                ptt_active,
                camera_on,
                sharing,
                low_bw,
                e2ee_verified,
                has_safety_num,
                voice_label,
            ) = match &srv.active_call {
                Some(call) => (
                    true,
                    call.mic_muted,
                    call.deafened,
                    call.ptt_active,
                    call.camera_on,
                    call.screen_sharing,
                    call.low_bandwidth,
                    call.e2ee_verified,
                    call.safety_number.is_some(),
                    sanitize_display_text(&call.label),
                ),
                None => (
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    "Voice disconnected".to_owned(),
                ),
            };

            let safe_nick = sanitize_display_text(&srv.nickname);

            // 1. Identity + status row (`app-shell.css .voice-self`)
            ui.horizontal(|ui| {
                let (av_rect, _) = ui.allocate_exact_size(vec2(32.0, 32.0), Sense::hover());
                let initials = server_initial(&safe_nick);
                paint_avatar(
                    ui,
                    theme,
                    av_rect.center(),
                    15.0,
                    avatar_color_for_key(&safe_nick),
                    &initials,
                    ptt_active.then_some(anim),
                );
                let id_w = (ui.available_width() - 32.0).max(60.0);
                ui.allocate_ui(vec2(id_w, 34.0), |ui| {
                    ui.vertical(|ui| {
                        ui.horizontal(|ui| {
                            let nick_w = if sharing {
                                (ui.available_width() - 48.0).max(36.0)
                            } else {
                                ui.available_width().max(36.0)
                            };
                            ui.allocate_ui_with_layout(
                                vec2(nick_w, 17.0),
                                egui::Layout::left_to_right(egui::Align::Center),
                                |ui| {
                                    ui.set_max_width(nick_w);
                                    ui.add(
                                        egui::Label::new(
                                            egui::RichText::new(&safe_nick)
                                                .font(
                                                    theme
                                                        .typography
                                                        .bold_font(theme.typography.body),
                                                )
                                                .color(c.text),
                                        )
                                        .truncate(),
                                    );
                                },
                            );
                            if sharing {
                                render_live_member_badge(ui, theme, false);
                            }
                        });
                        ui.horizontal(|ui| {
                            let lbl_w = if has_safety_num {
                                (ui.available_width() - 18.0).max(36.0)
                            } else {
                                ui.available_width().max(36.0)
                            };
                            ui.allocate_ui_with_layout(
                                vec2(lbl_w, 15.0),
                                egui::Layout::left_to_right(egui::Align::Center),
                                |ui| {
                                    ui.set_max_width(lbl_w);
                                    ui.add(
                                        egui::Label::new(
                                            egui::RichText::new(&voice_label)
                                                .size(theme.typography.xs)
                                                .color(if connected_voice {
                                                    c.online
                                                } else {
                                                    c.text_dim
                                                }),
                                        )
                                        .truncate(),
                                    );
                                },
                            );
                            if has_safety_num {
                                inline_icon(
                                    ui,
                                    if e2ee_verified {
                                        Icon::Shield
                                    } else {
                                        Icon::Lock
                                    },
                                    12.0,
                                    if e2ee_verified { c.online } else { c.accent },
                                );
                            }
                        });
                    });
                });
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if icon_button_sized(
                        ui,
                        theme,
                        Icon::Chart,
                        "Voice diagnostics",
                        vec2(26.0, 26.0),
                        false,
                        false,
                    )
                    .clicked()
                    {
                        actions.push(UiAction::OpenVoiceDiagnostics);
                    }
                });
            });

            // 2. 3-step call connection status (`call-connection.css` #141)
            if let Some(call) = &srv.active_call
                && (srv.voice_channel_id > 0 || call.is_private_call)
            {
                ui.add_space(4.0);
                crate::views::overlays::render_call_connection_status(
                    ui,
                    theme,
                    call.connection_phase,
                    &call.media_direction,
                    anim,
                );
            }

            ui.add_space(6.0);

            // 3. Full-width Push-to-talk hold button (`midnight.css #voice-bar > #ptt-btn`,
            //    visible text -> NO hover tooltip)
            let ptt_label = if ptt_active {
                "TRANSMITTING (PTT)"
            } else {
                "Hold to Talk"
            };
            let ptt_resp =
                render_full_width_ptt_button(ui, theme, ptt_label, ptt_active, connected_voice);
            let ptt_id = Id::unique(("ptt-pointer-owned", srv.tab_id.as_str()));
            let pointer_owned = ui
                .ctx()
                .data(|d| d.get_temp::<bool>(ptt_id).unwrap_or(false));
            let primary_down = ui.input(|i| i.pointer.primary_down());

            if connected_voice && ptt_resp.is_pointer_button_down_on() {
                if !pointer_owned {
                    ui.ctx().data_mut(|d| d.insert_temp(ptt_id, true));
                }
                if !ptt_active {
                    if let Some(call) = srv.active_call.as_mut() {
                        call.ptt_active = true;
                    }
                    actions.push(UiAction::SetPttActive(true));
                }
            } else if pointer_owned && (!primary_down || !connected_voice) {
                ui.ctx().data_mut(|d| d.insert_temp(ptt_id, false));
                if let Some(call) = srv.active_call.as_mut()
                    && call.ptt_active
                {
                    call.ptt_active = false;
                    actions.push(UiAction::SetPttActive(false));
                }
            }

            ui.add_space(6.0);

            // 4. Equal-width 5-icon voice control row (`midnight.css .voice-buttons`)
            let ctrl_w = ((ui.available_width() - 20.0) / 5.0).clamp(24.0, 48.0);
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 5.0;
                if icon_button_sized(
                    ui,
                    theme,
                    if mic_muted { Icon::MicOff } else { Icon::Mic },
                    if mic_muted {
                        "Unmute microphone"
                    } else {
                        "Mute microphone"
                    },
                    vec2(ctrl_w, 34.0),
                    mic_muted,
                    mic_muted,
                )
                .clicked()
                {
                    if let Some(call) = srv.active_call.as_mut() {
                        call.mic_muted = !call.mic_muted;
                    }
                    actions.push(UiAction::ToggleMicMute);
                }

                if icon_button_sized(
                    ui,
                    theme,
                    if deafened {
                        Icon::HeadphonesOff
                    } else {
                        Icon::Headphones
                    },
                    if deafened { "Undeafen" } else { "Deafen" },
                    vec2(ctrl_w, 34.0),
                    deafened,
                    deafened,
                )
                .clicked()
                {
                    if let Some(call) = srv.active_call.as_mut() {
                        call.deafened = !call.deafened;
                    }
                    actions.push(UiAction::ToggleDeafen);
                }

                if icon_button_sized(
                    ui,
                    theme,
                    if camera_on {
                        Icon::Camera
                    } else {
                        Icon::CameraOff
                    },
                    if camera_on {
                        "Turn camera off"
                    } else {
                        "Turn camera on"
                    },
                    vec2(ctrl_w, 34.0),
                    camera_on,
                    false,
                )
                .clicked()
                {
                    if let Some(call) = srv.active_call.as_mut() {
                        call.camera_on = !call.camera_on;
                    }
                    actions.push(UiAction::ToggleCamera);
                }

                if icon_button_sized(
                    ui,
                    theme,
                    Icon::Screen,
                    if sharing {
                        "Stop screen sharing"
                    } else {
                        "Start screen sharing"
                    },
                    vec2(ctrl_w, 34.0),
                    sharing,
                    false,
                )
                .clicked()
                {
                    if let Some(call) = srv.active_call.as_mut() {
                        call.screen_sharing = !call.screen_sharing;
                    }
                    actions.push(UiAction::ToggleScreenShare);
                }

                if icon_button_sized(
                    ui,
                    theme,
                    Icon::Signal,
                    if low_bw {
                        "Disable low-bandwidth mode"
                    } else {
                        "Enable low-bandwidth mode"
                    },
                    vec2(ctrl_w, 34.0),
                    low_bw,
                    false,
                )
                .clicked()
                {
                    if let Some(call) = srv.active_call.as_mut() {
                        call.low_bandwidth = !call.low_bandwidth;
                    }
                    actions.push(UiAction::ToggleLowBandwidth);
                }
            });

            // 5. Full-width crimson `Leave voice` bar (`midnight.css #voice-leave-channel`)
            if connected_voice {
                ui.add_space(6.0);
                let leave_w = ui.available_width();
                let (rect, resp) = ui.allocate_exact_size(vec2(leave_w, 30.0), Sense::click());
                resp.widget_info(|| WidgetInfo::labeled(Role::Button, true, "Disconnect voice"));
                if ui.is_rect_visible(rect) {
                    let fill = if resp.hovered() {
                        LEAVE_VOICE_HOVER
                    } else {
                        LEAVE_VOICE_BG
                    };
                    ui.painter().rect(
                        rect,
                        CornerRadius::same(7),
                        fill,
                        Stroke::new(1.0, LEAVE_VOICE_BORDER),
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
                    let g = ui.painter().layout_no_wrap(
                        "Leave voice".to_owned(),
                        theme.typography.semibold_font(theme.typography.sm),
                        Color32::WHITE,
                    );
                    let icon_sz = 14.0;
                    let total_w = icon_sz + 6.0 + g.size().x;
                    let start_x = rect.center().x - total_w * 0.5;
                    let icon_r = Rect::from_min_size(
                        pos2(start_x, rect.center().y - icon_sz * 0.5),
                        Vec2::splat(icon_sz),
                    );
                    paint_icon(ui, Icon::Hangup, icon_r, Color32::WHITE);
                    ui.painter().galley(
                        pos2(start_x + icon_sz + 6.0, rect.center().y - g.size().y * 0.5),
                        g,
                        Color32::WHITE,
                    );
                }
                if resp.on_hover_cursor(CursorIcon::PointingHand).clicked() {
                    actions.push(UiAction::DisconnectVoice);
                }
            }
        });
}
