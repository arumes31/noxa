//! The service that makes, keeps and prunes name clips.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::fs;
use std::future::Future;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, SystemTime};

use tokio::sync::Semaphore;
use tokio::time::{Instant, timeout, timeout_at};

use crate::engine::{DEFAULT_MODEL_DIR, DEFAULT_TTS, Engine, create_private, create_private_dir};
use crate::master::master;
use crate::{Error, LANGUAGES, RETENTION, equal_fold, key, normalize};

const SYNTHESIS_TIMEOUT: Duration = Duration::from_secs(15);
/// A name that failed to synthesize is not tried again for this long.
const FAILURE_RETRY: Duration = Duration::from_secs(3600);
const MAX_FAILURES: usize = 1024;
const MAX_INFLIGHT: usize = 16;

/// In the clip directory, lists names the voice reads wrongly with the
/// spelling it should read instead, per language:
/// `{"de": {"Dave": "Däiv"}, "en": {"Joshibär": "Yoshi bear"}}`.
pub const PRONUNCIATIONS_FILE: &str = "pronunciations.json";

/// Why a text was not rendered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SynthesisError {
    /// The engine itself failed (missing, crashing), as opposed to one
    /// name that gave unusable audio. The service then asks it for a known
    /// word, and switches the feature off if that fails too.
    Engine(String),
    /// Anything else.
    Other(String),
}

impl fmt::Display for SynthesisError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Engine(error) => write!(f, "speechnames: speech engine failed: {error}"),
            Self::Other(error) => f.write_str(error),
        }
    }
}

impl std::error::Error for SynthesisError {}

/// Renders text as 24 kHz mono samples. The service drops the future
/// after 15 seconds; what it started must stop then.
pub trait Synthesizer: Send + Sync + 'static {
    fn synthesize(
        &self,
        language: &str,
        text: &str,
    ) -> impl Future<Output = Result<Vec<f64>, SynthesisError>> + Send;
}

/// Why a clip was not made.
#[derive(Debug)]
enum Failure {
    /// The engine failed; [`Error::Unavailable`] in Go.
    Engine,
    /// The 15 seconds are over. This may only mean load, so the name is
    /// tried again.
    Timeout,
    /// The name or the files: the text of the error.
    Other(String),
}

#[derive(Default)]
struct State {
    inflight: HashSet<String>,
    /// Key and time of a failure, at most [`MAX_FAILURES`].
    failed: HashMap<String, Instant>,
}

struct Inner<S> {
    dir: PathBuf,
    synth: S,
    /// One synthesis at a time.
    slots: Semaphore,
    state: RwLock<State>,
    disabled: AtomicBool,
}

/// Makes, keeps and prunes name clips. Where Go has a nil `*Service` for
/// "switched off", this is an `Option<Service>` that is `None`.
pub struct Service<S> {
    inner: Arc<Inner<S>>,
    runtime: tokio::runtime::Handle,
}

impl<S> Clone for Service<S> {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
            runtime: self.runtime.clone(),
        }
    }
}

/// The service with the engine of the image, or `None` (switched off,
/// logged once) when the engine or its model is missing. Must be called
/// inside a tokio runtime.
#[must_use]
pub fn open(dir: &Path) -> Option<Service<Engine>> {
    match Engine::new(Path::new(DEFAULT_TTS), Path::new(DEFAULT_MODEL_DIR), dir) {
        Ok(engine) => Some(Service::new(dir, engine)),
        Err(error) => {
            tracing::info!(%error, "spoken names disabled: speech engine unavailable");
            None
        }
    }
}

/// Go's `os.Chtimes(path, now, now)`, errors ignored: `utimensat` on the
/// path, so a clip that may not be written to is touched too.
#[cfg(unix)]
fn touch(path: &Path) {
    use rustix::fs::{AtFlags, CWD, Timespec, Timestamps, utimensat};
    let now = SystemTime::now();
    let (tv_sec, tv_nsec) = match now.duration_since(SystemTime::UNIX_EPOCH) {
        Ok(d) => (
            i64::try_from(d.as_secs()).unwrap_or(i64::MAX),
            d.subsec_nanos(),
        ),
        Err(err) => {
            let d = err.duration();
            let secs = i64::try_from(d.as_secs()).unwrap_or(i64::MAX);
            if d.subsec_nanos() == 0 {
                (secs.saturating_neg(), 0)
            } else {
                (
                    secs.saturating_neg().saturating_sub(1),
                    1_000_000_000 - d.subsec_nanos(),
                )
            }
        }
    };
    let ts = Timespec {
        tv_sec,
        tv_nsec: tv_nsec as _,
    };
    let times = Timestamps {
        last_access: ts,
        last_modification: ts,
    };
    let _ = utimensat(CWD, path, &times, AtFlags::empty());
}

/// Go's `os.Chtimes(path, now, now)`, errors ignored: Go opens the file
/// for its attributes only.
#[cfg(windows)]
fn touch(path: &Path) {
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_WRITE_ATTRIBUTES: u32 = 0x100;
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    let now = SystemTime::now();
    let times = fs::FileTimes::new().set_accessed(now).set_modified(now);
    if let Ok(file) = fs::OpenOptions::new()
        .access_mode(FILE_WRITE_ATTRIBUTES)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)
    {
        let _ = file.set_times(times);
    }
}

/// Bytes as Go's JSON decoder reads them inside a string: each byte that
/// is not part of a UTF-8 character is one U+FFFD, also in a cut sequence.
fn go_lossy(mut data: &[u8]) -> String {
    let mut out = String::with_capacity(data.len());
    loop {
        match std::str::from_utf8(data) {
            Ok(rest) => {
                out.push_str(rest);
                return out;
            }
            Err(error) => {
                let (valid, rest) = data.split_at(error.valid_up_to());
                out.push_str(std::str::from_utf8(valid).expect("valid"));
                out.push(char::REPLACEMENT_CHARACTER);
                data = &rest[1..];
            }
        }
    }
}

impl<S: Synthesizer> Service<S> {
    /// Keeps clips under `dir`. It never fails: a broken engine switches
    /// the feature off later. Must be called inside a tokio runtime, which
    /// then runs the syntheses.
    pub fn new(dir: &Path, synth: S) -> Self {
        Self {
            inner: Arc::new(Inner {
                dir: dir.to_path_buf(),
                synth,
                slots: Semaphore::new(1),
                state: RwLock::default(),
                disabled: AtomicBool::new(false),
            }),
            runtime: tokio::runtime::Handle::current(),
        }
    }

    /// Whether clips can still be made.
    #[must_use]
    pub fn enabled(&self) -> bool {
        !self.inner.disabled.load(Ordering::SeqCst)
    }

    /// How many names are remembered as failed.
    #[must_use]
    pub fn remembered_failures(&self) -> usize {
        self.inner.state.read().expect("lock").failed.len()
    }

    /// The text the engine reads for a normalized name, and the key of
    /// the clip. A listed spelling is part of the key, so a change of the
    /// list makes a new clip; a name that is not listed keeps the key it
    /// always had.
    fn spoken(&self, language: &str, name: &str) -> (String, String) {
        let plain = || (name.to_owned(), key(language.as_bytes(), name.as_bytes()));
        // shortcut: the list is read on every request, like the clip itself; cache it if it grows past a few hundred names.
        let Ok(data) = fs::read(self.inner.dir.join(PRONUNCIATIONS_FILE)) else {
            return plain();
        };
        // Go's decoder reads each byte that is not UTF-8 inside a string
        // as U+FFFD; `normalize` takes that out again. A language written
        // twice is replaced, in Go as in serde_json.
        type List = HashMap<String, Option<HashMap<String, Option<String>>>>;
        let list: Option<List> = match serde_json::from_str(&go_lossy(&data)) {
            Ok(list) => list,
            Err(error) => {
                tracing::debug!(%error, "spoken names: pronunciation list ignored");
                return plain();
            }
        };
        // Entries that differ only in case all match: the first in sorted
        // order wins, so every request picks the same one.
        let mut best: Option<(&str, String)> = None;
        let entries = list.as_ref().and_then(|list| list.get(language)?.as_ref());
        for (written, text) in entries.into_iter().flatten() {
            let text = normalize(text.as_deref().unwrap_or_default().as_bytes());
            if !text.is_empty()
                && equal_fold(&normalize(written.as_bytes()), name)
                && best
                    .as_ref()
                    .is_none_or(|(first, _)| written.as_str() < *first)
            {
                best = Some((written, text));
            }
        }
        match best {
            Some((_, text)) if text != name => {
                let listed = format!("{name}\n{text}");
                let key = key(language.as_bytes(), listed.as_bytes());
                (text, key)
            }
            _ => plain(),
        }
    }

    fn path(&self, language: &str, key: &str) -> PathBuf {
        self.inner.dir.join(language).join(format!("{key}.wav"))
    }

    /// The stored WAV for a nickname, with the key of the clip. A clip
    /// that is not stored yet is made in the background and the answer is
    /// [`Error::Pending`] at once: a request never waits for a synthesis.
    /// `allow_synthesis` (`None`: always) is asked only when a new
    /// synthesis would start. The key is empty where Go's is.
    pub fn clip(
        &self,
        language: &str,
        nickname: &[u8],
        allow_synthesis: Option<&dyn Fn() -> bool>,
    ) -> (String, Result<Vec<u8>, Error>) {
        if !self.enabled() || !LANGUAGES.contains(&language) {
            return (String::new(), Err(Error::Unavailable));
        }
        let name = normalize(nickname);
        if name.is_empty() {
            return (String::new(), Err(Error::Unspeakable));
        }
        let (text, key) = self.spoken(language, &name);
        let path = self.path(language, &key);
        let stored = || {
            let data = fs::read(&path).ok()?;
            touch(&path);
            Some(data)
        };
        // Under the read lock: readers go on side by side, and prune (the
        // write lock) cannot delete the clip between reading and touching.
        {
            let _reading = self.inner.state.read().expect("lock");
            if let Some(data) = stored() {
                return (key, Ok(data));
            }
        }
        let mut state = self.inner.state.write().expect("lock");
        if let Some(data) = stored() {
            return (key, Ok(data));
        }
        if state.inflight.contains(&key) {
            return (key, Err(Error::Pending));
        }
        if state
            .failed
            .get(&key)
            .is_some_and(|at| at.elapsed() < FAILURE_RETRY)
        {
            return (key, Err(Error::Unavailable));
        }
        if state.inflight.len() >= MAX_INFLIGHT || allow_synthesis.is_some_and(|allow| !allow()) {
            return (String::new(), Err(Error::RateLimited));
        }
        state.inflight.insert(key.clone());
        let (inner, language, task_key) = (self.inner.clone(), language.to_owned(), key.clone());
        self.runtime.spawn(async move {
            let result = inner.generate(&language, &text, &path).await;
            match &result {
                Ok(()) | Err(Failure::Engine) => {}
                Err(Failure::Timeout) => {
                    tracing::debug!(error = "deadline exceeded", "spoken name not synthesized");
                }
                Err(Failure::Other(error)) => {
                    tracing::debug!(%error, "spoken name not synthesized");
                }
            }
            let mut state = inner.state.write().expect("lock");
            state.inflight.remove(&task_key);
            // A name the engine or the mastering rejects would fail the
            // same way on every request; a timeout may only mean load, so
            // it is tried again.
            if matches!(&result, Err(failure) if !matches!(failure, Failure::Timeout)) {
                state.remember_failure(task_key, Instant::now());
            }
        });
        (key, Err(Error::Pending))
    }

    /// Marks the clips of a nickname as used (a session with that name
    /// connected or took it), so that they are kept.
    pub fn touch(&self, nickname: &[u8]) {
        let name = normalize(nickname);
        if name.is_empty() {
            return;
        }
        for language in LANGUAGES {
            let (_, key) = self.spoken(language, &name);
            let _reading = self.inner.state.read().expect("lock");
            touch(&self.path(language, &key));
        }
    }

    /// Deletes clips, and what interrupted writes left, that were not used
    /// for [`RETENTION`]. It works on the open folder and never follows a
    /// link out of it, so a link that is swapped in cannot lead it
    /// elsewhere. Dropping the future stops it between two files.
    pub async fn prune(&self, now: SystemTime) -> io::Result<()> {
        let root =
            match cap_std::fs::Dir::open_ambient_dir(&self.inner.dir, cap_std::ambient_authority())
            {
                Ok(root) => root,
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
                Err(error) => return Err(error),
            };
        // In the order of Go's fs.WalkDir: by name, a folder's contents
        // at the place of the folder.
        let sorted = |folder: &cap_std::fs::Dir| -> io::Result<Vec<cap_std::fs::DirEntry>> {
            let mut entries = folder.entries()?.collect::<io::Result<Vec<_>>>()?;
            entries.sort_by_key(|entry| std::cmp::Reverse(entry.file_name()));
            Ok(entries)
        };
        // Each folder with its path in the clip folder: a file is looked at
        // and removed by that path from the clip folder, as Go's os.Root
        // does, so a link in a folder may lead to another one.
        let mut folders = vec![(sorted(&root)?, PathBuf::new())];
        while let Some((entries, at)) = folders.last_mut() {
            let Some(entry) = entries.pop() else {
                folders.pop();
                continue;
            };
            let path = at.join(entry.file_name());
            if entry.file_type()?.is_dir() {
                let inner = entry.open_dir()?;
                folders.push((sorted(&inner)?, path));
                continue;
            }
            tokio::task::yield_now().await;
            let name = entry.file_name();
            let bytes = name.as_encoded_bytes();
            if !bytes.ends_with(b".wav") && !bytes.ends_with(b".tmp") {
                continue;
            }
            let _writing = self.inner.state.write().expect("lock");
            // A fresh look under the lock: a clip used since the folder
            // was listed stays.
            let used = root.metadata(&path).and_then(|found| found.modified());
            if let Ok(used) = used
                && now
                    .duration_since(used.into_std())
                    .is_ok_and(|unused| unused > RETENTION)
            {
                root.remove_file(&path)?;
            }
        }
        Ok(())
    }
}

fn other(error: impl fmt::Display) -> Failure {
    Failure::Other(error.to_string())
}

impl State {
    /// Records a failed clip.
    fn remember_failure(&mut self, key: String, now: Instant) {
        if self.failed.len() >= MAX_FAILURES {
            self.failed
                .retain(|_, at| now.duration_since(*at) < FAILURE_RETRY);
        }
        // Still full: drop any entry.
        while self.failed.len() >= MAX_FAILURES {
            let Some(any) = self.failed.keys().next().cloned() else {
                break;
            };
            self.failed.remove(&any);
        }
        self.failed.insert(key, now);
    }
}

impl<S: Synthesizer> Inner<S> {
    async fn generate(&self, language: &str, name: &str, path: &Path) -> Result<(), Failure> {
        let deadline = Instant::now() + SYNTHESIS_TIMEOUT;
        let _slot = timeout_at(deadline, self.slots.acquire())
            .await
            .map_err(|_| Failure::Timeout)?
            .expect("the semaphore is never closed");
        let samples = match timeout_at(deadline, self.synth.synthesize(language, name)).await {
            Err(_) => return Err(Failure::Timeout),
            Ok(Err(SynthesisError::Engine(_))) => {
                // One odd name must not switch the feature off for
                // everyone: only an engine that also fails a known word is
                // broken.
                let probe = timeout(SYNTHESIS_TIMEOUT, self.synth.synthesize("en", "Test")).await;
                if let Ok(Err(error @ SynthesisError::Engine(_))) = probe
                    && !self.disabled.swap(true, Ordering::SeqCst)
                {
                    tracing::warn!(%error, "spoken names disabled: speech engine failed");
                }
                return Err(Failure::Engine);
            }
            Ok(Err(error)) => return Err(other(error)),
            Ok(Ok(samples)) => samples,
        };
        let data = master(&samples).map_err(other)?;
        let dir = path.parent().unwrap_or(Path::new("."));
        create_private_dir(dir).map_err(other)?;
        let (mut file, temp) = create_private(dir, "clip-", ".tmp").map_err(other)?;
        let written = file.write_all(&data).and_then(|()| {
            drop(file);
            fs::rename(&temp, path)
        });
        written.map_err(|error| {
            let _ = fs::remove_file(&temp);
            other(error)
        })
    }
}
