// SPDX-FileCopyrightText: 2026 The Pion community <https://pion.ly>
// SPDX-License-Identifier: MIT

use std::fmt;

use noxa_cc::{Acknowledgment, Time};

/// Bounds the acknowledgements one group retains. Only the first is consulted
/// for timing; the rest are diagnostics.
pub const MAX_ARRIVAL_GROUP_PACKETS: usize = 256;

/// A burst of packets sent and received close together in time.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ArrivalGroup {
    pub packets: Vec<Acknowledgment>,
    pub departure: Time,
    pub arrival: Time,
}

impl ArrivalGroup {
    pub fn new(ack: Acknowledgment) -> Self {
        Self {
            packets: vec![ack],
            departure: ack.departure,
            arrival: ack.arrival,
        }
    }

    pub fn add(&mut self, ack: Acknowledgment) {
        if self.packets.len() < MAX_ARRIVAL_GROUP_PACKETS {
            self.packets.push(ack);
        }
        self.arrival = ack.arrival;
        if ack.departure > self.departure {
            self.departure = ack.departure;
        }
    }
}

impl fmt::Display for ArrivalGroup {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let millis = |t: Time| (t.unix_nano() as f64 / 1e6) as i64;
        f.write_str("ARRIVALGROUP:\n")?;
        writeln!(f, "\tARRIVAL:\t{}", millis(self.arrival))?;
        writeln!(f, "\tDEPARTURE:\t{}", millis(self.departure))?;
        f.write_str("\tPACKETS:\n[")?;
        for (i, pkt) in self.packets.iter().enumerate() {
            if i > 0 {
                f.write_str(" ")?;
            }
            write!(f, "{pkt}")?;
        }
        f.write_str("]\n")
    }
}
