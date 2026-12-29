//! Windows atomic non-overwriting file rename (`MoveFileExW(src, dst, 0)`),
//! matching `client/updater_restore_rename_windows.go`.

use std::io;
use std::path::{Path, PathBuf};

use noxa_client_updater::ExclusiveRename;

/// Formats an absolute Windows path with the extended-length prefix (`\\?\` or
/// `\\?\UNC\`) so Win32 rename APIs preserve long-path support.
#[must_use]
pub fn recovery_windows_extended_path(path: &Path) -> String {
    let raw = path.to_string_lossy();
    if raw.starts_with(r"\\?\") {
        return raw.into_owned();
    }
    if let Some(unc) = raw.strip_prefix(r"\\") {
        return format!(r"\\?\UNC\{unc}");
    }
    format!(r"\\?\{raw}")
}

fn resolve_absolute_path(path: &Path) -> io::Result<PathBuf> {
    if path.is_absolute() {
        Ok(path.to_path_buf())
    } else {
        Ok(std::env::current_dir()?.join(path))
    }
}

/// Windows [`ExclusiveRename`] implementation calling `MoveFileExW(src, dst, 0)`
/// without `MOVEFILE_REPLACE_EXISTING`, failing atomically with
/// [`io::ErrorKind::AlreadyExists`] when `destination` already exists.
#[derive(Debug, Default, Clone, Copy)]
pub struct Win32ExclusiveRename;

impl ExclusiveRename for Win32ExclusiveRename {
    fn rename_no_replace(&self, source: &Path, destination: &Path) -> io::Result<()> {
        let src_abs = resolve_absolute_path(source)?;
        let dst_abs = resolve_absolute_path(destination)?;
        #[cfg(target_os = "windows")]
        {
            let src_ext = recovery_windows_extended_path(&src_abs);
            let dst_ext = recovery_windows_extended_path(&dst_abs);
            win32_impl::move_file_no_replace(&src_ext, &dst_ext)
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = (src_abs, dst_abs);
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "Win32ExclusiveRename is only supported on Windows",
            ))
        }
    }
}

#[cfg(target_os = "windows")]
mod win32_impl {
    use std::io;

    use windows_sys::Win32::Foundation::{ERROR_ALREADY_EXISTS, ERROR_FILE_EXISTS, GetLastError};
    use windows_sys::Win32::Storage::FileSystem::MoveFileExW;

    fn encode_wide_nul(s: &str) -> io::Result<Vec<u16>> {
        if s.contains('\0') {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "path contains interior NUL character",
            ));
        }
        let mut wide: Vec<u16> = s.encode_utf16().collect();
        wide.push(0);
        Ok(wide)
    }

    #[allow(unsafe_code)]
    pub(super) fn move_file_no_replace(source: &str, destination: &str) -> io::Result<()> {
        let src = encode_wide_nul(source)?;
        let dst = encode_wide_nul(destination)?;
        // SAFETY: `src` and `dst` are valid NUL-terminated UTF-16 buffers alive
        // for the synchronous duration of `MoveFileExW`. Passing `dwFlags = 0`
        // omits `MOVEFILE_REPLACE_EXISTING`, guaranteeing atomic no-replace.
        let ok = unsafe { MoveFileExW(src.as_ptr(), dst.as_ptr(), 0) };
        if ok != 0 {
            return Ok(());
        }
        // SAFETY: `GetLastError` reads the calling thread's last Win32 error code.
        let code = unsafe { GetLastError() };
        if code == ERROR_ALREADY_EXISTS || code == ERROR_FILE_EXISTS {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                io::Error::from_raw_os_error(code as i32),
            ));
        }
        Err(io::Error::from_raw_os_error(code as i32))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extended_path_formatting_handles_drive_verbatim_and_unc() {
        assert_eq!(
            recovery_windows_extended_path(Path::new(r"C:\noxa\app.exe")),
            r"\\?\C:\noxa\app.exe"
        );
        assert_eq!(
            recovery_windows_extended_path(Path::new(r"\\?\C:\noxa\app.exe")),
            r"\\?\C:\noxa\app.exe"
        );
        assert_eq!(
            recovery_windows_extended_path(Path::new(r"\\server\share\app.exe")),
            r"\\?\UNC\server\share\app.exe"
        );
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn win32_exclusive_rename_moves_and_rejects_existing_destination() {
        let dir =
            std::env::temp_dir().join(format!("noxa-win32-rename-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");

        let src = dir.join("src.bin");
        let dst = dir.join("dst.bin");
        std::fs::write(&src, b"new-binary").expect("write src");

        let renamer = Win32ExclusiveRename;
        renamer
            .rename_no_replace(&src, &dst)
            .expect("rename into empty destination succeeds");
        assert!(!src.exists());
        assert_eq!(std::fs::read(&dst).expect("read dst"), b"new-binary");

        // Now place a new source and ensure existing dst is NEVER overwritten.
        std::fs::write(&src, b"must-not-overwrite").expect("write second src");
        let err = renamer
            .rename_no_replace(&src, &dst)
            .expect_err("existing destination must fail");
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(
            std::fs::read(&src).expect("src intact"),
            b"must-not-overwrite"
        );
        assert_eq!(std::fs::read(&dst).expect("dst intact"), b"new-binary");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
