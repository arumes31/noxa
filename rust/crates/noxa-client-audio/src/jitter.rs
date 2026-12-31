//! Adaptive jitter buffer for one remote Opus stream. It decides what to play
//! next; the mixer owns the decoder and the time stretching.
//!
//! The delay follows the network: every packet's transit time (arrival minus
//! RTP time) is compared with the fastest recent one, and playout waits long
//! enough for almost all of them.

use std::collections::{BTreeMap, VecDeque};
use std::time::Instant;

/// Opus packets above this size are not valid voice packets.
const MAX_PACKET_BYTES: usize = 4000;
/// Transit times kept (5 s of 20 ms packets).
const WINDOW: usize = 250;
const MIN_TARGET_MS: f64 = 40.0;
const MAX_TARGET_MS: f64 = 400.0;
const START_TARGET_MS: f64 = 60.0;
/// Buffered packets above this are a burst after a stall; skip ahead.
const MAX_PACKETS: usize = 50;
/// Concealed 20 ms frames in a row before plain silence.
const MAX_CONCEALED: u32 = 5;
/// The same while the sender's DTX is active (comfort noise, about 1.2 s).
const MAX_COMFORT: u32 = 60;
/// Silent frames after which the next packet starts a new measurement.
const PAUSE_FRAMES: u32 = 25;
/// Late packets in a row that mean the sender's numbering jumped back.
const MAX_LATE: u32 = 10;
/// A jump of this many sequence numbers is a new stream, not a loss.
const MAX_SEQUENCE_JUMP: i64 = 500;
/// More delay than the buffer could absorb: the network stalled or the
/// sender's clock jumped. Measuring starts over.
const MAX_TRANSIT_JUMP_MS: f64 = 500.0;

/// What the decoder must produce next.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Playout {
    Decode(Vec<u8>),
    /// Rebuild a lost frame of `samples` from the packet after it.
    Recover {
        next: Vec<u8>,
        samples: usize,
    },
    Conceal(usize),
    Silence(usize),
}

/// Time correction to apply to the packet just decoded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Adjust {
    Keep,
    Shrink { force: bool },
    Grow,
}

/// Receive counters and delays of one source.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct JitterStats {
    pub received: u64,
    /// Arrived after its place had been played.
    pub late: u64,
    /// Lost, rebuilt from forward error correction data.
    pub recovered: u64,
    /// Frames the decoder had to invent.
    pub concealed: u64,
    /// Thrown away to catch up after a burst.
    pub skipped: u64,
    pub delay_ms: f64,
    pub target_ms: f64,
}

struct Packet {
    timestamp: i64,
    samples: usize,
    payload: Vec<u8>,
}

pub(crate) struct JitterBuffer {
    epoch: Instant,
    packets: BTreeMap<i64, Packet>,
    /// Highest sequence number and its timestamp, unwrapped.
    highest: Option<(i64, i64)>,
    /// Sequence number and timestamp to play next.
    expected: Option<(i64, i64)>,
    /// Timestamp of the packet decoded last.
    playing: i64,
    transits: VecDeque<f64>,
    fastest: f64,
    target: f64,
    delay: f64,
    /// Frames in a row without a decoded packet.
    starved: u32,
    comfort: bool,
    late_run: u32,
    stats: JitterStats,
}

/// Samples per channel at 48 kHz in an Opus packet (RFC 6716, section 3).
pub(crate) fn packet_samples(packet: &[u8]) -> Option<usize> {
    let toc = *packet.first()?;
    let config = toc >> 3;
    let frame = match config {
        0..12 => [480, 960, 1920, 2880][usize::from(config % 4)],
        12..16 => [480, 960][usize::from(config % 2)],
        _ => [120, 240, 480, 960][usize::from(config % 4)],
    };
    let count = match toc & 3 {
        0 => 1,
        1 | 2 => 2,
        _ => usize::from(packet.get(1)? & 0x3f),
    };
    let samples = frame * count;
    (samples > 0 && samples <= 5760).then_some(samples)
}

impl JitterBuffer {
    pub(crate) fn new(now: Instant) -> Self {
        Self {
            epoch: now,
            packets: BTreeMap::new(),
            highest: None,
            expected: None,
            playing: 0,
            transits: VecDeque::new(),
            fastest: 0.0,
            target: START_TARGET_MS,
            delay: 0.0,
            starved: 0,
            comfort: false,
            late_run: 0,
            stats: JitterStats::default(),
        }
    }

    pub(crate) fn stats(&self) -> JitterStats {
        JitterStats {
            delay_ms: self.delay,
            target_ms: self.target,
            ..self.stats
        }
    }

    fn millis(&self, now: Instant) -> f64 {
        now.saturating_duration_since(self.epoch).as_secs_f64() * 1000.0
    }

    /// Forgets the stream's position but keeps the learned delay.
    fn restart(&mut self) {
        self.packets.clear();
        self.highest = None;
        self.expected = None;
        self.transits.clear();
        self.late_run = 0;
    }

    /// Adds one decrypted packet. Invalid packets are dropped.
    pub(crate) fn push(&mut self, sequence: u16, timestamp: u32, payload: &[u8], now: Instant) {
        let Some(samples) = packet_samples(payload) else {
            return;
        };
        if payload.len() > MAX_PACKET_BYTES {
            return;
        }
        self.stats.received += 1;
        let limit = if self.comfort {
            MAX_COMFORT
        } else {
            MAX_CONCEALED
        };
        if self.packets.is_empty() && self.starved > limit + PAUSE_FRAMES {
            self.restart();
        }
        let mut position = self.unwrap(sequence, timestamp);
        let transit = self.millis(now) - position.1 as f64 / 48.0;
        if let Some((highest, _)) = self.highest
            && ((position.0 - highest).abs() > MAX_SEQUENCE_JUMP
                || (!self.transits.is_empty()
                    && (transit - self.fastest).abs() > MAX_TRANSIT_JUMP_MS))
        {
            self.restart();
            position = self.unwrap(sequence, timestamp);
        }
        let (sequence, timestamp) = position;

        self.transits
            .push_back(self.millis(now) - timestamp as f64 / 48.0);
        if self.transits.len() > WINDOW {
            self.transits.pop_front();
        }
        self.measure();

        if self.highest.is_none_or(|(highest, _)| sequence > highest) {
            self.highest = Some((sequence, timestamp));
        }
        if self.expected.is_some_and(|(next, _)| sequence < next) {
            self.stats.late += 1;
            self.late_run += 1;
            if self.late_run >= MAX_LATE {
                self.restart();
            }
            return;
        }
        self.late_run = 0;
        self.packets.insert(
            sequence,
            Packet {
                timestamp,
                samples,
                payload: payload.to_vec(),
            },
        );
        if self.packets.len() > MAX_PACKETS {
            let keep = (self.target / 20.0) as usize + 1;
            while self.packets.len() > keep {
                self.packets.pop_first();
                self.stats.skipped += 1;
            }
            self.expected = self
                .packets
                .first_key_value()
                .map(|(s, p)| (*s, p.timestamp));
        }
    }

    fn unwrap(&self, sequence: u16, timestamp: u32) -> (i64, i64) {
        match self.highest {
            None => (i64::from(sequence), i64::from(timestamp)),
            Some((s, t)) => (
                s + i64::from(sequence.wrapping_sub(s as u16) as i16),
                t + i64::from(timestamp.wrapping_sub(t as u32) as i32),
            ),
        }
    }

    /// Updates the target delay from the recent transit times: at once when
    /// the network gets worse, over a few seconds when it gets better.
    fn measure(&mut self) {
        let mut sorted: Vec<f64> = self.transits.iter().copied().collect();
        sorted.sort_by(f64::total_cmp);
        self.fastest = sorted[0];
        let slowest = sorted[(sorted.len() - 1) * 97 / 100];
        let wanted = (slowest - self.fastest + 30.0).clamp(MIN_TARGET_MS, MAX_TARGET_MS);
        // A few packets say nothing about the network yet.
        if wanted > self.target {
            self.target = wanted;
        } else if self.transits.len() >= 50 {
            self.target += (wanted - self.target) * 0.01;
        }
    }

    /// Takes the next step. Call it when the previous one is played out.
    pub(crate) fn next(&mut self, now: Instant) -> Playout {
        let Some((&sequence, first)) = self.packets.first_key_value() else {
            return self.starve();
        };
        let (timestamp, samples) = (first.timestamp, first.samples);
        let due = self.fastest + timestamp as f64 / 48.0 + self.target;
        let Some((next, time)) = self.expected else {
            if self.millis(now) < due {
                return Playout::Silence(480);
            }
            return self.play(sequence);
        };
        // Lost packets whose time was already filled while starving are over:
        // what is left before this packet's timestamp is all that is missing.
        let left = (timestamp - time).max(0) + samples as i64 - 1;
        let next = next.max(sequence - left / samples as i64);
        if sequence == next {
            // In order. The sender may have paused (DTX): wait for its time.
            if timestamp > time && self.millis(now) < due {
                return self.starve();
            }
            return self.play(sequence);
        }
        // `next` is missing and its time is up.
        if self.starved >= MAX_CONCEALED {
            self.expected = Some((sequence, time));
            return self.starve();
        }
        self.expected = Some((next + 1, time + samples as i64));
        self.starved += 1;
        if sequence == next + 1 {
            self.stats.recovered += 1;
            return Playout::Recover {
                next: self.packets[&sequence].payload.clone(),
                samples,
            };
        }
        self.stats.concealed += 1;
        Playout::Conceal(samples)
    }

    fn play(&mut self, sequence: i64) -> Playout {
        let Some(packet) = self.packets.remove(&sequence) else {
            return Playout::Silence(480);
        };
        self.expected = Some((sequence + 1, packet.timestamp + packet.samples as i64));
        self.playing = packet.timestamp;
        self.starved = 0;
        // libopus sends at most two bytes per frame while DTX is active.
        self.comfort = packet.payload.len() <= 2;
        Playout::Decode(packet.payload)
    }

    /// Nothing to play: conceal for a while without giving up the missing
    /// packet, which may only be late, then stay silent.
    fn starve(&mut self) -> Playout {
        let Some((_, time)) = &mut self.expected else {
            return Playout::Silence(480);
        };
        *time += 960;
        self.starved = self.starved.saturating_add(1);
        if self.comfort && self.starved <= MAX_COMFORT {
            return Playout::Conceal(960);
        }
        if !self.comfort && self.starved <= MAX_CONCEALED {
            self.stats.concealed += 1;
            return Playout::Conceal(960);
        }
        Playout::Silence(960)
    }

    /// Compares the delay of the packet just decoded with the target.
    pub(crate) fn adjust(&mut self, now: Instant) -> Adjust {
        self.delay = self.millis(now) - self.playing as f64 / 48.0 - self.fastest;
        let excess = self.delay - self.target;
        if excess > 20.0 {
            Adjust::Shrink {
                force: excess > 100.0,
            }
        } else if excess < -20.0 {
            Adjust::Grow
        } else {
            Adjust::Keep
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    /// A valid 20 ms CELT packet carrying a marker byte.
    fn packet(marker: u8) -> Vec<u8> {
        vec![0xF8, marker, 0, 0]
    }

    struct Run {
        jitter: JitterBuffer,
        start: Instant,
        clock: f64,
        played: Vec<Playout>,
    }

    impl Run {
        fn new() -> Self {
            let start = Instant::now();
            Self {
                jitter: JitterBuffer::new(start),
                start,
                clock: 0.0,
                played: Vec::new(),
            }
        }

        fn at(&self, ms: f64) -> Instant {
            self.start + Duration::from_secs_f64(ms / 1000.0)
        }

        /// Plays in real time up to `ms`, applying time corrections of 5 ms.
        fn play_until(&mut self, ms: f64) {
            while self.clock < ms {
                let now = self.at(self.clock);
                let step = self.jitter.next(now);
                let samples = match &step {
                    Playout::Decode(p) => packet_samples(p).unwrap(),
                    Playout::Recover { samples, .. }
                    | Playout::Conceal(samples)
                    | Playout::Silence(samples) => *samples,
                };
                self.clock += samples as f64 / 48.0;
                if matches!(step, Playout::Decode(_)) {
                    match self.jitter.adjust(now) {
                        Adjust::Keep => {}
                        Adjust::Shrink { .. } => self.clock -= 5.0,
                        Adjust::Grow => self.clock += 5.0,
                    }
                }
                self.played.push(step);
            }
        }

        fn push(&mut self, n: u32, arrival: f64) {
            self.play_until(arrival);
            let now = self.at(arrival);
            // Both counters wrap during the test.
            self.jitter.push(
                65_500u16.wrapping_add(n as u16),
                (u32::MAX - 9600).wrapping_add(n * 960),
                &packet(n as u8),
                now,
            );
        }

        fn markers(&self) -> Vec<u8> {
            self.played
                .iter()
                .filter_map(|p| match p {
                    Playout::Decode(p) => p.get(1).copied(),
                    _ => None,
                })
                .collect()
        }
    }

    #[test]
    fn packet_length_comes_from_the_header() {
        assert_eq!(packet_samples(&[0xF8]), Some(960)); // CELT 20 ms
        assert_eq!(packet_samples(&[0x08 | 1]), Some(1920)); // SILK 20 ms, twice
        assert_eq!(packet_samples(&[0x78]), Some(960)); // hybrid 20 ms
        assert_eq!(packet_samples(&[0xFB, 3]), Some(2880));
        assert_eq!(packet_samples(&[0xFB]), None);
        assert_eq!(packet_samples(&[0xFB, 63]), None, "longer than 120 ms");
        assert_eq!(packet_samples(&[]), None);
    }

    #[test]
    fn plays_everything_in_order_across_the_wrap() {
        let mut run = Run::new();
        for n in 0..200 {
            run.push(n, f64::from(n) * 20.0);
        }
        run.play_until(4060.0);
        assert_eq!(run.markers(), (0..200).collect::<Vec<u8>>());
        let stats = run.jitter.stats();
        assert_eq!((stats.late, stats.recovered, stats.concealed), (0, 0, 0));
        assert!(stats.target_ms < 50.0, "quiet network, sinking to 40");
    }

    #[test]
    fn single_losses_are_recovered_and_double_losses_concealed() {
        let mut run = Run::new();
        for n in (0..100).filter(|n| ![20, 50, 51].contains(n)) {
            // 30 and 31 swap places.
            let arrival = if n == 30 { 31.5 } else { f64::from(n) };
            if n == 31 {
                continue;
            }
            run.push(n, if n == 30 { 620.0 } else { arrival * 20.0 });
            if n == 30 {
                run.jitter.push(
                    65_500u16.wrapping_add(31),
                    (u32::MAX - 9600).wrapping_add(31 * 960),
                    &packet(31),
                    run.at(620.0),
                );
            }
        }
        run.play_until(2050.0);
        let stats = run.jitter.stats();
        assert_eq!(stats.recovered, 2);
        assert_eq!(stats.concealed, 1);
        let expected: Vec<u8> = (0..100).filter(|n| ![20, 50, 51].contains(n)).collect();
        assert_eq!(run.markers(), expected);
    }

    #[test]
    fn a_loss_that_ran_the_buffer_dry_is_concealed_once() {
        for lost in 1..=3u32 {
            let mut run = Run::new();
            for n in 0..50 {
                run.push(n, f64::from(n) * 20.0);
            }
            let next = 50 + lost;
            // The packet after the gap is late too, so all is filled by then.
            let arrival = f64::from(next) * 20.0 + 75.0;
            run.play_until(arrival);
            let before = run.played.len();
            run.push(next, arrival);
            run.play_until(arrival + 20.0);
            assert_eq!(
                run.played[before..].first(),
                Some(&Playout::Decode(packet(next as u8))),
                "{lost} lost"
            );
            let filled = run
                .played
                .iter()
                .filter(|p| matches!(p, Playout::Conceal(_)));
            assert!(filled.count() as u32 >= lost);
            assert_eq!(run.jitter.stats().recovered, 0);
        }
    }

    #[test]
    fn a_partly_filled_gap_is_completed_from_the_next_packet() {
        let mut run = Run::new();
        for n in 0..50 {
            run.push(n, f64::from(n) * 20.0);
        }
        // Lose 50 and 51. Packet 52 comes when only 50 has been filled.
        while run.jitter.starved == 0 {
            run.play_until(run.clock + 1.0);
        }
        run.push(52, run.clock);
        run.play_until(run.clock + 60.0);
        let end: Vec<_> = run
            .played
            .iter()
            .skip_while(|p| !matches!(p, Playout::Conceal(_)))
            .take(3)
            .collect();
        assert!(
            matches!(
                end[..],
                [
                    Playout::Conceal(960),
                    Playout::Recover { .. },
                    Playout::Decode(_)
                ]
            ),
            "{end:?}"
        );
    }

    #[test]
    fn delay_grows_with_jitter_and_shrinks_back() {
        let mut run = Run::new();
        // Every fifth packet is 90 ms late, together with those behind it.
        for n in 0..500u32 {
            let late = if n % 5 == 0 {
                90.0
            } else {
                f64::from(90 - 20 * (n % 5))
            };
            run.push(n, f64::from(n) * 20.0 + late.max(0.0));
        }
        let rough = run.jitter.stats();
        assert!((110.0..135.0).contains(&rough.target_ms), "{rough:?}");
        assert!((rough.delay_ms - rough.target_ms).abs() < 30.0, "{rough:?}");
        let concealed = rough.concealed;
        assert!(concealed <= 6, "only while learning: {concealed}");
        for n in 500..1500 {
            run.push(n, f64::from(n) * 20.0);
        }
        let calm = run.jitter.stats();
        assert_eq!(calm.concealed, concealed);
        assert!(calm.target_ms < 45.0 && calm.delay_ms < 70.0, "{calm:?}");
    }

    #[test]
    fn dtx_pause_is_comfort_noise_and_not_loss() {
        let mut run = Run::new();
        for n in 0..10 {
            run.push(n, f64::from(n) * 20.0);
        }
        let mut send = |sequence: u32, frame: u32, payload: &[u8]| {
            let ms = f64::from(frame) * 20.0;
            run.play_until(ms);
            let now = run.at(ms);
            run.jitter.push(
                65_500u16.wrapping_add(sequence as u16),
                (u32::MAX - 9600).wrapping_add(frame * 960),
                payload,
                now,
            );
        };
        send(10, 10, &[0xF8]);
        send(11, 30, &[0xF8]);
        send(12, 50, &packet(99));
        run.play_until(1100.0);
        assert_eq!(
            run.jitter.stats().concealed as u32,
            1,
            "only the running end"
        );
        assert!(
            run.played[8..]
                .iter()
                .filter(|p| matches!(p, Playout::Silence(_)))
                .count()
                == 0
        );
        assert_eq!(run.markers().last(), Some(&99));
    }

    #[test]
    fn long_pause_restarts_without_a_burst_of_corrections() {
        let mut run = Run::new();
        for n in 0..50 {
            run.push(n, f64::from(n) * 20.0);
        }
        // The microphone was reopened: RTP time stood still for 5 seconds.
        for n in 50..100 {
            run.push(n, f64::from(n) * 20.0 + 5000.0);
        }
        run.play_until(7060.0);
        assert_eq!(run.markers(), (0..100).collect::<Vec<u8>>());
        let stats = run.jitter.stats();
        assert!(stats.delay_ms < 90.0, "{stats:?}");
        assert_eq!(stats.late, 0);
    }

    #[test]
    fn a_burst_after_a_stall_skips_ahead() {
        let mut run = Run::new();
        for n in 0..50 {
            run.push(n, f64::from(n) * 20.0);
        }
        for n in 50..150 {
            run.push(n, 3000.0);
        }
        assert!(run.jitter.packets.len() <= MAX_PACKETS);
        assert!(run.jitter.stats().skipped > 40);
        run.play_until(5000.0);
        assert_eq!(run.markers().last(), Some(&149));
    }

    #[test]
    fn a_new_numbering_is_followed() {
        for sequence in [30_000u16, 65_300] {
            let mut run = Run::new();
            for n in 0..50 {
                run.push(n, f64::from(n) * 20.0);
            }
            for n in 0..50u32 {
                let ms = 1000.0 + f64::from(n) * 20.0;
                run.play_until(ms);
                let now = run.at(ms);
                run.jitter.push(
                    sequence.wrapping_add(n as u16),
                    5_000 + n * 960,
                    &packet(200),
                    now,
                );
            }
            run.play_until(2100.0);
            let heard = run.markers().iter().filter(|m| **m == 200).count();
            assert!(heard >= 35, "{sequence}: {heard}");
        }
    }

    #[test]
    fn invalid_packets_are_ignored() {
        let mut run = Run::new();
        let now = run.start;
        run.jitter.push(1, 0, &[], now);
        run.jitter.push(1, 0, &[0xFB, 0], now);
        run.jitter
            .push(1, 0, &vec![0xF8; MAX_PACKET_BYTES + 1], now);
        assert_eq!(run.jitter.stats().received, 0);
    }
}
