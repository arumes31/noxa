// SPDX-FileCopyrightText: 2026 The Pion community <https://pion.ly>
// SPDX-License-Identifier: MIT

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::iter;

use crate::{Acknowledgment, Time};

/// Identifies the TWCC value in the attribute collection of the Go
/// interceptors. [`FeedbackAdapter::on_sent`] takes the value itself.
pub const TWCC_EXTENSION_ATTRIBUTES_KEY: i64 = 0;

/// Retains feedback across high-bitrate packet bursts and normal RTTs, while
/// staying below half the 16-bit transport sequence space.
pub const FEEDBACK_HISTORY_SIZE: usize = 4096;

const NANOS_PER_MICROSECOND: i64 = 1_000;
const NANOS_PER_MILLISECOND: i64 = 1_000_000;
/// The packet status symbol "not received" of a TWCC feedback.
const PACKET_NOT_RECEIVED: u16 = 0;
const EXTENSION_PROFILE_ONE_BYTE: u16 = 0xBEDE;
const EXTENSION_PROFILE_TWO_BYTE: u16 = 0x1000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    MissingTwccExtension,
    InvalidFeedback,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::MissingTwccExtension => "missing transport layer cc header extension",
            Self::InvalidFeedback => "invalid feedback",
        })
    }
}

impl std::error::Error for Error {}

/// The part of an RTP header the adapter reads, as pion's `rtp.Header` has it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Header {
    pub sequence_number: u16,
    pub ssrc: u32,
    pub csrc: Vec<u32>,
    pub extension: bool,
    pub extension_profile: u16,
    /// Extension ids and payloads.
    pub extensions: Vec<(u8, Vec<u8>)>,
    pub padding_size: u8,
}

impl Header {
    /// pion's `Header.GetExtension`.
    fn extension(&self, id: u8) -> Option<&[u8]> {
        let found = self.extensions.iter().find(|(have, _)| *have == id);
        found.filter(|_| self.extension).map(|(_, p)| &p[..])
    }

    /// pion's `Header.MarshalSize`: the bytes of the header on the wire.
    fn marshal_size(&self) -> usize {
        let mut size = 12 + self.csrc.len() * 4;
        if self.extension {
            let payloads = self.extensions.iter().map(|(_, p)| p.len());
            let extensions = match self.extension_profile {
                EXTENSION_PROFILE_ONE_BYTE => payloads.map(|len| 1 + len).sum(),
                EXTENSION_PROFILE_TWO_BYTE => payloads.map(|len| 2 + len).sum(),
                _ => payloads.take(1).sum::<usize>(),
            };
            // The extensions end on a 4 byte boundary.
            size += (4 + extensions).div_ceil(4) * 4;
        }
        size
    }
}

/// One packet status chunk of a TWCC feedback.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PacketStatusChunk {
    RunLength {
        packet_status_symbol: u16,
        run_length: u16,
    },
    StatusVector {
        symbol_list: Vec<u16>,
    },
    /// A chunk of a kind the adapter does not know; the feedback is invalid.
    Unknown,
}

/// The part of a TWCC feedback packet the adapter reads.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TransportLayerCc {
    pub base_sequence_number: u16,
    pub packet_status_count: u16,
    /// In units of 64 ms.
    pub reference_time: u32,
    pub packet_chunks: Vec<PacketStatusChunk>,
    /// Receive deltas in microseconds; `None` is a missing delta.
    pub recv_deltas: Vec<Option<i64>>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MetricBlock {
    pub received: bool,
    pub ecn: u8,
    /// In units of 1/1024 s before the report timestamp.
    pub arrival_time_offset: u16,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReportBlock {
    pub media_ssrc: u32,
    pub begin_sequence: u16,
    pub metric_blocks: Vec<MetricBlock>,
}

/// The part of an RFC 8888 congestion control feedback packet the adapter reads.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CcFeedbackReport {
    pub report_timestamp: u32,
    pub report_blocks: Vec<ReportBlock>,
}

/// Converts incoming RTCP packets (TWCC and RFC 8888) into acknowledgments,
/// the common format of the congestion controllers. Go guards it with a lock
/// of its own; here the caller does, as [`Self::on_sent`] takes `&mut self`.
/// There is no `Default`: Go's zero value has no history and panics.
#[derive(Debug)]
pub struct FeedbackAdapter {
    history: FeedbackHistory,
}

impl FeedbackAdapter {
    #[allow(clippy::new_without_default)]
    pub fn new() -> Self {
        Self {
            history: FeedbackHistory::default(),
        }
    }

    /// Records that and when an outgoing packet was sent, for later mapping
    /// to acknowledgments. `twcc_extension_id` is the id of the TWCC header
    /// extension when the stream uses TWCC; as in Go, 0 counts as an id.
    pub fn on_sent(
        &mut self,
        ts: Time,
        header: &Header,
        size: i64,
        twcc_extension_id: Option<u8>,
    ) -> Result<(), Error> {
        let (sequence_number, ssrc, size) = match twcc_extension_id {
            Some(id) => {
                let Some([high, low, ..]) = header.extension(id) else {
                    return Err(Error::MissingTwccExtension);
                };
                let wire = header.marshal_size() as i64 + i64::from(header.padding_size);
                (
                    u16::from_be_bytes([*high, *low]),
                    0,
                    wire.wrapping_add(size),
                )
            }
            None => (header.sequence_number, header.ssrc, size),
        };
        self.history.add(Acknowledgment {
            sequence_number,
            ssrc,
            size,
            departure: ts,
            ..Acknowledgment::default()
        });
        Ok(())
    }

    /// Converts incoming TWCC feedback to acknowledgments.
    pub fn on_transport_cc_feedback(
        &self,
        feedback: &TransportLayerCc,
    ) -> Result<Vec<Acknowledgment>, Error> {
        let mut result = Vec::new();
        let mut index = feedback.base_sequence_number;
        let mut ref_time =
            Time::default().add(i64::from(feedback.reference_time) * 64 * NANOS_PER_MILLISECOND);
        let mut recv_deltas = feedback.recv_deltas.iter();
        let mut remaining = usize::from(feedback.packet_status_count);
        if remaining > 16384 {
            return Err(Error::InvalidFeedback);
        }
        for chunk in &feedback.packet_chunks {
            if remaining == 0 {
                break;
            }
            // Statuses beyond the reported count are not looked at.
            let symbols: Box<dyn Iterator<Item = u16>> = match chunk {
                PacketStatusChunk::RunLength {
                    packet_status_symbol,
                    run_length,
                } => Box::new(iter::repeat_n(
                    *packet_status_symbol,
                    usize::from(*run_length),
                )),
                PacketStatusChunk::StatusVector { symbol_list } => {
                    Box::new(symbol_list.iter().copied())
                }
                PacketStatusChunk::Unknown => return Err(Error::InvalidFeedback),
            };
            for symbol in symbols.take(remaining) {
                let received = symbol != PACKET_NOT_RECEIVED;
                // Delta encoding spans all received statuses, including
                // packets whose send history has expired. Eviction is not a
                // reported network loss.
                if received {
                    let Some(Some(delta)) = recv_deltas.next() else {
                        return Err(Error::InvalidFeedback);
                    };
                    ref_time = ref_time.add(delta.wrapping_mul(NANOS_PER_MICROSECOND));
                }
                if let Some(mut ack) = self.history.get(0, index) {
                    if received {
                        ack.arrival = ref_time;
                    }
                    result.push(ack);
                }
                // Transport sequence numbers wrap at 16 bits.
                index = index.wrapping_add(1);
                remaining -= 1;
            }
        }
        if remaining != 0 {
            return Err(Error::InvalidFeedback);
        }
        Ok(result)
    }

    /// Converts an incoming RFC 8888 congestion control feedback packet to
    /// acknowledgments.
    pub fn on_rfc8888_feedback(&self, feedback: &CcFeedbackReport) -> Vec<Acknowledgment> {
        let mut result = Vec::new();
        let reference_time = Time::from_unix(
            0,
            noxa_ntp::to_time(u64::from(feedback.report_timestamp) << 16),
        );
        for block in &feedback.report_blocks {
            let mut sequence_number = block.begin_sequence;
            for metric in &block.metric_blocks {
                if let Some(mut ack) = self.history.get(block.media_ssrc, sequence_number) {
                    if metric.received {
                        let delta = f64::from(metric.arrival_time_offset) / 1024.0 * 1e9;
                        ack.arrival = reference_time.add(-(delta as i64));
                        ack.ecn = metric.ecn;
                    }
                    result.push(ack);
                }
                sequence_number = sequence_number.wrapping_add(1);
            }
        }
        result
    }
}

type HistoryKey = (u32, u16);

/// The last [`FEEDBACK_HISTORY_SIZE`] packets sent, by SSRC and sequence
/// number. Sending a packet again makes it the newest.
#[derive(Debug, Default)]
struct FeedbackHistory {
    items: HashMap<HistoryKey, (u64, Acknowledgment)>,
    /// The keys by the count of additions at which they were added, oldest first.
    order: BTreeMap<u64, HistoryKey>,
    added: u64,
}

impl FeedbackHistory {
    fn get(&self, ssrc: u32, sequence_number: u16) -> Option<Acknowledgment> {
        self.items
            .get(&(ssrc, sequence_number))
            .map(|(_, ack)| *ack)
    }

    fn add(&mut self, ack: Acknowledgment) {
        let key = (ack.ssrc, ack.sequence_number);
        if let Some((replaced, _)) = self.items.insert(key, (self.added, ack)) {
            self.order.remove(&replaced);
        }
        self.order.insert(self.added, key);
        self.added += 1;
        if self.items.len() > FEEDBACK_HISTORY_SIZE
            && let Some((_, oldest)) = self.order.pop_first()
        {
            self.items.remove(&oldest);
        }
    }
}
