//! Readiness dependency aggregation, bounded single retry, and single-flight
//! cached storage probe (port of `cmd/server/readiness.go`).

use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::watch;

/// Delay between first and second attempts in [`retry_once`].
pub const READINESS_RETRY_DELAY: Duration = Duration::from_millis(100);

/// Default memoization TTL for [`CachedProbe`].
pub const STORAGE_PROBE_TTL: Duration = Duration::from_secs(5);

/// Boxed async readiness future.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Error returned by readiness probes and [`retry_once`]/[`CachedProbe`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReadinessError {
    Canceled,
    Failed(String),
    Multiple(Vec<String>),
}

impl ReadinessError {
    #[must_use]
    pub fn failed(msg: impl Into<String>) -> Self {
        Self::Failed(msg.into())
    }

    #[must_use]
    pub fn is_canceled(&self) -> bool {
        matches!(self, Self::Canceled)
    }

    #[must_use]
    pub fn contains(&self, needle: &str) -> bool {
        match self {
            Self::Canceled => "context canceled".contains(needle),
            Self::Failed(msg) => msg.contains(needle),
            Self::Multiple(items) => items.iter().any(|m| m.contains(needle)),
        }
    }
}

impl fmt::Display for ReadinessError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Canceled => f.write_str("context canceled"),
            Self::Failed(msg) => f.write_str(msg),
            Self::Multiple(items) => f.write_str(&items.join("\n")),
        }
    }
}

impl std::error::Error for ReadinessError {}

/// Async probe closure for one readiness dependency.
pub type ReadinessCheckFn = Arc<
    dyn Fn(watch::Receiver<bool>) -> BoxFuture<'static, Result<(), ReadinessError>> + Send + Sync,
>;

/// Describes one dependency checked by `/readyz`. Any failure makes the
/// process unready.
#[derive(Clone)]
pub struct ReadinessComponent {
    pub name: String,
    pub check: Option<ReadinessCheckFn>,
}

/// Records one bounded observation for each configured component.
/// Deliberately carries no error value or dependency identity.
pub type ReadinessObserver = Arc<dyn Fn(&str, &str, Duration) + Send + Sync>;

/// Evaluates every configured component under the caller's cancellation
/// signal. Never short-circuits so an operator sees every dependency state
/// from one readiness scrape.
#[must_use]
pub fn new_readiness_checker(
    components: Vec<ReadinessComponent>,
    observe: Option<ReadinessObserver>,
) -> ReadinessCheckFn {
    let components = Arc::new(components);
    Arc::new(move |cancel: watch::Receiver<bool>| {
        let components = Arc::clone(&components);
        let observe = observe.clone();
        Box::pin(async move {
            let mut failures: Vec<String> = Vec::new();
            for component in components.iter() {
                let started = Instant::now();
                let res = match &component.check {
                    None => Err(ReadinessError::failed(
                        "readiness component is not configured",
                    )),
                    Some(check) => check(cancel.clone()).await,
                };
                if let Some(obs) = &observe {
                    let result = if res.is_ok() { "ok" } else { "error" };
                    obs(&component.name, result, started.elapsed());
                }
                if let Err(err) = res {
                    failures.push(format!("{}: {err}", component.name));
                }
            }
            match failures.len() {
                0 => Ok(()),
                1 => Err(ReadinessError::Failed(failures.pop().unwrap_or_default())),
                _ => Err(ReadinessError::Multiple(failures)),
            }
        })
    })
}

/// Calls `check` once, waits `delay` after any error, then calls it once more.
/// Honors `cancel` before the first call, during the delay, and before the
/// retry.
pub async fn retry_once<F, Fut>(
    mut cancel: watch::Receiver<bool>,
    delay: Duration,
    mut check: F,
) -> Result<(), ReadinessError>
where
    F: FnMut(watch::Receiver<bool>) -> Fut,
    Fut: Future<Output = Result<(), ReadinessError>>,
{
    if *cancel.borrow() {
        return Err(ReadinessError::Canceled);
    }
    if check(cancel.clone()).await.is_ok() {
        return Ok(());
    }
    tokio::select! {
        biased;
        _ = wait_canceled(&mut cancel) => return Err(ReadinessError::Canceled),
        () = tokio::time::sleep(delay) => {}
    }
    if *cancel.borrow() {
        return Err(ReadinessError::Canceled);
    }
    check(cancel).await
}

async fn wait_canceled(cancel: &mut watch::Receiver<bool>) {
    if *cancel.borrow() {
        return;
    }
    if cancel.wait_for(|&c| c).await.is_err() {
        std::future::pending::<()>().await;
    }
}

type SyncProbeFn = Arc<dyn Fn() -> Result<(), String> + Send + Sync>;
type ClockFn = Arc<dyn Fn() -> Instant + Send + Sync>;

struct CachedProbeState {
    expires: Option<Instant>,
    cached: Result<(), String>,
    has_cache: bool,
    in_flight: Option<watch::Receiver<bool>>,
}

/// Ensures `in_flight` is always cleared even if the leader task panics.
struct LeaderGuard {
    state: Arc<Mutex<CachedProbeState>>,
    tx: Option<watch::Sender<bool>>,
}

impl Drop for LeaderGuard {
    fn drop(&mut self) {
        if let Some(tx) = self.tx.take() {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            guard.in_flight = None;
            let _ = tx.send(true);
        }
    }
}

/// Memoizes successful and failed synchronous storage checks for a short TTL.
/// At expiry, one leader invokes the synchronous probe without holding the
/// mutex while followers wait for its result or leave when their readiness
/// request is cancelled.
pub struct CachedProbe {
    check: Option<SyncProbeFn>,
    now: ClockFn,
    ttl: Duration,
    state: Arc<Mutex<CachedProbeState>>,
}

impl CachedProbe {
    #[must_use]
    pub fn new(ttl: Duration, now: Option<ClockFn>, check: Option<SyncProbeFn>) -> Arc<Self> {
        let ttl = if ttl.is_zero() {
            STORAGE_PROBE_TTL
        } else {
            ttl
        };
        let now = now.unwrap_or_else(|| Arc::new(Instant::now));
        Arc::new(Self {
            check,
            now,
            ttl,
            state: Arc::new(Mutex::new(CachedProbeState {
                expires: None,
                cached: Ok(()),
                has_cache: false,
                in_flight: None,
            })),
        })
    }

    /// Returns a cached probe outcome where possible. Runs the synchronous
    /// check off the async executor without holding the mutex; followers
    /// never start a second filesystem operation for the same expired entry.
    pub async fn check(
        self: &Arc<Self>,
        mut cancel: watch::Receiver<bool>,
    ) -> Result<(), ReadinessError> {
        let Some(probe_fn) = self.check.as_ref().cloned() else {
            return Err(ReadinessError::failed(
                "storage readiness probe is not configured",
            ));
        };
        loop {
            if *cancel.borrow() {
                return Err(ReadinessError::Canceled);
            }

            let wait_rx = {
                let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
                let now = (self.now)();
                if guard.has_cache && guard.expires.is_some_and(|exp| now < exp) {
                    return guard.cached.clone().map_err(ReadinessError::Failed);
                }
                if let Some(rx) = guard.in_flight.clone() {
                    Some(rx)
                } else {
                    let (tx, rx) = watch::channel(false);
                    guard.in_flight = Some(rx.clone());
                    let state_bg = Arc::clone(&self.state);
                    let now_bg = Arc::clone(&self.now);
                    let ttl = self.ttl;
                    let probe_bg = Arc::clone(&probe_fn);
                    // Spawn the blocking probe detached so cancelling the
                    // leader's request still caches the physical outcome and
                    // unblocks waiting followers cleanly.
                    tokio::spawn(async move {
                        let mut leader_guard = LeaderGuard {
                            state: Arc::clone(&state_bg),
                            tx: Some(tx),
                        };
                        let outcome = tokio::task::spawn_blocking(move || probe_bg())
                            .await
                            .unwrap_or_else(|e| Err(format!("storage probe panicked: {e}")));
                        let mut guard = state_bg.lock().unwrap_or_else(|e| e.into_inner());
                        guard.cached = outcome;
                        guard.has_cache = true;
                        guard.expires = Some((now_bg)() + ttl);
                        guard.in_flight = None;
                        if let Some(tx) = leader_guard.tx.take() {
                            let _ = tx.send(true);
                        }
                    });
                    Some(rx)
                }
            };

            if let Some(mut done_rx) = wait_rx {
                tokio::select! {
                    biased;
                    _ = wait_canceled(&mut cancel) => return Err(ReadinessError::Canceled),
                    _ = async {
                        while !*done_rx.borrow() {
                            if done_rx.changed().await.is_err() {
                                break;
                            }
                        }
                    } => {}
                }
            }
        }
    }
}
