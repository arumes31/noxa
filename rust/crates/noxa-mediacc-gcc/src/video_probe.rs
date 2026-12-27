// SPDX-FileCopyrightText: 2026 The Pion community <https://pion.ly>
// SPDX-License-Identifier: MIT

use std::collections::HashSet;

use noxa_cc::{Acknowledgment, FEEDBACK_HISTORY_SIZE, Time};

use crate::{MILLISECOND, SECOND, Timer, duration_seconds};

pub const VIDEO_PROBE_LIFETIME: i64 = SECOND;

#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
struct VideoProbeAckKey {
    departure: i64,
    ssrc: u32,
    sequence: u16,
}

pub(crate) struct VideoStartupProbe {
    pub started: Time,
    pub base: i64,
    pub rate: i64,
    pub timer: Option<Box<dyn Timer>>,
    seen: HashSet<VideoProbeAckKey>,
    bytes: i64,
    first_size: i64,
    first_departure: Time,
    last_departure: Time,
    first_arrival: Time,
    last_arrival: Time,
    last_feedback: Time,
}

impl VideoStartupProbe {
    pub fn new(started: Time, base: i64, rate: i64) -> Self {
        Self {
            started,
            base,
            rate,
            timer: None,
            seen: HashSet::new(),
            bytes: 0,
            first_size: 0,
            first_departure: Time::default(),
            last_departure: Time::default(),
            first_arrival: Time::default(),
            last_arrival: Time::default(),
            last_feedback: Time::default(),
        }
    }

    pub fn observe(&mut self, acks: &[Acknowledgment], now: Time) {
        for &ack in acks {
            if ack.arrival.is_zero()
                || ack.departure < self.started
                || ack.departure > now
                || ack.size <= 0
                || ack.size > 65535
            {
                continue;
            }
            let key = VideoProbeAckKey {
                departure: ack.departure.unix_nano(),
                ssrc: ack.ssrc,
                sequence: ack.sequence_number,
            };
            if self.seen.contains(&key) || self.seen.len() == FEEDBACK_HISTORY_SIZE {
                continue;
            }
            self.seen.insert(key);
            self.bytes += ack.size;
            self.last_feedback = now;
            if self.first_departure.is_zero() || ack.departure < self.first_departure {
                self.first_departure = ack.departure;
                self.first_size = ack.size;
            }
            if ack.departure > self.last_departure {
                self.last_departure = ack.departure;
            }
            if self.first_arrival.is_zero() || ack.arrival < self.first_arrival {
                self.first_arrival = ack.arrival;
            }
            if ack.arrival > self.last_arrival {
                self.last_arrival = ack.arrival;
            }
        }
    }

    pub fn confirmed_rate(&self, now: Time) -> i64 {
        let send_span = self.last_departure.sub(self.first_departure);
        let receive_span = self.last_arrival.sub(self.first_arrival);
        if send_span < 200 * MILLISECOND
            || receive_span < 200 * MILLISECOND
            || now.sub(self.last_feedback) > 500 * MILLISECOND
            || now.sub(self.last_departure) > 500 * MILLISECOND
        {
            return self.base;
        }
        // Exclude the first packet's bytes because it begins, rather than occupies,
        // the measurement window. ACK compression cannot shorten the send window.
        let rate = ((self.bytes - self.first_size) as f64) * 8.0
            / duration_seconds(send_span.max(receive_span));
        self.base.max(((self.rate as f64).min(rate)) as i64)
    }
}
