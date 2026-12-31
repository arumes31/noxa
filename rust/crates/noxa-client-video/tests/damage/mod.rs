//! What a hostile sender can do to a viewer: damaged and hostile frames through
//! [`VideoReceiver`]. Also used by the tests of `noxa-client-win32`.

use std::sync::Arc;
use std::time::{Duration, Instant};

use noxa_client_video::*;

/// Deterministic pseudo-random numbers (xorshift).
struct Random(u64);

impl Random {
    fn below(&mut self, end: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % end.max(1) as u64) as usize
    }
}

/// Eight encoded pictures with moving detail; the first is the only keyframe.
fn stream(codecs: &dyn CodecBackend, codec: VideoCodec, w: u32, h: u32) -> Vec<EncodedFrame> {
    let config = EncoderConfig {
        codec,
        width: w,
        height: h,
        fps: 30,
        bitrate: 1_000_000,
    };
    let mut encoder = codecs.encoder(&config).unwrap();
    let end = Instant::now() + Duration::from_secs(20);
    let mut frames = Vec::new();
    for step in 0..8 {
        while !encoder.ready().unwrap() {
            assert!(Instant::now() < end, "encoder input");
            std::thread::sleep(Duration::from_millis(1));
        }
        let data = (0..w * h * 3 / 2).map(|i| ((i + step * 9) % 64 * 3 + i / w % 40) as u8);
        let picture = Nv12Frame::new(w, h, encoder.matrix(), data.collect()).unwrap();
        let pts = i64::from(step) * 333_333;
        encoder.submit(&picture, pts, 333_333, step == 0).unwrap();
        let unit = loop {
            assert!(Instant::now() < end, "encoder output");
            if let Some(unit) = encoder.poll().unwrap() {
                break unit;
            }
            std::thread::sleep(Duration::from_millis(1));
        };
        assert_eq!(unit.keyframe, step == 0);
        frames.push(EncodedFrame {
            codec,
            rtp_timestamp: 0,
            data: unit.data,
            keyframe: unit.keyframe,
            captured: Instant::now(),
            width: w,
            height: h,
        });
    }
    frames
}

/// The keyframe with a claimed size of thousands of pixels each way.
fn huge(frame: &EncodedFrame) -> Vec<u8> {
    let number = |v: u32| {
        let digits = 32 - (v + 1).leading_zeros() as usize;
        format!("{:0>1$b}", v + 1, digits * 2 - 1)
    };
    let (mut bits, header): (String, &[u8]) = match frame.codec {
        VideoCodec::Vp8 => {
            // Tag (3 bytes), start code (3), then 14 bits for each side.
            let mut data = frame.data.clone();
            data[6..10].fill(0xff);
            return data;
        }
        // Baseline, level 6.2: id, frame numbers, order type 2, one reference
        // picture; blocks each way minus one; progressive, no cropping or VUI.
        VideoCodec::H264 => (
            [
                "010000100000000000111110",
                &number(0),
                &number(0),
                &number(2),
            ]
            .concat()
                + &[&number(1), "0", &number(1023), &number(1023), "11001"].concat(),
            &[0, 0, 0, 1, 0x67],
        ),
        // Main profile: one layer, id, 4:2:0, 16384x16384, no window; 8 bits.
        VideoCodec::H265 => (
            format!("00000001{:0<88}10111010", "0000000101100000")
                + &[
                    &number(0),
                    &number(1),
                    &number(16384),
                    &number(16384),
                    "01111",
                ]
                .concat(),
            &[0, 0, 0, 1, 0x42, 1],
        ),
    };
    bits.push('1');
    let mut data = header.to_vec();
    let mut zeros = 0;
    for byte in bits.as_bytes().chunks(8) {
        let byte = (0..8).fold(0u8, |v, i| v << 1 | u8::from(byte.get(i) == Some(&b'1')));
        if zeros >= 2 && byte <= 3 {
            data.push(3);
            zeros = 0;
        }
        zeros = if byte == 0 { zeros + 1 } else { 0 };
        data.push(byte);
    }
    // Before the healthy sets, then alone with the picture data.
    [&data[..], &frame.data, &data].concat()
}

fn damage(random: &mut Random, frame: &mut EncodedFrame, other: &EncodedFrame) {
    let len = frame.data.len();
    // Half of the damage goes to the headers, which decide the most.
    let area = if random.below(2) == 0 {
        len.min(48)
    } else {
        len
    };
    match random.below(10) {
        0 => frame.data.truncate(random.below(area + 1)),
        1 | 2 => {
            for _ in 0..=random.below(8) {
                frame.data[random.below(area)] ^= 1 << random.below(8);
            }
        }
        3 => {
            let at = random.below(area);
            let end = (at + random.below(64)).min(len);
            for byte in &mut frame.data[at..end] {
                *byte = random.below(256) as u8;
            }
        }
        4 => {
            let at = random.below(area);
            frame.data.drain(at..(at + random.below(64)).min(len));
        }
        5 => {
            let (at, from) = (random.below(area), random.below(other.data.len()));
            frame.data.truncate(at);
            frame.data.extend_from_slice(&other.data[from..]);
        }
        // Another picture size in mid-stream, with the wrong flags.
        6 => frame.data.clone_from(&other.data),
        7 => frame.keyframe = !frame.keyframe,
        8 => {
            frame.data = (0..random.below(400))
                .map(|_| random.below(256) as u8)
                .collect()
        }
        _ => {
            let end = frame.data.len().min(random.below(4096));
            frame.data.extend_from_within(..end);
        }
    }
}

/// Sends damaged streams for `rounds`, or for NOXA_DAMAGE_SECONDS. After every
/// round a healthy keyframe must be shown again.
pub fn attack(codecs: Arc<dyn CodecBackend>, codec: VideoCodec, rounds: u64) {
    let sizes = [(160, 120), (320, 240), (640, 176)];
    let streams = sizes.map(|(w, h)| stream(&*codecs, codec, w, h));
    let viewer = VideoReceiver::start(codecs, Box::new(|| {}), Box::new(|| {})).unwrap();
    let begin = Instant::now();
    let seconds = std::env::var("NOXA_DAMAGE_SECONDS").ok();
    let seconds = seconds
        .and_then(|s| s.parse().ok())
        .map(Duration::from_secs);
    let mut timestamp = 0;
    let mut send = |mut frame: EncodedFrame| {
        timestamp += 3000;
        frame.rtp_timestamp = timestamp;
        let done = |s: ReceiverStats| s.decoded + s.errors + s.dropped;
        let before = done(viewer.stats());
        viewer.push(frame);
        // A decoder may take a frame without any result.
        let end = Instant::now() + Duration::from_millis(8);
        while done(viewer.stats()) == before && Instant::now() < end {
            std::thread::sleep(Duration::from_micros(200));
        }
        timestamp
    };
    let (mut round, mut late) = (0, 0);
    while seconds.map_or(round < rounds, |s| begin.elapsed() < s) {
        round += 1;
        let mut random = Random(round.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
        let good = &streams[random.below(3)];
        let other = &streams[random.below(3)];
        if round % 16 == 1 {
            let data = huge(&good[0]);
            send(EncodedFrame {
                data,
                ..good[0].clone()
            });
        }
        for frame in good {
            let mut frame = frame.clone();
            if random.below(3) == 0 {
                let other = &other[random.below(8)];
                damage(&mut random, &mut frame, other);
            }
            send(frame);
        }
        // Repeated like a still picture: under full load Windows' decoder now
        // and then shows a picture only when the next one arrives.
        let mut healthy = send(good[0].clone());
        let mut sent = Instant::now();
        let end = sent + Duration::from_secs(30);
        while viewer.latest().is_none_or(|p| p.rtp_timestamp != healthy) {
            let stats = viewer.stats();
            assert!(
                Instant::now() < end,
                "{codec:?} round {round} stuck: {stats:?}"
            );
            if sent.elapsed() > Duration::from_secs(1) {
                late += 1;
                healthy = send(good[0].clone());
                sent = Instant::now();
            }
            std::thread::sleep(Duration::from_micros(200));
        }
        let shown = viewer.latest().unwrap();
        assert_eq!((shown.width, shown.height), (good[0].width, good[0].height));
    }
    let stats = viewer.stats();
    let time = begin.elapsed();
    println!("{codec:?}: {round} rounds in {time:?}, {late} pictures late: {stats:?}");
    // Windows hides much of the damage instead of reporting it.
    assert!(stats.decoded >= round, "{stats:?}");
}
