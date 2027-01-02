//! What the voice controls can show beyond `ActiveCallState`, and what they
//! can ask for.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

/// The state of the microphone while a voice session or call is running.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum MicrophoneState {
    /// No session, so the microphone is closed.
    #[default]
    Off,
    Starting,
    Ready {
        device: String,
    },
    Missing,
    /// Windows does not let noXa use the microphone.
    Denied,
    Disconnected {
        device: String,
    },
    Failed(String),
}

impl MicrophoneState {
    /// What went wrong, for people. `None` when nothing did.
    pub fn problem(&self) -> Option<String> {
        match self {
            Self::Off | Self::Starting | Self::Ready { .. } => None,
            Self::Missing => Some("No microphone was found. You can still listen.".to_owned()),
            Self::Denied => Some(
                "Windows blocks the microphone. Allow desktop apps to use it in Settings → Privacy & security → Microphone, then retry."
                    .to_owned(),
            ),
            Self::Disconnected { device } => Some(format!(
                "Microphone disconnected: {device}. You can still listen."
            )),
            Self::Failed(why) => Some(format!("The microphone cannot be used: {why}")),
        }
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioDeviceItem {
    pub id: String,
    pub name: String,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MicCheckPhase {
    #[default]
    Idle,
    Testing,
    Recording,
    CalibratingSilence,
    CalibratingSpeech,
    Playing,
}

/// The microphone check of the settings page.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
pub struct MicCheckState {
    pub phase: MicCheckPhase,
    pub device: String,
    /// The meter's fill, 0.0 to 1.0.
    pub level: f32,
    pub level_db: f32,
    /// "Clipping", "Silent", "Quiet" or "Good".
    pub quality: String,
    pub seconds_left: u32,
    pub loopback: bool,
    pub has_recording: bool,
    /// The threshold a calibration suggests for `vad_threshold`, if usable.
    pub suggested_threshold: Option<f64>,
    pub error: Option<String>,
}

/// The network path of the running session or call.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
pub struct VoiceNetwork {
    /// `None` until it was measured.
    pub rtt_ms: Option<f32>,
    pub jitter_ms: f32,
    pub loss_in_pct: f32,
    pub loss_out_pct: f32,
    /// Our microphone only; `None` until it was measured.
    #[serde(default)]
    pub mic_loss_out_pct: Option<f32>,
    /// `None` until they were measured.
    pub kbps_in: Option<u32>,
    pub kbps_out: Option<u32>,
    /// "host", "srflx", "prflx" or "relay"; empty without a path.
    pub path: String,
    pub relayed: bool,
}

/// Per-publisher received audio statistics from the live media transport.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
pub struct PeerAudioStats {
    pub client_id: String,
    pub packets_received: u64,
    pub packets_lost: u64,
    pub jitter_ms: f64,
    pub bitrate_bps: u64,
}

#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
pub struct VoiceUiState {
    /// One line about the session as it is right now; empty without one.
    pub status: String,
    /// Why there is no voice, when only the user can change that.
    pub error: Option<String>,
    pub microphone: MicrophoneState,
    pub transmitting: bool,
    /// Muted or deafened by a moderator of the server.
    pub server_muted: bool,
    pub server_deafened: bool,
    pub priority_speaker: bool,
    /// Real sound levels of the others (0.0 to 1.0), by unique ID.
    pub user_levels: HashMap<String, f32>,
    /// Unique IDs of those whose encryption keys did not arrive.
    pub key_failures: Vec<String>,
    pub network: VoiceNetwork,
    #[serde(default)]
    pub peer_stats: Vec<PeerAudioStats>,
    pub input_devices: Vec<AudioDeviceItem>,
    pub output_devices: Vec<AudioDeviceItem>,
    #[serde(default)]
    pub cameras: Vec<AudioDeviceItem>,
    pub mic_check: MicCheckState,
}

impl VoiceUiState {
    /// Loss in percent and highest jitter in ms of the received microphones
    /// only; the transport totals include video and screen sharing.
    pub fn incoming_mic_quality(&self) -> (Option<f64>, Option<f64>) {
        if self.peer_stats.is_empty() {
            return (None, None);
        }
        let (got, lost) = self.peer_stats.iter().fold((0u64, 0u64), |(g, l), p| {
            (
                g.saturating_add(p.packets_received),
                l.saturating_add(p.packets_lost),
            )
        });
        let total = got.saturating_add(lost);
        let loss = (total > 0).then(|| lost as f64 * 100.0 / total as f64);
        let jitter = self
            .peer_stats
            .iter()
            .map(|p| p.jitter_ms)
            .filter(|j| j.is_finite() && *j >= 0.0)
            .reduce(f64::max);
        (loss, jitter)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum VoiceAction {
    /// Tries the microphone and a failed session again.
    Retry,
    /// Percent from 0 to 200, kept in the settings.
    SetUserVolume {
        unique_id: String,
        percent: i32,
    },
    /// Only for this user, kept in the settings.
    SetUserMuted {
        unique_id: String,
        muted: bool,
    },
    /// The same for the sound of a screen share of this person.
    SetShareVolume {
        unique_id: String,
        percent: i32,
    },
    SetShareMuted {
        unique_id: String,
        muted: bool,
    },
    SetPrioritySpeaker(bool),
    SetWhisper(bool),
    RefreshDevices,
    StartMicTest {
        loopback: bool,
    },
    SetMicLoopback(bool),
    RecordMicSample,
    PlayMicSample,
    CalibrateMic,
    StopMicCheck,
}
