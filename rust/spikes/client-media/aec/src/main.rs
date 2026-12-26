//! Offline echo cancellation / noise suppression check on a synthetic
//! far-end / near-end pair with a known echo path. Prints a markdown table.
//!
//!   aec-spike [output dir for WAV files] [far-end speech WAV] [near-end speech WAV]
//!
//! Without the two WAV files the talkers are synthetic noise bursts.

use std::time::Instant;

const SR: usize = 48_000;
const FRAME: usize = SR / 100; // 10 ms

// Timeline in seconds. The microphone always carries the background noise.
const FAR_START: usize = 2; //  2..22  far end only (echo only)
const DOUBLE_START: usize = 22; // 22..30  far end + near talker
const NEAR_ONLY_START: usize = 30; // 30..34  near talker only
const NOISE_ONLY_START: usize = 34; // 34..40  background noise only
const END: usize = 40;
// Measurement windows.
const ERLE_WINDOW: (usize, usize) = (14, 22); // far end only, after convergence
const NS_WINDOW: (usize, usize) = (36, 40);

const ECHO_DELAY_MS: usize = 60;
const ECHO_TAIL_MS: usize = 30;
const ECHO_RETURN_LOSS_DB: f32 = 10.0;

struct Rng(u64);
impl Rng {
    /// xorshift64*, uniform in [-1, 1).
    fn next(&mut self) -> f32 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        let bits = (self.0.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 40) as f32; // 24 bits
        bits / 8_388_608.0 - 1.0
    }
    fn range(&mut self, lo: f32, hi: f32) -> f32 {
        lo + (self.next() * 0.5 + 0.5) * (hi - lo)
    }
}

fn power(x: &[f32]) -> f64 {
    x.iter().map(|v| (*v as f64) * (*v as f64)).sum::<f64>() / x.len().max(1) as f64
}
fn db(ratio: f64) -> f64 {
    10.0 * ratio.max(1e-30).log10()
}
fn seconds(x: &[f32], from: usize, to: usize) -> &[f32] {
    &x[from * SR..to * SR]
}

/// Speech-like test signal: noise bursts of 120-450 ms with pauses, each with
/// its own level and spectral tilt (low-pass 400-3500 Hz, every 4th burst wide
/// band), 15 ms fades. Not speech; broadband and non-stationary like speech.
fn speechlike(seed: u64, from: usize, to: usize, rms: f32) -> Vec<f32> {
    let mut rng = Rng(seed);
    let mut out = vec![0.0f32; END * SR];
    let fade = SR * 15 / 1000;
    let (mut at, mut burst) = (from * SR, 0);
    while at < to * SR {
        let len = (rng.range(0.12, 0.45) * SR as f32) as usize;
        let level = rng.range(0.3, 1.0);
        burst += 1;
        let cutoff = if burst % 4 == 0 { 8000.0 } else { rng.range(400.0, 3500.0) };
        let a = 1.0 - (-2.0 * std::f32::consts::PI * cutoff / SR as f32).exp();
        let hp = 1.0 - (-2.0 * std::f32::consts::PI * 120.0 / SR as f32).exp();
        let (mut l1, mut l2, mut low) = (0.0f32, 0.0f32, 0.0f32);
        for i in 0..len.min(to * SR - at) {
            let n = rng.next();
            l1 += a * (n - l1);
            l2 += a * (l1 - l2);
            low += hp * (l2 - low);
            let env = (i.min(len - 1 - i) as f32 / fade as f32).min(1.0);
            out[at + i] = (l2 - low) * level * env / a.sqrt(); // roughly equal loudness per burst
        }
        at += len + (rng.range(0.05, 0.3) * SR as f32) as usize;
    }
    let scale = rms / (power(seconds(&out, from, to)).sqrt() as f32);
    out.iter_mut().for_each(|v| *v = (*v * scale).clamp(-1.0, 1.0));
    out
}

/// Real speech from a mono 16-bit WAV file instead of noise bursts: looped
/// over `from..to` seconds, resampled to 48 kHz by linear interpolation
/// (shortcut: no anti-imaging filter, fine for a level test), scaled to `rms`.
fn speech(path: &str, from: usize, to: usize, rms: f32) -> Vec<f32> {
    let mut reader = hound::WavReader::open(path).expect("open speech wav");
    let rate = reader.spec().sample_rate as f64;
    assert_eq!(reader.spec().channels, 1, "speech wav must be mono");
    let src: Vec<f32> = reader.samples::<i16>().map(|v| v.expect("sample") as f32 / 32768.0).collect();
    let mut out = vec![0.0f32; END * SR];
    for (i, v) in out[from * SR..to * SR].iter_mut().enumerate() {
        let at = i as f64 * rate / SR as f64;
        let (k, frac) = (at as usize, (at - at.floor()) as f32);
        *v = src[k % src.len()] * (1.0 - frac) + src[(k + 1) % src.len()] * frac;
    }
    let scale = rms / (power(seconds(&out, from, to)).sqrt() as f32);
    out.iter_mut().for_each(|v| *v = (*v * scale).clamp(-1.0, 1.0));
    out
}

/// The known echo path: a pure delay followed by a random impulse response
/// that decays exponentially (time constant 6 ms), scaled to the return loss.
fn echo_path() -> Vec<f32> {
    let mut rng = Rng(0xEC40);
    let taps = ECHO_TAIL_MS * SR / 1000;
    let mut h: Vec<f32> = (0..taps).map(|k| rng.next() * (-(k as f32) / (0.006 * SR as f32)).exp()).collect();
    let energy: f32 = h.iter().map(|v| v * v).sum();
    let gain = (10f32.powf(-ECHO_RETURN_LOSS_DB / 10.0) / energy).sqrt();
    h.iter_mut().for_each(|v| *v *= gain);
    h
}

fn convolve_delayed(x: &[f32], h: &[f32], delay: usize) -> Vec<f32> {
    let mut y = vec![0.0f32; x.len()];
    for n in delay..x.len() {
        let mut acc = 0.0f32;
        for (k, hk) in h.iter().enumerate().take(n - delay + 1) {
            acc += hk * x[n - delay - k];
        }
        y[n] = acc;
    }
    y
}

fn write_wav(dir: &str, name: &str, x: &[f32]) {
    let spec = hound::WavSpec { channels: 1, sample_rate: SR as u32, bits_per_sample: 16, sample_format: hound::SampleFormat::Int };
    let mut w = hound::WavWriter::create(format!("{dir}/{name}.wav"), spec).expect("create wav");
    for v in x {
        w.write_sample((v.clamp(-1.0, 1.0) * 32767.0) as i16).expect("write wav");
    }
    w.finalize().expect("finish wav");
}

/// One processor under test: gets the 10 ms far-end frame, then the 10 ms
/// microphone frame, and writes the processed microphone frame.
trait Engine {
    fn process(&mut self, far: &[f32], mic: &[f32], out: &mut [f32]);
    /// The echo canceller's own ERLE estimate, if it has one.
    fn own_erle(&self) -> Option<f64> {
        None
    }
}

struct Passthrough;
impl Engine for Passthrough {
    fn process(&mut self, _far: &[f32], mic: &[f32], out: &mut [f32]) {
        out.copy_from_slice(mic);
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Ns {
    Off,
    Moderate,
    High,
}

struct Sonora(sonora::AudioProcessing, Vec<f32>);
impl Sonora {
    /// `full_band`: process at 48 kHz like the C++ wrapper's default; sonora's
    /// own default is 32 kHz (nothing above 16 kHz in the output).
    fn new(aec: bool, ns: Ns, full_band: bool) -> Self {
        use sonora::config::{EchoCanceller, MaxProcessingRate, NoiseSuppression, NoiseSuppressionLevel, Pipeline};
        let config = sonora::Config {
            pipeline: Pipeline {
                maximum_internal_processing_rate: if full_band { MaxProcessingRate::Rate48kHz } else { MaxProcessingRate::Rate32kHz },
                ..Default::default()
            },
            echo_canceller: aec.then(EchoCanceller::default),
            noise_suppression: (ns != Ns::Off).then(|| NoiseSuppression {
                level: if ns == Ns::High { NoiseSuppressionLevel::High } else { NoiseSuppressionLevel::Moderate },
                ..Default::default()
            }),
            ..Default::default()
        };
        let stream = sonora::StreamConfig::new(SR as u32, 1);
        let apm = sonora::AudioProcessing::builder().config(config).capture_config(stream).render_config(stream).build();
        Sonora(apm, vec![0.0; FRAME])
    }
}
impl Engine for Sonora {
    fn process(&mut self, far: &[f32], mic: &[f32], out: &mut [f32]) {
        self.0.process_render_f32(&[far], &mut [&mut self.1[..]]).expect("render");
        self.0.process_capture_f32(&[mic], &mut [out]).expect("capture");
    }
    fn own_erle(&self) -> Option<f64> {
        self.0.statistics().echo_return_loss_enhancement
    }
}

#[cfg(feature = "cpp")]
struct Cpp(webrtc_audio_processing::Processor);
#[cfg(feature = "cpp")]
impl Cpp {
    fn new(aec: bool, ns: Ns) -> Self {
        use webrtc_audio_processing::config::{EchoCanceller, NoiseSuppression, NoiseSuppressionLevel};
        let apm = webrtc_audio_processing::Processor::new(SR as u32).expect("processor");
        apm.set_config(webrtc_audio_processing::Config {
            echo_canceller: aec.then(EchoCanceller::default),
            noise_suppression: (ns != Ns::Off).then(|| NoiseSuppression {
                level: if ns == Ns::High { NoiseSuppressionLevel::High } else { NoiseSuppressionLevel::Moderate },
                ..Default::default()
            }),
            ..Default::default()
        });
        Cpp(apm)
    }
}
#[cfg(feature = "cpp")]
impl Engine for Cpp {
    fn process(&mut self, far: &[f32], mic: &[f32], out: &mut [f32]) {
        self.0.analyze_render_frame([far]).expect("render");
        out.copy_from_slice(mic);
        self.0.process_capture_frame([out]).expect("capture");
    }
    fn own_erle(&self) -> Option<f64> {
        self.0.get_stats().echo_return_loss_enhancement
    }
}

/// RNNoise port: noise suppression only, no echo canceller.
struct RnNoise(Box<nnnoiseless::DenoiseState<'static>>, Vec<f32>, Vec<f32>);
impl Engine for RnNoise {
    fn process(&mut self, _far: &[f32], mic: &[f32], out: &mut [f32]) {
        // nnnoiseless wants floats in the 16-bit integer range.
        self.1.iter_mut().zip(mic).for_each(|(d, s)| *d = s * 32768.0);
        self.0.process_frame(&mut self.2, &self.1);
        out.iter_mut().zip(&self.2).for_each(|(d, s)| *d = s / 32768.0);
    }
}

struct Signals {
    far: Vec<f32>,
    near: Vec<f32>,
    mic_clean: Vec<f32>, // echo + near talker, noise floor -75 dBFS
    mic_noisy: Vec<f32>, // echo + near talker + noise at -40 dBFS
}

struct Run {
    out: Vec<f32>,
    own_erle: Option<f64>, // at the end of the ERLE window
    mean_us: f64,
    p99_us: f64,
    max_us: f64,
}

fn run(engine: &mut dyn Engine, far: &[f32], mic: &[f32]) -> Run {
    let mut out = vec![0.0f32; mic.len()];
    let mut times = Vec::with_capacity(mic.len() / FRAME);
    let mut own_erle = None;
    for ((far, mic), out) in far.chunks_exact(FRAME).zip(mic.chunks_exact(FRAME)).zip(out.chunks_exact_mut(FRAME)) {
        let start = Instant::now();
        engine.process(far, mic, out);
        times.push(start.elapsed().as_secs_f64() * 1e6);
        if times.len() == ERLE_WINDOW.1 * 100 {
            own_erle = engine.own_erle();
        }
    }
    let mean_us = times.iter().sum::<f64>() / times.len() as f64;
    times.sort_by(|a, b| a.partial_cmp(b).unwrap());
    Run { out, own_erle, mean_us, p99_us: times[times.len() * 99 / 100], max_us: *times.last().unwrap() }
}

/// Gain of the near talker inside `out` (dB), by projecting `out` on the known
/// near-end signal at the lag where they match best (the processor's delay).
fn near_gain_db(out: &[f32], near: &[f32], from: usize, to: usize) -> (f64, usize) {
    let (a, b) = (from * SR, to * SR);
    let reference = &near[a..b];
    let energy: f64 = reference.iter().map(|v| (*v as f64).powi(2)).sum();
    let mut best = (0.0f64, 0usize);
    for lag in 0..960 {
        let dot: f64 = reference.iter().zip(&out[a + lag..b + lag]).map(|(r, o)| *r as f64 * *o as f64).sum();
        if dot.abs() > best.0.abs() {
            best = (dot, lag);
        }
    }
    (20.0 * (best.0.abs() / energy).max(1e-15).log10(), best.1)
}

fn main() {
    let dir = std::env::args().nth(1).unwrap_or_else(|| "out".to_owned());
    std::fs::create_dir_all(&dir).expect("output dir");

    let (far_wav, near_wav) = (std::env::args().nth(2), std::env::args().nth(3));
    // Far end about -18 dBFS RMS, near talker about -24 dBFS RMS.
    let far = match &far_wav {
        Some(path) => speech(path, FAR_START, DOUBLE_START + 8, 0.12),
        None => speechlike(0xFA4E, FAR_START, DOUBLE_START + 8, 0.12),
    };
    let near = match &near_wav {
        Some(path) => speech(path, DOUBLE_START, NEAR_ONLY_START + 4, 0.06),
        None => speechlike(0x4EA4, DOUBLE_START, NEAR_ONLY_START + 4, 0.06),
    };
    println!("talkers: {}", if far_wav.is_some() { "speech WAV files" } else { "synthetic noise bursts" });
    let echo = convolve_delayed(&far, &echo_path(), ECHO_DELAY_MS * SR / 1000);
    // Self-check: the generated echo has about the stated return loss. The path
    // is scaled for a white signal, so a coloured talker lands a little off.
    let erl = db(power(&far) / power(&echo));
    assert!((erl - ECHO_RETURN_LOSS_DB as f64).abs() < 3.0, "echo return loss is {erl:.2} dB");
    let mut rng = Rng(0x4015E);
    let noise: Vec<f32> = (0..END * SR).map(|_| rng.next()).collect(); // uniform white, RMS 1/sqrt(3)
    let mic = |noise_rms: f32| -> Vec<f32> {
        let g = noise_rms * 3f32.sqrt();
        (0..END * SR).map(|i| echo[i] + near[i] + noise[i] * g).collect()
    };
    let s = Signals { mic_clean: mic(10f32.powf(-75.0 / 20.0)), mic_noisy: mic(0.01), far, near };
    write_wav(&dir, "far", &s.far);
    write_wav(&dir, "near_talker", &s.near);
    write_wav(&dir, "mic_clean", &s.mic_clean);
    write_wav(&dir, "mic_noisy", &s.mic_noisy);

    println!("far end {:.1} dBFS RMS, echo return loss {erl:.2} dB, echo delay {ECHO_DELAY_MS} ms + {ECHO_TAIL_MS} ms tail, noise -40.0 dBFS (noisy) / -75 dBFS (clean)", db(power(seconds(&s.far, FAR_START, DOUBLE_START))));
    println!("timeline: {FAR_START}-{DOUBLE_START} s far only, {DOUBLE_START}-{NEAR_ONLY_START} s double talk, {NEAR_ONLY_START}-{NOISE_ONLY_START} s near only, {NOISE_ONLY_START}-{END} s noise only");
    println!("ERLE window {}-{} s, noise window {}-{} s\n", ERLE_WINDOW.0, ERLE_WINDOW.1, NS_WINDOW.0, NS_WINDOW.1);
    println!("| engine | config | mic | ERLE dB | own ERLE estimate dB | near talker, double talk dB | near talker, alone dB | near alone, power dB | noise reduction dB | CPU mean us | p99 us | max us | % of one core |");
    println!("|---|---|---|---|---|---|---|---|---|---|---|---|---|");

    let mut curves: Vec<(String, Vec<f64>)> = vec![];
    let mut report = |engine: &str, config: &str, mic_name: &str, e: &mut dyn Engine| {
        let mic = if mic_name == "clean" { &s.mic_clean } else { &s.mic_noisy };
        let r = run(e, &s.far, mic);
        let erle = db(power(seconds(mic, ERLE_WINDOW.0, ERLE_WINDOW.1)) / power(seconds(&r.out, ERLE_WINDOW.0, ERLE_WINDOW.1)));
        let (double, _) = near_gain_db(&r.out, &s.near, DOUBLE_START, NEAR_ONLY_START);
        let (alone, lag) = near_gain_db(&r.out, &s.near, NEAR_ONLY_START, NOISE_ONLY_START);
        // Power of the whole near-only segment; on the noisy microphone the noise is part of it.
        let alone_power = db(power(seconds(&r.out, NEAR_ONLY_START, NOISE_ONLY_START)) / power(seconds(mic, NEAR_ONLY_START, NOISE_ONLY_START)));
        let own = r.own_erle.map_or("-".to_owned(), |v| format!("{v:.1}"));
        let ns = db(power(seconds(mic, NS_WINDOW.0, NS_WINDOW.1)) / power(seconds(&r.out, NS_WINDOW.0, NS_WINDOW.1)));
        println!(
            "| {engine} | {config} | {mic_name} | {erle:.1} | {own} | {double:.1} | {alone:.1} | {alone_power:.1} | {ns:.1} | {:.0} | {:.0} | {:.0} | {:.2} |",
            r.mean_us, r.p99_us, r.max_us, r.mean_us / 100.0
        );
        let name = format!("{engine} {config} ({mic_name}, delay {:.1} ms)", lag as f64 * 1000.0 / SR as f64);
        curves.push((name, (FAR_START..DOUBLE_START).map(|t| db(power(seconds(mic, t, t + 1)) / power(seconds(&r.out, t, t + 1)))).collect()));
        write_wav(&dir, &format!("out_{engine}_{}_{mic_name}", config.replace([' ', '+'], "")), &r.out);
    };

    report("none", "passthrough", "noisy", &mut Passthrough);
    for (name, aec, ns, mic) in [
        ("AEC", true, Ns::Off, "clean"),
        ("AEC", true, Ns::Off, "noisy"),
        ("AEC + NS moderate", true, Ns::Moderate, "noisy"),
        ("AEC + NS high", true, Ns::High, "noisy"),
        ("NS moderate", false, Ns::Moderate, "noisy"),
        ("NS high", false, Ns::High, "noisy"),
    ] {
        report("sonora", name, mic, &mut Sonora::new(aec, ns, true));
        #[cfg(feature = "cpp")]
        report("webrtc-cpp", name, mic, &mut Cpp::new(aec, ns));
    }
    report("sonora", "AEC + NS moderate 32 kHz", "noisy", &mut Sonora::new(true, Ns::Moderate, false));
    report("nnnoiseless", "NS", "noisy", &mut RnNoise(nnnoiseless::DenoiseState::new(), vec![0.0; FRAME], vec![0.0; FRAME]));

    println!("\nERLE per second while only the far end talks (second {FAR_START} to {}), dB:", DOUBLE_START - 1);
    for (name, curve) in curves.iter().filter(|(name, _)| name.contains("AEC")) {
        println!("- {name}: {}", curve.iter().map(|v| format!("{v:.0}")).collect::<Vec<_>>().join(" "));
    }
}
