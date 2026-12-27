//! Bounded post-reorder video ingress dispatch queue decoupling RTP receive /
//! TWCC reading from downstream fanout (`video_ingress_dispatch.go`).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle, ThreadId};
use std::time::Duration;

use noxa_gocompat_time::Time;
use serde::{Deserialize, Serialize};

use crate::rtp::{MILLISECOND, RtpCodecCapability, RtpPacket, SECOND, now_time};
use crate::video_reorder::{VIDEO_REORDER_BYTES, VIDEO_REORDER_PACKETS};

/// Maximum queued packets (`video_ingress_dispatch.go`).
pub const VIDEO_DISPATCH_PACKETS: usize = VIDEO_REORDER_PACKETS;
/// Maximum queued wire bytes (`video_ingress_dispatch.go`).
pub const VIDEO_DISPATCH_BYTES: usize = VIDEO_REORDER_BYTES;
/// Maximum residence lifetime before a queued packet expires (`250 ms`).
pub const VIDEO_DISPATCH_LIFETIME: i64 = 250 * MILLISECOND;
/// Initial dynamically grown ring capacity.
pub const VIDEO_DISPATCH_INITIAL_PACKETS: usize = 64;
/// Empty-queue idle duration after which ring storage is released (`2 s`).
pub const VIDEO_DISPATCH_IDLE_RELEASE: i64 = 2 * SECOND;

/// Limits for [`VideoIngressDispatch`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VideoDispatchLimits {
    pub packets: usize,
    pub bytes: usize,
    pub lifetime: i64,
}

impl Default for VideoDispatchLimits {
    fn default() -> Self {
        Self {
            packets: VIDEO_DISPATCH_PACKETS,
            bytes: VIDEO_DISPATCH_BYTES,
            lifetime: VIDEO_DISPATCH_LIFETIME,
        }
    }
}

/// Exported post-reorder dispatch diagnostics (`netproto.VideoDispatchDiagnostics`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VideoDispatchDiagnostics {
    pub queued_packets: usize,
    pub queued_bytes: usize,
    pub oldest_queued_ms: i64,
    pub max_wait_ms: i64,
    pub overflow_drops: u64,
    pub expiry_drops: u64,
    pub cancelled_packets: u64,
    pub recovery_drops: u64,
    pub discontinuities: u64,
    pub callback_active: bool,
    pub callback_age_ms: i64,
    pub max_callback_ms: i64,
}

struct DispatchPacket {
    packet: RtpPacket,
    codec: RtpCodecCapability,
    at: Time,
    size: usize,
    discontinuity: bool,
}

struct DispatchInner {
    overflow: u64,
    expired: u64,
    cancelled_packets: u64,
    recovery_drops: u64,
    discontinuities: u64,
    max_wait: i64,
    active_at: Time,
    max_callback: i64,
    queue: Vec<Option<DispatchPacket>>,
    head: usize,
    count: usize,
    bytes: usize,
    closed: bool,
    exited: bool,
    gap: bool,
    dropped: u64,
    pending_lost: bool,
}

impl DispatchInner {
    fn new(exited: bool) -> Self {
        Self {
            overflow: 0,
            expired: 0,
            cancelled_packets: 0,
            recovery_drops: 0,
            discontinuities: 0,
            max_wait: 0,
            active_at: Time::default(),
            max_callback: 0,
            queue: Vec::new(),
            head: 0,
            count: 0,
            bytes: 0,
            closed: false,
            exited,
            gap: false,
            dropped: 0,
            pending_lost: false,
        }
    }

    fn reserve(&mut self, max_packets: usize) {
        if self.count < self.queue.len() {
            return;
        }
        let target = max_packets.min((self.queue.len() * 2).max(VIDEO_DISPATCH_INITIAL_PACKETS));
        let mut grown: Vec<Option<DispatchPacket>> = (0..target).map(|_| None).collect();
        let old_len = self.queue.len();
        for (i, slot) in grown.iter_mut().enumerate().take(self.count) {
            let idx = (self.head + i) % old_len;
            *slot = self.queue[idx].take();
        }
        self.queue = grown;
        self.head = 0;
    }
}

/// Callback checking whether this source binding is still current.
pub type CurrentFn = Arc<dyn Fn() -> bool + Send + Sync>;
/// Callback consuming each admitted video packet `(packet, codec, queued_at, lost)`.
pub type EmitFn = Arc<dyn Fn(RtpPacket, RtpCodecCapability, Time, bool) + Send + Sync>;
/// Clock callback returning current [`Time`].
pub type ClockFn = Arc<dyn Fn() -> Time + Send + Sync>;

struct DispatchShared {
    inner: Mutex<DispatchInner>,
    wake: Condvar,
    done: Condvar,
    has_worker: bool,
    cancelled: AtomicBool,
    limits: VideoDispatchLimits,
    now: ClockFn,
    current: CurrentFn,
    emit: EmitFn,
}

struct WorkerExitGuard {
    shared: Arc<DispatchShared>,
}

impl Drop for WorkerExitGuard {
    fn drop(&mut self) {
        let mut inner = self.shared.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.active_at = Time::default();
        inner.exited = true;
        self.shared.done.notify_all();
    }
}

impl DispatchShared {
    fn cancel_inner(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.closed = true;
        inner.cancelled_packets += inner.count as u64;
        inner.queue = Vec::new();
        inner.head = 0;
        inner.count = 0;
        inner.bytes = 0;
        self.wake.notify_all();
    }

    /// Processes a single queued item synchronously. Returns `Some(true)` if an
    /// item was processed, `Some(false)` if the queue is empty, or `None` if
    /// cancelled/source replaced and the worker should terminate.
    fn step_one(&self) -> Option<bool> {
        let item = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if inner.count == 0 {
                return if inner.closed { None } else { Some(false) };
            }
            let head = inner.head;
            let item = inner.queue[head].take()?;
            let len = inner.queue.len();
            inner.head = (head + 1) % len;
            inner.count -= 1;
            inner.bytes -= item.size;
            inner.active_at = (self.now)();
            item
        };

        if self.cancelled.load(Ordering::SeqCst) || !(self.current)() {
            self.cancel_inner();
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.active_at = Time::default();
            return None;
        }

        let lost = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let lost = inner.pending_lost || item.discontinuity;
            let wait = (self.now)().sub(item.at).max(0);
            inner.max_wait = inner.max_wait.max(wait);
            if wait > self.limits.lifetime {
                inner.expired += 1;
                inner.dropped += 1;
                inner.active_at = Time::default();
                inner.pending_lost = true;
                return Some(true);
            }
            if lost {
                inner.discontinuities += 1;
            }
            inner.pending_lost = false;
            lost
        };

        (self.emit)(item.packet, item.codec, item.at, lost);

        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let cb_dur = (self.now)().sub(inner.active_at).max(0);
        inner.max_callback = inner.max_callback.max(cb_dur);
        inner.active_at = Time::default();
        Some(true)
    }
}

/// Bounded post-reorder video ingress dispatcher (`video_ingress_dispatch.go`).
pub struct VideoIngressDispatch {
    shared: Arc<DispatchShared>,
    worker: Mutex<Option<JoinHandle<()>>>,
    worker_id: Option<ThreadId>,
}

impl VideoIngressDispatch {
    /// Creates a live threaded dispatcher with default limits and wall clock.
    pub fn new(current: CurrentFn, emit: EmitFn) -> Self {
        Self::with_limits(
            current,
            emit,
            Arc::new(now_time),
            VideoDispatchLimits::default(),
        )
    }

    /// Creates a live threaded dispatcher with custom clock and limits.
    pub fn with_limits(
        current: CurrentFn,
        emit: EmitFn,
        now: ClockFn,
        limits: VideoDispatchLimits,
    ) -> Self {
        let shared = Arc::new(DispatchShared {
            inner: Mutex::new(DispatchInner::new(false)),
            wake: Condvar::new(),
            done: Condvar::new(),
            has_worker: true,
            cancelled: AtomicBool::new(false),
            limits,
            now,
            current,
            emit,
        });
        let worker_shared = Arc::clone(&shared);
        let handle = thread::spawn(move || {
            let _exit_guard = WorkerExitGuard {
                shared: Arc::clone(&worker_shared),
            };
            let idle_release = Duration::from_nanos(VIDEO_DISPATCH_IDLE_RELEASE as u64);
            loop {
                match worker_shared.step_one() {
                    Some(true) => continue,
                    None => break,
                    Some(false) => {}
                }
                let mut inner = worker_shared
                    .inner
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                if inner.count > 0 {
                    continue;
                }
                if inner.closed {
                    break;
                }
                if !inner.queue.is_empty() {
                    let (mut guard, res) = worker_shared
                        .wake
                        .wait_timeout(inner, idle_release)
                        .unwrap_or_else(|e| e.into_inner());
                    if res.timed_out() && guard.count == 0 {
                        guard.queue = Vec::new();
                        guard.head = 0;
                    }
                    continue;
                }
                inner = worker_shared
                    .wake
                    .wait(inner)
                    .unwrap_or_else(|e| e.into_inner());
                drop(inner);
            }
        });
        let worker_id = Some(handle.thread().id());
        Self {
            shared,
            worker: Mutex::new(Some(handle)),
            worker_id,
        }
    }

    /// Creates a manual-stepped dispatcher (no background thread) for
    /// deterministic unit and golden tests. Drive with [`Self::step_one`].
    pub fn new_manual(
        current: CurrentFn,
        emit: EmitFn,
        now: ClockFn,
        limits: VideoDispatchLimits,
    ) -> Self {
        Self {
            shared: Arc::new(DispatchShared {
                inner: Mutex::new(DispatchInner::new(true)),
                wake: Condvar::new(),
                done: Condvar::new(),
                has_worker: false,
                cancelled: AtomicBool::new(false),
                limits,
                now,
                current,
                emit,
            }),
            worker: Mutex::new(None),
            worker_id: None,
        }
    }

    /// Enqueues a cloned copy of `packet` and `codec` (`enqueue`).
    pub fn enqueue(&self, packet: &RtpPacket, codec: &RtpCodecCapability) -> bool {
        let size = packet.marshal_size();
        let mut inner = self.shared.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.closed || self.shared.cancelled.load(Ordering::SeqCst) {
            return false;
        }
        if size > 65535
            || inner.count >= self.shared.limits.packets
            || size > self.shared.limits.bytes.saturating_sub(inner.bytes)
        {
            inner.gap = true;
            inner.dropped += 1;
            inner.overflow += 1;
            return false;
        }
        inner.reserve(self.shared.limits.packets);
        let cap = inner.queue.len();
        let idx = (inner.head + inner.count) % cap;
        let discontinuity = inner.gap;
        inner.queue[idx] = Some(DispatchPacket {
            packet: packet.clone(),
            codec: codec.clone(),
            at: (self.shared.now)(),
            size,
            discontinuity,
        });
        inner.gap = false;
        inner.count += 1;
        inner.bytes += size;
        self.shared.wake.notify_one();
        true
    }

    /// Steps one item synchronously (for manual-mode tests).
    pub fn step_one(&self) -> Option<bool> {
        self.shared.step_one()
    }

    /// Invalidates queued work immediately (`cancel`).
    pub fn cancel(&self) {
        self.shared.cancel_inner();
    }

    /// Stops the dispatcher (draining queued items if `drain` is true) and
    /// blocks every caller until the worker thread has exited (`finish`).
    pub fn finish(&self, drain: bool) {
        if !drain {
            self.cancel();
        } else {
            let mut inner = self.shared.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.closed = true;
            self.shared.wake.notify_all();
        }
        if !self.shared.has_worker {
            if drain {
                while matches!(self.step_one(), Some(true)) {}
            }
            return;
        }
        if self.worker_id == Some(thread::current().id()) {
            return;
        }
        if let Some(handle) = self.worker.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = handle.join();
        }
        let mut inner = self.shared.inner.lock().unwrap_or_else(|e| e.into_inner());
        while !inner.exited {
            inner = self
                .shared
                .done
                .wait(inner)
                .unwrap_or_else(|e| e.into_inner());
        }
    }

    /// Records packets discarded during recovery (`discardRecovery`).
    pub fn discard_recovery(&self, n: usize) {
        let mut inner = self.shared.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.recovery_drops += n as u64;
    }

    /// Captures a point-in-time diagnostic snapshot (`snapshot`).
    pub fn snapshot(&self, now: Time) -> VideoDispatchDiagnostics {
        let inner = self.shared.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut out = VideoDispatchDiagnostics {
            queued_packets: inner.count,
            queued_bytes: inner.bytes,
            oldest_queued_ms: 0,
            max_wait_ms: inner.max_wait / MILLISECOND,
            overflow_drops: inner.overflow,
            expiry_drops: inner.expired,
            cancelled_packets: inner.cancelled_packets,
            recovery_drops: inner.recovery_drops,
            discontinuities: inner.discontinuities,
            callback_active: false,
            callback_age_ms: 0,
            max_callback_ms: inner.max_callback / MILLISECOND,
        };
        if inner.count > 0
            && let Some(front) = inner.queue[inner.head].as_ref()
        {
            out.oldest_queued_ms = (now.sub(front.at) / MILLISECOND).max(0);
        }
        if !inner.active_at.is_zero() {
            out.callback_active = true;
            out.callback_age_ms = (now.sub(inner.active_at) / MILLISECOND).max(0);
        }
        out
    }
}

impl Drop for VideoIngressDispatch {
    fn drop(&mut self) {
        self.finish(false);
    }
}
