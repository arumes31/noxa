//! The mastering contract of tools/generate-speech.py (`master_samples`)
//! with the ST13 settings from provenance.json, so a name clip matches the
//! phrase clip it is played with. A name may be shorter than the 0.5 s a
//! phrase must have.

use std::fmt;

/// Samples a second, of the engine's output and of a clip.
pub const SAMPLE_RATE: u32 = 24000;
const SILENCE_THRESHOLD: f64 = 0.002;
/// 40 ms and 60 ms at [`SAMPLE_RATE`], and the 6 ms of a fade.
const LEADING_PADDING: usize = 960;
const TRAILING_PADDING: usize = 1440;
const ENDPOINT_FADE: usize = 144;
/// Go's `math.Pow(10, -31.0/20)`, the level of -31 dBFS, as bits: Rust's
/// `powf` is the platform's and may differ from Go's in the last bit.
const TARGET_RMS: f64 = f64::from_bits(0x3f9c_dc38_c4b2_06e6);
const PEAK_CEILING: f64 = 0.115;
const MIN_DURATION: f64 = 0.15;
const MAX_DURATION: f64 = 4.0;

/// The synthesized samples are not a clip: silence, a value that is not a
/// number, or too short or too long.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BadClip;

impl fmt::Display for BadClip {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("speechnames: unusable synthesized clip")
    }
}

impl std::error::Error for BadClip {}

/// Trims the samples, removes DC, fades the two ends and sets the quiet
/// level. Returns a 24 kHz mono PCM16 WAV file.
pub fn master(samples: &[f64]) -> Result<Vec<u8>, BadClip> {
    if samples.iter().any(|v| !v.is_finite()) {
        return Err(BadClip);
    }
    let loud = |v: &f64| v.abs() > SILENCE_THRESHOLD;
    let first = samples.iter().position(loud).ok_or(BadClip)?;
    let last = samples.iter().rposition(loud).ok_or(BadClip)?;
    let start = first.saturating_sub(LEADING_PADDING);
    let end = samples.len().min(last + TRAILING_PADDING + 1);
    let mut clip = samples[start..end].to_vec();
    let duration = clip.len() as f64 / f64::from(SAMPLE_RATE);
    if !(MIN_DURATION..=MAX_DURATION).contains(&duration) {
        return Err(BadClip);
    }
    let mut mean = 0.0;
    for v in &clip {
        mean += v;
    }
    mean /= clip.len() as f64;
    let ramp = ENDPOINT_FADE;
    let length = clip.len();
    for (i, v) in clip.iter_mut().enumerate() {
        *v -= mean;
        if i < ramp {
            *v *= i as f64 / (ramp - 1) as f64;
        }
        let j = length - 1 - i;
        if j < ramp {
            *v *= j as f64 / (ramp - 1) as f64;
        }
    }
    let (mut sum, mut peak) = (0.0, 0.0f64);
    for v in &clip {
        sum += v * v;
        peak = peak.max(v.abs());
    }
    let rms = (sum / clip.len() as f64).sqrt();
    if rms <= 0.0 || peak <= 0.0 {
        return Err(BadClip);
    }
    let gain = (TARGET_RMS / rms).min(PEAK_CEILING / peak);
    // Fits: the clip is at most MAX_DURATION (4 s at 24 kHz) long.
    let data_size = 2 * clip.len() as u32;
    let mut out = Vec::with_capacity(44 + 2 * clip.len());
    out.extend(b"RIFF");
    out.extend((36 + data_size).to_le_bytes());
    out.extend(b"WAVEfmt ");
    out.extend(16u32.to_le_bytes());
    out.extend(1u16.to_le_bytes()); // PCM
    out.extend(1u16.to_le_bytes()); // mono
    out.extend(SAMPLE_RATE.to_le_bytes());
    out.extend((SAMPLE_RATE * 2).to_le_bytes());
    out.extend(2u16.to_le_bytes());
    out.extend(16u16.to_le_bytes());
    out.extend(b"data");
    out.extend(data_size.to_le_bytes());
    for v in &clip {
        out.extend(((v * gain * 32767.0).round() as i16).to_le_bytes());
    }
    Ok(out)
}
