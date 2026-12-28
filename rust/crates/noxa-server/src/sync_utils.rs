//! Concurrency and secret-caching primitives ported from `context_mutex.go`,
//! `verified_secrets.go`, and the sliding-window rate limiter used by speech
//! synthesis and channel subscriptions.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use aws_lc_rs::hmac;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

/// Maximum entries retained in [`VerifiedSecrets`] before clearing.
pub const VERIFIED_SECRETS_MAX: usize = 1024;

/// Cancellable async mutex matching Go's `contextMutex`: callers can bound
/// lock acquisition with a timeout or future cancellation, and the returned
/// RAII guard releases the mutex automatically on drop.
#[derive(Debug)]
pub struct ContextMutex {
    sem: std::sync::Arc<Semaphore>,
}

/// RAII guard returned by [`ContextMutex`].
#[derive(Debug)]
pub struct ContextMutexGuard {
    _permit: OwnedSemaphorePermit,
}

impl Default for ContextMutex {
    fn default() -> Self {
        Self::new()
    }
}

impl ContextMutex {
    #[must_use]
    pub fn new() -> Self {
        Self {
            sem: std::sync::Arc::new(Semaphore::new(1)),
        }
    }

    /// Acquires the mutex asynchronously until available.
    pub async fn lock(&self) -> ContextMutexGuard {
        let permit = self
            .sem
            .clone()
            .acquire_owned()
            .await
            .expect("ContextMutex semaphore is never closed");
        ContextMutexGuard { _permit: permit }
    }

    /// Attempts to acquire the mutex within `timeout`. Returns `None` on timeout.
    pub async fn lock_timeout(&self, timeout: Duration) -> Option<ContextMutexGuard> {
        let permit = tokio::time::timeout(timeout, self.sem.clone().acquire_owned())
            .await
            .ok()?
            .ok()?;
        Some(ContextMutexGuard { _permit: permit })
    }

    /// Attempts to acquire the mutex immediately without waiting.
    #[must_use]
    pub fn try_lock(&self) -> Option<ContextMutexGuard> {
        let permit = self.sem.clone().try_acquire_owned().ok()?;
        Some(ContextMutexGuard { _permit: permit })
    }
}

/// Remembers `(password_hash, secret)` pairs that already passed Argon2id so
/// reconnects/rejoins with the known-good secret do not occupy KDF slots.
/// Only successes are stored, keyed by HMAC-SHA256 under a per-process random
/// 32-byte key. Cleared when it reaches [`VERIFIED_SECRETS_MAX`].
#[derive(Debug)]
pub struct VerifiedSecrets {
    inner: Mutex<VerifiedSecretsInner>,
}

#[derive(Debug)]
struct VerifiedSecretsInner {
    key: Option<hmac::Key>,
    seen: HashSet<[u8; 32]>,
}

impl Default for VerifiedSecrets {
    fn default() -> Self {
        Self::new()
    }
}

impl VerifiedSecrets {
    #[must_use]
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(VerifiedSecretsInner {
                key: None,
                seen: HashSet::new(),
            }),
        }
    }

    fn digest_locked(
        inner: &mut VerifiedSecretsInner,
        hash: &str,
        secret: &str,
    ) -> Option<[u8; 32]> {
        let key = match inner.key.as_ref() {
            Some(k) => k,
            None => {
                let mut raw = [0u8; 32];
                if getrandom::fill(&mut raw).is_err() {
                    return None;
                }
                inner.key.insert(hmac::Key::new(hmac::HMAC_SHA256, &raw))
            }
        };
        let mut ctx = hmac::Context::with_key(key);
        ctx.update(hash.as_bytes());
        ctx.update(&[0u8]);
        ctx.update(secret.as_bytes());
        let tag = ctx.sign();
        let mut out = [0u8; 32];
        out.copy_from_slice(tag.as_ref());
        Some(out)
    }

    /// Reports whether `(hash, secret)` was previously remembered.
    pub fn known(&self, hash: &str, secret: &str) -> bool {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let Some(digest) = Self::digest_locked(&mut inner, hash, secret) else {
            return false;
        };
        inner.seen.contains(&digest)
    }

    /// Remembers a verified `(hash, secret)` pair.
    pub fn remember(&self, hash: &str, secret: &str) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let Some(digest) = Self::digest_locked(&mut inner, hash, secret) else {
            return;
        };
        if inner.seen.len() >= VERIFIED_SECRETS_MAX {
            inner.seen.clear();
        }
        inner.seen.insert(digest);
    }

    /// Returns the number of cached entries (for tests).
    pub fn len(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .seen
            .len()
    }

    /// Reports whether the cache is empty.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

const SLIDING_LIMITER_MAX_KEYS: usize = 8192;

/// Bounded per-key sliding-window rate limiter matching Go's `chatRateLimiter`
/// (used for `speechSynthRate` and subscription rate checks).
#[derive(Debug)]
pub struct SlidingRateLimiter {
    max_events: usize,
    window: Duration,
    inner: Mutex<HashMap<String, VecDeque<Instant>>>,
}

impl SlidingRateLimiter {
    #[must_use]
    pub fn new(max_events: usize, window: Duration) -> Self {
        Self {
            max_events,
            window,
            inner: Mutex::new(HashMap::new()),
        }
    }

    /// Returns `true` if `key` may perform one event at `now`.
    pub fn allow(&self, key: &str, now: Instant) -> bool {
        self.allow_with_retry(key, now).is_ok()
    }

    /// Returns `Ok(())` if `key` may perform one event at `now`, or
    /// `Err(retry_after)` indicating the remaining wait until the oldest
    /// timestamp in the sliding window expires.
    pub fn allow_with_retry(&self, key: &str, now: Instant) -> Result<(), Duration> {
        if self.max_events == 0 || self.window.is_zero() {
            return Ok(());
        }
        let mut map = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if !map.contains_key(key) && map.len() >= SLIDING_LIMITER_MAX_KEYS {
            map.retain(|_, q| {
                while q
                    .front()
                    .is_some_and(|&ts| now.saturating_duration_since(ts) >= self.window)
                {
                    q.pop_front();
                }
                !q.is_empty()
            });
            if map.len() >= SLIDING_LIMITER_MAX_KEYS {
                return Err(self.window);
            }
        }
        let queue = map.entry(key.to_owned()).or_default();
        while queue
            .front()
            .is_some_and(|&ts| now.saturating_duration_since(ts) >= self.window)
        {
            queue.pop_front();
        }
        if queue.len() >= self.max_events {
            let retry = queue
                .front()
                .map(|&oldest| {
                    self.window
                        .saturating_sub(now.saturating_duration_since(oldest))
                })
                .unwrap_or(self.window);
            return Err(retry.max(Duration::from_millis(1)));
        }
        queue.push_back(now);
        Ok(())
    }
}
