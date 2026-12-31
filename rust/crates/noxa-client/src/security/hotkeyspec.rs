//! Canonical hotkey spec parsing, validation, and Windows character-scan
//! decomposition (port of `client/hotkeyspec.go`, `hotkeyspec_other.go`,
//! `hotkeyspec_windows.go`).

/// Platform-independent hotkey modifier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Modifier {
    Ctrl,
    Alt,
    Shift,
    Win,
}

impl Modifier {
    /// Returns the canonical display label for this modifier.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ctrl => "Ctrl",
            Self::Alt => "Alt",
            Self::Shift => "Shift",
            Self::Win => "Win",
        }
    }
}

/// Platform-independent key identifier parsed from a canonical hotkey spec.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Key {
    Letter(char), // 'A'..='Z'
    Digit(char),  // '0'..='9'
    F(u8),        // 1..=24
    Space,
    Tab,
    Return,
    Escape,
    Delete,
    Up,
    Down,
    Left,
    Right,
    VolumeUp,
    VolumeDown,
    VolumeMute,
    MediaPlayPause,
    MediaNext,
    MediaPrev,
    MediaStop,
    Backspace,
    PageUp,
    PageDown,
    Home,
    End,
    Insert,
    CapsLock,
    NumLock,
    ScrollLock,
    Pause,
    PrintScreen,
    ContextMenu,
    Numpad(u8), // 0..=9
    NumpadMultiply,
    NumpadAdd,
    NumpadSubtract,
    NumpadDecimal,
    NumpadDivide,
    /// Windows physical scan-code punctuation keys (`physicalScanKey | sc`).
    PhysicalScan(u16),
    /// Raw Windows virtual-key code produced by [`scanned_character_key`].
    VirtualKey(u8),
}

/// Parsed hotkey chord.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HotkeySpec {
    pub modifiers: Vec<Modifier>,
    pub key: Key,
}

/// Parses a canonical hotkey spec such as `"Space"`, `"Ctrl+M"`, or
/// `"Ctrl+Shift+F5"` using the current target OS key table (matching Go's
/// `parseHotkeySpec`: includes Windows physical punctuation keys on Windows).
/// Empty specs return an error; see [`validate_hotkey_spec`] to accept empty
/// specs as an explicit unbind.
pub fn parse_hotkey_spec(spec: &str) -> Result<HotkeySpec, String> {
    parse_hotkey_spec_with_mode(spec, cfg!(target_os = "windows"))
}

/// Parses a canonical hotkey spec using the non-Windows (POSIX) key table
/// (`hotkeyspec_other.go`).
pub fn parse_hotkey_spec_posix(spec: &str) -> Result<HotkeySpec, String> {
    parse_hotkey_spec_with_mode(spec, false)
}

/// Parses a canonical hotkey spec including Windows physical punctuation keys
/// (`backquote`, `minus`, `bracketleft`, etc.) matching `hotkeyspec_windows.go`.
pub fn parse_hotkey_spec_windows(spec: &str) -> Result<HotkeySpec, String> {
    parse_hotkey_spec_with_mode(spec, true)
}

fn parse_hotkey_spec_with_mode(spec: &str, windows_keys: bool) -> Result<HotkeySpec, String> {
    let spec = spec.trim();
    if spec.is_empty() {
        return Err("empty hotkey spec".to_string());
    }
    let parts: Vec<&str> = spec.split('+').collect();
    let mut mods = Vec::with_capacity(parts.len().saturating_sub(1));
    for part in &parts[..parts.len() - 1] {
        let m = match part.trim().to_ascii_lowercase().as_str() {
            "ctrl" => Modifier::Ctrl,
            "alt" => Modifier::Alt,
            "shift" => Modifier::Shift,
            "win" => Modifier::Win,
            _ => return Err(format!("unknown modifier {part:?}")),
        };
        mods.push(m);
    }

    let raw_key = parts[parts.len() - 1];
    let name = raw_key.trim().to_ascii_lowercase();
    if name.is_empty() {
        return Err(format!("missing key in spec {spec:?}"));
    }

    if let Some(key) = lookup_common_key(&name)
        .or_else(|| lookup_function_key(&name))
        .or_else(|| lookup_extended_key(&name, windows_keys))
        .or_else(|| lookup_letter_or_digit(&name))
    {
        return Ok(HotkeySpec {
            modifiers: mods,
            key,
        });
    }

    Err(format!("unsupported key {raw_key:?}"))
}

/// Legacy hand-authored DE/EN single-character bindings accepted by Go's
/// `hotkeyspec_windows.go::platformSpecKey` alongside canonical key codes.
const LEGACY_LAYOUT_CHARS: &str = "öäüß+-.,#;:!?\"'[]{}()=<>/\\`~^&*%$@€|";

/// Validates a hotkey spec, accepting empty/whitespace-only specs as an
/// explicit unbind and legacy single-character DE/EN layout keys (such as `"ö"`
/// or `"Ctrl+ö"`) so existing user profiles can always be saved (`CLIENT-GAPS.md` Gap 19).
pub fn validate_hotkey_spec(spec: &str) -> Result<(), String> {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return Ok(());
    }
    match parse_hotkey_spec(trimmed) {
        Ok(_) => Ok(()),
        Err(err) => {
            // Handle literal '+' as the final key before splitting on '+' (e.g. "+" or "Ctrl++").
            let (mod_prefix, key_part) = if trimmed == "+" {
                ("", "+")
            } else if let Some(prefix) = trimmed.strip_suffix("++") {
                if prefix.trim().is_empty() {
                    return Err(err);
                }
                (prefix, "+")
            } else if let Some((prefix, last)) = trimmed.rsplit_once('+') {
                if prefix.trim().is_empty() {
                    return Err(err);
                }
                (prefix, last)
            } else {
                ("", trimmed)
            };
            if !mod_prefix.is_empty() {
                for part in mod_prefix.split('+') {
                    if !matches!(
                        part.trim().to_ascii_lowercase().as_str(),
                        "ctrl" | "alt" | "shift" | "win"
                    ) {
                        return Err(err);
                    }
                }
            }
            let lower = key_part.trim().to_lowercase();
            let mut chars = lower.chars();
            if let (Some(ch), None) = (chars.next(), chars.next())
                && LEGACY_LAYOUT_CHARS.contains(ch)
            {
                return Ok(());
            }
            Err(err)
        }
    }
}

/// Decomposes a Windows `VkKeyScanExW` result into required modifiers and
/// virtual key code (port of `scannedCharacterKey` in `hotkeyspec_windows.go`).
pub fn scanned_character_key(vk: u16) -> Option<(Vec<Modifier>, Key)> {
    if vk == 0xFFFF {
        return None;
    }
    let state = vk >> 8;
    if state & !7 != 0 {
        return None;
    }
    let mut mods = Vec::new();
    if state & 1 != 0 {
        mods.push(Modifier::Shift);
    }
    if state & 2 != 0 {
        mods.push(Modifier::Ctrl);
    }
    if state & 4 != 0 {
        mods.push(Modifier::Alt);
    }
    Some((mods, Key::VirtualKey((vk & 0xFF) as u8)))
}

fn lookup_common_key(name: &str) -> Option<Key> {
    Some(match name {
        "space" => Key::Space,
        "tab" => Key::Tab,
        "enter" | "return" => Key::Return,
        "escape" | "esc" => Key::Escape,
        "delete" | "del" => Key::Delete,
        "up" | "arrowup" => Key::Up,
        "down" | "arrowdown" => Key::Down,
        "left" | "arrowleft" => Key::Left,
        "right" | "arrowright" => Key::Right,
        "audiovolumeup" => Key::VolumeUp,
        "audiovolumedown" => Key::VolumeDown,
        "audiovolumemute" => Key::VolumeMute,
        "mediaplaypause" => Key::MediaPlayPause,
        "mediatracknext" => Key::MediaNext,
        "mediatrackprevious" => Key::MediaPrev,
        "mediastop" => Key::MediaStop,
        _ => return None,
    })
}

fn lookup_function_key(name: &str) -> Option<Key> {
    let rest = name.strip_prefix('f')?;
    if rest.is_empty() || !rest.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let n: u8 = rest.parse().ok()?;
    if (1..=24).contains(&n) {
        Some(Key::F(n))
    } else {
        None
    }
}

fn lookup_extended_key(name: &str, windows_keys: bool) -> Option<Key> {
    let common = match name {
        "backspace" => Some(Key::Backspace),
        "pageup" => Some(Key::PageUp),
        "pagedown" => Some(Key::PageDown),
        "home" => Some(Key::Home),
        "end" => Some(Key::End),
        "insert" => Some(Key::Insert),
        "capslock" => Some(Key::CapsLock),
        "numlock" => Some(Key::NumLock),
        "scrolllock" => Some(Key::ScrollLock),
        "pause" => Some(Key::Pause),
        "printscreen" => Some(Key::PrintScreen),
        "contextmenu" => Some(Key::ContextMenu),
        "numpad0" => Some(Key::Numpad(0)),
        "numpad1" => Some(Key::Numpad(1)),
        "numpad2" => Some(Key::Numpad(2)),
        "numpad3" => Some(Key::Numpad(3)),
        "numpad4" => Some(Key::Numpad(4)),
        "numpad5" => Some(Key::Numpad(5)),
        "numpad6" => Some(Key::Numpad(6)),
        "numpad7" => Some(Key::Numpad(7)),
        "numpad8" => Some(Key::Numpad(8)),
        "numpad9" => Some(Key::Numpad(9)),
        "numpadmultiply" => Some(Key::NumpadMultiply),
        "numpadadd" => Some(Key::NumpadAdd),
        "numpadsubtract" => Some(Key::NumpadSubtract),
        "numpaddecimal" => Some(Key::NumpadDecimal),
        "numpaddivide" => Some(Key::NumpadDivide),
        _ => None,
    };
    if common.is_some() || !windows_keys {
        return common;
    }
    Some(match name {
        "backquote" => Key::PhysicalScan(0x29),
        "minus" => Key::PhysicalScan(0x0C),
        "equal" => Key::PhysicalScan(0x0D),
        "bracketleft" => Key::PhysicalScan(0x1A),
        "bracketright" => Key::PhysicalScan(0x1B),
        "backslash" => Key::PhysicalScan(0x2B),
        "semicolon" => Key::PhysicalScan(0x27),
        "quote" => Key::PhysicalScan(0x28),
        "intlbackslash" => Key::PhysicalScan(0x56),
        "comma" => Key::PhysicalScan(0x33),
        "period" => Key::PhysicalScan(0x34),
        "slash" => Key::PhysicalScan(0x35),
        _ => return None,
    })
}

fn lookup_letter_or_digit(name: &str) -> Option<Key> {
    if name.len() != 1 {
        return None;
    }
    let b = name.as_bytes()[0];
    if b.is_ascii_lowercase() {
        Some(Key::Letter((b as char).to_ascii_uppercase()))
    } else if b.is_ascii_digit() {
        Some(Key::Digit(b as char))
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_hotkey_spec_accepts_legacy_layout_keys_including_plus() {
        for valid in [
            "", "Space", "Ctrl+M", "ö", "Ctrl+ö", "Alt+ü", "ß", "+", "Ctrl++",
        ] {
            assert!(
                validate_hotkey_spec(valid).is_ok(),
                "expected hotkey spec {valid:?} to be valid"
            );
        }
        for invalid in ["NotARealKey", "BadMod++", "Ctrl+", "++"] {
            assert!(
                validate_hotkey_spec(invalid).is_err(),
                "expected hotkey spec {invalid:?} to be rejected"
            );
        }
    }
}
