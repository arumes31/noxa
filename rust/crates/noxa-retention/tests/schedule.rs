//! What the golden file cannot reach: the rounds after the first, with a
//! clock that ticks at once. The tests of worker_test.go are the scenarios
//! "stop during a task" and "canceled parent" of tests/golden.rs.

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use noxa_retention::{Clock, Stop, Task, TaskError, run};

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
