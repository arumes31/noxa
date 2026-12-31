//! Per-client non-blocking broadcast fan-out and channel-tree snapshots: port
//! of `internal/broadcast`.

pub mod snapshot;

pub use snapshot::{
    ChannelAccess, ChannelNode, ClientInfo, IntegrationDevice, IntegrationEvent,
    IntegrationSpeaking, OwnChannelMove, RoleAppearance, TreeSnapshot, build_snapshot,
};

use std::collections::BTreeMap;
use std::fmt;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock, Weak};
use std::time::Duration;

use noxa_state::Manager;
use tokio::sync::{Notify, mpsc};

/// Per-client outbound channel capacity. When a policy change ends, all chat
/// that waited for it arrives at once; Go's 16 entries lost some of it.
pub const CLIENT_BUFFER_SIZE: usize = 256;

/// Bytes that may wait for one client. A single larger event still goes into an
/// empty queue.
pub const CLIENT_BUFFER_BYTES: usize = 1024 * 1024;

/// One event, shared by the queues of all its recipients.
pub type Payload = Arc<[u8]>;

/// The receiving end of a client's queue.
#[derive(Debug)]
pub struct Receiver {
    rx: mpsc::Receiver<Payload>,
    bytes: Arc<AtomicUsize>,
}

impl Receiver {
    pub async fn recv(&mut self) -> Option<Payload> {
        let payload = self.rx.recv().await?;
        self.bytes.fetch_sub(payload.len(), Ordering::AcqRel);
        Some(payload)
    }

    pub fn try_recv(&mut self) -> Result<Payload, mpsc::error::TryRecvError> {
        let payload = self.rx.try_recv()?;
        self.bytes.fetch_sub(payload.len(), Ordering::AcqRel);
        Ok(payload)
    }
}

/// Default grace period before a stuck full queue triggers overflow.
pub const DEFAULT_OVERFLOW_GRACE: Duration = Duration::from_secs(2);

/// Maximum grace periods a queue may remain full while moving before overflow.
pub const OVERFLOW_ROUNDS: usize = 3;

/// Errors returned by [`Broadcaster`] operations, with Go's exact messages.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    NotRegistered,
    ChannelFull,
    AlreadyRegistered,
    Closed,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotRegistered => f.write_str("client not registered for broadcasts"),
            Self::ChannelFull => f.write_str("client broadcast channel is full"),
            Self::AlreadyRegistered => f.write_str("client already registered for broadcasts"),
            Self::Closed => f.write_str("broadcaster is closed"),
        }
    }
}

impl std::error::Error for Error {}

/// Operational snapshot of fan-out delivery and drop counters.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    pub clients: usize,
    pub delivered: u64,
    pub dropped: u64,
}

/// Optional telemetry hooks.
#[derive(Default)]
pub struct Observers {
    pub observe_client_backlog: Option<Arc<dyn Fn(usize) + Send + Sync>>,
}

type EventTap = Arc<dyn Fn(&str, &[u8]) + Send + Sync>;
type ClientCallback = Arc<dyn Fn(&str) + Send + Sync>;
type RecoversCheck = Arc<dyn Fn(&str, &[u8]) -> bool + Send + Sync>;

struct QueueState {
    sent: u64,
    watching: bool,
    lossy: bool,
}

struct ClientQueue {
    tx: mpsc::Sender<Payload>,
    bytes: Arc<AtomicUsize>,
    cancel: Arc<Notify>,
    dropped: AtomicU64,
    state: Mutex<QueueState>,
}

struct Registry {
    closed: bool,
    clients: BTreeMap<String, Arc<ClientQueue>>,
    tap: Option<EventTap>,
    overflow: Option<ClientCallback>,
    resync: Option<ClientCallback>,
    recovers: Option<RecoversCheck>,
}

struct Inner {
    sm: Option<Arc<Manager>>,
    runtime: Option<tokio::runtime::Handle>,
    observe_client_backlog: Option<Arc<dyn Fn(usize) + Send + Sync>>,
    overflow_grace: RwLock<Duration>,
    send_mu: Mutex<()>,
    registry: RwLock<Registry>,
    delivered: AtomicU64,
    dropped: AtomicU64,
}

/// Maintains per-client bounded outbound queues and fans out events without
/// blocking producers on slow consumers.
#[derive(Clone)]
pub struct Broadcaster {
    inner: Arc<Inner>,
}

impl Broadcaster {
    #[must_use]
    pub fn new(sm: Option<Arc<Manager>>, observers: Observers) -> Self {
        Self {
            inner: Arc::new(Inner {
                sm,
                runtime: tokio::runtime::Handle::try_current().ok(),
                observe_client_backlog: observers.observe_client_backlog,
                overflow_grace: RwLock::new(DEFAULT_OVERFLOW_GRACE),
                send_mu: Mutex::new(()),
                registry: RwLock::new(Registry {
                    closed: false,
                    clients: BTreeMap::new(),
                    tap: None,
                    overflow: None,
                    resync: None,
                    recovers: None,
                }),
                delivered: AtomicU64::new(0),
                dropped: AtomicU64::new(0),
            }),
        }
    }

    /// Overrides the overflow grace window (used by tests).
    pub fn set_overflow_grace(&self, grace: Duration) {
        *self.inner.overflow_grace.write().expect("lock") = grace;
    }

    pub fn register(&self, client_id: &str) -> Result<Receiver, Error> {
        let mut reg = self.inner.registry.write().expect("lock");
        if reg.closed {
            return Err(Error::Closed);
        }
        if reg.clients.contains_key(client_id) {
            return Err(Error::AlreadyRegistered);
        }
        let (tx, rx) = mpsc::channel(CLIENT_BUFFER_SIZE);
        let bytes = Arc::new(AtomicUsize::new(0));
        reg.clients.insert(
            client_id.to_owned(),
            Arc::new(ClientQueue {
                tx,
                bytes: Arc::clone(&bytes),
                cancel: Arc::new(Notify::new()),
                dropped: AtomicU64::new(0),
                state: Mutex::new(QueueState {
                    sent: 0,
                    watching: false,
                    lossy: false,
                }),
            }),
        );
        Ok(Receiver { rx, bytes })
    }

    pub fn unregister(&self, client_id: &str) {
        let removed = self
            .inner
            .registry
            .write()
            .expect("lock")
            .clients
            .remove(client_id);
        if let Some(queue) = removed {
            queue.cancel.notify_waiters();
        }
    }

    pub fn broadcast_to_channel(&self, channel_id: i64, payload: &[u8]) {
        let _send_guard = self.inner.send_mu.lock().expect("lock");
        let Some(sm) = &self.inner.sm else {
            return;
        };
        let members = sm.channel_members(channel_id);
        let payload = &Payload::from(payload);
        let depths = {
            let reg = self.inner.registry.read().expect("lock");
            if reg.closed {
                return;
            }
            let mut depths = Vec::with_capacity(members.len());
            for c in &members {
                if let Some(queue) = reg.clients.get(&c.client_id)
                    && let Some(depth) = self.try_send(&reg, queue, &c.client_id, payload).1
                {
                    depths.push(depth);
                }
            }
            depths
        };
        drop(_send_guard);
        self.observe_backlogs(&depths);
    }

    pub fn broadcast_to_client(&self, client_id: &str, payload: &[u8]) -> Result<(), Error> {
        self.share_with_client(client_id, &payload.into())
    }

    /// Like [`Self::broadcast_to_client`], without a copy for each recipient.
    pub fn share_with_client(&self, client_id: &str, payload: &Payload) -> Result<(), Error> {
        let _send_guard = self.inner.send_mu.lock().expect("lock");
        let (sent, depth) = {
            let reg = self.inner.registry.read().expect("lock");
            if reg.closed {
                return Err(Error::Closed);
            }
            let queue = reg.clients.get(client_id).ok_or(Error::NotRegistered)?;
            self.try_send(&reg, queue, client_id, payload)
        };
        drop(_send_guard);
        if let Some(depth) = depth {
            self.observe_backlogs(&[depth]);
        }
        if sent {
            Ok(())
        } else {
            Err(Error::ChannelFull)
        }
    }

    pub fn set_overflow_handler(&self, handler: Option<ClientCallback>) {
        self.inner.registry.write().expect("lock").overflow = handler;
    }

    pub fn set_resync_handler(
        &self,
        handler: Option<ClientCallback>,
        recovers: Option<RecoversCheck>,
    ) {
        let mut reg = self.inner.registry.write().expect("lock");
        reg.resync = handler;
        reg.recovers = recovers;
    }

    pub fn set_event_tap(&self, tap: Option<EventTap>) {
        self.inner.registry.write().expect("lock").tap = tap;
    }

    /// Wraps `payload` in `{"type":event_type,"data":<payload>}` matching Go's
    /// `encoding/json` (`null` for empty payload, compacted JSON with HTML
    /// escaping) and fans out to all registered clients, invoking the event tap
    /// first.
    pub fn broadcast_event(&self, event_type: &str, payload: &[u8]) {
        let mut wrapped = Vec::with_capacity(event_type.len() + payload.len() + 24);
        wrapped.extend_from_slice(br#"{"type":"#);
        noxa_gocompat_json::write_string(&mut wrapped, event_type);
        wrapped.extend_from_slice(br#","data":"#);
        let raw = (!payload.is_empty()).then_some(payload);
        if let Err(err) = noxa_gocompat_json::marshal_raw(&mut wrapped, raw, 2) {
            tracing::error!(event_type, error = %err, "broadcast: failed to marshal event envelope");
            return;
        }
        wrapped.push(b'}');
        let wrapped = Payload::from(wrapped);

        let _send_guard = self.inner.send_mu.lock().expect("lock");
        let tap = self.inner.registry.read().expect("lock").tap.clone();
        if let Some(tap) = tap {
            tap(event_type, payload);
        }
        let depths = {
            let reg = self.inner.registry.read().expect("lock");
            if reg.closed {
                Vec::new()
            } else {
                let mut depths = Vec::with_capacity(reg.clients.len());
                for (id, queue) in &reg.clients {
                    if let Some(depth) = self.try_send(&reg, queue, id, &wrapped).1 {
                        depths.push(depth);
                    }
                }
                depths
            }
        };
        drop(_send_guard);
        self.observe_backlogs(&depths);
    }

    #[must_use]
    pub fn client_count(&self) -> usize {
        self.inner.registry.read().expect("lock").clients.len()
    }

    #[must_use]
    pub fn stats(&self) -> Stats {
        let clients = self.inner.registry.read().expect("lock").clients.len();
        Stats {
            clients,
            delivered: self.inner.delivered.load(Ordering::SeqCst),
            dropped: self.inner.dropped.load(Ordering::SeqCst),
        }
    }

    pub fn close(&self) {
        let removed: Vec<Arc<ClientQueue>> = {
            let mut reg = self.inner.registry.write().expect("lock");
            if reg.closed {
                return;
            }
            reg.closed = true;
            std::mem::take(&mut reg.clients).into_values().collect()
        };
        for queue in removed {
            queue.cancel.notify_waiters();
        }
    }

    fn observe_backlogs(&self, depths: &[usize]) {
        if let Some(obs) = &self.inner.observe_client_backlog {
            for &depth in depths {
                obs(depth);
            }
        }
    }

    fn try_send(
        &self,
        reg: &Registry,
        queue: &Arc<ClientQueue>,
        client_id: &str,
        payload: &Payload,
    ) -> (bool, Option<usize>) {
        // `send_mu` is held, so only the receiver changes the number meanwhile.
        let waiting = queue.bytes.load(Ordering::Acquire);
        if waiting > 0 && waiting + payload.len() > CLIENT_BUFFER_BYTES {
            self.note_drop(reg, queue, client_id, payload);
            return (false, Some(CLIENT_BUFFER_SIZE));
        }
        // Counted before the receiver can subtract it.
        queue.bytes.fetch_add(payload.len(), Ordering::AcqRel);
        let sent = queue.tx.try_send(Arc::clone(payload));
        if sent.is_err() {
            queue.bytes.fetch_sub(payload.len(), Ordering::AcqRel);
        }
        match sent {
            Ok(()) => {
                queue.state.lock().expect("lock").sent += 1;
                self.inner.delivered.fetch_add(1, Ordering::SeqCst);
                let depth = CLIENT_BUFFER_SIZE.saturating_sub(queue.tx.capacity());
                (true, Some(depth))
            }
            Err(mpsc::error::TrySendError::Full(_)) => {
                self.note_drop(reg, queue, client_id, payload);
                (false, Some(CLIENT_BUFFER_SIZE))
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {
                queue.cancel.notify_waiters();
                (false, None)
            }
        }
    }

    fn note_drop(&self, reg: &Registry, queue: &Arc<ClientQueue>, client_id: &str, payload: &[u8]) {
        self.inner.dropped.fetch_add(1, Ordering::SeqCst);
        let client_drops = queue.dropped.fetch_add(1, Ordering::SeqCst) + 1;

        let has_handlers = reg.overflow.is_some() || reg.resync.is_some();
        let handle = if has_handlers {
            tokio::runtime::Handle::try_current()
                .ok()
                .or_else(|| self.inner.runtime.clone())
        } else {
            None
        };
        if has_handlers && handle.is_none() {
            tracing::warn!(
                client_id,
                "broadcast: overflow/resync watcher skipped because no tokio runtime handle is available"
            );
        }

        let start_watch = {
            let mut st = queue.state.lock().expect("lock");
            if !st.lossy
                && reg
                    .recovers
                    .as_ref()
                    .is_none_or(|rec| !rec(client_id, payload))
            {
                st.lossy = true;
            }
            if !st.watching && handle.is_some() {
                st.watching = true;
                Some(st.sent)
            } else {
                None
            }
        };

        if let (Some(sent), Some(handle)) = (start_watch, handle) {
            let inner = Arc::clone(&self.inner);
            let q = Arc::downgrade(queue);
            let cancel = Arc::clone(&queue.cancel);
            let id = client_id.to_owned();
            let grace = *self.inner.overflow_grace.read().expect("lock");
            let overflow = reg.overflow.clone();
            let resync = reg.resync.clone();
            handle.spawn(async move {
                watch_overflow(inner, q, cancel, id, sent, grace, overflow, resync).await;
            });
        }

        if client_drops == 1 || (client_drops & (client_drops - 1)) == 0 {
            tracing::warn!(
                client_id,
                client_drops,
                "broadcast: client channel full, dropping message"
            );
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn watch_overflow(
    inner: Arc<Inner>,
    weak_queue: Weak<ClientQueue>,
    cancel: Arc<Notify>,
    client_id: String,
    mut sent: u64,
    grace: Duration,
    overflow: Option<ClientCallback>,
    resync: Option<ClientCallback>,
) {
    for rounds in 1.. {
        tokio::select! {
            _ = tokio::time::sleep(grace) => {}
            _ = cancel.notified() => return,
        }
        let Some(queue) = weak_queue.upgrade() else {
            return;
        };
        let (gone, progressed, full, lossy) = {
            let _send_guard = inner.send_mu.lock().expect("lock");
            let gone = queue.tx.is_closed() || {
                let reg = inner.registry.read().expect("lock");
                reg.closed
                    || reg
                        .clients
                        .get(&client_id)
                        .is_none_or(|cur| !Arc::ptr_eq(cur, &queue))
            };
            let mut st = queue.state.lock().expect("lock");
            let progressed = st.sent != sent;
            sent = st.sent;
            let full = queue.tx.capacity() == 0
                || queue.bytes.load(Ordering::Acquire) >= CLIENT_BUFFER_BYTES;
            let lossy = st.lossy;
            if !full {
                st.watching = false;
                st.lossy = false;
            }
            (gone, progressed, full, lossy)
        };
        drop(queue);
        if gone {
            return;
        }
        if !full {
            if !lossy && let Some(cb) = &resync {
                cb(&client_id);
            } else if let Some(cb) = &overflow {
                cb(&client_id);
            }
            return;
        }
        if !progressed || rounds >= OVERFLOW_ROUNDS {
            if let Some(cb) = &overflow {
                cb(&client_id);
            }
            return;
        }
    }
}
