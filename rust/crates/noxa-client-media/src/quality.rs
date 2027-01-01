//! Makes a running capture follow the bandwidth estimate: first less bitrate,
//! then 30 instead of 60 fps, then 720p instead of 1080p. It goes up again only
//! after some seconds of headroom (`client/native_share.go`: `start`,
//! `onEstimate`, `applyLimits`).

use std::time::Instant;

use noxa_client::desktop::NativeCaptureSession;
use noxa_gocompat_time::Time;
use noxa_nativesender::Ladder;

pub use noxa_nativesender::{Level, next_audio_timestamp};

use crate::peer::START_BITRATE;

/// The quality of one published camera or screen.
pub struct VideoQuality {
    ladder: Ladder,
    level: Level,
    estimate: Option<i64>,
    start: Instant,
}

impl VideoQuality {
    /// `top` is what the user asked for, inside the limits of the server.
    pub fn new(top: Level, now: Instant) -> Self {
        let ladder = Ladder::new(top, START_BITRATE);
        Self {
            level: ladder.current(),
            ladder,
            estimate: None,
            start: now,
        }
    }

    /// What a capture is opened with, also when it is opened again.
    pub fn level(&self) -> Level {
        self.level
    }

    /// The line is too slow for the size or the frames that were asked for.
    pub fn reduced(&self) -> bool {
        let (now, top) = (self.level, self.ladder.top);
        self.estimate.is_some()
            && (now.fps < top.fps
                || now.max_width < top.max_width
                || now.max_height < top.max_height)
    }

    /// Takes the `bits_per_second` of a `TargetBitrate` event. Loss is already
    /// part of it.
    pub fn estimate(
        &mut self,
        bits_per_second: i64,
        now: Instant,
        session: Option<&dyn NativeCaptureSession>,
    ) {
        self.estimate = Some(bits_per_second);
        self.tick(now, session);
    }

    /// Call it about once a second: the event comes only when the estimate
    /// changes, and going up needs time to pass.
    pub fn tick(&mut self, now: Instant, session: Option<&dyn NativeCaptureSession>) {
        let Some(estimate) = self.estimate else {
            return;
        };
        let nanos = now.saturating_duration_since(self.start).as_nanos();
        let now = Time::from_unix(0, 0).add(i64::try_from(nanos).unwrap_or(i64::MAX));
        let level = self.ladder.update(estimate, now);
        self.apply(level, session);
    }

    fn apply(&mut self, level: Level, session: Option<&dyn NativeCaptureSession>) {
        // During the upgrade delay the ladder can still return a previous size.
        let top = self.ladder.top;
        let level = Level {
            max_width: level.max_width.min(top.max_width),
            max_height: level.max_height.min(top.max_height),
            fps: level.fps.min(top.fps),
            bitrate: level.bitrate.min(top.bitrate),
        };
        let before = std::mem::replace(&mut self.level, level);
        let Some(session) = session else { return };
        session.set_bitrate(level.bitrate);
        session.set_fps(level.fps as i32);
        // A new size opens the encoder again.
        if (level.max_width, level.max_height) != (before.max_width, before.max_height) {
            session.set_max_size(level.max_width as i32, level.max_height as i32);
        }
    }

    /// The server or the user changed the limits: `top` is the new best level.
    pub fn set_top(&mut self, top: Level, session: Option<&dyn NativeCaptureSession>) {
        self.ladder.top = top;
        self.apply(self.level, session);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::time::Duration;

    use noxa_client::desktop::{CaptureStats, EncoderInfo, OverlayImage, Scene};

    use super::*;

    #[derive(Debug, PartialEq)]
    enum Call {
        Bitrate(i64),
        Fps(i32),
        Size(i32, i32),
    }
    use Call::{Bitrate, Fps, Size};

    #[derive(Default)]
    struct Capture(Mutex<Vec<Call>>);

    impl Capture {
        fn calls(&self) -> Vec<Call> {
            std::mem::take(&mut self.0.lock().unwrap())
        }
        fn note(&self, call: Call) {
            self.0.lock().unwrap().push(call);
        }
    }

    impl NativeCaptureSession for Capture {
        fn request_keyframe(&self) {}
        fn set_paused(&self, _: bool) {}
        fn set_fps(&self, fps: i32) {
            self.note(Fps(fps));
        }
        fn set_bitrate(&self, bitrate: i64) {
            self.note(Bitrate(bitrate));
        }
        fn set_max_size(&self, w: i32, h: i32) {
            self.note(Size(w, h));
        }
        fn set_scene(&self, _: Scene, _: Vec<OverlayImage>) {}
        fn info(&self) -> EncoderInfo {
            EncoderInfo::default()
        }
        fn stats(&self) -> CaptureStats {
            CaptureStats::default()
        }
        fn close(&self) {}
    }

    const TOP: Level = Level {
        max_width: 1920,
        max_height: 1080,
        fps: 60,
        bitrate: 8_000_000,
    };

    /// The sequence of `TestLadderStepsBitrateThenFPSThenResolution`.
    #[test]
    fn a_slower_line_takes_bitrate_then_frames_then_size() {
        let (now, capture) = (Instant::now(), Capture::default());
        let mut quality = VideoQuality::new(TOP, now);
        assert_eq!(
            (quality.level().fps, quality.level().bitrate),
            (30, 2_500_000)
        );
        quality.tick(now, Some(&capture));
        assert_eq!(capture.calls(), [], "there is no estimate yet");
        // The first estimate of a connection keeps the full size.
        quality.estimate(START_BITRATE, now, Some(&capture));
        assert_eq!(capture.calls(), [Bitrate(2_125_000), Fps(30)]);

        quality.estimate(20_000_000, now, Some(&capture));
        let later = now + Duration::from_secs(8);
        quality.tick(later, Some(&capture));
        assert_eq!(quality.level(), TOP);
        capture.calls();

        let mut step = |bits| {
            quality.estimate(bits, later, Some(&capture));
            capture.calls()
        };
        assert_eq!(step(7_000_000), [Bitrate(5_950_000), Fps(60)]);
        assert_eq!(step(3_000_000), [Bitrate(2_550_000), Fps(30)]);
        assert_eq!(
            step(1_500_000),
            [Bitrate(1_275_000), Fps(30), Size(1280, 720)]
        );
        assert_eq!(step(100_000), [Bitrate(300_000), Fps(30)]);
    }

    /// The sequence of `TestLadderUpgradeNeedsSustainedHeadroom`, with one
    /// estimate that stays the same: no further event comes then.
    #[test]
    fn it_goes_up_after_eight_seconds_of_headroom() {
        let (start, capture) = (Instant::now(), Capture::default());
        let at = |seconds| start + Duration::from_secs(seconds);
        let mut quality = VideoQuality::new(TOP, start);
        assert!(!quality.reduced(), "nothing is known yet");
        quality.estimate(1_000_000, start, Some(&capture));
        assert_eq!(quality.level().max_height, 720);
        assert!(quality.reduced());
        // Just enough for 1080p is no headroom.
        quality.estimate(2_200_000, start, Some(&capture));
        quality.tick(at(20), Some(&capture));
        assert_eq!(quality.level().max_height, 720);

        quality.estimate(3_500_000, at(20), Some(&capture));
        quality.tick(at(27), Some(&capture));
        assert_eq!(quality.level().max_height, 720);
        capture.calls();
        quality.tick(at(28), Some(&capture));
        assert_eq!(
            capture.calls(),
            [Bitrate(2_975_000), Fps(30), Size(1920, 1080)]
        );

        // A dip starts the wait again.
        quality.estimate(20_000_000, at(28), Some(&capture));
        quality.estimate(3_000_000, at(35), Some(&capture));
        quality.estimate(20_000_000, at(36), Some(&capture));
        quality.tick(at(43), Some(&capture));
        assert_eq!(quality.level().fps, 30);
        quality.tick(at(44), Some(&capture));
        assert_eq!(quality.level().fps, 60);
        assert!(!quality.reduced());
    }

    #[test]
    fn narrower_limits_hold_during_an_upgrade_wait() {
        let start = Instant::now();
        let mut quality = VideoQuality::new(TOP, start);
        quality.estimate(1_000_000, start, None);
        quality.estimate(20_000_000, start, None);
        quality.set_top(
            Level {
                max_width: 640,
                max_height: 360,
                ..TOP
            },
            None,
        );
        quality.tick(start + Duration::from_secs(1), None);
        assert!(quality.level().max_width <= 640 && quality.level().max_height <= 360);
    }

    #[test]
    fn it_never_exceeds_the_request_or_the_limits() {
        let (now, capture) = (Instant::now(), Capture::default());
        let top = Level {
            max_width: 1280,
            max_height: 720,
            fps: 30,
            bitrate: 2_500_000,
        };
        let mut quality = VideoQuality::new(top, now);
        quality.estimate(50_000_000, now, None);
        assert_eq!(quality.level(), top);
        let small = Level {
            max_width: 640,
            max_height: 360,
            bitrate: 150_000,
            ..top
        };
        quality.set_top(small, Some(&capture));
        assert_eq!(capture.calls(), [Bitrate(150_000), Fps(30), Size(640, 360)]);
        quality.tick(now, Some(&capture));
        assert_eq!(quality.level(), small);
        // The limits are gone: back to what the user asked for.
        quality.set_top(top, Some(&capture));
        quality.tick(now, Some(&capture));
        assert_eq!(quality.level().bitrate, top.bitrate);
    }
}
