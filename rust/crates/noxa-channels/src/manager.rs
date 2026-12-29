//! Channel lifecycle coordinator, keyed mutex pools, and temporary channel
//! cleanup timers (port of `internal/channels/manager.go`).

use std::collections::{HashMap, HashSet, VecDeque};
use std::hash::Hash;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Condvar, Mutex, RwLock, Weak};
use std::time::Duration;

use noxa_state::{Channel, ChannelUpdate, Client, Error as StateError, Manager as StateManager};
use noxa_store::Store;
use tokio::runtime::Handle;
use tokio::sync::{Notify, RwLock as AsyncRwLock};
use tokio::task::AbortHandle;

use crate::error::Error;
use crate::roles::RoleAuthority;
use crate::types::ChannelType;

/// Default grace period after a temporary channel becomes empty before deletion.
pub const DEFAULT_CLEANUP_DELAY: Duration = Duration::from_secs(60);

/// Client-visible consequences of a cascaded channel deletion.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DeleteResult {
    pub root_id: i64,
    pub channel_ids: Vec<i64>,
    pub subscriber_ids: Vec<String>,
    pub members: Vec<DeletedMember>,
}

/// Client whose membership was reset because its channel was deleted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeletedMember {
    pub client_id: String,
    pub channel_id: i64,
}

pub(crate) enum TimerHandle {
    Tokio(AbortHandle),
    Thread(Arc<(Mutex<bool>, Condvar)>),
}

impl TimerHandle {
    pub(crate) fn stop(&self) {
        match self {
            Self::Tokio(handle) => handle.abort(),
            Self::Thread(pair) => {
                let (lock, cvar) = &**pair;
                let mut stopped = lock.lock().unwrap_or_else(|e| e.into_inner());
                *stopped = true;
                cvar.notify_all();
            }
        }
    }
}

pub(crate) struct CleanupTimer {
    pub(crate) generation: u64,
    pub(crate) handle: TimerHandle,
}

struct KeyedSlot {
    locked: Mutex<bool>,
    cvar: Condvar,
}

struct KeyedPoolEntry {
    slot: Arc<KeyedSlot>,
    refs: usize,
}

/// Pure safe bounded-lifetime keyed mutex pool matching Go's `keyedMutexPool`
/// (entries are removed only after no waiter still holds a reference).
pub(crate) struct SafeKeyedPool<K: Eq + Hash + Clone> {
    entries: Mutex<HashMap<K, KeyedPoolEntry>>,
}

impl<K: Eq + Hash + Clone> Default for SafeKeyedPool<K> {
    fn default() -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
        }
    }
}

pub(crate) struct SafeKeyedGuard<K: Eq + Hash + Clone> {
    pool: Arc<SafeKeyedPool<K>>,
    key: K,
    slot: Arc<KeyedSlot>,
}

impl<K: Eq + Hash + Clone> Drop for SafeKeyedGuard<K> {
    fn drop(&mut self) {
        {
            let mut locked = self.slot.locked.lock().unwrap_or_else(|e| e.into_inner());
            *locked = false;
            self.slot.cvar.notify_one();
        }
        let mut map = self.pool.entries.lock().unwrap_or_else(|e| e.into_inner());
        let remove = if let Some(entry) = map.get_mut(&self.key) {
            entry.refs = entry.refs.saturating_sub(1);
            entry.refs == 0
        } else {
            false
        };
        if remove {
            map.remove(&self.key);
        }
    }
}

impl<K: Eq + Hash + Clone> SafeKeyedPool<K> {
    pub(crate) fn lock(self: &Arc<Self>, key: K) -> SafeKeyedGuard<K> {
        let slot = {
            let mut map = self.entries.lock().unwrap_or_else(|e| e.into_inner());
            let entry = map.entry(key.clone()).or_insert_with(|| KeyedPoolEntry {
                slot: Arc::new(KeyedSlot {
                    locked: Mutex::new(false),
                    cvar: Condvar::new(),
                }),
                refs: 0,
            });
            entry.refs += 1;
            Arc::clone(&entry.slot)
        };

        let mut locked = slot.locked.lock().unwrap_or_else(|e| e.into_inner());
        while *locked {
            locked = slot.cvar.wait(locked).unwrap_or_else(|e| e.into_inner());
        }
        *locked = true;
        drop(locked);

        SafeKeyedGuard {
            pool: Arc::clone(self),
            key,
            slot,
        }
    }
}

pub(crate) struct TimerState {
    pub(crate) timers: HashMap<i64, CleanupTimer>,
    pub(crate) next_generation: u64,
    pub(crate) cleanup_stopped: bool,
    pub(crate) cleanup_delay: Duration,
}

/// Coordinates channel lifecycle across PostgreSQL (`Store`), in-memory state
/// (`state::Manager`), and role policy (`RoleAuthority`).
pub struct ChannelManager {
    pub(crate) store: Option<Arc<Store>>,
    pub(crate) state: Arc<StateManager>,
    pub(crate) public_pool_pending: AtomicBool,
    pub(crate) public_pool_wake: Notify,
    pub(crate) timers: Mutex<TimerState>,
    pub(crate) tree_mu: AsyncRwLock<Option<Arc<dyn RoleAuthority>>>,
    pub(crate) channel_locks: Arc<SafeKeyedPool<i64>>,
    pub(crate) client_locks: Arc<SafeKeyedPool<String>>,
    self_weak: RwLock<Weak<Self>>,
}

impl ChannelManager {
    /// Constructs a [`ChannelManager`] wired to optional `store` and `state`.
    #[must_use]
    pub fn new(store: Option<Arc<Store>>, state: Arc<StateManager>) -> Arc<Self> {
        let mgr = Arc::new(Self {
            store,
            state,
            public_pool_pending: AtomicBool::new(false),
            public_pool_wake: Notify::new(),
            timers: Mutex::new(TimerState {
                timers: HashMap::new(),
                next_generation: 0,
                cleanup_stopped: false,
                cleanup_delay: DEFAULT_CLEANUP_DELAY,
            }),
            tree_mu: AsyncRwLock::new(None),
            channel_locks: Arc::new(SafeKeyedPool::default()),
            client_locks: Arc::new(SafeKeyedPool::default()),
            self_weak: RwLock::new(Weak::new()),
        });
        *mgr.self_weak.write().unwrap_or_else(|e| e.into_inner()) = Arc::downgrade(&mgr);
        mgr
    }

    pub(crate) fn upgrade_self(&self) -> Option<Arc<Self>> {
        self.self_weak
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .upgrade()
    }

    /// Sets the grace period an empty temporary channel survives before
    /// pruning. A zero duration restores [`DEFAULT_CLEANUP_DELAY`].
    pub fn set_cleanup_delay(&self, d: Duration) {
        let mut st = self.timers.lock().unwrap_or_else(|e| e.into_inner());
        st.cleanup_delay = if d.is_zero() {
            DEFAULT_CLEANUP_DELAY
        } else {
            d
        };
    }

    /// Returns the number of currently armed cleanup timers.
    #[must_use]
    pub fn cleanup_timer_count(&self) -> usize {
        self.timers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .timers
            .len()
    }

    /// Acquires channel lifecycle locks in ascending deduplicated ID order.
    pub(crate) fn lock_channels(&self, channel_ids: &[i64]) -> Vec<SafeKeyedGuard<i64>> {
        let mut ids: Vec<i64> = channel_ids.iter().copied().filter(|&id| id > 0).collect();
        ids.sort_unstable();
        ids.dedup();
        ids.into_iter()
            .map(|id| self.channel_locks.lock(id))
            .collect()
    }

    /// Loads all persisted channels from PostgreSQL into `state::Manager`,
    /// arming cleanup watchers for empty temporary leaves (once role mode is
    /// enabled).
    pub async fn load_into_state(&self) -> Result<usize, Error> {
        let role_auth = self.tree_mu.write().await;
        let persisted = self
            .load_channel_states()
            .await
            .map_err(|e| Error::store(format!("querying channels: {e}")))?;

        let mut temporary_ids = Vec::new();
        for ch in &persisted {
            self.state.add_channel(ch.clone());
            if ch.channel_type == ChannelType::Temporary.as_i64() {
                temporary_ids.push(ch.channel_id);
            }
        }
        for channel_id in temporary_ids {
            let _guards = self.lock_channels(&[channel_id]);
            self.reconcile_cleanup_watcher_locked(channel_id, role_auth.is_some());
        }
        let count = persisted.len();
        drop(role_auth);

        tracing::info!(count, "channels loaded into state");
        Ok(count)
    }

    /// Atomically moves `client_id` to `target_channel_id` within channel
    /// capacity, updating cleanup watchers for source and target channels.
    /// `after_move` runs before lifecycle locks are released and must not
    /// re-enter [`ChannelManager`].
    pub async fn move_client_within_capacity(
        &self,
        client_id: &str,
        target_channel_id: i64,
        after_move: Option<&mut (dyn FnMut(i64) + Send)>,
    ) -> Result<i64, Error> {
        let _wake = PublicPoolWakeGuard(self);
        let role_auth = self.tree_mu.read().await;
        let _client_guard = self.client_locks.lock(client_id.to_owned());

        let (old_channel_id, _) = self
            .state
            .client_channel_state(client_id)
            .ok_or(StateError::ClientNotFound)?;
        let _channel_guards = self.lock_channels(&[old_channel_id, target_channel_id]);

        self.state
            .move_client_within_capacity(client_id, target_channel_id)?;
        self.cancel_cleanup_locked(target_channel_id);
        if old_channel_id != 0 && old_channel_id != target_channel_id {
            self.reconcile_cleanup_watcher_locked(old_channel_id, role_auth.is_some());
        }
        if let Some(cb) = after_move {
            cb(old_channel_id);
        }
        Ok(old_channel_id)
    }

    /// Atomically removes `client_id` from its current channel and reconciles
    /// temporary-channel cleanup.
    pub async fn leave_client(&self, client_id: &str) -> Result<i64, Error> {
        let _wake = PublicPoolWakeGuard(self);
        let role_auth = self.tree_mu.read().await;
        let _client_guard = self.client_locks.lock(client_id.to_owned());

        let (old_channel_id, _) = self
            .state
            .client_channel_state(client_id)
            .ok_or(StateError::ClientNotFound)?;
        if old_channel_id == 0 {
            return Err(Error::State(StateError::NotInChannel));
        }
        let _channel_guards = self.lock_channels(&[old_channel_id]);
        self.state.leave_channel(client_id)?;
        self.reconcile_cleanup_watcher_locked(old_channel_id, role_auth.is_some());
        Ok(old_channel_id)
    }

    /// Atomically removes a disconnected client from state and reconciles the
    /// channel it occupied.
    pub async fn remove_client(&self, client_id: &str) -> Result<Client, Error> {
        let _wake = PublicPoolWakeGuard(self);
        let role_auth = self.tree_mu.read().await;
        let _client_guard = self.client_locks.lock(client_id.to_owned());

        let snapshot = self
            .state
            .get_client(client_id)
            .ok_or(StateError::ClientNotFound)?;
        let _channel_guards = self.lock_channels(&[snapshot.channel_id]);
        let removed = self
            .state
            .remove_client(client_id)
            .ok_or(StateError::ClientNotFound)?;
        if removed.channel_id != 0 {
            self.reconcile_cleanup_watcher_locked(removed.channel_id, role_auth.is_some());
        }
        Ok(removed)
    }

    /// Runs a bounded channel-specific operation while deletion and
    /// same-channel lifecycle mutation are excluded.
    pub async fn with_channel_lifecycle<F>(
        &self,
        channel_id: i64,
        operation: F,
    ) -> Result<(), Error>
    where
        F: FnOnce() -> Result<(), Error>,
    {
        let _role_auth = self.tree_mu.read().await;
        let _channel_guards = self.lock_channels(&[channel_id]);
        if self.state.get_channel(channel_id).is_none() {
            return Err(Error::ChannelNotFound);
        }
        operation()
    }

    /// Runs an asynchronous channel-specific operation while channel deletion
    /// and same-channel lifecycle mutation are excluded.
    pub async fn with_channel_lifecycle_async<F, Fut, T, E>(
        self: &Arc<Self>,
        channel_id: i64,
        operation: F,
    ) -> Result<Result<T, E>, Error>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Result<T, E>>,
    {
        let _role_auth = self.tree_mu.read().await;
        let this = Arc::clone(self);
        let _channel_guards =
            tokio::task::spawn_blocking(move || this.lock_channels(&[channel_id]))
                .await
                .map_err(|e| Error::store(format!("channel lifecycle lock task failed: {e}")))?;
        if self.state.get_channel(channel_id).is_none() {
            return Err(Error::ChannelNotFound);
        }
        Ok(operation().await)
    }

    /// Runs a bounded channel-specific optional operation, returning
    /// [`Error::InvalidSpec`] when `None` (mirroring Go's nil callback guard).
    pub async fn with_channel_lifecycle_opt(
        &self,
        channel_id: i64,
        operation: Option<Box<dyn FnOnce() -> Result<(), Error> + Send>>,
    ) -> Result<(), Error> {
        let Some(op) = operation else {
            return Err(Error::invalid_spec("channel lifecycle operation is nil"));
        };
        self.with_channel_lifecycle(channel_id, op).await
    }

    /// Permanently stops cleanup and cancels all pending timers.
    pub fn close(&self) {
        let mut st = self.timers.lock().unwrap_or_else(|e| e.into_inner());
        st.cleanup_stopped = true;
        cancel_all_cleanup_locked(&mut st);
    }

    pub(crate) fn reconcile_cleanup_watcher_locked(
        &self,
        channel_id: i64,
        has_role_authority: bool,
    ) {
        let eligible = self.state.get_channel(channel_id).is_some_and(|ch| {
            ch.channel_type == ChannelType::Temporary.as_i64()
                && self.state.channel_members(channel_id).is_empty()
                && self.state_channel_subtree_ids(channel_id).len() == 1
        });
        if eligible {
            self.start_cleanup_watcher_locked(channel_id, has_role_authority);
        } else {
            self.cancel_cleanup_locked(channel_id);
        }
    }

    pub(crate) fn start_cleanup_watcher_locked(&self, channel_id: i64, has_role_authority: bool) {
        if !has_role_authority {
            return;
        }
        let Some(weak_mgr) = self.upgrade_self().map(|arc| Arc::downgrade(&arc)) else {
            return;
        };

        let (delay, generation) = {
            let mut st = self.timers.lock().unwrap_or_else(|e| e.into_inner());
            if st.cleanup_stopped {
                return;
            }
            if let Some(existing) = st.timers.remove(&channel_id) {
                existing.handle.stop();
            }
            let delay = if st.cleanup_delay.is_zero() {
                DEFAULT_CLEANUP_DELAY
            } else {
                st.cleanup_delay
            };
            st.next_generation = st.next_generation.wrapping_add(1);
            let generation = st.next_generation;

            let handle = if let Ok(rt) = Handle::try_current() {
                let weak_clone = Weak::clone(&weak_mgr);
                let task = rt.spawn(async move {
                    tokio::time::sleep(delay).await;
                    if let Some(mgr) = weak_clone.upgrade() {
                        mgr.cleanup_callback(channel_id, generation).await;
                    }
                });
                TimerHandle::Tokio(task.abort_handle())
            } else {
                let pair = Arc::new((Mutex::new(false), Condvar::new()));
                let pair_clone = Arc::clone(&pair);
                let weak_clone = Weak::clone(&weak_mgr);
                std::thread::spawn(move || {
                    let (lock, cvar) = &*pair_clone;
                    let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                    let (stopped, _) = cvar
                        .wait_timeout_while(guard, delay, |stopped| !*stopped)
                        .unwrap_or_else(|e| e.into_inner());
                    if *stopped {
                        return;
                    }
                    drop(stopped);
                    if let Some(mgr) = weak_clone.upgrade() {
                        mgr.cleanup_callback_sync(channel_id, generation);
                    }
                });
                TimerHandle::Thread(pair)
            };

            st.timers
                .insert(channel_id, CleanupTimer { generation, handle });
            (delay, generation)
        };

        tracing::debug!(
            channel_id,
            delay_ms = delay.as_millis(),
            generation,
            "cleanup watcher scheduled"
        );
    }

    pub(crate) fn cancel_cleanup_locked(&self, channel_id: i64) {
        let mut st = self.timers.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = st.timers.remove(&channel_id) {
            existing.handle.stop();
            drop(st);
            tracing::debug!(channel_id, "cleanup watcher cancelled");
        }
    }

    pub(crate) async fn cleanup_callback(&self, channel_id: i64, expected_generation: u64) {
        let authority = self.tree_mu.read().await.clone();
        if let Some(authority) = authority {
            self.cleanup_role_channel(authority, channel_id, expected_generation)
                .await;
        }
    }

    pub(crate) fn cleanup_callback_sync(&self, channel_id: i64, expected_generation: u64) {
        let authority = self.tree_mu.blocking_read().clone();
        if let Some(authority) = authority {
            self.cleanup_role_channel_sync(&authority, channel_id, expected_generation);
        }
    }

    /// Returns all channel IDs in the subtree rooted at `channel_id` (including
    /// `channel_id` itself if present in state), guarding against cycles.
    #[must_use]
    pub fn state_channel_subtree_ids(&self, channel_id: i64) -> Vec<i64> {
        let mut children: HashMap<i64, Vec<i64>> = HashMap::new();
        let mut present: HashSet<i64> = HashSet::new();
        for ch in self.state.list_channels() {
            present.insert(ch.channel_id);
            children
                .entry(ch.parent_id)
                .or_default()
                .push(ch.channel_id);
        }
        let mut ids = Vec::with_capacity(1);
        let mut queue = VecDeque::from([channel_id]);
        let mut seen = HashSet::new();
        while let Some(id) = queue.pop_front() {
            if !seen.insert(id) {
                continue;
            }
            if present.contains(&id) {
                ids.push(id);
            }
            if let Some(kids) = children.get(&id) {
                queue.extend(kids.iter().copied());
            }
        }
        ids
    }

    /// Mirrors a persisted channel row into `state::Manager`, preserving
    /// derived in-memory fields (`client_count`, `has_icon`, `recording`).
    pub fn mirror_persisted_channel(&self, ch: &Channel) {
        let has_password = !ch.password_hash.is_empty();
        if !self.state.update_channel(
            ch.channel_id,
            ChannelUpdate {
                parent_id: Some(ch.parent_id),
                name: Some(ch.name.clone()),
                topic: Some(ch.topic.clone()),
                order_index: Some(ch.order_index),
                channel_type: Some(ch.channel_type),
                max_clients: Some(ch.max_clients),
                password_hash: Some(ch.password_hash.clone()),
                has_icon: None,
                has_password: Some(has_password),
                opus_bitrate: Some(ch.opus_bitrate),
                opus_fec: Some(ch.opus_fec),
                opus_dtx: Some(ch.opus_dtx),
                opus_stereo: Some(ch.opus_stereo),
                slow_mode_seconds: Some(ch.slow_mode_seconds),
                description: Some(ch.description.clone()),
                text_only: Some(ch.text_only),
                system_kind: Some(ch.system_kind.clone()),
            },
        ) {
            self.state.add_channel(ch.clone());
        }
    }
}

impl Drop for ChannelManager {
    fn drop(&mut self) {
        self.close();
    }
}

pub(crate) fn cancel_all_cleanup_locked(st: &mut TimerState) {
    for (_, timer) in st.timers.drain() {
        timer.handle.stop();
    }
}

struct PublicPoolWakeGuard<'a>(&'a ChannelManager);

impl Drop for PublicPoolWakeGuard<'_> {
    fn drop(&mut self) {
        self.0.request_public_pool();
    }
}
