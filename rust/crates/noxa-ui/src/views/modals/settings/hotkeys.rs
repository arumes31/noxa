//! Settings page: hotkeys and push-to-talk with live key-capture recorder
//! (port of `client/frontend/src/hotkey-input.js`).

use egui::{Event, Key, Modifiers, Ui};

use super::{SETTINGS_FEATURES, labeled_slider, setting_row, setting_row_gated};
use crate::model::{NativeHotkeyCapture, UiState, sanitize_display_text};
use crate::theme::Theme;
use crate::widgets::{ButtonVariant, button, text_input_with_width};

/// Resets the settings owned by this page to their defaults.
pub(super) fn reset_defaults(s: &mut noxa_client::Settings, def: noxa_client::Settings) {
    s.hotkey_ptt = def.hotkey_ptt;
    s.ptt_release_delay_ms = def.ptt_release_delay_ms;
    s.hotkey_mute = def.hotkey_mute;
    s.hotkey_deafen = def.hotkey_deafen;
    s.hotkey_compact = def.hotkey_compact;
    s.hotkey_zen = def.hotkey_zen;
}

enum CapturedHotkey {
    Cancel,
    Clear,
    Spec(String),
    Unavailable(&'static str),
}

/// Formats a canonical hotkey spec into a human-readable layout label
/// (port of `hotkeyLabel` in `client/frontend/src/hotkey-input.js`).
#[must_use]
pub(crate) fn hotkey_label(spec: &str) -> String {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let map_part = |part: &str| -> String {
        match part {
            "Backquote" => "^ / `".to_owned(),
            "Minus" => "ß / −".to_owned(),
            "Equal" => "´ / =".to_owned(),
            "BracketLeft" => "Ü / [".to_owned(),
            "BracketRight" => "+ / ]".to_owned(),
            "Backslash" => "# / \\".to_owned(),
            "Semicolon" => "Ö / ;".to_owned(),
            "Quote" => "Ä / '".to_owned(),
            "IntlBackslash" => "< / >".to_owned(),
            "Comma" => ",".to_owned(),
            "Period" => ".".to_owned(),
            "Slash" => "− / /".to_owned(),
            "NumpadAdd" => "Num +".to_owned(),
            "NumpadSubtract" => "Num −".to_owned(),
            "NumpadMultiply" => "Num ×".to_owned(),
            "NumpadDivide" => "Num ÷".to_owned(),
            "NumpadDecimal" => "Num . / ,".to_owned(),
            _ if part.len() == 7
                && part.starts_with("Numpad")
                && part.as_bytes()[6].is_ascii_digit() =>
            {
                format!("Num {}", &part[6..])
            }
            _ => part.to_owned(),
        }
    };
    if trimmed == "+" {
        return "+".to_owned();
    }
    if let Some(prefix) = trimmed.strip_suffix("++") {
        let mut out: Vec<String> = prefix.split('+').map(map_part).collect();
        out.push("+".to_owned());
        return out.join("+");
    }
    trimmed
        .split('+')
        .map(map_part)
        .collect::<Vec<_>>()
        .join("+")
}

/// Returns true for physical punctuation keys whose scan position should take
/// precedence over layout-dependent character keys (`hotkey-input.js`).
fn is_physical_punctuation(key: Key) -> bool {
    matches!(
        key,
        Key::Backtick
            | Key::Minus
            | Key::Equals
            | Key::OpenBracket
            | Key::CloseBracket
            | Key::Backslash
            | Key::Semicolon
            | Key::Quote
            | Key::Comma
            | Key::Period
            | Key::Slash
    )
}

/// Maps an `egui::Key` to the canonical hotkey name accepted by `hotkeyspec.rs`.
fn egui_key_to_hotkey_name(key: Key, from_physical: bool) -> Option<&'static str> {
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
        Key::Escape => "Escape",
        Key::Backspace => "Backspace",
        Key::Delete => "Delete",
        Key::Insert => "Insert",
        Key::Home => "Home",
        Key::End => "End",
        Key::PageUp => "PageUp",
        Key::PageDown => "PageDown",
        Key::ArrowUp => "Up",
        Key::ArrowDown => "Down",
        Key::ArrowLeft => "Left",
        Key::ArrowRight => "Right",
        Key::Plus => {
            // In `egui-winit`, `KeyCode::NumpadAdd` is the sole physical key mapped to `Key::Plus`.
            if from_physical && cfg!(target_os = "windows") {
                "NumpadAdd"
            } else {
                "+"
            }
        }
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

fn format_recorded_hotkey(key: Key, modifiers: Modifiers, from_physical: bool) -> Option<String> {
    let key_name = egui_key_to_hotkey_name(key, from_physical)?;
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

/// Takes the shortcut that the bridge read from the keyboard. egui's events
/// then only cancel or clear: it does not know all keys and cannot tell the
/// numpad from the digits.
fn capture_native_hotkey(
    ctx: &egui::Context,
    native: &mut NativeHotkeyCapture,
) -> Option<CapturedHotkey> {
    let command = capture_egui_hotkey(ctx)
        .filter(|captured| matches!(captured, CapturedHotkey::Cancel | CapturedHotkey::Clear));
    let pressed = native.pressed.take();
    // egui does not see the Win key and takes these for a plain Delete.
    let with_win = matches!(pressed.as_deref(), Some("Win+Delete" | "Win+Backspace"));
    command
        .filter(|command| !(with_win && matches!(command, CapturedHotkey::Clear)))
        .or(pressed.map(CapturedHotkey::Spec))
}

/// Consumes the first newly pressed key event while a hotkey slot is recording.
fn capture_egui_hotkey(ctx: &egui::Context) -> Option<CapturedHotkey> {
    let mut captured: Option<CapturedHotkey> = None;
    ctx.input_mut(|i| {
        let mut consumed_idx: Option<usize> = None;
        for (idx, ev) in i.events.iter().enumerate() {
            match ev {
                Event::Copy | Event::Cut | Event::Paste(_) => {
                    captured = Some(CapturedHotkey::Unavailable(
                        "Clipboard shortcuts (Ctrl+C/X/V, Ctrl/Shift+Insert, Shift+Delete) cannot be recorded on this system — type the key combo directly into the field.",
                    ));
                    consumed_idx = Some(idx);
                    break;
                }
                Event::Key {
                    key,
                    physical_key,
                    pressed: true,
                    repeat: false,
                    modifiers,
                } => {
                    let key = *key;
                    let physical_key = *physical_key;
                    let modifiers = *modifiers;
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
                    // Match `hotkey-input.js`: prefer physical scan position ONLY for
                    // punctuation (e.g. Ö/Semicolon, Ü/BracketLeft, Ä/Quote) and `NumpadAdd`
                    // (`physical_key == Some(Key::Plus)`). For letters (`A`..`Z`), digits,
                    // arrows, and function keys, prefer the logical key first so QWERTZ/AZERTY
                    // users pressing `Z` record `Z` instead of physical `Y`, falling back to
                    // `physical_key` only for AltGr/shifted cases where the logical key isn't mapped.
                    let candidate = if let Some(pk) = physical_key
                        && (is_physical_punctuation(pk) || pk == Key::Plus)
                    {
                        format_recorded_hotkey(pk, modifiers, true)
                            .or_else(|| format_recorded_hotkey(key, modifiers, false))
                    } else {
                        format_recorded_hotkey(key, modifiers, false).or_else(|| {
                            physical_key.and_then(|pk| format_recorded_hotkey(pk, modifiers, true))
                        })
                    };
                    if let Some(spec) = candidate {
                        captured = Some(CapturedHotkey::Spec(spec));
                        consumed_idx = Some(idx);
                        break;
                    }
                    captured = Some(CapturedHotkey::Unavailable(
                        "That key cannot be captured by the recorder — type a supported key name directly into the field.",
                    ));
                    consumed_idx = Some(idx);
                    break;
                }
                _ => continue,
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

#[allow(clippy::too_many_arguments)]
fn hotkey_input_with_validation(
    ui: &mut Ui,
    theme: &Theme,
    row: HotkeyRowCtx<'_>,
    value: &mut String,
    recording_id: &mut Option<String>,
    awaiting_release: &mut bool,
    capture_notice: &mut Option<(String, String)>,
    native: &mut Option<NativeHotkeyCapture>,
) -> bool {
    let mut changed = false;
    let is_recording = recording_id.as_deref() == Some(row.id);

    if is_recording {
        // Pressing Tab or Shift+Tab moves egui's keyboard focus during
        // `begin_pass` before this row renders, which makes
        // `egui_wants_keyboard_input()` true on the same frame. Allow the
        // recorder to capture Tab / Shift+Tab first and surrender any focus
        // moved by that keypress.
        let tab_press_pending = ui.ctx().input(|i| {
            i.events.iter().any(|ev| {
                matches!(
                    ev,
                    Event::Key {
                        key: Key::Tab,
                        pressed: true,
                        repeat: false,
                        ..
                    }
                )
            })
        });
        // Shortcuts such as Win+E take the focus away as they are pressed.
        let native_press = native.as_ref().is_some_and(|n| n.pressed.is_some());
        if !native_press
            && (!ui.ctx().input(|i| i.focused)
                || (ui.ctx().egui_wants_keyboard_input() && !tab_press_pending))
        {
            // Window lost focus or another text field (e.g. Settings search or
            // another hotkey box) took focus; cancel recording so global hotkeys
            // are restored (preserving any held-chord release guard for the bridge).
            *recording_id = None;
        } else {
            let captured = match native {
                Some(native) => capture_native_hotkey(ui.ctx(), native),
                None => capture_egui_hotkey(ui.ctx()),
            };
            match captured {
                Some(CapturedHotkey::Cancel) => {
                    *recording_id = None;
                    *awaiting_release = true;
                    *capture_notice = None;
                }
                Some(CapturedHotkey::Clear) => {
                    if !value.is_empty() {
                        value.clear();
                        changed = true;
                    }
                    *recording_id = None;
                    *awaiting_release = true;
                    *capture_notice = None;
                }
                Some(CapturedHotkey::Spec(spec)) => {
                    if tab_press_pending {
                        ui.ctx().memory_mut(|m| {
                            if let Some(focused) = m.focused() {
                                m.surrender_focus(focused);
                            }
                        });
                    }
                    if *value != spec {
                        *value = spec;
                        changed = true;
                    }
                    *recording_id = None;
                    *awaiting_release = true;
                    *capture_notice = None;
                }
                Some(CapturedHotkey::Unavailable(msg)) => {
                    *recording_id = None;
                    *awaiting_release = true;
                    *capture_notice = Some((row.id.to_owned(), msg.to_owned()));
                }
                None => {}
            }
        }
    }

    let still_recording = recording_id.as_deref() == Some(row.id);
    ui.with_layout(egui::Layout::top_down(egui::Align::Max), |ui| {
        ui.push_id(("hotkey-row", row.id), |ui| {
            ui.horizontal(|ui| {
                if still_recording {
                    if button(ui, theme, "Press a key… (Esc)", ButtonVariant::Primary).clicked() {
                        *recording_id = None;
                        *awaiting_release = false;
                        *capture_notice = None;
                    }
                } else {
                    if text_input_with_width(
                        ui, theme, row.id, value, row.hint, false, row.label, 150.0,
                    )
                    .changed()
                    {
                        changed = true;
                        if capture_notice
                            .as_ref()
                            .is_some_and(|(slot, _)| slot == row.id)
                        {
                            *capture_notice = None;
                        }
                    }
                    if button(ui, theme, "Record", ButtonVariant::Secondary).clicked() {
                        // Drop any text-field focus so the recorded key press isn't typed into a field.
                        ui.ctx().memory_mut(|m| {
                            if let Some(focused) = m.focused() {
                                m.surrender_focus(focused);
                            }
                        });
                        *recording_id = Some(row.id.to_owned());
                        *awaiting_release = false;
                        *capture_notice = None;
                    }
                    if !value.is_empty()
                        && button(ui, theme, "Clear", ButtonVariant::Ghost).clicked()
                    {
                        value.clear();
                        changed = true;
                        if capture_notice
                            .as_ref()
                            .is_some_and(|(slot, _)| slot == row.id)
                        {
                            *capture_notice = None;
                        }
                    }
                }
            });
            let row_notice = capture_notice
                .as_ref()
                .and_then(|(slot, msg)| (slot == row.id).then_some(msg.as_str()));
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
            } else if let Some(notice) = row_notice {
                ui.label(
                    egui::RichText::new(sanitize_display_text(notice))
                        .size(theme.typography.xs)
                        .color(theme.colors.warn),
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
            } else {
                let pretty = hotkey_label(value);
                if !pretty.is_empty() && pretty != value.trim() {
                    ui.label(
                        egui::RichText::new(format!("Key: {pretty}"))
                            .size(theme.typography.xs)
                            .color(theme.colors.text_faint),
                    );
                }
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
    let zen_err = draft.hotkey_errors.get("zen_toggle").cloned();
    let s = &mut draft.settings;
    let recording_id = &mut draft.recording_hotkey_id;
    let awaiting_release = &mut draft.awaiting_hotkey_release;
    let capture_notice = &mut draft.hotkey_capture_notice;
    let native = &mut draft.native_hotkey_capture;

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
                awaiting_release,
                capture_notice,
                native,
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
                awaiting_release,
                capture_notice,
                native,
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
                awaiting_release,
                capture_notice,
                native,
            ) {
                draft.dirty = true;
            }
        },
    );
    setting_row(
        ui,
        theme,
        "Compact mode hotkey",
        "Switch the compact view on and off, like View → Compact mode.",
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
                awaiting_release,
                capture_notice,
                native,
            ) {
                draft.dirty = true;
            }
        },
    );
    setting_row(
        ui,
        theme,
        "Zen mode hotkey",
        "Show only the channels and the voice controls, like View → Zen mode.",
        |ui| {
            if hotkey_input_with_validation(
                ui,
                theme,
                HotkeyRowCtx {
                    id: "hk-zen",
                    hint: "Unbound",
                    label: "Zen hotkey",
                    registration_error: zen_err.as_deref(),
                },
                &mut s.hotkey_zen,
                recording_id,
                awaiting_release,
                capture_notice,
                native,
            ) {
                draft.dirty = true;
            }
        },
    );
    // Windows reads every key; elsewhere only egui's key events are known.
    if !cfg!(target_os = "windows") {
        ui.add_space(6.0);
        ui.label(
            egui::RichText::new(
                "Note: Numpad keys (Numpad0–9, NumpadSubtract/Multiply/Divide/Decimal), Win+ chords, IntlBackslash (< / >), CapsLock, Pause, PrintScreen, and media/volume keys cannot be recorded on this system — type their key name directly into the field.",
            )
            .size(theme.typography.xs)
            .color(theme.colors.text_faint),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::hotkey_label;

    #[test]
    fn hotkey_label_matches_hotkey_input_js() {
        assert_eq!(hotkey_label("Ctrl+Semicolon"), "Ctrl+Ö / ;");
        assert_eq!(hotkey_label("Shift+BracketLeft"), "Shift+Ü / [");
        assert_eq!(hotkey_label("Alt+Quote"), "Alt+Ä / '");
        assert_eq!(hotkey_label("IntlBackslash"), "< / >");
        assert_eq!(hotkey_label("Numpad1"), "Num 1");
        assert_eq!(hotkey_label("Ctrl+NumpadAdd"), "Ctrl+Num +");
        assert_eq!(hotkey_label("NumpadDecimal"), "Num . / ,");
        assert_eq!(hotkey_label("Ctrl++"), "Ctrl++");
        assert_eq!(hotkey_label("Ctrl+Shift+M"), "Ctrl+Shift+M");
    }
}
