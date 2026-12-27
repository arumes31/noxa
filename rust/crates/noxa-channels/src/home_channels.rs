//! Home (`Lobby`) and dynamic `Public<N>` channel pool maintenance
//! (port of `internal/channels/home_channels.go`).

use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use noxa_authorization::{CommitError, Error as AuthError};
use tokio::runtime::Handle;
use tokio::sync::watch;

use crate::manager::ChannelManager;
use crate::roles::RoleAuthority;

/// Minimum interval between global public-pool reconciliations (5 seconds).
pub const PUBLIC_POOL_MIN_INTERVAL: Duration = Duration::from_secs(5);

const PUBLIC_POOL_OP_TIMEOUT: Duration = Duration::from_secs(10);

impl ChannelManager {
    /// Coalesces a wakeup for [`Self::maintain_public_channels`].
    pub fn request_public_pool(&self) {
        if !self.public_pool_pending.swap(true, Ordering::AcqRel) {
            self.public_pool_wake.notify_one();
        }
    }

    /// Reports whether a wakeup is currently coalesced and pending.
    #[must_use]
    pub fn public_pool_wake_pending(&self) -> bool {
        self.public_pool_pending.load(Ordering::Acquire)
    }

    /// Inspects RAM state only to determine whether the `Public<N>` pool has
    /// a `home` channel and a count of empty `public` rooms other than 2.
    #[must_use]
    pub fn public_pool_needs_work(&self) -> bool {
        let mut empty = 0usize;
        let mut home = false;
        for ch in self.state.list_channels() {
            if ch.system_kind == "home" {
                home = true;
            }
            if ch.system_kind == "public" && ch.client_count == 0 {
                empty += 1;
            }
        }
        home && empty != 2
    }

    /// Background maintenance loop coalescing membership changes and resizing
    /// the dynamic `Public<N>` pool through `authority` and `Store`.
    pub async fn maintain_public_channels(
        self: &Arc<Self>,
        authority: Arc<dyn RoleAuthority>,
        cancel: watch::Receiver<bool>,
    ) {
        self.maintain_public_channels_with_intervals(
            authority,
            cancel,
            PUBLIC_POOL_MIN_INTERVAL,
            PUBLIC_POOL_OP_TIMEOUT,
        )
        .await;
    }

    pub(crate) async fn maintain_public_channels_with_intervals(
        self: &Arc<Self>,
        authority: Arc<dyn RoleAuthority>,
        mut cancel: watch::Receiver<bool>,
        min_interval: Duration,
        op_timeout: Duration,
    ) {
        let mut ticker = tokio::time::interval(min_interval);
        ticker.tick().await;
        let mut recover_policy = false;
        let mut next_reconcile: Option<Instant> = None;
        let mut in_flight_reload: Option<tokio::task::JoinHandle<Result<(), AuthError>>> = None;
        let mut in_flight_reconcile: Option<
            tokio::task::JoinHandle<Result<noxa_authorization::RolePolicy, AuthError>>,
        > = None;

        loop {
            if *cancel.borrow() {
                return;
            }
            tokio::select! {
                biased;
                _ = wait_cancelled(&mut cancel) => return,
                () = self.wait_public_pool_wake() => {}
                _ = ticker.tick() => {}
            }

            let has_in_flight = in_flight_reload.is_some() || in_flight_reconcile.is_some();
            if !has_in_flight && !recover_policy && !self.public_pool_needs_work() {
                continue;
            }
            if let Some(target) = next_reconcile {
                let now = Instant::now();
                if target > now {
                    tokio::select! {
                        biased;
                        _ = wait_cancelled(&mut cancel) => return,
                        () = tokio::time::sleep(target - now) => {}
                    }
                }
            }
            let has_in_flight = in_flight_reload.is_some() || in_flight_reconcile.is_some();
            if !has_in_flight && !recover_policy && !self.public_pool_needs_work() {
                continue;
            }
            next_reconcile = Some(Instant::now() + min_interval);

            // Never spawn a second blocking reconcile or reload while a previous
            // timed-out reconcile task is still executing behind the authority lock.
            if let Some(handle) = in_flight_reconcile.take() {
                match await_blocking_handle(handle, op_timeout, &mut cancel).await {
                    BlockingWait::Cancelled => return,
                    BlockingWait::TimedOut(h) => {
                        in_flight_reconcile = Some(h);
                        tracing::warn!("public channel maintenance pending: timed out");
                        continue;
                    }
                    BlockingWait::Finished(Ok(Ok(_)))
                    | BlockingWait::Finished(Ok(Err(AuthError::LifecycleUnchanged))) => {}
                    BlockingWait::Finished(Ok(Err(err))) => {
                        recover_policy = true;
                        tracing::warn!(error = %err, "public channel maintenance pending");
                    }
                    BlockingWait::Finished(Err(err)) => {
                        recover_policy = true;
                        tracing::warn!(error = %err, "public channel maintenance pending");
                    }
                }
            }

            if recover_policy || in_flight_reload.is_some() {
                let handle = in_flight_reload.take().unwrap_or_else(|| {
                    let auth_reload = Arc::clone(&authority);
                    tokio::task::spawn_blocking(move || auth_reload.reload())
                });
                match await_blocking_handle(handle, op_timeout, &mut cancel).await {
                    BlockingWait::Cancelled => return,
                    BlockingWait::TimedOut(h) => {
                        in_flight_reload = Some(h);
                        tracing::warn!("public channel policy recovery pending: timed out");
                        continue;
                    }
                    BlockingWait::Finished(Ok(Ok(()))) => {
                        recover_policy = false;
                    }
                    BlockingWait::Finished(Ok(Err(err))) => {
                        tracing::warn!(error = %err, "public channel policy recovery pending");
                        continue;
                    }
                    BlockingWait::Finished(Err(err)) => {
                        tracing::warn!(error = %err, "public channel policy recovery pending");
                        continue;
                    }
                }
            }

            if !self.public_pool_needs_work() {
                continue;
            }

            let mgr = Arc::clone(self);
            let auth = Arc::clone(&authority);
            let rt_handle = Handle::current();
            let handle = tokio::task::spawn_blocking(move || {
                let policy = auth.role_policy()?;
                let revision = policy.revision;
                let mgr_commit = Arc::clone(&mgr);
                auth.change_lifecycle_policy(
                    revision,
                    Box::new(move || {
                        let _tree = mgr_commit.tree_mu.blocking_write();
                        if !mgr_commit.public_pool_needs_work() {
                            return Err(CommitError::from(AuthError::LifecycleUnchanged));
                        }
                        let occupied: HashSet<i64> = mgr_commit
                            .state
                            .list_clients()
                            .into_iter()
                            .filter(|c| c.channel_id > 0)
                            .map(|c| c.channel_id)
                            .collect();
                        let Some(store) = mgr_commit.store.clone() else {
                            return Err(CommitError::from(AuthError::Unavailable(None)));
                        };
                        let res = rt_handle.block_on(async {
                            tokio::time::timeout(
                                op_timeout,
                                store.reconcile_public_channels(revision, &occupied),
                            )
                            .await
                        });
                        match res {
                            Ok(Ok(updated)) => Ok(updated),
                            Ok(Err(err)) => {
                                if let Some(auth_err) = err.as_authorization() {
                                    Err(CommitError::from(auth_err.clone()))
                                } else {
                                    Err(CommitError::from(AuthError::Unavailable(Some(
                                        err.to_string(),
                                    ))))
                                }
                            }
                            Err(_) => Err(CommitError::from(AuthError::DeadlineExceeded)),
                        }
                    }),
                )
            });

            match await_blocking_handle(handle, op_timeout, &mut cancel).await {
                BlockingWait::Cancelled => return,
                BlockingWait::TimedOut(h) => {
                    in_flight_reconcile = Some(h);
                    tracing::warn!("public channel maintenance pending: timed out");
                }
                BlockingWait::Finished(Ok(Ok(_)))
                | BlockingWait::Finished(Ok(Err(AuthError::LifecycleUnchanged))) => {}
                BlockingWait::Finished(Ok(Err(err))) => {
                    recover_policy = true;
                    tracing::warn!(error = %err, "public channel maintenance pending");
                }
                BlockingWait::Finished(Err(err)) => {
                    recover_policy = true;
                    tracing::warn!(error = %err, "public channel maintenance pending");
                }
            }
        }
    }

    async fn wait_public_pool_wake(&self) {
        loop {
            if self.public_pool_pending.swap(false, Ordering::AcqRel) {
                return;
            }
            self.public_pool_wake.notified().await;
        }
    }
}

enum BlockingWait<T> {
    Cancelled,
    TimedOut(tokio::task::JoinHandle<T>),
    Finished(Result<T, tokio::task::JoinError>),
}

async fn await_blocking_handle<T>(
    mut handle: tokio::task::JoinHandle<T>,
    timeout: Duration,
    cancel: &mut watch::Receiver<bool>,
) -> BlockingWait<T> {
    tokio::select! {
        biased;
        _ = wait_cancelled(cancel) => BlockingWait::Cancelled,
        res = &mut handle => BlockingWait::Finished(res),
        () = tokio::time::sleep(timeout) => BlockingWait::TimedOut(handle),
    }
}

async fn wait_cancelled(cancel: &mut watch::Receiver<bool>) {
    if *cancel.borrow() {
        return;
    }
    while cancel.changed().await.is_ok() {
        if *cancel.borrow() {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Condvar, Mutex};

    use noxa_authorization::RolePolicy;
    use noxa_state::{Channel, Manager as StateManager};

    use super::*;

    struct Gate {
        released: Mutex<bool>,
        cvar: Condvar,
    }

    impl Gate {
        fn new() -> Self {
            Self {
                released: Mutex::new(false),
                cvar: Condvar::new(),
            }
        }

        fn wait(&self) {
            let guard = self.released.lock().unwrap();
            let _g = self.cvar.wait_while(guard, |done| !*done).unwrap();
        }

        fn release(&self) {
            *self.released.lock().unwrap() = true;
            self.cvar.notify_all();
        }
    }

    struct SlowAuthority {
        reconcile_calls: AtomicUsize,
        reload_calls: AtomicUsize,
        reconcile_gate: Arc<Gate>,
        reload_gate: Arc<Gate>,
        reconcile_fails_first: bool,
    }

    impl RoleAuthority for SlowAuthority {
        fn role_policy(&self) -> Result<RolePolicy, AuthError> {
            Ok(RolePolicy {
                revision: 1,
                ..RolePolicy::default()
            })
        }

        fn reload(&self) -> Result<(), AuthError> {
            self.reload_calls.fetch_add(1, Ordering::SeqCst);
            self.reload_gate.wait();
            Ok(())
        }

        fn change_lifecycle_policy(
            &self,
            _expected_revision: i64,
            _commit: Box<dyn FnOnce() -> Result<RolePolicy, CommitError> + Send>,
        ) -> Result<RolePolicy, AuthError> {
            let n = self.reconcile_calls.fetch_add(1, Ordering::SeqCst);
            if self.reconcile_fails_first && n == 0 {
                return Err(AuthError::Unavailable(None));
            }
            self.reconcile_gate.wait();
            Ok(RolePolicy {
                revision: 2,
                ..RolePolicy::default()
            })
        }
    }

    #[tokio::test]
    async fn slow_reconcile_and_reload_do_not_spawn_overlapping_blocking_tasks() {
        let sm = Arc::new(StateManager::new());
        // Home channel with 0 empty public channels -> public_pool_needs_work() == true.
        sm.add_channel(Channel {
            channel_id: 1,
            system_kind: "home".into(),
            ..Channel::default()
        });
        let mgr = ChannelManager::new(None, Arc::clone(&sm));

        // 1. Slow reconcile exceeding multiple timeouts must NOT spawn a 2nd reconcile.
        let rec_gate = Arc::new(Gate::new());
        let rel_gate = Arc::new(Gate::new());
        rel_gate.release();
        let auth = Arc::new(SlowAuthority {
            reconcile_calls: AtomicUsize::new(0),
            reload_calls: AtomicUsize::new(0),
            reconcile_gate: Arc::clone(&rec_gate),
            reload_gate: Arc::clone(&rel_gate),
            reconcile_fails_first: false,
        });
        let (cancel_tx, cancel_rx) = watch::channel(false);
        let mgr_bg = Arc::clone(&mgr);
        let auth_bg = Arc::clone(&auth) as Arc<dyn RoleAuthority>;
        let task = tokio::spawn(async move {
            mgr_bg
                .maintain_public_channels_with_intervals(
                    auth_bg,
                    cancel_rx,
                    Duration::from_millis(15),
                    Duration::from_millis(20),
                )
                .await;
        });

        mgr.request_public_pool();
        for _ in 0..50 {
            if auth.reconcile_calls.load(Ordering::SeqCst) >= 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(auth.reconcile_calls.load(Ordering::SeqCst), 1);

        // Wait across multiple intervals + timeouts with extra wakeups; call count must remain 1.
        for _ in 0..5 {
            mgr.request_public_pool();
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
        assert_eq!(
            auth.reconcile_calls.load(Ordering::SeqCst),
            1,
            "timed-out reconcile spawned overlapping blocking tasks"
        );
        assert_eq!(auth.reload_calls.load(Ordering::SeqCst), 0);

        // Release the first reconcile; now a subsequent cycle can proceed cleanly.
        rec_gate.release();
        for _ in 0..50 {
            if auth.reconcile_calls.load(Ordering::SeqCst) >= 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(auth.reconcile_calls.load(Ordering::SeqCst) >= 2);
        let _ = cancel_tx.send(true);
        tokio::time::timeout(Duration::from_secs(1), task)
            .await
            .unwrap()
            .unwrap();

        // 2. Slow reload exceeding multiple timeouts must NOT spawn a 2nd reload.
        let rec_gate2 = Arc::new(Gate::new());
        rec_gate2.release();
        let rel_gate2 = Arc::new(Gate::new());
        let auth2 = Arc::new(SlowAuthority {
            reconcile_calls: AtomicUsize::new(0),
            reload_calls: AtomicUsize::new(0),
            reconcile_gate: Arc::clone(&rec_gate2),
            reload_gate: Arc::clone(&rel_gate2),
            reconcile_fails_first: true,
        });
        let (cancel_tx2, cancel_rx2) = watch::channel(false);
        let mgr_bg2 = Arc::clone(&mgr);
        let auth_bg2 = Arc::clone(&auth2) as Arc<dyn RoleAuthority>;
        let task2 = tokio::spawn(async move {
            mgr_bg2
                .maintain_public_channels_with_intervals(
                    auth_bg2,
                    cancel_rx2,
                    Duration::from_millis(15),
                    Duration::from_millis(20),
                )
                .await;
        });

        mgr.request_public_pool();
        for _ in 0..50 {
            if auth2.reload_calls.load(Ordering::SeqCst) >= 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(auth2.reload_calls.load(Ordering::SeqCst), 1);

        for _ in 0..5 {
            mgr.request_public_pool();
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
        assert_eq!(
            auth2.reload_calls.load(Ordering::SeqCst),
            1,
            "timed-out reload spawned overlapping blocking tasks"
        );

        rel_gate2.release();
        for _ in 0..50 {
            if auth2.reconcile_calls.load(Ordering::SeqCst) >= 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(auth2.reconcile_calls.load(Ordering::SeqCst) >= 2);
        let _ = cancel_tx2.send(true);
        tokio::time::timeout(Duration::from_secs(1), task2)
            .await
            .unwrap()
            .unwrap();
    }
}
