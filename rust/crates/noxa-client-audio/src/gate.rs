//! Microphone gate: push-to-talk, voice activation with pre-roll, or always
//! open (port of `voice-gate-core.js` and `pttRelease` in `audio.js`).

use std::time::{Duration, Instant};

use crate::SAMPLE_RATE;

pub const VOICE_PRE_ROLL_MS: usize = 100;
pub const VAD_RELEASE_MS: usize = 450;
/// Samples per level measurement. The original measures 128-sample audio
/// quanta; this is the nearest divisor of a 10 ms block.
const QUANTUM: usize = 120;
/// Longest push-to-talk release delay the settings allow.
const MAX_RELEASE_DELAY: Duration = Duration::from_millis(2000);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ActivationMode {
    #[default]
    PushToTalk,
    VoiceActivation,
    Continuous,
}

impl ActivationMode {
    /// Parses the `activation_mode` setting; unknown values are push-to-talk.
    pub fn parse(raw: &str) -> Self {
        match raw {
            "vad" => Self::VoiceActivation,
            "continuous" => Self::Continuous,
            _ => Self::PushToTalk,
        }
    }
}

/// Converts the 0..100 `vad_threshold` setting to a mean amplitude.
pub fn vad_threshold(setting: f64) -> f32 {
    let setting = if setting.is_finite() { setting } else { 50.0 };
    (setting * 0.002).clamp(0.0, 0.2) as f32
}

/// Mean absolute amplitude of the loudest channel, the measure voice
/// activation and the threshold slider share.
pub fn mean_level(samples: &[f32], channels: usize) -> f32 {
    let frames = (samples.len() / channels).max(1) as f32;
    (0..channels)
        .map(|c| {
            samples
                .iter()
                .skip(c)
                .step_by(channels)
                .map(|s| s.abs())
                .sum::<f32>()
                / frames
        })
        .fold(0.0, f32::max)
}

pub struct VoiceGate {
    channels: usize,
    delay: usize,
    release: usize,
    /// Last 100 ms of input while voice activation runs; never leaves memory.
    ring: Vec<f32>,
    position: usize,
    remaining: usize,
    mode: ActivationMode,
    blocked: bool,
    threshold: f32,
    active: bool,
}

impl VoiceGate {
    pub fn new(channels: usize) -> Self {
        let delay = SAMPLE_RATE as usize * VOICE_PRE_ROLL_MS / 1000;
        Self {
            channels,
            delay,
            release: SAMPLE_RATE as usize * VAD_RELEASE_MS / 1000 + delay,
            ring: vec![0.0; delay * channels],
            position: 0,
            remaining: 0,
            mode: ActivationMode::PushToTalk,
            blocked: true,
            threshold: 0.1,
            active: false,
        }
    }

    fn reset(&mut self) {
        self.ring.fill(0.0);
        self.position = 0;
        self.remaining = 0;
        self.active = false;
    }

    /// Any change of mode or blocking clears the pre-roll, so nothing said
    /// while muted is ever sent.
    pub fn configure(&mut self, mode: ActivationMode, blocked: bool, threshold: f32) {
        if mode != self.mode || blocked != self.blocked {
            self.reset();
        }
        self.mode = mode;
        self.blocked = blocked;
        self.threshold = threshold;
    }

    /// Whether the gate passes audio.
    pub fn active(&self) -> bool {
        self.active
    }

    /// Gates interleaved samples in place.
    pub fn process(&mut self, samples: &mut [f32]) {
        if self.blocked {
            samples.fill(0.0);
            return;
        }
        if self.mode != ActivationMode::VoiceActivation {
            self.active = true;
            return;
        }
        for quantum in samples.chunks_mut(QUANTUM * self.channels) {
            if mean_level(quantum, self.channels) > self.threshold {
                self.remaining = self.release + quantum.len() / self.channels;
            }
            for frame in quantum.chunks_mut(self.channels) {
                let stored = &mut self.ring[self.position * self.channels..][..frame.len()];
                frame.swap_with_slice(stored);
                if self.remaining == 0 {
                    frame.fill(0.0);
                }
                self.position = (self.position + 1) % self.delay;
                self.remaining = self.remaining.saturating_sub(1);
            }
        }
        self.active = self.remaining > 0;
    }
}

/// Push-to-talk key state with the configured release delay.
#[derive(Debug, Default)]
pub struct PushToTalk {
    down: bool,
    release_at: Option<Instant>,
}

impl PushToTalk {
    pub fn set(&mut self, down: bool, delay: Duration, now: Instant) {
        if !down && self.active(now) {
            self.release_at = Some(now + delay.min(MAX_RELEASE_DELAY));
        }
        self.down = down;
    }

    pub fn active(&self, now: Instant) -> bool {
        self.down || self.release_at.is_some_and(|at| now < at)
    }

    /// Releases at once, without the delay.
    pub fn reset(&mut self) {
        *self = Self::default();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vad(threshold: f32) -> VoiceGate {
        let mut gate = VoiceGate::new(1);
        gate.configure(ActivationMode::VoiceActivation, false, threshold);
        gate
    }

    #[test]
    fn voice_activation_sends_the_pre_roll_and_holds_after_speech() {
        let mut gate = vad(0.1);
        // 100 ms of quiet lead-in, then one loud 10 ms block, then silence.
        let mut out = Vec::new();
        for block in 0..80 {
            let value = match block {
                0..10 => 0.05,
                10 => 0.5,
                _ => 0.0,
            };
            let mut samples = vec![value; 480];
            gate.process(&mut samples);
            assert_eq!(gate.active(), (10..65).contains(&block), "block {block}");
            out.extend(samples);
        }
        assert!(
            out[..4800].iter().all(|s| *s == 0.0),
            "closed before speech"
        );
        assert!(out[4800..9600].iter().all(|s| *s == 0.05), "pre-roll");
        assert!(
            out[9600..10080].iter().all(|s| *s == 0.5),
            "speech, 100 ms late"
        );
        assert!(out[10080..].iter().all(|s| *s == 0.0));
    }

    #[test]
    fn muting_silences_at_once_and_forgets_the_pre_roll() {
        let mut gate = vad(0.1);
        gate.process(&mut [0.5; 480]);
        gate.configure(ActivationMode::VoiceActivation, true, 0.1);
        let mut samples = [0.5; 480];
        gate.process(&mut samples);
        assert_eq!(samples, [0.0; 480]);
        assert!(!gate.active());
        gate.configure(ActivationMode::VoiceActivation, false, 0.1);
        // Opens on new speech, but the 100 ms before it are empty again.
        let mut samples = [0.5; 480];
        gate.process(&mut samples);
        assert_eq!(samples, [0.0; 480]);
        assert!(gate.active());
    }

    #[test]
    fn level_follows_the_loudest_channel() {
        assert_eq!(mean_level(&[0.0, 0.5, 0.0, -0.5], 2), 0.5);
        let mut gate = VoiceGate::new(2);
        gate.configure(ActivationMode::VoiceActivation, false, 0.3);
        let mut samples: Vec<f32> = [0.0, 0.5].repeat(480);
        gate.process(&mut samples);
        assert!(gate.active());
    }

    #[test]
    fn threshold_setting_maps_like_the_slider() {
        assert_eq!(vad_threshold(50.0), 0.1);
        assert_eq!(vad_threshold(500.0), 0.2);
        assert_eq!(vad_threshold(f64::NAN), 0.1);
    }

    #[test]
    fn release_delay_keeps_talking_and_repress_cancels_it() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let delay = Duration::from_millis(200);
        let mut ptt = PushToTalk::default();
        ptt.set(false, delay, at(0));
        assert!(!ptt.active(at(0)), "a stray release does not open it");
        ptt.set(true, delay, at(0));
        ptt.set(false, delay, at(100));
        assert!(ptt.active(at(299)));
        assert!(!ptt.active(at(300)));
        ptt.set(true, delay, at(400));
        ptt.set(false, delay, at(500));
        ptt.set(true, delay, at(600));
        assert!(ptt.active(at(5000)));
        ptt.set(false, Duration::ZERO, at(5000));
        assert!(!ptt.active(at(5000)));
    }
}
