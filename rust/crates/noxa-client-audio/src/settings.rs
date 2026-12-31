//! Plain settings for the engine, built from the client's saved settings.

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use noxa_client::Settings;

use crate::{ActivationMode, COMMUNICATIONS_DEVICE, DEFAULT_DEVICE};

/// Stereo at or above this bitrate is a music channel, as on the server.
const MUSIC_MIN_BITRATE: i64 = 96_000;
/// The server's bitrate for channels without their own.
const DEFAULT_BITRATE: i64 = 32_000;

/// Returns the device ID to use for a saved one, and whether it had to be
/// replaced: the browser client saved its own hashed IDs, which name no Windows
/// device, so those become the default device. Windows endpoint IDs look like
/// `{0.0.1.00000000}.{guid}`; one that is unplugged stays what it is.
pub fn current_device_id(saved: &str) -> (&str, bool) {
    let endpoint = saved.starts_with('{') && saved.contains("}.{") && saved.ends_with('}');
    if endpoint || saved == COMMUNICATIONS_DEVICE {
        (saved, false)
    } else {
        // One spelling, so that saving the other is not a new choice.
        ("", !["", DEFAULT_DEVICE].contains(&saved))
    }
}

/// The joined channel's Opus settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChannelAudio {
    pub bitrate: i32,
    pub fec: bool,
    pub dtx: bool,
    /// Capture in stereo without any speech processing. Set it directly when
    /// the server publishes an explicit audio profile.
    pub music: bool,
}

impl ChannelAudio {
    pub fn new(bitrate: i64, fec: bool, dtx: bool, stereo: bool) -> Self {
        let wanted = if bitrate > 0 {
            bitrate
        } else {
            DEFAULT_BITRATE
        };
        Self {
            bitrate: wanted.clamp(6_000, 510_000) as i32,
            fec,
            dtx,
            music: stereo && bitrate >= MUSIC_MIN_BITRATE,
        }
    }
}

impl Default for ChannelAudio {
    fn default() -> Self {
        Self::new(0, true, false, false)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct CaptureSettings {
    /// Endpoint ID, or empty / "default" / "communications".
    pub device_id: String,
    /// The saved ID was from the old browser client, so the default device is
    /// used. Tell the user once and save the new choice.
    pub device_replaced: bool,
    pub mode: ActivationMode,
    /// The 0..100 setting.
    pub vad_threshold: f64,
    pub ptt_release_delay: Duration,
    /// Linear gain before processing, 1.0 is unchanged.
    pub input_gain: f32,
    pub echo_cancellation: bool,
    pub noise_suppression: bool,
    /// Automatic gain; the browser always had it on for speech.
    pub auto_gain: bool,
    pub channel: ChannelAudio,
}

impl Default for CaptureSettings {
    fn default() -> Self {
        Self {
            device_id: String::new(),
            device_replaced: false,
            mode: ActivationMode::PushToTalk,
            vad_threshold: 50.0,
            ptt_release_delay: Duration::ZERO,
            input_gain: 1.0,
            echo_cancellation: true,
            noise_suppression: true,
            auto_gain: true,
            channel: ChannelAudio::default(),
        }
    }
}

impl CaptureSettings {
    pub fn from_settings(settings: &Settings, channel: ChannelAudio) -> Self {
        let (device_id, device_replaced) = current_device_id(&settings.capture_device_id);
        let delay = u64::try_from(settings.ptt_release_delay_ms).unwrap_or(0);
        Self {
            device_id: device_id.to_owned(),
            device_replaced,
            mode: ActivationMode::parse(&settings.activation_mode),
            vad_threshold: settings.vad_threshold,
            ptt_release_delay: Duration::from_millis(delay),
            echo_cancellation: settings.echo_cancellation,
            noise_suppression: settings.noise_suppression,
            channel,
            ..Self::default()
        }
    }

    pub(crate) fn channels(&self) -> usize {
        if self.channel.music { 2 } else { 1 }
    }
}

/// Volumes are percentages from 0 to 200, keyed by unique user ID.
#[derive(Debug, Clone, PartialEq)]
pub struct PlaybackSettings {
    /// Endpoint ID, or empty / "default" / "communications".
    pub device_id: String,
    /// The saved ID was from the old browser client, so the default device is
    /// used. Tell the user once and save the new choice.
    pub device_replaced: bool,
    /// Output volume, 0.0 to 2.0.
    pub volume: f32,
    pub limiter: bool,
    pub normalize: bool,
    pub positional: bool,
    pub user_volumes: HashMap<String, f32>,
    pub muted_users: HashSet<String>,
    pub share_volumes: HashMap<String, f32>,
    pub muted_shares: HashSet<String>,
    pub blocked_users: HashSet<String>,
}

impl Default for PlaybackSettings {
    fn default() -> Self {
        Self {
            device_id: String::new(),
            device_replaced: false,
            volume: 1.0,
            limiter: true,
            normalize: false,
            positional: false,
            user_volumes: HashMap::new(),
            muted_users: HashSet::new(),
            share_volumes: HashMap::new(),
            muted_shares: HashSet::new(),
            blocked_users: HashSet::new(),
        }
    }
}

impl PlaybackSettings {
    pub fn from_settings(settings: &Settings) -> Self {
        let volumes = |map: &std::collections::BTreeMap<String, i32>| {
            map.iter().map(|(id, v)| (id.clone(), *v as f32)).collect()
        };
        let (device_id, device_replaced) = current_device_id(&settings.playback_device_id);
        let users = |list: &[String]| list.iter().cloned().collect();
        Self {
            device_id: device_id.to_owned(),
            device_replaced,
            volume: settings.volume as f32 / 100.0,
            limiter: settings.voice_limiter,
            normalize: settings.gain_normalize,
            positional: settings.positional_audio,
            user_volumes: volumes(&settings.user_volumes),
            muted_users: users(&settings.muted_users),
            share_volumes: volumes(&settings.user_share_volumes),
            muted_shares: users(&settings.muted_share_users),
            blocked_users: users(&settings.blocked_users),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saved_settings_are_carried_over() {
        let mut saved = noxa_client::default_settings();
        saved.activation_mode = "vad".into();
        saved.ptt_release_delay_ms = 300;
        saved.volume = 150;
        saved.user_volumes.insert("a".into(), 40);
        saved.blocked_users.push("b".into());
        let capture = CaptureSettings::from_settings(&saved, ChannelAudio::default());
        assert_eq!(capture.mode, ActivationMode::VoiceActivation);
        assert_eq!(capture.ptt_release_delay, Duration::from_millis(300));
        assert!(capture.echo_cancellation && capture.noise_suppression);
        let playback = PlaybackSettings::from_settings(&saved);
        assert_eq!(playback.volume, 1.5);
        assert!(playback.limiter && !playback.normalize);
        assert_eq!(playback.user_volumes["a"], 40.0);
        assert!(playback.blocked_users.contains("b"));
    }

    #[test]
    fn music_channels_follow_the_server_rule() {
        assert!(ChannelAudio::new(96_000, true, false, true).music);
        assert!(!ChannelAudio::new(95_999, true, false, true).music);
        assert!(!ChannelAudio::new(128_000, true, false, false).music);
        assert_eq!(ChannelAudio::new(0, true, false, true).bitrate, 32_000);
    }

    #[test]
    fn only_ids_of_the_old_client_are_replaced() {
        let browser = "0f".repeat(32);
        assert_eq!(current_device_id(&browser), ("", true));
        assert_eq!(current_device_id("default"), ("", false));
        for kept in [
            "",
            "communications",
            "{0.0.0.00000000}.{6c26ba7d-f0b2-4225-b422-8168c5261e45}",
            "{3.0.1.00000002}.{A3ED9185-1E02-411C-B11B-05D92F25CEF4}",
        ] {
            assert_eq!(current_device_id(kept), (kept, false));
        }
    }
}
