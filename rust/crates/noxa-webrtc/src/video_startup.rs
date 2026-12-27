//! Video startup demand probing and rate-limited receiver recovery state
//! (`video_startup.go`, `video_receiver_recovery.go`).

use std::fmt;

use noxa_gocompat_time::Time;

use crate::rtp::SECOND;

/// Maximum demand returned by [`clamp_startup_demand`] (`video_startup.go`).
pub const MAX_VIDEO_STARTUP_DEMAND_BPS: i64 = 1_000_000_000;

/// Minimum interval between receiver-reset attempts per connection
/// (`video_receiver_recovery.go`).
pub const VIDEO_RECEIVER_RECOVERY_INTERVAL: i64 = 30 * SECOND;
/// Maximum allowed transceiver growth across the lifetime of a connection
/// (`video_receiver_recovery.go`).
pub const VIDEO_RECEIVER_RECOVERY_GROWTH_LIMIT: usize = 8;

/// Clamps measured watched-source demand to the integer conversion ceiling
/// (`video_startup.go:videoStartupDemand`).
pub fn clamp_startup_demand(bitrates_bps: impl IntoIterator<Item = f64>) -> i64 {
    let mut demand = 0.0f64;
    for bps in bitrates_bps {
        if bps.is_finite() && bps > 0.0 {
            demand += bps;
        }
    }
    demand.min(MAX_VIDEO_STARTUP_DEMAND_BPS as f64) as i64
}

/// Errors returned during receiver recovery validation
/// (`video_receiver_recovery.go`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReceiverRecoveryError {
    WatchUnavailable,
    NoLongerRecoverable,
    NoActiveNegotiatedOutput,
    LimitReached,
    CouldNotCreateOutput,
}

impl fmt::Display for ReceiverRecoveryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::WatchUnavailable => write!(f, "video watch request is stale or unavailable"),
            Self::NoLongerRecoverable => {
                write!(
                    f,
                    "video receiver is no longer recoverable on this connection"
                )
            }
            Self::NoActiveNegotiatedOutput => {
                write!(f, "video receiver has no active negotiated output")
            }
            Self::LimitReached => write!(f, "video receiver recovery limit reached"),
            Self::CouldNotCreateOutput => {
                write!(f, "video receiver recovery could not create output")
            }
        }
    }
}

impl std::error::Error for ReceiverRecoveryError {}

/// Per-connection rate limit and transceiver-growth budget for
/// `ResetStreamReceiver` (`video_receiver_recovery.go`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct VideoReceiverRecoveryState {
    pub last: Time,
    pub growth: usize,
}

impl VideoReceiverRecoveryState {
    pub fn new() -> Self {
        Self::default()
    }

    /// Checks whether a recovery reset is allowed at `now` and, if so, stamps
    /// `self.last = now` (`resetStreamReceiverLocked`).
    pub fn try_begin(&mut self, now: Time) -> Result<(), ReceiverRecoveryError> {
        if self.growth >= VIDEO_RECEIVER_RECOVERY_GROWTH_LIMIT
            || (!self.last.is_zero()
                && now >= self.last
                && now.sub(self.last) < VIDEO_RECEIVER_RECOVERY_INTERVAL)
        {
            return Err(ReceiverRecoveryError::LimitReached);
        }
        self.last = now;
        Ok(())
    }

    /// Accounts for any positive transceiver-count growth caused by replacement
    /// (`resetStreamReceiverLocked` defer).
    pub fn record_transceiver_growth(&mut self, before: usize, after: usize) {
        if let Some(delta) = after.checked_sub(before) {
            self.growth = self.growth.saturating_add(delta);
        }
    }
}
