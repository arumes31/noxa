//! Adaptive quality ladder for native H.264 screen encoding
//! (port of `internal/nativesender/ladder.go`).

use noxa_gocompat_time::Time;

use crate::MIN_BITRATE;

/// Below this bitrate the ladder steps down from 60 fps to 30 fps.
pub const FPS60_MIN_BITRATE: i64 = 4_000_000;

/// Below this bitrate the ladder steps down from >720p to 720p.
pub const FULL1080_MIN_BITRATE: i64 = 1_800_000;

/// Required bitrate headroom factor before upgrading fps or resolution.
pub const UPGRADE_HEADROOM: f64 = 1.3;

/// Sustained headroom window before upgrading fps or resolution (8 seconds).
pub const UPGRADE_HOLD_NANOS: i64 = 8_000_000_000;

/// Share of bandwidth estimate allocated to video (leaves room for RTX/audio).
pub const ESTIMATE_SHARE: f64 = 0.85;

/// One encode setting chosen by the quality [`Ladder`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Level {
    pub max_width: i64,
    pub max_height: i64,
    pub fps: i64,
    pub bitrate: i64,
}

/// Adapts the encoder to bandwidth estimates: first bitrate, then frame rate
/// (60 -> 30), then resolution (1080p -> 720p). Upgrades require sustained
/// headroom so the encoder is not reopened on noise.
#[derive(Debug, Clone)]
pub struct Ladder {
    pub top: Level,
    current: Level,
    upgrade_since: Time,
}

impl Ladder {
    /// Starts at the top level shaped for `min(initial_bitrate, top.bitrate)`.
    pub fn new(top: Level, initial_bitrate: i64) -> Self {
        let mut ladder = Self {
            top,
            current: top,
            upgrade_since: Time::default(),
        };
        ladder.current = ladder.shape(initial_bitrate.min(top.bitrate));
        ladder
    }

    /// Returns the currently active encode level.
    pub fn current(&self) -> Level {
        self.current
    }

    fn shape(&self, bitrate: i64) -> Level {
        let mut out = Level {
            max_width: self.top.max_width,
            max_height: self.top.max_height,
            fps: self.top.fps,
            bitrate,
        };
        if out.fps > 30 && bitrate < FPS60_MIN_BITRATE {
            out.fps = 30;
        }
        if out.max_height > 720 && bitrate < FULL1080_MIN_BITRATE {
            out.max_width = out.max_width.min(1280);
            out.max_height = 720;
        }
        out
    }

    /// Applies a new bandwidth estimate in bits/second. Downgrades are
    /// immediate; an upgrade of fps or resolution waits until the estimate has
    /// held enough headroom for [`UPGRADE_HOLD_NANOS`].
    pub fn update(&mut self, estimate: i64, now: Time) -> Level {
        let scaled = ((estimate as f64) * ESTIMATE_SHARE) as i64;
        let bitrate = MIN_BITRATE.max(scaled.min(self.top.bitrate));
        let want = self.shape(bitrate);
        let up = want.fps > self.current.fps || want.max_height > self.current.max_height;
        if !up {
            self.upgrade_since = Time::default();
            self.current = want;
            return want;
        }
        // Bitrate may still rise within the current shape.
        self.current.bitrate = bitrate;
        let headroom = self.shape(((bitrate as f64) / UPGRADE_HEADROOM) as i64);
        if headroom.fps <= self.current.fps && headroom.max_height <= self.current.max_height {
            self.upgrade_since = Time::default();
            return self.current;
        }
        if self.upgrade_since.is_zero() {
            self.upgrade_since = now;
        }
        if now.sub(self.upgrade_since) >= UPGRADE_HOLD_NANOS {
            self.upgrade_since = Time::default();
            self.current = want;
        }
        self.current
    }
}
