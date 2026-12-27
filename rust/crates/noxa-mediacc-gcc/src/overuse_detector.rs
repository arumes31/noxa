// SPDX-FileCopyrightText: 2026 The Pion community <https://pion.ly>
// SPDX-License-Identifier: MIT

use crate::{DelayStats, State, Usage};

/// Compares a delay estimate against a threshold and classifies path usage.
pub trait Threshold {
    fn compare(&mut self, estimate: i64, delta: i64) -> (Usage, i64, i64);
}

/// Filters transient spikes and emits persistent overuse/underuse/normal signals.
pub struct OveruseDetector<T: Threshold> {
    threshold: T,
    overuse_time: i64,
    last_estimate: i64,
    increasing_duration: i64,
    increasing_counter: i64,
    hypothesis: Usage,
}

impl<T: Threshold> OveruseDetector<T> {
    pub fn new(threshold: T, overuse_time: i64) -> Self {
        Self {
            threshold,
            overuse_time,
            last_estimate: 0,
            increasing_duration: -1,
            increasing_counter: 0,
            hypothesis: Usage::Normal,
        }
    }

    pub fn on_delay_stats(&mut self, ds: DelayStats) -> DelayStats {
        // Measurement is arrival delta minus departure delta. Use the latter
        // for persistence so batching or scheduling feedback cannot change it.
        let delta = (ds.last_receive_delta - ds.measurement).max(0);

        let (threshold_use, estimate, current_threshold) =
            self.threshold.compare(ds.estimate, ds.last_receive_delta);

        let mut usage = self.hypothesis;
        match threshold_use {
            Usage::Over => {
                if self.increasing_duration < 0 {
                    self.increasing_duration = delta / 2;
                } else {
                    self.increasing_duration += delta;
                }
                self.increasing_counter += 1;

                if (self.overuse_time == 0 && self.increasing_counter > 1)
                    || (self.increasing_duration > self.overuse_time && self.increasing_counter > 1)
                {
                    // Threshold scaling grows during startup even when the underlying
                    // delay is falling. Compare the raw offsets to detect its trend.
                    if ds.estimate >= self.last_estimate {
                        usage = Usage::Over;
                        self.increasing_duration = 0;
                        self.increasing_counter = 0;
                    }
                }
            }
            Usage::Under => {
                self.increasing_counter = 0;
                self.increasing_duration = -1;
                usage = Usage::Under;
            }
            Usage::Normal => {
                self.increasing_duration = -1;
                self.increasing_counter = 0;
                usage = Usage::Normal;
            }
        }

        self.last_estimate = ds.estimate;
        self.hypothesis = usage;

        DelayStats {
            measurement: ds.measurement,
            estimate,
            threshold: current_threshold,
            last_receive_delta: ds.last_receive_delta,
            usage,
            state: State::Increase,
            target_bitrate: 0,
            ..DelayStats::default()
        }
    }
}
