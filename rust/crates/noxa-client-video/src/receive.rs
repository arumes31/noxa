//! Watching one remote stream: decodes every frame, but shows only the newest,
//! so a slow viewer loses pictures instead of falling behind.

use std::collections::VecDeque;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use noxa_client::desktop::{EncoderInfo, OverlayImage};
use tracing::warn;

use crate::convert::nv12_to_rgba_fit;
use crate::types::{
    CodecBackend, CodecError, DecodedPicture, EncodedFrame, MAX_PICTURE_PIXELS, Nv12Frame,
    RgbaFrame, VideoCodec, VideoDecoder,
};

/// More waiting frames than this and the decoder has lost the race: it starts
/// again at a new keyframe.
const MAX_QUEUE: usize = 30;
/// Bytes that may wait: 30 frames of a hostile sender must not fill the memory.
const MAX_QUEUE_BYTES: usize = 16 << 20;
/// Largest single frame, far above a 4K keyframe at any allowed bitrate.
const MAX_FRAME_BYTES: usize = 8 << 20;
/// After damaged frames Windows' decoder can hold healthy pictures back without
/// an error. One that owes this many pictures for longer than `LOST` is replaced;
/// a decoder that is only a frame or two late is not.
const MAX_BEHIND: usize = 4;
const LOST: Duration = Duration::from_secs(1);
/// While newer frames wait, pictures are skipped, but never for longer than this.
const MAX_SKIP: Duration = Duration::from_millis(100);
/// Keyframes are asked for at most this often.
const KEYFRAME_INTERVAL: Duration = Duration::from_millis(500);

pub type Callback = Box<dyn Fn() + Send + Sync>;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReceiverStats {
    pub received: u64,
    pub decoded: u64,
    /// Decoded but replaced by a newer picture before it was converted.
    pub skipped: u64,
    /// Thrown away undecoded: too late, or without a keyframe to start from.
    pub dropped: u64,
    pub errors: u64,
    /// What the last of the `errors` was.
    pub error: String,
    pub keyframe_requests: u64,
    pub width: u32,
    pub height: u32,
    pub decoder: EncoderInfo,
}

#[derive(Default)]
struct State {
    queue: VecDeque<EncodedFrame>,
    bytes: usize,
    /// Frames are useless until a keyframe arrives.
    waiting: bool,
    last_request: Option<Instant>,
    hidden: bool,
    max_size: (u32, u32),
    /// `hidden` or `max_size` changed: convert the current picture again.
    refresh: bool,
    picture: Option<Arc<Nv12Frame>>,
    shown: Option<Arc<RgbaFrame>>,
    stats: ReceiverStats,
    stop: bool,
}

impl State {
    fn clear_queue(&mut self) {
        self.stats.dropped += self.queue.len() as u64;
        self.queue.clear();
        self.bytes = 0;
    }

    /// Whether to ask the sender for a keyframe now.
    fn request(&mut self) -> bool {
        let now = Instant::now();
        if self
            .last_request
            .is_some_and(|at| now.saturating_duration_since(at) < KEYFRAME_INTERVAL)
        {
            return false;
        }
        self.last_request = Some(now);
        self.stats.keyframe_requests += 1;
        true
    }
}

struct Shared {
    state: Mutex<State>,
    wake: Condvar,
    /// Asks the sender for a keyframe.
    on_keyframe_request: Callback,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The decoder of one stream; dropping it stops it.
pub struct VideoReceiver {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

impl VideoReceiver {
    /// `on_keyframe_request` asks the sender for a keyframe. `on_picture` tells
    /// the UI to repaint; both run on internal threads and must not block.
    pub fn start(
        codecs: Arc<dyn CodecBackend>,
        on_keyframe_request: Callback,
        on_picture: Callback,
    ) -> std::io::Result<Self> {
        let shared = Arc::new(Shared {
            state: Mutex::new(State {
                waiting: true,
                ..State::default()
            }),
            wake: Condvar::new(),
            on_keyframe_request,
        });
        let worker = Arc::clone(&shared);
        let thread = std::thread::Builder::new()
            .name("noxa-video-decode".to_owned())
            .spawn(move || decode_loop(&worker, &*codecs, &on_picture))?;
        Ok(Self {
            shared,
            thread: Some(thread),
        })
    }

    /// Takes the next decrypted frame, in decoding order. Never blocks.
    pub fn push(&self, frame: EncodedFrame) {
        let mut state = self.shared.lock();
        state.stats.received += 1;
        if frame.data.len() > MAX_FRAME_BYTES {
            state.clear_queue();
            state.waiting = true;
        } else if frame.keyframe {
            // Everything before a keyframe is history.
            state.clear_queue();
            state.waiting = false;
        } else if state.queue.len() >= MAX_QUEUE || state.bytes + frame.data.len() > MAX_QUEUE_BYTES
        {
            state.clear_queue();
            state.waiting = true;
        }
        if state.waiting {
            state.stats.dropped += 1;
            let ask = state.request();
            drop(state);
            if ask {
                (self.shared.on_keyframe_request)();
            }
            return;
        }
        state.bytes += frame.data.len();
        state.queue.push_back(frame);
        drop(state);
        self.shared.wake.notify_one();
    }

    /// The media engine lost or could not decrypt a frame: the picture is
    /// frozen until the next keyframe, and one is requested.
    pub fn frame_lost(&self) {
        let mut state = self.shared.lock();
        state.clear_queue();
        state.waiting = true;
        let ask = state.request();
        drop(state);
        if ask {
            (self.shared.on_keyframe_request)();
        }
    }

    /// The newest picture; compare `seq` to see whether it is new.
    pub fn latest(&self) -> Option<Arc<RgbaFrame>> {
        self.shared.lock().shown.clone()
    }

    /// Scales pictures down to fit the tile (0: full size), to save uploads.
    pub fn set_max_size(&self, width: u32, height: u32) {
        let mut state = self.shared.lock();
        if state.max_size != (width, height) {
            state.max_size = (width, height);
            state.refresh = true;
            self.shared.wake.notify_one();
        }
    }

    /// Hidden streams are decoded but not converted to RGBA.
    pub fn set_visible(&self, visible: bool) {
        let mut state = self.shared.lock();
        if state.hidden == visible {
            state.hidden = !visible;
            state.refresh = visible;
            self.shared.wake.notify_one();
        }
    }

    /// A small picture of the stream, also while it is hidden.
    pub fn thumbnail(&self, max_width: u32, max_height: u32) -> Option<OverlayImage> {
        let picture = self.shared.lock().picture.clone()?;
        let (width, height, rgba) = nv12_to_rgba_fit(&picture, max_width, max_height);
        Some(OverlayImage {
            width,
            height,
            rgba,
        })
    }

    pub fn stats(&self) -> ReceiverStats {
        self.shared.lock().stats.clone()
    }
}

impl Drop for VideoReceiver {
    fn drop(&mut self) {
        self.shared.lock().stop = true;
        self.shared.wake.notify_one();
        if let Some(thread) = self.thread.take() {
            crate::thread::stopped(thread);
        }
    }
}

struct OpenDecoder {
    codec: VideoCodec,
    decoder: Box<dyn VideoDecoder>,
    /// Frames without a picture so far, since the picture that came last.
    owed: VecDeque<u32>,
    /// Since when it owes too many.
    behind: Option<Instant>,
}

fn decode_loop(shared: &Shared, codecs: &dyn CodecBackend, on_picture: &Callback) {
    let mut decoder: Option<OpenDecoder> = None;
    let mut seq = 0;
    let mut timestamp = 0;
    let mut shown_at: Option<Instant> = None;
    loop {
        let mut state = shared.lock();
        while !state.stop && !state.refresh && state.queue.is_empty() {
            state = shared
                .wake
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
        }
        if state.stop {
            return;
        }
        let refresh = std::mem::take(&mut state.refresh);
        let frame = state.queue.pop_front();
        if let Some(frame) = &frame {
            state.bytes -= frame.data.len();
        }
        drop(state);
        let mut fresh = false;
        if let Some(frame) = frame {
            // A bug in a decoder must not end this thread: the stream would freeze.
            let result = catch_unwind(AssertUnwindSafe(|| decode(&mut decoder, codecs, &frame)))
                .unwrap_or_else(|_| {
                    decoder = None;
                    Err(CodecError::Failed("the decoder panicked".to_owned()))
                });
            match result {
                Ok(Some((picture, at))) => {
                    timestamp = at;
                    fresh = true;
                    let info = decoder
                        .as_ref()
                        .map(|d| d.decoder.info())
                        .unwrap_or_default();
                    let mut state = shared.lock();
                    state.stats.decoded += 1;
                    state.stats.width = picture.width;
                    state.stats.height = picture.height;
                    state.stats.decoder = info;
                    state.picture = Some(Arc::new(picture));
                }
                Ok(None) => {}
                Err(e) => {
                    let mut state = shared.lock();
                    state.stats.errors += 1;
                    state.stats.error = e.to_string();
                    if state.stats.errors == 1 {
                        warn!(codec = frame.codec.as_str(), error = %e, "video frame not decoded");
                    }
                    // A keyframe that arrived meanwhile starts over by itself.
                    if state.queue.front().is_none_or(|f| !f.keyframe) {
                        state.clear_queue();
                        state.waiting = true;
                    }
                    let ask = state.waiting && state.request();
                    drop(state);
                    if ask {
                        (shared.on_keyframe_request)();
                    }
                }
            }
        }
        if !fresh && !refresh {
            continue;
        }
        let state = shared.lock();
        // A decoder slower than the stream always has a newer frame waiting.
        let more = !state.queue.is_empty() && shown_at.is_some_and(|t| t.elapsed() < MAX_SKIP);
        let (hidden, (w, h)) = (state.hidden, state.max_size);
        let picture = state.picture.clone();
        drop(state);
        let Some(picture) = picture else { continue };
        if hidden || more {
            let mut state = shared.lock();
            state.stats.skipped += u64::from(fresh);
            // The newer picture may fail to decode: keep a wanted refresh.
            state.refresh |= refresh && more && !hidden;
            continue;
        }
        let (width, height, rgba) = nv12_to_rgba_fit(&picture, w, h);
        seq += 1;
        shared.lock().shown = Some(Arc::new(RgbaFrame {
            seq,
            width,
            height,
            video_width: picture.width,
            video_height: picture.height,
            rtp_timestamp: timestamp,
            rgba,
        }));
        shown_at = Some(Instant::now());
        on_picture();
    }
}

fn decode(
    open: &mut Option<OpenDecoder>,
    codecs: &dyn CodecBackend,
    frame: &EncodedFrame,
) -> Result<Option<(Nv12Frame, u32)>, CodecError> {
    let lost = |d: &OpenDecoder| d.behind.is_some_and(|since| since.elapsed() > LOST);
    if open.as_ref().is_some_and(lost) {
        *open = None;
        if !frame.keyframe {
            return Err(CodecError::Failed("the decoder fell behind".to_owned()));
        }
    }
    let result = decode_once(open, codecs, frame);
    if result.is_err() {
        *open = None; // a failed decoder may keep a broken state
    }
    result
}

fn decode_once(
    open: &mut Option<OpenDecoder>,
    codecs: &dyn CodecBackend,
    frame: &EncodedFrame,
) -> Result<Option<(Nv12Frame, u32)>, CodecError> {
    let open = match open {
        Some(d) if d.codec == frame.codec => d,
        _ => open.insert(OpenDecoder {
            codec: frame.codec,
            decoder: codecs.decoder(frame.codec)?,
            owed: VecDeque::new(),
            behind: None,
        }),
    };
    let out = open
        .decoder
        .decode(&frame.data, i64::from(frame.rtp_timestamp))?;
    open.owed.push_back(frame.rtp_timestamp);
    if let Some(i) = out
        .as_ref()
        .and_then(|d| open.owed.iter().position(|at| *at == d.pts as u32))
    {
        open.owed.drain(..=i);
    }
    if open.owed.len() < MAX_BEHIND {
        open.behind = None;
    } else {
        open.behind.get_or_insert_with(Instant::now);
    }
    let Some(DecodedPicture { picture, pts }) = out else {
        return Ok(None);
    };
    if u64::from(picture.width) * u64::from(picture.height) > MAX_PICTURE_PIXELS {
        return Err(CodecError::Failed("video picture is too large".to_owned()));
    }
    Ok(Some((picture, pts as u32)))
}
