// SPDX-FileCopyrightText: 2026 The Pion community <https://pion.ly>
// SPDX-License-Identifier: MIT

use std::sync::{Arc, Mutex};

use noxa_cc::Time;

use crate::{DelayStats, MILLISECOND, NowFn, SECOND, State, Usage, clamp_duration, clamp_int};

pub const DECREASE_EMA_ALPHA: f64 = 0.95;
pub const BETA: f64 = 0.85;

/// Minimum send-span / receive-span ratio required before delivered rate is
/// trusted as proven capacity.
pub const USAGE_FLOOR_MIN_DELIVERY_RATIO: f64 = 0.93;
/// A decrease this soon after a floor raise means the raise overshot.
pub const USAGE_FLOOR_OVERSHOOT_WINDOW: i64 = 3 * SECOND;
pub const USAGE_FLOOR_MAX_HOLDOFF: i64 = 16 * SECOND;
/// After this long without any decrease the path is trusted again.
pub const USAGE_FLOOR_BACKOFF_RESET: i64 = 30 * SECOND;

pub type DelayStatsWriter = Arc<dyn Fn(DelayStats) + Send + Sync>;

/// Tracks the average and standard deviation of received throughput at decrease events.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ExponentialMovingAverage {
    pub average: f64,
    pub variance: f64,
    pub std_deviation: f64,
}

impl ExponentialMovingAverage {
    pub fn update(&mut self, value: f64) {
        if self.average == 0.0 {
            self.average = value;
        } else {
            let x = value - self.average;
            self.average += DECREASE_EMA_ALPHA * x;
            self.variance =
                (1.0 - DECREASE_EMA_ALPHA) * (self.variance + DECREASE_EMA_ALPHA * x * x);
            self.std_deviation = self.variance.sqrt();
        }
    }
}

struct RateControllerInner {
    min_bitrate: i64,
    max_bitrate: i64,
    generation: u64,
    init: bool,
    delay_stats: DelayStats,
    target: i64,
    paced_bitrate: i64,
    last_update: Time,
    last_decrease: Time,
    last_overuse: Time,
    last_floor_raise: Time,
    floor_holdoff: i64,
    loss_limited_overuse: Time,
    latest_rtt: i64,
    latest_received_rate: i64,
    delivery_ratio: f64,
    latest_decrease_rate: ExponentialMovingAverage,
}

impl RateControllerInner {
    fn usage_floor_holdoff(&self) -> i64 {
        clamp_duration(2 * self.latest_rtt, SECOND, 2 * SECOND).max(self.floor_holdoff)
    }

    fn usage_floor(&mut self, now: Time) -> i64 {
        if self.latest_received_rate <= 0 || self.delivery_ratio < USAGE_FLOOR_MIN_DELIVERY_RATIO {
            return 0;
        }
        if self.floor_holdoff > 0
            && !self.last_decrease.is_zero()
            && now.sub(self.last_decrease) > USAGE_FLOOR_BACKOFF_RESET
        {
            self.floor_holdoff = 0;
        }
        let holdoff = self.usage_floor_holdoff();
        if !self.last_decrease.is_zero() && now.sub(self.last_decrease) < holdoff {
            return 0;
        }
        if !self.last_overuse.is_zero() && now.sub(self.last_overuse) < holdoff {
            return 0;
        }
        self.latest_received_rate
    }

    fn increase(&mut self, now: Time) -> i64 {
        if self.latest_decrease_rate.average > 0.0
            && (self.latest_received_rate as f64)
                > self.latest_decrease_rate.average - 3.0 * self.latest_decrease_rate.std_deviation
            && (self.latest_received_rate as f64)
                < self.latest_decrease_rate.average + 3.0 * self.latest_decrease_rate.std_deviation
        {
            let bits_per_frame = (self.target as f64) / 30.0;
            let packets_per_frame = (bits_per_frame / (1200.0 * 8.0)).ceil();
            let expected_packet_size_bits = bits_per_frame / packets_per_frame;

            let response_time = MILLISECOND.max(100 * MILLISECOND + self.latest_rtt);
            let alpha = 0.5
                * (((now.sub(self.last_update) / MILLISECOND) as f64)
                    / ((response_time / MILLISECOND) as f64))
                    .min(1.0);
            let increase = (1000.0_f64.max(alpha * expected_packet_size_bits)) as i64;
            self.last_update = now;

            // Sparse/application-limited input may lower the throughput cap, but
            // increase must not turn that into evidence of congestion. AIMD only
            // reduces the estimate in its explicit decrease state.
            let capped =
                ((self.target + increase) as f64).min(1.5 * (self.latest_received_rate as f64));
            return self.target.max(capped as i64);
        }
        let eta =
            1.08_f64.powf((((now.sub(self.last_update) / MILLISECOND) as f64) / 1000.0).min(1.0));
        self.last_update = now;

        let rate = (eta * (self.target as f64)) as i64;

        // maximum increase to 1.5 * received rate
        let received = (1.5 * (self.latest_received_rate as f64)) as i64;
        self.target.max(rate.min(received))
    }

    fn decrease(&mut self, now: Time) -> i64 {
        // Loss control may already have reduced pacing below the throughput in
        // this delayed report. Allow one feedback RTT for that reduction to
        // arrive, but never let a held loss estimate mask continuing queue growth.
        if self.paced_bitrate < self.target
            && (self.paced_bitrate as f64) <= BETA * (self.latest_received_rate as f64)
        {
            if self.loss_limited_overuse.is_zero() {
                self.loss_limited_overuse = now;
            }
            if now.sub(self.loss_limited_overuse)
                < clamp_duration(self.latest_rtt, 200 * MILLISECOND, SECOND)
            {
                return self.target;
            }
        }
        // Let a changed pacing rate reach the receiver before responding again.
        // A sparse report is not a measurement of the path's maximum capacity.
        if !self.last_decrease.is_zero()
            && now.sub(self.last_decrease)
                < clamp_duration(self.latest_rtt, 200 * MILLISECOND, SECOND)
        {
            return self.target;
        }
        let target = (BETA * (self.target.min(self.paced_bitrate) as f64)) as i64;
        self.latest_decrease_rate
            .update(self.latest_received_rate as f64);
        if !self.last_floor_raise.is_zero()
            && now.sub(self.last_floor_raise) < USAGE_FLOOR_OVERSHOOT_WINDOW
        {
            self.floor_holdoff = (2 * self.usage_floor_holdoff()).min(USAGE_FLOOR_MAX_HOLDOFF);
            self.last_floor_raise = Time::default();
        }
        self.last_update = now;
        self.last_decrease = now;

        self.target.min(target)
    }
}

/// Delay-based AIMD rate controller with clean-path usage floor and RTT-paced backoff.
pub struct RateController {
    now: NowFn,
    ds_writer: Mutex<DelayStatsWriter>,
    inner: Mutex<RateControllerInner>,
}

impl RateController {
    pub fn new(
        now: NowFn,
        initial_target_bitrate: i64,
        min_bitrate: i64,
        max_bitrate: i64,
        ds_writer: DelayStatsWriter,
    ) -> Self {
        Self {
            now,
            ds_writer: Mutex::new(ds_writer),
            inner: Mutex::new(RateControllerInner {
                min_bitrate,
                max_bitrate,
                generation: 0,
                init: false,
                delay_stats: DelayStats::default(),
                target: initial_target_bitrate,
                paced_bitrate: initial_target_bitrate,
                last_update: Time::default(),
                last_decrease: Time::default(),
                last_overuse: Time::default(),
                last_floor_raise: Time::default(),
                floor_holdoff: 0,
                loss_limited_overuse: Time::default(),
                latest_rtt: 0,
                latest_received_rate: 0,
                delivery_ratio: 0.0,
                latest_decrease_rate: ExponentialMovingAverage::default(),
            }),
        }
    }

    pub fn on_received_rate(&self, rate: i64) {
        self.inner
            .lock()
            .expect("rate controller lock")
            .latest_received_rate = rate;
    }

    pub fn on_delivery_ratio(&self, ratio: f64) {
        self.inner
            .lock()
            .expect("rate controller lock")
            .delivery_ratio = ratio;
    }

    pub fn update_rtt(&self, rtt: i64) {
        self.inner.lock().expect("rate controller lock").latest_rtt = rtt;
    }

    pub fn set_paced_bitrate(&self, rate: i64) {
        self.inner
            .lock()
            .expect("rate controller lock")
            .paced_bitrate = rate;
    }

    /// Replaces the downstream callback and returns the previous one.
    pub fn replace_ds_writer(&self, writer: DelayStatsWriter) -> DelayStatsWriter {
        let mut guard = self.ds_writer.lock().expect("ds_writer lock");
        std::mem::replace(&mut *guard, writer)
    }

    pub fn target(&self) -> i64 {
        self.inner.lock().expect("rate controller lock").target
    }

    pub fn latest_received_rate(&self) -> i64 {
        self.inner
            .lock()
            .expect("rate controller lock")
            .latest_received_rate
    }

    pub fn state(&self) -> State {
        self.inner
            .lock()
            .expect("rate controller lock")
            .delay_stats
            .state
    }

    pub fn last_update(&self) -> Time {
        self.inner.lock().expect("rate controller lock").last_update
    }

    pub fn set_last_update(&self, t: Time) {
        self.inner.lock().expect("rate controller lock").last_update = t;
    }

    pub fn last_floor_raise(&self) -> Time {
        self.inner
            .lock()
            .expect("rate controller lock")
            .last_floor_raise
    }

    pub fn usage_floor_holdoff(&self) -> i64 {
        self.inner
            .lock()
            .expect("rate controller lock")
            .usage_floor_holdoff()
    }

    pub fn set_latest_decrease_rate(&self, ema: ExponentialMovingAverage) {
        self.inner
            .lock()
            .expect("rate controller lock")
            .latest_decrease_rate = ema;
    }

    pub fn increase(&self, now: Time) -> i64 {
        self.inner
            .lock()
            .expect("rate controller lock")
            .increase(now)
    }

    pub fn decrease(&self) -> i64 {
        let now = (self.now)();
        self.inner
            .lock()
            .expect("rate controller lock")
            .decrease(now)
    }

    pub(crate) fn compute_delay_stats(&self, ds: DelayStats) -> Option<DelayStats> {
        let mut inner = self.inner.lock().expect("rate controller lock");
        let now = (self.now)();
        if ds.usage != Usage::Over {
            inner.loss_limited_overuse = Time::default();
        } else {
            inner.last_overuse = now;
        }

        if !inner.init {
            inner.delay_stats = ds;
            inner.delay_stats.state = State::Increase;
            inner.init = true;
            return None;
        }
        let next_state = inner.delay_stats.state.transition(ds.usage);
        inner.delay_stats = ds;
        inner.delay_stats.state = next_state;

        if inner.delay_stats.state == State::Hold {
            return None;
        }

        let mut next = match inner.delay_stats.state {
            State::Hold => return None,
            State::Increase => {
                let inc = inner.increase(now);
                inner.target = clamp_int(inc, inner.min_bitrate, inner.max_bitrate);
                let floor = inner.usage_floor(now);
                if floor > inner.target {
                    inner.target = clamp_int(floor, inner.min_bitrate, inner.max_bitrate);
                    inner.last_update = now;
                    inner.last_floor_raise = now;
                }
                DelayStats {
                    generation: 0,
                    usage_floor: floor,
                    measurement: inner.delay_stats.measurement,
                    estimate: inner.delay_stats.estimate,
                    threshold: inner.delay_stats.threshold,
                    last_receive_delta: inner.delay_stats.last_receive_delta,
                    usage: inner.delay_stats.usage,
                    state: inner.delay_stats.state,
                    target_bitrate: inner.target,
                }
            }
            State::Decrease => {
                let dec_now = (self.now)();
                let dec = inner.decrease(dec_now);
                inner.target = clamp_int(dec, inner.min_bitrate, inner.max_bitrate);
                DelayStats {
                    generation: 0,
                    usage_floor: 0,
                    measurement: inner.delay_stats.measurement,
                    estimate: inner.delay_stats.estimate,
                    threshold: inner.delay_stats.threshold,
                    last_receive_delta: inner.delay_stats.last_receive_delta,
                    usage: inner.delay_stats.usage,
                    state: inner.delay_stats.state,
                    target_bitrate: inner.target,
                }
            }
        };
        next.generation = inner.generation;
        Some(next)
    }

    pub(crate) fn emit_delay_stats(&self, next: DelayStats) {
        let writer = Arc::clone(&self.ds_writer.lock().expect("ds_writer lock"));
        writer(next);
    }

    pub fn on_delay_stats(&self, ds: DelayStats) {
        if let Some(next) = self.compute_delay_stats(ds) {
            self.emit_delay_stats(next);
        }
    }

    /// Probe transitions serialize with every delay decision, and callbacks run only
    /// after releasing this lock. The generation invalidates already queued decisions.
    pub fn seed_video_probe(&self, rate: i64) -> u64 {
        let mut inner = self.inner.lock().expect("rate controller lock");
        inner.generation += 1;
        inner.target = clamp_int(rate, inner.min_bitrate, inner.max_bitrate);
        inner.paced_bitrate = inner.target;
        inner.last_update = (self.now)();
        inner.generation
    }
}
