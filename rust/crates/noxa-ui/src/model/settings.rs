//! Settings tabs, linked devices and the editable settings draft.

use noxa_client::Settings;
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
    pub last_seen: String,
}

/// Editable settings draft bound to the Settings modal.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct SettingsDraft {
    pub settings: Settings,
    #[serde(skip)]
    pub committed_snapshot: Option<Settings>,
    pub active_tab: SettingsTab,
    pub search_query: String,
    pub dirty: bool,
    pub save_status: Option<String>,
    pub identity_uid: String,
    /// Passphrase entered in the Account & Identity tab for encrypted identity export.
    #[serde(skip)]
    pub export_passphrase: String,
    /// Optional destination path override for encrypted identity export.
    #[serde(skip)]
    pub export_path: String,
    pub capture_devices: Vec<String>,
    pub playback_devices: Vec<String>,
    pub camera_devices: Vec<String>,
    pub linked_devices: Vec<LinkedDeviceEntry>,
    pub speech_locale: SpeechLocale,
}

impl std::fmt::Debug for SettingsDraft {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SettingsDraft")
            .field("settings", &self.settings)
            .field("committed_snapshot", &self.committed_snapshot)
            .field("active_tab", &self.active_tab)
            .field("search_query", &self.search_query)
            .field("dirty", &self.dirty)
            .field("save_status", &self.save_status)
            .field("identity_uid", &self.identity_uid)
            .field(
                "export_passphrase",
                if self.export_passphrase.is_empty() {
                    &""
                } else {
                    &"[REDACTED]"
                },
            )
            .field("export_path", &self.export_path)
            .field("capture_devices", &self.capture_devices)
            .field("playback_devices", &self.playback_devices)
            .field("camera_devices", &self.camera_devices)
            .field("linked_devices", &self.linked_devices)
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
    pub fn from_settings(settings: Settings) -> Self {
        let speech_locale = SpeechLocale::from_code(&settings.speech_language);
        Self {
            settings,
            committed_snapshot: None,
            active_tab: SettingsTab::AccountIdentity,
            search_query: String::new(),
            dirty: false,
            save_status: None,
            identity_uid: String::new(),
            export_passphrase: String::new(),
            export_path: String::new(),
            capture_devices: vec!["System Default".to_owned()],
            playback_devices: vec!["System Default".to_owned()],
            camera_devices: vec!["System Default".to_owned()],
            linked_devices: Vec::new(),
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
        self.dirty = false;
    }

    /// Mark the current draft settings as committed.
    pub fn commit_edit(&mut self) {
        self.committed_snapshot = None;
        self.export_passphrase.zeroize();
        self.dirty = false;
    }
}

impl Drop for SettingsDraft {
    fn drop(&mut self) {
        self.export_passphrase.zeroize();
    }
}
