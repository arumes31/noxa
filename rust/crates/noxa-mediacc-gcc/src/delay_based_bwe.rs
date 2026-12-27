// SPDX-FileCopyrightText: 2026 The Pion community <https://pion.ly>
// SPDX-License-Identifier: MIT

use std::sync::{Arc, Mutex};

use noxa_cc::{Acknowledgment, Time};

use crate::{
    AdaptiveThreshold, ArrivalGroupAccumulator, MILLISECOND, NowFn, OveruseDetector,
    RateCalculator, RateController, SECOND, SlopeEstimator, State, Trendline, Usage, wall_clock,
};

/// Internal statistics of the delay-based congestion controller.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DelayStats {
    /// Prevents an in-flight callback from undoing a probe transition.
    pub generation: u64,
    /// Throughput just delivered on a path free of delay overuse for a full
    /// hold-off (0 otherwise).
    pub usage_floor: i64,
    pub measurement: i64,
    pub estimate: i64,
    pub threshold: i64,
    pub last_receive_delta: i64,
    pub usage: Usage,
    pub state: State,
    pub target_bitrate: i64,
}

/// Configuration for [`DelayController`].
pub struct DelayControllerConfig {
    pub now: Option<NowFn>,
    pub initial_bitrate: i64,
    pub min_bitrate: i64,
    pub max_bitrate: i64,
}

struct DelayPipeline {
    closed: bool,
    last_feedback: Time,
    rate_calculator: RateCalculator,
    arrival_group_accumulator: ArrivalGroupAccumulator,
    slope_estimator: SlopeEstimator<Trendline>,
    overuse_detector: OveruseDetector<AdaptiveThreshold>,
}

impl DelayPipeline {
    fn new(now: &NowFn) -> Self {
        Self {
            closed: false,
            last_feedback: Time::default(),
            rate_calculator: RateCalculator::new(500 * MILLISECOND),
            arrival_group_accumulator: ArrivalGroupAccumulator::new(),
            slope_estimator: SlopeEstimator::new(Trendline::new()),
            overuse_detector: OveruseDetector::new(
                AdaptiveThreshold::with_clock(Arc::clone(now)),
                10 * MILLISECOND,
            ),
        }
    }

    fn reset_timing(&mut self, now: &NowFn) {
        self.overuse_detector = OveruseDetector::new(
            AdaptiveThreshold::with_clock(Arc::clone(now)),
            10 * MILLISECOND,
        );
        self.slope_estimator = SlopeEstimator::new(Trendline::new());
        self.arrival_group_accumulator = ArrivalGroupAccumulator::new();
    }
}

type UpdateCallback = Arc<dyn Fn(DelayStats) + Send + Sync>;

/// Coordinates arrival grouping, trendline slope estimation, overuse detection,
/// received-rate measurement, and AIMD rate control.
pub struct DelayController {
    now: NowFn,
    rate_controller: Arc<RateController>,
    on_update_callback: Arc<Mutex<Option<UpdateCallback>>>,
    pipeline: Mutex<DelayPipeline>,
}

impl DelayController {
    pub fn new(config: DelayControllerConfig) -> Self {
        let now = config.now.unwrap_or_else(wall_clock);
        let on_update_callback: Arc<Mutex<Option<UpdateCallback>>> = Arc::new(Mutex::new(None));
        let cb_ref = Arc::clone(&on_update_callback);
        let rate_controller = Arc::new(RateController::new(
            Arc::clone(&now),
            config.initial_bitrate,
            config.min_bitrate,
            config.max_bitrate,
            Arc::new(move |ds| {
                let cb = cb_ref.lock().expect("on_update lock").clone();
                if let Some(cb) = cb {
                    cb(ds);
                }
            }),
        ));
        let pipeline = Mutex::new(DelayPipeline::new(&now));
        Self {
            now,
            rate_controller,
            on_update_callback,
            pipeline,
        }
    }

    pub fn rate_controller(&self) -> &Arc<RateController> {
        &self.rate_controller
    }

    pub fn on_update(&self, f: impl Fn(DelayStats) + Send + Sync + 'static) {
        *self.on_update_callback.lock().expect("on_update lock") = Some(Arc::new(f));
    }

    pub fn update_rtt(&self, rtt: i64) {
        self.rate_controller.update_rtt(rtt);
    }

    pub fn set_paced_bitrate(&self, rate: i64) {
        self.rate_controller.set_paced_bitrate(rate);
    }

    pub fn seed_video_probe(&self, rate: i64) -> u64 {
        self.rate_controller.seed_video_probe(rate)
    }

    pub(crate) fn update_delay_estimate_step(&self, acks: &[Acknowledgment]) -> Option<DelayStats> {
        let mut pipe = self.pipeline.lock().expect("delay pipeline lock");
        if pipe.closed {
            return None;
        }
        if !acks.iter().any(|ack| !ack.arrival.is_zero()) {
            return None;
        }
        let now = (self.now)();
        // Match WebRTC's two-second stream timeout: keep the current
        // bitrate, but do not compare resumed packets with stale timing.
        if !pipe.last_feedback.is_zero() && now.sub(pipe.last_feedback) > 2 * SECOND {
            pipe.reset_timing(&self.now);
        }
        pipe.last_feedback = now;
        // Rate and delay must describe the same completed feedback report.
        // A burst of acknowledgements supplies one rate-control decision,
        // not repeated reductions against the previous report's throughput.
        pipe.rate_calculator
            .add(acks, |rate| self.rate_controller.on_received_rate(rate));
        self.rate_controller
            .on_delivery_ratio(pipe.rate_calculator.delivery_ratio());

        let mut latest = None;
        let DelayPipeline {
            arrival_group_accumulator,
            slope_estimator,
            overuse_detector,
            ..
        } = &mut *pipe;
        arrival_group_accumulator.add(acks, |ag| {
            if let Some(ds) = slope_estimator.on_arrival_group(ag) {
                latest = Some(overuse_detector.on_delay_stats(ds));
            }
        });
        latest.and_then(|ds| self.rate_controller.compute_delay_stats(ds))
    }

    pub fn update_delay_estimate(&self, acks: &[Acknowledgment]) {
        if let Some(next) = self.update_delay_estimate_step(acks) {
            self.rate_controller.emit_delay_stats(next);
        }
    }

    pub fn close(&self) {
        self.pipeline.lock().expect("delay pipeline lock").closed = true;
    }
}
