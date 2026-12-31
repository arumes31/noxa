//! Bounded RTP receive log and RTCP transport-layer NACK generator: port of
//! `internal/webrtc/nackgen`.

use std::collections::BTreeMap;
use std::fmt;
use std::time::Duration;

const UINT16_SIZE_HALF: u16 = 1 << 15;

/// Bounds one TransportLayerNack RTCP packet to fit within MTU.
pub const MAX_NACK_PAIRS: usize = 250;

/// Default receive history in packets.
pub const DEFAULT_SIZE: u16 = 512;

/// Default NACK send interval.
pub const DEFAULT_INTERVAL: Duration = Duration::from_millis(100);

/// Error returned when a generator is configured with an invalid receive log size.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InvalidSizeError;

impl fmt::Display for InvalidSizeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("nackgen: size must be a power of two between 64 and 32768")
    }
}

impl std::error::Error for InvalidSizeError {}

/// Returns whether `size` is a power of two between 64 and 32768 inclusive.
#[must_use]
pub const fn valid_size(size: u16) -> bool {
    size >= 64 && (size & (size - 1)) == 0
}

/// RTCP feedback declaration from stream negotiation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RtcpFeedback {
    pub feedback_type: String,
    pub parameter: String,
}

/// Returns whether a stream advertises generic transport-layer NACK feedback.
#[must_use]
pub fn stream_supports_nack(feedback: &[RtcpFeedback]) -> bool {
    feedback
        .iter()
        .any(|fb| fb.feedback_type == "nack" && fb.parameter.is_empty())
}

/// One RFC 4585 generic NACK pair (16-bit base sequence number + 16-bit mask).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NackPair {
    pub packet_id: u16,
    pub lost_packets: u16,
}

impl NackPair {
    /// Expands this pair into the exact sequence numbers it requests.
    #[must_use]
    pub fn packet_list(self) -> Vec<u16> {
        let mut out = Vec::with_capacity(17);
        out.push(self.packet_id);
        for bit in 0u16..16 {
            if self.lost_packets & (1u16 << bit) != 0 {
                out.push(self.packet_id.wrapping_add(bit + 1));
            }
        }
        out
    }
}

/// Packs a slice of missing RTP sequence numbers into RFC 4585 [`NackPair`]s
/// identically to Pion's `rtcp.NackPairsFromSequenceNumbers`.
#[must_use]
pub fn nack_pairs_from_sequence_numbers(sequence_numbers: &[u16]) -> Vec<NackPair> {
    let Some(&first) = sequence_numbers.first() else {
        return Vec::new();
    };
    let mut current = NackPair {
        packet_id: first,
        lost_packets: 0,
    };
    let mut nacks = Vec::new();
    for &seq in &sequence_numbers[1..] {
        let diff = seq.wrapping_sub(current.packet_id);
        if diff == 0 {
            continue;
        }
        if diff > 16 {
            nacks.push(current);
            current = NackPair {
                packet_id: seq,
                lost_packets: 0,
            };
            continue;
        }
        current.lost_packets |= 1u16 << (diff - 1);
    }
    nacks.push(current);
    nacks
}

/// Transport-layer NACK RTCP payload produced by [`Generator::collect`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TransportLayerNack {
    pub sender_ssrc: u32,
    pub media_ssrc: u32,
    pub nacks: Vec<NackPair>,
}

/// Bounded ring-buffer receive log for one RTP SSRC.
#[derive(Clone, Debug)]
pub struct ReceiveLog {
    packets: Vec<u64>,
    size: u16,
    end: u16,
    started: bool,
    last_consecutive: u16,
}

impl ReceiveLog {
    /// Creates a receive log of `size` slots (must satisfy [`valid_size`]).
    pub fn new(size: u16) -> Result<Self, InvalidSizeError> {
        if !valid_size(size) {
            return Err(InvalidSizeError);
        }
        Ok(Self {
            packets: vec![0u64; usize::from(size) / 64],
            size,
            end: 0,
            started: false,
            last_consecutive: 0,
        })
    }

    /// Records arrival of RTP sequence number `seq`.
    pub fn add(&mut self, seq: u16) {
        if !self.started {
            self.set_received(seq);
            self.end = seq;
            self.started = true;
            self.last_consecutive = seq;
            return;
        }
        let diff = seq.wrapping_sub(self.end);
        if diff == 0 {
            return;
        }
        if diff < UINT16_SIZE_HALF {
            // Clear slots between end and seq. Past size slots the ring wraps,
            // so a larger jump clears the whole ring once instead of slot by slot.
            if diff > self.size {
                self.packets.fill(0);
            } else {
                let mut i = self.end.wrapping_add(1);
                while i != seq {
                    self.del_received(i);
                    i = i.wrapping_add(1);
                }
            }
            self.end = seq;
            if self.last_consecutive.wrapping_add(1) == seq {
                self.last_consecutive = seq;
            } else if seq.wrapping_sub(self.last_consecutive) > self.size {
                self.last_consecutive = seq.wrapping_sub(self.size);
                self.fix_last_consecutive();
            }
        } else if self.last_consecutive.wrapping_add(1) == seq {
            self.last_consecutive = seq;
            self.fix_last_consecutive();
        }
        self.set_received(seq);
    }

    /// Writes all currently missing sequence numbers into `out` in RTP order.
    pub fn missing_seq_numbers(&self, out: &mut Vec<u16>) {
        out.clear();
        let until = self.end;
        if until.wrapping_sub(self.last_consecutive) >= UINT16_SIZE_HALF {
            return;
        }
        let mut i = self.last_consecutive.wrapping_add(1);
        let stop = until.wrapping_add(1);
        while i != stop {
            if !self.get_received(i) {
                out.push(i);
            }
            i = i.wrapping_add(1);
        }
    }

    fn set_received(&mut self, seq: u16) {
        let pos = usize::from(seq % self.size);
        self.packets[pos / 64] |= 1u64 << (pos % 64);
    }

    fn del_received(&mut self, seq: u16) {
        let pos = usize::from(seq % self.size);
        self.packets[pos / 64] &= !(1u64 << (pos % 64));
    }

    fn get_received(&self, seq: u16) -> bool {
        let pos = usize::from(seq % self.size);
        self.packets[pos / 64] & (1u64 << (pos % 64)) != 0
    }

    fn fix_last_consecutive(&mut self) {
        let mut i = self.last_consecutive.wrapping_add(1);
        let stop = self.end.wrapping_add(1);
        while i != stop && self.get_received(i) {
            i = i.wrapping_add(1);
        }
        self.last_consecutive = i.wrapping_sub(1);
    }
}

#[derive(Clone, Debug)]
struct NackRing {
    counts: Vec<u8>,
    seqs: Vec<u16>,
}

/// Configuration for [`Generator`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Config {
    pub size: u16,
    pub max_nacks_per_packet: u16,
    pub interval: Duration,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            size: DEFAULT_SIZE,
            max_nacks_per_packet: 0,
            interval: DEFAULT_INTERVAL,
        }
    }
}

/// Generates transport-layer NACKs for missing RTP sequence numbers across
/// bound remote streams, with linear-time retry pruning per tick.
#[derive(Clone, Debug)]
pub struct Generator {
    size: u16,
    max_nacks_per_packet: u16,
    interval: Duration,
    receive_logs: BTreeMap<u32, ReceiveLog>,
    nack_count_logs: BTreeMap<u32, NackRing>,
    missing_buf: Vec<u16>,
    filtered_buf: Vec<u16>,
}

impl Generator {
    /// Builds a generator from `config`, rejecting invalid receive-log sizes.
    pub fn new(config: Config) -> Result<Self, InvalidSizeError> {
        if !valid_size(config.size) {
            return Err(InvalidSizeError);
        }
        let cap = usize::from(config.size);
        Ok(Self {
            size: config.size,
            max_nacks_per_packet: config.max_nacks_per_packet,
            interval: config.interval,
            receive_logs: BTreeMap::new(),
            nack_count_logs: BTreeMap::new(),
            missing_buf: Vec::with_capacity(cap),
            filtered_buf: Vec::with_capacity(cap),
        })
    }

    #[must_use]
    pub const fn size(&self) -> u16 {
        self.size
    }

    #[must_use]
    pub const fn max_nacks_per_packet(&self) -> u16 {
        self.max_nacks_per_packet
    }

    #[must_use]
    pub const fn interval(&self) -> Duration {
        self.interval
    }

    /// Registers a remote stream if `feedback` includes generic NACK.
    pub fn bind_remote_stream(&mut self, ssrc: u32, feedback: &[RtcpFeedback]) -> bool {
        if !stream_supports_nack(feedback) {
            return false;
        }
        let log = ReceiveLog::new(self.size).expect("validated size");
        self.receive_logs.insert(ssrc, log);
        true
    }

    /// Drops the stream's receive and retry state.
    pub fn unbind_remote_stream(&mut self, ssrc: u32) {
        self.receive_logs.remove(&ssrc);
        self.nack_count_logs.remove(&ssrc);
    }

    /// Records a received RTP sequence number for a bound stream.
    pub fn record_seq(&mut self, ssrc: u32, seq: u16) {
        if let Some(log) = self.receive_logs.get_mut(&ssrc) {
            log.add(seq);
        }
    }

    /// Returns the retry count currently tracked for `(ssrc, seq)`, if any.
    #[must_use]
    pub fn retry_count(&self, ssrc: u32, seq: u16) -> Option<u8> {
        let ring = self.nack_count_logs.get(&ssrc)?;
        let idx = usize::from(seq & (self.size - 1));
        (ring.seqs[idx] == seq && ring.counts[idx] > 0).then_some(ring.counts[idx])
    }

    /// Builds the [`TransportLayerNack`]s for all missing packets, sorted by
    /// `media_ssrc`, each with at most [`MAX_NACK_PAIRS`] pairs. Work is linear in each stream's missing packets.
    pub fn collect(&mut self, sender_ssrc: u32) -> Vec<TransportLayerNack> {
        let mut to_send = Vec::new();
        let mask = self.size - 1;
        for (&ssrc, log) in &self.receive_logs {
            log.missing_seq_numbers(&mut self.missing_buf);
            if self.missing_buf.is_empty() {
                self.nack_count_logs.remove(&ssrc);
                continue;
            }
            let requested: &[u16] = if self.max_nacks_per_packet > 0 {
                let ring = self
                    .nack_count_logs
                    .entry(ssrc)
                    .or_insert_with(|| NackRing {
                        counts: vec![0u8; usize::from(self.size)],
                        seqs: vec![0u16; usize::from(self.size)],
                    });
                self.filtered_buf.clear();
                for &seq in &self.missing_buf {
                    let idx = usize::from(seq & mask);
                    let n = if ring.seqs[idx] == seq {
                        u16::from(ring.counts[idx])
                    } else {
                        ring.seqs[idx] = seq;
                        ring.counts[idx] = 0;
                        0
                    };
                    if n < self.max_nacks_per_packet {
                        self.filtered_buf.push(seq);
                    }
                    if n < 255 {
                        ring.counts[idx] = (n + 1) as u8;
                    }
                }
                if self.filtered_buf.is_empty() {
                    continue;
                }
                &self.filtered_buf
            } else {
                &self.missing_buf
            };
            // Everything counted above must really be asked for.
            let pairs = nack_pairs_from_sequence_numbers(requested);
            to_send.extend(
                pairs
                    .chunks(MAX_NACK_PAIRS)
                    .map(|nacks| TransportLayerNack {
                        sender_ssrc,
                        media_ssrc: ssrc,
                        nacks: nacks.to_vec(),
                    }),
            );
        }
        to_send
    }
}
