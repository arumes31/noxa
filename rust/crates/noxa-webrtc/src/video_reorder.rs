//! Bounded video RTP packet reorder buffer with adaptive RTT repair deadlines
//! (`video_reorder.go`, `peer_video_repair_rtt.go`).

use std::collections::HashMap;

use noxa_gocompat_time::Time;

use crate::rtp::{MILLISECOND, RtpCodecCapability, RtpPacket, SECOND, rtp_sequence_delta};

/// Maximum wait behind a missing RTP sequence (`video_reorder.go`).
pub const VIDEO_REORDER_WAIT: i64 = 2500 * MILLISECOND;
/// Minimum adaptive repair wait (`video_reorder.go`).
pub const VIDEO_REORDER_MIN_WAIT: i64 = 250 * MILLISECOND;
/// Repair poll interval while a gap exists (`video_reorder.go`).
pub const VIDEO_REPAIR_POLL: i64 = 20 * MILLISECOND;
/// Hard per-publication packet cap in the reorder buffer (`video_reorder.go`).
pub const VIDEO_REORDER_PACKETS: usize = 16384;
/// Hard per-publication byte cap in the reorder buffer (`video_reorder.go`).
pub const VIDEO_REORDER_BYTES: usize = 16 * 1024 * 1024;
/// Freshness window for ICE RTT measurements (`peer_video_repair_rtt.go`).
pub const VIDEO_REPAIR_RTT_FRESHNESS: i64 = 10 * SECOND;
/// Cooldown between per-peer ICE RTT queries (`peer_video_repair_rtt.go`).
pub const VIDEO_REPAIR_RTT_QUERY_INTERVAL: i64 = SECOND;

/// Computes the adaptive video repair wait duration from a measured RTT in
/// nanoseconds (`video_reorder.go`).
pub fn adaptive_video_repair_wait(rtt_ns: i64) -> i64 {
    const FEEDBACK: i64 = 200 * MILLISECOND;
    if rtt_ns <= 0 || rtt_ns >= (VIDEO_REORDER_WAIT - FEEDBACK) / 2 {
        return VIDEO_REORDER_WAIT;
    }
    (FEEDBACK + 2 * rtt_ns).max(VIDEO_REORDER_MIN_WAIT)
}

/// Entry held behind a missing sequence in [`VideoReorder`].
#[derive(Debug, Clone)]
pub struct OrderedVideoPacket {
    pub packet: RtpPacket,
    pub codec: RtpCodecCapability,
    pub at: Time,
    pub expires: Time,
}

/// Bounded RTP sequence reorder buffer for one inbound video track/layer
/// (`video_reorder.go`).
#[derive(Debug, Default)]
pub struct VideoReorder {
    seen: bool,
    next: u16,
    bytes: usize,
    pending: HashMap<u16, OrderedVideoPacket>,
    expires: Time,
    dirty: bool,
    wait: i64,
    wait_until: Time,
    epoch: u64,
}

impl VideoReorder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn pending_count(&self) -> usize {
        self.pending.len()
    }

    pub fn pending_bytes(&self) -> usize {
        self.bytes
    }

    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    pub fn next_sequence(&self) -> u16 {
        self.next
    }

    /// Returns the repair wait currently controlling new arrivals.
    pub fn repair_wait(&self, now: Time) -> i64 {
        if self.wait == 0 || now > self.wait_until {
            return VIDEO_REORDER_WAIT;
        }
        self.wait
    }

    /// Shortens deadlines of currently held packets for `epoch` when a fresh
    /// RTT measurement arrives (`video_reorder.go`).
    pub fn apply_repair_wait(&mut self, epoch: u64, wait: i64, measured_at: Time, now: Time) {
        if self.pending.is_empty()
            || self.epoch != epoch
            || !(VIDEO_REORDER_MIN_WAIT..=VIDEO_REORDER_WAIT).contains(&wait)
            || measured_at.is_zero()
            || measured_at > now
            || now.sub(measured_at) > VIDEO_REPAIR_RTT_FRESHNESS
        {
            return;
        }
        self.wait = wait;
        self.wait_until = measured_at.add(VIDEO_REPAIR_RTT_FRESHNESS);
        for entry in self.pending.values_mut() {
            let expires = entry.at.add(wait);
            if expires < entry.expires {
                entry.expires = expires;
                if !self.dirty && (self.expires.is_zero() || expires < self.expires) {
                    self.expires = expires;
                }
            }
        }
    }

    /// Returns the earliest expiration deadline among pending packets, or
    /// `Time::default()` (zero) when the buffer is empty.
    pub fn deadline(&mut self) -> Time {
        if self.dirty {
            self.expires = Time::default();
            for entry in self.pending.values() {
                if self.expires.is_zero() || entry.expires < self.expires {
                    self.expires = entry.expires;
                }
            }
            self.dirty = false;
        }
        self.expires
    }

    /// Pushes one packet with full codec capability metadata (`pushFormats`).
    pub fn push_formats<F>(
        &mut self,
        packet: &RtpPacket,
        codec: RtpCodecCapability,
        now: Time,
        mut emit: F,
    ) where
        F: FnMut(RtpPacket, RtpCodecCapability),
    {
        if !self.seen {
            self.seen = true;
            self.next = packet.header.sequence_number;
        }
        if rtp_sequence_delta(packet.header.sequence_number, self.next) < 0 {
            return;
        }
        if packet.header.sequence_number == self.next {
            self.next = self.next.wrapping_add(1);
            emit(packet.clone(), codec);
            self.flush_formats(Time::default(), false, &mut emit);
            return;
        }
        if self.pending.contains_key(&packet.header.sequence_number) {
            return;
        }
        let size = packet.marshal_size();
        if size > 65535 {
            return;
        }
        if self.pending.len() >= VIDEO_REORDER_PACKETS || self.bytes + size > VIDEO_REORDER_BYTES {
            self.flush_formats(now, true, &mut emit);
            if rtp_sequence_delta(packet.header.sequence_number, self.next) < 0 {
                return;
            }
        }
        if self.pending.is_empty() {
            self.wait = 0;
            self.wait_until = Time::default();
            self.epoch += 1;
            self.expires = now.add(VIDEO_REORDER_WAIT);
            self.dirty = false;
        }
        let expires = now.add(self.repair_wait(now));
        if !self.dirty && expires < self.expires {
            self.expires = expires;
        }
        self.pending.insert(
            packet.header.sequence_number,
            OrderedVideoPacket {
                packet: packet.clone(),
                codec,
                at: now,
                expires,
            },
        );
        self.bytes += size;
        self.flush_formats(Time::default(), false, &mut emit);
    }

    /// Flushes contiguous or expired/forced packets with full codec metadata.
    pub fn flush_formats<F>(&mut self, now: Time, force: bool, mut emit: F)
    where
        F: FnMut(RtpPacket, RtpCodecCapability),
    {
        while !self.pending.is_empty() {
            if let Some(entry) = self.pending.remove(&self.next) {
                if entry.expires == self.expires {
                    self.dirty = true;
                }
                self.bytes -= entry.packet.marshal_size();
                self.next = self.next.wrapping_add(1);
                emit(entry.packet, entry.codec);
            } else {
                if !force && now < self.deadline() {
                    return;
                }
                self.flush_gaps_formats(now, force, &mut emit);
                return;
            }
        }
        self.pending = HashMap::new();
        self.expires = Time::default();
        self.dirty = false;
        self.wait = 0;
        self.wait_until = Time::default();
    }

    fn flush_gaps_formats<F>(&mut self, now: Time, force: bool, emit: &mut F)
    where
        F: FnMut(RtpPacket, RtpCodecCapability),
    {
        let mut ordered: Vec<(u16, Time)> = self
            .pending
            .iter()
            .map(|(&seq, entry)| (seq, entry.expires))
            .collect();
        let next = self.next;
        ordered.sort_by_key(|&(seq, _)| seq.wrapping_sub(next));
        for idx in (0..ordered.len().saturating_sub(1)).rev() {
            if ordered[idx + 1].1 < ordered[idx].1 {
                ordered[idx].1 = ordered[idx + 1].1;
            }
        }
        for (seq, expires) in ordered {
            if seq != self.next && !force && now < expires {
                self.expires = expires;
                self.dirty = false;
                return;
            }
            if let Some(entry) = self.pending.remove(&seq) {
                self.bytes -= entry.packet.marshal_size();
                self.next = seq.wrapping_add(1);
                emit(entry.packet, entry.codec);
            }
        }
        self.pending = HashMap::new();
        self.expires = Time::default();
        self.dirty = false;
        self.wait = 0;
        self.wait_until = Time::default();
    }

    /// MIME-only convenience wrapper matching `videoReorder.push`.
    pub fn push<F>(&mut self, packet: &RtpPacket, mime: &str, now: Time, mut emit: F)
    where
        F: FnMut(RtpPacket, String),
    {
        let codec = RtpCodecCapability {
            mime_type: mime.to_owned(),
            ..RtpCodecCapability::default()
        };
        self.push_formats(packet, codec, now, |p, c| emit(p, c.mime_type));
    }

    /// MIME-only convenience wrapper matching `videoReorder.flush`.
    pub fn flush<F>(&mut self, now: Time, force: bool, mut emit: F)
    where
        F: FnMut(RtpPacket, String),
    {
        self.flush_formats(now, force, |p, c| emit(p, c.mime_type));
    }
}
