//! One received video stream: RTP packets to whole encrypted frames, then
//! (in main.rs) decrypt, then software decode to RGB.
//!
//! shortcut: frames go out in order; a frame that stays incomplete for 300 ms
//! is dropped and the stream waits for a keyframe. No frame timing, no
//! reference tracking; production needs a real video jitter buffer.

use bytes::Bytes;
use rtc::rtp::codec::h264::H264Packet;
use rtc::rtp::codec::vp8::Vp8Packet;
use rtc::rtp::packetizer::Depacketizer;
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

struct Part {
    timestamp: u32,
    marker: bool,
    payload: Bytes,
    arrived: Instant,
}

pub struct Assembler {
    h264: bool,
    parts: BTreeMap<u64, Part>,
    highest: Option<u64>,
    /// Sequence number after the last packet of the last frame handed out.
    next: Option<u64>,
    gap: bool,
    pub dropped_incomplete: u64,
    pub duplicate_packets: u64,
}

impl Assembler {
    pub fn new(h264: bool) -> Assembler {
        Assembler { h264, parts: BTreeMap::new(), highest: None, next: None, gap: false, dropped_incomplete: 0, duplicate_packets: 0 }
    }

    /// True when this payload starts a frame.
    fn starts_frame(&self, payload: &[u8]) -> bool {
        if self.h264 {
            // Anything but the middle or end of a fragmented NAL.
            payload.first().is_some_and(|b| b & 0x1f != 28) || payload.get(1).is_some_and(|b| b & 0x80 != 0)
        } else {
            payload.first().is_some_and(|b| b & 0x10 != 0 && b & 0x07 == 0) // S bit, partition 0
        }
    }

    /// Adds one RTP packet. Returns the frames that became complete, in
    /// order, each with "a frame before it was lost".
    pub fn push(&mut self, seq: u16, timestamp: u32, marker: bool, payload: Bytes, now: Instant) -> Vec<(Vec<u8>, bool)> {
        let ext = match self.highest {
            None => 1 << 32 | seq as u64,
            Some(h) => (h as i64 + seq.wrapping_sub(h as u16) as i16 as i64) as u64,
        };
        self.highest = Some(self.highest.map_or(ext, |h| h.max(ext)));
        if self.next.is_some_and(|n| ext < n) || self.parts.contains_key(&ext) {
            self.duplicate_packets += 1; // a retransmission that was not needed
            return vec![];
        }
        self.parts.insert(ext, Part { timestamp, marker, payload, arrived: now });
        let mut frames = vec![];
        loop {
            let Some((&first, head)) = self.parts.first_key_value() else { break };
            let in_order = self.next == Some(first) && !self.gap;
            let timestamp = head.timestamp;
            // The packets of the oldest frame, as far as they are contiguous.
            let mut last = None;
            let mut seq = first;
            while let Some(part) = self.parts.get(&seq) {
                if part.timestamp != timestamp {
                    break;
                }
                if part.marker {
                    last = Some(seq);
                    break;
                }
                seq += 1;
            }
            let complete = last.is_some() && (in_order || self.starts_frame(&head.payload));
            let waited = now - head.arrived > Duration::from_millis(300);
            if complete && (in_order || self.next.is_none() || self.gap || waited) {
                let last = last.unwrap();
                let lost_before = self.gap || (!in_order && self.next.is_some());
                let packets: Vec<Bytes> = (first..=last).map(|s| self.parts.remove(&s).unwrap().payload).collect();
                self.next = Some(last + 1);
                self.gap = false;
                if let Some(frame) = self.depacketize(&packets) {
                    frames.push((frame, lost_before));
                }
            } else if waited {
                // Give up on this frame: drop its packets; the next frame reports the loss.
                let stale: Vec<u64> = self.parts.iter().take_while(|(_, p)| p.timestamp == timestamp).map(|(s, _)| *s).collect();
                for s in &stale {
                    self.parts.remove(s);
                }
                self.next = stale.last().map(|s| s + 1);
                self.gap = true;
                self.dropped_incomplete += 1;
            } else {
                break;
            }
        }
        frames
    }

    fn depacketize(&self, packets: &[Bytes]) -> Option<Vec<u8>> {
        let mut frame = vec![];
        if self.h264 {
            // Annex-B with 4-byte start codes, the form the sender authenticated.
            let mut depacketizer = H264Packet::default();
            for p in packets {
                frame.extend_from_slice(&depacketizer.depacketize(p).ok()?);
            }
        } else {
            for p in packets {
                frame.extend_from_slice(&Vp8Packet::default().depacketize(p).ok()?);
            }
        }
        (!frame.is_empty()).then_some(frame)
    }
}

/// I420 to RGB (BT.601 limited range), for the PNG.
pub fn i420_to_rgb(i420: &[u8], width: usize, height: usize) -> Vec<u8> {
    let (cw, ch) = (width.div_ceil(2), height.div_ceil(2));
    let (y_plane, rest) = i420.split_at(width * height);
    let (u_plane, v_plane) = rest.split_at(cw * ch);
    let mut rgb = Vec::with_capacity(width * height * 3);
    for row in 0..height {
        for col in 0..width {
            let y = y_plane[row * width + col] as f32 - 16.0;
            let u = u_plane[(row / 2) * cw + col / 2] as f32 - 128.0;
            let v = v_plane[(row / 2) * cw + col / 2] as f32 - 128.0;
            let px = |x: f32| x.clamp(0.0, 255.0) as u8;
            rgb.extend_from_slice(&[px(1.164 * y + 1.596 * v), px(1.164 * y - 0.392 * u - 0.813 * v), px(1.164 * y + 2.017 * u)]);
        }
    }
    rgb
}

pub fn write_png(path: &str, rgb: &[u8], width: u32, height: u32) -> std::io::Result<()> {
    let mut encoder = png::Encoder::new(std::io::BufWriter::new(std::fs::File::create(path)?), width, height);
    encoder.set_color(png::ColorType::Rgb);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.write_header()?.write_image_data(rgb)?;
    Ok(())
}
