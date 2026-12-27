// SPDX-FileCopyrightText: 2026 The Pion community <https://pion.ly>
// SPDX-License-Identifier: MIT

use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use noxa_cc::Header;

const EXTENSION_PROFILE_ONE_BYTE: u16 = 0xBEDE;
const EXTENSION_PROFILE_TWO_BYTE: u16 = 0x1000;

/// Returns pion's `rtp.Header.MarshalSize` for a [`Header`].
pub fn header_marshal_size(header: &Header) -> usize {
    let mut size = 12 + header.csrc.len() * 4;
    if header.extension {
        let payloads = header.extensions.iter().map(|(_, p)| p.len());
        let extensions: usize = match header.extension_profile {
            EXTENSION_PROFILE_ONE_BYTE => payloads.map(|len| 1 + len).sum(),
            EXTENSION_PROFILE_TWO_BYTE => payloads.map(|len| 2 + len).sum(),
            _ => payloads.take(1).sum(),
        };
        size += (4 + extensions).div_ceil(4) * 4;
    }
    size
}

/// Errors produced by packet writers and pacers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PacerError {
    UnknownStream(u32),
    Feedback(noxa_cc::Error),
    Message(String),
}

impl fmt::Display for PacerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownStream(ssrc) => write!(f, "unknown ssrc: {ssrc}"),
            Self::Feedback(err) => err.fmt(f),
            Self::Message(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for PacerError {}

impl From<noxa_cc::Error> for PacerError {
    fn from(err: noxa_cc::Error) -> Self {
        Self::Feedback(err)
    }
}

/// Writes an outgoing RTP packet (header + payload), returning bytes written.
pub trait RtpWriter: Send + Sync {
    fn write(&self, header: &Header, payload: &[u8]) -> Result<usize, PacerError>;
}

/// Closure adapter implementing [`RtpWriter`].
pub struct RtpWriterFn<F>(pub F);

impl<F> RtpWriter for RtpWriterFn<F>
where
    F: Fn(&Header, &[u8]) -> Result<usize, PacerError> + Send + Sync,
{
    fn write(&self, header: &Header, payload: &[u8]) -> Result<usize, PacerError> {
        (self.0)(header, payload)
    }
}

/// Interface implemented by packet pacers.
pub trait Pacer: RtpWriter {
    fn add_stream(&self, ssrc: u32, writer: Arc<dyn RtpWriter>);
    fn set_target_bitrate(&self, rate: i64);
    fn close(&self) -> Result<(), PacerError>;
}

struct QueuedItem {
    header: Header,
    payload: Vec<u8>,
}

struct PacerState {
    f: f64,
    target_bitrate: Mutex<i64>,
    pacing_interval: Duration,
    queue: Mutex<VecDeque<QueuedItem>>,
    writers: RwLock<HashMap<u32, Arc<dyn RtpWriter>>>,
    done: Mutex<bool>,
    wake: Condvar,
}

fn advance_next_tick(next_tick: Instant, now: Instant, interval: Duration) -> Instant {
    if next_tick > now {
        return next_tick;
    }
    let interval_nanos = interval.as_nanos();
    if interval_nanos == 0 {
        return now;
    }
    let behind_nanos = now.duration_since(next_tick).as_nanos();
    let steps = (behind_nanos / interval_nanos) + 1;
    let advance_nanos = steps.saturating_mul(interval_nanos);
    let advance = Duration::new(
        (advance_nanos / 1_000_000_000).min(u64::MAX as u128) as u64,
        (advance_nanos % 1_000_000_000) as u32,
    );
    next_tick.checked_add(advance).unwrap_or(now)
}

impl PacerState {
    fn get_target_bitrate(&self) -> i64 {
        *self.target_bitrate.lock().expect("pacer bitrate lock")
    }

    fn run(&self) {
        let mut last_sent = Instant::now();
        let mut next_tick = last_sent + self.pacing_interval;
        loop {
            let mut done = self.done.lock().expect("pacer done lock");
            while !*done {
                let now = Instant::now();
                if now >= next_tick {
                    break;
                }
                let (guard, _) = self
                    .wake
                    .wait_timeout(done, next_tick - now)
                    .expect("pacer condvar");
                done = guard;
            }
            if *done {
                return;
            }
            drop(done);

            let now = Instant::now();
            next_tick = advance_next_tick(next_tick, now, self.pacing_interval);
            let elapsed_ms = now.saturating_duration_since(last_sent).as_millis() as i64;
            let mut budget =
                ((elapsed_ms as f64) * (self.get_target_bitrate() as f64) / 8000.0) as i64;

            loop {
                if budget <= 0 {
                    break;
                }
                let next = {
                    let mut q = self.queue.lock().expect("pacer queue lock");
                    q.pop_front()
                };
                let Some(item) = next else {
                    break;
                };
                let writer = self
                    .writers
                    .read()
                    .expect("pacer writers lock")
                    .get(&item.header.ssrc)
                    .cloned();
                let Some(writer) = writer else {
                    continue;
                };
                let n = writer.write(&item.header, &item.payload).unwrap_or(0);
                last_sent = now;
                budget -= n as i64;
            }
        }
    }
}

/// Implements a leaky-bucket packet pacer draining queued packets on a 5 ms
/// cadence at `1.5x` the configured target bitrate.
pub struct LeakyBucketPacer {
    state: Arc<PacerState>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

impl LeakyBucketPacer {
    pub fn new(initial_bitrate: i64) -> Self {
        let state = Arc::new(PacerState {
            f: 1.5,
            target_bitrate: Mutex::new(initial_bitrate),
            pacing_interval: Duration::from_millis(5),
            queue: Mutex::new(VecDeque::new()),
            writers: RwLock::new(HashMap::new()),
            done: Mutex::new(false),
            wake: Condvar::new(),
        });
        let worker_state = Arc::clone(&state);
        let handle = std::thread::spawn(move || worker_state.run());
        Self {
            state,
            worker: Mutex::new(Some(handle)),
        }
    }

    pub fn target_bitrate(&self) -> i64 {
        self.state.get_target_bitrate()
    }
}

impl RtpWriter for LeakyBucketPacer {
    fn write(&self, header: &Header, payload: &[u8]) -> Result<usize, PacerError> {
        let total = header_marshal_size(header) + payload.len();
        self.state
            .queue
            .lock()
            .expect("pacer queue lock")
            .push_back(QueuedItem {
                header: header.clone(),
                payload: payload.to_vec(),
            });
        Ok(total)
    }
}

impl Pacer for LeakyBucketPacer {
    fn add_stream(&self, ssrc: u32, writer: Arc<dyn RtpWriter>) {
        self.state
            .writers
            .write()
            .expect("pacer writers lock")
            .insert(ssrc, writer);
    }

    fn set_target_bitrate(&self, rate: i64) {
        *self
            .state
            .target_bitrate
            .lock()
            .expect("pacer bitrate lock") = (self.state.f * (rate as f64)) as i64;
    }

    fn close(&self) -> Result<(), PacerError> {
        {
            let mut done = self.state.done.lock().expect("pacer done lock");
            *done = true;
            self.state.wake.notify_all();
        }
        if let Some(handle) = self.worker.lock().expect("pacer worker lock").take() {
            let _ = handle.join();
        }
        self.state
            .writers
            .write()
            .expect("pacer writers lock")
            .clear();
        Ok(())
    }
}

impl Drop for LeakyBucketPacer {
    fn drop(&mut self) {
        let _ = self.close();
    }
}

/// Pacer that immediately forwards incoming packets without queueing.
#[derive(Default)]
pub struct NoOpPacer {
    writers: Mutex<HashMap<u32, Arc<dyn RtpWriter>>>,
}

impl NoOpPacer {
    pub fn new() -> Self {
        Self::default()
    }
}

impl RtpWriter for NoOpPacer {
    fn write(&self, header: &Header, payload: &[u8]) -> Result<usize, PacerError> {
        let writer = self
            .writers
            .lock()
            .expect("noop pacer lock")
            .get(&header.ssrc)
            .cloned();
        match writer {
            Some(writer) => writer.write(header, payload),
            None => Err(PacerError::UnknownStream(header.ssrc)),
        }
    }
}

impl Pacer for NoOpPacer {
    fn add_stream(&self, ssrc: u32, writer: Arc<dyn RtpWriter>) {
        self.writers
            .lock()
            .expect("noop pacer lock")
            .insert(ssrc, writer);
    }

    fn set_target_bitrate(&self, _rate: i64) {}

    fn close(&self) -> Result<(), PacerError> {
        self.writers.lock().expect("noop pacer lock").clear();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn advance_next_tick_catches_up_in_o1() {
        let base = Instant::now();
        let interval = Duration::from_millis(5);

        assert_eq!(advance_next_tick(base, base, interval), base + interval);
        assert_eq!(
            advance_next_tick(base, base + Duration::from_millis(4), interval),
            base + interval
        );
        assert_eq!(
            advance_next_tick(base, base + interval, interval),
            base + Duration::from_millis(10)
        );
        assert_eq!(
            advance_next_tick(base + interval, base, interval),
            base + interval
        );
        let one_hour = Duration::from_secs(3600);
        assert_eq!(
            advance_next_tick(base, base + one_hour, interval),
            base + one_hour + interval
        );
    }
}
