//! Runs bounded housekeeping away from request paths on `tokio` (ADR-012).
//!
//! Go takes the time and its ticker from the runtime. Here both are a
//! parameter, [`Clock`], so the schedule can be tested without waiting.

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, SystemTime};

use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio::time::{Instant, timeout, timeout_at};

/// The time between two rounds.
pub const INTERVAL: Duration = Duration::from_secs(5 * 60);
/// The time one task gets for one run.
pub const BATCH_TIMEOUT: Duration = Duration::from_secs(10);
/// The message Go logs for a failed run, with the fields dataset and error.
pub const WARNING: &str = "retention batch failed";

pub type TaskError = Box<dyn std::error::Error + Send + Sync>;
pub type BoxFuture = Pin<Box<dyn Future<Output = Result<(), TaskError>> + Send>>;

/// Tells a worker and its tasks to stop: Go's cancelable context.
pub struct Stop {
    tx: watch::Sender<bool>,
    children: Mutex<Vec<Weak<Stop>>>,
}

impl Default for Stop {
    fn default() -> Self {
        let (tx, _) = watch::channel(false);
        Self {
            tx,
            children: Mutex::new(Vec::new()),
        }
    }
}

impl Stop {
    pub fn is_set(&self) -> bool {
        *self.tx.borrow()
    }

    /// Sets this signal and the ones derived from it.
    pub fn set(&self) {
        self.tx.send_replace(true);
        let children = std::mem::take(&mut *self.children.lock().expect("stop"));
        for child in children {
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

    /// Completes once this signal is set.
    pub async fn cancelled(&self) {
        let mut rx = self.tx.subscribe();
        let _ = rx.wait_for(|&stopped| stopped).await;
    }

    /// Waits for `duration`; true when stopped before it passed.
    pub async fn wait(&self, duration: Duration) -> bool {
        if self.is_set() {
            return true;
        }
        timeout(duration, self.cancelled()).await.is_ok() || self.is_set()
    }
}

/// What a task gets for one run: Go's context with its timeout.
#[derive(Clone)]
pub struct Batch {
    stop: Arc<Stop>,
    deadline: Instant,
}

impl Batch {
    /// When the run has to be over.
    pub fn deadline(&self) -> Instant {
        self.deadline
    }

    /// Whether the worker was stopped or the time is up.
    pub fn is_done(&self) -> bool {
        self.stop.is_set() || Instant::now() >= self.deadline
    }

    /// Waits until the worker is stopped or the time is up.
    pub async fn wait(&self) {
        if self.is_done() {
            return;
        }
        let _ = timeout_at(self.deadline, self.stop.cancelled()).await;
    }
}

type Run = Box<dyn FnMut(Batch, SystemTime) -> BoxFuture + Send>;

pub struct Task {
    pub name: String,
    pub run: Run,
}

impl Task {
    pub fn new<F>(name: &str, mut run: impl FnMut(Batch, SystemTime) -> F + Send + 'static) -> Self
    where
        F: Future<Output = Result<(), TaskError>> + Send + 'static,
    {
        Self {
            name: name.into(),
            run: Box::new(move |batch, now| Box::pin(run(batch, now))),
        }
    }
}

/// The time, and the wait between two rounds.
pub trait Clock: Send {
    fn now(&self) -> SystemTime;
    /// Waits for the next tick; false when stopped first.
    fn tick(&mut self, stop: &Stop) -> impl Future<Output = bool> + Send;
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

    async fn tick(&mut self, stop: &Stop) -> bool {
        if stop.is_set() {
            return false;
        }
        if timeout_at(self.next, stop.cancelled()).await.is_ok() || stop.is_set() {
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
    if now < due {
        return due + INTERVAL;
    }
    let elapsed_nanos = now.saturating_duration_since(due).as_nanos();
    let step_nanos = INTERVAL.as_nanos();
    let periods = (elapsed_nanos / step_nanos) + 1;
    let delta_nanos = periods.saturating_mul(step_nanos);
    let secs = u64::try_from(delta_nanos / 1_000_000_000).unwrap_or(u64::MAX);
    let nanos = (delta_nanos % 1_000_000_000) as u32;
    due.checked_add(Duration::new(secs, nanos))
        .unwrap_or_else(|| now + INTERVAL)
}

/// Runs every task once and then again after every tick, until stopped. A
/// failed run is given to `warn` with the task's name, unless the worker
/// was stopped meanwhile.
pub async fn run(
    stop: &Arc<Stop>,
    clock: &mut impl Clock,
    warn: &(impl Fn(&str, &TaskError) + Sync),
    tasks: &mut [Task],
) {
    loop {
        for task in tasks.iter_mut() {
            if stop.is_set() {
                return;
            }
            let batch = Batch {
                stop: Arc::clone(stop),
                deadline: Instant::now() + BATCH_TIMEOUT,
            };
            if let Err(error) = (task.run)(batch, clock.now()).await
                && !stop.is_set()
            {
                warn(&task.name, &error);
            }
        }
        if !clock.tick(stop).await {
            return;
        }
    }
}

/// A running worker. Dropping it without [`Worker::stop`] leaves it running
/// until the caller's signal is set.
pub struct Worker {
    stop: Arc<Stop>,
    handle: JoinHandle<()>,
}

impl Worker {
    /// Stops and joins the worker, so callers can safely close the database
    /// and recorder afterwards.
    pub async fn stop(self) {
        self.stop.set();
        if let Err(err) = self.handle.await
            && err.is_panic()
        {
            std::panic::resume_unwind(err.into_panic());
        }
    }
}

/// Runs the tasks at startup and then every five minutes, on a `tokio` task.
/// The worker gets a signal derived from `parent`: once `parent` is set
/// nothing runs, and [`Worker::stop`] leaves `parent` alone.
pub fn start(
    parent: &Stop,
    mut clock: impl Clock + 'static,
    warn: impl Fn(&str, &TaskError) + Send + Sync + 'static,
    mut tasks: Vec<Task>,
) -> Worker {
    let stop = parent.child();
    let handle = {
        let stop = Arc::clone(&stop);
        tokio::spawn(async move { run(&stop, &mut clock, &warn, &mut tasks).await })
    };
    Worker { stop, handle }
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
