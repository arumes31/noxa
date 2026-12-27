//! Per-source video GOP cache, refill tracking, and backfill queueing
//! (`video_gop_cache.go`).

use std::collections::VecDeque;
use std::sync::Mutex;
use std::sync::atomic::{AtomicI64, Ordering};

use noxa_gocompat_time::Time;

use crate::codec::VideoContinuity;
use crate::media_timing::SourceTimingTable;
use crate::rtp::{
    KEYFRAME_REQUEST_WINDOW, MILLISECOND, MIME_TYPE_H264, MIME_TYPE_H265, RtpPacket, SECOND,
};

/// Maximum age of a cached keyframe (`video_gop_cache.go`).
pub const GOP_CACHE_MAX_AGE: i64 = 2 * SECOND;
/// Maximum total marshaled bytes stored in one source's GOP cache.
pub const GOP_CACHE_MAX_BYTES: usize = 8 << 20;
/// Maximum total RTP packets stored in one source's GOP cache.
pub const GOP_CACHE_MAX_PACKETS: usize = 8192;
/// Maximum idle gap since last unit before a source is considered paused.
pub const GOP_CACHE_LIVENESS: i64 = 250 * MILLISECOND;
/// Minimum interval between refills for one viewer.
pub const GOP_REFILL_INTERVAL: i64 = KEYFRAME_REQUEST_WINDOW;
/// Timeout before an unserved refill falls back to an upstream PLI.
pub const GOP_REFILL_TIMEOUT: i64 = 500 * MILLISECOND;
/// Maximum pacer drain time allowed for a GOP cache burst.
pub const GOP_CACHE_MAX_DRAIN: i64 = 1500 * MILLISECOND;
/// Maximum packets held in one recipient's backfill queue.
pub const GOP_BACKFILL_MAX: usize = 2 * GOP_CACHE_MAX_PACKETS;

/// Reports whether `mime` supports server-side GOP caching (`video_gop_cache.go`).
pub fn gop_cacheable(mime: &str) -> bool {
    mime.eq_ignore_ascii_case(MIME_TYPE_H264) || mime.eq_ignore_ascii_case(MIME_TYPE_H265)
}

/// One complete forwarded access unit stored in [`GopCache`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GopUnit {
    pub packets: Vec<RtpPacket>,
    pub bytes: usize,
    pub keyframe: bool,
}

#[derive(Debug, Default)]
struct GopCacheInner {
    mime: String,
    ssrc: u32,
    units: Vec<GopUnit>,
    packets: usize,
    bytes: usize,
    key_at: Time,
    last_at: Time,
    next_seq: u16,
}

impl GopCacheInner {
    fn reset(&mut self) {
        self.units.clear();
        if self.units.capacity() > 1024 {
            self.units = Vec::new();
        }
        self.packets = 0;
        self.bytes = 0;
        self.key_at = Time::default();
        self.last_at = Time::default();
        self.mime.clear();
        self.ssrc = 0;
    }

    fn servable(&self, now: Time, mime: &str) -> bool {
        !self.units.is_empty()
            && self.units[0].keyframe
            && self.mime.eq_ignore_ascii_case(mime)
            && now.sub(self.key_at) <= GOP_CACHE_MAX_AGE
            && now.sub(self.last_at) <= GOP_CACHE_LIVENESS
    }
}

/// Bounded per-source GOP cache holding the latest complete keyframe access
/// unit and all contiguous units since (`video_gop_cache.go`).
#[derive(Debug, Default)]
pub struct GopCache {
    inner: Mutex<GopCacheInner>,
}

impl GopCache {
    pub fn new() -> Self {
        Self::default()
    }

    /// Observes one forwarded unit on the source's dispatcher.
    pub fn observe(
        &self,
        mime: &str,
        packets: Vec<RtpPacket>,
        keyframe: bool,
        lost: bool,
        now: Time,
    ) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if packets.is_empty() {
            if lost {
                inner.reset();
            }
            return;
        }
        if !gop_cacheable(mime) {
            inner.reset();
            return;
        }
        let first_ssrc = packets[0].header.ssrc;
        let first_seq = packets[0].header.sequence_number;
        let last_seq = packets[packets.len() - 1].header.sequence_number;
        if keyframe {
            inner.reset();
            inner.mime = mime.to_owned();
            inner.ssrc = first_ssrc;
            inner.key_at = now;
        } else if inner.units.is_empty()
            || lost
            || !inner.mime.eq_ignore_ascii_case(mime)
            || inner.ssrc != first_ssrc
            || first_seq != inner.next_seq
        {
            inner.reset();
            return;
        }
        if now.sub(inner.key_at) > GOP_CACHE_MAX_AGE {
            inner.reset();
            return;
        }
        let size: usize = packets.iter().map(RtpPacket::marshal_size).sum();
        if inner.packets + packets.len() > GOP_CACHE_MAX_PACKETS
            || inner.bytes + size > GOP_CACHE_MAX_BYTES
        {
            inner.reset();
            return;
        }
        inner.packets += packets.len();
        inner.bytes += size;
        inner.last_at = now;
        inner.next_seq = last_seq.wrapping_add(1);
        inner.units.push(GopUnit {
            packets,
            bytes: size,
            keyframe,
        });
    }

    /// Invalidates all cached units.
    pub fn invalidate(&self) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.reset();
    }

    /// Reports whether the cache can start a viewer immediately for `mime`.
    pub fn servable(&self, now: Time, mime: &str) -> bool {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.servable(now, mime)
    }

    /// Returns a snapshot of cached units when `next` is the first packet of
    /// the following live unit so cached and live media join seamlessly.
    pub fn snapshot_before(&self, now: Time, next: &RtpPacket, mime: &str) -> Option<Vec<GopUnit>> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if !inner.servable(now, mime)
            || next.header.ssrc != inner.ssrc
            || next.header.sequence_number != inner.next_seq
        {
            return None;
        }
        Some(inner.units.clone())
    }

    /// Returns `(units, packets, bytes)` currently retained.
    pub fn size(&self) -> (usize, usize, usize) {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        (inner.units.len(), inner.packets, inner.bytes)
    }
}

/// Per-recipient GOP refill request state (`pubSlot.requestGOPRefill`).
#[derive(Debug, Default)]
pub struct GopRefillTracker {
    refill_at: AtomicI64,
    refilled_at: AtomicI64,
}

impl GopRefillTracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// Requests a refill on the next live unit. Returns `false` when an earlier
    /// refill timed out so the caller falls back upstream.
    pub fn request_refill(&self, now: Time) -> bool {
        let requested = self.refill_at.load(Ordering::Acquire);
        if requested != 0 {
            if now.sub(Time::from_unix(0, requested)) > GOP_REFILL_TIMEOUT {
                self.refill_at.store(0, Ordering::Release);
                return false;
            }
            return true;
        }
        let last = self.refilled_at.load(Ordering::Acquire);
        if last != 0 && now.sub(Time::from_unix(0, last)) < GOP_REFILL_INTERVAL {
            return true;
        }
        self.refill_at.store(now.unix_nano(), Ordering::Release);
        true
    }

    pub fn is_pending(&self) -> bool {
        self.refill_at.load(Ordering::Acquire) != 0
    }

    pub fn mark_refilled(&self, now: Time) {
        self.refill_at.store(0, Ordering::Release);
        self.refilled_at.store(now.unix_nano(), Ordering::Release);
    }

    pub fn clear_pending(&self) {
        self.refill_at.store(0, Ordering::Release);
    }
}

/// Packet queued for asynchronous backfill delivery behind a GOP keyframe start.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GopBackfillPacket<T> {
    pub packet: RtpPacket,
    pub meta: T,
}

/// Bounded FIFO backfill queue preserving packet order behind a GOP cache burst
/// (`video_gop_cache.go`).
#[derive(Debug)]
pub struct GopBackfillQueue<T> {
    queue: VecDeque<GopBackfillPacket<T>>,
}

impl<T> Default for GopBackfillQueue<T> {
    fn default() -> Self {
        Self {
            queue: VecDeque::new(),
        }
    }
}

impl<T> GopBackfillQueue<T> {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn len(&self) -> usize {
        self.queue.len()
    }

    pub fn is_empty(&self) -> bool {
        self.queue.is_empty()
    }

    /// Pushes a packet when below [`GOP_BACKFILL_MAX`].
    pub fn push(&mut self, packet: RtpPacket, meta: T) -> bool {
        if self.queue.len() >= GOP_BACKFILL_MAX {
            return false;
        }
        self.queue.push_back(GopBackfillPacket { packet, meta });
        true
    }

    pub fn pop(&mut self) -> Option<GopBackfillPacket<T>> {
        self.queue.pop_front()
    }
}

/// Result of [`inject_gop`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GopInjectOutcome {
    pub started: bool,
    pub advanced: bool,
}

/// Injects cached GOP units into a recipient's continuity translator,
/// synchronously admitting unit 0 (keyframe) via `admit_keyframe` and queueing
/// subsequent units via `enqueue_backfill` (`Router.injectGOP`).
///
/// `video_drain_ns` returns `Some(drain_ns)` for the recipient pacer's
/// estimated drain duration of `bytes`, or `None` if unbound.
#[allow(clippy::too_many_arguments)]
pub fn inject_gop<D, A, B>(
    continuity: &mut VideoContinuity,
    source_timing: Option<&SourceTimingTable>,
    publisher: &str,
    mime: &str,
    units: &[GopUnit],
    now: Time,
    video_drain_ns: D,
    mut admit_keyframe: A,
    mut enqueue_backfill: B,
) -> GopInjectOutcome
where
    D: FnOnce(usize) -> Option<i64>,
    A: FnMut(RtpPacket, u32, u32) -> bool,
    B: FnMut(RtpPacket, u32, u32),
{
    if units.is_empty() || units[0].packets.is_empty() {
        return GopInjectOutcome {
            started: false,
            advanced: false,
        };
    }
    let total_bytes: usize = units.iter().map(|u| u.bytes).sum();
    match video_drain_ns(total_bytes) {
        Some(drain) if drain <= GOP_CACHE_MAX_DRAIN => {}
        _ => {
            return GopInjectOutcome {
                started: false,
                advanced: false,
            };
        }
    }
    let saved = continuity.clone();
    if continuity.seen && !continuity.pending_epoch {
        continuity.begin_epoch();
    }
    continuity.preferred_offset_ok = false;
    if let Some(table) = source_timing {
        let first = &units[0].packets[0];
        if continuity.seen
            && (continuity.ssrc != first.header.ssrc || continuity.pending_epoch)
            && let Some(off) = table.preserving_offset(
                publisher,
                continuity.ssrc,
                continuity.timestamp_offset,
                first.header.ssrc,
                first.header.timestamp,
                now,
            )
        {
            continuity.preferred_offset = off;
            continuity.preferred_offset_ok = true;
        }
    }
    let hevc = mime.eq_ignore_ascii_case(MIME_TYPE_H265);
    for (u, unit) in units.iter().enumerate() {
        if hevc && !continuity.begin_h265_frame(&unit.packets, unit.keyframe) {
            if u == 0 {
                *continuity = saved;
                continuity.preferred_offset_ok = false;
                return GopInjectOutcome {
                    started: false,
                    advanced: false,
                };
            }
            continue;
        }
        for (i, packet) in unit.packets.iter().enumerate() {
            let frame_start = unit.keyframe && i == 0;
            let translated = if hevc {
                continuity.translate_h265(packet, now, frame_start)
            } else {
                continuity.translate_h264(packet, now, frame_start)
            };
            if u == 0 && i == 0 {
                continuity.preferred_offset_ok = false;
            }
            let Some(out) = translated else {
                if u == 0 && i == 0 {
                    *continuity = saved;
                    continuity.preferred_offset_ok = false;
                    return GopInjectOutcome {
                        started: false,
                        advanced: false,
                    };
                }
                continue;
            };
            if u > 0 {
                enqueue_backfill(out, packet.header.ssrc, packet.header.timestamp);
                continue;
            }
            if !admit_keyframe(out, packet.header.ssrc, packet.header.timestamp) {
                if i == 0 {
                    *continuity = saved;
                    continuity.preferred_offset_ok = false;
                    return GopInjectOutcome {
                        started: false,
                        advanced: false,
                    };
                }
                continuity.preferred_offset_ok = false;
                continuity.begin_epoch();
                return GopInjectOutcome {
                    started: false,
                    advanced: true,
                };
            }
        }
    }
    continuity.preferred_offset_ok = false;
    GopInjectOutcome {
        started: true,
        advanced: true,
    }
}
