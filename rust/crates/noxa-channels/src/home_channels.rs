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
        mut cancel: watch::Receiver<bool>,
    ) {
        let mut ticker = tokio::time::interval(PUBLIC_POOL_MIN_INTERVAL);
        ticker.tick().await;
        let mut recover_policy = false;
        let mut next_reconcile: Option<Instant> = None;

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

            if !recover_policy && !self.public_pool_needs_work() {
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
            if !recover_policy && !self.public_pool_needs_work() {
                continue;
            }
            next_reconcile = Some(Instant::now() + PUBLIC_POOL_MIN_INTERVAL);

            if recover_policy {
                let auth_reload = Arc::clone(&authority);
                let reload_res = tokio::time::timeout(
                    PUBLIC_POOL_OP_TIMEOUT,
                    tokio::task::spawn_blocking(move || auth_reload.reload()),
                )
                .await;
                match reload_res {
                    Ok(Ok(Ok(()))) => {
                        recover_policy = false;
                    }
                    Ok(Ok(Err(err))) => {
                        tracing::warn!(error = %err, "public channel policy recovery pending");
                        continue;
                    }
                    Ok(Err(err)) => {
                        tracing::warn!(error = %err, "public channel policy recovery pending");
                        continue;
                    }
                    Err(_) => {
                        tracing::warn!("public channel policy recovery pending: timed out");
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
            let reconcile_res = tokio::time::timeout(
                PUBLIC_POOL_OP_TIMEOUT,
                tokio::task::spawn_blocking(move || {
                    let policy = auth.role_policy()?;
                    let revision = policy.revision;
                    let mgr_commit = Arc::clone(&mgr);
                    auth.change_lifecycle_policy(
                        revision,
                        Box::new(move || {
                            let _tree = mgr_commit
                                .tree_mu
                                .write()
                                .unwrap_or_else(|e| e.into_inner());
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
                                    PUBLIC_POOL_OP_TIMEOUT,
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
                }),
            )
            .await;

            match reconcile_res {
                Ok(Ok(Ok(_))) | Ok(Ok(Err(AuthError::LifecycleUnchanged))) => {}
                Ok(Ok(Err(err))) => {
                    recover_policy = true;
                    tracing::warn!(error = %err, "public channel maintenance pending");
                }
                Ok(Err(err)) => {
                    recover_policy = true;
                    tracing::warn!(error = %err, "public channel maintenance pending");
                }
                Err(_) => {
                    recover_policy = true;
                    tracing::warn!("public channel maintenance pending: timed out");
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

async fn wait_cancelled(cancel: &mut watch::Receiver<bool>) {
    if *cancel.borrow() {
        return;
    }
    while cancel.changed().await.is_ok() {
        if *cancel.borrow() {
            return;
        }
    }
    std::future::pending::<()>().await;
}
