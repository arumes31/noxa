//! Playback mixer: one jitter buffer, decoder and gain chain per remote
//! source, then output volume and limiter (port of `remote-audio.js` and the
//! per-user volume, mute, ducking and normaliser parts of `audio.js`).

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use noxa_client_win32::OpusLibrary;
use noxa_client_win32::opus_voice::VoiceDecoder;

use crate::dsp::{Limiter, Normalizer, SmoothGain, personal_volume_gain, rms, stretch};
use crate::jitter::{Adjust, JitterBuffer, JitterStats, Playout};
use crate::spatial::{Listener, Panner, Position, Scene};
use crate::{BLOCK, PlaybackSettings};

/// -12 dB for everyone else while a priority speaker talks.
const DUCK_FACTOR: f32 = 0.25;
/// Ducking outlasts the speaker by this, so sentence gaps do not pump.
const DUCK_HOLD: Duration = Duration::from_millis(500);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceKind {
    /// A person's microphone.
    Voice,
    /// The sound of a shared screen: own volume and mute, no normaliser and
    /// no position.
    Share,
}

/// Who a remote audio track belongs to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceInfo {
    pub kind: SourceKind,
    /// Session ID on the server; keys positions and stage gains.
    pub client_id: String,
    /// The user's unique ID; keys volumes, mutes, blocks and ducking. Empty
    /// while unknown: the source then plays at normal volume.
    pub user_id: String,
}

/// Turns packets into interleaved stereo samples, appended to `out`.
pub(crate) trait Decode: Send {
    fn decode(&mut self, packet: &[u8], out: &mut Vec<f32>) -> Result<(), String>;
    fn recover(&mut self, next: &[u8], samples: usize, out: &mut Vec<f32>) -> Result<(), String>;
    fn conceal(&mut self, samples: usize, out: &mut Vec<f32>) -> Result<(), String>;
}

impl Decode for VoiceDecoder {
    fn decode(&mut self, packet: &[u8], out: &mut Vec<f32>) -> Result<(), String> {
        VoiceDecoder::decode(self, packet, out)
    }
    fn recover(&mut self, next: &[u8], samples: usize, out: &mut Vec<f32>) -> Result<(), String> {
        self.decode_fec(next, samples, out)
    }
    fn conceal(&mut self, samples: usize, out: &mut Vec<f32>) -> Result<(), String> {
        VoiceDecoder::conceal(self, samples, out)
    }
}

pub(crate) type NewDecoder = Box<dyn Fn() -> Result<Box<dyn Decode>, String> + Send>;

struct Source {
    info: SourceInfo,
    jitter: JitterBuffer,
    decoder: Box<dyn Decode>,
    /// Decoded stereo samples not played yet.
    pcm: Vec<f32>,
    level: f32,
    normalizer: Normalizer,
    gain: SmoothGain,
    panner: Option<Panner>,
}

impl Source {
    /// Decodes until one block is ready.
    fn fill(&mut self, now: Instant) {
        while self.pcm.len() < BLOCK * 2 {
            let start = self.pcm.len();
            let step = self.jitter.next(now);
            let (samples, result) = match &step {
                Playout::Decode(packet) => (960, self.decoder.decode(packet, &mut self.pcm)),
                Playout::Recover { next, samples } => (
                    *samples,
                    self.decoder.recover(next, *samples, &mut self.pcm),
                ),
                Playout::Conceal(samples) => {
                    (*samples, self.decoder.conceal(*samples, &mut self.pcm))
                }
                Playout::Silence(samples) => {
                    self.pcm.resize(start + samples * 2, 0.0);
                    (*samples, Ok(()))
                }
            };
            if let Err(error) = result {
                // A broken packet still takes its time.
                tracing::debug!(%error, "voice packet not decoded");
                self.pcm.truncate(start);
                self.pcm.resize(start + samples * 2, 0.0);
            }
            if matches!(step, Playout::Decode(_)) {
                match self.jitter.adjust(now) {
                    Adjust::Keep => {}
                    Adjust::Shrink { force } => stretch(&mut self.pcm, start, true, force),
                    Adjust::Grow => stretch(&mut self.pcm, start, false, false),
                }
            }
        }
    }
}

#[derive(Default)]
struct Ducking {
    active: bool,
    exempt: HashSet<String>,
    until: Option<Instant>,
}

pub(crate) struct Mixer {
    new_decoder: NewDecoder,
    sources: HashMap<String, Source>,
    settings: PlaybackSettings,
    deafened: bool,
    ducking: Ducking,
    stage: HashMap<String, f32>,
    pub(crate) scene: Scene,
    master: SmoothGain,
    limiter: Limiter,
}

impl Mixer {
    pub(crate) fn new(opus: Arc<OpusLibrary>, settings: PlaybackSettings) -> Self {
        Self::with_decoder(
            Box::new(move || Ok(Box::new(VoiceDecoder::new(Arc::clone(&opus))?))),
            settings,
        )
    }

    pub(crate) fn with_decoder(new_decoder: NewDecoder, settings: PlaybackSettings) -> Self {
        Self {
            new_decoder,
            sources: HashMap::new(),
            settings,
            deafened: false,
            ducking: Ducking::default(),
            stage: HashMap::new(),
            scene: Scene::default(),
            master: SmoothGain::default(),
            limiter: Limiter::new(),
        }
    }

    pub(crate) fn set_settings(&mut self, settings: PlaybackSettings) {
        self.settings = settings;
    }

    #[cfg(test)]
    pub(crate) fn is_deafened(&self) -> bool {
        self.deafened
    }

    pub(crate) fn set_deafened(&mut self, deafened: bool) {
        self.deafened = deafened;
    }

    /// Adds a source, or updates who a known one belongs to.
    pub(crate) fn set_source(
        &mut self,
        id: &str,
        info: SourceInfo,
        now: Instant,
    ) -> Result<(), String> {
        if let Some(source) = self.sources.get_mut(id) {
            source.info = info;
            return Ok(());
        }
        let source = Source {
            info,
            jitter: JitterBuffer::new(now),
            decoder: (self.new_decoder)()?,
            pcm: Vec::new(),
            level: 0.0,
            normalizer: Normalizer::new(),
            gain: SmoothGain::default(),
            panner: None,
        };
        self.sources.insert(id.to_owned(), source);
        Ok(())
    }

    pub(crate) fn remove_source(&mut self, id: &str) {
        self.sources.remove(id);
    }

    pub(crate) fn clear_sources(&mut self) {
        self.sources.clear();
        self.scene.clear();
        self.ducking = Ducking::default();
        self.stage.clear();
    }

    /// Packets of unknown sources are dropped.
    pub(crate) fn push(
        &mut self,
        id: &str,
        sequence: u16,
        timestamp: u32,
        payload: &[u8],
        now: Instant,
    ) {
        if let Some(source) = self.sources.get_mut(id) {
            source.jitter.push(sequence, timestamp, payload, now);
        }
    }

    pub(crate) fn set_ducking(&mut self, active: bool, exempt: HashSet<String>, now: Instant) {
        if active {
            self.ducking = Ducking {
                active,
                exempt,
                until: None,
            };
        } else if self.ducking.active && self.ducking.until.is_none() {
            self.ducking.until = Some(now + DUCK_HOLD);
        }
    }

    pub(crate) fn set_stage_gains(&mut self, gains: HashMap<String, f32>) {
        self.stage = gains;
    }

    pub(crate) fn set_listener(&mut self, listener: Option<Listener>, now: Instant) {
        self.scene.set_listener(listener, now);
    }

    pub(crate) fn set_position(&mut self, client_id: &str, position: Position, now: Instant) {
        self.scene.set_remote(client_id, position, now);
    }

    pub(crate) fn levels(&self) -> Vec<(String, f32)> {
        self.sources
            .iter()
            .map(|(id, source)| (id.clone(), source.level))
            .collect()
    }

    pub(crate) fn stats(&self, id: &str) -> Option<JitterStats> {
        self.sources.get(id).map(|source| source.jitter.stats())
    }

    /// Volume, mute, block, ducking and stage gain of one source.
    fn source_gain(&self, info: &SourceInfo) -> f32 {
        let user = &info.user_id;
        let settings = &self.settings;
        let (volumes, muted) = match info.kind {
            SourceKind::Voice => (&settings.user_volumes, &settings.muted_users),
            SourceKind::Share => (&settings.share_volumes, &settings.muted_shares),
        };
        if muted.contains(user) || settings.blocked_users.contains(user) {
            return 0.0;
        }
        let mut gain = personal_volume_gain(volumes.get(user).copied().unwrap_or(100.0));
        if self.ducking.active && !self.ducking.exempt.contains(user) {
            gain *= DUCK_FACTOR;
        }
        if info.kind == SourceKind::Share
            && let Some(stage) = self.stage.get(&info.client_id)
            && stage.is_finite()
        {
            gain *= stage.clamp(0.0, 1.0);
        }
        gain
    }

    /// Mixes the next 10 ms. Everything keeps running while deafened, so
    /// levels stay live and nothing old plays afterwards.
    pub(crate) fn mix(&mut self, now: Instant) -> [f32; BLOCK * 2] {
        if self.ducking.until.is_some_and(|until| now >= until) {
            self.ducking = Ducking::default();
        }
        self.scene.expire(now);
        let mut bus = [0.0; BLOCK * 2];
        let mut block = [0.0; BLOCK * 2];
        let mut sources = std::mem::take(&mut self.sources);
        for source in sources.values_mut() {
            source.fill(now);
            block.copy_from_slice(&source.pcm[..BLOCK * 2]);
            source.pcm.drain(..BLOCK * 2);
            source.level = rms(&block).min(1.0);
            let voice = source.info.kind == SourceKind::Voice;
            if voice && self.settings.normalize {
                source.normalizer.process(source.level, &mut block);
            }
            source
                .gain
                .apply(self.source_gain(&source.info), &mut block);
            let placement = (voice && self.settings.positional)
                .then(|| self.scene.placement(&source.info.client_id, now))
                .flatten();
            match placement {
                Some(placement) => source
                    .panner
                    .get_or_insert_with(|| Panner::new(placement))
                    .process(placement, &mut block),
                None => source.panner = None,
            }
            for (sum, sample) in bus.iter_mut().zip(&block) {
                *sum += sample;
            }
        }
        self.sources = sources;
        let volume = if self.deafened {
            0.0
        } else {
            self.settings.volume.clamp(0.0, 2.0)
        };
        self.master.apply(volume, &mut bus);
        if self.settings.limiter {
            self.limiter.process(&mut bus);
        }
        for sample in &mut bus {
            *sample = if sample.is_finite() {
                sample.clamp(-1.0, 1.0)
            } else {
                0.0
            };
        }
        bus
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Plays every packet as its second byte in percent.
    struct Constant;

    impl Decode for Constant {
        fn decode(&mut self, packet: &[u8], out: &mut Vec<f32>) -> Result<(), String> {
            let value = f32::from(*packet.get(1).ok_or("short")?) / 100.0;
            out.resize(out.len() + 1920, value);
            Ok(())
        }
        fn recover(&mut self, next: &[u8], _: usize, out: &mut Vec<f32>) -> Result<(), String> {
            self.decode(next, out)
        }
        fn conceal(&mut self, samples: usize, out: &mut Vec<f32>) -> Result<(), String> {
            out.resize(out.len() + samples * 2, 0.0);
            Ok(())
        }
    }

    struct Room {
        mixer: Mixer,
        now: Instant,
        frame: u32,
        /// Source ID and constant amplitude in percent.
        talking: Vec<(&'static str, u8)>,
    }

    impl Room {
        fn new(settings: PlaybackSettings) -> Self {
            let mixer = Mixer::with_decoder(Box::new(|| Ok(Box::new(Constant))), settings);
            Self {
                mixer,
                now: Instant::now(),
                frame: 0,
                talking: Vec::new(),
            }
        }

        fn join(&mut self, id: &'static str, kind: SourceKind, amplitude: u8) {
            let info = SourceInfo {
                kind,
                client_id: id.to_owned(),
                user_id: format!("user-{id}"),
            };
            self.mixer.set_source(id, info, self.now).unwrap();
            self.talking.push((id, amplitude));
        }

        /// Runs 20 ms steps and returns the last output sample.
        fn run(&mut self, frames: u32) -> f32 {
            let mut last = 0.0;
            for _ in 0..frames {
                for (id, amplitude) in &self.talking {
                    self.mixer.push(
                        id,
                        self.frame as u16,
                        self.frame * 960,
                        &[0xF8, *amplitude, 0],
                        self.now,
                    );
                }
                self.frame += 1;
                for _ in 0..2 {
                    last = self.mixer.mix(self.now)[BLOCK * 2 - 1];
                    self.now += Duration::from_millis(10);
                }
            }
            last
        }
    }

    fn plain() -> PlaybackSettings {
        PlaybackSettings {
            limiter: false,
            ..PlaybackSettings::default()
        }
    }

    fn close(a: f32, b: f32) -> bool {
        (a - b).abs() < 1e-4
    }

    #[test]
    fn mixes_sources_with_their_own_volume_and_mute() {
        let mut room = Room::new(plain());
        room.join("1", SourceKind::Voice, 10);
        room.join("2", SourceKind::Voice, 20);
        assert!(close(room.run(20), 0.3));
        let mut settings = plain();
        settings.user_volumes.insert("user-1".into(), 200.0);
        settings.muted_users.insert("user-2".into());
        room.mixer.set_settings(settings);
        assert!(close(room.run(2), 1.0), "0.1 at +20 dB");
        let levels: HashMap<_, _> = room.mixer.levels().into_iter().collect();
        assert!(
            close(levels["2"], 0.2),
            "a muted speaker still shows a level"
        );
    }

    #[test]
    fn share_audio_has_its_own_controls_but_a_block_hits_both() {
        let mut settings = plain();
        settings.muted_users.insert("user-1".into());
        settings.share_volumes.insert("user-1".into(), 50.0);
        let mut room = Room::new(settings.clone());
        room.join("1", SourceKind::Share, 40);
        assert!(close(room.run(20), 0.1));
        room.mixer
            .set_stage_gains(HashMap::from([("1".into(), 0.5)]));
        assert!(close(room.run(2), 0.05));
        settings.blocked_users.insert("user-1".into());
        room.mixer.set_settings(settings);
        assert!(close(room.run(2), 0.0));
    }

    #[test]
    fn ducking_spares_priority_speakers_and_ends_after_a_pause() {
        let mut room = Room::new(plain());
        room.join("1", SourceKind::Voice, 10);
        room.join("2", SourceKind::Voice, 40);
        room.run(20);
        let exempt = HashSet::from(["user-1".to_owned()]);
        room.mixer.set_ducking(true, exempt, room.now);
        assert!(close(room.run(2), 0.2), "0.1 + 0.4 / 4");
        room.mixer.set_ducking(false, HashSet::new(), room.now);
        assert!(close(room.run(20), 0.2), "still held after 400 ms");
        room.mixer.set_ducking(false, HashSet::new(), room.now);
        assert!(
            close(room.run(8), 0.5),
            "repeating the call does not extend it"
        );
    }

    #[test]
    fn deafen_and_output_volume() {
        let mut room = Room::new(plain());
        room.join("1", SourceKind::Voice, 10);
        room.run(20);
        room.mixer.set_deafened(true);
        assert_eq!(room.run(2), 0.0);
        room.mixer.set_deafened(false);
        room.mixer.set_settings(PlaybackSettings {
            volume: 2.0,
            ..plain()
        });
        assert!(close(room.run(2), 0.2));
    }

    #[test]
    fn position_only_moves_voices_when_enabled() {
        let mut room = Room::new(PlaybackSettings {
            positional: true,
            ..plain()
        });
        room.join("1", SourceKind::Voice, 10);
        room.run(20);
        let place = |x| Position {
            context: "map".into(),
            at: [x, 0.0, 0.0],
        };
        let listener = Listener {
            position: place(0.0),
            forward: [0.0, 0.0, -1.0],
            up: [0.0, 1.0, 0.0],
        };
        room.mixer.set_listener(Some(listener), room.now);
        room.mixer.set_position("1", place(13.0), room.now);
        assert!(close(room.run(20), 0.025), "a quarter at distance 13");
        room.mixer.set_settings(plain());
        assert!(close(room.run(2), 0.1));
    }

    #[test]
    fn unknown_sources_and_broken_packets_stay_silent() {
        let mut room = Room::new(plain());
        room.talking.push(("ghost", 50));
        assert_eq!(room.run(10), 0.0);
        room.join("1", SourceKind::Voice, 10);
        for n in 0..10 {
            room.mixer
                .push("1", n, u32::from(n) * 960, &[0xF8], room.now);
        }
        room.talking.clear();
        assert_eq!(room.run(10), 0.0);
    }
}
