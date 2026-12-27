//! Writer-preferring read-write mutex with cancellable writer waits and
//! non-blocking `try_rlock` (`context_rwmutex.go`).

use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// Lightweight cancellation predicate / token for [`ContextRwMutex::lock_with_cancel`].
#[derive(Clone, Default)]
pub struct CancelFlag {
    inner: Arc<(Mutex<bool>, Condvar)>,
}

impl CancelFlag {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        let mut canceled = self.inner.0.lock().unwrap_or_else(|e| e.into_inner());
        if !*canceled {
            *canceled = true;
            self.inner.1.notify_all();
        }
    }

    pub fn is_canceled(&self) -> bool {
        *self.inner.0.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// Error returned when a cancellable write-lock acquisition aborts before
/// acquiring the lock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LockError {
    Canceled,
    DeadlineExceeded,
}

impl std::fmt::Display for LockError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Canceled => write!(f, "context canceled"),
            Self::DeadlineExceeded => write!(f, "context deadline exceeded"),
        }
    }
}

impl std::error::Error for LockError {}

#[derive(Default)]
struct State {
    readers: usize,
    writers: usize,
    locked: bool,
}

/// Writer-preferring RWMutex with cancellable writer acquisition and
/// non-blocking `try_rlock` (`context_rwmutex.go:contextRWMutex`).
#[derive(Default)]
pub struct ContextRwMutex {
    mu: Mutex<State>,
    changed: Condvar,
}

impl ContextRwMutex {
    pub fn new() -> Self {
        Self::default()
    }

    /// Acquires an exclusive write lock without cancellation.
    pub fn lock(&self) -> ContextWriteGuard<'_> {
        let mut st = self.mu.lock().unwrap_or_else(|e| e.into_inner());
        st.writers += 1;
        while st.locked || st.readers > 0 {
            st = self.changed.wait(st).unwrap_or_else(|e| e.into_inner());
        }
        st.writers -= 1;
        st.locked = true;
        self.changed.notify_all();
        ContextWriteGuard { mutex: self }
    }

    /// Acquires an exclusive write lock, returning early if `cancel` triggers
    /// or `deadline` expires (`LockContext`).
    pub fn lock_with_cancel(
        &self,
        cancel: Option<&CancelFlag>,
        deadline: Option<Instant>,
    ) -> Result<ContextWriteGuard<'_>, LockError> {
        let mut st = self.mu.lock().unwrap_or_else(|e| e.into_inner());
        st.writers += 1;
        loop {
            if cancel.is_some_and(CancelFlag::is_canceled) {
                st.writers -= 1;
                self.changed.notify_all();
                return Err(LockError::Canceled);
            }
            if deadline.is_some_and(|d| Instant::now() >= d) {
                st.writers -= 1;
                self.changed.notify_all();
                return Err(LockError::DeadlineExceeded);
            }
            if !st.locked && st.readers == 0 {
                st.writers -= 1;
                st.locked = true;
                self.changed.notify_all();
                return Ok(ContextWriteGuard { mutex: self });
            }
            let wait = match (cancel, deadline) {
                (_, Some(d)) => d
                    .saturating_duration_since(Instant::now())
                    .min(Duration::from_millis(5)),
                (Some(_), None) => Duration::from_millis(5),
                (None, None) => {
                    st = self.changed.wait(st).unwrap_or_else(|e| e.into_inner());
                    continue;
                }
            };
            let (next, _) = self
                .changed
                .wait_timeout(st, wait)
                .unwrap_or_else(|e| e.into_inner());
            st = next;
        }
    }

    /// Acquires a shared read lock, waiting if a writer holds or awaits the lock.
    pub fn rlock(&self) -> ContextReadGuard<'_> {
        let mut st = self.mu.lock().unwrap_or_else(|e| e.into_inner());
        while st.locked || st.writers > 0 {
            st = self.changed.wait(st).unwrap_or_else(|e| e.into_inner());
        }
        st.readers += 1;
        ContextReadGuard { mutex: self }
    }

    /// Acquires a shared read lock only if no writer holds or awaits the lock
    /// (`TryRLock`). Drops realtime work while an update is pending.
    pub fn try_rlock(&self) -> Option<ContextReadGuard<'_>> {
        let mut st = self.mu.lock().unwrap_or_else(|e| e.into_inner());
        if st.locked || st.writers > 0 {
            return None;
        }
        st.readers += 1;
        Some(ContextReadGuard { mutex: self })
    }

    fn unlock(&self) {
        let mut st = self.mu.lock().unwrap_or_else(|e| e.into_inner());
        debug_assert!(st.locked, "unlock of unlocked ContextRwMutex");
        st.locked = false;
        self.changed.notify_all();
    }

    fn runlock(&self) {
        let mut st = self.mu.lock().unwrap_or_else(|e| e.into_inner());
        debug_assert!(st.readers > 0, "read unlock of unlocked ContextRwMutex");
        st.readers -= 1;
        if st.readers == 0 {
            self.changed.notify_all();
        }
    }
}

/// RAII exclusive guard for [`ContextRwMutex`].
pub struct ContextWriteGuard<'a> {
    mutex: &'a ContextRwMutex,
}

impl Drop for ContextWriteGuard<'_> {
    fn drop(&mut self) {
        self.mutex.unlock();
    }
}

/// RAII shared guard for [`ContextRwMutex`].
pub struct ContextReadGuard<'a> {
    mutex: &'a ContextRwMutex,
}

impl Drop for ContextReadGuard<'_> {
    fn drop(&mut self) {
        self.mutex.runlock();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writer_preference_and_cancel() {
        let mu = Arc::new(ContextRwMutex::new());
        let r1 = mu.rlock();
        assert!(mu.try_rlock().is_some());

        let cancel = CancelFlag::new();
        let mu2 = Arc::clone(&mu);
        let cancel2 = cancel.clone();
        let handle = std::thread::spawn(move || mu2.lock_with_cancel(Some(&cancel2), None).err());

        // Wait until writer is queued, then try_rlock must fail.
        let start = Instant::now();
        while mu.try_rlock().is_some() && start.elapsed() < Duration::from_secs(1) {
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(mu.try_rlock().is_none());

        cancel.cancel();
        assert_eq!(handle.join().unwrap(), Some(LockError::Canceled));
        // After writer cancels, readers can acquire again.
        assert!(mu.try_rlock().is_some());
        drop(r1);
        let _w = mu.lock();
    }
}
