//! What the golden file cannot reach: the rounds after the first, with a
//! clock that ticks at once. The tests of worker_test.go are the scenarios
//! "stop during a task" and "canceled parent" of tests/golden.rs.

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use noxa_retention::{Clock, Stop, SystemClock, Task, TaskError, run, start};

/// Ticks at once, `rounds` times, one hour apart, and then stops the worker.
struct Ticks {
    rounds: u32,
    now: SystemTime,
}

impl Clock for Ticks {
    fn now(&self) -> SystemTime {
        self.now
    }

    fn tick(&mut self, stop: &Stop) -> bool {
        if self.rounds == 0 {
            stop.set();
        }
        self.rounds = self.rounds.saturating_sub(1);
        self.now += Duration::from_secs(3600);
        !stop.is_set()
    }
}

#[test]
fn every_round_runs_every_task_in_order_with_the_time_of_the_clock() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let warnings = AtomicU32::new(0);
    let task = |name: &'static str, fails: bool| {
        let seen = Arc::clone(&seen);
        Task::new(name, move |_, now| {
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
    run(&Stop::default(), &mut clock, &warn, &mut tasks);
    let want = [("a", 0), ("b", 0), ("a", 1), ("b", 1), ("a", 2), ("b", 2)];
    assert_eq!(*seen.lock().expect("seen"), want);
    assert_eq!(warnings.load(Ordering::Relaxed), 3);
}

/// A worker whose only task waits until it is stopped and then reports.
fn waiting_worker(
    parent: &Stop,
) -> (
    noxa_retention::Worker,
    std::sync::mpsc::Receiver<&'static str>,
) {
    let (sender, receiver) = std::sync::mpsc::channel();
    let task = Task::new("waits", move |batch, _| {
        sender.send("entered").expect("send");
        batch.wait();
        sender.send("over").expect("send");
        Ok(())
    });
    let warn = |_: &str, _: &TaskError| panic!("nothing fails");
    let worker = start(parent, SystemClock::default(), warn, vec![task]);
    assert_eq!(receiver.recv(), Ok("entered"));
    (worker, receiver)
}

#[test]
fn stopping_the_worker_leaves_the_signal_of_the_caller_alone() {
    let parent = Stop::default();
    let (worker, receiver) = waiting_worker(&parent);
    let (other, other_receiver) = waiting_worker(&parent);
    worker.stop();
    assert_eq!(receiver.try_recv(), Ok("over"));
    assert!(!parent.is_set());
    // A second worker of the same caller goes on.
    assert!(other_receiver.try_recv().is_err());
    other.stop();
    assert!(!parent.is_set());
}

#[test]
fn the_signal_of_the_caller_stops_the_worker() {
    let parent = Stop::default();
    let (worker, receiver) = waiting_worker(&parent);
    parent.set();
    assert_eq!(receiver.recv(), Ok("over"));
    worker.stop();
    // A worker started after that runs nothing.
    let must_not_run = Task::new("must not run", |_, _| panic!("ran after the stop"));
    start(
        &parent,
        SystemClock::default(),
        |_: &str, _: &TaskError| (),
        vec![must_not_run],
    )
    .stop();
}
