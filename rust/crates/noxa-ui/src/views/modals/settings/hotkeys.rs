//! Settings page: hotkeys and push-to-talk.

use egui::Ui;

use super::{SETTINGS_FEATURES, labeled_slider, setting_row, setting_row_gated};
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
    registration_error: Option<&str>,
) -> bool {
    let mut changed = false;
    ui.with_layout(egui::Layout::top_down(egui::Align::Max), |ui| {
        if text_input_with_width(ui, theme, id, value, hint, false, label, 200.0).changed() {
            changed = true;
        }
        if let Err(err) = noxa_client::security::hotkeyspec::validate_hotkey_spec(value) {
            ui.label(
                egui::RichText::new(sanitize_display_text(&err))
                    .size(theme.typography.xs)
                    .color(theme.colors.danger),
            );
        } else if let Some(reg_err) = registration_error
            && !reg_err.trim().is_empty()
        {
            ui.label(
                egui::RichText::new(format!(
                    "Registration failed: {}",
                    sanitize_display_text(reg_err)
                ))
                .size(theme.typography.xs)
                .color(theme.colors.danger),
            );
        }
    });
    changed
}

pub(super) fn render(ui: &mut Ui, theme: &Theme, state: &mut UiState) {
    let draft = &mut state.settings_draft;
    let ptt_err = draft.hotkey_errors.get("ptt").cloned();
    let mute_err = draft.hotkey_errors.get("mute_toggle").cloned();
    let deafen_err = draft.hotkey_errors.get("deafen_toggle").cloned();
    let compact_err = draft.hotkey_errors.get("compact_toggle").cloned();
    let s = &mut draft.settings;

    setting_row(
        ui,
        theme,
        "Push-to-Talk key",
        "Hold to transmit while in PTT mode.",
        |ui| {
            if hotkey_input_with_validation(
                ui,
                theme,
                "hk-ptt",
                &mut s.hotkey_ptt,
                "e.g. Ctrl+Space",
                "PTT hotkey",
                ptt_err.as_deref(),
            ) {
                draft.dirty = true;
            }
        },
    );
    setting_row_gated(
        ui,
        theme,
        "PTT release delay (ms)",
        "Tail hold after releasing PTT (0-2000 ms).",
        SETTINGS_FEATURES.audio_engine,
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
            if hotkey_input_with_validation(
                ui,
                theme,
                "hk-mute",
                &mut s.hotkey_mute,
                "Unbound",
                "Mute hotkey",
                mute_err.as_deref(),
            ) {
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
            if hotkey_input_with_validation(
                ui,
                theme,
                "hk-deafen",
                &mut s.hotkey_deafen,
                "Unbound",
                "Deafen hotkey",
                deafen_err.as_deref(),
            ) {
                draft.dirty = true;
            }
        },
    );
    setting_row(
        ui,
        theme,
        "Compact mode hotkey",
        "Saved compact-mode shortcut (global capture activates once listen-only shortcuts land; use View → Compact Mode in-app).",
        |ui| {
            if hotkey_input_with_validation(
                ui,
                theme,
                "hk-compact",
                &mut s.hotkey_compact,
                "Unbound",
                "Compact hotkey",
                compact_err.as_deref(),
            ) {
                draft.dirty = true;
            }
        },
    );
}
