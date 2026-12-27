//! Per-IP WebSocket attempt rate limiting and open-connection capping
//! (port of `admission` in `internal/web/web.go`).

use std::collections::HashMap;
use std::net::{IpAddr, Ipv6Addr};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Idle entries older than 10 minutes are evicted on periodic sweeps.
pub const LIMITER_IDLE_TTL: Duration = Duration::from_secs(10 * 60);

/// Maximum tracked IP/prefix buckets.
pub const MAX_ADMISSION_ENTRIES: usize = 16_384;

/// Groups IPv6 sources by `/64` so a single host cannot rotate through its
/// routed prefix for fresh buckets. IPv4-mapped IPv6 addresses are unmapped.
#[must_use]
pub fn admission_key(ip: IpAddr) -> IpAddr {
    let ip = unmap_ip(ip);
    match ip {
        IpAddr::V4(v4) => IpAddr::V4(v4),
        IpAddr::V6(v6) => {
            let bits = u128::from(v6) & !0xffff_ffff_ffff_ffffu128;
            IpAddr::V6(Ipv6Addr::from(bits))
        }
    }
}

pub(crate) fn unmap_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(IpAddr::V6(v6), IpAddr::V4),
        v4 => v4,
    }
}

/// Token bucket matching `golang.org/x/time/rate.NewLimiter(rate, burst)`.
struct TokenBucket {
    rate_per_sec: f64,
    burst: f64,
    tokens: f64,
    last: Option<SystemTime>,
}

impl TokenBucket {
    fn new(per_minute: i64) -> Self {
        let burst = per_minute.max(0) as f64;
        Self {
            rate_per_sec: burst / 60.0,
            burst,
            tokens: burst,
            last: None,
        }
    }

    fn allow_one(&mut self, now: SystemTime) -> bool {
        if self.burst < 1.0 {
            return false;
        }
        let (effective_now, elapsed_secs) = match self.last {
            None => (now, 0.0),
            Some(prev) => match now.duration_since(prev) {
                Ok(d) => (now, d.as_secs_f64()),
                Err(_) => (prev, 0.0),
            },
        };
        let next_tokens = (self.tokens + elapsed_secs * self.rate_per_sec).min(self.burst);
        self.last = Some(effective_now);
        if next_tokens >= 1.0 {
            self.tokens = next_tokens - 1.0;
            true
        } else {
            self.tokens = next_tokens;
            false
        }
    }
}

struct Entry {
    limiter: TokenBucket,
    open: i64,
    seen: SystemTime,
}

struct State {
    per_ip: i64,
    per_minute: i64,
    entries: HashMap<IpAddr, Entry>,
    last_sweep: Option<SystemTime>,
}

/// Bounds WebSocket attempts per minute and concurrent open sessions per IP
/// (or `/64` for IPv6).
#[derive(Clone)]
pub struct Admission {
    state: Arc<Mutex<State>>,
}

/// RAII guard decrementing the open-session count on drop (or explicit
/// [`Self::release`]).
pub struct AdmissionGuard {
    state: Arc<Mutex<State>>,
    key: Option<IpAddr>,
}

impl AdmissionGuard {
    pub fn release(mut self) {
        self.release_inner();
    }

    fn release_inner(&mut self) {
        if let Some(key) = self.key.take() {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(entry) = st.entries.get_mut(&key) {
                entry.open -= 1;
                entry.seen = SystemTime::now();
            }
        }
    }
}

impl Drop for AdmissionGuard {
    fn drop(&mut self) {
        self.release_inner();
    }
}

impl Admission {
    #[must_use]
    pub fn new(per_ip: i64, per_minute: i64) -> Self {
        Self {
            state: Arc::new(Mutex::new(State {
                per_ip,
                per_minute,
                entries: HashMap::new(),
                last_sweep: None,
            })),
        }
    }

    /// Attempts to admit a WebSocket connection from `ip` at `now`.
    pub fn admit(&self, ip: IpAddr, now: SystemTime) -> Option<AdmissionGuard> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        sweep(&mut st, now);
        let key = admission_key(ip);
        if !st.entries.contains_key(&key) {
            if st.entries.len() >= MAX_ADMISSION_ENTRIES {
                st.last_sweep = None;
                sweep(&mut st, now);
                if st.entries.len() >= MAX_ADMISSION_ENTRIES {
                    let oldest = st
                        .entries
                        .iter()
                        .filter(|(_, e)| e.open == 0)
                        .min_by_key(|(_, e)| {
                            e.seen.duration_since(UNIX_EPOCH).unwrap_or(Duration::ZERO)
                        })
                        .map(|(&k, _)| k);
                    let oldest_key = oldest?;
                    st.entries.remove(&oldest_key);
                }
            }
            let per_minute = st.per_minute;
            st.entries.insert(
                key,
                Entry {
                    limiter: TokenBucket::new(per_minute),
                    open: 0,
                    seen: now,
                },
            );
        }
        let per_ip = st.per_ip;
        let entry = st.entries.get_mut(&key)?;
        entry.seen = entry.seen.max(now);
        if entry.open >= per_ip || !entry.limiter.allow_one(now) {
            return None;
        }
        entry.open += 1;
        Some(AdmissionGuard {
            state: Arc::clone(&self.state),
            key: Some(key),
        })
    }
}

fn sweep(st: &mut State, now: SystemTime) {
    if let Some(last) = st.last_sweep
        && now.duration_since(last).unwrap_or(Duration::ZERO) < Duration::from_secs(60)
    {
        return;
    }
    st.last_sweep = Some(st.last_sweep.map_or(now, |prev| prev.max(now)));
    st.entries.retain(|_, entry| {
        !(entry.open == 0
            && now.duration_since(entry.seen).unwrap_or(Duration::ZERO) > LIMITER_IDLE_TTL)
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backwards_clock_step_does_not_grant_extra_refill() {
        let a = Admission::new(100, 2);
        let ip: IpAddr = "198.51.100.10".parse().unwrap();
        let t0 = UNIX_EPOCH + Duration::from_secs(1_700_000_000);

        // Exhaust burst of 2 at t0.
        a.admit(ip, t0).unwrap().release();
        a.admit(ip, t0).unwrap().release();
        assert!(a.admit(ip, t0).is_none());

        // Step clock backwards by 120s: must NOT move `last` backwards.
        let earlier = t0 - Duration::from_secs(120);
        assert!(a.admit(ip, earlier).is_none());

        // Returning to t0 must still have 0 refill because last stayed clamped at t0.
        assert!(a.admit(ip, t0).is_none());

        // Advancing 30s past t0 refills 1 token (2/min = 1 per 30s).
        assert!(a.admit(ip, t0 + Duration::from_secs(30)).is_some());
    }
}
