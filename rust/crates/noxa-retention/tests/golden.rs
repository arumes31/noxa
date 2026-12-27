//! Runs the scenarios of rust/golden/retention/golden.txt, which the Go
//! original printed (see gen.go there for the format), and must see the
//! same events. A scenario this test does not know fails it.

use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use noxa_retention::{BATCH_TIMEOUT, Batch, Stop, SystemClock, Task, TaskError, WARNING, start};
use tokio::sync::mpsc::{UnboundedSender, unbounded_channel};
use tokio::time::Instant;

const GOLDEN: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../golden/retention/golden.txt"
);

type Events = Arc<Mutex<Vec<String>>>;

fn unavailable() -> Result<(), TaskError> {
    Err("unavailable".into())
}

/// A task that records its run and then does what `then` says.
fn task<F>(
    events: &Events,
    name: &'static str,
    mut then: impl FnMut(Batch) -> F + Send + 'static,
) -> Task
where
    F: Future<Output = Result<(), TaskError>> + Send + 'static,
{
    let events = Arc::clone(events);
    Task::new(name, move |batch, _now| {
        let left = batch.deadline().saturating_duration_since(Instant::now());
        assert!(left > BATCH_TIMEOUT - Duration::from_secs(1) && left <= BATCH_TIMEOUT);
        events
            .lock()
            .expect("events")
            .push(format!("run\t{name}\tdeadline 10s"));
        then(batch)
    })
}

/// Starts the worker, lets `during` say when to stop it, and returns the
/// events.
async fn play<F>(
    stop: Arc<Stop>,
    during: impl FnOnce() -> F,
    tasks: impl FnOnce(&Events) -> Vec<Task>,
) -> Vec<String>
where
    F: Future<Output = ()>,
{
    let events = Events::default();
    let warned = Arc::clone(&events);
    let warn = move |dataset: &str, error: &TaskError| {
        let line = format!("warn\t{WARNING}\tdataset={dataset}\terror={error}");
        warned.lock().expect("events").push(line);
    };
    let worker = start(&stop, SystemClock::default(), warn, tasks(&events));
    during().await;
    worker.stop().await;
    let mut events = std::mem::take(&mut *events.lock().expect("events"));
    events.push("end".into());
    events
}

fn signal(
    sender: UnboundedSender<()>,
) -> impl FnMut(Batch) -> std::future::Ready<Result<(), TaskError>> + Send + 'static {
    move |_| {
        sender.send(()).expect("signal");
        std::future::ready(Ok(()))
    }
}

async fn scenario(name: &str) -> Vec<String> {
    let stop = Arc::new(Stop::default());
    let (sender, mut receiver) = unbounded_channel();
    match name {
        "startup" => {
            play(
                stop,
                || async move {
                    receiver.recv().await.expect("signal");
                    tokio::time::sleep(Duration::from_millis(50)).await;
                },
                |events| {
                    vec![
                        task(events, "first", |_| async { Ok(()) }),
                        task(events, "failure", |_| async { unavailable() }),
                        task(events, "second failure", |_| async { Err("".into()) }),
                        task(events, "last", signal(sender)),
                    ]
                },
            )
            .await
        }
        "stop during a task" => {
            play(
                stop,
                || async move {
                    receiver.recv().await.expect("signal");
                },
                |events| {
                    let over = Arc::clone(events);
                    vec![
                        task(events, "failure", |_| async { unavailable() }),
                        task(events, "pending", move |batch| {
                            let sender = sender.clone();
                            let over = Arc::clone(&over);
                            async move {
                                sender.send(()).expect("signal");
                                batch.wait().await;
                                assert!(batch.is_done());
                                let line = "run\tpending is over\tdeadline 10s".to_string();
                                over.lock().expect("events").push(line);
                                Err("canceled".into())
                            }
                        }),
                        task(events, "must not run", |_| async { Ok(()) }),
                    ]
                },
            )
            .await
        }
        "canceled parent" => {
            stop.set();
            play(
                stop,
                || async {},
                |events| vec![task(events, "must not run", |_| async { Ok(()) })],
            )
            .await
        }
        "parent ends during a task" => {
            let parent = Arc::clone(&stop);
            play(
                stop,
                || async move {
                    receiver.recv().await.expect("signal");
                },
                |events| {
                    vec![
                        task(events, "ends the parent", move |_| {
                            let parent = Arc::clone(&parent);
                            let sender = sender.clone();
                            async move {
                                parent.set();
                                sender.send(()).expect("signal");
                                unavailable()
                            }
                        }),
                        task(events, "must not run", |_| async { Ok(()) }),
                    ]
                },
            )
            .await
        }
        "no tasks" => play(stop, || async {}, |_| Vec::new()).await,
        _ => panic!("not a scenario this test knows: {name}"),
    }
}

#[tokio::test]
async fn every_line_of_the_golden_file() {
    let text = std::fs::read_to_string(GOLDEN).expect("golden file");
    let lines: Vec<&str> = text.lines().collect();
    let mut read = 0;
    while read < lines.len() {
        let name = lines[read].split('\t').next().expect("scenario");
        for event in scenario(name).await {
            let line = lines.get(read).copied().unwrap_or("nothing");
            assert_eq!(format!("{name}\t{event}"), line, "line {}", read + 1);
            read += 1;
        }
    }
    assert_eq!(read, text.bytes().filter(|&byte| byte == b'\n').count());
    assert!(read > 0);
    println!("golden retention: {read} lines");
}
