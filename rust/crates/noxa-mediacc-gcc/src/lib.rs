// SPDX-FileCopyrightText: 2026 The Pion community <https://pion.ly>
// SPDX-License-Identifier: MIT

//! Google Congestion Control (GCC) for send-side bandwidth estimation.
//! Port of `internal/mediacc/gcc`.

mod adaptive_threshold;
mod arrival_group;
mod arrival_group_accumulator;
mod delay_based_bwe;
mod leaky_bucket_pacer;
mod loss_based_bwe;
mod overuse_detector;
mod rate_calculator;
mod rate_controller;
mod send_side_bwe;
mod slope_estimator;
mod state;
mod trendline;
mod usage;
mod video_probe;

use std::sync::{Arc, Condvar, LazyLock, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub use adaptive_threshold::{AdaptiveThreshold, AdaptiveThresholdConfig, MAX_DELTAS};
pub use arrival_group::{ArrivalGroup, MAX_ARRIVAL_GROUP_PACKETS};
pub use arrival_group_accumulator::{
    ArrivalGroupAccumulator, inter_arrival_time_pkt, inter_departure_time_pkt,
    inter_group_delay_variation_pkt,
};
pub use delay_based_bwe::{DelayController, DelayControllerConfig, DelayStats};
pub use leaky_bucket_pacer::{
    LeakyBucketPacer, NoOpPacer, Pacer, PacerError, RtpWriter, RtpWriterFn, header_marshal_size,
};
pub use loss_based_bwe::{
    DECREASE_LOSS_THRESHOLD, DECREASE_TIME_THRESHOLD, INCREASE_FACTOR, INCREASE_LOSS_THRESHOLD,
    INCREASE_TIME_THRESHOLD, LossBasedBwe, LossStats,
};
pub use noxa_cc::{
    Acknowledgment, CcFeedbackReport, FeedbackAdapter, Header, MetricBlock, PacketStatusChunk,
    ReportBlock, Time, TransportLayerCc,
};
pub use overuse_detector::{OveruseDetector, Threshold};
pub use rate_calculator::{MAX_RATE_HISTORY_PACKETS, RateCalculator};
pub use rate_controller::{
    BETA, DECREASE_EMA_ALPHA, ExponentialMovingAverage, RateController, USAGE_FLOOR_BACKOFF_RESET,
    USAGE_FLOOR_MAX_HOLDOFF, USAGE_FLOOR_MIN_DELIVERY_RATIO, USAGE_FLOOR_OVERSHOOT_WINDOW,
};
pub use send_side_bwe::{
    AfterFuncFn, DEFAULT_INITIAL_BITRATE, DEFAULT_MAX_BITRATE, DEFAULT_MIN_BITRATE, Error,
    RtcpPacket, RtpHeaderExtension, SendSideBwe, SendSideBweConfig, Stats, StatsSnapshot,
    StreamInfo, TRANSPORT_CC_URI, Timer,
};
pub use slope_estimator::{Estimator, EstimatorFn, SlopeEstimator, inter_group_delay_variation};
pub use state::State;
pub use trendline::Trendline;
pub use usage::Usage;
pub use video_probe::VIDEO_PROBE_LIFETIME;

/// One microsecond in nanoseconds (`time.Microsecond`).
pub const MICROSECOND: i64 = 1_000;
/// One millisecond in nanoseconds (`time.Millisecond`).
pub const MILLISECOND: i64 = 1_000_000;
/// One second in nanoseconds (`time.Second`).
pub const SECOND: i64 = 1_000_000_000;

/// Clock callback returning the current [`Time`].
pub type NowFn = Arc<dyn Fn() -> Time + Send + Sync>;

/// Clamps `b` to `[min_val, max_val]`, matching Go's `max(minVal, min(maxVal, b))`.
pub fn clamp_int(b: i64, min_val: i64, max_val: i64) -> i64 {
    b.min(max_val).max(min_val)
}

/// Clamps a nanosecond duration `d` to `[min_val, max_val]`.
pub fn clamp_duration(d: i64, min_val: i64, max_val: i64) -> i64 {
    clamp_int(d, min_val, max_val)
}

/// Converts a nanosecond duration to seconds as `f64`, matching Go's `time.Duration.Seconds()`.
pub(crate) fn duration_seconds(d: i64) -> f64 {
    let sec = d / SECOND;
    let nsec = d % SECOND;
    (sec as f64) + (nsec as f64) / 1e9
}

/// Returns the time for measuring: the wall clock at the first call plus the
/// time passed since then, so that setting the clock does not disturb it.
pub fn wall_now() -> Time {
    static START: LazyLock<(Time, Instant)> = LazyLock::new(|| (system_time(), Instant::now()));
    START.0.add(START.1.elapsed().as_nanos() as i64)
}

/// Returns what the wall clock shows now, for times that people read.
pub fn system_time() -> Time {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(d) => Time::from_unix(d.as_secs() as i64, d.subsec_nanos() as i64),
        Err(e) => {
            let d = e.duration();
            Time::from_unix(-(d.as_secs() as i64), -(d.subsec_nanos() as i64))
        }
    }
}

/// Default [`NowFn`] backed by the system wall clock.
pub fn wall_clock() -> NowFn {
    Arc::new(wall_now)
}

#[derive(Default)]
struct WallTimerState {
    stopped: bool,
    fired: bool,
}

struct WallTimer {
    state: Arc<(Mutex<WallTimerState>, Condvar)>,
}

impl Timer for WallTimer {
    fn stop(&self) -> bool {
        let (lock, cvar) = &*self.state;
        let mut st = lock.lock().expect("wall timer lock");
        if st.stopped || st.fired {
            return false;
        }
        st.stopped = true;
        cvar.notify_all();
        true
    }
}

/// Default [`AfterFuncFn`] backed by a background sleeper thread, matching Go's `time.AfterFunc`.
pub fn wall_after_func(duration_ns: i64, f: Box<dyn FnOnce() + Send + 'static>) -> Box<dyn Timer> {
    let state = Arc::new((Mutex::new(WallTimerState::default()), Condvar::new()));
    let state_thread = Arc::clone(&state);
    let wait = if duration_ns <= 0 {
        Duration::ZERO
    } else {
        Duration::from_nanos(duration_ns as u64)
    };
    std::thread::spawn(move || {
        let (lock, cvar) = &*state_thread;
        let mut st = lock.lock().expect("wall timer lock");
        if !wait.is_zero() && !st.stopped {
            if let Some(deadline) = std::time::Instant::now().checked_add(wait) {
                while !st.stopped {
                    let remaining = deadline.saturating_duration_since(std::time::Instant::now());
                    if remaining.is_zero() {
                        break;
                    }
                    let (guard, _) = cvar
                        .wait_timeout(st, remaining)
                        .expect("wall timer condvar");
                    st = guard;
                }
            } else {
                // Duration overflows Instant; park until cancelled.
                while !st.stopped {
                    st = cvar.wait(st).expect("wall timer condvar");
                }
            }
        }
        if st.stopped {
            return;
        }
        st.fired = true;
        drop(st);
        f();
    });
    Box::new(WallTimer { state })
}
