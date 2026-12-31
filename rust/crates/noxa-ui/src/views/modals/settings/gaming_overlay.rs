//! Settings page: gaming overlay with preview and anchor grid.

use egui::{
    Align2, Color32, CornerRadius, CursorIcon, Rect, Sense, Stroke, StrokeKind, Ui, WidgetInfo,
    accesskit::Role, pos2, vec2,
};

use super::{SETTINGS_FEATURES, labeled_slider, setting_row, setting_row_gated};
use crate::model::UiState;
use crate::theme::{Theme, parse_hex_color, rgb};
use crate::widgets::{dropdown, text_input_with_width, toggle_switch};

/// Supported game HUD safe-zone presets (`OPT-100`).
const GAME_UI_PRESETS: &[&str] = &["none", "mmo", "shooter", "moba"];

fn game_ui_preset_label(preset: &str) -> &'static str {
    match preset {
        "mmo" => "MMO (bottom-right map & bars)",
        "shooter" => "Shooter (bottom corners & top-left)",
        "moba" => "MOBA (bottom-right minimap)",
        _ => "None (generic minimap corner)",
    }
}

/// Resets the settings owned by this page to their defaults.
pub(super) fn reset_defaults(s: &mut noxa_client::Settings, def: noxa_client::Settings) {
    s.gaming_overlay = def.gaming_overlay;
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

pub(super) fn render(ui: &mut Ui, theme: &Theme, state: &mut UiState) {
    let draft = &mut state.settings_draft;
    let s = &mut draft.settings;

    // 16:9 Gaming Overlay visual preview + clickable 3x3 anchor grid (`arctic-settings.css .ovl-layout`)
    render_gaming_overlay_preview_and_anchors(ui, theme, s, &mut draft.dirty);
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
                    let preview_col =
                        parse_hex_color(&s.gaming_overlay_self_color).unwrap_or(rgb(0x43c798));
                    let (sw, _) = ui.allocate_exact_size(vec2(18.0, 18.0), Sense::hover());
                    if ui.is_rect_visible(sw) {
                        ui.painter().rect(
                            sw,
                            CornerRadius::same(9),
                            preview_col,
                            c.border_stroke(),
                            StrokeKind::Inside,
                        );
                    }
                    if text_input_with_width(
                        ui,
                        theme,
                        "set-overlay-self-color",
                        &mut s.gaming_overlay_self_color,
                        "#43c798",
                        false,
                        "Own speaker color hex",
                        120.0,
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
        "Highlight common HUD corners to avoid overlapping minimaps or health bars.",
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
                draft.dirty = true;
            }
        },
    );
    setting_row_gated(
        ui,
        theme,
        "Avoid HUD safe zones",
        "Keep away from minimap and ammo corners.",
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
) {
    let c = &theme.colors;
    let current_pos = if s.gaming_overlay_position.is_empty() {
        "center-left".to_owned()
    } else {
        s.gaming_overlay_position.clone()
    };
    // Maps each 3x3 perimeter slot to a validated `Settings::gaming_overlay_position`
    // (`center-left`, `top-left`, `top-right`, `bottom-left`, `bottom-right`, or `custom` + x/y).
    let anchor_slots: [(&str, &str, &str, i32, i32); 8] = [
        ("top-left", "Top Left", "Anchor overlay top left", 6, 8),
        ("custom", "Top Center", "Anchor overlay top center", 50, 8),
        ("top-right", "Top Right", "Anchor overlay top right", 94, 8),
        (
            "center-left",
            "Center Left",
            "Anchor overlay center left",
            6,
            50,
        ),
        (
            "custom",
            "Center Right",
            "Anchor overlay center right",
            94,
            50,
        ),
        (
            "bottom-left",
            "Bottom Left",
            "Anchor overlay bottom left",
            6,
            92,
        ),
        (
            "custom",
            "Bottom Center",
            "Anchor overlay bottom center",
            50,
            92,
        ),
        (
            "bottom-right",
            "Bottom Right",
            "Anchor overlay bottom right",
            94,
            92,
        ),
    ];
    let cur_x = s.gaming_overlay_x;
    let cur_y = s.gaming_overlay_y;
    let slot_matches = |pos_key: &str, gx: i32, gy: i32| -> bool {
        if pos_key == "custom" {
            current_pos == "custom" && cur_x == gx && cur_y == gy
        } else {
            current_pos == pos_key
        }
    };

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
                    // Safe-zone indicators driven by the selected Game UI preset (`gaming_overlay_game_ui`)
                    if s.gaming_overlay_avoid_zones {
                        let zones: &[(&str, f32, f32, f32, f32)] =
                            match s.gaming_overlay_game_ui.as_str() {
                                "shooter" => &[
                                    ("RADAR", 0.03, 0.06, 0.20, 0.22),
                                    ("HP", 0.03, 0.76, 0.22, 0.18),
                                    ("AMMO", 0.76, 0.76, 0.21, 0.18),
                                ],
                                "mmo" => &[
                                    ("PARTY", 0.03, 0.06, 0.18, 0.30),
                                    ("MINIMAP", 0.76, 0.06, 0.21, 0.24),
                                    ("ACTION BAR", 0.26, 0.78, 0.48, 0.16),
                                ],
                                "moba" => &[
                                    ("SKILLS", 0.28, 0.76, 0.42, 0.18),
                                    ("MINIMAP", 0.76, 0.72, 0.21, 0.22),
                                ],
                                _ => &[("MINIMAP", 0.76, 0.72, 0.21, 0.22)],
                            };
                        for &(label, rx, ry, rw, rh) in zones {
                            let zr = Rect::from_min_size(
                                pos2(stage_r.left() + stage_w * rx, stage_r.top() + stage_h * ry),
                                vec2(stage_w * rw, stage_h * rh),
                            );
                            ui.painter().rect(
                                zr,
                                CornerRadius::same(4),
                                c.danger.gamma_multiply(0.18),
                                Stroke::new(1.0, c.danger.gamma_multiply(0.75)),
                                StrokeKind::Inside,
                            );
                            ui.painter().text(
                                zr.center(),
                                Align2::CENTER_CENTER,
                                label,
                                theme.typography.bold_font(8.5),
                                Color32::WHITE,
                            );
                        }
                    }

                    // Active overlay sample badge at selected anchor
                    let (ax, ay) = if current_pos == "custom" {
                        (
                            (s.gaming_overlay_x.clamp(0, 100) as f32) / 100.0,
                            (s.gaming_overlay_y.clamp(0, 100) as f32) / 100.0,
                        )
                    } else {
                        anchor_slots
                            .iter()
                            .find(|(k, _, _, _, _)| *k == current_pos)
                            .map(|(_, _, _, x, y)| (*x as f32 / 100.0, *y as f32 / 100.0))
                            .unwrap_or((0.06, 0.50))
                    };
                    let opacity = (s.gaming_overlay_opacity.clamp(20, 100) as f32) / 100.0;
                    let scale = (s.gaming_overlay_scale.clamp(75, 200) as f32) / 100.0;
                    let pill_w = (92.0 * scale).clamp(72.0, stage_w - 16.0);
                    let pill_h = (24.0 * scale).clamp(20.0, stage_h * 0.42);
                    let px = (stage_r.left() + stage_r.width() * ax - pill_w * ax)
                        .clamp(stage_r.left() + 8.0, stage_r.right() - pill_w - 8.0);
                    let py = (stage_r.top() + stage_r.height() * ay - pill_h * ay)
                        .clamp(stage_r.top() + 8.0, stage_r.bottom() - pill_h - 8.0);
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
                    ui.painter().circle_filled(
                        pos2(pill_r.left() + 12.0, pill_r.center().y),
                        4.0,
                        self_accent.gamma_multiply(opacity),
                    );
                    ui.painter().text(
                        pos2(pill_r.left() + 22.0, pill_r.center().y),
                        Align2::LEFT_CENTER,
                        "Speaking",
                        theme.typography.semibold_font(10.5),
                        Color32::WHITE.gamma_multiply(opacity),
                    );
                }

                ui.add_space(12.0);

                // Clickable 3x3 anchor grid (`arctic-settings.css .ovl-anchor-grid`)
                ui.vertical(|ui| {
                    ui.label(
                        egui::RichText::new("Overlay Anchor")
                            .font(theme.typography.semibold_font(theme.typography.sm))
                            .color(c.text),
                    );
                    let friendly = anchor_slots
                        .iter()
                        .find(|(k, _, _, x, y)| slot_matches(k, *x, *y))
                        .map(|(_, lbl, _, _, _)| *lbl)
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
                                            let (key, _, tip, gx, gy) = anchor_slots[slot_idx];
                                            let selected = slot_matches(key, gx, gy);
                                            let (r, resp) = ui.allocate_exact_size(
                                                vec2(34.0, 24.0),
                                                Sense::click(),
                                            );
                                            resp.widget_info(|| {
                                                WidgetInfo::selected(
                                                    Role::RadioButton,
                                                    true,
                                                    selected,
                                                    tip,
                                                )
                                            });
                                            if ui.is_rect_visible(r) {
                                                let fill = if selected {
                                                    c.accent
                                                } else if resp.hovered() {
                                                    c.bg_hover
                                                } else {
                                                    c.bg_panel
                                                };
                                                let stroke = if selected {
                                                    Stroke::NONE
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
                                            if resp
                                                .on_hover_cursor(CursorIcon::PointingHand)
                                                .on_hover_text(tip)
                                                .clicked()
                                            {
                                                s.gaming_overlay_position = key.to_owned();
                                                if key == "custom" {
                                                    s.gaming_overlay_x = gx;
                                                    s.gaming_overlay_y = gy;
                                                }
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
                });
            });
        });
}
