//! Atomic no-replace rename and verified-identity recovery I/O retries
//! (port of `client/updater_restore_rename*.go`).

use std::fs;
use std::io;
use std::path::Path;
use std::time::{Duration, Instant};

use crate::Error;
use crate::commit::{
    COMMIT_MAX_ATTEMPTS, COMMIT_RETRY_BUDGET, COMMIT_RETRY_STEP, FileIdentity,
    WINDOWS_SHARING_VIOLATION_ERRNO,
};
use crate::recovery::hash_update_executable;

/// Platform adapter for atomic, non-overwriting file rename (e.g. Linux
/// `renameat2(RENAME_NOREPLACE)`, Windows `MoveFileW` without
/// `MOVEFILE_REPLACE_EXISTING`, macOS `renamex_np(RENAME_EXCL)`).
///
/// Portable code never uses `hard_link` + `remove_file`, which is non-atomic
/// and can leak duplicate entries on Windows sharing violations.
pub trait ExclusiveRename: Send + Sync {
    fn rename_no_replace(&self, source: &Path, destination: &Path) -> io::Result<()>;
}

/// Default portable [`ExclusiveRename`] implementation.
///
/// Uses `rustix::fs::renameat_with(..., RenameFlags::NOREPLACE)` on Linux and
/// fails closed with [`io::ErrorKind::Unsupported`] on other targets unless a
/// platform adapter is injected.
#[derive(Debug, Default, Clone, Copy)]
pub struct DefaultExclusiveRename;

impl ExclusiveRename for DefaultExclusiveRename {
    fn rename_no_replace(&self, source: &Path, destination: &Path) -> io::Result<()> {
        rename_no_replace(source, destination)
    }
}

/// Atomically moves `source` to `destination` without ever overwriting an
/// existing `destination`.
///
/// - On Linux: uses `renameat2(..., RENAME_NOREPLACE)` via `rustix` (zero `unsafe`).
/// - On non-Linux targets: fails closed with [`io::ErrorKind::Unsupported`];
///   platform crates inject an [`ExclusiveRename`] adapter (e.g. Windows
///   `MoveFileW` or macOS `renamex_np`).
pub fn rename_no_replace(source: &Path, destination: &Path) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        use rustix::fs::{CWD, RenameFlags, renameat_with};
        renameat_with(CWD, source, CWD, destination, RenameFlags::NOREPLACE)
            .map_err(|e| io::Error::from_raw_os_error(e.raw_os_error()))
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (source, destination);
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "atomic no-replace rename requires a platform ExclusiveRename adapter on this OS",
        ))
    }
}

/// Retries a scoped recovery I/O operation on Windows sharing violations
/// (`ERROR_SHARING_VIOLATION`, errno 32) within a 2-second / 20-attempt budget.
pub fn retry_recovery_io<F>(operation: F) -> io::Result<()>
where
    F: FnMut() -> io::Result<()>,
{
    retry_recovery_io_with(
        operation,
        cfg!(windows),
        COMMIT_RETRY_BUDGET,
        COMMIT_RETRY_STEP,
    )
}

pub(crate) fn retry_recovery_io_with<F>(
    mut operation: F,
    is_windows: bool,
    budget: Duration,
    step: Duration,
) -> io::Result<()>
where
    F: FnMut() -> io::Result<()>,
{
    let deadline = Instant::now() + budget;
    let mut last_err: Option<io::Error> = None;
    for attempt in 0..=COMMIT_MAX_ATTEMPTS {
        if attempt > 0 && Instant::now() >= deadline {
            return Err(last_err.expect("previous attempt recorded error"));
        }
        match operation() {
            Ok(()) => return Ok(()),
            Err(err) => {
                if !is_windows
                    || err.raw_os_error() != Some(WINDOWS_SHARING_VIOLATION_ERRNO)
                    || attempt >= COMMIT_MAX_ATTEMPTS
                {
                    return Err(err);
                }
                let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                    return Err(err);
                };
                if remaining.is_zero() {
                    return Err(err);
                }
                last_err = Some(err);
                std::thread::sleep(step.min(remaining));
            }
        }
    }
    Err(last_err.unwrap_or_else(|| io::Error::other("recovery I/O retries exhausted")))
}

/// Computes the SHA-256 of an executable with recovery I/O retries.
pub fn hash_executable_for_recovery(path: &Path) -> Result<[u8; 32], Error> {
    let mut hash = [0u8; 32];
    retry_recovery_io(|| {
        hash = hash_update_executable(path).map_err(error_to_io)?;
        Ok(())
    })?;
    Ok(hash)
}

/// Atomically moves `source` to `destination` without replacing an existing
/// destination, re-checking source identity and SHA-256 before every attempt.
///
/// Port of `renameClientUpdateForRecovery` in `client/updater_restore_rename.go`.
pub fn rename_for_recovery(
    source: &Path,
    destination: &Path,
    expected_hash: [u8; 32],
) -> Result<(), Error> {
    rename_for_recovery_with(source, destination, expected_hash, &DefaultExclusiveRename)
}

/// Same as [`rename_for_recovery`], using an explicit [`ExclusiveRename`] adapter.
pub fn rename_for_recovery_with(
    source: &Path,
    destination: &Path,
    expected_hash: [u8; 32],
    renamer: &dyn ExclusiveRename,
) -> Result<(), Error> {
    let meta = fs::symlink_metadata(source)?;
    if !meta.file_type().is_file() {
        return Err(Error::msg(
            "recovery source identity changed; refusing rename",
        ));
    }
    let identity = FileIdentity::from_metadata(&meta);

    retry_recovery_io(|| {
        let current_meta = fs::symlink_metadata(source)?;
        let current_id = FileIdentity::from_metadata(&current_meta);
        if !current_meta.file_type().is_file() || current_id != identity {
            return Err(io::Error::other(
                "recovery source identity changed; refusing rename",
            ));
        }
        let hash = hash_update_executable(source).map_err(error_to_io)?;
        let after_meta = fs::symlink_metadata(source)?;
        let after_id = FileIdentity::from_metadata(&after_meta);
        if hash != expected_hash || !after_meta.file_type().is_file() || after_id != identity {
            return Err(io::Error::other("recovery source changed; refusing rename"));
        }
        match fs::symlink_metadata(destination) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "recovery destination is no longer available",
                ));
            }
        }
        renamer.rename_no_replace(source, destination)
    })?;
    Ok(())
}

fn error_to_io(err: Error) -> io::Error {
    match err {
        Error::Io(io_err) => io_err,
        other => io::Error::other(other.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_recovery_io_retries_only_windows_sharing_violation() {
        let mut count = 0usize;
        retry_recovery_io_with(
            || {
                count += 1;
                if count < 3 {
                    Err(io::Error::from_raw_os_error(
                        WINDOWS_SHARING_VIOLATION_ERRNO,
                    ))
                } else {
                    Ok(())
                }
            },
            true,
            Duration::from_secs(1),
            Duration::from_millis(5),
        )
        .expect("should succeed on 3rd try");
        assert_eq!(count, 3);

        // Non-Windows must not retry errno 32.
        let mut unix_count = 0usize;
        let err = retry_recovery_io_with(
            || {
                unix_count += 1;
                Err(io::Error::from_raw_os_error(
                    WINDOWS_SHARING_VIOLATION_ERRNO,
                ))
            },
            false,
            Duration::from_secs(1),
            Duration::from_millis(5),
        )
        .expect_err("non-windows must not retry");
        assert_eq!(unix_count, 1);
        assert_eq!(err.raw_os_error(), Some(WINDOWS_SHARING_VIOLATION_ERRNO));
    }
}
