//! Waiting for media threads: a driver or Windows itself can hang in a call,
//! and that must not freeze the app.

use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use noxa_client::desktop::CaptureError;

/// Time for a device to open; some cameras take several seconds.
const START: Duration = Duration::from_secs(20);
/// Far longer than any step of a healthy media thread.
const STOP: Duration = Duration::from_secs(3);

/// Waits for the word of a new media thread that it runs.
pub fn started(ready: &Receiver<Result<(), CaptureError>>) -> Result<(), CaptureError> {
    ready.recv_timeout(START).unwrap_or_else(|e| {
        Err(CaptureError::Backend(match e {
            RecvTimeoutError::Timeout => "the device does not answer".to_owned(),
            RecvTimeoutError::Disconnected => "media thread died".to_owned(),
        }))
    })
}

/// Waits for a media thread that was told to stop. One that hangs is left
/// behind: it ends by itself if it ever goes on.
pub fn stopped(thread: JoinHandle<()>) {
    // A sink may close its own session: that thread cannot join itself.
    if thread.thread().id() == std::thread::current().id() {
        return;
    }
    let end = Instant::now() + STOP;
    while !thread.is_finished() {
        if Instant::now() >= end {
            tracing::warn!(thread = thread.thread().name(), "media thread hangs");
            return;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    let _ = thread.join();
}
