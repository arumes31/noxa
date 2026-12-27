// SPDX-FileCopyrightText: 2026 The Pion community <https://pion.ly>
// SPDX-License-Identifier: MIT

use crate::{ArrivalGroup, DelayStats, State, Usage};

/// Delay-gradient estimator plugged into [`SlopeEstimator`].
pub trait Estimator {
    fn update_estimate(&mut self, measurement: i64) -> i64;
    fn set_period(&mut self, _period: i64) {}
}

/// Function adapter implementing [`Estimator`].
pub struct EstimatorFn<F: FnMut(i64) -> i64>(pub F);

impl<F: FnMut(i64) -> i64> Estimator for EstimatorFn<F> {
    fn update_estimate(&mut self, measurement: i64) -> i64 {
        (self.0)(measurement)
    }
}

/// Computes inter-group delay variation across consecutive [`ArrivalGroup`]s
/// and feeds an [`Estimator`].
pub struct SlopeEstimator<E: Estimator> {
    estimator: E,
    init: bool,
    group: ArrivalGroup,
}

impl<E: Estimator> SlopeEstimator<E> {
    pub fn new(estimator: E) -> Self {
        Self {
            estimator,
            init: false,
            group: ArrivalGroup::default(),
        }
    }

    pub fn on_arrival_group(&mut self, ag: ArrivalGroup) -> Option<DelayStats> {
        if !self.init {
            self.group = ag;
            self.init = true;
            return None;
        }
        let measurement = inter_group_delay_variation(&self.group, &ag);
        self.estimator
            .set_period(ag.departure.sub(self.group.departure));
        let delta = ag.arrival.sub(self.group.arrival);
        self.group = ag;
        Some(DelayStats {
            measurement,
            estimate: self.estimator.update_estimate(measurement),
            threshold: 0,
            last_receive_delta: delta,
            usage: Usage::Over,
            state: State::Increase,
            target_bitrate: 0,
            ..DelayStats::default()
        })
    }
}

pub fn inter_group_delay_variation(a: &ArrivalGroup, b: &ArrivalGroup) -> i64 {
    b.arrival
        .sub(a.arrival)
        .wrapping_sub(b.departure.sub(a.departure))
}
