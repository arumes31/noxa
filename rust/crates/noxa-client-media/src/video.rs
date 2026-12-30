//! RTP packets of one received video track to whole encrypted frames, in
//! order.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use bytes::Bytes;
use noxa_framecrypt::Codec;
use rtc::rtp::codec::h264::H264Packet;
use rtc::rtp::codec::vp8::Vp8Packet;
use rtc::rtp::packetizer::Depacketizer;

/// How long a hole may wait for its retransmission.
const MAX_WAIT: Duration = Duration::from_millis(300);
const MAX_PACKETS: usize = 4096;

struct Part {
    timestamp: u32,
    marker: bool,
    payload: Bytes,
    arrived: Instant,
}

/// One complete encrypted frame.
pub(crate) struct Frame {
    pub(crate) data: Vec<u8>,
    pub(crate) sequence: u16,
    pub(crate) timestamp: u32,
    /// A frame before this one was lost.
    pub(crate) after_loss: bool,
}

pub(crate) struct Assembler {
    codec: Codec,
    parts: BTreeMap<u64, Part>,
    highest: Option<u64>,
    /// The packet after the last frame that was handed out.
    next: Option<u64>,
    gap: bool,
}

impl Assembler {
    pub(crate) fn new(codec: Codec) -> Self {
        Self {
            codec,
            parts: BTreeMap::new(),
            highest: None,
            next: None,
            gap: false,
        }
    }

    pub(crate) fn codec(&self) -> Codec {
        self.codec
    }

    fn starts_frame(&self, payload: &[u8]) -> bool {
        if self.codec == Codec::H264 {
            // Anything but the middle or end of a fragmented NAL unit.
            payload.first().is_some_and(|b| b & 0x1f != 28)
                || payload.get(1).is_some_and(|b| b & 0x80 != 0)
        } else {
            // The S bit with partition 0.
            payload
                .first()
                .is_some_and(|b| b & 0x10 != 0 && b & 0x07 == 0)
        }
    }

    pub(crate) fn push(
        &mut self,
        sequence: u16,
        timestamp: u32,
        marker: bool,
        payload: Bytes,
        now: Instant,
    ) -> Vec<Frame> {
        let extended = match self.highest {
            None => 1 << 32 | u64::from(sequence),
            Some(h) => h.wrapping_add_signed(i64::from(sequence.wrapping_sub(h as u16) as i16)),
        };
        self.highest = Some(self.highest.map_or(extended, |h| h.max(extended)));
        if self.next.is_some_and(|n| extended < n) || self.parts.contains_key(&extended) {
            return Vec::new();
        }
        if self.parts.len() >= MAX_PACKETS {
            self.parts.clear();
            self.gap = true;
        }
        self.parts.insert(
            extended,
            Part {
                timestamp,
                marker,
                payload,
                arrived: now,
            },
        );
        self.take_frames(now)
    }

    /// The frames that are complete, or whose missing predecessors have
    /// waited long enough.
    pub(crate) fn take_frames(&mut self, now: Instant) -> Vec<Frame> {
        let mut frames = Vec::new();
        while let Some((&first, head)) = self.parts.first_key_value() {
            let in_order = self.next == Some(first) && !self.gap;
            let timestamp = head.timestamp;
            let waited = now.saturating_duration_since(head.arrived) > MAX_WAIT;
            let starts = in_order || self.starts_frame(&head.payload);
            let mut last = None;
            for (sequence, (&at, part)) in (first..).zip(&self.parts) {
                if at != sequence || part.timestamp != timestamp {
                    break;
                }
                if part.marker {
                    last = Some(at);
                    break;
                }
            }
            match last.filter(|_| starts) {
                Some(last) if in_order || self.next.is_none() || self.gap || waited => {
                    let after_loss = self.gap || (!in_order && self.next.is_some());
                    let rest = self.parts.split_off(&(last + 1));
                    let packets = std::mem::replace(&mut self.parts, rest);
                    self.next = Some(last + 1);
                    self.gap = false;
                    match self.depacketize(packets.into_values().map(|p| p.payload)) {
                        Some(data) => frames.push(Frame {
                            data,
                            sequence: last as u16,
                            timestamp,
                            after_loss,
                        }),
                        None => self.gap = true,
                    }
                }
                _ if waited => {
                    while let Some(entry) = self.parts.first_entry()
                        && entry.get().timestamp == timestamp
                    {
                        self.next = Some(entry.key() + 1);
                        entry.remove();
                    }
                    self.gap = true;
                }
                _ => break,
            }
        }
        frames
    }

    /// When [`Self::take_frames`] must run without a new packet.
    pub(crate) fn deadline(&self) -> Option<Instant> {
        let (_, head) = self.parts.first_key_value()?;
        Some(head.arrived + MAX_WAIT + Duration::from_millis(1))
    }

    fn depacketize(&self, packets: impl Iterator<Item = Bytes>) -> Option<Vec<u8>> {
        let mut frame = Vec::new();
        if self.codec == Codec::H264 {
            // Annex B with 4-byte start codes, the form the sender encrypted.
            let mut depacketizer = H264Packet::default();
            for packet in packets {
                frame.extend_from_slice(&depacketizer.depacketize(&packet).ok()?);
            }
        } else {
            for packet in packets {
                frame.extend_from_slice(&Vp8Packet::default().depacketize(&packet).ok()?);
            }
        }
        (!frame.is_empty()).then_some(frame)
    }
}

/// Whether a clear frame can be decoded without an earlier one.
pub(crate) fn is_keyframe(codec: Codec, frame: &[u8]) -> bool {
    match codec {
        Codec::H264 => frame
            .windows(4)
            .any(|w| w[..3] == [0, 0, 1] && w[3] & 0x1f == 5),
        Codec::Vp8 => frame.first().is_some_and(|b| b & 1 == 0),
        Codec::Opus => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn packet(first: bool, byte: u8) -> Bytes {
        Bytes::from(vec![if first { 0x10 } else { 0 }, byte, 0, 0])
    }

    #[test]
    fn frames_wait_for_a_missing_packet_then_report_the_loss() {
        let t0 = Instant::now();
        let mut a = Assembler::new(Codec::Vp8);
        assert!(a.push(65535, 1, false, packet(true, 1), t0).is_empty());
        let frames = a.push(0, 1, true, packet(false, 2), t0);
        assert_eq!(frames[0].data, [1, 0, 0, 2, 0, 0]);
        assert_eq!(frames[0].sequence, 0);
        assert!(!frames[0].after_loss);
        // Packet 1 is late: the frame behind it waits and stays in order.
        assert!(a.push(2, 3, true, packet(true, 4), t0).is_empty());
        let frames = a.push(1, 2, true, packet(true, 3), t0);
        assert_eq!(frames.len(), 2);
        assert!(frames.iter().all(|f| !f.after_loss));
        // Packet 3 never comes.
        assert!(a.push(4, 5, true, packet(true, 6), t0).is_empty());
        let late = a.deadline().unwrap();
        let frames = a.take_frames(late);
        assert_eq!(frames.len(), 1);
        assert!(frames[0].after_loss);
        // A duplicate of a delivered packet is ignored.
        assert!(a.push(4, 5, true, packet(true, 6), late).is_empty());
    }

    #[test]
    fn a_frame_without_its_start_is_dropped() {
        let t0 = Instant::now();
        let mut a = Assembler::new(Codec::Vp8);
        assert!(a.push(10, 1, true, packet(false, 1), t0).is_empty());
        let late = a.deadline().unwrap();
        assert!(a.take_frames(late).is_empty());
        let frames = a.push(11, 2, true, packet(true, 2), late);
        assert_eq!(frames.len(), 1);
        assert!(frames[0].after_loss);
    }
}
