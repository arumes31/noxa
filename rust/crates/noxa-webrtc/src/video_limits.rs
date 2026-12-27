//! Relay video bitrate token bucket and encoded-dimension policy state
//! (`video_limits.go`).

use std::collections::HashMap;
use std::sync::{Mutex, RwLock};
use std::time::Instant;

use noxa_gocompat_time::Time;

use crate::codec::VideoBounds;
use crate::context_rwmutex::{CancelFlag, ContextRwMutex, ContextWriteGuard, LockError};
use crate::rtp::SECOND;

/// Maximum configurable per-publisher video relay bitrate limit (100 Mbps).
pub const MAX_VIDEO_BITRATE_LIMIT: i64 = 100_000_000;

/// Snapshot of the active video dimension bounds and policy revisions
/// (`video_limits.go:videoPolicy`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct VideoPolicySnapshot {
    pub bounds: VideoBounds,
    pub revision: u64,
    pub bounds_revision: u64,
}

/// Validates a bitrate ceiling and dimension bounds pair
/// (`video_limits.go:validateVideoLimits`).
pub fn validate_video_limits(bits_per_second: i64, bounds: VideoBounds) -> Result<(), String> {
    if !(0..=MAX_VIDEO_BITRATE_LIMIT).contains(&bits_per_second) {
        return Err("video bitrate limit must be between 0 and 100000000 bits/s".to_owned());
    }
    bounds.validate().map_err(str::to_owned)
}

#[derive(Debug, Clone, Copy)]
struct VideoBudget {
    tokens: f64,
    at: Time,
}

/// Thread-safe video relay policy & per-publisher token bucket (`video_limits.go`).
#[derive(Debug, Default)]
pub struct VideoLimitsState {
    policy_mu: ContextRwMutex,
    policy: RwLock<VideoPolicySnapshot>,
    bitrate_limit: RwLock<i64>,
    budgets: Mutex<HashMap<String, VideoBudget>>,
}

impl VideoLimitsState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_policy_read<R>(&self, f: impl FnOnce(VideoPolicySnapshot) -> R) -> R {
        let _g = self.policy_mu.rlock();
        let snap = *self.policy.read().unwrap_or_else(|e| e.into_inner());
        f(snap)
    }

    pub fn policy_snapshot(&self) -> VideoPolicySnapshot {
        self.with_policy_read(|snap| snap)
    }

    pub fn bitrate_limit(&self) -> i64 {
        *self.bitrate_limit.read().unwrap_or_else(|e| e.into_inner())
    }

    /// Acquires the writer-preferring video policy gate with cancellation
    /// (`voice_video_runtime.go:CommitVideoLimits`).
    pub fn lock_policy_with_cancel(
        &self,
        cancel: Option<&CancelFlag>,
        deadline: Option<Instant>,
    ) -> Result<ContextWriteGuard<'_>, LockError> {
        self.policy_mu.lock_with_cancel(cancel, deadline)
    }

    /// Replaces limits while the caller already holds [`Self::lock_policy_with_cancel`].
    pub fn set_video_limits_locked(
        &self,
        _guard: &ContextWriteGuard<'_>,
        bits_per_second: i64,
        bounds: VideoBounds,
    ) -> Result<(), String> {
        self.set_video_limits_inner(bits_per_second, Some(bounds))
    }

    fn set_video_limits_inner(
        &self,
        bits_per_second: i64,
        bounds: Option<VideoBounds>,
    ) -> Result<(), String> {
        if !(0..=MAX_VIDEO_BITRATE_LIMIT).contains(&bits_per_second) {
            return Err("video bitrate limit must be between 0 and 100000000 bits/s".to_owned());
        }
        if let Some(b) = bounds {
            b.validate().map_err(str::to_owned)?;
        }
        let mut policy = self.policy.write().unwrap_or_else(|e| e.into_inner());
        let target_bounds = bounds.unwrap_or(policy.bounds);
        let mut limit = self
            .bitrate_limit
            .write()
            .unwrap_or_else(|e| e.into_inner());
        if *limit == bits_per_second && policy.bounds == target_bounds {
            return Ok(());
        }
        policy.revision += 1;
        if policy.bounds != target_bounds {
            policy.bounds = target_bounds;
            policy.bounds_revision += 1;
        }
        if *limit != bits_per_second {
            *limit = bits_per_second;
            self.budgets
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clear();
        }
        Ok(())
    }

    /// Atomically replaces relay bitrate limit and encoded dimension bounds
    /// (`SetVideoLimits`).
    pub fn set_video_limits(
        &self,
        bits_per_second: i64,
        bounds: VideoBounds,
    ) -> Result<(), String> {
        let _g = self.policy_mu.lock();
        self.set_video_limits_inner(bits_per_second, Some(bounds))
    }

    /// Atomically replaces only the bitrate limit, keeping existing dimension
    /// bounds (`SetVideoBitrateLimit`).
    pub fn set_video_bitrate_limit(&self, bits_per_second: i64) -> Result<(), String> {
        let _g = self.policy_mu.lock();
        self.set_video_limits_inner(bits_per_second, None)
    }

    /// Removes the per-client video bitrate budget entry on peer disconnect.
    pub fn remove_client(&self, client_id: &str) {
        self.budgets
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(client_id);
    }

    /// Checks whether a video packet of `bytes` from `client_id` fits within
    /// the 1-second burst token bucket at `now` (`allowVideoPacket`).
    pub fn allow_video_packet(&self, client_id: &str, joined: bool, bytes: i64, now: Time) -> bool {
        let limit = *self.bitrate_limit.read().unwrap_or_else(|e| e.into_inner());
        if limit == 0 {
            return true;
        }
        let mut budgets = self.budgets.lock().unwrap_or_else(|e| e.into_inner());
        if !joined {
            return false;
        }
        let capacity = (limit as f64) / 8.0;
        let mut b = match budgets.get(client_id).copied() {
            Some(mut existing) => {
                if now > existing.at {
                    let secs = (now.sub(existing.at) as f64) / (SECOND as f64);
                    existing.tokens = capacity.min(existing.tokens + secs * capacity);
                    existing.at = now;
                } else if now < existing.at {
                    // Re-anchor on backwards wall-clock jump so future forward ticks refill.
                    existing.at = now;
                }
                existing
            }
            None => VideoBudget {
                tokens: capacity,
                at: now,
            },
        };
        let allowed = bytes >= 0 && (bytes as f64) <= b.tokens;
        if allowed {
            b.tokens -= bytes as f64;
        }
        budgets.insert(client_id.to_owned(), b);
        allowed
    }

    /// Executes `write` under a non-blocking policy read lock if the revision
    /// still matches (`media_delivery.go:mediaCommit`).
    /// Returns `Some(true)` if `write` ran, `Some(false)` if revision mismatched,
    /// or `None` if the policy lock was contended.
    pub fn try_with_policy_revision<F>(&self, expected_revision: u64, write: F) -> Option<bool>
    where
        F: FnOnce(),
    {
        let _policy_guard = self.policy_mu.try_rlock()?;
        let guard = self.policy.try_read().ok()?;
        if guard.revision != expected_revision {
            return Some(false);
        }
        write();
        Some(true)
    }
}
