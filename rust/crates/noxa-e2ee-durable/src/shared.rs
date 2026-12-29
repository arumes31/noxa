//! Process-local shared store handles and unlocked-store probing (port of
//! `internal/e2ee/durable/shared.go`).

use std::collections::HashMap;
use std::ffi::OsString;
use std::fs::{self, Metadata};
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Once, OnceLock, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use redb::{DatabaseError, StorageError};

use crate::json_wire::encode_namespace;
use crate::{Error, Namespace, Protection, Store};

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct RegistryKey {
    dir: OsString,
    ns: String,
}

struct SharedEntry {
    store: Arc<Store>,
    refs: usize,
    #[cfg(unix)]
    dir_meta: Metadata,
}

fn shared_stores() -> &'static Mutex<HashMap<RegistryKey, SharedEntry>> {
    static MAP: OnceLock<Mutex<HashMap<RegistryKey, SharedEntry>>> = OnceLock::new();
    MAP.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Process-local reference-counted handle to a shared [`Store`].
#[derive(Debug)]
pub struct Handle {
    store: Arc<Store>,
    key: RegistryKey,
    once: Once,
    close_err: Mutex<Option<Error>>,
}

impl Deref for Handle {
    type Target = Store;

    fn deref(&self) -> &Self::Target {
        &self.store
    }
}

impl Handle {
    /// Returns the underlying `Arc<Store>` pointer address identity for
    /// equality checks.
    #[must_use]
    pub fn store_ptr(&self) -> *const Store {
        Arc::as_ptr(&self.store)
    }

    /// Releases this handle reference; closes the underlying [`Store`] when
    /// the last reference is released. Idempotent.
    pub fn close(&self) -> Result<(), Error> {
        self.once.call_once(|| {
            let mut map = shared_stores()
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let should_close = if let Some(entry) = map.get_mut(&self.key) {
                entry.refs = entry.refs.saturating_sub(1);
                if entry.refs == 0 {
                    map.remove(&self.key).map(|e| e.store)
                } else {
                    None
                }
            } else {
                None
            };
            // Hold the registry lock across store.close() so a concurrent
            // open_shared() cannot race the underlying file lock release.
            if let Some(store) = should_close
                && let Err(err) = store.close()
            {
                let mut slot = self
                    .close_err
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                *slot = Some(err);
            }
            drop(map);
        });
        let slot = self
            .close_err
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        match slot.as_ref() {
            Some(err) => Err(err.clone()),
            None => Ok(()),
        }
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        let _ = self.close();
    }
}

fn canonical_dir(dir: &Path) -> Result<(PathBuf, Metadata), Error> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)?;
    }
    #[cfg(not(unix))]
    {
        fs::create_dir_all(dir)?;
    }
    let resolved = fs::canonicalize(dir)?;
    let meta = fs::metadata(&resolved)?;
    Ok((resolved, meta))
}

fn registry_key(dir: &Path, ns_json: &str) -> RegistryKey {
    #[cfg(windows)]
    let dir_key = {
        use std::os::windows::ffi::{OsStrExt, OsStringExt};
        let wide: Vec<u16> = dir
            .as_os_str()
            .encode_wide()
            .map(|u| {
                if u < 128 {
                    u16::from((u as u8).to_ascii_lowercase())
                } else {
                    u
                }
            })
            .collect();
        OsString::from_wide(&wide)
    };
    #[cfg(not(windows))]
    let dir_key = dir.as_os_str().to_os_string();
    RegistryKey {
        dir: dir_key,
        ns: ns_json.to_owned(),
    }
}

/// Opens or reuses a process-local [`Store`] for `(dir, ns)`. Independent
/// processes are still excluded by the OS file lock. Every caller must prove
/// key-protection access to the store's master key.
pub fn open_shared(
    dir: impl AsRef<Path>,
    ns: Namespace,
    protection: Protection,
) -> Result<Handle, Error> {
    let (resolved, dir_meta) = canonical_dir(dir.as_ref())?;
    let ns_json = encode_namespace(&ns);
    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut key = registry_key(&resolved, &ns_json);

    let mut map = shared_stores()
        .lock()
        .map_err(|_| Error::Backend("shared store registry poisoned".to_owned()))?;

    #[cfg(unix)]
    if !map.contains_key(&key)
        && let Some((existing_key, _)) = map.iter().find(|(_, candidate)| {
            candidate.store.ns == ns_json && crate::lock::same_file(&dir_meta, &candidate.dir_meta)
        })
    {
        key = existing_key.clone();
    }
    #[cfg(not(unix))]
    let _ = dir_meta;

    let created = !map.contains_key(&key);
    if created {
        let store = Arc::new(Store::open(
            &resolved,
            ns,
            protection.clone(),
            Duration::ZERO,
        )?);
        map.insert(
            key.clone(),
            SharedEntry {
                store,
                refs: 0,
                #[cfg(unix)]
                dir_meta,
            },
        );
    }

    let store = Arc::clone(&map.get(&key).expect("entry present").store);
    if let Err(err) = store.verify_protection(&protection) {
        if let Some(entry) = map.get(&key)
            && entry.refs == 0
            && let Some(e) = map.remove(&key)
        {
            let _ = e.store.close();
        }
        return Err(err);
    }
    map.get_mut(&key).expect("entry present").refs += 1;
    Ok(Handle {
        store,
        key,
        once: Once::new(),
        close_err: Mutex::new(None),
    })
}

fn unusable_store(err: &DatabaseError) -> bool {
    match err {
        DatabaseError::Storage(StorageError::Corrupted(_))
        | DatabaseError::UpgradeRequired(_)
        | DatabaseError::RepairAborted => true,
        DatabaseError::Storage(StorageError::Io(io_err)) => matches!(
            io_err.kind(),
            std::io::ErrorKind::InvalidData | std::io::ErrorKind::UnexpectedEof
        ),
        _ => false,
    }
}

/// Reports [`Error::InUse`] when any store file in `dir` is currently held by
/// an opener (any process, including this one). Never opens a file for
/// writing, and skips files that positively are not valid stores (0-byte,
/// truncated, or garbage) so deleting a broken identity store still succeeds.
pub fn probe_unlocked(dir: impl AsRef<Path>) -> Result<(), Error> {
    let dir = dir.as_ref();
    let entries = match fs::read_dir(dir) {
        Ok(e) => e,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err.into()),
    };
    for entry in entries {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            continue;
        }
        if !entry.file_name().to_string_lossy().ends_with(".db") {
            continue;
        }
        let path = entry.path();
        // A crash during creation can leave a 0-byte or truncated single-page
        // file that is never a usable store (redb requires at least 2 pages:
        // header + region/allocator metadata).
        if let Ok(meta) = fs::metadata(&path)
            && meta.len() < 4096 * 2
        {
            continue;
        }
        let deadline = Instant::now() + Duration::from_millis(150);
        loop {
            match redb::Builder::new()
                .set_check_integrity_on_open(true)
                .open_read_only(&path)
            {
                Ok(db) => {
                    db.close().map_err(|e| Error::Backend(e.to_string()))?;
                    break;
                }
                Err(DatabaseError::DatabaseAlreadyOpen) => {
                    if Instant::now() > deadline {
                        return Err(Error::InUse);
                    }
                    thread::sleep(Duration::from_millis(10));
                }
                Err(err) if unusable_store(&err) => break,
                Err(err) => return Err(Error::Backend(err.to_string())),
            }
        }
    }
    Ok(())
}
