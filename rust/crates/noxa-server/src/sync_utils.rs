//! Concurrency and secret-caching primitives ported from `context_mutex.go`,
//! `verified_secrets.go`, and the sliding-window rate limiter used by speech
//! synthesis and channel subscriptions.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Mutex;
use std::task::{Context, Poll, Waker};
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

    /// Takes a place in the waiting line now; the returned future waits for its
    /// turn. Whoever asks later gets the mutex later, so locks that protect the
    /// order of writes can be given back before the wait.
    pub fn queue(&self) -> impl Future<Output = ContextMutexGuard> + Send + use<> {
        // Unconstrained: a used-up task budget would skip the place in the line.
        let mut turn = Box::pin(tokio::task::unconstrained(self.sem.clone().acquire_owned()));
        let first = turn.as_mut().poll(&mut Context::from_waker(Waker::noop()));
        async move {
            let permit = match first {
                Poll::Ready(permit) => permit,
                Poll::Pending => turn.await,
            };
            ContextMutexGuard {
                _permit: permit.expect("ContextMutex semaphore is never closed"),
            }
        }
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

    #[must_use]
    pub fn max_events(&self) -> usize {
        self.max_events
    }

    /// Returns `true` if `key` may perform one event at `now`.
    pub fn allow(&self, key: &str, now: Instant) -> bool {
        self.allow_with_retry(key, now).is_ok()
    }

    /// Returns `Ok(())` if `key` may perform one event at `now`, or
    /// `Err(retry_after)` indicating the remaining wait until the oldest
    /// timestamp in the sliding window expires.
    pub fn allow_with_retry(&self, key: &str, now: Instant) -> Result<(), Duration> {
        self.allow_limit_with_retry(key, now, self.max_events)
    }

    /// Returns `true` if `key` may perform one event at `now` under an explicit
    /// dynamic `limit` (e.g. scaled by encrypted voice recipients).
    pub fn allow_limit(&self, key: &str, now: Instant, limit: usize) -> bool {
        self.allow_limit_with_retry(key, now, limit).is_ok()
    }

    /// Checks whether `key` is within `limit` in the current window and returns
    /// `Ok(())` or `Err(retry_after)`.
    pub fn allow_limit_with_retry(
        &self,
        key: &str,
        now: Instant,
        limit: usize,
    ) -> Result<(), Duration> {
        if limit == 0 || self.window.is_zero() {
            return Ok(());
        }
        let mut map = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if !map.contains_key(key) && map.len() >= SLIDING_LIMITER_MAX_KEYS {
            Self::prune_map(&mut map, now, self.window);
            if map.len() >= SLIDING_LIMITER_MAX_KEYS {
                return Err(self.window);
            }
        }
        let queue = map.entry(key.to_owned()).or_default();
        Self::prune_queue(queue, now, self.window);
        if queue.len() >= limit {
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

    /// Like [`Self::allow`], except when the key table is already at capacity
    /// for a brand-new key it skips tracking rather than failing closed
    /// server-wide (matching Go's `allowOrSkip` for secondary per-target caps).
    pub fn allow_or_skip(&self, key: &str, now: Instant) -> bool {
        if self.max_events == 0 || self.window.is_zero() {
            return true;
        }
        let mut map = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if !map.contains_key(key) && map.len() >= SLIDING_LIMITER_MAX_KEYS {
            Self::prune_map(&mut map, now, self.window);
            if map.len() >= SLIDING_LIMITER_MAX_KEYS {
                return true;
            }
        }
        let queue = map.entry(key.to_owned()).or_default();
        Self::prune_queue(queue, now, self.window);
        if queue.len() >= self.max_events {
            return false;
        }
        queue.push_back(now);
        true
    }

    /// Refunds the most recent event recorded for `key` (used when a paired
    /// account or secondary limiter rejects after the primary limiter passed).
    pub fn refund(&self, key: &str, now: Instant) {
        if self.window.is_zero() {
            return;
        }
        let mut map = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let Some(queue) = map.get_mut(key) else {
            return;
        };
        Self::prune_queue(queue, now, self.window);
        queue.pop_back();
        if queue.is_empty() {
            map.remove(key);
        }
    }

    fn prune_queue(queue: &mut VecDeque<Instant>, now: Instant, window: Duration) {
        while queue
            .front()
            .is_some_and(|&ts| now.saturating_duration_since(ts) >= window)
        {
            queue.pop_front();
        }
    }

    fn prune_map(map: &mut HashMap<String, VecDeque<Instant>>, now: Instant, window: Duration) {
        map.retain(|_, q| {
            Self::prune_queue(q, now, window);
            !q.is_empty()
        });
    }
}
