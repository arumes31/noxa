//! Bounded per-source / per-principal login rate limiter and KDF concurrency
//! gate (port of `internal/auth/limiter.go`).

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use noxa_gocompat_time::Time;
use sha2::{Digest, Sha256};

/// Default failed attempts before temporary lockout.
pub const DEFAULT_LOGIN_FAILURE_MAX_FAILURES: usize = 5;
/// Default temporary lockout duration (5 minutes).
pub const DEFAULT_LOGIN_FAILURE_LOCKOUT: Duration = Duration::from_secs(5 * 60);
/// Default TTL for incomplete failure streaks (5 minutes).
pub const DEFAULT_LOGIN_FAILURE_TTL: Duration = Duration::from_secs(5 * 60);
/// Default cap on retained unauthenticated caller entries.
pub const DEFAULT_LOGIN_FAILURE_MAX_ENTRIES: usize = 4096;
/// Default cap on concurrent expensive KDF verifications.
pub const DEFAULT_LOGIN_FAILURE_MAX_CONCURRENT_KDF: usize = 8;

const SOURCE_SCOPE_PREFIX: &str = "s:";

/// Clock returning a timestamp for deterministic testing or monotonic default
/// wall-clock tracking.
type ClockFn = Arc<dyn Fn() -> Time + Send + Sync>;

/// Configuration for [`LoginFailureLimiter`].
#[derive(Clone, Default)]
pub struct LoginFailureLimiterConfig {
    pub max_failures: usize,
    pub lockout_duration: Duration,
    pub failure_ttl: Duration,
    pub max_entries: usize,
    pub max_concurrent_kdf: usize,
    /// Optional clock override for deterministic tests. When `None`, the
    /// limiter uses a monotonic clock anchored at construction so backwards
    /// NTP wall-clock jumps cannot bypass lockouts.
    pub now: Option<ClockFn>,
}

/// Result of [`LoginFailureLimiter::reserve_password`].
pub enum ReserveOutcome {
    /// Reservation succeeded; caller must finish via `succeed`, `fail`, or `cancel`.
    Allowed(LoginAttempt),
    /// Refused because a scope is locked, already in flight, or table is full of in-flight entries.
    Locked,
    /// Refused solely because all global KDF slots are busy ("try again in a moment").
    Busy,
}

#[derive(Debug, Clone, Default)]
struct LoginFailureEntry {
    failures: usize,
    last_failure: Option<Time>,
    locked_until: Option<Time>,
    in_flight: bool,
    kdf_permit: Option<Weak<KdfPermit>>,
}

/// Owned global KDF concurrency slot detached from a [`LoginAttempt`].
/// Dropping the last reference releases the slot back to [`LoginFailureLimiter`].
pub struct KdfPermit {
    limiter: Arc<LoginFailureLimiter>,
    released: AtomicBool,
}

impl KdfPermit {
    fn release_locked(&self, st: &mut LimiterState) {
        if !self.released.swap(true, Ordering::AcqRel) {
            st.in_flight = st.in_flight.saturating_sub(1);
        }
    }
}

impl Drop for KdfPermit {
    fn drop(&mut self) {
        if !self.released.load(Ordering::Acquire) {
            let mut st = self.limiter.state.lock().unwrap_or_else(|e| e.into_inner());
            self.release_locked(&mut st);
        }
    }
}

impl std::fmt::Debug for KdfPermit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("KdfPermit")
            .field("released", &self.released.load(Ordering::Relaxed))
            .finish()
    }
}

struct LimiterState {
    entries: HashMap<String, LoginFailureEntry>,
    in_flight: usize,
    in_flight_entries: usize,
    last_prune: Option<Time>,
    /// Monotonic high-water clamp protecting against backwards clock steps.
    high_water: Option<Time>,
}

/// Bounded login-failure limiter with 3-tier priority eviction and global KDF
/// concurrency cap.
pub struct LoginFailureLimiter {
    max_failures: usize,
    lockout_duration: Duration,
    failure_ttl: Duration,
    max_entries: usize,
    max_concurrent_kdf: usize,
    now: ClockFn,
    state: Mutex<LimiterState>,
}

/// Atomic reservation for one authentication verification. Exactly one of
/// [`Self::succeed`], [`Self::fail`], or [`Self::cancel`] finishes it; repeated
/// calls are harmless, and dropping an unfinished attempt cancels it.
pub struct LoginAttempt {
    limiter: Option<Arc<LoginFailureLimiter>>,
    scopes: Vec<String>,
    kdf_permit: Mutex<Option<Arc<KdfPermit>>>,
    done: AtomicBool,
}

impl Drop for LoginAttempt {
    fn drop(&mut self) {
        self.cancel();
    }
}

#[derive(Clone, Copy)]
enum AttemptResult {
    Success,
    Failure,
    Cancel,
}

fn default_monotonic_clock() -> ClockFn {
    let base_wall = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or(Duration::ZERO);
    let base_sec = i64::try_from(base_wall.as_secs()).unwrap_or(i64::MAX);
    let base_nsec = i32::try_from(base_wall.subsec_nanos()).unwrap_or(0);
    let base_time = Time::from_unix(base_sec, i64::from(base_nsec));
    let base_instant = Instant::now();
    Arc::new(move || {
        let elapsed = base_instant.elapsed();
        add_duration(base_time, elapsed)
    })
}

fn add_duration(t: Time, d: Duration) -> Time {
    let nanos = i64::try_from(d.as_nanos()).unwrap_or(i64::MAX);
    t.add(nanos)
}

fn duration_to_nanos(d: Duration) -> i64 {
    i64::try_from(d.as_nanos()).unwrap_or(i64::MAX)
}

impl LoginFailureLimiter {
    /// Constructs a bounded login-failure limiter.
    #[must_use]
    pub fn new(cfg: LoginFailureLimiterConfig) -> Arc<Self> {
        let max_failures = if cfg.max_failures == 0 {
            DEFAULT_LOGIN_FAILURE_MAX_FAILURES
        } else {
            cfg.max_failures
        };
        let lockout_duration = if cfg.lockout_duration.is_zero() {
            DEFAULT_LOGIN_FAILURE_LOCKOUT
        } else {
            cfg.lockout_duration
        };
        let failure_ttl = if cfg.failure_ttl.is_zero() {
            DEFAULT_LOGIN_FAILURE_TTL
        } else {
            cfg.failure_ttl
        };
        let max_entries = if cfg.max_entries == 0 {
            DEFAULT_LOGIN_FAILURE_MAX_ENTRIES
        } else {
            cfg.max_entries
        };
        let max_concurrent_kdf = if cfg.max_concurrent_kdf == 0 {
            DEFAULT_LOGIN_FAILURE_MAX_CONCURRENT_KDF
        } else {
            cfg.max_concurrent_kdf
        };
        let now = cfg.now.unwrap_or_else(default_monotonic_clock);

        Arc::new(Self {
            max_failures,
            lockout_duration,
            failure_ttl,
            max_entries,
            max_concurrent_kdf,
            now,
            state: Mutex::new(LimiterState {
                entries: HashMap::new(),
                in_flight: 0,
                in_flight_entries: 0,
                last_prune: None,
                high_water: None,
            }),
        })
    }

    fn current_time(&self, state: &mut LimiterState) -> Time {
        let sample = (self.now)();
        // Clamp backwards clock jumps so NTP regressions cannot bypass an
        // active lockout or invalidate TTL accounting.
        let clamped = match state.high_water {
            Some(hw) if sample < hw => hw,
            _ => sample,
        };
        state.high_water = Some(clamped);
        clamped
    }

    /// Reserves per-scope slots without taking a global KDF slot (for key
    /// signature verification and challenge issuance).
    #[must_use]
    pub fn reserve_signature(self: &Arc<Self>, scopes: &[&str]) -> Option<LoginAttempt> {
        match self.reserve_inner(false, scopes) {
            ReserveOutcome::Allowed(attempt) => Some(attempt),
            ReserveOutcome::Locked | ReserveOutcome::Busy => None,
        }
    }

    /// Atomically checks scopes, reserves per-scope slots, and acquires one
    /// global KDF slot.
    #[must_use]
    pub fn reserve(self: &Arc<Self>, scopes: &[&str]) -> Option<LoginAttempt> {
        match self.reserve_inner(true, scopes) {
            ReserveOutcome::Allowed(attempt) => Some(attempt),
            ReserveOutcome::Locked | ReserveOutcome::Busy => None,
        }
    }

    /// Like [`Self::reserve`], distinguishing global KDF saturation (`Busy`)
    /// from scope lockout (`Locked`).
    #[must_use]
    pub fn reserve_password(self: &Arc<Self>, scopes: &[&str]) -> ReserveOutcome {
        self.reserve_inner(true, scopes)
    }

    fn reserve_inner(self: &Arc<Self>, kdf: bool, scopes: &[&str]) -> ReserveOutcome {
        let scopes = unique_login_scopes(scopes);
        if scopes.is_empty() {
            return ReserveOutcome::Allowed(LoginAttempt {
                limiter: None,
                scopes: Vec::new(),
                kdf_permit: Mutex::new(None),
                done: AtomicBool::new(false),
            });
        }

        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let now = self.current_time(&mut st);
        self.maybe_prune_expired(&mut st, now);
        let protected: HashSet<&str> = scopes.iter().map(String::as_str).collect();
        if !self.scopes_available(&st, &scopes, &protected, now) {
            return ReserveOutcome::Locked;
        }
        if kdf && st.in_flight >= self.max_concurrent_kdf {
            return ReserveOutcome::Busy;
        }
        let new_scopes = scopes
            .iter()
            .filter(|s| !st.entries.contains_key(s.as_str()))
            .count();
        if !self.make_room(&mut st, now, new_scopes, &protected) {
            return ReserveOutcome::Locked;
        }
        let kdf_permit = if kdf {
            st.in_flight += 1;
            Some(Arc::new(KdfPermit {
                limiter: Arc::clone(self),
                released: AtomicBool::new(false),
            }))
        } else {
            None
        };
        for scope in &scopes {
            let became_in_flight = {
                let entry = st.entries.entry(scope.clone()).or_default();
                let newly_in_flight = !entry.in_flight;
                if newly_in_flight {
                    entry.in_flight = true;
                }
                if let Some(permit) = &kdf_permit {
                    entry.kdf_permit = Some(Arc::downgrade(permit));
                }
                newly_in_flight
            };
            if became_in_flight {
                st.in_flight_entries += 1;
            }
        }
        ReserveOutcome::Allowed(LoginAttempt {
            limiter: Some(Arc::clone(self)),
            scopes,
            kdf_permit: Mutex::new(kdf_permit),
            done: AtomicBool::new(false),
        })
    }

    /// Returns a cloned [`KdfPermit`] for an currently in-flight password
    /// attempt reserved under `scope`, allowing blocking KDF work to hold the
    /// global KDF slot even if the awaiting caller cancels and drops its
    /// [`LoginAttempt`].
    #[must_use]
    pub fn kdf_permit_for_scope(&self, scope: &str) -> Option<Arc<KdfPermit>> {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.entries
            .get(scope)
            .filter(|entry| entry.in_flight)
            .and_then(|entry| entry.kdf_permit.as_ref())
            .and_then(Weak::upgrade)
    }

    /// Reports whether `scope` may attempt another login.
    #[must_use]
    pub fn allowed(&self, scope: &str) -> bool {
        if scope.is_empty() {
            return true;
        }
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let now = self.current_time(&mut st);
        self.prune_expired(&mut st, now);
        let scopes = [scope.to_owned()];
        let mut protected = HashSet::with_capacity(1);
        protected.insert(scope);
        st.in_flight < self.max_concurrent_kdf
            && self.scopes_available(&st, &scopes, &protected, now)
    }

    /// Records one failed login attempt for each scope.
    pub fn record_failure(&self, scopes: &[&str]) {
        let scopes = unique_login_scopes(scopes);
        if scopes.is_empty() {
            return;
        }
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let now = self.current_time(&mut st);
        self.prune_expired(&mut st, now);
        for scope in &scopes {
            self.record_failure_locked(&mut st, scope, now);
        }
    }

    /// Mirrors a failed verification reserved under `scope` onto `aliases` so
    /// alternating nickname and unique ID shares one budget.
    pub fn record_alias_failure(&self, scope: &str, aliases: &[&str]) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if !st.entries.get(scope).is_some_and(|e| e.in_flight) {
            return;
        }
        let now = self.current_time(&mut st);
        self.prune_expired(&mut st, now);
        for alias in unique_login_scopes(aliases) {
            if alias != scope {
                self.count_failure_locked(&mut st, &alias, now);
            }
        }
    }

    /// Clears non-in-flight failure state for `scopes`.
    pub fn clear(&self, scopes: &[&str]) {
        let scopes = unique_login_scopes(scopes);
        if scopes.is_empty() {
            return;
        }
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        for scope in &scopes {
            if st.entries.get(scope).is_some_and(|e| e.in_flight) {
                continue;
            }
            st.entries.remove(scope);
        }
    }

    /// Current entry count in the limiter table (for diagnostics and tests).
    #[must_use]
    pub fn entry_count(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entries
            .len()
    }

    fn record_failure_locked(&self, st: &mut LimiterState, scope: &str, now: Time) {
        if let Some(entry) = st.entries.get(scope)
            && entry.in_flight
        {
            return;
        }
        self.count_failure_locked(st, scope, now);
    }

    fn count_failure_locked(&self, st: &mut LimiterState, scope: &str, now: Time) {
        if !st.entries.contains_key(scope) {
            let empty = HashSet::new();
            if !self.make_room(st, now, 1, &empty) {
                return;
            }
        }
        let entry = st.entries.entry(scope.to_owned()).or_default();
        entry.failures += 1;
        entry.last_failure = Some(now);
        if entry.failures >= self.max_failures {
            entry.failures = 0;
            entry.locked_until = Some(add_duration(now, self.lockout_duration));
        }
    }

    fn scopes_available(
        &self,
        st: &LimiterState,
        scopes: &[String],
        protected: &HashSet<&str>,
        now: Time,
    ) -> bool {
        let mut new_scopes = 0usize;
        for scope in scopes {
            if let Some(entry) = st.entries.get(scope.as_str()) {
                if entry.in_flight || entry.locked_until.is_some_and(|until| until > now) {
                    return false;
                }
            } else {
                new_scopes += 1;
            }
        }
        if new_scopes == 0 {
            return true;
        }
        let protected_evictable = protected
            .iter()
            .filter(|&&s| st.entries.get(s).is_some_and(|e| !e.in_flight))
            .count();
        let evictable = st
            .entries
            .len()
            .saturating_sub(st.in_flight_entries)
            .saturating_sub(protected_evictable);
        let free = self.max_entries.saturating_sub(st.entries.len());
        free + evictable >= new_scopes
    }

    fn maybe_prune_expired(&self, st: &mut LimiterState, now: Time) {
        if st.entries.len() < self.max_entries
            && let Some(last) = st.last_prune
            && now >= last
            && now.sub(last) < 1_000_000_000
        {
            return;
        }
        self.prune_expired(st, now);
    }

    fn prune_expired(&self, st: &mut LimiterState, now: Time) {
        st.last_prune = Some(now);
        let ttl_nanos = duration_to_nanos(self.failure_ttl);
        st.entries.retain(|_, entry| {
            if entry.in_flight || entry.locked_until.is_some_and(|until| until > now) {
                return true;
            }
            let lockout_expired = entry.locked_until.is_some();
            let failure_expired = match entry.last_failure {
                None => true,
                Some(last) => last <= now && now.sub(last) >= ttl_nanos,
            };
            !(lockout_expired || failure_expired)
        });
    }

    fn make_room(
        &self,
        st: &mut LimiterState,
        now: Time,
        needed: usize,
        protected: &HashSet<&str>,
    ) -> bool {
        while st.entries.len() + needed > self.max_entries {
            let mut victim: Option<(String, u8, Time)> = None;
            for (scope, entry) in &st.entries {
                if protected.contains(scope.as_str()) || entry.in_flight {
                    continue;
                }
                let rank = eviction_rank(scope, entry, now);
                let at = if rank > 0 {
                    entry.locked_until.unwrap_or_default()
                } else {
                    entry.last_failure.unwrap_or_default()
                };
                let replace = match &victim {
                    None => true,
                    Some((v_scope, v_rank, v_time)) => {
                        rank < *v_rank
                            || (rank == *v_rank
                                && (at < *v_time || (at == *v_time && scope < v_scope)))
                    }
                };
                if replace {
                    victim = Some((scope.clone(), rank, at));
                }
            }
            let Some((scope, _, _)) = victim else {
                return false;
            };
            st.entries.remove(&scope);
        }
        true
    }
}

impl LoginAttempt {
    /// Returns a shared handle to this attempt's KDF concurrency permit so a
    /// blocking verifier task can keep the KDF slot occupied until the blocking
    /// work finishes even if this [`LoginAttempt`] is dropped early.
    #[must_use]
    pub fn kdf_permit(&self) -> Option<Arc<KdfPermit>> {
        self.kdf_permit
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Detaches ownership of this attempt's KDF concurrency permit so dropping
    /// or finishing this [`LoginAttempt`] releases only the per-scope state,
    /// leaving the global KDF slot held until the returned [`KdfPermit`] drops.
    #[must_use]
    pub fn take_kdf_permit(&self) -> Option<Arc<KdfPermit>> {
        self.kdf_permit
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
    }

    /// Releases every reserved scope after successful authentication and
    /// clears only the explicitly passed `success_scopes`.
    pub fn succeed(&self, success_scopes: &[&str]) {
        self.finish(AttemptResult::Success, unique_login_scopes(success_scopes));
    }

    /// Records the reserved scopes as a failed verification.
    pub fn fail(&self) {
        self.finish(AttemptResult::Failure, Vec::new());
    }

    /// Releases the reservation without counting a credential failure.
    pub fn cancel(&self) {
        self.finish(AttemptResult::Cancel, Vec::new());
    }

    fn finish(&self, result: AttemptResult, success_scopes: Vec<String>) {
        if self.done.swap(true, Ordering::AcqRel) {
            return;
        }
        let permit = self
            .kdf_permit
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        let Some(limiter) = &self.limiter else {
            return;
        };
        if self.scopes.is_empty() {
            return;
        }
        let mut deferred_permit: Option<Arc<KdfPermit>> = None;
        {
            let mut st = limiter.state.lock().unwrap_or_else(|e| e.into_inner());
            let now = limiter.current_time(&mut st);
            limiter.prune_expired(&mut st, now);
            let succeeded: HashSet<&str> = success_scopes.iter().map(String::as_str).collect();
            for scope in &self.scopes {
                let Some(mut entry) = st.entries.get(scope).cloned() else {
                    continue;
                };
                if !entry.in_flight {
                    continue;
                }
                entry.in_flight = false;
                entry.kdf_permit = None;
                st.in_flight_entries = st.in_flight_entries.saturating_sub(1);

                match result {
                    AttemptResult::Success => {
                        if succeeded.contains(scope.as_str())
                            || (entry.failures == 0 && entry.locked_until.is_none())
                        {
                            st.entries.remove(scope);
                        } else {
                            st.entries.insert(scope.clone(), entry);
                        }
                    }
                    AttemptResult::Failure => {
                        entry.failures += 1;
                        entry.last_failure = Some(now);
                        if entry.failures >= limiter.max_failures {
                            entry.failures = 0;
                            entry.locked_until = Some(add_duration(now, limiter.lockout_duration));
                        }
                        st.entries.insert(scope.clone(), entry);
                    }
                    AttemptResult::Cancel => {
                        if entry.failures == 0 && entry.locked_until.is_none() {
                            st.entries.remove(scope);
                        } else {
                            st.entries.insert(scope.clone(), entry);
                        }
                    }
                }
            }
            if let Some(p) = permit {
                match Arc::try_unwrap(p) {
                    Ok(inner) => inner.release_locked(&mut st),
                    Err(shared) => deferred_permit = Some(shared),
                }
            }
        }
        // Drop outside `st` lock so KdfPermit::drop cannot re-enter `limiter.state`.
        drop(deferred_permit);
    }
}

/// Returns a fixed-size SHA-256 scope key for `(source, principal)`.
/// `source` is trimmed and lowercased; `principal` is exact (case- and
/// whitespace-sensitive). Empty principals get the `"s:"` source-scope prefix.
#[must_use]
pub fn login_failure_scope(source: &str, principal: &str) -> String {
    let normalized_source = source.trim().to_lowercase();
    let mut hasher = Sha256::new();
    hasher.update(normalized_source.as_bytes());
    hasher.update([0u8]);
    hasher.update(principal.as_bytes());
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(if principal.is_empty() { 66 } else { 64 });
    if principal.is_empty() {
        hex.push_str(SOURCE_SCOPE_PREFIX);
    }
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

/// Shared account password budget scope across public transports.
#[must_use]
pub fn account_password_scope(principal: &str) -> String {
    login_failure_scope("account", principal)
}

fn eviction_rank(scope: &str, entry: &LoginFailureEntry, now: Time) -> u8 {
    if !entry.locked_until.is_some_and(|until| until > now) {
        0
    } else if scope.starts_with(SOURCE_SCOPE_PREFIX) {
        1
    } else {
        2
    }
}

fn unique_login_scopes(scopes: &[&str]) -> Vec<String> {
    let mut seen = HashSet::with_capacity(scopes.len());
    let mut out = Vec::with_capacity(scopes.len());
    for &s in scopes {
        if s.is_empty() {
            continue;
        }
        if seen.insert(s) {
            out.push(s.to_owned());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use std::sync::Barrier;

    use super::*;

    #[tokio::test]
    async fn kdf_permit_holds_slot_across_dropped_attempt_until_blocking_task_finishes() {
        let lim = LoginFailureLimiter::new(LoginFailureLimiterConfig {
            max_concurrent_kdf: 1,
            ..LoginFailureLimiterConfig::default()
        });
        let scope1 = account_password_scope("alice");
        let scope2 = account_password_scope("bob");

        let attempt = match lim.reserve_password(&[&scope1]) {
            ReserveOutcome::Allowed(a) => a,
            _ => panic!("expected allowed"),
        };
        let permit = lim
            .kdf_permit_for_scope(&scope1)
            .expect("active attempt exposes KDF permit");

        let started = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let started_bg = Arc::clone(&started);
        let release_bg = Arc::clone(&release);

        let blocking = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            started_bg.wait();
            release_bg.wait();
        });

        // Wait until the blocking KDF is definitely running, then drop LoginAttempt
        // as if the awaiting login future timed out / was cancelled.
        tokio::task::spawn_blocking(move || started.wait())
            .await
            .unwrap();
        drop(attempt);

        // The single global KDF slot must STILL be occupied while blocking work runs.
        assert!(matches!(
            lim.reserve_password(&[&scope2]),
            ReserveOutcome::Busy
        ));

        // Release the blocking verifier and wait for it to finish.
        tokio::task::spawn_blocking(move || release.wait())
            .await
            .unwrap();
        blocking.await.unwrap();

        // Now the KDF slot is free again.
        assert!(matches!(
            lim.reserve_password(&[&scope2]),
            ReserveOutcome::Allowed(_)
        ));
    }
}
