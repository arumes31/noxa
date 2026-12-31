//! The running audio engine: one capture thread, one playback thread.

use std::collections::{HashMap, HashSet};
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use noxa_client_win32::OpusLibrary;
use noxa_client_win32::opus_voice::{FRAME_SAMPLES, VoiceEncoder, VoiceEncoderConfig};
use noxa_client_win32::wasapi::{AudioError, AudioFlow, COMMUNICATIONS_DEVICE, DEFAULT_DEVICE};

use crate::devices::{Capture, Devices, Render, Wasapi};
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
/// Encodes one 20 ms frame.
pub(crate) type Encode = Box<dyn FnMut(&[f32]) -> Result<Vec<u8>, String> + Send>;
pub(crate) type NewEncoder = Box<dyn FnMut(VoiceEncoderConfig) -> Result<Encode, String> + Send>;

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
    /// The saved device ID is from the old browser client and names no Windows
    /// device, so the default one is used. Sent once per engine and direction;
    /// save an empty ID, or the user's new choice.
    SavedDeviceReplaced(AudioFlow),
}

/// Whether a replaced saved device was seen and already reported.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Replaced {
    No,
    Unreported,
    Reported,
}

impl Replaced {
    fn new(replaced: bool) -> Self {
        if replaced { Self::Unreported } else { Self::No }
    }

    fn update(&mut self, replaced: bool) {
        if *self == Self::No {
            *self = Self::new(replaced);
        }
    }

    /// Returns `true` exactly once.
    fn take(&mut self) -> bool {
        let report = *self == Self::Unreported;
        if report {
            *self = Self::Reported;
        }
        report
    }
}

struct Controls {
    capture: CaptureSettings,
    capture_replaced: Replaced,
    playback_replaced: Replaced,
    packet_loss: u8,
    playback_device: String,
    muted: bool,
    deafened: bool,
    silenced: bool,
    ptt: PushToTalk,
    /// Counts the audiences; a packet recorded for an earlier one is dropped.
    audience: u64,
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
    /// Taken before `mixer` where both are needed, never after it.
    controls: Mutex<Controls>,
    changed: Condvar,
    mixer: Mutex<Mixer>,
    status: Mutex<MicStatus>,
    /// Never called with a lock held.
    on_event: Box<dyn Fn(AudioEvent) + Send + Sync>,
}

pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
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
    /// Both callbacks run on audio threads and must return quickly;
    /// `on_packet` must not call this engine.
    pub fn start(
        opus: Arc<OpusLibrary>,
        capture: CaptureSettings,
        playback: PlaybackSettings,
        on_packet: impl FnMut(EncodedPacket) + Send + 'static,
        on_event: impl Fn(AudioEvent) + Send + Sync + 'static,
    ) -> Result<Self, String> {
        let mixer = Mixer::new(Arc::clone(&opus), playback.clone());
        Self::start_with(
            &Wasapi,
            opus_encoder(opus),
            mixer,
            capture,
            &playback,
            Box::new(on_packet),
            Box::new(on_event),
        )
    }

    pub(crate) fn start_with<D: Devices>(
        devices: &D,
        mut new_encoder: NewEncoder,
        mixer: Mixer,
        capture: CaptureSettings,
        playback: &PlaybackSettings,
        on_packet: Box<dyn FnMut(EncodedPacket) + Send>,
        on_event: Box<dyn Fn(AudioEvent) + Send + Sync>,
    ) -> Result<Self, String> {
        let config = encoder_config(capture.channel, DEFAULT_PACKET_LOSS);
        let encoder = new_encoder(config)?;
        let shared = Arc::new(Shared {
            controls: Mutex::new(Controls {
                capture: capture.clone(),
                packet_loss: DEFAULT_PACKET_LOSS,
                playback_device: playback.device_id.clone(),
                capture_replaced: Replaced::new(capture.device_replaced),
                playback_replaced: Replaced::new(playback.device_replaced),
                muted: false,
                deafened: false,
                silenced: false,
                ptt: PushToTalk::default(),
                audience: 0,
                retry: false,
                stop: false,
            }),
            changed: Condvar::new(),
            mixer: Mutex::new(mixer),
            status: Mutex::new(MicStatus::default()),
            on_event,
        });
        let mut engine = Self {
            shared: Arc::clone(&shared),
            threads: Vec::new(),
        };
        let (reference, played) = sync_channel(REFERENCE_BLOCKS);
        let microphone = Microphone {
            shared: Arc::clone(&shared),
            devices: devices.clone(),
            new_encoder,
            pipeline: MicPipeline::new(&capture),
            active: capture,
            encoder,
            encoder_config: config,
            played,
            on_packet,
            audience: 0,
        };
        let devices = devices.clone();
        // A failed spawn drops `engine`, which stops the first thread.
        for (name, run) in [
            (
                "noxa-capture",
                Box::new(move || microphone.run()) as Box<dyn FnOnce() + Send>,
            ),
            (
                "noxa-playback",
                Box::new(move || playback_loop(&devices, &shared, &reference)),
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
        self.control(|c| {
            c.capture_replaced.update(settings.device_replaced);
            c.capture = settings;
        });
    }

    pub fn set_playback(&self, settings: PlaybackSettings) {
        self.control(|c| {
            c.playback_replaced.update(settings.device_replaced);
            c.playback_device.clone_from(&settings.device_id);
            lock(&self.shared.mixer).set_settings(settings);
        });
    }

    pub fn set_muted(&self, muted: bool) {
        self.control(|c| c.muted = muted);
    }

    /// Silences the output and the microphone.
    pub fn set_deafened(&self, deafened: bool) {
        self.change_output_mute(|c| c.deafened = deafened);
    }

    /// Silences both directions while another device takes over the session.
    pub fn set_silenced(&self, silenced: bool) {
        self.change_output_mute(|c| c.silenced = silenced);
    }

    /// The mixer is updated before `controls` is released, so two callers
    /// cannot overwrite each other with an older value.
    fn change_output_mute(&self, change: impl FnOnce(&mut Controls)) {
        self.control(|c| {
            change(c);
            lock(&self.shared.mixer).set_deafened(c.deafened || c.silenced);
        });
    }

    /// Push-to-talk key down or up. The release delay is applied here.
    pub fn set_ptt(&self, down: bool) {
        self.control(|c| c.ptt.set(down, c.capture.ptt_release_delay, Instant::now()));
    }

    /// Opens the microphone again after it was lost, missing or denied.
    pub fn retry_microphone(&self) {
        self.control(|c| c.retry = true);
    }

    /// Other people listen from now on. Everything recorded so far is thrown
    /// away: when this returns, no packet with older sound follows. Push-to-talk
    /// is let go without its delay, it was pressed for the others.
    pub fn new_audience(&self) {
        self.control(|c| {
            c.audience += 1;
            c.ptt.reset();
        });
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

pub(crate) fn opus_encoder(opus: Arc<OpusLibrary>) -> NewEncoder {
    Box::new(move |config| {
        let mut encoder = VoiceEncoder::new(Arc::clone(&opus), config)?;
        Ok(Box::new(move |pcm: &[f32]| encoder.encode(pcm)))
    })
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
struct Microphone<D: Devices> {
    shared: Arc<Shared>,
    devices: D,
    new_encoder: NewEncoder,
    pipeline: MicPipeline,
    /// The settings the open device and the pipeline run with.
    active: CaptureSettings,
    encoder: Encode,
    encoder_config: VoiceEncoderConfig,
    played: Receiver<Block>,
    on_packet: Box<dyn FnMut(EncodedPacket) + Send>,
    /// The audience the buffers were recorded for.
    audience: u64,
}

impl<D: Devices> Microphone<D> {
    fn run(mut self) {
        let mut stream = self.open_first();
        let mut requested = self.active.clone();
        let mut last_audio = Instant::now();
        let mut last_poll = Instant::now();
        let mut pending = Vec::new();
        loop {
            let (wanted, packet_loss, retry, replaced, audience) = {
                let mut controls = lock(&self.shared.controls);
                if controls.stop {
                    return;
                }
                (
                    controls.capture.clone(),
                    controls.packet_loss,
                    std::mem::take(&mut controls.retry),
                    controls.capture_replaced.take(),
                    controls.audience,
                )
            };
            if replaced {
                (self.shared.on_event)(AudioEvent::SavedDeviceReplaced(AudioFlow::Capture));
            }
            if wanted != requested {
                let chosen = wanted.device_id != requested.device_id;
                requested = wanted.clone();
                stream = self.apply(wanted.clone(), chosen, stream);
                pending.clear();
            }
            if retry && stream.is_none() {
                self.active = wanted;
                self.pipeline.reconfigure(&self.active);
                stream = self.open_first();
            }
            if audience != self.audience {
                if let Some(open) = &mut stream {
                    // An error comes again with the next read.
                    let _ = open.read(0, &mut pending);
                }
                pending.clear();
                self.new_audience(audience, packet_loss);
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
                if open.replaced() {
                    result = Err(AudioError::Disconnected);
                }
            }
            if let Err(error) = result {
                pending.clear();
                stream = self.recover(open, &error);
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

    fn open(&self, settings: &CaptureSettings) -> Result<D::Capture, AudioError> {
        self.devices
            .capture(&settings.device_id, settings.channels() as u16)
    }

    /// Opens the microphone when none is running and reports the outcome.
    fn open_first(&mut self) -> Option<D::Capture> {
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
    /// running one is kept. Only a device the user has `chosen` just now may
    /// be another one than before; a new format never changes the microphone.
    fn apply(
        &mut self,
        mut wanted: CaptureSettings,
        chosen: bool,
        stream: Option<D::Capture>,
    ) -> Option<D::Capture> {
        if !chosen {
            wanted.device_id.clone_from(&self.active.device_id);
        }
        let reopen = wanted.device_id != self.active.device_id
            || wanted.channels() != self.active.channels();
        let mut stream = stream;
        let mut lost = None;
        if let Some(open) = &stream
            && reopen
        {
            let next = if !chosen && open.replaced() {
                Err(AudioError::Disconnected)
            } else {
                self.open(&wanted)
            };
            match next {
                Err(AudioError::Disconnected) if !chosen => {
                    lost = Some(open.device().name.clone());
                }
                Ok(next) if !chosen && next.device().id != open.device().id => {
                    lost = Some(open.device().name.clone());
                }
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
        if let Some(name) = lost {
            self.disconnected(name);
            return None;
        }
        if stream.is_none() && chosen {
            stream = self.open_first();
        }
        stream
    }

    /// Empties the processing, the open frame and the encoder. Without a fresh
    /// encoder nothing is sent; the next round tries again.
    fn new_audience(&mut self, audience: u64, packet_loss: u8) {
        self.pipeline.reconfigure(&self.active);
        if self.replace_encoder(encoder_config(self.active.channel, packet_loss)) {
            self.audience = audience;
        }
    }

    fn update_encoder(&mut self, packet_loss: u8) {
        let config = encoder_config(self.active.channel, packet_loss);
        if config != self.encoder_config {
            self.replace_encoder(config);
        }
    }

    fn replace_encoder(&mut self, config: VoiceEncoderConfig) -> bool {
        let encoder = (self.new_encoder)(config);
        let replaced = encoder.is_ok();
        match encoder {
            Ok(encoder) => {
                self.encoder = encoder;
                self.encoder_config = config;
            }
            Err(error) => tracing::warn!(%error, "voice encoder settings not applied"),
        }
        replaced
    }

    /// After a device error: the same microphone may only have been
    /// reconfigured, so try exactly that one again. Never another one.
    fn recover(&mut self, lost: &D::Capture, error: &AudioError) -> Option<D::Capture> {
        tracing::info!(%error, "microphone stream ended");
        // Asked first, so that a new default microphone is not even opened.
        if !lost.replaced()
            && let Ok(stream) = self.open(&self.active)
            && stream.device().id == lost.device().id
        {
            return Some(stream);
        }
        self.disconnected(lost.device().name.clone());
        None
    }

    /// Stays closed from here until the user asks for a microphone.
    fn disconnected(&mut self, name: String) {
        {
            let mut controls = lock(&self.shared.controls);
            controls.ptt.reset();
            // A retry from before the loss does not allow another microphone.
            controls.retry = false;
        }
        self.pipeline.reconfigure(&self.active);
        self.publish(MicStatus::default());
        self.set_state(MicState::Disconnected { device: name });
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
        match (self.encoder)(&frame.pcm) {
            Ok(payload) => {
                let packet = EncodedPacket {
                    payload,
                    timestamp: frame.timestamp,
                    speaking: frame.speaking,
                    level: audio_level(&frame.pcm),
                };
                // The lock keeps the audience from changing in between.
                let controls = lock(&self.shared.controls);
                if controls.audience == self.audience {
                    (self.on_packet)(packet);
                }
            }
            Err(error) => tracing::warn!(%error, "microphone frame not encoded"),
        }
    }
}

/// The playback thread. Without a device it keeps mixing in real time, so
/// buffers drain and speaker levels stay live.
fn playback_loop<D: Devices>(devices: &D, shared: &Shared, reference: &SyncSender<Block>) {
    let mut requested: Option<String> = None;
    let mut device = String::new();
    let mut stream: Option<D::Render> = None;
    let mut last_poll = Instant::now();
    let mut clock = Instant::now();
    let mut carry: Vec<f32> = Vec::new();
    let mix = |carry: &mut Vec<f32>| {
        let block = Box::new(lock(&shared.mixer).mix(Instant::now()));
        carry.extend_from_slice(&block[..]);
        let _ = reference.try_send(block); // full: no microphone is reading
    };
    loop {
        let (wanted, replaced) = {
            let mut controls = lock(&shared.controls);
            if controls.stop {
                return;
            }
            let replaced = controls.playback_replaced.take();
            (controls.playback_device.clone(), replaced)
        };
        if replaced {
            (shared.on_event)(AudioEvent::SavedDeviceReplaced(AudioFlow::Render));
        }
        if requested.as_ref() != Some(&wanted) {
            requested = Some(wanted.clone());
            last_poll = Instant::now();
            match devices.render(&wanted) {
                Ok(next) => {
                    stream = Some(next);
                    device = wanted;
                }
                Err(error) => {
                    // Keep what is playing, or fall back to the default.
                    if stream.is_none() {
                        device = String::new();
                        stream = devices.render(&device).ok();
                    }
                    (shared.on_event)(AudioEvent::OutputUnavailable(error));
                }
            }
            clock = Instant::now();
        }
        if last_poll.elapsed() >= DEVICE_POLL {
            last_poll = Instant::now();
            // Follow the default device, and pick up a lost one's return.
            if stream.as_ref().is_none_or(Render::replaced)
                && let Ok(next) = devices.render(&device)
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
            stream = devices.render(&device).ok();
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
    use crate::devices::fake::{FakeDevices, World, world};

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
            capture_replaced: Replaced::No,
            playback_replaced: Replaced::No,
            packet_loss: 0,
            playback_device: String::new(),
            muted: false,
            deafened: false,
            silenced: false,
            ptt: PushToTalk::default(),
            audience: 0,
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

    struct Bench {
        engine: AudioEngine,
        world: FakeDevices,
        events: Receiver<AudioEvent>,
        packets: Receiver<EncodedPacket>,
    }

    const WAIT: Duration = Duration::from_secs(10);

    impl Bench {
        fn start(world: World, microphone: &str, speaker: &str) -> Self {
            Self::with(
                world,
                CaptureSettings {
                    device_id: microphone.into(),
                    ..plain_capture()
                },
                PlaybackSettings {
                    device_id: speaker.into(),
                    ..PlaybackSettings::default()
                },
            )
        }

        fn with(world: World, capture: CaptureSettings, playback: PlaybackSettings) -> Self {
            let world = FakeDevices(Arc::new(Mutex::new(world)));
            let (event_out, events) = std::sync::mpsc::channel();
            let (packet_out, packets) = std::sync::mpsc::channel();
            let engine = AudioEngine::start_with(
                &world,
                Box::new(|_| Ok(Box::new(|_: &[f32]| Ok(vec![0xF8])))),
                Mixer::with_decoder(Box::new(|| Err("unused".into())), playback.clone()),
                capture,
                &playback,
                Box::new(move |packet| {
                    let _ = packet_out.send(packet);
                }),
                Box::new(move |event| {
                    let _ = event_out.send(event);
                }),
            )
            .unwrap();
            Self {
                engine,
                world,
                events,
                packets,
            }
        }

        fn change(&self, change: impl FnOnce(&mut World)) {
            change(&mut lock(&self.world.0));
        }

        /// The next event about the microphone or the output.
        fn event(&self) -> AudioEvent {
            loop {
                match self.events.recv_timeout(WAIT).expect("an event") {
                    AudioEvent::Speaking(_) => {}
                    event => return event,
                }
            }
        }

        fn ready(&self, device: &str) {
            let device = device.to_owned();
            assert_eq!(
                self.event(),
                AudioEvent::Microphone(MicState::Ready { device })
            );
            self.packets.recv_timeout(WAIT).expect("a packet");
        }

        fn lost(&self, device: &str) {
            let device = device.to_owned();
            let state = MicState::Disconnected { device };
            assert_eq!(self.event(), AudioEvent::Microphone(state.clone()));
            assert_eq!(self.engine.mic_status().state, state);
            assert!(!self.engine.mic_status().speaking);
            while self.packets.try_recv().is_ok() {}
        }

        /// Neither events nor microphone packets for longer than a poll.
        fn assert_quiet(&self) {
            assert!(self.packets.recv_timeout(DEVICE_POLL * 3 / 2).is_err());
            assert!(self.events.try_recv().is_err());
        }

        fn wait_for_output(&self, device: &str) {
            let end = Instant::now() + WAIT;
            while lock(&self.world.0).playing != device {
                assert!(Instant::now() < end, "never played on {device}");
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }

    fn plain_capture() -> CaptureSettings {
        CaptureSettings {
            echo_cancellation: false,
            noise_suppression: false,
            auto_gain: false,
            ..CaptureSettings::default()
        }
    }

    #[test]
    fn a_new_audience_never_hears_what_was_said_before() {
        let secret = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let world = FakeDevices(Arc::new(Mutex::new(world(&["m"], &["s"]))));
        let (packet_out, packets) = std::sync::mpsc::channel();
        let capture = CaptureSettings {
            mode: ActivationMode::Continuous,
            ..plain_capture()
        };
        // Like Opus, this encoder also sends some of the previous frame.
        let new_encoder: NewEncoder = Box::new(|_| {
            let mut before = 0.0f32;
            Ok(Box::new(move |pcm: &[f32]| {
                let loudest = pcm.iter().fold(before, |m, s| m.max(s.abs()));
                before = pcm.iter().fold(0.0, |m, s| m.max(s.abs()));
                Ok(vec![(loudest * 100.0) as u8])
            }))
        });
        let said = Arc::clone(&secret);
        let engine = AudioEngine::start_with(
            &world,
            new_encoder,
            Mixer::with_decoder(
                Box::new(|| Err("unused".into())),
                PlaybackSettings::default(),
            ),
            capture,
            &PlaybackSettings::default(),
            Box::new(move |packet| {
                let _ = packet_out.send((said.load(std::sync::atomic::Ordering::SeqCst), packet));
            }),
            Box::new(|_| {}),
        )
        .unwrap();
        for round in 0..20 {
            lock(&world.0).amplitude = 0.5;
            while packets.recv_timeout(WAIT).unwrap().1.payload[0] < 40 {}
            std::thread::sleep(Duration::from_millis(round));
            lock(&world.0).amplitude = 0.0;
            engine.new_audience();
            secret.store(false, std::sync::atomic::Ordering::SeqCst);
            let mut heard = 0;
            while heard < 3 {
                let (secret, packet) = packets.recv_timeout(WAIT).unwrap();
                if !secret {
                    assert_eq!(packet.payload[0], 0, "round {round}");
                    heard += 1;
                }
            }
            secret.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }

    #[test]
    fn unplugged_microphone_waits_for_a_retry_and_never_switches() {
        let bench = Bench::start(world(&["laptop", "headset"], &["s"]), "headset", "");
        bench.ready("headset");
        bench.engine.set_ptt(true);
        while !bench.packets.recv_timeout(WAIT).unwrap().speaking {}
        bench.change(|w| w.microphones = vec!["laptop"]);
        bench.lost("headset");
        bench.assert_quiet();

        // Still gone: missing, and the other microphone stays closed.
        bench.engine.retry_microphone();
        assert_eq!(bench.event(), AudioEvent::Microphone(MicState::Missing));
        // Plugged in again: only the user's retry opens it.
        bench.change(|w| w.microphones.push("headset"));
        bench.assert_quiet();
        bench.engine.retry_microphone();
        bench.ready("headset");
        assert_eq!(lock(&bench.world.0).opened, ["headset", "headset"]);
        // The held key was released by the loss.
        assert!(!bench.packets.recv_timeout(WAIT).unwrap().speaking);
    }

    #[test]
    fn a_new_default_microphone_is_only_used_after_a_retry() {
        // Once by changing the default, once by unplugging the old default.
        for next in [vec!["headset", "laptop"], vec!["headset"]] {
            let bench = Bench::start(world(&["laptop", "headset"], &["s"]), "", "");
            bench.ready("laptop");
            bench.change(|w| w.microphones = next);
            bench.lost("laptop");
            bench.assert_quiet();
            assert_eq!(lock(&bench.world.0).opened, ["laptop"]);
            bench.engine.retry_microphone();
            bench.ready("headset");
        }
    }

    #[test]
    fn a_chosen_microphone_ignores_default_changes_and_survives_a_glitch() {
        let bench = Bench::start(world(&["laptop", "headset"], &["s"]), "headset", "");
        bench.ready("headset");
        bench.change(|w| {
            w.microphones = vec!["webcam", "headset"];
            w.glitch = true;
        });
        std::thread::sleep(DEVICE_POLL * 3 / 2);
        assert!(bench.events.try_recv().is_err());
        while bench.packets.try_recv().is_ok() {}
        bench.packets.recv_timeout(WAIT).expect("still capturing");
        assert_eq!(lock(&bench.world.0).opened, ["headset", "headset"]);
    }

    fn music(on: bool) -> CaptureSettings {
        CaptureSettings {
            channel: ChannelAudio {
                music: on,
                ..ChannelAudio::default()
            },
            ..plain_capture()
        }
    }

    #[test]
    fn a_channel_switch_after_a_loss_keeps_the_microphone_closed() {
        let bench = Bench::start(world(&["laptop", "headset"], &["s"]), "", "");
        bench.ready("laptop");
        bench.change(|w| w.microphones = vec!["headset"]);
        bench.lost("laptop");
        // Everything that is not a choice of a microphone.
        bench.engine.set_capture(music(true));
        bench.assert_quiet();
        bench.engine.set_capture(music(false));
        bench.engine.set_muted(true);
        bench.engine.set_muted(false);
        bench.engine.set_deafened(true);
        bench.engine.set_deafened(false);
        bench.engine.set_silenced(true);
        bench.engine.set_silenced(false);
        bench.engine.set_ptt(true);
        bench.assert_quiet();
        assert_eq!(lock(&bench.world.0).opened, ["laptop"]);
        // A retry counts even when settings change at the same moment.
        bench.engine.control(|c| {
            c.capture = music(true);
            c.retry = true;
        });
        bench.ready("headset");
    }

    #[test]
    fn a_channel_switch_never_moves_to_a_new_default_microphone() {
        let bench = Bench::start(world(&["laptop", "headset"], &["s"]), "", "");
        bench.ready("laptop");
        // Both at once, before the engine notices the new default.
        {
            let mut world = lock(&bench.world.0);
            world.microphones = vec!["headset", "laptop"];
            bench.engine.set_capture(music(true));
        }
        bench.lost("laptop");
        bench.assert_quiet();
        assert_eq!(lock(&bench.world.0).opened, ["laptop"]);
    }

    #[test]
    fn a_channel_switch_reopens_the_same_microphone() {
        let bench = Bench::start(world(&["laptop"], &["s"]), "", "");
        bench.ready("laptop");
        bench.engine.set_capture(music(true));
        bench.ready("laptop");
        assert_eq!(lock(&bench.world.0).opened, ["laptop", "laptop"]);
    }

    #[test]
    fn a_failed_choice_is_not_made_up_for_later() {
        let bench = Bench::start(world(&["laptop"], &["s"]), "laptop", "");
        bench.ready("laptop");
        let chosen = CaptureSettings {
            device_id: "headset".into(),
            ..plain_capture()
        };
        bench.engine.set_capture(chosen.clone());
        let failed = AudioEvent::MicrophoneSwitchFailed(AudioError::NotFound);
        assert_eq!(bench.event(), failed);
        // Plugged in later, an unrelated change does not switch to it.
        bench.change(|w| w.microphones.push("headset"));
        bench.engine.set_capture(CaptureSettings {
            vad_threshold: 20.0,
            ..chosen.clone()
        });
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(lock(&bench.world.0).opened, ["laptop"]);
        bench.change(|w| w.microphones = vec!["headset"]);
        bench.lost("laptop");
        bench.engine.set_capture(CaptureSettings {
            vad_threshold: 10.0,
            ..chosen
        });
        bench.assert_quiet();
        bench.engine.retry_microphone();
        bench.ready("headset");
    }

    #[test]
    fn a_new_mute_is_never_visible_before_the_mixer_has_it() {
        // Otherwise a second caller could act in between and be overwritten.
        let bench = Bench::start(world(&["m"], &["s"]), "", "");
        let shared = &bench.engine.shared;
        for silence in [false, true] {
            std::thread::scope(|scope| {
                let mixer = lock(&shared.mixer);
                let call = scope.spawn(|| match silence {
                    true => bench.engine.set_silenced(true),
                    false => bench.engine.set_deafened(true),
                });
                let mut early = false;
                for _ in 0..50 {
                    std::thread::sleep(Duration::from_millis(2));
                    early |= shared.controls.try_lock().is_ok_and(|c| match silence {
                        true => c.silenced,
                        false => c.deafened,
                    });
                }
                drop(mixer);
                call.join().unwrap();
                assert!(!early);
            });
            assert!(lock(&shared.mixer).is_deafened());
        }
        bench.engine.set_deafened(false);
        assert!(lock(&shared.mixer).is_deafened(), "still silenced");
        bench.engine.set_silenced(false);
        assert!(!lock(&shared.mixer).is_deafened());
    }

    #[test]
    fn choosing_another_microphone_after_a_loss_opens_it() {
        let bench = Bench::start(world(&["laptop", "headset"], &["s"]), "headset", "");
        bench.ready("headset");
        bench.change(|w| w.microphones = vec!["laptop"]);
        bench.lost("headset");
        bench.engine.set_capture(CaptureSettings {
            device_id: "laptop".into(),
            ..plain_capture()
        });
        bench.ready("laptop");
    }

    #[test]
    fn output_follows_the_default_device() {
        let bench = Bench::start(world(&["m"], &["desk", "headset"]), "", "");
        bench.ready("m");
        bench.wait_for_output("desk");
        bench.change(|w| w.speakers = vec!["headset", "desk"]);
        bench.wait_for_output("headset");
        bench.change(|w| w.speakers = vec!["desk"]);
        bench.wait_for_output("desk");
        assert!(bench.events.try_recv().is_err());
    }

    #[test]
    fn a_chosen_output_is_reported_lost_and_resumes_by_itself() {
        let bench = Bench::start(world(&["m"], &["desk", "headset"]), "", "headset");
        bench.ready("m");
        bench.wait_for_output("headset");
        bench.change(|w| w.speakers = vec!["desk"]);
        let device = "headset".to_owned();
        assert_eq!(bench.event(), AudioEvent::OutputDisconnected { device });
        bench.change(|w| w.playing.clear());
        std::thread::sleep(DEVICE_POLL * 3 / 2);
        assert_eq!(lock(&bench.world.0).playing, "", "not moved to the desk");
        bench.change(|w| w.speakers.push("headset"));
        bench.wait_for_output("headset");
        assert!(bench.events.try_recv().is_err());
    }

    #[test]
    fn a_missing_chosen_output_falls_back_to_the_default() {
        let bench = Bench::start(world(&["m"], &["desk"]), "", "headset");
        bench.wait_for_output("desk");
        let events = [bench.event(), bench.event()];
        assert!(events.contains(&AudioEvent::OutputUnavailable(AudioError::NotFound)));
    }

    #[test]
    fn device_ids_of_the_old_client_use_the_default_and_are_reported_once() {
        let mut saved = noxa_client::default_settings();
        saved.capture_device_id = "3f".repeat(32);
        saved.playback_device_id = "a0".repeat(32);
        let capture = CaptureSettings {
            auto_gain: false,
            ..CaptureSettings::from_settings(&saved, ChannelAudio::default())
        };
        let playback = PlaybackSettings::from_settings(&saved);
        let bench = Bench::with(world(&["m"], &["s"]), capture.clone(), playback.clone());
        let events = [bench.event(), bench.event(), bench.event()];
        for expected in [
            AudioEvent::SavedDeviceReplaced(AudioFlow::Capture),
            AudioEvent::SavedDeviceReplaced(AudioFlow::Render),
            AudioEvent::Microphone(MicState::Ready { device: "m".into() }),
        ] {
            assert!(events.contains(&expected), "{events:?}");
        }
        bench.wait_for_output("s");
        // Another settings change with the same saved IDs stays silent.
        bench.engine.set_capture(CaptureSettings {
            vad_threshold: 10.0,
            ..capture
        });
        bench.engine.set_playback(playback);
        std::thread::sleep(Duration::from_millis(200));
        assert!(bench.events.try_recv().is_err());

        // A Windows device that is unplugged is missing, not replaced.
        saved.capture_device_id = "{0.0.1.00000000}.{a3ed9185-1e02-411c-b11b-05d92f25cef4}".into();
        let capture = CaptureSettings::from_settings(&saved, ChannelAudio::default());
        assert!(!capture.device_replaced);
        let bench = Bench::with(world(&["m"], &["s"]), capture, PlaybackSettings::default());
        assert_eq!(bench.event(), AudioEvent::Microphone(MicState::Missing));
    }
}
