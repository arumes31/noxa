use std::collections::BTreeMap;
use std::io::{self, Read, Write};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use noxa_traffic::{
    Bucket, CHECKPOINT_INTERVAL, CountedIo, CountedUdpSocket, Counter, Counts, History, Recorder,
    Store, StoreFuture,
};
use tokio::net::UdpSocket;

struct PartialIo;

impl Read for PartialIo {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = buf.len().min(3);
        buf[..n].copy_from_slice(&b"abc"[..n]);
        Ok(n)
    }
}

impl Write for PartialIo {
    fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
        Ok(2)
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[derive(Default)]
struct MemoryState {
    totals: BTreeMap<String, Counts>,
    buckets: BTreeMap<String, BTreeMap<i64, Counts>>,
    since: i64,
    saves: usize,
    loads: usize,
    fail_save: bool,
    fail_load: bool,
    after_save: Option<Box<dyn Fn() + Send + Sync>>,
}

#[derive(Default)]
struct MemoryStore {
    state: Mutex<MemoryState>,
}

impl Store for MemoryStore {
    fn save_traffic_checkpoint<'a>(
        &'a self,
        instance: &'a str,
        started: i64,
        total: Counts,
        batch: &'a [Bucket],
    ) -> StoreFuture<'a, ()> {
        Box::pin(async move {
            let (fail, run_after) = {
                let mut state = self.state.lock().expect("lock");
                state.saves += 1;
                state.totals.insert(instance.to_owned(), total);
                if state.since == 0 || started < state.since {
                    state.since = started;
                }
                let entry = state.buckets.entry(instance.to_owned()).or_default();
                for bucket in batch {
                    entry.insert(bucket.start, bucket.counts);
                }
                (state.fail_save, state.after_save.take())
            };
            if let Some(after) = run_after {
                after();
                self.state.lock().expect("lock").after_save = Some(after);
            }
            if fail {
                return Err("ambiguous commit".into());
            }
            Ok(())
        })
    }

    fn load_traffic_history<'a>(&'a self, _now: i64) -> StoreFuture<'a, History> {
        Box::pin(async move {
            let mut state = self.state.lock().expect("lock");
            state.loads += 1;
            if state.fail_load {
                return Err("unavailable".into());
            }
            let mut history = History {
                since: state.since,
                ..History::default()
            };
            for (id, &total) in &state.totals {
                history.total = history.total.add(total);
                if let Some(buckets) = state.buckets.get(id) {
                    for (&start, &counts) in buckets {
                        history.buckets.push(Bucket { start, counts });
                    }
                }
            }
            Ok(history)
        })
    }
}

#[test]
fn partial_io_and_non_positive_counts() {
    let counter = Arc::new(Counter::new());
    let mut io = CountedIo::new(PartialIo, Some(Arc::clone(&counter)));
    let mut buf = [0u8; 10];
    assert_eq!(io.read(&mut buf).unwrap(), 3);
    assert_eq!(io.write(b"abcde").unwrap(), 2);
    counter.record_in(-1);
    counter.record_out(0);
    assert_eq!(counter.snapshot(), Counts::new(3, 2));

    let uncounted = CountedIo::new(PartialIo, None);
    assert_eq!(uncounted.into_inner().read(&mut buf).unwrap(), 3);
}

#[tokio::test]
async fn packet_socket_traffic() {
    let a = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let b = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let a_addr = a.local_addr().unwrap();
    let b_addr = b.local_addr().unwrap();
    let counter = Arc::new(Counter::new());
    let wrapped = CountedUdpSocket::new(a, Some(Arc::clone(&counter)));
    wrapped.send_to(b"abc", b_addr).await.unwrap();
    b.send_to(b"reply", a_addr).await.unwrap();
    let mut buf = [0u8; 16];
    let (n, _) = wrapped.recv_from(&mut buf).await.unwrap();
    assert_eq!(&buf[..n], b"reply");
    assert_eq!(counter.snapshot(), Counts::new(5, 3));
}

#[tokio::test]
async fn recorder_reads_ram_and_retries_without_double_counting() {
    let store = Arc::new(MemoryStore::default());
    let clock = Arc::new(AtomicI64::new(1_700_000_100));
    let clock_fn = {
        let clock = Arc::clone(&clock);
        Arc::new(move || clock.load(Ordering::SeqCst))
    };
    let recorder = Arc::new(
        Recorder::with_clock(Arc::new(Counter::new()), Arc::clone(&store), clock_fn)
            .await
            .unwrap(),
    );
    recorder.counter().record_in(100);
    recorder.counter().record_out(200);
    for _ in 0..50 {
        let v = recorder.snapshot();
        assert_eq!(v.all_time, Some(Counts::new(100, 200)));
    }
    {
        let s = store.state.lock().unwrap();
        assert_eq!(s.loads, 1);
        assert_eq!(s.saves, 0);
    }
    assert_eq!(CHECKPOINT_INTERVAL, Duration::from_secs(300));

    store.state.lock().unwrap().fail_save = true;
    assert!(recorder.flush().await.is_err());
    let v = recorder.snapshot();
    assert!(!v.storage_ok);
    assert_eq!(v.all_time, Some(Counts::new(100, 200)));

    store.state.lock().unwrap().fail_save = false;
    {
        let r_hook = Arc::clone(&recorder);
        store.state.lock().unwrap().after_save = Some(Box::new(move || {
            r_hook.counter().record_in(5);
            let _ = r_hook.snapshot();
        }));
    }
    recorder.flush().await.unwrap();
    store.state.lock().unwrap().after_save = None;
    let v = recorder.snapshot();
    assert!(v.storage_ok);
    assert_eq!(v.all_time, Some(Counts::new(105, 200)));
    assert_eq!(v.days_7, Some(Counts::new(105, 200)));
    assert_eq!(v.persisted_at, 1_700_000_100);

    recorder.flush().await.unwrap();
    let clock2 = Arc::new(move || clock.load(Ordering::SeqCst));
    let r2 = Recorder::with_clock(Arc::new(Counter::new()), Arc::clone(&store), clock2)
        .await
        .unwrap();
    r2.counter().record_in(7);
    let got = r2.snapshot();
    assert_eq!(got.all_time, Some(Counts::new(112, 200)));
    assert_eq!(got.since_start, Counts::new(7, 0));
}

#[tokio::test]
async fn recorder_rolling_windows_and_lifetime_survive_pruning() {
    let store = Arc::new(MemoryStore::default());
    let clock = Arc::new(AtomicI64::new(1_700_000_100));
    let clock_fn = {
        let clock = Arc::clone(&clock);
        Arc::new(move || clock.load(Ordering::SeqCst))
    };
    let recorder = Recorder::with_clock(Arc::new(Counter::new()), Arc::clone(&store), clock_fn)
        .await
        .unwrap();
    recorder.counter().record_in(10);
    recorder.flush().await.unwrap();

    clock.fetch_add(8 * 86_400, Ordering::SeqCst);
    recorder.counter().record_in(20);
    let v = recorder.snapshot();
    assert_eq!(v.days_7.unwrap().in_bytes, 20);
    assert_eq!(v.days_30.unwrap().in_bytes, 30);
    assert_eq!(v.all_time.unwrap().in_bytes, 30);

    clock.fetch_add(24 * 86_400, Ordering::SeqCst);
    recorder.counter().record_in(40);
    let v = recorder.snapshot();
    assert_eq!(v.days_7.unwrap().in_bytes, 40);
    assert_eq!(v.days_30.unwrap().in_bytes, 60);
    assert_eq!(v.all_time.unwrap().in_bytes, 70);

    recorder.flush().await.unwrap();
    let v = recorder.snapshot();
    assert_eq!(v.all_time.unwrap().in_bytes, 70);
    assert_eq!(v.days_30.unwrap().in_bytes, 60);
}

#[tokio::test]
async fn recorder_storage_recovery_and_shutdown() {
    let store = Arc::new(MemoryStore::default());
    store.state.lock().unwrap().fail_load = true;
    let recorder = Recorder::with_clock(
        Arc::new(Counter::new()),
        Arc::clone(&store),
        Arc::new(|| 1_700_000_100),
    )
    .await
    .unwrap();
    recorder.counter().record_in(9);
    let v = recorder.snapshot();
    assert!(v.all_time.is_none());
    assert!(!v.storage_ok);
    assert_eq!(v.since_start.in_bytes, 9);

    store.state.lock().unwrap().fail_load = false;
    recorder.start();
    recorder.close().await.unwrap();
    assert_eq!(store.state.lock().unwrap().saves, 1);
    assert_eq!(recorder.snapshot().all_time.unwrap().in_bytes, 9);
}

#[tokio::test]
async fn idle_recorder_skips_unchanged_writes() {
    let store = Arc::new(MemoryStore::default());
    let recorder = Recorder::with_clock(
        Arc::new(Counter::new()),
        Arc::clone(&store),
        Arc::new(|| 1_700_000_100),
    )
    .await
    .unwrap();
    recorder.flush().await.unwrap();
    for _ in 0..5 {
        recorder.flush().await.unwrap();
    }
    assert_eq!(store.state.lock().unwrap().saves, 1);
    recorder.counter().record_in(1);
    recorder.flush().await.unwrap();
    assert_eq!(store.state.lock().unwrap().saves, 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rapid_start_close_never_deadlocks_or_stalls() {
    for _ in 0..20 {
        let store = Arc::new(MemoryStore::default());
        let recorder =
            Recorder::with_clock(Arc::new(Counter::new()), store, Arc::new(|| 1_700_000_100))
                .await
                .unwrap();
        recorder.start();
        tokio::time::timeout(Duration::from_secs(2), recorder.close())
            .await
            .expect("close timed out")
            .unwrap();
    }
}
