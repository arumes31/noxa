//! Small playback processors: volume curve, smoothed gain, limiter, per-user
//! level normaliser and pitch-period time stretching.

use std::collections::VecDeque;

/// 100% stays at unity. Below it a square taper makes attenuation useful;
/// above it each 5 percentage points adds 1 dB, up to +20 dB at 200%.
pub fn personal_volume_gain(percent: f32) -> f32 {
    let volume = if percent.is_finite() {
        (percent / 100.0).clamp(0.0, 2.0)
    } else {
        1.0
    };
    if volume <= 1.0 {
        volume * volume
    } else {
        10f32.powf(volume - 1.0)
    }
}

pub(crate) fn rms(samples: &[f32]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    (samples.iter().map(|s| s * s).sum::<f32>() / samples.len() as f32).sqrt()
}

/// A gain that moves to a new value over one block, so changes do not click.
#[derive(Debug, Default)]
pub(crate) struct SmoothGain(f32);

impl SmoothGain {
    pub(crate) fn new(gain: f32) -> Self {
        Self(gain)
    }

    /// Applies the gain to interleaved stereo samples.
    pub(crate) fn apply(&mut self, target: f32, samples: &mut [f32]) {
        let step = (target - self.0) / (samples.len() / 2).max(1) as f32;
        let mut gain = self.0;
        for frame in samples.as_chunks_mut::<2>().0 {
            gain += step;
            frame[0] *= gain;
            frame[1] *= gain;
        }
        self.0 = target;
    }
}

/// The output limiter: the Web Audio compressor the original configured with
/// threshold -6 dB, no knee, ratio 20, 3 ms attack and 200 ms release,
/// including that node's 6 ms look-ahead and automatic make-up gain.
pub(crate) struct Limiter {
    delay: VecDeque<[f32; 2]>,
    gain: f32,
}

const THRESHOLD: f32 = 0.501_187_2; // -6 dB
const SLOPE: f32 = 1.0 / 20.0 - 1.0;
const LOOK_AHEAD: usize = 288; // 6 ms

impl Limiter {
    pub(crate) fn new() -> Self {
        Self {
            delay: VecDeque::from(vec![[0.0; 2]; LOOK_AHEAD]),
            gain: 1.0,
        }
    }

    pub(crate) fn process(&mut self, samples: &mut [f32]) {
        // Web Audio: (1 / gain at full scale) ^ 0.6.
        let make_up = THRESHOLD.powf(SLOPE).powf(0.6);
        let attack = 1.0 - (-1.0f32 / (0.003 * 48_000.0)).exp();
        let release = 1.0 - (-1.0f32 / (0.2 * 48_000.0)).exp();
        for frame in samples.as_chunks_mut::<2>().0 {
            let peak = frame[0].abs().max(frame[1].abs());
            let wanted = if peak > THRESHOLD {
                (peak / THRESHOLD).powf(SLOPE)
            } else {
                1.0
            };
            let rate = if wanted < self.gain { attack } else { release };
            self.gain += (wanted - self.gain) * rate;
            self.delay.push_back([frame[0], frame[1]]);
            let delayed = self.delay.pop_front().unwrap_or_default();
            for (out, sample) in frame.iter_mut().zip(delayed) {
                *out = (sample * self.gain * make_up).clamp(-1.0, 1.0);
            }
        }
    }
}

/// Per-user level normaliser: every 100 ms the gain moves 5% of the way to
/// what would bring the RMS level to 0.1, at most four times up.
#[derive(Debug)]
pub(crate) struct Normalizer {
    target: f32,
    blocks: u32,
    gain: SmoothGain,
}

impl Normalizer {
    pub(crate) fn new() -> Self {
        Self {
            target: 1.0,
            blocks: 0,
            gain: SmoothGain::new(1.0),
        }
    }

    /// `level` is the RMS level of `samples` (one 10 ms block).
    pub(crate) fn process(&mut self, level: f32, samples: &mut [f32]) {
        self.blocks += 1;
        if self.blocks >= 10 {
            self.blocks = 0;
            if level > 0.001 {
                self.target += ((0.1 / level).min(4.0) - self.target) * 0.05;
            }
        }
        self.gain.apply(self.target, samples);
    }
}

const MIN_LAG: usize = 120; // 2.5 ms
const MAX_LAG: usize = 480; // 10 ms

/// Shortens (`shrink`) or lengthens the stereo samples from `start` on by one
/// pitch period. Needs 20 ms of audio. Leaves clearly unpitched sound alone
/// unless `force` is set, because the cut could be heard there.
pub(crate) fn stretch(pcm: &mut Vec<f32>, start: usize, shrink: bool, force: bool) {
    let part = &pcm[start..];
    if part.len() < MAX_LAG * 4 {
        return;
    }
    let mono: Vec<f32> = part[..MAX_LAG * 4]
        .as_chunks::<4>()
        .0
        .iter()
        .map(|s| s[0] + s[1])
        .collect(); // every second frame is enough to find the period
    let template = &mono[..MAX_LAG / 2];
    let energy = |x: &[f32]| x.iter().map(|s| s * s).sum::<f32>();
    let own = energy(template);
    let (mut lag, mut best) = (MAX_LAG / 2, f32::MIN);
    for candidate in MIN_LAG / 2..=MAX_LAG / 2 {
        let other = &mono[candidate..][..template.len()];
        let product: f32 = template.iter().zip(other).map(|(a, b)| a * b).sum();
        let similarity = product / (own * energy(other)).sqrt().max(1e-9);
        if similarity > best {
            (lag, best) = (candidate, similarity);
        }
    }
    let quiet = own / (template.len() as f32) < 1e-5;
    if !(force || quiet || best > 0.8) {
        return;
    }
    let lag = lag * 2;
    // Crossfade from one period into the next one, or back into the last one.
    let (from, to) = if shrink { (0, lag) } else { (lag, 0) };
    let blend: Vec<f32> = (0..lag * 2)
        .map(|i| {
            let fade = (i / 2) as f32 / lag as f32;
            part[from * 2 + i] * (1.0 - fade) + part[to * 2 + i] * fade
        })
        .collect();
    let replaced = if shrink {
        start..start + lag * 4
    } else {
        start + lag * 2..start + lag * 2
    };
    pcm.splice(replaced, blend);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sine(frames: usize, hertz: f32, level: f32) -> Vec<f32> {
        (0..frames)
            .flat_map(|i| {
                let s = (i as f32 * hertz * std::f32::consts::TAU / 48_000.0).sin() * level;
                [s, s]
            })
            .collect()
    }

    fn largest_step(samples: &[f32]) -> f32 {
        samples
            .as_chunks::<2>()
            .0
            .iter()
            .zip(samples.as_chunks::<2>().0.iter().skip(1))
            .map(|(a, b)| (b[0] - a[0]).abs())
            .fold(0.0, f32::max)
    }

    #[test]
    fn volume_curve_matches_the_original() {
        for (percent, gain) in [
            (0.0, 0.0),
            (50.0, 0.25),
            (100.0, 1.0),
            (200.0, 10.0),
            (900.0, 10.0),
            (f32::NAN, 1.0),
        ] {
            assert!(
                (personal_volume_gain(percent) - gain).abs() < 1e-5,
                "{percent}"
            );
        }
    }

    #[test]
    fn limiter_holds_boosted_peaks_and_keeps_speech_dynamics() {
        let settle = |level: f32| {
            let mut limiter = Limiter::new();
            let mut samples = sine(48_000, 440.0, level);
            limiter.process(&mut samples);
            samples[48_000..].iter().fold(0.0f32, |m, s| m.max(s.abs()))
        };
        // Below the threshold only the make-up gain (about +3.4 dB) applies.
        assert!((settle(0.2) / settle(0.1) - 2.0).abs() < 0.01);
        assert!((settle(0.1) - 0.148).abs() < 0.002);
        let loud = settle(10.0);
        assert!(loud < 1.0 && loud > 0.5, "{loud}");
    }

    #[test]
    fn normalizer_lifts_a_quiet_speaker_up_to_four_times() {
        let mut normalizer = Normalizer::new();
        let mut last = 0.0;
        for _ in 0..1500 {
            let mut block = sine(480, 500.0, 0.02);
            let level = rms(&block);
            normalizer.process(level, &mut block);
            last = rms(&block) / level;
        }
        assert!((last - 4.0).abs() < 0.05, "{last}");
    }

    #[test]
    fn stretching_moves_by_whole_periods_without_clicks() {
        for shrink in [true, false] {
            let mut pcm = sine(1000, 200.0, 0.5);
            let smooth = largest_step(&pcm);
            stretch(&mut pcm, 80, shrink, false);
            let changed = (pcm.len() as i64 / 2 - 1000).unsigned_abs();
            assert!(
                (238..=242).contains(&changed) || changed == 480,
                "{changed}"
            );
            assert_eq!(pcm.len() < 2000, shrink);
            assert!(largest_step(&pcm) < smooth * 1.2, "shrink {shrink}");
        }
    }

    #[test]
    fn stretching_needs_enough_audio() {
        let mut pcm = sine(959, 200.0, 0.5);
        stretch(&mut pcm, 0, true, true);
        assert_eq!(pcm.len(), 959 * 2);
    }
}
