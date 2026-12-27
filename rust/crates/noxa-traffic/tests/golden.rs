use std::collections::BTreeMap;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};

use noxa_traffic::{Bucket, Counter, Counts, History, Recorder, Store, StoreFuture};

#[derive(Default)]
struct GoldenState {
    totals: BTreeMap<String, Counts>,
    buckets: BTreeMap<String, BTreeMap<i64, Counts>>,
    since: i64,
    saves: usize,
    loads: usize,
    fail_save: bool,
    fail_load: bool,
}

#[derive(Default)]
struct GoldenStore {
    state: Mutex<GoldenState>,
}

impl Store for GoldenStore {
    fn save_traffic_checkpoint<'a>(
        &'a self,
        instance: &'a str,
        started: i64,
        total: Counts,
        batch: &'a [Bucket],
    ) -> StoreFuture<'a, ()> {
        Box::pin(async move {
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
            if state.fail_save {
                return Err("save down".into());
            }
            Ok(())
        })
    }

    fn load_traffic_history<'a>(&'a self, _now: i64) -> StoreFuture<'a, History> {
        Box::pin(async move {
            let mut state = self.state.lock().expect("lock");
            state.loads += 1;
            if state.fail_load {
                return Err("load down".into());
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

#[tokio::test]
async fn golden() {
    let text = include_str!("../../../golden/traffic/golden.txt");
    let mut store = Arc::new(GoldenStore::default());
    let clock = Arc::new(AtomicI64::new(1_700_000_100));
    let mut recorder: Option<Recorder<GoldenStore>> = None;
    let mut count = 0usize;

    for (index, line) in text.lines().enumerate() {
        let fields: Vec<&str> = line.split('\t').collect();
        let got = match fields[0] {
            "counts" => {
                let a = Counts::new(fields[1].parse().unwrap(), fields[2].parse().unwrap());
                let b = Counts::new(fields[3].parse().unwrap(), fields[4].parse().unwrap());
                let added = a.add(b);
                let subbed = a.sub(b);
                let json = serde_json::to_string(&a).unwrap();
                format!(
                    "counts\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
                    a.in_bytes,
                    a.out_bytes,
                    b.in_bytes,
                    b.out_bytes,
                    added.in_bytes,
                    added.out_bytes,
                    subbed.in_bytes,
                    subbed.out_bytes,
                    json
                )
            }
            "counter" => {
                let counter = Counter::new();
                for op in fields[1].split(',') {
                    if op.is_empty() {
                        continue;
                    }
                    let (dir, amount) = op.split_once(':').unwrap();
                    let amount: i64 = amount.parse().unwrap();
                    match dir {
                        "in" => counter.record_in(amount),
                        "out" => counter.record_out(amount),
                        other => panic!("unknown counter op {other}"),
                    }
                }
                let snap = counter.snapshot();
                format!(
                    "counter\t{}\t{}\t{}",
                    fields[1], snap.in_bytes, snap.out_bytes
                )
            }
            "reset" => {
                store = Arc::new(GoldenStore::default());
                let t: i64 = fields[1].parse().unwrap();
                let fail_load: bool = fields[2].parse().unwrap();
                clock.store(t, Ordering::SeqCst);
                store.state.lock().unwrap().fail_load = fail_load;
                let clock_fn = {
                    let clock = Arc::clone(&clock);
                    Arc::new(move || clock.load(Ordering::SeqCst))
                };
                recorder = Some(
                    Recorder::with_clock(Arc::new(Counter::new()), Arc::clone(&store), clock_fn)
                        .await
                        .unwrap(),
                );
                format!("reset\t{t}\t{fail_load}")
            }
            "new_instance" => {
                let t: i64 = fields[1].parse().unwrap();
                clock.store(t, Ordering::SeqCst);
                let clock_fn = {
                    let clock = Arc::clone(&clock);
                    Arc::new(move || clock.load(Ordering::SeqCst))
                };
                recorder = Some(
                    Recorder::with_clock(Arc::new(Counter::new()), Arc::clone(&store), clock_fn)
                        .await
                        .unwrap(),
                );
                format!("new_instance\t{t}")
            }
            "fail" => {
                let which = fields[1];
                let flag: bool = fields[2].parse().unwrap();
                let mut state = store.state.lock().unwrap();
                match which {
                    "save" => state.fail_save = flag,
                    "load" => state.fail_load = flag,
                    other => panic!("unknown fail target {other}"),
                }
                format!("fail\t{which}\t{flag}")
            }
            "clock" => {
                let t: i64 = fields[1].parse().unwrap();
                clock.store(t, Ordering::SeqCst);
                format!("clock\t{t}")
            }
            "traffic" => {
                let in_b: i64 = fields[1].parse().unwrap();
                let out_b: i64 = fields[2].parse().unwrap();
                let r = recorder.as_ref().unwrap();
                r.counter().record_in(in_b);
                r.counter().record_out(out_b);
                format!("traffic\t{in_b}\t{out_b}")
            }
            "flush" => {
                let r = recorder.as_ref().unwrap();
                let outcome = match r.flush().await {
                    Ok(()) => "ok".to_owned(),
                    Err(error) => format!("err:{error}"),
                };
                let (saves, loads) = {
                    let state = store.state.lock().unwrap();
                    (state.saves, state.loads)
                };
                format!("flush\t{outcome}\t{saves}\t{loads}")
            }
            "snapshot" => {
                let r = recorder.as_ref().unwrap();
                let summary = r.snapshot();
                let json = serde_json::to_string(&summary).unwrap();
                format!("snapshot\t{json}")
            }
            other => panic!("line {}: unknown kind {other}", index + 1),
        };
        assert_eq!(got, line, "line {}", index + 1);
        count += 1;
    }
    println!("golden traffic: {count} lines");
}
