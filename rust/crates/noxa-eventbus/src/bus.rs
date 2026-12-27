//! Publish/subscribe registry and non-blocking fan-out (port of
//! `internal/eventbus/bus.go`).

use std::collections::{BTreeMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::SystemTime;

use tokio::sync::mpsc;

/// Default per-subscriber bounded queue depth.
pub const DEFAULT_BUFFER: usize = 256;

/// Default consecutive-drop eviction threshold. One burst is forgiven once the
/// buffer drains and resets the consecutive counter; a consumer that never
/// reads again is evicted.
pub const DEFAULT_MAX_DROPS: usize = 64;

/// One published server event. `data` is the JSON payload marshaled by the
/// control server for its broadcast envelope.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Event {
    /// Bus-wide publish sequence number, starting at 1.
    pub seq: u64,
    pub event_type: String,
    pub time: SystemTime,
    pub data: Vec<u8>,
}

/// Snapshot of bus counters, exported for `/metrics` and logs.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    pub subscribers: usize,
    pub published: u64,
    pub delivered: u64,
    pub dropped: u64,
    pub evicted: u64,
}

/// Immutable terminal state of a [`Subscription`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
pub enum CloseReason {
    /// Subscription is still accepting events.
    #[default]
    Open = 0,
    /// Consumer explicitly unsubscribed.
    Unsubscribed = 1,
    /// Drop policy evicted the slow consumer.
    SlowConsumer = 2,
    /// Event bus shut down.
    BusClosed = 3,
}

struct CloseState {
    closed: bool,
    reason: CloseReason,
    tx: Option<mpsc::Sender<Event>>,
}

struct SubSlot {
    id: u64,
    name: String,
    types: Option<HashSet<String>>,
    drops: AtomicU64,
    dropped: AtomicU64,
    evicting: AtomicBool,
    close_mu: Mutex<CloseState>,
}

impl SubSlot {
    fn wants(&self, event_type: &str) -> bool {
        self.types
            .as_ref()
            .is_none_or(|filter| filter.contains(event_type))
    }

    fn close(&self, reason: CloseReason) {
        let mut st = self.close_mu.lock().unwrap_or_else(|e| e.into_inner());
        if st.closed {
            return;
        }
        st.closed = true;
        st.reason = reason;
        st.tx = None;
    }

    fn close_reason(&self) -> CloseReason {
        self.close_mu
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .reason
    }

    fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::SeqCst)
    }

    fn try_send(&self, event: Event) -> TrySendOutcome {
        let st = self.close_mu.lock().unwrap_or_else(|e| e.into_inner());
        let Some(ref tx) = st.tx else {
            return TrySendOutcome::Closed;
        };
        match tx.try_send(event) {
            Ok(()) => TrySendOutcome::Sent,
            Err(mpsc::error::TrySendError::Full(_)) => TrySendOutcome::Full,
            Err(mpsc::error::TrySendError::Closed(_)) => TrySendOutcome::Closed,
        }
    }
}

enum TrySendOutcome {
    Sent,
    Full,
    Closed,
}

struct Registry {
    closed: bool,
    next_id: u64,
    subs: BTreeMap<u64, Arc<SubSlot>>,
}

struct BusInner {
    buffer: AtomicUsize,
    max_drops: AtomicUsize,
    /// Serializes concurrent publishers so every subscriber observes events in
    /// strict sequence order without blocking on slow consumers.
    publish_mu: Mutex<()>,
    mu: RwLock<Registry>,
    seq: AtomicU64,
    delivered: AtomicU64,
    dropped: AtomicU64,
    evicted: AtomicU64,
}

/// Subscriber registry and non-blocking fan-out bus.
#[derive(Clone)]
pub struct Bus {
    inner: Arc<BusInner>,
}

impl Default for Bus {
    fn default() -> Self {
        Self::new()
    }
}

impl Bus {
    /// Constructs an empty bus with [`DEFAULT_BUFFER`] and [`DEFAULT_MAX_DROPS`].
    #[must_use]
    pub fn new() -> Self {
        Self {
            inner: Arc::new(BusInner {
                buffer: AtomicUsize::new(DEFAULT_BUFFER),
                max_drops: AtomicUsize::new(DEFAULT_MAX_DROPS),
                publish_mu: Mutex::new(()),
                mu: RwLock::new(Registry {
                    closed: false,
                    next_id: 0,
                    subs: BTreeMap::new(),
                }),
                seq: AtomicU64::new(0),
                delivered: AtomicU64::new(0),
                dropped: AtomicU64::new(0),
                evicted: AtomicU64::new(0),
            }),
        }
    }

    /// Returns the default per-subscriber queue depth.
    #[must_use]
    pub fn buffer(&self) -> usize {
        self.inner.buffer.load(Ordering::SeqCst)
    }

    /// Sets the default per-subscriber queue depth (0 is clamped to 1 on subscribe).
    pub fn set_buffer(&self, buffer: usize) {
        self.inner.buffer.store(buffer, Ordering::SeqCst);
    }

    /// Returns the consecutive-drop eviction threshold.
    #[must_use]
    pub fn max_drops(&self) -> usize {
        self.inner.max_drops.load(Ordering::SeqCst)
    }

    /// Sets the consecutive-drop eviction threshold (0 is clamped to 1 on publish).
    pub fn set_max_drops(&self, max_drops: usize) {
        self.inner.max_drops.store(max_drops, Ordering::SeqCst);
    }

    /// Registers a consumer. `name` identifies it in logs; `types` filters by
    /// event type (empty = all events); `buffer == 0` uses [`Self::buffer`].
    /// Returns `None` after [`Self::close`].
    pub fn subscribe(&self, name: &str, types: &[&str], buffer: usize) -> Option<Subscription> {
        let mut reg = self.inner.mu.write().unwrap_or_else(|e| e.into_inner());
        if reg.closed {
            return None;
        }
        let mut cap = if buffer == 0 {
            self.inner.buffer.load(Ordering::SeqCst)
        } else {
            buffer
        };
        if cap < 1 {
            cap = 1;
        }
        let filter = if types.is_empty() {
            None
        } else {
            Some(types.iter().map(|&t| t.to_owned()).collect::<HashSet<_>>())
        };
        let (tx, rx) = mpsc::channel(cap);
        reg.next_id += 1;
        let id = reg.next_id;
        let slot = Arc::new(SubSlot {
            id,
            name: name.to_owned(),
            types: filter,
            drops: AtomicU64::new(0),
            dropped: AtomicU64::new(0),
            evicting: AtomicBool::new(false),
            close_mu: Mutex::new(CloseState {
                closed: false,
                reason: CloseReason::Open,
                tx: Some(tx),
            }),
        });
        let filter_len = slot.types.as_ref().map_or(0, HashSet::len);
        reg.subs.insert(id, Arc::clone(&slot));
        tracing::debug!(
            name,
            id,
            buffer = cap,
            types = filter_len,
            "eventbus subscriber added"
        );
        Some(Subscription {
            bus: Arc::clone(&self.inner),
            slot,
            rx,
        })
    }

    /// Fans an event out to every matching subscriber without blocking on slow
    /// consumers. Concurrent publishers serialize to preserve sequence order.
    pub fn publish(&self, event_type: &str, data: &[u8]) {
        let _publish_guard = self
            .inner
            .publish_mu
            .lock()
            .unwrap_or_else(|e| e.into_inner());

        let mut to_evict = Vec::new();
        {
            let reg = self.inner.mu.read().unwrap_or_else(|e| e.into_inner());
            if reg.closed || reg.subs.is_empty() {
                drop(reg);
                // Sequence numbers still advance so a later subscriber cannot
                // mistake "nobody was listening" for "nothing happened".
                self.inner.seq.fetch_add(1, Ordering::SeqCst);
                return;
            }
            let seq = self.inner.seq.fetch_add(1, Ordering::SeqCst) + 1;
            let now = SystemTime::now();
            let max_drops = u64::try_from(self.inner.max_drops.load(Ordering::SeqCst).max(1))
                .unwrap_or(u64::MAX);

            for sub in reg.subs.values() {
                if !sub.wants(event_type) {
                    continue;
                }
                let evt = Event {
                    seq,
                    event_type: event_type.to_owned(),
                    time: now,
                    data: data.to_vec(),
                };
                match sub.try_send(evt) {
                    TrySendOutcome::Sent => {
                        sub.drops.store(0, Ordering::SeqCst);
                        self.inner.delivered.fetch_add(1, Ordering::SeqCst);
                    }
                    TrySendOutcome::Full => {
                        sub.dropped.fetch_add(1, Ordering::SeqCst);
                        self.inner.dropped.fetch_add(1, Ordering::SeqCst);
                        let consecutive = sub.drops.fetch_add(1, Ordering::SeqCst) + 1;
                        if consecutive >= max_drops
                            && sub
                                .evicting
                                .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                                .is_ok()
                        {
                            to_evict.push(Arc::clone(sub));
                        }
                    }
                    TrySendOutcome::Closed => {}
                }
            }
        }

        for sub in to_evict {
            self.evict_slot(&sub);
        }
    }

    fn evict_slot(&self, sub: &Arc<SubSlot>) {
        let removed = {
            let mut reg = self.inner.mu.write().unwrap_or_else(|e| e.into_inner());
            if let Some(current) = reg.subs.get(&sub.id)
                && Arc::ptr_eq(current, sub)
            {
                sub.close(CloseReason::SlowConsumer);
                reg.subs.remove(&sub.id);
                true
            } else {
                false
            }
        };
        if !removed {
            return;
        }
        self.inner.evicted.fetch_add(1, Ordering::SeqCst);
        tracing::warn!(
            name = %sub.name,
            id = sub.id,
            dropped = sub.dropped(),
            "eventbus subscriber evicted: not draining its buffer"
        );
    }

    /// Returns a snapshot of bus counters.
    #[must_use]
    pub fn stats(&self) -> Stats {
        let subscribers = self
            .inner
            .mu
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .subs
            .len();
        Stats {
            subscribers,
            published: self.inner.seq.load(Ordering::SeqCst),
            delivered: self.inner.delivered.load(Ordering::SeqCst),
            dropped: self.inner.dropped.load(Ordering::SeqCst),
            evicted: self.inner.evicted.load(Ordering::SeqCst),
        }
    }

    /// Drops every subscriber and refuses new ones. Idempotent.
    pub fn close(&self) {
        let mut reg = self.inner.mu.write().unwrap_or_else(|e| e.into_inner());
        if reg.closed {
            return;
        }
        reg.closed = true;
        let subs = std::mem::take(&mut reg.subs);
        for (_, sub) in subs {
            sub.close(CloseReason::BusClosed);
        }
    }
}

/// One consumer's subscription handle. Read events via [`Self::recv`] or
/// [`Self::try_recv`] until it returns `None` / `Disconnected`. Dropping the
/// subscription unsubscribes it cleanly without overwriting an existing
/// terminal [`CloseReason`].
pub struct Subscription {
    bus: Arc<BusInner>,
    slot: Arc<SubSlot>,
    rx: mpsc::Receiver<Event>,
}

impl Subscription {
    /// Receives the next matching event, or `None` once closed and drained.
    pub async fn recv(&mut self) -> Option<Event> {
        self.rx.recv().await
    }

    /// Non-blocking receive.
    pub fn try_recv(&mut self) -> Result<Event, mpsc::error::TryRecvError> {
        self.rx.try_recv()
    }

    /// Removes the subscription and closes its channel. Idempotent; if bus
    /// shutdown already began, the terminal reason remains
    /// [`CloseReason::BusClosed`].
    pub fn unsubscribe(&self) {
        let mut reg = self.bus.mu.write().unwrap_or_else(|e| e.into_inner());
        if reg.closed {
            self.slot.close(CloseReason::BusClosed);
            return;
        }
        reg.subs.remove(&self.slot.id);
        self.slot.close(CloseReason::Unsubscribed);
    }

    /// Reports how many events this subscriber missed.
    #[must_use]
    pub fn dropped(&self) -> u64 {
        self.slot.dropped()
    }

    /// Reports the subscription's immutable terminal state (or `Open`).
    #[must_use]
    pub fn close_reason(&self) -> CloseReason {
        self.slot.close_reason()
    }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        self.unsubscribe();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn publish_fan_out_delivers_in_order() {
        let bus = Bus::new();
        let mut a = bus.subscribe("a", &[], 0).unwrap();
        let mut b = bus.subscribe("b", &[], 0).unwrap();

        bus.publish("user_joined", br#"{"client_id":"c-1"}"#);
        bus.publish("user_left", br#"{"client_id":"c-1"}"#);

        for sub in [&mut a, &mut b] {
            let first = sub.recv().await.unwrap();
            assert_eq!(first.event_type, "user_joined");
            assert_eq!(first.seq, 1);
            assert_eq!(first.data, br#"{"client_id":"c-1"}"#);
            let second = sub.recv().await.unwrap();
            assert_eq!(second.event_type, "user_left");
            assert_eq!(second.seq, 2);
        }
        bus.close();
    }

    #[tokio::test]
    async fn subscribe_filter_limits_events() {
        let bus = Bus::new();
        let mut sub = bus.subscribe("filtered", &["user_left"], 0).unwrap();

        bus.publish("user_joined", b"{}");
        bus.publish("user_left", b"{}");

        let evt = sub.recv().await.unwrap();
        assert_eq!(evt.event_type, "user_left");
        assert!(matches!(
            sub.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
        bus.close();
    }

    #[test]
    fn non_positive_configuration_is_clamped() {
        let bus = Bus::new();
        bus.set_buffer(0);
        bus.set_max_drops(0);

        let _sub = bus.subscribe("clamped", &[], 0).unwrap();
        bus.publish("first", b"");
        bus.publish("second", b"");
        assert_eq!(bus.stats().dropped, 1);
        bus.close();
    }

    #[tokio::test]
    async fn slow_subscriber_is_dropped_then_evicted() {
        let bus = Bus::new();
        bus.set_max_drops(3);

        let mut slow = bus.subscribe("slow", &[], 1).unwrap();
        let mut fast = bus.subscribe("fast", &[], 64).unwrap();

        for _ in 0..(1 + 3) {
            bus.publish("user_joined", b"{}");
        }

        // Drain the 1 buffered item, then observe closure.
        assert!(slow.recv().await.is_some());
        assert!(slow.recv().await.is_none());
        assert!(slow.dropped() > 0);
        assert_eq!(slow.close_reason(), CloseReason::SlowConsumer);

        let stats = bus.stats();
        assert_eq!(stats.evicted, 1);
        assert!(stats.dropped > 0);
        assert_eq!(stats.subscribers, 1);

        let evt = fast.recv().await.unwrap();
        assert_eq!(evt.event_type, "user_joined");
        bus.close();
    }

    #[tokio::test]
    async fn unsubscribe_and_close_preserve_reasons() {
        let bus = Bus::new();
        let mut sub = bus.subscribe("a", &[], 0).unwrap();
        sub.unsubscribe();
        sub.unsubscribe();
        assert!(sub.recv().await.is_none());
        assert_eq!(sub.close_reason(), CloseReason::Unsubscribed);

        bus.publish("user_joined", b"{}");
        assert_eq!(bus.stats().published, 1);

        let mut other = bus.subscribe("b", &[], 0).unwrap();
        bus.close();
        bus.close();
        assert!(other.recv().await.is_none());
        assert_eq!(other.close_reason(), CloseReason::BusClosed);
        other.unsubscribe();
        assert_eq!(other.close_reason(), CloseReason::BusClosed);
        assert!(bus.subscribe("late", &[], 0).is_none());
    }

    #[tokio::test]
    async fn publish_copies_payload_and_isolates_subscribers() {
        let bus = Bus::new();
        let mut first = bus.subscribe("first", &[], 1).unwrap();
        let mut second = bus.subscribe("second", &[], 1).unwrap();

        let mut payload = br#"{"safe":true}"#.to_vec();
        bus.publish("x", &payload);
        payload[2] = b'Z';

        let mut e1 = first.recv().await.unwrap();
        assert_eq!(e1.data, br#"{"safe":true}"#);
        e1.data[2] = b'X';

        let e2 = second.recv().await.unwrap();
        assert_eq!(e2.data, br#"{"safe":true}"#);
        bus.close();
    }

    #[tokio::test]
    async fn concurrent_publish_preserves_sequence_order() {
        let bus = Bus::new();
        const PUBLISHERS: usize = 256;
        let mut sub = bus.subscribe("ordered", &[], PUBLISHERS).unwrap();
        let barrier = Arc::new(tokio::sync::Barrier::new(PUBLISHERS));

        let mut handles = Vec::with_capacity(PUBLISHERS);
        for id in 0..PUBLISHERS {
            let b = bus.clone();
            let bar = Arc::clone(&barrier);
            handles.push(tokio::spawn(async move {
                bar.wait().await;
                b.publish("concurrent", format!(r#"{{"id":{id}}}"#).as_bytes());
            }));
        }
        for h in handles {
            h.await.unwrap();
        }
        for want in 1..=(PUBLISHERS as u64) {
            assert_eq!(sub.recv().await.unwrap().seq, want);
        }
        bus.close();
    }

    #[test]
    fn evict_does_not_count_already_unsubscribed_consumer() {
        let bus = Bus::new();
        let sub = bus.subscribe("gone", &[], 1).unwrap();
        let slot = Arc::clone(&sub.slot);
        sub.unsubscribe();
        bus.evict_slot(&slot);
        assert_eq!(bus.stats().evicted, 0);
        bus.close();
    }
}
