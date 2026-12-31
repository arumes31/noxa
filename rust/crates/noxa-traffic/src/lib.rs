//! In-memory byte counters and rolling traffic recorder: port of
//! `internal/traffic`. Socket operations count bytes in RAM and never touch
//! storage.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::future::Future;
use std::io::{self, Read, Write};
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::UdpSocket;
use tokio::sync::{Semaphore, watch};

pub mod listen;
pub mod udp;

/// How often the background loop checkpoints traffic counters to storage.
pub const CHECKPOINT_INTERVAL: Duration = Duration::from_secs(5 * 60);

/// Width of each persisted rolling-window bucket in seconds.
pub const BUCKET_SECONDS: i64 = 300;

const DAYS_7_SECONDS: i64 = 7 * 24 * 60 * 60;
const DAYS_30_SECONDS: i64 = 30 * 24 * 60 * 60;
const RETENTION_31_DAYS_SECONDS: i64 = 31 * 24 * 60 * 60;
const OBSERVE_INTERVAL: Duration = Duration::from_secs(60);
const CHECKPOINT_TIMEOUT: Duration = Duration::from_secs(5);

/// Incoming and outgoing byte counts.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Counts {
    #[serde(rename = "in_bytes")]
    pub in_bytes: i64,
    #[serde(rename = "out_bytes")]
    pub out_bytes: i64,
}

impl Counts {
    #[must_use]
    pub const fn new(in_bytes: i64, out_bytes: i64) -> Self {
        Self {
            in_bytes,
            out_bytes,
        }
    }

    #[must_use]
    pub const fn add(self, other: Self) -> Self {
        Self {
            in_bytes: self.in_bytes.wrapping_add(other.in_bytes),
            out_bytes: self.out_bytes.wrapping_add(other.out_bytes),
        }
    }

    #[must_use]
    pub const fn sub(self, other: Self) -> Self {
        let in_diff = self.in_bytes.wrapping_sub(other.in_bytes);
        let out_diff = self.out_bytes.wrapping_sub(other.out_bytes);
        Self {
            in_bytes: if in_diff > 0 { in_diff } else { 0 },
            out_bytes: if out_diff > 0 { out_diff } else { 0 },
        }
    }
}

/// Lock-free RAM counter for incoming and outgoing bytes.
#[derive(Debug, Default)]
pub struct Counter {
    incoming: AtomicI64,
    outgoing: AtomicI64,
}

impl Counter {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            incoming: AtomicI64::new(0),
            outgoing: AtomicI64::new(0),
        }
    }

    /// Records `n` incoming bytes; non-positive values are ignored.
    pub fn record_in(&self, n: i64) {
        if n > 0 {
            self.incoming.fetch_add(n, Ordering::SeqCst);
        }
    }

    /// Records `n` outgoing bytes; non-positive values are ignored.
    pub fn record_out(&self, n: i64) {
        if n > 0 {
            self.outgoing.fetch_add(n, Ordering::SeqCst);
        }
    }

    #[must_use]
    pub fn snapshot(&self) -> Counts {
        Counts {
            in_bytes: self.incoming.load(Ordering::SeqCst),
            out_bytes: self.outgoing.load(Ordering::SeqCst),
        }
    }
}

/// Wraps a sync or async stream so every byte read or written is counted,
/// including partial progress returned alongside an error.
#[derive(Debug)]
pub struct CountedIo<T> {
    inner: T,
    counter: Option<Arc<Counter>>,
}

impl<T> CountedIo<T> {
    #[must_use]
    pub fn new(inner: T, counter: Option<Arc<Counter>>) -> Self {
        Self { inner, counter }
    }

    #[must_use]
    pub fn into_inner(self) -> T {
        self.inner
    }

    #[must_use]
    pub fn get_ref(&self) -> &T {
        &self.inner
    }

    pub fn get_mut(&mut self) -> &mut T {
        &mut self.inner
    }
}

impl<T: Read> Read for CountedIo<T> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let result = self.inner.read(buf);
        if let (Ok(n), Some(counter)) = (&result, &self.counter)
            && let Ok(n) = i64::try_from(*n)
        {
            counter.record_in(n);
        }
        result
    }
}

impl<T: Write> Write for CountedIo<T> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let result = self.inner.write(buf);
        if let (Ok(n), Some(counter)) = (&result, &self.counter)
            && let Ok(n) = i64::try_from(*n)
        {
            counter.record_out(n);
        }
        result
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

impl<T: AsyncRead + Unpin> AsyncRead for CountedIo<T> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let before = buf.filled().len();
        let poll = Pin::new(&mut self.inner).poll_read(cx, buf);
        let read = buf.filled().len().saturating_sub(before);
        if read > 0
            && let Some(counter) = &self.counter
            && let Ok(n) = i64::try_from(read)
        {
            counter.record_in(n);
        }
        poll
    }
}

impl<T: AsyncWrite + Unpin> AsyncWrite for CountedIo<T> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let poll = Pin::new(&mut self.inner).poll_write(cx, buf);
        if let Poll::Ready(Ok(n)) = &poll
            && let Some(counter) = &self.counter
            && let Ok(n) = i64::try_from(*n)
        {
            counter.record_out(n);
        }
        poll
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

/// Wraps a UDP socket so every datagram read or written is counted.
#[derive(Debug)]
pub struct CountedUdpSocket {
    inner: UdpSocket,
    counter: Option<Arc<Counter>>,
}

impl CountedUdpSocket {
    #[must_use]
    pub fn new(inner: UdpSocket, counter: Option<Arc<Counter>>) -> Self {
        Self { inner, counter }
    }

    #[must_use]
    pub fn get_ref(&self) -> &UdpSocket {
        &self.inner
    }

    pub async fn recv_from(&self, buf: &mut [u8]) -> io::Result<(usize, SocketAddr)> {
        let result = self.inner.recv_from(buf).await;
        if let (Ok((n, _)), Some(counter)) = (&result, &self.counter)
            && let Ok(n) = i64::try_from(*n)
        {
            counter.record_in(n);
        }
        result
    }

    pub async fn send_to(&self, buf: &[u8], target: SocketAddr) -> io::Result<usize> {
        let result = self.inner.send_to(buf, target).await;
        if let (Ok(n), Some(counter)) = (&result, &self.counter)
            && let Ok(n) = i64::try_from(*n)
        {
            counter.record_out(n);
        }
        result
    }
}

/// One 5-minute traffic bucket.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Bucket {
    pub start: i64,
    pub counts: Counts,
}

/// Persisted traffic history loaded from storage.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct History {
    pub total: Counts,
    pub buckets: Vec<Bucket>,
    pub since: i64,
}

/// Traffic snapshot returned to callers and serialized to JSON.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Summary {
    pub since_start: Counts,
    pub days_7: Option<Counts>,
    pub days_30: Option<Counts>,
    pub all_time: Option<Counts>,
    pub recording_since: i64,
    pub persisted_at: i64,
    pub checkpoint_seconds: i64,
    pub bucket_seconds: i64,
    pub storage_ok: bool,
}

/// Errors returned by [`Recorder`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Error {
    Storage(String),
    Entropy(String),
    Canceled,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Storage(message) | Self::Entropy(message) => f.write_str(message),
            Self::Canceled => f.write_str("context canceled"),
        }
    }
}

impl std::error::Error for Error {}

/// Future returned by [`Store`] methods.
pub type StoreFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T, String>> + Send + 'a>>;

/// Persistence backend for [`Recorder`].
pub trait Store: Send + Sync + 'static {
    fn save_traffic_checkpoint<'a>(
        &'a self,
        instance: &'a str,
        started: i64,
        total: Counts,
        batch: &'a [Bucket],
    ) -> StoreFuture<'a, ()>;

    fn load_traffic_history<'a>(&'a self, now: i64) -> StoreFuture<'a, History>;
}

/// Clock returning current Unix seconds.
pub type Clock = Arc<dyn Fn() -> i64 + Send + Sync>;

fn system_unix_seconds() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
}

fn random_instance_id() -> Result<String, Error> {
    let mut entropy = [0u8; 16];
    getrandom::fill(&mut entropy).map_err(|error| Error::Entropy(error.to_string()))?;
    let mut out = String::with_capacity(32);
    const HEX: &[u8; 16] = b"0123456789abcdef";
    for byte in entropy {
        out.push(HEX[usize::from(byte >> 4)] as char);
        out.push(HEX[usize::from(byte & 0x0f)] as char);
    }
    Ok(out)
}

#[derive(Default)]
struct State {
    last: Counts,
    acknowledged: Counts,
    own: BTreeMap<i64, Counts>,
    saved: BTreeMap<i64, Counts>,
    dirty: BTreeSet<i64>,
    history: History,
    known: bool,
    healthy: bool,
    persisted_at: i64,
}

impl State {
    fn observe(&mut self, counter: &Counter, now: i64) {
        let current = counter.snapshot();
        let delta = current.sub(self.last);
        self.last = current;
        let bucket = (now / BUCKET_SECONDS) * BUCKET_SECONDS;
        if delta.in_bytes > 0 || delta.out_bytes > 0 {
            let entry = self.own.entry(bucket).or_default();
            *entry = entry.add(delta);
            self.dirty.insert(bucket);
        }
        let cutoff = now.wrapping_sub(RETENTION_31_DAYS_SECONDS);
        let expired: Vec<i64> = self
            .own
            .keys()
            .copied()
            .take_while(|&start| start < cutoff)
            .collect();
        for start in expired {
            self.own.remove(&start);
            self.saved.remove(&start);
            self.dirty.remove(&start);
        }
    }
}

struct Inner<S> {
    counter: Arc<Counter>,
    store: Arc<S>,
    instance: String,
    started: i64,
    now: Clock,
    state: Mutex<State>,
    flush_gate: Arc<Semaphore>,
    stop_tx: watch::Sender<bool>,
    stop_rx: watch::Receiver<bool>,
    done_tx: watch::Sender<bool>,
    done_rx: watch::Receiver<bool>,
    running: AtomicBool,
    started_loop: AtomicBool,
}

/// Periodically checkpoints a [`Counter`] to a [`Store`] and serves RAM-only
/// rolling-window summaries.
pub struct Recorder<S: Store> {
    inner: Arc<Inner<S>>,
}

impl<S: Store> Recorder<S> {
    /// Builds a recorder using the wall clock and loads initial history. A
    /// storage load error is recorded as unhealthy and retried later without
    /// blocking traffic.
    pub async fn new(counter: Arc<Counter>, store: Arc<S>) -> Result<Self, Error> {
        Self::with_clock(counter, store, Arc::new(system_unix_seconds)).await
    }

    /// Builds a recorder with a caller-supplied clock (Unix seconds).
    pub async fn with_clock(
        counter: Arc<Counter>,
        store: Arc<S>,
        now: Clock,
    ) -> Result<Self, Error> {
        let instance = random_instance_id()?;
        let started = now();
        let mut state = State::default();
        if let Ok(history) = store.load_traffic_history(started).await {
            state.history = history;
            state.known = true;
            state.healthy = true;
        }
        let (stop_tx, stop_rx) = watch::channel(false);
        let (done_tx, done_rx) = watch::channel(false);
        Ok(Self {
            inner: Arc::new(Inner {
                counter,
                store,
                instance,
                started,
                now,
                state: Mutex::new(state),
                flush_gate: Arc::new(Semaphore::new(1)),
                stop_tx,
                stop_rx,
                done_tx,
                done_rx,
                running: AtomicBool::new(false),
                started_loop: AtomicBool::new(false),
            }),
        })
    }

    #[must_use]
    pub fn counter(&self) -> &Arc<Counter> {
        &self.inner.counter
    }

    #[must_use]
    pub fn instance(&self) -> &str {
        &self.inner.instance
    }

    /// Computes the current summary from RAM without touching storage.
    #[must_use]
    pub fn snapshot(&self) -> Summary {
        let now = (self.inner.now)();
        let mut state = self.inner.state.lock().expect("lock");
        state.observe(&self.inner.counter, now);
        let mut result = Summary {
            since_start: state.last,
            days_7: None,
            days_30: None,
            all_time: None,
            recording_since: if state.history.since != 0 {
                state.history.since
            } else {
                self.inner.started
            },
            persisted_at: state.persisted_at,
            checkpoint_seconds: i64::try_from(CHECKPOINT_INTERVAL.as_secs()).unwrap_or(i64::MAX),
            bucket_seconds: BUCKET_SECONDS,
            storage_ok: state.healthy,
        };
        if !state.known {
            return result;
        }
        let d7_cutoff = now.wrapping_sub(DAYS_7_SECONDS);
        let d30_cutoff = now.wrapping_sub(DAYS_30_SECONDS);
        let mut d7 = Counts::default();
        let mut d30 = Counts::default();
        for bucket in &state.history.buckets {
            if bucket.start >= d7_cutoff {
                d7 = d7.add(bucket.counts);
            }
            if bucket.start >= d30_cutoff {
                d30 = d30.add(bucket.counts);
            }
        }
        for (&start, &value) in &state.own {
            let saved = state.saved.get(&start).copied().unwrap_or_default();
            let delta = value.sub(saved);
            if start >= d7_cutoff {
                d7 = d7.add(delta);
            }
            if start >= d30_cutoff {
                d30 = d30.add(delta);
            }
        }
        let total = state.history.total.add(state.last.sub(state.acknowledged));
        result.days_7 = Some(d7);
        result.days_30 = Some(d30);
        result.all_time = Some(total);
        result
    }

    /// Persists dirty buckets and refreshes history. Serialized by a single
    /// flush gate; dropping the future cancels waiting on the gate.
    pub async fn flush(&self) -> Result<(), Error> {
        flush_inner(&self.inner, None).await
    }

    /// Starts the background observe/checkpoint task on the current tokio
    /// runtime. Calling more than once has no effect.
    pub fn start(&self) {
        if self
            .inner
            .started_loop
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return;
        }
        self.inner.running.store(true, Ordering::SeqCst);
        let inner = Arc::clone(&self.inner);
        let mut stop_rx = self.inner.stop_rx.clone();
        tokio::spawn(async move {
            let mut observe = tokio::time::interval(OBSERVE_INTERVAL);
            observe.tick().await;
            let mut checkpoint = tokio::time::interval(CHECKPOINT_INTERVAL);
            checkpoint.tick().await;
            loop {
                if *stop_rx.borrow() {
                    break;
                }
                tokio::select! {
                    biased;
                    () = wait_true(&mut stop_rx) => break,
                    _ = observe.tick() => {
                        let now = (inner.now)();
                        let mut state = inner.state.lock().expect("lock");
                        state.observe(&inner.counter, now);
                    }
                    _ = checkpoint.tick() => {
                        let _ = flush_inner(&inner, Some(CHECKPOINT_TIMEOUT)).await;
                    }
                }
            }
            let _ = inner.done_tx.send(true);
        });
    }

    /// Stops the background task (if started) and performs a final flush.
    pub async fn close(&self) -> Result<(), Error> {
        let _ = self.inner.stop_tx.send(true);
        if self.inner.running.load(Ordering::SeqCst) {
            let mut done_rx = self.inner.done_rx.clone();
            wait_true(&mut done_rx).await;
        }
        self.flush().await
    }
}

async fn wait_true(rx: &mut watch::Receiver<bool>) {
    let _ = rx.wait_for(|&flag| flag).await;
}

async fn flush_inner<S: Store>(inner: &Inner<S>, timeout: Option<Duration>) -> Result<(), Error> {
    let run = async {
        let _permit = inner
            .flush_gate
            .acquire()
            .await
            .map_err(|_| Error::Canceled)?;
        let now = (inner.now)();
        let (total, batch) = {
            let mut state = inner.state.lock().expect("lock");
            state.observe(&inner.counter, now);
            let total = state.last;
            if state.known
                && state.healthy
                && state.persisted_at > 0
                && total == state.acknowledged
                && state.dirty.is_empty()
            {
                return Ok(());
            }
            let batch: Vec<Bucket> = state
                .dirty
                .iter()
                .map(|&start| Bucket {
                    start,
                    counts: state.own.get(&start).copied().unwrap_or_default(),
                })
                .collect();
            (total, batch)
        };
        if let Err(error) = inner
            .store
            .save_traffic_checkpoint(&inner.instance, inner.started, total, &batch)
            .await
        {
            inner.state.lock().expect("lock").healthy = false;
            return Err(Error::Storage(error));
        }
        let history = match inner.store.load_traffic_history(now).await {
            Ok(history) => history,
            Err(error) => {
                inner.state.lock().expect("lock").healthy = false;
                return Err(Error::Storage(error));
            }
        };
        let mut state = inner.state.lock().expect("lock");
        state.history = history;
        state.known = true;
        state.healthy = true;
        state.persisted_at = now;
        state.acknowledged = total;
        for bucket in batch {
            state.saved.insert(bucket.start, bucket.counts);
            if state.own.get(&bucket.start).copied().unwrap_or_default() == bucket.counts {
                state.dirty.remove(&bucket.start);
            }
        }
        Ok(())
    };
    match timeout {
        Some(limit) => match tokio::time::timeout(limit, run).await {
            Ok(res) => res,
            Err(_) => {
                inner.state.lock().expect("lock").healthy = false;
                Err(Error::Canceled)
            }
        },
        None => run.await,
    }
}
