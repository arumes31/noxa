//! Verified updater-owned backup capture and identity-bound post-update cleanup
//! (port of `client/updater_cleanup*.go`).

use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};
use std::time::Instant;

use cap_std::ambient_authority;
use cap_std::fs::Dir;
use sha2::{Digest, Sha256};

use crate::Error;
use crate::commit::{
    COMMIT_RETRY_BUDGET, COMMIT_RETRY_STEP, FileIdentity, WINDOWS_SHARING_VIOLATION_ERRNO,
};
use crate::recovery::{hash_update_executable, try_lock_target_install};

const BACKUP_PREFIX: &str = ".noxa-previous-";
const BACKUP_SUFFIX: &str = ".exe";
const WINDOWS_ACCESS_DENIED_ERRNO: i32 = 5;

/// Resolves an executable path without the Windows verbatim prefix that
/// [`fs::canonicalize`] adds: a child started through such a path reports it as
/// its own executable, writes it to the registry and never matches the plain
/// path the Go client uses.
pub fn canonical_executable(path: &Path) -> io::Result<PathBuf> {
    fs::canonicalize(path).map(|resolved| plain_windows_path(&resolved))
}

/// Strips a Windows verbatim prefix (`\\?\C:\x` -> `C:\x`,
/// `\\?\UNC\server\x` -> `\\server\x`); other paths stay unchanged.
#[must_use]
pub fn plain_windows_path(path: &Path) -> PathBuf {
    let Some(rest) = path.to_str().and_then(|s| s.strip_prefix(r"\\?\")) else {
        return path.to_path_buf();
    };
    // Windows only accepts paths beyond MAX_PATH with the prefix.
    if rest.encode_utf16().count() >= 259 {
        return path.to_path_buf();
    }
    let bytes = rest.as_bytes();
    if bytes
        .get(..4)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(br"UNC\"))
    {
        return PathBuf::from(format!(r"\\{}", &rest[4..]));
    }
    if bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && &bytes[1..3] == br":\" {
        return PathBuf::from(rest);
    }
    path.to_path_buf()
}

/// Reports whether both paths lead to the same file, however they are spelled:
/// Windows keeps short 8.3 names, links and `subst` drives in a process's path.
/// Paths that do not exist are compared as text (case-insensitively on Windows).
#[must_use]
pub fn same_update_path(a: &Path, b: &Path) -> bool {
    if let (Ok(a), Ok(b)) = (fs::canonicalize(a), fs::canonicalize(b)) {
        return a == b;
    }
    let a = normalize_path(&plain_windows_path(a));
    let b = normalize_path(&plain_windows_path(b));
    if cfg!(windows) {
        a.to_string_lossy()
            .eq_ignore_ascii_case(&b.to_string_lossy())
    } else {
        a == b
    }
}

/// Reports whether `previous` is an updater-owned backup sibling of `target`.
///
/// Requires both paths to be absolute, distinct, in the same parent directory,
/// and for `previous`'s filename to match `.noxa-previous-*.exe`.
#[must_use]
pub fn updater_owned_backup(target: &Path, previous: &Path) -> bool {
    let Some(name) = previous.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    let (Some(target_dir), Some(prev_dir)) = (target.parent(), previous.parent()) else {
        return false;
    };
    target.is_absolute()
        && previous.is_absolute()
        && !same_update_path(target, previous)
        && same_update_path(target_dir, prev_dir)
        && name.starts_with(BACKUP_PREFIX)
        && name.ends_with(BACKUP_SUFFIX)
}

/// Represents one exact updater-owned backup file from an authenticated update
/// transaction. Never sweeps directories for unrelated backups and retains no
/// open OS file handles.
#[derive(Debug, Clone)]
pub struct VerifiedUpdateBackup {
    path: PathBuf,
    identity: FileIdentity,
    hash: [u8; 32],
}

impl VerifiedUpdateBackup {
    /// Returns the backup path.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Returns the expected SHA-256 digest of the backup.
    #[must_use]
    pub fn hash(&self) -> [u8; 32] {
        self.hash
    }

    /// Verifies that `file` has the exact same file identity and SHA-256 digest.
    pub fn verify(&self, file: &mut File) -> Result<(), Error> {
        let meta = file.metadata()?;
        if !meta.file_type().is_file() {
            return Err(Error::msg("update backup identity changed"));
        }
        let actual = FileIdentity::from_metadata(&meta);
        if actual != self.identity {
            return Err(Error::msg("update backup identity changed"));
        }
        let mut hasher = Sha256::new();
        let mut buf = [0u8; 64 * 1024];
        loop {
            let n = file.read(&mut buf)?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
        }
        let digest: [u8; 32] = hasher.finalize().into();
        if digest != self.hash {
            return Err(Error::msg("update backup contents changed"));
        }
        Ok(())
    }

    /// Removes this verified backup ONLY if `target` still matches
    /// `expected_new_hash` and the backup retains its original identity and hash.
    ///
    /// Already-removed backups return `Ok(())`.
    pub fn remove(&self, target: &Path, expected_new_hash: [u8; 32]) -> Result<(), Error> {
        let deadline = Instant::now() + COMMIT_RETRY_BUDGET;
        for attempt in 0..20 {
            let installed = hash_update_executable(target)
                .map_err(|_| Error::msg("replacement changed before backup cleanup"))?;
            if installed != expected_new_hash {
                return Err(Error::msg("replacement changed before backup cleanup"));
            }
            match remove_update_backup_file(self) {
                Ok(()) => return Ok(()),
                Err(Error::Io(e)) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
                Err(err) => {
                    if attempt >= 19 || !is_retryable_cleanup(&err) || Instant::now() >= deadline {
                        return Err(err);
                    }
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        return Err(err);
                    }
                    std::thread::sleep(COMMIT_RETRY_STEP.min(remaining));
                    if Instant::now() >= deadline {
                        return Err(err);
                    }
                }
            }
        }
        Err(Error::msg("backup cleanup retries exhausted"))
    }
}

/// Captures file identity and verifies contents of `previous` before launching
/// the updated executable.
pub fn capture_update_backup(
    target: &Path,
    previous: &Path,
    expected_hash: [u8; 32],
) -> Result<VerifiedUpdateBackup, Error> {
    if !updater_owned_backup(target, previous) {
        return Err(Error::msg("invalid updater-owned backup path"));
    }
    let dir_path = target
        .parent()
        .ok_or_else(|| Error::msg("invalid updater-owned backup path"))?;
    let name = previous
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| Error::msg("invalid updater-owned backup path"))?;

    let root = Dir::open_ambient_dir(dir_path, ambient_authority())?;
    let meta = root.symlink_metadata(name)?;
    if !meta.file_type().is_file() {
        return Err(Error::msg("update backup identity changed"));
    }
    let mut std_file = root.open(name)?.into_std();
    let identity = FileIdentity::from_file(&std_file)?;
    let backup = VerifiedUpdateBackup {
        path: previous.to_path_buf(),
        identity,
        hash: expected_hash,
    };
    backup.verify(&mut std_file)?;
    drop(std_file);
    Ok(backup)
}

/// Best-effort backup cleanup called after startup confirmation and stability.
///
/// Cleanup failure never invalidates a healthy update; the verified backup is
/// retained and the error is logged.
pub fn finish_update_backup_cleanup(
    target: &Path,
    expected_new_hash: [u8; 32],
    backup: Result<VerifiedUpdateBackup, Error>,
) {
    let res = backup.and_then(|b| b.remove(target, expected_new_hash));
    if let Err(err) = res {
        tracing::warn!(
            error = %err,
            "update succeeded; previous executable retained after cleanup failure"
        );
    }
}

/// Body of [`crate::RecoveryManager::sweep_stale_backups`]; spares `keep`.
///
/// A client that updates itself still runs from its backup when the replacement
/// becomes ready, so that backup can only be removed later. Call this only once
/// the current start is confirmed. It does nothing while an installation or an
/// update supervisor holds the install lock; Windows refuses to delete an image
/// that is still running.
pub(crate) fn sweep_stale_backups(target: &Path, keep: Option<&Path>) -> usize {
    let Ok(target) = canonical_executable(target) else {
        return 0;
    };
    let Some(dir) = target.parent() else {
        return 0;
    };
    let entries: Vec<PathBuf> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_file()))
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name().and_then(|n| n.to_str()).is_some_and(|n| {
                n.starts_with(BACKUP_PREFIX)
                    && n.strip_suffix(".failed")
                        .unwrap_or(n)
                        .ends_with(BACKUP_SUFFIX)
            }) && !same_update_path(path, &target)
                && !keep.is_some_and(|keep| same_update_path(path, keep))
        })
        .collect();
    if entries.is_empty() {
        return 0;
    }
    let Ok(Some(_install_lock)) = try_lock_target_install(dir) else {
        return 0;
    };
    entries
        .iter()
        .filter(|path| fs::remove_file(path).is_ok())
        .count()
}

fn remove_update_backup_file(backup: &VerifiedUpdateBackup) -> Result<(), Error> {
    let dir_path = backup
        .path
        .parent()
        .ok_or_else(|| Error::msg("invalid updater-owned backup path"))?;
    let name = backup
        .path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| Error::msg("invalid updater-owned backup path"))?;

    let root = Dir::open_ambient_dir(dir_path, ambient_authority())?;
    let meta = root.symlink_metadata(name)?;
    if !meta.file_type().is_file() {
        return Err(Error::msg("update backup identity changed"));
    }
    let mut file = root.open(name)?.into_std();
    backup.verify(&mut file)?;

    #[cfg(unix)]
    {
        // Keep `file` open across the final metadata check and unlink on Unix
        // so the inode cannot be recycled between verification and removal.
        let after = root.symlink_metadata(name)?;
        if !after.file_type().is_file()
            || FileIdentity::from_cap_metadata(&after) != backup.identity
        {
            return Err(Error::msg("update backup identity changed"));
        }
        root.remove_file(name)?;
        drop(file);
    }

    #[cfg(not(unix))]
    {
        // Close the handle before removing on Windows to avoid
        // STATUS_DELETE_PENDING / sharing violations.
        drop(file);
        let after = root.symlink_metadata(name)?;
        if !after.file_type().is_file()
            || FileIdentity::from_cap_metadata(&after) != backup.identity
        {
            return Err(Error::msg("update backup identity changed"));
        }
        root.remove_file(name)?;
    }

    Ok(())
}

fn is_retryable_cleanup(err: &Error) -> bool {
    if !cfg!(windows) {
        return false;
    }
    match err {
        Error::Io(io_err) => matches!(
            io_err.raw_os_error(),
            Some(WINDOWS_SHARING_VIOLATION_ERRNO | WINDOWS_ACCESS_DENIED_ERRNO)
        ),
        _ => false,
    }
}

fn normalize_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verbatim_paths_are_plain_and_equal() {
        let plain = |s: &str| plain_windows_path(Path::new(s));
        assert_eq!(plain(r"\\?\C:\a\b.exe"), Path::new(r"C:\a\b.exe"));
        assert_eq!(plain(r"\\?\UNC\srv\a.exe"), Path::new(r"\\srv\a.exe"));
        assert_eq!(
            plain(r"\\?\Volume{1}\a.exe"),
            Path::new(r"\\?\Volume{1}\a.exe")
        );
        let long = format!(r"\\?\C:\{}", "a".repeat(300));
        assert_eq!(plain(&long), Path::new(&long));
        let exe = std::env::current_exe().unwrap();
        let resolved = canonical_executable(&exe).unwrap();
        assert!(!resolved.to_string_lossy().starts_with(r"\\?\"));
        assert!(same_update_path(
            &fs::canonicalize(&exe).unwrap(),
            &resolved
        ));
    }
}
