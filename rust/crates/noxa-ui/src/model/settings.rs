//! Settings tabs, linked devices and the editable settings draft.

use noxa_client::Settings;
use noxa_client::e2ee::DeviceWarning;
use serde::{Deserialize, Serialize};
use zeroize::Zeroize as _;

use crate::audio_catalog::SpeechLocale;

/// Settings dialog categories covering every noXa preference group.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SettingsTab {
    #[default]
    AccountIdentity,
    DevicesE2eeTrust,
    AudioVoice,
    VideoCapture,
    HotkeysPtt,
    AppearanceThemes,
    NotificationsSounds,
    GamingOverlay,
    NetworkDiagnostics,
    Updates,
}

impl SettingsTab {
    pub const ALL: &'static [SettingsTab] = &[
        Self::AccountIdentity,
        Self::DevicesE2eeTrust,
        Self::AudioVoice,
        Self::VideoCapture,
        Self::HotkeysPtt,
        Self::AppearanceThemes,
        Self::NotificationsSounds,
        Self::GamingOverlay,
        Self::NetworkDiagnostics,
        Self::Updates,
    ];

    pub const fn label(self) -> &'static str {
        match self {
            Self::AccountIdentity => "Account & Identity",
            Self::DevicesE2eeTrust => "Devices & E2EE Trust",
            Self::AudioVoice => "Audio & Voice",
            Self::VideoCapture => "Video & Capture",
            Self::HotkeysPtt => "Hotkeys & PTT",
            Self::AppearanceThemes => "Appearance & Themes",
            Self::NotificationsSounds => "Notifications & Sounds",
            Self::GamingOverlay => "Gaming Overlay",
            Self::NetworkDiagnostics => "Network & Diagnostics",
            Self::Updates => "Updates",
        }
    }

    pub const fn description(self) -> &'static str {
        match self {
            Self::AccountIdentity => {
                "Local cryptographic identity, display name, and key protection."
            }
            Self::DevicesE2eeTrust => {
                "Linked devices, verified contacts, and end-to-end encryption defaults."
            }
            Self::AudioVoice => {
                "Capture and playback devices, push-to-talk, VAD, and voice processing."
            }
            Self::VideoCapture => {
                "Camera selection, frame rate, background effects, and low-bandwidth mode."
            }
            Self::HotkeysPtt => {
                "Global push-to-talk, mute, deafen, compact, and whisper reply bindings."
            }
            Self::AppearanceThemes => {
                "Color theme, custom accent, typography, reduced motion, and chat layout."
            }
            Self::NotificationsSounds => {
                "Sound cues, spoken notifications (EN/DE), and do-not-disturb schedules."
            }
            Self::GamingOverlay => {
                "In-game HUD anchor position, opacity, scale, and safe-zone avoidance."
            }
            Self::NetworkDiagnostics => {
                "Transport recovery, QUIC preference, and connection benchmark tools."
            }
            Self::Updates => {
                "Signed update checks, automatic installation, and release channel status."
            }
        }
    }
}

/// Linked device summary shown in Settings -> Devices & E2EE Trust.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinkedDeviceEntry {
    pub device_id: String,
    pub label: String,
    pub fingerprint: String,
    pub is_current: bool,
    pub verified: bool,
    /// The server does not list this device as this account confirmed it.
    /// `fingerprint` is the number of the confirmed key.
    pub warning: Option<DeviceWarning>,
    pub last_seen: String,
}

/// Local identity entry shown in Settings -> Account & Identity (`INTERFACE-GAPS.md` #58).
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalIdentityItem {
    pub id: String,
    pub name: String,
    pub unique_id: String,
    pub active: bool,
    pub created_at: String,
    pub exported_at: String,
    pub security_level: i32,
    pub protection: String,
    pub error: String,
}

/// Discovered encrypted `.noxaid` backup file in the client config directory.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IdentityBackupFile {
    pub path: String,
    pub filename: String,
    pub modified: String,
}

/// The keyboard while a shortcut is recorded.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct NativeHotkeyCapture {
    /// The shortcut that was pressed; the settings page takes it.
    pub pressed: Option<String>,
    /// True while any key is down.
    pub held: bool,
}

/// Editable settings draft bound to the Settings modal.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct SettingsDraft {
    pub settings: Settings,
    #[serde(skip)]
    pub committed_snapshot: Option<Settings>,
    pub active_tab: SettingsTab,
    pub search_query: String,
    /// Highlighted setting jumped to from per-setting search (`(tab, exact row title)`).
    #[serde(skip)]
    pub highlighted_setting: Option<(SettingsTab, String)>,
    /// Remaining frames to scroll the highlighted setting row into view (2-frame layout settle).
    #[serde(skip)]
    pub highlight_scroll_frames: u8,
    pub dirty: bool,
    pub save_status: Option<String>,
    /// True when `save_status` holds an error (validation, conflict, or disk write failure).
    #[serde(skip)]
    pub save_status_is_error: bool,
    /// True when the last save failed due to a concurrent settings conflict so the UI
    /// can offer a one-click baseline refresh without discarding user edits.
    #[serde(skip)]
    pub save_conflict: bool,
    /// Live OS hotkey registration errors keyed by action (`"ptt"`, `"mute_toggle"`, `"deafen_toggle"`).
    #[serde(skip)]
    pub hotkey_errors: std::collections::BTreeMap<String, String>,
    /// Active hotkey field currently recording key presses (e.g. `"hk-ptt"`).
    #[serde(skip)]
    pub recording_hotkey_id: Option<String>,
    /// Inline recorder feedback for a specific hotkey slot (`(slot_id, message)`),
    /// e.g. when egui intercepts a clipboard shortcut instead of emitting `Event::Key`.
    #[serde(skip)]
    pub hotkey_capture_notice: Option<(String, String)>,
    /// True after a key-down ends recording until all keys are released, keeping
    /// global PTT suspended so releasing the captured chord cannot transmit audio.
    #[serde(skip)]
    pub awaiting_hotkey_release: bool,
    /// The open dialog for the download folder; its answer is only for this edit.
    #[serde(skip)]
    pub folder_request: Option<u64>,
    /// What the bridge reads from the keyboard while a shortcut is recorded;
    /// `None` where only egui's key events are known.
    #[serde(skip)]
    pub native_hotkey_capture: Option<NativeHotkeyCapture>,
    /// True while the bridge has temporarily suspended global OS hotkeys during recording.
    #[serde(skip)]
    pub hotkeys_suspended: bool,
    /// Whether noXa is currently registered to launch at Windows sign-in.
    #[serde(skip)]
    pub start_with_windows: bool,
    /// Whether the current host platform supports Start with Windows registration.
    #[serde(skip)]
    pub start_with_windows_supported: bool,
    /// Inline error from the most recent Start with Windows toggle attempt.
    #[serde(skip)]
    pub start_with_windows_error: Option<String>,
    /// Whether the native gaming overlay backend is available on this platform.
    #[serde(skip)]
    pub overlay_available: bool,
    /// Discovered display monitors for the gaming overlay (`(monitor_id, display_label)`).
    #[serde(skip)]
    pub overlay_monitors: Vec<(String, String)>,
    /// Short status notice shown under the overlay preview after auto-avoiding a game HUD zone.
    #[serde(skip)]
    pub overlay_placement_notice: Option<String>,
    pub identity_uid: String,
    pub identities: Vec<LocalIdentityItem>,
    /// Discovered `.noxaid` encrypted backup files in the config directory (newest first).
    #[serde(skip)]
    pub backup_files: Vec<IdentityBackupFile>,
    /// Full path of the most recently completed encrypted identity backup export.
    #[serde(skip)]
    pub last_exported_backup_path: Option<String>,
    #[serde(skip)]
    pub new_identity_name: String,
    #[serde(skip)]
    pub rename_identity_id: Option<String>,
    #[serde(skip)]
    pub rename_identity_draft: String,
    #[serde(skip)]
    pub confirm_delete_identity_id: Option<String>,
    /// Passphrase entered in the Account & Identity tab for encrypted identity export.
    #[serde(skip)]
    pub export_passphrase: String,
    /// Optional destination path override for encrypted identity export.
    #[serde(skip)]
    pub export_path: String,
    /// Source file path entered for encrypted identity backup restore.
    #[serde(skip)]
    pub restore_path: String,
    /// Passphrase entered for encrypted identity backup restore.
    #[serde(skip)]
    pub restore_passphrase: String,
    /// Whether a live control-plane connection benchmark is currently running.
    #[serde(skip)]
    pub benchmark_running: bool,
    /// Latest connection benchmark result summary rendered inline on Network & Diagnostics.
    #[serde(skip)]
    pub benchmark_summary: Option<String>,
    pub camera_devices: Vec<String>,
    pub linked_devices: Vec<LinkedDeviceEntry>,
    /// The device whose name is being edited, and the text so far.
    #[serde(skip)]
    pub device_rename: Option<(String, String)>,
    /// The number of this device, from its own key only.
    #[serde(skip)]
    pub own_device_number: String,
    /// Set to this device's real number when the server lists it with another
    /// key. No device can be confirmed then.
    #[serde(skip)]
    pub own_key_warning: Option<String>,
    /// The record of confirmed devices cannot be read.
    #[serde(skip)]
    pub hidden_devices_unknown: bool,
    pub speech_locale: SpeechLocale,
}

impl std::fmt::Debug for SettingsDraft {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SettingsDraft")
            .field("settings", &self.settings)
            .field("committed_snapshot", &self.committed_snapshot)
            .field("active_tab", &self.active_tab)
            .field("search_query", &self.search_query)
            .field("highlighted_setting", &self.highlighted_setting)
            .field("dirty", &self.dirty)
            .field("save_status", &self.save_status)
            .field("save_status_is_error", &self.save_status_is_error)
            .field("save_conflict", &self.save_conflict)
            .field("hotkey_errors", &self.hotkey_errors)
            .field("recording_hotkey_id", &self.recording_hotkey_id)
            .field("hotkey_capture_notice", &self.hotkey_capture_notice)
            .field("awaiting_hotkey_release", &self.awaiting_hotkey_release)
            .field("folder_request", &self.folder_request)
            .field("native_hotkey_capture", &self.native_hotkey_capture)
            .field("hotkeys_suspended", &self.hotkeys_suspended)
            .field("start_with_windows", &self.start_with_windows)
            .field(
                "start_with_windows_supported",
                &self.start_with_windows_supported,
            )
            .field("start_with_windows_error", &self.start_with_windows_error)
            .field("overlay_available", &self.overlay_available)
            .field("overlay_monitors", &self.overlay_monitors)
            .field("overlay_placement_notice", &self.overlay_placement_notice)
            .field("identity_uid", &self.identity_uid)
            .field("identities", &self.identities)
            .field("backup_files", &self.backup_files)
            .field("last_exported_backup_path", &self.last_exported_backup_path)
            .field("new_identity_name", &self.new_identity_name)
            .field("rename_identity_id", &self.rename_identity_id)
            .field(
                "confirm_delete_identity_id",
                &self.confirm_delete_identity_id,
            )
            .field(
                "export_passphrase",
                if self.export_passphrase.is_empty() {
                    &""
                } else {
                    &"[REDACTED]"
                },
            )
            .field("export_path", &self.export_path)
            .field("restore_path", &self.restore_path)
            .field(
                "restore_passphrase",
                if self.restore_passphrase.is_empty() {
                    &""
                } else {
                    &"[REDACTED]"
                },
            )
            .field("benchmark_running", &self.benchmark_running)
            .field("benchmark_summary", &self.benchmark_summary)
            .field("camera_devices", &self.camera_devices)
            .field("linked_devices", &self.linked_devices)
            .field("device_rename", &self.device_rename)
            .field("own_device_number", &self.own_device_number)
            .field("own_key_warning", &self.own_key_warning)
            .field("hidden_devices_unknown", &self.hidden_devices_unknown)
            .field("speech_locale", &self.speech_locale)
            .finish()
    }
}

impl Default for SettingsDraft {
    fn default() -> Self {
        Self::from_settings(Settings::default())
    }
}

impl SettingsDraft {
    /// Forgets the devices of a server and the warning about them.
    pub fn clear_linked_devices(&mut self) {
        self.linked_devices.clear();
        self.device_rename = None;
        self.own_device_number.clear();
        self.own_key_warning = None;
        self.hidden_devices_unknown = false;
    }

    pub fn from_settings(settings: Settings) -> Self {
        let speech_locale = SpeechLocale::from_code(&settings.speech_language);
        Self {
            settings,
            committed_snapshot: None,
            active_tab: SettingsTab::AccountIdentity,
            search_query: String::new(),
            highlighted_setting: None,
            highlight_scroll_frames: 0,
            dirty: false,
            save_status: None,
            save_status_is_error: false,
            save_conflict: false,
            hotkey_errors: std::collections::BTreeMap::new(),
            recording_hotkey_id: None,
            hotkey_capture_notice: None,
            awaiting_hotkey_release: false,
            folder_request: None,
            native_hotkey_capture: None,
            hotkeys_suspended: false,
            start_with_windows: false,
            start_with_windows_supported: cfg!(target_os = "windows"),
            start_with_windows_error: None,
            overlay_available: false,
            overlay_monitors: Vec::new(),
            overlay_placement_notice: None,
            identity_uid: String::new(),
            identities: Vec::new(),
            backup_files: Vec::new(),
            last_exported_backup_path: None,
            new_identity_name: String::new(),
            rename_identity_id: None,
            rename_identity_draft: String::new(),
            confirm_delete_identity_id: None,
            export_passphrase: String::new(),
            export_path: String::new(),
            restore_path: String::new(),
            restore_passphrase: String::new(),
            benchmark_running: false,
            benchmark_summary: None,
            camera_devices: vec!["System Default".to_owned()],
            linked_devices: Vec::new(),
            device_rename: None,
            own_device_number: String::new(),
            own_key_warning: None,
            hidden_devices_unknown: false,
            speech_locale,
        }
    }

    /// Snapshot the committed settings before opening the Settings modal so
    /// Cancel / Close / Escape can revert uncommitted edits cleanly.
    pub fn begin_edit(&mut self) {
        if self.committed_snapshot.is_none() {
            self.committed_snapshot = Some(self.settings.clone());
        }
    }

    /// Revert any uncommitted edits back to the pre-edit snapshot.
    pub fn cancel_edit(&mut self) {
        if let Some(snapshot) = self.committed_snapshot.take() {
            self.settings = snapshot;
            self.speech_locale = SpeechLocale::from_code(&self.settings.speech_language);
        }
        self.export_passphrase.zeroize();
        self.restore_passphrase.zeroize();
        self.rename_identity_id = None;
        self.rename_identity_draft.clear();
        self.confirm_delete_identity_id = None;
        self.highlighted_setting = None;
        self.highlight_scroll_frames = 0;
        self.recording_hotkey_id = None;
        self.folder_request = None;
        self.hotkey_capture_notice = None;
        if !self.hotkeys_suspended {
            self.awaiting_hotkey_release = false;
        }
        self.overlay_placement_notice = None;
        self.save_status_is_error = false;
        self.save_conflict = false;
        self.dirty = false;
    }

    /// Mark the current draft settings as committed.
    pub fn commit_edit(&mut self) {
        self.committed_snapshot = None;
        self.export_passphrase.zeroize();
        self.restore_passphrase.zeroize();
        self.highlighted_setting = None;
        self.highlight_scroll_frames = 0;
        self.recording_hotkey_id = None;
        self.folder_request = None;
        self.hotkey_capture_notice = None;
        self.awaiting_hotkey_release = false;
        self.overlay_placement_notice = None;
        self.save_status_is_error = false;
        self.save_conflict = false;
        self.dirty = false;
    }
}

impl Drop for SettingsDraft {
    fn drop(&mut self) {
        self.export_passphrase.zeroize();
        self.restore_passphrase.zeroize();
    }
}
