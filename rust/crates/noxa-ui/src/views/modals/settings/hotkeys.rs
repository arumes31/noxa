//! Settings page: hotkeys and push-to-talk.

use egui::Ui;

use super::setting_row;
use crate::model::UiState;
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

pub(super) fn render(ui: &mut Ui, theme: &Theme, state: &mut UiState) {
    let draft = &mut state.settings_draft;
    let s = &mut draft.settings;

    setting_row(
        ui,
        theme,
        "Push-to-Talk key",
        "Hold to transmit while in PTT mode.",
        |ui| {
            if text_input_with_width(
                ui,
                theme,
                "hk-ptt",
                &mut s.hotkey_ptt,
                "e.g. Ctrl+Space",
                false,
                "PTT hotkey",
                200.0,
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
        "PTT release delay (ms)",
        "Tail hold after releasing PTT.",
        |ui| {
            if ui
                .add(egui::Slider::new(&mut s.ptt_release_delay_ms, 0..=1000))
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
            if text_input_with_width(
                ui,
                theme,
                "hk-mute",
                &mut s.hotkey_mute,
                "Unbound",
                false,
                "Mute hotkey",
                200.0,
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
        "Deafen toggle hotkey",
        "Toggle speaker + mic mute.",
        |ui| {
            if text_input_with_width(
                ui,
                theme,
                "hk-deafen",
                &mut s.hotkey_deafen,
                "Unbound",
                false,
                "Deafen hotkey",
                200.0,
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
        "Compact mode hotkey",
        "Toggle compact window mode.",
        |ui| {
            if text_input_with_width(
                ui,
                theme,
                "hk-compact",
                &mut s.hotkey_compact,
                "Unbound",
                false,
                "Compact hotkey",
                200.0,
            )
            .changed()
            {
                draft.dirty = true;
            }
        },
    );
}
