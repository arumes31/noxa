//! On-demand ICE candidate-pair RTT lookup for adaptive video repair windows
//! (`peer_video_repair_rtt.go`).

use std::sync::{Arc, Condvar, Mutex};

use noxa_gocompat_time::Time;

use crate::rtp::{MILLISECOND, SECOND};
use crate::video_reorder::{
    VIDEO_REORDER_WAIT, VIDEO_REPAIR_RTT_FRESHNESS, VIDEO_REPAIR_RTT_QUERY_INTERVAL,
};

/// Snapshot of an ICE candidate pair used to validate an RTT measurement
/// (`peer_video_repair_rtt.go:videoRepairRTTFromStats`).
#[derive(Debug, Clone, PartialEq)]
pub struct IceCandidatePairSample {
    pub local_candidate_id: String,
    pub remote_candidate_id: String,
    pub succeeded: bool,
    pub responses_received: u64,
    pub current_rtt_seconds: f64,
    pub last_response_ms: f64,
}

/// Result of an asynchronous/on-demand ICE RTT lookup (`videoRepairRTTResult`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct VideoRepairRttMeasurement {
    /// Measured RTT in nanoseconds (`0` when no trustworthy measurement exists).
    pub rtt_ns: i64,
    pub measured_at: Time,
    pub requested_at: Time,
}

/// Validates and extracts a bounded RTT measurement from candidate-pair stats
/// (`peer_video_repair_rtt.go:videoRepairRTTFromStats`).
pub fn video_repair_rtt_from_stats(
    before: &IceCandidatePairSample,
    after: &IceCandidatePairSample,
    report: &[IceCandidatePairSample],
    now: Time,
) -> (i64, Time) {
    if before.local_candidate_id.is_empty()
        || before.remote_candidate_id.is_empty()
        || before.local_candidate_id != after.local_candidate_id
        || before.remote_candidate_id != after.remote_candidate_id
        || !before.succeeded
        || !after.succeeded
    {
        return (0, Time::default());
    }
    let mut matched: Option<&IceCandidatePairSample> = None;
    for stat in report {
        if stat.local_candidate_id != before.local_candidate_id
            || stat.remote_candidate_id != before.remote_candidate_id
        {
            continue;
        }
        if matched.is_some() {
            return (0, Time::default());
        }
        matched = Some(stat);
    }
    let Some(m) = matched else {
        return (0, Time::default());
    };
    if !m.succeeded || m.responses_received == 0 {
        return (0, Time::default());
    }
    let rtt = m.current_rtt_seconds;
    let response_ms = m.last_response_ms;
    let now_ms = (now.unix_nano() as f64) / (MILLISECOND as f64);
    let freshness_ms = (VIDEO_REPAIR_RTT_FRESHNESS / MILLISECOND) as f64;
    if !rtt.is_finite()
        || rtt <= 0.0
        || !response_ms.is_finite()
        || response_ms <= 0.0
        || response_ms > now_ms
        || (now_ms - response_ms) > freshness_ms
    {
        return (0, Time::default());
    }
    let max_secs = (VIDEO_REORDER_WAIT as f64) / (SECOND as f64);
    let clamped = rtt.min(max_secs);
    let rtt_ns = ((clamped * (SECOND as f64)) as i64).max(1);
    let measured_ns = (response_ms * (MILLISECOND as f64)) as i64;
    let measured_at = Time::from_unix(
        measured_ns.div_euclid(SECOND),
        measured_ns.rem_euclid(SECOND),
    );
    (rtt_ns, measured_at)
}

/// Handle returned by [`VideoRepairRttTracker::request`].
#[derive(Clone)]
pub struct VideoRepairRttHandle {
    inner: Arc<(Mutex<Option<VideoRepairRttMeasurement>>, Condvar)>,
}

impl VideoRepairRttHandle {
    pub fn try_get(&self) -> Option<VideoRepairRttMeasurement> {
        *self.inner.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn wait(&self) -> VideoRepairRttMeasurement {
        let mut g = self.inner.0.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(m) = *g {
                return m;
            }
            g = self.inner.1.wait(g).unwrap_or_else(|e| e.into_inner());
        }
    }
}

#[derive(Default)]
struct TrackerState {
    closed: bool,
    in_flight: Option<VideoRepairRttHandle>,
    completed_at: Time,
}

/// Per-peer single-flight RTT query gate with 1-second cooldown
/// (`peer_video_repair_rtt.go:requestVideoRepairRTT`).
#[derive(Default)]
pub struct VideoRepairRttTracker {
    state: Arc<Mutex<TrackerState>>,
}

impl VideoRepairRttTracker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn close(&self) {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).closed = true;
    }

    /// Starts or joins an on-demand RTT query, rate-limited to at most once
    /// per [`VIDEO_REPAIR_RTT_QUERY_INTERVAL`].
    pub fn request<N, Q>(&self, now: N, query: Q) -> Option<VideoRepairRttHandle>
    where
        N: Fn() -> Time + Send + 'static,
        Q: FnOnce() -> (i64, Time) + Send + 'static,
    {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.closed {
            return None;
        }
        if let Some(ref handle) = st.in_flight {
            return Some(handle.clone());
        }
        let requested_at = now();
        if !st.completed_at.is_zero()
            && requested_at.sub(st.completed_at) < VIDEO_REPAIR_RTT_QUERY_INTERVAL
        {
            return None;
        }
        let handle = VideoRepairRttHandle {
            inner: Arc::new((Mutex::new(None), Condvar::new())),
        };
        st.in_flight = Some(handle.clone());
        drop(st);

        let state = Arc::clone(&self.state);
        let worker_handle = handle.clone();
        std::thread::spawn(move || {
            let is_closed = state.lock().unwrap_or_else(|e| e.into_inner()).closed;
            let (rtt_ns, measured_at) = if is_closed {
                (0, Time::default())
            } else {
                query()
            };
            let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
            let result = if st.closed {
                VideoRepairRttMeasurement {
                    rtt_ns: 0,
                    measured_at: Time::default(),
                    requested_at,
                }
            } else {
                VideoRepairRttMeasurement {
                    rtt_ns,
                    measured_at,
                    requested_at,
                }
            };
            st.completed_at = now();
            st.in_flight = None;
            drop(st);
            let mut g = worker_handle
                .inner
                .0
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            *g = Some(result);
            worker_handle.inner.1.notify_all();
        });
        Some(handle)
    }
}
