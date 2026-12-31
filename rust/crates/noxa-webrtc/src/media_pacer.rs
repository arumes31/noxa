//! Media pacer with strict-priority voice lane, sustained-burst overload
//! throttling, RTX repair coalescing, RTX sequence management, and TWCC
//! transport sequence numbering (`media_pacer.go`, `media_pacer_repair.go`,
//! `media_pacer_diagnostics.go`).

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU16, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use noxa_gocompat_time::Time;

use crate::media_egress::{
    MediaEgressRegistry, MediaPacketKind, MediaTerminalDropCounters, MediaTerminalDropReason,
    VideoPacerDiagnostics, WriteErrorKind,
};
use crate::rtp::{MILLISECOND, RtpHeader, SECOND, now_time};
use crate::video_reorder::{VIDEO_REORDER_BYTES, VIDEO_REORDER_PACKETS, VIDEO_REORDER_WAIT};

/// Hard video pacer packet cap (`media_pacer.go`).
pub const MEDIA_PACER_PACKETS: usize = VIDEO_REORDER_PACKETS;
/// Initial dynamically grown video ring capacity.
pub const MEDIA_PACER_INITIAL_PACKETS: usize = 64;
/// Hard video pacer byte cap.
pub const MEDIA_PACER_BYTES: usize = VIDEO_REORDER_BYTES;
/// Maximum lifetime of a queued video packet.
pub const MEDIA_PACER_LIFETIME: i64 = VIDEO_REORDER_WAIT + 500 * MILLISECOND;
/// Sustained-burst ceiling above the congestion estimate.
pub const MEDIA_PACER_SUSTAINED_BURST: i64 = 40 * MILLISECOND;
/// Duration of one primary video input measurement bin.
pub const MEDIA_INPUT_BIN: i64 = 100 * MILLISECOND;
/// Number of primary video input measurement bins (1 s window).
pub const MEDIA_INPUT_BINS: usize = 10;
/// Median-input-to-estimate ratio above which sustained output is held to 1.0x.
pub const MEDIA_OVERLOAD_RATIO: f64 = 1.2;
/// Hard voice ring packet cap.
pub const MEDIA_AUDIO_PACKETS: usize = 256;
/// Hard voice ring byte cap.
pub const MEDIA_AUDIO_BYTES: usize = 128 * 1024;
/// Maximum lifetime of a queued voice packet.
pub const MEDIA_AUDIO_LIFETIME: i64 = 100 * MILLISECOND;
/// Retry delay for a voice packet encountering a contended scope gate.
pub const MEDIA_AUDIO_BUSY_RETRY: i64 = MILLISECOND;
/// Maximum retained per-RTX-SSRC sequence states.
pub const MEDIA_RTX_SEQUENCE_STATES: usize = 4096;
/// Burst pacing multiplier over the congestion estimate.
pub const MEDIA_PACING_GAIN: f64 = 1.5;
/// Initial target bitrate before receiver feedback arrives (6 Mbps).
pub const MEDIA_INITIAL_BITRATE: i64 = 6_000_000;

/// Errors returned by [`MediaPacer::write_at`] / [`MediaPacer::write`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PacerError {
    ClosedPipe,
    RtxSequenceLimit,
}

impl fmt::Display for PacerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ClosedPipe => write!(f, "io: read/write on closed pipe"),
            Self::RtxSequenceLimit => write!(f, "media pacer RTX sequence state limit reached"),
        }
    }
}

impl std::error::Error for PacerError {}

/// Downstream RTP packet writer invoked by the pacer after authorization.
pub type RtpWriterFn =
    Arc<dyn Fn(&RtpHeader, &[u8]) -> Result<usize, WriteErrorKind> + Send + Sync>;

/// Probe trigger hook installed by GCC (`estimator.StartVideoProbe`).
pub type VideoProbeFn = Arc<dyn Fn(i64) -> bool + Send + Sync>;

/// Coalescing key for queued RTX retransmissions (`media_pacer_repair.go`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct MediaRepairKey {
    pub stream_id: u64,
    pub ticket: u64,
    pub ssrc: u32,
    pub timestamp: u32,
    pub sequence: u16,
}

impl MediaRepairKey {
    pub fn is_active(self) -> bool {
        self.stream_id != 0
    }
}

/// Computes the repair coalescing key for an RTX packet (`queuedRepairKey`).
pub fn queued_repair_key(
    stream_id: u64,
    audio: bool,
    rtx_ssrc: u32,
    header: &RtpHeader,
    payload: &[u8],
) -> MediaRepairKey {
    if audio
        || rtx_ssrc == 0
        || header.ssrc != rtx_ssrc
        || payload.len() < 2
        || header.csrc.len() != 2
    {
        return MediaRepairKey::default();
    }
    let ticket = (u64::from(header.csrc[0]) << 32) | u64::from(header.csrc[1]);
    if ticket == 0 {
        return MediaRepairKey::default();
    }
    MediaRepairKey {
        stream_id,
        ticket,
        ssrc: header.ssrc,
        timestamp: header.timestamp,
        sequence: u16::from_be_bytes([payload[0], payload[1]]),
    }
}

/// Configuration for registering a stream on [`MediaPacer`].
#[derive(Clone, Default)]
pub struct PacedStreamConfig {
    pub binding_id: String,
    pub twcc_id: u8,
    pub audio: bool,
    pub rtx_ssrc: u32,
}

struct MediaRtxSequence {
    next: AtomicU16,
}

impl MediaRtxSequence {
    fn new(initial: u16) -> Self {
        Self {
            next: AtomicU16::new(initial),
        }
    }

    fn next_seq(&self) -> u16 {
        self.next.fetch_add(1, Ordering::Relaxed)
    }
}

#[derive(Default)]
struct RtxBinding {
    ssrc: u32,
    sequence: Option<Arc<MediaRtxSequence>>,
}

struct PacedStream {
    id: u64,
    writer: RtpWriterFn,
    active: AtomicBool,
    binding_id: String,
    twcc_id: u8,
    audio: bool,
    /// The peer negotiated transport-wide feedback for this stream.
    feedback: AtomicBool,
    rtx: Mutex<RtxBinding>,
}

struct PacedPacket {
    header: RtpHeader,
    payload: Vec<u8>,
    stream: Arc<PacedStream>,
    expires: Time,
    size: usize,
    repair: MediaRepairKey,
    kind: MediaPacketKind,
    rtx_sequence: Option<Arc<MediaRtxSequence>>,
}

#[derive(Default)]
struct MediaPacerCounters {
    dropped_queue_full: u64,
    dropped_expired: u64,
    dropped_retired: u64,
    dropped_scope: u64,
    coalesced_repairs: u64,
    sent_packets: u64,
    sent_bytes: u64,
    final_write_failures: u64,
    feedback_reports: u64,
    last_feedback: Time,
    terminal_drops: MediaTerminalDropCounters,
}

#[derive(Default)]
struct VideoRing {
    buf: Vec<Option<PacedPacket>>,
    head: usize,
    count: usize,
    bytes: usize,
}

impl VideoRing {
    fn grow(&mut self) {
        if self.count < self.buf.len() || self.buf.len() == MEDIA_PACER_PACKETS {
            return;
        }
        let new_cap = (self.buf.len() * 2).clamp(MEDIA_PACER_INITIAL_PACKETS, MEDIA_PACER_PACKETS);
        let mut new_buf: Vec<Option<PacedPacket>> = (0..new_cap).map(|_| None).collect();
        let old_len = self.buf.len();
        for (i, slot) in new_buf.iter_mut().enumerate().take(self.count) {
            let idx = (self.head + i) % old_len;
            *slot = self.buf[idx].take();
        }
        self.buf = new_buf;
        self.head = 0;
    }

    fn push_back(&mut self, packet: PacedPacket) {
        self.grow();
        let cap = self.buf.len();
        let idx = (self.head + self.count) % cap;
        self.bytes += packet.size;
        self.buf[idx] = Some(packet);
        self.count += 1;
    }

    fn push_front(&mut self, packet: PacedPacket) {
        self.grow();
        let cap = self.buf.len();
        self.head = (self.head + cap - 1) % cap;
        self.bytes += packet.size;
        self.buf[self.head] = Some(packet);
        self.count += 1;
    }

    fn pop_front(&mut self) -> Option<PacedPacket> {
        if self.count == 0 {
            return None;
        }
        let pkt = self.buf[self.head].take()?;
        self.head = (self.head + 1) % self.buf.len();
        self.count -= 1;
        self.bytes -= pkt.size;
        Some(pkt)
    }

    fn front(&self) -> Option<&PacedPacket> {
        if self.count == 0 {
            return None;
        }
        self.buf[self.head].as_ref()
    }

    fn clear(&mut self) {
        self.buf.clear();
        self.head = 0;
        self.count = 0;
        self.bytes = 0;
    }
}

struct AudioRing {
    buf: Vec<Option<PacedPacket>>,
    head: usize,
    count: usize,
    bytes: usize,
}

impl Default for AudioRing {
    fn default() -> Self {
        Self {
            buf: (0..MEDIA_AUDIO_PACKETS).map(|_| None).collect(),
            head: 0,
            count: 0,
            bytes: 0,
        }
    }
}

impl AudioRing {
    fn push_back(&mut self, packet: PacedPacket) {
        let idx = (self.head + self.count) % MEDIA_AUDIO_PACKETS;
        self.bytes += packet.size;
        self.buf[idx] = Some(packet);
        self.count += 1;
    }

    fn push_front(&mut self, packet: PacedPacket) {
        self.head = (self.head + MEDIA_AUDIO_PACKETS - 1) % MEDIA_AUDIO_PACKETS;
        self.bytes += packet.size;
        self.buf[self.head] = Some(packet);
        self.count += 1;
    }

    fn pop_front(&mut self) -> Option<PacedPacket> {
        if self.count == 0 {
            return None;
        }
        let pkt = self.buf[self.head].take()?;
        self.head = (self.head + 1) % MEDIA_AUDIO_PACKETS;
        self.count -= 1;
        self.bytes -= pkt.size;
        Some(pkt)
    }

    fn clear(&mut self) {
        for slot in &mut self.buf {
            *slot = None;
        }
        self.head = 0;
        self.count = 0;
        self.bytes = 0;
    }
}

struct PacerInner {
    next_stream_id: u64,
    streams: HashMap<u32, Arc<PacedStream>>,
    /// What signaling agreed per primary SSRC: the RTX SSRC (0 for none) and
    /// whether transport-wide feedback is on. It can precede `add_stream`.
    negotiated: HashMap<u32, (u32, bool)>,
    video: VideoRing,
    audio: AudioRing,
    bitrate: i64,
    closed: bool,
    audio_busy: bool,
    diagnostics: MediaPacerCounters,
    queued_repairs: HashSet<MediaRepairKey>,
    rtx_sequences: HashMap<u32, Arc<MediaRtxSequence>>,
    rtx_seed_override: Option<u16>,
    input_bins: [usize; MEDIA_INPUT_BINS],
    input_bin: usize,
    input_bin_start: Time,
    start_video_probe: Option<VideoProbeFn>,
    // Video pacing budget state (used by both manual tick and worker loop).
    last_tick: Time,
    budget: f64,
    sustained: f64,
}

impl PacerInner {
    fn advance_input(&mut self, now: Time) {
        if self.input_bin_start.is_zero()
            || now.sub(self.input_bin_start) >= MEDIA_INPUT_BIN * (MEDIA_INPUT_BINS as i64)
        {
            self.input_bins = [0; MEDIA_INPUT_BINS];
            self.input_bin = 0;
            self.input_bin_start = now;
            return;
        }
        while now.sub(self.input_bin_start) >= MEDIA_INPUT_BIN {
            self.input_bin = (self.input_bin + 1) % MEDIA_INPUT_BINS;
            self.input_bins[self.input_bin] = 0;
            self.input_bin_start = self.input_bin_start.add(MEDIA_INPUT_BIN);
        }
    }

    fn source_overloaded(&mut self, now: Time, estimate_bytes_per_sec: f64) -> bool {
        self.advance_input(now);
        let mut bins = self.input_bins;
        bins.sort_unstable();
        let bin_secs = MEDIA_INPUT_BIN as f64 / SECOND as f64;
        (bins[MEDIA_INPUT_BINS / 2] as f64) / bin_secs
            > MEDIA_OVERLOAD_RATIO * estimate_bytes_per_sec
    }

    fn push_video(&mut self, packet: PacedPacket) {
        let repair = packet.repair;
        self.video.push_back(packet);
        if repair.is_active() {
            self.queued_repairs.insert(repair);
        }
    }

    fn pop_video(&mut self) -> Option<PacedPacket> {
        let packet = self.video.pop_front()?;
        if packet.repair.is_active() {
            self.queued_repairs.remove(&packet.repair);
        }
        Some(packet)
    }

    fn requeue_video_busy(&mut self, packet: PacedPacket, now: Time) -> bool {
        if self.closed {
            return false;
        }
        if !packet.stream.active.load(Ordering::Relaxed) {
            self.diagnostics.dropped_retired += 1;
            return false;
        }
        if now >= packet.expires {
            self.diagnostics.dropped_expired += 1;
            return false;
        }
        if packet.repair.is_active() && self.queued_repairs.contains(&packet.repair) {
            self.diagnostics.coalesced_repairs += 1;
            return true;
        }
        if self.video.buf.is_empty()
            || self.video.count == MEDIA_PACER_PACKETS
            || self.video.bytes + packet.size > MEDIA_PACER_BYTES
        {
            self.diagnostics.dropped_queue_full += 1;
            return false;
        }
        let repair = packet.repair;
        self.video.push_front(packet);
        if repair.is_active() {
            self.queued_repairs.insert(repair);
        }
        true
    }

    fn requeue_audio_busy(&mut self, packet: PacedPacket, now: Time) -> bool {
        if self.closed
            || !packet.stream.active.load(Ordering::Relaxed)
            || now >= packet.expires
            || self.audio.count == MEDIA_AUDIO_PACKETS
        {
            return false;
        }
        self.audio.push_front(packet);
        true
    }

    fn next_rtx_initial(&mut self) -> u16 {
        if let Some(seed) = self.rtx_seed_override {
            self.rtx_seed_override = Some(seed.wrapping_add(1));
            return seed;
        }
        let mut buf = [0u8; 2];
        if getrandom::fill(&mut buf).is_ok() {
            u16::from_be_bytes(buf)
        } else {
            1
        }
    }

    fn video_probe_eligible(&self, ssrc: u32) -> bool {
        !self.closed
            && self.start_video_probe.is_some()
            && self.streams.get(&ssrc).is_some_and(|s| {
                s.active.load(Ordering::Relaxed)
                    && !s.audio
                    && (s.twcc_id != 0 || s.feedback.load(Ordering::Relaxed))
            })
    }
}

struct SharedState {
    inner: Mutex<PacerInner>,
    audio_wake: Condvar,
    stop_wake: Condvar,
    egress: Option<Arc<MediaEgressRegistry>>,
    history_mu: Mutex<(u16, u64)>,
    audio_sent: AtomicI64,
    video_started: AtomicBool,
}

impl SharedState {
    fn record_video_write(
        &self,
        packet: &PacedPacket,
        attempted: bool,
        n: usize,
        err: Option<WriteErrorKind>,
        reason: MediaTerminalDropReason,
    ) {
        if packet.stream.audio {
            return;
        }
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if !attempted {
            inner.diagnostics.dropped_scope += 1;
            inner.diagnostics.terminal_drops.inc(packet.kind, reason);
        } else if err.is_some() {
            inner.diagnostics.final_write_failures += 1;
        } else if n > 0 {
            inner.diagnostics.sent_packets += 1;
            inner.diagnostics.sent_bytes += n as u64;
        }
    }

    fn write_packet_retry_owned(
        &self,
        packet: PacedPacket,
        retry_busy: bool,
        now_fn: &dyn Fn() -> Time,
    ) -> (bool, Option<PacedPacket>) {
        let mut attempted = false;
        let mut final_write =
            |header: &RtpHeader, payload: &[u8]| -> Result<usize, WriteErrorKind> {
                attempted = true;
                let mut owned = header.clone();
                if let Some(ref seq) = packet.rtx_sequence {
                    owned.sequence_number = seq.next_seq();
                }
                if packet.stream.twcc_id != 0 {
                    let mut hist = self.history_mu.lock().unwrap_or_else(|e| e.into_inner());
                    let ext = hist.0.to_be_bytes().to_vec();
                    if owned.set_extension(packet.stream.twcc_id, ext).is_err() {
                        return Err(WriteErrorKind::Other);
                    }
                    hist.0 = hist.0.wrapping_add(1);
                    hist.1 += 1;
                }
                (packet.stream.writer)(&owned, payload)
            };

        let Some(ref egress) = self.egress else {
            let res = final_write(&packet.header, &packet.payload);
            let (n, err) = match res {
                Ok(n) => (n, None),
                Err(e) => (0, Some(e)),
            };
            self.record_video_write(
                &packet,
                attempted,
                n,
                err,
                MediaTerminalDropReason::Unclassified,
            );
            return (attempted, None);
        };

        if let Some(stream) = egress.stream(&packet.stream.binding_id) {
            let res = stream.write_result_kind_with_clock(
                &packet.header,
                &packet.payload,
                packet.kind,
                now_fn,
                &mut final_write,
            );
            let mut reason = res.reason;
            if !attempted
                && (reason == MediaTerminalDropReason::ScopeBusy
                    || reason == MediaTerminalDropReason::PolicyBusy)
            {
                if retry_busy {
                    return (false, Some(packet));
                }
                if reason == MediaTerminalDropReason::ScopeBusy {
                    reason = MediaTerminalDropReason::ScopeDeclined;
                }
            }
            self.record_video_write(&packet, attempted, res.bytes, res.error, reason);
        } else {
            self.record_video_write(
                &packet,
                false,
                0,
                None,
                MediaTerminalDropReason::MissingBinding,
            );
        }
        (attempted, None)
    }

    fn tick_video_with_requeue(&self, now_fn: &dyn Fn() -> Time) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.closed {
            return;
        }
        let tick_now = now_fn();
        if inner.last_tick.is_zero() {
            inner.last_tick = tick_now;
        }
        let raw_elapsed = tick_now.sub(inner.last_tick).clamp(0, 50 * MILLISECOND);
        let elapsed = raw_elapsed as f64 / SECOND as f64;
        let estimate = inner.bitrate as f64 / 8.0;
        let bytes_per_second = estimate * MEDIA_PACING_GAIN;
        inner.budget = (inner.budget + elapsed * bytes_per_second).min(0.05 * bytes_per_second);
        let burst_secs = MEDIA_PACER_SUSTAINED_BURST as f64 / SECOND as f64;
        inner.sustained = (inner.sustained + elapsed * estimate).min(burst_secs * estimate);
        let overloaded = inner.source_overloaded(tick_now, estimate);
        if !overloaded {
            inner.sustained = inner.sustained.max(0.0);
        }
        let voice = self.audio_sent.swap(0, Ordering::Relaxed) as f64;
        inner.budget = (inner.budget - voice).max(inner.budget.min(-0.05 * bytes_per_second));
        inner.sustained =
            (inner.sustained - voice).max(inner.sustained.min(-burst_secs * estimate));
        inner.last_tick = tick_now;

        let work = inner.video.count;
        for _ in 0..work {
            if inner.video.count == 0 || inner.closed {
                break;
            }
            let (active, expired) = {
                let front = inner.video.front().unwrap();
                (
                    front.stream.active.load(Ordering::Relaxed),
                    now_fn() >= front.expires,
                )
            };
            if !active {
                inner.diagnostics.dropped_retired += 1;
                let _ = inner.pop_video();
                continue;
            }
            if expired {
                inner.diagnostics.dropped_expired += 1;
                let _ = inner.pop_video();
                continue;
            }
            if inner.budget <= 0.0 || (overloaded && inner.sustained <= 0.0) {
                break;
            }
            if inner.audio.count > 0 || inner.audio_busy {
                break;
            }
            let packet = inner.pop_video().unwrap();
            let pkt_size = packet.size;
            drop(inner);
            let (attempted, busy_packet) = self.write_packet_retry_owned(packet, true, now_fn);
            inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if attempted {
                inner.budget -= pkt_size as f64;
                inner.sustained -= pkt_size as f64;
            }
            if let Some(pkt) = busy_packet
                && inner.requeue_video_busy(pkt, now_fn())
            {
                break;
            }
        }
    }

    fn drain_audio_once(&self, now_fn: &dyn Fn() -> Time) -> bool {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.audio_busy = true;
        let mut blocked = false;
        while inner.audio.count > 0 && !inner.closed {
            let packet = inner.audio.pop_front().unwrap();
            if !packet.stream.active.load(Ordering::Relaxed) || now_fn() >= packet.expires {
                continue;
            }
            let pkt_size = packet.size;
            drop(inner);
            let (attempted, busy_packet) = self.write_packet_retry_owned(packet, true, now_fn);
            if attempted {
                self.audio_sent
                    .fetch_add(pkt_size as i64, Ordering::Relaxed);
            }
            inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(pkt) = busy_packet
                && inner.requeue_audio_busy(pkt, now_fn())
            {
                blocked = true;
                break;
            }
        }
        inner.audio_busy = false;
        blocked
    }
}

/// Congestion-paced outbound RTP scheduler with strict-priority voice lane,
/// overload throttling, RTX repair coalescing, and TWCC numbering (`media_pacer.go`).
pub struct MediaPacer {
    shared: Arc<SharedState>,
    close_mu: Mutex<()>,
    video_worker: Mutex<Option<JoinHandle<()>>>,
    audio_worker: Mutex<Option<JoinHandle<()>>>,
}

impl MediaPacer {
    /// Creates a manual-clock [`MediaPacer`] without background threads, ideal
    /// for deterministic unit and golden tests. Drive with [`Self::tick_video`]
    /// and [`Self::drain_audio`].
    pub fn new_manual(start: Time, egress: Option<Arc<MediaEgressRegistry>>) -> Self {
        let shared = Arc::new(SharedState {
            inner: Mutex::new(PacerInner {
                next_stream_id: 1,
                streams: HashMap::new(),
                negotiated: HashMap::new(),
                video: VideoRing::default(),
                audio: AudioRing::default(),
                bitrate: MEDIA_INITIAL_BITRATE,
                closed: false,
                audio_busy: false,
                diagnostics: MediaPacerCounters::default(),
                queued_repairs: HashSet::new(),
                rtx_sequences: HashMap::new(),
                rtx_seed_override: None,
                input_bins: [0; MEDIA_INPUT_BINS],
                input_bin: 0,
                input_bin_start: Time::default(),
                start_video_probe: None,
                last_tick: start,
                budget: 0.0,
                sustained: 0.0,
            }),
            audio_wake: Condvar::new(),
            stop_wake: Condvar::new(),
            egress,
            history_mu: Mutex::new((0, 0)),
            audio_sent: AtomicI64::new(0),
            video_started: AtomicBool::new(false),
        });
        Self {
            shared,
            close_mu: Mutex::new(()),
            video_worker: Mutex::new(None),
            audio_worker: Mutex::new(None),
        }
    }

    /// Creates a live [`MediaPacer`] with background 5 ms video pacing and
    /// dedicated strict-priority audio worker threads.
    pub fn new(egress: Option<Arc<MediaEgressRegistry>>) -> Self {
        let pacer = Self::new_manual(now_time(), egress);
        let shared_audio = Arc::clone(&pacer.shared);
        let audio_handle = thread::spawn(move || {
            loop {
                let blocked = shared_audio.drain_audio_once(&now_time);
                let inner = shared_audio.inner.lock().unwrap_or_else(|e| e.into_inner());
                if inner.closed {
                    break;
                }
                if inner.audio.count > 0 && !blocked {
                    continue;
                }
                if blocked {
                    drop(
                        shared_audio
                            .audio_wake
                            .wait_timeout(inner, Duration::from_millis(1)),
                    );
                } else {
                    drop(shared_audio.audio_wake.wait(inner));
                }
            }
        });
        let shared_video = Arc::clone(&pacer.shared);
        let video_handle = thread::spawn(move || {
            loop {
                let inner = shared_video.inner.lock().unwrap_or_else(|e| e.into_inner());
                if inner.closed {
                    break;
                }
                let (inner, _) = shared_video
                    .stop_wake
                    .wait_timeout(inner, Duration::from_millis(5))
                    .unwrap_or_else(|e| e.into_inner());
                if inner.closed {
                    break;
                }
                drop(inner);
                shared_video.tick_video_with_requeue(&now_time);
            }
        });
        *pacer.audio_worker.lock().unwrap_or_else(|e| e.into_inner()) = Some(audio_handle);
        *pacer.video_worker.lock().unwrap_or_else(|e| e.into_inner()) = Some(video_handle);
        pacer
    }

    /// Sets a deterministic starting seed for newly allocated RTX sequence
    /// states (for golden/unit tests).
    pub fn set_rtx_seed_for_test(&self, seed: u16) {
        self.shared
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .rtx_seed_override = Some(seed);
    }

    /// Installs the GCC video-probe trigger callback (`startVideoProbe`).
    pub fn set_start_video_probe(&self, hook: VideoProbeFn) {
        self.shared
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .start_video_probe = Some(hook);
    }

    /// Registers a primary stream (and optional RTX SSRC via `config.rtx_ssrc`).
    pub fn add_stream(&self, ssrc: u32, config: PacedStreamConfig, writer: RtpWriterFn) {
        let rtx_ssrc;
        {
            let mut inner = self.shared.inner.lock().unwrap_or_else(|e| e.into_inner());
            if inner.closed {
                return;
            }
            if let Some(old) = inner.streams.get(&ssrc).cloned() {
                old.active.store(false, Ordering::Relaxed);
                let old_rtx = old.rtx.lock().unwrap_or_else(|e| e.into_inner()).ssrc;
                if old_rtx != 0 && inner.streams.get(&old_rtx).is_some_and(|s| s.id == old.id) {
                    inner.streams.remove(&old_rtx);
                }
            }
            let (negotiated_rtx, feedback) =
                inner.negotiated.get(&ssrc).copied().unwrap_or_default();
            rtx_ssrc = if config.rtx_ssrc != 0 {
                config.rtx_ssrc
            } else {
                negotiated_rtx
            };
            let id = inner.next_stream_id;
            inner.next_stream_id += 1;
            let stream = Arc::new(PacedStream {
                id,
                writer,
                active: AtomicBool::new(true),
                binding_id: config.binding_id,
                twcc_id: config.twcc_id,
                audio: config.audio,
                feedback: AtomicBool::new(feedback),
                rtx: Mutex::new(RtxBinding::default()),
            });
            inner.streams.insert(ssrc, stream);
        }
        if rtx_ssrc != 0 {
            self.add_rtx(ssrc, rtx_ssrc);
        }
    }

    /// Records what signaling agreed for `ssrc`, before or after the stream is
    /// added: its repair SSRC and transport-wide feedback.
    pub fn bind_negotiated(&self, ssrc: u32, rtx: u32, feedback: bool) {
        {
            let mut inner = self.shared.inner.lock().unwrap_or_else(|e| e.into_inner());
            if inner.closed {
                return;
            }
            inner.negotiated.insert(ssrc, (rtx, feedback));
            if let Some(stream) = inner.streams.get(&ssrc) {
                stream.feedback.store(feedback, Ordering::Relaxed);
            }
        }
        self.add_rtx(ssrc, rtx);
    }

    /// Forgets what signaling agreed for `ssrc`.
    pub fn unbind_negotiated(&self, ssrc: u32) {
        self.shared
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .negotiated
            .remove(&ssrc);
    }

    /// Registers an RTX companion SSRC for an existing primary stream,
    /// preserving stream identity and retaining per-RTX-SSRC sequence
    /// continuity across unbind/rebind.
    pub fn add_rtx(&self, ssrc: u32, rtx: u32) {
        if rtx == 0 || rtx == ssrc {
            return;
        }
        let mut inner = self.shared.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.closed {
            return;
        }
        let Some(stream) = inner.streams.get(&ssrc).cloned() else {
            return;
        };
        let prev_rtx = stream.rtx.lock().unwrap_or_else(|e| e.into_inner()).ssrc;
        if prev_rtx != 0
            && prev_rtx != rtx
            && inner
                .streams
                .get(&prev_rtx)
                .is_some_and(|s| s.id == stream.id)
        {
            inner.streams.remove(&prev_rtx);
        }
        let mut state = inner.rtx_sequences.get(&rtx).cloned();
        if state.is_none() && inner.rtx_sequences.len() >= MEDIA_RTX_SEQUENCE_STATES {
            let evict = inner
                .rtx_sequences
                .keys()
                .copied()
                .find(|k| !inner.streams.contains_key(k));
            if let Some(old) = evict {
                inner.rtx_sequences.remove(&old);
            }
        }
        if state.is_none() && inner.rtx_sequences.len() < MEDIA_RTX_SEQUENCE_STATES {
            let initial = inner.next_rtx_initial();
            let created = Arc::new(MediaRtxSequence::new(initial));
            inner.rtx_sequences.insert(rtx, Arc::clone(&created));
            state = Some(created);
        }
        {
            let mut binding = stream.rtx.lock().unwrap_or_else(|e| e.into_inner());
            binding.ssrc = rtx;
            binding.sequence = state;
        }
        inner.streams.insert(rtx, stream);
    }

    /// Unbinds a primary stream and its optional RTX SSRC, purging all queued
    /// packets belonging to that stream.
    pub fn remove_stream(&self, ssrc: u32, rtx: u32) {
        let mut inner = self.shared.inner.lock().unwrap_or_else(|e| e.into_inner());
        let Some(stream) = inner.streams.remove(&ssrc) else {
            return;
        };
        stream.active.store(false, Ordering::Relaxed);
        let bound_rtx = stream.rtx.lock().unwrap_or_else(|e| e.into_inner()).ssrc;
        for candidate in [rtx, bound_rtx] {
            if candidate != 0
                && inner
                    .streams
                    .get(&candidate)
                    .is_some_and(|s| s.id == stream.id)
            {
                inner.streams.remove(&candidate);
            }
        }
        let count = inner.video.count;
        for _ in 0..count {
            if let Some(pkt) = inner.pop_video()
                && pkt.stream.id != stream.id
            {
                inner.push_video(pkt);
            }
        }
        let audio_count = inner.audio.count;
        for _ in 0..audio_count {
            if let Some(pkt) = inner.audio.pop_front()
                && pkt.stream.id != stream.id
            {
                inner.audio.push_back(pkt);
            }
        }
    }

    /// Updates the congestion target bitrate, clamped to `[0, 1_000_000_000]` bps.
    pub fn set_target_bitrate(&self, rate: i64) {
        let mut inner = self.shared.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.bitrate = rate.clamp(0, 1_000_000_000);
    }

    /// Estimates nanoseconds required for the video lane to drain its current
    /// queue plus `extra` bytes at `MEDIA_PACING_GAIN * target_bitrate`.
    pub fn video_drain(&self, extra: usize) -> i64 {
        let inner = self.shared.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut bytes = extra;
        if !inner.closed && inner.video.count > 0 {
            bytes += inner.video.bytes;
        }
        if bytes == 0 {
            return 0;
        }
        let rate = inner.bitrate as f64 * MEDIA_PACING_GAIN / 8.0;
        if rate <= 0.0 {
            return i64::MAX;
        }
        (bytes as f64 / rate * SECOND as f64) as i64
    }

    /// Estimates nanoseconds required to drain already queued video packets.
    pub fn video_backlog(&self) -> i64 {
        self.video_drain(0)
    }

    /// Enqueues a packet at explicit time `now` (`media_pacer.go:Write`).
    pub fn write_at(
        &self,
        header: &RtpHeader,
        payload: &[u8],
        now: Time,
    ) -> Result<usize, PacerError> {
        let size = header.marshal_size() + payload.len() + usize::from(header.padding_size);
        let mut inner = self.shared.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.closed {
            return Err(PacerError::ClosedPipe);
        }
        let stream = inner.streams.get(&header.ssrc).cloned();
        let Some(stream) = stream.filter(|s| s.active.load(Ordering::Relaxed) && size <= 65535)
        else {
            if inner.streams.get(&header.ssrc).is_none_or(|s| !s.audio) {
                inner.diagnostics.dropped_retired += 1;
            }
            return Ok(size);
        };
        let (rtx_ssrc, rtx_seq_state) = {
            let binding = stream.rtx.lock().unwrap_or_else(|e| e.into_inner());
            (binding.ssrc, binding.sequence.clone())
        };
        let mut rtx_sequence = None;
        if rtx_ssrc != 0 && header.ssrc == rtx_ssrc {
            match rtx_seq_state {
                Some(seq) => rtx_sequence = Some(seq),
                None => {
                    if !stream.audio {
                        inner.diagnostics.dropped_retired += 1;
                    }
                    return Err(PacerError::RtxSequenceLimit);
                }
            }
        }
        let repair = queued_repair_key(stream.id, stream.audio, rtx_ssrc, header, payload);
        if repair.is_active() && inner.queued_repairs.contains(&repair) {
            inner.diagnostics.coalesced_repairs += 1;
            return Ok(size);
        }
        if stream.audio {
            if inner.audio.count == MEDIA_AUDIO_PACKETS
                || inner.audio.bytes + size > MEDIA_AUDIO_BYTES
            {
                return Ok(size);
            }
        } else if inner.video.count == MEDIA_PACER_PACKETS
            || inner.video.bytes + size > MEDIA_PACER_BYTES
        {
            inner.diagnostics.dropped_queue_full += 1;
            return Ok(size);
        }
        let kind = if header.padding && payload.is_empty() {
            MediaPacketKind::Padding
        } else if rtx_ssrc != 0 && header.ssrc == rtx_ssrc {
            MediaPacketKind::Rtx
        } else {
            MediaPacketKind::Primary
        };
        let expires = if stream.audio {
            now.add(MEDIA_AUDIO_LIFETIME)
        } else {
            now.add(MEDIA_PACER_LIFETIME)
        };
        let is_audio = stream.audio;
        let packet = PacedPacket {
            header: header.clone(),
            payload: payload.to_vec(),
            stream,
            expires,
            size,
            repair,
            kind,
            rtx_sequence,
        };
        if is_audio {
            inner.audio.push_back(packet);
            self.shared.audio_wake.notify_one();
        } else {
            if kind == MediaPacketKind::Primary {
                inner.advance_input(now);
                let bin = inner.input_bin;
                inner.input_bins[bin] += size;
            }
            inner.push_video(packet);
        }
        Ok(size)
    }

    /// Enqueues a packet using wall-clock time.
    pub fn write(&self, header: &RtpHeader, payload: &[u8]) -> Result<usize, PacerError> {
        self.write_at(header, payload, now_time())
    }

    /// Advances the video pacing worker by one tick at fixed time `now`.
    pub fn tick_video(&self, now: Time) {
        self.shared.tick_video_with_requeue(&|| now);
    }

    /// Advances the video pacing worker by one tick using a dynamic clock
    /// source `now_fn` sampled before and after each transport write.
    pub fn tick_video_with_clock(&self, now_fn: &dyn Fn() -> Time) {
        self.shared.tick_video_with_requeue(now_fn);
    }

    /// Drains pending voice packets at fixed time `now`. Returns `true` if a
    /// contended scope gate requeued a voice packet.
    pub fn drain_audio(&self, now: Time) -> bool {
        self.shared.drain_audio_once(&|| now)
    }

    /// Drains pending voice packets using a dynamic clock source `now_fn`
    /// sampled before and after each transport write.
    pub fn drain_audio_with_clock(&self, now_fn: &dyn Fn() -> Time) -> bool {
        self.shared.drain_audio_once(now_fn)
    }

    /// Records an incoming TWCC feedback report timestamp (`recordVideoFeedback`).
    pub fn record_video_feedback(&self, now: Time) {
        let mut inner = self.shared.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.diagnostics.feedback_reports += 1;
        inner.diagnostics.last_feedback = now;
    }

    /// Reports whether video input is currently overloaded relative to the
    /// current target bitrate (`sourceOverloadedLocked`).
    pub fn source_overloaded(&self, now: Time) -> bool {
        let mut inner = self.shared.inner.lock().unwrap_or_else(|e| e.into_inner());
        let estimate = inner.bitrate as f64 / 8.0;
        inner.source_overloaded(now, estimate)
    }

    /// Reports whether `ssrc` could still start the one-shot video probe.
    pub fn video_probe_pending(&self, ssrc: u32) -> bool {
        !self.shared.video_started.load(Ordering::Relaxed)
            && self
                .shared
                .inner
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .video_probe_eligible(ssrc)
    }

    /// Triggers the one-shot cold-recipient video probe if eligible
    /// (`video_startup.go:startVideo`).
    pub fn start_video(&self, ssrc: u32, demand: i64) -> bool {
        let hook = {
            let inner = self.shared.inner.lock().unwrap_or_else(|e| e.into_inner());
            if !inner.video_probe_eligible(ssrc)
                || self
                    .shared
                    .video_started
                    .compare_exchange(false, true, Ordering::Relaxed, Ordering::Relaxed)
                    .is_err()
            {
                return false;
            }
            inner.start_video_probe.clone()
        };
        hook.is_some_and(|f| f(demand))
    }

    /// Reports whether `ssrc` is actively bound as a non-audio stream.
    pub fn video_stream_ready(&self, ssrc: u32) -> bool {
        let inner = self.shared.inner.lock().unwrap_or_else(|e| e.into_inner());
        !inner.closed
            && inner
                .streams
                .get(&ssrc)
                .is_some_and(|s| s.active.load(Ordering::Relaxed) && !s.audio)
    }

    /// Returns `(video_count, video_bytes, audio_count, audio_bytes)`.
    pub fn queue_stats(&self) -> (usize, usize, usize, usize) {
        let inner = self.shared.inner.lock().unwrap_or_else(|e| e.into_inner());
        (
            inner.video.count,
            inner.video.bytes,
            inner.audio.count,
            inner.audio.bytes,
        )
    }

    /// Returns the number of currently bound stream keys and retained RTX states.
    pub fn stream_counts(&self) -> (usize, usize) {
        let inner = self.shared.inner.lock().unwrap_or_else(|e| e.into_inner());
        (inner.streams.len(), inner.rtx_sequences.len())
    }

    /// Returns `(next_transport_sequence, sent_twcc_count)`.
    pub fn twcc_counters(&self) -> (u16, u64) {
        *self
            .shared
            .history_mu
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    /// Produces a [`VideoPacerDiagnostics`] snapshot at `now` (`media_pacer_diagnostics.go`).
    pub fn diagnostic_snapshot(&self, now: Time) -> VideoPacerDiagnostics {
        let inner = self.shared.inner.lock().unwrap_or_else(|e| e.into_inner());
        let d = &inner.diagnostics;
        let oldest_age_ms = if let Some(front) = inner.video.front() {
            let queued_at = front.expires.add(-MEDIA_PACER_LIFETIME);
            (now.sub(queued_at) / MILLISECOND).max(0)
        } else {
            0
        };
        let feedback_age_ms = if d.last_feedback.is_zero() {
            None
        } else {
            Some((now.sub(d.last_feedback) / MILLISECOND).max(0))
        };
        VideoPacerDiagnostics {
            target_bitrate_bps: inner.bitrate,
            queued_packets: inner.video.count,
            queued_bytes: inner.video.bytes,
            oldest_age_ms,
            dropped_queue_full: d.dropped_queue_full,
            dropped_expired: d.dropped_expired,
            dropped_retired: d.dropped_retired,
            dropped_scope: d.dropped_scope,
            terminal_drops: Some(d.terminal_drops.snapshot()),
            coalesced_repairs: d.coalesced_repairs,
            sent_packets: d.sent_packets,
            sent_bytes: d.sent_bytes,
            final_write_failures: d.final_write_failures,
            feedback_reports: d.feedback_reports,
            feedback_age_ms,
        }
    }

    /// Stops all workers, purges all queues, and joins background threads.
    pub fn close(&self) {
        let _close_guard = self.close_mu.lock().unwrap_or_else(|e| e.into_inner());
        {
            let mut inner = self.shared.inner.lock().unwrap_or_else(|e| e.into_inner());
            if !inner.closed {
                inner.closed = true;
                for stream in inner.streams.values() {
                    stream.active.store(false, Ordering::Relaxed);
                }
                inner.streams.clear();
                inner.video.clear();
                inner.queued_repairs.clear();
                inner.audio.clear();
                self.shared.audio_wake.notify_all();
                self.shared.stop_wake.notify_all();
            }
        }
        if let Some(handle) = self
            .video_worker
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            let _ = handle.join();
        }
        if let Some(handle) = self
            .audio_worker
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            let _ = handle.join();
        }
        let mut inner = self.shared.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.rtx_sequences.clear();
    }
}

impl Drop for MediaPacer {
    fn drop(&mut self) {
        self.close();
    }
}
