//! Settings page: hotkeys and push-to-talk.

use egui::Ui;

use super::{labeled_slider, setting_row};
use crate::model::{UiState, sanitize_display_text};
use crate::theme::Theme;
use crate::widgets::text_input_with_width;

/// Resets the settings owned by this page to their defaults.
pub(super) fn reset_defaults(s: &mut noxa_client::Settings, def: noxa_client::Settings) {
    s.hotkey_ptt = def.hotkey_ptt;
    s.ptt_release_delay_ms = def.ptt_release_delay_ms;
    s.hotkey_mute = def.hotkey_mute;
    s.hotkey_deafen = def.hotkey_deafen;
    s.hotkey_compact = def.hotkey_compact;
}

fn hotkey_input_with_validation(
    ui: &mut Ui,
    theme: &Theme,
    id: &str,
    value: &mut String,
    hint: &str,
    label: &str,
    dirty: &mut bool,
) {
    ui.with_layout(egui::Layout::top_down(egui::Align::Max), |ui| {
        if text_input_with_width(ui, theme, id, value, hint, false, label, 200.0).changed() {
            *dirty = true;
        }
        if let Err(err) = noxa_client::security::hotkeyspec::validate_hotkey_spec(value) {
            ui.label(
                egui::RichText::new(sanitize_display_text(&err))
                    .size(theme.typography.xs)
                    .color(theme.colors.danger),
            );
        }
    });
}

pub(super) fn render(ui: &mut Ui, theme: &Theme, state: &mut UiState) {
    let draft = &mut state.settings_draft;
    let s = &mut draft.settings;

    setting_row(
        ui,
        theme,
        "Push-to-Talk key",
        "Hold to transmit while in PTT mode.",
        |ui| {
            hotkey_input_with_validation(
                ui,
                theme,
                "hk-ptt",
                &mut s.hotkey_ptt,
                "e.g. Ctrl+Space",
                "PTT hotkey",
                &mut draft.dirty,
            );
        },
    );
    setting_row(
        ui,
        theme,
        "PTT release delay (ms)",
        "Tail hold after releasing PTT (0-2000 ms).",
        |ui| {
            if labeled_slider(
                ui,
                &mut s.ptt_release_delay_ms,
                0..=2000,
                "PTT release delay",
                Some(" ms"),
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
        "Mute toggle hotkey",
        "Toggle microphone mute globally.",
        |ui| {
            hotkey_input_with_validation(
                ui,
                theme,
                "hk-mute",
                &mut s.hotkey_mute,
                "Unbound",
                "Mute hotkey",
                &mut draft.dirty,
            );
        },
    );
    setting_row(
        ui,
        theme,
        "Deafen toggle hotkey",
        "Toggle speaker + mic mute.",
        |ui| {
            hotkey_input_with_validation(
                ui,
                theme,
                "hk-deafen",
                &mut s.hotkey_deafen,
                "Unbound",
                "Deafen hotkey",
                &mut draft.dirty,
            );
        },
    );
    setting_row(
        ui,
        theme,
        "Compact mode hotkey",
        "Saved compact-mode shortcut (global capture activates once listen-only shortcuts land; use View → Compact Mode in-app).",
        |ui| {
            hotkey_input_with_validation(
                ui,
                theme,
                "hk-compact",
                &mut s.hotkey_compact,
                "Unbound",
                "Compact hotkey",
                &mut draft.dirty,
            );
        },
    );
}
