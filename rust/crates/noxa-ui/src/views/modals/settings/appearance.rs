//! Settings page: appearance and themes.

use egui::Ui;

use super::setting_row;
use crate::model::UiState;
use crate::theme::Theme;
use crate::widgets::{BadgeTone, badge_pill, dropdown, text_input_with_width, toggle_switch};

/// Supported UI font choices.
const SUPPORTED_UI_FONTS: &[&str] = &["outfit", "jetbrains"];

fn ui_font_label(code: &str) -> &'static str {
    if code.eq_ignore_ascii_case("jetbrains") {
        "JetBrains Mono"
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
    s.reduce_motion = def.reduce_motion;
    s.compact_mode = def.compact_mode;
    s.close_to_tray = def.close_to_tray;
    s.minimize_to_tray = def.minimize_to_tray;
}

pub(super) fn render(ui: &mut Ui, theme: &Theme, state: &mut UiState) {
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
        "Leave empty to use the default OLED Midnight accent.",
        |ui| {
            if text_input_with_width(
                ui,
                theme,
                "set-accent",
                &mut s.accent_color,
                "#34d9ef",
                false,
                "Custom accent color hex",
                160.0,
            )
            .changed()
            {
                draft.dirty = true;
            }
        },
    );
    setting_row(ui, theme, "UI font", "Bundled local font family.", |ui| {
        let mut current_font = if s.ui_font.eq_ignore_ascii_case("jetbrains") {
            "jetbrains"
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
            if ui
                .add(egui::Slider::new(&mut s.ui_font_size, 10..=20))
                .changed()
            {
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
