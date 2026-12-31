//! Settings page: gaming overlay with preview and anchor grid.

use egui::{
    Align2, Color32, CornerRadius, CursorIcon, Rect, Sense, Stroke, StrokeKind, Ui, WidgetInfo,
    accesskit::Role, pos2, vec2,
};

use super::setting_row;
use crate::model::UiState;
use crate::theme::{Theme, rgb};
use crate::widgets::toggle_switch;

/// Resets the settings owned by this page to their defaults.
pub(super) fn reset_defaults(s: &mut noxa_client::Settings, def: noxa_client::Settings) {
    s.gaming_overlay = def.gaming_overlay;
    s.gaming_overlay_position = def.gaming_overlay_position;
    s.gaming_overlay_x = def.gaming_overlay_x;
    s.gaming_overlay_y = def.gaming_overlay_y;
    s.gaming_overlay_animate = def.gaming_overlay_animate;
    s.gaming_overlay_scale = def.gaming_overlay_scale;
    s.gaming_overlay_opacity = def.gaming_overlay_opacity;
    s.gaming_overlay_only_speaking = def.gaming_overlay_only_speaking;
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
            if ui
                .add(egui::Slider::new(&mut s.gaming_overlay_scale, 75..=200))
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
            if ui
                .add(egui::Slider::new(&mut s.gaming_overlay_opacity, 20..=100))
                .changed()
            {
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
    setting_row(
        ui,
        theme,
        "Avoid HUD safe zones",
        "Keep away from minimap and ammo corners.",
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
    setting_row(
        ui,
        theme,
        "Chat peek in overlay",
        "Briefly display incoming messages inside the game overlay.",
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
                    // Safe-zone indicators when Avoid HUD safe zones is enabled
                    if s.gaming_overlay_avoid_zones {
                        let minimap = Rect::from_min_size(
                            pos2(
                                stage_r.right() - stage_w * 0.24,
                                stage_r.bottom() - stage_h * 0.28,
                            ),
                            vec2(stage_w * 0.21, stage_h * 0.22),
                        );
                        ui.painter().rect(
                            minimap,
                            CornerRadius::same(4),
                            c.danger.gamma_multiply(0.18),
                            Stroke::new(1.0, c.danger.gamma_multiply(0.75)),
                            StrokeKind::Inside,
                        );
                        ui.painter().text(
                            minimap.center(),
                            Align2::CENTER_CENTER,
                            "MINIMAP",
                            theme.typography.bold_font(8.5),
                            Color32::WHITE,
                        );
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
                    ui.painter().rect(
                        pill_r,
                        CornerRadius::same(7),
                        rgb(0x0c1724).gamma_multiply(opacity),
                        Stroke::new(1.2, c.accent.gamma_multiply(opacity)),
                        StrokeKind::Inside,
                    );
                    ui.painter().circle_filled(
                        pos2(pill_r.left() + 12.0, pill_r.center().y),
                        4.0,
                        c.accent.gamma_multiply(opacity),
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
