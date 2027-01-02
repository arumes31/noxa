//! Settings dialog: tab rail, search, save/reset bar and shared row helpers. One file per page.

mod account;
mod appearance;
mod audio;
mod devices;
mod gaming_overlay;
mod hotkeys;
mod network;
mod notifications;
mod updates;
mod video;

use egui::{
    Align2, Color32, CornerRadius, CursorIcon, Rect, ScrollArea, Sense, Stroke, StrokeKind, Ui,
    Vec2, WidgetInfo, accesskit::Role, pos2, vec2,
};

use crate::audio_catalog::SpeechLocale;
use crate::model::{DialogState, SettingsTab, UiAction, UiState, sanitize_display_text};
use crate::theme::Theme;
use crate::voice_model::AudioDeviceItem;
use crate::widgets::{
    BadgeTone, ButtonVariant, Icon, badge_pill, button, modal_frame, paint_icon, search_input,
};

/// Central availability registry for settings whose runtime effect is still
/// landing on parallel branches (`REVIEW-584-585.md` #1). Each branch flips its
/// own flag to `true` here when wired so no control looks active without effect.
pub(crate) struct SettingsFeatureAvailability {
    pub read_receipts_and_typing: bool, // feat/client-events-speech
    pub link_previews: bool,            // feat/client-link-previews
    pub auto_away: bool,                // feat/client-events-speech
    pub join_leave_alerts: bool,        // feat/client-events-speech
    pub connection_alerts: bool,        // feat/client-events-speech
    pub notification_snooze: bool,      // feat/client-events-speech (bridge/notifications.rs)
    pub audio_engine: bool,             // feat/client-voice-wiring (includes ptt_release_delay_ms)
    pub video_capture: bool,            // feat/native-client-video
    pub overlay_safe_zones: bool,       // gaming_overlay_game_ui & gaming_overlay_avoid_zones
    pub overlay_chat_peek: bool,        // gaming_overlay_chat_peek
    pub download_folder: bool,          // native pick_folder grant + bridge/files.rs download_path
}

pub(crate) const SETTINGS_FEATURES: SettingsFeatureAvailability = SettingsFeatureAvailability {
    read_receipts_and_typing: true,
    link_previews: true,
    auto_away: true,
    join_leave_alerts: true,
    connection_alerts: true,
    notification_snooze: true,
    audio_engine: true,
    video_capture: true,
    overlay_safe_zones: true,
    overlay_chat_peek: false,
    download_folder: true,
};

const SYSTEM_DEFAULT: &str = "System Default";

/// The name of every device; the second of two with the same name gets a number.
fn device_labels(devices: &[AudioDeviceItem]) -> Vec<String> {
    let label = |(i, device): (usize, &AudioDeviceItem)| {
        let same = devices[..i].iter().filter(|d| d.name == device.name);
        match same.count() {
            0 => sanitize_display_text(&device.name),
            before => format!("{} ({})", sanitize_display_text(&device.name), before + 1),
        }
    };
    devices.iter().enumerate().map(label).collect()
}

/// Which entry a saved value means: an ID, or a name saved by an earlier version.
fn saved_device(saved: &str, devices: &[AudioDeviceItem]) -> Option<usize> {
    let by_id = devices.iter().position(|d| d.id == saved);
    by_id.or_else(|| devices.iter().position(|d| d.name == saved))
}

fn is_default(saved: &str) -> bool {
    ["", "default", SYSTEM_DEFAULT].contains(&saved)
}

fn saved_device_label(saved: &str, devices: &[AudioDeviceItem]) -> String {
    if is_default(saved) {
        return SYSTEM_DEFAULT.to_owned();
    }
    if saved == "communications" {
        return "Windows communication device".to_owned();
    }
    match saved_device(saved, devices) {
        Some(i) => device_labels(devices).swap_remove(i),
        // An ID says nothing to people.
        None if saved.starts_with('{') => "Saved device (disconnected)".to_owned(),
        None if devices.is_empty() => sanitize_display_text(saved),
        None => format!("{} (disconnected)", sanitize_display_text(saved)),
    }
}

/// Stores the ID of the chosen device, or nothing for the default one.
fn device_dropdown(
    ui: &mut Ui,
    id_salt: impl egui::AsIdSalt,
    selected: &mut String,
    devices: &[AudioDeviceItem],
) -> bool {
    let mut chosen = None;
    egui::ComboBox::from_id_salt(id_salt)
        .selected_text(saved_device_label(selected, devices))
        .width(210.0)
        .show_ui(ui, |ui| {
            let default = is_default(selected);
            if ui.selectable_label(default, SYSTEM_DEFAULT).clicked() {
                chosen = Some(String::new());
            }
            let current = saved_device(selected, devices);
            for (i, label) in device_labels(devices).into_iter().enumerate() {
                if ui.selectable_label(current == Some(i), label).clicked() {
                    chosen = Some(devices[i].id.clone());
                }
            }
        });
    let Some(id) = chosen.filter(|id| id != selected) else {
        return false;
    };
    *selected = id;
    true
}

/// Render a slider with an explicit AccessKit accessible label so screen readers
/// announce every numeric setting control (`A11Y-001`) and `SliderClamping::Edits`
/// so opening a page never silently lowers a saved out-of-range value (`INTERFACE-GAPS.md` #53).
pub(super) fn labeled_slider<Num: egui::emath::Numeric>(
    ui: &mut Ui,
    value: &mut Num,
    range: std::ops::RangeInclusive<Num>,
    label: &str,
    suffix: Option<&str>,
) -> egui::Response {
    let mut slider = egui::Slider::new(value, range).clamping(egui::SliderClamping::Edits);
    if let Some(sfx) = suffix {
        slider = slider.suffix(sfx);
    }
    let resp = ui.add(slider).accessible_name(label);
    let current = value.to_f64();
    resp.widget_info(move || WidgetInfo::slider(true, current, label));
    resp
}

/// Validate a draft `Settings` before saving or applying (`SET-020`), accepting
/// everything the original Go client accepted (including DE/EN layout keys like `"ö"` and `"+"`).
pub(super) fn validate_draft_settings(s: &noxa_client::Settings) -> Result<(), String> {
    let mut normalized = s.clone();
    normalized.accent_color = normalized.accent_color.trim().to_owned();
    normalized.gaming_overlay_self_color = normalized.gaming_overlay_self_color.trim().to_owned();
    noxa_client::validate_settings(&normalized)?;
    if let Err(err) =
        noxa_client::security::hotkeyspec::validate_hotkey_spec(&normalized.hotkey_deafen)
    {
        return Err(format!("deafen hotkey: {err}"));
    }
    if let Err(err) =
        noxa_client::security::hotkeyspec::validate_hotkey_spec(&normalized.hotkey_compact)
    {
        return Err(format!("compact hotkey: {err}"));
    }
    if let Err(err) =
        noxa_client::security::hotkeyspec::validate_hotkey_spec(&normalized.hotkey_zen)
    {
        return Err(format!("zen hotkey: {err}"));
    }
    if !normalized.accent_color.is_empty()
        && !noxa_client::valid_overlay_color(&normalized.accent_color)
    {
        return Err("custom accent color must be #RRGGBB (e.g. #34d9ef)".to_owned());
    }
    Ok(())
}

/// Build a transactional `Settings` payload carrying any `settings_base` populated
/// by the host/bridge when opening Settings so `merge_settings_edit` preserves
/// concurrent background updates.
fn build_transactional_settings(draft: &crate::model::SettingsDraft) -> noxa_client::Settings {
    let mut payload = draft.settings.clone();
    payload.accent_color = payload.accent_color.trim().to_owned();
    payload.gaming_overlay_self_color = payload.gaming_overlay_self_color.trim().to_owned();
    if payload.settings_base.is_empty()
        && let Some(committed) = &draft.committed_snapshot
        && !committed.settings_base.is_empty()
    {
        payload.settings_base = committed.settings_base.clone();
    }
    payload
}

fn settings_tab_icon(tab: SettingsTab) -> Icon {
    match tab {
        SettingsTab::AccountIdentity => Icon::Users,
        SettingsTab::DevicesE2eeTrust => Icon::Shield,
        SettingsTab::AudioVoice => Icon::Mic,
        SettingsTab::VideoCapture => Icon::Camera,
        SettingsTab::HotkeysPtt => Icon::Keyboard,
        SettingsTab::AppearanceThemes => Icon::Home,
        SettingsTab::NotificationsSounds => Icon::Bell,
        SettingsTab::GamingOverlay => Icon::Screen,
        SettingsTab::NetworkDiagnostics => Icon::Signal,
        SettingsTab::Updates => Icon::Download,
    }
}

struct SettingSearchEntry {
    tab: SettingsTab,
    title: &'static str,
    keywords: &'static str,
}

/// Per-setting search index across all 10 settings tabs (`INTERFACE-GAPS.md` #169).
/// Every `title` matches the exact `setting_row` heading rendered on its tab so
/// clicking a search result jumps straight to the tab and highlights the row.
const SETTING_SEARCH_INDEX: &[SettingSearchEntry] = &[
    // Account & Identity
    SettingSearchEntry {
        tab: SettingsTab::AccountIdentity,
        title: "Display name",
        keywords: "nickname name profile konto anzeigename",
    },
    SettingSearchEntry {
        tab: SettingsTab::AccountIdentity,
        title: "Active identity UID",
        keywords: "fingerprint ed25519 key identität uid",
    },
    SettingSearchEntry {
        tab: SettingsTab::AccountIdentity,
        title: "Identity key protection",
        keywords: "dpapi os protection encrypt local key schlüssel schutz",
    },
    SettingSearchEntry {
        tab: SettingsTab::AccountIdentity,
        title: "Hide my presence in the lobby",
        keywords: "lobby presence privacy stealth invisible anwesenheit",
    },
    SettingSearchEntry {
        tab: SettingsTab::AccountIdentity,
        title: "Blocked people",
        keywords: "block unblock mute ignore privacy blocked people blockiert sperren",
    },
    SettingSearchEntry {
        tab: SettingsTab::AccountIdentity,
        title: "Start with Windows",
        keywords: "autostart startup boot login launch windows start",
    },
    SettingSearchEntry {
        tab: SettingsTab::AccountIdentity,
        title: "Download folder",
        keywords: "downloads save folder directory path ordner speichern",
    },
    SettingSearchEntry {
        tab: SettingsTab::AccountIdentity,
        title: "Auto-away (minutes)",
        keywords: "idle away timeout minutes abwesend",
    },
    SettingSearchEntry {
        tab: SettingsTab::AccountIdentity,
        title: "Auto-away status message",
        keywords: "away status text message abwesend nachricht",
    },
    SettingSearchEntry {
        tab: SettingsTab::AccountIdentity,
        title: "Export identity backup",
        keywords: "export backup passphrase encrypted noxaid sicherung",
    },
    SettingSearchEntry {
        tab: SettingsTab::AccountIdentity,
        title: "Restore encrypted backup",
        keywords: "import restore backup passphrase noxaid wiederherstellen",
    },
    // Devices & E2EE Trust
    SettingSearchEntry {
        tab: SettingsTab::DevicesE2eeTrust,
        title: "Allow plaintext fallback",
        keywords: "e2ee tls encryption plaintext security verschlüsselung",
    },
    SettingSearchEntry {
        tab: SettingsTab::DevicesE2eeTrust,
        title: "Send read receipts and typing indicators",
        keywords: "read receipts typing activity privacy lesebestätigung tippen",
    },
    SettingSearchEntry {
        tab: SettingsTab::DevicesE2eeTrust,
        title: "Link and YouTube previews",
        keywords: "url link youtube embed preview vorschau",
    },
    SettingSearchEntry {
        tab: SettingsTab::DevicesE2eeTrust,
        title: "Undo send window",
        keywords: "undo cancel message delay seconds outbox rückgängig nachricht zurückholen",
    },
    SettingSearchEntry {
        tab: SettingsTab::DevicesE2eeTrust,
        title: "Secure messaging recovery",
        keywords: "e2ee recover restore lost keys messages wiederherstellen",
    },
    SettingSearchEntry {
        tab: SettingsTab::DevicesE2eeTrust,
        title: "PWA / Mobile login",
        keywords: "link phone qr code web app device handy verbinden",
    },
    // Audio & Voice
    SettingSearchEntry {
        tab: SettingsTab::AudioVoice,
        title: "Capture device",
        keywords: "microphone input mic device mikrofon aufnahme",
    },
    SettingSearchEntry {
        tab: SettingsTab::AudioVoice,
        title: "Playback device",
        keywords: "speakers headphones output audio wiedergabe kopfhörer",
    },
    SettingSearchEntry {
        tab: SettingsTab::AudioVoice,
        title: "Activation mode",
        keywords: "ptt push to talk vad voice activity continuous spracheingabe",
    },
    SettingSearchEntry {
        tab: SettingsTab::AudioVoice,
        title: "Output volume",
        keywords: "master volume speaker level lautstärke",
    },
    SettingSearchEntry {
        tab: SettingsTab::AudioVoice,
        title: "Voice activation threshold",
        keywords: "vad gate sensitivity threshold schwellenwert",
    },
    SettingSearchEntry {
        tab: SettingsTab::AudioVoice,
        title: "Test your microphone",
        keywords: "mic test loopback record listen calibrate auto-calibrate mikrofon testen mithörtest",
    },
    SettingSearchEntry {
        tab: SettingsTab::AudioVoice,
        title: "Echo cancellation",
        keywords: "aec echo loudspeaker mic echounterdrückung",
    },
    SettingSearchEntry {
        tab: SettingsTab::AudioVoice,
        title: "Noise suppression",
        keywords: "background noise filter rauschunterdrückung",
    },
    SettingSearchEntry {
        tab: SettingsTab::AudioVoice,
        title: "Voice limiter",
        keywords: "clipping peak limiter begrenzer",
    },
    SettingSearchEntry {
        tab: SettingsTab::AudioVoice,
        title: "Gain normalization",
        keywords: "agc gain normalize volume level verstärkung",
    },
    SettingSearchEntry {
        tab: SettingsTab::AudioVoice,
        title: "Positional audio",
        keywords: "3d spatial stereo audio räumlich",
    },
    // Video & Capture
    SettingSearchEntry {
        tab: SettingsTab::VideoCapture,
        title: "Camera device",
        keywords: "webcam camera video capture kamera",
    },
    SettingSearchEntry {
        tab: SettingsTab::VideoCapture,
        title: "Camera FPS",
        keywords: "frame rate fps 15 30 60 bildrate",
    },
    SettingSearchEntry {
        tab: SettingsTab::VideoCapture,
        title: "Background effect",
        keywords: "virtual background blur replace scene hintergrund unschärfe",
    },
    SettingSearchEntry {
        tab: SettingsTab::VideoCapture,
        title: "Replacement scene",
        keywords: "slate warm studio custom backdrop scene hintergrund",
    },
    SettingSearchEntry {
        tab: SettingsTab::VideoCapture,
        title: "Mirror local camera preview",
        keywords: "flip mirror self preview spiegeln",
    },
    SettingSearchEntry {
        tab: SettingsTab::VideoCapture,
        title: "Background blur strength",
        keywords: "blur radius strength unschärfe",
    },
    SettingSearchEntry {
        tab: SettingsTab::VideoCapture,
        title: "Low-bandwidth mode",
        keywords: "bitrate save data constrained low bandwidth bandbreite",
    },
    // Hotkeys & PTT
    SettingSearchEntry {
        tab: SettingsTab::HotkeysPtt,
        title: "Push-to-Talk key",
        keywords: "ptt hotkey keybind transmit tastenkürzel",
    },
    SettingSearchEntry {
        tab: SettingsTab::HotkeysPtt,
        title: "PTT release delay (ms)",
        keywords: "ptt tail hold delay ms verzögerung",
    },
    SettingSearchEntry {
        tab: SettingsTab::HotkeysPtt,
        title: "Mute toggle hotkey",
        keywords: "mute mic hotkey shortcut stummschalten",
    },
    SettingSearchEntry {
        tab: SettingsTab::HotkeysPtt,
        title: "Deafen toggle hotkey",
        keywords: "deafen speaker hotkey shortcut taub",
    },
    SettingSearchEntry {
        tab: SettingsTab::HotkeysPtt,
        title: "Compact mode hotkey",
        keywords: "compact window hotkey shortcut kompakt",
    },
    SettingSearchEntry {
        tab: SettingsTab::HotkeysPtt,
        title: "Zen mode hotkey",
        keywords: "zen focus quiet hotkey shortcut ruhe",
    },
    // Appearance & Themes
    SettingSearchEntry {
        tab: SettingsTab::AppearanceThemes,
        title: "Theme",
        keywords: "oled midnight dark palette design thema",
    },
    SettingSearchEntry {
        tab: SettingsTab::AppearanceThemes,
        title: "Custom accent (#RRGGBB)",
        keywords: "accent color hex swatch cyan mint indigo farbe",
    },
    SettingSearchEntry {
        tab: SettingsTab::AppearanceThemes,
        title: "UI font",
        keywords: "outfit sora jetbrains mono font family schriftart",
    },
    SettingSearchEntry {
        tab: SettingsTab::AppearanceThemes,
        title: "UI font size (px)",
        keywords: "font size text scale px schriftgröße",
    },
    SettingSearchEntry {
        tab: SettingsTab::AppearanceThemes,
        title: "Window opacity (%)",
        keywords: "transparency window opacity deckkraft",
    },
    SettingSearchEntry {
        tab: SettingsTab::AppearanceThemes,
        title: "Always on top",
        keywords: "pin window floating vordergrund",
    },
    SettingSearchEntry {
        tab: SettingsTab::AppearanceThemes,
        title: "Reduce motion",
        keywords: "animations accessibility motion bewegung reduzieren",
    },
    SettingSearchEntry {
        tab: SettingsTab::AppearanceThemes,
        title: "Compact mode",
        keywords: "narrow layout compact chrome kompakt",
    },
    SettingSearchEntry {
        tab: SettingsTab::AppearanceThemes,
        title: "Close to system tray",
        keywords: "tray close background window infoleiste",
    },
    SettingSearchEntry {
        tab: SettingsTab::AppearanceThemes,
        title: "Minimize to system tray",
        keywords: "tray minimize hide window infoleiste",
    },
    // Notifications & Sounds
    SettingSearchEntry {
        tab: SettingsTab::NotificationsSounds,
        title: "Sounds and speech",
        keywords: "master mute sound audio effects ton",
    },
    SettingSearchEntry {
        tab: SettingsTab::NotificationsSounds,
        title: "Sound effects",
        keywords: "tactile audio cues wav effects soundeffekte",
    },
    SettingSearchEntry {
        tab: SettingsTab::NotificationsSounds,
        title: "Sound volume (%)",
        keywords: "sound cue volume level lautstärke",
    },
    SettingSearchEntry {
        tab: SettingsTab::NotificationsSounds,
        title: "Spoken notifications",
        keywords: "speech tts voice announcements sprachansagen",
    },
    SettingSearchEntry {
        tab: SettingsTab::NotificationsSounds,
        title: "Speak connection status",
        keywords: "speech announcements verbindung ansagen",
    },
    SettingSearchEntry {
        tab: SettingsTab::NotificationsSounds,
        title: "Speak channel joins and leaves",
        keywords: "speech announcements beitritte austritte ansagen",
    },
    SettingSearchEntry {
        tab: SettingsTab::NotificationsSounds,
        title: "Speak administrative actions",
        keywords: "speech announcements admin aktionen ansagen",
    },
    SettingSearchEntry {
        tab: SettingsTab::NotificationsSounds,
        title: "Speak kicks and bans",
        keywords: "speech announcements ausschluss sperre ansagen",
    },
    SettingSearchEntry {
        tab: SettingsTab::NotificationsSounds,
        title: "Speak permission errors",
        keywords: "speech announcements berechtigung fehler ansagen",
    },
    SettingSearchEntry {
        tab: SettingsTab::NotificationsSounds,
        title: "Speak user names",
        keywords: "speech announcements benutzernamen ansagen",
    },
    SettingSearchEntry {
        tab: SettingsTab::NotificationsSounds,
        title: "Speech volume (%)",
        keywords: "speech announcement volume lautstärke",
    },
    SettingSearchEntry {
        tab: SettingsTab::NotificationsSounds,
        title: "Announcement language",
        keywords: "speech locale english deutsch language sprache",
    },
    SettingSearchEntry {
        tab: SettingsTab::NotificationsSounds,
        title: "Use Windows notifications",
        keywords: "os action center native toast benachrichtigungen",
    },
    SettingSearchEntry {
        tab: SettingsTab::NotificationsSounds,
        title: "Show message previews in Windows notifications",
        keywords: "notification preview privacy sender text vorschau",
    },
    SettingSearchEntry {
        tab: SettingsTab::NotificationsSounds,
        title: "Do Not Disturb",
        keywords: "dnd silence mute alerts nicht stören",
    },
    SettingSearchEntry {
        tab: SettingsTab::NotificationsSounds,
        title: "Quiet hours schedule",
        keywords: "dnd schedule quiet hours hh:mm ruhezeit",
    },
    SettingSearchEntry {
        tab: SettingsTab::NotificationsSounds,
        title: "Channel join & leave alerts",
        keywords: "voice room member join leave notify beitreten verlassen",
    },
    SettingSearchEntry {
        tab: SettingsTab::NotificationsSounds,
        title: "Connection state alerts",
        keywords: "connect disconnect reconnect alerts verbindung",
    },
    // Gaming Overlay
    SettingSearchEntry {
        tab: SettingsTab::GamingOverlay,
        title: "Enable gaming overlay",
        keywords: "hud fullscreen game roster overlay spiel",
    },
    SettingSearchEntry {
        tab: SettingsTab::GamingOverlay,
        title: "Animate overlay speakers",
        keywords: "overlay animation speaking motion",
    },
    SettingSearchEntry {
        tab: SettingsTab::GamingOverlay,
        title: "Overlay scale (%)",
        keywords: "hud size zoom scale skalierung",
    },
    SettingSearchEntry {
        tab: SettingsTab::GamingOverlay,
        title: "Overlay opacity (%)",
        keywords: "hud transparency opacity deckkraft",
    },
    SettingSearchEntry {
        tab: SettingsTab::GamingOverlay,
        title: "Own speaker color (#RRGGBB)",
        keywords: "self color accent hex badge farbe",
    },
    SettingSearchEntry {
        tab: SettingsTab::GamingOverlay,
        title: "Overlay monitor",
        keywords: "monitor screen display output bildschirm overlay",
    },
    SettingSearchEntry {
        tab: SettingsTab::GamingOverlay,
        title: "Peer speaker hue range",
        keywords: "blue hue start end color farbton",
    },
    SettingSearchEntry {
        tab: SettingsTab::GamingOverlay,
        title: "Game UI safe-zone preset",
        keywords: "mmo shooter moba minimap safe zone hud",
    },
    SettingSearchEntry {
        tab: SettingsTab::GamingOverlay,
        title: "Only show speaking members",
        keywords: "hide silent peers overlay",
    },
    SettingSearchEntry {
        tab: SettingsTab::GamingOverlay,
        title: "Avoid HUD safe zones",
        keywords: "minimap ammo corner avoid safe zone",
    },
    SettingSearchEntry {
        tab: SettingsTab::GamingOverlay,
        title: "Chat peek in overlay",
        keywords: "chat messages peek overlay",
    },
    SettingSearchEntry {
        tab: SettingsTab::GamingOverlay,
        title: "Auto-hide when silent",
        keywords: "fade hide silent overlay",
    },
    // Network & Diagnostics
    SettingSearchEntry {
        tab: SettingsTab::NetworkDiagnostics,
        title: "Reconnect automatically",
        keywords: "reconnect drop network recovery verbindung",
    },
    SettingSearchEntry {
        tab: SettingsTab::NetworkDiagnostics,
        title: "Disable QUIC transport",
        keywords: "quic tcp tls fallback transport netzwerk",
    },
    SettingSearchEntry {
        tab: SettingsTab::NetworkDiagnostics,
        title: "Connection benchmark",
        keywords: "rtt ping jitter latency packet loss benchmark diagnose",
    },
    // Updates
    SettingSearchEntry {
        tab: SettingsTab::Updates,
        title: "Automatically check for updates",
        keywords: "updates auto check manifest aktualisierung",
    },
    SettingSearchEntry {
        tab: SettingsTab::Updates,
        title: "Automatically install updates",
        keywords: "auto install delta patch restart",
    },
    SettingSearchEntry {
        tab: SettingsTab::Updates,
        title: "Check on reconnect",
        keywords: "update reconnect server restart",
    },
    SettingSearchEntry {
        tab: SettingsTab::Updates,
        title: "Check periodically",
        keywords: "periodic update poll background",
    },
    SettingSearchEntry {
        tab: SettingsTab::Updates,
        title: "Check interval",
        keywords: "hours interval update schedule",
    },
    SettingSearchEntry {
        tab: SettingsTab::Updates,
        title: "Manual check",
        keywords: "check for updates now release",
    },
];

fn matches_all_tokens(haystack: &str, tokens: &[String]) -> bool {
    let lower = haystack.to_lowercase();
    tokens.iter().all(|tok| lower.contains(tok.as_str()))
}

fn search_matching_settings(
    query: &str,
    include_start_with_windows: bool,
) -> Vec<&'static SettingSearchEntry> {
    let tokens: Vec<String> = query
        .split_whitespace()
        .map(str::to_lowercase)
        .filter(|s| !s.is_empty())
        .collect();
    if tokens.is_empty() {
        return Vec::new();
    }
    SETTING_SEARCH_INDEX
        .iter()
        .filter(|entry| {
            if !include_start_with_windows && entry.title == "Start with Windows" {
                return false;
            }
            let combined = format!(
                "{} {} {} {}",
                entry.title,
                entry.keywords,
                entry.tab.label(),
                entry.tab.description()
            );
            matches_all_tokens(&combined, &tokens)
        })
        .collect()
}

fn settings_highlight_state_id() -> egui::Id {
    egui::Id::unique("settings-highlight-row-state")
}

#[derive(Clone, Default)]
struct SettingHighlightState {
    title: Option<String>,
    should_scroll: bool,
}

fn settings_tab_keywords(tab: SettingsTab) -> &'static str {
    match tab {
        SettingsTab::AccountIdentity => {
            "display name identity uid auto away status message lobby presence key protection dpapi export backup konto identität abwesend datenschutz"
        }
        SettingsTab::DevicesE2eeTrust => {
            "devices e2ee encryption plaintext safety fingerprint revoke geräte verschlüsselung vertrauen schlüssel"
        }
        SettingsTab::AudioVoice => {
            "microphone capture playback volume vad ptt continuous activation mode echo noise limiter gain positional mic check mikrofon kopfhörer lautsprecher spracheingabe lautstärke"
        }
        SettingsTab::VideoCapture => {
            "camera fps mirror blur virtual background scene replace low bandwidth kamera hintergrund unschärfe bildrate bandbreite"
        }
        SettingsTab::HotkeysPtt => {
            "push to talk ptt release delay mute deafen compact whisper hotkey keybind tastenkürzel stummschalten"
        }
        SettingsTab::AppearanceThemes => {
            "theme midnight accent color sora outfit jetbrains font size opacity always on top reduce motion compact tray design farbe schrift deckkraft vordergrund bewegung"
        }
        SettingsTab::NotificationsSounds => {
            "sound effects volume spoken speech language windows notifications previews dnd do not disturb quiet hours schedule join leave ton benachrichtigung ruhezeit sprache"
        }
        SettingsTab::GamingOverlay => {
            "gaming overlay hud anchor position corner safe zone game ui preset color blue hue opacity scale chat peek spiel farbe"
        }
        SettingsTab::NetworkDiagnostics => {
            "reconnect quic tcp benchmark rtt jitter packet loss diagnostics json netzwerk verbindung diagnose"
        }
        SettingsTab::Updates => {
            "updates auto check auto install interval delta patch release aktualisierung"
        }
    }
}

fn settings_rail_item_id(tab: SettingsTab) -> egui::Id {
    egui::Id::unique(("settings-rail-tab", tab as usize))
}

fn render_settings_rail_item(
    ui: &mut Ui,
    theme: &Theme,
    tab: SettingsTab,
    active: bool,
) -> egui::Response {
    let c = &theme.colors;
    let w = ui.available_width().max(160.0);
    let (rect, _) = ui.allocate_exact_size(vec2(w, 36.0), Sense::hover());
    let resp = ui.interact(rect, settings_rail_item_id(tab), Sense::click());
    resp.widget_info(|| WidgetInfo::selected(Role::Tab, true, active, tab.label()));
    if ui.is_rect_visible(rect) {
        let fill = if active {
            c.bg_hover.blend(c.accent.gamma_multiply(0.14))
        } else if resp.hovered() {
            c.bg_hover
        } else {
            Color32::TRANSPARENT
        };
        ui.painter()
            .rect_filled(rect, CornerRadius::same(theme.radius.sm), fill);
        if resp.has_focus() {
            ui.painter().rect_stroke(
                rect.shrink(1.0),
                CornerRadius::same(theme.radius.sm),
                Stroke::new(2.0, c.border_accent),
                StrokeKind::Inside,
            );
        }
        let icon_col = if active { c.accent } else { c.text_faint };
        let icon_r =
            Rect::from_center_size(pos2(rect.left() + 18.0, rect.center().y), Vec2::splat(16.0));
        paint_icon(ui, settings_tab_icon(tab), icon_r, icon_col);
        let fg = if active || resp.hovered() {
            c.text
        } else {
            c.text_dim
        };
        let text_clip = Rect::from_min_max(
            pos2(rect.left() + 34.0, rect.top()),
            pos2(rect.right() - 8.0, rect.bottom()),
        );
        ui.painter().with_clip_rect(text_clip).text(
            pos2(rect.left() + 34.0, rect.center().y),
            Align2::LEFT_CENTER,
            tab.label(),
            if active {
                theme.typography.semibold_font(theme.typography.sm)
            } else {
                theme.typography.body_font(theme.typography.sm)
            },
            fg,
        );
    }
    resp.on_hover_cursor(CursorIcon::PointingHand)
}

pub(super) fn render_settings_modal(
    ctx: &egui::Context,
    theme: &Theme,
    state: &mut UiState,
    actions: &mut Vec<UiAction>,
) {
    // Capture a pre-edit snapshot if the modal was opened directly via state mutation.
    state.settings_draft.begin_edit();
    // While recording a hotkey, suppress egui's Tab / Shift+Tab / Arrow focus
    // traversal BEFORE any widget (e.g. Settings search) renders so pressing
    // Tab or arrows is captured by the recorder instead of moving focus.
    if state.settings_draft.recording_hotkey_id.is_some() {
        ctx.memory_mut(|m| m.move_focus(egui::FocusDirection::None));
    }
    let was_recording_hotkey = state.settings_draft.hotkeys_suspended
        || (state.settings_draft.active_tab == SettingsTab::HotkeysPtt
            && (state.settings_draft.recording_hotkey_id.is_some()
                || state.settings_draft.awaiting_hotkey_release));

    let c = &theme.colors;
    let closed = modal_frame(
        ctx,
        theme,
        "settings-modal",
        "Settings",
        vec2(1060.0, 720.0),
        |ui| {
            let avail_h = ui.available_height();
            let font_scale = (theme.typography.body / 14.0).clamp(0.85, 1.5);
            let rail_reserve = 88.0 * font_scale;
            let body_reserve = 148.0 * font_scale;
            let rail_scroll_h = (avail_h - rail_reserve).clamp(110.0, 540.0);
            let body_scroll_h = (avail_h - body_reserve).clamp(96.0, 500.0);
            ui.horizontal_top(|ui| {
                // Left 236px Arctic Night category rail (`arctic-settings.css .settings-rail`)
                egui::Frame::NONE
                    .fill(c.bg_panel)
                    .corner_radius(CornerRadius::same(theme.radius.md))
                    .inner_margin(egui::Margin::same(10))
                    .show(ui, |ui| {
                        ui.vertical(|ui| {
                            ui.set_width(216.0);
                            ui.label(
                                egui::RichText::new("SETTINGS")
                                    .font(theme.typography.semibold_font(10.5))
                                    .extra_letter_spacing(1.1)
                                    .color(c.text_faint),
                            );
                            ui.add_space(6.0);
                            search_input(
                                ui,
                                theme,
                                "settings-search",
                                &mut state.settings_draft.search_query,
                                "Search settings…",
                                "Filter settings",
                            );
                            ui.add_space(8.0);
                            let q = state.settings_draft.search_query.trim().to_lowercase();
                            let query_tokens: Vec<String> =
                                q.split_whitespace().map(str::to_owned).collect();
                            let setting_hits = search_matching_settings(
                                &q,
                                state.settings_draft.start_with_windows_supported,
                            );
                            let visible_tabs: Vec<SettingsTab> = SettingsTab::ALL
                                .iter()
                                .copied()
                                .filter(|&tab| {
                                    if query_tokens.is_empty() {
                                        return true;
                                    }
                                    let tab_haystack = format!(
                                        "{} {} {}",
                                        tab.label(),
                                        tab.description(),
                                        settings_tab_keywords(tab)
                                    );
                                    matches_all_tokens(&tab_haystack, &query_tokens)
                                        || setting_hits.iter().any(|e| e.tab == tab)
                                })
                                .collect();
                            // Rail keyboard navigation (`A11Y-008`: Up/Down/Home/End when focus is
                            // on a rail tab item, or when idle with no text input / popup active).
                            let focused = ui.ctx().memory(|m| m.focused());
                            let rail_focused = focused.is_some_and(|fid| {
                                visible_tabs
                                    .iter()
                                    .any(|&t| settings_rail_item_id(t) == fid)
                            });
                            let allow_rail_keys = (rail_focused
                                || (focused.is_none() && !ui.ctx().egui_wants_keyboard_input()))
                                && !egui::Popup::is_any_open(ui.ctx())
                                && state.settings_draft.recording_hotkey_id.is_none()
                                && !state.settings_draft.awaiting_hotkey_release;
                            if !visible_tabs.is_empty() && allow_rail_keys {
                                let (up, down, home, end) = ui.input_mut(|i| {
                                    (
                                        i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowUp),
                                        i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowDown),
                                        i.consume_key(egui::Modifiers::NONE, egui::Key::Home),
                                        i.consume_key(egui::Modifiers::NONE, egui::Key::End),
                                    )
                                });
                                let next_tab = if home {
                                    visible_tabs.first().copied()
                                } else if end {
                                    visible_tabs.last().copied()
                                } else if up || down {
                                    let cur = visible_tabs
                                        .iter()
                                        .position(|&t| t == state.settings_draft.active_tab)
                                        .unwrap_or(0);
                                    let idx = if down {
                                        (cur + 1) % visible_tabs.len()
                                    } else {
                                        (cur + visible_tabs.len() - 1) % visible_tabs.len()
                                    };
                                    visible_tabs.get(idx).copied()
                                } else {
                                    None
                                };
                                if let Some(tab) = next_tab
                                    && tab != state.settings_draft.active_tab
                                {
                                    state.settings_draft.active_tab = tab;
                                    state.settings_draft.highlighted_setting = None;
                                    state.settings_draft.highlight_scroll_frames = 0;
                                    if rail_focused {
                                        ui.ctx().memory_mut(|m| {
                                            m.request_focus(settings_rail_item_id(tab));
                                        });
                                    }
                                    actions.push(UiAction::OpenSettings(tab));
                                }
                            }
                            if !q.is_empty() {
                                ui.label(
                                    egui::RichText::new(format!(
                                        "{} matching {}",
                                        visible_tabs.len(),
                                        if visible_tabs.len() == 1 {
                                            "category"
                                        } else {
                                            "categories"
                                        }
                                    ))
                                    .size(theme.typography.xs)
                                    .color(c.text_faint),
                                );
                                ui.add_space(4.0);
                            }
                            ScrollArea::vertical()
                                .id_salt("settings-rail-scroll")
                                .max_height(rail_scroll_h)
                                .show(ui, |ui| {
                                    for &tab in &visible_tabs {
                                        // `arctic-settings.css .rail-more-start` divider before Network & Diagnostics
                                        if tab == SettingsTab::NetworkDiagnostics && q.is_empty() {
                                            ui.add_space(6.0);
                                            ui.separator();
                                            ui.add_space(6.0);
                                        }
                                        let active = state.settings_draft.active_tab == tab;
                                        if render_settings_rail_item(ui, theme, tab, active)
                                            .clicked()
                                        {
                                            state.settings_draft.active_tab = tab;
                                            state.settings_draft.highlighted_setting = None;
                                            state.settings_draft.highlight_scroll_frames = 0;
                                            actions.push(UiAction::OpenSettings(tab));
                                        }
                                    }
                                    if !q.is_empty() && !setting_hits.is_empty() {
                                        ui.add_space(8.0);
                                        ui.separator();
                                        ui.add_space(6.0);
                                        ui.label(
                                            egui::RichText::new(format!(
                                                "JUMP TO SETTING ({})",
                                                setting_hits.len()
                                            ))
                                            .font(theme.typography.semibold_font(10.0))
                                            .extra_letter_spacing(0.9)
                                            .color(c.text_faint),
                                        );
                                        ui.add_space(4.0);
                                        for hit in setting_hits.iter().take(12) {
                                            let is_highlighted = state
                                                .settings_draft
                                                .highlighted_setting
                                                .as_ref()
                                                .is_some_and(|(t, title)| {
                                                    *t == hit.tab && title == hit.title
                                                });
                                            let w = ui.available_width().max(160.0);
                                            let (rect, _) = ui
                                                .allocate_exact_size(vec2(w, 36.0), Sense::hover());
                                            let resp = ui.interact(
                                                rect,
                                                egui::Id::unique((
                                                    "settings-search-hit",
                                                    hit.tab as usize,
                                                    hit.title,
                                                )),
                                                Sense::click(),
                                            );
                                            resp.widget_info(|| {
                                                WidgetInfo::labeled(
                                                    Role::Button,
                                                    true,
                                                    format!("{} in {}", hit.title, hit.tab.label()),
                                                )
                                            });
                                            if ui.is_rect_visible(rect) {
                                                let fill = if is_highlighted {
                                                    c.bg_hover.blend(c.accent.gamma_multiply(0.18))
                                                } else if resp.hovered() {
                                                    c.bg_hover
                                                } else {
                                                    Color32::TRANSPARENT
                                                };
                                                ui.painter().rect_filled(
                                                    rect,
                                                    CornerRadius::same(theme.radius.sm),
                                                    fill,
                                                );
                                                let clip = rect.shrink2(vec2(8.0, 2.0));
                                                ui.painter().with_clip_rect(clip).text(
                                                    pos2(rect.left() + 8.0, rect.top() + 12.0),
                                                    Align2::LEFT_CENTER,
                                                    hit.title,
                                                    theme.typography.semibold_font(12.0),
                                                    if is_highlighted || resp.hovered() {
                                                        c.text
                                                    } else {
                                                        c.text_dim
                                                    },
                                                );
                                                ui.painter().with_clip_rect(clip).text(
                                                    pos2(rect.left() + 8.0, rect.top() + 26.0),
                                                    Align2::LEFT_CENTER,
                                                    hit.tab.label(),
                                                    theme.typography.body_font(10.5),
                                                    c.text_faint,
                                                );
                                            }
                                            if resp
                                                .on_hover_cursor(CursorIcon::PointingHand)
                                                .clicked()
                                            {
                                                state.settings_draft.active_tab = hit.tab;
                                                state.settings_draft.highlighted_setting =
                                                    Some((hit.tab, hit.title.to_owned()));
                                                state.settings_draft.highlight_scroll_frames = 2;
                                                actions.push(UiAction::OpenSettings(hit.tab));
                                            }
                                        }
                                    }
                                    if visible_tabs.is_empty() && setting_hits.is_empty() {
                                        ui.add_space(8.0);
                                        ui.label(
                                            egui::RichText::new("No matching settings.")
                                                .size(theme.typography.xs)
                                                .color(c.text_faint),
                                        );
                                    }
                                });
                        });
                    });

                ui.add_space(10.0);

                // Right settings content pane
                ui.vertical(|ui| {
                    let active_tab = state.settings_draft.active_tab;
                    ui.label(
                        egui::RichText::new(active_tab.label())
                            .font(theme.typography.display_semibold_font(21.0))
                            .color(c.text),
                    );
                    ui.label(
                        egui::RichText::new(active_tab.description())
                            .size(theme.typography.sm)
                            .color(c.text_faint),
                    );
                    ui.add_space(10.0);

                    let highlight_title = state
                        .settings_draft
                        .highlighted_setting
                        .as_ref()
                        .and_then(|(t, title)| (*t == active_tab).then(|| title.clone()));
                    let should_scroll = highlight_title.is_some()
                        && state.settings_draft.highlight_scroll_frames > 0;
                    if should_scroll {
                        state.settings_draft.highlight_scroll_frames = state
                            .settings_draft
                            .highlight_scroll_frames
                            .saturating_sub(1);
                    }
                    ui.ctx().data_mut(|d| {
                        d.insert_temp(
                            settings_highlight_state_id(),
                            SettingHighlightState {
                                title: highlight_title,
                                should_scroll,
                            },
                        );
                    });

                    ScrollArea::vertical()
                        .id_salt(("settings-body-scroll", active_tab))
                        .max_height(body_scroll_h)
                        .show(ui, |ui| {
                            render_settings_tab_body(ui, theme, state, active_tab, actions);
                        });

                    ui.add_space(10.0);
                    ui.separator();
                    ui.add_space(8.0);

                    // Status banner on its own line above the footer row so long validation,
                    // merge conflict, or disk errors never clip Cancel / Apply / Save Settings.
                    if let Some(status) = &state.settings_draft.save_status {
                        let is_err = state.settings_draft.save_status_is_error
                            || status.starts_with("Invalid:")
                            || status.contains("must be")
                            || status.contains("invalid")
                            || status.contains("hotkey:");
                        let rendered_status = if is_err {
                            crate::views::login::redact_error_secrets(status)
                        } else {
                            sanitize_display_text(status)
                        };
                        ui.horizontal_wrapped(|ui| {
                            ui.add(
                                egui::Label::new(
                                    egui::RichText::new(rendered_status)
                                        .size(theme.typography.xs)
                                        .color(if is_err { c.danger } else { c.text_faint }),
                                )
                                .wrap(),
                            );
                            if state.settings_draft.save_conflict
                                && button(
                                    ui,
                                    theme,
                                    "Reload Baseline & Keep Edits",
                                    ButtonVariant::Secondary,
                                )
                                .clicked()
                            {
                                actions.push(UiAction::ReloadSettingsBaseline);
                            }
                        });
                        ui.add_space(4.0);
                    }

                    // Footer: Reset (current page only, draft-only until Save), Cancel, Apply, Save
                    ui.horizontal(|ui| {
                        if button(ui, theme, "Reset Defaults", ButtonVariant::Ghost).clicked() {
                            reset_settings_tab_defaults(
                                &mut state.settings_draft.settings,
                                active_tab,
                            );
                            state.settings_draft.speech_locale = SpeechLocale::from_code(
                                &state.settings_draft.settings.speech_language,
                            );
                            state.settings_draft.recording_hotkey_id = None;
                            state.settings_draft.hotkey_capture_notice = None;
                            if active_tab == SettingsTab::AccountIdentity {
                                state.settings_draft.folder_request = None;
                            }
                            if active_tab == SettingsTab::GamingOverlay {
                                state.settings_draft.overlay_placement_notice = None;
                            }
                            state.settings_draft.dirty = true;
                            state.settings_draft.save_status_is_error = false;
                            state.settings_draft.save_conflict = false;
                            state.settings_draft.save_status = Some(format!(
                                "{} defaults staged — Save to apply",
                                active_tab.label()
                            ));
                        }
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if button(ui, theme, "Save Settings", ButtonVariant::Primary).clicked()
                            {
                                state.settings_draft.recording_hotkey_id = None;
                                match validate_draft_settings(&state.settings_draft.settings) {
                                    Ok(()) => {
                                        let payload =
                                            build_transactional_settings(&state.settings_draft);
                                        // Keep `committed_snapshot` intact until persistence succeeds
                                        // so a failed save can reopen Settings and still Cancel cleanly.
                                        actions.push(UiAction::SaveSettings(Box::new(payload)));
                                        state.dialog = DialogState::None;
                                    }
                                    Err(err) => {
                                        state.settings_draft.save_status_is_error = true;
                                        state.settings_draft.save_status =
                                            Some(format!("Invalid: {err}"));
                                    }
                                }
                            }
                            if button(ui, theme, "Apply", ButtonVariant::Secondary).clicked() {
                                state.settings_draft.recording_hotkey_id = None;
                                match validate_draft_settings(&state.settings_draft.settings) {
                                    Ok(()) => {
                                        let payload =
                                            build_transactional_settings(&state.settings_draft);
                                        // Do not overwrite `committed_snapshot` or clear `dirty`
                                        // before the bridge confirms persistence.
                                        state.settings_draft.save_status_is_error = false;
                                        state.settings_draft.save_status =
                                            Some("Applying…".to_owned());
                                        actions.push(UiAction::SaveSettings(Box::new(payload)));
                                    }
                                    Err(err) => {
                                        state.settings_draft.save_status_is_error = true;
                                        state.settings_draft.save_status =
                                            Some(format!("Invalid: {err}"));
                                    }
                                }
                            }
                            if button(ui, theme, "Cancel", ButtonVariant::Secondary).clicked() {
                                state.settings_draft.cancel_edit();
                                state.dialog = DialogState::None;
                                actions.push(UiAction::CloseDialog);
                            }
                        });
                    });
                });
            });
        },
    );

    if closed {
        state.settings_draft.cancel_edit();
        state.dialog = DialogState::None;
        actions.push(UiAction::CloseDialog);
    }

    let focused = ctx.input(|i| i.focused);
    // Only clear `awaiting_hotkey_release` on the UI side when the window is
    // focused and all keys are confirmed released; leaving the tab, losing
    // focus, saving, cancelling, or closing hands release tracking to the
    // bridge's `ptt_awaiting_release` guard so a still-held PTT chord never
    // opens the microphone on re-registration.
    if state.settings_draft.awaiting_hotkey_release
        && focused
        && ctx.input(|i| i.keys_down.is_empty() && !i.modifiers.any())
        && !state
            .settings_draft
            .native_hotkey_capture
            .as_ref()
            .is_some_and(|native| native.held)
    {
        state.settings_draft.awaiting_hotkey_release = false;
    }

    let now_recording_hotkey = state.dialog == DialogState::Settings
        && state.settings_draft.active_tab == SettingsTab::HotkeysPtt
        && focused
        && (state.settings_draft.recording_hotkey_id.is_some()
            || state.settings_draft.awaiting_hotkey_release);
    if now_recording_hotkey {
        // Media keys, CapsLock and the like do not wake the window.
        ctx.request_repaint_after(std::time::Duration::from_millis(10));
    }
    if was_recording_hotkey != now_recording_hotkey {
        actions.push(UiAction::SetHotkeyRecording(now_recording_hotkey));
    }
}

/// Resets only the settings owned by `tab` back to their defaults, preserving
/// all other tabs as well as user data (`blocked_users`, `muted_users`,
/// `user_notes`, `user_volumes`, `notify_keywords`, `hotkey_profiles`,
/// `whisper_lists`, `bookmarks`, `recents`, `contacts`, `e2ee_verified`).
fn reset_settings_tab_defaults(s: &mut noxa_client::Settings, tab: SettingsTab) {
    let def = noxa_client::Settings::default();
    match tab {
        SettingsTab::AccountIdentity => account::reset_defaults(s, def),
        SettingsTab::DevicesE2eeTrust => devices::reset_defaults(s, def),
        SettingsTab::AudioVoice => audio::reset_defaults(s, def),
        SettingsTab::VideoCapture => video::reset_defaults(s, def),
        SettingsTab::HotkeysPtt => hotkeys::reset_defaults(s, def),
        SettingsTab::AppearanceThemes => appearance::reset_defaults(s, def),
        SettingsTab::NotificationsSounds => notifications::reset_defaults(s, def),
        SettingsTab::GamingOverlay => gaming_overlay::reset_defaults(s, def),
        SettingsTab::NetworkDiagnostics => network::reset_defaults(s, def),
        SettingsTab::Updates => updates::reset_defaults(s, def),
    }
}

fn render_settings_tab_body(
    ui: &mut Ui,
    theme: &Theme,
    state: &mut UiState,
    tab: SettingsTab,
    actions: &mut Vec<UiAction>,
) {
    if tab != SettingsTab::HotkeysPtt {
        state.settings_draft.recording_hotkey_id = None;
        state.settings_draft.hotkey_capture_notice = None;
    }
    match tab {
        SettingsTab::AccountIdentity => account::render(ui, theme, state, actions),
        SettingsTab::DevicesE2eeTrust => devices::render(ui, theme, state, actions),
        SettingsTab::AudioVoice => audio::render(ui, theme, state, actions),
        SettingsTab::VideoCapture => video::render(ui, theme, state),
        SettingsTab::HotkeysPtt => hotkeys::render(ui, theme, state),
        SettingsTab::AppearanceThemes => appearance::render(ui, theme, state),
        SettingsTab::NotificationsSounds => notifications::render(ui, theme, state, actions),
        SettingsTab::GamingOverlay => gaming_overlay::render(ui, theme, state, actions),
        SettingsTab::NetworkDiagnostics => network::render(ui, theme, state, actions),
        SettingsTab::Updates => updates::render(ui, theme, state, actions),
    }
}

fn setting_row(ui: &mut Ui, theme: &Theme, title: &str, help: &str, control: impl FnOnce(&mut Ui)) {
    setting_row_gated(ui, theme, title, help, true, control);
}

/// Renders a settings row that can be cleanly gated by [`SETTINGS_FEATURES`],
/// disabling the control and showing a `"Not available yet"` pill when `available == false`.
pub(super) fn setting_row_gated(
    ui: &mut Ui,
    theme: &Theme,
    title: &str,
    help: &str,
    available: bool,
    control: impl FnOnce(&mut Ui),
) {
    let c = &theme.colors;
    let hl = ui
        .ctx()
        .data(|d| d.get_temp::<SettingHighlightState>(settings_highlight_state_id()))
        .unwrap_or_default();
    let is_highlighted = hl.title.as_deref() == Some(title);
    let row_resp = egui::Frame::NONE
        .fill(if is_highlighted {
            c.bg_panel.blend(c.accent.gamma_multiply(0.14))
        } else {
            Color32::TRANSPARENT
        })
        .stroke(if is_highlighted {
            Stroke::new(1.0, c.border_accent)
        } else {
            Stroke::NONE
        })
        .corner_radius(CornerRadius::same(theme.radius.sm))
        .inner_margin(if is_highlighted {
            egui::Margin::symmetric(8, 6)
        } else {
            egui::Margin::ZERO
        })
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.vertical(|ui| {
                    ui.set_max_width(340.0);
                    ui.horizontal_wrapped(|ui| {
                        ui.label(
                            egui::RichText::new(title)
                                .size(theme.typography.body)
                                .strong()
                                .color(if is_highlighted {
                                    c.accent
                                } else if available {
                                    c.text
                                } else {
                                    c.text_dim
                                }),
                        );
                        if !available {
                            badge_pill(ui, theme, "Not available yet", BadgeTone::Neutral);
                        }
                    });
                    ui.label(
                        egui::RichText::new(help)
                            .size(theme.typography.xs)
                            .color(c.text_faint),
                    );
                });
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.add_enabled_ui(available, control);
                });
            });
        })
        .response;
    if is_highlighted && hl.should_scroll {
        row_resp.scroll_to_me_animation(
            Some(egui::Align::Center),
            egui::style::ScrollAnimation::none(),
        );
    }
    ui.separator();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn devices_are_shown_by_name_and_found_by_id() {
        let device = |id: &str, name: &str| AudioDeviceItem {
            id: id.to_owned(),
            name: name.to_owned(),
        };
        let devices = [device("{a}.{1}", "Headset"), device("{a}.{2}", "Headset")];
        for (saved, label) in [
            ("", "System Default"),
            ("System Default", "System Default"),
            ("default", "System Default"),
            ("communications", "Windows communication device"),
            ("{a}.{1}", "Headset"),
            ("{a}.{2}", "Headset (2)"),
            // Saved by an earlier version.
            ("Headset", "Headset"),
            ("Webcam", "Webcam (disconnected)"),
            ("{a}.{3}", "Saved device (disconnected)"),
        ] {
            assert_eq!(saved_device_label(saved, &devices), label, "{saved}");
        }
    }
}
