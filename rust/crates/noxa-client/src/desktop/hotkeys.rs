//! Global hotkeys, hotkey profile merging, passive Push-to-Talk (PTT) chord
//! polling, and Windows virtual-key resolution.
//!
//! Port of:
//! - `client/hotkeys.go`
//! - `client/hotkeyspec.go`, `hotkeyspec_other.go`, `hotkeyspec_windows.go`
//! - `client/ptt_other.go`, `ptt_windows.go`

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tracing::warn;

pub use crate::security::hotkeyspec::{
    HotkeySpec, Key, Modifier, parse_hotkey_spec, parse_hotkey_spec_posix,
    parse_hotkey_spec_windows, scanned_character_key, validate_hotkey_spec,
};
use crate::settings::Settings;

/// Full bindable hotkey action set (matching `hotkeyActions` in `hotkeys.go`).
pub const HOTKEY_ACTIONS: &[&str] = &[
    "ptt",
    "mute_toggle",
    "deafen_toggle",
    "whisper_reply",
    "compact_toggle",
    "zen_toggle",
];

/// Windows virtual-key constants used by passive chord polling (`ptt_windows.go`).
pub const VK_SHIFT: u16 = 0x10;
pub const VK_CONTROL: u16 = 0x11;
pub const VK_MENU: u16 = 0x12;
pub const VK_LWIN: u16 = 0x5B;
pub const VK_RWIN: u16 = 0x5C;

/// Bit flag identifying physical scan-code punctuation keys (`hotkeyspec_windows.go`).
pub const PHYSICAL_SCAN_KEY: u32 = 1 << 16;

/// Polling cadence of the passive PTT monitor (`10ms` in `ptt_windows.go`).
pub const PASSIVE_HOTKEY_POLL_INTERVAL: Duration = Duration::from_millis(10);

/// Legacy hand-authored DE/EN single-character bindings accepted via `VkKeyScanExW`.
pub const LEGACY_CHAR_BINDINGS: &str = "öäüß+-.,#;:!?\"'[]{}()=<>/\\`~^&*%$@€|";

/// Status payload emitted as `"hotkey_status"`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HotkeyStatus {
    pub action: String,
    pub registered: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub error: String,
}

/// Binding notification emitted as `"hotkey_binding"`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HotkeyBinding {
    pub action: String,
    pub spec: String,
}

/// Events emitted by [`HotkeyManager`] to the UI layer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HotkeyEvent {
    Triggered(String),
    Binding(HotkeyBinding),
    Status(HotkeyStatus),
}

/// Returns whether `action` is one of [`HOTKEY_ACTIONS`].
pub fn is_valid_hotkey_action(action: &str) -> bool {
    HOTKEY_ACTIONS.contains(&action)
}

/// Returns the default binding spec for `action` in `settings`.
pub fn hotkey_spec_for<'a>(settings: &'a Settings, action: &str) -> &'a str {
    match action {
        "ptt" => &settings.hotkey_ptt,
        "mute_toggle" => &settings.hotkey_mute,
        "deafen_toggle" => &settings.hotkey_deafen,
        "whisper_reply" => &settings.whisper_reply_hotkey,
        "compact_toggle" => &settings.hotkey_compact,
        "zen_toggle" => &settings.hotkey_zen,
        _ => "",
    }
}

/// Merges a named hotkey profile over the default bindings in `settings`
/// (`hotkeyProfileSpecs` in `hotkeys.go`).
pub fn hotkey_profile_specs(settings: &Settings, profile_name: &str) -> BTreeMap<String, String> {
    let mut specs = BTreeMap::new();
    for &action in HOTKEY_ACTIONS {
        specs.insert(
            action.to_string(),
            hotkey_spec_for(settings, action).to_string(),
        );
    }
    if profile_name.is_empty() || profile_name == "default" {
        return specs;
    }
    let Some(profile) = settings.hotkey_profiles.get(profile_name) else {
        return specs;
    };
    let overrides = [
        ("ptt", &profile.ptt),
        ("mute_toggle", &profile.mute_toggle),
        ("deafen_toggle", &profile.deafen_toggle),
        ("whisper_reply", &profile.whisper_reply),
        ("compact_toggle", &profile.compact_toggle),
        ("zen_toggle", &profile.zen_toggle),
    ];
    for (action, spec) in overrides {
        if !spec.is_empty() {
            specs.insert(action.to_string(), spec.clone());
        }
    }
    specs
}

/// Parses a hotkey spec with an optional Windows character-layout scanner
/// (emulating `VkKeyScanExW` for legacy single-rune DE/EN bindings such as `"!"`
/// or `"ö"`, appending required Shift/Ctrl/Alt modifiers without duplicates).
pub fn parse_hotkey_spec_with_char_scanner<F>(
    spec: &str,
    windows_keys: bool,
    scan_char: F,
) -> Result<HotkeySpec, String>
where
    F: Fn(char) -> Option<u16>,
{
    let direct = if windows_keys {
        parse_hotkey_spec_windows(spec)
    } else {
        parse_hotkey_spec_posix(spec)
    };
    if direct.is_ok() || !windows_keys {
        return direct;
    }

    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return Err("empty hotkey spec".to_string());
    }
    // Mirror `hotkeyspec::validate_hotkey_spec` for literal `"+"` and `"Ctrl++"`
    // while still rejecting `"++"` (empty modifier before trailing `"+"`).
    let (mod_parts, raw_key): (Vec<&str>, &str) = if trimmed == "+" {
        (Vec::new(), "+")
    } else if let Some(prefix) = trimmed.strip_suffix("++") {
        if prefix.trim().is_empty() {
            return Err("empty modifier".to_string());
        }
        (prefix.split('+').collect(), "+")
    } else {
        let parts: Vec<&str> = trimmed.split('+').collect();
        let (mods_slice, key) = parts.split_at(parts.len() - 1);
        (mods_slice.to_vec(), key[0])
    };
    let mut mods = Vec::with_capacity(mod_parts.len());
    for part in mod_parts {
        let m = match part.trim().to_ascii_lowercase().as_str() {
            "ctrl" => Modifier::Ctrl,
            "alt" => Modifier::Alt,
            "shift" => Modifier::Shift,
            "win" => Modifier::Win,
            _ => return Err(format!("unknown modifier {part:?}")),
        };
        mods.push(m);
    }
    let lower = raw_key.trim().to_lowercase();
    let mut chars = lower.chars();
    let Some(ch) = chars.next() else {
        return Err(format!("missing key in spec {trimmed:?}"));
    };
    if chars.next().is_none()
        && LEGACY_CHAR_BINDINGS.contains(ch)
        && let Some(vk) = scan_char(ch)
        && let Some((extra, key)) = scanned_character_key(vk)
    {
        for m in extra {
            if !mods.contains(&m) {
                mods.push(m);
            }
        }
        return Ok(HotkeySpec {
            modifiers: mods,
            key,
        });
    }
    Err(format!("unsupported key {raw_key:?}"))
}

/// Resolves a [`Key`] to a Windows virtual-key code (`windowsVirtualKey` in
/// `ptt_windows.go`), delegating physical scan codes to `map_scan`.
pub fn windows_virtual_key<F>(key: Key, map_scan: F) -> Option<u16>
where
    F: Fn(u16) -> u16,
{
    match key {
        Key::PhysicalScan(sc) => {
            let vk = map_scan(sc);
            (vk != 0).then_some(vk)
        }
        Key::VirtualKey(vk) => (vk != 0).then_some(u16::from(vk)),
        Key::Letter(c) if c.is_ascii_uppercase() => Some(0x41 + (c as u16 - b'A' as u16)),
        Key::Digit(c) if c.is_ascii_digit() => Some(0x30 + (c as u16 - b'0' as u16)),
        Key::F(n) if (1..=24).contains(&n) => Some(0x70 + u16::from(n - 1)),
        Key::Space => Some(0x20),
        Key::Tab => Some(0x09),
        Key::Return => Some(0x0D),
        Key::Escape => Some(0x1B),
        Key::Delete => Some(0x2E),
        Key::Up => Some(0x26),
        Key::Down => Some(0x28),
        Key::Left => Some(0x25),
        Key::Right => Some(0x27),
        Key::Backspace => Some(0x08),
        Key::PageUp => Some(0x21),
        Key::PageDown => Some(0x22),
        Key::End => Some(0x23),
        Key::Home => Some(0x24),
        Key::Insert => Some(0x2D),
        Key::CapsLock => Some(0x14),
        Key::NumLock => Some(0x90),
        Key::ScrollLock => Some(0x91),
        Key::Pause => Some(0x13),
        Key::PrintScreen => Some(0x2C),
        Key::ContextMenu => Some(0x5D),
        Key::Numpad(n) if n <= 9 => Some(0x60 + u16::from(n)),
        Key::NumpadMultiply => Some(0x6A),
        Key::NumpadAdd => Some(0x6B),
        Key::NumpadSubtract => Some(0x6D),
        Key::NumpadDecimal => Some(0x6E),
        Key::NumpadDivide => Some(0x6F),
        Key::VolumeMute => Some(0xAD),
        Key::VolumeDown => Some(0xAE),
        Key::VolumeUp => Some(0xAF),
        Key::MediaNext => Some(0xB0),
        Key::MediaPrev => Some(0xB1),
        Key::MediaStop => Some(0xB2),
        Key::MediaPlayPause => Some(0xB3),
        _ => None,
    }
}

/// Evaluates whether a chord `(modifiers, vk)` is currently depressed using a
/// key-state query predicate (port of `windowsChordPressedVK`).
pub fn windows_chord_pressed_vk<F>(modifiers: &[Modifier], vk: u16, key_pressed: F) -> bool
where
    F: Fn(u16) -> bool,
{
    key_pressed(vk) && modifiers_pressed(modifiers, key_pressed)
}

fn modifiers_pressed(modifiers: &[Modifier], key_pressed: impl Fn(u16) -> bool) -> bool {
    for &modifier in modifiers {
        let down = match modifier {
            Modifier::Shift => key_pressed(VK_SHIFT),
            Modifier::Ctrl => key_pressed(VK_CONTROL),
            Modifier::Alt => key_pressed(VK_MENU),
            Modifier::Win => key_pressed(VK_LWIN) || key_pressed(VK_RWIN),
        };
        if !down {
            return false;
        }
    }
    true
}

/// Every main key a shortcut can have, named as in `hotkey-input.js`.
const CAPTURE_KEYS: &str = "Numpad0 Numpad1 Numpad2 Numpad3 Numpad4 Numpad5 Numpad6 Numpad7 \
    Numpad8 Numpad9 NumpadAdd NumpadSubtract NumpadMultiply NumpadDivide NumpadDecimal \
    A B C D E F G H I J K L M N O P Q R S T U V W X Y Z 0 1 2 3 4 5 6 7 8 9 \
    F1 F2 F3 F4 F5 F6 F7 F8 F9 F10 F11 F12 F13 F14 F15 F16 F17 F18 F19 F20 F21 F22 F23 F24 \
    Backquote Minus Equal BracketLeft BracketRight Backslash Semicolon Quote IntlBackslash \
    Comma Period Slash Space Tab Enter Escape Backspace Delete Insert Home End PageUp PageDown \
    Up Down Left Right CapsLock NumLock ScrollLock Pause PrintScreen ContextMenu \
    AudioVolumeUp AudioVolumeDown AudioVolumeMute MediaPlayPause MediaTrackNext \
    MediaTrackPrevious MediaStop";

/// Reads a new shortcut from the live key state, which also knows the keys
/// that egui does not report or tell apart (numpad, Win, media, CapsLock).
pub struct HotkeyCapture {
    /// Name, virtual-key code and whether the key was down at the last look.
    keys: Vec<(&'static str, u16, bool)>,
    held: bool,
    pressed: Option<String>,
    /// Whether the window was in front at the last look.
    in_front: bool,
}

impl HotkeyCapture {
    /// Keys that are down now count only after they were released.
    fn new(map_scan: impl Fn(u16) -> u16, key_down: impl Fn(u16) -> bool) -> Self {
        let keys = CAPTURE_KEYS
            .split_whitespace()
            .filter_map(|name| {
                let vk = windows_virtual_key(parse_hotkey_spec_windows(name).ok()?.key, &map_scan)?;
                Some((name, vk, key_down(vk)))
            })
            .collect();
        Self {
            keys,
            held: true,
            pressed: None,
            in_front: true,
        }
    }

    /// Notes the first shortcut that is pressed. The keys that cancel and
    /// clear the recording and those that switch windows are left alone.
    /// Keys for another window do not count, but a shortcut that opens it does.
    // A tap shorter than one look is lost, as it is for the shortcuts in use.
    fn poll(&mut self, in_front: bool, key_down: impl Fn(u16) -> bool) {
        let was_in_front = std::mem::replace(&mut self.in_front, in_front);
        let [ctrl, alt, shift] = [VK_CONTROL, VK_MENU, VK_SHIFT].map(&key_down);
        let win = key_down(VK_LWIN) || key_down(VK_RWIN);
        let mut held = ctrl || alt || shift || win;
        let plain = !held;
        let mut found = None;
        for (name, vk, was_down) in &mut self.keys {
            let down = key_down(*vk);
            held |= down;
            let reserved = match *name {
                "Escape" => plain || ctrl || alt || win,
                "Tab" => alt || win,
                "Backspace" | "Delete" => plain,
                _ => false,
            };
            let switches = ctrl || alt || win || *name == "PrintScreen";
            let counts = was_in_front && (in_front || switches);
            if down && !*was_down && !reserved && counts && found.is_none() {
                found = Some(*name);
            }
            *was_down = down;
        }
        self.held = held;
        let modifiers = [
            (ctrl, "Ctrl+"),
            (alt, "Alt+"),
            (shift, "Shift+"),
            (win, "Win+"),
        ];
        if let (Some(key), None) = (found, &self.pressed) {
            let held = modifiers.iter().filter(|(down, _)| *down);
            self.pressed = Some(held.map(|(_, name)| *name).chain([key]).collect());
        }
    }
}

/// Pure edge-detecting state machine for passive hotkey polling (`ptt_windows.go`).
#[derive(Debug, Clone)]
pub struct PassiveChordState {
    spec: HotkeySpec,
    down: bool,
}

impl PassiveChordState {
    pub fn new(spec: HotkeySpec) -> Self {
        Self { spec, down: false }
    }

    /// Watches `action` from now on. A toggle whose key is already down, such
    /// as one that was just recorded in the settings, waits for the next press.
    /// Push-to-talk goes on, so that rebinding does not cut the user off.
    pub fn start<M, K>(action: &str, spec: HotkeySpec, map_scan: M, key_pressed: K) -> Self
    where
        M: Fn(u16) -> u16,
        K: Fn(u16) -> bool,
    {
        let mut chord = Self::new(spec);
        if action != "ptt" {
            chord.poll(map_scan, key_pressed);
        }
        chord
    }

    /// Evaluates one poll tick and returns `Some(true)` on key-down transition,
    /// `Some(false)` on key-up transition, or `None` when unchanged.
    pub fn poll<M, K>(&mut self, map_scan: M, key_pressed: K) -> Option<bool>
    where
        M: Fn(u16) -> u16,
        K: Fn(u16) -> bool,
    {
        let pressed = windows_virtual_key(self.spec.key, map_scan)
            .is_some_and(|vk| windows_chord_pressed_vk(&self.spec.modifiers, vk, key_pressed));
        if pressed == self.down {
            return None;
        }
        self.down = pressed;
        Some(pressed)
    }

    /// Releases a held chord on cancellation, returning `true` if a key-up
    /// notification must be emitted.
    pub fn cancel(&mut self) -> bool {
        if self.down {
            self.down = false;
            true
        } else {
            false
        }
    }

    pub fn is_down(&self) -> bool {
        self.down
    }
}

/// Handle representing one active OS hotkey registration or passive monitor.
pub trait HotkeyRegistrationHandle: Send + Sync {
    fn stop(&self);
}

/// Callback invoked by a hotkey backend when a chord transitions down (`true`)
/// or up (`false`).
pub type HotkeyPressCallback = Arc<dyn Fn(bool) + Send + Sync>;

/// Platform backend for global hotkey registration (passive or exclusive).
pub trait HotkeyBackend: Send + Sync {
    fn passive_available(&self) -> bool;
    fn register(
        &self,
        action: &str,
        spec: &HotkeySpec,
        on_press: HotkeyPressCallback,
    ) -> Result<Arc<dyn HotkeyRegistrationHandle>, String>;

    /// Optional layout-aware single-character key scan (`VkKeyScanExW` on
    /// Windows). Returns the packed `(shift_state << 8) | vk` word, or `None`
    /// when unavailable or unmapped.
    fn scan_character(&self, _ch: char) -> Option<u16> {
        None
    }

    /// The virtual-key code of a physical key in the current layout, 0 if none.
    fn map_scan_code(&self, _scan_code: u16) -> u16 {
        0
    }

    /// Whether the key with this Windows virtual-key code is down now.
    fn key_down(&self, _vk: u16) -> bool {
        false
    }

    /// Whether keys go to a window of this client now.
    fn window_in_front(&self) -> bool {
        true
    }
}

/// Default portable backend reporting passive hotkeys unavailable and returning
/// a clean registration error off desktop OS integration (`ptt_other.go`).
#[derive(Debug, Default, Clone, Copy)]
pub struct UnsupportedHotkeyBackend;

impl HotkeyBackend for UnsupportedHotkeyBackend {
    fn passive_available(&self) -> bool {
        false
    }

    fn register(
        &self,
        action: &str,
        _spec: &HotkeySpec,
        _on_press: HotkeyPressCallback,
    ) -> Result<Arc<dyn HotkeyRegistrationHandle>, String> {
        Err(format!(
            "{action}: passive hotkeys are unavailable on this platform"
        ))
    }
}

struct ActiveRegistration {
    spec: HotkeySpec,
    handle: Option<Arc<dyn HotkeyRegistrationHandle>>,
    pressed: bool,
}

struct HotkeyManagerInner {
    closed: bool,
    allow_registration: bool,
    windows_keys: bool,
    profile: String,
    generations: HashMap<String, u64>,
    registrations: HashMap<String, ActiveRegistration>,
}

/// Generation-fenced global hotkey & PTT manager (`client/hotkeys.go`).
pub struct HotkeyManager {
    backend: Arc<dyn HotkeyBackend>,
    emit: Arc<dyn Fn(HotkeyEvent) + Send + Sync>,
    /// Serializes event emission with registration replacement and closure.
    /// Lock order: always `emit_mu` before `inner`.
    emit_mu: Mutex<()>,
    inner: Mutex<HotkeyManagerInner>,
}

impl HotkeyManager {
    pub fn new(
        backend: Arc<dyn HotkeyBackend>,
        emit: Arc<dyn Fn(HotkeyEvent) + Send + Sync>,
    ) -> Arc<Self> {
        Arc::new(Self {
            backend,
            emit,
            emit_mu: Mutex::new(()),
            inner: Mutex::new(HotkeyManagerInner {
                closed: false,
                allow_registration: true,
                windows_keys: cfg!(target_os = "windows"),
                profile: String::new(),
                generations: HashMap::new(),
                registrations: HashMap::new(),
            }),
        })
    }

    /// Controls whether OS-level registration runs (disabled in tests that only
    /// check validation/binding events, matching `allowHotkeyRegistration`).
    pub fn set_allow_registration(&self, allow: bool) {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .allow_registration = allow;
    }

    /// Overrides whether Windows physical punctuation scan keys are parsed.
    pub fn set_windows_keys(&self, enabled: bool) {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .windows_keys = enabled;
    }

    /// Returns the currently selected hotkey profile (`""` for default).
    pub fn active_profile(&self) -> String {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .profile
            .clone()
    }

    /// Updates the selected hotkey profile without re-registering OS hotkeys
    /// (used while global hotkeys are temporarily suspended during recording).
    pub fn set_active_profile(&self, name: &str) -> bool {
        let normalized = if name == "default" { "" } else { name };
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let same = guard.profile == normalized;
        guard.profile = normalized.to_string();
        !same
    }

    /// Switches the active profile and re-applies bindings only when the
    /// profile actually changed (preventing a held PTT key from being dropped).
    pub fn apply_hotkey_profile(self: &Arc<Self>, name: &str, settings: &Settings) -> bool {
        let changed = self.set_active_profile(name);
        if changed {
            self.apply_settings_hotkeys(settings);
        }
        changed
    }

    /// Reports whether the hotkey chord described by `spec` is physically
    /// pressed right now.
    ///
    /// Returns `Some(false)` when `spec` is empty, invalid, or any required
    /// modifier is up; `Some(true)` when the backend confirms all chord keys are
    /// down; and `None` when the backend cannot query live key state (non-passive
    /// platforms or unmapped physical scan keys).
    pub fn spec_chord_pressed(&self, spec: &str) -> Option<bool> {
        let spec = spec.trim();
        if spec.is_empty() {
            return Some(false);
        }
        if !self.backend.passive_available() {
            return None;
        }
        let windows_keys = self
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .windows_keys;
        let Ok(parsed) = self.parse_spec(spec, windows_keys) else {
            return Some(false);
        };
        if !modifiers_pressed(&parsed.modifiers, |vk| self.backend.key_down(vk)) {
            return Some(false);
        }
        windows_virtual_key(parsed.key, |sc| self.backend.map_scan_code(sc))
            .map(|vk| self.backend.key_down(vk))
    }

    /// Starts to record a new shortcut; `None` when the backend cannot read keys.
    /// It ends when the returned capture is dropped.
    pub fn start_capture(&self) -> Option<Arc<Mutex<HotkeyCapture>>> {
        if !self.backend.passive_available() {
            return None;
        }
        let capture = Arc::new(Mutex::new(HotkeyCapture::new(
            |scan| self.backend.map_scan_code(scan),
            |vk| self.backend.key_down(vk),
        )));
        // A short tap must not fall between two frames of a busy window.
        let (watched, backend) = (Arc::downgrade(&capture), Arc::clone(&self.backend));
        std::thread::spawn(move || {
            while let Some(capture) = watched.upgrade() {
                let mut keys = capture.lock().unwrap_or_else(|e| e.into_inner());
                keys.poll(backend.window_in_front(), |vk| backend.key_down(vk));
                drop(keys);
                drop(capture);
                std::thread::sleep(PASSIVE_HOTKEY_POLL_INTERVAL);
            }
        });
        Some(capture)
    }

    /// Takes the shortcut that was pressed and tells whether keys are down now.
    pub fn poll_capture(&self, capture: &Mutex<HotkeyCapture>) -> (Option<String>, bool) {
        let mut keys = capture.lock().unwrap_or_else(|e| e.into_inner());
        keys.poll(self.backend.window_in_front(), |vk| {
            self.backend.key_down(vk)
        });
        (keys.pressed.take(), keys.held)
    }

    /// Reports whether the effective chord bound to `action` under `settings`
    /// and the active profile is physically pressed right now.
    pub fn action_chord_pressed(&self, settings: &Settings, action: &str) -> Option<bool> {
        let profile = self.active_profile();
        let specs = hotkey_profile_specs(settings, &profile);
        let spec = specs.get(action).map(String::as_str).unwrap_or("");
        self.spec_chord_pressed(spec)
    }

    /// Applies every bindable action from `settings` merged with the active profile.
    pub fn apply_settings_hotkeys(self: &Arc<Self>, settings: &Settings) {
        let profile = self.active_profile();
        let specs = hotkey_profile_specs(settings, &profile);
        for &action in HOTKEY_ACTIONS {
            let spec = specs.get(action).map(String::as_str).unwrap_or("");
            self.apply_hotkey(action, spec);
        }
    }

    fn parse_spec(&self, spec: &str, windows_keys: bool) -> Result<HotkeySpec, String> {
        parse_hotkey_spec_with_char_scanner(spec, windows_keys, |ch| {
            self.backend.scan_character(ch)
        })
    }

    /// Validates and updates one action in `settings`, then rebinds it.
    pub fn set_hotkey(
        self: &Arc<Self>,
        settings: &mut Settings,
        action: &str,
        spec: &str,
    ) -> Result<(), String> {
        if !is_valid_hotkey_action(action) {
            return Err(format!("unknown action {action}"));
        }
        let spec = spec.trim();
        let windows_keys = self
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .windows_keys;
        if !spec.is_empty() {
            self.parse_spec(spec, windows_keys).map(|_| ())?;
        }
        match action {
            "ptt" => settings.hotkey_ptt = spec.to_string(),
            "mute_toggle" => settings.hotkey_mute = spec.to_string(),
            "deafen_toggle" => settings.hotkey_deafen = spec.to_string(),
            "whisper_reply" => settings.whisper_reply_hotkey = spec.to_string(),
            "compact_toggle" => settings.hotkey_compact = spec.to_string(),
            "zen_toggle" => settings.hotkey_zen = spec.to_string(),
            _ => unreachable!(),
        }
        self.apply_settings_hotkeys(settings);
        Ok(())
    }

    /// Validates and updates the legacy 3-action hotkey triplet (`SetHotkeys`).
    pub fn set_hotkeys(
        self: &Arc<Self>,
        settings: &mut Settings,
        ptt_spec: &str,
        mute_spec: &str,
        whisper_reply_spec: &str,
    ) -> Result<(), String> {
        let ptt_spec = ptt_spec.trim();
        let mute_spec = mute_spec.trim();
        let whisper_reply_spec = whisper_reply_spec.trim();
        let windows_keys = self
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .windows_keys;
        let check = |label: &str, s: &str| -> Result<(), String> {
            if s.is_empty() {
                return Ok(());
            }
            self.parse_spec(s, windows_keys)
                .map(|_| ())
                .map_err(|e| format!("{label}: {e}"))
        };
        check("ptt", ptt_spec)?;
        check("mute", mute_spec)?;
        check("whisper reply", whisper_reply_spec)?;
        settings.hotkey_ptt = ptt_spec.to_string();
        settings.hotkey_mute = mute_spec.to_string();
        settings.whisper_reply_hotkey = whisper_reply_spec.to_string();
        self.apply_settings_hotkeys(settings);
        Ok(())
    }

    /// Tears down any prior registration for `action` and binds `spec`
    /// (or unbinds when `spec` is empty).
    pub fn apply_hotkey(self: &Arc<Self>, action: &str, spec: &str) {
        let spec = spec.trim();
        let (generation, prev_handle, allow_reg, windows_keys) = {
            let _emit_guard = self.emit_mu.lock().unwrap_or_else(|e| e.into_inner());
            let (generation, prev_handle, release_ptt, allow_reg, windows_keys) = {
                let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                if guard.closed {
                    return;
                }
                let gen_entry = guard.generations.entry(action.to_string()).or_insert(0);
                *gen_entry += 1;
                let generation = *gen_entry;
                let mut prev_handle = None;
                let mut release_ptt = false;
                if let Some(reg) = guard.registrations.remove(action) {
                    if action == "ptt" && reg.pressed {
                        release_ptt = true;
                    }
                    prev_handle = reg.handle;
                }
                (
                    generation,
                    prev_handle,
                    release_ptt,
                    guard.allow_registration,
                    guard.windows_keys,
                )
            };

            if release_ptt {
                (self.emit)(HotkeyEvent::Triggered("ptt_up".to_string()));
            }
            (self.emit)(HotkeyEvent::Binding(HotkeyBinding {
                action: action.to_string(),
                spec: spec.to_string(),
            }));
            (generation, prev_handle, allow_reg, windows_keys)
        };

        if let Some(handle) = prev_handle {
            handle.stop();
        }

        if spec.is_empty() {
            return;
        }

        let parsed = match self.parse_spec(spec, windows_keys) {
            Ok(s) => s,
            Err(err) => {
                warn!(action, spec, error = %err, "invalid hotkey spec");
                self.publish_status(
                    HotkeyStatus {
                        action: action.to_string(),
                        registered: false,
                        error: err,
                    },
                    generation,
                );
                return;
            }
        };

        if !allow_reg {
            return;
        }

        // Pre-insert the registration slot before calling `backend.register` so
        // an immediate key-down callback fired during registration is never dropped.
        let pre_inserted = {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if guard.closed
                || guard.generations.get(action).copied() != Some(generation)
                || guard.registrations.contains_key(action)
            {
                false
            } else {
                guard.registrations.insert(
                    action.to_string(),
                    ActiveRegistration {
                        spec: parsed.clone(),
                        handle: None,
                        pressed: false,
                    },
                );
                true
            }
        };
        if !pre_inserted {
            return;
        }

        let weak = Arc::downgrade(self);
        let action_owned = action.to_string();
        let on_press: HotkeyPressCallback = Arc::new(move |pressed| {
            if let Some(mgr) = weak.upgrade() {
                mgr.publish_press(&action_owned, generation, pressed);
            }
        });

        match self.backend.register(action, &parsed, on_press) {
            Ok(handle) => {
                let stale = {
                    let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                    if guard.closed || guard.generations.get(action).copied() != Some(generation) {
                        true
                    } else if let Some(reg) = guard.registrations.get_mut(action) {
                        reg.handle = Some(Arc::clone(&handle));
                        false
                    } else {
                        true
                    }
                };
                if stale {
                    handle.stop();
                    return;
                }
                self.publish_status(
                    HotkeyStatus {
                        action: action.to_string(),
                        registered: true,
                        error: String::new(),
                    },
                    generation,
                );
            }
            Err(err) => {
                warn!(action, error = %err, "hotkey registration disabled");
                let _emit_guard = self.emit_mu.lock().unwrap_or_else(|e| e.into_inner());
                let (release_ptt, still_current) = {
                    let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                    if guard.generations.get(action).copied() == Some(generation) {
                        let release_ptt = guard
                            .registrations
                            .remove(action)
                            .is_some_and(|reg| action == "ptt" && reg.pressed);
                        (release_ptt, !guard.closed)
                    } else {
                        (false, false)
                    }
                };
                if release_ptt {
                    (self.emit)(HotkeyEvent::Triggered("ptt_up".to_string()));
                }
                if still_current {
                    (self.emit)(HotkeyEvent::Status(HotkeyStatus {
                        action: action.to_string(),
                        registered: false,
                        error: err,
                    }));
                }
            }
        }
    }

    /// Other modifiers may be down while a shortcut is pressed (running in a
    /// game with Shift), but Ctrl+Shift+M must not do what Ctrl+M does as well.
    fn longer_chord_held(&self, guard: &HotkeyManagerInner, action: &str) -> bool {
        let Some(own) = guard.registrations.get(action).map(|reg| &reg.spec) else {
            return false;
        };
        // One key can be bound under several names: `1` and, with Shift, `!`.
        let key_of = |spec: &HotkeySpec| {
            windows_virtual_key(spec.key, |scan| self.backend.map_scan_code(scan))
        };
        let Some(own_key) = key_of(own) else {
            return false;
        };
        guard.registrations.values().any(|other| {
            key_of(&other.spec) == Some(own_key)
                && other.spec.modifiers.len() > own.modifiers.len()
                && own
                    .modifiers
                    .iter()
                    .all(|m| other.spec.modifiers.contains(m))
                && modifiers_pressed(&other.spec.modifiers, |vk| self.backend.key_down(vk))
        })
    }

    /// Publishes a press/release transition if `generation` is still current.
    pub fn publish_press(&self, action: &str, generation: u64, pressed: bool) {
        let _emit_guard = self.emit_mu.lock().unwrap_or_else(|e| e.into_inner());
        let to_emit = {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if guard.closed || guard.generations.get(action).copied() != Some(generation) {
                return;
            }
            if pressed && action != "ptt" && self.longer_chord_held(&guard, action) {
                return;
            }
            let Some(reg) = guard.registrations.get_mut(action) else {
                return;
            };
            if action == "ptt" {
                if reg.pressed == pressed {
                    return;
                }
                reg.pressed = pressed;
                if pressed {
                    Some("ptt_down".to_string())
                } else {
                    Some("ptt_up".to_string())
                }
            } else if pressed {
                Some(action.to_string())
            } else {
                None
            }
        };
        if let Some(ev) = to_emit {
            (self.emit)(HotkeyEvent::Triggered(ev));
        }
    }

    fn publish_status(&self, status: HotkeyStatus, generation: u64) {
        let _emit_guard = self.emit_mu.lock().unwrap_or_else(|e| e.into_inner());
        let should_emit = {
            let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            !guard.closed && guard.generations.get(&status.action).copied() == Some(generation)
        };
        if should_emit {
            (self.emit)(HotkeyEvent::Status(status));
        }
    }

    /// Stops all live registrations, releases any held PTT key, and prevents
    /// any subsequent event emission.
    pub fn close(&self) {
        let handles: Vec<Arc<dyn HotkeyRegistrationHandle>> = {
            let _emit_guard = self.emit_mu.lock().unwrap_or_else(|e| e.into_inner());
            let (release_ptt, handles) = {
                let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                guard.closed = true;
                let mut release_ptt = false;
                let mut handles = Vec::new();
                for (action, reg) in guard.registrations.drain() {
                    if action == "ptt" && reg.pressed {
                        release_ptt = true;
                    }
                    if let Some(handle) = reg.handle {
                        handles.push(handle);
                    }
                }
                (release_ptt, handles)
            };
            if release_ptt {
                (self.emit)(HotkeyEvent::Triggered("ptt_up".to_string()));
            }
            handles
        };
        for handle in handles {
            handle.stop();
        }
    }
}

/// Simple stoppable handle helper for backend implementations and tests.
#[derive(Debug, Default)]
pub struct FlagRegistrationHandle {
    stopped: AtomicBool,
}

impl FlagRegistrationHandle {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn is_stopped(&self) -> bool {
        self.stopped.load(Ordering::Acquire)
    }
}

impl HotkeyRegistrationHandle for FlagRegistrationHandle {
    fn stop(&self) {
        self.stopped.store(true, Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_hotkey_spec_with_char_scanner_handles_literal_plus() {
        // Simulated VkKeyScanExW for '+' on a German layout (VK_OEM_PLUS = 0xBB, no shift).
        let scanner = |ch: char| -> Option<u16> {
            match ch {
                '+' => Some(0xBB),
                'ö' => Some(0xC0),
                _ => None,
            }
        };

        let bare_plus = parse_hotkey_spec_with_char_scanner("+", true, scanner)
            .expect("bare '+' must parse for Windows char scanner");
        assert!(bare_plus.modifiers.is_empty());
        assert_eq!(bare_plus.key, Key::VirtualKey(0xBB));

        let ctrl_plus = parse_hotkey_spec_with_char_scanner("Ctrl++", true, scanner)
            .expect("Ctrl++ must parse for Windows char scanner");
        assert_eq!(ctrl_plus.modifiers, vec![Modifier::Ctrl]);
        assert_eq!(ctrl_plus.key, Key::VirtualKey(0xBB));

        assert!(
            parse_hotkey_spec_with_char_scanner("++", true, scanner).is_err(),
            "empty modifier '++' must be rejected"
        );
    }

    /// Keys that are down, by virtual-key code, and the bound callbacks.
    #[derive(Default)]
    struct FakeKeys {
        down: Mutex<Vec<u16>>,
        behind: AtomicBool,
        press: Mutex<HashMap<String, HotkeyPressCallback>>,
    }

    impl HotkeyBackend for FakeKeys {
        fn passive_available(&self) -> bool {
            true
        }
        fn register(
            &self,
            action: &str,
            _: &HotkeySpec,
            on_press: HotkeyPressCallback,
        ) -> Result<Arc<dyn HotkeyRegistrationHandle>, String> {
            let mut press = self.press.lock().unwrap();
            press.insert(action.to_owned(), on_press);
            Ok(FlagRegistrationHandle::new())
        }
        fn scan_character(&self, ch: char) -> Option<u16> {
            (ch == '!').then_some(0x131)
        }
        fn key_down(&self, vk: u16) -> bool {
            self.down.lock().unwrap().contains(&vk)
        }
        fn window_in_front(&self) -> bool {
            !self.behind.load(Ordering::Relaxed)
        }
    }

    #[test]
    fn a_longer_shortcut_does_not_trigger_the_shorter_one() {
        let keys = Arc::new(FakeKeys::default());
        let events = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&events);
        let manager = HotkeyManager::new(
            Arc::clone(&keys) as Arc<dyn HotkeyBackend>,
            Arc::new(move |event| {
                if let HotkeyEvent::Triggered(name) = event {
                    sink.lock().unwrap().push(name);
                }
            }),
        );
        manager.apply_hotkey("mute_toggle", "Ctrl+M");
        manager.apply_hotkey("deafen_toggle", "Ctrl+Shift+M");
        manager.apply_hotkey("ptt", "M");
        // What the monitors report while these keys are down.
        let press = |down: &[u16], actions: &[&str]| {
            *keys.down.lock().unwrap() = down.to_vec();
            for action in actions {
                keys.press.lock().unwrap()[*action](true);
                keys.press.lock().unwrap()[*action](false);
            }
            std::mem::take(&mut *events.lock().unwrap())
        };
        let m = 0x4D;
        assert_eq!(
            press(
                &[VK_CONTROL, VK_SHIFT, m],
                &["mute_toggle", "deafen_toggle"]
            ),
            ["deafen_toggle"]
        );
        assert_eq!(press(&[VK_CONTROL, m], &["mute_toggle"]), ["mute_toggle"]);
        // A modifier that belongs to no shortcut changes nothing, as before.
        assert_eq!(
            press(&[VK_CONTROL, VK_MENU, m], &["mute_toggle"]),
            ["mute_toggle"]
        );
        assert_eq!(
            press(&[VK_CONTROL, VK_SHIFT, m], &["ptt"]),
            ["ptt_down", "ptt_up"]
        );

        // `!` is Shift+1, so both shortcuts use the same key.
        manager.set_windows_keys(true);
        manager.apply_hotkey("mute_toggle", "Ctrl+1");
        manager.apply_hotkey("deafen_toggle", "Ctrl+!");
        assert_eq!(
            press(
                &[VK_CONTROL, VK_SHIFT, 0x31],
                &["mute_toggle", "deafen_toggle"]
            ),
            ["deafen_toggle"]
        );
    }

    #[test]
    fn a_toggle_key_that_is_still_held_does_not_fire_when_it_is_bound() {
        let spec = parse_hotkey_spec("F8").unwrap();
        let mut toggle = PassiveChordState::start("mute_toggle", spec.clone(), |_| 0, |_| true);
        assert_eq!(toggle.poll(|_| 0, |_| true), None);
        assert_eq!(toggle.poll(|_| 0, |_| false), Some(false));
        assert_eq!(toggle.poll(|_| 0, |_| true), Some(true));
        let mut ptt = PassiveChordState::start("ptt", spec, |_| 0, |_| true);
        assert_eq!(ptt.poll(|_| 0, |_| true), Some(true));
    }

    #[test]
    fn recording_reads_the_keys_that_egui_does_not_know() {
        let map_scan = |scan| if scan == 0x56 { 0xE2 } else { 0 };
        // Enter pressed the "Record" button and is still down.
        let mut capture = HotkeyCapture::new(map_scan, |vk| vk == 0x0D);
        let mut hold = |down: &[u16]| {
            capture.poll(true, |vk| down.contains(&vk));
            (capture.pressed.take(), capture.held)
        };
        assert_eq!(hold(&[0x0D]), (None, true));
        assert_eq!(hold(&[]), (None, false));
        for (down, name) in [
            (&[0x61][..], "Numpad1"),
            (&[VK_CONTROL, 0x14], "Ctrl+CapsLock"),
            (&[0x13], "Pause"),
            (&[0x2C], "PrintScreen"),
            (&[0xB3], "MediaPlayPause"),
            (&[VK_CONTROL, VK_SHIFT, 0xE2], "Ctrl+Shift+IntlBackslash"),
            (&[VK_MENU, VK_LWIN, 0x41], "Alt+Win+A"),
            (&[VK_CONTROL, 0x43], "Ctrl+C"),
            (&[VK_CONTROL, 0x58], "Ctrl+X"),
            (&[VK_CONTROL, 0x56], "Ctrl+V"),
            (&[VK_CONTROL, 0x2D], "Ctrl+Insert"),
            (&[VK_SHIFT, 0x2D], "Shift+Insert"),
            (&[VK_SHIFT, 0x2E], "Shift+Delete"),
        ] {
            assert_eq!(hold(down), (Some(name.to_owned()), true));
            assert_eq!(hold(down), (None, true), "{name} counts once");
            assert!(parse_hotkey_spec_windows(name).is_ok(), "{name}");
            assert_eq!(hold(&[]), (None, false));
        }
        // Escape cancels, Delete clears, Alt+Tab leaves the window.
        for down in [&[0x1B][..], &[0x2E], &[0x08], &[VK_MENU, 0x09]] {
            assert_eq!(hold(down), (None, true));
            hold(&[]);
        }
        // A modifier that is let go last still counts as held.
        assert_eq!(hold(&[VK_CONTROL]), (None, true));
    }

    #[test]
    fn a_tap_while_the_window_is_busy_is_recorded() {
        let keys = Arc::new(FakeKeys::default());
        let backend = Arc::clone(&keys) as Arc<dyn HotkeyBackend>;
        let manager = HotkeyManager::new(backend, Arc::new(|_| {}));
        let capture = manager.start_capture().unwrap();
        *keys.down.lock().unwrap() = vec![0x61];
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while capture.lock().unwrap().pressed.is_none() {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }
        keys.down.lock().unwrap().clear();
        let numpad = Some("Numpad1".to_owned());
        assert_eq!(manager.poll_capture(&capture), (numpad, false));
        assert_eq!(manager.poll_capture(&capture), (None, false));
    }

    #[test]
    fn keys_for_another_window_are_not_recorded() {
        let mut capture = HotkeyCapture::new(|_| 0, |_| false);
        // Win+E opens the other window itself.
        capture.poll(false, |vk| [VK_LWIN, 0x45].contains(&vk));
        assert_eq!(capture.pressed.take().as_deref(), Some("Win+E"));
        // Another window was clicked just before this key.
        capture.poll(true, |_| false);
        capture.poll(false, |vk| vk == 0x41);
        assert_eq!(capture.pressed, None);
        capture.poll(false, |_| false);
        capture.poll(false, |vk| vk == 0x41);
        // Still down when the user comes back.
        capture.poll(true, |vk| vk == 0x41);
        assert_eq!(capture.pressed, None);
        // Enter closed a dialog of the other window.
        capture.poll(false, |_| false);
        capture.poll(true, |vk| vk == 0x0D);
        assert_eq!(capture.pressed, None);
        capture.poll(true, |_| false);
        capture.poll(true, |vk| vk == 0x41);
        assert_eq!(capture.pressed.as_deref(), Some("A"));

        let keys = Arc::new(FakeKeys::default());
        let backend = Arc::clone(&keys) as Arc<dyn HotkeyBackend>;
        let manager = HotkeyManager::new(backend, Arc::new(|_| {}));
        let capture = manager.start_capture().unwrap();
        keys.behind.store(true, Ordering::Relaxed);
        manager.poll_capture(&capture);
        *keys.down.lock().unwrap() = vec![0x41];
        assert_eq!(manager.poll_capture(&capture), (None, true));
        std::thread::sleep(PASSIVE_HOTKEY_POLL_INTERVAL * 5);
        assert_eq!(manager.poll_capture(&capture), (None, true));
    }

    #[test]
    fn every_recorded_key_is_a_valid_shortcut() {
        for name in CAPTURE_KEYS.split_whitespace() {
            assert!(parse_hotkey_spec_windows(name).is_ok(), "{name}");
        }
    }

    #[test]
    fn action_chord_pressed_and_set_active_profile_respect_live_key_state() {
        let keys = Arc::new(FakeKeys::default());
        let manager = HotkeyManager::new(
            Arc::clone(&keys) as Arc<dyn HotkeyBackend>,
            Arc::new(|_| {}),
        );
        let mut settings = Settings {
            hotkey_ptt: "Ctrl+Space".to_owned(),
            ..Default::default()
        };
        settings.hotkey_profiles.insert(
            "gaming".to_owned(),
            crate::settings::HotkeyProfile {
                ptt: "F8".to_owned(),
                ..Default::default()
            },
        );

        assert_eq!(manager.action_chord_pressed(&settings, "ptt"), Some(false));
        *keys.down.lock().unwrap() = vec![0x20];
        assert_eq!(
            manager.action_chord_pressed(&settings, "ptt"),
            Some(false),
            "missing Ctrl modifier must report chord not pressed"
        );
        *keys.down.lock().unwrap() = vec![VK_CONTROL, 0x20];
        assert_eq!(manager.action_chord_pressed(&settings, "ptt"), Some(true));

        assert!(manager.set_active_profile("gaming"));
        assert_eq!(manager.active_profile(), "gaming");
        assert!(
            keys.press.lock().unwrap().is_empty(),
            "set_active_profile must not register hotkeys while suspended"
        );
        assert_eq!(
            manager.action_chord_pressed(&settings, "ptt"),
            Some(false),
            "gaming profile uses F8 which is not down"
        );
        *keys.down.lock().unwrap() = vec![0x77];
        assert_eq!(manager.action_chord_pressed(&settings, "ptt"), Some(true));
    }
}
