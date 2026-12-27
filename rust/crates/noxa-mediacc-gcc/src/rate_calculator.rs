// SPDX-FileCopyrightText: 2026 The Pion community <https://pion.ly>
// SPDX-License-Identifier: MIT

use std::collections::VecDeque;

use noxa_cc::{Acknowledgment, Time};

use crate::duration_seconds;

/// Bounds retained acknowledgements independently of receiver-reported arrival
/// times. 4096 covers the 500 ms window above 60 Mbit/s of full-size packets.
pub const MAX_RATE_HISTORY_PACKETS: usize = 4096;

/// Estimates received bitrate over a sliding time window and computes the
/// send-to-receive delivery ratio.
#[derive(Clone, Debug)]
pub struct RateCalculator {
    window: i64,
    history: VecDeque<Acknowledgment>,
    initialized: bool,
    sum: i64,
}

impl RateCalculator {
    pub fn new(window: i64) -> Self {
        Self {
            window,
            history: VecDeque::new(),
            initialized: false,
            sum: 0,
        }
    }

    pub fn history_len(&self) -> usize {
        self.history.len()
    }

    pub fn sum(&self) -> i64 {
        self.sum
    }

    pub fn add(&mut self, acks: &[Acknowledgment], mut on_rate_update: impl FnMut(i64)) {
        for &next in acks {
            if next.arrival.is_zero() {
                continue;
            }
            let mut previous_arrival = Time::default();
            if let Some(last) = self.history.back() {
                previous_arrival = last.arrival;
                // Match delay grouping: old feedback must not move the measured
                // window or its idle-gap anchor backwards.
                if next.arrival < previous_arrival {
                    continue;
                }
            }
            self.history.push_back(next);
            self.sum = self.sum.wrapping_add(next.size);
            if self.history.len() > MAX_RATE_HISTORY_PACKETS
                && let Some(old) = self.history.pop_front()
            {
                self.sum = self.sum.wrapping_sub(old.size);
            }
            if !self.initialized {
                self.initialized = true;
                on_rate_update(next.size.wrapping_mul(8));
                continue;
            }
            let cutoff = next.arrival.add(self.window.wrapping_neg());
            while let Some(front) = self.history.front() {
                if front.arrival >= cutoff {
                    break;
                }
                self.sum = self.sum.wrapping_sub(front.size);
                self.history.pop_front();
            }
            let mut dt = next.arrival.sub(self.history[0].arrival);
            // If the entire window expired, the gap since its last packet is
            // still a measurable interval. Sparse traffic must not retain an old
            // high rate forever. Equal timestamps still provide no elapsed time.
            if self.history.len() == 1 {
                dt = next.arrival.sub(previous_arrival);
            }
            if dt <= 0 {
                continue;
            }
            on_rate_update((self.sum.wrapping_mul(8) as f64 / duration_seconds(dt)) as i64);
        }
    }

    /// Compares how long the path took to deliver the packets in the current
    /// receive window with how long the sender took to send them (send span /
    /// receive span). Returns 0.0 when the window is too short to judge.
    pub fn delivery_ratio(&self) -> f64 {
        if self.history.len() < 2 {
            return 0.0;
        }
        let first = self.history[0];
        let last = self.history[self.history.len() - 1];
        let mut min_departure = first.departure;
        let mut max_departure = first.departure;
        for ack in self.history.iter().skip(1) {
            if ack.departure < min_departure {
                min_departure = ack.departure;
            }
            if ack.departure > max_departure {
                max_departure = ack.departure;
            }
        }
        let receive = last.arrival.sub(first.arrival);
        let send = max_departure.sub(min_departure);
        if receive < self.window / 4 || send <= 0 {
            return 0.0;
        }
        duration_seconds(send) / duration_seconds(receive)
    }
}
