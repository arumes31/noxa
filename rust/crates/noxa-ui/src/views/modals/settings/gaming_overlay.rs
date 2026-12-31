//! Settings page: gaming overlay with preview, 3x3 anchor grid, game HUD
//! safe-zone avoidance (`overlay-zones.js`), monitor selection, and live preview.

use egui::{
    Align2, Color32, CornerRadius, CursorIcon, Rect, Sense, Stroke, StrokeKind, Ui, WidgetInfo,
    accesskit::Role, pos2, vec2,
};

use super::{SETTINGS_FEATURES, labeled_slider, setting_row, setting_row_gated};
use crate::model::{UiAction, UiState, sanitize_display_text};
use crate::theme::{Theme, parse_hex_color, rgb};
use crate::widgets::{ButtonVariant, button, dropdown, text_input_with_width, toggle_switch};

/// Supported game HUD safe-zone presets (`OPT-100`, `overlay-zones.js`).
const GAME_UI_PRESETS: &[&str] = &["none", "mmo", "shooter", "moba"];

/// Curated own-speaker color swatches (`gaming-overlay-settings.js`).
const OWN_COLOR_SWATCHES: &[(&str, &str)] = &[
    ("#43c798", "Mint (#43c798)"),
    ("#34d9ef", "Cyan (#34d9ef)"),
    ("#7aa2ff", "Indigo (#7aa2ff)"),
    ("#f2c078", "Amber (#f2c078)"),
    ("#f07178", "Coral (#f07178)"),
];

#[derive(Clone, Copy)]
struct AnchorSlot {
    position: &'static str,
    label: &'static str,
    tip: &'static str,
    x: i32,
    y: i32,
}

/// The eight perimeter anchors of the 3x3 picker (`OVERLAY_ANCHORS` in `overlay-zones.js`).
const ANCHOR_SLOTS: [AnchorSlot; 8] = [
    AnchorSlot {
        position: "top-left",
        label: "Top Left",
        tip: "Anchor overlay top left",
        x: 0,
        y: 0,
    },
    AnchorSlot {
        position: "custom",
        label: "Top Center",
        tip: "Anchor overlay top center",
        x: 50,
        y: 0,
    },
    AnchorSlot {
        position: "top-right",
        label: "Top Right",
        tip: "Anchor overlay top right",
        x: 100,
        y: 0,
    },
    AnchorSlot {
        position: "center-left",
        label: "Center Left",
        tip: "Anchor overlay center left",
        x: 0,
        y: 45,
    },
    AnchorSlot {
        position: "custom",
        label: "Center Right",
        tip: "Anchor overlay center right",
        x: 100,
        y: 50,
    },
    AnchorSlot {
        position: "bottom-left",
        label: "Bottom Left",
        tip: "Anchor overlay bottom left",
        x: 0,
        y: 100,
    },
    AnchorSlot {
        position: "custom",
        label: "Bottom Center",
        tip: "Anchor overlay bottom center",
        x: 50,
        y: 100,
    },
    AnchorSlot {
        position: "bottom-right",
        label: "Bottom Right",
        tip: "Anchor overlay bottom right",
        x: 100,
        y: 100,
    },
];

#[derive(Clone, Copy)]
struct HudZone {
    label: &'static str,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
}

fn preset_zones(preset: &str) -> &'static [HudZone] {
    match preset {
        "mmo" => &[
            HudZone {
                label: "UNIT FRAMES",
                x: 0.0,
                y: 0.0,
                w: 32.0,
                h: 12.0,
            },
            HudZone {
                label: "MAP",
                x: 86.0,
                y: 0.0,
                w: 14.0,
                h: 24.0,
            },
            HudZone {
                label: "GAME CHAT",
                x: 0.0,
                y: 70.0,
                w: 30.0,
                h: 30.0,
            },
            HudZone {
                label: "ACTION BARS",
                x: 31.0,
                y: 90.0,
                w: 38.0,
                h: 10.0,
            },
        ],
        "shooter" => &[
            HudZone {
                label: "MINIMAP",
                x: 0.0,
                y: 0.0,
                w: 18.0,
                h: 24.0,
            },
            HudZone {
                label: "KILL FEED",
                x: 76.0,
                y: 0.0,
                w: 24.0,
                h: 18.0,
            },
            HudZone {
                label: "HEALTH",
                x: 0.0,
                y: 86.0,
                w: 26.0,
                h: 14.0,
            },
            HudZone {
                label: "AMMO",
                x: 76.0,
                y: 84.0,
                w: 24.0,
                h: 16.0,
            },
        ],
        "moba" => &[
            HudZone {
                label: "SCOREBOARD",
                x: 34.0,
                y: 0.0,
                w: 32.0,
                h: 8.0,
            },
            HudZone {
                label: "GAME CHAT",
                x: 0.0,
                y: 62.0,
                w: 26.0,
                h: 24.0,
            },
            HudZone {
                label: "ABILITIES",
                x: 30.0,
                y: 84.0,
                w: 40.0,
                h: 16.0,
            },
            HudZone {
                label: "MAP",
                x: 80.0,
                y: 70.0,
                w: 20.0,
                h: 30.0,
            },
        ],
        _ => &[],
    }
}

fn game_ui_preset_label(preset: &str) -> &'static str {
    match preset {
        "mmo" => "MMO (unit frames, map, chat, bars)",
        "shooter" => "Shooter (minimap, kill feed, health, ammo)",
        "moba" => "MOBA (scoreboard, chat, abilities, map)",
        _ => "None",
    }
}

fn game_ui_preset_short_name(preset: &str) -> &'static str {
    match preset {
        "mmo" => "MMO",
        "shooter" => "Shooter",
        "moba" => "MOBA",
        _ => "None",
    }
}

/// Percentage footprint `(w, h)` of the overlay on the logical `960x540` preview
/// (`nominalOverlayBox` in `overlay-zones.js`).
fn nominal_overlay_box(scale: i32, speakers: usize) -> (f32, f32) {
    let factor = (scale.clamp(75, 200) as f32) / 100.0;
    let rows = speakers.max(1) as f32;
    let w = ((88.0 + 6.0 * 24.0) * factor / 960.0 * 100.0).min(100.0);
    let h = ((184.0 + (rows - 1.0) * 72.0) * factor / 540.0 * 100.0).min(100.0);
    (w, h)
}

/// Percentage rectangle `(x, y, w, h)` for a placement (`placementRect` in `overlay-zones.js`).
fn placement_rect(position: &str, gx: i32, gy: i32, (w, h): (f32, f32)) -> (f32, f32, f32, f32) {
    let pos = if position.is_empty() {
        "center-left"
    } else {
        position
    };
    let mut x = 100.0 - w;
    let mut y = 0.0;
    if pos.ends_with("left") {
        x = 0.0;
    }
    if pos.starts_with("bottom") {
        y = 100.0 - h;
    }
    if pos == "center-left" {
        y = 45.0 - h * 0.5;
    }
    if pos == "custom" {
        x = (100.0 - w) * (gx.clamp(0, 100) as f32) / 100.0;
        y = (100.0 - h) * (gy.clamp(0, 100) as f32) / 100.0;
    }
    (x.max(0.0), y.max(0.0), w, h)
}

fn rects_overlap(a: (f32, f32, f32, f32), b: HudZone) -> bool {
    a.0 < b.x + b.w && b.x < a.0 + a.2 && a.1 < b.y + b.h && b.y < a.1 + a.3
}

fn zones_hit(rect: (f32, f32, f32, f32), zones: &[HudZone]) -> Vec<&'static str> {
    zones
        .iter()
        .filter(|z| rects_overlap(rect, **z))
        .map(|z| z.label)
        .collect()
}

fn nearest_free_anchor(
    position: &str,
    gx: i32,
    gy: i32,
    preset: &str,
    box_wh: (f32, f32),
) -> Option<usize> {
    let zones = preset_zones(preset);
    let from = placement_rect(position, gx, gy, box_wh);
    let (fx, fy) = (from.0 + from.2 * 0.5, from.1 + from.3 * 0.5);
    let mut best: Option<(usize, f32)> = None;
    for (idx, slot) in ANCHOR_SLOTS.iter().enumerate() {
        let rect = placement_rect(slot.position, slot.x, slot.y, box_wh);
        if !zones_hit(rect, zones).is_empty() {
            continue;
        }
        let (ax, ay) = (rect.0 + rect.2 * 0.5, rect.1 + rect.3 * 0.5);
        let dist = (ax - fx).powi(2) + (ay - fy).powi(2);
        if best.is_none_or(|(_, best_d)| dist < best_d) {
            best = Some((idx, dist));
        }
    }
    best.map(|(idx, _)| idx)
}

/// Enforces `gaming_overlay_avoid_zones` by snapping an overlapping placement
/// to the nearest unblocked anchor (`gaming-overlay-settings.js`).
fn snap_out_of_hud_zones(s: &mut noxa_client::Settings, notice: &mut Option<String>) {
    if !s.gaming_overlay_avoid_zones {
        *notice = None;
        return;
    }
    let zones = preset_zones(&s.gaming_overlay_game_ui);
    if zones.is_empty() {
        *notice = None;
        return;
    }
    let speakers = if s.gaming_overlay_only_speaking { 2 } else { 3 };
    let box_wh = nominal_overlay_box(s.gaming_overlay_scale, speakers);
    let cur_rect = placement_rect(
        &s.gaming_overlay_position,
        s.gaming_overlay_x,
        s.gaming_overlay_y,
        box_wh,
    );
    if zones_hit(cur_rect, zones).is_empty() {
        *notice = None;
        return;
    }
    if let Some(idx) = nearest_free_anchor(
        &s.gaming_overlay_position,
        s.gaming_overlay_x,
        s.gaming_overlay_y,
        &s.gaming_overlay_game_ui,
        box_wh,
    ) {
        let slot = ANCHOR_SLOTS[idx];
        s.gaming_overlay_position = slot.position.to_owned();
        if slot.position == "custom" {
            s.gaming_overlay_x = slot.x;
            s.gaming_overlay_y = slot.y;
        }
        *notice = Some(format!(
            "Moved to {} to avoid {} HUD zones.",
            slot.label,
            game_ui_preset_short_name(&s.gaming_overlay_game_ui)
        ));
    } else {
        *notice = Some(format!(
            "All anchors overlap {} HUD zones at this scale.",
            game_ui_preset_short_name(&s.gaming_overlay_game_ui)
        ));
    }
}

/// Resets the settings owned by this page to their defaults.
pub(super) fn reset_defaults(s: &mut noxa_client::Settings, def: noxa_client::Settings) {
    s.gaming_overlay = def.gaming_overlay;
    s.gaming_overlay_monitor = def.gaming_overlay_monitor;
    s.gaming_overlay_position = def.gaming_overlay_position;
    s.gaming_overlay_x = def.gaming_overlay_x;
    s.gaming_overlay_y = def.gaming_overlay_y;
    s.gaming_overlay_animate = def.gaming_overlay_animate;
    s.gaming_overlay_self_color = def.gaming_overlay_self_color;
    s.gaming_overlay_blue_start = def.gaming_overlay_blue_start;
    s.gaming_overlay_blue_end = def.gaming_overlay_blue_end;
    s.gaming_overlay_scale = def.gaming_overlay_scale;
    s.gaming_overlay_opacity = def.gaming_overlay_opacity;
    s.gaming_overlay_only_speaking = def.gaming_overlay_only_speaking;
    s.gaming_overlay_game_ui = def.gaming_overlay_game_ui;
    s.gaming_overlay_avoid_zones = def.gaming_overlay_avoid_zones;
    s.gaming_overlay_chat_peek = def.gaming_overlay_chat_peek;
    s.gaming_overlay_auto_hide = def.gaming_overlay_auto_hide;
}

pub(super) fn render(ui: &mut Ui, theme: &Theme, state: &mut UiState, actions: &mut Vec<UiAction>) {
    let draft = &mut state.settings_draft;
    let overlay_available = draft.overlay_available;
    let overlay_monitors = draft.overlay_monitors.clone();
    let s = &mut draft.settings;

    // 16:9 Gaming Overlay visual preview + clickable 3x3 anchor grid (`arctic-settings.css .ovl-layout`)
    render_gaming_overlay_preview_and_anchors(
        ui,
        theme,
        s,
        &mut draft.dirty,
        &mut draft.overlay_placement_notice,
        overlay_available,
        actions,
    );
    ui.add_space(10.0);
    setting_row(
        ui,
        theme,
        "Enable gaming overlay",
        "Show active voice roster over fullscreen games.",
        |ui| {
            if toggle_switch(ui, theme, &mut s.gaming_overlay, "Enable gaming overlay").changed() {
                draft.dirty = true;
            }
        },
    );
    setting_row(
        ui,
        theme,
        "Overlay monitor",
        "Display where the native fullscreen overlay is positioned.",
        |ui| {
            let saved_in_list = s.gaming_overlay_monitor.is_empty()
                || overlay_monitors
                    .iter()
                    .any(|(id, _)| id == &s.gaming_overlay_monitor);
            let selected_label = if s.gaming_overlay_monitor.is_empty() {
                "Primary monitor".to_owned()
            } else {
                overlay_monitors
                    .iter()
                    .find(|(id, _)| id == &s.gaming_overlay_monitor)
                    .map(|(_, label)| sanitize_display_text(label))
                    .unwrap_or_else(|| {
                        format!(
                            "{} (disconnected)",
                            sanitize_display_text(&s.gaming_overlay_monitor)
                        )
                    })
            };
            egui::ComboBox::from_id_salt("set-overlay-monitor")
                .selected_text(selected_label)
                .width(210.0)
                .show_ui(ui, |ui| {
                    if ui
                        .selectable_label(s.gaming_overlay_monitor.is_empty(), "Primary monitor")
                        .clicked()
                        && !s.gaming_overlay_monitor.is_empty()
                    {
                        s.gaming_overlay_monitor.clear();
                        draft.dirty = true;
                    }
                    if !saved_in_list {
                        let disconnected_label = format!(
                            "{} (disconnected)",
                            sanitize_display_text(&s.gaming_overlay_monitor)
                        );
                        let _ = ui.selectable_label(true, disconnected_label);
                    }
                    for (id, label) in &overlay_monitors {
                        let is_sel = s.gaming_overlay_monitor == *id;
                        if ui
                            .selectable_label(is_sel, sanitize_display_text(label))
                            .clicked()
                            && !is_sel
                        {
                            s.gaming_overlay_monitor = id.clone();
                            draft.dirty = true;
                        }
                    }
                });
        },
    );
    setting_row(
        ui,
        theme,
        "Animate overlay speakers",
        "Respects reduced motion.",
        |ui| {
            if toggle_switch(
                ui,
                theme,
                &mut s.gaming_overlay_animate,
                "Animate overlay speakers",
            )
            .changed()
            {
                draft.dirty = true;
            }
        },
    );
    setting_row(
        ui,
        theme,
        "Overlay scale (%)",
        "Resize the HUD roster (75-200%).",
        |ui| {
            if labeled_slider(
                ui,
                &mut s.gaming_overlay_scale,
                75..=200,
                "Overlay scale",
                Some("%"),
            )
            .changed()
            {
                snap_out_of_hud_zones(s, &mut draft.overlay_placement_notice);
                draft.dirty = true;
            }
        },
    );
    setting_row(
        ui,
        theme,
        "Overlay opacity (%)",
        "Transparency of HUD cards (20-100%).",
        |ui| {
            if labeled_slider(
                ui,
                &mut s.gaming_overlay_opacity,
                20..=100,
                "Overlay opacity",
                Some("%"),
            )
            .changed()
            {
                draft.dirty = true;
            }
        },
    );
    setting_row(
        ui,
        theme,
        "Own speaker color (#RRGGBB)",
        "Accent badge color used for your own voice row in the gaming overlay.",
        |ui| {
            let c = &theme.colors;
            ui.with_layout(egui::Layout::top_down(egui::Align::Max), |ui| {
                ui.horizontal(|ui| {
                    for &(hex, label) in OWN_COLOR_SWATCHES {
                        let col = parse_hex_color(hex).unwrap_or(rgb(0x43c798));
                        let active = s.gaming_overlay_self_color.eq_ignore_ascii_case(hex);
                        let (sw, resp) = ui.allocate_exact_size(vec2(18.0, 18.0), Sense::click());
                        resp.widget_info(|| {
                            WidgetInfo::selected(Role::Button, true, active, label)
                        });
                        if ui.is_rect_visible(sw) {
                            ui.painter().rect(
                                sw,
                                CornerRadius::same(9),
                                col,
                                if active {
                                    Stroke::new(2.0, Color32::WHITE)
                                } else {
                                    c.border_stroke()
                                },
                                StrokeKind::Inside,
                            );
                        }
                        if resp
                            .on_hover_cursor(CursorIcon::PointingHand)
                            .on_hover_text(format!("Set own speaker color to {label}"))
                            .clicked()
                        {
                            s.gaming_overlay_self_color = hex.to_owned();
                            draft.dirty = true;
                        }
                    }
                    if text_input_with_width(
                        ui,
                        theme,
                        "set-overlay-self-color",
                        &mut s.gaming_overlay_self_color,
                        "#43c798",
                        false,
                        "Own speaker color hex",
                        104.0,
                    )
                    .changed()
                    {
                        draft.dirty = true;
                    }
                });
                let trimmed = s.gaming_overlay_self_color.trim();
                if !trimmed.is_empty() && !noxa_client::valid_overlay_color(trimmed) {
                    ui.label(
                        egui::RichText::new("Use #RRGGBB format (e.g. #43c798)")
                            .size(theme.typography.xs)
                            .color(c.danger),
                    );
                }
            });
        },
    );
    setting_row(
        ui,
        theme,
        "Peer speaker hue range",
        "Blue hue span assigned to other speakers (180-220 start, 200-240 end).",
        |ui| {
            ui.vertical(|ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        egui::RichText::new("Start")
                            .size(theme.typography.xs)
                            .color(theme.colors.text_dim),
                    );
                    if labeled_slider(
                        ui,
                        &mut s.gaming_overlay_blue_start,
                        180..=220,
                        "Peer blue hue start",
                        Some("°"),
                    )
                    .changed()
                    {
                        if s.gaming_overlay_blue_end < s.gaming_overlay_blue_start + 20 {
                            s.gaming_overlay_blue_end = (s.gaming_overlay_blue_start + 20).min(240);
                        }
                        draft.dirty = true;
                    }
                });
                ui.horizontal(|ui| {
                    ui.label(
                        egui::RichText::new("End")
                            .size(theme.typography.xs)
                            .color(theme.colors.text_dim),
                    );
                    if labeled_slider(
                        ui,
                        &mut s.gaming_overlay_blue_end,
                        200..=240,
                        "Peer blue hue end",
                        Some("°"),
                    )
                    .changed()
                    {
                        if s.gaming_overlay_blue_start > s.gaming_overlay_blue_end - 20 {
                            s.gaming_overlay_blue_start = (s.gaming_overlay_blue_end - 20).max(180);
                        }
                        draft.dirty = true;
                    }
                });
            });
        },
    );
    setting_row_gated(
        ui,
        theme,
        "Game UI safe-zone preset",
        "Highlight common HUD corners and keep the anchor picker away from minimaps or bars.",
        SETTINGS_FEATURES.overlay_safe_zones,
        |ui| {
            let mut preset = match s.gaming_overlay_game_ui.as_str() {
                "mmo" => "mmo",
                "shooter" => "shooter",
                "moba" => "moba",
                _ => "none",
            };
            if dropdown(
                ui,
                theme,
                "set-overlay-game-ui",
                &mut preset,
                GAME_UI_PRESETS,
                game_ui_preset_label,
            ) {
                s.gaming_overlay_game_ui = preset.to_owned();
                snap_out_of_hud_zones(s, &mut draft.overlay_placement_notice);
                draft.dirty = true;
            }
        },
    );
    setting_row(
        ui,
        theme,
        "Only show speaking members",
        "Hide silent peers from the overlay.",
        |ui| {
            if toggle_switch(
                ui,
                theme,
                &mut s.gaming_overlay_only_speaking,
                "Only show speaking members",
            )
            .changed()
            {
                snap_out_of_hud_zones(s, &mut draft.overlay_placement_notice);
                draft.dirty = true;
            }
        },
    );
    setting_row_gated(
        ui,
        theme,
        "Avoid HUD safe zones",
        "Block overlapping anchors and snap placement out of selected game UI zones.",
        SETTINGS_FEATURES.overlay_safe_zones,
        |ui| {
            if toggle_switch(
                ui,
                theme,
                &mut s.gaming_overlay_avoid_zones,
                "Avoid game UI zones",
            )
            .changed()
            {
                snap_out_of_hud_zones(s, &mut draft.overlay_placement_notice);
                draft.dirty = true;
            }
        },
    );
    setting_row_gated(
        ui,
        theme,
        "Chat peek in overlay",
        "Briefly display incoming messages inside the game overlay.",
        SETTINGS_FEATURES.overlay_chat_peek,
        |ui| {
            if toggle_switch(
                ui,
                theme,
                &mut s.gaming_overlay_chat_peek,
                "Gaming overlay chat peek",
            )
            .changed()
            {
                draft.dirty = true;
            }
        },
    );
    setting_row(
        ui,
        theme,
        "Auto-hide when silent",
        "Fade the overlay out while nobody is speaking.",
        |ui| {
            if toggle_switch(
                ui,
                theme,
                &mut s.gaming_overlay_auto_hide,
                "Gaming overlay auto hide",
            )
            .changed()
            {
                draft.dirty = true;
            }
        },
    );
}

fn render_gaming_overlay_preview_and_anchors(
    ui: &mut Ui,
    theme: &Theme,
    s: &mut noxa_client::Settings,
    dirty: &mut bool,
    notice: &mut Option<String>,
    overlay_available: bool,
    actions: &mut Vec<UiAction>,
) {
    let c = &theme.colors;
    let current_pos = if s.gaming_overlay_position.is_empty() {
        "center-left".to_owned()
    } else {
        s.gaming_overlay_position.clone()
    };
    let cur_x = s.gaming_overlay_x;
    let cur_y = s.gaming_overlay_y;
    let slot_matches = |slot: AnchorSlot| -> bool {
        if slot.position == "custom" {
            current_pos == "custom" && cur_x == slot.x && cur_y == slot.y
        } else {
            current_pos == slot.position
        }
    };
    let zones = preset_zones(&s.gaming_overlay_game_ui);
    let speakers = if s.gaming_overlay_only_speaking { 2 } else { 3 };
    let box_wh = nominal_overlay_box(s.gaming_overlay_scale, speakers);

    egui::Frame::NONE
        .fill(c.bg_panel)
        .stroke(c.border_stroke())
        .corner_radius(CornerRadius::same(theme.radius.lg))
        .inner_margin(egui::Margin::same(12))
        .show(ui, |ui| {
            ui.horizontal_top(|ui| {
                // 16:9 visual preview canvas (`arctic-settings.css .ovl-stage`)
                let stage_w = (ui.available_width() - 188.0).clamp(220.0, 440.0);
                let stage_h = (stage_w * 9.0 / 16.0).clamp(124.0, 220.0);
                let (stage_r, _) = ui.allocate_exact_size(vec2(stage_w, stage_h), Sense::hover());
                if ui.is_rect_visible(stage_r) {
                    ui.painter().rect(
                        stage_r,
                        CornerRadius::same(10),
                        rgb(0x0b1a2c),
                        c.border_stroke(),
                        StrokeKind::Inside,
                    );
                    // Subtle game-scene horizon bands
                    let horizon_y = stage_r.top() + stage_r.height() * 0.62;
                    ui.painter().rect_filled(
                        Rect::from_min_max(
                            pos2(stage_r.left() + 1.0, horizon_y),
                            stage_r.max - vec2(1.0, 1.0),
                        ),
                        CornerRadius {
                            nw: 0,
                            ne: 0,
                            sw: 9,
                            se: 9,
                        },
                        rgb(0x081320),
                    );
                    let alloc_w = stage_r.width().max(1.0);
                    let alloc_h = stage_r.height().max(1.0);
                    // Safe-zone overlays driven by the selected Game UI preset (`overlay-zones.js`)
                    for z in zones {
                        let zr = Rect::from_min_size(
                            pos2(
                                stage_r.left() + alloc_w * (z.x / 100.0),
                                stage_r.top() + alloc_h * (z.y / 100.0),
                            ),
                            vec2(alloc_w * (z.w / 100.0), alloc_h * (z.h / 100.0)),
                        );
                        let fill_alpha = if s.gaming_overlay_avoid_zones {
                            0.20
                        } else {
                            0.09
                        };
                        let stroke_alpha = if s.gaming_overlay_avoid_zones {
                            0.78
                        } else {
                            0.35
                        };
                        ui.painter().rect(
                            zr,
                            CornerRadius::same(4),
                            c.danger.gamma_multiply(fill_alpha),
                            Stroke::new(1.0, c.danger.gamma_multiply(stroke_alpha)),
                            StrokeKind::Inside,
                        );
                        ui.painter().text(
                            zr.center(),
                            Align2::CENTER_CENTER,
                            z.label,
                            theme.typography.bold_font(8.0),
                            Color32::WHITE.gamma_multiply(if s.gaming_overlay_avoid_zones {
                                0.92
                            } else {
                                0.55
                            }),
                        );
                    }

                    // Active overlay sample badge positioned at the exact percentage
                    // footprint used by `zones_hit` / `nearest_free_anchor` so the
                    // visual preview never disagrees with HUD safe-zone enforcement.
                    // Derive dimensions from `stage_r.width()` / `stage_r.height()`
                    // so grid-rounded allocations never make `clamp(min, max)` panic.
                    let (px_pct, py_pct, pw_pct, ph_pct) =
                        placement_rect(&current_pos, cur_x, cur_y, box_wh);
                    let opacity = (s.gaming_overlay_opacity.clamp(20, 100) as f32) / 100.0;
                    let pill_w = (alloc_w * (pw_pct / 100.0)).clamp(1.0, alloc_w);
                    let pill_h = (alloc_h * (ph_pct / 100.0)).clamp(1.0, alloc_h);
                    let max_x = (stage_r.right() - pill_w).max(stage_r.left());
                    let max_y = (stage_r.bottom() - pill_h).max(stage_r.top());
                    let px =
                        (stage_r.left() + alloc_w * (px_pct / 100.0)).clamp(stage_r.left(), max_x);
                    let py =
                        (stage_r.top() + alloc_h * (py_pct / 100.0)).clamp(stage_r.top(), max_y);
                    let pill_r = Rect::from_min_size(pos2(px, py), vec2(pill_w, pill_h));
                    let self_accent =
                        parse_hex_color(&s.gaming_overlay_self_color).unwrap_or(c.accent);
                    ui.painter().rect(
                        pill_r,
                        CornerRadius::same(7),
                        rgb(0x0c1724).gamma_multiply(opacity),
                        Stroke::new(1.2, self_accent.gamma_multiply(opacity)),
                        StrokeKind::Inside,
                    );
                    let content_painter = ui.painter().with_clip_rect(pill_r.shrink(2.0));
                    let row1_y = if s.gaming_overlay_only_speaking {
                        pill_r.center().y
                    } else {
                        (pill_r.top() + 13.0).min(pill_r.top() + pill_r.height() * 0.34)
                    };
                    content_painter.circle_filled(
                        pos2(pill_r.left() + 12.0, row1_y),
                        4.0,
                        self_accent.gamma_multiply(opacity),
                    );
                    content_painter.text(
                        pos2(pill_r.left() + 22.0, row1_y),
                        Align2::LEFT_CENTER,
                        "Speaking",
                        theme.typography.semibold_font(10.5),
                        Color32::WHITE.gamma_multiply(opacity),
                    );
                    if !s.gaming_overlay_only_speaking {
                        let row2_y = (row1_y + 15.0).min(pill_r.bottom() - 8.0);
                        content_painter.circle_filled(
                            pos2(pill_r.left() + 12.0, row2_y),
                            3.5,
                            c.text_faint.gamma_multiply(opacity),
                        );
                        content_painter.text(
                            pos2(pill_r.left() + 22.0, row2_y),
                            Align2::LEFT_CENTER,
                            "Quiet",
                            theme.typography.body_font(9.5),
                            c.text_dim.gamma_multiply(opacity),
                        );
                    }
                }

                ui.add_space(12.0);

                // Clickable 3x3 anchor grid (`arctic-settings.css .ovl-anchor-grid`)
                ui.vertical(|ui| {
                    ui.label(
                        egui::RichText::new("Overlay Anchor")
                            .font(theme.typography.semibold_font(theme.typography.sm))
                            .color(c.text),
                    );
                    let friendly = ANCHOR_SLOTS
                        .iter()
                        .copied()
                        .find(|&slot| slot_matches(slot))
                        .map(|slot| slot.label)
                        .unwrap_or("Custom");
                    ui.label(
                        egui::RichText::new(friendly)
                            .size(theme.typography.xs)
                            .color(c.accent),
                    );
                    ui.add_space(6.0);

                    let grid_indices: [[Option<usize>; 3]; 3] = [
                        [Some(0), Some(1), Some(2)],
                        [Some(3), None, Some(4)],
                        [Some(5), Some(6), Some(7)],
                    ];
                    egui::Frame::NONE
                        .fill(c.bg)
                        .stroke(c.border_stroke())
                        .corner_radius(CornerRadius::same(8))
                        .inner_margin(egui::Margin::same(6))
                        .show(ui, |ui| {
                            for row in grid_indices {
                                ui.horizontal(|ui| {
                                    ui.spacing_mut().item_spacing = vec2(4.0, 4.0);
                                    for cell in row {
                                        if let Some(slot_idx) = cell {
                                            let slot = ANCHOR_SLOTS[slot_idx];
                                            let selected = slot_matches(slot);
                                            let blocked_by = if s.gaming_overlay_avoid_zones {
                                                let ar = placement_rect(
                                                    slot.position,
                                                    slot.x,
                                                    slot.y,
                                                    box_wh,
                                                );
                                                zones_hit(ar, zones)
                                            } else {
                                                Vec::new()
                                            };
                                            let blocked = !blocked_by.is_empty();
                                            let (r, resp) = ui.allocate_exact_size(
                                                vec2(34.0, 24.0),
                                                if blocked {
                                                    Sense::hover()
                                                } else {
                                                    Sense::click()
                                                },
                                            );
                                            resp.widget_info(|| {
                                                WidgetInfo::selected(
                                                    Role::RadioButton,
                                                    !blocked,
                                                    selected,
                                                    slot.tip,
                                                )
                                            });
                                            if ui.is_rect_visible(r) {
                                                let fill = if selected {
                                                    c.accent
                                                } else if blocked {
                                                    c.danger.gamma_multiply(0.18)
                                                } else if resp.hovered() {
                                                    c.bg_hover
                                                } else {
                                                    c.bg_panel
                                                };
                                                let stroke = if selected {
                                                    Stroke::NONE
                                                } else if blocked {
                                                    Stroke::new(1.0, c.danger.gamma_multiply(0.55))
                                                } else {
                                                    c.border_stroke()
                                                };
                                                ui.painter().rect(
                                                    r,
                                                    CornerRadius::same(4),
                                                    fill,
                                                    stroke,
                                                    StrokeKind::Inside,
                                                );
                                                if resp.has_focus() {
                                                    ui.painter().rect_stroke(
                                                        r.shrink(1.0),
                                                        CornerRadius::same(4),
                                                        Stroke::new(2.0, c.border_accent),
                                                        StrokeKind::Inside,
                                                    );
                                                }
                                            }
                                            let tip_text = if blocked {
                                                format!(
                                                    "{} — blocked by {}",
                                                    slot.tip,
                                                    blocked_by.join(", ")
                                                )
                                            } else {
                                                slot.tip.to_owned()
                                            };
                                            let resp = if blocked {
                                                resp.on_hover_text(tip_text)
                                            } else {
                                                resp.on_hover_cursor(CursorIcon::PointingHand)
                                                    .on_hover_text(tip_text)
                                            };
                                            if !blocked && resp.clicked() {
                                                s.gaming_overlay_position =
                                                    slot.position.to_owned();
                                                if slot.position == "custom" {
                                                    s.gaming_overlay_x = slot.x;
                                                    s.gaming_overlay_y = slot.y;
                                                }
                                                *notice = None;
                                                *dirty = true;
                                            }
                                        } else {
                                            let (r, _) = ui.allocate_exact_size(
                                                vec2(34.0, 24.0),
                                                Sense::hover(),
                                            );
                                            ui.painter().rect_stroke(
                                                r.shrink(2.0),
                                                CornerRadius::same(4),
                                                Stroke::new(1.0, c.border.gamma_multiply(0.45)),
                                                StrokeKind::Inside,
                                            );
                                        }
                                    }
                                });
                            }
                        });
                    ui.add_space(6.0);
                    if button(ui, theme, "Preview Overlay", ButtonVariant::Secondary).clicked() {
                        actions.push(UiAction::PreviewGamingOverlay(Box::new(s.clone())));
                    }
                });
            });
            if let Some(msg) = notice.as_deref() {
                ui.add_space(6.0);
                ui.label(
                    egui::RichText::new(msg)
                        .size(theme.typography.xs)
                        .color(c.accent),
                );
            }
            if !overlay_available {
                ui.add_space(4.0);
                ui.label(
                    egui::RichText::new(
                        "Native fullscreen overlay rendering is only available on Windows.",
                    )
                    .size(theme.typography.xs)
                    .color(c.text_faint),
                );
            }
        });
}
