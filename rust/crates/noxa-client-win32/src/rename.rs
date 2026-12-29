//! Windows atomic non-overwriting file rename (`MoveFileExW(src, dst, 0)`),
//! matching `client/updater_restore_rename_windows.go`.

use std::io;
use std::path::Path;

use noxa_client_updater::ExclusiveRename;

fn normalize_backslash_segments(rest: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for seg in rest.split('\\') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }
    parts.join(r"\")
}

/// Formats an absolute Windows path with the extended-length prefix (`\\?\` or
/// `\\?\UNC\`) so Win32 rename APIs preserve long-path support.
///
/// Paths already prefixed with `\\?\` (verbatim) or `\\.\` (Win32 device
/// namespace) are returned unchanged. Ordinary Windows paths have `/`
/// normalized to `\` and `.` / `..` components resolved before adding `\\?\`.
#[must_use]
pub fn recovery_windows_extended_path(path: &Path) -> String {
    let raw = path.to_string_lossy();
    if raw.starts_with(r"\\?\") || raw.starts_with(r"\\.\") {
        return raw.into_owned();
    }
    let normalized_slashes = raw.replace('/', r"\");
    if normalized_slashes.starts_with(r"\\?\") || normalized_slashes.starts_with(r"\\.\") {
        return normalized_slashes;
    }
    if let Some(unc) = normalized_slashes.strip_prefix(r"\\") {
        let mut split = unc.splitn(3, '\\');
        let server = split.next().unwrap_or_default();
        let share = split.next().unwrap_or_default();
        let tail = split.next().unwrap_or_default();
        if !server.is_empty() && !share.is_empty() {
            let norm_tail = normalize_backslash_segments(tail);
            if norm_tail.is_empty() {
                return format!(r"\\?\UNC\{server}\{share}");
            }
            return format!(r"\\?\UNC\{server}\{share}\{norm_tail}");
        }
        return format!(r"\\?\UNC\{unc}");
    }
    let bytes = normalized_slashes.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        let drive = &normalized_slashes[..2];
        let rest = &normalized_slashes[2..];
        let norm_rest = normalize_backslash_segments(rest);
        if norm_rest.is_empty() {
            return format!(r"\\?\{drive}\");
        }
        return format!(r"\\?\{drive}\{norm_rest}");
    }
    let norm = normalize_backslash_segments(&normalized_slashes);
    format!(r"\\?\{norm}")
}

/// Windows [`ExclusiveRename`] implementation calling `MoveFileExW(src, dst, 0)`
/// without `MOVEFILE_REPLACE_EXISTING`, failing atomically with
/// [`io::ErrorKind::AlreadyExists`] when `destination` already exists.
#[derive(Debug, Default, Clone, Copy)]
pub struct Win32ExclusiveRename;

impl ExclusiveRename for Win32ExclusiveRename {
    fn rename_no_replace(&self, source: &Path, destination: &Path) -> io::Result<()> {
        #[cfg(target_os = "windows")]
        {
            win32_impl::move_file_no_replace(source, destination)
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = (source, destination);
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
    use std::os::windows::ffi::OsStrExt;
    use std::path::Path;

    use windows_sys::Win32::Foundation::{ERROR_ALREADY_EXISTS, ERROR_FILE_EXISTS, GetLastError};
    use windows_sys::Win32::Storage::FileSystem::MoveFileExW;

    const VERBATIM_PREFIX: [u16; 4] = [b'\\' as u16, b'\\' as u16, b'?' as u16, b'\\' as u16];
    const DEVICE_PREFIX: [u16; 4] = [b'\\' as u16, b'\\' as u16, b'.' as u16, b'\\' as u16];
    const UNC_PREFIX: [u16; 2] = [b'\\' as u16, b'\\' as u16];
    const EXTENDED_UNC_PREFIX: [u16; 8] = [
        b'\\' as u16,
        b'\\' as u16,
        b'?' as u16,
        b'\\' as u16,
        b'U' as u16,
        b'N' as u16,
        b'C' as u16,
        b'\\' as u16,
    ];

    fn encode_os_wide_checked(path: &Path) -> io::Result<Vec<u16>> {
        let mut wide = Vec::new();
        for unit in path.as_os_str().encode_wide() {
            if unit == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "path contains interior NUL character",
                ));
            }
            wide.push(unit);
        }
        Ok(wide)
    }

    pub(super) fn encode_extended_wide_nul(path: &Path) -> io::Result<Vec<u16>> {
        let raw_wide = encode_os_wide_checked(path)?;
        if raw_wide.starts_with(&VERBATIM_PREFIX) || raw_wide.starts_with(&DEVICE_PREFIX) {
            let mut out = raw_wide;
            out.push(0);
            return Ok(out);
        }

        let abs = std::path::absolute(path)?;
        let abs_wide = encode_os_wide_checked(&abs)?;
        if abs_wide.starts_with(&VERBATIM_PREFIX) || abs_wide.starts_with(&DEVICE_PREFIX) {
            let mut out = abs_wide;
            out.push(0);
            return Ok(out);
        }

        if let Some(unc_tail) = abs_wide.strip_prefix(&UNC_PREFIX) {
            let mut out = Vec::with_capacity(EXTENDED_UNC_PREFIX.len() + unc_tail.len() + 1);
            out.extend_from_slice(&EXTENDED_UNC_PREFIX);
            out.extend_from_slice(unc_tail);
            out.push(0);
            return Ok(out);
        }

        let mut out = Vec::with_capacity(VERBATIM_PREFIX.len() + abs_wide.len() + 1);
        out.extend_from_slice(&VERBATIM_PREFIX);
        out.extend_from_slice(&abs_wide);
        out.push(0);
        Ok(out)
    }

    #[allow(unsafe_code)]
    pub(super) fn move_file_no_replace(source: &Path, destination: &Path) -> io::Result<()> {
        let src = encode_extended_wide_nul(source)?;
        let dst = encode_extended_wide_nul(destination)?;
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
    fn extended_path_formatting_handles_drive_dotdot_device_unc_and_verbatim() {
        assert_eq!(
            recovery_windows_extended_path(Path::new(r"C:\noxa\app.exe")),
            r"\\?\C:\noxa\app.exe"
        );
        assert_eq!(
            recovery_windows_extended_path(Path::new("C:/dir/../app.exe")),
            r"\\?\C:\app.exe"
        );
        assert_eq!(
            recovery_windows_extended_path(Path::new(r"\\.\pipe\foo")),
            r"\\.\pipe\foo"
        );
        assert_eq!(
            recovery_windows_extended_path(Path::new(r"\\server\share\app.exe")),
            r"\\?\UNC\server\share\app.exe"
        );
        assert_eq!(
            recovery_windows_extended_path(Path::new(r"\\?\C:\already\prefixed.exe")),
            r"\\?\C:\already\prefixed.exe"
        );
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn win32_wide_encoding_normalizes_and_preserves_unpaired_surrogates() {
        use std::ffi::OsString;
        use std::os::windows::ffi::OsStringExt;
        use std::path::PathBuf;

        let to_utf16_str = |wide: Vec<u16>| -> String {
            assert_eq!(wide.last(), Some(&0));
            String::from_utf16(&wide[..wide.len() - 1]).expect("valid UTF-16")
        };

        assert_eq!(
            to_utf16_str(
                win32_impl::encode_extended_wide_nul(Path::new("C:/dir/../app.exe")).unwrap()
            ),
            r"\\?\C:\app.exe"
        );
        assert_eq!(
            to_utf16_str(win32_impl::encode_extended_wide_nul(Path::new(r"\\.\pipe\foo")).unwrap()),
            r"\\.\pipe\foo"
        );
        assert_eq!(
            to_utf16_str(
                win32_impl::encode_extended_wide_nul(Path::new(r"\\server\share\app.exe")).unwrap()
            ),
            r"\\?\UNC\server\share\app.exe"
        );
        assert_eq!(
            to_utf16_str(
                win32_impl::encode_extended_wide_nul(Path::new(r"\\?\C:\already\prefixed.exe"))
                    .unwrap()
            ),
            r"\\?\C:\already\prefixed.exe"
        );

        // Lossless preservation of unpaired UTF-16 surrogate code unit (0xD800).
        let mut units: Vec<u16> = r"C:\noxa\".encode_utf16().collect();
        units.push(0xD800);
        units.extend(".bin".encode_utf16());
        let surrogate_path = PathBuf::from(OsString::from_wide(&units));
        let encoded = win32_impl::encode_extended_wide_nul(&surrogate_path).unwrap();
        assert_eq!(encoded.last(), Some(&0));
        assert!(
            encoded.contains(&0xD800),
            "unpaired surrogate 0xD800 must be preserved losslessly"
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
