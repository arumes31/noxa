//! Multi-participant, multi-slot channel recording coordinator and JSON
//! capture manifest writer (`channel.go`).

use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::thread;
use std::time::{Duration, Instant};

use cap_std::fs::OpenOptions;
use noxa_gocompat_time::Time;
use noxa_webrtc::{
    MILLISECOND, MIME_TYPE_VP8, MediaCommit, MediaDelivery, MediaWriteError, RtpPacket, SLOT_CAM,
    SLOT_MIC, SLOT_SCREEN, SLOT_SCREEN_AUDIO, ScopedTrackWriter, TrackWriter, now_time,
    parse_vp8_descriptor, system_time,
};
use serde::{Deserialize, Serialize};

use crate::recorder::{
    Config, DEFAULT_KILL_WAIT, DEFAULT_STOP_GRACE_PERIOD, Observers, Recorder, Session,
    SessionHandle, Signal, TapRouter, tap_id,
};
use crate::recording_root::{RecordingRoot, abs_clean_path, open_recording_root};
use crate::retention::RecordingPruneScan;
use crate::{CancelToken, ErrorKind, RecorderError, format_rfc3339_nano_utc, hex_encode};

/// Maximum queued packet bytes per channel capture worker (`channel.go`).
pub const CAPTURE_QUEUE_BYTES: usize = 2 * 1024 * 1024;
/// Maximum queued packets in the channel capture queue (`channel.go`).
pub const CAPTURE_QUEUE_CAPACITY: usize = 512;
/// Maximum manifest notes before appending the omission sentinel (`channel.go`).
pub const MAX_MANIFEST_NOTES: usize = 64;
/// Maximum recorded track segments per channel session (`channel.go`).
pub const MAX_CAPTURE_TRACKS: usize = 1024;
/// Default idle timeout for video sources (`10 s`).
pub const DEFAULT_VIDEO_IDLE_TIMEOUT: Duration = Duration::from_secs(10);
/// Default idle timeout for audio sources (`10 min`).
pub const DEFAULT_AUDIO_IDLE_TIMEOUT: Duration = Duration::from_secs(600);

/// JSON manifest written alongside per-source recording files (`channel.go:captureManifest`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CaptureManifest {
    pub version: i32,
    pub channel_id: i64,
    pub started_at: String,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub ended_at: Option<String>,
    pub alignment: String,
    pub tracks: Vec<CaptureTrack>,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub notes: Vec<String>,
    #[serde(skip_serializing_if = "String::is_empty", default)]
    pub error: String,
}

/// One participant/slot segment entry in [`CaptureManifest`] (`channel.go:captureTrack`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CaptureTrack {
    pub publisher: String,
    pub slot: String,
    pub ssrc: u32,
    pub source_epoch: u64,
    pub codec: String,
    pub file: String,
    pub start_ms: i64,
    #[serde(skip_serializing_if = "is_zero_i64", default)]
    pub end_ms: i64,
}

fn is_zero_i64(v: &i64) -> bool {
    *v == 0
}

struct CapturePacket {
    packet: RtpPacket,
    delivery: MediaDelivery,
    commit: MediaCommit,
    at: Time,
    at_inst: Instant,
    size: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct CaptureSource {
    publisher: String,
    slot: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CaptureStream {
    ssrc: u32,
    epoch: u64,
}

struct CaptureChild {
    id: i64,
    session: Arc<SessionHandle>,
    track_index: usize,
    video: bool,
    started: bool,
    ready_at: Instant,
    last_seen: Time,
    last_seen_inst: Instant,
    last_pli: Option<Instant>,
}

struct CaptureQueue {
    items: VecDeque<CapturePacket>,
    queued: usize,
}

struct CaptureChildRouter;
impl TapRouter for CaptureChildRouter {
    fn add_tap(
        &self,
        _channel_id: i64,
        _tap_id: &str,
        _audio: Option<Arc<dyn TrackWriter>>,
        _video: Option<Arc<dyn TrackWriter>>,
    ) {
    }
    fn remove_tap(&self, _tap_id: &str) {}
}

/// Coordinates per-participant, per-slot FFmpeg processes for channel
/// recordings (`channel.go:ChannelRecorder`).
pub struct ChannelRecorder {
    pub(crate) processes: Arc<Recorder>,
    pub(crate) prune_scan: Mutex<Option<RecordingPruneScan>>,
    pub(crate) sessions: Mutex<ChannelSessions>,
    next: AtomicI64,
    video_idle_timeout: Mutex<Duration>,
    audio_idle_timeout: Mutex<Duration>,
}

pub(crate) struct ChannelSessions {
    pub(crate) map: HashMap<i64, Arc<ChannelCapture>>,
    pub(crate) closed: bool,
}

impl ChannelRecorder {
    /// Creates a [`ChannelRecorder`] (`channel.go:NewChannelRecorder`).
    pub fn new(cfg: Config, observers: Option<Observers>) -> Self {
        Self {
            processes: Arc::new(Recorder::new(cfg, observers)),
            prune_scan: Mutex::new(None),
            sessions: Mutex::new(ChannelSessions {
                map: HashMap::new(),
                closed: false,
            }),
            next: AtomicI64::new(0),
            video_idle_timeout: Mutex::new(DEFAULT_VIDEO_IDLE_TIMEOUT),
            audio_idle_timeout: Mutex::new(DEFAULT_AUDIO_IDLE_TIMEOUT),
        }
    }

    /// Returns a reference to the underlying process [`Recorder`].
    pub fn processes(&self) -> &Arc<Recorder> {
        &self.processes
    }

    /// Overrides the video/audio idle segment timeouts (for tests).
    pub fn set_idle_timeouts(&self, video: Duration, audio: Duration) {
        *self
            .video_idle_timeout
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = video;
        *self
            .audio_idle_timeout
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = audio;
    }

    /// Returns the active [`ChannelCapture`] for `channel_id` (for direct tap tests).
    pub fn capture(&self, channel_id: i64) -> Option<Arc<ChannelCapture>> {
        self.sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .map
            .get(&channel_id)
            .cloned()
    }

    /// Starts channel recording (`ChannelRecorder.Start`).
    pub fn start(
        self: &Arc<Self>,
        cancel: &CancelToken,
        channel_id: i64,
        router: Arc<dyn TapRouter>,
    ) -> Result<Session, RecorderError> {
        if !self.processes.cfg.enabled {
            return Err(RecorderError::sentinel(ErrorKind::Disabled));
        }
        if channel_id <= 0 {
            return Err(RecorderError::sentinel(ErrorKind::InvalidConfig));
        }
        cancel.check()?;
        self.processes.cfg.validate()?;

        let capture = {
            let mut guard = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
            if guard.closed {
                return Err(RecorderError::sentinel(ErrorKind::Closed));
            }
            if guard.map.contains_key(&channel_id) {
                return Err(RecorderError::sentinel(ErrorKind::AlreadyRecording));
            }
            if guard.map.len() as i64 >= self.processes.cfg.max_concurrent {
                return Err(RecorderError::sentinel(ErrorKind::Capacity));
            }
            let work = CancelToken::new();
            let gen_id = self.next.fetch_add(1, Ordering::SeqCst) + 1;
            let cap = Arc::new(ChannelCapture {
                owner: Arc::clone(self),
                channel_id,
                router,
                tap_id: tap_id(channel_id, gen_id as u64),
                cancel: work,
                ready: Signal::new(),
                ready_err: Mutex::new(None),
                done: Signal::new(),
                file_path: Mutex::new(PathBuf::new()),
                started: Mutex::new(Time::default()),
                result: Mutex::new(None),
                life: RwLock::new(false),
                queue: (
                    Mutex::new(CaptureQueue {
                        items: VecDeque::new(),
                        queued: 0,
                    }),
                    Condvar::new(),
                ),
                owned_ids: Mutex::new(HashSet::new()),
            });
            guard.map.insert(channel_id, Arc::clone(&cap));
            cap
        };

        let work_cancel = capture.cancel.clone();
        let stop_startup_cancellation = cancel.after_cancel(move || work_cancel.cancel());
        {
            let cap_run = Arc::clone(&capture);
            thread::spawn(move || {
                cap_run.run(stop_startup_cancellation);
            });
        }

        let deadline = Instant::now() + DEFAULT_STOP_GRACE_PERIOD + DEFAULT_KILL_WAIT;
        loop {
            if capture.ready.is_signaled() {
                if let Some(err) = capture
                    .ready_err
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone()
                {
                    return Err(err);
                }
                let file_path = capture
                    .file_path
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone();
                let started_at = *capture.started.lock().unwrap_or_else(|e| e.into_inner());
                return Ok(Session {
                    channel_id,
                    file_path,
                    started_at,
                    done: capture.done.clone(),
                    handle: None,
                });
            }
            if cancel.is_cancelled() {
                capture.cancel.cancel();
                return Err(RecorderError::sentinel(ErrorKind::Canceled));
            }
            let now = Instant::now();
            if now >= deadline {
                capture.cancel.cancel();
                return Err(RecorderError::sentinel(ErrorKind::StartupCleanupTimeout));
            }
            let _ = capture
                .ready
                .wait_timeout((deadline - now).min(Duration::from_millis(2)));
        }
    }

    /// Stops recording `channel_id` (`ChannelRecorder.Stop`).
    pub fn stop(&self, channel_id: i64) -> Result<(), RecorderError> {
        self.stop_context(&CancelToken::new(), channel_id)
    }

    /// Stops recording `channel_id` with cancellation (`ChannelRecorder.StopContext`).
    pub fn stop_context(&self, cancel: &CancelToken, channel_id: i64) -> Result<(), RecorderError> {
        let capture = self
            .sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .map
            .get(&channel_id)
            .cloned()
            .ok_or_else(|| RecorderError::sentinel(ErrorKind::NotRecording))?;
        capture.stop();
        let deadline = Instant::now() + DEFAULT_STOP_GRACE_PERIOD + DEFAULT_KILL_WAIT;
        loop {
            if capture.done.is_signaled() {
                return capture.result();
            }
            if cancel.is_cancelled() {
                return Err(RecorderError::sentinel(ErrorKind::Canceled));
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(RecorderError::sentinel(ErrorKind::StopTimeout));
            }
            let _ = capture
                .done
                .wait_timeout((deadline - now).min(Duration::from_millis(2)));
        }
    }

    /// Returns the number of active channel recordings (`ChannelRecorder.SessionCount`).
    pub fn session_count(&self) -> usize {
        self.sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .map
            .len()
    }

    /// Closes the channel recorder, stopping all active channel captures and
    /// closing the underlying process recorder (`ChannelRecorder.Close`).
    pub fn close(&self) -> Result<(), RecorderError> {
        self.close_prune_scan();
        let active: Vec<Arc<ChannelCapture>> = {
            let mut guard = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
            guard.closed = true;
            guard.map.values().cloned().collect()
        };
        for s in &active {
            s.stop();
        }
        let deadline = Instant::now() + DEFAULT_STOP_GRACE_PERIOD + DEFAULT_KILL_WAIT;
        let mut errs: Vec<Option<RecorderError>> = Vec::new();
        for s in &active {
            let now = Instant::now();
            if now >= deadline || !s.done.wait_timeout(deadline - now) {
                errs.push(Some(RecorderError::sentinel(ErrorKind::StopTimeout)));
                return Err(RecorderError::join(errs).unwrap());
            }
            errs.push(s.result().err());
        }
        errs.push(self.processes.close().err());
        match RecorderError::join(errs) {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }
}

/// Active per-channel capture coordinator implementing [`ScopedTrackWriter`]
/// (`channel.go:channelCapture`).
pub struct ChannelCapture {
    owner: Arc<ChannelRecorder>,
    channel_id: i64,
    router: Arc<dyn TapRouter>,
    tap_id: String,
    cancel: CancelToken,
    ready: Signal,
    ready_err: Mutex<Option<RecorderError>>,
    done: Signal,
    file_path: Mutex<PathBuf>,
    started: Mutex<Time>,
    result: Mutex<Option<RecorderError>>,
    life: RwLock<bool>, // true once stopped
    queue: (Mutex<CaptureQueue>, Condvar),
    owned_ids: Mutex<HashSet<i64>>,
}

impl ChannelCapture {
    /// Cancels this channel capture immediately (`channelCapture.cancel`).
    pub fn cancel(&self) {
        self.cancel.cancel();
        self.queue.1.notify_all();
    }

    /// Returns the completion signal of this capture.
    pub fn done(&self) -> &Signal {
        &self.done
    }

    /// Returns the published result error after `done` triggers.
    pub fn result(&self) -> Result<(), RecorderError> {
        match self
            .result
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
        {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    /// Stops this capture and every owned child process independently (`channelCapture.stop`).
    pub fn stop(&self) {
        self.cancel.cancel();
        self.queue.1.notify_all();
        {
            let mut stopped = self.life.write().unwrap_or_else(|e| e.into_inner());
            *stopped = true;
        }
        let ids: Vec<i64> = self
            .owned_ids
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .copied()
            .collect();
        for id in ids {
            let (pending, active) = {
                let st = self
                    .owner
                    .processes
                    .state
                    .0
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                (st.starting.get(&id).cloned(), st.sessions.get(&id).cloned())
            };
            if let Some(p) = pending {
                p.cancel.cancel();
            }
            if let Some(a) = active {
                let audio_empty = a.audio_tap.as_ref().is_none_or(|t| t.last_source() == 0);
                let video_empty = a
                    .video_tap
                    .as_ref()
                    .is_none_or(|t| t.tap().last_source() == 0);
                if audio_empty && video_empty {
                    a.discard_empty.store(true, Ordering::SeqCst);
                }
                a.request_stop();
            }
        }
    }

    fn run(self: &Arc<Self>, stop_startup_cancellation: Box<dyn FnOnce() -> bool + Send>) {
        let mut state = WorkerState {
            capture: Arc::clone(self),
            root: None,
            manifest_name: String::new(),
            manifest_created: false,
            manifest: CaptureManifest {
                version: 1,
                channel_id: self.channel_id,
                started_at: String::new(),
                ended_at: None,
                alignment: "server arrival offsets; approximate cross-source alignment".to_owned(),
                tracks: Vec::new(),
                notes: Vec::new(),
                error: String::new(),
            },
            started: Time::default(),
            children: HashMap::new(),
            skipped: HashMap::new(),
            result: None,
            registered: false,
            ready_sent: false,
            stop_startup_cancellation: Some(stop_startup_cancellation),
            cleaned_up: false,
        };

        state.execute();
        // `WorkerState::drop` runs `cleanup()` on both normal return and panic unwind.
    }
}

impl TrackWriter for ChannelCapture {
    fn write_rtp(&self, _pkt: &RtpPacket) -> Result<(), MediaWriteError> {
        Err(Box::new(RecorderError::other(
            "recording requires scoped media",
        )))
    }

    fn as_scoped(self: Arc<Self>) -> Option<Arc<dyn ScopedTrackWriter>> {
        Some(self)
    }
}

impl ScopedTrackWriter for ChannelCapture {
    fn write_media(
        &self,
        pkt: &RtpPacket,
        delivery: MediaDelivery,
        commit: MediaCommit,
    ) -> Result<(), MediaWriteError> {
        if self.cancel.is_cancelled() {
            return Err(Box::new(RecorderError::sentinel(ErrorKind::Closed)));
        }
        let size = pkt.marshal_size();
        if size > 65535 {
            return Err(Box::new(RecorderError::sentinel(ErrorKind::InvalidPacket)));
        }
        let mut q = self.queue.0.lock().unwrap_or_else(|e| e.into_inner());
        if q.queued + size > CAPTURE_QUEUE_BYTES || q.items.len() >= CAPTURE_QUEUE_CAPACITY {
            return Ok(());
        }
        q.queued += size;
        q.items.push_back(CapturePacket {
            packet: pkt.clone(),
            delivery,
            commit,
            at: now_time(),
            at_inst: Instant::now(),
            size,
        });
        self.queue.1.notify_one();
        Ok(())
    }
}

struct WorkerState {
    capture: Arc<ChannelCapture>,
    root: Option<RecordingRoot>,
    manifest_name: String,
    manifest_created: bool,
    manifest: CaptureManifest,
    started: Time,
    children: HashMap<CaptureSource, CaptureChild>,
    skipped: HashMap<CaptureSource, CaptureStream>,
    result: Option<RecorderError>,
    registered: bool,
    ready_sent: bool,
    stop_startup_cancellation: Option<Box<dyn FnOnce() -> bool + Send>>,
    cleaned_up: bool,
}

impl Drop for WorkerState {
    fn drop(&mut self) {
        self.cleanup();
    }
}

impl WorkerState {
    fn execute(&mut self) {
        let dir = match abs_clean_path(Path::new(&self.capture.owner.processes.cfg.dir)) {
            Ok(p) => p,
            Err(e) => {
                self.result = Some(e);
                return;
            }
        };
        let root = match open_recording_root(&dir) {
            Ok(r) => r,
            Err(e) => {
                self.result = Some(e);
                return;
            }
        };
        let mut nonce = [0u8; 16];
        if let Err(e) = getrandom::fill(&mut nonce) {
            self.root = Some(root);
            self.result = Some(RecorderError::other(e.to_string()));
            return;
        }
        let name = format!(
            "channel-{}-{}.json",
            self.capture.channel_id,
            hex_encode(&nonce)
        );
        let mut opts = OpenOptions::new();
        opts.read(true).write(true).create_new(true);
        #[cfg(unix)]
        {
            use cap_std::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        match root.open_with(&name, &opts) {
            Ok(file) => drop(file),
            Err(e) => {
                self.root = Some(root);
                self.result = Some(RecorderError::other(e.to_string()));
                return;
            }
        }
        self.root = Some(root);
        self.manifest_name = name.clone();
        self.manifest_created = true;

        self.started = now_time();
        let started = system_time();
        *self
            .capture
            .file_path
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = dir.join(&name);
        *self
            .capture
            .started
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = started;
        self.manifest.started_at = format_rfc3339_nano_utc(started);

        if let Err(e) = self.write_manifest() {
            self.result = Some(e);
            return;
        }
        if self.capture.cancel.is_cancelled() {
            self.result = Some(RecorderError::sentinel(ErrorKind::Canceled));
            return;
        }
        let writer_arc: Arc<dyn TrackWriter> = Arc::clone(&self.capture) as Arc<dyn TrackWriter>;
        self.capture.router.add_tap(
            self.capture.channel_id,
            &self.capture.tap_id,
            Some(Arc::clone(&writer_arc)),
            Some(writer_arc),
        );
        self.registered = true;
        let disarmed = self.stop_startup_cancellation.take().is_some_and(|f| f());
        if !disarmed || self.capture.cancel.is_cancelled() {
            self.result = Some(RecorderError::sentinel(ErrorKind::Canceled));
            return;
        }
        self.ready_sent = true;
        self.capture.ready.trigger();

        let mut last_tick = Instant::now();
        loop {
            if self.capture.cancel.is_cancelled() {
                return;
            }
            let entry = {
                let mut q = self
                    .capture
                    .queue
                    .0
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                if let Some(item) = q.items.pop_front() {
                    q.queued = q.queued.saturating_sub(item.size);
                    Some(item)
                } else if self.capture.cancel.is_cancelled() {
                    return;
                } else {
                    let wait = Duration::from_millis(100)
                        .saturating_sub(last_tick.elapsed())
                        .max(Duration::from_millis(1));
                    let (mut q, _) = self
                        .capture
                        .queue
                        .1
                        .wait_timeout(q, wait)
                        .unwrap_or_else(|e| e.into_inner());
                    if let Some(item) = q.items.pop_front() {
                        q.queued = q.queued.saturating_sub(item.size);
                        Some(item)
                    } else {
                        None
                    }
                }
            };
            if let Some(entry) = entry
                && entry.at_inst.elapsed() <= Duration::from_secs(1)
                && let Err(e) = self.consume(entry)
            {
                self.result = Some(e);
                return;
            }
            if last_tick.elapsed() >= Duration::from_millis(100) {
                last_tick = Instant::now();
                if let Err(e) = self.tick() {
                    self.result = Some(e);
                    return;
                }
            }
        }
    }

    fn tick(&mut self) -> Result<(), RecorderError> {
        let now = Instant::now();
        let video_idle = *self
            .capture
            .owner
            .video_idle_timeout
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let audio_idle = *self
            .capture
            .owner
            .audio_idle_timeout
            .lock()
            .unwrap_or_else(|e| e.into_inner());

        let sources: Vec<CaptureSource> = self.children.keys().cloned().collect();
        for source in sources {
            let Some(child) = self.children.get(&source) else {
                continue;
            };
            if child.session.done.is_signaled() {
                if let Err(err) = child.session.result() {
                    return Err(RecorderError::join([
                        Some(RecorderError::other(
                            "recording source process exited unexpectedly",
                        )),
                        Some(err),
                    ])
                    .unwrap());
                }
                let child = self.children.remove(&source).unwrap();
                self.finish_child(child)?;
                continue;
            }
            let idle = if child.video { video_idle } else { audio_idle };
            if now.duration_since(child.last_seen_inst) > idle {
                let child = self.children.remove(&source).unwrap();
                self.finish_child(child)?;
                continue;
            }
            if let Some(child_mut) = self.children.get_mut(&source)
                && child_mut.video
                && now > child_mut.ready_at
                && child_mut
                    .last_pli
                    .is_none_or(|p| now.duration_since(p) > Duration::from_secs(2))
            {
                let track = &self.manifest.tracks[child_mut.track_index];
                self.capture.router.request_source_keyframe(
                    &track.publisher,
                    &track.slot,
                    track.ssrc,
                );
                child_mut.last_pli = Some(now);
            }
        }
        Ok(())
    }

    fn cleanup(&mut self) {
        if self.cleaned_up {
            return;
        }
        self.cleaned_up = true;
        if let Some(disarm) = self.stop_startup_cancellation.take() {
            let _ = disarm();
        }
        if std::thread::panicking() && self.result.is_none() {
            self.result = Some(RecorderError::other("channel recording worker panicked"));
        }
        self.capture.stop();
        let removed_sig = Signal::new();
        if self.registered {
            let router = Arc::clone(&self.capture.router);
            let tid = self.capture.tap_id.clone();
            let sig = removed_sig.clone();
            thread::spawn(move || {
                router.remove_tap(&tid);
                sig.trigger();
            });
        } else {
            removed_sig.trigger();
        }

        let children: Vec<CaptureChild> = self.children.drain().map(|(_, c)| c).collect();
        let mut child_errs: Vec<Option<RecorderError>> = Vec::new();
        if !children.is_empty() {
            let mut results: Vec<(usize, Time, bool, Option<RecorderError>)> =
                Vec::with_capacity(children.len());
            let cap = Arc::clone(&self.capture);
            thread::scope(|scope| {
                let mut handles = Vec::with_capacity(children.len());
                for child in children {
                    let cap_c = Arc::clone(&cap);
                    handles.push(scope.spawn(move || {
                        let err = finish_child_process(&cap_c, &child).err();
                        (child.track_index, child.last_seen, child.started, err)
                    }));
                }
                for h in handles {
                    if let Ok(r) = h.join() {
                        results.push(r);
                    }
                }
            });
            for (idx, last_seen, started, err) in results {
                self.manifest.tracks[idx].end_ms = last_seen.sub(self.started) / MILLISECOND;
                if !started && err.is_none() {
                    self.manifest.tracks[idx].file.clear();
                }
                child_errs.push(err);
            }
        }
        removed_sig.wait();
        if let Some(joined) = RecorderError::join(child_errs) {
            self.result = RecorderError::join([self.result.take(), Some(joined)]);
        }

        if self.manifest_created {
            self.manifest.ended_at = Some(format_rfc3339_nano_utc(system_time()));
            if let Some(ref err) = self.result {
                self.manifest.error = err.to_string();
            }
            if let Err(e) = self.write_manifest() {
                self.result = RecorderError::join([self.result.take(), Some(e)]);
            }
        }
        if let Some(ref root) = self.root
            && let Err(e) = root.close()
        {
            self.result = RecorderError::join([self.result.take(), Some(e)]);
        }
        if let Some(ref err) = self.result {
            self.capture.owner.processes.report_error("source");
            tracing::warn!(
                channel_id = self.capture.channel_id,
                error = %err,
                "channel recording failed"
            );
        }
        *self
            .capture
            .result
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = self.result.clone();
        if !self.ready_sent {
            *self
                .capture
                .ready_err
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = self.result.clone();
            self.capture.ready.trigger();
        }
        {
            let mut guard = self
                .capture
                .owner
                .sessions
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            guard.map.remove(&self.capture.channel_id);
        }
        self.capture.done.trigger();
    }

    fn append_note(&mut self, note: String) {
        if self.manifest.notes.len() < MAX_MANIFEST_NOTES {
            self.manifest.notes.push(note);
        } else if self.manifest.notes.len() == MAX_MANIFEST_NOTES {
            self.manifest
                .notes
                .push("additional skipped sources omitted".to_owned());
        }
    }

    fn write_manifest(&self) -> Result<(), RecorderError> {
        let Some(ref root) = self.root else {
            return Err(RecorderError::other("recording root is nil"));
        };
        let mut filtered = self.manifest.clone();
        filtered.tracks = self
            .manifest
            .tracks
            .iter()
            .filter(|t| !t.file.is_empty())
            .cloned()
            .collect();
        let mut raw = serde_json::to_vec_pretty(&filtered)
            .map_err(|e| RecorderError::other(e.to_string()))?;
        raw.push(b'\n');

        let temporary = format!("{}.tmp", self.manifest_name);
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use cap_std::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = root
            .open_with(&temporary, &opts)
            .map_err(|e| RecorderError::other(e.to_string()))?;

        let res = (|| -> Result<(), RecorderError> {
            file.write_all(&raw)
                .map_err(|e| RecorderError::other(e.to_string()))?;
            file.sync_all()
                .map_err(|e| RecorderError::other(e.to_string()))?;
            drop(file);
            root.rename(&temporary, &self.manifest_name)
                .map_err(|e| RecorderError::other(e.to_string()))?;
            Ok(())
        })();
        if res.is_err()
            && let Err(rm_err) = root.remove_file(&temporary)
            && rm_err.kind() != io::ErrorKind::NotFound
        {
            return Err(RecorderError::join([
                res.err(),
                Some(RecorderError::other(rm_err.to_string())),
            ])
            .unwrap());
        }
        res
    }

    fn consume(&mut self, entry: CapturePacket) -> Result<(), RecorderError> {
        let mut allowed = false;
        let check_res = (entry.commit)(&mut || {
            allowed = true;
            Ok(())
        });
        if let Err(e) = check_res {
            return Err(RecorderError::other(e.to_string()));
        }
        if !allowed {
            return Ok(());
        }

        let d = &entry.delivery;
        let video = d.slot == SLOT_CAM || d.slot == SLOT_SCREEN;
        if !video && d.slot != SLOT_MIC && d.slot != SLOT_SCREEN_AUDIO {
            return Err(RecorderError::sentinel(ErrorKind::InvalidPacket));
        }

        let source = CaptureSource {
            publisher: d.sender_id.clone(),
            slot: d.slot.clone(),
        };
        let needs_rotate = self.children.get(&source).is_some_and(|c| {
            let t = &self.manifest.tracks[c.track_index];
            t.ssrc != entry.packet.header.ssrc || t.source_epoch != d.source_epoch
        });
        if needs_rotate {
            let old = self.children.remove(&source).unwrap();
            self.finish_child(old)?;
        }

        let stream = CaptureStream {
            ssrc: entry.packet.header.ssrc,
            epoch: d.source_epoch,
        };
        if self.skipped.get(&source) == Some(&stream) {
            return Ok(());
        }

        if video && d.codec != MIME_TYPE_VP8 {
            if let Some(old) = self.children.remove(&source) {
                self.finish_child(old)?;
            }
            self.skipped.insert(source, stream);
            tracing::warn!(
                channel_id = self.capture.channel_id,
                publisher = %d.sender_id,
                slot = %d.slot,
                codec = %d.codec,
                "recording source skipped: unsupported video codec"
            );
            self.append_note(format!(
                "{} {} from {}ms not recorded: unsupported video codec {:?}",
                d.sender_id,
                d.slot,
                entry.at.sub(self.started) / MILLISECOND,
                d.codec
            ));
            return self.write_manifest();
        }

        if !self.children.contains_key(&source) {
            if self.manifest.tracks.len() >= MAX_CAPTURE_TRACKS {
                return Err(RecorderError::other("recording segment limit reached"));
            }
            let (kind, codec) = if video {
                ("video", "VP8")
            } else {
                ("audio", "opus")
            };
            let id = self.capture.owner.next.fetch_add(1, Ordering::SeqCst) + 1;
            self.capture
                .owned_ids
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(id);

            let base_track = CaptureTrack {
                publisher: d.sender_id.clone(),
                slot: d.slot.clone(),
                ssrc: entry.packet.header.ssrc,
                source_epoch: d.source_epoch,
                codec: codec.to_owned(),
                file: String::new(),
                start_ms: entry.at.sub(self.started) / MILLISECOND,
                end_ms: 0,
            };

            let mut reserved = false;
            let start_res = {
                let root_ref = self.root.as_ref();
                let manifest_ref = &mut self.manifest;
                let manifest_name = &self.manifest_name;
                let mut pending_track = Some(base_track);
                let mut reserve_cb = |output_name: &str| -> Result<(), RecorderError> {
                    let mut track = pending_track
                        .take()
                        .ok_or_else(|| RecorderError::other("duplicate track reservation"))?;
                    track.file = output_name.to_owned();
                    manifest_ref.tracks.push(track);
                    reserved = true;
                    write_manifest_parts(root_ref, manifest_name, manifest_ref)
                };
                self.capture.owner.processes.start_internal(
                    &self.capture.cancel,
                    id,
                    Arc::new(CaptureChildRouter),
                    kind,
                    root_ref,
                    Some(&mut reserve_cb),
                )
            };

            match start_res {
                Ok(session) => {
                    let track_index = self.manifest.tracks.len() - 1;
                    let handle = session.handle.expect("process recorder session has handle");
                    self.children.insert(
                        source.clone(),
                        CaptureChild {
                            id,
                            session: handle,
                            track_index,
                            video,
                            started: false,
                            ready_at: Instant::now() + Duration::from_millis(250),
                            last_seen: entry.at,
                            last_seen_inst: entry.at_inst,
                            last_pli: None,
                        },
                    );
                }
                Err(err) => {
                    if reserved {
                        let _ = self.manifest.tracks.pop();
                    }
                    if err.is(ErrorKind::Capacity) {
                        self.capture
                            .owned_ids
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .remove(&id);
                        self.skipped.insert(source, stream);
                        tracing::warn!(
                            channel_id = self.capture.channel_id,
                            publisher = %d.sender_id,
                            slot = %d.slot,
                            "recording source skipped: concurrent recording limit reached"
                        );
                        self.append_note(format!(
                            "{} {} from {}ms not recorded: concurrent recording limit reached",
                            d.sender_id,
                            d.slot,
                            entry.at.sub(self.started) / MILLISECOND
                        ));
                        return self.write_manifest();
                    }
                    self.capture.stop();
                    let (pending, active) = {
                        let st = self
                            .capture
                            .owner
                            .processes
                            .state
                            .0
                            .lock()
                            .unwrap_or_else(|e| e.into_inner());
                        (st.starting.get(&id).cloned(), st.sessions.get(&id).cloned())
                    };
                    if let Some(p) = pending {
                        p.cancel.cancel();
                        p.done.wait();
                    }
                    if let Some(a) = active {
                        let _ = self.capture.owner.processes.stop_session(&a);
                        a.done.wait();
                    }
                    self.capture
                        .owned_ids
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .remove(&id);
                    return Err(RecorderError::wrap(
                        format!("recording {} source", d.slot),
                        err,
                    ));
                }
            }
        }

        let child = self.children.get_mut(&source).unwrap();
        child.last_seen = entry.at;
        child.last_seen_inst = entry.at_inst;
        if Instant::now() < child.ready_at {
            return Ok(());
        }
        if video && !child.started {
            let Some((desc, payload)) = parse_vp8_descriptor(&entry.packet.payload) else {
                return Ok(());
            };
            if desc.s != 1
                || desc.pid != 0
                || payload.len() < 10
                || (payload[0] & 1) != 0
                || payload[3] != 0x9d
                || payload[4] != 1
                || payload[5] != 0x2a
            {
                return Ok(());
            }
        }

        let mut packet = entry.packet;
        packet.header.extension = false;
        packet.header.extensions.clear();
        packet.header.csrc.clear();
        let tap = if video {
            packet.header.payload_type = 96;
            child
                .session
                .video_tap
                .as_ref()
                .map(|v| Arc::clone(v.tap()))
        } else {
            packet.header.payload_type = 111;
            child.session.audio_tap.clone()
        };
        let Some(tap) = tap else {
            return Ok(());
        };

        let stopped = self.capture.life.read().unwrap_or_else(|e| e.into_inner());
        if *stopped
            || self.capture.cancel.is_cancelled()
            || entry.at_inst.elapsed() > Duration::from_secs(1)
        {
            return Ok(());
        }

        let track_index = child.track_index;
        let started_flag = &mut child.started;
        let manifest_tracks = &mut self.manifest.tracks;
        let capture_started = self.started;
        let write_res = (entry.commit)(&mut || {
            tap.write_rtp_packet(Some(&packet))
                .map_err(|e| Box::new(e) as MediaWriteError)?;
            if !*started_flag {
                *started_flag = true;
                manifest_tracks[track_index].start_ms = entry.at.sub(capture_started) / MILLISECOND;
            }
            Ok(())
        });
        drop(stopped);
        write_res.map_err(|e| RecorderError::other(e.to_string()))
    }

    fn finish_child(&mut self, child: CaptureChild) -> Result<(), RecorderError> {
        let res = finish_child_process(&self.capture, &child);
        self.manifest.tracks[child.track_index].end_ms =
            child.last_seen.sub(self.started) / MILLISECOND;
        if !child.started && res.is_ok() {
            self.manifest.tracks[child.track_index].file.clear();
        }
        res
    }
}

fn finish_child_process(
    capture: &Arc<ChannelCapture>,
    child: &CaptureChild,
) -> Result<(), RecorderError> {
    if !child.started {
        child.session.discard_empty.store(true, Ordering::SeqCst);
    }
    let res = capture.owner.processes.stop_session(&child.session);
    if res.is_err() {
        capture.stop();
    }
    child.session.done.wait();
    capture
        .owned_ids
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&child.id);
    res
}

fn write_manifest_parts(
    root: Option<&RecordingRoot>,
    manifest_name: &str,
    manifest: &CaptureManifest,
) -> Result<(), RecorderError> {
    let Some(root) = root else {
        return Err(RecorderError::other("recording root is nil"));
    };
    let mut filtered = manifest.clone();
    filtered.tracks = manifest
        .tracks
        .iter()
        .filter(|t| !t.file.is_empty())
        .cloned()
        .collect();
    let mut raw =
        serde_json::to_vec_pretty(&filtered).map_err(|e| RecorderError::other(e.to_string()))?;
    raw.push(b'\n');

    let temporary = format!("{manifest_name}.tmp");
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use cap_std::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = root
        .open_with(&temporary, &opts)
        .map_err(|e| RecorderError::other(e.to_string()))?;
    let res = (|| -> Result<(), RecorderError> {
        file.write_all(&raw)
            .map_err(|e| RecorderError::other(e.to_string()))?;
        file.sync_all()
            .map_err(|e| RecorderError::other(e.to_string()))?;
        drop(file);
        root.rename(&temporary, manifest_name)
            .map_err(|e| RecorderError::other(e.to_string()))?;
        Ok(())
    })();
    if res.is_err()
        && let Err(rm_err) = root.remove_file(&temporary)
        && rm_err.kind() != io::ErrorKind::NotFound
    {
        return Err(RecorderError::join([
            res.err(),
            Some(RecorderError::other(rm_err.to_string())),
        ])
        .unwrap());
    }
    res
}
