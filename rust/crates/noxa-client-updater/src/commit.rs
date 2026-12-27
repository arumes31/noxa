//! Staged atomic executable replacement, pre-move sharing-violation commit
//! retry, and reservation identity cleanup (port of `client/updater_commit.go`
//! and the `minio/selfupdate` commit contract).

use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use cap_std::ambient_authority;
use cap_std::fs::Dir;
use sha2::{Digest, Sha256};

use crate::Error;
use crate::recovery::hash_update_executable;

/// Zero-handle value-type file identity snapshot.
///
/// Unlike `same_file::Handle`, `FileIdentity` holds NO open OS file descriptor
/// or Windows `HANDLE`, preventing Windows `STATUS_DELETE_PENDING` / sharing
/// violations across renames, deletes, child launches, and rollbacks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileIdentity {
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
    #[cfg(not(unix))]
    len: u64,
    #[cfg(not(unix))]
    modified_ns: Option<i128>,
    #[cfg(not(unix))]
    created_ns: Option<i128>,
}

impl FileIdentity {
    /// Captures a value-type identity from standard filesystem metadata.
    #[must_use]
    pub fn from_metadata(meta: &fs::Metadata) -> Self {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            Self {
                dev: meta.dev(),
                ino: meta.ino(),
            }
        }
        #[cfg(not(unix))]
        {
            Self {
                len: meta.len(),
                modified_ns: meta.modified().ok().and_then(system_time_nanos),
                created_ns: meta.created().ok().and_then(system_time_nanos),
            }
        }
    }

    /// Captures a value-type identity from `cap_std` directory-confined metadata.
    #[must_use]
    pub fn from_cap_metadata(meta: &cap_std::fs::Metadata) -> Self {
        #[cfg(unix)]
        {
            use cap_std::fs::MetadataExt;
            Self {
                dev: meta.dev(),
                ino: meta.ino(),
            }
        }
        #[cfg(not(unix))]
        {
            Self {
                len: meta.len(),
                modified_ns: meta
                    .modified()
                    .ok()
                    .and_then(|t| system_time_nanos(t.into_std())),
                created_ns: meta
                    .created()
                    .ok()
                    .and_then(|t| system_time_nanos(t.into_std())),
            }
        }
    }

    /// Captures a value-type identity from an already-open file without
    /// cloning or retaining its OS handle.
    pub fn from_file(file: &File) -> io::Result<Self> {
        file.metadata().map(|m| Self::from_metadata(&m))
    }
}

#[cfg(not(unix))]
fn system_time_nanos(t: std::time::SystemTime) -> Option<i128> {
    match t.duration_since(std::time::UNIX_EPOCH) {
        Ok(d) => i128::try_from(d.as_nanos()).ok(),
        Err(e) => i128::try_from(e.duration().as_nanos())
            .ok()
            .and_then(|n| n.checked_neg()),
    }
}

/// Maximum retry duration for Windows pre-move sharing violations.
pub const COMMIT_RETRY_BUDGET: Duration = Duration::from_secs(2);
/// Maximum retry attempts for Windows pre-move sharing violations.
pub const COMMIT_MAX_ATTEMPTS: usize = 20;
/// Delay between commit retry attempts.
pub const COMMIT_RETRY_STEP: Duration = Duration::from_millis(100);
/// Windows `ERROR_SHARING_VIOLATION`.
pub const WINDOWS_SHARING_VIOLATION_ERRNO: i32 = 32;

/// Parameters for staged atomic executable replacement.
#[derive(Debug, Clone)]
pub struct CommitOptions {
    pub target_path: PathBuf,
    pub old_save_path: PathBuf,
    pub checksum: [u8; 32],
    /// Verified identity of the updater-created empty backup reservation at
    /// `old_save_path`. When `Some`, [`commit_binary`] refuses to remove
    /// `old_save_path` unless it still refers to that exact zero-byte regular
    /// file (or is already absent from a prior failed pre-move rename retry).
    pub old_save_reservation: Option<FileIdentity>,
}

impl CommitOptions {
    /// Returns the staged `.target.new` sibling path in `target_path`'s directory.
    pub fn staged_path(&self) -> Result<PathBuf, Error> {
        let dir = self
            .target_path
            .parent()
            .ok_or_else(|| Error::msg("target executable has no parent directory"))?;
        let name = self
            .target_path
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| Error::msg("target executable has invalid file name"))?;
        Ok(dir.join(format!(".{name}.new")))
    }
}

/// Detailed failure returned by [`commit_binary`] so pre-move rename retry
/// knows the exact failing rename operation and whether rollback failed.
#[derive(Debug)]
pub struct CommitStepError {
    pub op: &'static str,
    pub old: PathBuf,
    pub new: PathBuf,
    pub io_error: io::Error,
    pub rollback_error: Option<io::Error>,
}

impl CommitStepError {
    /// Converts this step error into the crate's [`Error::Commit`].
    #[must_use]
    pub fn into_error(self, previous_path: Option<String>) -> Error {
        Error::Commit {
            message: format!(
                "{} {} -> {}: {}",
                self.op,
                self.old.display(),
                self.new.display(),
                self.io_error
            ),
            rollback_error: self.rollback_error.map(|e| e.to_string()),
            previous_path,
        }
    }
}

/// Verifies `asset` against `options.checksum`, writes the staged binary next
/// to `target_path`, and commits it atomically.
///
/// If the asset's SHA-256 differs from `options.checksum`, returns an error
/// BEFORE writing any staged file next to `target_path` (matching
/// `TestApplyClientUpdateRefusesBytesOtherThanSigned`).
pub fn apply_staged_binary(
    mut asset: impl Read,
    options: &CommitOptions,
    max_size: usize,
) -> Result<[u8; 32], CommitStepError> {
    let mut payload = Vec::new();
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = asset.read(&mut buf).map_err(|e| CommitStepError {
            op: "read",
            old: options.target_path.clone(),
            new: options.target_path.clone(),
            io_error: e,
            rollback_error: None,
        })?;
        if n == 0 {
            break;
        }
        if payload.len().saturating_add(n) > max_size {
            return Err(CommitStepError {
                op: "read",
                old: options.target_path.clone(),
                new: options.target_path.clone(),
                io_error: io::Error::other(format!("update asset exceeds {max_size}-byte limit")),
                rollback_error: None,
            });
        }
        hasher.update(&buf[..n]);
        payload.extend_from_slice(&buf[..n]);
    }
    let actual_hash: [u8; 32] = hasher.finalize().into();
    if actual_hash != options.checksum {
        return Err(CommitStepError {
            op: "verify",
            old: options.target_path.clone(),
            new: options.target_path.clone(),
            io_error: io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "updated file has wrong checksum. Expected: {}, got: {}",
                    hex::encode(options.checksum),
                    hex::encode(actual_hash)
                ),
            ),
            rollback_error: None,
        });
    }

    let staged = options.staged_path().map_err(|e| CommitStepError {
        op: "stage",
        old: options.target_path.clone(),
        new: options.target_path.clone(),
        io_error: io::Error::other(e.to_string()),
        rollback_error: None,
    })?;
    let parent_path = staged.parent().ok_or_else(|| CommitStepError {
        op: "stage",
        old: staged.clone(),
        new: options.target_path.clone(),
        io_error: io::Error::other("staged path has no parent directory"),
        rollback_error: None,
    })?;
    let staged_name =
        staged
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| CommitStepError {
                op: "stage",
                old: staged.clone(),
                new: options.target_path.clone(),
                io_error: io::Error::other("staged path has invalid file name"),
                rollback_error: None,
            })?;

    // Preserve executable permissions from the existing target if readable.
    let target_perms = fs::metadata(&options.target_path)
        .ok()
        .map(|m| m.permissions());

    let parent_dir =
        Dir::open_ambient_dir(parent_path, ambient_authority()).map_err(|e| CommitStepError {
            op: "stage",
            old: staged.clone(),
            new: options.target_path.clone(),
            io_error: e,
            rollback_error: None,
        })?;

    // Remove a verified non-symlink stale `.new` file from an earlier aborted
    // update; refuse symlinks, directories, or special files.
    match parent_dir.symlink_metadata(staged_name) {
        Ok(meta) => {
            if !meta.file_type().is_file() {
                return Err(CommitStepError {
                    op: "stage",
                    old: staged,
                    new: options.target_path.clone(),
                    io_error: io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "staged update path is not a regular file",
                    ),
                    rollback_error: None,
                });
            }
            if let Err(e) = parent_dir.remove_file(staged_name) {
                return Err(CommitStepError {
                    op: "stage",
                    old: staged,
                    new: options.target_path.clone(),
                    io_error: e,
                    rollback_error: None,
                });
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => {
            return Err(CommitStepError {
                op: "stage",
                old: staged,
                new: options.target_path.clone(),
                io_error: e,
                rollback_error: None,
            });
        }
    }

    let mut created_id: Option<FileIdentity> = None;
    let write_res = (|| -> io::Result<FileIdentity> {
        let mut opts = cap_std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use cap_std::fs::OpenOptionsExt;
            opts.mode(0o755);
        }
        let mut f = parent_dir.open_with(staged_name, &opts)?.into_std();
        created_id = FileIdentity::from_file(&f).ok();
        let write_result = (|| -> io::Result<()> {
            f.write_all(&payload)?;
            if let Some(perms) = target_perms {
                let _ = f.set_permissions(perms);
            }
            f.sync_all()?;
            Ok(())
        })();
        // Refresh identity after any writes so non-Unix (len, mtime, ctime)
        // snapshots match the written or partially written staged file.
        if let Ok(id) = FileIdentity::from_file(&f) {
            created_id = Some(id);
        }
        // Drop handle before commit renames (required on Windows).
        drop(f);
        write_result?;
        created_id.ok_or_else(|| io::Error::other("could not capture staged file identity"))
    })();
    let staged_id = match write_res {
        Ok(id) => id,
        Err(e) => {
            if let Some(id) = created_id {
                remove_owned_regular_file(&parent_dir, staged_name, id);
            }
            return Err(CommitStepError {
                op: "stage",
                old: staged,
                new: options.target_path.clone(),
                io_error: e,
                rollback_error: None,
            });
        }
    };

    match commit_binary(options) {
        Ok(()) => Ok(actual_hash),
        Err(err) => {
            // Keep our staged file only when a pre-move Windows sharing
            // violation will immediately retry the commit; otherwise remove
            // the staged file we created.
            if !is_retryable_commit_rename(&err, options, cfg!(windows)) {
                remove_owned_regular_file(&parent_dir, staged_name, staged_id);
            }
            Err(err)
        }
    }
}

/// Performs the two-step binary swap:
/// 1. Verify and remove `old_save_path` (empty updater reservation).
/// 2. Rename `target_path` -> `old_save_path`.
/// 3. Rename `.<target>.new` -> `target_path` (rolling back `old_save_path` ->
///    `target_path` if step 3 fails).
pub fn commit_binary(options: &CommitOptions) -> Result<(), CommitStepError> {
    let staged = options.staged_path().map_err(|e| CommitStepError {
        op: "stage",
        old: options.target_path.clone(),
        new: options.target_path.clone(),
        io_error: io::Error::other(e.to_string()),
        rollback_error: None,
    })?;

    // Verify the staged replacement still matches the signed checksum right
    // before touching target_path or old_save_path.
    if hash_update_executable(&staged).ok() != Some(options.checksum) {
        return Err(CommitStepError {
            op: "stage",
            old: staged,
            new: options.target_path.clone(),
            io_error: io::Error::new(
                io::ErrorKind::InvalidData,
                "staged replacement checksum mismatch before commit",
            ),
            rollback_error: None,
        });
    }

    if let Err(e) =
        remove_verified_old_save_reservation(&options.old_save_path, options.old_save_reservation)
    {
        return Err(CommitStepError {
            op: "remove",
            old: options.old_save_path.clone(),
            new: options.old_save_path.clone(),
            io_error: e,
            rollback_error: None,
        });
    }

    // Step 1: move current running executable to reserved backup name.
    if let Err(e) = fs::rename(&options.target_path, &options.old_save_path) {
        return Err(CommitStepError {
            op: "rename",
            old: options.target_path.clone(),
            new: options.old_save_path.clone(),
            io_error: e,
            rollback_error: None,
        });
    }

    // Step 2: move staged replacement into place.
    if let Err(e) = fs::rename(&staged, &options.target_path) {
        let rollback_error = fs::rename(&options.old_save_path, &options.target_path).err();
        return Err(CommitStepError {
            op: "rename",
            old: staged,
            new: options.target_path.clone(),
            io_error: e,
            rollback_error,
        });
    }
    Ok(())
}

/// Retries ONLY the first, pre-move rename on Windows sharing violations,
/// verifying before every retry that `old_save_path` is absent and both
/// `target_path` (`old_hash`) and `.<target>.new` (`new_hash`) are unchanged.
///
/// Port of `retryClientUpdateCommit` in `client/updater_commit.go`.
pub fn retry_client_update_commit(
    err: CommitStepError,
    options: &CommitOptions,
    old_hash: [u8; 32],
    new_hash: [u8; 32],
) -> Result<(), CommitStepError> {
    retry_client_update_commit_with(
        err,
        options,
        old_hash,
        new_hash,
        cfg!(windows),
        COMMIT_RETRY_BUDGET,
        COMMIT_RETRY_STEP,
        commit_binary,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn retry_client_update_commit_with<F>(
    mut err: CommitStepError,
    options: &CommitOptions,
    old_hash: [u8; 32],
    new_hash: [u8; 32],
    is_windows: bool,
    budget: Duration,
    step: Duration,
    mut commit_fn: F,
) -> Result<(), CommitStepError>
where
    F: FnMut(&CommitOptions) -> Result<(), CommitStepError>,
{
    let deadline = Instant::now() + budget;
    let Ok(staged) = options.staged_path() else {
        return Err(err);
    };
    for _ in 0..COMMIT_MAX_ATTEMPTS {
        if !is_retryable_commit_rename(&err, options, is_windows) {
            return Err(err);
        }
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            break;
        };
        if remaining.is_zero() {
            break;
        }
        std::thread::sleep(step.min(remaining));
        if Instant::now() >= deadline {
            break;
        }
        // CommitBinary removes OldSavePath before its first rename. The failed
        // first rename must have left that name absent and both binaries intact.
        if !path_is_not_found(&options.old_save_path) {
            return Err(err);
        }
        let target_ok = hash_update_executable(&options.target_path).is_ok_and(|h| h == old_hash);
        let staged_ok = hash_update_executable(&staged).is_ok_and(|h| h == new_hash);
        if !target_ok || !staged_ok {
            return Err(err);
        }
        if Instant::now() >= deadline {
            return Err(err);
        }
        if !path_is_not_found(&options.old_save_path) {
            return Err(err);
        }
        match commit_fn(options) {
            Ok(()) => return Ok(()),
            Err(next) => err = next,
        }
    }
    Err(err)
}

/// Reports whether `err` is a retryable pre-move Windows sharing violation on
/// `rename(target_path -> old_save_path)`.
#[must_use]
pub fn is_retryable_commit_rename(
    err: &CommitStepError,
    options: &CommitOptions,
    is_windows: bool,
) -> bool {
    if !is_windows
        || err.rollback_error.is_some()
        || err.io_error.raw_os_error() != Some(WINDOWS_SHARING_VIOLATION_ERRNO)
    {
        return false;
    }
    err.op == "rename" && err.old == options.target_path && err.new == options.old_save_path
}

/// Captures a zero-handle value-type file identity from an open reservation file.
pub fn capture_reservation_identity(file: &File) -> io::Result<FileIdentity> {
    FileIdentity::from_file(file)
}

/// Removes an updater-created empty reservation file ONLY if `path` still
/// refers to the exact same regular, zero-byte file captured at creation time.
///
/// Port of `removeClientUpdateReservation` in `client/updater_commit.go`.
pub fn remove_client_update_reservation(path: &Path, reservation: &FileIdentity) {
    let (Some(parent), Some(name)) = (path.parent(), path.file_name().and_then(|n| n.to_str()))
    else {
        return;
    };
    let Ok(root) = Dir::open_ambient_dir(parent, ambient_authority()) else {
        return;
    };
    let Ok(meta) = root.symlink_metadata(name) else {
        return;
    };
    if !meta.file_type().is_file() || meta.len() != 0 {
        return;
    }
    if FileIdentity::from_cap_metadata(&meta) == *reservation {
        let _ = root.remove_file(name);
    }
}

fn remove_owned_regular_file(parent: &Dir, name: &str, expected: FileIdentity) {
    if let Ok(meta) = parent.symlink_metadata(name)
        && meta.file_type().is_file()
        && FileIdentity::from_cap_metadata(&meta) == expected
    {
        let _ = parent.remove_file(name);
    }
}

fn remove_verified_old_save_reservation(
    old_save_path: &Path,
    expected: Option<FileIdentity>,
) -> io::Result<()> {
    let parent = old_save_path
        .parent()
        .ok_or_else(|| io::Error::other("backup reservation has no parent directory"))?;
    let name = old_save_path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| io::Error::other("backup reservation has invalid file name"))?;
    let root = Dir::open_ambient_dir(parent, ambient_authority())?;
    let meta = match root.symlink_metadata(name) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    if !meta.file_type().is_file() {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "backup reservation path is not a regular file; refusing removal",
        ));
    }
    if let Some(expected_id) = expected
        && (meta.len() != 0 || FileIdentity::from_cap_metadata(&meta) != expected_id)
    {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "backup reservation identity changed; refusing removal",
        ));
    }
    match root.remove_file(name) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

fn path_is_not_found(path: &Path) -> bool {
    matches!(fs::symlink_metadata(path), Err(e) if e.kind() == io::ErrorKind::NotFound)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_commit_succeeds_after_transient_sharing_violation_and_stops_on_tamper() {
        let mut rnd = [0u8; 8];
        getrandom::fill(&mut rnd).unwrap();
        let dir = std::env::temp_dir().join(format!("noxa-commit-retry-{}", hex::encode(rnd)));
        fs::create_dir_all(&dir).unwrap();

        let target = dir.join("noxa.exe");
        let old_save = dir.join(".noxa-previous-1.exe");
        let staged = dir.join(".noxa.exe.new");
        fs::write(&target, b"old-exe").unwrap();
        fs::write(&staged, b"new-exe").unwrap();
        let old_hash: [u8; 32] = Sha256::digest(b"old-exe").into();
        let new_hash: [u8; 32] = Sha256::digest(b"new-exe").into();
        let opts = CommitOptions {
            target_path: target.clone(),
            old_save_path: old_save.clone(),
            checksum: new_hash,
            old_save_reservation: None,
        };
        let make_sharing_err = || CommitStepError {
            op: "rename",
            old: target.clone(),
            new: old_save.clone(),
            io_error: io::Error::from_raw_os_error(WINDOWS_SHARING_VIOLATION_ERRNO),
            rollback_error: None,
        };

        // Transient sharing violation succeeds on 3rd retry.
        let mut attempts = 0usize;
        retry_client_update_commit_with(
            make_sharing_err(),
            &opts,
            old_hash,
            new_hash,
            true,
            Duration::from_secs(2),
            Duration::from_millis(5),
            |_| {
                attempts += 1;
                if attempts < 3 {
                    Err(make_sharing_err())
                } else {
                    Ok(())
                }
            },
        )
        .expect("should recover on 3rd retry");
        assert_eq!(attempts, 3);

        // If backup path appears between retries, retry stops immediately.
        fs::write(&old_save, b"unrelated").unwrap();
        let mut called = 0usize;
        let res = retry_client_update_commit_with(
            make_sharing_err(),
            &opts,
            old_hash,
            new_hash,
            true,
            Duration::from_secs(2),
            Duration::from_millis(5),
            |_| {
                called += 1;
                Ok(())
            },
        );
        assert!(res.is_err());
        assert_eq!(called, 0);

        let _ = fs::remove_dir_all(&dir);
    }
}
