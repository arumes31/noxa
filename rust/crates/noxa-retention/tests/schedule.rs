//! What the golden file cannot reach: the rounds after the first, with a
//! clock that ticks at once and with `tokio::time::pause()`. The tests of
//! worker_test.go are the scenarios "stop during a task" and "canceled
//! parent" of tests/golden.rs.

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use noxa_retention::{Clock, INTERVAL, Stop, SystemClock, Task, TaskError, Worker, run, start};
use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};

/// Ticks at once, `rounds` times, one hour apart, and then stops the worker.
struct Ticks {
    rounds: u32,
    now: SystemTime,
}

impl Clock for Ticks {
    fn now(&self) -> SystemTime {
        self.now
    }

    async fn tick(&mut self, stop: &Stop) -> bool {
        if self.rounds == 0 {
            stop.set();
        }
        self.rounds = self.rounds.saturating_sub(1);
        self.now += Duration::from_secs(3600);
        !stop.is_set()
    }
}

#[tokio::test]
async fn every_round_runs_every_task_in_order_with_the_time_of_the_clock() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let warnings = AtomicU32::new(0);
    let task = |name: &'static str, fails: bool| {
        let seen = Arc::clone(&seen);
        Task::new(name, move |_, now| {
            let seen = Arc::clone(&seen);
            async move {
                let hours = now
                    .duration_since(SystemTime::UNIX_EPOCH)
                    .expect("time")
                    .as_secs()
                    / 3600;
                seen.lock().expect("seen").push((name, hours));
                if fails {
                    Err("unavailable".into())
                } else {
                    Ok(())
                }
            }
        })
    };
    let mut tasks = [task("a", false), task("b", true)];
    let mut clock = Ticks {
        rounds: 2,
        now: SystemTime::UNIX_EPOCH,
    };
    let warn = |dataset: &str, error: &TaskError| {
        assert_eq!((dataset, error.to_string().as_str()), ("b", "unavailable"));
        warnings.fetch_add(1, Ordering::Relaxed);
    };
    run(&Arc::new(Stop::default()), &mut clock, &warn, &mut tasks).await;
    let want = [("a", 0), ("b", 0), ("a", 1), ("b", 1), ("a", 2), ("b", 2)];
    assert_eq!(*seen.lock().expect("seen"), want);
    assert_eq!(warnings.load(Ordering::Relaxed), 3);
}

/// A worker whose only task waits until it is stopped and then reports.
async fn waiting_worker(parent: &Stop) -> (Worker, UnboundedReceiver<&'static str>) {
    let (sender, mut receiver) = unbounded_channel();
    let task = Task::new("waits", move |batch, _| {
        let sender = sender.clone();
        async move {
            sender.send("entered").expect("send");
            batch.wait().await;
            sender.send("over").expect("send");
            Ok(())
        }
    });
    let warn = |_: &str, _: &TaskError| panic!("nothing fails");
    let worker = start(parent, SystemClock::default(), warn, vec![task]);
    assert_eq!(receiver.recv().await, Some("entered"));
    (worker, receiver)
}

#[tokio::test]
async fn stopping_the_worker_leaves_the_signal_of_the_caller_alone() {
    let parent = Stop::default();
    let (worker, mut receiver) = waiting_worker(&parent).await;
    let (other, mut other_receiver) = waiting_worker(&parent).await;
    worker.stop().await;
    assert_eq!(receiver.try_recv(), Ok("over"));
    assert!(!parent.is_set());
    // A second worker of the same caller goes on.
    assert!(other_receiver.try_recv().is_err());
    other.stop().await;
    assert!(!parent.is_set());
}

#[tokio::test]
async fn the_signal_of_the_caller_stops_the_worker() {
    let parent = Stop::default();
    let (worker, mut receiver) = waiting_worker(&parent).await;
    parent.set();
    assert_eq!(receiver.recv().await, Some("over"));
    worker.stop().await;
    // A worker started after that runs nothing.
    let must_not_run = Task::new("must not run", |_, _| async {
        panic!("ran after the stop")
    });
    start(
        &parent,
        SystemClock::default(),
        |_: &str, _: &TaskError| (),
        vec![must_not_run],
    )
    .stop()
    .await;
}

#[tokio::test(start_paused = true)]
async fn system_clock_ticks_on_five_minute_intervals() {
    let parent = Stop::default();
    let (tx, mut rx) = unbounded_channel();
    let task = Task::new("tick", move |_, _| {
        let tx = tx.clone();
        async move {
            tx.send(()).expect("send");
            Ok(())
        }
    });
    let worker = start(
        &parent,
        SystemClock::default(),
        |_: &str, _: &TaskError| panic!("nothing fails"),
        vec![task],
    );
    // Startup round runs immediately.
    assert_eq!(rx.recv().await, Some(()));
    assert!(rx.try_recv().is_err());

    // Advance virtual time by one interval for round 2, then again for round 3.
    tokio::time::advance(INTERVAL).await;
    assert_eq!(rx.recv().await, Some(()));

    tokio::time::advance(INTERVAL).await;
    assert_eq!(rx.recv().await, Some(()));

    worker.stop().await;
}
