//! Settings page: hotkeys and push-to-talk with live key-capture recorder
//! (port of `client/frontend/src/hotkey-input.js`).

use egui::{Event, Key, Modifiers, Ui};

use super::{SETTINGS_FEATURES, labeled_slider, setting_row, setting_row_gated};
use crate::model::{UiState, sanitize_display_text};
use crate::theme::Theme;
use crate::widgets::{ButtonVariant, button, text_input_with_width};

/// Resets the settings owned by this page to their defaults.
pub(super) fn reset_defaults(s: &mut noxa_client::Settings, def: noxa_client::Settings) {
    s.hotkey_ptt = def.hotkey_ptt;
    s.ptt_release_delay_ms = def.ptt_release_delay_ms;
    s.hotkey_mute = def.hotkey_mute;
    s.hotkey_deafen = def.hotkey_deafen;
    s.hotkey_compact = def.hotkey_compact;
}

enum CapturedHotkey {
    Cancel,
    Clear,
    Spec(String),
}

/// Maps an `egui::Key` to the canonical hotkey name accepted by `hotkeyspec.rs`.
fn egui_key_to_hotkey_name(key: Key) -> Option<&'static str> {
    Some(match key {
        Key::A => "A",
        Key::B => "B",
        Key::C => "C",
        Key::D => "D",
        Key::E => "E",
        Key::F => "F",
        Key::G => "G",
        Key::H => "H",
        Key::I => "I",
        Key::J => "J",
        Key::K => "K",
        Key::L => "L",
        Key::M => "M",
        Key::N => "N",
        Key::O => "O",
        Key::P => "P",
        Key::Q => "Q",
        Key::R => "R",
        Key::S => "S",
        Key::T => "T",
        Key::U => "U",
        Key::V => "V",
        Key::W => "W",
        Key::X => "X",
        Key::Y => "Y",
        Key::Z => "Z",
        Key::Num0 => "0",
        Key::Num1 => "1",
        Key::Num2 => "2",
        Key::Num3 => "3",
        Key::Num4 => "4",
        Key::Num5 => "5",
        Key::Num6 => "6",
        Key::Num7 => "7",
        Key::Num8 => "8",
        Key::Num9 => "9",
        Key::F1 => "F1",
        Key::F2 => "F2",
        Key::F3 => "F3",
        Key::F4 => "F4",
        Key::F5 => "F5",
        Key::F6 => "F6",
        Key::F7 => "F7",
        Key::F8 => "F8",
        Key::F9 => "F9",
        Key::F10 => "F10",
        Key::F11 => "F11",
        Key::F12 => "F12",
        Key::F13 => "F13",
        Key::F14 => "F14",
        Key::F15 => "F15",
        Key::F16 => "F16",
        Key::F17 => "F17",
        Key::F18 => "F18",
        Key::F19 => "F19",
        Key::F20 => "F20",
        Key::F21 => "F21",
        Key::F22 => "F22",
        Key::F23 => "F23",
        Key::F24 => "F24",
        Key::Space => "Space",
        Key::Tab => "Tab",
        Key::Enter => "Enter",
        Key::Insert => "Insert",
        Key::Home => "Home",
        Key::End => "End",
        Key::PageUp => "PageUp",
        Key::PageDown => "PageDown",
        Key::ArrowUp => "Up",
        Key::ArrowDown => "Down",
        Key::ArrowLeft => "Left",
        Key::ArrowRight => "Right",
        Key::Plus => "+",
        Key::Backtick => {
            if cfg!(target_os = "windows") {
                "Backquote"
            } else {
                "`"
            }
        }
        Key::Minus => {
            if cfg!(target_os = "windows") {
                "Minus"
            } else {
                "-"
            }
        }
        Key::Equals => {
            if cfg!(target_os = "windows") {
                "Equal"
            } else {
                "="
            }
        }
        Key::OpenBracket => {
            if cfg!(target_os = "windows") {
                "BracketLeft"
            } else {
                "["
            }
        }
        Key::CloseBracket => {
            if cfg!(target_os = "windows") {
                "BracketRight"
            } else {
                "]"
            }
        }
        Key::Backslash => {
            if cfg!(target_os = "windows") {
                "Backslash"
            } else {
                "\\"
            }
        }
        Key::Semicolon => {
            if cfg!(target_os = "windows") {
                "Semicolon"
            } else {
                ";"
            }
        }
        Key::Quote => {
            if cfg!(target_os = "windows") {
                "Quote"
            } else {
                "'"
            }
        }
        Key::Comma => {
            if cfg!(target_os = "windows") {
                "Comma"
            } else {
                ","
            }
        }
        Key::Period => {
            if cfg!(target_os = "windows") {
                "Period"
            } else {
                "."
            }
        }
        Key::Slash => {
            if cfg!(target_os = "windows") {
                "Slash"
            } else {
                "/"
            }
        }
        _ => return None,
    })
}

fn format_recorded_hotkey(key: Key, modifiers: Modifiers) -> Option<String> {
    let key_name = egui_key_to_hotkey_name(key)?;
    let mut parts: Vec<&str> = Vec::with_capacity(5);
    if modifiers.ctrl {
        parts.push("Ctrl");
    }
    if modifiers.alt {
        parts.push("Alt");
    }
    if modifiers.shift {
        parts.push("Shift");
    }
    if modifiers.mac_cmd {
        parts.push("Win");
    }
    parts.push(key_name);
    let spec = parts.join("+");
    noxa_client::security::hotkeyspec::validate_hotkey_spec(&spec)
        .ok()
        .map(|()| spec)
}

/// Consumes the first newly pressed key event while a hotkey slot is recording.
fn capture_egui_hotkey(ctx: &egui::Context) -> Option<CapturedHotkey> {
    let mut captured: Option<CapturedHotkey> = None;
    ctx.input_mut(|i| {
        let mut consumed_idx: Option<usize> = None;
        for (idx, ev) in i.events.iter().enumerate() {
            let Event::Key {
                key,
                physical_key,
                pressed: true,
                repeat: false,
                modifiers,
            } = *ev
            else {
                continue;
            };
            let no_mods =
                !modifiers.ctrl && !modifiers.alt && !modifiers.shift && !modifiers.mac_cmd;
            if key == Key::Escape && no_mods {
                captured = Some(CapturedHotkey::Cancel);
                consumed_idx = Some(idx);
                break;
            }
            if matches!(key, Key::Backspace | Key::Delete) && no_mods {
                captured = Some(CapturedHotkey::Clear);
                consumed_idx = Some(idx);
                break;
            }
            // Prefer physical key for consistent punctuation across layouts (like hotkey-input.js),
            // falling back to logical key when physical_key is absent (e.g. synthetic test events).
            let candidate = physical_key
                .and_then(|pk| format_recorded_hotkey(pk, modifiers))
                .or_else(|| format_recorded_hotkey(key, modifiers));
            if let Some(spec) = candidate {
                captured = Some(CapturedHotkey::Spec(spec));
                consumed_idx = Some(idx);
                break;
            }
        }
        if let Some(idx) = consumed_idx {
            i.events.remove(idx);
        }
    });
    captured
}

struct HotkeyRowCtx<'a> {
    id: &'a str,
    hint: &'a str,
    label: &'a str,
    registration_error: Option<&'a str>,
}

fn hotkey_input_with_validation(
    ui: &mut Ui,
    theme: &Theme,
    row: HotkeyRowCtx<'_>,
    value: &mut String,
    recording_id: &mut Option<String>,
) -> bool {
    let mut changed = false;
    let is_recording = recording_id.as_deref() == Some(row.id);

    if is_recording {
        ui.ctx().request_repaint();
        match capture_egui_hotkey(ui.ctx()) {
            Some(CapturedHotkey::Cancel) => {
                *recording_id = None;
            }
            Some(CapturedHotkey::Clear) => {
                if !value.is_empty() {
                    value.clear();
                    changed = true;
                }
                *recording_id = None;
            }
            Some(CapturedHotkey::Spec(spec)) => {
                if *value != spec {
                    *value = spec;
                    changed = true;
                }
                *recording_id = None;
            }
            None => {}
        }
    }

    let still_recording = recording_id.as_deref() == Some(row.id);
    ui.with_layout(egui::Layout::top_down(egui::Align::Max), |ui| {
        ui.push_id(("hotkey-row", row.id), |ui| {
            ui.horizontal(|ui| {
                if still_recording {
                    if button(ui, theme, "Press a key… (Esc)", ButtonVariant::Primary).clicked() {
                        *recording_id = None;
                    }
                } else {
                    if text_input_with_width(
                        ui, theme, row.id, value, row.hint, false, row.label, 150.0,
                    )
                    .changed()
                    {
                        changed = true;
                    }
                    if button(ui, theme, "Record", ButtonVariant::Secondary).clicked() {
                        // Drop any text-field focus so the recorded key press isn't typed into a field.
                        ui.ctx().memory_mut(|m| {
                            if let Some(focused) = m.focused() {
                                m.surrender_focus(focused);
                            }
                        });
                        *recording_id = Some(row.id.to_owned());
                    }
                    if !value.is_empty()
                        && button(ui, theme, "Clear", ButtonVariant::Ghost).clicked()
                    {
                        value.clear();
                        changed = true;
                    }
                }
            });
            if still_recording {
                ui.label(
                    egui::RichText::new(
                        "Press desired key combo, Backspace to clear, or Esc to cancel.",
                    )
                    .size(theme.typography.xs)
                    .color(theme.colors.accent),
                );
            } else if let Err(err) = noxa_client::security::hotkeyspec::validate_hotkey_spec(value)
            {
                ui.label(
                    egui::RichText::new(sanitize_display_text(&err))
                        .size(theme.typography.xs)
                        .color(theme.colors.danger),
                );
            } else if let Some(reg_err) = row.registration_error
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
    let recording_id = &mut draft.recording_hotkey_id;

    setting_row(
        ui,
        theme,
        "Push-to-Talk key",
        "Hold to transmit while in PTT mode.",
        |ui| {
            if hotkey_input_with_validation(
                ui,
                theme,
                HotkeyRowCtx {
                    id: "hk-ptt",
                    hint: "e.g. Ctrl+Space",
                    label: "PTT hotkey",
                    registration_error: ptt_err.as_deref(),
                },
                &mut s.hotkey_ptt,
                recording_id,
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
                HotkeyRowCtx {
                    id: "hk-mute",
                    hint: "Unbound",
                    label: "Mute hotkey",
                    registration_error: mute_err.as_deref(),
                },
                &mut s.hotkey_mute,
                recording_id,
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
                HotkeyRowCtx {
                    id: "hk-deafen",
                    hint: "Unbound",
                    label: "Deafen hotkey",
                    registration_error: deafen_err.as_deref(),
                },
                &mut s.hotkey_deafen,
                recording_id,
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
                HotkeyRowCtx {
                    id: "hk-compact",
                    hint: "Unbound",
                    label: "Compact hotkey",
                    registration_error: compact_err.as_deref(),
                },
                &mut s.hotkey_compact,
                recording_id,
            ) {
                draft.dirty = true;
            }
        },
    );
}
