//! The running audio engine: one capture thread, one playback thread.

use std::collections::{HashMap, HashSet};
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use noxa_client_win32::OpusLibrary;
use noxa_client_win32::opus_voice::{FRAME_SAMPLES, VoiceEncoder, VoiceEncoderConfig};
use noxa_client_win32::wasapi::{
    AudioError, COMMUNICATIONS_DEVICE, CaptureStream, DEFAULT_DEVICE, RenderStream,
};

use crate::dsp::rms;
use crate::gate::{
    ActivationMode, PushToTalk, VAD_RELEASE_MS, VoiceGate, mean_level, vad_threshold,
};
use crate::jitter::JitterStats;
use crate::mixer::{Mixer, SourceInfo};
use crate::processing::MicProcessor;
use crate::spatial::{Listener, Position};
use crate::{BLOCK, CaptureSettings, ChannelAudio, PlaybackSettings};

/// Expected loss the encoder protects against until the receivers report.
const DEFAULT_PACKET_LOSS: u8 = 5;
/// How often a lost output or a changed default device is looked for.
const DEVICE_POLL: Duration = Duration::from_secs(1);
/// Longest wait for a device period; the threads react to changes this fast.
const DEVICE_WAIT_MS: u32 = 50;
/// Playback blocks queued for the echo canceller (200 ms).
const REFERENCE_BLOCKS: usize = 20;
/// Level samples (one per 100 ms) above the threshold that count as talking.
const TALKING_SAMPLES: u32 = 10;

type Block = Box<[f32; BLOCK * 2]>;

/// One 20 ms Opus packet from the microphone. Packets keep coming while muted
/// or silent (they then carry silence), as WebRTC senders do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncodedPacket {
    pub payload: Vec<u8>,
    /// 48 kHz RTP timestamp, starting at 0; add the stream's random offset.
    pub timestamp: u32,
    pub speaking: bool,
    /// RFC 6464 audio level: 0 is loudest, 127 is silence.
    pub level: u8,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum MicState {
    #[default]
    Starting,
    Ready {
        device: String,
    },
    /// No microphone, or the chosen one is not there.
    Missing,
    /// Blocked by the Windows privacy settings.
    Denied,
    /// The microphone was unplugged, or the default device changed. Capture
    /// never moves to another microphone by itself: offer
    /// [`AudioEngine::retry_microphone`].
    Disconnected {
        device: String,
    },
    Failed(String),
}

/// Live microphone readings for meters and hints.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct MicStatus {
    pub state: MicState,
    /// Mean amplitude after processing, the measure of the VAD threshold.
    pub level: f32,
    /// The level meter's fill, 0.0 to 1.0.
    pub meter: f32,
    /// Whether voice is being sent.
    pub speaking: bool,
    /// Talking for over a second while muted or with push-to-talk released.
    pub talking_while_blocked: bool,
    /// Talking for over a second, sent or not (for the empty-channel hint).
    pub talking: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AudioEvent {
    Microphone(MicState),
    /// A new microphone could not be opened; the previous one keeps running.
    MicrophoneSwitchFailed(AudioError),
    /// Voice started or stopped being sent.
    Speaking(bool),
    /// The chosen output could not be opened; the default one plays instead.
    OutputUnavailable(AudioError),
    /// The chosen output was unplugged. Playback resumes when it returns or
    /// another one is chosen.
    OutputDisconnected {
        device: String,
    },
}

struct Controls {
    capture: CaptureSettings,
    packet_loss: u8,
    playback_device: String,
    muted: bool,
    deafened: bool,
    silenced: bool,
    ptt: PushToTalk,
    retry: bool,
    stop: bool,
}

impl Controls {
    /// Whether the microphone must not be heard right now.
    fn blocked(&self, now: Instant) -> bool {
        self.muted
            || self.deafened
            || self.silenced
            || (self.capture.mode == ActivationMode::PushToTalk && !self.ptt.active(now))
    }
}

struct Shared {
    controls: Mutex<Controls>,
    changed: Condvar,
    mixer: Mutex<Mixer>,
    status: Mutex<MicStatus>,
    /// Never called with a lock held.
    on_event: Box<dyn Fn(AudioEvent) + Send + Sync>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Voice capture and playback for one voice session. Dropping it stops both.
pub struct AudioEngine {
    shared: Arc<Shared>,
    threads: Vec<JoinHandle<()>>,
}

impl AudioEngine {
    /// Opens the devices in the background; a missing microphone or speaker
    /// is reported through `on_event` and does not stop the other direction.
    /// Both callbacks run on audio threads and must return quickly.
    pub fn start(
        opus: Arc<OpusLibrary>,
        capture: CaptureSettings,
        playback: PlaybackSettings,
        on_packet: impl FnMut(EncodedPacket) + Send + 'static,
        on_event: impl Fn(AudioEvent) + Send + Sync + 'static,
    ) -> Result<Self, String> {
        let encoder = VoiceEncoder::new(
            Arc::clone(&opus),
            encoder_config(capture.channel, DEFAULT_PACKET_LOSS),
        )?;
        let shared = Arc::new(Shared {
            controls: Mutex::new(Controls {
                capture: capture.clone(),
                packet_loss: DEFAULT_PACKET_LOSS,
                playback_device: playback.device_id.clone(),
                muted: false,
                deafened: false,
                silenced: false,
                ptt: PushToTalk::default(),
                retry: false,
                stop: false,
            }),
            changed: Condvar::new(),
            mixer: Mutex::new(Mixer::new(Arc::clone(&opus), playback)),
            status: Mutex::new(MicStatus::default()),
            on_event: Box::new(on_event),
        });
        let mut engine = Self {
            shared: Arc::clone(&shared),
            threads: Vec::new(),
        };
        let (reference, played) = sync_channel(REFERENCE_BLOCKS);
        let microphone = Microphone {
            shared: Arc::clone(&shared),
            opus,
            pipeline: MicPipeline::new(&capture),
            active: capture,
            encoder,
            played,
            on_packet: Box::new(on_packet),
        };
        // A failed spawn drops `engine`, which stops the first thread.
        for (name, run) in [
            (
                "noxa-capture",
                Box::new(move || microphone.run()) as Box<dyn FnOnce() + Send>,
            ),
            (
                "noxa-playback",
                Box::new(move || playback_loop(&shared, &reference)),
            ),
        ] {
            engine.threads.push(
                std::thread::Builder::new()
                    .name(name.to_owned())
                    .spawn(run)
                    .map_err(|e| format!("start audio thread: {e}"))?,
            );
        }
        Ok(engine)
    }

    fn control(&self, change: impl FnOnce(&mut Controls)) {
        change(&mut lock(&self.shared.controls));
        self.shared.changed.notify_all();
    }

    /// Applies new microphone settings, reopening the device only if needed.
    pub fn set_capture(&self, settings: CaptureSettings) {
        self.control(|c| c.capture = settings);
    }

    pub fn set_playback(&self, settings: PlaybackSettings) {
        self.control(|c| c.playback_device.clone_from(&settings.device_id));
        lock(&self.shared.mixer).set_settings(settings);
    }

    pub fn set_muted(&self, muted: bool) {
        self.control(|c| c.muted = muted);
    }

    /// Silences the output and the microphone.
    pub fn set_deafened(&self, deafened: bool) {
        self.control(|c| c.deafened = deafened);
        self.apply_output_mute();
    }

    /// Silences both directions while another device takes over the session.
    pub fn set_silenced(&self, silenced: bool) {
        self.control(|c| c.silenced = silenced);
        self.apply_output_mute();
    }

    fn apply_output_mute(&self) {
        let muted = {
            let controls = lock(&self.shared.controls);
            controls.deafened || controls.silenced
        };
        lock(&self.shared.mixer).set_deafened(muted);
    }

    /// Push-to-talk key down or up. The release delay is applied here.
    pub fn set_ptt(&self, down: bool) {
        self.control(|c| c.ptt.set(down, c.capture.ptt_release_delay, Instant::now()));
    }

    /// Opens the microphone again after it was lost, missing or denied.
    pub fn retry_microphone(&self) {
        self.control(|c| c.retry = true);
    }

    /// Packet loss the receivers report (RTCP), in percent.
    pub fn set_packet_loss(&self, percent: u8) {
        self.control(|c| c.packet_loss = percent.min(100));
    }

    pub fn mic_status(&self) -> MicStatus {
        lock(&self.shared.status).clone()
    }

    /// Adds a remote audio track, or updates who it belongs to.
    pub fn set_source(&self, id: &str, info: SourceInfo) -> Result<(), String> {
        lock(&self.shared.mixer).set_source(id, info, Instant::now())
    }

    pub fn remove_source(&self, id: &str) {
        lock(&self.shared.mixer).remove_source(id);
    }

    /// Forgets all sources, positions and ducking (leaving the channel).
    pub fn clear_sources(&self) {
        lock(&self.shared.mixer).clear_sources();
    }

    /// Hands over one decrypted Opus packet. Packets of sources that were not
    /// added are dropped.
    pub fn push_packet(&self, id: &str, sequence: u16, timestamp: u32, payload: &[u8]) {
        lock(&self.shared.mixer).push(id, sequence, timestamp, payload, Instant::now());
    }

    /// Live RMS level (0.0 to 1.0) of every source before its volume.
    pub fn source_levels(&self) -> Vec<(String, f32)> {
        lock(&self.shared.mixer).levels()
    }

    pub fn source_stats(&self, id: &str) -> Option<JitterStats> {
        lock(&self.shared.mixer).stats(id)
    }

    /// Lowers everyone but the `exempt` user IDs while another priority
    /// speaker talks. Ending it takes effect after half a second.
    pub fn set_ducking(&self, active: bool, exempt: impl IntoIterator<Item = String>) {
        let exempt: HashSet<String> = exempt.into_iter().collect();
        lock(&self.shared.mixer).set_ducking(active, exempt, Instant::now());
    }

    /// Extra 0.0 to 1.0 factors for shared-screen sound, by client ID.
    pub fn set_stage_gains(&self, gains: HashMap<String, f32>) {
        lock(&self.shared.mixer).set_stage_gains(gains);
    }

    /// The local player's position; valid for three seconds.
    pub fn set_listener(&self, listener: Option<Listener>) {
        lock(&self.shared.mixer).set_listener(listener, Instant::now());
    }

    /// Another player's position; valid for three seconds.
    pub fn set_position(&self, client_id: &str, position: Position) {
        lock(&self.shared.mixer).set_position(client_id, position, Instant::now());
    }
}

impl Drop for AudioEngine {
    fn drop(&mut self) {
        self.control(|c| c.stop = true);
        for thread in self.threads.drain(..) {
            if thread.thread().id() != std::thread::current().id() {
                let _ = thread.join();
            }
        }
    }
}

fn encoder_config(channel: ChannelAudio, packet_loss: u8) -> VoiceEncoderConfig {
    VoiceEncoderConfig {
        packet_loss,
        bitrate: channel.bitrate,
        fec: channel.fec,
        dtx: channel.dtx,
        stereo: channel.music,
    }
}

/// Everything between a captured block and the encoder, without devices.
struct MicPipeline {
    processor: MicProcessor,
    gate: VoiceGate,
    channels: usize,
    frame: Vec<f32>,
    frame_spoke: bool,
    timestamp: u32,
    status: MicStatus,
    blocks: u32,
    talking: u32,
    blocked_talking: u32,
    /// Blocks an open microphone still counts as speaking.
    hold: u32,
}

/// One finished 20 ms frame.
struct Frame {
    pcm: Vec<f32>,
    timestamp: u32,
    speaking: bool,
}

impl MicPipeline {
    fn new(settings: &CaptureSettings) -> Self {
        let channels = settings.channels();
        Self {
            processor: MicProcessor::new(settings),
            gate: VoiceGate::new(channels),
            channels,
            frame: Vec::new(),
            frame_spoke: false,
            timestamp: 0,
            status: MicStatus::default(),
            blocks: 0,
            talking: 0,
            blocked_talking: 0,
            hold: 0,
        }
    }

    /// Rebuilds the processing for new settings; RTP time goes on.
    fn reconfigure(&mut self, settings: &CaptureSettings) {
        *self = Self {
            timestamp: self.timestamp,
            ..Self::new(settings)
        };
    }

    /// Moves RTP time forward over a pause in capture.
    fn skip(&mut self, pause: Duration) {
        let frames = (pause.as_millis() / 20) as u32;
        self.frame.clear();
        self.timestamp = self
            .timestamp
            .wrapping_add(frames.wrapping_mul(FRAME_SAMPLES as u32));
    }

    /// Processes 10 ms; returns a frame after every second block.
    fn block(
        &mut self,
        samples: &mut [f32],
        mode: ActivationMode,
        blocked: bool,
        threshold: f32,
    ) -> Option<Frame> {
        self.processor.microphone(samples);
        let level = mean_level(samples, self.channels);
        self.gate.configure(mode, blocked, threshold);
        self.gate.process(samples);

        let loud = level > threshold;
        self.hold = match (blocked, loud) {
            (true, _) => 0,
            (false, true) => (VAD_RELEASE_MS / 10) as u32,
            (false, false) => self.hold.saturating_sub(1),
        };
        let speaking = !blocked
            && match mode {
                ActivationMode::PushToTalk => true,
                ActivationMode::VoiceActivation => self.gate.active(),
                ActivationMode::Continuous => self.hold > 0,
            };
        self.blocks += 1;
        if self.blocks.is_multiple_of(10) {
            let count = |streak: u32, on: bool| if on { streak + 1 } else { 0 };
            self.talking = count(self.talking, loud);
            self.blocked_talking = count(self.blocked_talking, loud && !speaking);
        }
        self.status = MicStatus {
            state: MicState::Starting, // the capture thread owns the state
            level,
            meter: (level * 5.0).min(1.0),
            speaking,
            talking_while_blocked: self.blocked_talking > TALKING_SAMPLES,
            talking: self.talking > TALKING_SAMPLES,
        };

        if blocked {
            // Muting also silences the half frame waiting for its second half.
            self.frame.fill(0.0);
            self.frame_spoke = false;
        }
        self.frame.extend_from_slice(samples);
        self.frame_spoke |= speaking;
        if self.frame.len() < FRAME_SAMPLES * self.channels {
            return None;
        }
        let frame = Frame {
            pcm: std::mem::take(&mut self.frame),
            timestamp: self.timestamp,
            speaking: std::mem::take(&mut self.frame_spoke),
        };
        self.timestamp = self.timestamp.wrapping_add(FRAME_SAMPLES as u32);
        Some(frame)
    }
}

/// RFC 6464 level of a frame.
fn audio_level(pcm: &[f32]) -> u8 {
    let level = rms(pcm);
    if level <= 0.0 {
        return 127;
    }
    (-20.0 * level.log10()).round().clamp(0.0, 127.0) as u8
}

/// The capture thread.
struct Microphone {
    shared: Arc<Shared>,
    opus: Arc<OpusLibrary>,
    pipeline: MicPipeline,
    /// The settings the open device and the pipeline run with.
    active: CaptureSettings,
    encoder: VoiceEncoder,
    played: Receiver<Block>,
    on_packet: Box<dyn FnMut(EncodedPacket) + Send>,
}

impl Microphone {
    fn run(mut self) {
        let mut stream = self.open_first();
        let mut requested = self.active.clone();
        let mut last_audio = Instant::now();
        let mut last_poll = Instant::now();
        let mut pending = Vec::new();
        loop {
            let (wanted, packet_loss, retry) = {
                let mut controls = lock(&self.shared.controls);
                if controls.stop {
                    return;
                }
                (
                    controls.capture.clone(),
                    controls.packet_loss,
                    std::mem::take(&mut controls.retry),
                )
            };
            if wanted != requested {
                requested = wanted.clone();
                stream = self.apply(wanted, stream);
                pending.clear();
            } else if retry && stream.is_none() {
                self.active = wanted;
                self.pipeline.reconfigure(&self.active);
                stream = self.open_first();
            }
            self.update_encoder(packet_loss);

            let Some(open) = &mut stream else {
                while self.played.try_recv().is_ok() {}
                let controls = lock(&self.shared.controls);
                if !controls.stop && !controls.retry && controls.capture == requested {
                    let _ = self
                        .shared
                        .changed
                        .wait_timeout(controls, Duration::from_millis(100));
                }
                continue;
            };
            let mut result = open.read(DEVICE_WAIT_MS, &mut pending).map(|_| ());
            if result.is_ok() && last_poll.elapsed() >= DEVICE_POLL {
                last_poll = Instant::now();
                if open.device_replaced() {
                    result = Err(AudioError::Disconnected);
                }
            }
            if let Err(error) = result {
                pending.clear();
                stream = self.recover(open.device().id.clone(), open.device().name.clone(), error);
                continue;
            }
            let size = BLOCK * self.pipeline.channels;
            if pending.len() < size {
                continue;
            }
            let captured = pending.len() / size * 10;
            let pause = last_audio
                .elapsed()
                .saturating_sub(Duration::from_millis(captured as u64));
            if pause > Duration::from_millis(200) {
                self.pipeline.skip(pause);
            }
            last_audio = Instant::now();
            for block in self.played.try_iter() {
                self.pipeline.processor.playback(&block[..]);
            }
            let whole = pending.len() / size * size;
            for block in pending[..whole].chunks_mut(size) {
                self.send(block);
            }
            pending.drain(..whole);
        }
    }

    fn open(&self, settings: &CaptureSettings) -> Result<CaptureStream, AudioError> {
        CaptureStream::open(&settings.device_id, settings.channels() as u16)
    }

    /// Opens the microphone when none is running and reports the outcome.
    fn open_first(&mut self) -> Option<CaptureStream> {
        match self.open(&self.active) {
            Ok(stream) => {
                self.set_state(MicState::Ready {
                    device: stream.device().name.clone(),
                });
                Some(stream)
            }
            Err(error) => {
                self.set_state(match error {
                    AudioError::NotFound => MicState::Missing,
                    AudioError::Denied => MicState::Denied,
                    other => MicState::Failed(other.to_string()),
                });
                None
            }
        }
    }

    /// Switches to new settings. If their device cannot be opened, the
    /// running one is kept.
    fn apply(
        &mut self,
        mut wanted: CaptureSettings,
        stream: Option<CaptureStream>,
    ) -> Option<CaptureStream> {
        let reopen = wanted.device_id != self.active.device_id
            || wanted.channels() != self.active.channels();
        let mut stream = stream;
        if stream.is_some() && reopen {
            match self.open(&wanted) {
                Ok(next) => {
                    self.set_state(MicState::Ready {
                        device: next.device().name.clone(),
                    });
                    stream = Some(next);
                }
                Err(error) => {
                    wanted.device_id.clone_from(&self.active.device_id);
                    wanted.channel.music = self.active.channel.music;
                    (self.shared.on_event)(AudioEvent::MicrophoneSwitchFailed(error));
                }
            }
        }
        let same_processing = CaptureSettings {
            mode: self.active.mode,
            vad_threshold: self.active.vad_threshold,
            ptt_release_delay: self.active.ptt_release_delay,
            channel: ChannelAudio {
                music: wanted.channel.music,
                ..self.active.channel
            },
            ..wanted.clone()
        } == self.active;
        self.active = wanted;
        if !same_processing {
            self.pipeline.reconfigure(&self.active);
        }
        if stream.is_none() && reopen {
            // The user chose another microphone after losing the old one.
            stream = self.open_first();
        }
        stream
    }

    fn update_encoder(&mut self, packet_loss: u8) {
        let config = encoder_config(self.active.channel, packet_loss);
        if config == self.encoder.config() {
            return;
        }
        match VoiceEncoder::new(Arc::clone(&self.opus), config) {
            Ok(encoder) => self.encoder = encoder,
            Err(error) => tracing::warn!(%error, "voice encoder settings not applied"),
        }
    }

    /// After a device error: the same microphone may only have been
    /// reconfigured, so try exactly that one again. Never another one.
    fn recover(&mut self, id: String, name: String, error: AudioError) -> Option<CaptureStream> {
        tracing::info!(%error, "microphone stream ended");
        if let Ok(stream) = self.open(&self.active)
            && stream.device().id == id
        {
            return Some(stream);
        }
        lock(&self.shared.controls).ptt.reset();
        self.pipeline.reconfigure(&self.active);
        self.publish(MicStatus::default());
        self.set_state(MicState::Disconnected { device: name });
        None
    }

    fn set_state(&self, state: MicState) {
        lock(&self.shared.status).state = state.clone();
        (self.shared.on_event)(AudioEvent::Microphone(state));
    }

    /// Stores new readings and reports a change of the speaking state.
    fn publish(&self, status: MicStatus) {
        let changed = {
            let mut current = lock(&self.shared.status);
            let changed = current.speaking != status.speaking;
            *current = MicStatus {
                state: current.state.clone(),
                ..status
            };
            changed.then_some(current.speaking)
        };
        if let Some(speaking) = changed {
            (self.shared.on_event)(AudioEvent::Speaking(speaking));
        }
    }

    fn send(&mut self, block: &mut [f32]) {
        let blocked = lock(&self.shared.controls).blocked(Instant::now());
        let frame = self.pipeline.block(
            block,
            self.active.mode,
            blocked,
            vad_threshold(self.active.vad_threshold),
        );
        self.publish(self.pipeline.status.clone());
        let Some(frame) = frame else { return };
        match self.encoder.encode(&frame.pcm) {
            Ok(payload) => (self.on_packet)(EncodedPacket {
                payload,
                timestamp: frame.timestamp,
                speaking: frame.speaking,
                level: audio_level(&frame.pcm),
            }),
            Err(error) => tracing::warn!(%error, "microphone frame not encoded"),
        }
    }
}

/// The playback thread. Without a device it keeps mixing in real time, so
/// buffers drain and speaker levels stay live.
fn playback_loop(shared: &Shared, reference: &SyncSender<Block>) {
    let mut requested: Option<String> = None;
    let mut device = String::new();
    let mut stream: Option<RenderStream> = None;
    let mut last_poll = Instant::now();
    let mut clock = Instant::now();
    let mut carry: Vec<f32> = Vec::new();
    let mix = |carry: &mut Vec<f32>| {
        let block = Box::new(lock(&shared.mixer).mix(Instant::now()));
        carry.extend_from_slice(&block[..]);
        let _ = reference.try_send(block); // full: no microphone is reading
    };
    loop {
        let wanted = {
            let controls = lock(&shared.controls);
            if controls.stop {
                return;
            }
            controls.playback_device.clone()
        };
        if requested.as_ref() != Some(&wanted) {
            requested = Some(wanted.clone());
            last_poll = Instant::now();
            match RenderStream::open(&wanted) {
                Ok(next) => {
                    stream = Some(next);
                    device = wanted;
                }
                Err(error) => {
                    // Keep what is playing, or fall back to the default.
                    if stream.is_none() {
                        device = String::new();
                        stream = RenderStream::open(&device).ok();
                    }
                    (shared.on_event)(AudioEvent::OutputUnavailable(error));
                }
            }
            clock = Instant::now();
        }
        if last_poll.elapsed() >= DEVICE_POLL {
            last_poll = Instant::now();
            // Follow the default device, and pick up a lost one's return.
            if stream.as_ref().is_none_or(RenderStream::device_replaced)
                && let Ok(next) = RenderStream::open(&device)
            {
                stream = Some(next);
            }
        }
        let Some(open) = &mut stream else {
            while clock <= Instant::now() {
                carry.clear();
                mix(&mut carry);
                clock += Duration::from_millis(10);
            }
            std::thread::sleep(Duration::from_millis(10));
            continue;
        };
        let written = open.write(DEVICE_WAIT_MS, |out| {
            while carry.len() < out.len() {
                mix(&mut carry);
            }
            out.copy_from_slice(&carry[..out.len()]);
            carry.drain(..out.len());
        });
        if let Err(error) = written {
            tracing::info!(%error, "audio output stream ended");
            let name = open.device().name.clone();
            let followed = ["", DEFAULT_DEVICE, COMMUNICATIONS_DEVICE].contains(&device.as_str());
            // The same device again (format change) or the new default.
            stream = RenderStream::open(&device).ok();
            if stream.is_none() && !followed {
                (shared.on_event)(AudioEvent::OutputDisconnected { device: name });
            }
            clock = Instant::now();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pipeline(mode: ActivationMode) -> MicPipeline {
        MicPipeline::new(&CaptureSettings {
            mode,
            echo_cancellation: false,
            noise_suppression: false,
            auto_gain: false,
            ..CaptureSettings::default()
        })
    }

    #[test]
    fn frames_are_20_ms_with_running_rtp_time() {
        let mut mic = pipeline(ActivationMode::Continuous);
        let mut frames = Vec::new();
        for _ in 0..6 {
            frames.extend(mic.block(&mut [0.3; BLOCK], ActivationMode::Continuous, false, 0.1));
        }
        let times: Vec<u32> = frames.iter().map(|f| f.timestamp).collect();
        assert_eq!(times, [0, 960, 1920]);
        assert!(frames.iter().all(|f| f.speaking && f.pcm == [0.3; 960]));
        assert_eq!(audio_level(&frames[0].pcm), 10);
        assert_eq!(audio_level(&[0.0; 960]), 127);
        mic.skip(Duration::from_millis(1000));
        mic.block(&mut [0.0; BLOCK], ActivationMode::Continuous, false, 0.1);
        let next = mic.block(&mut [0.0; BLOCK], ActivationMode::Continuous, false, 0.1);
        assert_eq!(next.unwrap().timestamp, 2880 + 48_000);
    }

    #[test]
    fn muting_between_two_blocks_silences_the_whole_frame() {
        let mut mic = pipeline(ActivationMode::PushToTalk);
        let mode = ActivationMode::PushToTalk;
        assert!(mic.block(&mut [0.5; BLOCK], mode, false, 0.1).is_none());
        let frame = mic.block(&mut [0.5; BLOCK], mode, true, 0.1).unwrap();
        assert_eq!(frame.pcm, [0.0; 960]);
        assert!(!frame.speaking);
    }

    #[test]
    fn talking_while_muted_is_noticed_after_a_second() {
        let mut mic = pipeline(ActivationMode::PushToTalk);
        let mode = ActivationMode::PushToTalk;
        for block in 0..110 {
            assert!(!mic.status.talking_while_blocked, "block {block}");
            mic.block(&mut [0.15; BLOCK], mode, true, 0.1);
        }
        assert!(mic.status.talking_while_blocked);
        assert!(!mic.status.speaking);
        assert!((mic.status.meter - 0.75).abs() < 1e-3);
        for _ in 0..10 {
            mic.block(&mut [0.15; BLOCK], mode, false, 0.1);
        }
        assert!(!mic.status.talking_while_blocked && mic.status.talking);
    }

    #[test]
    fn mute_deafen_and_push_to_talk_block_the_microphone() {
        let now = Instant::now();
        let mut controls = Controls {
            capture: CaptureSettings::default(),
            packet_loss: 0,
            playback_device: String::new(),
            muted: false,
            deafened: false,
            silenced: false,
            ptt: PushToTalk::default(),
            retry: false,
            stop: false,
        };
        assert!(controls.blocked(now), "push-to-talk starts closed");
        controls.ptt.set(true, Duration::ZERO, now);
        assert!(!controls.blocked(now));
        controls.muted = true;
        assert!(controls.blocked(now));
        controls.muted = false;
        controls.deafened = true;
        assert!(controls.blocked(now));
        controls.deafened = false;
        controls.ptt.reset();
        controls.capture.mode = ActivationMode::VoiceActivation;
        assert!(!controls.blocked(now));
    }
}
