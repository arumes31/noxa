//! Bounded, redacting, daily/size-rotating log writer
//! (port of `client/logrotate.go`).

use std::collections::HashMap;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use cap_std::ambient_authority;
use cap_std::fs::{Dir, OpenOptions};
use time::OffsetDateTime;
use time::macros::format_description;

use crate::fs_util::{clean_path, create_dir_all_mode, is_local_file_name};
use crate::security::log_redaction::redact_log_secrets;

/// Maximum total size of owned log files retained in the directory (50 MiB).
pub const MAX_LOG_DIRECTORY_BYTES: i64 = 50 << 20;
/// Maximum active log file size before intra-day rotation (10 MiB).
pub const MAX_ACTIVE_LOG_BYTES: i64 = 10 << 20;
/// Bytes written between periodic directory pruning checks (1 MiB).
pub const PRUNE_CHECK_BYTES: i64 = 1 << 20;

type ClockFn = Arc<dyn Fn() -> OffsetDateTime + Send + Sync>;

const MAX_PENDING_LOG_LINE_BYTES: usize = 64 * 1024;

struct DailyLogInner {
    base_name: String,
    root: Option<Dir>,
    file: Option<cap_std::fs::File>,
    explicitly_closed: bool,
    pending: Vec<u8>,
    day: String,
    max_bytes: i64,
    since_prune: i64,
    size: i64,
    rotate_bytes: i64,
    now: ClockFn,
}

/// Thread-safe rotating log writer that redacts secrets before touching disk,
/// rotates daily and on size cap, and prunes oldest owned rotated files.
pub struct DailyLogWriter {
    inner: Mutex<DailyLogInner>,
}

impl DailyLogWriter {
    /// Opens or creates a rotating log writer for `base_name` inside `dir`.
    pub fn new(dir: &Path, base_name: &str) -> io::Result<Self> {
        Self::with_clock(dir, base_name, Arc::new(OffsetDateTime::now_utc))
    }

    /// Opens a rotating log writer with an injectable clock (useful in tests).
    pub fn with_clock(dir: &Path, base_name: &str, now: ClockFn) -> io::Result<Self> {
        if !is_local_file_name(Path::new(base_name)) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("invalid log file name {base_name:?}"),
            ));
        }
        create_dir_all_mode(dir, 0o750)?;
        let root = Dir::open_ambient_dir(dir, ambient_authority())?;
        let mut inner = DailyLogInner {
            base_name: base_name.to_string(),
            root: Some(root),
            file: None,
            explicitly_closed: false,
            pending: Vec::new(),
            day: String::new(),
            max_bytes: MAX_LOG_DIRECTORY_BYTES,
            since_prune: 0,
            size: 0,
            rotate_bytes: MAX_ACTIVE_LOG_BYTES,
            now,
        };
        inner.open()?;
        Ok(Self {
            inner: Mutex::new(inner),
        })
    }

    /// Overrides the retention/rotation limits and clock (for tests).
    pub fn configure_limits(&self, max_bytes: i64, rotate_bytes: i64) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.max_bytes = max_bytes;
        guard.rotate_bytes = rotate_bytes;
    }

    /// Sets the `since_prune` byte counter (for deterministic pruning tests).
    pub fn set_since_prune(&self, bytes: i64) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.since_prune = bytes;
    }

    /// Closes the active file handle and directory handle after flushing any
    /// buffered line tail through the secret redactor.
    pub fn close(&self) -> io::Result<()> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let flush_res = if !guard.explicitly_closed && !guard.pending.is_empty() {
            guard.flush_pending_all()
        } else {
            Ok(())
        };
        guard.explicitly_closed = true;
        guard.file = None;
        guard.root = None;
        guard.pending.clear();
        flush_res
    }
}

impl DailyLogInner {
    fn open(&mut self) -> io::Result<()> {
        let now = (self.now)();
        self.day = format_day(now);
        let root = self
            .root
            .as_ref()
            .ok_or_else(|| io::Error::other("log writer closed"))?;
        if let Ok(meta) = root.metadata(&self.base_name)
            && let Ok(modified) = meta.modified()
        {
            let mod_dt = system_time_to_utc(modified.into_std());
            if format_day(mod_dt) != self.day {
                let (stem, ext) = split_stem_ext(&self.base_name);
                let rotated = format!("{stem}-{}{ext}", format_day_time(mod_dt));
                if let Err(err) = root.rename(&self.base_name, root, &rotated)
                    && err.kind() != io::ErrorKind::NotFound
                {
                    return Err(err);
                }
            }
        }
        let mut opts = OpenOptions::new();
        opts.append(true).create(true).write(true);
        #[cfg(unix)]
        {
            use cap_std::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let file = root.open_with(&self.base_name, &opts)?;
        self.size = file
            .metadata()
            .ok()
            .and_then(|m| i64::try_from(m.len()).ok())
            .unwrap_or(0);
        self.file = Some(file);
        let _ = self.prune();
        Ok(())
    }

    fn rotate(&mut self) -> io::Result<()> {
        self.file = None;
        let root = self
            .root
            .as_ref()
            .ok_or_else(|| io::Error::other("log writer closed"))?;
        let (stem, ext) = split_stem_ext(&self.base_name);
        let mut rotated = format!("{stem}-{}{ext}", self.day);
        let mut seq = (self.now)().unix_timestamp();
        loop {
            if root.metadata(&rotated).is_err() {
                break;
            }
            rotated = format!("{stem}-{}-{seq}{ext}", self.day);
            seq += 1;
        }
        if let Err(err) = root.rename(&self.base_name, root, &rotated)
            && err.kind() != io::ErrorKind::NotFound
        {
            return Err(err);
        }
        self.open()
    }

    fn write_redacted_record(&mut self, raw: &[u8]) -> io::Result<()> {
        if self.file.is_none() {
            self.open()?;
        }
        let current_day = format_day((self.now)());
        if current_day != self.day || (self.rotate_bytes > 0 && self.size >= self.rotate_bytes) {
            self.rotate()?;
        }
        let redacted = redact_log_secrets(raw);
        let file = self
            .file
            .as_mut()
            .ok_or_else(|| io::Error::other("log writer unavailable"))?;
        file.write_all(&redacted)?;
        let written = i64::try_from(redacted.len()).unwrap_or(i64::MAX);
        self.since_prune = self.since_prune.saturating_add(written);
        self.size = self.size.saturating_add(written);
        if self.since_prune >= PRUNE_CHECK_BYTES {
            self.since_prune = 0;
            let _ = self.prune();
        }
        Ok(())
    }

    fn flush_pending_all(&mut self) -> io::Result<()> {
        if self.pending.is_empty() {
            return Ok(());
        }
        let chunk = std::mem::take(&mut self.pending);
        if let Err(err) = self.write_redacted_record(&chunk) {
            self.pending = chunk;
            return Err(err);
        }
        Ok(())
    }

    fn prune(&mut self) -> io::Result<()> {
        let root = self
            .root
            .as_ref()
            .ok_or_else(|| io::Error::other("log writer closed"))?;
        let (stem, ext) = split_stem_ext(&self.base_name);
        let mut files: Vec<(String, i64, SystemTime)> = Vec::new();
        let mut total: i64 = 0;

        for entry_res in root.entries()? {
            let Ok(entry) = entry_res else {
                continue;
            };
            let name = entry.file_name().to_string_lossy().into_owned();
            let owned = name == self.base_name || is_rotated_log_name(&name, stem, ext);
            if !owned {
                continue;
            }
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if meta.is_dir() {
                continue;
            }
            let size = i64::try_from(meta.len()).unwrap_or(i64::MAX);
            total = total.saturating_add(size);
            if name != self.base_name {
                let mod_time = meta.modified().map(|t| t.into_std()).unwrap_or(UNIX_EPOCH);
                files.push((name, size, mod_time));
            }
        }

        files.sort_by_key(|(_, _, mod_time)| *mod_time);
        for (name, size, _) in files {
            if total <= self.max_bytes {
                break;
            }
            if root.remove_file(&name).is_ok() {
                total -= size;
            }
        }
        Ok(())
    }
}

impl Write for DailyLogWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        <&DailyLogWriter as Write>::write(&mut &*self, buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        <&DailyLogWriter as Write>::flush(&mut &*self)
    }
}

impl Write for &DailyLogWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.explicitly_closed || guard.root.is_none() {
            return Err(io::Error::other("file already closed"));
        }
        // Buffer partial lines across writes so secret parameters split across
        // chunk boundaries (e.g. `?token=` + `value\n`) are still redacted.
        guard.pending.extend_from_slice(buf);
        if let Some(last_nl) = guard.pending.iter().rposition(|&b| b == b'\n') {
            let complete: Vec<u8> = guard.pending.drain(..=last_nl).collect();
            if let Err(err) = guard.write_redacted_record(&complete) {
                let mut restored = complete;
                restored.extend_from_slice(&guard.pending);
                guard.pending = restored;
                return Err(err);
            }
        } else if guard.pending.len() >= MAX_PENDING_LOG_LINE_BYTES {
            guard.flush_pending_all()?;
        }
        // Report caller's byte count per Go's `io.Writer` contract.
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.explicitly_closed || guard.root.is_none() {
            return Err(io::Error::other("file already closed"));
        }
        guard.flush_pending_all()?;
        if let Some(file) = guard.file.as_mut() {
            file.flush()?;
        }
        Ok(())
    }
}

/// Reports whether `name` is a rotated log filename owned by `stem + ext`
/// (e.g. `client-20260801.log` or `client-20260801-120000.log`).
pub fn is_rotated_log_name(name: &str, stem: &str, ext: &str) -> bool {
    let prefix = format!("{stem}-");
    let Some(suffix) = name.strip_prefix(&prefix).and_then(|s| s.strip_suffix(ext)) else {
        return false;
    };
    let parts: Vec<&str> = suffix.split('-').collect();
    if parts.is_empty() || parts.len() > 2 || parts[0].len() != 8 || !all_digits(parts[0]) {
        return false;
    }
    parts.len() == 1 || (!parts[1].is_empty() && all_digits(parts[1]))
}

fn all_digits(s: &str) -> bool {
    s.bytes().all(|b| b.is_ascii_digit())
}

fn split_stem_ext(base_name: &str) -> (&str, &str) {
    match base_name.rfind('.') {
        Some(idx) => (&base_name[..idx], &base_name[idx..]),
        None => (base_name, ""),
    }
}

fn format_day(dt: OffsetDateTime) -> String {
    let fmt = format_description!("[year][month][day]");
    dt.format(&fmt).unwrap_or_else(|_| "19700101".to_string())
}

fn format_day_time(dt: OffsetDateTime) -> String {
    let fmt = format_description!("[year][month][day]-[hour][minute][second]");
    dt.format(&fmt)
        .unwrap_or_else(|_| "19700101-000000".to_string())
}

fn system_time_to_utc(st: SystemTime) -> OffsetDateTime {
    match st.duration_since(UNIX_EPOCH) {
        Ok(d) => OffsetDateTime::from_unix_timestamp_nanos(d.as_nanos() as i128)
            .unwrap_or(OffsetDateTime::UNIX_EPOCH),
        Err(err) => {
            let d = err.duration();
            OffsetDateTime::from_unix_timestamp_nanos(-(d.as_nanos() as i128))
                .unwrap_or(OffsetDateTime::UNIX_EPOCH)
        }
    }
}

/// Cache of open daily log writers keyed by `(clean_dir, name)` matching Go's
/// `appendDailyLog` / `closeDailyLogs`.
#[derive(Default)]
pub struct DailyLogCache {
    writers: Mutex<HashMap<(PathBuf, String), DailyLogWriter>>,
}

impl DailyLogCache {
    /// Creates an empty writer cache.
    pub fn new() -> Self {
        Self::default()
    }

    /// Appends `line` to `(dir, name)`, creating and caching the writer on first use.
    pub fn append(&self, dir: &Path, name: &str, line: &str) {
        let mut guard = self.writers.lock().unwrap_or_else(|e| e.into_inner());
        let key = (clean_path(dir), name.to_string());
        if !guard.contains_key(&key) {
            let Ok(writer) = DailyLogWriter::new(dir, name) else {
                return;
            };
            guard.insert(key.clone(), writer);
        }
        if let Some(writer) = guard.get_mut(&key) {
            let _ = writer.write_all(line.as_bytes());
        }
    }

    /// Closes all cached writers and clears the cache.
    pub fn close_all(&self) {
        let mut guard = self.writers.lock().unwrap_or_else(|e| e.into_inner());
        for (_, writer) in guard.drain() {
            let _ = writer.close();
        }
    }

    /// Returns the number of cached writers.
    pub fn len(&self) -> usize {
        let guard = self.writers.lock().unwrap_or_else(|e| e.into_inner());
        guard.len()
    }

    /// Reports whether the cache is empty.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}
