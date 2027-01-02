//! Left navigation sidebar: server header, Direct section, collapsible
//! voice/text channel tree with leaf-chevron hiding, member guide lines,
//! 26px speaking plasma avatars, right-click context menus, and Go Midnight
//! voice-status dock (`midnight.css`, `workspace.css`, `app-shell.css`).

use std::collections::{BTreeSet, HashMap, HashSet};

use egui::{
    Align2, Color32, CornerRadius, CursorIcon, Id, Key, PopupCloseBehavior, Rect, ScrollArea,
    Sense, Stroke, StrokeKind, Ui, Vec2, WidgetInfo, accesskit::Role, pos2, vec2,
};

use noxa_client::app::ContactVerification;

use crate::animations::AnimationClock;
use crate::model::{
    AdminTab, CenterViewMode, ChannelKind, ConnectionQuality, MemberEntry, PresenceStatus,
    ServerTabState, SettingsTab, UiAction, UiState, sanitize_display_text, server_initial,
};
use crate::theme::{Theme, avatar_color_for_key, parse_hex_color, readable_role_color, rgb};
use crate::widgets::{
    ButtonVariant, ContextMenuItem, Icon, button, context_menu_items, icon_button_dock,
    icon_button_sized, inline_icon, named_region, paint_avatar, paint_icon, paint_noxa_logo_image,
    paint_status_dot, search_input,
};

const LEAVE_VOICE_BG: Color32 = rgb(0x8a2635);
const LEAVE_VOICE_HOVER: Color32 = rgb(0xac3043);
const LEAVE_VOICE_BORDER: Color32 = rgb(0xb43d50);

#[derive(Clone)]
enum TreeRowKind {
    VoiceChannel {
        id: i64,
        parent_id: i64,
        collapsed: bool,
        expandable: bool,
        is_mine: bool,
    },
    Member {
        uid: String,
        client: String,
        channel_id: i64,
    },
    TextChannel {
        id: i64,
    },
}

struct TreeRowNav {
    id: Id,
    kind: TreeRowKind,
    rect: Rect,
}

fn voice_ch_row_id(tab_id: &str, ch_id: i64) -> Id {
    Id::unique(("sidebar-voice-ch", tab_id, ch_id))
}

fn member_row_id(tab_id: &str, ch_id: i64, uid: &str, client_id: &str) -> Id {
    Id::unique(("sidebar-member", tab_id, ch_id, uid, client_id))
}

fn text_ch_row_id(tab_id: &str, ch_id: i64) -> Id {
    Id::unique(("sidebar-text-ch", tab_id, ch_id))
}

/// Returns true when the sidebar should open the member inspector.
fn member_menu(
    ui: &mut Ui,
    theme: &Theme,
    settings: &noxa_client::Settings,
    srv: &ServerTabState,
    member: &MemberEntry,
    deferred_actions: &mut Vec<UiAction>,
) -> bool {
    let c = &theme.colors;

    ui.spacing_mut().item_spacing.y = 1.0;
    ui.spacing_mut().button_padding.x = 10.0;
    ui.visuals_mut().widgets.hovered.weak_bg_fill = c.bg_hover;
    let mut chosen = None;
    let mut row = |ui: &mut Ui, id: &'static str, text: &str| {
        let primary = id == "dm";
        let danger = matches!(id, "ban" | "kick_srv" | "kick_ch");
        let label = egui::RichText::new(text).size(13.0).color(if danger {
            c.danger
        } else if primary {
            c.text
        } else {
            c.text_dim
        });
        let label = if primary { label.strong() } else { label };
        if ui
            .add(
                egui::Button::new(label)
                    .min_size(vec2(0.0, 28.0))
                    .corner_radius(5),
            )
            .clicked()
        {
            chosen = Some(id);
        }
    };
    if !member.is_self && !member.unique_id.is_empty() {
        row(ui, "dm", "Send private message");
    }
    if !member.client_id.is_empty() {
        row(ui, "client_info", "Client info");
    }
    if !member.is_self {
        if !member.unique_id.is_empty() {
            if srv.can_manage_access {
                row(ui, "roles", "Assign roles…");
            }
            if !member.blocked
                && !srv
                    .active_call
                    .as_ref()
                    .is_some_and(|call| call.is_private_call)
            {
                row(ui, "call", "Start call");
            }
            ui.separator();
            member_audio(ui, theme, settings, &member.unique_id, deferred_actions);
            ui.separator();
        }
        if !member.client_id.is_empty() {
            row(ui, "poke", "Poke…");
        }
        if !member.unique_id.is_empty() {
            if settings
                .contacts
                .iter()
                .any(|contact| contact.unique_id == member.unique_id)
            {
                ui.add_enabled(
                    false,
                    egui::Button::new("✓ Add contact").min_size(vec2(0.0, 28.0)),
                );
            } else {
                row(ui, "contact", "Add contact");
            }
            row(
                ui,
                "block",
                if member.blocked { "Unblock" } else { "Block" },
            );
        }
        if !member.client_id.is_empty() {
            if member.voice_channel_id > 0 {
                row(ui, "kick_ch", "Kick from channel");
            }
            if srv.may_kick() {
                row(ui, "kick_srv", "Kick from server");
            }
            if srv.may_ban() {
                row(ui, "ban", "Ban");
            }
            if srv.voice_channel_id > 0 {
                row(ui, "move_here", "Move to my channel");
            }
            row(
                ui,
                "srv_mute",
                if member.server_muted {
                    "Server unmute"
                } else {
                    "Server mute"
                },
            );
            row(
                ui,
                "srv_deafen",
                if member.server_deafened {
                    "Server undeafen"
                } else {
                    "Server deafen"
                },
            );
        }
        ui.separator();
    }
    row(ui, "info", "Member info");
    if !member.unique_id.is_empty() {
        row(
            ui,
            "copy_uid",
            if member.is_self {
                "Copy user ID"
            } else {
                "Copy unique ID"
            },
        );
    }
    if let Some(act) = chosen {
        match act {
            "call" => deferred_actions.push(UiAction::StartPrivateCall {
                peer_uid: member.unique_id.clone(),
                video: false,
            }),
            "info" => {
                ui.close();
                return true;
            }
            "client_info" => deferred_actions.push(UiAction::OpenClientInfo {
                client_id: member.client_id.clone(),
                unique_id: member.unique_id.clone(),
                nickname: sanitize_display_text(&member.nickname),
            }),
            "dm" => deferred_actions.push(UiAction::OpenMemberDm(member.unique_id.clone())),
            "contact" => deferred_actions.push(UiAction::AddContact(member.unique_id.clone())),
            "roles" => deferred_actions.push(UiAction::Roles(
                crate::model::RolesAction::ShowMember(member.unique_id.clone()),
            )),
            "block" => deferred_actions.push(UiAction::SetUserBlocked {
                unique_id: member.unique_id.clone(),
                blocked: !member.blocked,
            }),
            "poke" => deferred_actions.push(UiAction::OpenPoke {
                client_id: member.client_id.clone(),
                nickname: sanitize_display_text(&member.nickname),
            }),
            "move_here" => deferred_actions.push(UiAction::MoveMemberToMyChannel {
                client_id: member.client_id.clone(),
            }),
            "srv_mute" => deferred_actions.push(UiAction::ToggleServerMuteMember {
                client_id: member.client_id.clone(),
                muted: !member.server_muted,
            }),
            "srv_deafen" => deferred_actions.push(UiAction::ToggleServerDeafenMember {
                client_id: member.client_id.clone(),
                deafened: !member.server_deafened,
            }),
            "kick_ch" => deferred_actions.push(UiAction::KickMemberFromChannel {
                client_id: member.client_id.clone(),
            }),
            "kick_srv" => deferred_actions.push(UiAction::KickMemberFromServer {
                client_id: member.client_id.clone(),
                nickname: sanitize_display_text(&member.nickname),
            }),
            "ban" => deferred_actions.push(UiAction::BanMember {
                client_id: member.client_id.clone(),
                nickname: sanitize_display_text(&member.nickname),
            }),
            "copy_uid" => deferred_actions.push(UiAction::CopyText(member.unique_id.clone())),
            _ => {}
        }
        ui.close();
    }
    false
}

fn member_audio(
    ui: &mut Ui,
    theme: &Theme,
    settings: &noxa_client::Settings,
    uid: &str,
    actions: &mut Vec<UiAction>,
) {
    use crate::voice_model::VoiceAction;
    let c = &theme.colors;
    egui::Frame::NONE
        .fill(c.bg_raised)
        .stroke(c.border_stroke())
        .corner_radius(6)
        .inner_margin(8)
        .show(ui, |ui| {
            ui.spacing_mut().item_spacing = vec2(4.0, 3.0);
            ui.spacing_mut().button_padding.x = 3.0;
            ui.label(
                egui::RichText::new("Personal audio")
                    .size(12.5)
                    .color(c.text_dim),
            );
            for share in [false, true] {
                let (name, volumes, mutes) = if share {
                    ui.separator();
                    (
                        "Share",
                        &settings.user_share_volumes,
                        &settings.muted_share_users,
                    )
                } else {
                    ("Voice", &settings.user_volumes, &settings.muted_users)
                };
                let muted = mutes.iter().any(|id| id == uid);
                let id = ui.make_persistent_id((uid, name));
                let mut percent = ui
                    .data(|d| d.get_temp::<i32>(id))
                    .or_else(|| volumes.get(uid).copied())
                    .unwrap_or(100);
                let number = ui
                    .horizontal(|ui| {
                        ui.add_sized(
                            [ui.available_width() - 140.0, 20.0],
                            egui::Label::new(egui::RichText::new(name).size(13.0))
                                .halign(egui::Align::Min),
                        );
                        let number = ui
                            .add(
                                egui::DragValue::new(&mut percent)
                                    .range(0..=200)
                                    .suffix("%"),
                            )
                            .accessible_name(format!("{name} volume percentage"));
                        let db = if percent == 0 {
                            "−∞ dB".to_owned()
                        } else {
                            format!("{:+.1} dB", 20.0 * (percent as f32 / 100.0).log10())
                        };
                        ui.label(egui::RichText::new(db).size(12.0).color(if percent > 100 {
                            c.accent
                        } else {
                            c.text_dim
                        }));
                        number
                    })
                    .inner;
                ui.horizontal(|ui| {
                    let icon = if muted {
                        Icon::SpeakerOff
                    } else {
                        Icon::Speaker
                    };
                    let tip = format!(
                        "{} {}",
                        if muted { "Unmute" } else { "Mute" },
                        name.to_lowercase()
                    );
                    if icon_button_sized(ui, theme, icon, &tip, vec2(24.0, 24.0), false, muted)
                        .clicked()
                    {
                        let unique_id = uid.to_owned();
                        actions.push(UiAction::Voice(if share {
                            VoiceAction::SetShareMuted {
                                unique_id,
                                muted: !muted,
                            }
                        } else {
                            VoiceAction::SetUserMuted {
                                unique_id,
                                muted: !muted,
                            }
                        }));
                    }
                    ui.spacing_mut().slider_width = ui.available_width() - 28.0;
                    let slider = ui.add(
                        egui::Slider::new(&mut percent, 0..=200)
                            .show_value(false)
                            .handle_shape(egui::style::HandleShape::Rect { aspect_ratio: 0.3 }),
                    );
                    slider.widget_info(|| {
                        WidgetInfo::slider(true, f64::from(percent), format!("{name} volume"))
                    });
                    if ui.is_rect_visible(slider.rect) {
                        let r = slider.rect;
                        let painter = ui.painter();
                        painter.rect_filled(r, 0, c.bg_raised);
                        let step = r.width() / 20.0;
                        for n in 0..20 {
                            let rect = Rect::from_min_size(
                                pos2(r.left() + n as f32 * step, r.center().y - 4.0),
                                vec2(step - 1.0, 8.0),
                            );
                            painter.rect_filled(
                                rect,
                                2,
                                if n * 10 < percent && !muted {
                                    c.accent
                                } else {
                                    c.border
                                },
                            );
                        }
                        let x = egui::lerp(
                            r.x_range().shrink(r.height() * 0.12),
                            percent as f32 / 200.0,
                        );
                        painter.rect_filled(
                            Rect::from_center_size(pos2(x, r.center().y), vec2(5.0, 16.0)),
                            2,
                            if slider.has_focus() { c.accent } else { c.text },
                        );
                    }
                    let reset = icon_button_sized(
                        ui,
                        theme,
                        Icon::Refresh,
                        &format!("Reset {} volume", name.to_lowercase()),
                        vec2(24.0, 24.0),
                        false,
                        false,
                    )
                    .clicked();
                    if reset {
                        percent = 100;
                    }
                    if slider.dragged() || number.dragged() {
                        ui.data_mut(|d| d.insert_temp(id, percent));
                    } else if reset
                        || slider.changed()
                        || slider.drag_stopped()
                        || number.changed()
                        || number.drag_stopped()
                    {
                        ui.data_mut(|d| d.remove_temp::<i32>(id));
                        let unique_id = uid.to_owned();
                        actions.push(UiAction::Voice(if share {
                            VoiceAction::SetShareVolume { unique_id, percent }
                        } else {
                            VoiceAction::SetUserVolume { unique_id, percent }
                        }));
                    }
                });
                let (r, _) =
                    ui.allocate_exact_size(vec2(ui.available_width(), 12.0), Sense::hover());
                for (x, label) in [
                    (r.left() + 31.0, "0%"),
                    (r.center().x, "100%"),
                    (r.right() - 31.0, "200%"),
                ] {
                    ui.painter().text(
                        pos2(x, r.center().y),
                        Align2::CENTER_CENTER,
                        label,
                        egui::FontId::proportional(10.0),
                        c.text_dim,
                    );
                }
            }
        });
}

fn show_row_context_menu(
    resp: &egui::Response,
    open_by_kbd: bool,
    member_theme: Option<&Theme>,
    add_contents: impl FnOnce(&mut Ui),
) {
    // Keep pointer-opened menus anchored to their opening pointer position even if the
    // pointer later leaves the viewport, and keep keyboard-opened (`Shift+F10`) menus
    // anchored to the focused row for their entire lifetime (`egui::Popup::position_of_id`).
    let popup_id = egui::Popup::default_response_id(resp);
    let open_by_ptr = resp.secondary_clicked() && resp.ctx.pointer_hover_pos().is_some();
    let keep_ptr_anchor =
        !open_by_kbd && (open_by_ptr || egui::Popup::position_of_id(&resp.ctx, popup_id).is_some());
    let mut popup =
        egui::Popup::menu(resp).open_memory(if resp.secondary_clicked() || open_by_kbd {
            Some(egui::SetOpenCommand::Bool(true))
        } else if resp.clicked() {
            Some(egui::SetOpenCommand::Bool(false))
        } else {
            None
        });
    if keep_ptr_anchor {
        popup = popup.at_pointer_fixed();
    }
    if let Some(theme) = member_theme {
        popup = popup
            .close_behavior(PopupCloseBehavior::CloseOnClickOutside)
            .frame(
                egui::Frame::popup(&resp.ctx.global_style())
                    .fill(theme.colors.bg_panel)
                    .stroke(theme.colors.border_stroke())
                    .inner_margin(5)
                    .corner_radius(8),
            );
    }
    popup.show(add_contents);
}

fn member_hover_status(member: &MemberEntry) -> &'static str {
    if member.server_deafened {
        "Server deafened"
    } else if member.deafened {
        "Deafened"
    } else if member.server_muted {
        "Server muted"
    } else if member.muted {
        "Microphone muted"
    } else if member.streaming {
        "Streaming live"
    } else if member.priority_speaker {
        "Priority speaker"
    } else if member.speaking {
        "Speaking"
    } else if member.voice_channel_id > 0 {
        "In voice"
    } else {
        match member.presence {
            PresenceStatus::Online => "Online (Lobby)",
            PresenceStatus::Away => "Away",
            PresenceStatus::Busy => "Busy",
            PresenceStatus::Offline => "Offline",
        }
    }
}

/// Render the left sidebar panel for the active server tab.
pub fn render(
    ui: &mut Ui,
    theme: &Theme,
    state: &mut UiState,
    actions: &mut Vec<UiAction>,
    anim: &AnimationClock,
) {
    let c = &theme.colors;
    let activation_mode = state.settings_draft.settings.activation_mode.clone();
    let voice_problem = state
        .voice
        .error
        .clone()
        .or_else(|| state.voice.microphone.problem());
    let muted_prefix = state
        .active_server()
        .map(|s| format!("{}#", s.addr))
        .unwrap_or_default();
    let muted_channels: BTreeSet<i64> = state
        .settings_draft
        .settings
        .channel_notify
        .iter()
        .filter(|(_, over)| over.muted)
        .filter_map(|(key, _)| key.strip_prefix(&muted_prefix)?.parse().ok())
        .collect();
    let settings = &state.settings_draft.settings;
    let Some(srv) = state.servers.get_mut(state.active_server_idx) else {
        return;
    };

    let shown_name = |id: i64, name: &str| {
        if muted_channels.contains(&id) {
            format!("{name} 🔕")
        } else {
            name.to_owned()
        }
    };
    let muted_note = |id: i64| {
        if muted_channels.contains(&id) {
            ", notifications off"
        } else {
            ""
        }
    };

    named_region(
        ui,
        "sidebar",
        Role::Navigation,
        "Channels and Direct Messages",
        |ui| {
            // Bottom Midnight voice-status dock laid out FIRST via Panel::bottom so it
            // ALWAYS receives its full natural height and never clips off-screen.
            let incoming_ring = srv.active_call.as_ref().is_some_and(|c| c.incoming_ringing);
            let in_voice = srv.active_call.is_some();
            let show_ptt =
                activation_mode.eq_ignore_ascii_case("ptt") || activation_mode.is_empty();
            let default_dock_h = if incoming_ring {
                326.0
            } else if in_voice {
                if show_ptt { 246.0 } else { 208.0 }
            } else if show_ptt {
                180.0
            } else {
                148.0
            } + if voice_problem.is_some() { 84.0 } else { 0.0 };
            egui::Panel::bottom(Id::unique((
                "noxa-sidebar-voice-dock",
                incoming_ring,
                in_voice,
                show_ptt,
                voice_problem.is_some(),
            )))
            .default_size(default_dock_h)
            .frame(egui::Frame::NONE)
            .show(ui, |ui| {
                render_voice_dock(
                    ui,
                    theme,
                    srv,
                    &activation_mode,
                    voice_problem.as_deref(),
                    actions,
                    anim,
                );
            });

            let conn_overlay = srv.connection_overlay.clone();
            let top_before_channels = ui.cursor().top();
            ui.add_enabled_ui(conn_overlay.is_none(), |ui| {
                // 1. Server header (`midnight.css:25,346-353`: min-height 76, padding 14, gap 10,
                //    32x32 icon with original logo fallback, 15.4px/600 name, 12px unique online summary,
                //    chevron menu, 1px painted bottom line).
                let header_frame = egui::Frame::NONE
                    .inner_margin(egui::Margin::symmetric(14, 16))
                    .show(ui, |ui| {
                        ui.allocate_ui(vec2(ui.available_width(), 44.0), |ui| {
                            ui.horizontal_centered(|ui| {
                                ui.spacing_mut().item_spacing.x = 10.0;
                                let safe_srv_label = sanitize_display_text(&srv.label);

                                let (badge_rect, _) =
                                    ui.allocate_exact_size(vec2(32.0, 32.0), Sense::hover());
                                ui.painter().rect(
                                    badge_rect,
                                    CornerRadius::same(6),
                                    c.bg_panel,
                                    c.border_stroke(),
                                    StrokeKind::Inside,
                                );
                                paint_noxa_logo_image(ui, badge_rect.shrink(3.0), c.accent);

                                // Unique accounts online (`member-presence.js:2-5`)
                                let unique_online = {
                                    let mut seen = HashSet::new();
                                    for m in &srv.members {
                                        if !m.unique_id.is_empty() {
                                            seen.insert(m.unique_id.as_str());
                                        } else {
                                            seen.insert(m.nickname.as_str());
                                        }
                                    }
                                    seen.len()
                                };
                                let summary = if !srv.server_summary.is_empty() {
                                    sanitize_display_text(&srv.server_summary)
                                } else if srv.connected {
                                    format!("{unique_online} online")
                                } else {
                                    "Offline".to_owned()
                                };

                                let text_w = (ui.available_width() - 34.0).max(60.0);
                                ui.allocate_ui(vec2(text_w, 36.0), |ui| {
                                    ui.vertical(|ui| {
                                        ui.spacing_mut().item_spacing.y = 2.0;
                                        let name_resp = ui.add(
                                            egui::Label::new(
                                                egui::RichText::new(&safe_srv_label)
                                                    .font(theme.typography.semibold_font(15.4))
                                                    .color(c.text),
                                            )
                                            .truncate()
                                            .sense(Sense::click()),
                                        );
                                        if name_resp
                                            .on_hover_cursor(CursorIcon::PointingHand)
                                            .clicked()
                                        {
                                            actions.push(UiAction::OpenServerInfo);
                                        }
                                        ui.add(
                                            egui::Label::new(
                                                egui::RichText::new(summary)
                                                    .size(12.0)
                                                    .color(c.text_dim),
                                            )
                                            .truncate(),
                                        );
                                    });
                                });

                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        let menu_resp = icon_button_sized(
                                            ui,
                                            theme,
                                            Icon::ChevronDown,
                                            "Server menu",
                                            vec2(24.0, 24.0),
                                            false,
                                            false,
                                        );
                                        egui::Popup::menu(&menu_resp)
                                            .close_behavior(PopupCloseBehavior::CloseOnClick)
                                            .gap(4.0)
                                            .width(204.0)
                                            .frame(
                                                egui::Frame::NONE
                                                    .fill(c.bg_panel)
                                                    .stroke(c.border_stroke())
                                                    .corner_radius(CornerRadius::same(5))
                                                    .inner_margin(egui::Margin::same(5)),
                                            )
                                            .show(|ui| {
                                                ui.set_min_width(192.0);
                                                if let Some(id) = context_menu_items(
                                                    ui,
                                                    theme,
                                                    &[
                                                        ContextMenuItem {
                                                            id: "server_info".to_owned(),
                                                            label: "Server information…".to_owned(),
                                                            danger: false,
                                                            enabled: true,
                                                        },
                                                        ContextMenuItem {
                                                            id: "copy_addr".to_owned(),
                                                            label: "Copy server address".to_owned(),
                                                            danger: false,
                                                            enabled: true,
                                                        },
                                                        ContextMenuItem {
                                                            id: "create_ch".to_owned(),
                                                            label: "Create channel…".to_owned(),
                                                            danger: false,
                                                            enabled: true,
                                                        },
                                                        ContextMenuItem {
                                                            id: "disconnect".to_owned(),
                                                            label: "Disconnect".to_owned(),
                                                            danger: true,
                                                            enabled: true,
                                                        },
                                                    ],
                                                ) {
                                                    match id.as_str() {
                                                        "server_info" => {
                                                            actions.push(UiAction::OpenServerInfo)
                                                        }
                                                        "copy_addr" => actions.push(
                                                            UiAction::CopyText(srv.addr.clone()),
                                                        ),
                                                        "create_ch" => actions
                                                            .push(UiAction::CreateChannelPrompt),
                                                        "disconnect" => actions
                                                            .push(UiAction::DisconnectCurrentTab),
                                                        _ => {}
                                                    }
                                                }
                                            });
                                    },
                                );
                            });
                        });
                    });
                let hdr_rect = header_frame.response.rect;
                ui.painter().hline(
                    hdr_rect.left()..=hdr_rect.right(),
                    hdr_rect.bottom() - 0.5,
                    c.border_stroke(),
                );

                let tree_height = ui.available_height().max(80.0);

                ScrollArea::vertical()
                    .id_salt("sidebar-scroll")
                    .max_height(tree_height)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        egui::Frame::NONE
                            .inner_margin(egui::Margin::symmetric(8, 6))
                            .show(ui, |ui| {
                                // 2. Direct section (`midnight.css:339-345`: "Direct", 11px/600, `#8a9dad`)
                                render_section_header(ui, theme, "Direct", |_| {});

                                let dm_unread: u32 = srv
                                    .dm_conversations
                                    .iter()
                                    .fold(0u32, |acc, d| acc.saturating_add(d.unread_count));
                                let dm_active = srv.center_mode == CenterViewMode::DirectMessages;
                                if render_messages_nav_row(ui, theme, dm_active, dm_unread)
                                    .clicked()
                                {
                                    if dm_active {
                                        srv.center_mode = CenterViewMode::ChannelChat;
                                        if srv.composer_scope == crate::model::ComposerScope::Direct
                                        {
                                            srv.composer_scope =
                                                crate::model::ComposerScope::Channel;
                                        }
                                        if srv.active_channel_id > 0 {
                                            actions.push(UiAction::SelectChannel(
                                                srv.active_channel_id,
                                            ));
                                        }
                                    } else {
                                        srv.center_mode = CenterViewMode::DirectMessages;
                                        actions.push(UiAction::OpenDirectMessages);
                                    }
                                }

                                ui.add_space(10.0);

                                // 3. Voice section (`midnight.css:336-345`: "Voice", search toggle + create `+`)
                                let mut toggle_filter_open = false;
                                render_section_header(ui, theme, "Voice", |ui| {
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
                                    if icon_button_sized(
                                        ui,
                                        theme,
                                        Icon::Search,
                                        "Filter channels or people",
                                        vec2(22.0, 22.0),
                                        srv.tree_tools_open || !srv.channel_filter.is_empty(),
                                        false,
                                    )
                                    .clicked()
                                    {
                                        toggle_filter_open = true;
                                    }
                                });
                                if toggle_filter_open {
                                    srv.tree_tools_open = !srv.tree_tools_open;
                                    if !srv.tree_tools_open {
                                        srv.channel_filter.clear();
                                    }
                                }

                                // Collapsible filter + collapse/expand tools right beneath Voice header
                                if srv.tree_tools_open || !srv.channel_filter.is_empty() {
                                    ui.add_space(4.0);
                                    ui.horizontal(|ui| {
                                        let tools_w =
                                            2.0 * 22.0 + 2.0 * ui.spacing().item_spacing.x;
                                        let search_w = (ui.available_width() - tools_w).max(80.0);
                                        let resp = ui
                                            .allocate_ui(vec2(search_w, 30.0), |ui| {
                                                search_input(
                                                    ui,
                                                    theme,
                                                    "channel-filter",
                                                    &mut srv.channel_filter,
                                                    "Find channels, groups or people…",
                                                    "Filter channels or people",
                                                )
                                            })
                                            .inner;
                                        if toggle_filter_open && srv.tree_tools_open {
                                            resp.request_focus();
                                        }
                                        if resp.has_focus()
                                            && ui.input_mut(|i| {
                                                i.consume_key(egui::Modifiers::NONE, Key::Escape)
                                            })
                                        {
                                            if !srv.channel_filter.is_empty() {
                                                srv.channel_filter.clear();
                                            } else {
                                                srv.tree_tools_open = false;
                                            }
                                        }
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
                                    ui.add_space(4.0);
                                }

                                let filter = srv.channel_filter.trim().to_lowercase();

                                // Locate the Home channel (`system_kind == "home"`) so lobby members
                                // (`voice_channel_id == 0`) appear under Home (`INTERFACE-GAPS.md` #159).
                                let home_channel_id = srv
                                    .channels
                                    .iter()
                                    .find(|ch| {
                                        ch.kind == ChannelKind::Voice && ch.system_kind == "home"
                                    })
                                    .map(|ch| ch.id);

                                let mut voice_members: HashMap<i64, Vec<&MemberEntry>> =
                                    HashMap::new();
                                for m in &srv.members {
                                    if m.voice_channel_id > 0 {
                                        voice_members
                                            .entry(m.voice_channel_id)
                                            .or_default()
                                            .push(m);
                                    } else if m.presence != PresenceStatus::Offline
                                        && let Some(home_id) = home_channel_id
                                    {
                                        voice_members.entry(home_id).or_default().push(m);
                                    }
                                }
                                for list in voice_members.values_mut() {
                                    list.sort_by(|a, b| {
                                        a.nickname
                                            .to_lowercase()
                                            .cmp(&b.nickname.to_lowercase())
                                            .then_with(|| a.unique_id.cmp(&b.unique_id))
                                    });
                                }

                                // Track parent->child voice channel links so leaf channels hide chevrons
                                // and collapsed parents roll up descendant unread/mention counts (`#247`).
                                let mut has_voice_children: HashSet<i64> = HashSet::new();
                                let mut parent_by_id: HashMap<i64, i64> = HashMap::new();
                                for ch in &srv.channels {
                                    parent_by_id.insert(ch.id, ch.parent_id);
                                    if ch.kind == ChannelKind::Voice && ch.parent_id > 0 {
                                        has_voice_children.insert(ch.parent_id);
                                    }
                                }
                                let mut descendant_unread: HashMap<i64, (u32, u32)> =
                                    HashMap::new();
                                for ch in &srv.channels {
                                    if ch.kind != ChannelKind::Voice
                                        || (ch.unread_count == 0 && ch.mention_count == 0)
                                    {
                                        continue;
                                    }
                                    let mut visited = HashSet::from([ch.id]);
                                    let mut cur = ch.parent_id;
                                    let mut guard = 0;
                                    while cur > 0 && visited.insert(cur) && guard < 64 {
                                        let entry = descendant_unread.entry(cur).or_insert((0, 0));
                                        entry.0 = entry.0.saturating_add(ch.unread_count);
                                        entry.1 = entry.1.saturating_add(ch.mention_count);
                                        cur = parent_by_id.get(&cur).copied().unwrap_or(0);
                                        guard += 1;
                                    }
                                }

                                // Preserve ancestor channels when filtering (`channel-tree.js:98-113`)
                                let mut visible_voice_ids: HashSet<i64> = HashSet::new();
                                if !filter.is_empty() {
                                    for ch in &srv.channels {
                                        if ch.kind != ChannelKind::Voice {
                                            continue;
                                        }
                                        let members_here = voice_members
                                            .get(&ch.id)
                                            .map(Vec::as_slice)
                                            .unwrap_or(&[]);
                                        if ch.name.to_lowercase().contains(&filter)
                                            || members_here.iter().any(|m| {
                                                m.nickname.to_lowercase().contains(&filter)
                                            })
                                        {
                                            let mut cur = ch.id;
                                            let mut guard = 0;
                                            while cur > 0 && guard < 64 {
                                                if !visible_voice_ids.insert(cur) {
                                                    break;
                                                }
                                                cur = parent_by_id.get(&cur).copied().unwrap_or(0);
                                                guard += 1;
                                            }
                                        }
                                    }
                                }

                                let mut toggle_collapse = None;
                                let mut join_voice = None;
                                let mut select_channel = None;
                                let mut inspect_member = None;
                                let inspected =
                                    srv.selected_member().map(|m| (&m.unique_id, &m.client_id));
                                let mut deferred_actions: Vec<UiAction> = Vec::new();
                                let mut tree_rows: Vec<TreeRowNav> = Vec::new();
                                let mut hide_below: Option<u8> = None;
                                let mut rendered_voice_count = 0usize;

                                for ch in &srv.channels {
                                    if ch.kind != ChannelKind::Voice {
                                        continue;
                                    }
                                    if filter.is_empty() {
                                        if hide_below.is_some_and(|d| ch.depth > d) {
                                            continue;
                                        }
                                        hide_below = ch.collapsed.then_some(ch.depth);
                                    } else if !visible_voice_ids.contains(&ch.id) {
                                        continue;
                                    }
                                    rendered_voice_count += 1;

                                    let members_here =
                                        voice_members.get(&ch.id).map(Vec::as_slice).unwrap_or(&[]);
                                    let expandable = !members_here.is_empty()
                                        || has_voice_children.contains(&ch.id);

                                    let depth = ch.depth.min(8);
                                    let safe_ch_name = sanitize_display_text(&ch.name);
                                    let is_mine =
                                        ch.is_current_voice || srv.voice_channel_id == ch.id;
                                    let indent = f32::from(depth) * 12.0;

                                    // Channel row (`midnight.css:28-33`, `workspace.css:73-77`):
                                    // indent OUTSIDE the row fill, min-height 30, 14px/500 name,
                                    // leaf chevron hidden (12px alignment slot kept), no "0" count.
                                    let avail_w = ui.available_width();
                                    let row_id = voice_ch_row_id(&srv.tab_id, ch.id);
                                    let (outer_rect, _) =
                                        ui.allocate_exact_size(vec2(avail_w, 30.0), Sense::hover());
                                    let row_resp = ui.interact(outer_rect, row_id, Sense::click());
                                    let row_rect = Rect::from_min_max(
                                        pos2(outer_rect.left() + indent, outer_rect.top()),
                                        outer_rect.max,
                                    );
                                    tree_rows.push(TreeRowNav {
                                        id: row_id,
                                        kind: TreeRowKind::VoiceChannel {
                                            id: ch.id,
                                            parent_id: ch.parent_id,
                                            collapsed: ch.collapsed,
                                            expandable,
                                            is_mine,
                                        },
                                        rect: row_rect,
                                    });
                                    let chev_rect = Rect::from_center_size(
                                        pos2(row_rect.left() + 12.0, row_rect.center().y),
                                        vec2(14.0, 14.0),
                                    );
                                    let chev_resp = if expandable {
                                        let r = ui
                                            .interact(
                                                chev_rect.expand(3.0),
                                                row_resp.id.with(("chev", ch.id)),
                                                Sense::click(),
                                            )
                                            .on_hover_cursor(CursorIcon::PointingHand)
                                            .on_hover_text(if ch.collapsed {
                                                "Expand channel"
                                            } else {
                                                "Collapse channel"
                                            });
                                        r.widget_info(|| {
                                            WidgetInfo::labeled(
                                                Role::Button,
                                                true,
                                                if ch.collapsed {
                                                    "Expand channel"
                                                } else {
                                                    "Collapse channel"
                                                },
                                            )
                                        });
                                        Some(r)
                                    } else {
                                        None
                                    };

                                    row_resp.widget_info(|| {
                                        WidgetInfo::labeled(
                                            Role::TreeItem,
                                            true,
                                            format!(
                                                "Voice channel {safe_ch_name}, {} members{}",
                                                members_here.len(),
                                                muted_note(ch.id)
                                            ),
                                        )
                                    });

                                    let hovered = row_resp.hovered()
                                        || chev_resp.as_ref().is_some_and(|r| r.hovered());

                                    if ui.is_rect_visible(row_rect) {
                                        let fill = if is_mine {
                                            c.accent_dim
                                        } else if hovered {
                                            c.bg_hover
                                        } else {
                                            Color32::TRANSPARENT
                                        };
                                        ui.painter().rect_filled(
                                            row_rect,
                                            CornerRadius::same(4),
                                            fill,
                                        );
                                        if row_resp.has_focus() {
                                            ui.painter().rect_stroke(
                                                row_rect.shrink(1.0),
                                                CornerRadius::same(4),
                                                Stroke::new(2.0, c.border_accent),
                                                StrokeKind::Inside,
                                            );
                                        }
                                        if is_mine {
                                            let bar_r = Rect::from_min_max(
                                                row_rect.min,
                                                pos2(row_rect.left() + 3.0, row_rect.bottom()),
                                            );
                                            ui.painter().rect_filled(
                                                bar_r,
                                                CornerRadius::same(2),
                                                c.accent,
                                            );
                                        }

                                        // Expand chevron ONLY when channel has members or child voice channels
                                        if expandable {
                                            let chev_icon = if ch.collapsed {
                                                Icon::ChevronRight
                                            } else {
                                                Icon::ChevronDown
                                            };
                                            paint_icon(
                                                ui,
                                                chev_icon,
                                                Rect::from_center_size(
                                                    chev_rect.center(),
                                                    Vec2::splat(10.0),
                                                ),
                                                if is_mine { c.accent } else { c.text_faint },
                                            );
                                        }

                                        // Channel icon (speaker / home / echo) + optional lock/key overlay badge
                                        let icon_center =
                                            pos2(row_rect.left() + 28.0, row_rect.center().y);
                                        let base_icon = match ch.system_kind.as_str() {
                                            "home" => Icon::Home,
                                            "echo" => Icon::Echo,
                                            _ => Icon::Speaker,
                                        };
                                        let icon_col = if is_mine {
                                            c.accent
                                        } else if ch.access_denied {
                                            c.text_faint.gamma_multiply(0.65)
                                        } else {
                                            c.text_faint
                                        };
                                        paint_icon(
                                            ui,
                                            base_icon,
                                            Rect::from_center_size(icon_center, Vec2::splat(14.0)),
                                            icon_col,
                                        );
                                        if ch.locked || ch.password_protected {
                                            let badge_c = icon_center + vec2(5.5, 4.5);
                                            paint_icon(
                                                ui,
                                                if ch.locked { Icon::Lock } else { Icon::Key },
                                                Rect::from_center_size(badge_c, Vec2::splat(8.5)),
                                                if ch.password_protected {
                                                    c.warn
                                                } else {
                                                    c.text_faint
                                                },
                                            );
                                        }

                                        // Right-aligned trailing indicators: voice occupancy (excluding
                                        // lobby users displayed under Home), unread pill, recording dot.
                                        let voice_occupancy = members_here
                                            .iter()
                                            .filter(|m| m.voice_channel_id == ch.id)
                                            .count();
                                        let mut right_x = row_rect.right() - 8.0;
                                        if voice_occupancy > 0 || ch.user_limit > 0 {
                                            let full = ch.user_limit > 0
                                                && voice_occupancy >= ch.user_limit as usize;
                                            let occ = if ch.user_limit > 0 {
                                                format!("{voice_occupancy}/{}", ch.user_limit)
                                            } else {
                                                voice_occupancy.to_string()
                                            };
                                            let occ_col = if full { c.warn } else { c.text_dim };
                                            let g_occ = ui.painter().layout_no_wrap(
                                                occ,
                                                theme.typography.body_font(11.9),
                                                occ_col,
                                            );
                                            let ow = g_occ.size().x;
                                            ui.painter().galley(
                                                pos2(
                                                    right_x - ow,
                                                    row_rect.center().y - g_occ.size().y * 0.5,
                                                ),
                                                g_occ,
                                                occ_col,
                                            );
                                            right_x -= ow + 6.0;
                                        }

                                        let (display_unread, display_mentions) =
                                            if ch.collapsed && filter.is_empty() {
                                                let (du, dm) = descendant_unread
                                                    .get(&ch.id)
                                                    .copied()
                                                    .unwrap_or((0, 0));
                                                (
                                                    ch.unread_count.saturating_add(du),
                                                    ch.mention_count.saturating_add(dm),
                                                )
                                            } else {
                                                (ch.unread_count, ch.mention_count)
                                            };

                                        if display_mentions > 0 || display_unread > 0 {
                                            let count = if display_mentions > 0 {
                                                display_mentions
                                            } else {
                                                display_unread
                                            };
                                            let text = if count > 99 {
                                                "99+".to_owned()
                                            } else {
                                                count.to_string()
                                            };
                                            let is_m = display_mentions > 0;
                                            let fg = if is_m { c.accent } else { c.text_dim };
                                            let g_u = ui.painter().layout_no_wrap(
                                                text,
                                                theme.typography.mono_bold_font(10.0),
                                                fg,
                                            );
                                            let pw = (g_u.size().x + 10.0).max(17.0);
                                            let pr = Rect::from_center_size(
                                                pos2(right_x - pw * 0.5, row_rect.center().y),
                                                vec2(pw, 17.0),
                                            );
                                            ui.painter().rect(
                                                pr,
                                                CornerRadius::same(8),
                                                if is_m { c.accent_dim } else { c.bg_hover },
                                                if is_m {
                                                    Stroke::new(1.0, c.accent)
                                                } else {
                                                    Stroke::NONE
                                                },
                                                StrokeKind::Inside,
                                            );
                                            ui.painter().galley(
                                                pos2(
                                                    pr.center().x - g_u.size().x * 0.5,
                                                    pr.center().y - g_u.size().y * 0.5,
                                                ),
                                                g_u,
                                                fg,
                                            );
                                            right_x -= pw + 6.0;
                                        }

                                        if ch.recording {
                                            ui.painter().circle_filled(
                                                pos2(right_x - 4.0, row_rect.center().y),
                                                4.0,
                                                c.recording,
                                            );
                                            right_x -= 12.0;
                                        }

                                        // Channel name (14px medium `#b5c4d1`, `#edf4f8` when mine or hovered)
                                        let name_x = row_rect.left() + 42.0;
                                        let name_col = if is_mine || hovered {
                                            c.text
                                        } else if ch.access_denied {
                                            c.text_faint
                                        } else {
                                            c.text_dim
                                        };
                                        let name_clip = Rect::from_min_max(
                                            pos2(name_x, row_rect.top()),
                                            pos2(right_x.max(name_x + 12.0), row_rect.bottom()),
                                        );
                                        let mut job = egui::text::LayoutJob::single_section(
                                            shown_name(ch.id, &safe_ch_name),
                                            egui::TextFormat::simple(
                                                theme.typography.medium_font(14.0),
                                                name_col,
                                            ),
                                        );
                                        job.wrap.max_width = name_clip.width();
                                        job.wrap.max_rows = 1;
                                        job.wrap.break_anywhere = true;
                                        let g_name = ui.painter().layout_job(job);
                                        ui.painter().with_clip_rect(name_clip).galley(
                                            pos2(
                                                name_x,
                                                row_rect.center().y - g_name.size().y * 0.5,
                                            ),
                                            g_name,
                                            name_col,
                                        );
                                    }

                                    let chev_clicked = chev_resp.is_some_and(|r| r.clicked());
                                    if chev_clicked {
                                        toggle_collapse = Some(ch.id);
                                    } else {
                                        let r = row_resp.on_hover_cursor(CursorIcon::PointingHand);
                                        if r.double_clicked() {
                                            if is_mine {
                                                toggle_collapse = Some(ch.id);
                                            } else {
                                                join_voice = Some(ch.id);
                                            }
                                        } else if r.clicked() {
                                            select_channel = Some(ch.id);
                                        }
                                        // Right-click or Shift+F10 channel context menu (`INTERFACE-GAPS.md` #150)
                                        let open_ctx_kbd = r.has_focus()
                                            && ui.input_mut(|i| {
                                                i.consume_key(egui::Modifiers::SHIFT, Key::F10)
                                            });
                                        let ch_id = ch.id;
                                        let ch_name_menu = safe_ch_name.clone();
                                        show_row_context_menu(&r, open_ctx_kbd, None, |ui| {
                                            let mut items = vec![
                                                ContextMenuItem {
                                                    id: if is_mine {
                                                        "leave_voice".to_owned()
                                                    } else {
                                                        "join_voice".to_owned()
                                                    },
                                                    label: if is_mine {
                                                        "Leave voice channel".to_owned()
                                                    } else {
                                                        "Join voice channel".to_owned()
                                                    },
                                                    danger: false,
                                                    enabled: true,
                                                },
                                                ContextMenuItem {
                                                    id: "open_chat".to_owned(),
                                                    label: "Open channel chat".to_owned(),
                                                    danger: false,
                                                    enabled: true,
                                                },
                                                ContextMenuItem {
                                                    id: "invites".to_owned(),
                                                    label: "Channel invites…".to_owned(),
                                                    danger: false,
                                                    enabled: true,
                                                },
                                                ContextMenuItem {
                                                    id: "notify".to_owned(),
                                                    label: "Notifications".to_owned(),
                                                    danger: false,
                                                    enabled: true,
                                                },
                                                ContextMenuItem {
                                                    id: "copy_id".to_owned(),
                                                    label: "Copy channel ID".to_owned(),
                                                    danger: false,
                                                    enabled: true,
                                                },
                                                ContextMenuItem {
                                                    id: "copy_addr".to_owned(),
                                                    label: "Copy server address".to_owned(),
                                                    danger: false,
                                                    enabled: true,
                                                },
                                                ContextMenuItem {
                                                    id: "edit_ch".to_owned(),
                                                    label: "Edit channel…".to_owned(),
                                                    danger: false,
                                                    enabled: true,
                                                },
                                                ContextMenuItem {
                                                    id: "access_ch".to_owned(),
                                                    label: "Channel access…".to_owned(),
                                                    danger: false,
                                                    enabled: true,
                                                },
                                                ContextMenuItem {
                                                    id: "delete_ch".to_owned(),
                                                    label: "Delete channel…".to_owned(),
                                                    danger: true,
                                                    enabled: true,
                                                },
                                            ];
                                            if ch.system_kind == "home" {
                                                items.retain(|it| it.id != "notify");
                                            }
                                            if ch_id <= 0 || !ch.system_kind.is_empty() {
                                                items.retain(|it| {
                                                    !matches!(
                                                        it.id.as_str(),
                                                        "delete_ch" | "edit_ch" | "access_ch"
                                                    )
                                                });
                                            }
                                            if !ch.can_manage_access {
                                                items.retain(|it| it.id != "access_ch");
                                            }
                                            if let Some(act) = context_menu_items(ui, theme, &items)
                                            {
                                                match act.as_str() {
                                                    "join_voice" => join_voice = Some(ch_id),
                                                    "leave_voice" => deferred_actions
                                                        .push(UiAction::DisconnectVoice),
                                                    "open_chat" => select_channel = Some(ch_id),
                                                    "invites" => {
                                                        select_channel = Some(ch_id);
                                                        deferred_actions.push(
                                                            UiAction::OpenAdminPanel(
                                                                AdminTab::ChannelInvites,
                                                            ),
                                                        );
                                                    }
                                                    "notify" => deferred_actions
                                                        .push(UiAction::OpenChannelNotify(ch_id)),
                                                    "copy_id" => deferred_actions.push(
                                                        UiAction::CopyText(ch_id.to_string()),
                                                    ),
                                                    "copy_addr" => deferred_actions
                                                        .push(UiAction::CopyText(srv.addr.clone())),
                                                    "edit_ch" => deferred_actions
                                                        .push(UiAction::EditChannelPrompt(ch_id)),
                                                    "access_ch" => deferred_actions
                                                        .push(UiAction::OpenChannelAccess(ch_id)),
                                                    "delete_ch" => deferred_actions.push(
                                                        UiAction::DeleteChannelPrompt {
                                                            channel_id: ch_id,
                                                            channel_name: ch_name_menu.clone(),
                                                        },
                                                    ),
                                                    _ => {}
                                                }
                                                ui.close();
                                            }
                                        });
                                    }

                                    // Render connected voice members beneath channel with 1px `#20313e` guide line
                                    // (also show matching members inside collapsed channels while filtering).
                                    if (!ch.collapsed || !filter.is_empty())
                                        && !members_here.is_empty()
                                    {
                                        let guide_x = row_rect.left() + 18.0;
                                        let mem_block_top = ui.cursor().top() + 2.0;
                                        let mut mem_block_bottom = mem_block_top;
                                        for member in members_here {
                                            let safe_nick = sanitize_display_text(&member.nickname);
                                            let display_nick = if member.is_self {
                                                format!("{safe_nick} (you)")
                                            } else {
                                                safe_nick.clone()
                                            };
                                            let is_inspected = inspected
                                                == Some((&member.unique_id, &member.client_id));
                                            let m_avail = ui.available_width();
                                            let m_row_id = member_row_id(
                                                &srv.tab_id,
                                                ch.id,
                                                &member.unique_id,
                                                &member.client_id,
                                            );
                                            let (m_outer, _) = ui.allocate_exact_size(
                                                vec2(m_avail, 36.0),
                                                Sense::hover(),
                                            );
                                            let m_resp =
                                                ui.interact(m_outer, m_row_id, Sense::click());
                                            m_resp.widget_info(|| {
                                                WidgetInfo::selected(
                                                    Role::ListItem,
                                                    true,
                                                    is_inspected,
                                                    &display_nick,
                                                )
                                            });
                                            mem_block_bottom = m_outer.bottom() - 2.0;
                                            let m_rect = Rect::from_min_max(
                                                pos2(guide_x + 7.0, m_outer.top() + 1.0),
                                                pos2(m_outer.right(), m_outer.bottom() - 1.0),
                                            );
                                            tree_rows.push(TreeRowNav {
                                                id: m_row_id,
                                                kind: TreeRowKind::Member {
                                                    uid: member.unique_id.clone(),
                                                    client: member.client_id.clone(),
                                                    channel_id: ch.id,
                                                },
                                                rect: m_rect,
                                            });
                                            let m_hot = m_resp.hovered();
                                            if ui.is_rect_visible(m_rect) {
                                                if is_inspected || m_hot {
                                                    ui.painter().rect_filled(
                                                        m_rect,
                                                        CornerRadius::same(5),
                                                        c.bg_hover,
                                                    );
                                                }
                                                if m_resp.has_focus() {
                                                    ui.painter().rect_stroke(
                                                        m_rect.shrink(1.0),
                                                        CornerRadius::same(5),
                                                        Stroke::new(2.0, c.border_accent),
                                                        StrokeKind::Inside,
                                                    );
                                                }

                                                // 26px (`radius = 13.0`) circular avatar with Go bright palette
                                                // and plasma ring ONLY for unmuted speakers in your own voice channel
                                                let av_center =
                                                    pos2(m_rect.left() + 20.0, m_rect.center().y);
                                                let fill =
                                                    parse_hex_color(&member.avatar_color_hex)
                                                        .unwrap_or_else(|| {
                                                            avatar_color_for_key(&member.unique_id)
                                                        });
                                                let show_plasma = member.speaking
                                                    && !member.muted
                                                    && is_mine
                                                    && member.voice_channel_id == ch.id
                                                    && member.voice_channel_id > 0;
                                                paint_avatar(
                                                    ui,
                                                    theme,
                                                    av_center,
                                                    13.0,
                                                    fill,
                                                    &member.avatar_initials,
                                                    show_plasma.then_some(anim),
                                                );
                                                // 10px presence dot with 2px `#0c141c` cutout
                                                paint_status_dot(
                                                    ui,
                                                    theme,
                                                    av_center + vec2(10.0, 10.0),
                                                    3.5,
                                                    member.presence,
                                                    c.bg_panel,
                                                );

                                                // Trailing status icons: both mic & deafen shown, LIVE, key spinner
                                                let mut right_x = m_rect.right() - 6.0;
                                                if member.muted {
                                                    paint_icon(
                                                        ui,
                                                        Icon::MicOff,
                                                        Rect::from_center_size(
                                                            pos2(right_x - 8.0, m_rect.center().y),
                                                            Vec2::splat(15.0),
                                                        ),
                                                        c.text_faint,
                                                    );
                                                    right_x -= 20.0;
                                                }
                                                if member.deafened {
                                                    paint_icon(
                                                        ui,
                                                        Icon::HeadphonesOff,
                                                        Rect::from_center_size(
                                                            pos2(right_x - 8.0, m_rect.center().y),
                                                            Vec2::splat(15.0),
                                                        ),
                                                        c.danger,
                                                    );
                                                    right_x -= 20.0;
                                                }
                                                if member.priority_speaker {
                                                    paint_icon(
                                                        ui,
                                                        Icon::Speaker,
                                                        Rect::from_center_size(
                                                            pos2(right_x - 8.0, m_rect.center().y),
                                                            Vec2::splat(15.0),
                                                        ),
                                                        c.accent,
                                                    );
                                                    right_x -= 20.0;
                                                }
                                                if member.streaming {
                                                    let live_r = Rect::from_center_size(
                                                        pos2(right_x - 22.0, m_rect.center().y),
                                                        vec2(44.0, 18.0),
                                                    );
                                                    paint_live_badge_at(
                                                        ui,
                                                        theme,
                                                        live_r,
                                                        member.watching_stream,
                                                    );
                                                    right_x -= 48.0;
                                                }
                                                if member.key_pending {
                                                    let angle =
                                                        crate::animations::member_key_spin_angle(
                                                            anim.elapsed_secs(),
                                                            anim.reduce_motion(),
                                                        );
                                                    crate::views::overlays::paint_spinning_ring(
                                                        ui,
                                                        pos2(right_x - 8.0, m_rect.center().y),
                                                        5.0,
                                                        1.5,
                                                        c.accent,
                                                        angle,
                                                    );
                                                    right_x -= 18.0;
                                                }

                                                // Member name (14px)
                                                let name_col = if member.speaking || m_hot {
                                                    c.text
                                                } else if member.connecting {
                                                    let pulse =
                                                        0.55 + 0.35 * anim.connecting_wave_phase();
                                                    c.text_dim.gamma_multiply(pulse)
                                                } else {
                                                    parse_hex_color(&member.role_color_hex)
                                                        .map(|col| readable_role_color(col, theme))
                                                        .unwrap_or(c.text_dim)
                                                };
                                                let name_x = m_rect.left() + 40.0;
                                                let clip = Rect::from_min_max(
                                                    pos2(name_x, m_rect.top()),
                                                    pos2(
                                                        right_x.max(name_x + 12.0),
                                                        m_rect.bottom(),
                                                    ),
                                                );
                                                let mut job = egui::text::LayoutJob::single_section(
                                                    display_nick,
                                                    egui::TextFormat::simple(
                                                        theme.typography.body_font(14.0),
                                                        name_col,
                                                    ),
                                                );
                                                job.wrap.max_width = clip.width();
                                                job.wrap.max_rows = 1;
                                                job.wrap.break_anywhere = true;
                                                let g_m = ui.painter().layout_job(job);
                                                ui.painter().with_clip_rect(clip).galley(
                                                    pos2(
                                                        name_x,
                                                        m_rect.center().y - g_m.size().y * 0.5,
                                                    ),
                                                    g_m,
                                                    name_col,
                                                );
                                            }

                                            let m_resp =
                                                m_resp.on_hover_cursor(CursorIcon::PointingHand);
                                            if m_resp.clicked() {
                                                inspect_member = Some((
                                                    member.unique_id.clone(),
                                                    member.client_id.clone(),
                                                ));
                                            }
                                            let open_m_ctx_kbd = m_resp.has_focus()
                                                && ui.input_mut(|i| {
                                                    i.consume_key(egui::Modifiers::SHIFT, Key::F10)
                                                });
                                            // Member hover card (`INTERFACE-GAPS.md` #243), suppressed
                                            // while any popup/context menu is open so it never paints over menus.
                                            let m_resp = if !egui::Popup::is_any_open(ui.ctx()) {
                                                let hover_nick = safe_nick.clone();
                                                let hover_role =
                                                    sanitize_display_text(&member.role_name);
                                                let hover_role_col =
                                                    parse_hex_color(&member.role_color_hex)
                                                        .map(|col| readable_role_color(col, theme));
                                                let hover_status = member_hover_status(member);
                                                let hover_blocked = member.blocked;
                                                let hover_uid = member.unique_id.clone();
                                                m_resp.on_hover_ui(|ui| {
                                                    ui.set_max_width(220.0);
                                                    ui.label(
                                                        egui::RichText::new(&hover_nick)
                                                            .font(
                                                                theme.typography.semibold_font(
                                                                    theme.typography.sm,
                                                                ),
                                                            )
                                                            .color(
                                                                hover_role_col.unwrap_or(c.text),
                                                            ),
                                                    );
                                                    if !hover_role.is_empty() {
                                                        ui.label(
                                                            egui::RichText::new(&hover_role)
                                                                .size(theme.typography.xs)
                                                                .color(
                                                                    hover_role_col
                                                                        .unwrap_or(c.accent),
                                                                ),
                                                        );
                                                    }
                                                    if hover_blocked {
                                                        ui.label(
                                                            egui::RichText::new("Blocked")
                                                                .size(theme.typography.xs)
                                                                .strong()
                                                                .color(c.danger),
                                                        );
                                                    }
                                                    ui.label(
                                                        egui::RichText::new(hover_status)
                                                            .size(theme.typography.xs)
                                                            .color(c.text_dim),
                                                    );
                                                    if !hover_uid.is_empty() {
                                                        let short_uid: String =
                                                            hover_uid.chars().take(16).collect();
                                                        ui.label(
                                                            egui::RichText::new(format!(
                                                                "UID: {short_uid}"
                                                            ))
                                                            .font(theme.typography.mono_font(10.5))
                                                            .color(c.text_faint),
                                                        );
                                                    }
                                                })
                                            } else {
                                                m_resp
                                            };

                                            show_row_context_menu(
                                                &m_resp,
                                                open_m_ctx_kbd,
                                                Some(theme),
                                                |ui| {
                                                    ui.set_width(
                                                        (ui.ctx().content_rect().width() - 28.0)
                                                            .clamp(240.0, 298.0),
                                                    );
                                                    ui.set_max_height(
                                                        ui.ctx().content_rect().height() - 24.0,
                                                    );
                                                    ScrollArea::vertical().show(ui, |ui| {
                                                        if member_menu(
                                                            ui,
                                                            theme,
                                                            settings,
                                                            srv,
                                                            member,
                                                            &mut deferred_actions,
                                                        ) {
                                                            inspect_member = Some((
                                                                member.unique_id.clone(),
                                                                member.client_id.clone(),
                                                            ));
                                                        }
                                                    });
                                                },
                                            );
                                        }
                                        // 1px `#20313e` guide line along member block
                                        if mem_block_bottom > mem_block_top {
                                            ui.painter().vline(
                                                guide_x,
                                                mem_block_top..=mem_block_bottom,
                                                c.border_stroke(),
                                            );
                                        }
                                    }
                                }

                                if rendered_voice_count == 0 {
                                    ui.add_space(6.0);
                                    ui.label(
                                        egui::RichText::new(if filter.is_empty() {
                                            "No channels yet"
                                        } else {
                                            "No matching channels or users"
                                        })
                                        .size(12.5)
                                        .italics()
                                        .color(c.text_faint),
                                    );
                                }

                                // 4. Text section (`midnight.css:339-345`: only shown when text channels exist)
                                let text_channels: Vec<_> = srv
                                    .channels
                                    .iter()
                                    .filter(|ch| ch.kind == ChannelKind::Text)
                                    .filter(|ch| {
                                        filter.is_empty()
                                            || ch.name.to_lowercase().contains(&filter)
                                    })
                                    .collect();
                                if !text_channels.is_empty() {
                                    ui.add_space(12.0);
                                    render_section_header(ui, theme, "Text", |ui| {
                                        if icon_button_sized(
                                            ui,
                                            theme,
                                            Icon::Plus,
                                            "Create text channel",
                                            vec2(22.0, 22.0),
                                            false,
                                            false,
                                        )
                                        .clicked()
                                        {
                                            deferred_actions.push(UiAction::CreateChannelPrompt);
                                        }
                                    });

                                    for ch in text_channels {
                                        let safe_ch_name = sanitize_display_text(&ch.name);
                                        let selected = !dm_active
                                            && srv.center_mode != CenterViewMode::Stage
                                            && srv.active_channel_id == ch.id;
                                        let w = ui.available_width();
                                        let t_row_id = text_ch_row_id(&srv.tab_id, ch.id);
                                        let (rect, _) =
                                            ui.allocate_exact_size(vec2(w, 30.0), Sense::hover());
                                        let resp = ui.interact(rect, t_row_id, Sense::click());
                                        tree_rows.push(TreeRowNav {
                                            id: t_row_id,
                                            kind: TreeRowKind::TextChannel { id: ch.id },
                                            rect,
                                        });
                                        resp.widget_info(|| {
                                            WidgetInfo::selected(
                                                Role::Tab,
                                                true,
                                                selected,
                                                format!(
                                                    "Text channel {safe_ch_name}{}",
                                                    muted_note(ch.id)
                                                ),
                                            )
                                        });
                                        if ui.is_rect_visible(rect) {
                                            let fill = if selected {
                                                c.accent_dim
                                            } else if resp.hovered() {
                                                c.bg_hover
                                            } else {
                                                Color32::TRANSPARENT
                                            };
                                            ui.painter().rect_filled(
                                                rect,
                                                CornerRadius::same(6),
                                                fill,
                                            );
                                            if resp.has_focus() {
                                                ui.painter().rect_stroke(
                                                    rect.shrink(1.0),
                                                    CornerRadius::same(6),
                                                    Stroke::new(2.0, c.border_accent),
                                                    StrokeKind::Inside,
                                                );
                                            }
                                            paint_icon(
                                                ui,
                                                Icon::Hash,
                                                Rect::from_center_size(
                                                    pos2(rect.left() + 14.0, rect.center().y),
                                                    Vec2::splat(15.0),
                                                ),
                                                c.text_faint,
                                            );
                                            let mut right_x = rect.right() - 8.0;
                                            if ch.mention_count > 0 || ch.unread_count > 0 {
                                                let txt = if ch.mention_count > 0 {
                                                    if ch.mention_count > 99 {
                                                        "@ 99+".to_owned()
                                                    } else {
                                                        format!("@ {}", ch.mention_count)
                                                    }
                                                } else if ch.unread_count > 99 {
                                                    "99+".to_owned()
                                                } else {
                                                    ch.unread_count.to_string()
                                                };
                                                let col = if ch.mention_count > 0 {
                                                    c.danger
                                                } else {
                                                    c.text_dim
                                                };
                                                let g_c = ui.painter().layout_no_wrap(
                                                    txt,
                                                    theme.typography.bold_font(11.0),
                                                    col,
                                                );
                                                let cw = g_c.size().x;
                                                ui.painter().galley(
                                                    pos2(
                                                        right_x - cw,
                                                        rect.center().y - g_c.size().y * 0.5,
                                                    ),
                                                    g_c,
                                                    col,
                                                );
                                                right_x -= cw + 6.0;
                                            }
                                            let fg = if selected || resp.hovered() {
                                                c.text
                                            } else {
                                                c.text_dim
                                            };
                                            let clip = Rect::from_min_max(
                                                pos2(rect.left() + 28.0, rect.top()),
                                                pos2(
                                                    right_x.max(rect.left() + 40.0),
                                                    rect.bottom(),
                                                ),
                                            );
                                            let g_n = ui.painter().layout_no_wrap(
                                                shown_name(ch.id, &safe_ch_name),
                                                theme.typography.medium_font(13.5),
                                                fg,
                                            );
                                            ui.painter().with_clip_rect(clip).galley(
                                                pos2(
                                                    rect.left() + 28.0,
                                                    rect.center().y - g_n.size().y * 0.5,
                                                ),
                                                g_n,
                                                fg,
                                            );
                                        }
                                        let resp = resp.on_hover_cursor(CursorIcon::PointingHand);
                                        if resp.clicked() {
                                            select_channel = Some(ch.id);
                                        }
                                        let open_t_ctx_kbd = resp.has_focus()
                                            && ui.input_mut(|i| {
                                                i.consume_key(egui::Modifiers::SHIFT, Key::F10)
                                            });
                                        // Right-click / Shift+F10 text channel context menu (`INTERFACE-GAPS.md` #153)
                                        let ch_id = ch.id;
                                        let ch_name_menu = safe_ch_name.clone();
                                        let can_delete = ch_id > 0 && ch.system_kind.is_empty();
                                        show_row_context_menu(&resp, open_t_ctx_kbd, None, |ui| {
                                            let mut items = vec![
                                                ContextMenuItem {
                                                    id: "open_chat".to_owned(),
                                                    label: "Open channel chat".to_owned(),
                                                    danger: false,
                                                    enabled: true,
                                                },
                                                ContextMenuItem {
                                                    id: "invites".to_owned(),
                                                    label: "Channel invites…".to_owned(),
                                                    danger: false,
                                                    enabled: true,
                                                },
                                                ContextMenuItem {
                                                    id: "notify".to_owned(),
                                                    label: "Notifications".to_owned(),
                                                    danger: false,
                                                    enabled: true,
                                                },
                                                ContextMenuItem {
                                                    id: "copy_id".to_owned(),
                                                    label: "Copy channel ID".to_owned(),
                                                    danger: false,
                                                    enabled: true,
                                                },
                                                ContextMenuItem {
                                                    id: "copy_addr".to_owned(),
                                                    label: "Copy server address".to_owned(),
                                                    danger: false,
                                                    enabled: true,
                                                },
                                            ];
                                            if can_delete {
                                                items.push(ContextMenuItem {
                                                    id: "edit_ch".to_owned(),
                                                    label: "Edit channel…".to_owned(),
                                                    danger: false,
                                                    enabled: true,
                                                });
                                                if ch.can_manage_access {
                                                    items.push(ContextMenuItem {
                                                        id: "access_ch".to_owned(),
                                                        label: "Channel access…".to_owned(),
                                                        danger: false,
                                                        enabled: true,
                                                    });
                                                }
                                                items.push(ContextMenuItem {
                                                    id: "delete_ch".to_owned(),
                                                    label: "Delete channel…".to_owned(),
                                                    danger: true,
                                                    enabled: true,
                                                });
                                            }
                                            if let Some(act) = context_menu_items(ui, theme, &items)
                                            {
                                                match act.as_str() {
                                                    "open_chat" => select_channel = Some(ch_id),
                                                    "invites" => {
                                                        select_channel = Some(ch_id);
                                                        deferred_actions.push(
                                                            UiAction::OpenAdminPanel(
                                                                AdminTab::ChannelInvites,
                                                            ),
                                                        );
                                                    }
                                                    "notify" => deferred_actions
                                                        .push(UiAction::OpenChannelNotify(ch_id)),
                                                    "copy_id" => deferred_actions.push(
                                                        UiAction::CopyText(ch_id.to_string()),
                                                    ),
                                                    "copy_addr" => deferred_actions
                                                        .push(UiAction::CopyText(srv.addr.clone())),
                                                    "edit_ch" => deferred_actions
                                                        .push(UiAction::EditChannelPrompt(ch_id)),
                                                    "access_ch" => deferred_actions
                                                        .push(UiAction::OpenChannelAccess(ch_id)),
                                                    "delete_ch" => deferred_actions.push(
                                                        UiAction::DeleteChannelPrompt {
                                                            channel_id: ch_id,
                                                            channel_name: ch_name_menu.clone(),
                                                        },
                                                    ),
                                                    _ => {}
                                                }
                                                ui.close();
                                            }
                                        });
                                    }
                                }

                                // Channel tree keyboard navigation (`INTERFACE-GAPS.md` #150):
                                // ArrowUp/Down/Left/Right, Home/End, Enter (Shift+Enter joins voice).
                                if !tree_rows.is_empty()
                                    && !egui::Popup::is_any_open(ui.ctx())
                                    && let Some(focused_id) = ui.ctx().memory(|m| m.focused())
                                    && let Some(pos) =
                                        tree_rows.iter().position(|row| row.id == focused_id)
                                {
                                    // Lock directional arrow focus on the focused tree row so egui's
                                    // `Focus::end_pass` does not ALSO advance focus a second time.
                                    ui.ctx().memory_mut(|m| {
                                        m.set_focus_lock_filter(
                                            focused_id,
                                            egui::EventFilter {
                                                vertical_arrows: true,
                                                horizontal_arrows: true,
                                                ..Default::default()
                                            },
                                        );
                                    });
                                    // Consume `Shift+Enter` BEFORE unmodified `Enter` because egui's
                                    // logical modifier matching lets `Modifiers::NONE` match `Shift+Enter`.
                                    let (up, down, left, right, home, end, shift_enter, enter) = ui
                                        .input_mut(|i| {
                                            (
                                                i.consume_key(egui::Modifiers::NONE, Key::ArrowUp),
                                                i.consume_key(
                                                    egui::Modifiers::NONE,
                                                    Key::ArrowDown,
                                                ),
                                                i.consume_key(
                                                    egui::Modifiers::NONE,
                                                    Key::ArrowLeft,
                                                ),
                                                i.consume_key(
                                                    egui::Modifiers::NONE,
                                                    Key::ArrowRight,
                                                ),
                                                i.consume_key(egui::Modifiers::NONE, Key::Home),
                                                i.consume_key(egui::Modifiers::NONE, Key::End),
                                                i.consume_key(egui::Modifiers::SHIFT, Key::Enter),
                                                i.consume_key(egui::Modifiers::NONE, Key::Enter),
                                            )
                                        });
                                    let mut move_focus_idx: Option<usize> = None;
                                    if down {
                                        move_focus_idx = Some((pos + 1).min(tree_rows.len() - 1));
                                    } else if up {
                                        move_focus_idx = Some(pos.saturating_sub(1));
                                    } else if home {
                                        move_focus_idx = Some(0);
                                    } else if end {
                                        move_focus_idx = Some(tree_rows.len() - 1);
                                    } else if left {
                                        match &tree_rows[pos].kind {
                                            TreeRowKind::VoiceChannel {
                                                id,
                                                parent_id,
                                                collapsed,
                                                expandable,
                                                ..
                                            } => {
                                                if *expandable && !*collapsed {
                                                    toggle_collapse = Some(*id);
                                                } else if *parent_id > 0
                                                    && let Some(p_idx) =
                                                        tree_rows.iter().position(|r| {
                                                            r.id == voice_ch_row_id(
                                                                &srv.tab_id,
                                                                *parent_id,
                                                            )
                                                        })
                                                {
                                                    move_focus_idx = Some(p_idx);
                                                }
                                            }
                                            TreeRowKind::Member { channel_id, .. } => {
                                                if let Some(p_idx) =
                                                    tree_rows.iter().position(|r| {
                                                        r.id == voice_ch_row_id(
                                                            &srv.tab_id,
                                                            *channel_id,
                                                        )
                                                    })
                                                {
                                                    move_focus_idx = Some(p_idx);
                                                }
                                            }
                                            TreeRowKind::TextChannel { .. } => {}
                                        }
                                    } else if right {
                                        if let TreeRowKind::VoiceChannel {
                                            id,
                                            collapsed,
                                            expandable,
                                            ..
                                        } = tree_rows[pos].kind
                                        {
                                            if expandable && collapsed {
                                                toggle_collapse = Some(id);
                                            } else if expandable && pos + 1 < tree_rows.len() {
                                                move_focus_idx = Some(pos + 1);
                                            }
                                        }
                                    } else if shift_enter || enter {
                                        match &tree_rows[pos].kind {
                                            TreeRowKind::VoiceChannel { id, is_mine, .. } => {
                                                if shift_enter && !*is_mine {
                                                    join_voice = Some(*id);
                                                    // Suppress egui's synthesized primary click on Shift+Enter.
                                                    if select_channel == Some(*id) {
                                                        select_channel = None;
                                                    }
                                                } else {
                                                    select_channel = Some(*id);
                                                }
                                            }
                                            TreeRowKind::Member { uid, client, .. } => {
                                                inspect_member =
                                                    Some((uid.clone(), client.clone()));
                                            }
                                            TreeRowKind::TextChannel { id } => {
                                                select_channel = Some(*id);
                                            }
                                        }
                                    }
                                    if let Some(next_idx) = move_focus_idx
                                        && let Some(next_row) = tree_rows.get(next_idx)
                                    {
                                        ui.ctx().memory_mut(|m| m.request_focus(next_row.id));
                                        ui.scroll_to_rect(next_row.rect, None);
                                    }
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
                                    if srv.composer_scope == crate::model::ComposerScope::Direct {
                                        srv.composer_scope = crate::model::ComposerScope::Channel;
                                    }
                                    if matches!(
                                        srv.center_mode,
                                        CenterViewMode::DirectMessages | CenterViewMode::Stage
                                    ) {
                                        srv.center_mode = CenterViewMode::ChannelChat;
                                    }
                                    actions.push(UiAction::SelectChannel(id));
                                }
                                if let Some((uid, client)) = inspect_member {
                                    srv.selected_member_uid = Some(uid.clone());
                                    srv.selected_member_client = client;
                                    srv.details_open = true;
                                    actions.push(UiAction::SelectMember(Some(uid)));
                                }
                                actions.extend(deferred_actions);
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

/// Section header (`midnight.css:339-345`: 11px/600, `#8a9dad`, min-height 22).
fn render_section_header(
    ui: &mut Ui,
    theme: &Theme,
    label: &str,
    right_buttons: impl FnOnce(&mut Ui),
) {
    let c = &theme.colors;
    ui.horizontal(|ui| {
        ui.set_min_height(22.0);
        ui.add_space(6.0);
        ui.label(
            egui::RichText::new(label)
                .font(theme.typography.semibold_font(11.0))
                .color(c.text_faint),
        );
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            right_buttons(ui);
        });
    });
}

/// Full-width `#direct-messages` row (`app-shell.css:60-75`):
/// 30px, r6, 16px icon always `#8a9dad`, 13.5px/500 label, 11px/700 `#ff5577` count capped at `99+`.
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
            Rect::from_center_size(pos2(rect.left() + 16.0, rect.center().y), Vec2::splat(16.0));
        paint_icon(ui, Icon::Messages, icon_r, c.text_faint);
        ui.painter().text(
            pos2(rect.left() + 32.0, rect.center().y),
            Align2::LEFT_CENTER,
            "Messages",
            theme.typography.medium_font(13.5),
            fg,
        );
        if unread > 0 {
            let text = if unread > 99 {
                "99+".to_owned()
            } else {
                unread.to_string()
            };
            ui.painter().text(
                pos2(rect.right() - 8.0, rect.center().y),
                Align2::RIGHT_CENTER,
                text,
                theme.typography.bold_font(11.0),
                c.live_badge,
            );
        }
    }
    resp.on_hover_cursor(CursorIcon::PointingHand)
}

/// Full-width `#ptt-btn` hold button (`workspace.css:276`: 28px, r4, transparent idle,
/// `#0b2833` fill + `#34d9ef` text when live, same label).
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
            (c.accent_dim, c.accent, c.border_accent)
        } else if hovered {
            (c.bg_hover, c.text, c.border_accent)
        } else {
            (Color32::TRANSPARENT, c.text_dim, c.border)
        };
        ui.painter().rect(
            rect,
            CornerRadius::same(4),
            fill,
            Stroke::new(
                1.0,
                if enabled {
                    border
                } else {
                    border.gamma_multiply(0.55)
                },
            ),
            StrokeKind::Inside,
        );
        if resp.has_focus() {
            ui.painter().rect_stroke(
                rect.expand(1.0),
                CornerRadius::same(5),
                Stroke::new(2.0, c.border_accent),
                StrokeKind::Outside,
            );
        }
        ui.painter().text(
            rect.center(),
            Align2::CENTER_CENTER,
            label,
            theme.typography.medium_font(11.0),
            if enabled {
                text_color
            } else {
                c.text_faint.gamma_multiply(0.65)
            },
        );
    }
    if enabled {
        resp.on_hover_cursor(CursorIcon::PointingHand)
    } else {
        resp
    }
}

fn paint_live_badge_at(ui: &Ui, theme: &Theme, rect: Rect, watching: bool) {
    let c = &theme.colors;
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

fn render_live_member_badge(ui: &mut Ui, theme: &Theme, watching: bool) {
    let (rect, _) = ui.allocate_exact_size(vec2(44.0, 18.0), Sense::hover());
    if ui.is_rect_visible(rect) {
        paint_live_badge_at(ui, theme, rect, watching);
    }
}

fn render_voice_dock(
    ui: &mut Ui,
    theme: &Theme,
    srv: &mut ServerTabState,
    activation_mode: &str,
    voice_problem: Option<&str>,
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
                ui.add_space(8.0);
            }

            let (
                connected_voice,
                mic_muted,
                deafened,
                ptt_active,
                mic_level,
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
                    call.mic_level.clamp(0.0, 1.0),
                    call.camera_on,
                    call.screen_sharing,
                    call.low_bandwidth,
                    call.verification == ContactVerification::Verified,
                    call.safety_number.is_some(),
                    sanitize_display_text(&call.label),
                ),
                None => (
                    false,
                    false,
                    false,
                    false,
                    0.0,
                    false,
                    false,
                    false,
                    false,
                    false,
                    "Voice disconnected".to_owned(),
                ),
            };

            let priority = srv.voice_channel_id > 0
                && srv.members.iter().any(|m| m.is_self && m.priority_speaker);
            let safe_nick = sanitize_display_text(&srv.nickname);
            let self_key = srv
                .members
                .iter()
                .find(|m| m.is_self && !m.unique_id.is_empty())
                .map(|m| m.unique_id.as_str())
                .unwrap_or(&safe_nick);
            let self_speaking = srv
                .members
                .iter()
                .any(|m| m.is_self && m.speaking && !m.muted)
                || (ptt_active && !mic_muted);
            let context_line = if connected_voice {
                let srv_name = sanitize_display_text(&srv.label);
                format!("{srv_name} · {voice_label}")
            } else {
                voice_label
            };

            let call = srv.active_call.as_ref();
            let live = call.is_some_and(|c| c.live);
            let camera_free = call.is_some_and(|c| !c.camera_busy);
            let screen_free = call.is_some_and(|c| !c.screen_busy);

            // 1. Identity + context row (`app-shell.css:94-98`)
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                let (av_rect, _) = ui.allocate_exact_size(vec2(32.0, 32.0), Sense::hover());
                let initials = server_initial(&safe_nick);
                paint_avatar(
                    ui,
                    theme,
                    av_rect.center(),
                    16.0,
                    avatar_color_for_key(self_key),
                    &initials,
                    self_speaking.then_some(anim),
                );
                let quality = srv.quality();
                let id_w = (ui.available_width() - 48.0).max(60.0);
                ui.allocate_ui(vec2(id_w, 34.0), |ui| {
                    ui.vertical(|ui| {
                        ui.horizontal(|ui| {
                            let nick_w = if live {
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
                                                .font(theme.typography.bold_font(14.0))
                                                .color(c.text),
                                        )
                                        .truncate(),
                                    );
                                },
                            );
                            if live {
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
                                            egui::RichText::new(&context_line)
                                                .size(11.2)
                                                .color(c.text_dim),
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
                // Quality text (replaces chart icon button, matching Go `call-connection.css`).
                // Never show "good" while disconnected or reconnecting (`REVIEW-581.md`).
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if srv.connected && !srv.reconnecting && srv.latency_ms.is_some() {
                        let q_col = match quality {
                            ConnectionQuality::Good => c.accent,
                            ConnectionQuality::Fair => c.warn,
                            ConnectionQuality::Poor => c.danger,
                            ConnectionQuality::Unknown => c.text_faint,
                        };
                        let q_resp = ui.add(
                            egui::Label::new(
                                egui::RichText::new(quality.label())
                                    .font(theme.typography.medium_font(11.9))
                                    .color(q_col),
                            )
                            .sense(Sense::click()),
                        );
                        if q_resp.on_hover_cursor(CursorIcon::PointingHand).clicked() {
                            actions.push(UiAction::OpenVoiceDiagnostics);
                        }
                    }
                });
            });

            // 2. 3-step call connection status (`call-connection.css` #141)
            if let Some(call) = &srv.active_call
                && (srv.voice_channel_id > 0 || call.is_private_call)
            {
                ui.add_space(6.0);
                crate::views::overlays::render_call_connection_status(
                    ui,
                    theme,
                    call.connection_phase,
                    &call.media_direction,
                    anim,
                );
            }

            // Stays as long as the problem does (`INTERFACE-GAPS.md` #155).
            if let Some(problem) = voice_problem {
                ui.add_space(6.0);
                ui.horizontal_wrapped(|ui| {
                    ui.label(
                        egui::RichText::new(sanitize_display_text(problem))
                            .size(theme.typography.xs)
                            .color(c.warn),
                    );
                    if button(ui, theme, "Retry", ButtonVariant::Secondary).clicked() {
                        actions.push(UiAction::Voice(crate::voice_model::VoiceAction::Retry));
                    }
                });
            }
            if connected_voice
                && let Some(me) = srv.members.iter().find(|m| m.is_self)
                && (me.server_deafened || me.server_muted)
            {
                let notice = match (me.server_muted, me.server_deafened) {
                    (true, true) => "Server muted and deafened by a moderator",
                    (false, true) => "Server deafened by a moderator",
                    (true, false) => "Server muted by a moderator",
                    (false, false) => "",
                };
                if !notice.is_empty() {
                    ui.add_space(4.0);
                    ui.label(
                        egui::RichText::new(notice)
                            .size(theme.typography.xs)
                            .color(c.danger),
                    );
                }
            }

            // 3. Full-width Push-to-talk hold button (ONLY shown in PTT activation mode)
            let is_ptt_mode =
                activation_mode.eq_ignore_ascii_case("ptt") || activation_mode.is_empty();
            if is_ptt_mode {
                ui.add_space(8.0);
                let ptt_resp = render_full_width_ptt_button(
                    ui,
                    theme,
                    "Hold to talk",
                    ptt_active,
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
            }

            ui.add_space(8.0);

            // 4. Equal-width 5-icon bordered voice control row (`workspace.css:236-243`):
            //    Mic (with live 3px level meter underneath), Deafen, Camera, Screen, Settings gear
            let ctrl_w = ((ui.available_width() - 20.0) / 5.0).clamp(26.0, 48.0);
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 5.0;
                let mic_resp = icon_button_dock(
                    ui,
                    theme,
                    if mic_muted { Icon::MicOff } else { Icon::Mic },
                    if mic_muted {
                        "Unmute microphone"
                    } else {
                        "Mute microphone"
                    },
                    vec2(ctrl_w, 34.0),
                    false,
                    mic_muted,
                );
                if mic_resp.clicked() {
                    if let Some(call) = srv.active_call.as_mut() {
                        call.mic_muted = !call.mic_muted;
                    }
                    actions.push(UiAction::ToggleMicMute);
                }
                // Live 3px mic level meter bar under Mic button (`style.css:684-693`)
                if connected_voice && !mic_muted && mic_level > 0.005 {
                    let mw = (mic_resp.rect.width() * 0.80).max(20.0);
                    let bar_r = Rect::from_min_size(
                        pos2(
                            mic_resp.rect.center().x - mw * 0.5,
                            mic_resp.rect.bottom() - 4.0,
                        ),
                        vec2(mw, 3.0),
                    );
                    ui.painter().rect_filled(bar_r, CornerRadius::same(1), c.bg);
                    let fill_col = if mic_level > 0.70 {
                        c.danger
                    } else if mic_level > 0.35 {
                        c.warn
                    } else {
                        c.accent
                    };
                    let fill_r = Rect::from_min_size(
                        bar_r.min,
                        vec2(bar_r.width() * mic_level, bar_r.height()),
                    );
                    ui.painter()
                        .rect_filled(fill_r, CornerRadius::same(1), fill_col);
                }

                if icon_button_dock(
                    ui,
                    theme,
                    if deafened {
                        Icon::HeadphonesOff
                    } else {
                        Icon::Headphones
                    },
                    if deafened { "Undeafen" } else { "Deafen" },
                    vec2(ctrl_w, 34.0),
                    false,
                    deafened,
                )
                .clicked()
                {
                    if let Some(call) = srv.active_call.as_mut() {
                        call.deafened = !call.deafened;
                    }
                    actions.push(UiAction::ToggleDeafen);
                }

                let camera = ui.add_enabled_ui(camera_free, |ui| {
                    icon_button_dock(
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
                });
                if camera.inner.clicked() {
                    actions.push(UiAction::ToggleCamera);
                }

                let screen = ui.add_enabled_ui(screen_free, |ui| {
                    icon_button_dock(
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
                });
                if screen.inner.clicked() {
                    actions.push(UiAction::ToggleScreenShare);
                }

                // 5th button: Settings gear popup (Audio & Voice, Hotkeys, Low-bandwidth, Diagnostics)
                let gear_resp = icon_button_dock(
                    ui,
                    theme,
                    Icon::Settings,
                    "Voice settings",
                    vec2(ctrl_w, 34.0),
                    low_bw,
                    false,
                );
                egui::Popup::menu(&gear_resp)
                    .close_behavior(PopupCloseBehavior::CloseOnClick)
                    .gap(4.0)
                    .width(210.0)
                    .frame(
                        egui::Frame::NONE
                            .fill(c.bg_panel)
                            .stroke(c.border_stroke())
                            .corner_radius(CornerRadius::same(5))
                            .inner_margin(egui::Margin::same(5)),
                    )
                    .show(|ui| {
                        ui.set_min_width(198.0);
                        if let Some(choice) = context_menu_items(
                            ui,
                            theme,
                            &[
                                ContextMenuItem {
                                    id: "audio".to_owned(),
                                    label: "Audio & Voice settings…".to_owned(),
                                    danger: false,
                                    enabled: true,
                                },
                                ContextMenuItem {
                                    id: "hotkeys".to_owned(),
                                    label: "Hotkeys & Push-to-Talk…".to_owned(),
                                    danger: false,
                                    enabled: true,
                                },
                                ContextMenuItem {
                                    id: "low_bw".to_owned(),
                                    label: if low_bw {
                                        "Disable low-bandwidth mode".to_owned()
                                    } else {
                                        "Enable low-bandwidth mode".to_owned()
                                    },
                                    danger: false,
                                    enabled: true,
                                },
                                ContextMenuItem {
                                    id: "priority".to_owned(),
                                    label: if priority {
                                        "Stop being priority speaker".to_owned()
                                    } else {
                                        "Become priority speaker".to_owned()
                                    },
                                    danger: false,
                                    enabled: srv.voice_channel_id > 0,
                                },
                                ContextMenuItem {
                                    id: "diag".to_owned(),
                                    label: "Voice diagnostics…".to_owned(),
                                    danger: false,
                                    enabled: true,
                                },
                            ],
                        ) {
                            match choice.as_str() {
                                "audio" => {
                                    actions.push(UiAction::OpenSettings(SettingsTab::AudioVoice));
                                }
                                "hotkeys" => {
                                    actions.push(UiAction::OpenSettings(SettingsTab::HotkeysPtt));
                                }
                                "low_bw" => {
                                    if let Some(call) = srv.active_call.as_mut() {
                                        call.low_bandwidth = !call.low_bandwidth;
                                    }
                                    actions.push(UiAction::ToggleLowBandwidth);
                                }
                                "priority" => {
                                    actions.push(UiAction::Voice(
                                        crate::voice_model::VoiceAction::SetPrioritySpeaker(
                                            !priority,
                                        ),
                                    ));
                                }
                                "diag" => actions.push(UiAction::OpenVoiceDiagnostics),
                                _ => {}
                            }
                        }
                    });
            });

            // 5. Full-width crimson `Leave voice channel` bar (`midnight.css #voice-leave-channel`)
            if connected_voice {
                ui.add_space(8.0);
                let leave_w = ui.available_width();
                let (rect, resp) = ui.allocate_exact_size(vec2(leave_w, 30.0), Sense::click());
                resp.widget_info(|| WidgetInfo::labeled(Role::Button, true, "Leave voice channel"));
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
                        "Leave voice channel".to_owned(),
                        theme.typography.body_font(12.6),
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
