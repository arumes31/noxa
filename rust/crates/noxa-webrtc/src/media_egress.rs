//! Media egress authorization tickets, terminal drop counters, exponential
//! write-failure backoff, video stage/RTX repair diagnostics, and egress
//! stream registry (`media_egress.go`, `media_egress_diagnostics.go`,
//! `media_delivery.go`, `video_diagnostics.go`, `video_repair_diagnostics.go`).

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use noxa_gocompat_time::Time;
use serde::{Deserialize, Serialize};

use crate::h264_forward::{H264DiscontinuityMask, H264RejectReason};
use crate::media_pacer::{MEDIA_AUDIO_PACKETS, MEDIA_PACER_LIFETIME, MEDIA_PACER_PACKETS};
use crate::media_timing::{EgressTiming, SourceTimingTable};
use crate::rtp::{
    MEDIA_SOCKET_WRITE_TIMEOUT, MICROSECOND, MILLISECOND, RtpHeader, RtpPacket, SECOND, SLOT_CAM,
    SLOT_MIC, SLOT_SCREEN, SLOT_SCREEN_AUDIO, SenderReport, is_video_padding,
};

/// Bounded ticket ring size for video tracks (`media_egress.go`).
pub const MEDIA_TICKET_COUNT: usize = MEDIA_PACER_PACKETS + 4096;
/// Bounded ticket ring size for audio tracks (`media_egress.go`).
pub const MEDIA_AUDIO_TICKET_COUNT: usize = MEDIA_AUDIO_PACKETS + 4096;
/// Audio ticket lifetime (`media_egress.go`).
pub const MEDIA_TICKET_LIFETIME: i64 = SECOND;
/// Video ticket lifetime (`media_egress.go`).
pub const MEDIA_VIDEO_TICKET_LIFETIME: i64 = MEDIA_PACER_LIFETIME + MEDIA_TICKET_LIFETIME;
/// Maximum exponential retry backoff after non-timeout write failures.
pub const MEDIA_EGRESS_RETRY_MAX: i64 = 2 * SECOND;

const VIDEO_DIAGNOSTIC_BUCKET_DURATION: i64 = 100 * MILLISECOND;
const VIDEO_DIAGNOSTIC_BUCKETS: usize = 20;

/// Routing decision captured at packet admission (`media_delivery.go`).
#[derive(Debug, Clone, Default)]
pub struct MediaDelivery {
    pub source_live: Option<Arc<AtomicBool>>,
    pub sender_id: String,
    pub recipient_id: String,
    pub channel_id: i64,
    pub recipient_channel_id: i64,
    pub slot: String,
    pub whisper: bool,
    pub tap: bool,
    pub source_epoch: u64,
    pub whisper_revision: u64,
    pub echo_epoch: u64,
    pub codec: String,
    pub publication: u64,
    pub watch_epoch: u64,
}

/// Terminal drop classification (`media_egress_diagnostics.go`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum MediaTerminalDropReason {
    Unclassified = 0,
    MissingBinding = 1,
    InvalidTicket = 2,
    MissingTicket = 3,
    InactiveStream = 4,
    ExpiredTicket = 5,
    PolicyBusy = 6,
    PolicyRevision = 7,
    ScopeDeclined = 8,
    GuardDeclined = 9,
    ScopeBusy = 10,
}

impl MediaTerminalDropReason {
    pub const COUNT: usize = 11;
}

/// RTP packet class captured at pacer admission (`media_egress_diagnostics.go`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum MediaPacketKind {
    Primary = 0,
    Rtx = 1,
    Padding = 2,
}

impl MediaPacketKind {
    pub const COUNT: usize = 3;
}

/// Exported per-packet-kind terminal drop reasons (`netproto.VideoTerminalDropReasons`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VideoTerminalDropReasons {
    pub unclassified: u64,
    pub missing_binding: u64,
    pub invalid_ticket: u64,
    pub missing_ticket: u64,
    pub inactive_stream: u64,
    pub expired_ticket: u64,
    pub policy_busy: u64,
    pub policy_revision: u64,
    pub scope_declined: u64,
    pub guard_declined: u64,
}

/// Exported terminal drop counters partitioned by packet kind.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VideoTerminalDropDiagnostics {
    pub primary: VideoTerminalDropReasons,
    pub rtx: VideoTerminalDropReasons,
    pub padding: VideoTerminalDropReasons,
}

/// Exported video pacer diagnostic snapshot (`netproto.VideoPacerDiagnostics`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VideoPacerDiagnostics {
    pub target_bitrate_bps: i64,
    pub queued_packets: usize,
    pub queued_bytes: usize,
    pub oldest_age_ms: i64,
    pub dropped_queue_full: u64,
    pub dropped_expired: u64,
    pub dropped_retired: u64,
    pub dropped_scope: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub terminal_drops: Option<VideoTerminalDropDiagnostics>,
    #[serde(skip_serializing_if = "is_zero_u64", default)]
    pub coalesced_repairs: u64,
    pub sent_packets: u64,
    pub sent_bytes: u64,
    pub final_write_failures: u64,
    pub feedback_reports: u64,
    pub feedback_age_ms: Option<i64>,
}

fn is_zero_u64(v: &u64) -> bool {
    *v == 0
}

/// Fixed-size terminal drop counter matrix (`media_egress_diagnostics.go`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MediaTerminalDropCounters {
    counts: [[u64; MediaTerminalDropReason::COUNT]; MediaPacketKind::COUNT],
}

impl MediaTerminalDropCounters {
    pub fn inc(&mut self, kind: MediaPacketKind, reason: MediaTerminalDropReason) {
        self.counts[kind as usize][reason as usize] += 1;
    }

    pub fn snapshot(&self) -> VideoTerminalDropDiagnostics {
        let convert = |kind: MediaPacketKind| {
            let c = self.counts[kind as usize];
            VideoTerminalDropReasons {
                unclassified: c[MediaTerminalDropReason::Unclassified as usize],
                missing_binding: c[MediaTerminalDropReason::MissingBinding as usize],
                invalid_ticket: c[MediaTerminalDropReason::InvalidTicket as usize],
                missing_ticket: c[MediaTerminalDropReason::MissingTicket as usize],
                inactive_stream: c[MediaTerminalDropReason::InactiveStream as usize],
                expired_ticket: c[MediaTerminalDropReason::ExpiredTicket as usize],
                policy_busy: c[MediaTerminalDropReason::PolicyBusy as usize],
                policy_revision: c[MediaTerminalDropReason::PolicyRevision as usize],
                scope_declined: c[MediaTerminalDropReason::ScopeDeclined as usize],
                guard_declined: c[MediaTerminalDropReason::GuardDeclined as usize],
            }
        };
        VideoTerminalDropDiagnostics {
            primary: convert(MediaPacketKind::Primary),
            rtx: convert(MediaPacketKind::Rtx),
            padding: convert(MediaPacketKind::Padding),
        }
    }
}

/// H.264 access-unit rejection diagnostics (`video_diagnostics.go`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VideoH264RejectDiagnostics {
    pub malformed: u64,
    pub capacity: u64,
    pub discontinuity: u64,
    pub idle: u64,
    pub age: u64,
    pub discontinuity_masks: [u64; 7],
}

impl VideoH264RejectDiagnostics {
    pub fn record(&mut self, reason: H264RejectReason, mask: H264DiscontinuityMask) {
        match reason {
            H264RejectReason::Malformed => self.malformed += 1,
            H264RejectReason::Capacity => self.capacity += 1,
            H264RejectReason::Discontinuity => {
                self.discontinuity += 1;
                if (1..=7).contains(&mask) {
                    self.discontinuity_masks[(mask - 1) as usize] += 1;
                }
            }
            H264RejectReason::Idle => self.idle += 1,
            H264RejectReason::Age => self.age += 1,
        }
    }
}

/// RTX repair observation counters (`video_repair_diagnostics.go`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VideoRtxRepairDiagnostics {
    pub first_repairs: u64,
    pub repeat_repairs: u64,
    pub max_repeat_gap_us: u64,
    pub repeat_gap_histogram: [u64; 7],
}

/// Per-ticket mutable repair diagnostic state (`video_repair_diagnostics.go`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct VideoRepairTicketDiagnostic {
    pub epoch: u64,
    pub seen: bool,
    pub last: Time,
}

#[derive(Debug, Clone, Copy, Default)]
struct VideoDiagnosticBucket {
    tick: i64,
    bytes: u64,
    frames: u64,
}

/// Two-second rolling video stage counter (`video_diagnostics.go:videoStageCounter`).
#[derive(Debug, Clone)]
pub struct VideoStageCounter {
    started: Time,
    last: Time,
    packets: u64,
    bytes: u64,
    frames: u64,
    markers: u64,
    timestamps: HashMap<u32, bool>,
    timestamp_order: [u32; 512],
    timestamp_count: usize,
    timestamp_next: usize,
    buckets: [VideoDiagnosticBucket; VIDEO_DIAGNOSTIC_BUCKETS],
}

impl Default for VideoStageCounter {
    fn default() -> Self {
        Self {
            started: Time::default(),
            last: Time::default(),
            packets: 0,
            bytes: 0,
            frames: 0,
            markers: 0,
            timestamps: HashMap::new(),
            timestamp_order: [0; 512],
            timestamp_count: 0,
            timestamp_next: 0,
            buckets: [VideoDiagnosticBucket::default(); VIDEO_DIAGNOSTIC_BUCKETS],
        }
    }
}

/// Snapshot produced by [`VideoStageCounter::snapshot`].
#[derive(Debug, Clone, Default, PartialEq)]
pub struct VideoStageSnapshot {
    pub packets: u64,
    pub bytes: u64,
    pub frames: u64,
    pub markers: u64,
    pub age_ms: i64,
    pub sample_ms: i64,
    pub stale: bool,
    pub fps: Option<f64>,
    pub bitrate_bps: Option<f64>,
}

impl VideoStageCounter {
    pub fn observe(&mut self, header: &RtpHeader, size: usize, media: bool, now: Time) {
        if self.started.is_zero() {
            self.started = now;
        }
        self.last = now;
        self.packets += 1;
        self.bytes += size as u64;
        let frame = media
            && !self
                .timestamps
                .get(&header.timestamp)
                .copied()
                .unwrap_or(false);
        if frame {
            if self.timestamp_count == self.timestamp_order.len() {
                let evicted = self.timestamp_order[self.timestamp_next];
                self.timestamps.remove(&evicted);
            } else {
                self.timestamp_count += 1;
            }
            self.timestamp_order[self.timestamp_next] = header.timestamp;
            self.timestamp_next = (self.timestamp_next + 1) % self.timestamp_order.len();
            self.timestamps.insert(header.timestamp, true);
            self.frames += 1;
        }
        if media && header.marker {
            self.markers += 1;
        }
        let tick = (now.sub(self.started) / VIDEO_DIAGNOSTIC_BUCKET_DURATION).max(0);
        let bucket = &mut self.buckets[(tick as usize) % VIDEO_DIAGNOSTIC_BUCKETS];
        if bucket.tick != tick {
            *bucket = VideoDiagnosticBucket {
                tick,
                bytes: 0,
                frames: 0,
            };
        }
        bucket.bytes += size as u64;
        if frame {
            bucket.frames += 1;
        }
    }

    pub fn snapshot(&self, now: Time) -> VideoStageSnapshot {
        let mut result = VideoStageSnapshot {
            packets: self.packets,
            bytes: self.bytes,
            frames: self.frames,
            markers: self.markers,
            stale: true,
            ..VideoStageSnapshot::default()
        };
        if self.last.is_zero() {
            return result;
        }
        result.age_ms = (now.sub(self.last) / MILLISECOND).max(0);
        result.stale = now.sub(self.last) >= 2 * SECOND;
        let tick = (now.sub(self.started) / VIDEO_DIAGNOSTIC_BUCKET_DURATION).max(0);
        let first_tick = (tick - VIDEO_DIAGNOSTIC_BUCKETS as i64 + 1).max(0);
        let span = now.sub(
            self.started
                .add(first_tick * VIDEO_DIAGNOSTIC_BUCKET_DURATION),
        );
        result.sample_ms = (span / MILLISECOND).max(0);
        if span < 250 * MILLISECOND {
            return result;
        }
        let mut bytes = 0u64;
        let mut frames = 0u64;
        for bucket in &self.buckets {
            if bucket.tick >= first_tick && bucket.tick <= tick {
                bytes += bucket.bytes;
                frames += bucket.frames;
            }
        }
        let secs = span as f64 / SECOND as f64;
        result.fps = Some(frames as f64 / secs);
        result.bitrate_bps = Some(bytes as f64 * 8.0 / secs);
        result
    }
}

#[derive(Debug, Default)]
struct VideoForwardDiagnostic {
    source_ssrc: u32,
    rid: String,
    publication: u64,
    watch_epoch: u64,
    latest_ticket: u64,
    repair_epoch: u64,
    repairs: VideoRtxRepairDiagnostics,
    stage: VideoStageCounter,
}

impl VideoForwardDiagnostic {
    fn observe_repair(&mut self, ticket: &mut VideoRepairTicketDiagnostic, now: Time) {
        if !ticket.seen || ticket.epoch != self.repair_epoch {
            ticket.epoch = self.repair_epoch;
            ticket.seen = true;
            ticket.last = now;
            self.repairs.first_repairs += 1;
            return;
        }
        let gap = (now.sub(ticket.last) / MICROSECOND).max(0) as u64;
        ticket.last = now;
        self.repairs.repeat_repairs += 1;
        self.repairs.max_repeat_gap_us = self.repairs.max_repeat_gap_us.max(gap);
        let bounds = [5_000u64, 20_000, 50_000, 100_000, 200_000, 1_000_000];
        let mut bucket = self.repairs.repeat_gap_histogram.len() - 1;
        for (i, &bound) in bounds.iter().enumerate() {
            if gap <= bound {
                bucket = i;
                break;
            }
        }
        self.repairs.repeat_gap_histogram[bucket] += 1;
    }
}

/// Scope check mode mirroring `mediaScopeTry` / `mediaScopeWait`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EgressScopeMode {
    Try,
    Wait,
}

/// Error kind returned by an underlying transport RTP writer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteErrorKind {
    Timeout,
    TransientBuffer,
    Other,
}

/// Final authorization guard callback (`MediaGuard`).
pub type MediaGuardFn = Arc<dyn Fn(&MediaDelivery, &mut dyn FnMut()) + Send + Sync>;

/// Scope gate callback: invokes `commit` if allowed, returns `true` when busy.
pub type ScopeCheckFn =
    Arc<dyn Fn(&MediaDelivery, EgressScopeMode, &mut dyn FnMut()) -> bool + Send + Sync>;

/// Result of a scoped video policy lease check (`media_egress.go`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PolicyCheckOutcome {
    Allowed,
    Busy,
    RevisionMismatch,
}

/// Scoped video policy lease callback: tries to acquire the video policy read
/// lock, verifies `video_revision`, and invokes `commit` while holding that
/// lock. Returns [`PolicyCheckOutcome::Allowed`] if `commit` was invoked,
/// [`PolicyCheckOutcome::Busy`] if the policy lock is contended, or
/// [`PolicyCheckOutcome::RevisionMismatch`] if the revision changed.
pub type PolicyCheckFn = Arc<dyn Fn(u64, &mut dyn FnMut()) -> PolicyCheckOutcome + Send + Sync>;

/// Per-packet authorization ticket (`media_egress.go:mediaTicket`).
#[derive(Clone, Default)]
pub struct MediaTicket {
    pub id: u64,
    pub expires: Time,
    pub delivery: MediaDelivery,
    pub guard: Option<MediaGuardFn>,
    pub scope_check: Option<ScopeCheckFn>,
    pub policy_check: Option<PolicyCheckFn>,
    pub source_timing: Option<Arc<SourceTimingTable>>,
    pub video_revision: u64,
    pub csrc: Vec<u32>,
    pub video_source: u32,
    pub video_rid: String,
    pub video_media: bool,
    pub timing_ssrc: u32,
    pub timing_timestamp: u32,
}

/// Result of [`MediaEgressStream::write_result_kind`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EgressWriteResult {
    pub bytes: usize,
    pub reason: MediaTerminalDropReason,
    pub error: Option<WriteErrorKind>,
}

/// Lookup result for a sender binding in [`MediaEgressRegistry`].
pub enum EgressLookup {
    /// Sender binding was never registered as a managed egress stream.
    Unmanaged,
    /// Sender binding is currently active and must pass ticket/scope checks.
    Active(Arc<MediaEgressStream>),
    /// Sender binding was retired while transport removal may still be pending;
    /// callers must fail closed and drop any packet/retransmission.
    Retired,
}

/// Process-local registry associating sender binding IDs with egress streams
/// and issuing monotonically increasing non-reused ticket IDs (`media_egress.go`).
#[derive(Default)]
pub struct MediaEgressRegistry {
    next: AtomicU64,
    streams: RwLock<HashMap<String, Option<Arc<MediaEgressStream>>>>,
}

impl MediaEgressRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Allocates a new monotonically increasing non-zero ticket ID, returning
    /// `0` if exhausted (`u64::MAX`).
    pub fn ticket_id(&self) -> u64 {
        loop {
            let cur = self.next.load(Ordering::Relaxed);
            if cur == u64::MAX {
                return 0;
            }
            if self
                .next
                .compare_exchange_weak(cur, cur + 1, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok()
            {
                return cur + 1;
            }
        }
    }

    /// Registers a stream under `binding_id`, rejecting duplicate active bindings.
    pub fn bind(
        &self,
        binding_id: &str,
        stream: Arc<MediaEgressStream>,
    ) -> Result<(), &'static str> {
        let mut streams = self.streams.write().unwrap_or_else(|e| e.into_inner());
        if let Some(Some(prev)) = streams.get(binding_id)
            && !Arc::ptr_eq(prev, &stream)
        {
            return Err("webrtc: media sender binding already in use");
        }
        streams.insert(binding_id.to_owned(), Some(stream));
        Ok(())
    }

    /// Unbinds `binding_id` if currently bound to `stream`, removing the entry.
    pub fn unbind(&self, binding_id: &str, stream: &Arc<MediaEgressStream>) {
        let mut streams = self.streams.write().unwrap_or_else(|e| e.into_inner());
        if streams
            .get(binding_id)
            .and_then(Option::as_ref)
            .is_some_and(|cur| Arc::ptr_eq(cur, stream))
        {
            streams.remove(binding_id);
        }
    }

    /// Retires `binding_id` if currently bound to `stream`, leaving a fail-closed
    /// tombstone so any deferred transport retransmissions are dropped until
    /// [`Self::release_retired`] runs on transport unbind.
    pub fn retire(&self, binding_id: &str, stream: &Arc<MediaEgressStream>) {
        let mut streams = self.streams.write().unwrap_or_else(|e| e.into_inner());
        if let Some(slot) = streams.get_mut(binding_id)
            && slot.as_ref().is_some_and(|cur| Arc::ptr_eq(cur, stream))
        {
            *slot = None;
        }
    }

    /// Removes a retired tombstone once the underlying transport sender has been
    /// unbound, leaving active bindings untouched.
    pub fn release_retired(&self, binding_id: &str) {
        let mut streams = self.streams.write().unwrap_or_else(|e| e.into_inner());
        if matches!(streams.get(binding_id), Some(None)) {
            streams.remove(binding_id);
        }
    }

    /// Removes all retired tombstones matching `prefix` (used on peer teardown).
    pub fn release_retired_prefix(&self, prefix: &str) {
        let mut streams = self.streams.write().unwrap_or_else(|e| e.into_inner());
        streams.retain(|k, v| !(v.is_none() && k.starts_with(prefix)));
    }

    pub fn lookup(&self, binding_id: &str) -> EgressLookup {
        match self
            .streams
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(binding_id)
        {
            None => EgressLookup::Unmanaged,
            Some(Some(stream)) => EgressLookup::Active(Arc::clone(stream)),
            Some(None) => EgressLookup::Retired,
        }
    }

    pub fn stream(&self, binding_id: &str) -> Option<Arc<MediaEgressStream>> {
        self.streams
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(binding_id)
            .and_then(|s| s.as_ref().map(Arc::clone))
    }

    /// Returns the RTT measured from SRs sent on `output_ssrc` if fresh.
    pub fn round_trip(&self, output_ssrc: u32, now: Time) -> Option<i64> {
        let streams: Vec<Arc<MediaEgressStream>> = self
            .streams
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .filter_map(|s| s.as_ref().map(Arc::clone))
            .collect();
        for s in streams {
            if s.output_ssrc() != output_ssrc {
                continue;
            }
            let (rtt, at) = s.timing().round_trip();
            if !at.is_zero() && now.sub(at) <= crate::media_timing::SOURCE_TIMING_MAX_AGE {
                return Some(rtt);
            }
        }
        None
    }
}

struct EgressLifecycle {
    active: bool,
    retry_after: Time,
}

struct TicketEntry {
    ticket: MediaTicket,
    repair_diagnostic: Mutex<VideoRepairTicketDiagnostic>,
}

#[derive(Default)]
struct TicketRing {
    tickets: HashMap<u64, Arc<TicketEntry>>,
    order: Vec<u64>,
    next_ticket: usize,
}

/// Per-track egress authorization boundary, ticket ring, backoff controller,
/// and timing/diagnostic recorder (`media_egress.go:mediaEgressStream`).
pub struct MediaEgressStream {
    lifecycle: RwLock<EgressLifecycle>,
    failures: AtomicU32,
    admitted: AtomicU64,
    written: AtomicU64,
    output_ssrc: AtomicU32,
    registry: Arc<MediaEgressRegistry>,
    tickets: Mutex<TicketRing>,
    video_diagnostic: Mutex<VideoForwardDiagnostic>,
    timing: EgressTiming,
    /// The last packet that left: who is heard here, and who may allow it.
    last_sent: Mutex<Option<Arc<TicketEntry>>>,
}

impl MediaEgressStream {
    pub fn new(registry: Arc<MediaEgressRegistry>) -> Self {
        Self {
            lifecycle: RwLock::new(EgressLifecycle {
                active: true,
                retry_after: Time::default(),
            }),
            failures: AtomicU32::new(0),
            admitted: AtomicU64::new(0),
            written: AtomicU64::new(0),
            output_ssrc: AtomicU32::new(0),
            registry,
            tickets: Mutex::new(TicketRing::default()),
            video_diagnostic: Mutex::new(VideoForwardDiagnostic::default()),
            timing: EgressTiming::new(),
            last_sent: Mutex::new(None),
        }
    }

    pub fn set_output_ssrc(&self, ssrc: u32) {
        self.output_ssrc.store(ssrc, Ordering::Relaxed);
    }

    pub fn output_ssrc(&self) -> u32 {
        self.output_ssrc.load(Ordering::Relaxed)
    }

    pub fn admitted(&self) -> u64 {
        self.admitted.load(Ordering::Relaxed)
    }

    pub fn written(&self) -> u64 {
        self.written.load(Ordering::Relaxed)
    }

    pub fn active(&self) -> bool {
        self.lifecycle
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .active
    }

    pub fn timing(&self) -> &EgressTiming {
        &self.timing
    }

    /// The report for this stream on the capture clock of its source, so that
    /// a receiver can play sound and picture of one person together
    /// (`media_timing.go:mediaEgressStream.senderReport`). `None` while the
    /// stream is idle, has just changed its source or may no longer be heard.
    pub fn sender_report(&self, clock_rate: u32, now: Time) -> Option<SenderReport> {
        if !self.active() {
            return None;
        }
        let entry = self
            .last_sent
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()?;
        let ticket = &entry.ticket;
        if let Some(ref live) = ticket.delivery.source_live
            && !live.load(Ordering::Relaxed)
        {
            return None;
        }
        let mut allowed = false;
        let mut scoped = || match ticket.scope_check {
            Some(ref check) => {
                check(&ticket.delivery, EgressScopeMode::Try, &mut || {
                    allowed = true
                });
            }
            None => allowed = true,
        };
        match ticket.guard {
            Some(ref guard) => guard(&ticket.delivery, &mut scoped),
            None => scoped(),
        }
        if !allowed {
            return None;
        }
        let (report, generation) =
            self.timing
                .build_sender_report(ticket.source_timing.as_deref()?, clock_rate, now)?;
        self.timing
            .commit_report(&report, generation, now)
            .then_some(report)
    }

    pub fn video_stage_snapshot(&self, now: Time) -> VideoStageSnapshot {
        self.video_diagnostic
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .stage
            .snapshot(now)
    }

    /// What viewers of `publication` were sent since `watch_epoch` began;
    /// `None` until something was (`video_diagnostics.go:StreamDiagnostics`).
    pub(crate) fn forward_snapshot(
        &self,
        publication: u64,
        watch_epoch: u64,
        now: Time,
    ) -> Option<(
        noxa_netproto::VideoStreamForwardDiagnostics,
        noxa_netproto::VideoRtxRepairDiagnostics,
    )> {
        let d = self
            .video_diagnostic
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if d.publication != publication || d.watch_epoch != watch_epoch || d.stage.last.is_zero() {
            return None;
        }
        Some((
            noxa_netproto::VideoStreamForwardDiagnostics {
                source_ssrc: d.source_ssrc,
                rid: d.rid.clone(),
                output_ssrc: self.output_ssrc(),
                stage: d.stage.snapshot(now).into(),
            },
            noxa_netproto::VideoRtxRepairDiagnostics {
                first_repairs: d.repairs.first_repairs,
                repeat_repairs: d.repairs.repeat_repairs,
                repeat_gap_histogram: d.repairs.repeat_gap_histogram,
                max_repeat_gap_us: d.repairs.max_repeat_gap_us,
            },
        ))
    }

    pub fn rtx_repair_snapshot(&self) -> VideoRtxRepairDiagnostics {
        self.video_diagnostic
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .repairs
    }

    /// Issues an authorization ticket for `pkt`, stamping the 64-bit ticket ID
    /// into the two CSRC words (`media_egress.go:prepare`).
    pub fn prepare(
        &self,
        pkt: &RtpPacket,
        mut ticket: MediaTicket,
        now: Time,
    ) -> Option<RtpPacket> {
        let id = self.registry.ticket_id();
        if id == 0 {
            return None;
        }
        let is_video = ticket.delivery.slot == SLOT_CAM || ticket.delivery.slot == SLOT_SCREEN;
        let lifetime = if is_video {
            MEDIA_VIDEO_TICKET_LIFETIME
        } else {
            MEDIA_TICKET_LIFETIME
        };
        ticket.id = id;
        ticket.expires = now.add(lifetime);
        ticket.csrc = pkt.header.csrc.clone();
        ticket.video_media = !is_video_padding(pkt) && !pkt.payload.is_empty();

        let life = self.lifecycle.read().unwrap_or_else(|e| e.into_inner());
        if !life.active || now < life.retry_after {
            return None;
        }
        let mut ring = self.tickets.lock().unwrap_or_else(|e| e.into_inner());
        if ring.order.is_empty() {
            let size = if is_video {
                MEDIA_TICKET_COUNT
            } else {
                MEDIA_AUDIO_TICKET_COUNT
            };
            ring.order = vec![0u64; size];
        }
        let slot = ring.next_ticket;
        let evicted = ring.order[slot];
        if evicted != 0 {
            ring.tickets.remove(&evicted);
        }
        ring.order[slot] = id;
        ring.next_ticket = (slot + 1) % ring.order.len();
        ring.tickets.insert(
            id,
            Arc::new(TicketEntry {
                ticket,
                repair_diagnostic: Mutex::new(VideoRepairTicketDiagnostic::default()),
            }),
        );
        self.admitted.fetch_add(1, Ordering::Relaxed);

        let mut out = pkt.clone();
        out.header.csrc = vec![(id >> 32) as u32, (id & 0xffff_ffff) as u32];
        Some(out)
    }

    /// Deactivates the stream and clears all retained tickets.
    pub fn stop(&self) -> bool {
        let mut life = self.lifecycle.write().unwrap_or_else(|e| e.into_inner());
        let was_active = life.active;
        life.active = false;
        let mut ring = self.tickets.lock().unwrap_or_else(|e| e.into_inner());
        ring.tickets.clear();
        ring.order.fill(0);
        was_active
    }

    /// Clears queued tickets and sets an exponential (or fixed timeout) retry
    /// cooldown (`media_egress.go:backOff`).
    pub fn back_off(&self, is_timeout: bool, now: Time) -> (u32, bool) {
        let mut life = self.lifecycle.write().unwrap_or_else(|e| e.into_inner());
        if !life.active {
            return (0, false);
        }
        {
            let mut ring = self.tickets.lock().unwrap_or_else(|e| e.into_inner());
            ring.tickets.clear();
            ring.order.fill(0);
        }
        let mut delay = MEDIA_SOCKET_WRITE_TIMEOUT;
        let mut failures = 0u32;
        if !is_timeout {
            let prev = self
                .failures
                .try_update(Ordering::Relaxed, Ordering::Relaxed, |cur| {
                    Some(cur.saturating_add(1))
                })
                .unwrap_or(u32::MAX);
            failures = prev.saturating_add(1);
            for _ in 1..failures {
                if delay >= MEDIA_EGRESS_RETRY_MAX {
                    break;
                }
                delay = (delay * 2).min(MEDIA_EGRESS_RETRY_MAX);
            }
        }
        life.retry_after = now.add(delay);
        (failures, true)
    }

    /// Transport write failures in a row.
    pub fn failures(&self) -> u32 {
        self.failures.load(Ordering::Relaxed)
    }

    /// Applies the backoff for a packet that passed the checks but was refused
    /// by the socket; `earlier` is [`Self::failures`] from before the write.
    /// Reports whether this is the first failure in a row, for one log line.
    pub fn transport_failed(
        &self,
        earlier: u32,
        kind: WriteErrorKind,
        voice: bool,
        now: Time,
    ) -> bool {
        self.failures.store(earlier, Ordering::Relaxed);
        let is_timeout =
            kind == WriteErrorKind::Timeout || (voice && kind == WriteErrorKind::TransientBuffer);
        if is_timeout && voice {
            return false;
        }
        let (failures, active) = self.back_off(is_timeout, now);
        active && !is_timeout && failures == 1
    }

    /// Performs terminal ticket/policy/scope/expiry recheck, restores original
    /// CSRCs, invokes `writer`, records diagnostics/timing, and applies backoff
    /// on write errors using a fixed timestamp `now` (`media_egress.go:writeResultKind`).
    pub fn write_result_kind<W>(
        &self,
        header: &RtpHeader,
        payload: &[u8],
        kind: MediaPacketKind,
        now: Time,
        writer: W,
    ) -> EgressWriteResult
    where
        W: FnMut(&RtpHeader, &[u8]) -> Result<usize, WriteErrorKind>,
    {
        self.write_result_kind_with_clock(header, payload, kind, &|| now, writer)
    }

    /// Like [`Self::write_result_kind`], sampling `now_fn` before and after
    /// `writer` so blocking transport writes measure expiry, diagnostics, and
    /// backoff cooldowns against fresh post-write time.
    pub fn write_result_kind_with_clock<W>(
        &self,
        header: &RtpHeader,
        payload: &[u8],
        kind: MediaPacketKind,
        now_fn: &dyn Fn() -> Time,
        mut writer: W,
    ) -> EgressWriteResult
    where
        W: FnMut(&RtpHeader, &[u8]) -> Result<usize, WriteErrorKind>,
    {
        if header.csrc.len() != 2 {
            return EgressWriteResult {
                bytes: 0,
                reason: MediaTerminalDropReason::InvalidTicket,
                error: None,
            };
        }
        let id = (u64::from(header.csrc[0]) << 32) | u64::from(header.csrc[1]);
        if id == 0 {
            return EgressWriteResult {
                bytes: 0,
                reason: MediaTerminalDropReason::InvalidTicket,
                error: None,
            };
        }
        let (active, entry) = {
            let life = self.lifecycle.read().unwrap_or_else(|e| e.into_inner());
            let ring = self.tickets.lock().unwrap_or_else(|e| e.into_inner());
            (life.active, ring.tickets.get(&id).cloned())
        };
        if !active {
            return EgressWriteResult {
                bytes: 0,
                reason: MediaTerminalDropReason::InactiveStream,
                error: None,
            };
        }
        let Some(entry) = entry.filter(|t| t.ticket.id == id) else {
            return EgressWriteResult {
                bytes: 0,
                reason: MediaTerminalDropReason::MissingTicket,
                error: None,
            };
        };
        let ticket = &entry.ticket;

        let mut written_bytes = 0usize;
        let mut output_error: Option<WriteErrorKind> = None;
        let mut reason = MediaTerminalDropReason::GuardDeclined;

        let mut run_write = || {
            reason = MediaTerminalDropReason::ScopeDeclined;
            let mut run_scoped = || {
                let mut commit = || {
                    let life = self.lifecycle.read().unwrap_or_else(|e| e.into_inner());
                    if !life.active {
                        reason = MediaTerminalDropReason::InactiveStream;
                        return;
                    }
                    let current = {
                        let ring = self.tickets.lock().unwrap_or_else(|e| e.into_inner());
                        ring.tickets
                            .get(&id)
                            .is_some_and(|cur| Arc::ptr_eq(cur, &entry))
                    };
                    if !current {
                        reason = MediaTerminalDropReason::MissingTicket;
                        return;
                    }
                    if now_fn() >= ticket.expires {
                        reason = MediaTerminalDropReason::ExpiredTicket;
                        return;
                    }
                    reason = MediaTerminalDropReason::Unclassified;
                    if let Some(ref live) = ticket.delivery.source_live
                        && !live.load(Ordering::Relaxed)
                    {
                        reason = MediaTerminalDropReason::ScopeDeclined;
                        return;
                    }
                    let mut out = header.clone();
                    out.csrc = ticket.csrc.clone();
                    match writer(&out, payload) {
                        Ok(n) => {
                            written_bytes = n;
                            if n > 0 {
                                self.written.fetch_add(1, Ordering::Relaxed);
                                let post_now = now_fn();
                                let total_size = out.marshal_size()
                                    + payload.len()
                                    + usize::from(out.padding_size);
                                self.observe_video_kind(&out, total_size, &entry, post_now, kind);
                                if kind == MediaPacketKind::Primary
                                    && out.ssrc == self.output_ssrc()
                                {
                                    *self.last_sent.lock().unwrap_or_else(|e| e.into_inner()) =
                                        Some(Arc::clone(&entry));
                                    self.timing.observe_sent(
                                        &out,
                                        payload.len(),
                                        &ticket.delivery.sender_id,
                                        ticket.timing_ssrc,
                                        ticket.timing_timestamp,
                                        ticket.video_revision,
                                        ticket.source_timing.as_deref(),
                                        post_now,
                                    );
                                }
                            }
                        }
                        Err(err) => {
                            output_error = Some(err);
                        }
                    }
                };

                if let Some(ref scope_check) = ticket.scope_check {
                    let busy = scope_check(&ticket.delivery, EgressScopeMode::Try, &mut commit);
                    if busy {
                        reason = MediaTerminalDropReason::ScopeBusy;
                    }
                } else {
                    commit();
                }
            };

            if (ticket.delivery.slot == SLOT_CAM || ticket.delivery.slot == SLOT_SCREEN)
                && let Some(ref policy_check) = ticket.policy_check
            {
                match policy_check(ticket.video_revision, &mut run_scoped) {
                    PolicyCheckOutcome::Busy => {
                        reason = MediaTerminalDropReason::PolicyBusy;
                    }
                    PolicyCheckOutcome::RevisionMismatch => {
                        reason = MediaTerminalDropReason::PolicyRevision;
                    }
                    PolicyCheckOutcome::Allowed => {}
                }
            } else {
                run_scoped();
            }
        };

        if let Some(ref guard) = ticket.guard {
            guard(&ticket.delivery, &mut run_write);
        } else {
            run_write();
        }

        if let Some(err) = output_error {
            let voice =
                ticket.delivery.slot == SLOT_MIC || ticket.delivery.slot == SLOT_SCREEN_AUDIO;
            let is_timeout =
                err == WriteErrorKind::Timeout || (voice && err == WriteErrorKind::TransientBuffer);
            if !is_timeout || !voice {
                let _ = self.back_off(is_timeout, now_fn());
            }
        } else if written_bytes > 0 {
            self.failures.store(0, Ordering::Relaxed);
        }

        EgressWriteResult {
            bytes: written_bytes,
            reason,
            error: output_error,
        }
    }

    fn observe_video_kind(
        &self,
        header: &RtpHeader,
        size: usize,
        entry: &TicketEntry,
        now: Time,
        kind: MediaPacketKind,
    ) {
        let ticket = &entry.ticket;
        if ticket.video_source == 0
            || (ticket.delivery.slot != SLOT_CAM && ticket.delivery.slot != SLOT_SCREEN)
        {
            return;
        }
        let mut d = self
            .video_diagnostic
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if d.source_ssrc != ticket.video_source
            || d.publication != ticket.delivery.publication
            || d.watch_epoch != ticket.delivery.watch_epoch
        {
            if header.ssrc != self.output_ssrc() || ticket.id < d.latest_ticket {
                return;
            }
            d.source_ssrc = ticket.video_source;
            d.rid = ticket.video_rid.clone();
            d.publication = ticket.delivery.publication;
            d.watch_epoch = ticket.delivery.watch_epoch;
            d.stage = VideoStageCounter::default();
            d.repair_epoch += 1;
            d.repairs = VideoRtxRepairDiagnostics::default();
        }
        d.latest_ticket = d.latest_ticket.max(ticket.id);
        d.stage.observe(header, size, ticket.video_media, now);
        if kind == MediaPacketKind::Rtx && ticket.video_media {
            let mut repair_state = entry
                .repair_diagnostic
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            d.observe_repair(&mut repair_state, now);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refused_datagrams_pause_the_output_and_are_reported_once() {
        let now = Time::from_unix(1_000, 0);
        let stream = MediaEgressStream::new(Arc::new(MediaEgressRegistry::new()));
        let retry_after = || stream.lifecycle.read().unwrap().retry_after;
        // A full socket buffer only skips a voice packet.
        assert!(!stream.transport_failed(0, WriteErrorKind::TransientBuffer, true, now));
        assert!(retry_after().is_zero());

        assert!(stream.transport_failed(0, WriteErrorKind::Other, true, now));
        let first = retry_after();
        assert!(first > now);
        // The guard counted the next packet as sent; the outage still goes on.
        let earlier = stream.failures();
        stream.failures.store(0, Ordering::Relaxed);
        assert!(!stream.transport_failed(earlier, WriteErrorKind::Other, true, now));
        assert!(retry_after() > first);
    }

    #[test]
    fn back_off_saturates_at_u32_max_without_wrapping() {
        let base = Time::from_unix(1_000, 0);
        let reg = Arc::new(MediaEgressRegistry::new());
        let stream = MediaEgressStream::new(reg);
        stream.failures.store(u32::MAX, Ordering::Relaxed);
        let (failures, active) = stream.back_off(false, base);
        assert!(active);
        assert_eq!(failures, u32::MAX);
        assert_eq!(stream.failures.load(Ordering::Relaxed), u32::MAX);
        let life = stream.lifecycle.read().unwrap();
        assert_eq!(life.retry_after, base.add(MEDIA_EGRESS_RETRY_MAX));
    }
}
