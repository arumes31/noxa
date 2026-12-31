//! Settings page: appearance and themes.

use egui::{
    CornerRadius, CursorIcon, Sense, Stroke, StrokeKind, Ui, WidgetInfo, accesskit::Role, vec2,
};

use super::{labeled_slider, setting_row};
use crate::model::UiState;
use crate::theme::{Theme, parse_hex_color};
use crate::widgets::{BadgeTone, badge_pill, dropdown, text_input_with_width, toggle_switch};

/// Supported UI font choices (`THEME-010`, `OPT-013`).
const SUPPORTED_UI_FONTS: &[&str] = &["outfit", "sora", "jetbrains"];

/// Curated accent swatches (`THEME-009`). Empty string resets to default OLED Midnight cyan.
const ACCENT_PRESETS: &[(&str, &str)] = &[
    ("", "Default OLED Cyan (#34d9ef)"),
    ("#43c798", "Mint (#43c798)"),
    ("#6366f1", "Indigo (#6366f1)"),
    ("#f59e0b", "Amber (#f59e0b)"),
    ("#f43f5e", "Rose (#f43f5e)"),
];

fn ui_font_label(code: &str) -> &'static str {
    if code.eq_ignore_ascii_case("jetbrains") {
        "JetBrains Mono"
    } else if code.eq_ignore_ascii_case("sora") {
        "Sora"
    } else {
        "Outfit"
    }
}

/// Resets the settings owned by this page to their defaults.
pub(super) fn reset_defaults(s: &mut noxa_client::Settings, def: noxa_client::Settings) {
    s.theme = def.theme;
    s.accent_color = def.accent_color;
    s.ui_font = def.ui_font;
    s.ui_font_size = def.ui_font_size;
    s.window_opacity = def.window_opacity;
    s.always_on_top = def.always_on_top;
    s.reduce_motion = def.reduce_motion;
    s.compact_mode = def.compact_mode;
    s.close_to_tray = def.close_to_tray;
    s.minimize_to_tray = def.minimize_to_tray;
}

pub(super) fn render(ui: &mut Ui, theme: &Theme, state: &mut UiState) {
    let c = &theme.colors;
    let draft = &mut state.settings_draft;
    let s = &mut draft.settings;

    // Mirrors `client/frontend/src/settings-ui.js::pageAppearance` and
    // `noxa-client/src/settings.rs::normalize_settings`, where persisted
    // desktop theme is locked to OLED Midnight while accent color & font
    // are user-customizable.
    setting_row(
        ui,
        theme,
        "Theme",
        "Persisted desktop palette (customize highlights with Accent color below).",
        |ui| {
            badge_pill(ui, theme, "OLED Midnight", BadgeTone::Accent);
        },
    );
    setting_row(
        ui,
        theme,
        "Custom accent (#RRGGBB)",
        "Pick a swatch or enter a hex color; leave empty for the default cyan.",
        |ui| {
            ui.with_layout(egui::Layout::top_down(egui::Align::Max), |ui| {
                ui.horizontal(|ui| {
                    for &(hex, tip) in ACCENT_PRESETS {
                        let swatch_col = if hex.is_empty() {
                            parse_hex_color("#34d9ef").unwrap_or(c.accent)
                        } else {
                            parse_hex_color(hex).unwrap_or(c.accent)
                        };
                        let selected = s.accent_color.trim().eq_ignore_ascii_case(hex);
                        let (r, resp) = ui.allocate_exact_size(vec2(18.0, 18.0), Sense::click());
                        resp.widget_info(|| {
                            WidgetInfo::selected(Role::RadioButton, true, selected, tip)
                        });
                        if ui.is_rect_visible(r) {
                            ui.painter().rect(
                                r,
                                CornerRadius::same(9),
                                swatch_col,
                                if selected {
                                    Stroke::new(2.0, c.text)
                                } else {
                                    Stroke::new(1.0, c.border)
                                },
                                StrokeKind::Inside,
                            );
                            if resp.has_focus() {
                                ui.painter().rect_stroke(
                                    r.expand(2.0),
                                    CornerRadius::same(11),
                                    Stroke::new(2.0, c.border_accent),
                                    StrokeKind::Outside,
                                );
                            }
                        }
                        if resp
                            .on_hover_cursor(CursorIcon::PointingHand)
                            .on_hover_text(tip)
                            .clicked()
                        {
                            s.accent_color = hex.to_owned();
                            draft.dirty = true;
                        }
                    }
                    if text_input_with_width(
                        ui,
                        theme,
                        "set-accent",
                        &mut s.accent_color,
                        "#34d9ef",
                        false,
                        "Custom accent color hex",
                        120.0,
                    )
                    .changed()
                    {
                        draft.dirty = true;
                    }
                });
                let trimmed = s.accent_color.trim();
                if !trimmed.is_empty() && !noxa_client::valid_overlay_color(trimmed) {
                    ui.label(
                        egui::RichText::new("Use #RRGGBB format (e.g. #34d9ef)")
                            .size(theme.typography.xs)
                            .color(c.danger),
                    );
                }
            });
        },
    );
    setting_row(ui, theme, "UI font", "Bundled local font family.", |ui| {
        let mut current_font = if s.ui_font.eq_ignore_ascii_case("jetbrains") {
            "jetbrains"
        } else if s.ui_font.eq_ignore_ascii_case("sora") {
            "sora"
        } else {
            "outfit"
        };
        if dropdown(
            ui,
            theme,
            "set-ui-font",
            &mut current_font,
            SUPPORTED_UI_FONTS,
            ui_font_label,
        ) {
            s.ui_font = current_font.to_owned();
            draft.dirty = true;
        }
    });
    setting_row(
        ui,
        theme,
        "UI font size (px)",
        "Base scale for the entire interface (10-20 px).",
        |ui| {
            if labeled_slider(
                ui,
                &mut s.ui_font_size,
                10..=20,
                "UI font size",
                Some(" px"),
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
        "Window opacity (%)",
        "Adjust desktop window transparency (20-100%).",
        |ui| {
            if labeled_slider(
                ui,
                &mut s.window_opacity,
                20..=100,
                "Window opacity",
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
        "Always on top",
        "Keep the noXa window pinned above other desktop windows.",
        |ui| {
            if toggle_switch(ui, theme, &mut s.always_on_top, "Always on top").changed() {
                draft.dirty = true;
            }
        },
    );
    setting_row(
        ui,
        theme,
        "Reduce motion",
        "Disable continuous speaking halo and slide animations.",
        |ui| {
            if toggle_switch(ui, theme, &mut s.reduce_motion, "Reduce motion").changed() {
                draft.dirty = true;
            }
        },
    );
    setting_row(
        ui,
        theme,
        "Compact mode",
        "Streamline chrome for narrow windows.",
        |ui| {
            if toggle_switch(ui, theme, &mut s.compact_mode, "Compact mode").changed() {
                draft.dirty = true;
            }
        },
    );
    setting_row(
        ui,
        theme,
        "Close to system tray",
        "Keep noXa running in the system tray when closing the window.",
        |ui| {
            if toggle_switch(ui, theme, &mut s.close_to_tray, "Close to system tray").changed() {
                draft.dirty = true;
            }
        },
    );
    setting_row(
        ui,
        theme,
        "Minimize to system tray",
        "Hide the window into the system tray when minimizing.",
        |ui| {
            if toggle_switch(
                ui,
                theme,
                &mut s.minimize_to_tray,
                "Minimize to system tray",
            )
            .changed()
            {
                draft.dirty = true;
            }
        },
    );
}
