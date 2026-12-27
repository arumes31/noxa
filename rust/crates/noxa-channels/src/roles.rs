//! Role-mode channel mutations, reconciliation, and temporary leaf pruning
//! (port of `internal/channels/roles.go`).

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use noxa_authorization::{
    Authority, ChannelTreeChange, CommitError, Context as AuthContext, Error as AuthError,
    PolicyBackend, RoleEvaluator, RolePolicy,
};
use noxa_state::Channel;
use noxa_store::{RoleChannelCreate, RoleChannelSettings};
use tokio::runtime::Handle;

use crate::error::Error;
use crate::manager::{ChannelManager, DeleteResult, DeletedMember, cancel_all_cleanup_locked};
use crate::types::ChannelType;

const ROLE_OPERATION_TIMEOUT: Duration = Duration::from_secs(10);

struct TimeoutContext(Instant);

impl TimeoutContext {
    fn new(timeout: Duration) -> Self {
        Self(Instant::now() + timeout)
    }
}

impl AuthContext for TimeoutContext {
    fn check(&self) -> Result<(), AuthError> {
        if Instant::now() < self.0 {
            Ok(())
        } else {
            Err(AuthError::DeadlineExceeded)
        }
    }
}

/// Abstract handle to [`noxa_authorization::Authority`] used by
/// [`ChannelManager`] for temporary channel pruning and public pool maintenance.
pub trait RoleAuthority: Send + Sync + 'static {
    fn role_policy(&self) -> Result<RolePolicy, AuthError>;
    fn reload(&self) -> Result<(), AuthError>;
    fn change_lifecycle_policy(
        &self,
        expected_revision: i64,
        commit: Box<dyn FnOnce() -> Result<RolePolicy, CommitError> + Send>,
    ) -> Result<RolePolicy, AuthError>;
}

/// Concrete [`RoleAuthority`] adapter wrapping `Arc<Authority<B, R>>`.
pub struct AuthorityAdapter<B, R> {
    inner: Arc<Authority<B, R>>,
}

impl<B, R> AuthorityAdapter<B, R> {
    #[must_use]
    pub fn new(inner: Arc<Authority<B, R>>) -> Arc<Self> {
        Arc::new(Self { inner })
    }
}

impl<B, R> RoleAuthority for AuthorityAdapter<B, R>
where
    B: PolicyBackend + Send + Sync + 'static,
    R: Fn(&dyn AuthContext, &RoleEvaluator, &RoleEvaluator) -> Result<(), AuthError>
        + Send
        + Sync
        + 'static,
{
    fn role_policy(&self) -> Result<RolePolicy, AuthError> {
        let ctx = TimeoutContext::new(ROLE_OPERATION_TIMEOUT);
        self.inner.role_policy(&ctx)
    }

    fn reload(&self) -> Result<(), AuthError> {
        let ctx = TimeoutContext::new(ROLE_OPERATION_TIMEOUT);
        self.inner.reload(&ctx)
    }

    fn change_lifecycle_policy(
        &self,
        expected_revision: i64,
        commit: Box<dyn FnOnce() -> Result<RolePolicy, CommitError> + Send>,
    ) -> Result<RolePolicy, AuthError> {
        let ctx = TimeoutContext::new(ROLE_OPERATION_TIMEOUT);
        self.inner
            .change_lifecycle_policy(&ctx, expected_revision, |_| commit())
    }
}

impl ChannelManager {
    /// Updates editable channel settings at `revision` through `Store`.
    pub async fn edit_role_channel(
        &self,
        actor_id: i64,
        channel_id: i64,
        revision: i64,
        settings: &RoleChannelSettings,
    ) -> Result<RolePolicy, Error> {
        let _guard = self.tree_mu.write().await;
        let store = self
            .store
            .as_ref()
            .ok_or_else(|| Error::store("store is not configured"))?
            .clone();
        Ok(store
            .edit_role_channel(actor_id, channel_id, revision, settings)
            .await?)
    }

    /// Installs the role authority that authorizes pruning empty temporary
    /// channels, canceling any pre-existing timers.
    pub async fn enable_role_mode(&self, authority: Option<Arc<dyn RoleAuthority>>) {
        let mut slot = self.tree_mu.write().await;
        *slot = authority;
        let mut st = self.timers.lock().unwrap_or_else(|e| e.into_inner());
        cancel_all_cleanup_locked(&mut st);
    }

    /// Commits a role-mode channel tree mutation (`CREATE`, `MOVE`, `DELETE`)
    /// through `Store`. Must be called inside `Authority::change_lifecycle_policy`.
    pub async fn change_role_channel(
        &self,
        actor_id: i64,
        change: ChannelTreeChange,
        create: Option<&RoleChannelCreate>,
    ) -> Result<(RolePolicy, i64), Error> {
        let _guard = self.tree_mu.write().await;
        let store = self
            .store
            .as_ref()
            .ok_or_else(|| Error::store("store is not configured"))?
            .clone();
        Ok(store.change_role_channel(actor_id, change, create).await?)
    }

    /// Validates persisted channels against `policy`, detaches deleted members
    /// via `before_remove`, and mirrors the new tree into `state::Manager`.
    pub async fn reconcile_role_channels<F>(
        &self,
        policy: &RolePolicy,
        before_remove: Option<F>,
    ) -> Result<(), Error>
    where
        F: FnMut(DeleteResult) -> Result<(), Error>,
    {
        let role_auth = self.tree_mu.write().await;
        let Some(before_remove) = before_remove else {
            return Err(Error::Authorization(AuthError::Unavailable(None)));
        };
        RoleEvaluator::new(policy.clone()).map_err(|e| Error::Authorization(AuthError::from(e)))?;

        let store = self
            .store
            .as_ref()
            .ok_or_else(|| Error::store("store is not configured"))?;
        let client = store
            .pool()
            .get()
            .await
            .map_err(|e| Error::store(e.to_string()))?;
        let revision: i64 = client
            .query_one(
                "SELECT revision FROM authorization_config WHERE singleton",
                &[],
            )
            .await
            .map_err(|e| Error::store(e.to_string()))?
            .get(0);
        drop(client);
        if revision != policy.revision {
            return Err(Error::Authorization(AuthError::Unavailable(None)));
        }

        let persisted = self.load_channel_states().await?;
        if persisted.len() != policy.channels.len() {
            return Err(Error::Authorization(AuthError::Unavailable(None)));
        }
        let parents: HashMap<i64, i64> = policy
            .channels
            .iter()
            .map(|c| (c.channel_id, c.parent_id))
            .collect();
        let mut retained = HashSet::with_capacity(policy.channels.len());
        for ch in &persisted {
            match parents.get(&ch.channel_id) {
                Some(&parent) if parent == ch.parent_id => {
                    retained.insert(ch.channel_id);
                }
                _ => {
                    return Err(Error::Authorization(AuthError::Unavailable(Some(format!(
                        "channel {} parent mismatch",
                        ch.channel_id
                    )))));
                }
            }
        }
        self.reconcile_role_channel_state_locked(
            role_auth.is_some(),
            &persisted,
            &retained,
            before_remove,
        )
    }

    /// In-memory reconciliation core: computes deletions, calls `before_remove`
    /// while old membership is still intact, then atomically mirrors persisted
    /// channels, removes deleted channels, and reconciles cleanup watchers
    /// without resetting existing grace timers.
    pub async fn reconcile_role_channel_state<F>(
        &self,
        persisted: &[Channel],
        retained: &HashSet<i64>,
        before_remove: F,
    ) -> Result<(), Error>
    where
        F: FnMut(DeleteResult) -> Result<(), Error>,
    {
        let role_auth = self.tree_mu.write().await;
        self.reconcile_role_channel_state_locked(
            role_auth.is_some(),
            persisted,
            retained,
            before_remove,
        )
    }

    fn reconcile_role_channel_state_locked<F>(
        &self,
        has_authority: bool,
        persisted: &[Channel],
        retained: &HashSet<i64>,
        mut before_remove: F,
    ) -> Result<(), Error>
    where
        F: FnMut(DeleteResult) -> Result<(), Error>,
    {
        let mut deleted = DeleteResult::default();
        for ch in self.state.list_channels() {
            if retained.contains(&ch.channel_id) {
                continue;
            }
            deleted.channel_ids.push(ch.channel_id);
            for member in self.state.channel_members(ch.channel_id) {
                deleted.members.push(DeletedMember {
                    client_id: member.client_id,
                    channel_id: ch.channel_id,
                });
            }
        }
        deleted.channel_ids.sort_unstable();
        if !deleted.channel_ids.is_empty() {
            before_remove(deleted.clone())?;
        }

        // Everything below is in-memory and infallible.
        for ch in persisted {
            self.mirror_persisted_channel(ch);
        }
        self.state.remove_channels(&deleted.channel_ids);
        for &id in &deleted.channel_ids {
            self.cancel_cleanup_locked(id);
        }
        for ch in persisted {
            self.reconcile_role_cleanup_watcher_locked(ch.channel_id, has_authority);
        }
        Ok(())
    }

    fn reconcile_role_cleanup_watcher_locked(&self, channel_id: i64, has_authority: bool) {
        let eligible = self.state.get_channel(channel_id).is_some_and(|ch| {
            ch.channel_type == ChannelType::Temporary.as_i64()
                && self.state.channel_members(channel_id).is_empty()
                && self.state_channel_subtree_ids(channel_id).len() == 1
        });
        if !eligible {
            self.cancel_cleanup_locked(channel_id);
            return;
        }
        let already_armed = self
            .timers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .timers
            .contains_key(&channel_id);
        if !already_armed {
            self.start_cleanup_watcher_locked(channel_id, has_authority);
        }
    }

    pub(crate) async fn cleanup_role_channel(
        &self,
        authority: Arc<dyn RoleAuthority>,
        channel_id: i64,
        expected_generation: u64,
    ) {
        let Some(mgr) = self.upgrade_self() else {
            return;
        };
        let rt_handle = Handle::current();
        let res = tokio::task::spawn_blocking(move || {
            mgr.cleanup_role_channel_inner(
                &authority,
                channel_id,
                expected_generation,
                Some(rt_handle),
            );
        })
        .await;
        if let Err(err) = res {
            tracing::warn!(channel_id, error = %err, "role channel cleanup task failed");
        }
    }

    pub(crate) fn cleanup_role_channel_sync(
        &self,
        authority: &Arc<dyn RoleAuthority>,
        channel_id: i64,
        expected_generation: u64,
    ) {
        self.cleanup_role_channel_inner(authority, channel_id, expected_generation, None);
    }

    pub(crate) fn cleanup_role_channel_inner(
        &self,
        authority: &Arc<dyn RoleAuthority>,
        channel_id: i64,
        expected_generation: u64,
        rt_handle: Option<Handle>,
    ) {
        let Some(mgr) = self.upgrade_self() else {
            return;
        };
        let Some(handle) = rt_handle else {
            // Sync fallback has no Tokio runtime to execute Store pruning;
            // clear the fired timer without re-arming an infinite thread loop.
            let mut st = self.timers.lock().unwrap_or_else(|e| e.into_inner());
            if st
                .timers
                .get(&channel_id)
                .is_some_and(|t| t.generation == expected_generation)
            {
                st.timers.remove(&channel_id);
            }
            tracing::warn!(
                channel_id,
                "role channel cleanup skipped: no tokio runtime available"
            );
            return;
        };
        let mut attempted_reload = false;
        let policy_res = match authority.role_policy() {
            Err(err) if err.is_unavailable() => {
                attempted_reload = true;
                match authority.reload() {
                    Ok(()) => authority.role_policy(),
                    Err(reload_err) => Err(reload_err),
                }
            }
            other => other,
        };
        let err = match policy_res {
            Ok(policy) => {
                let revision = policy.revision;
                let mgr_commit = Arc::clone(&mgr);
                authority
                    .change_lifecycle_policy(
                        revision,
                        Box::new(move || {
                            let _tree = mgr_commit.tree_mu.blocking_write();
                            {
                                let mut st =
                                    mgr_commit.timers.lock().unwrap_or_else(|e| e.into_inner());
                                let active_matches = !st.cleanup_stopped
                                    && st
                                        .timers
                                        .get(&channel_id)
                                        .is_some_and(|t| t.generation == expected_generation);
                                if !active_matches {
                                    return Err(CommitError::from(AuthError::LifecycleUnchanged));
                                }
                                st.timers.remove(&channel_id);
                            }
                            let eligible =
                                mgr_commit.state.get_channel(channel_id).is_some_and(|ch| {
                                    ch.channel_type == ChannelType::Temporary.as_i64()
                                        && mgr_commit.state.channel_members(channel_id).is_empty()
                                        && mgr_commit.state_channel_subtree_ids(channel_id).len()
                                            == 1
                                });
                            if !eligible {
                                return Err(CommitError::from(AuthError::LifecycleUnchanged));
                            }
                            let Some(store) = mgr_commit.store.clone() else {
                                return Err(CommitError::from(AuthError::Unavailable(None)));
                            };
                            let res = handle.block_on(async {
                                tokio::time::timeout(
                                    ROLE_OPERATION_TIMEOUT,
                                    store.prune_temporary_role_channel(channel_id, revision),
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
                    .err()
            }
            Err(err) => Some(err),
        };

        let Some(err) = err else {
            return;
        };
        if err == AuthError::LifecycleUnchanged {
            return;
        }
        tracing::warn!(channel_id, error = %err, "role channel cleanup pending");

        // A failed commit closes Authority's evaluator until reload() succeeds;
        // trigger recovery outside tree_mu so transient store errors recover cleanly.
        if !attempted_reload
            && !matches!(err, AuthError::RoleForbidden | AuthError::RoleInvalid(_))
            && let Err(reload_err) = authority.reload()
        {
            tracing::warn!(
                channel_id,
                error = %reload_err,
                "role channel cleanup policy recovery pending"
            );
        }

        // Retry watcher unless shutdown occurred or a newer timer superseded us.
        let role_auth = self.tree_mu.blocking_write();
        let retry = {
            let st = self.timers.lock().unwrap_or_else(|e| e.into_inner());
            !st.cleanup_stopped
                && st
                    .timers
                    .get(&channel_id)
                    .is_none_or(|t| t.generation == expected_generation)
        };
        if retry {
            self.reconcile_cleanup_watcher_locked(channel_id, role_auth.is_some());
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};

    use super::*;
    use noxa_authorization::{ChannelPolicy, Role, RoleChange};
    use noxa_state::{Client, Manager as StateManager};

    struct StaticBackend(RolePolicy);

    impl PolicyBackend for StaticBackend {
        fn role_policy(&self, _ctx: &dyn AuthContext) -> Result<RolePolicy, AuthError> {
            Ok(self.0.clone())
        }

        fn change_role_policy(
            &self,
            _ctx: &dyn AuthContext,
            _actor_id: i64,
            _change: &RoleChange,
        ) -> Result<RolePolicy, AuthError> {
            Err(AuthError::RoleInvalid(None))
        }
    }

    fn make_test_authority() -> Arc<dyn RoleAuthority> {
        let policy = RolePolicy {
            revision: 1,
            owner_id: 1,
            everyone_id: 10,
            roles: vec![Role {
                id: 10,
                name: "@everyone".into(),
                ..Role::default()
            }],
            channels: vec![ChannelPolicy {
                channel_id: 1,
                ..ChannelPolicy::default()
            }],
            ..RolePolicy::default()
        };
        let auth = Arc::new(
            Authority::new(
                &noxa_authorization::Background,
                StaticBackend(policy),
                |_: &dyn AuthContext, _: &RoleEvaluator, _: &RoleEvaluator| Ok(()),
            )
            .unwrap(),
        );
        AuthorityAdapter::new(auth)
    }

    #[tokio::test]
    async fn tree_mu_serializes_async_write_against_lifecycle_readers() {
        let sm = Arc::new(StateManager::new());
        let mgr = ChannelManager::new(None, Arc::clone(&sm));
        sm.add_channel(Channel {
            channel_id: 1,
            channel_type: ChannelType::Permanent.as_i64(),
            ..Channel::default()
        });
        sm.add_client(Client {
            client_id: "c1".into(),
            ..Client::default()
        });

        let write_guard = mgr.tree_mu.write().await;
        let completed = Arc::new(AtomicBool::new(false));
        let completed_bg = Arc::clone(&completed);
        let mgr_bg = Arc::clone(&mgr);
        let task = tokio::spawn(async move {
            mgr_bg
                .move_client_within_capacity("c1", 1, None)
                .await
                .unwrap();
            completed_bg.store(true, Ordering::SeqCst);
        });

        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(
            !completed.load(Ordering::SeqCst),
            "move_client_within_capacity bypassed tree_mu write lock"
        );
        drop(write_guard);

        tokio::time::timeout(Duration::from_secs(1), task)
            .await
            .unwrap()
            .unwrap();
        assert!(completed.load(Ordering::SeqCst));
    }

    #[test]
    fn sync_fallback_timer_fires_once_without_rearming() {
        let auth = make_test_authority();
        let sm = Arc::new(StateManager::new());
        let mgr = ChannelManager::new(None, Arc::clone(&sm));
        sm.add_channel(Channel {
            channel_id: 1,
            channel_type: ChannelType::Temporary.as_i64(),
            ..Channel::default()
        });
        *mgr.tree_mu.blocking_write() = Some(auth);
        mgr.set_cleanup_delay(Duration::from_millis(20));

        // Arm outside any Tokio runtime -> uses std::thread fallback.
        mgr.start_cleanup_watcher_locked(1, true);
        assert_eq!(mgr.cleanup_timer_count(), 1);

        // Wait for timer to fire; it must clear the timer and NOT re-arm.
        std::thread::sleep(Duration::from_millis(120));
        assert_eq!(
            mgr.cleanup_timer_count(),
            0,
            "sync fallback re-armed without tokio runtime"
        );
    }

    #[tokio::test]
    async fn temp_prune_recovers_closed_authority_via_reload_after_transient_error() {
        use std::sync::atomic::AtomicUsize;

        let initial_policy = RolePolicy {
            revision: 1,
            owner_id: 1,
            everyone_id: 10,
            roles: vec![Role {
                id: 10,
                name: "@everyone".into(),
                ..Role::default()
            }],
            channels: vec![ChannelPolicy {
                channel_id: 1,
                ..ChannelPolicy::default()
            }],
            ..RolePolicy::default()
        };

        struct ToggleBackend {
            healthy: Arc<AtomicBool>,
            policy: Arc<std::sync::Mutex<RolePolicy>>,
        }

        impl PolicyBackend for ToggleBackend {
            fn role_policy(&self, _ctx: &dyn AuthContext) -> Result<RolePolicy, AuthError> {
                if !self.healthy.load(Ordering::SeqCst) {
                    return Err(AuthError::Unavailable(Some("transient db outage".into())));
                }
                Ok(self.policy.lock().unwrap().clone())
            }

            fn change_role_policy(
                &self,
                _ctx: &dyn AuthContext,
                _actor_id: i64,
                _change: &RoleChange,
            ) -> Result<RolePolicy, AuthError> {
                Err(AuthError::RoleInvalid(None))
            }
        }

        let healthy = Arc::new(AtomicBool::new(true));
        let policy_store = Arc::new(std::sync::Mutex::new(initial_policy.clone()));
        let sm = Arc::new(StateManager::new());
        let sm_reconcile = Arc::clone(&sm);

        let real_auth = Arc::new(
            Authority::new(
                &noxa_authorization::Background,
                ToggleBackend {
                    healthy: Arc::clone(&healthy),
                    policy: Arc::clone(&policy_store),
                },
                move |_: &dyn AuthContext, _: &RoleEvaluator, next: &RoleEvaluator| {
                    if !next.policy().channels.iter().any(|c| c.channel_id == 1) {
                        sm_reconcile.remove_channels(&[1]);
                    }
                    Ok(())
                },
            )
            .unwrap(),
        );

        struct PruneWrapper<R> {
            inner: Arc<Authority<ToggleBackend, R>>,
            healthy: Arc<AtomicBool>,
            policy_store: Arc<std::sync::Mutex<RolePolicy>>,
            prune_attempts: AtomicUsize,
            reload_calls: AtomicUsize,
        }

        impl<R> RoleAuthority for PruneWrapper<R>
        where
            R: Fn(&dyn AuthContext, &RoleEvaluator, &RoleEvaluator) -> Result<(), AuthError>
                + Send
                + Sync
                + 'static,
        {
            fn role_policy(&self) -> Result<RolePolicy, AuthError> {
                self.inner.role_policy(&noxa_authorization::Background)
            }

            fn reload(&self) -> Result<(), AuthError> {
                self.reload_calls.fetch_add(1, Ordering::SeqCst);
                self.inner.reload(&noxa_authorization::Background)
            }

            fn change_lifecycle_policy(
                &self,
                expected_revision: i64,
                _commit: Box<dyn FnOnce() -> Result<RolePolicy, CommitError> + Send>,
            ) -> Result<RolePolicy, AuthError> {
                let attempt = self.prune_attempts.fetch_add(1, Ordering::SeqCst);
                let healthy = Arc::clone(&self.healthy);
                let policy_store = Arc::clone(&self.policy_store);
                self.inner.change_lifecycle_policy(
                    &noxa_authorization::Background,
                    expected_revision,
                    move |_| {
                        if attempt == 0 || !healthy.load(Ordering::SeqCst) {
                            // Simulate DB outage closing the real Authority evaluator.
                            healthy.store(false, Ordering::SeqCst);
                            return Err(CommitError::from(AuthError::Unavailable(Some(
                                "transient db error".into(),
                            ))));
                        }
                        let mut p = policy_store.lock().unwrap();
                        p.revision += 1;
                        p.channels.retain(|c| c.channel_id != 1);
                        Ok(p.clone())
                    },
                )
            }
        }

        let wrapper = Arc::new(PruneWrapper {
            inner: Arc::clone(&real_auth),
            healthy: Arc::clone(&healthy),
            policy_store: Arc::clone(&policy_store),
            prune_attempts: AtomicUsize::new(0),
            reload_calls: AtomicUsize::new(0),
        });

        let mgr = ChannelManager::new(None, Arc::clone(&sm));
        mgr.set_cleanup_delay(Duration::from_millis(25));
        mgr.enable_role_mode(Some(Arc::clone(&wrapper) as Arc<dyn RoleAuthority>))
            .await;

        sm.add_channel(Channel {
            channel_id: 1,
            channel_type: ChannelType::Temporary.as_i64(),
            ..Channel::default()
        });
        sm.add_client(Client {
            client_id: "u1".into(),
            ..Client::default()
        });
        mgr.move_client_within_capacity("u1", 1, None)
            .await
            .unwrap();
        mgr.leave_client("u1").await.unwrap();

        // Wait for attempt 1 to fail and close the real Authority evaluator.
        for _ in 0..50 {
            if wrapper.prune_attempts.load(Ordering::SeqCst) >= 1
                && wrapper.reload_calls.load(Ordering::SeqCst) >= 1
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(wrapper.prune_attempts.load(Ordering::SeqCst) >= 1);
        assert!(
            matches!(wrapper.role_policy(), Err(AuthError::Unavailable(_))),
            "expected failed prune to close Authority evaluator"
        );

        // Restore DB health -> retry tick must trigger reload(), restore role_policy(),
        // and prune channel 1!
        healthy.store(true, Ordering::SeqCst);
        for _ in 0..80 {
            if sm.get_channel(1).is_none() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        assert!(
            sm.get_channel(1).is_none(),
            "temporary channel was not pruned after authority recovery"
        );
        let recovered = wrapper
            .role_policy()
            .expect("authority role_policy restored after recovery reload");
        assert_eq!(recovered.revision, 2);
        assert!(wrapper.reload_calls.load(Ordering::SeqCst) >= 2);
        mgr.close();
    }
}
