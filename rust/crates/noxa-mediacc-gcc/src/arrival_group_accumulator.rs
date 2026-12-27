// SPDX-FileCopyrightText: 2026 The Pion community <https://pion.ly>
// SPDX-License-Identifier: MIT

use noxa_cc::Acknowledgment;

use crate::{ArrivalGroup, MILLISECOND};

/// Groups packet acknowledgments into burst [`ArrivalGroup`]s.
#[derive(Clone, Debug)]
pub struct ArrivalGroupAccumulator {
    initialized: bool,
    group: ArrivalGroup,
    inter_departure_threshold: i64,
    inter_arrival_threshold: i64,
    inter_group_delay_variation_threshold: i64,
}

impl Default for ArrivalGroupAccumulator {
    fn default() -> Self {
        Self::new()
    }
}

impl ArrivalGroupAccumulator {
    pub fn new() -> Self {
        Self {
            initialized: false,
            group: ArrivalGroup::default(),
            inter_departure_threshold: 5 * MILLISECOND,
            inter_arrival_threshold: 5 * MILLISECOND,
            inter_group_delay_variation_threshold: 0,
        }
    }

    pub fn add(&mut self, acks: &[Acknowledgment], mut ag_writer: impl FnMut(ArrivalGroup)) {
        for &next in acks {
            if next.arrival.is_zero() {
                continue; // Loss belongs to the loss controller, not delay timing.
            }
            if !self.initialized {
                self.group = ArrivalGroup::new(next);
                self.initialized = true;
                continue;
            }
            if next.arrival < self.group.arrival {
                // ignore out of order arrivals
                continue;
            }
            if next.departure >= self.group.packets[0].departure {
                // A sequence of packets which are sent within a burst_time interval
                // constitute a group.
                if inter_departure_time_pkt(&self.group, next) <= self.inter_departure_threshold {
                    self.group.add(next);
                    continue;
                }

                // A packet which has an inter-arrival time less than burst_time and
                // an inter-group delay variation d(i) less than 0 is considered
                // being part of the current group of packets.
                if inter_arrival_time_pkt(&self.group, next) <= self.inter_arrival_threshold
                    && inter_group_delay_variation_pkt(&self.group, next)
                        < self.inter_group_delay_variation_threshold
                    && next.arrival.sub(self.group.packets[0].arrival) < 100 * MILLISECOND
                {
                    self.group.add(next);
                    continue;
                }

                let finished = std::mem::replace(&mut self.group, ArrivalGroup::new(next));
                ag_writer(finished);
            }
        }
    }
}

pub fn inter_arrival_time_pkt(group: &ArrivalGroup, ack: Acknowledgment) -> i64 {
    ack.arrival.sub(group.arrival)
}

pub fn inter_departure_time_pkt(group: &ArrivalGroup, ack: Acknowledgment) -> i64 {
    if group.packets.is_empty() {
        return 0;
    }
    // Group membership uses the first send; delay deltas use the latest send.
    ack.departure.sub(group.packets[0].departure)
}

pub fn inter_group_delay_variation_pkt(group: &ArrivalGroup, ack: Acknowledgment) -> i64 {
    ack.arrival
        .sub(group.arrival)
        .wrapping_sub(ack.departure.sub(group.departure))
}
