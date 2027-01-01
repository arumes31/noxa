//! Cameras and screens of the others. In a channel this user chooses what to
//! watch, and the server sends nothing else; in a private call everybody sees
//! what the others share. What nobody looks at is not decoded.

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use noxa_client::runtime::ConnManager;
use noxa_client::runtime::media_control::video_stream_control;
use noxa_client::runtime::set_stream_video_quality;
use noxa_client_media::{Codec, ReceivedFrame, Slot};
use noxa_client_video::quality::receiver_codecs;
use noxa_client_video::{EncodedFrame, RgbaFrame, VideoCodec, VideoReceiver};
use noxa_netproto::{MEDIA_E2EE_CODEC_VERSION, VideoStream, VideoStreamControl, VideoStreamResult};
use noxa_ui::{StreamQuality, StreamWatch, ToastTone, VideoTileKind};
use serde_json::Value;

use super::events::wake_repaint;
use super::voice_session::{Actor, Note, Notice, Place, Target, lock};

const POLL: Duration = Duration::from_secs(3);
const MEASURE: Duration = Duration::from_secs(1);
/// A stream that ended while it was watched is still named for this long.
const ENDED: Duration = Duration::from_secs(60);
/// Without a picture for this long the user is told, and then it is watched
/// anew by itself, a few times.
const STUCK: Duration = Duration::from_secs(8);
const RETRY: Duration = Duration::from_secs(15);
const RETRIES: u8 = 3;
/// A still screen is repeated every second, so after this long without any
/// data it is not just still.
const SILENT: Duration = Duration::from_secs(15);
/// After our connection was rebuilt the same streams go on.
const REBUILT: Duration = Duration::from_secs(30);
/// How long the server's wish to go on with a stream is remembered.
const RESUME: Duration = Duration::from_secs(5 * 60);
const MAX_RESUME: usize = 64;

/// The client ID of the publisher, and camera or screen.
pub(super) type Key = (String, Slot);

/// The decoder of one stream, for the network, the actor and the window.
pub(super) struct Screen {
    receiver: VideoReceiver,
    seen: AtomicBool,
    bytes: AtomicU64,
}

impl PartialEq for Screen {
    fn eq(&self, other: &Self) -> bool {
        std::ptr::eq(self, other)
    }
}

impl Screen {
    fn push(&self, codec: VideoCodec, frame: ReceivedFrame) {
        self.bytes
            .fetch_add(frame.data.len() as u64, Ordering::Relaxed);
        if self.seen.load(Ordering::Relaxed) {
            self.receiver.push(EncodedFrame {
                codec,
                rtp_timestamp: frame.rtp_timestamp,
                data: frame.data,
                keyframe: frame.keyframe,
                captured: frame.received,
                width: 0,
                height: 0,
            });
        }
    }

    /// How large the window shows it, in pixels; `None`: nobody sees it.
    pub(super) fn show(&self, size: Option<[u32; 2]>) {
        if let Some([width, height]) = size {
            self.receiver.set_max_size(width, height);
            if !self.seen.load(Ordering::Relaxed) {
                // What came meanwhile was not decoded.
                self.receiver.frame_lost();
            }
        }
        self.seen.store(size.is_some(), Ordering::Relaxed);
    }

    pub(super) fn picture(&self) -> Option<Arc<RgbaFrame>> {
        self.receiver.latest()
    }
}

/// What the window shows of one stream.
#[derive(Clone, PartialEq)]
pub(super) struct VideoView {
    pub client: String,
    pub user: String,
    pub kind: VideoTileKind,
    pub watch: StreamWatch,
    pub notice: String,
    pub retry: bool,
    pub viewers: Vec<String>,
    pub height: u32,
    pub fps: f32,
    pub bitrate: u64,
    /// The server has smaller versions of it to choose from.
    pub qualities: bool,
    pub quality: StreamQuality,
    pub screen: Option<Arc<Screen>>,
}

struct Stream {
    user: String,
    generation: u64,
    revision: u64,
    viewers: Vec<String>,
    qualities: bool,
    /// The version the server was asked for since it is watched.
    asked: &'static str,
    /// Of a private call: shown without asking.
    direct: bool,
    watching: bool,
    pending: bool,
    error: String,
    ended: Option<Instant>,
    screen: Option<Arc<Screen>>,
    /// When it last was fine, and how many pictures there were.
    alive: Instant,
    /// When something last arrived.
    heard: Instant,
    decoded: u64,
    retries: u8,
    fps: f32,
    bitrate: u64,
}

impl Stream {
    fn new(user: String) -> Self {
        Self {
            user,
            generation: 0,
            revision: 0,
            viewers: Vec::new(),
            qualities: false,
            asked: "",
            direct: false,
            watching: false,
            pending: false,
            error: String::new(),
            ended: None,
            screen: None,
            alive: Instant::now(),
            heard: Instant::now(),
            decoded: 0,
            retries: 0,
            fps: 0.0,
            bitrate: 0,
        }
    }

    fn held(&self) -> bool {
        self.ended.is_none() && (self.watching || self.pending && self.screen.is_some())
    }

    fn stuck(&self, now: Instant) -> bool {
        self.watching && now.duration_since(self.alive) >= STUCK
    }

    fn view(&self, (client, slot): &Key, now: Instant) -> VideoView {
        let stuck = self.stuck(now);
        let stats = self.screen.as_ref().map(|s| s.receiver.stats());
        let (watch, notice) = if self.ended.is_some() {
            (StreamWatch::Ended, "This stream has ended.".to_owned())
        } else if self.pending && !self.watching {
            (StreamWatch::Starting, String::new())
        } else if !self.watching {
            (StreamWatch::Offered, self.error.clone())
        } else {
            let undecodable = stats
                .as_ref()
                .filter(|s| s.decoded == 0 && s.errors > 0)
                .map(|s| format!("This video cannot be shown: {}", s.error));
            let notice = match undecodable {
                Some(why) => why,
                None if !self.error.is_empty() => self.error.clone(),
                None if stuck && self.decoded > 0 => "The picture has stopped.".to_owned(),
                None if stuck => "There is no picture yet.".to_owned(),
                None if self.decoded == 0 => "Waiting for the picture…".to_owned(),
                None => String::new(),
            };
            let watch = if self.direct {
                StreamWatch::Direct
            } else {
                StreamWatch::Watching
            };
            (watch, notice)
        };
        VideoView {
            client: client.clone(),
            user: self.user.clone(),
            kind: match slot {
                Slot::Screen => VideoTileKind::ScreenShare,
                _ => VideoTileKind::Camera,
            },
            watch,
            notice,
            retry: !self.direct && !self.pending && stuck,
            viewers: self.viewers.clone(),
            height: stats.map_or(0, |s| s.height),
            fps: self.fps,
            bitrate: self.bitrate,
            qualities: self.qualities,
            quality: StreamQuality::Auto,
            screen: self.screen.clone(),
        }
    }
}

/// Where received frames find their decoder.
pub(super) type Screens = Arc<Mutex<HashMap<Key, Arc<Screen>>>>;

#[derive(Default)]
pub(super) struct Videos {
    /// Older answers are void.
    round: u64,
    /// The server's name for our connection; watching counts within it.
    session: u64,
    streams: BTreeMap<Key, Stream>,
    pub screens: Screens,
    /// The connection that is asked for keyframes.
    pub link: Arc<Mutex<Option<Target>>>,
    /// Streams to go on with once they are listed: with this generation or
    /// any, until then.
    wanted: HashMap<Key, (Option<u64>, Instant)>,
    poll_at: Option<Instant>,
    polling: bool,
    measured: Option<Instant>,
    /// Who shares camera and screen in the private call.
    pub shares: HashMap<String, (bool, bool)>,
    /// How loud the shared sound of each client is, 1 if absent.
    pub gains: HashMap<String, f32>,
    /// What the user chose instead of the automatic quality.
    choices: HashMap<Key, StreamQuality>,
    /// The stream that is shown large.
    pub focus: Option<Key>,
}

/// Which version of a stream to ask for. Automatic is the full size for what is
/// read or shown large, and the middle one for the rest.
// shortcut: nothing measures how much can be received, so a slow line is not
// noticed; add it once the client has an estimate for the incoming side.
fn wanted_quality(
    choice: StreamQuality,
    slot: Slot,
    large: bool,
    low_bandwidth: bool,
) -> &'static str {
    match choice {
        _ if low_bandwidth => "low",
        StreamQuality::Auto if large || slot == Slot::Screen => "high",
        StreamQuality::High1080p60 => "high",
        StreamQuality::Auto | StreamQuality::Medium720p60 => "mid",
        StreamQuality::Low480p30 | StreamQuality::LowBandwidth => "low",
    }
}

/// Hands a received video frame to its decoder.
pub(super) fn show_frame(screens: &Screens, frame: ReceivedFrame) {
    let codec = match frame.codec {
        Codec::Vp8 => VideoCodec::Vp8,
        Codec::H264 => VideoCodec::H264,
        Codec::Opus => return,
    };
    let key = (frame.client.clone(), frame.slot);
    let screen = lock(screens).get(&key).cloned();
    if let Some(screen) = screen {
        screen.push(codec, frame);
    }
}

impl Videos {
    /// Ends everything of this place.
    pub(super) fn reset(&mut self) {
        self.round += 1;
        self.session = 0;
        *lock(&self.link) = None;
        let keys: Vec<Key> = self.streams.keys().cloned().collect();
        for key in keys {
            self.close(&key);
        }
        self.streams.clear();
        self.wanted.clear();
        self.shares.clear();
        self.gains.clear();
        self.choices.clear();
        self.poll_at = None;
        self.polling = false;
    }

    /// The connection is gone, but the same place gets a new one.
    pub(super) fn interrupted(&mut self) {
        self.round += 1;
        *lock(&self.link) = None;
        self.polling = false;
        self.poll_at = None;
        for stream in self.streams.values_mut() {
            // What was being started is wanted on the new one as well.
            stream.watching |= stream.pending && stream.screen.is_some();
            stream.pending = false;
        }
    }

    pub(super) fn poll_now(&mut self) {
        self.poll_at = None;
    }

    fn close(&mut self, key: &Key) {
        let screen = self.streams.get_mut(key).and_then(|s| s.screen.take());
        let listed = lock(&self.screens).remove(key);
        drop((screen, listed));
    }

    pub(super) fn watches(&self, client: &str, slot: Slot) -> bool {
        let stream = self.streams.get(&(client.to_owned(), slot));
        stream.is_some_and(|s| s.watching)
    }

    pub(super) fn views(&self, now: Instant) -> Vec<VideoView> {
        let streams = self.streams.iter();
        let view = |(key, stream): (&Key, &Stream)| VideoView {
            quality: self.choices.get(key).copied().unwrap_or_default(),
            ..stream.view(key, now)
        };
        streams.map(view).collect()
    }

    fn choose_quality(&mut self, key: Key, quality: StreamQuality) {
        // Selecting the same tier explicitly retries a failed request.
        if let Some(stream) = self.streams.get_mut(&key) {
            stream.asked = "";
        }
        self.choices.insert(key, quality);
    }

    /// What the server has to be asked for, each with whether the user chose it.
    fn new_qualities(&mut self, low_bandwidth: bool) -> Vec<(Key, &'static str, bool)> {
        let mut new = Vec::new();
        for (key, stream) in &mut self.streams {
            if !(stream.watching && stream.qualities) || stream.direct || stream.ended.is_some() {
                continue;
            }
            let choice = self.choices.get(key).copied().unwrap_or_default();
            let large = self.focus.as_ref() == Some(key);
            let quality = wanted_quality(choice, key.1, large, low_bandwidth);
            if std::mem::replace(&mut stream.asked, quality) != quality {
                new.push((key.clone(), quality, choice != StreamQuality::Auto));
            }
        }
        new
    }

    /// A watch the server wants to go on after a session was resumed.
    pub(super) fn resume(&mut self, data: &Value) {
        let text = |key: &str| data.get(key).and_then(Value::as_str).unwrap_or_default();
        let (client, slot) = (text("publisher_id"), Slot::parse(text("slot")));
        if let Some(slot @ (Slot::Cam | Slot::Screen)) = slot
            && !client.is_empty()
            && self.wanted.len() < MAX_RESUME
        {
            let until = Instant::now() + RESUME;
            self.wanted.insert((client.to_owned(), slot), (None, until));
            self.poll_now();
        }
    }

    /// Whether a listed stream goes on without being chosen again.
    fn goes_on(&mut self, key: &Key, generation: u64, now: Instant) -> bool {
        self.wanted.remove(key).is_some_and(|(wanted, until)| {
            until > now && wanted.is_none_or(|wanted| wanted == generation)
        })
    }
}

/// Asks the server; the reply is checked there and by the caller.
pub(super) async fn control(
    cm: &ConnManager,
    request: VideoStreamControl,
) -> Result<VideoStreamResult, String> {
    let request = VideoStreamControl {
        // H.264 is only offered to those who can open it.
        encrypted_codecs: MEDIA_E2EE_CODEC_VERSION.to_owned(),
        ..request
    };
    video_stream_control(cm, request).await
}

impl Actor {
    fn in_channel(&self) -> bool {
        let session = self.session.as_ref();
        session.is_some_and(|s| matches!(s.place, Place::Channel(_)) && s.connected())
    }

    /// Every tick: asks what there is to watch and looks after what is shown.
    pub(super) fn videos_tick(&mut self, now: Instant) {
        if self.in_channel()
            && !self.videos.polling
            && self.videos.poll_at.is_none_or(|at| at <= now)
            && let Some(cm) = self.cm()
        {
            self.videos.polling = true;
            self.videos.poll_at = Some(now + POLL);
            let (round, notes) = (self.videos.round, self.notes.clone());
            tokio::spawn(async move {
                let request = VideoStreamControl {
                    action: "list".to_owned(),
                    ..VideoStreamControl::default()
                };
                let list = Box::new(control(&cm, request).await);
                let _ = notes.send(Note::Streams(round, list));
            });
        }
        let since = self.videos.measured.map(|at| now.duration_since(at));
        if since.is_some_and(|since| since < MEASURE) {
            return;
        }
        self.videos.measured = Some(now);
        let seconds = since.unwrap_or(MEASURE).as_secs_f32();
        let ended = |s: &Stream| s.ended.is_some_and(|at| now.duration_since(at) >= ENDED);
        self.videos.streams.retain(|_, s| !ended(s));
        let mut again = Vec::new();
        for (key, stream) in &mut self.videos.streams {
            let Some(screen) = stream.screen.clone() else {
                continue;
            };
            let bytes = screen.bytes.swap(0, Ordering::Relaxed);
            if bytes > 0 {
                stream.heard = now;
            }
            stream.bitrate = (bytes as f32 * 8.0 / seconds) as u64;
            let decoded = screen.receiver.stats().decoded;
            stream.fps = decoded.saturating_sub(stream.decoded) as f32 / seconds;
            let new = decoded != stream.decoded;
            // A screen on which nothing moves is fine once it is there.
            let silent = now.duration_since(stream.heard) >= SILENT;
            let still = key.1 == Slot::Screen && decoded > 0 && !silent;
            if new || still || !screen.seen.load(Ordering::Relaxed) {
                stream.alive = now;
                stream.retries = if new { 0 } else { stream.retries };
            }
            stream.decoded = decoded;
            let waited = now.duration_since(stream.alive);
            if stream.watching && !stream.pending && waited >= RETRY && stream.retries < RETRIES {
                stream.retries += 1;
                again.push(key.clone());
            }
        }
        for key in again {
            self.watch_again(&key);
        }
        self.sync_qualities();
    }

    fn watch_again(&mut self, key: &Key) {
        let Some(stream) = self.videos.streams.get_mut(key) else {
            return;
        };
        stream.alive = Instant::now();
        if let Some(screen) = &stream.screen {
            screen.receiver.frame_lost();
        }
        if !stream.direct {
            self.request_watch(key, true);
        }
    }

    /// The answer to the question what there is to watch.
    pub(super) fn streams_listed(&mut self, round: u64, result: Result<VideoStreamResult, String>) {
        if round != self.videos.round {
            return;
        }
        self.videos.polling = false;
        let list = match result {
            Ok(list) => list,
            Err(error) => {
                tracing::debug!(%error, "the streams of the channel are not known");
                return;
            }
        };
        let Some(own) = self.my_id() else {
            return;
        };
        self.own_streams_listed(&own, &list.streams);
        self.offered(&own, list);
    }

    /// Compares what the server offers with what is known and watched.
    fn offered(&mut self, own: &str, list: VideoStreamResult) {
        let now = Instant::now();
        if std::mem::replace(&mut self.videos.session, list.session) != list.session {
            // The server made our connection anew and forgot what we watch.
            let streams = self.videos.streams.iter().filter(|(_, s)| s.held());
            let held: Vec<_> = streams.map(|(k, s)| (k.clone(), s.generation)).collect();
            for (key, generation) in held {
                self.videos.close(&key);
                self.videos.streams.remove(&key);
                let until = now + REBUILT;
                self.videos.wanted.insert(key, (Some(generation), until));
            }
            // The answers to what was asked before do not count any more.
            for stream in self.videos.streams.values_mut() {
                stream.pending = false;
            }
        }
        let mut offered: BTreeMap<Key, (String, VideoStream)> = BTreeMap::new();
        for stream in list.streams {
            let Some(slot @ (Slot::Cam | Slot::Screen)) = Slot::parse(&stream.slot) else {
                continue;
            };
            let user = self.roster.get(&stream.publisher_id);
            // Somebody unknown may be somebody blocked.
            if let Some(user) = user.map(|c| c.unique_id.clone())
                && stream.publisher_id != own
                && !self.blocked(&user)
            {
                let key = (stream.publisher_id.clone(), slot);
                offered.insert(key, (user, stream));
            }
        }
        let known: Vec<Key> = self.videos.streams.keys().cloned().collect();
        for key in known {
            let offer = offered.get(&key).map(|(_, offer)| offer.generation);
            let Some(stream) = self.videos.streams.get_mut(&key) else {
                continue;
            };
            if offer == Some(stream.generation) && stream.ended.is_none() {
                continue;
            }
            let watched = stream.held() || stream.ended.is_some();
            (stream.watching, stream.pending) = (false, false);
            if offer.is_none() && watched {
                stream.ended.get_or_insert(now);
                self.videos.close(&key);
            } else {
                self.videos.close(&key);
                self.videos.streams.remove(&key);
            }
        }
        for (key, (user, offer)) in offered {
            let streams = &mut self.videos.streams;
            let stream = streams
                .entry(key.clone())
                .or_insert_with(|| Stream::new(user));
            stream.generation = offer.generation;
            stream.revision = stream.revision.max(offer.watch_revision);
            stream.viewers = offer.viewers;
            stream.qualities = offer.quality_mode != "source";
            let idle = !stream.watching && !stream.pending;
            if idle && self.videos.goes_on(&key, offer.generation, now) {
                self.request_watch(&key, true);
            }
        }
        // The first lists after a rebuild can still lack what goes on.
        self.videos.wanted.retain(|_, (_, until)| *until > now);
        self.sync_sources();
    }

    /// The user starts, stops or repeats watching, or dismisses a stream that
    /// has ended.
    pub(super) fn watch_stream(&mut self, key: &Key, active: bool) {
        let Some(stream) = self.videos.streams.get_mut(key) else {
            return;
        };
        if stream.ended.is_some() {
            self.videos.streams.remove(key);
        } else if !stream.direct && !stream.pending {
            stream.retries = 0;
            if active && stream.watching {
                self.watch_again(key);
            } else {
                self.request_watch(key, active);
            }
        }
    }

    fn request_watch(&mut self, key: &Key, active: bool) {
        let cm = self.cm();
        let (Some(stream), Some(cm)) = (self.videos.streams.get_mut(key), cm) else {
            return;
        };
        stream.revision += 1;
        stream.pending = true;
        stream.error.clear();
        let request = VideoStreamControl {
            action: "watch".to_owned(),
            publisher_id: key.0.clone(),
            slot: key.1.as_str().to_owned(),
            generation: stream.generation,
            revision: stream.revision,
            session: self.videos.session,
            active,
            ..VideoStreamControl::default()
        };
        if active {
            // Open before the first frame, a keyframe, can come.
            self.open_screen(key);
        } else {
            stream.watching = false;
            self.videos.close(key);
            self.sync_sources();
        }
        let (round, key, notes) = (self.videos.round, key.clone(), self.notes.clone());
        let codecs = Arc::clone(&self.codecs);
        tokio::spawn(async move {
            let mut request = request;
            if active && cm.session_snapshot().caps.stream_codec {
                // Finding the decoders asks Windows. H.265 is never encrypted.
                let found =
                    tokio::task::spawn_blocking(move || receiver_codecs(&codecs.support(), false));
                let found = found.await.unwrap_or_else(|_| vec![VideoCodec::Vp8]);
                request.codecs = found.iter().map(|c| c.as_str().to_owned()).collect();
            }
            let (session, revision) = (request.session, request.revision);
            let result = control(&cm, request).await.map(|_| active);
            let _ = notes.send(Note::Watched(round, session, key, revision, result));
        });
    }

    pub(super) fn watched(
        &mut self,
        round: u64,
        session: u64,
        key: &Key,
        revision: u64,
        result: Result<bool, String>,
    ) {
        if (round, session) != (self.videos.round, self.videos.session) {
            return;
        }
        let Some(stream) = self.videos.streams.get_mut(key) else {
            return;
        };
        if stream.revision != revision || stream.ended.is_some() {
            return;
        }
        stream.pending = false;
        match result {
            Ok(active) => {
                stream.watching = active;
                stream.asked = "";
                stream.alive = Instant::now();
            }
            Err(error) => {
                stream.error = format!("This stream cannot be watched: {error}");
                if !stream.watching {
                    self.videos.close(key);
                }
            }
        }
        self.sync_sources();
        self.sync_qualities();
    }

    /// The user's own choice for one stream.
    pub(super) fn stream_quality(&mut self, key: Key, quality: StreamQuality) {
        self.videos.choose_quality(key, quality);
        self.sync_qualities();
    }

    /// Tells the server which version of each watched stream is wanted.
    pub(super) fn sync_qualities(&mut self) {
        let Some(cm) = self.cm().filter(|_| self.in_channel()) else {
            return;
        };
        let can = cm.session_snapshot().caps.stream_video_quality;
        let low = self.settings.low_bandwidth;
        for (key, quality, chosen) in self.videos.new_qualities(low) {
            if !can {
                if chosen {
                    let text = "This server cannot change the quality of a single stream.";
                    let notice = Notice::Toast("Stream quality", text.to_owned(), ToastTone::Warn);
                    lock(&self.shared).notices.push(notice);
                }
                continue;
            }
            let generation = self.videos.streams.get(&key).map_or(0, |s| s.generation);
            let session = self.videos.session.to_string();
            let (shared, cm) = (Arc::clone(&self.shared), Arc::clone(&cm));
            tokio::spawn(async move {
                let (slot, generation) = (key.1.as_str(), generation.to_string());
                let set =
                    set_stream_video_quality(&cm, &key.0, slot, &generation, &session, quality);
                match set.await {
                    Err(error) if chosen => {
                        let notice = Notice::Toast("Stream quality", error, ToastTone::Warn);
                        lock(&shared).notices.push(notice);
                    }
                    Err(error) => tracing::debug!(%error, "the stream quality was not set"),
                    Ok(()) => {}
                }
            });
        }
    }

    fn open_screen(&mut self, key: &Key) {
        let Some(stream) = self.videos.streams.get_mut(key) else {
            return;
        };
        stream.alive = Instant::now();
        if stream.screen.is_some() {
            return;
        }
        stream.decoded = 0;
        stream.heard = stream.alive;
        let (link, asked) = (Arc::clone(&self.videos.link), key.clone());
        let repaint = Arc::clone(&self.repaint);
        let receiver = VideoReceiver::start(
            Arc::clone(&self.codecs),
            Box::new(move || {
                if let Some(target) = &*lock(&link) {
                    target.request_keyframe(&asked.0, asked.1);
                }
            }),
            Box::new(move || wake_repaint(&repaint)),
        );
        match receiver {
            Ok(receiver) => {
                let screen = Arc::new(Screen {
                    receiver,
                    seen: AtomicBool::new(false),
                    bytes: AtomicU64::new(0),
                });
                stream.screen = Some(Arc::clone(&screen));
                lock(&self.videos.screens).insert(key.clone(), screen);
            }
            Err(error) => stream.error = format!("The video cannot be decoded: {error}"),
        }
    }

    /// The cameras and screens of a private call, which need no choice.
    pub(super) fn sync_call_videos(&mut self) {
        let mut wanted = BTreeMap::new();
        for (client, user) in self.call_people() {
            let (camera, screen) = self.videos.shares.get(&user).copied().unwrap_or_default();
            for (slot, on) in [(Slot::Cam, camera), (Slot::Screen, screen)] {
                if on && !self.blocked(&user) {
                    wanted.insert((client.clone(), slot), user.clone());
                }
            }
        }
        let known: Vec<Key> = self.videos.streams.keys().cloned().collect();
        for key in known {
            if !wanted.contains_key(&key) {
                self.videos.close(&key);
                self.videos.streams.remove(&key);
            }
        }
        for (key, user) in wanted {
            if !self.videos.streams.contains_key(&key) {
                let mut stream = Stream::new(user);
                (stream.direct, stream.watching) = (true, true);
                self.videos.streams.insert(key.clone(), stream);
                self.open_screen(&key);
            }
        }
    }

    /// The block list may have changed: nothing of a blocked person is shown,
    /// and the server stops sending it.
    pub(super) fn videos_settings_changed(&mut self) {
        let place = self.session.as_ref().map(|s| &s.place);
        if matches!(place, Some(Place::Call(_))) {
            return self.sync_call_videos();
        }
        // While the connection is rebuilt there is nobody to tell.
        let connected = self.in_channel();
        let streams = self.videos.streams.iter();
        let blocked: Vec<Key> = streams
            .filter(|(_, s)| self.blocked(&s.user))
            .map(|(key, _)| key.clone())
            .collect();
        for key in blocked {
            if connected && self.videos.streams.get(&key).is_some_and(Stream::held) {
                self.request_watch(&key, false);
            }
            self.videos.close(&key);
            self.videos.streams.remove(&key);
        }
        self.videos.poll_now();
    }
}

#[cfg(test)]
pub(super) mod tests {
    use noxa_client_video::convert::bgra_to_nv12;
    use noxa_client_video::vp8::{Vp8Backend, Vp8Encoder};
    use noxa_client_video::{EncoderConfig, VideoEncoder, YuvMatrix};
    use serde_json::json;

    use super::super::voice_session::Session;
    use super::super::voice_session::tests::actor;
    use super::*;

    pub(in crate::bridge) fn screen(ask: Box<dyn Fn() + Send + Sync>) -> Arc<Screen> {
        Arc::new(Screen {
            receiver: VideoReceiver::start(Arc::new(Vp8Backend), ask, Box::new(|| {})).unwrap(),
            seen: AtomicBool::new(false),
            bytes: AtomicU64::new(0),
        })
    }

    pub(in crate::bridge) fn is_seen(screen: &Screen) -> bool {
        screen.seen.load(Ordering::Relaxed)
    }

    fn keyframe() -> ReceivedFrame {
        let config = EncoderConfig {
            codec: VideoCodec::Vp8,
            width: 64,
            height: 64,
            fps: 15,
            bitrate: 100_000,
        };
        let mut encoder = Vp8Encoder::open(&config).unwrap();
        let grey = bgra_to_nv12(&[90, 90, 90, 255].repeat(64 * 64), 64, 64, YuvMatrix::Bt601);
        encoder.submit(&grey.unwrap(), 0, 333_333, true).unwrap();
        ReceivedFrame {
            client: "a".to_owned(),
            slot: Slot::Cam,
            codec: Codec::Vp8,
            sequence: 1,
            rtp_timestamp: 1,
            data: encoder.poll().unwrap().unwrap().data,
            keyframe: true,
            received: Instant::now(),
        }
    }

    #[test]
    fn what_nobody_sees_is_not_decoded_and_starts_with_a_new_keyframe() {
        let asked = Arc::new(AtomicU64::new(0));
        let count = Arc::clone(&asked);
        let ask = Box::new(move || {
            count.fetch_add(1, Ordering::Relaxed);
        });
        let screen = screen(ask);
        let screens = Screens::default();
        lock(&screens).insert(("a".to_owned(), Slot::Cam), Arc::clone(&screen));

        show_frame(&screens, keyframe());
        assert_eq!(screen.receiver.stats().received, 0);
        assert!(screen.bytes.load(Ordering::Relaxed) > 0, "it did arrive");
        screen.show(Some([64, 64]));
        assert_eq!(asked.load(Ordering::Relaxed), 1);
        show_frame(&screens, keyframe());
        let end = Instant::now() + Duration::from_secs(10);
        while screen.picture().is_none() {
            assert!(Instant::now() < end);
            std::thread::sleep(Duration::from_millis(5));
        }
        // Out of sight again.
        screen.show(None);
        show_frame(&screens, keyframe());
        assert_eq!(screen.receiver.stats().received, 1);
    }

    fn list(session: u64, streams: &[(&str, &str, u64)]) -> VideoStreamResult {
        let stream = |(client, slot, generation): &(&str, &str, u64)| VideoStream {
            publisher_id: (*client).to_owned(),
            slot: (*slot).to_owned(),
            generation: *generation,
            quality_mode: "source".to_owned(),
            ..VideoStream::default()
        };
        VideoStreamResult {
            session,
            streams: streams.iter().map(stream).collect(),
            ..VideoStreamResult::default()
        }
    }

    fn watching(actor: &mut Actor, client: &str) {
        let key = (client.to_owned(), Slot::Cam);
        actor.open_screen(&key);
        actor.videos.streams.get_mut(&key).unwrap().watching = true;
    }

    fn shown(actor: &Actor) -> Vec<(String, StreamWatch)> {
        let views = actor.videos.views(Instant::now()).into_iter();
        views.map(|v| (v.client, v.watch)).collect()
    }

    /// "a" and "b" are in the channel.
    fn channel(actor: &mut Actor) {
        let client =
            |id: &str| json!({ "client_id": id, "unique_id": format!("u-{id}"), "channel_id": 5 });
        let snapshot = json!({ "root_channels": [{
            "ChannelID": 5, "children": null,
            "clients": [client("me"), client("a"), client("b")],
        }] });
        actor.roster.snapshot(&snapshot.to_string());
    }

    #[tokio::test]
    async fn a_screen_without_any_data_is_not_just_still() {
        let (mut actor, _) = actor();
        let key = ("a".to_owned(), Slot::Screen);
        let mut stream = Stream::new("u-a".to_owned());
        stream.watching = true;
        actor.videos.streams.insert(key.clone(), stream);
        actor.open_screen(&key);
        let screen = actor.videos.streams[&key].screen.clone().unwrap();
        screen.show(Some([64, 64]));
        let frame = ReceivedFrame {
            slot: Slot::Screen,
            ..keyframe()
        };
        show_frame(&actor.videos.screens, frame);
        let end = Instant::now() + Duration::from_secs(10);
        while screen.receiver.stats().decoded == 0 {
            assert!(Instant::now() < end);
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let mut at = Instant::now();
        let mut pass = |actor: &mut Actor, seconds: u32, sends: bool| {
            for _ in 0..seconds {
                at += Duration::from_secs(1);
                screen.bytes.store(u64::from(sends), Ordering::Relaxed);
                actor.videos_tick(at);
            }
            let view = actor.videos.views(at).remove(0);
            (view.retry, view.notice)
        };
        let fine = (false, String::new());
        assert_eq!(pass(&mut actor, 60, true), fine, "still, but it sends");
        assert_eq!(pass(&mut actor, 10, false), fine);
        let (retry, notice) = pass(&mut actor, 14, false);
        assert!(retry && !notice.is_empty());
        assert_eq!(pass(&mut actor, 1, true), fine);
    }

    #[tokio::test]
    async fn an_answer_from_before_a_new_session_closes_nothing() {
        let (mut actor, _) = actor();
        channel(&mut actor);
        actor.offered("me", list(2, &[("a", "cam", 1)]));
        let key = ("a".to_owned(), Slot::Cam);
        actor.open_screen(&key);
        let stream = actor.videos.streams.get_mut(&key).unwrap();
        (stream.pending, stream.revision) = (true, 1);
        let round = actor.videos.round;
        let refused = || Err("gone".to_owned());
        actor.watched(round, 1, &key, 1, refused());
        assert_eq!(shown(&actor), [("a".to_owned(), StreamWatch::Starting)]);
        assert!(actor.videos.streams[&key].screen.is_some());
        actor.watched(round, 2, &key, 1, refused());
        assert_eq!(shown(&actor), [("a".to_owned(), StreamWatch::Offered)]);
        assert!(actor.videos.streams[&key].screen.is_none());
    }

    #[tokio::test]
    async fn somebody_blocked_while_the_connection_is_rebuilt_is_gone_at_once() {
        let (mut actor, _) = actor();
        channel(&mut actor);
        actor.session = Some(Session::new(Place::Channel(5)));
        actor.offered("me", list(1, &[("a", "cam", 1), ("b", "cam", 1)]));
        watching(&mut actor, "a");
        assert!(!actor.in_channel(), "not connected");
        actor.settings.blocked_users = vec!["u-a".to_owned()];
        actor.videos_settings_changed();
        assert_eq!(shown(&actor), [("b".to_owned(), StreamWatch::Offered)]);
        assert!(lock(&actor.videos.screens).is_empty());
    }

    #[test]
    fn the_automatic_quality_is_full_for_screens_and_what_is_large() {
        let mut videos = Videos::default();
        let key = |client: &str, slot| (client.to_owned(), slot);
        let (camera, screen) = (key("a", Slot::Cam), key("a", Slot::Screen));
        for key in [&camera, &screen] {
            let mut stream = Stream::new("u-a".to_owned());
            (stream.watching, stream.qualities) = (true, true);
            videos.streams.insert(key.clone(), stream);
        }
        // Only its owner chooses the size of this one.
        let mut source = Stream::new("u-b".to_owned());
        source.watching = true;
        videos.streams.insert(key("b", Slot::Cam), source);

        let asked = |new: Vec<(Key, &'static str, bool)>| {
            let new = new
                .into_iter()
                .map(|(key, quality, by)| (key.1, quality, by));
            new.collect::<Vec<_>>()
        };
        let first = asked(videos.new_qualities(false));
        assert_eq!(
            first,
            [(Slot::Cam, "mid", false), (Slot::Screen, "high", false)]
        );
        assert!(videos.new_qualities(false).is_empty(), "asked only once");

        videos.focus = Some(camera.clone());
        assert_eq!(
            asked(videos.new_qualities(false)),
            [(Slot::Cam, "high", false)]
        );
        videos.choose_quality(screen.clone(), StreamQuality::Medium720p60);
        assert_eq!(
            asked(videos.new_qualities(false)),
            [(Slot::Screen, "mid", true)]
        );
        videos.choose_quality(screen, StreamQuality::Medium720p60);
        assert_eq!(
            asked(videos.new_qualities(false)),
            [(Slot::Screen, "mid", true)]
        );
        assert_eq!(videos.new_qualities(true).len(), 2, "both get small");
    }

    #[tokio::test]
    async fn streams_are_offered_end_and_survive_a_new_connection() {
        let (mut actor, _) = actor();
        let client =
            |id: &str| json!({ "client_id": id, "unique_id": format!("u-{id}"), "channel_id": 5 });
        let snapshot = json!({ "root_channels": [{
            "ChannelID": 5, "children": null,
            "clients": [client("me"), client("a"), client("b"), client("bad")],
        }] });
        actor.roster.snapshot(&snapshot.to_string());
        actor.settings.blocked_users = vec!["u-bad".to_owned()];

        // Neither our own, nor of blocked people, nor of somebody unknown.
        let all = [
            ("me", "cam", 1),
            ("a", "cam", 2),
            ("b", "cam", 3),
            ("bad", "cam", 4),
            ("who", "cam", 5),
        ];
        actor.offered("me", list(1, &all));
        let offer = |id: &str| (id.to_owned(), StreamWatch::Offered);
        assert_eq!(shown(&actor), [offer("a"), offer("b")]);

        // One that is watched ends visibly, one that is not just goes.
        watching(&mut actor, "a");
        actor.offered("me", list(1, &[]));
        assert_eq!(shown(&actor), [("a".to_owned(), StreamWatch::Ended)]);
        assert!(lock(&actor.videos.screens).is_empty());
        actor.watch_stream(&("a".to_owned(), Slot::Cam), false);
        assert!(shown(&actor).is_empty());

        // The server made our connection anew: the same stream goes on, but
        // not another one of the same person.
        for (generation, goes_on) in [(2, true), (9, false)] {
            actor.offered("me", list(1, &[("a", "cam", 2)]));
            watching(&mut actor, "a");
            actor.offered("me", list(2, &[]));
            assert!(shown(&actor).is_empty(), "it has not ended");
            assert!(
                actor
                    .videos
                    .wanted
                    .contains_key(&("a".to_owned(), Slot::Cam))
            );
            let key = ("a".to_owned(), Slot::Cam);
            let now = Instant::now();
            assert_eq!(actor.videos.goes_on(&key, generation, now), goes_on);
            actor.offered("me", list(1, &[]));
        }

        // The server asks to go on after a resumed session, whatever number
        // the stream has by then.
        let wish = json!({ "publisher_id": "a", "slot": "cam" });
        actor.videos.resume(&wish);
        assert!(
            actor
                .videos
                .goes_on(&("a".to_owned(), Slot::Cam), 77, Instant::now())
        );
    }
}
