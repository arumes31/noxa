//! Split Video Stage, Theater Side Panel, Auto-Hiding Fullscreen HUD, and
//! Global Floating Private Call Panel ported 1:1 from `arctic-stage.css` and
//! `stream-stage.js`.

use std::collections::HashMap;
use std::sync::Arc;

use egui::{
    Color32, CornerRadius, CursorIcon, Id, Key, Rect, ScrollArea, Sense, Stroke, Ui, WidgetInfo,
    accesskit::Role, pos2, vec2,
};

use noxa_client::app::ContactVerification;
use noxa_client_video::RgbaFrame;

use crate::animations::AnimationClock;
use crate::model::{
    CenterViewMode, ComposerScope, DialogState, MemberEntry, ServerTabState, StageLayout,
    StageSideTab, StreamQuality, StreamWatch, UiAction, UiState, VideoTileKind, VideoTileState,
    sanitize_display_text, server_initial,
};
use crate::theme::{Theme, avatar_color_for_key, rgb};
use crate::voice_model::VoiceAction;
use crate::widgets::{
    BadgeTone, ButtonVariant, Icon, badge_pill, button, button_enabled, icon_button_sized,
    inline_icon, named_region, paint_avatar, paint_status_dot,
};

use super::details::{Hearing, hearing_controls};

const STAGE_CANVAS_BG: Color32 = rgb(0x060b10);
const GLASS_BG: Color32 = Color32::from_rgba_premultiplied(10, 14, 20, 196);
const GLASS_BORDER: Color32 = Color32::from_rgba_premultiplied(255, 255, 255, 38);

type Textures = HashMap<String, (Arc<RgbaFrame>, egui::TextureHandle)>;

fn textures_id() -> Id {
    Id::unique("noxa-stage-textures")
}

/// Before every frame: no tile counts as seen until it is drawn, and pictures
/// that are gone leave the graphics memory.
pub fn begin_frame(ctx: &egui::Context, state: &mut UiState) {
    for tile in state.servers.iter_mut().flat_map(|s| &mut s.video_tiles) {
        tile.shown = None;
    }
    let shown = state
        .active_server()
        .filter(|s| s.center_mode == CenterViewMode::Stage);
    let tiles = shown.map_or(&[][..], |s| &s.video_tiles);
    let old = ctx.data_mut(|d| {
        let textures: &mut Textures = d.get_temp_mut_or_default(textures_id());
        let gone = |id: &String| !tiles.iter().any(|t| t.id == *id && t.picture.is_some());
        let gone: Vec<String> = textures.keys().filter(|id| gone(id)).cloned().collect();
        gone.iter()
            .filter_map(|id| textures.remove(id))
            .collect::<Vec<_>>()
    });
    drop(old); // needs the context itself
}

/// The picture of a tile on the graphics card, uploaded once.
fn tile_texture(ctx: &egui::Context, tile: &VideoTileState) -> Option<egui::TextureHandle> {
    let picture = tile.picture.as_ref()?;
    let size = [picture.width as usize, picture.height as usize];
    if size[0] == 0 || size[1] == 0 || picture.rgba.len() != size[0] * size[1] * 4 {
        return None;
    }
    let known = ctx.data_mut(|d| {
        let textures: &mut Textures = d.get_temp_mut_or_default(textures_id());
        textures.get(&tile.id).cloned()
    });
    let texture = match known {
        Some((shown, texture)) if Arc::ptr_eq(&shown, picture) => return Some(texture),
        other => {
            // The pictures are opaque.
            let image = egui::ColorImage::from_rgba_premultiplied(size, &picture.rgba);
            let options = egui::TextureOptions::LINEAR;
            match other {
                Some((_, mut texture)) => {
                    texture.set(image, options);
                    texture
                }
                None => ctx.load_texture(format!("stream {}", tile.id), image, options),
            }
        }
    };
    ctx.data_mut(|d| {
        let textures: &mut Textures = d.get_temp_mut_or_default(textures_id());
        textures.insert(tile.id.clone(), (Arc::clone(picture), texture.clone()));
    });
    Some(texture)
}

/// What the user did on the tiles, and which of them can be seen.
#[derive(Default)]
struct TileEvents {
    focus: Option<String>,
    quality: Option<(String, StreamQuality)>,
    audio: Option<String>,
    watch: Option<(String, bool)>,
    hearing: Option<VoiceAction>,
    shown: Vec<(String, [u32; 2])>,
}

/// Who shows one of these streams right now.
fn is_live(tiles: &[VideoTileState], client: &str) -> bool {
    let shows = |t: &VideoTileState| t.id.rsplit_once('|').is_some_and(|(id, _)| id == client);
    !client.is_empty() && tiles.iter().any(|t| t.is_live && shows(t))
}

/// Everybody in this voice channel.
fn in_voice(srv: &ServerTabState) -> impl Iterator<Item = &MemberEntry> {
    let here = srv.voice_channel_id;
    let here = move |m: &&MemberEntry| here > 0 && m.voice_channel_id == here;
    srv.members.iter().filter(here)
}

/// Those who watch one of the streams.
fn is_viewer(tiles: &[VideoTileState], client: &str) -> bool {
    !client.is_empty() && tiles.iter().any(|t| t.viewers.iter().any(|v| v == client))
}

/// Render the active voice/video/screen-share & private-call stage (`arctic-stage.css`).
pub fn render(
    ui: &mut Ui,
    theme: &Theme,
    state: &mut UiState,
    actions: &mut Vec<UiAction>,
    anim: &AnimationClock,
) {
    let modal_or_overlay_open = state.dialog != DialogState::None
        || state.update_transition_blocking
        || state.connect_splash.is_some()
        || state.update_intro.is_some()
        || state.shows_pokes();
    let compact = state.compact_mode;
    let Some(srv) = state.active_server_mut() else {
        return;
    };

    // Keyboard shortcuts 1–5 to quick-focus stream tiles when no modal/overlay/input is active
    if !modal_or_overlay_open
        && !ui.ctx().egui_wants_keyboard_input()
        && !srv.video_tiles.is_empty()
    {
        for (idx, key) in [Key::Num1, Key::Num2, Key::Num3, Key::Num4, Key::Num5]
            .into_iter()
            .enumerate()
        {
            if idx < srv.video_tiles.len()
                && ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, key))
            {
                let target_id = srv.video_tiles[idx].id.clone();
                for tile in &mut srv.video_tiles {
                    tile.focused = tile.id == target_id;
                }
                actions.push(UiAction::FocusVideoTile(target_id));
            }
        }
    }

    named_region(
        ui,
        "stream-stage",
        Role::Main,
        "Voice and Video Stage",
        |ui| {
            // Auto-hiding Fullscreen HUD mode (`arctic-stage.css` fullscreen stage)
            if srv.stage_fullscreen {
                render_fullscreen_stage_hud(ui, theme, srv, actions, anim);
                return;
            }

            // Incoming private call banner
            render_incoming_call_banner(ui, theme, srv, actions, anim);

            // Stage header (`arctic-stage.css .stage-head`): Back to Chat, segmented Grid/Focus/Stack, Theater, Fullscreen
            render_stage_header(ui, theme, srv, actions);
            if !compact {
                crate::views::chat::render_announcement_banner(ui, theme, srv, actions);
            }

            // Recording notice banner
            if srv.active_call.as_ref().is_some_and(|c| c.recording_active) {
                egui::Frame::NONE
                    .fill(theme.colors.danger.gamma_multiply(0.14))
                    .inner_margin(egui::Margin::symmetric(16, 6))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            badge_pill(ui, theme, "RECORDING ACTIVE", BadgeTone::Danger);
                            ui.label(
                                egui::RichText::new("Audio/video in this room is being recorded.")
                                    .size(theme.typography.sm)
                                    .color(theme.colors.danger),
                            );
                        });
                    });
            }

            render_own_share(ui, theme, srv, actions);

            ui.separator();

            // Theater mode: Stage on left + collapsible 320px Chat/Viewers right panel (or 48px icon rail)
            if srv.stage_layout == StageLayout::Theater {
                render_theater_split(ui, theme, srv, actions, anim);
                return;
            }

            // Non-Theater layouts: Split Stage over compact live Chat with draggable horizontal splitter
            let total_h = ui.available_height().max(240.0);
            let show_split_chat = total_h >= 460.0;
            if show_split_chat {
                let min_ratio = (180.0 / total_h).clamp(0.25, 0.65);
                let max_ratio = ((total_h - 200.0) / total_h).clamp(min_ratio, 0.82);
                let ratio = if srv.stage_split_ratio > 0.05 {
                    srv.stage_split_ratio.clamp(min_ratio, max_ratio)
                } else {
                    0.62_f32.clamp(min_ratio, max_ratio)
                };
                let stage_h = (total_h * ratio).clamp(180.0, (total_h - 200.0).max(180.0));

                ui.allocate_ui(vec2(ui.available_width(), stage_h), |ui| {
                    render_stage_video_and_controls(ui, theme, srv, actions, anim);
                });

                // Draggable horizontal `.stage-splitter` (`arctic-stage.css`)
                let (split_r, split_resp) = ui
                    .allocate_exact_size(vec2(ui.available_width(), 14.0), Sense::click_and_drag());
                split_resp.widget_info(|| {
                    WidgetInfo::labeled(Role::Splitter, true, "Resize stage and chat split")
                });
                if split_resp.dragged() {
                    let dy = split_resp.drag_delta().y;
                    let next = ((stage_h + dy) / total_h).clamp(min_ratio, max_ratio);
                    srv.stage_split_ratio = next;
                }
                if split_resp.double_clicked() {
                    srv.stage_split_ratio = 0.62_f32.clamp(min_ratio, max_ratio);
                }
                if ui.is_rect_visible(split_r) {
                    let c = &theme.colors;
                    ui.painter().line_segment(
                        [
                            pos2(split_r.left(), split_r.top() + 0.5),
                            pos2(split_r.right(), split_r.top() + 0.5),
                        ],
                        Stroke::new(1.0, c.border),
                    );
                    let grip = Rect::from_center_size(split_r.center(), vec2(80.0, 4.0));
                    let grip_col = if split_resp.hovered() || split_resp.dragged() {
                        c.accent
                    } else {
                        c.accent.gamma_multiply(0.65)
                    };
                    ui.painter()
                        .rect_filled(grip, CornerRadius::same(2), grip_col);
                }
                let _ = split_resp.on_hover_cursor(CursorIcon::ResizeVertical);

                // Compact channel chat header + live embedded chat pane beneath splitter
                let ch_name = srv
                    .active_channel()
                    .map(|ch| sanitize_display_text(&ch.name))
                    .unwrap_or_else(|| "lobby".to_owned());
                egui::Frame::NONE
                    .inner_margin(egui::Margin::symmetric(14, 2))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.label(
                                egui::RichText::new(format!("# {ch_name}"))
                                    .font(theme.typography.semibold_font(theme.typography.sm))
                                    .color(theme.colors.text),
                            );
                            ui.label(
                                egui::RichText::new(format!("· {} messages", srv.messages.len()))
                                    .size(theme.typography.xs)
                                    .color(theme.colors.text_faint),
                            );
                        });
                    });
                crate::views::chat::render_embedded_chat_pane(ui, theme, srv, actions, anim);
            } else {
                render_stage_video_and_controls(ui, theme, srv, actions, anim);
            }
        },
    );
}

/// Global floating bottom-right Private Call panel visible outside Stage (`shell.rs`).
pub fn render_floating_call_panel(
    ctx: &egui::Context,
    theme: &Theme,
    state: &mut UiState,
    actions: &mut Vec<UiAction>,
    anim: &AnimationClock,
) {
    let Some(srv) = state.active_server_mut() else {
        return;
    };
    if srv.center_mode == CenterViewMode::Stage {
        return;
    }
    let Some(call) = srv.active_call.clone() else {
        return;
    };
    if !call.is_private_call && !call.incoming_ringing {
        return;
    }

    let c = &theme.colors;
    let safe_caller = sanitize_display_text(&call.label);
    // Anchor top-right below top bar so it never overlaps the bottom composer Send button,
    // and use theme-aware surface colors so light themes keep full contrast.
    egui::Area::new(Id::unique("noxa-floating-private-call"))
        .order(egui::Order::Foreground)
        .anchor(egui::Align2::RIGHT_TOP, vec2(-16.0, 56.0))
        .show(ctx, |ui| {
            egui::Frame::NONE
                .fill(c.bg_raised)
                .stroke(Stroke::new(1.5, c.border_accent))
                .corner_radius(CornerRadius::same(14))
                .inner_margin(egui::Margin::same(12))
                .show(ui, |ui| {
                    ui.set_min_width(256.0);
                    ui.horizontal(|ui| {
                        let pulse = anim.unread_pulse();
                        let dot_col = if call.incoming_ringing {
                            c.online.gamma_multiply(0.5 + 0.5 * pulse.factor)
                        } else {
                            c.accent
                        };
                        let (dot_r, _) = ui.allocate_exact_size(vec2(10.0, 10.0), Sense::hover());
                        ui.painter().circle_filled(dot_r.center(), 4.5, dot_col);
                        ui.vertical(|ui| {
                            ui.label(
                                egui::RichText::new(if call.incoming_ringing {
                                    "Incoming private call"
                                } else {
                                    "Active private call"
                                })
                                .size(theme.typography.xs)
                                .color(c.text_dim),
                            );
                            ui.label(
                                egui::RichText::new(&safe_caller)
                                    .font(theme.typography.semibold_font(theme.typography.body))
                                    .color(c.text),
                            );
                        });
                    });
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        if call.incoming_ringing {
                            if button(ui, theme, "Accept", ButtonVariant::Primary).clicked() {
                                actions.push(UiAction::AcceptPrivateCall(call.call_id.clone()));
                            }
                            if button(ui, theme, "Decline", ButtonVariant::Danger).clicked() {
                                actions.push(UiAction::DeclinePrivateCall(call.call_id.clone()));
                            }
                        } else {
                            if button(ui, theme, "Open Stage", ButtonVariant::Primary).clicked() {
                                srv.center_mode = CenterViewMode::Stage;
                                srv.composer_scope = ComposerScope::Channel;
                                actions.push(UiAction::OpenStage);
                            }
                            if button(ui, theme, "Hang Up", ButtonVariant::Danger).clicked() {
                                actions.push(UiAction::DisconnectVoice);
                            }
                        }
                    });
                });
        });
}

fn render_incoming_call_banner(
    ui: &mut Ui,
    theme: &Theme,
    srv: &ServerTabState,
    actions: &mut Vec<UiAction>,
    anim: &AnimationClock,
) {
    let c = &theme.colors;
    if let Some(call) = srv.active_call.clone()
        && call.incoming_ringing
    {
        let safe_caller = sanitize_display_text(&call.label);
        egui::Frame::NONE
            .fill(c.accent_dim)
            .stroke(c.accent_stroke())
            .corner_radius(CornerRadius::same(theme.radius.lg))
            .outer_margin(egui::Margin::symmetric(16, 10))
            .inner_margin(egui::Margin::same(14))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    let pulse = anim.unread_pulse();
                    let dot_color = c.online.gamma_multiply(0.5 + 0.5 * pulse.factor);
                    let (r, _) = ui.allocate_exact_size(vec2(12.0, 12.0), Sense::hover());
                    ui.painter().circle_filled(r.center(), 5.0, dot_color);
                    ui.label(
                        egui::RichText::new(format!("Incoming private call from {safe_caller}"))
                            .size(theme.typography.md)
                            .strong()
                            .color(c.text),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if button(ui, theme, "Decline", ButtonVariant::Danger).clicked() {
                            actions.push(UiAction::DeclinePrivateCall(call.call_id.clone()));
                        }
                        if button(ui, theme, "Accept Call", ButtonVariant::Primary).clicked() {
                            actions.push(UiAction::AcceptPrivateCall(call.call_id.clone()));
                        }
                    });
                });
            });
    }
}

/// What of this user's screen the others get, and the way to change or stop it.
fn render_own_share(ui: &mut Ui, theme: &Theme, srv: &ServerTabState, actions: &mut Vec<UiAction>) {
    let call = srv.active_call.as_ref();
    let Some((call, share)) = call.and_then(|c| Some((c, c.share.as_ref()?))) else {
        return;
    };
    let c = &theme.colors;
    let line = |ui: &mut Ui, text: &str, color: Color32| {
        let text = egui::RichText::new(sanitize_display_text(text));
        let text = text.size(theme.typography.sm).color(color);
        ui.add(egui::Label::new(text).truncate());
    };
    egui::Frame::NONE
        .fill(c.bg_raised)
        .inner_margin(egui::Margin::symmetric(16, 6))
        .show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                let available = ui.available_width();
                let width = if available < 500.0 {
                    available
                } else {
                    available - 340.0
                };
                ui.allocate_ui(vec2(width, 36.0), |ui| {
                    ui.vertical(|ui| {
                        line(ui, &format!("You are sharing: {}", share.source), c.text);
                        line(ui, &share.summary(), c.text_dim);
                        if !share.reduced.is_empty() {
                            line(ui, &share.reduced, c.warn);
                        }
                    });
                });
                let free = !call.screen_busy;
                let change = ButtonVariant::Secondary;
                if button_enabled(ui, theme, "Change source or quality", change, free).clicked() {
                    actions.push(UiAction::ChangeScreenShare);
                }
                let stop = ButtonVariant::Danger;
                if button_enabled(ui, theme, "Stop sharing", stop, free).clicked() {
                    actions.push(UiAction::ToggleScreenShare);
                }
            });
        });
}

fn render_stage_header(
    ui: &mut Ui,
    theme: &Theme,
    srv: &mut ServerTabState,
    actions: &mut Vec<UiAction>,
) {
    let c = &theme.colors;
    egui::Frame::NONE
        .inner_margin(egui::Margin::symmetric(16, 10))
        .show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                if button(ui, theme, "Back to Chat", ButtonVariant::Secondary).clicked() {
                    srv.center_mode = CenterViewMode::ChannelChat;
                    srv.composer_scope = ComposerScope::Channel;
                    if srv.active_channel_id > 0 {
                        actions.push(UiAction::SelectChannel(srv.active_channel_id));
                    }
                }

                let heading = srv
                    .active_call
                    .as_ref()
                    .map(|call| sanitize_display_text(&call.label))
                    .unwrap_or_else(|| "Stage".to_owned());
                ui.label(
                    egui::RichText::new(heading)
                        .font(theme.typography.display_semibold_font(theme.typography.lg))
                        .color(c.text),
                );
                ui.label(
                    egui::RichText::new(format!("{} streams", srv.video_tiles.len()))
                        .size(theme.typography.sm)
                        .color(c.text_faint),
                );

                // E2EE safety-number badge
                if let Some(call) = &srv.active_call
                    && let Some(sn) = &call.safety_number
                {
                    let safe_sn = sanitize_display_text(sn);
                    let (badge_text, tone) = match call.verification {
                        ContactVerification::Verified => {
                            (format!("E2EE Verified · {safe_sn}"), BadgeTone::Accent)
                        }
                        ContactVerification::Changed => (
                            format!("Safety number changed · {safe_sn}"),
                            BadgeTone::Danger,
                        ),
                        ContactVerification::Outdated => {
                            (format!("Compare again · {safe_sn}"), BadgeTone::Warn)
                        }
                        _ => (format!("Safety # {safe_sn}"), BadgeTone::Neutral),
                    };
                    badge_pill(ui, theme, &badge_text, tone);
                    if call.verification != ContactVerification::Verified
                        && button(ui, theme, "Verify", ButtonVariant::Ghost).clicked()
                    {
                        actions.push(UiAction::VerifyCallSafetyNumber);
                    }
                }

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let fs_label = if srv.stage_fullscreen {
                        "Exit Fullscreen"
                    } else {
                        "Fullscreen"
                    };
                    if button(ui, theme, fs_label, ButtonVariant::Secondary).clicked() {
                        srv.stage_fullscreen = !srv.stage_fullscreen;
                        actions.push(UiAction::ToggleStageFullscreen);
                    }

                    // Segmented mode container (`arctic-stage.css .stage-modes`)
                    egui::Frame::NONE
                        .fill(c.bg_panel)
                        .stroke(c.border_stroke())
                        .corner_radius(CornerRadius::same(theme.radius.sm))
                        .inner_margin(egui::Margin::same(2))
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                for (layout, name) in [
                                    (StageLayout::Grid, "Grid"),
                                    (StageLayout::Focus, "Focus"),
                                    (StageLayout::Stack, "Stack"),
                                    (StageLayout::Theater, "Theater"),
                                ] {
                                    let selected = srv.stage_layout == layout;
                                    if button(
                                        ui,
                                        theme,
                                        name,
                                        if selected {
                                            ButtonVariant::Primary
                                        } else {
                                            ButtonVariant::Ghost
                                        },
                                    )
                                    .clicked()
                                    {
                                        srv.stage_layout = layout;
                                        actions.push(UiAction::SetStageLayout(layout));
                                    }
                                }
                            });
                        });
                });
            });
        });
}

/// Collapsible 320px Theater right panel (`Chat` / `Viewers`) collapsing to a 48px vertical rail (`arctic-stage.css`).
fn render_theater_split(
    ui: &mut Ui,
    theme: &Theme,
    srv: &mut ServerTabState,
    actions: &mut Vec<UiAction>,
    anim: &AnimationClock,
) {
    let c = &theme.colors;
    let panel_w = if srv.stage_side_panel_collapsed {
        48.0
    } else {
        320.0_f32.min((ui.available_width() * 0.36).max(240.0))
    };

    egui::Panel::right(Id::unique((
        "noxa-theater-side-panel",
        srv.stage_side_panel_collapsed,
    )))
    .exact_size(panel_w)
    .frame(
        egui::Frame::NONE
            .fill(c.bg_raised)
            .stroke(Stroke::new(1.0, c.border)),
    )
    .show(ui, |ui| {
        if srv.stage_side_panel_collapsed {
            ui.vertical_centered(|ui| {
                ui.add_space(10.0);
                if icon_button_sized(
                    ui,
                    theme,
                    Icon::ChevronLeft,
                    "Expand theater side panel",
                    vec2(32.0, 32.0),
                    false,
                    false,
                )
                .clicked()
                {
                    srv.stage_side_panel_collapsed = false;
                }
                ui.add_space(8.0);
                if icon_button_sized(
                    ui,
                    theme,
                    Icon::Messages,
                    "Open theater chat",
                    vec2(32.0, 32.0),
                    srv.stage_side_tab == StageSideTab::Chat,
                    false,
                )
                .clicked()
                {
                    srv.stage_side_tab = StageSideTab::Chat;
                    srv.stage_side_panel_collapsed = false;
                }
                ui.add_space(4.0);
                if icon_button_sized(
                    ui,
                    theme,
                    Icon::Users,
                    "Open theater viewers",
                    vec2(32.0, 32.0),
                    srv.stage_side_tab == StageSideTab::Viewers,
                    false,
                )
                .clicked()
                {
                    srv.stage_side_tab = StageSideTab::Viewers;
                    srv.stage_side_panel_collapsed = false;
                }
            });
            return;
        }

        // Expanded Theater side header: Chat / Viewers tabs + collapse chevron
        egui::Frame::NONE
            .inner_margin(egui::Margin::symmetric(10, 8))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    if button(
                        ui,
                        theme,
                        "Chat",
                        if srv.stage_side_tab == StageSideTab::Chat {
                            ButtonVariant::Primary
                        } else {
                            ButtonVariant::Ghost
                        },
                    )
                    .clicked()
                    {
                        srv.stage_side_tab = StageSideTab::Chat;
                    }
                    let viewers_label = format!("Viewers ({})", in_voice(srv).count());
                    if button(
                        ui,
                        theme,
                        &viewers_label,
                        if srv.stage_side_tab == StageSideTab::Viewers {
                            ButtonVariant::Primary
                        } else {
                            ButtonVariant::Ghost
                        },
                    )
                    .clicked()
                    {
                        srv.stage_side_tab = StageSideTab::Viewers;
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if icon_button_sized(
                            ui,
                            theme,
                            Icon::ChevronRight,
                            "Collapse theater side panel",
                            vec2(26.0, 26.0),
                            false,
                            false,
                        )
                        .clicked()
                        {
                            srv.stage_side_panel_collapsed = true;
                        }
                    });
                });
            });
        ui.separator();

        match srv.stage_side_tab {
            StageSideTab::Chat => {
                crate::views::chat::render_embedded_chat_pane(ui, theme, srv, actions, anim);
            }
            StageSideTab::Viewers => {
                ScrollArea::vertical()
                    .id_salt("theater-viewers-scroll")
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        egui::Frame::NONE
                            .inner_margin(egui::Margin::same(10))
                            .show(ui, |ui| {
                                let mut any = false;
                                for m in in_voice(srv) {
                                    any = true;
                                    let nick = sanitize_display_text(&m.nickname);
                                    ui.horizontal(|ui| {
                                        let (av_r, _) = ui
                                            .allocate_exact_size(vec2(28.0, 28.0), Sense::hover());
                                        paint_avatar(
                                            ui,
                                            theme,
                                            av_r.center(),
                                            12.5,
                                            avatar_color_for_key(&m.unique_id),
                                            &m.avatar_initials,
                                            m.speaking.then_some(anim),
                                        );
                                        paint_status_dot(
                                            ui,
                                            theme,
                                            av_r.right_bottom() - vec2(3.0, 3.0),
                                            3.5,
                                            m.presence,
                                            c.bg_raised,
                                        );
                                        ui.label(
                                            egui::RichText::new(&nick)
                                                .size(theme.typography.sm)
                                                .color(c.text),
                                        );
                                        if is_live(&srv.video_tiles, &m.client_id) {
                                            badge_pill(ui, theme, "LIVE", BadgeTone::Live);
                                        }
                                        if is_viewer(&srv.video_tiles, &m.client_id) {
                                            badge_pill(ui, theme, "WATCHING", BadgeTone::Accent);
                                        }
                                    });
                                    ui.add_space(6.0);
                                }
                                if !any {
                                    ui.label(
                                        egui::RichText::new("Nobody is in a voice channel here.")
                                            .size(theme.typography.xs)
                                            .color(c.text_faint),
                                    );
                                }
                            });
                    });
            }
        }
    });

    // Left main video area
    render_stage_video_and_controls(ui, theme, srv, actions, anim);
}

/// Auto-hiding Fullscreen HUD (`arctic-stage.css` / `fullscreen-hud-state.js`):
/// full `#060b10` canvas, top-left telemetry pill, top-right speaking roster,
/// and bottom-center glass control dock that hides after 2.5s of pointer/keyboard
/// inactivity unless controls hold focus or an open menu is active.
fn render_fullscreen_stage_hud(
    ui: &mut Ui,
    theme: &Theme,
    srv: &mut ServerTabState,
    actions: &mut Vec<UiAction>,
    anim: &AnimationClock,
) {
    const FULLSCREEN_HUD_HIDE_SECS: f64 = 2.5;
    let c = &theme.colors;
    let canvas_rect = ui.available_rect_before_wrap();
    ui.painter()
        .rect_filled(canvas_rect, CornerRadius::ZERO, STAGE_CANVAS_BG);

    let now = ui.ctx().input(|i| i.time);
    let hud_ts_id = Id::unique(("noxa-fullscreen-hud-last-active", &srv.tab_id));
    let had_input = ui.ctx().input(|i| {
        i.pointer.delta() != egui::Vec2::ZERO
            || i.pointer.any_pressed()
            || i.pointer.any_down()
            || i.smooth_scroll_delta != egui::Vec2::ZERO
            || i.events.iter().any(|e| {
                matches!(
                    e,
                    egui::Event::Key { pressed: true, .. }
                        | egui::Event::PointerMoved(_)
                        | egui::Event::PointerButton { .. }
                )
            })
    });
    let keep_pinned =
        ui.ctx().memory(|m| m.focused().is_some()) || ui.ctx().egui_is_using_pointer();
    let last_active = ui.ctx().data_mut(|d| {
        let ts = d.get_temp_mut_or(hud_ts_id, now);
        if had_input || keep_pinned || *ts > now {
            *ts = now;
        }
        *ts
    });
    let elapsed = (now - last_active).max(0.0);
    let hud_visible = keep_pinned || elapsed < FULLSCREEN_HUD_HIDE_SECS;
    if hud_visible && !keep_pinned {
        let remaining = (FULLSCREEN_HUD_HIDE_SECS - elapsed).max(0.05);
        ui.ctx()
            .request_repaint_after(std::time::Duration::from_secs_f64(remaining));
    }

    // Bottom theme-aware control dock laid out FIRST via Panel::bottom so wrapped rows never clip
    if hud_visible {
        egui::Panel::bottom("noxa-fullscreen-stage-dock")
            .default_size(64.0)
            .frame(egui::Frame::NONE)
            .show(ui, |ui| {
                egui::Frame::NONE
                    .fill(c.bg_raised)
                    .stroke(Stroke::new(1.0, c.border))
                    .corner_radius(CornerRadius::same(12))
                    .outer_margin(egui::Margin::symmetric(16, 8))
                    .inner_margin(egui::Margin::symmetric(12, 8))
                    .show(ui, |ui| {
                        render_stage_controls_inner(ui, theme, srv, actions, c);
                    });
            });
    }

    // Always preserve incoming private call and recording notices inside Fullscreen HUD
    render_incoming_call_banner(ui, theme, srv, actions, anim);
    if srv.active_call.as_ref().is_some_and(|c| c.recording_active) {
        egui::Frame::NONE
            .fill(c.danger.gamma_multiply(0.22))
            .inner_margin(egui::Margin::symmetric(16, 6))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    badge_pill(ui, theme, "RECORDING ACTIVE", BadgeTone::Danger);
                    ui.label(
                        egui::RichText::new("Audio/video in this room is being recorded.")
                            .size(theme.typography.sm)
                            .color(c.danger),
                    );
                });
            });
    }

    // Top HUD strip: telemetry pill on left, speaking roster on right (auto-hides after 2.5s)
    if hud_visible {
        egui::Frame::NONE
            .inner_margin(egui::Margin::symmetric(16, 12))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    if let Some(tile) = srv
                        .video_tiles
                        .iter()
                        .find(|t| t.focused)
                        .or_else(|| srv.video_tiles.first())
                    {
                        let owner = sanitize_display_text(&tile.owner_name);
                        let stats = tile.stats_summary();
                        egui::Frame::NONE
                            .fill(GLASS_BG)
                            .stroke(Stroke::new(1.0, GLASS_BORDER))
                            .corner_radius(CornerRadius::same(99))
                            .inner_margin(egui::Margin::symmetric(12, 6))
                            .show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    if tile.is_live {
                                        badge_pill(ui, theme, "LIVE", BadgeTone::Live);
                                    }
                                    ui.label(
                                        egui::RichText::new(&owner).strong().color(Color32::WHITE),
                                    );
                                    if !stats.is_empty() {
                                        ui.label(
                                            egui::RichText::new(stats)
                                                .font(
                                                    theme.typography.mono_font(theme.typography.xs),
                                                )
                                                .color(Color32::from_gray(210)),
                                        );
                                    }
                                });
                            });
                    }

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if button(ui, theme, "Exit Fullscreen", ButtonVariant::Secondary).clicked()
                        {
                            srv.stage_fullscreen = false;
                            actions.push(UiAction::ToggleStageFullscreen);
                        }
                        // Speaking roster pills
                        for m in srv.members.iter().filter(|m| m.speaking).take(4) {
                            badge_pill(
                                ui,
                                theme,
                                &sanitize_display_text(&m.nickname),
                                BadgeTone::Accent,
                            );
                        }
                    });
                });
            });
    }

    // Video grid fills exact remaining area above bottom dock
    render_video_grid_area(ui, theme, srv, actions, anim);
}

fn render_stage_video_and_controls(
    ui: &mut Ui,
    theme: &Theme,
    srv: &mut ServerTabState,
    actions: &mut Vec<UiAction>,
    anim: &AnimationClock,
) {
    // Bottom controls strip laid out FIRST via Panel::bottom so it never clips
    egui::Panel::bottom("noxa-stage-controls-bar")
        .default_size(58.0)
        .frame(egui::Frame::NONE)
        .show(ui, |ui| {
            ui.separator();
            render_stage_controls(ui, theme, srv, actions);
        });

    // Dark `#060b10` stage canvas
    let rect = ui.available_rect_before_wrap();
    ui.painter()
        .rect_filled(rect, CornerRadius::ZERO, STAGE_CANVAS_BG);

    render_video_grid_area(ui, theme, srv, actions, anim);
}

fn render_video_grid_area(
    ui: &mut Ui,
    theme: &Theme,
    srv: &mut ServerTabState,
    actions: &mut Vec<UiAction>,
    _anim: &AnimationClock,
) {
    let c = &theme.colors;
    let speaking_owners: Vec<String> = srv
        .members
        .iter()
        .filter(|m| m.speaking)
        .map(|m| m.nickname.to_ascii_lowercase())
        .collect();

    // One tile may fill the stage, without its margins.
    let max_tile_h = (ui.available_height() - 28.0).max(180.0);
    ScrollArea::vertical()
        .id_salt("stage-grid-scroll")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            egui::Frame::NONE
                .inner_margin(egui::Margin::same(14))
                .show(ui, |ui| {
                    if srv.video_tiles.is_empty() {
                        ui.vertical_centered(|ui| {
                            ui.add_space(40.0);
                            ui.label(
                                egui::RichText::new("No active video or screen shares.")
                                    .size(theme.typography.md)
                                    .color(c.text_dim),
                            );
                            ui.label(
                                egui::RichText::new(
                                    "Turn on your camera or start sharing your screen from the controls below.",
                                )
                                .size(theme.typography.sm)
                                .color(c.text_faint),
                            );
                        });
                        return;
                    }

                    let available_w = ui.available_width().max(220.0);
                    let gap = 12.0;
                    let min_tile_w = 220.0;
                    let max_fitting_cols =
                        ((available_w + gap) / (min_tile_w + gap)).floor().max(1.0) as usize;

                    let desired_cols = match srv.stage_layout {
                        StageLayout::Stack | StageLayout::Theater | StageLayout::Focus => 1usize,
                        StageLayout::Grid => {
                            if srv.video_tiles.len() <= 1 {
                                1
                            } else if srv.video_tiles.len() <= 4 {
                                2
                            } else {
                                3
                            }
                        }
                    };
                    let cols = desired_cols.min(max_fitting_cols).max(1);
                    let tile_w = ((available_w - gap * (cols.saturating_sub(1) as f32))
                        / cols as f32)
                        .clamp(160.0, available_w);

                    let mut events = TileEvents::default();

                    if srv.stage_layout == StageLayout::Focus {
                        let focused_idx = srv
                            .video_tiles
                            .iter()
                            .position(|t| t.focused)
                            .unwrap_or(0);
                        if let Some(tile) = srv.video_tiles.get(focused_idx) {
                            let speaking = speaking_owners
                                .iter()
                                .any(|s| s == &tile.owner_name.to_ascii_lowercase());
                            render_video_tile(
                                ui,
                                theme,
                                tile,
                                available_w,
                                (available_w * 9.0 / 16.0).clamp(
                                    180.0,
                                    if srv.video_tiles.len() > 1 {
                                        (max_tile_h - 160.0).max(180.0)
                                    } else {
                                        max_tile_h
                                    },
                                ),
                                speaking,
                                &mut events,
                            );
                        }
                        if srv.video_tiles.len() > 1 {
                            ui.add_space(10.0);
                            ui.horizontal_wrapped(|ui| {
                                for (i, tile) in srv.video_tiles.iter().enumerate() {
                                    if i == focused_idx {
                                        continue;
                                    }
                                    let speaking = speaking_owners
                                        .iter()
                                        .any(|s| s == &tile.owner_name.to_ascii_lowercase());
                                    render_video_tile(
                                        ui,
                                        theme,
                                        tile,
                                        248.0_f32.min(available_w),
                                        138.0,
                                        speaking,
                                        &mut events,
                                    );
                                }
                            });
                        }
                    } else {
                        let tile_h = (tile_w * 9.0 / 16.0).clamp(150.0, max_tile_h);
                        for row in srv.video_tiles.chunks(cols) {
                            ui.horizontal(|ui| {
                                for tile in row {
                                    let speaking = speaking_owners
                                        .iter()
                                        .any(|s| s == &tile.owner_name.to_ascii_lowercase());
                                    render_video_tile(
                                        ui,
                                        theme,
                                        tile,
                                        tile_w,
                                        tile_h,
                                        speaking,
                                        &mut events,
                                    );
                                }
                            });
                            ui.add_space(gap);
                        }
                    }

                    // Multiview keyboard hint footer (`arctic-stage.css .stage-foot`)
                    if srv.video_tiles.len() > 1 {
                        ui.add_space(4.0);
                        ui.label(
                            egui::RichText::new("Press 1–5 to focus a stream tile")
                                .font(theme.typography.mono_font(10.5))
                                .color(c.text_faint),
                        );
                    }

                    for (id, size) in events.shown {
                        if let Some(tile) = srv.video_tiles.iter_mut().find(|t| t.id == id) {
                            tile.shown = Some(size);
                        }
                    }
                    if let Some((tile_id, watch)) = events.watch {
                        actions.push(UiAction::WatchStream { tile_id, watch });
                    }
                    if let Some(action) = events.hearing {
                        actions.push(UiAction::Voice(action));
                    }
                    if let Some(id) = events.focus {
                        for tile in &mut srv.video_tiles {
                            tile.focused = tile.id == id;
                        }
                        actions.push(UiAction::FocusVideoTile(id));
                    }
                    if let Some((tile_id, quality)) = events.quality {
                        if let Some(tile) = srv.video_tiles.iter_mut().find(|t| t.id == tile_id) {
                            tile.quality = quality;
                        }
                        actions.push(UiAction::SetVideoTileQuality { tile_id, quality });
                    }
                    if let Some(id) = events.audio {
                        for tile in &mut srv.video_tiles {
                            tile.audio_source = tile.id == id;
                        }
                        actions.push(UiAction::SelectStageAudioSource(id));
                    }
                });
        });
}

fn render_video_tile(
    ui: &mut Ui,
    theme: &Theme,
    tile: &VideoTileState,
    width: f32,
    height: f32,
    owner_speaking: bool,
    events: &mut TileEvents,
) {
    let c = &theme.colors;
    let border_stroke = if owner_speaking {
        Stroke::new(2.0, c.accent)
    } else if tile.focused {
        Stroke::new(1.5, c.border_accent)
    } else {
        Stroke::new(1.0, c.border)
    };
    let safe_owner = sanitize_display_text(&tile.owner_name);
    let inner_w = (width - 20.0).max(120.0);
    let inner_h = (height - 20.0).max(96.0);

    let frame = egui::Frame::NONE
        .fill(c.bg_panel)
        .stroke(border_stroke)
        .corner_radius(CornerRadius::same(theme.radius.lg))
        .inner_margin(egui::Margin::same(10))
        .show(ui, |ui| {
            ui.set_min_size(vec2(inner_w, inner_h));
            ui.set_max_size(vec2(inner_w, inner_h));
            let texture = tile_texture(ui.ctx(), tile);
            if let Some(texture) = &texture {
                // Behind the controls, whole and undistorted.
                let area = Rect::from_min_size(ui.max_rect().min, vec2(inner_w, inner_h));
                let size = texture.resolution_vec2();
                let scale = (area.width() / size.x).min(area.height() / size.y);
                let place = Rect::from_center_size(area.center(), size * scale);
                let whole = Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0));
                ui.painter()
                    .image(texture.id(), place, whole, Color32::WHITE);
            }
            ui.vertical(|ui| {
                // Top glass toolbar: kind badge + quality selector + pin/audio actions
                ui.horizontal(|ui| {
                    let kind_txt = match tile.kind {
                        VideoTileKind::Camera => "Camera",
                        VideoTileKind::ScreenShare => "Screen",
                    };
                    badge_pill(ui, theme, kind_txt, BadgeTone::Neutral);
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if tile.watch == StreamWatch::Watching
                            && icon_button_sized(
                                ui,
                                theme,
                                Icon::Close,
                                "Stop watching",
                                vec2(26.0, 26.0),
                                false,
                                false,
                            )
                            .clicked()
                        {
                            events.watch = Some((tile.id.clone(), false));
                        }
                        if inner_w >= 210.0 && tile.qualities && tile.watch.on() {
                            let mut q = tile.quality;
                            egui::ComboBox::from_id_salt(("tile-quality", &tile.id))
                                .selected_text(q.label())
                                .width(92.0)
                                .show_ui(ui, |ui| {
                                    for &opt in StreamQuality::ALL {
                                        if ui.selectable_label(q == opt, opt.label()).clicked() {
                                            q = opt;
                                            events.quality = Some((tile.id.clone(), opt));
                                        }
                                    }
                                });
                        }
                        if tile.kind == VideoTileKind::ScreenShare
                            && tile.watch.on()
                            && icon_button_sized(
                                ui,
                                theme,
                                Icon::Speaker,
                                "Use as stage audio source",
                                vec2(26.0, 26.0),
                                tile.audio_source,
                                false,
                            )
                            .clicked()
                        {
                            // Once more: the sound follows the focus again.
                            events.audio = Some(if tile.audio_source {
                                String::new()
                            } else {
                                tile.id.clone()
                            });
                        }
                        if icon_button_sized(
                            ui,
                            theme,
                            Icon::Pin,
                            "Focus stream tile",
                            vec2(26.0, 26.0),
                            tile.focused,
                            false,
                        )
                        .clicked()
                        {
                            events.focus = Some(tile.id.clone());
                        }
                    });
                });

                // Center stream surface (reserves bottom 32px for `.stage-tag` glass pill)
                let body_h = (ui.available_height() - 32.0).max(20.0);
                let button_h = 32.0;
                ui.allocate_ui(vec2(inner_w, body_h), |ui| {
                    ui.set_min_size(vec2(inner_w, body_h));
                    ui.vertical_centered(|ui| {
                        ui.add_space(((body_h - button_h) / 2.0 - 18.0).max(0.0));
                        let ask = match tile.watch {
                            StreamWatch::Offered => Some(("Watch", true)),
                            StreamWatch::Ended => Some(("Dismiss", false)),
                            _ if tile.retry => Some(("Try again", true)),
                            _ => None,
                        };
                        let text = if tile.watch == StreamWatch::Starting {
                            "Starting…"
                        } else {
                            tile.notice.as_str()
                        };
                        if !text.is_empty() {
                            egui::Frame::NONE
                                .fill(if texture.is_some() {
                                    GLASS_BG
                                } else {
                                    Color32::TRANSPARENT
                                })
                                .corner_radius(CornerRadius::same(theme.radius.sm))
                                .inner_margin(egui::Margin::symmetric(8, 3))
                                .show(ui, |ui| {
                                    ui.label(
                                        egui::RichText::new(sanitize_display_text(text))
                                            .size(theme.typography.sm)
                                            .color(if texture.is_some() {
                                                Color32::WHITE
                                            } else {
                                                c.text_dim
                                            }),
                                    );
                                });
                        }
                        if let Some((label, watch)) = ask
                            && button(ui, theme, label, ButtonVariant::Primary).clicked()
                        {
                            events.watch = Some((tile.id.clone(), watch));
                        }
                    });
                });

                // Bottom-left `.stage-tag` glass pill (`arctic-stage.css`): avatar + LIVE dot + name + audio icon
                egui::Frame::NONE
                    .fill(GLASS_BG)
                    .stroke(Stroke::new(1.0, GLASS_BORDER))
                    .corner_radius(CornerRadius::same(99))
                    .inner_margin(egui::Margin::symmetric(8, 3))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            let (av_r, _) =
                                ui.allocate_exact_size(vec2(20.0, 20.0), Sense::hover());
                            paint_avatar(
                                ui,
                                theme,
                                av_r.center(),
                                9.5,
                                avatar_color_for_key(&safe_owner),
                                &server_initial(&safe_owner),
                                None,
                            );
                            if tile.is_live {
                                let sign = if tile.watch == StreamWatch::Own {
                                    YOU_ARE_LIVE
                                } else {
                                    "LIVE"
                                };
                                badge_pill(ui, theme, sign, BadgeTone::Live);
                            }
                            ui.label(
                                egui::RichText::new(&safe_owner)
                                    .size(theme.typography.sm)
                                    .strong()
                                    .color(Color32::WHITE),
                            );
                            if tile.audio_source {
                                inline_icon(ui, Icon::Speaker, 13.0, c.accent);
                            }
                            let stats = tile.stats_summary();
                            let moving = tile.watch.on() || tile.watch == StreamWatch::Own;
                            if moving && !stats.is_empty() {
                                ui.label(
                                    egui::RichText::new(stats)
                                        .font(theme.typography.mono_font(theme.typography.xs))
                                        .color(Color32::from_gray(210)),
                                );
                            }
                            if tile.watch.on() {
                                share_sound(ui, theme, tile, events);
                            }
                        });
                    });
            });
        });
    let rect = frame.response.rect;
    if ui.is_rect_visible(rect) {
        let size = rect.size() * ui.ctx().pixels_per_point();
        let pixels = |length: f32| length.ceil().clamp(1.0, 16_384.0) as u32;
        let size = [pixels(size.x), pixels(size.y)];
        events.shown.push((tile.id.clone(), size));
    }
}

/// How loud this user hears the sound of a share.
fn share_sound(ui: &mut Ui, theme: &Theme, tile: &VideoTileState, events: &mut TileEvents) {
    let Some(percent) = tile.volume else {
        return;
    };
    let icon = if tile.muted {
        Icon::SpeakerOff
    } else {
        Icon::Headphones
    };
    let tip = "Volume of this screen share";
    let button = icon_button_sized(ui, theme, icon, tip, vec2(22.0, 22.0), false, tile.muted);
    egui::Popup::menu(&button)
        .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
        .show(|ui| {
            let hearing = Hearing {
                percent,
                muted: tile.muted,
            };
            let key = ("share-volume", &tile.owner_uid);
            let (percent, muted) = hearing_controls(ui, key, tip, hearing);
            let unique_id = tile.owner_uid.clone();
            if let Some(percent) = percent {
                events.hearing = Some(VoiceAction::SetShareVolume { unique_id, percent });
            } else if let Some(muted) = muted {
                events.hearing = Some(VoiceAction::SetShareMuted { unique_id, muted });
            }
        });
}

/// Nobody may overlook that a camera or screen is on.
const YOU_ARE_LIVE: &str = "YOU ARE LIVE";

fn render_stage_controls(
    ui: &mut Ui,
    theme: &Theme,
    srv: &mut ServerTabState,
    actions: &mut Vec<UiAction>,
) {
    let c = &theme.colors;
    egui::Frame::NONE
        .inner_margin(egui::Margin::symmetric(16, 8))
        .show(ui, |ui| {
            render_stage_controls_inner(ui, theme, srv, actions, c);
        });
}

fn render_stage_controls_inner(
    ui: &mut Ui,
    theme: &Theme,
    srv: &mut ServerTabState,
    actions: &mut Vec<UiAction>,
    _c: &crate::theme::ColorTokens,
) {
    let (mic_muted, deafened, camera_on, sharing, low_bw) = match &srv.active_call {
        Some(call) => (
            call.mic_muted,
            call.deafened,
            call.camera_on,
            call.screen_sharing,
            call.low_bandwidth,
        ),
        None => (false, false, false, false, false),
    };

    let call = srv.active_call.as_ref();
    let live = call.is_some_and(|c| c.live);
    let camera_free = call.is_some_and(|c| !c.camera_busy);
    let screen_free = call.is_some_and(|c| !c.screen_busy);

    ui.horizontal_wrapped(|ui| {
        if live {
            badge_pill(ui, theme, YOU_ARE_LIVE, BadgeTone::Live);
        }
        if button(
            ui,
            theme,
            if mic_muted { "Unmute" } else { "Mute" },
            if mic_muted {
                ButtonVariant::Danger
            } else {
                ButtonVariant::Secondary
            },
        )
        .clicked()
        {
            if let Some(call) = srv.active_call.as_mut() {
                call.mic_muted = !call.mic_muted;
            }
            actions.push(UiAction::ToggleMicMute);
        }

        if button(
            ui,
            theme,
            if deafened { "Undeafen" } else { "Deafen" },
            if deafened {
                ButtonVariant::Danger
            } else {
                ButtonVariant::Secondary
            },
        )
        .clicked()
        {
            if let Some(call) = srv.active_call.as_mut() {
                call.deafened = !call.deafened;
            }
            actions.push(UiAction::ToggleDeafen);
        }

        if button_enabled(
            ui,
            theme,
            if camera_on { "Camera On" } else { "Camera Off" },
            if camera_on {
                ButtonVariant::Primary
            } else {
                ButtonVariant::Secondary
            },
            camera_free,
        )
        .clicked()
        {
            actions.push(UiAction::ToggleCamera);
        }

        if button_enabled(
            ui,
            theme,
            if sharing {
                "Stop Share"
            } else {
                "Share Screen"
            },
            if sharing {
                ButtonVariant::Primary
            } else {
                ButtonVariant::Secondary
            },
            screen_free,
        )
        .clicked()
        {
            actions.push(UiAction::ToggleScreenShare);
        }

        if button(
            ui,
            theme,
            if low_bw {
                "Low Bandwidth: On"
            } else {
                "Low Bandwidth"
            },
            if low_bw {
                ButtonVariant::Primary
            } else {
                ButtonVariant::Ghost
            },
        )
        .clicked()
        {
            if let Some(call) = srv.active_call.as_mut() {
                call.low_bandwidth = !call.low_bandwidth;
            }
            actions.push(UiAction::ToggleLowBandwidth);
        }

        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if button(ui, theme, "Leave Voice", ButtonVariant::Danger).clicked() {
                actions.push(UiAction::DisconnectVoice);
            }
        });
    });
}
