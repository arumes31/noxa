// SPDX-FileCopyrightText: 2026 The Pion community <https://pion.ly>
// SPDX-License-Identifier: MIT

use noxa_cc::Time;

use crate::{MICROSECOND, MILLISECOND, NowFn, Threshold, Usage, clamp_duration, wall_clock};

pub const MAX_DELTAS: i64 = 60;

/// Configuration for [`AdaptiveThreshold`].
pub struct AdaptiveThresholdConfig {
    pub initial_threshold: i64,
    pub now: Option<NowFn>,
}

impl Default for AdaptiveThresholdConfig {
    fn default() -> Self {
        Self {
            initial_threshold: (12500.0 * MICROSECOND as f64) as i64,
            now: None,
        }
    }
}

/// Continuously adapting overuse threshold per `draft-ietf-rmcat-gcc-02#section-5.4`.
pub struct AdaptiveThreshold {
    thresh: i64,
    overuse_coefficient_up: f64,
    overuse_coefficient_down: f64,
    min: i64,
    max: i64,
    last_update: Time,
    num_deltas: i64,
    now: NowFn,
}

impl Default for AdaptiveThreshold {
    fn default() -> Self {
        Self::new(AdaptiveThresholdConfig::default())
    }
}

impl AdaptiveThreshold {
    pub fn new(config: AdaptiveThresholdConfig) -> Self {
        Self {
            thresh: config.initial_threshold,
            overuse_coefficient_up: 0.01,
            overuse_coefficient_down: 0.00018,
            min: 6 * MILLISECOND,
            max: 600 * MILLISECOND,
            last_update: Time::default(),
            num_deltas: 0,
            now: config.now.unwrap_or_else(wall_clock),
        }
    }

    pub fn with_initial_threshold(initial_threshold: i64) -> Self {
        Self::new(AdaptiveThresholdConfig {
            initial_threshold,
            now: None,
        })
    }

    pub fn with_clock(now: NowFn) -> Self {
        Self::new(AdaptiveThresholdConfig {
            now: Some(now),
            ..AdaptiveThresholdConfig::default()
        })
    }

    pub fn compare(&mut self, estimate: i64, _delta: i64) -> (Usage, i64, i64) {
        self.num_deltas = self.num_deltas.wrapping_add(1);
        if self.num_deltas < 2 {
            return (Usage::Normal, estimate, self.max);
        }
        let t = self.num_deltas.min(MAX_DELTAS).wrapping_mul(estimate);
        let usage = if t > self.thresh {
            Usage::Over
        } else if t < self.thresh.wrapping_neg() {
            Usage::Under
        } else {
            Usage::Normal
        };
        let thresh = self.thresh;
        self.update(t);
        (usage, t, thresh)
    }

    fn update(&mut self, estimate: i64) {
        let now = (self.now)();
        if self.last_update.is_zero() {
            self.last_update = now;
        }
        let abs_estimate =
            (((estimate / MICROSECOND) as f64).abs() as i64).wrapping_mul(MICROSECOND);
        if abs_estimate > self.thresh.wrapping_add(15 * MILLISECOND) {
            self.last_update = now;
            return;
        }
        let k = if abs_estimate < self.thresh {
            self.overuse_coefficient_down
        } else {
            self.overuse_coefficient_up
        };
        let max_time_delta_ms = 100_i64;
        let time_delta = (now.sub(self.last_update) / MILLISECOND)
            .min(max_time_delta_ms)
            .wrapping_mul(MILLISECOND);
        let d = abs_estimate.wrapping_sub(self.thresh);
        let add = k * ((d / MILLISECOND) as f64) * ((time_delta / MILLISECOND) as f64);
        self.thresh = self
            .thresh
            .wrapping_add(((add * 1000.0) as i64).wrapping_mul(MICROSECOND));
        self.thresh = clamp_duration(self.thresh, self.min, self.max);
        self.last_update = now;
    }
}

impl Threshold for AdaptiveThreshold {
    fn compare(&mut self, estimate: i64, delta: i64) -> (Usage, i64, i64) {
        AdaptiveThreshold::compare(self, estimate, delta)
    }
}
