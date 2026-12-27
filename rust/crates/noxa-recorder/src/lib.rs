//! Server-side FFmpeg recording of channel streams with capability-confined
//! recording roots, bounded UDP/RTP taps, per-participant/slot coordination,
//! manifest output, and 30-day retention pruning (port of `internal/recorder`).

pub mod channel;
pub mod recorder;
pub mod recording_root;
pub mod retention;
pub mod tap;

use std::fmt;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use noxa_gocompat_time::Time;

pub use channel::{
    CAPTURE_QUEUE_BYTES, CaptureManifest, CaptureTrack, ChannelRecorder,
    DEFAULT_AUDIO_IDLE_TIMEOUT, DEFAULT_VIDEO_IDLE_TIMEOUT, MAX_MANIFEST_NOTES,
};
pub use recorder::{
    Command, Config, DEFAULT_KILL_WAIT, DEFAULT_MAX_CONCURRENT, DEFAULT_STOP_GRACE_PERIOD,
    ExecFunc, MAX_CONCURRENT_LIMIT, Observers, OsCommand, Recorder, Session, TapRouter,
    VIDEO_RING_BYTES, build_args, build_sdp, build_stream_args, build_stream_sdp, default_exec,
    free_udp_port_avoiding, tap_id,
};
pub use recording_root::{
    RecordingRoot, cleanup_failed_recording_files, create_recording_paths, open_recording_root,
    remove_recording_artifact, secure_recording_output, verify_recording_root,
};
pub use retention::{
    MAX_MANIFEST_BYTES, MAX_PRUNE_FILES, RETENTION_DAYS, is_capture_media_name,
    parse_capture_manifest_channel,
};
pub use tap::{BufferedTap, Tap};

/// Sentinel error kinds matching `internal/recorder`'s exported `Err*` vars.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ErrorKind {
    Disabled,
    AlreadyRecording,
    Capacity,
    NotRecording,
    Closed,
    InvalidConfig,
    StopTimeout,
    StartDrainTimeout,
    StartupCleanupTimeout,
    InvalidPacket,
    Canceled,
    Other,
}

impl ErrorKind {
    pub fn message(self) -> &'static str {
        match self {
            Self::Disabled => "recorder: recording is disabled",
            Self::AlreadyRecording => "recorder: channel is already being recorded",
            Self::Capacity => "recorder: concurrent recording limit reached",
            Self::NotRecording => "recorder: channel is not being recorded",
            Self::Closed => "recorder: recorder is closed",
            Self::InvalidConfig => "recorder: invalid configuration",
            Self::StopTimeout => "recorder: recording stop deadline exceeded",
            Self::StartDrainTimeout => "recorder: startup drain deadline exceeded",
            Self::StartupCleanupTimeout => "recorder: startup cleanup deadline exceeded",
            Self::InvalidPacket => "recorder: RTP packet is nil",
            Self::Canceled => "context canceled",
            Self::Other => "recorder error",
        }
    }
}

/// Structured recorder error supporting Go `errors.Is` and `errors.Join`
/// matching across wrapped and joined error chains.
#[derive(Debug, Clone)]
pub struct RecorderError {
    kind: ErrorKind,
    message: String,
    joined: Vec<RecorderError>,
}

impl RecorderError {
    pub fn sentinel(kind: ErrorKind) -> Self {
        Self {
            kind,
            message: kind.message().to_owned(),
            joined: Vec::new(),
        }
    }

    pub fn with_context(kind: ErrorKind, detail: impl Into<String>) -> Self {
        let detail = detail.into();
        let message = match kind {
            ErrorKind::Other => detail,
            _ => format!("{}: {detail}", kind.message()),
        };
        Self {
            kind,
            message,
            joined: Vec::new(),
        }
    }

    pub fn wrap(prefix: impl Into<String>, inner: RecorderError) -> Self {
        let prefix = prefix.into();
        let message = format!("{prefix}: {}", inner.message);
        Self {
            kind: inner.kind,
            message,
            joined: vec![inner],
        }
    }

    pub fn other(msg: impl Into<String>) -> Self {
        Self {
            kind: ErrorKind::Other,
            message: msg.into(),
            joined: Vec::new(),
        }
    }

    pub fn join(errs: impl IntoIterator<Item = Option<RecorderError>>) -> Option<RecorderError> {
        let mut items: Vec<RecorderError> = Vec::new();
        for e in errs.into_iter().flatten() {
            items.push(e);
        }
        match items.len() {
            0 => None,
            1 => items.pop(),
            _ => {
                let message = items
                    .iter()
                    .map(|e| e.to_string())
                    .collect::<Vec<_>>()
                    .join("\n");
                let kind = items[0].kind;
                Some(Self {
                    kind,
                    message,
                    joined: items,
                })
            }
        }
    }

    pub fn join_results(
        a: Result<(), RecorderError>,
        b: Result<(), RecorderError>,
    ) -> Result<(), RecorderError> {
        match Self::join([a.err(), b.err()]) {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    /// Reports whether this error or any wrapped/joined child matches `kind`.
    pub fn is(&self, kind: ErrorKind) -> bool {
        if self.kind == kind {
            return true;
        }
        self.joined.iter().any(|e| e.is(kind))
    }

    pub fn kind(&self) -> ErrorKind {
        self.kind
    }
}

impl fmt::Display for RecorderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for RecorderError {}

type CancelCallback = Box<dyn FnOnce() + Send + 'static>;

struct CancelInner {
    cancelled: bool,
    next_id: u64,
    callbacks: Vec<(u64, CancelCallback)>,
}

/// Lightweight thread-safe cancellation token mirroring Go's `context.Context`
/// cancellation and `context.AfterFunc`.
#[derive(Clone)]
pub struct CancelToken {
    inner: Arc<(Mutex<CancelInner>, Condvar)>,
}

impl Default for CancelToken {
    fn default() -> Self {
        Self::new()
    }
}

impl CancelToken {
    pub fn new() -> Self {
        Self {
            inner: Arc::new((
                Mutex::new(CancelInner {
                    cancelled: false,
                    next_id: 1,
                    callbacks: Vec::new(),
                }),
                Condvar::new(),
            )),
        }
    }

    pub fn cancel(&self) {
        let callbacks = {
            let mut guard = self.inner.0.lock().unwrap_or_else(|e| e.into_inner());
            if guard.cancelled {
                return;
            }
            guard.cancelled = true;
            self.inner.1.notify_all();
            std::mem::take(&mut guard.callbacks)
        };
        for (_, cb) in callbacks {
            cb();
        }
    }

    pub fn is_cancelled(&self) -> bool {
        self.inner
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .cancelled
    }

    pub fn check(&self) -> Result<(), RecorderError> {
        if self.is_cancelled() {
            Err(RecorderError::sentinel(ErrorKind::Canceled))
        } else {
            Ok(())
        }
    }

    pub fn wait(&self) {
        let mut guard = self.inner.0.lock().unwrap_or_else(|e| e.into_inner());
        while !guard.cancelled {
            guard = self.inner.1.wait(guard).unwrap_or_else(|e| e.into_inner());
        }
    }

    /// Waits up to `dur` for cancellation, returning `true` if cancelled.
    pub fn wait_timeout(&self, dur: Duration) -> bool {
        let mut guard = self.inner.0.lock().unwrap_or_else(|e| e.into_inner());
        if guard.cancelled {
            return true;
        }
        let deadline = std::time::Instant::now() + dur;
        while !guard.cancelled {
            let now = std::time::Instant::now();
            if now >= deadline {
                return false;
            }
            let (g, _) = self
                .inner
                .1
                .wait_timeout(guard, deadline - now)
                .unwrap_or_else(|e| e.into_inner());
            guard = g;
        }
        true
    }

    /// Returns the number of currently registered cancellation callbacks.
    pub fn callback_count(&self) -> usize {
        self.inner
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .callbacks
            .len()
    }

    /// Registers `f` to run when this token is cancelled (or immediately if
    /// already cancelled). Returns a disarm closure that returns `true` iff it
    /// prevented `f` from running (exact semantics of Go `context.AfterFunc`).
    pub fn after_cancel<F>(&self, f: F) -> Box<dyn FnOnce() -> bool + Send>
    where
        F: FnOnce() + Send + 'static,
    {
        let mut guard = self.inner.0.lock().unwrap_or_else(|e| e.into_inner());
        if guard.cancelled {
            drop(guard);
            f();
            return Box::new(|| false);
        }
        let id = guard.next_id;
        guard.next_id += 1;
        guard.callbacks.push((id, Box::new(f)));
        drop(guard);

        let inner = Arc::clone(&self.inner);
        Box::new(move || {
            let mut g = inner.0.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(pos) = g.callbacks.iter().position(|(cb_id, _)| *cb_id == id) {
                let _ = g.callbacks.remove(pos);
                true
            } else {
                false
            }
        })
    }
}

/// Converts Unix seconds + nanoseconds to UTC `(year, month, day, hour, min, sec, nsec)`.
pub(crate) fn unix_to_utc_parts(secs: i64, nsec: u32) -> (i64, u32, u32, u32, u32, u32, u32) {
    let days = secs.div_euclid(86_400);
    let secs_of_day = secs.rem_euclid(86_400) as u32;
    let hour = secs_of_day / 3600;
    let min = (secs_of_day % 3600) / 60;
    let sec = secs_of_day % 60;

    // Howard Hinnant's civil_from_days algorithm (exact Gregorian calendar).
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64; // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365; // [0, 399]
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let d = doy - (153 * mp + 2) / 5 + 1; // [1, 31]
    let m = if mp < 10 { mp + 3 } else { mp - 9 }; // [1, 12]
    let year = y + i64::from(m <= 2);
    (year, m as u32, d as u32, hour, min, sec, nsec)
}

fn utc_parts_to_unix(
    year: i64,
    month: u32,
    day: u32,
    hour: u32,
    min: u32,
    sec: u32,
) -> Option<i64> {
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) || hour > 23 || min > 59 || sec > 59 {
        return None;
    }
    let y = year - i64::from(month <= 2);
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let m = u64::from(month);
    let d = u64::from(day);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + (doe as i64) - 719_468;
    // Validate round-trip (catches Feb 30, Apr 31, etc.).
    let (ry, rm, rd, _, _, _, _) = unix_to_utc_parts(days * 86_400, 0);
    if ry != year || rm != month || rd != day {
        return None;
    }
    Some(days * 86_400 + i64::from(hour) * 3600 + i64::from(min) * 60 + i64::from(sec))
}

fn time_to_unix_parts(t: Time) -> (i64, u32) {
    (t.unix(), t.nanosecond() as u32)
}

fn parse_ascii_digits<T: std::str::FromStr>(s: &str) -> Option<T> {
    if s.is_empty() || !s.bytes().all(|c| c.is_ascii_digit()) {
        return None;
    }
    s.parse().ok()
}

/// Formats `t` in Go's `"20060102-150405.000000000"` UTC layout.
pub(crate) fn format_recording_timestamp(t: Time) -> String {
    let (secs, nsec) = time_to_unix_parts(t);
    let (y, m, d, h, min, s, ns) = unix_to_utc_parts(secs, nsec);
    format!("{y:04}{m:02}{d:02}-{h:02}{min:02}{s:02}.{ns:09}")
}

/// Formats `t` in Go's RFC3339Nano UTC layout (`encoding/json` for `time.Time`).
pub fn format_rfc3339_nano_utc(t: Time) -> String {
    if t.is_zero() {
        return "0001-01-01T00:00:00Z".to_owned();
    }
    let (secs, nsec) = time_to_unix_parts(t);
    let (y, m, d, h, min, s, ns) = unix_to_utc_parts(secs, nsec);
    if ns == 0 {
        format!("{y:04}-{m:02}-{d:02}T{h:02}:{min:02}:{s:02}Z")
    } else {
        let frac = format!("{ns:09}");
        let trimmed = frac.trim_end_matches('0');
        format!("{y:04}-{m:02}-{d:02}T{h:02}:{min:02}:{s:02}.{trimmed}Z")
    }
}

/// Parses an RFC3339 / RFC3339Nano timestamp into a [`Time`].
pub fn parse_rfc3339(s: &str) -> Option<Time> {
    if s == "0001-01-01T00:00:00Z" {
        return Some(Time::default());
    }
    let b = s.as_bytes();
    if b.len() < 20
        || b[4] != b'-'
        || b[7] != b'-'
        || b[10] != b'T'
        || b[13] != b':'
        || b[16] != b':'
    {
        return None;
    }
    let year: i64 = parse_ascii_digits(&s[0..4])?;
    let month: u32 = parse_ascii_digits(&s[5..7])?;
    let day: u32 = parse_ascii_digits(&s[8..10])?;
    let hour: u32 = parse_ascii_digits(&s[11..13])?;
    let min: u32 = parse_ascii_digits(&s[14..16])?;
    let sec: u32 = parse_ascii_digits(&s[17..19])?;
    let mut rest = &s[19..];
    let mut nsec = 0u32;
    if let Some(after_dot) = rest.strip_prefix('.') {
        let digits_len = after_dot.bytes().take_while(|c| c.is_ascii_digit()).count();
        if digits_len == 0 || digits_len > 9 {
            return None;
        }
        let digits = &after_dot[..digits_len];
        let val: u32 = parse_ascii_digits(digits)?;
        nsec = val * 10u32.pow(9 - digits_len as u32);
        rest = &after_dot[digits_len..];
    }
    let offset_secs: i64 = if rest == "Z" {
        0
    } else if rest.len() == 6
        && (rest.starts_with('+') || rest.starts_with('-'))
        && rest.as_bytes()[3] == b':'
    {
        let sign = if rest.starts_with('+') { 1i64 } else { -1i64 };
        let oh: i64 = parse_ascii_digits(&rest[1..3])?;
        let om: i64 = parse_ascii_digits(&rest[4..6])?;
        if oh > 23 || om > 59 {
            return None;
        }
        sign * (oh * 3600 + om * 60)
    } else {
        return None;
    };
    let unix_secs = utc_parts_to_unix(year, month, day, hour, min, sec)? - offset_secs;
    Some(Time::from_unix(unix_secs, i64::from(nsec)))
}

pub(crate) fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[usize::from(b >> 4)] as char);
        out.push(HEX[usize::from(b & 0x0f)] as char);
    }
    out
}

pub(crate) fn system_time_to_gocompat(st: std::time::SystemTime) -> Time {
    match st.duration_since(std::time::UNIX_EPOCH) {
        Ok(d) => Time::from_unix(d.as_secs() as i64, d.subsec_nanos() as i64),
        Err(e) => {
            let d = e.duration();
            Time::from_unix(-(d.as_secs() as i64), -(d.subsec_nanos() as i64))
        }
    }
}
