//! Resumable destruction, rollback, sweeping, and re-import gating for
//! identity `noxa-olm-v1` ratchet stores (port of
//! `client/ratchet_tombstone.go`).

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use noxa_e2ee_durable::{self as durable, Error as DurableError};
use tracing::warn;

use crate::fs_util::create_dir_all_mode;
use crate::identity_local_data::{
    DeletionFence, RATCHET_CONFLICT, RATCHET_ERASING, RATCHET_TOMBSTONE, erase_committed_tombstone,
    erasing_name, finish_identity_local_deletion, live_ratchet_keys, ratchet_store_key,
    restore_local_tomb, split_ratchet_tombstone, sweep_identity_local_tombs,
};

use super::wire::new_client_msg_id;

/// Committed-deletion notice matching the frontend's `isDeletionNotice`
/// prefix (`"the identity was deleted, but "`).
pub const ERR_RATCHET_ERASED_LATER: &str = "the identity was deleted, but another noxa window or process still has its secure message store open; it is erased once that window closes";

/// Default retry delay for background wipe retries.
pub const DEFAULT_RATCHET_WIPE_RETRY_DELAY: Duration = Duration::from_secs(30);

/// What is known about whether a store key's identity exists on disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RatchetLiveness {
    Unknown,
    No,
    Yes,
}

/// Owned per-key lock guard backed by a `Mutex` + `Condvar` (zero `unsafe`).
pub struct StoreKeyGuard {
    state: Arc<KeyLockState>,
}

struct KeyLockState {
    mu: Mutex<bool>,
    cv: std::sync::Condvar,
}

/// Process-local per-store-key lock registry returning owned [`StoreKeyGuard`]s
/// (`ratchetIdentityLocks`).
#[derive(Default)]
pub struct OwnedStoreLocks {
    locks: Mutex<HashMap<String, Arc<KeyLockState>>>,
}

impl OwnedStoreLocks {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Locks the store directory key (`lockRatchetStore`).
    pub fn lock_store(&self, key: &str) -> StoreKeyGuard {
        let state = {
            let mut map = self.locks.lock().unwrap_or_else(PoisonError::into_inner);
            Arc::clone(map.entry(key.to_owned()).or_insert_with(|| {
                Arc::new(KeyLockState {
                    mu: Mutex::new(false),
                    cv: std::sync::Condvar::new(),
                })
            }))
        };
        let mut locked = state.mu.lock().unwrap_or_else(PoisonError::into_inner);
        while *locked {
            locked = state
                .cv
                .wait(locked)
                .unwrap_or_else(PoisonError::into_inner);
        }
        *locked = true;
        drop(locked);
        StoreKeyGuard { state }
    }

    /// Locks the store directory key derived from `public_key`
    /// (`lockRatchetIdentity`).
    pub fn lock_identity(&self, public_key: &str) -> StoreKeyGuard {
        self.lock_store(&ratchet_store_key(public_key))
    }

    /// Runs `f` while holding the lock for `key`.
    pub fn with_store_lock<R>(&self, key: &str, f: impl FnOnce() -> R) -> R {
        let _guard = self.lock_store(key);
        f()
    }

    /// Runs `f` while holding the lock for `public_key`.
    pub fn with_identity_lock<R>(&self, public_key: &str, f: impl FnOnce() -> R) -> R {
        let _guard = self.lock_identity(public_key);
        f()
    }
}

impl Drop for StoreKeyGuard {
    fn drop(&mut self) {
        let mut locked = self.state.mu.lock().unwrap_or_else(PoisonError::into_inner);
        *locked = false;
        self.state.cv.notify_one();
    }
}

/// Returns the protected store directory of one identity under `base`.
#[must_use]
pub fn ratchet_store_dir(base: &Path, public_key: &str) -> PathBuf {
    base.join(ratchet_store_key(public_key))
}

fn clean_path(path: &Path) -> PathBuf {
    let mut comps: Vec<Component<'_>> = Vec::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => match comps.last() {
                Some(Component::Normal(_)) => {
                    comps.pop();
                }
                Some(Component::RootDir | Component::Prefix(_)) => {}
                _ => comps.push(comp),
            },
            other => comps.push(other),
        }
    }
    if comps.is_empty() {
        PathBuf::from(".")
    } else {
        comps.iter().collect()
    }
}

fn dedup_bases(bases: &[PathBuf]) -> Vec<PathBuf> {
    let mut seen: HashSet<PathBuf> = HashSet::with_capacity(bases.len());
    let mut out: Vec<PathBuf> = Vec::with_capacity(bases.len());
    for base in bases {
        let key = fs::canonicalize(base).unwrap_or_else(|_| clean_path(base));
        if seen.insert(key) {
            out.push(base.clone());
        }
    }
    out
}

/// Erases the `.conflict-` stores of a deleted key under `base`; returns
/// `true` when none is left (`eraseRatchetConflicts`).
pub fn erase_ratchet_conflicts(base: &Path, key: &str) -> bool {
    let entries = match fs::read_dir(base) {
        Ok(e) => e,
        Err(err) => return err.kind() == io::ErrorKind::NotFound,
    };
    let mut ok = true;
    for entry in entries.flatten() {
        if let Some((k, marker)) = split_ratchet_tombstone(&entry)
            && k == key
            && marker == RATCHET_CONFLICT
            && let Err(err) = fs::remove_dir_all(entry.path())
        {
            warn!(error = %err, "ratchet: erasing a deleted identity's kept-aside store failed");
            ok = false;
        }
    }
    ok
}

/// Same as [`erase_committed_tombstone`] with an injectable directory remover
/// (for failure-mode tests).
pub fn erase_committed_tombstone_with<F>(tomb: &Path, remove_dir_all: &mut F) -> bool
where
    F: FnMut(&Path) -> io::Result<()>,
{
    let mut path = tomb.to_path_buf();
    if let Some(base) = tomb.file_name().and_then(|n| n.to_str())
        && base.contains(RATCHET_TOMBSTONE)
    {
        let erasing = erasing_name(tomb);
        if fs::rename(tomb, &erasing).is_ok() {
            path = erasing;
        } else {
            warn!("ratchet: marking a deleted store committed failed");
        }
    }
    if let Err(err) = remove_dir_all(&path) {
        warn!(error = %err, "ratchet: erasing a deleted store failed, retried later");
        return false;
    }
    true
}

/// Resolves one key's tombstones in `base`. The caller MUST hold the store
/// lock for `key`. An error means an authoritative tombstone of a live
/// identity is still unresolved: the store must not be opened.
pub fn resolve_ratchet_tombstones(
    base: &Path,
    key: &str,
    state: RatchetLiveness,
) -> io::Result<()> {
    let entries = match fs::read_dir(base) {
        Ok(e) => e,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => {
            if state == RatchetLiveness::Yes {
                return Err(err);
            }
            return Ok(());
        }
    };
    let dir = base.join(key);
    let mut restored = false;
    let mut unresolved: Option<io::Error> = None;

    for entry in entries.flatten() {
        let Some((k, marker)) = split_ratchet_tombstone(&entry) else {
            continue;
        };
        if k != key {
            continue;
        }
        let tomb = entry.path();
        if marker == RATCHET_CONFLICT {
            if state == RatchetLiveness::No
                && let Err(err) = fs::remove_dir_all(&tomb)
            {
                warn!(error = %err, "ratchet: erasing a deleted identity's kept-aside store failed");
            }
        } else if marker == RATCHET_ERASING {
            if state == RatchetLiveness::Unknown && fs::symlink_metadata(&dir).is_ok() {
                continue;
            }
            if state == RatchetLiveness::No {
                match fs::symlink_metadata(&dir) {
                    Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                    Err(err) => {
                        warn!(error = %err, "ratchet: inspecting a deleted store failed");
                        continue;
                    }
                    Ok(meta) if meta.file_type().is_symlink() => {
                        warn!("ratchet: refusing to follow symlink at deleted store path");
                        continue;
                    }
                    Ok(_) => match durable::lock_for_destroy(&dir) {
                        Ok(lock) => {
                            let rm_res = match fs::symlink_metadata(&dir) {
                                Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
                                Err(err) => Err(err),
                                Ok(meta) if meta.file_type().is_symlink() => {
                                    Err(io::Error::other("deleted store path is a symlink"))
                                }
                                Ok(_) => fs::remove_dir_all(&dir),
                            };
                            lock.release();
                            if let Err(err) = rm_res {
                                warn!(error = %err, "ratchet: erasing a deleted store failed");
                                continue;
                            }
                        }
                        Err(err) => {
                            warn!(error = %err, "ratchet: a deleted store is still open elsewhere");
                            continue;
                        }
                    },
                }
            }
            if let Err(err) = fs::remove_dir_all(&tomb) {
                warn!(error = %err, "ratchet: erasing a deleted store failed");
            }
        } else if state == RatchetLiveness::No {
            let _ = erase_committed_tombstone(&tomb);
        } else if state == RatchetLiveness::Unknown {
            // Liveness unknown: never erase.
        } else if restored {
            warn!(name = ?entry.file_name(), "ratchet: keeping an extra interrupted deletion of a live identity");
        } else {
            if fs::symlink_metadata(&dir).is_ok() {
                let aside = base.join(format!("{key}{RATCHET_CONFLICT}{}", new_client_msg_id()));
                if let Err(err) = fs::rename(&dir, &aside) {
                    unresolved = Some(err);
                    continue;
                }
                warn!(aside = %aside.display(), "ratchet: kept a store created over an interrupted deletion aside");
            }
            if let Err(err) = fs::rename(&tomb, &dir) {
                unresolved = Some(err);
                continue;
            }
            restored = true;
        }
    }

    if restored {
        Ok(())
    } else if let Some(err) = unresolved {
        Err(err)
    } else {
        Ok(())
    }
}

/// Finishes interrupted deletions across all `bases`, serializing each key
/// under its store lock (`sweepRatchetTombstones`).
pub fn sweep_ratchet_tombstones(bases: &[PathBuf], identities_dir: &Path, locks: &OwnedStoreLocks) {
    let bases = dedup_bases(bases);
    let (live, complete) = live_ratchet_keys(identities_dir);
    let mut seen: BTreeSet<String> = BTreeSet::new();
    for base in &bases {
        let Ok(entries) = fs::read_dir(base) else {
            continue;
        };
        for entry in entries.flatten() {
            if let Some((key, _)) = split_ratchet_tombstone(&entry) {
                seen.insert(key);
            }
        }
    }
    for key in seen {
        let state = if live.contains(&key) {
            RatchetLiveness::Yes
        } else if complete {
            RatchetLiveness::No
        } else {
            RatchetLiveness::Unknown
        };
        let _guard = locks.lock_store(&key);
        for base in &bases {
            if let Err(err) = resolve_ratchet_tombstones(base, &key, state) {
                warn!(error = %err, "ratchet: restoring an interrupted deletion failed");
            }
        }
    }
}

/// Runs before re-importing a key that is not currently stored: ensures any
/// tombstone of a committed deletion is erased (never resurrected) and refuses
/// when liveness is incomplete and an authoritative tombstone or reopened store
/// exists (`finishRatchetDeletion`).
pub fn finish_ratchet_deletion(
    bases: &[PathBuf],
    local_base: Option<&Path>,
    identities_dir: &Path,
    public_key: &str,
    locks: &OwnedStoreLocks,
) -> Result<(), String> {
    let mut rm = |p: &Path| fs::remove_dir_all(p);
    finish_ratchet_deletion_with_eraser(
        bases,
        local_base,
        identities_dir,
        public_key,
        locks,
        &mut rm,
    )
}

/// Testable variant of [`finish_ratchet_deletion`] with an injectable directory
/// remover.
pub fn finish_ratchet_deletion_with_eraser<F>(
    bases: &[PathBuf],
    local_base: Option<&Path>,
    identities_dir: &Path,
    public_key: &str,
    locks: &OwnedStoreLocks,
    remove_dir_all: &mut F,
) -> Result<(), String>
where
    F: FnMut(&Path) -> io::Result<()>,
{
    let bases = dedup_bases(bases);
    let (live, complete) = live_ratchet_keys(identities_dir);
    let key = ratchet_store_key(public_key);
    if live.contains(&key) {
        return Ok(());
    }
    if let Some(lb) = local_base {
        finish_identity_local_deletion(lb, public_key, complete)?;
    }
    let _guard = locks.lock_store(&key);
    let mut found: Vec<(PathBuf, PathBuf, &'static str)> = Vec::new();
    for base in &bases {
        let entries = match fs::read_dir(base) {
            Ok(e) => e,
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            Err(err) => {
                return Err(format!(
                    "secure message store directory could not be scanned before import: {err}"
                ));
            }
        };
        for entry_res in entries {
            let entry = entry_res.map_err(|err| {
                format!("secure message store directory could not be scanned before import: {err}")
            })?;
            if let Some((k, marker)) = split_ratchet_tombstone(&entry)
                && k == key
            {
                found.push((base.clone(), entry.path(), marker));
            }
        }
    }
    let busy = "an earlier deletion of this identity's secure message store is still being finished; try the import again shortly";
    if !complete {
        for (base, _, marker) in &found {
            let live_exists = fs::symlink_metadata(base.join(&key)).is_ok();
            if *marker == RATCHET_TOMBSTONE || (*marker == RATCHET_ERASING && live_exists) {
                return Err(
                    "an identity file could not be read; fix or remove it, then import this identity again"
                        .to_owned(),
                );
            }
        }
        return Ok(());
    }
    for (base, tomb, marker) in found {
        if marker == RATCHET_TOMBSTONE {
            if !erase_committed_tombstone_with(&tomb, remove_dir_all) {
                return Err(busy.to_owned());
            }
            continue;
        }
        if marker == RATCHET_ERASING {
            let dir = base.join(&key);
            match fs::symlink_metadata(&dir) {
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                Err(_) => return Err(busy.to_owned()),
                Ok(meta) if meta.file_type().is_symlink() => {
                    return Err(
                        "secure message store path is a symlink; refusing deletion".to_owned()
                    );
                }
                Ok(_) => {
                    let lock = durable::lock_for_destroy(&dir).map_err(|_| busy.to_owned())?;
                    let rm_res = match fs::symlink_metadata(&dir) {
                        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
                        Err(err) => Err(err),
                        Ok(meta) if meta.file_type().is_symlink() => {
                            Err(io::Error::other("secure message store path is a symlink"))
                        }
                        Ok(_) => remove_dir_all(&dir),
                    };
                    lock.release();
                    if rm_res.is_err() {
                        return Err(busy.to_owned());
                    }
                }
            }
        }
        if remove_dir_all(&tomb).is_err() {
            return Err(busy.to_owned());
        }
    }
    Ok(())
}

/// Host callbacks for [`delete_identity_with_stores`].
pub trait RatchetDeletionHost {
    /// Stops and awaits all live ratchet sessions belonging to `public_key`.
    /// Returns an opaque token/list for restarting them on rollback.
    fn stop_sessions_for_identity(&self, public_key: &str);
    /// Restarts sessions stopped by [`Self::stop_sessions_for_identity`] if
    /// deletion rolled back before the commit point.
    fn restart_stopped_sessions(&self, public_key: &str);
    /// Tombstones non-ratchet local data (DM history, outbox, saved, tabs,
    /// pins), returning the created tombstone dir if any files were moved.
    fn tombstone_local_data(&self) -> Result<Option<PathBuf>, String>;
    /// Optional stage hook (`"before-commit"` or `"after-commit"`) for
    /// multi-process race tests.
    fn on_stage(&self, _stage: &str, _moved: &[(PathBuf, PathBuf)]) {}
}

/// Outcome of [`delete_identity_with_stores`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeletionOutcome {
    /// Fully deleted and erased.
    Deleted,
    /// Committed (identity removed), but some store remained open elsewhere
    /// and needs a background sweep (`ERR_RATCHET_ERASED_LATER`).
    DeletedWithNotice { notice: String, needs_retry: bool },
}

/// Executes the 5-step resumable identity + ratchet-store deletion protocol
/// (`App.deleteIdentityWithStores`).
#[allow(clippy::too_many_arguments)]
pub fn delete_identity_with_stores(
    public_key: &str,
    identity_path: Option<&Path>,
    bases: &[PathBuf],
    local_base: Option<&Path>,
    identities_dir: &Path,
    fence: &DeletionFence,
    locks: &OwnedStoreLocks,
    host: &dyn RatchetDeletionHost,
) -> Result<DeletionOutcome, String> {
    let bases = dedup_bases(bases);
    sweep_ratchet_tombstones(&bases, identities_dir, locks);
    if let Some(lb) = local_base {
        let _ = sweep_identity_local_tombs(lb, identities_dir);
    }
    let id_guard = locks.lock_identity(public_key);
    fence.mark_deleted(public_key);
    host.stop_sessions_for_identity(public_key);

    let mut moved: Vec<(PathBuf, PathBuf)> = Vec::new();
    let mut local_tomb: Option<PathBuf> = None;

    let rollback = |cause: String,
                    destroy_locks: Vec<durable::DestroyLock>,
                    id_guard: StoreKeyGuard,
                    moved: &[(PathBuf, PathBuf)],
                    local_tomb: &Option<PathBuf>|
     -> String {
        drop(destroy_locks);
        let mut lost = Vec::new();
        for (dir, tomb) in moved {
            if fs::rename(tomb, dir).is_err() {
                lost.push(tomb.clone());
            }
        }
        if let Some(lt) = local_tomb
            && restore_local_tomb(lt).is_err()
        {
            lost.push(lt.clone());
        }
        fence.restore(public_key);
        drop(id_guard);
        host.restart_stopped_sessions(public_key);
        if !lost.is_empty() {
            format!(
                "{cause}; the store could not be restored yet and is restored before secure messaging starts again"
            )
        } else {
            cause
        }
    };

    // Check symlink safety and acquire destroy locks across all bases before any rename.
    let mut destroy_locks = Vec::with_capacity(bases.len());
    for base in &bases {
        let dir = ratchet_store_dir(base, public_key);
        match fs::symlink_metadata(&dir) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            Err(err) => {
                return Err(rollback(
                    format!("secure message store of this identity could not be checked: {err}"),
                    destroy_locks,
                    id_guard,
                    &moved,
                    &local_tomb,
                ));
            }
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(rollback(
                    "secure message store path is a symlink; refusing deletion".to_owned(),
                    destroy_locks,
                    id_guard,
                    &moved,
                    &local_tomb,
                ));
            }
            Ok(_) => {}
        }
        match durable::lock_for_destroy(&dir) {
            Ok(lock) => destroy_locks.push(lock),
            Err(DurableError::InUse) => {
                return Err(rollback(
                    format!(
                        "secure message store of this identity is in use by another noxa window or process: {}",
                        DurableError::InUse
                    ),
                    destroy_locks,
                    id_guard,
                    &moved,
                    &local_tomb,
                ));
            }
            Err(err) => {
                return Err(rollback(
                    format!("secure message store of this identity could not be checked: {err}"),
                    destroy_locks,
                    id_guard,
                    &moved,
                    &local_tomb,
                ));
            }
        }
    }

    for base in &bases {
        let dir = ratchet_store_dir(base, public_key);
        match fs::symlink_metadata(&dir) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            Err(err) => {
                return Err(rollback(
                    format!(
                        "secure message store of this identity could not be moved for deletion: {err}"
                    ),
                    destroy_locks,
                    id_guard,
                    &moved,
                    &local_tomb,
                ));
            }
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(rollback(
                    "secure message store path is a symlink; refusing deletion".to_owned(),
                    destroy_locks,
                    id_guard,
                    &moved,
                    &local_tomb,
                ));
            }
            Ok(_) => {}
        }
        let tomb = base.join(format!(
            "{}{RATCHET_TOMBSTONE}{}",
            ratchet_store_key(public_key),
            new_client_msg_id()
        ));
        if let Err(err) = fs::rename(&dir, &tomb) {
            return Err(rollback(
                format!(
                    "secure message store of this identity could not be moved for deletion: {err}"
                ),
                destroy_locks,
                id_guard,
                &moved,
                &local_tomb,
            ));
        }
        moved.push((dir, tomb));
    }

    match host.tombstone_local_data() {
        Ok(lt) => local_tomb = lt,
        Err(err) => {
            return Err(rollback(
                format!("local data of this identity could not be moved for deletion: {err}"),
                destroy_locks,
                id_guard,
                &moved,
                &local_tomb,
            ));
        }
    }

    host.on_stage("before-commit", &moved);
    for (_, tomb) in &moved {
        if fs::symlink_metadata(tomb).is_err() {
            return Err(rollback(
                "secure message store of this identity was reopened by another noxa window or process; close it and try again"
                    .to_owned(),
                destroy_locks,
                id_guard,
                &moved,
                &local_tomb,
            ));
        }
    }
    if let Some(ref lt) = local_tomb
        && fs::symlink_metadata(lt).is_err()
    {
        return Err(rollback(
            "local data of this identity was restored by another noxa window or process; close it and try again"
                .to_owned(),
            destroy_locks,
            id_guard,
            &moved,
            &local_tomb,
        ));
    }

    // Commit point: remove the identity file.
    if let Some(id_path) = identity_path
        && let Err(err) = fs::remove_file(id_path)
    {
        return Err(rollback(
            err.to_string(),
            destroy_locks,
            id_guard,
            &moved,
            &local_tomb,
        ));
    }

    host.on_stage("after-commit", &moved);

    let mut retry = false;
    let mut reopened = false;
    for (dir, tomb) in &moved {
        if fs::symlink_metadata(tomb).is_err() && fs::rename(dir, tomb).is_err() {
            let _ = create_dir_all_mode(&erasing_name(tomb), 0o700);
            reopened = true;
            retry = true;
            continue;
        }
        if !erase_committed_tombstone(tomb) {
            retry = true;
        }
    }
    if let Some(ref lt) = local_tomb
        && !erase_committed_tombstone(lt)
    {
        retry = true;
    }
    let key = ratchet_store_key(public_key);
    for base in &bases {
        if !erase_ratchet_conflicts(base, &key) {
            retry = true;
        }
    }
    drop(destroy_locks);
    drop(id_guard);
    if reopened || retry {
        Ok(DeletionOutcome::DeletedWithNotice {
            notice: if reopened {
                ERR_RATCHET_ERASED_LATER.to_owned()
            } else {
                String::new()
            },
            needs_retry: retry,
        })
    } else {
        Ok(DeletionOutcome::Deleted)
    }
}
