//! Left navigation sidebar: server header, Direct Messages list, collapsible
//! voice/text channel tree with live speaking avatars, search filter, and
//! bottom voice-status dock (`midnight.css`, `app-shell.css`).

use std::collections::HashMap;

use egui::{CornerRadius, Id, ScrollArea, Sense, Stroke, Ui, WidgetInfo, accesskit::Role, vec2};

use crate::animations::AnimationClock;
use crate::model::{
    CenterViewMode, ChannelKind, MemberEntry, UiAction, UiState, sanitize_display_text,
    server_initial,
};
use crate::theme::{Theme, parse_hex_color};
use crate::widgets::{
    BadgeTone, ButtonVariant, Icon, badge_pill, button, hold_button_enabled, icon_button_sized,
    inline_icon, named_region, paint_avatar, paint_status_dot, search_input,
};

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
            let conn_overlay = srv.connection_overlay.clone();
            let top_before_channels = ui.cursor().top();
            ui.add_enabled_ui(conn_overlay.is_none(), |ui| {
            // Server header
            egui::Frame::NONE
                .inner_margin(egui::Margin::symmetric(12, 10))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        let safe_srv_label = sanitize_display_text(&srv.label);
                        let initial = server_initial(&safe_srv_label);
                        let (badge_rect, _) =
                            ui.allocate_exact_size(vec2(32.0, 32.0), Sense::hover());
                        ui.painter().rect(
                            badge_rect,
                            CornerRadius::same(theme.radius.md),
                            c.bg_panel,
                            c.border_stroke(),
                            egui::StrokeKind::Inside,
                        );
                        let g = ui.painter().layout_no_wrap(
                            initial,
                            theme.typography.body_font(theme.typography.md),
                            c.accent,
                        );
                        ui.painter().galley(
                            egui::Align2::CENTER_CENTER
                                .align_size_within_rect(g.size(), badge_rect)
                                .min,
                            g,
                            c.accent,
                        );

                        ui.vertical(|ui| {
                            ui.label(
                                egui::RichText::new(safe_srv_label)
                                    .size(theme.typography.md)
                                    .strong()
                                    .color(c.text),
                            );
                            if !srv.server_summary.is_empty() {
                                ui.label(
                                    egui::RichText::new(sanitize_display_text(&srv.server_summary))
                                        .size(theme.typography.xs)
                                        .color(c.text_dim),
                                );
                            }
                        });
                    });
                });

            ui.separator();

            // Filter search box
            egui::Frame::NONE
                .inner_margin(egui::Margin::symmetric(10, 6))
                .show(ui, |ui| {
                    search_input(
                        ui,
                        theme,
                        "channel-filter",
                        &mut srv.channel_filter,
                        "Filter channels or people...",
                        "Filter channels or people",
                    );
                });

            // Reserve bottom space for voice dock
            let dock_height = 174.0;
            let tree_height = (ui.available_height() - dock_height).max(120.0);

            ScrollArea::vertical()
                .id_salt("sidebar-scroll")
                .max_height(tree_height)
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    egui::Frame::NONE
                        .inner_margin(egui::Margin::symmetric(8, 4))
                        .show(ui, |ui| {
                            let filter = srv.channel_filter.trim().to_ascii_lowercase();

                            // Direct Messages section
                            ui.horizontal(|ui| {
                                ui.label(
                                    egui::RichText::new("DIRECT")
                                        .size(theme.typography.xs)
                                        .strong()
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
                            let dm_label = if dm_unread > 0 {
                                format!("Messages  ({dm_unread})")
                            } else {
                                "Messages".to_owned()
                            };
                            let dm_active = srv.center_mode == CenterViewMode::DirectMessages;
                            if button(
                                ui,
                                theme,
                                &dm_label,
                                if dm_active {
                                    ButtonVariant::Primary
                                } else {
                                    ButtonVariant::Ghost
                                },
                            )
                            .clicked()
                            {
                                srv.center_mode = CenterViewMode::DirectMessages;
                                actions.push(UiAction::OpenDirectMessages);
                            }

                            // Compact DM list preview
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
                                    let (dot_rect, _) =
                                        ui.allocate_exact_size(vec2(10.0, 10.0), Sense::hover());
                                    paint_status_dot(
                                        ui,
                                        theme,
                                        dot_rect.center(),
                                        3.5,
                                        dm.presence,
                                        c.bg_raised,
                                    );
                                    let row_resp = ui.add(
                                        egui::Label::new(
                                            egui::RichText::new(&safe_title)
                                                .size(theme.typography.sm)
                                                .color(if is_open { c.accent } else { c.text_dim }),
                                        )
                                        .sense(Sense::click()),
                                    );
                                    row_resp.widget_info(|| {
                                        WidgetInfo::selected(
                                            Role::ListItem,
                                            true,
                                            is_open,
                                            &safe_title,
                                        )
                                    });
                                    if row_resp.clicked() {
                                        select_dm = Some(dm.id.clone());
                                    }
                                    if dm.unread_count > 0 {
                                        badge_pill(
                                            ui,
                                            theme,
                                            &dm.unread_count.to_string(),
                                            BadgeTone::Live,
                                        );
                                    }
                                });
                            }
                            if let Some(dm_id) = select_dm {
                                srv.active_dm_id = Some(dm_id.clone());
                                srv.center_mode = CenterViewMode::DirectMessages;
                                actions.push(UiAction::SelectDmConversation(dm_id));
                            }

                            ui.add_space(10.0);

                            // Voice Channels section
                            ui.horizontal(|ui| {
                                ui.label(
                                    egui::RichText::new("VOICE CHANNELS")
                                        .size(theme.typography.xs)
                                        .strong()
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

                            // Group members by voice channel once per frame (O(M) instead of O(C * M)).
                            let mut voice_members: HashMap<i64, Vec<&MemberEntry>> = HashMap::new();
                            for m in &srv.members {
                                if m.voice_channel_id > 0 {
                                    voice_members.entry(m.voice_channel_id).or_default().push(m);
                                }
                            }

                            let mut toggle_collapse = None;
                            let mut join_voice = None;
                            let mut select_channel = None;

                            for ch in &srv.channels {
                                if ch.kind != ChannelKind::Voice {
                                    continue;
                                }
                                let members_here =
                                    voice_members.get(&ch.id).map(Vec::as_slice).unwrap_or(&[]);
                                let matches_filter = filter.is_empty()
                                    || ch.name.to_ascii_lowercase().contains(&filter)
                                    || members_here
                                        .iter()
                                        .any(|m| m.nickname.to_ascii_lowercase().contains(&filter));
                                if !matches_filter {
                                    continue;
                                }

                                let depth = ch.depth.min(8);
                                let safe_ch_name = sanitize_display_text(&ch.name);
                                let is_mine = ch.is_current_voice || srv.voice_channel_id == ch.id;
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
                                        vec2(20.0, 20.0),
                                        false,
                                        false,
                                    )
                                    .clicked()
                                    {
                                        toggle_collapse = Some(ch.id);
                                    }

                                    let ch_icon = if ch.locked || ch.password_protected {
                                        Icon::Lock
                                    } else {
                                        Icon::Speaker
                                    };
                                    inline_icon(
                                        ui,
                                        ch_icon,
                                        14.0,
                                        if is_mine { c.accent } else { c.text_dim },
                                    );
                                    let resp = ui.add(
                                        egui::Label::new(
                                            egui::RichText::new(&safe_ch_name)
                                                .size(theme.typography.body)
                                                .strong()
                                                .color(if is_mine { c.accent } else { c.text }),
                                        )
                                        .sense(Sense::click()),
                                    );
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
                                    if resp.double_clicked() {
                                        join_voice = Some(ch.id);
                                    } else if resp.clicked() {
                                        select_channel = Some(ch.id);
                                    }

                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            if ch.recording {
                                                badge_pill(ui, theme, "REC", BadgeTone::Danger);
                                            }
                                            let occ = if ch.user_limit > 0 {
                                                format!("{}/{}", members_here.len(), ch.user_limit)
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

                                // Render connected voice members beneath channel
                                if !ch.collapsed {
                                    for member in members_here {
                                        let safe_nick = sanitize_display_text(&member.nickname);
                                        ui.horizontal(|ui| {
                                            ui.add_space(f32::from(depth) * 12.0 + 22.0);
                                            let (av_rect, _) = ui.allocate_exact_size(
                                                vec2(26.0, 26.0),
                                                Sense::hover(),
                                            );
                                            let fill = parse_hex_color(&member.avatar_color_hex)
                                                .unwrap_or(c.text_faint);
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
                                                let pulse =
                                                    0.55 + 0.35 * anim.connecting_wave_phase();
                                                c.text_dim.gamma_multiply(pulse)
                                            } else {
                                                c.text_dim
                                            };
                                            ui.label(
                                                egui::RichText::new(&safe_nick)
                                                    .size(theme.typography.sm)
                                                    .color(name_color),
                                            );

                                            ui.with_layout(
                                                egui::Layout::right_to_left(egui::Align::Center),
                                                |ui| {
                                                    if member.key_pending {
                                                        let (kr, _) = ui.allocate_exact_size(
                                                            vec2(14.0, 14.0),
                                                            Sense::hover(),
                                                        );
                                                        let angle = crate::animations::member_key_spin_angle(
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
                                                        badge_pill(
                                                            ui,
                                                            theme,
                                                            "LIVE",
                                                            BadgeTone::Live,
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
                                    }
                                }
                            }

                            ui.add_space(10.0);

                            // Text Channels section
                            ui.label(
                                egui::RichText::new("TEXT CHANNELS")
                                    .size(theme.typography.xs)
                                    .strong()
                                    .color(c.text_faint),
                            );
                            for ch in &srv.channels {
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
                                    let row_resp = ui.add(
                                        egui::Label::new(
                                            egui::RichText::new(format!("# {safe_ch_name}"))
                                                .size(theme.typography.sm)
                                                .color(if selected {
                                                    c.accent
                                                } else if ch.unread_count > 0 {
                                                    c.text
                                                } else {
                                                    c.text_dim
                                                }),
                                        )
                                        .sense(Sense::click()),
                                    );
                                    row_resp.widget_info(|| {
                                        WidgetInfo::selected(
                                            Role::Tab,
                                            true,
                                            selected,
                                            format!("Text channel {safe_ch_name}"),
                                        )
                                    });
                                    if row_resp.clicked() {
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
                                if matches!(
                                    srv.center_mode,
                                    CenterViewMode::DirectMessages | CenterViewMode::Stage
                                ) {
                                    srv.center_mode = CenterViewMode::ChannelChat;
                                }
                                actions.push(UiAction::SelectChannel(id));
                            }
                        });
                });
            });

            if let Some(ref overlay) = conn_overlay {
                let channels_bottom = ui.cursor().top();
                let overlay_rect = egui::Rect::from_min_max(
                    egui::pos2(ui.max_rect().left(), top_before_channels),
                    egui::pos2(ui.max_rect().right(), channels_bottom),
                );
                // Dim underlying disabled channels/DMs and render the interactive overlay
                // strictly over the non-voice-dock area (zero click-through, zero dock overlap).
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

            // Bottom voice-status dock (`midnight.css` `#sidebar > #voice-bar`)
            render_voice_dock(ui, theme, srv, actions, anim);
        },
    );
}

fn render_voice_dock(
    ui: &mut Ui,
    theme: &Theme,
    srv: &mut crate::model::ServerTabState,
    actions: &mut Vec<UiAction>,
    anim: &AnimationClock,
) {
    let c = &theme.colors;
    egui::Frame::NONE
        .fill(c.bg_panel)
        .stroke(Stroke::new(1.0, c.border))
        .corner_radius(CornerRadius::same(theme.radius.lg))
        .outer_margin(egui::Margin::same(8))
        .inner_margin(egui::Margin::same(10))
        .show(ui, |ui| {
            let (connected_voice, mic_muted, deafened, ptt_active, camera_on, sharing, voice_label) =
                match &srv.active_call {
                    Some(call) => (
                        true,
                        call.mic_muted,
                        call.deafened,
                        call.ptt_active,
                        call.camera_on,
                        call.screen_sharing,
                        sanitize_display_text(&call.label),
                    ),
                    None => (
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

            // Identity + status row
            ui.horizontal(|ui| {
                let (av_rect, _) = ui.allocate_exact_size(vec2(30.0, 30.0), Sense::hover());
                let initials = server_initial(&safe_nick);
                paint_avatar(
                    ui,
                    theme,
                    av_rect.center(),
                    14.0,
                    c.accent_dim,
                    &initials,
                    ptt_active.then_some(anim),
                );
                ui.vertical(|ui| {
                    ui.label(
                        egui::RichText::new(&safe_nick)
                            .size(theme.typography.body)
                            .strong()
                            .color(c.text),
                    );
                    ui.label(
                        egui::RichText::new(&voice_label)
                            .size(theme.typography.xs)
                            .color(if connected_voice {
                                c.online
                            } else {
                                c.text_dim
                            }),
                    );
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

            ui.add_space(6.0);

            // 3-step call connection status (`call-connection.css` #141):
            // shown only while actively connected/connecting to a voice channel or private call.
            if let Some(call) = &srv.active_call
                && (srv.voice_channel_id > 0 || call.is_private_call)
            {
                crate::views::overlays::render_call_connection_status(
                    ui,
                    theme,
                    call.connection_phase,
                    &call.media_direction,
                    anim,
                );
                ui.add_space(4.0);
            }

            // Push-to-talk hold button (visible text -> NO hover tooltip).
            // Disabled when not connected to voice; tracks pointer-owned hold in egui temp
            // memory so releasing the pointer outside the button always clears PTT without
            // interfering with a keyboard-hotkey-owned PTT hold.
            let ptt_label = if ptt_active {
                "TRANSMITTING (PTT)"
            } else {
                "Hold to Talk"
            };
            let ptt_resp = hold_button_enabled(
                ui,
                theme,
                ptt_label,
                if ptt_active {
                    ButtonVariant::Primary
                } else {
                    ButtonVariant::Secondary
                },
                connected_voice,
            );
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

            // Icon-only voice control buttons (EVERY icon-only button has a tooltip!)
            ui.horizontal(|ui| {
                if icon_button_sized(
                    ui,
                    theme,
                    if mic_muted { Icon::MicOff } else { Icon::Mic },
                    if mic_muted {
                        "Unmute microphone"
                    } else {
                        "Mute microphone"
                    },
                    vec2(38.0, 32.0),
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
                    vec2(38.0, 32.0),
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
                    Icon::Camera,
                    if camera_on {
                        "Turn camera off"
                    } else {
                        "Turn camera on"
                    },
                    vec2(38.0, 32.0),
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
                    vec2(38.0, 32.0),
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

                if connected_voice
                    && icon_button_sized(
                        ui,
                        theme,
                        Icon::Disconnect,
                        "Disconnect voice",
                        vec2(38.0, 32.0),
                        false,
                        true,
                    )
                    .clicked()
                {
                    actions.push(UiAction::DisconnectVoice);
                }
            });
        });
}
