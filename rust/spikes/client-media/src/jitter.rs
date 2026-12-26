//! A minimal jitter buffer for one Opus stream: fixed playout delay, wall
//! clock playout, packets ordered by sequence number, Opus in-band FEC for a
//! single lost packet when the next one is there, Opus concealment otherwise.
//!
//! shortcut: fixed delay, no clock drift correction, no time stretching, no
//! DTX; replace with an adaptive buffer (NetEq-like) for production.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

const RATE: u64 = 48_000;
const FRAME: usize = 960; // 20 ms, what Chromium sends

#[derive(Default, Clone, Debug)]
pub struct Stats {
    pub received: u64,
    /// Arrived with a lower sequence number than one already received.
    pub out_of_order: u64,
    pub duplicate: u64,
    /// Arrived after its place had been played.
    pub late: u64,
    pub decoded: u64,
    /// Lost at playout time, rebuilt from the next packet's FEC data.
    pub fec: u64,
    /// Lost at playout time, concealed by the decoder.
    pub concealed: u64,
    /// Playout stopped because nothing arrived for 400 ms.
    pub underruns: u64,
    /// Packets thrown away to catch up after a burst.
    pub skipped: u64,
    /// Restarts after a jump in the sequence numbers.
    pub resyncs: u64,
    pub max_depth: usize,
    pub samples: u64,
}

pub struct Jitter {
    decoder: opus::Decoder,
    packets: BTreeMap<u64, Vec<u8>>,
    highest: Option<u64>,
    next: u64,
    start: Option<Instant>,
    played: u64, // samples since `start`
    late_run: u32,
    last_arrival: Instant,
    delay: Duration,
    pub stats: Stats,
}

impl Jitter {
    pub fn new(delay: Duration) -> Jitter {
        Jitter {
            decoder: opus::Decoder::new(RATE as u32, opus::Channels::Mono).expect("opus decoder"),
            packets: BTreeMap::new(),
            highest: None,
            next: 0,
            start: None,
            played: 0,
            late_run: 0,
            last_arrival: Instant::now(),
            delay,
            stats: Stats::default(),
        }
    }

    /// One decrypted Opus packet.
    pub fn push(&mut self, seq: u16, payload: Vec<u8>, now: Instant) {
        self.stats.received += 1;
        self.last_arrival = now;
        // 16-bit sequence numbers unwrapped around the highest one seen.
        let ext = match self.highest {
            None => 1 << 32 | seq as u64,
            Some(h) => (h as i64 + seq.wrapping_sub(h as u16) as i16 as i64) as u64,
        };
        if self.highest.is_some_and(|h| ext < h) {
            self.stats.out_of_order += 1;
        }
        self.highest = Some(self.highest.map_or(ext, |h| h.max(ext)));
        if self.start.is_none() {
            // First packet (or first after a pause): playout starts one delay later.
            self.start = Some(now + self.delay);
            self.played = 0;
            self.next = ext;
            self.packets.clear();
        }
        if ext < self.next {
            self.stats.late += 1;
            self.late_run += 1;
            // Only late packets: the sender's numbering jumped (the relay
            // switched to a new source). Start again with the next packet.
            if self.late_run >= 5 {
                (self.start, self.highest, self.late_run) = (None, None, 0);
                self.stats.resyncs += 1;
            }
        } else {
            self.late_run = 0;
            if self.packets.insert(ext, payload).is_some() {
                self.stats.duplicate += 1;
            }
        }
        self.stats.max_depth = self.stats.max_depth.max(self.packets.len());
    }

    /// Appends the samples that are due at `now` to `out`.
    pub fn pull(&mut self, now: Instant, out: &mut Vec<i16>) {
        let Some(start) = self.start else { return };
        if now < start {
            return;
        }
        let due = (now - start).as_micros() as u64 * RATE / 1_000_000;
        let mut pcm = [0i16; 5760];
        while self.played < due {
            // After a burst: keep the newest packets, drop the backlog.
            if self.packets.len() > 25 {
                while self.packets.len() > 3 {
                    let (seq, _) = self.packets.pop_first().unwrap();
                    self.next = seq + 1;
                    self.stats.skipped += 1;
                }
            }
            let n = if let Some(packet) = self.packets.remove(&self.next) {
                self.stats.decoded += 1;
                self.decoder.decode(&packet, &mut pcm, false).unwrap_or(0)
            } else if self.packets.is_empty() && now - self.last_arrival > Duration::from_millis(400) {
                // The sender stopped. Start again with its next packet.
                self.stats.underruns += 1;
                self.start = None;
                break;
            } else if let Some(following) = self.packets.get(&(self.next + 1)) {
                self.stats.fec += 1;
                self.decoder.decode(following, &mut pcm[..FRAME], true).unwrap_or(0)
            } else {
                self.stats.concealed += 1;
                self.decoder.decode(&[], &mut pcm[..FRAME], false).unwrap_or(0)
            };
            let n = if n == 0 { FRAME } else { n }; // a broken packet still takes its time
            out.extend_from_slice(&pcm[..n]);
            self.next += 1;
            self.played += n as u64;
            self.stats.samples += n as u64;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tone(encoder: &mut opus::Encoder, n: usize) -> Vec<u8> {
        let pcm: Vec<i16> = (0..FRAME).map(|i| ((((n * FRAME + i) as f32) * 2.0 * std::f32::consts::PI * 440.0 / 48000.0).sin() * 8000.0) as i16).collect();
        encoder.encode_vec(&pcm, 400).unwrap()
    }

    /// Loss, a swap and a duplicate: the output keeps its length and the
    /// counters say what happened.
    #[test]
    fn loss_reorder_duplicate() {
        let mut encoder = opus::Encoder::new(48000, opus::Channels::Mono, opus::Application::Voip).unwrap();
        encoder.set_inband_fec(true).unwrap();
        encoder.set_packet_loss_perc(20).unwrap();
        let mut jitter = Jitter::new(Duration::from_millis(60));
        let t0 = Instant::now();
        let at = |n: u64| t0 + Duration::from_millis(20 * n);
        let mut out = vec![];
        let packets: Vec<Vec<u8>> = (0..100).map(|n| tone(&mut encoder, n)).collect();
        for n in 0..100u64 {
            let seq = 65_500u16.wrapping_add(n as u16); // crosses the 16-bit wrap
            match n {
                10 | 50 | 51 => {} // lost: one single, one double
                20 => {}           // held back ...
                21 => {
                    jitter.push(seq, packets[21].clone(), at(n));
                    jitter.push(seq.wrapping_sub(1), packets[20].clone(), at(n)); // ... and sent after the next
                }
                30 => {
                    jitter.push(seq, packets[30].clone(), at(n));
                    jitter.push(seq, packets[30].clone(), at(n));
                }
                _ => jitter.push(seq, packets[n as usize].clone(), at(n)),
            }
            jitter.pull(at(n), &mut out);
        }
        jitter.pull(at(103), &mut out);
        let s = &jitter.stats;
        assert_eq!((s.received, s.out_of_order, s.duplicate, s.late), (98, 1, 1, 0));
        assert_eq!(s.decoded, 97);
        assert_eq!(s.fec, 2, "packet 10 and packet 51 have a successor in the buffer");
        assert_eq!(s.concealed, 1, "packet 50 has none");
        assert_eq!(out.len(), 100 * FRAME);
    }
}
