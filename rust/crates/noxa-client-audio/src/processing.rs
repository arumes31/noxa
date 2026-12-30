//! Microphone processing before the gate: input gain, echo cancellation,
//! noise suppression and automatic gain, as the browser applied them.

use sonora::config::{
    AdaptiveDigital, EchoCanceller, GainController2, MaxProcessingRate, NoiseSuppression, Pipeline,
};
use sonora::{AudioProcessing, Config, StreamConfig};

use crate::{BLOCK, CaptureSettings, SAMPLE_RATE};

pub(crate) struct MicProcessor {
    apm: Option<Box<AudioProcessing>>,
    gain: f32,
    planar: Vec<f32>,
}

impl MicProcessor {
    /// A music channel is captured untouched: speech processing would destroy
    /// exactly what the mode is for.
    pub(crate) fn new(settings: &CaptureSettings) -> Self {
        let wanted = settings.echo_cancellation || settings.noise_suppression || settings.auto_gain;
        let apm = (wanted && !settings.channel.music).then(|| {
            let config = Config {
                pipeline: Pipeline {
                    maximum_internal_processing_rate: MaxProcessingRate::Rate48kHz,
                    ..Pipeline::default()
                },
                echo_canceller: settings.echo_cancellation.then(EchoCanceller::default),
                noise_suppression: settings.noise_suppression.then(NoiseSuppression::default),
                gain_controller2: settings.auto_gain.then(|| GainController2 {
                    adaptive_digital: Some(AdaptiveDigital::default()),
                    ..GainController2::default()
                }),
                ..Config::default()
            };
            Box::new(
                AudioProcessing::builder()
                    .config(config)
                    .capture_config(StreamConfig::new(SAMPLE_RATE, 1))
                    .render_config(StreamConfig::new(SAMPLE_RATE, 2))
                    .build(),
            )
        });
        Self {
            apm,
            gain: settings.input_gain.clamp(0.0, 4.0),
            planar: vec![0.0; BLOCK * 4],
        }
    }

    /// Tells the echo canceller what the speakers play (10 ms, stereo).
    pub(crate) fn playback(&mut self, block: &[f32]) {
        let Some(apm) = &mut self.apm else { return };
        let (source, target) = self.planar.split_at_mut(BLOCK * 2);
        for (i, frame) in block.as_chunks::<2>().0.iter().take(BLOCK).enumerate() {
            source[i] = frame[0];
            source[BLOCK + i] = frame[1];
        }
        let (left, right) = source.split_at(BLOCK);
        let (out_left, out_right) = target.split_at_mut(BLOCK);
        if let Err(error) = apm.process_render_f32(&[left, right], &mut [out_left, out_right]) {
            tracing::debug!(?error, "echo reference rejected");
        }
    }

    /// Processes one 10 ms block in place.
    pub(crate) fn microphone(&mut self, block: &mut [f32]) {
        for sample in block.iter_mut() {
            // A broken driver must not feed NaN into the filters.
            *sample = if sample.is_finite() {
                (*sample * self.gain).clamp(-1.0, 1.0)
            } else {
                0.0
            };
        }
        let Some(apm) = &mut self.apm else { return };
        let input = &mut self.planar[..BLOCK];
        input.copy_from_slice(block);
        if let Err(error) = apm.process_capture_f32(&[input], &mut [block]) {
            // Never substitute the unprocessed microphone.
            tracing::debug!(?error, "microphone processing failed");
            block.fill(0.0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rms(samples: &[f32]) -> f32 {
        (samples.iter().map(|s| s * s).sum::<f32>() / samples.len() as f32).sqrt()
    }

    /// Reproducible white noise in -1..1.
    fn noise(seed: &mut u64) -> f32 {
        *seed ^= *seed << 13;
        *seed ^= *seed >> 7;
        *seed ^= *seed << 17;
        (*seed >> 40) as f32 / 8_388_608.0 - 1.0
    }

    #[test]
    fn echo_of_the_speakers_is_removed() {
        let mut processor = MicProcessor::new(&CaptureSettings {
            noise_suppression: false,
            auto_gain: false,
            ..CaptureSettings::default()
        });
        let mut seed = 7;
        // The room returns the playback 40 ms later at a third of its level.
        let mut room = std::collections::VecDeque::from(vec![0.0; 4 * BLOCK]);
        let (mut before, mut after) = (0.0, 0.0);
        for index in 0..600 {
            // Bursts, because speech pauses too.
            let level = if index % 40 < 30 { 0.2 } else { 0.0 };
            let played: Vec<f32> = (0..BLOCK).map(|_| noise(&mut seed) * level).collect();
            processor.playback(&played.iter().flat_map(|s| [*s, *s]).collect::<Vec<_>>());
            room.extend(played.iter().map(|s| s / 3.0));
            let mut microphone: Vec<f32> = room.drain(..BLOCK).collect();
            let echo = rms(&microphone);
            processor.microphone(&mut microphone);
            if index >= 400 {
                before += echo;
                after += rms(&microphone);
            }
        }
        assert!(after < before / 10.0, "echo {before} left {after}");
    }

    #[test]
    fn music_and_disabled_processing_only_apply_the_gain() {
        let mut processor = MicProcessor::new(&CaptureSettings {
            channel: crate::ChannelAudio::new(128_000, true, false, true),
            input_gain: 2.0,
            ..CaptureSettings::default()
        });
        let mut block = vec![0.25; BLOCK * 2];
        block[0] = f32::NAN;
        block[1] = 0.9;
        processor.microphone(&mut block);
        assert_eq!(block[..3], [0.0, 1.0, 0.5]);
    }
}
