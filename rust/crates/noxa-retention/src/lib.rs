//! Runs bounded housekeeping away from request paths.
//!
//! Go takes the time and its ticker from the runtime. Here both are a
//! parameter, [`Clock`], so the schedule can be tested without waiting.

use std::sync::{Arc, Condvar, Mutex, Weak};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime};

/// The time between two rounds.
pub const INTERVAL: Duration = Duration::from_secs(5 * 60);
/// The time one task gets for one run.
pub const BATCH_TIMEOUT: Duration = Duration::from_secs(10);
/// The message Go logs for a failed run, with the fields dataset and error.
pub const WARNING: &str = "retention batch failed";

pub type TaskError = Box<dyn std::error::Error + Send + Sync>;

/// Tells a worker and its tasks to stop: Go's cancelable context.
#[derive(Default)]
pub struct Stop {
    stopped: Mutex<bool>,
    wake: Condvar,
    children: Mutex<Vec<Weak<Stop>>>,
}

impl Stop {
    pub fn is_set(&self) -> bool {
        *self.stopped.lock().expect("stop")
    }

    /// Sets this signal and the ones derived from it.
    pub fn set(&self) {
        *self.stopped.lock().expect("stop") = true;
        self.wake.notify_all();
        for child in self.children.lock().expect("stop").drain(..) {
            if let Some(child) = child.upgrade() {
                child.set();
            }
        }
    }

    /// A signal of its own that is also set when this one is, and whose
    /// setting leaves this one alone.
    pub fn child(&self) -> Arc<Self> {
        let child = Arc::new(Self::default());
        let mut children = self.children.lock().expect("stop");
        if self.is_set() {
            child.set();
        } else {
            children.retain(|other| other.strong_count() > 0);
            children.push(Arc::downgrade(&child));
        }
        child
    }

    /// Waits for `timeout`; true when stopped before it passed.
    pub fn wait(&self, timeout: Duration) -> bool {
        let stopped = self.stopped.lock().expect("stop");
        let (stopped, _) = self
            .wake
            .wait_timeout_while(stopped, timeout, |stopped| !*stopped)
            .expect("stop");
        *stopped
    }
}

/// What a task gets for one run: Go's context with its timeout.
pub struct Batch<'a> {
    stop: &'a Stop,
    deadline: Instant,
}

impl Batch<'_> {
    /// When the run has to be over.
    pub fn deadline(&self) -> Instant {
        self.deadline
    }

    /// Whether the worker was stopped or the time is up.
    pub fn is_done(&self) -> bool {
        self.stop.is_set() || Instant::now() >= self.deadline
    }

    /// Waits until the worker is stopped or the time is up.
    pub fn wait(&self) {
        self.stop
            .wait(self.deadline.saturating_duration_since(Instant::now()));
    }
}

type Run = Box<dyn FnMut(&Batch, SystemTime) -> Result<(), TaskError> + Send>;

pub struct Task {
    pub name: String,
    pub run: Run,
}

impl Task {
    pub fn new(
        name: &str,
        run: impl FnMut(&Batch, SystemTime) -> Result<(), TaskError> + Send + 'static,
    ) -> Self {
        Self {
            name: name.into(),
            run: Box::new(run),
        }
    }
}

/// The time, and the wait between two rounds.
pub trait Clock {
    fn now(&self) -> SystemTime;
    /// Waits for the next tick; false when stopped first.
    fn tick(&mut self, stop: &Stop) -> bool;
}

/// The clock of the machine, ticking every [`INTERVAL`] from its start. A
/// tick that passed during a round is not made up for twice, as in Go.
pub struct SystemClock {
    next: Instant,
}

impl Default for SystemClock {
    fn default() -> Self {
        Self {
            next: Instant::now() + INTERVAL,
        }
    }
}

impl Clock for SystemClock {
    fn now(&self) -> SystemTime {
        SystemTime::now()
    }

    fn tick(&mut self, stop: &Stop) -> bool {
        if stop.wait(self.next.saturating_duration_since(Instant::now())) {
            return false;
        }
        self.next = after_tick(self.next, Instant::now());
        true
    }
}

/// When the tick after the one due at `due` comes, seen at `now`. Go's
/// ticker keeps one tick that came late and drops the rest: the ticks stay
/// on their schedule and the ones that passed meanwhile are skipped.
fn after_tick(due: Instant, now: Instant) -> Instant {
    let mut next = due + INTERVAL;
    while next <= now {
        next += INTERVAL;
    }
    next
}

/// Runs every task once and then again after every tick, until stopped. A
/// failed run is given to `warn` with the task's name, unless the worker
/// was stopped meanwhile.
pub fn run(
    stop: &Stop,
    clock: &mut impl Clock,
    warn: &impl Fn(&str, &TaskError),
    tasks: &mut [Task],
) {
    loop {
        for task in tasks.iter_mut() {
            if stop.is_set() {
                return;
            }
            let batch = Batch {
                stop,
                deadline: Instant::now() + BATCH_TIMEOUT,
            };
            if let Err(error) = (task.run)(&batch, clock.now())
                && !stop.is_set()
            {
                warn(&task.name, &error);
            }
        }
        if !clock.tick(stop) {
            return;
        }
    }
}

/// A running worker. Dropping it without [`Worker::stop`] leaves it running
/// until the caller's signal is set.
pub struct Worker {
    stop: Arc<Stop>,
    thread: JoinHandle<()>,
}

impl Worker {
    /// Stops and joins the worker, so callers can safely close the database
    /// and recorder afterwards.
    pub fn stop(self) {
        self.stop.set();
        self.thread.join().expect("retention worker");
    }
}

/// Runs the tasks at startup and then every five minutes, on a thread of
/// its own. The worker gets a signal derived from `parent`: once `parent`
/// is set nothing runs, and [`Worker::stop`] leaves `parent` alone.
pub fn start(
    parent: &Stop,
    mut clock: impl Clock + Send + 'static,
    warn: impl Fn(&str, &TaskError) + Send + 'static,
    mut tasks: Vec<Task>,
) -> Worker {
    let stop = parent.child();
    let thread = {
        let stop = Arc::clone(&stop);
        std::thread::spawn(move || run(&stop, &mut clock, &warn, &mut tasks))
    };
    Worker { stop, thread }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The ticks a receiver gets that is busy for `busy` intervals first,
    /// in intervals from the start.
    fn ticks(busy: f64) -> Vec<f64> {
        let start = Instant::now();
        let at = |intervals: f64| start + INTERVAL.mul_f64(intervals);
        let (mut due, mut now) = (at(1.0), at(busy));
        (0..4)
            .map(|_| {
                // A tick that is due is received at once.
                now = now.max(due);
                due = after_tick(due, now);
                now.duration_since(start).as_secs_f64() / INTERVAL.as_secs_f64()
            })
            .collect()
    }

    /// The expected values are what Go 1.27.5 printed for a ticker of 200 ms
    /// whose receiver slept first, in periods and rounded to a quarter; the
    /// program is not in the repository because it measures real time.
    #[test]
    fn late_ticks_are_received_once_and_the_schedule_stays() {
        assert_eq!(ticks(0.0), [1.0, 2.0, 3.0, 4.0]);
        assert_eq!(ticks(0.5), [1.0, 2.0, 3.0, 4.0]);
        assert_eq!(ticks(1.5), [1.5, 2.0, 3.0, 4.0]);
        assert_eq!(ticks(2.5), [2.5, 3.0, 4.0, 5.0]);
        assert_eq!(ticks(4.25), [4.25, 5.0, 6.0, 7.0]);
    }
}
