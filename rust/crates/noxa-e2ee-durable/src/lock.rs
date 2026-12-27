//! Directory and destroy locking (ports `dir_lock_*.go` and `destroy_lock_*.go`)
//! using `std::fs::File::try_lock` / `try_lock_shared` (stabilized in Rust 1.89)
//! with zero `unsafe`.

use std::path::Path;
use std::time::Duration;

use crate::Error;

/// RAII handle for a store-directory flock (Unix) or no-op (Windows).
#[derive(Debug)]
pub(crate) struct DirLock {
    #[cfg(unix)]
    file: Option<std::fs::File>,
}

impl DirLock {
    pub(crate) fn release(&mut self) {
        #[cfg(unix)]
        if let Some(f) = self.file.take() {
            let _ = f.unlock();
        }
    }
}

impl Drop for DirLock {
    fn drop(&mut self) {
        self.release();
    }
}

#[cfg(unix)]
#[derive(Debug)]
enum DestroyFileLock {
    ReadWrite(redb::backends::FileBackend),
    ReadOnly(std::fs::File),
}

/// RAII handle for [`lock_for_destroy`]. Releasing or dropping unlocks every
/// held database file and the exclusive store-directory lock.
#[derive(Debug)]
pub struct DestroyLock {
    #[cfg(unix)]
    files: Vec<DestroyFileLock>,
    #[cfg(unix)]
    dir_lock: Option<DirLock>,
}

impl DestroyLock {
    /// Releases all locks immediately. Idempotent.
    pub fn release(mut self) {
        self.release_inner();
    }

    fn release_inner(&mut self) {
        #[cfg(unix)]
        {
            for held in self.files.drain(..) {
                match held {
                    DestroyFileLock::ReadWrite(backend) => {
                        let _ = redb::StorageBackend::close(&backend);
                    }
                    DestroyFileLock::ReadOnly(file) => {
                        let _ = file.unlock();
                    }
                }
            }
            if let Some(mut dl) = self.dir_lock.take() {
                dl.release();
            }
        }
    }
}

impl Drop for DestroyLock {
    fn drop(&mut self) {
        self.release_inner();
    }
}

#[cfg(unix)]
pub(crate) fn same_file(a: &std::fs::Metadata, b: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    a.dev() == b.dev() && a.ino() == b.ino()
}

/// Takes a flock on `dir` (shared for store openers, exclusive for destroy)
/// with bounded retry and a post-lock path identity check so an opener blocked
/// behind destruction never opens a renamed deletion tombstone.
#[cfg(unix)]
pub(crate) fn lock_store_dir(
    dir: &Path,
    exclusive: bool,
    timeout: Duration,
) -> Result<DirLock, Error> {
    use std::fs::{self, File, TryLockError};
    use std::thread;
    use std::time::Instant;

    let file = File::open(dir)?;
    let deadline = Instant::now() + timeout;
    loop {
        let res = if exclusive {
            file.try_lock()
        } else {
            file.try_lock_shared()
        };
        match res {
            Ok(()) => break,
            Err(TryLockError::WouldBlock) => {
                if Instant::now() > deadline {
                    return Err(Error::InUse);
                }
                thread::sleep(Duration::from_millis(10));
            }
            Err(TryLockError::Error(err)) if err.kind() == std::io::ErrorKind::Interrupted => {
                if Instant::now() > deadline {
                    return Err(Error::InUse);
                }
                thread::sleep(Duration::from_millis(10));
            }
            Err(TryLockError::Error(err)) => return Err(err.into()),
        }
    }
    let mut lock = DirLock { file: Some(file) };
    let held = lock
        .file
        .as_ref()
        .expect("file present")
        .metadata()
        .map_err(|_| Error::InUse);
    let now = fs::metadata(dir).map_err(|_| Error::InUse);
    match (held, now) {
        (Ok(h), Ok(n)) if same_file(&h, &n) => Ok(lock),
        _ => {
            lock.release();
            Err(Error::InUse)
        }
    }
}

#[cfg(not(unix))]
pub(crate) fn lock_store_dir(
    _dir: &Path,
    _exclusive: bool,
    _timeout: Duration,
) -> Result<DirLock, Error> {
    Ok(DirLock {})
}

/// Takes an exclusive lock on the store directory and every `.db` file inside
/// it (Unix), or probes that no store file is held (Windows), returning
/// [`Error::InUse`] if any opener currently holds a store. Held across
/// renaming the directory, this closes the check-then-act gap of
/// [`crate::probe_unlocked`].
#[cfg(unix)]
pub fn lock_for_destroy(dir: impl AsRef<Path>) -> Result<DestroyLock, Error> {
    use std::fs::{self, File, OpenOptions, TryLockError};
    use std::io::ErrorKind;
    use std::ops::Bound;
    use std::thread;
    use std::time::Instant;

    use redb::{BackendError, StorageBackend, backends::FileBackend};

    let dir = dir.as_ref();
    match fs::metadata(dir) {
        Ok(_) => {}
        Err(err) if err.kind() == ErrorKind::NotFound => {
            return Ok(DestroyLock {
                files: Vec::new(),
                dir_lock: None,
            });
        }
        Err(err) => return Err(err.into()),
    }

    let dir_lock = lock_store_dir(dir, true, Duration::from_millis(150))?;
    let mut guard = DestroyLock {
        files: Vec::new(),
        dir_lock: Some(dir_lock),
    };
    let entries = fs::read_dir(dir)?;
    for entry in entries {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            continue;
        }
        let name = entry.file_name();
        if !name.to_string_lossy().ends_with(".db") {
            continue;
        }
        let path = entry.path();
        let (file, read_write) = match OpenOptions::new().read(true).write(true).open(&path) {
            Ok(f) => (f, true),
            Err(err) if err.kind() == ErrorKind::NotFound => continue,
            Err(err)
                if matches!(
                    err.kind(),
                    ErrorKind::PermissionDenied | ErrorKind::ReadOnlyFilesystem
                ) =>
            {
                match File::open(&path) {
                    Ok(f) => (f, false),
                    Err(e) if e.kind() == ErrorKind::NotFound => continue,
                    Err(e) => return Err(e.into()),
                }
            }
            Err(err) => return Err(err.into()),
        };
        let deadline = Instant::now() + Duration::from_millis(150);
        loop {
            match file.try_lock() {
                Ok(()) => break,
                Err(TryLockError::WouldBlock) => {
                    if Instant::now() > deadline {
                        return Err(Error::InUse);
                    }
                    thread::sleep(Duration::from_millis(10));
                }
                Err(TryLockError::Error(err)) if err.kind() == ErrorKind::Interrupted => {
                    if Instant::now() > deadline {
                        return Err(Error::InUse);
                    }
                    thread::sleep(Duration::from_millis(10));
                }
                Err(TryLockError::Error(err)) => return Err(err.into()),
            }
        }
        if !read_write {
            guard.files.push(DestroyFileLock::ReadOnly(file));
            continue;
        }
        // Acquire redb's byte-range OFD lock on the whole file so destruction
        // conflicts symmetrically with both Database and ReadOnlyDatabase.
        let backend = FileBackend::new(file);
        loop {
            match backend.try_lock_range(Bound::Unbounded, Bound::Unbounded) {
                Ok(true) | Err(BackendError::Unsupported) => {
                    guard.files.push(DestroyFileLock::ReadWrite(backend));
                    break;
                }
                Ok(false) => {
                    if Instant::now() > deadline {
                        return Err(Error::InUse);
                    }
                    thread::sleep(Duration::from_millis(10));
                }
                Err(BackendError::Io(err)) if err.kind() == ErrorKind::Interrupted => {
                    if Instant::now() > deadline {
                        return Err(Error::InUse);
                    }
                    thread::sleep(Duration::from_millis(10));
                }
                Err(BackendError::Io(err)) => return Err(err.into()),
                Err(err) => return Err(Error::Backend(err.to_string())),
            }
        }
    }
    Ok(guard)
}

#[cfg(not(unix))]
pub fn lock_for_destroy(dir: impl AsRef<Path>) -> Result<DestroyLock, Error> {
    crate::probe_unlocked(dir)?;
    Ok(DestroyLock {})
}
