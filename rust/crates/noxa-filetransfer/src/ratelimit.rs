//! Token-bucket bandwidth limiter and quiet-hours window (port of
//! `internal/filetransfer/ratelimit.go`).

use std::sync::Mutex;
use std::time::{Duration, Instant};

use tokio::sync::watch;

/// Reports whether `hour` falls inside `[start, end)`.
///
/// Equal bounds disable the window; `start > end` wraps past midnight
/// (e.g. `22 -> 6`). Out-of-range bounds (`< 0` or `> 23`) disable the window.
#[must_use]
pub fn in_quiet_hours(hour: i32, start: i32, end: i32) -> bool {
    if start == end || !(0..=23).contains(&start) || !(0..=23).contains(&end) {
        return false;
    }
    if start < end {
        hour >= start && hour < end
    } else {
        hour >= start || hour < end
    }
}

struct BucketState {
    tokens: f64,
    last: Instant,
}

/// Paces byte flow to at most `bytes_per_sec` (unlimited when `bytes_per_sec <= 0`).
pub struct RateLimiter {
    bytes_per_sec: f64,
    burst: f64,
    state: Mutex<BucketState>,
}

impl RateLimiter {
    /// Creates a limiter for `kbps` KiB/s (`<= 0` = unlimited).
    #[must_use]
    pub fn new(kbps: i32) -> Self {
        if kbps <= 0 {
            return Self {
                bytes_per_sec: 0.0,
                burst: 0.0,
                state: Mutex::new(BucketState {
                    tokens: 0.0,
                    last: Instant::now(),
                }),
            };
        }
        let rate = f64::from(kbps) * 1024.0;
        Self {
            bytes_per_sec: rate,
            burst: rate,
            state: Mutex::new(BucketState {
                tokens: rate,
                last: Instant::now(),
            }),
        }
    }

    /// Returns whether this limiter is unlimited.
    #[must_use]
    pub fn is_unlimited(&self) -> bool {
        self.bytes_per_sec <= 0.0
    }

    /// Waits until `n` bytes are permitted (`true`) or `cancel` signals (`false`).
    pub async fn wait(&self, n: usize, cancel: &mut watch::Receiver<bool>) -> bool {
        if self.bytes_per_sec <= 0.0 || n == 0 {
            return true;
        }
        let mut remaining = n as f64;
        while remaining > 0.0 {
            if *cancel.borrow() {
                return false;
            }
            {
                let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                let now = Instant::now();
                st.tokens +=
                    now.saturating_duration_since(st.last).as_secs_f64() * self.bytes_per_sec;
                if st.tokens > self.burst {
                    st.tokens = self.burst;
                }
                st.last = now;
                if st.tokens > 0.0 {
                    let take = st.tokens.min(remaining);
                    st.tokens -= take;
                    remaining -= take;
                }
            }
            if remaining <= 0.0 {
                return true;
            }
            let secs = remaining / self.bytes_per_sec;
            let delay = Duration::from_secs_f64(secs)
                .saturating_add(Duration::from_millis(1))
                .min(Duration::from_millis(100));
            tokio::select! {
                biased;
                _ = wait_true(cancel) => return false,
                _ = tokio::time::sleep(delay) => {}
            }
        }
        true
    }
}

async fn wait_true(rx: &mut watch::Receiver<bool>) {
    let _ = rx.wait_for(|&v| v).await;
}
