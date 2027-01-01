//! The user's own camera and screen on their way to the others: the media
//! session's side of it. [`OwnVideo`] opens the devices.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use noxa_client::desktop::{
    AudioMode, AudioPacket, CaptureError, NativeAudioSession, NativeCaptureSession,
    native_share_decision,
};
use noxa_client::runtime::set_video_quality;
use noxa_client_media::quality::{Level, VideoQuality, next_audio_timestamp};
use noxa_client_media::{Codec, EncodedFrame, LinkState, Slot};
use noxa_client_video::quality::publication_codecs;
use noxa_client_video::{RgbaFrame, RtpClock, VideoCodec};
use noxa_netproto::{MediaLimits, VideoStream, VideoStreamControl};
use noxa_ui::{ToastTone, VideoTileKind};

use super::events::wake_repaint;
use super::own_video::{NO_SOUND, OwnVideo, SoundSink, VideoSink};
use super::voice_session::{Actor, Note, Place, Target, lock};
use super::voice_video::control;

/// A camera or screen goes on by itself only after an interruption this short.
/// Later it would surprise.
const RESUME: Duration = Duration::from_secs(30);
const MEASURE: Duration = Duration::from_secs(1);
/// The own picture on the stage.
const PREVIEW: Duration = Duration::from_millis(66);
const MINIMIZED: &str = "The shared window is minimized; viewers see its last picture.";

/// The own picture, for the window.
#[derive(Default)]
pub(super) struct OwnPicture {
    size: Mutex<Option<[u32; 2]>>,
    picture: Mutex<Option<Arc<RgbaFrame>>>,
}

impl PartialEq for OwnPicture {
    fn eq(&self, other: &Self) -> bool {
        std::ptr::eq(self, other)
    }
}

impl OwnPicture {
    /// How large the window shows it, in pixels; `None`: nobody sees it.
    pub(super) fn show(&self, size: Option<[u32; 2]>) {
        *lock(&self.size) = size;
    }

    pub(super) fn picture(&self) -> Option<Arc<RgbaFrame>> {
        lock(&self.picture).clone()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum OwnState {
    Starting,
    Live,
    /// There is no connection; nothing is captured.
    Waiting,
}

/// What left the encoder since it was asked the last time.
#[derive(Default)]
struct Sent {
    bytes: AtomicU64,
    frames: AtomicU64,
    width: AtomicU32,
    height: AtomicU32,
}

impl Sent {
    fn count(&self, bytes: usize, width: u32, height: u32) {
        self.bytes.fetch_add(bytes as u64, Ordering::Relaxed);
        self.frames.fetch_add(1, Ordering::Relaxed);
        self.width.store(width, Ordering::Relaxed);
        self.height.store(height, Ordering::Relaxed);
    }
}

/// How the own picture is sent, measured over about a second.
#[derive(Debug, Clone, Default, PartialEq)]
pub(super) struct Sending {
    pub width: u32,
    pub height: u32,
    pub fps: f32,
    pub bitrate: u64,
}

/// What the window shows of the own camera or screen.
#[derive(Clone, PartialEq)]
pub(super) struct OwnView {
    pub client: String,
    pub kind: VideoTileKind,
    pub state: OwnState,
    pub notice: &'static str,
    /// Why it is not sent as it was asked for.
    pub reduced: &'static str,
    /// What is shown, for people.
    pub source: String,
    pub sound: AudioMode,
    pub sending: Sending,
    pub viewers: Vec<String>,
    /// Also those whose names we may not know; `None`: nobody counts them.
    pub viewer_count: Option<u32>,
    pub picture: Arc<OwnPicture>,
}

struct Share {
    video: Arc<dyn OwnVideo>,
    client: String,
    /// Names this start in the answers to it.
    number: u64,
    /// The server's number of this publication; 0 while it knows none.
    generation: u64,
    codec: Option<Codec>,
    running: Option<Arc<dyn NativeCaptureSession>>,
    /// False once the running capture may not send any more.
    alive: Arc<AtomicBool>,
    clock: Arc<Mutex<RtpClock>>,
    /// The timestamps of its sound count from here.
    started: Instant,
    quality: VideoQuality,
    /// Whether anybody watches; its sound reads it, too.
    wanted: Arc<AtomicBool>,
    viewers: Vec<String>,
    viewer_count: Option<u32>,
    sent: Arc<Sent>,
    sending: Sending,
    /// The server allows less than what was asked for.
    limited: bool,
    /// It was started by itself after an interruption, which has to be said.
    again: bool,
    restarts: usize,
    minimized: bool,
    sound_asked: bool,
    sound: Option<Arc<dyn NativeAudioSession>>,
    picture: Arc<OwnPicture>,
}

impl Share {
    fn new(video: Arc<dyn OwnVideo>, client: String, top: Level, again: bool) -> Self {
        let now = Instant::now();
        Self {
            video,
            client,
            number: 0,
            generation: 0,
            codec: None,
            running: None,
            alive: Arc::default(),
            clock: Arc::new(Mutex::new(RtpClock::new(now))),
            started: now,
            quality: VideoQuality::new(top, now),
            wanted: Arc::new(AtomicBool::new(true)),
            viewers: Vec::new(),
            viewer_count: None,
            sent: Arc::default(),
            sending: Sending::default(),
            limited: false,
            again,
            restarts: 0,
            minimized: false,
            sound_asked: false,
            sound: None,
            picture: Arc::default(),
        }
    }

    fn wanted(&self) -> bool {
        self.wanted.load(Ordering::Relaxed)
    }

    fn stop(&mut self) {
        {
            // A frame on its way is handed over before, never after: the next
            // command can announce another codec.
            let _clock = lock(&self.clock);
            self.alive.store(false, Ordering::Relaxed);
        }
        if let Some(running) = self.running.take() {
            // Waits for the thread of the encoder.
            tokio::task::spawn_blocking(move || running.close());
        }
    }

    fn stop_sound(&mut self) {
        self.sound_asked = false;
        if let Some(sound) = self.sound.take() {
            tokio::task::spawn_blocking(move || sound.close());
        }
    }

    fn view(&self, slot: Slot) -> OwnView {
        let state = match (&self.running, self.number) {
            (Some(_), _) => OwnState::Live,
            // It can be a long wait, so the button stays free.
            (None, 0) => OwnState::Waiting,
            (None, _) => OwnState::Starting,
        };
        let notice = match state {
            OwnState::Starting => "Starting…",
            OwnState::Waiting => "Waiting for the connection…",
            _ if self.minimized => MINIMIZED,
            _ if !self.wanted() => "Waiting for viewers · upload paused",
            _ => "",
        };
        let running = self.running.as_ref().filter(|_| self.wanted());
        let reduced = match running {
            None => "",
            Some(_) if self.quality.reduced() => {
                "Quality reduced by the available network bandwidth."
            }
            Some(_) if self.limited => "Server video limits apply to this share.",
            Some(running) if !running.info().hardware => {
                "The picture is encoded without graphics hardware; this uses more CPU."
            }
            Some(_) => "",
        };
        OwnView {
            client: self.client.clone(),
            kind: kind(slot),
            state,
            notice,
            reduced,
            source: self.video.name(),
            sound: self.sound.as_ref().map_or(AudioMode::None, |s| s.mode()),
            sending: self.sending.clone(),
            viewers: self.viewers.clone(),
            viewer_count: self.viewer_count,
            picture: Arc::clone(&self.picture),
        }
    }
}

/// Where a share was when the connection was lost.
#[derive(Clone, PartialEq)]
struct Whereabouts {
    tab: String,
    channel: i64,
    /// The server gives it back only when it resumes the session.
    client: String,
}

struct Lost {
    video: Arc<dyn OwnVideo>,
    at: Instant,
    here: Whereabouts,
    picture: Arc<OwnPicture>,
}

impl Lost {
    fn resumes(&self, now: Instant, here: Option<&Whereabouts>) -> bool {
        now.duration_since(self.at) <= RESUME && here == Some(&self.here)
    }
}

#[derive(Default)]
pub(super) struct Shares {
    shares: BTreeMap<Slot, Share>,
    lost: BTreeMap<Slot, Lost>,
    /// Since when a channel's connection does not carry anything.
    broken: Option<Instant>,
    numbers: u64,
    measured: Option<Instant>,
}

impl Shares {
    /// Shares wait for the connection to come back.
    pub(super) fn waiting(&self) -> bool {
        !self.lost.is_empty()
    }

    pub(super) fn views(&self) -> Vec<OwnView> {
        let running = self.shares.iter().map(|(slot, share)| share.view(*slot));
        let lost = self.lost.iter().map(|(slot, lost)| OwnView {
            client: lost.here.client.clone(),
            kind: kind(*slot),
            state: OwnState::Waiting,
            notice: "The connection is lost; nothing is sent.",
            reduced: "",
            source: lost.video.name(),
            sound: AudioMode::None,
            sending: Sending::default(),
            viewers: Vec::new(),
            viewer_count: None,
            picture: Arc::clone(&lost.picture),
        });
        running.chain(lost).collect()
    }

    fn number(&mut self) -> u64 {
        self.numbers += 1;
        self.numbers
    }
}

fn kind(slot: Slot) -> VideoTileKind {
    match slot {
        Slot::Cam => VideoTileKind::Camera,
        _ => VideoTileKind::ScreenShare,
    }
}

fn title(slot: Slot) -> &'static str {
    match slot {
        Slot::Cam => "Camera",
        _ => "Screen sharing",
    }
}

/// Why it ended, for people.
fn ended(slot: Slot, error: &CaptureError) -> (String, ToastTone) {
    match error {
        CaptureError::SourceClosed if slot == Slot::Cam => {
            ("The camera was unplugged.".to_owned(), ToastTone::Warn)
        }
        CaptureError::SourceClosed => (
            "The shared window or screen is gone, so sharing ended.".to_owned(),
            ToastTone::Info,
        ),
        error if slot == Slot::Cam => (format!("The camera is off: {error}"), ToastTone::Error),
        error => (
            format!("Native screen capture failed: {error}"),
            ToastTone::Error,
        ),
    }
}

impl Actor {
    /// Starts to send a camera or screen, or stops it.
    pub(super) fn share_video(&mut self, slot: Slot, video: Option<Arc<dyn OwnVideo>>) {
        self.shares.lost.remove(&slot);
        let Some(video) = video else {
            return self.stop_share(slot);
        };
        if self.session.is_none() {
            let text = "Join a voice channel or a call first.".to_owned();
            return self.tell(title(slot), text, ToastTone::Info);
        }
        // Another source or setting: the publication stays as it is.
        let known = self.shares.shares.get(&slot).and_then(|s| s.codec);
        if let Some(codec) = known {
            let top = self.top(&*video);
            if let Some(share) = self.shares.shares.get_mut(&slot) {
                share.stop_sound();
                share.video = video;
                share.quality = VideoQuality::new(top, Instant::now());
                share.restarts = 0;
            }
            self.silence(slot);
            self.run_share(slot, codec);
        } else {
            self.stop_share(slot);
            self.start_share(slot, video, false);
        }
    }

    fn start_share(&mut self, slot: Slot, video: Arc<dyn OwnVideo>, again: bool) {
        let client = self.my_id().unwrap_or_default();
        let top = self.top(&*video);
        if self.shares.shares.is_empty() {
            self.shares.broken = None; // nothing was interrupted
        }
        let share = Share::new(video, client, top, again);
        self.shares.shares.insert(slot, share);
        self.publish_share(slot);
    }

    /// The server's limits; a private call has none.
    fn limits(&mut self) -> MediaLimits {
        if self.channel_here().is_none() {
            return MediaLimits::default();
        }
        let cm = self.cm();
        cm.map_or_else(MediaLimits::default, |cm| cm.media_limits_snapshot())
    }

    fn top(&mut self, video: &dyn OwnVideo) -> Level {
        video.top(self.limits(), self.settings.low_bandwidth)
    }

    /// The server's limits or the low-bandwidth mode changed.
    pub(super) fn shares_limits_changed(&mut self) {
        let (limits, low) = (self.limits(), self.settings.low_bandwidth);
        for share in self.shares.shares.values_mut() {
            let top = share.video.top(limits, low);
            share.limited = top != share.video.top(MediaLimits::default(), low);
            share.quality.set_top(top, share.running.as_deref());
        }
    }

    /// The sound of a screen is not sent any more.
    fn silence(&self, slot: Slot) {
        if slot == Slot::Screen {
            self.unpublish(Slot::ScreenAudio);
        }
    }

    fn unpublish(&self, slot: Slot) {
        match self.session.as_ref().and_then(|s| s.target.as_ref()) {
            Some(Target::Voice(handle)) => handle.unpublish(slot),
            Some(Target::Call(handle)) => handle.unpublish(slot),
            _ => {}
        }
    }

    fn stop_share(&mut self, slot: Slot) {
        let Some(mut share) = self.shares.shares.remove(&slot) else {
            return;
        };
        share.stop();
        share.stop_sound();
        self.unpublish(slot);
        self.silence(slot);
        if share.generation != 0
            && let Some(cm) = self.cm()
        {
            let request = VideoStreamControl {
                action: "publish".to_owned(),
                slot: slot.as_str().to_owned(),
                generation: share.generation,
                ..VideoStreamControl::default()
            };
            tokio::spawn(async move {
                if let Err(error) = control(&cm, request).await {
                    tracing::debug!(%error, "the end of a stream was not told");
                }
            });
        }
    }

    /// The place is left: nothing is sent any more.
    pub(super) fn end_shares(&mut self) {
        self.shares.broken = None;
        for slot in [Slot::Cam, Slot::Screen] {
            self.stop_share(slot);
        }
    }

    /// Also nothing goes on by itself.
    pub(super) fn forget_shares(&mut self) {
        self.shares.lost.clear();
        self.end_shares();
    }

    /// The connection is gone. The captures stop at once; they start again
    /// only in the same place and soon.
    pub(super) fn shares_interrupted(&mut self) {
        let Some(channel) = self.channel_here() else {
            return self.end_shares();
        };
        let at = self.shares.broken.take().unwrap_or_else(Instant::now);
        for (slot, mut share) in std::mem::take(&mut self.shares.shares) {
            share.stop();
            share.stop_sound();
            *lock(&share.picture.picture) = None;
            let lost = Lost {
                video: Arc::clone(&share.video),
                at,
                here: Whereabouts {
                    tab: self.tab.clone(),
                    channel,
                    client: std::mem::take(&mut share.client),
                },
                picture: Arc::clone(&share.picture),
            };
            self.shares.lost.insert(slot, lost);
        }
    }

    fn channel_here(&self) -> Option<i64> {
        match self.session.as_ref()?.place {
            Place::Channel(channel) => Some(channel),
            Place::Call(_) => None,
        }
    }

    pub(super) fn shares_connected(&mut self, state: LinkState) {
        let channel = self.channel_here();
        if state != LinkState::Connected {
            if channel.is_some() {
                self.shares.broken.get_or_insert_with(Instant::now);
            }
            return;
        }
        self.shares.broken = None;
        let waiting = self.shares.shares.iter().filter(|(_, s)| s.number == 0);
        let waiting: Vec<Slot> = waiting.map(|(slot, _)| *slot).collect();
        for slot in waiting {
            self.publish_share(slot);
        }
        if channel.is_some()
            && self.settings.low_bandwidth
            && let Some(cm) = self.cm()
        {
            // The server forgets it with the connection.
            tokio::spawn(async move {
                if let Err(error) = set_video_quality(&cm, "low").await {
                    tracing::warn!(%error, "the low-bandwidth mode was not told");
                }
            });
        }
        if self.shares.lost.is_empty() {
            return;
        }
        let here = channel
            .zip(self.my_id())
            .map(|(channel, client)| Whereabouts {
                tab: self.tab.clone(),
                channel,
                client,
            });
        let now = Instant::now();
        for (slot, lost) in std::mem::take(&mut self.shares.lost) {
            if lost.resumes(now, here.as_ref()) {
                self.start_share(slot, lost.video, true);
            } else {
                self.stays_off(slot);
            }
        }
    }

    fn stays_off(&self, slot: Slot) {
        let what = match slot {
            Slot::Cam => "Your camera",
            _ => "Your screen share",
        };
        let text = format!("{what} stays off after the lost connection. Start it again yourself.");
        self.tell(title(slot), text, ToastTone::Warn);
    }

    /// Announces the share and learns the codec that everybody can watch.
    fn publish_share(&mut self, slot: Slot) {
        let Some(session) = self.session.as_ref().filter(|s| s.connected()) else {
            return; // `shares_connected` comes back to it
        };
        let channel = matches!(session.place, Place::Channel(_));
        let Some(cm) = self.cm() else {
            return;
        };
        let number = self.shares.number();
        let Some(share) = self.shares.shares.get_mut(&slot) else {
            return;
        };
        share.number = number;
        let video = Arc::clone(&share.video);
        let (codecs, notes) = (Arc::clone(&self.codecs), self.notes.clone());
        tokio::spawn(async move {
            let found = tokio::task::spawn_blocking(move || {
                let support = codecs.support();
                if channel {
                    video.codecs(&support)
                } else {
                    publication_codecs(&support, false)
                }
            });
            let found = found.await.unwrap_or_else(|_| vec![VideoCodec::Vp8]);
            let result = if channel {
                let caps = cm.session_snapshot().caps;
                let source = caps.stream_source_quality;
                let request = VideoStreamControl {
                    action: "publish".to_owned(),
                    slot: slot.as_str().to_owned(),
                    active: true,
                    quality_mode: if source { "source" } else { "" }.to_owned(),
                    codecs: if source && caps.stream_codec {
                        found.iter().map(|c| c.as_str().to_owned()).collect()
                    } else {
                        Vec::new()
                    },
                    ..VideoStreamControl::default()
                };
                let answer = control(&cm, request).await;
                answer.map(|a| {
                    let wanted = a.upload_active.unwrap_or(true);
                    (a.generation, codec(&a.codec), wanted)
                })
            } else {
                // shortcut: a call sends what this computer encodes best; every
                // app opens H.264 or VP8, ask the others when H.265 is added.
                Ok((0, codec(found[0].as_str()), true))
            };
            let _ = notes.send(Note::Published(number, slot, result));
        });
    }

    pub(super) fn published(
        &mut self,
        number: u64,
        slot: Slot,
        result: Result<(u64, Codec, bool), String>,
    ) {
        let share = self.shares.shares.get_mut(&slot);
        let Some(share) = share.filter(|s| s.number == number) else {
            // Stopped meanwhile: the server has to forget it, too.
            if let (Ok((generation, ..)), Some(cm)) = (result, self.cm())
                && generation != 0
            {
                let request = VideoStreamControl {
                    action: "publish".to_owned(),
                    slot: slot.as_str().to_owned(),
                    generation,
                    ..VideoStreamControl::default()
                };
                tokio::spawn(async move { control(&cm, request).await });
            }
            return;
        };
        match result {
            Ok((generation, codec, wanted)) => {
                share.generation = generation;
                share.wanted.store(wanted, Ordering::Relaxed);
                self.run_share(slot, codec);
            }
            Err(error) => {
                self.shares.shares.remove(&slot);
                self.tell(title(slot), error, ToastTone::Error);
            }
        }
    }

    /// Opens the source, anew if it already runs.
    fn run_share(&mut self, slot: Slot, codec: Codec) {
        let target = self.session.as_ref().and_then(|s| s.target.clone());
        let limits = self.limits();
        let low = self.settings.low_bandwidth;
        let number = self.shares.number();
        let (Some(share), Some(target)) = (self.shares.shares.get_mut(&slot), target) else {
            return;
        };
        share.stop();
        share.codec = Some(codec);
        share.number = number;
        share.alive = Arc::new(AtomicBool::new(true));
        match &target {
            Target::Voice(handle) => handle.publish(slot, codec),
            Target::Call(handle) => handle.publish(slot, codec),
            #[cfg(test)]
            Target::Test(_) => {}
        }
        let asked = share.video.top(MediaLimits::default(), low);
        let top = share.video.top(limits, low);
        share.limited = top != asked;
        let (alive, clock) = (Arc::clone(&share.alive), Arc::clone(&share.clock));
        let sent = Arc::clone(&share.sent);
        let outlet = Arc::clone(&self.outlet);
        let sink: VideoSink = Box::new(move |frame| {
            let mut clock = lock(&clock);
            if !alive.load(Ordering::Relaxed) {
                return; // stopped, or another capture goes on with the stream
            }
            sent.count(frame.data.len(), frame.width, frame.height);
            let video = EncodedFrame {
                codec,
                rtp_timestamp: clock.timestamp(frame.captured),
                data: frame.data.into(),
                keyframe: frame.keyframe,
                audio_level: None,
            };
            if let Some(target) = &*lock(&outlet) {
                target.send(slot, video);
            }
        });
        let format = match codec {
            Codec::H264 => VideoCodec::H264,
            _ => VideoCodec::Vp8,
        };
        let (video, level) = (Arc::clone(&share.video), share.quality.level());
        let notes = self.notes.clone();
        // Some cameras take seconds.
        tokio::task::spawn_blocking(move || {
            let result = video.open(format, level, limits, sink).map(Arc::from);
            let result = result.map(|running| (running, level));
            if let Err(unread) = notes.send(Note::Capturing(number, slot, result))
                && let Note::Capturing(_, _, Ok((running, _))) = unread.0
            {
                running.close();
            }
        });
    }

    pub(super) fn capturing(
        &mut self,
        number: u64,
        slot: Slot,
        result: Result<(Arc<dyn NativeCaptureSession>, Level), CaptureError>,
    ) {
        let share = self.shares.shares.get_mut(&slot);
        let share = share.filter(|s| s.number == number);
        match (share, result) {
            (Some(share), Ok((running, opened))) => {
                running.set_paused(!share.wanted());
                // What changed while it was opened.
                let level = share.quality.level();
                running.set_bitrate(level.bitrate);
                running.set_fps(level.fps as i32);
                if (level.max_width, level.max_height) != (opened.max_width, opened.max_height) {
                    running.set_max_size(level.max_width as i32, level.max_height as i32);
                }
                let picture = Arc::clone(&share.picture);
                let repaint = Arc::clone(&self.repaint);
                tokio::spawn(preview(Arc::downgrade(&running), picture, repaint));
                share.running = Some(running);
                let again = std::mem::take(&mut share.again);
                let first = !std::mem::replace(&mut share.sound_asked, true);
                if first {
                    self.open_sound(slot);
                }
                if again {
                    let text = match slot {
                        Slot::Cam => "The connection is back: your camera is on again.",
                        _ => "The connection is back: you are sharing again.",
                    };
                    self.tell(title(slot), text.to_owned(), ToastTone::Warn);
                }
            }
            (Some(share), Err(error)) => {
                let again = share.again;
                self.capture_failed(slot, &error);
                if again && !self.shares.shares.contains_key(&slot) {
                    self.stays_off(slot);
                }
            }
            (None, Ok((running, _))) => {
                tokio::task::spawn_blocking(move || running.close());
            }
            (None, Err(_)) => {}
        }
    }

    /// Opens the sound that belongs to the picture, if it was asked for.
    fn open_sound(&self, slot: Slot) {
        let Some(share) = self.shares.shares.get(&slot) else {
            return;
        };
        let (video, wanted) = (Arc::clone(&share.video), Arc::clone(&share.wanted));
        let (outlet, notes) = (Arc::clone(&self.outlet), self.notes.clone());
        // A reconnect reuses the source but creates a new audience flag.
        let audience = Arc::clone(&wanted);
        let start = share.started;
        let last = Mutex::new(None::<u32>);
        let sink: SoundSink = Arc::new(move |packet: AudioPacket| {
            let at = packet.captured.saturating_duration_since(start);
            let now = (at.as_micros() * 48 / 1000) as u32; // wraps like RTP does
            let mut last = lock(&last);
            let timestamp = next_audio_timestamp(last.is_some(), last.unwrap_or(0), now);
            *last = Some(timestamp);
            if !wanted.load(Ordering::Relaxed) {
                return;
            }
            let frame = EncodedFrame {
                codec: Codec::Opus,
                rtp_timestamp: timestamp,
                data: packet.data.into(),
                keyframe: false,
                audio_level: None,
            };
            if let Some(target) = &*lock(&outlet) {
                target.send(Slot::ScreenAudio, frame);
            }
        });
        tokio::task::spawn_blocking(move || {
            let (session, told) = video.sound(&sink);
            let session = session.map(Arc::from);
            if session.is_none() && told.is_none() {
                return; // it has none
            }
            if let Err(unread) = notes.send(Note::Sounding(slot, audience, session, told))
                && let Note::Sounding(_, _, Some(session), _) = unread.0
            {
                session.close();
            }
        });
    }

    pub(super) fn sounding(
        &mut self,
        slot: Slot,
        audience: &Arc<AtomicBool>,
        session: Option<Arc<dyn NativeAudioSession>>,
        told: Option<&'static str>,
    ) {
        let share = self.shares.shares.get_mut(&slot);
        let share = share
            .filter(|s| Arc::ptr_eq(&s.wanted, audience) && s.sound_asked && s.sound.is_none());
        let Some(share) = share else {
            if let Some(session) = session {
                tokio::task::spawn_blocking(move || session.close());
            }
            return;
        };
        if session.is_some() {
            share.sound = session;
            match self.session.as_ref().and_then(|s| s.target.as_ref()) {
                Some(Target::Voice(handle)) => handle.publish(Slot::ScreenAudio, Codec::Opus),
                Some(Target::Call(handle)) => handle.publish(Slot::ScreenAudio, Codec::Opus),
                _ => {}
            }
        }
        if let Some(text) = told {
            self.tell(title(slot), text.to_owned(), ToastTone::Warn);
        }
    }

    pub(super) fn keyframe_needed(&self, slot: Slot) {
        let share = self.shares.shares.get(&slot);
        if let Some(running) = share.and_then(|s| s.running.as_ref()) {
            running.request_keyframe();
        }
    }

    pub(super) fn target_bitrate(&mut self, slot: Slot, bitrate: i64) {
        if let Some(share) = self.shares.shares.get_mut(&slot) {
            let running = share.running.as_deref();
            share.quality.estimate(bitrate, Instant::now(), running);
        }
    }

    /// What the server says about our own streams: whether anybody watches,
    /// and with which codec all of them can.
    pub(super) fn own_streams_listed(&mut self, own: &str, streams: &[VideoStream]) {
        let mut changed = Vec::new();
        for (slot, share) in &mut self.shares.shares {
            let mut ours = streams.iter().filter(|s| s.publisher_id == own);
            let ours = ours.find(|s| s.slot == slot.as_str() && s.generation == share.generation);
            let Some(ours) = ours else {
                continue;
            };
            share.viewers.clone_from(&ours.viewers);
            share.viewer_count = ours.viewer_count.and_then(|n| u32::try_from(n).ok());
            let wanted = ours.upload_active.unwrap_or(true);
            if share.wanted.swap(wanted, Ordering::Relaxed) != wanted
                && let Some(running) = &share.running
            {
                running.set_paused(!wanted);
            }
            let now = codec(&ours.codec);
            if share.codec.is_some_and(|codec| codec != now) {
                changed.push((*slot, now));
            }
        }
        for (slot, codec) in changed {
            self.run_share(slot, codec);
        }
    }

    /// Every tick: looks after the captures and what waits for the connection.
    pub(super) fn shares_tick(&mut self, now: Instant) {
        let over = |at: Instant| now.duration_since(at) > RESUME;
        if self.shares.broken.is_some_and(over) {
            let slots: Vec<Slot> = self.shares.shares.keys().copied().collect();
            for slot in slots {
                self.stop_share(slot);
                self.stays_off(slot);
            }
        }
        let late = self.shares.lost.iter().filter(|(_, lost)| over(lost.at));
        let late: Vec<Slot> = late.map(|(slot, _)| *slot).collect();
        for slot in late {
            self.shares.lost.remove(&slot);
            self.stays_off(slot);
        }
        let shares = self.shares.shares.iter();
        let failed: Vec<_> = shares
            .filter_map(|(slot, s)| Some((*slot, s.running.as_ref()?.take_failure()?)))
            .collect();
        for (slot, error) in failed {
            self.capture_failed(slot, &error);
        }
        let since = self.shares.measured.map(|at| now.duration_since(at));
        if since.is_some_and(|since| since < MEASURE) {
            return;
        }
        let seconds = since.unwrap_or(MEASURE).as_secs_f32();
        self.shares.measured = Some(now);
        let mut told = Vec::new();
        for (slot, share) in &mut self.shares.shares {
            share.quality.tick(now, share.running.as_deref());
            let (bytes, frames) = (&share.sent.bytes, &share.sent.frames);
            share.sending = Sending {
                width: share.sent.width.load(Ordering::Relaxed),
                height: share.sent.height.load(Ordering::Relaxed),
                fps: frames.swap(0, Ordering::Relaxed) as f32 / seconds,
                bitrate: (bytes.swap(0, Ordering::Relaxed) as f32 * 8.0 / seconds) as u64,
            };
            if let Some(running) = &share.running {
                let minimized = running.stats().minimized;
                if minimized && !share.minimized {
                    told.push((*slot, MINIMIZED));
                }
                share.minimized = minimized;
            }
            let sound = share.sound.as_ref();
            if let Some(error) = sound.and_then(|s| s.take_failure()) {
                tracing::warn!(%error, "the sound of a screen share ended");
                share.stop_sound();
                // It is not asked for again by itself.
                share.sound_asked = true;
                told.push((*slot, NO_SOUND));
            }
        }
        for (slot, text) in told {
            if text == NO_SOUND {
                self.silence(slot);
            }
            self.tell(title(slot), text.to_owned(), ToastTone::Warn);
        }
    }

    /// A screen gets one more try, unless its window was closed. A camera that
    /// was unplugged is off.
    fn capture_failed(&mut self, slot: Slot, error: &CaptureError) {
        let Some(share) = self.shares.shares.get_mut(&slot) else {
            return;
        };
        let again = slot != Slot::Cam && native_share_decision(error, share.restarts) == "restart";
        if let (true, Some(codec)) = (again, share.codec) {
            tracing::warn!(%error, "the screen capture is started again");
            share.restarts += 1;
            self.run_share(slot, codec);
            return;
        }
        self.stop_share(slot);
        let (text, tone) = ended(slot, error);
        self.tell(title(slot), text, tone);
    }
}

/// Shows the own picture on the stage until the capture ends.
async fn preview(
    running: Weak<dyn NativeCaptureSession>,
    view: Arc<OwnPicture>,
    repaint: Arc<Mutex<Option<egui::Context>>>,
) {
    loop {
        tokio::time::sleep(PREVIEW).await;
        let Some(running) = running.upgrade() else {
            return;
        };
        let size = *lock(&view.size);
        let Some([width, height]) = size else {
            continue;
        };
        // Scaling a whole screen takes some milliseconds.
        let image = tokio::task::spawn_blocking(move || {
            let most = |length: u32| length.min(4096) as i32;
            running.preview(most(width), most(height))
        });
        let Ok(Some(image)) = image.await else {
            continue;
        };
        let old = view.picture();
        if old
            .as_ref()
            .is_some_and(|old| old.rgba == image.rgba && old.width == image.width)
        {
            continue;
        }
        // Another capture counts on, or its first picture would not be drawn.
        let seq = old.map_or(0, |old| old.seq + 1);
        let picture = RgbaFrame {
            seq,
            width: image.width,
            height: image.height,
            video_width: image.width,
            video_height: image.height,
            rtp_timestamp: 0,
            rgba: image.rgba,
        };
        *lock(&view.picture) = Some(Arc::new(picture));
        wake_repaint(&repaint);
    }
}

fn codec(name: &str) -> Codec {
    match name {
        "h264" => Codec::H264,
        _ => Codec::Vp8,
    }
}

#[cfg(test)]
mod tests {
    use noxa_client::desktop::{CaptureStats, EncoderInfo, OverlayImage, Scene};
    use noxa_client_video::EncodedFrame as VideoFrame;
    use tokio::sync::mpsc;

    use super::super::voice_session::{Session, tests::actor};
    use super::*;

    /// A capture that fails when it is told to.
    #[derive(Default)]
    struct Fake {
        failure: Mutex<Option<CaptureError>>,
        closed: AtomicBool,
    }

    struct Running(Arc<Fake>);

    impl NativeCaptureSession for Running {
        fn request_keyframe(&self) {}
        fn set_paused(&self, _: bool) {}
        fn set_fps(&self, _: i32) {}
        fn set_bitrate(&self, _: i64) {}
        fn set_max_size(&self, _: i32, _: i32) {}
        fn set_scene(&self, _: Scene, _: Vec<OverlayImage>) {}
        fn info(&self) -> EncoderInfo {
            EncoderInfo::default()
        }
        fn stats(&self) -> CaptureStats {
            CaptureStats::default()
        }
        fn take_failure(&self) -> Option<CaptureError> {
            lock(&self.0.failure).take()
        }
        fn close(&self) {
            self.0.closed.store(true, Ordering::Relaxed);
        }
    }

    /// Keeps every capture it opened and where its pictures go.
    #[derive(Default)]
    struct Source(Mutex<Vec<(Arc<Fake>, VideoSink)>>);

    impl Source {
        fn fail(&self, error: CaptureError) {
            *lock(&lock(&self.0).last().unwrap().0.failure) = Some(error);
        }

        fn send(&self, run: usize, byte: u8) {
            let now = Instant::now();
            (lock(&self.0)[run].1)(VideoFrame {
                codec: VideoCodec::Vp8,
                rtp_timestamp: 0,
                data: vec![byte],
                keyframe: true,
                captured: now,
                width: 2,
                height: 2,
            });
        }
    }

    impl OwnVideo for Source {
        fn top(&self, _: MediaLimits, _: bool) -> Level {
            Level {
                max_width: 640,
                max_height: 360,
                fps: 30,
                bitrate: 1_000_000,
            }
        }

        fn open(
            &self,
            _: VideoCodec,
            _: Level,
            _: MediaLimits,
            sink: VideoSink,
        ) -> Result<Box<dyn NativeCaptureSession>, CaptureError> {
            let fake = Arc::new(Fake::default());
            lock(&self.0).push((Arc::clone(&fake), sink));
            Ok(Box::new(Running(fake)))
        }
    }

    struct Room {
        actor: Actor,
        notes: mpsc::UnboundedReceiver<Note>,
        sent: mpsc::UnboundedReceiver<EncodedFrame>,
        source: Arc<Source>,
    }

    /// A channel in which `slot` was just published.
    fn room(slot: Slot) -> Room {
        let (mut actor, _) = actor();
        let (note, notes) = mpsc::unbounded_channel();
        actor.notes = note;
        let (target, sent) = mpsc::unbounded_channel();
        let mut session = Session::new(Place::Channel(1));
        session.target = Some(Target::Test(target.clone()));
        actor.session = Some(session);
        *lock(&actor.outlet) = Some(Target::Test(target));
        let source = Arc::new(Source::default());
        actor.share_video(slot, Some(Arc::clone(&source) as _));
        Room {
            actor,
            notes,
            sent,
            source,
        }
    }

    impl Room {
        /// Waits until the source is open.
        async fn opened(&mut self) {
            while let Some(note) = self.notes.recv().await {
                if let Note::Capturing(number, slot, result) = note {
                    self.actor.capturing(number, slot, result);
                    return;
                }
            }
        }

        fn state(&self) -> Option<OwnState> {
            Some(self.actor.shares.views().first()?.state)
        }
    }

    #[tokio::test]
    async fn a_broken_screen_starts_once_more_and_then_ends() {
        let mut room = room(Slot::Screen);
        assert_eq!(room.state(), Some(OwnState::Waiting));
        room.actor.run_share(Slot::Screen, Codec::Vp8);
        assert_eq!(room.state(), Some(OwnState::Starting));
        room.opened().await;
        assert_eq!(room.state(), Some(OwnState::Live));
        room.source.send(0, 1);
        assert_eq!(room.sent.try_recv().unwrap().data.as_ref(), [1]);
        let now = Instant::now();
        room.actor.shares_tick(now);
        let sending = room.actor.shares.views()[0].sending.clone();
        assert_eq!((sending.width, sending.height), (2, 2));
        assert_eq!((sending.fps, sending.bitrate), (1.0, 8));
        room.actor.shares_tick(now + MEASURE * 2);
        assert_eq!(room.actor.shares.views()[0].sending.bitrate, 0);

        let broken = || CaptureError::Backend("device lost".to_owned());
        room.source.fail(broken());
        room.actor.shares_tick(Instant::now());
        room.opened().await;
        assert_eq!(room.state(), Some(OwnState::Live));
        // What the first capture still has is not mixed in.
        room.source.send(0, 2);
        room.source.send(1, 3);
        assert_eq!(room.sent.try_recv().unwrap().data.as_ref(), [3]);

        room.source.fail(broken());
        room.actor.shares_tick(Instant::now());
        assert_eq!(room.state(), None);
        room.source.send(1, 4);
        assert!(room.sent.try_recv().is_err());
    }

    #[tokio::test]
    async fn a_closed_window_and_an_unplugged_camera_end_at_once() {
        for (slot, error) in [
            (Slot::Screen, CaptureError::SourceClosed),
            (Slot::Cam, CaptureError::Backend("unplugged".to_owned())),
        ] {
            let mut room = room(slot);
            room.actor.run_share(slot, Codec::Vp8);
            room.opened().await;
            room.source.fail(error);
            room.actor.shares_tick(Instant::now());
            assert_eq!(room.state(), None, "{slot:?}");
        }
    }

    #[tokio::test]
    async fn after_a_long_interruption_it_stays_off() {
        let mut room = room(Slot::Cam);
        room.actor.run_share(Slot::Cam, Codec::Vp8);
        room.opened().await;
        room.actor.shares_interrupted();
        // Nothing leaves the computer while nobody knows who gets it.
        room.source.send(0, 1);
        assert!(room.sent.try_recv().is_err());
        assert_eq!(room.state(), Some(OwnState::Waiting));
        room.actor.shares_tick(Instant::now());
        assert!(room.actor.shares.waiting());
        room.actor
            .shares_tick(Instant::now() + RESUME + Duration::from_secs(1));
        assert!(!room.actor.shares.waiting());
        assert_eq!(room.state(), None);
    }

    #[test]
    fn it_goes_on_only_soon_and_in_the_same_place() {
        let here = Whereabouts {
            tab: "tab-1".to_owned(),
            channel: 3,
            client: "me".to_owned(),
        };
        let at = Instant::now();
        let lost = Lost {
            video: Arc::new(Source::default()),
            at,
            here: here.clone(),
            picture: Arc::default(),
        };
        assert!(lost.resumes(at + RESUME, Some(&here)));
        assert!(!lost.resumes(at + RESUME + Duration::from_secs(1), Some(&here)));
        assert!(!lost.resumes(at, None));
        for other in [
            Whereabouts {
                tab: "tab-2".to_owned(),
                ..here.clone()
            },
            Whereabouts {
                channel: 4,
                ..here.clone()
            },
            // The server did not resume the session.
            Whereabouts {
                client: "new".to_owned(),
                ..here.clone()
            },
        ] {
            assert!(!lost.resumes(at, Some(&other)));
        }
    }
}
