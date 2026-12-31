//! A pretend microphone and speaker for end-to-end tests: the microphone
//! hears a tone, and what the speaker plays is kept. Everything in between is
//! the real engine; Opus too where the library exists (Windows).

use std::sync::{Arc, Mutex};
use std::time::Duration;

use noxa_client_win32::OpusLibrary;

use crate::devices::fake::{FakeDevices, World};
use crate::engine::{Encode, lock, opus_encoder};
use crate::mixer::{Decode, Mixer};
use crate::{
    AudioEngine, AudioEvent, CaptureSettings, EncodedPacket, MicCheck, MicCheckMode,
    PlaybackSettings,
};

/// The plain codec keeps every sixth sample.
const STEP: usize = 6;

#[derive(Clone)]
pub struct PretendDevices(FakeDevices);

impl PretendDevices {
    /// One microphone that hears `tone` (in Hz) and one speaker.
    pub fn new(tone: f32) -> Self {
        Self(FakeDevices(Arc::new(Mutex::new(World {
            microphones: vec!["microphone"],
            speakers: vec!["speaker"],
            tone,
            ..World::default()
        }))))
    }

    /// The microphones that are plugged in, the default one first.
    pub fn set_microphones(&self, names: &[&'static str]) {
        lock(&self.0.0).microphones = names.to_vec();
    }

    /// Whether the privacy settings block opening a microphone.
    pub fn deny_microphones(&self, denied: bool) {
        lock(&self.0.0).denied = denied;
    }

    /// How long it takes to open a device.
    pub fn open_slowly(&self, time: Duration) {
        lock(&self.0.0).slow = time;
    }

    /// Every microphone opened so far.
    pub fn opened(&self) -> Vec<String> {
        lock(&self.0.0).opened.clone()
    }

    /// [`MicCheck::start`] on these devices.
    pub fn start_check(
        &self,
        check: &mut MicCheck,
        mode: MicCheckMode,
        settings: CaptureSettings,
        output_device: &str,
    ) -> Result<bool, String> {
        check.start_on(self.0.clone(), mode, settings, output_device)
    }

    /// The last two seconds that were played, at 48 kHz.
    pub fn heard(&self) -> Vec<f32> {
        lock(&self.0.0).heard.clone()
    }

    pub fn forget_heard(&self) {
        lock(&self.0.0).heard.clear();
    }

    /// [`AudioEngine::start`] on these devices.
    pub fn start(
        &self,
        capture: CaptureSettings,
        playback: PlaybackSettings,
        on_packet: impl FnMut(EncodedPacket) + Send + 'static,
        on_event: impl Fn(AudioEvent) + Send + Sync + 'static,
    ) -> Result<AudioEngine, String> {
        let (encoder, mixer) = if cfg!(windows) {
            let opus = OpusLibrary::load_default()?;
            (
                opus_encoder(Arc::clone(&opus)),
                Mixer::new(opus, playback.clone()),
            )
        } else {
            (
                Box::new(|_| Ok(Box::new(|pcm: &[f32]| Ok(encode_plain(pcm))) as Encode)) as _,
                Mixer::with_decoder(Box::new(|| Ok(Box::new(Plain))), playback.clone()),
            )
        };
        AudioEngine::start_with(
            &self.0,
            encoder,
            mixer,
            capture,
            &playback,
            Box::new(on_packet),
            Box::new(on_event),
        )
    }
}

fn encode_plain(pcm: &[f32]) -> Vec<u8> {
    let step = STEP * pcm.len() / 960;
    let samples = pcm.iter().step_by(step);
    samples
        .flat_map(|s| ((s * 32_000.0) as i16).to_le_bytes())
        .collect()
}

struct Plain;

impl Decode for Plain {
    fn decode(&mut self, packet: &[u8], out: &mut Vec<f32>) -> Result<(), String> {
        for sample in packet.as_chunks::<2>().0 {
            let sample = f32::from(i16::from_le_bytes(*sample)) / 32_000.0;
            out.extend(std::iter::repeat_n(sample, STEP * 2));
        }
        Ok(())
    }
    fn recover(&mut self, _: &[u8], samples: usize, out: &mut Vec<f32>) -> Result<(), String> {
        self.conceal(samples, out)
    }
    fn conceal(&mut self, samples: usize, out: &mut Vec<f32>) -> Result<(), String> {
        out.resize(out.len() + samples * 2, 0.0);
        Ok(())
    }
}
