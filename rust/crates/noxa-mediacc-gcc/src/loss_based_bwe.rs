// SPDX-FileCopyrightText: 2026 The Pion community <https://pion.ly>
// SPDX-License-Identifier: MIT

use std::sync::Mutex;

use noxa_cc::{Acknowledgment, Time};

use crate::{MILLISECOND, NowFn, clamp_int, wall_clock};

// Constants from https://datatracker.ietf.org/doc/html/draft-ietf-rmcat-gcc-02#section-6
pub const INCREASE_LOSS_THRESHOLD: f64 = 0.02;
pub const INCREASE_TIME_THRESHOLD: i64 = 200 * MILLISECOND;
pub const INCREASE_FACTOR: f64 = 1.05;

pub const DECREASE_LOSS_THRESHOLD: f64 = 0.1;
pub const DECREASE_TIME_THRESHOLD: i64 = 200 * MILLISECOND;

/// Internal statistics of the loss-based controller.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct LossStats {
    pub target_bitrate: i64,
    pub average_loss: f64,
}

struct LossInner {
    max_bitrate: i64,
    min_bitrate: i64,
    bitrate: i64,
    average_loss: f64,
    last_loss_update: Time,
    last_increase: Time,
    last_decrease: Time,
}

/// Loss-based bandwidth estimator per `draft-ietf-rmcat-gcc-02#section-6`.
pub struct LossBasedBwe {
    now: NowFn,
    inner: Mutex<LossInner>,
}

impl LossBasedBwe {
    pub fn new(initial_bitrate: i64, now: Option<NowFn>) -> Self {
        Self {
            now: now.unwrap_or_else(wall_clock),
            inner: Mutex::new(LossInner {
                max_bitrate: 100_000_000, // 100 mbit
                min_bitrate: 100_000,     // 100 kbit
                bitrate: initial_bitrate,
                average_loss: 0.0,
                last_loss_update: Time::default(),
                last_increase: Time::default(),
                last_decrease: Time::default(),
            }),
        }
    }

    pub fn get_estimate(&self, wanted_rate: i64) -> LossStats {
        let mut inner = self.inner.lock().expect("loss bwe lock");
        if inner.bitrate <= 0 {
            inner.bitrate = clamp_int(wanted_rate, inner.min_bitrate, inner.max_bitrate);
        }
        inner.bitrate = wanted_rate.min(inner.bitrate);
        LossStats {
            target_bitrate: inner.bitrate,
            average_loss: inner.average_loss,
        }
    }

    /// Lets throughput that was just delivered without delay overuse bound the
    /// loss estimate from below while loss is low.
    pub fn raise_to_delivered_rate(&self, rate: i64) {
        let mut inner = self.inner.lock().expect("loss bwe lock");
        if inner.average_loss < INCREASE_LOSS_THRESHOLD && rate > inner.bitrate {
            inner.bitrate = clamp_int(rate, inner.min_bitrate, inner.max_bitrate);
        }
    }

    pub fn update_loss_estimate(&self, results: &[Acknowledgment]) {
        if results.is_empty() {
            return;
        }
        let packets_lost = results.iter().filter(|p| p.arrival.is_zero()).count();

        let mut inner = self.inner.lock().expect("loss bwe lock");
        let loss_ratio = (packets_lost as f64) / (results.len() as f64);
        let now = (self.now)();
        inner.average_loss = Self::average(
            now.sub(inner.last_loss_update),
            inner.average_loss,
            loss_ratio,
        );
        inner.last_loss_update = now;

        let increase_loss = inner.average_loss.max(loss_ratio);
        let decrease_loss = inner.average_loss.min(loss_ratio);

        if increase_loss < INCREASE_LOSS_THRESHOLD
            && now.sub(inner.last_increase) > INCREASE_TIME_THRESHOLD
        {
            inner.last_increase = now;
            inner.bitrate = clamp_int(
                (INCREASE_FACTOR * (inner.bitrate as f64)) as i64,
                inner.min_bitrate,
                inner.max_bitrate,
            );
        } else if decrease_loss > DECREASE_LOSS_THRESHOLD
            && now.sub(inner.last_decrease) > DECREASE_TIME_THRESHOLD
        {
            inner.last_decrease = now;
            inner.bitrate = clamp_int(
                ((inner.bitrate as f64) * (1.0 - 0.5 * decrease_loss)) as i64,
                inner.min_bitrate,
                inner.max_bitrate,
            );
        }
    }

    pub fn average_loss(&self) -> f64 {
        self.inner.lock().expect("loss bwe lock").average_loss
    }

    pub fn set_average_loss(&self, loss: f64) {
        self.inner.lock().expect("loss bwe lock").average_loss = loss;
    }

    pub fn set_bitrate(&self, rate: i64) {
        self.inner.lock().expect("loss bwe lock").bitrate = rate;
    }

    fn average(delta: i64, prev: f64, sample: f64) -> f64 {
        sample + (-((delta / MILLISECOND) as f64) / 200.0).exp() * (prev - sample)
    }
}
