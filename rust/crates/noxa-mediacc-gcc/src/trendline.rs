// SPDX-FileCopyrightText: 2026 The Pion community <https://pion.ly>
// SPDX-License-Identifier: MIT

use crate::{Estimator, MILLISECOND};

#[derive(Clone, Copy, Debug, Default)]
struct Point {
    arrival: f64,
    delay: f64,
    raw: f64,
}

/// Estimates queue growth against arrival time, using WebRTC's 20-group linear
/// fit, 0.9 smoothing, and threshold gain of 4.
#[derive(Clone, Debug, Default)]
pub struct Trendline {
    points: [Point; 20],
    count: usize,
    next: usize,
    period: i64,
    arrival: f64,
    accumulated: f64,
    smoothed: f64,
    estimate: i64,
}

impl Trendline {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set_period(&mut self, period: i64) {
        self.period = period;
    }

    pub fn update_estimate(&mut self, measurement: i64) -> i64 {
        let ms = MILLISECOND as f64;
        self.arrival += self.period.wrapping_add(measurement) as f64 / ms;
        self.accumulated += measurement as f64 / ms;
        self.smoothed = 0.9 * self.smoothed + 0.1 * self.accumulated;
        self.points[self.next] = Point {
            arrival: self.arrival,
            delay: self.smoothed,
            raw: self.accumulated,
        };
        let n = self.points.len();
        self.next = (self.next + 1) % n;
        self.count = (self.count + 1).min(n);
        if self.count < n {
            return 0;
        }

        let (mut x, mut y) = (0.0, 0.0);
        for p in &self.points {
            x += p.arrival;
            y += p.delay;
        }
        x /= n as f64;
        y /= n as f64;

        let (mut covariance, mut variance) = (0.0, 0.0);
        for p in &self.points {
            let dx = p.arrival - x;
            covariance += dx * (p.delay - y);
            variance += dx * dx;
        }

        if variance > 0.0 {
            let mut slope = covariance / variance;
            // Bound a positive smoothed trend by raw delay minima at both ends
            // of the window (WebRTC's slope cap).
            let mut early = self.points[self.next];
            let mut late = self.points[(self.next + n - 4) % n];
            for i in 1..4 {
                let p_early = self.points[(self.next + i) % n];
                if p_early.raw < early.raw {
                    early = p_early;
                }
                let p_late = self.points[(self.next + n - 4 + i) % n];
                if p_late.raw < late.raw {
                    late = p_late;
                }
            }
            if slope > 0.0 && late.arrival - early.arrival >= 1.0 {
                let cap = (late.raw - early.raw) / (late.arrival - early.arrival);
                if cap < slope {
                    slope = cap;
                }
            }
            self.estimate = (4.0 * slope * ms) as i64;
        }
        self.estimate
    }
}

impl Estimator for Trendline {
    fn update_estimate(&mut self, measurement: i64) -> i64 {
        Trendline::update_estimate(self, measurement)
    }

    fn set_period(&mut self, period: i64) {
        Trendline::set_period(self, period);
    }
}
