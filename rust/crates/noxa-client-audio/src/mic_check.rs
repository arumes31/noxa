//! Microphone check of the settings page (port of `mic-check.js`): live
//! level, hearing yourself, a five-second recording to play back, and the
//! threshold calibration. Independent of any running voice session.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use noxa_client_win32::wasapi::AudioError;

use crate::devices::{Capture, Devices, Render, Wasapi};
use crate::processing::MicProcessor;
use crate::{BLOCK, CaptureSettings, SAMPLE_RATE, current_device_id};

const RECORDING: Duration = Duration::from_secs(5);
const CALIBRATION: Duration = Duration::from_secs(10);
const TICK: Duration = Duration::from_millis(50);
const PEAK_HOLD: Duration = Duration::from_millis(1200);
/// Samples per level measurement, the original analyser's window.
const WINDOW: usize = 2048;
/// Hearing yourself is delayed by 150 ms.
const LOOPBACK_DELAY: usize = SAMPLE_RATE as usize * 150 / 1000;
pub(crate) const WAIT_MS: u32 = 50;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MicCheckMode {
    /// Level meter until stopped, optionally with loopback.
    Test,
    /// Records five seconds.
    Record,
    /// Five seconds of silence, then five of speech.
    Calibration,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LevelQuality {
    Clipping,
    Silent,
    Quiet,
    Good,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MicLevel {
    pub rms: f32,
    /// Mean amplitude, the measure of the voice activation threshold.
    pub mean: f32,
    pub peak: f32,
    /// `mean` in dB, at least -60.
    pub db: f32,
    /// Loudest peak of the last 1.2 seconds in dB.
    pub held_peak_db: f32,
    pub quality: LevelQuality,
}

/// Result of the calibration; `suggested` is on the 1..100 threshold scale.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Calibration {
    pub floor: f32,
    pub voice: f32,
    pub suggested: f64,
    /// Whether speech stood out enough for the suggestion to work.
    pub valid: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub enum MicCheckEvent {
    /// The microphone that was opened.
    Started {
        device: String,
    },
    Level(MicLevel),
    /// Seconds left; `speech` marks the second half of a calibration.
    Countdown {
        seconds: u64,
        speech: bool,
    },
    Calibrated(Calibration),
    /// A recording is ready for [`MicCheck::play_recording`].
    Recorded,
    MicrophoneFailed(AudioError),
    OutputFailed(AudioError),
    PlaybackFinished,
    /// The check ended by itself or by [`MicCheck::stop`].
    Stopped,
}

fn decibels(value: f32) -> f32 {
    (20.0 * value.max(0.001).log10()).max(-60.0)
}

pub fn measure_mic(samples: &[f32]) -> MicLevel {
    let count = samples.len().max(1) as f32;
    let rms = crate::dsp::rms(samples);
    let mean = samples.iter().map(|s| s.abs()).sum::<f32>() / count;
    let peak = samples.iter().fold(0.0f32, |m, s| m.max(s.abs()));
    let quality = if peak >= 0.98 {
        LevelQuality::Clipping
    } else if rms < 0.001 {
        LevelQuality::Silent
    } else if rms < 0.025 {
        LevelQuality::Quiet
    } else {
        LevelQuality::Good
    };
    MicLevel {
        rms,
        mean,
        peak,
        db: decibels(mean),
        held_peak_db: decibels(peak),
        quality,
    }
}

/// Suggests a threshold between the background and speech levels.
pub fn recommend_threshold(ambient: &[f32], speech: &[f32]) -> Calibration {
    let percentile = |values: &[f32], position: f64| {
        let mut sorted = values.to_vec();
        sorted.sort_by(f32::total_cmp);
        let index = (sorted.len().saturating_sub(1) as f64 * position) as usize;
        sorted.get(index).copied().unwrap_or(0.0)
    };
    let floor = percentile(ambient, 0.9);
    let voice = percentile(speech, 0.75);
    let level = 0.002f32
        .max(floor * 1.5)
        .max(floor + (voice - floor) * 0.25);
    // Rounded up on the 0.1% grid of the manual control.
    let suggested = ((f64::from(level) / 0.2 * 1000.0).ceil() / 10.0).clamp(1.0, 100.0);
    Calibration {
        floor,
        voice,
        suggested,
        valid: voice > 0.005f32.max(floor * 2.0) && suggested * 0.002 < f64::from(voice),
    }
}

type OnEvent = Arc<dyn Fn(MicCheckEvent) + Send + Sync>;

/// A thread that ends when told to or when this is dropped.
pub(crate) struct Worker {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Worker {
    pub(crate) fn start(run: impl FnOnce(&AtomicBool) + Send + 'static) -> Result<Self, String> {
        let stop = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&stop);
        let thread = std::thread::Builder::new()
            .name("noxa-mic-check".to_owned())
            .spawn(move || run(&flag))
            .map_err(|e| format!("start audio thread: {e}"))?;
        Ok(Self {
            stop,
            thread: Some(thread),
        })
    }

    fn running(&self) -> bool {
        self.thread.as_ref().is_some_and(|t| !t.is_finished())
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take()
            && thread.thread().id() != std::thread::current().id()
        {
            let _ = thread.join();
        }
    }
}

/// Mono samples on their way to the loopback output.
type Loopback = Arc<Mutex<VecDeque<f32>>>;

pub struct MicCheck {
    on_event: OnEvent,
    capture: Option<Worker>,
    playback: Option<Worker>,
    loopback: Loopback,
    testing: bool,
    output_device: String,
    recording: Arc<Mutex<Vec<f32>>>,
}

impl MicCheck {
    /// `on_event` runs on the check's threads and must return quickly.
    pub fn new(on_event: impl Fn(MicCheckEvent) + Send + Sync + 'static) -> Self {
        Self {
            on_event: Arc::new(on_event),
            capture: None,
            playback: None,
            loopback: Loopback::default(),
            testing: false,
            output_device: String::new(),
            recording: Arc::default(),
        }
    }

    pub fn running(&self) -> bool {
        self.capture.as_ref().is_some_and(Worker::running)
    }

    /// Starts a check with the settings' microphone and processing. Returns
    /// `false` when one is already running. Drops an earlier recording.
    pub fn start(
        &mut self,
        mode: MicCheckMode,
        settings: CaptureSettings,
        output_device: &str,
    ) -> Result<bool, String> {
        self.start_on(Wasapi, mode, settings, output_device)
    }

    pub(crate) fn start_on<D: Devices>(
        &mut self,
        devices: D,
        mode: MicCheckMode,
        settings: CaptureSettings,
        output_device: &str,
    ) -> Result<bool, String> {
        if self.running() {
            return Ok(false);
        }
        self.clear_recording();
        self.output_device = current_device_id(output_device).0.to_owned();
        self.testing = mode == MicCheckMode::Test;
        let on_event = Arc::clone(&self.on_event);
        let loopback = Arc::clone(&self.loopback);
        let recording = Arc::clone(&self.recording);
        self.capture = Some(Worker::start(move |stop| {
            let result = check(
                &devices, mode, &settings, stop, &on_event, &loopback, &recording,
            );
            // Also ends hearing yourself, which has nothing left to play.
            stop.store(true, Ordering::Relaxed);
            if let Err(error) = result {
                on_event(MicCheckEvent::MicrophoneFailed(error));
            }
            on_event(MicCheckEvent::Stopped);
        })?);
        Ok(true)
    }

    /// Turns hearing yourself on or off during a [`MicCheckMode::Test`].
    pub fn set_loopback(&mut self, enabled: bool) -> Result<(), String> {
        self.set_loopback_on(Wasapi, enabled)
    }

    fn set_loopback_on<D: Devices>(&mut self, devices: D, enabled: bool) -> Result<(), String> {
        self.playback = None;
        let Some(capture) = self.capture.as_ref().filter(|c| c.running()) else {
            return Ok(());
        };
        if !enabled || !self.testing {
            return Ok(());
        }
        let ended = Arc::clone(&capture.stop);
        let loopback = Arc::clone(&self.loopback);
        *loopback.lock().unwrap_or_else(PoisonError::into_inner) =
            VecDeque::from(vec![0.0; LOOPBACK_DELAY]);
        let on_event = Arc::clone(&self.on_event);
        let device = self.output_device.clone();
        self.playback = Some(Worker::start(move |stop| {
            let result = play(&devices, &device, stop, |out| {
                let mut queue = loopback.lock().unwrap_or_else(PoisonError::into_inner);
                for frame in out.as_chunks_mut::<2>().0 {
                    frame.fill(queue.pop_front().unwrap_or(0.0));
                }
                !ended.load(Ordering::Relaxed)
            });
            if let Err(error) = result {
                on_event(MicCheckEvent::OutputFailed(error));
            }
        })?);
        Ok(())
    }

    pub fn has_recording(&self) -> bool {
        !self
            .recording
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_empty()
    }

    /// Plays the last recording; does nothing without one.
    pub fn play_recording(&mut self, output_device: &str) -> Result<(), String> {
        self.playback = None;
        let recording = self
            .recording
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        if recording.is_empty() {
            return Ok(());
        }
        let on_event = Arc::clone(&self.on_event);
        let device = current_device_id(output_device).0.to_owned();
        self.playback = Some(Worker::start(move |stop| {
            let mut samples = recording.into_iter();
            // Half a second of silence lets the device play the end.
            let mut tail = SAMPLE_RATE as usize / 2;
            let result = play(&Wasapi, &device, stop, |out| {
                for frame in out.as_chunks_mut::<2>().0 {
                    let sample = samples.next();
                    if sample.is_none() {
                        tail = tail.saturating_sub(1);
                    }
                    frame.fill(sample.unwrap_or(0.0));
                }
                tail > 0
            });
            on_event(match result {
                Ok(()) => MicCheckEvent::PlaybackFinished,
                Err(error) => MicCheckEvent::OutputFailed(error),
            });
        })?);
        Ok(())
    }

    pub fn stop_playback(&mut self) {
        self.playback = None;
    }

    pub fn clear_recording(&mut self) {
        self.playback = None;
        self.recording
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
    }

    /// Ends the running check and any playback; keeps a finished recording.
    pub fn stop(&mut self) {
        self.playback = None;
        self.capture = None;
    }
}

/// Plays what `fill` writes until it returns `false`.
pub(crate) fn play<D: Devices>(
    devices: &D,
    device: &str,
    stop: &AtomicBool,
    mut fill: impl FnMut(&mut [f32]) -> bool,
) -> Result<(), AudioError> {
    let mut stream = devices.render(device)?;
    let mut more = true;
    while more && !stop.load(Ordering::Relaxed) {
        stream.write(WAIT_MS, |out| more = fill(out))?;
    }
    Ok(())
}

/// Runs one check to its end.
fn check<D: Devices>(
    devices: &D,
    mode: MicCheckMode,
    settings: &CaptureSettings,
    stop: &AtomicBool,
    on_event: &OnEvent,
    loopback: &Loopback,
    recording: &Mutex<Vec<f32>>,
) -> Result<(), AudioError> {
    let channels = settings.channels();
    let mut stream = devices.capture(&settings.device_id, channels as u16)?;
    on_event(MicCheckEvent::Started {
        device: stream.device().name.clone(),
    });
    let mut processor = MicProcessor::new(settings);
    let mut progress = Progress::new(mode, Instant::now());
    let mut pending = Vec::new();
    let mut window: VecDeque<f32> = VecDeque::from(vec![0.0; WINDOW]);
    let mut recorded = Vec::new();
    while !stop.load(Ordering::Relaxed) {
        stream.read(WAIT_MS, &mut pending)?;
        let size = BLOCK * channels;
        let whole = pending.len() / size * size;
        for block in pending[..whole].chunks_mut(size) {
            processor.microphone(block);
            let mono = block
                .chunks_exact(channels)
                .map(|frame| frame.iter().sum::<f32>() / channels as f32);
            window.extend(mono.clone());
            if mode == MicCheckMode::Record {
                recorded.extend(mono.clone());
            }
            let mut queue = loopback.lock().unwrap_or_else(PoisonError::into_inner);
            queue.extend(mono);
            // Without a listener, or behind a slow one, keep only the delay.
            let excess = queue.len().saturating_sub(LOOPBACK_DELAY * 2);
            if excess > 0 {
                queue.drain(..excess + LOOPBACK_DELAY);
            }
        }
        pending.drain(..whole);
        window.drain(..window.len() - WINDOW);
        let (events, done) = progress.tick(window.make_contiguous(), Instant::now());
        for event in events {
            on_event(event);
        }
        if !done {
            continue;
        }
        if mode == MicCheckMode::Record {
            if recorded.is_empty() {
                return Err(AudioError::Other("empty recording".to_owned()));
            }
            *recording.lock().unwrap_or_else(PoisonError::into_inner) = recorded;
            on_event(MicCheckEvent::Recorded);
        }
        return Ok(());
    }
    Ok(())
}

/// Timing, readings and calibration of one check.
struct Progress {
    mode: MicCheckMode,
    started: Instant,
    next_tick: Instant,
    held_peak: f32,
    held_until: Instant,
    countdown: Option<(bool, u64)>,
    ambient: Vec<f32>,
    speech: Vec<f32>,
}

impl Progress {
    fn new(mode: MicCheckMode, now: Instant) -> Self {
        Self {
            mode,
            started: now,
            next_tick: now,
            held_peak: 0.0,
            held_until: now,
            countdown: None,
            ambient: Vec::new(),
            speech: Vec::new(),
        }
    }

    /// Returns what to report and whether the check is complete.
    fn tick(&mut self, window: &[f32], now: Instant) -> (Vec<MicCheckEvent>, bool) {
        if now < self.next_tick {
            return (Vec::new(), false);
        }
        self.next_tick = now + TICK;
        let level = measure_mic(window);
        if level.peak >= self.held_peak || now >= self.held_until {
            self.held_peak = level.peak;
            self.held_until = now + PEAK_HOLD;
        }
        let quality = if self.held_peak >= 0.98 {
            LevelQuality::Clipping
        } else {
            level.quality
        };
        let mut events = vec![MicCheckEvent::Level(MicLevel {
            quality,
            held_peak_db: decibels(self.held_peak),
            ..level
        })];
        if self.mode == MicCheckMode::Test {
            return (events, false);
        }
        let elapsed = now.saturating_duration_since(self.started);
        let calibrating = self.mode == MicCheckMode::Calibration;
        let speech = calibrating && elapsed >= CALIBRATION / 2;
        let end = if speech { CALIBRATION } else { RECORDING };
        let seconds = end.saturating_sub(elapsed).as_millis().div_ceil(1000) as u64;
        if self.countdown != Some((speech, seconds)) {
            self.countdown = Some((speech, seconds));
            events.push(MicCheckEvent::Countdown { seconds, speech });
        }
        if !calibrating {
            return (events, elapsed >= RECORDING);
        }
        if speech {
            self.speech.push(level.mean);
        } else {
            self.ambient.push(level.mean);
        }
        let done = elapsed >= CALIBRATION;
        if done {
            events.push(MicCheckEvent::Calibrated(recommend_threshold(
                &self.ambient,
                &self.speech,
            )));
        }
        (events, done)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::devices::fake::{FakeDevices, world};

    #[test]
    fn levels_are_rated_like_the_original() {
        for (amplitude, quality) in [
            (0.0, LevelQuality::Silent),
            (0.01, LevelQuality::Quiet),
            (0.2, LevelQuality::Good),
            (0.99, LevelQuality::Clipping),
        ] {
            assert_eq!(measure_mic(&[amplitude; 100]).quality, quality);
        }
        let level = measure_mic(&[0.1, -0.1]);
        assert!((level.db + 20.0).abs() < 1e-3);
        assert_eq!(measure_mic(&[]).db, -60.0);
    }

    #[test]
    fn threshold_lies_between_background_and_speech() {
        let good = recommend_threshold(&[0.01; 50], &[0.09; 50]);
        assert!(good.valid);
        let suggested = good.suggested;
        assert!(
            (15.0..=15.1).contains(&suggested),
            "0.01 + a quarter of 0.08: {suggested}"
        );
        assert!(!recommend_threshold(&[0.05; 50], &[0.06; 50]).valid);
        assert!(!recommend_threshold(&[], &[]).valid);
    }

    #[test]
    fn calibration_counts_down_and_measures_both_halves() {
        let start = Instant::now();
        let mut progress = Progress::new(MicCheckMode::Calibration, start);
        let mut countdown = Vec::new();
        for step in 0..=200u32 {
            let now = start + TICK * step;
            let value = if step < 100 { 0.01 } else { 0.09 };
            let (events, done) = progress.tick(&[value; WINDOW], now);
            assert_eq!(done, step == 200);
            for event in events {
                match event {
                    MicCheckEvent::Countdown { seconds, speech } => {
                        countdown.push((speech, seconds));
                    }
                    MicCheckEvent::Calibrated(result) => assert!(result.valid),
                    _ => {}
                }
            }
        }
        let expected: Vec<(bool, u64)> = [5, 4, 3, 2, 1]
            .map(|s| (false, s))
            .into_iter()
            .chain([5, 4, 3, 2, 1, 0].map(|s| (true, s)))
            .collect();
        assert_eq!(countdown, expected);
    }

    #[test]
    fn losing_the_microphone_ends_hearing_yourself() {
        let devices = FakeDevices(Arc::new(Mutex::new(world(&["m"], &["s"]))));
        let (send, events) = std::sync::mpsc::channel();
        let mut check = MicCheck::new(move |event| {
            let _ = send.send(event);
        });
        let settings = CaptureSettings::default();
        check
            .start_on(devices.clone(), MicCheckMode::Test, settings, "")
            .unwrap();
        check.set_loopback_on(devices.clone(), true).unwrap();
        let end = Instant::now() + Duration::from_secs(10);
        while devices.0.lock().unwrap().playing != "s" {
            assert!(Instant::now() < end, "loopback never played");
            std::thread::sleep(Duration::from_millis(5));
        }
        devices.0.lock().unwrap().microphones.clear();
        while events.recv_timeout(Duration::from_secs(10)).unwrap() != MicCheckEvent::Stopped {}
        while check.playback.as_ref().is_some_and(Worker::running) {
            assert!(Instant::now() < end, "loopback still playing");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn a_missing_microphone_is_reported() {
        let (send, events) = std::sync::mpsc::channel();
        let mut check = MicCheck::new(move |event| {
            let _ = send.send(event);
        });
        let settings = CaptureSettings {
            device_id: "no such device".into(),
            ..CaptureSettings::default()
        };
        check.start(MicCheckMode::Test, settings, "").unwrap();
        let wait = Duration::from_secs(10);
        assert!(matches!(
            events.recv_timeout(wait),
            Ok(MicCheckEvent::MicrophoneFailed(_))
        ));
        assert_eq!(events.recv_timeout(wait), Ok(MicCheckEvent::Stopped));
    }
}
