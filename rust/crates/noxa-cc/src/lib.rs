// SPDX-FileCopyrightText: 2026 The Pion community <https://pion.ly>
// SPDX-License-Identifier: MIT

//! Common constructs used by congestion controllers. Port of
//! `internal/mediacc/cc`.

mod feedback_adapter;

use std::fmt;

pub use feedback_adapter::{
    CcFeedbackReport, Error, FEEDBACK_HISTORY_SIZE, FeedbackAdapter, Header, MetricBlock,
    PacketStatusChunk, ReportBlock, TWCC_EXTENSION_ATTRIBUTES_KEY, TransportLayerCc,
};
/// Go's `time.Time`. The arrivals of a TWCC feedback count from Go's zero
/// time, 1 January of the year 1, which Unix nanoseconds cannot hold.
pub use noxa_gocompat_time::Time;

/// Information about a packet and if and when it has been sent and received.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Acknowledgment {
    /// Either the RTP sequence number or the TWCC one.
    pub sequence_number: u16,
    pub ssrc: u32,
    pub size: i64,
    pub departure: Time,
    /// The zero time for a packet that was not reported as received.
    pub arrival: Time,
    pub ecn: u8,
}

impl fmt::Display for Acknowledgment {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let millis = |t: Time| (t.unix_nano() as f64 / 1e6) as i64;
        f.write_str("ACK:\n")?;
        writeln!(f, "\tTWCC:\t{}", self.sequence_number)?;
        writeln!(f, "\tSIZE:\t{}", self.size)?;
        writeln!(f, "\tDEPARTURE:\t{}", millis(self.departure))?;
        writeln!(f, "\tARRIVAL:\t{}", millis(self.arrival))
    }
}
