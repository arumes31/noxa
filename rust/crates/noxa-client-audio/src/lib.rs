//! Voice audio for the native noXa client.
//!
//! [`AudioEngine`] owns the devices. It turns the microphone into encoded
//! Opus packets and mixes decrypted Opus packets from remote sources to the
//! speakers. It knows nothing about WebRTC or encryption: both sides are plain
//! bytes with RTP sequence numbers and 48 kHz timestamps. [`MicCheck`] is the
//! separate microphone test of the settings page, [`VoiceNotes`] records and
//! plays voice messages.

mod devices;
mod dsp;
mod engine;
mod gate;
mod jitter;
mod mic_check;
mod mixer;
#[cfg(feature = "test-support")]
pub mod pretend;
mod processing;
mod settings;
mod spatial;
mod voice_note;

pub use dsp::personal_volume_gain;
pub use engine::{AudioEngine, AudioEvent, EncodedPacket, MicState, MicStatus};
pub use gate::{ActivationMode, vad_threshold};
pub use jitter::JitterStats;
pub use mic_check::{
    Calibration, LevelQuality, MicCheck, MicCheckEvent, MicCheckMode, MicLevel, measure_mic,
    recommend_threshold,
};
pub use mixer::{SourceInfo, SourceKind};
pub use noxa_client_win32::OpusLibrary;
pub use noxa_client_win32::wasapi::{
    AudioDevice, AudioError, AudioFlow, COMMUNICATIONS_DEVICE, DEFAULT_DEVICE, list_audio_devices,
};
pub use settings::{CaptureSettings, ChannelAudio, PlaybackSettings, current_device_id};
pub use spatial::{Listener, Position};
pub use voice_note::{Recording, VOICE_NOTE_MAX, VoiceNoteEvent, VoiceNotes};

pub(crate) use noxa_client_win32::wasapi::SAMPLE_RATE;

/// Samples per channel in the 10 ms blocks everything is processed in.
pub(crate) const BLOCK: usize = 480;
