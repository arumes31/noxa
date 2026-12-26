//! The relay's policy for receiver-initiated keyframe requests (PLI/FIR) on a
//! single shared publisher encoder. Port of `internal/mediacc/keyframe`.
//! Times are Unix nanoseconds and durations are nanoseconds, as in `noxa-ntp`.

const MILLISECOND: i64 = 1_000_000;
const SECOND: i64 = 1000 * MILLISECOND;

/// The queued-media delay above which a receiver cannot receive a new
/// keyframe promptly: it would wait behind that backlog.
pub const BACKLOG_LIMIT: i64 = 250 * MILLISECOND;
/// While its backlog persists, one receiver may force a publisher keyframe
/// at most this often, doubling up to [`MAX_BACKLOGGED_INTERVAL`].
pub const MIN_BACKLOGGED_INTERVAL: i64 = 2 * SECOND;
pub const MAX_BACKLOGGED_INTERVAL: i64 = 16 * SECOND;

/// Decides whether one receiver's own keyframe request may reach the
/// publisher. Every forwarded request makes the single upload encode an IDR
/// for all receivers; a receiver whose path cannot currently carry the stream
/// would otherwise force one every coalescing window (1 s). Such requests are
/// deferred while that receiver's relay backlog persists, with an
/// exponentially growing allowance so it still recovers a picture, and
/// forwarded at once when it can receive the keyframe. Browsers repeat
/// keyframe requests while they wait, so a deferred request is retried by the
/// receiver itself. The default value is ready to use.
#[derive(Debug, Default)]
pub struct FeedbackGate {
    /// When a request was last forwarded; `None` before the first one.
    last: Option<i64>,
    interval: i64,
    deferred: u64,
}

impl FeedbackGate {
    /// Reports whether a receiver request arriving at `now`, with the given
    /// relay backlog for that receiver, may be forwarded to the publisher.
    pub fn allow(&mut self, now: i64, backlog: i64) -> bool {
        if backlog <= BACKLOG_LIMIT {
            self.interval = 0;
            self.last = Some(now);
            return true;
        }
        // Go's `Time.Sub` stops at the largest and smallest duration.
        let waited = self.last.map(|last| now.saturating_sub(last));
        let restarted = self.interval == 0;
        if restarted {
            self.interval = MIN_BACKLOGGED_INTERVAL;
        }
        if waited.is_none_or(|waited| waited >= self.interval) {
            if !restarted {
                self.interval = (2 * self.interval).min(MAX_BACKLOGGED_INTERVAL);
            }
            self.last = Some(now);
            return true;
        }
        self.deferred += 1;
        false
    }

    /// How many requests were held back.
    pub fn deferred(&self) -> u64 {
        self.deferred
    }
}
