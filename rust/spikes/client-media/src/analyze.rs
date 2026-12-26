//! Test signals and the checks on recorded WAV files (no devices here, so
//! "is this the expected sound" is answered by its spectrum).

use serde_json::{json, Value};
use std::f32::consts::PI;

const RATE: usize = 48_000;

/// `tone`: 1000 Hz. `bursts`: 440 Hz and 880 Hz in turn, 300 ms on, 200 ms
/// off (not stationary, so a noise suppressor does not remove it).
pub fn generate(kind: &str, file: &str, seconds: f32) -> Result<(), Box<dyn std::error::Error>> {
    let spec = hound::WavSpec { channels: 1, sample_rate: RATE as u32, bits_per_sample: 16, sample_format: hound::SampleFormat::Int };
    let mut wav = hound::WavWriter::create(file, spec)?;
    for i in 0..(seconds * RATE as f32) as usize {
        let t = i as f32 / RATE as f32;
        let value = match kind {
            "tone" => 0.25 * (2.0 * PI * 1000.0 * t).sin(),
            "bursts" => {
                let (slot, at) = ((t / 0.5) as usize, t % 0.5);
                let envelope = if at < 0.3 { (at / 0.01).min(1.0).min((0.3 - at) / 0.01) } else { 0.0 };
                0.5 * envelope * (2.0 * PI * if slot % 2 == 0 { 440.0 } else { 880.0 } * t).sin()
            }
            _ => return Err("kind is tone or bursts".into()),
        };
        wav.write_sample((value * 32767.0) as i16)?;
    }
    wav.finalize()?;
    Ok(())
}

fn rms(samples: &[f32]) -> f32 {
    (samples.iter().map(|s| s * s).sum::<f32>() / samples.len().max(1) as f32).sqrt()
}

fn db(x: f32) -> f32 {
    (20.0 * x.max(1e-9).log10() * 10.0).round() / 10.0
}

/// Spectrum of 100 ms windows (10 Hz bins, 50 Hz to 4 kHz) and level of
/// 20 ms windows.
pub fn analyze(file: &str, from: Option<f32>, to: Option<f32>) -> Result<Value, Box<dyn std::error::Error>> {
    let mut reader = hound::WavReader::open(file)?;
    let spec = reader.spec();
    let all: Vec<f32> = reader.samples::<i16>().step_by(spec.channels as usize).map(|s| s.map(|v| v as f32 / 32768.0)).collect::<Result<_, _>>()?;
    let rate = spec.sample_rate as usize;
    let (a, b) = (((from.unwrap_or(0.0) * rate as f32) as usize).min(all.len()), to.map_or(all.len(), |t| ((t * rate as f32) as usize).min(all.len())));
    let samples = &all[a..b.max(a)];
    let window = rate / 10;
    let hann: Vec<f32> = (0..window).map(|i| 0.5 - 0.5 * (2.0 * PI * i as f32 / window as f32).cos()).collect();
    let mut dominant = std::collections::BTreeMap::<u32, u32>::new();
    let (mut loud, mut peak_power, mut total_power) = (0u32, 0f64, 0f64);
    for chunk in samples.chunks_exact(window) {
        if rms(chunk) < 0.003 {
            continue; // below -50 dBFS: nothing to name
        }
        loud += 1;
        let power: Vec<f64> = (5..=400)
            .map(|bin| {
                let w = 2.0 * PI * bin as f32 / window as f32;
                let (mut re, mut im) = (0f32, 0f32);
                for (i, s) in chunk.iter().enumerate() {
                    re += s * hann[i] * (w * i as f32).cos();
                    im -= s * hann[i] * (w * i as f32).sin();
                }
                (re * re + im * im) as f64
            })
            .collect();
        let best = (0..power.len()).max_by(|x, y| power[*x].total_cmp(&power[*y])).unwrap();
        *dominant.entry((best as u32 + 5) * 10).or_default() += 1;
        // The peak with the two bins on each side (the Hann window spreads it).
        peak_power += power[best.saturating_sub(2)..(best + 3).min(power.len())].iter().sum::<f64>();
        total_power += power.iter().sum::<f64>();
    }
    let mut top: Vec<(u32, u32)> = dominant.into_iter().collect();
    top.sort_by(|x, y| y.1.cmp(&x.1));
    // Level of 20 ms windows: gaps and dips.
    let levels: Vec<f32> = samples.chunks_exact(rate / 50).map(rms).collect();
    let mut sorted = levels.clone();
    sorted.sort_by(|x, y| x.total_cmp(y));
    let median = sorted.get(sorted.len() / 2).copied().unwrap_or(0.0);
    let silent = |l: &f32| *l < 0.001;
    let (mut longest, mut run) = (0, 0);
    for l in &levels {
        run = if silent(l) { run + 1 } else { 0 };
        longest = longest.max(run);
    }
    Ok(json!({
        "file": file, "seconds": samples.len() as f32 / rate as f32, "rms_dbfs": db(rms(samples)), "median_20ms_dbfs": db(median),
        "windows_100ms_with_sound": loud,
        "dominant_hz_of_windows": top.iter().take(6).map(|(hz, n)| json!([hz, n])).collect::<Vec<_>>(),
        "share_of_power_at_window_peak": if total_power > 0.0 { ((peak_power / total_power) * 1000.0).round() / 1000.0 } else { 0.0 },
        "windows_20ms": levels.len(),
        "silent_20ms": levels.iter().filter(|l| silent(l)).count(),
        "longest_silence_ms": longest * 20,
        "dips_20ms_6db_below_median": levels.iter().filter(|l| **l < median / 2.0 && !silent(l)).count(),
    }))
}
