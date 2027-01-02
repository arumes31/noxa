//! Client settings model, schema migrations, normalization, validation,
//! atomic JSON persistence, and 3-way conflict-detecting edit merge
//! (port of `client/settings.go`, `client/gaming_overlay_colors.go`,
//! `client/camera_background.go`).

use std::collections::{BTreeMap, HashSet};
use std::io::{self, Cursor};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STD;
use image::{ImageFormat, ImageReader};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value};
use tracing::warn;

use crate::fs_util::{
    open_parent_root, user_config_dir, write_private_file_atomic_with_mode,
    write_private_file_atomic_with_rename,
};
use crate::security::hotkeyspec::validate_hotkey_spec;

/// Current settings schema generation (`settingsVersion`).
pub const SETTINGS_VERSION: i32 = 15;

/// Default idle status line (`defaultAutoAwayMessage`).
pub const DEFAULT_AUTO_AWAY_MESSAGE: &str = "auto-away";

/// Sentinel marking an automatic idle status update (`autoAwaySentinel`).
pub const AUTO_AWAY_SENTINEL: &str = "auto-away";

/// Server status-message byte cap (`maxAutoAwayMessageBytes`).
pub const MAX_AUTO_AWAY_MESSAGE_BYTES: usize = 200;

/// Reads JSON `null` as the default: Go writes nil slices and maps that way.
pub(crate) fn deserialize_null_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    T: Default + Deserialize<'de>,
    D: Deserializer<'de>,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

/// Same for the values of a map.
fn deserialize_null_values<'de, D, T>(deserializer: D) -> Result<BTreeMap<String, T>, D::Error>
where
    T: Default + Deserialize<'de>,
    D: Deserializer<'de>,
{
    let map: BTreeMap<String, Option<T>> = deserialize_null_default(deserializer)?;
    Ok(map
        .into_iter()
        .map(|(key, value)| (key, value.unwrap_or_default()))
        .collect())
}

fn is_false(b: &bool) -> bool {
    !*b
}

fn is_zero_i32(v: &i32) -> bool {
    *v == 0
}

/// Saved server entry (address + nickname; never passwords).
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Bookmark {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub addr: String,
    #[serde(default)]
    pub nickname: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub folder: String,
    #[serde(default, skip_serializing_if = "is_zero_i32")]
    pub order: i32,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub color: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub auto_connect: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub profile: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub nickname_override: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub avatar_override_b64: String,
}

impl Bookmark {
    /// Whether both name the same entry, wherever it stands in its folder.
    pub fn is_entry(&self, other: &Self) -> bool {
        self.addr == other.addr
            && self.nickname == other.nickname
            && self.name == other.name
            && self.folder == other.folder
    }
}

/// Brings bookmarks into the order in which they are shown: by folder, within a
/// folder as the user arranged them (`sortedBookmarks`).
pub fn sort_bookmarks(bookmarks: &mut [Bookmark]) {
    bookmarks.sort_by_cached_key(|b| {
        let folder = (b.folder.to_lowercase(), b.folder.clone());
        (folder, b.order, b.name.to_lowercase())
    });
}

/// Stored contact (unique ID + label + nickname history).
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Contact {
    #[serde(default)]
    pub unique_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub label: String,
    #[serde(
        default,
        deserialize_with = "deserialize_null_default",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub nick_history: Vec<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub notify_online: bool,
}

/// One row of the notification matrix.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotifyChannels {
    #[serde(default)]
    pub toast: bool,
    #[serde(default)]
    pub sound: bool,
    #[serde(default)]
    pub flash: bool,
    #[serde(default)]
    pub native: bool,
}

/// Per-channel notification override.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChannelOverride {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub messages: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub mentions: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub joins: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub muted: bool,
    #[serde(default, skip_serializing_if = "is_zero_i32")]
    pub watch_threshold: i32,
}

/// A status of the user that ends at `expires_at` (Unix milliseconds).
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatusExpiryRecord {
    pub unique_id: String,
    pub server: String,
    pub expires_at: i64,
}

/// The screen or window that was shared last, to find it again.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SharedSource {
    pub window: bool,
    /// Of the picker; windows get a new one each time.
    pub id: String,
    pub exe: String,
    pub title: String,
    pub width: u32,
    pub height: u32,
}

/// One entry of the connect history (max 10, no passwords).
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecentServer {
    #[serde(default)]
    pub addr: String,
    #[serde(default)]
    pub nickname: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub display_name: String,
    #[serde(default)]
    pub last_used: i64,
}

/// Named per-server hotkey override set.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HotkeyProfile {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub ptt: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub mute_toggle: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub whisper_reply: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub compact_toggle: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub zen_toggle: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub deafen_toggle: String,
}

/// Complete client user preferences (`client/settings.go`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub settings_base: String,
    pub settings_version: i32,

    #[serde(deserialize_with = "deserialize_null_default")]
    pub bookmarks: Vec<Bookmark>,
    #[serde(deserialize_with = "deserialize_null_default")]
    pub recents: Vec<RecentServer>,

    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub display_name: String,

    // Window / system integration
    pub always_on_top: bool,
    pub minimize_to_tray: bool,
    pub close_to_tray: bool,
    pub compact_mode: bool,
    pub theme: String,
    pub accent_color: String,
    pub user_css: String,
    pub ui_font: String,
    pub ui_font_size: i32,
    pub window_opacity: i32,

    // Accessibility & polish
    pub language: String,
    pub reduce_motion: bool,
    pub sidebar_width: i32,
    pub details_width: i32,
    pub dnd_enabled: bool,
    pub notification_snooze_until: i64,
    pub dnd_from: String,
    pub dnd_to: String,

    // Capture
    pub capture_device_id: String,
    pub activation_mode: String,
    pub vad_threshold: f64,
    pub echo_cancellation: bool,
    pub noise_suppression: bool,

    // Playback
    pub playback_device_id: String,
    pub volume: i32,

    // Hotkeys
    pub hotkey_ptt: String,
    pub hotkey_mute: String,
    pub hotkey_deafen: String,
    pub hotkey_zen: String,
    pub hotkey_compact: String,
    #[serde(
        default,
        deserialize_with = "deserialize_null_default",
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    pub hotkey_profiles: BTreeMap<String, HotkeyProfile>,

    // Chat
    pub chat_max_lines: i32,
    pub log_channel_chat: bool,
    pub log_private_chat: bool,
    pub log_server_chat: bool,

    // Notifications
    pub notify_join_leave: bool,
    pub notify_connection: bool,
    pub play_sounds: bool,
    pub whisper_sound: bool,
    pub chat_notification_level: String,

    // Whisper lists
    #[serde(deserialize_with = "deserialize_null_default")]
    pub whisper_clients: Vec<String>,
    #[serde(deserialize_with = "deserialize_null_default")]
    pub whisper_channels: Vec<i64>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub whisper_channels_server: String,
    pub whisper_active: bool,

    // Misc
    pub download_folder: String,
    pub reconnect_on_loss: bool,
    pub updates_auto_check: bool,
    pub updates_auto_install: bool,
    pub updates_check_on_reconnect: bool,
    pub updates_check_periodically: bool,
    pub updates_check_interval_hours: i32,

    // Voice UX
    #[serde(deserialize_with = "deserialize_null_default")]
    pub user_volumes: BTreeMap<String, i32>,
    #[serde(deserialize_with = "deserialize_null_default")]
    pub user_share_volumes: BTreeMap<String, i32>,
    #[serde(deserialize_with = "deserialize_null_default")]
    pub muted_share_users: Vec<String>,
    #[serde(deserialize_with = "deserialize_null_default")]
    pub muted_users: Vec<String>,
    pub ptt_release_delay_ms: i32,
    pub warn_muted_talking: bool,
    pub warn_empty_channel: bool,
    pub sound_pack: String,
    pub sound_volume: i32,
    pub effects_enabled: bool,
    pub duck_effects_while_speaking: bool,
    pub spoken_messages: bool,
    pub speech_volume: i32,
    pub speech_language: String,
    pub speech_connection: bool,
    pub speech_channel: bool,
    pub speech_admin: bool,
    pub speech_removal: bool,
    pub speech_permissions: bool,
    pub speech_names: bool,
    #[serde(
        default,
        deserialize_with = "deserialize_null_default",
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    pub speech_events: BTreeMap<String, bool>,
    #[serde(deserialize_with = "deserialize_null_default")]
    pub event_sounds: BTreeMap<String, bool>,
    pub whisper_reply_hotkey: String,
    pub voice_limiter: bool,
    pub positional_audio: bool,
    pub gain_normalize: bool,

    // Video & Gaming Overlay
    pub camera_fps: i32,
    pub low_bandwidth: bool,
    pub camera_device_id: String,
    pub camera_background: String,
    pub camera_background_scene: String,
    pub gaming_overlay: bool,
    pub gaming_overlay_animate: bool,
    pub gaming_overlay_style: String,
    pub gaming_overlay_self_color: String,
    pub gaming_overlay_blue_start: i32,
    pub gaming_overlay_blue_end: i32,
    pub gaming_overlay_position: String,
    pub gaming_overlay_monitor: String,
    pub gaming_overlay_scale: i32,
    pub gaming_overlay_opacity: i32,
    pub gaming_overlay_x: i32,
    pub gaming_overlay_y: i32,
    pub gaming_overlay_game_ui: String,
    pub gaming_overlay_avoid_zones: bool,
    pub gaming_overlay_only_speaking: bool,
    pub gaming_overlay_chat_peek: bool,
    pub gaming_overlay_auto_hide: bool,
    pub camera_background_image: String,
    pub camera_blur_strength: i32,
    pub camera_mirror_preview: bool,

    // Security
    pub allow_plaintext: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub disable_quic: bool,
    #[serde(
        default,
        deserialize_with = "deserialize_null_default",
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    pub e2ee_verified: BTreeMap<String, String>,

    // Chat display
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link_previews: Option<bool>,
    pub chat_timestamps: String,
    pub chat_density: String,
    pub chat_undo_seconds: i32,
    pub chat_font_size: i32,
    pub chat_layout: String,
    pub sys_join_leave: bool,
    pub sys_kick: bool,
    #[serde(deserialize_with = "deserialize_null_default")]
    pub last_read_channels: BTreeMap<String, i64>,
    pub dismissed_announcement: String,
    pub skip_own_delete_confirm: bool,

    // Emoji picker
    #[serde(
        default,
        deserialize_with = "deserialize_null_default",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub emoji_recents: Vec<String>,
    #[serde(
        default,
        deserialize_with = "deserialize_null_default",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub emoji_favorites: Vec<String>,

    // Social & meta
    #[serde(
        default,
        deserialize_with = "deserialize_null_default",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub contacts: Vec<Contact>,
    #[serde(
        default,
        deserialize_with = "deserialize_null_default",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub blocked_users: Vec<String>,
    #[serde(
        default,
        deserialize_with = "deserialize_null_default",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub muted_conversations: Vec<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub hide_chat_activity: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub hide_lobby_presence: bool,
    #[serde(
        default,
        deserialize_with = "deserialize_null_default",
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    pub user_notes: BTreeMap<String, String>,
    #[serde(
        default,
        deserialize_with = "deserialize_null_values",
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    pub recent_channels: BTreeMap<String, Vec<i64>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_shared_source: Option<SharedSource>,
    pub auto_away_minutes: i32,
    pub auto_away_message: String,
    pub onboarding_done: bool,
    pub last_seen_version: String,

    // Identity
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub active_identity: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub identity_key_protection: String,

    // Native notifications
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub windows_notifications: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_notification_previews: Option<bool>,

    // Notifications (wave 9)
    #[serde(
        default,
        deserialize_with = "deserialize_null_default",
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    pub notify_matrix: BTreeMap<String, NotifyChannels>,
    #[serde(
        default,
        deserialize_with = "deserialize_null_default",
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    pub channel_notify: BTreeMap<String, ChannelOverride>,
    /// When the own status clears by itself, once for each server and account.
    /// The server has no such field.
    #[serde(
        default,
        deserialize_with = "deserialize_null_default",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub status_expiry: Vec<StatusExpiryRecord>,
    #[serde(
        default,
        deserialize_with = "deserialize_null_values",
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    pub keywords: BTreeMap<String, Vec<String>>,
    pub alpha_dismissed: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub mobile_hint: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub secure_notice_seen: bool,
}

impl Default for Settings {
    fn default() -> Self {
        default_settings()
    }
}

/// Returns the default `event_sounds` map matching Go's `DefaultSettings`.
pub fn default_event_sounds() -> BTreeMap<String, bool> {
    const KEYS: &[&str] = &[
        "join",
        "leave",
        "connection_connected",
        "connection_reconnected",
        "connection_disconnected",
        "connection_lost",
        "connection_reconnecting",
        "connection_failed",
        "server_error",
        "own_channel_join",
        "own_channel_switch",
        "own_channel_leave",
        "user_join",
        "user_leave",
        "user_move_in",
        "user_move_out",
        "mic_on",
        "mic_off",
        "deafen_on",
        "deafen_off",
        "ptt_on",
        "ptt_off",
        "mention",
        "keyword",
        "dm",
        "channel_message",
        "whisper",
        "poke",
        "join_leave",
        "buddy_online",
        "kick",
        "ban",
        "announcement",
        "channel_watch",
        "stream_watch_started",
    ];
    KEYS.iter().map(|&k| (k.to_string(), true)).collect()
}

/// Returns the built-in default client settings (`DefaultSettings`).
pub fn default_settings() -> Settings {
    Settings {
        settings_base: String::new(),
        settings_version: SETTINGS_VERSION,
        bookmarks: Vec::new(),
        recents: Vec::new(),
        display_name: String::new(),

        always_on_top: false,
        minimize_to_tray: false,
        close_to_tray: false,
        compact_mode: false,
        theme: "midnight".to_string(),
        accent_color: String::new(),
        user_css: String::new(),
        ui_font: "outfit".to_string(),
        ui_font_size: 14,
        window_opacity: 100,

        language: String::new(),
        reduce_motion: false,
        sidebar_width: 0,
        details_width: 0,
        dnd_enabled: false,
        notification_snooze_until: 0,
        dnd_from: String::new(),
        dnd_to: String::new(),

        capture_device_id: String::new(),
        activation_mode: "ptt".to_string(),
        vad_threshold: 50.0,
        echo_cancellation: true,
        noise_suppression: true,

        playback_device_id: String::new(),
        volume: 100,

        hotkey_ptt: String::new(),
        hotkey_mute: String::new(),
        hotkey_deafen: String::new(),
        hotkey_zen: "Ctrl+Shift+Z".to_string(),
        hotkey_compact: String::new(),
        hotkey_profiles: BTreeMap::new(),

        chat_max_lines: 200,
        log_channel_chat: false,
        log_private_chat: false,
        log_server_chat: false,

        notify_join_leave: true,
        notify_connection: true,
        play_sounds: true,
        whisper_sound: true,
        chat_notification_level: "all".to_string(),

        whisper_clients: Vec::new(),
        whisper_channels: Vec::new(),
        whisper_channels_server: String::new(),
        whisper_active: false,

        download_folder: String::new(),
        reconnect_on_loss: true,
        updates_auto_check: true,
        updates_auto_install: true,
        updates_check_on_reconnect: true,
        updates_check_periodically: true,
        updates_check_interval_hours: 2,

        user_volumes: BTreeMap::new(),
        user_share_volumes: BTreeMap::new(),
        muted_share_users: Vec::new(),
        muted_users: Vec::new(),
        ptt_release_delay_ms: 0,
        warn_muted_talking: true,
        warn_empty_channel: true,
        sound_pack: "noxa".to_string(),
        sound_volume: 100,
        effects_enabled: true,
        duck_effects_while_speaking: false,
        spoken_messages: true,
        speech_volume: 100,
        speech_language: "interface".to_string(),
        speech_connection: true,
        speech_channel: true,
        speech_admin: true,
        speech_removal: true,
        speech_permissions: true,
        speech_names: true,
        speech_events: BTreeMap::new(),
        event_sounds: default_event_sounds(),
        whisper_reply_hotkey: "Ctrl+R".to_string(),
        voice_limiter: true,
        positional_audio: false,
        gain_normalize: false,

        camera_fps: 30,
        low_bandwidth: false,
        camera_device_id: String::new(),
        camera_background: "none".to_string(),
        camera_background_scene: "slate".to_string(),
        gaming_overlay: true,
        gaming_overlay_animate: true,
        gaming_overlay_style: "default".to_string(),
        gaming_overlay_self_color: "#43c798".to_string(),
        gaming_overlay_blue_start: 195,
        gaming_overlay_blue_end: 235,
        gaming_overlay_position: "center-left".to_string(),
        gaming_overlay_monitor: String::new(),
        gaming_overlay_scale: 80,
        gaming_overlay_opacity: 88,
        gaming_overlay_x: 0,
        gaming_overlay_y: 0,
        gaming_overlay_game_ui: "none".to_string(),
        gaming_overlay_avoid_zones: true,
        gaming_overlay_only_speaking: true,
        gaming_overlay_chat_peek: false,
        gaming_overlay_auto_hide: false,
        camera_background_image: String::new(),
        camera_blur_strength: 14,
        camera_mirror_preview: true,

        allow_plaintext: false,
        disable_quic: false,
        e2ee_verified: BTreeMap::new(),

        link_previews: None,
        chat_timestamps: "absolute".to_string(),
        chat_density: "comfortable".to_string(),
        chat_undo_seconds: 0,
        chat_font_size: 14,
        chat_layout: "irc".to_string(),
        sys_join_leave: true,
        sys_kick: true,
        last_read_channels: BTreeMap::new(),
        dismissed_announcement: String::new(),
        skip_own_delete_confirm: false,

        emoji_recents: Vec::new(),
        emoji_favorites: Vec::new(),

        contacts: Vec::new(),
        blocked_users: Vec::new(),
        muted_conversations: Vec::new(),
        hide_chat_activity: false,
        hide_lobby_presence: false,
        user_notes: BTreeMap::new(),
        recent_channels: BTreeMap::new(),
        last_shared_source: None,
        auto_away_minutes: 15,
        auto_away_message: DEFAULT_AUTO_AWAY_MESSAGE.to_string(),
        onboarding_done: false,
        last_seen_version: String::new(),

        active_identity: String::new(),
        identity_key_protection: String::new(),

        windows_notifications: None,
        native_notification_previews: None,

        notify_matrix: BTreeMap::new(),
        channel_notify: BTreeMap::new(),
        status_expiry: Vec::new(),
        keywords: BTreeMap::new(),
        alpha_dismissed: String::new(),
        mobile_hint: String::new(),
        secure_notice_seen: false,
    }
}

/// Returns the default settings file path: `<UserConfigDir>/noxa/settings.json`.
pub fn settings_path() -> io::Result<PathBuf> {
    Ok(user_config_dir()?.join("noxa").join("settings.json"))
}

/// Formats and byte-clamps an auto-away status message on a UTF-8 char
/// boundary (`App.autoAwayMessage`).
pub fn format_auto_away_message(raw: &str) -> String {
    let trimmed = raw.trim();
    let msg = if trimmed.is_empty() {
        DEFAULT_AUTO_AWAY_MESSAGE
    } else {
        trimmed
    };
    if msg.len() <= MAX_AUTO_AWAY_MESSAGE_BYTES {
        return msg.to_string();
    }
    let mut cut = MAX_AUTO_AWAY_MESSAGE_BYTES;
    while cut > 0 && !msg.is_char_boundary(cut) {
        cut -= 1;
    }
    msg[..cut].to_string()
}

/// Validates a `#rrggbb` overlay hex color (`gaming_overlay_colors.go`).
pub fn valid_overlay_color(value: &str) -> bool {
    value.len() == 7 && value.starts_with('#') && value[1..].bytes().all(|b| b.is_ascii_hexdigit())
}

/// Clamps and normalizes gaming overlay colors on `s`.
pub fn normalize_overlay_colors(s: &mut Settings) {
    if !valid_overlay_color(&s.gaming_overlay_self_color) {
        s.gaming_overlay_self_color = "#43c798".to_string();
    }
    s.gaming_overlay_self_color = s.gaming_overlay_self_color.to_ascii_lowercase();
    if s.gaming_overlay_blue_start == 0 {
        s.gaming_overlay_blue_start = 195;
    }
    if s.gaming_overlay_blue_end == 0 {
        s.gaming_overlay_blue_end = 235;
    }
    s.gaming_overlay_blue_start = clamp_setting(s.gaming_overlay_blue_start, 180, 220);
    s.gaming_overlay_blue_end =
        (s.gaming_overlay_blue_start + 20).max(clamp_setting(s.gaming_overlay_blue_end, 200, 240));
}

/// Computes the interpolated overlay blue hex color for `hue` (`overlayBlueColor`).
pub fn overlay_blue_color(hue: i32) -> String {
    let green = ((224.0 - 170.0 * (f64::from(hue) - 180.0) / 60.0).round() as i32).clamp(0, 255);
    format!("#36{green:02x}e0")
}

/// Migrates legacy gaming overlay styles to `"default"` (`normalizeOverlayStyle`).
pub fn normalize_overlay_style(_style: &str) -> String {
    "default".to_string()
}

/// Validates a custom camera background data URL (`camera_background.go`):
/// empty is allowed; otherwise PNG or JPEG data URL up to 2 MiB and 2048×2048 px.
pub fn validate_camera_background(value: &str) -> Result<(), String> {
    if value.is_empty() {
        return Ok(());
    }
    let invalid = || {
        "camera background must be a PNG or JPEG image up to 2 MiB and 2048×2048 pixels".to_string()
    };
    if value.len() > 2_800_000 {
        return Err(invalid());
    }
    let raw = value
        .strip_prefix("data:image/png;base64,")
        .or_else(|| value.strip_prefix("data:image/jpeg;base64,"))
        .ok_or_else(invalid)?;
    if raw.is_empty() {
        return Err(invalid());
    }
    let data = BASE64_STD.decode(raw.as_bytes()).map_err(|_| invalid())?;
    if data.len() > 2 * 1024 * 1024 {
        return Err(invalid());
    }
    let reader = ImageReader::new(Cursor::new(&data))
        .with_guessed_format()
        .map_err(|_| invalid())?;
    let format = reader.format().ok_or_else(invalid)?;
    if !matches!(format, ImageFormat::Png | ImageFormat::Jpeg) {
        return Err(invalid());
    }
    let (w, h) = reader.into_dimensions().map_err(|_| invalid())?;
    if w < 1 || h < 1 || w > 2048 || h > 2048 {
        return Err(invalid());
    }
    Ok(())
}

/// Repairs settings files written by earlier client generations (`migrateSettings`).
pub fn migrate_settings(mut s: Settings) -> Settings {
    if s.settings_version < 1 {
        s.play_sounds = true;
    }
    if s.settings_version < 2 && s.auto_away_message.is_empty() {
        s.auto_away_message = DEFAULT_AUTO_AWAY_MESSAGE.to_string();
    }
    if s.settings_version < 3 && s.window_opacity == 0 {
        s.window_opacity = 100;
    }
    if s.settings_version < 4 && s.chat_notification_level.is_empty() {
        s.chat_notification_level = "all".to_string();
    }
    if s.settings_version < 5 && s.hotkey_ptt.trim().eq_ignore_ascii_case("Space") {
        s.hotkey_ptt.clear();
    }
    if s.settings_version < 6 {
        s.reconnect_on_loss = true;
    }
    if s.settings_version < 7 {
        migrate_event_sound_splits(&mut s);
    }
    if s.settings_version < 8 {
        if !s.play_sounds || s.sound_volume == 0 {
            s.spoken_messages = false;
        }
        s.sound_pack = "noxa".to_string();
        if let Some(&kick) = s.event_sounds.get("kick") {
            s.event_sounds.insert("ban".to_string(), kick);
        }
    }
    if s.settings_version < 11 && s.gaming_overlay_scale == 100 {
        s.gaming_overlay_scale = 80;
    }
    if s.settings_version < 13 && (s.theme == "dark" || s.theme.is_empty()) {
        s.theme = "arctic".to_string();
    }
    if s.settings_version < 14 && (s.theme == "arctic" || s.theme.is_empty()) {
        s.theme = "midnight".to_string();
    }
    if s.settings_version < 11 && s.gaming_overlay_position == "top-right" {
        s.gaming_overlay_position = "center-left".to_string();
    }
    if s.settings_version < 15 && s.chat_undo_seconds == 5 {
        s.chat_undo_seconds = 0;
    }
    s.settings_version = SETTINGS_VERSION;
    s
}

/// Carries pre-v7 legacy event sound flags onto their split successors.
pub fn migrate_event_sound_splits(s: &mut Settings) {
    if s.event_sounds.is_empty() {
        return;
    }
    const SPLITS: &[(&str, &[&str])] = &[
        ("join", &["own_channel_join", "own_channel_switch"]),
        ("leave", &["own_channel_leave"]),
        (
            "join_leave",
            &["user_join", "user_leave", "user_move_in", "user_move_out"],
        ),
    ];
    for &(legacy, targets) in SPLITS {
        if let Some(&enabled) = s.event_sounds.get(legacy) {
            for &event in targets {
                s.event_sounds.insert(event.to_string(), enabled);
            }
        }
    }
}

/// Clamps presentation-only preferences without rewriting structural enums.
pub fn normalize_settings(mut s: Settings) -> Settings {
    if !matches!(s.updates_check_interval_hours, 1 | 2 | 4 | 8 | 24) {
        s.updates_check_interval_hours = 2;
    }
    s.theme = "midnight".to_string();
    s.gaming_overlay_scale = clamp_setting(s.gaming_overlay_scale, 75, 200);
    s.gaming_overlay_style = normalize_overlay_style(&s.gaming_overlay_style);
    normalize_overlay_colors(&mut s);
    s.gaming_overlay_opacity = clamp_setting(s.gaming_overlay_opacity, 20, 100);
    s.gaming_overlay_x = clamp_setting(s.gaming_overlay_x, 0, 100);
    s.gaming_overlay_y = clamp_setting(s.gaming_overlay_y, 0, 100);
    if s.gaming_overlay_game_ui.is_empty() {
        s.gaming_overlay_game_ui = "none".to_string();
    }
    s.camera_blur_strength = clamp_setting(s.camera_blur_strength, 2, 30);
    for volume in s.user_share_volumes.values_mut() {
        *volume = clamp_setting(*volume, 0, 200);
    }
    s.sound_pack = "noxa".to_string();
    s.sound_volume = clamp_setting(s.sound_volume, 0, 200);
    s.speech_volume = clamp_setting(s.speech_volume, 0, 200);
    if s.speech_language.is_empty() {
        s.speech_language = "interface".to_string();
    }
    s.window_opacity = clamp_setting(s.window_opacity, 20, 100);
    s.ui_font_size = clamp_setting(s.ui_font_size, 10, 20);
    s.chat_undo_seconds = clamp_setting(s.chat_undo_seconds, 0, 30);
    s.chat_font_size = clamp_setting(s.chat_font_size, 12, 18);
    s.sidebar_width = normalize_panel_width(s.sidebar_width);
    s.details_width = normalize_panel_width(s.details_width);
    s.chat_max_lines = clamp_setting(s.chat_max_lines, 10, 5000);
    s.emoji_recents = bounded_emoji_list(&s.emoji_recents, 24);
    s.emoji_favorites = bounded_emoji_list(&s.emoji_favorites, 48);
    s
}

/// Keeps at most `max` unique non-empty emoji entries of at most 64 bytes.
pub fn bounded_emoji_list(list: &[String], max: usize) -> Vec<String> {
    if list.is_empty() || max == 0 {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(list.len().min(max));
    let mut seen = HashSet::with_capacity(list.len());
    for item in list {
        if item.is_empty() || item.len() > 64 {
            continue;
        }
        if seen.insert(item.as_str()) {
            out.push(item.clone());
            if out.len() == max {
                break;
            }
        }
    }
    out
}

/// Clamps `value` to `[min, max]`.
pub fn clamp_setting(value: i32, min: i32, max: i32) -> i32 {
    value.clamp(min, max)
}

/// Preserves `0` (default width) and otherwise clamps to `160..=560`.
pub fn normalize_panel_width(value: i32) -> i32 {
    if value == 0 {
        return 0;
    }
    clamp_setting(value, 160, 560)
}

/// Decodes settings JSON onto `default_settings()`, merging `event_sounds`
/// keys (matching Go `json.Unmarshal` onto an initialized map) and discarding
/// individual mistyped top-level keys instead of losing the entire profile.
pub fn decode_settings_json(data: &[u8]) -> Settings {
    let Ok(Value::Object(raw_obj)) = serde_json::from_slice::<Value>(data) else {
        return default_settings();
    };
    let default_val = serde_json::to_value(default_settings()).expect("settings serializable");
    let Value::Object(base_map) = default_val else {
        return default_settings();
    };

    // Fast path: merge raw_obj onto base_map and try deserializing whole struct.
    let merged_map = merge_raw_json_onto_defaults(&base_map, &raw_obj);
    if let Ok(parsed) = serde_json::from_value::<Settings>(Value::Object(merged_map)) {
        return normalize_settings(migrate_settings(parsed));
    }

    // Recovery path (mirrors Go's `loadSettingsAt` loop): test each incoming
    // key individually against `base_map`, dropping any mistyped top-level key.
    let mut cleaned = Map::new();
    for (k, v) in &raw_obj {
        let mut single = Map::new();
        single.insert(k.clone(), v.clone());
        let probe = merge_raw_json_onto_defaults(&base_map, &single);
        if serde_json::from_value::<Settings>(Value::Object(probe)).is_ok() {
            cleaned.insert(k.clone(), v.clone());
        } else {
            warn!(key = %k, "settings: ignoring key with unexpected type");
        }
    }
    let final_map = merge_raw_json_onto_defaults(&base_map, &cleaned);
    match serde_json::from_value::<Settings>(Value::Object(final_map)) {
        Ok(parsed) => normalize_settings(migrate_settings(parsed)),
        Err(_) => default_settings(),
    }
}

fn merge_raw_json_onto_defaults(
    defaults: &Map<String, Value>,
    incoming: &Map<String, Value>,
) -> Map<String, Value> {
    let mut out = defaults.clone();
    // Pre-v1 files lacked `settings_version`; in Go unmarshaling onto
    // DefaultSettings() leaves `SettingsVersion = 15` unless the file specifies
    // `settings_version: 0` (or another version), matching Go's behavior.
    for (k, v) in incoming {
        if k == "event_sounds" {
            match v {
                Value::Object(inc_map) => {
                    let mut combined = match out.get("event_sounds") {
                        Some(Value::Object(def_map)) => def_map.clone(),
                        _ => Map::new(),
                    };
                    for (ek, ev) in inc_map {
                        combined.insert(ek.clone(), ev.clone());
                    }
                    out.insert(k.clone(), Value::Object(combined));
                }
                Value::Null => {
                    out.insert(k.clone(), Value::Object(Map::new()));
                }
                other => {
                    out.insert(k.clone(), other.clone());
                }
            }
            continue;
        }
        // In Go, JSON `null` leaves scalar fields unchanged (retaining default).
        if v.is_null()
            && let Some(def_val) = defaults.get(k)
            && (def_val.is_boolean() || def_val.is_number() || def_val.is_string())
        {
            continue;
        }
        out.insert(k.clone(), v.clone());
    }
    out
}

/// Loads settings from `path`, falling back to defaults when missing or corrupt.
pub fn load_settings_at(path: &Path) -> Settings {
    let Ok((root, name)) = open_parent_root(path) else {
        return default_settings();
    };
    let mut data_res = root.read(&name);
    let mut tries = 0;
    while let Err(ref err) = data_res {
        if err.kind() == io::ErrorKind::NotFound || tries >= 10 {
            break;
        }
        thread::sleep(Duration::from_millis(100));
        data_res = root.read(&name);
        tries += 1;
    }
    let Ok(data) = data_res else {
        return default_settings();
    };
    decode_settings_json(&data)
}

/// Saves `s` atomically to `path` with `0600` permissions (`saveSettingsAt`).
pub fn save_settings_at(path: &Path, s: &Settings) -> io::Result<()> {
    if path.as_os_str().is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "settings path is empty",
        ));
    }
    let normalized = normalize_settings(s.clone());
    let raw = serde_json::to_vec_pretty(&normalized)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    write_private_file_atomic_with_mode(path, &raw, ".settings-", 0o750)
}

/// Same as [`save_settings_at`] with a custom rename function (for atomicity tests).
pub fn save_settings_at_with_rename<F>(path: &Path, s: &Settings, rename_fn: F) -> io::Result<()>
where
    F: FnOnce(&Path, &Path) -> io::Result<()>,
{
    if path.as_os_str().is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "settings path is empty",
        ));
    }
    let normalized = normalize_settings(s.clone());
    let raw = serde_json::to_vec_pretty(&normalized)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    write_private_file_atomic_with_rename(path, &raw, ".settings-", 0o750, rename_fn)
}

/// Preserves fields owned by the native client (`mergeGoOwned`):
/// `notification_snooze_until`, `recents`, `last_seen_version`, `active_identity`.
pub fn merge_go_owned(cur: &Settings, mut incoming: Settings) -> Settings {
    incoming.notification_snooze_until = cur.notification_snooze_until;
    incoming.recents = cur.recents.clone();
    incoming.last_seen_version = cur.last_seen_version.clone();
    incoming.active_identity = cur.active_identity.clone();
    incoming
}

/// Applies only fields changed since `incoming.settings_base`, rejecting
/// concurrent field conflicts atomically (`mergeSettingsEdit`).
pub fn merge_settings_edit(current: &Settings, mut incoming: Settings) -> Result<Settings, String> {
    if incoming.settings_base.is_empty() {
        return Ok(merge_go_owned(current, incoming));
    }
    let base: Settings = serde_json::from_str(&incoming.settings_base)
        .map_err(|_| "invalid settings edit baseline; reopen Settings and retry".to_string())?;
    incoming.settings_base.clear();
    let mut base = base;
    base.settings_base.clear();

    let incoming = merge_go_owned(current, incoming);
    let base = merge_go_owned(current, base);

    let base_map = settings_to_json_map(&base);
    let inc_map = settings_to_json_map(&incoming);
    let cur_map = settings_to_json_map(current);

    let mut all_keys: Vec<String> = base_map
        .keys()
        .chain(inc_map.keys())
        .chain(cur_map.keys())
        .cloned()
        .collect();
    all_keys.sort();
    all_keys.dedup();

    let mut merged_map = cur_map.clone();
    for key in all_keys {
        if key == "settings_base" {
            continue;
        }
        let old_v = base_map.get(&key);
        let new_v = inc_map.get(&key);
        let cur_v = cur_map.get(&key);
        if old_v == new_v {
            continue;
        }
        if cur_v != old_v && cur_v != new_v {
            return Err(format!(
                "settings changed elsewhere ({key}); reopen Settings and retry"
            ));
        }
        match new_v {
            Some(val) => {
                merged_map.insert(key, val.clone());
            }
            None => {
                merged_map.remove(&key);
            }
        }
    }
    serde_json::from_value(Value::Object(merged_map))
        .map_err(|e| format!("merge settings failed: {e}"))
}

fn settings_to_json_map(s: &Settings) -> Map<String, Value> {
    match serde_json::to_value(s).expect("settings serializable") {
        Value::Object(map) => map,
        _ => Map::new(),
    }
}

/// Parses a strict 24-hour `HH:MM` clock string (`00:00`..=`23:59`) into minutes since midnight.
pub fn parse_hhmm_minutes(raw: &str) -> Option<u16> {
    let trimmed = raw.trim();
    let (h, m) = trimmed.split_once(':')?;
    if h.len() != 2
        || m.len() != 2
        || !h.bytes().all(|b| b.is_ascii_digit())
        || !m.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let hour: u16 = h.parse().ok()?;
    let minute: u16 = m.parse().ok()?;
    if hour > 23 || minute > 59 {
        return None;
    }
    Some(hour * 60 + minute)
}

/// Returns `true` when `current_minute_of_day` (`0..1440`) falls inside the
/// configured `[dnd_from, dnd_to)` quiet-hours window (supporting overnight wraparound).
pub fn is_in_dnd_quiet_hours(dnd_from: &str, dnd_to: &str, current_minute_of_day: u16) -> bool {
    let (Some(start), Some(end)) = (parse_hhmm_minutes(dnd_from), parse_hhmm_minutes(dnd_to))
    else {
        return false;
    };
    if start == end {
        return false;
    }
    let now = current_minute_of_day % 1440;
    if start < end {
        now >= start && now < end
    } else {
        now >= start || now < end
    }
}

/// Validates structural settings fields (`SaveSettings` checks in `settings.go`).
pub fn validate_settings(s: &Settings) -> Result<(), String> {
    if let Err(err) = validate_hotkey_spec(&s.hotkey_ptt) {
        return Err(format!("ptt hotkey: {err}"));
    }
    if let Err(err) = validate_hotkey_spec(&s.hotkey_mute) {
        return Err(format!("mute hotkey: {err}"));
    }
    if let Err(err) = validate_hotkey_spec(&s.whisper_reply_hotkey) {
        return Err(format!("whisper reply hotkey: {err}"));
    }
    if s.chat_max_lines < 1 {
        return Err("chat max lines must be >= 1".to_string());
    }
    if !s.vad_threshold.is_finite() {
        return Err("invalid VAD threshold".to_string());
    }
    if !(0..=200).contains(&s.volume) {
        return Err("volume must be 0..200".to_string());
    }
    if !matches!(s.camera_fps, 0 | 15 | 30 | 60) {
        return Err("camera frame rate must be 15, 30 or 60".to_string());
    }
    if !matches!(
        s.camera_background.as_str(),
        "" | "none" | "blur" | "replace"
    ) {
        return Err("invalid camera background mode".to_string());
    }
    if !matches!(
        s.camera_background_scene.as_str(),
        "" | "slate" | "warm" | "studio" | "custom"
    ) {
        return Err("invalid camera background scene".to_string());
    }
    if !matches!(
        s.gaming_overlay_position.as_str(),
        "" | "center-left" | "top-left" | "top-right" | "bottom-left" | "bottom-right" | "custom"
    ) {
        return Err("invalid gaming overlay position".to_string());
    }
    if !matches!(
        s.gaming_overlay_style.as_str(),
        "" | "bars" | "mist-aurora" | "default"
    ) {
        return Err("invalid gaming overlay design".to_string());
    }
    if !matches!(
        s.gaming_overlay_game_ui.as_str(),
        "" | "none" | "mmo" | "shooter" | "moba"
    ) {
        return Err("invalid gaming overlay game UI preset".to_string());
    }
    if s.gaming_overlay_monitor.len() > 128 {
        return Err("invalid gaming overlay monitor".to_string());
    }
    if !s.gaming_overlay_self_color.is_empty() && !valid_overlay_color(&s.gaming_overlay_self_color)
    {
        return Err("invalid gaming overlay color".to_string());
    }
    validate_camera_background(&s.camera_background_image)?;
    if !matches!(
        s.chat_notification_level.as_str(),
        "direct" | "channel_mentions" | "role_mentions" | "all"
    ) {
        return Err("invalid chat notification level".to_string());
    }
    if !matches!(s.speech_language.as_str(), "" | "interface" | "en" | "de") {
        return Err("invalid announcement language".to_string());
    }
    let has_dnd_from = !s.dnd_from.trim().is_empty();
    let has_dnd_to = !s.dnd_to.trim().is_empty();
    if has_dnd_from != has_dnd_to {
        return Err("quiet hours require both start and end time (HH:MM)".to_string());
    }
    if has_dnd_from && parse_hhmm_minutes(&s.dnd_from).is_none() {
        return Err("invalid quiet hours start time (expected HH:MM)".to_string());
    }
    if has_dnd_to && parse_hhmm_minutes(&s.dnd_to).is_none() {
        return Err("invalid quiet hours end time (expected HH:MM)".to_string());
    }
    Ok(())
}

/// Transactional in-memory + on-disk settings store mirroring `App`'s
/// `updateSettings` / `GetSettings` / `SaveSettings` / `SetNotificationSnooze`
/// / `RecordRecent`.
pub struct SettingsStore {
    path: PathBuf,
    tx_mu: Mutex<()>,
    state: Mutex<SettingsState>,
}

struct SettingsState {
    settings: Settings,
    generation: u64,
}

impl SettingsStore {
    /// Loads settings from `path` (or initializes defaults if missing).
    pub fn open(path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        let settings = if path.as_os_str().is_empty() {
            default_settings()
        } else {
            load_settings_at(&path)
        };
        Self {
            path,
            tx_mu: Mutex::new(()),
            state: Mutex::new(SettingsState {
                settings,
                generation: 0,
            }),
        }
    }

    /// Returns the path backing this store.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Returns a snapshot populated with `settings_base` for 3-way frontend editing.
    pub fn get_settings(&self) -> Settings {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let mut snapshot = guard.settings.clone();
        snapshot.settings_base.clear();
        let raw = serde_json::to_string(&snapshot).expect("settings must be JSON serializable");
        snapshot.settings_base = raw;
        snapshot
    }

    /// Returns the current committed settings generation counter.
    pub fn generation(&self) -> u64 {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .generation
    }

    /// Returns the formatted auto-away message from committed settings.
    pub fn auto_away_message(&self) -> String {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        format_auto_away_message(&guard.settings.auto_away_message)
    }

    /// Runs a committed-base atomic settings transaction (`updateSettingsChecked`).
    pub fn update_checked<F>(&self, mutate: F) -> Result<u64, String>
    where
        F: FnOnce(Settings) -> Result<Settings, String>,
    {
        let _tx = self.tx_mu.lock().unwrap_or_else(|e| e.into_inner());
        let committed = {
            let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            guard.settings.clone()
        };
        let mut candidate = mutate(committed)?;
        candidate.settings_base.clear();
        candidate = normalize_settings(candidate);
        save_settings_at(&self.path, &candidate).map_err(|e| e.to_string())?;
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.settings = candidate;
        guard.generation += 1;
        Ok(guard.generation)
    }

    /// Validates, merges against `settings_base`, and atomically commits `s`.
    pub fn save_settings(&self, incoming: Settings) -> Result<u64, String> {
        validate_settings(&incoming)?;
        self.update_checked(|current| merge_settings_edit(&current, incoming))
    }

    /// Updates notification snooze (`0`, `30`, or `60` minutes).
    pub fn set_notification_snooze(&self, minutes: i32) -> Result<i64, String> {
        if !matches!(minutes, 0 | 30 | 60) {
            return Err("notification snooze must be 0, 30 or 60 minutes".to_string());
        }
        let until = if minutes > 0 {
            let now_ms = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as i64;
            now_ms + i64::from(minutes) * 60_000
        } else {
            0
        };
        self.update_checked(|mut cur| {
            cur.notification_snooze_until = until;
            Ok(cur)
        })?;
        Ok(until)
    }

    /// Prepends `(addr, nickname, display_name)` to recent connections, deduped
    /// and capped at 10 entries (`recordRecentConnection`).
    pub fn record_recent_connection(
        &self,
        addr: &str,
        nickname: &str,
        display_name: &str,
    ) -> Result<(), String> {
        if addr.is_empty() {
            return Ok(());
        }
        let now_sec = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;
        let rec = RecentServer {
            addr: addr.to_string(),
            nickname: nickname.to_string(),
            display_name: display_name.to_string(),
            last_used: now_sec,
        };
        self.update_checked(|mut cur| {
            let mut out = Vec::with_capacity(cur.recents.len().min(10) + 1);
            out.push(rec);
            for r in cur.recents {
                if r.addr == addr && r.nickname == nickname {
                    continue;
                }
                out.push(r);
                if out.len() == 10 {
                    break;
                }
            }
            cur.recents = out;
            Ok(cur)
        })?;
        Ok(())
    }
}
