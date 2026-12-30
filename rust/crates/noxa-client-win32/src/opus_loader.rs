//! SHA-256-verified dynamic loader and RAII encoder wrapper for `opus.dll`
//! (port of `client/internal/nativecapture/opus_windows.go`).
//!
//! The expected SHA-256 digest is embedded at compile time from
//! `client/internal/nativecapture/libopus/opus.dll.sha256`. On Windows, the
//! DLL is opened directly without following reparse points
//! (`FILE_FLAG_OPEN_REPARSE_POINT`) while denying writers (`FILE_SHARE_READ`),
//! verified as a regular disk file via `GetFileType` +
//! `GetFileInformationByHandle`, hashed from the exact open handle, and kept
//! locked across `LoadLibraryExW(..., LOAD_LIBRARY_SEARCH_SYSTEM32)` using its
//! handle-resolved path to prevent TOCTOU substitution and DLL search-order
//! hijacking.

use std::cell::Cell;
#[cfg(not(target_os = "windows"))]
use std::fs::File;
#[cfg(not(target_os = "windows"))]
use std::io::Read as _;
use std::marker::PhantomData;
use std::path::Path;
#[cfg(target_os = "windows")]
use std::path::PathBuf;
use std::sync::Arc;

use noxa_client::desktop::{AUDIO_CHANNELS, AUDIO_FRAME};
use sha2::{Digest as _, Sha256};

/// Compile-time embedded `opus.dll.sha256` pin from the repository.
pub const PINNED_OPUS_DLL_SHA256_RAW: &str =
    include_str!("../../../../client/internal/nativecapture/libopus/opus.dll.sha256");

/// Maximum accepted `opus.dll` file size (16 MiB).
pub const MAX_OPUS_DLL_BYTES: u64 = 16 * 1024 * 1024;

/// Maximum encoded Opus packet buffer size in bytes (matching `opus_windows.go`).
pub const MAX_OPUS_PACKET_BYTES: usize = 4000;

/// Parses the leading 64-character hex SHA-256 digest from a `sha256sum`-style
/// pin file (for example `<64-hex>  opus.dll`).
pub fn parse_sha256_pin(raw: &str) -> Result<[u8; 32], String> {
    let token = raw
        .split_whitespace()
        .next()
        .ok_or_else(|| "opus.dll SHA-256 pin is empty".to_owned())?;
    if token.len() != 64 || !token.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(format!(
            "opus.dll SHA-256 pin must be 64 hex characters, got {} chars",
            token.len()
        ));
    }
    let decoded = hex::decode(token).map_err(|e| format!("decode opus.dll SHA-256 pin: {e}"))?;
    decoded
        .try_into()
        .map_err(|_| "opus.dll SHA-256 pin must decode to 32 bytes".to_owned())
}

/// Returns the pinned expected SHA-256 digest embedded from
/// `client/internal/nativecapture/libopus/opus.dll.sha256`.
pub fn pinned_opus_sha256() -> Result<[u8; 32], String> {
    parse_sha256_pin(PINNED_OPUS_DLL_SHA256_RAW)
}

/// Verifies that `bytes` hashes to `expected`.
pub fn verify_sha256_bytes(bytes: &[u8], expected: &[u8; 32]) -> Result<(), String> {
    let actual: [u8; 32] = Sha256::digest(bytes).into();
    if actual != *expected {
        return Err(format!(
            "opus.dll SHA-256 mismatch: expected {}, got {}",
            hex::encode(expected),
            hex::encode(actual)
        ));
    }
    Ok(())
}

/// Normalizes a UTF-16 Win32 path (such as the output of
/// `GetFinalPathNameByHandleW(..., VOLUME_NAME_DOS)`) into a NUL-terminated
/// UTF-16 buffer for `LoadLibraryExW`:
/// - Strips `\\?\` from standard drive paths (`\\?\C:\...`) when shorter than
///   `MAX_PATH` (260 UTF-16 code units).
/// - Converts short verbatim UNC paths (`\\?\UNC\server\share\...`) to
///   `\\server\share\...` when shorter than 260 UTF-16 code units.
/// - Preserves long paths (`>= 260` UTF-16 code units) and non-drive verbatim
///   paths (such as `\\?\Volume{...}\...`) verbatim.
#[cfg(any(target_os = "windows", test))]
fn normalize_load_library_path_wide(wide: &[u16]) -> Vec<u16> {
    const MAX_WIN32_PATH: usize = 260;
    const VERBATIM_PREFIX: [u16; 4] = [b'\\' as u16, b'\\' as u16, b'?' as u16, b'\\' as u16];

    #[inline]
    fn ascii_eq_ignore_case(unit: u16, expected: u8) -> bool {
        unit <= 0x7F && (unit as u8).eq_ignore_ascii_case(&expected)
    }

    let trimmed = match wide.iter().position(|&u| u == 0) {
        Some(nul_idx) => &wide[..nul_idx],
        None => wide,
    };

    if let Some(rest) = trimmed.strip_prefix(&VERBATIM_PREFIX) {
        // Standard drive path: `\\?\C:\...` -> `C:\...` when `< MAX_PATH`.
        if rest.len() >= 3
            && rest[0] <= 0x7F
            && (rest[0] as u8).is_ascii_alphabetic()
            && rest[1] == u16::from(b':')
            && rest[2] == u16::from(b'\\')
            && rest.len() < MAX_WIN32_PATH
        {
            let mut out = Vec::with_capacity(rest.len() + 1);
            out.extend_from_slice(rest);
            out.push(0);
            return out;
        }

        // Verbatim UNC path: `\\?\UNC\server\share\...` -> `\\server\share\...`
        // when `< MAX_PATH`.
        if rest.len() >= 4
            && ascii_eq_ignore_case(rest[0], b'u')
            && ascii_eq_ignore_case(rest[1], b'n')
            && ascii_eq_ignore_case(rest[2], b'c')
            && rest[3] == u16::from(b'\\')
        {
            let unc_tail = &rest[4..];
            if !unc_tail.is_empty() && unc_tail.len().saturating_add(2) < MAX_WIN32_PATH {
                let mut out = Vec::with_capacity(unc_tail.len() + 3);
                out.push(u16::from(b'\\'));
                out.push(u16::from(b'\\'));
                out.extend_from_slice(unc_tail);
                out.push(0);
                return out;
            }
        }
    }

    let mut out = Vec::with_capacity(trimmed.len() + 1);
    out.extend_from_slice(trimmed);
    out.push(0);
    out
}

/// Verifies that `path` is a regular non-symlink/non-reparse disk file within
/// [`MAX_OPUS_DLL_BYTES`] whose SHA-256 digest equals `expected`.
pub fn verify_opus_file_sha256(path: &Path, expected: &[u8; 32]) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        win32_impl::open_and_verify_handle(path, expected).map(|_| ())
    }
    #[cfg(not(target_os = "windows"))]
    {
        let meta = std::fs::symlink_metadata(path)
            .map_err(|e| format!("stat opus.dll at {}: {e}", path.display()))?;
        if meta.file_type().is_symlink() || !meta.file_type().is_file() {
            return Err(format!(
                "opus.dll at {} must be a regular non-symlink file",
                path.display()
            ));
        }
        if meta.len() == 0 || meta.len() > MAX_OPUS_DLL_BYTES {
            return Err(format!(
                "opus.dll at {} has invalid size {} bytes",
                path.display(),
                meta.len()
            ));
        }
        let mut file =
            File::open(path).map_err(|e| format!("open opus.dll at {}: {e}", path.display()))?;
        let opened_meta = file
            .metadata()
            .map_err(|e| format!("fstat opus.dll at {}: {e}", path.display()))?;
        if !opened_meta.is_file()
            || opened_meta.len() == 0
            || opened_meta.len() > MAX_OPUS_DLL_BYTES
        {
            return Err(format!(
                "opus.dll at {} is not a valid regular file",
                path.display()
            ));
        }
        let mut hasher = Sha256::new();
        let mut buf = [0u8; 64 * 1024];
        let mut total = 0u64;
        loop {
            let n = file
                .read(&mut buf)
                .map_err(|e| format!("read opus.dll at {}: {e}", path.display()))?;
            if n == 0 {
                break;
            }
            total = total.saturating_add(n as u64);
            if total > MAX_OPUS_DLL_BYTES {
                return Err(format!(
                    "opus.dll at {} exceeds maximum size {MAX_OPUS_DLL_BYTES} bytes",
                    path.display()
                ));
            }
            hasher.update(&buf[..n]);
        }
        let actual: [u8; 32] = hasher.finalize().into();
        if actual != *expected {
            return Err(format!(
                "opus.dll SHA-256 mismatch at {}: expected {}, got {}",
                path.display(),
                hex::encode(expected),
                hex::encode(actual)
            ));
        }
        Ok(())
    }
}

/// The DLL this build carries, checked against the pin by `build.rs`.
#[cfg(target_os = "windows")]
static BUNDLED_OPUS_DLL: Option<&[u8]> = include!(concat!(env!("OUT_DIR"), "/opus_bundle.rs"));

/// Makes sure `dir` holds exactly the DLL `bytes` with digest `sha256` and
/// returns its path. A missing or altered file is replaced. The caller checks
/// the file again while loading it.
#[cfg(target_os = "windows")]
fn extract_opus_dll(dir: &Path, bytes: &[u8], sha256: &[u8; 32]) -> Result<PathBuf, String> {
    use std::io::Write as _;

    verify_sha256_bytes(bytes, sha256)?;
    let path = dir.join(format!("opus-{}.dll", &hex::encode(sha256)[..16]));
    if verify_opus_file_sha256(&path, sha256).is_ok() {
        return Ok(path);
    }
    std::fs::create_dir_all(dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
    let temporary = path.with_extension(format!("{}.tmp", std::process::id()));
    // A leftover, or a link somebody planted, is removed and never followed.
    let _ = std::fs::remove_file(&temporary);
    let written = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temporary)
        .and_then(|mut file| file.write_all(bytes))
        .and_then(|()| std::fs::rename(&temporary, &path));
    if let Err(error) = written {
        let _ = std::fs::remove_file(&temporary);
        // Another client may have put the same file there just now.
        verify_opus_file_sha256(&path, sha256)
            .map_err(|_| format!("write {}: {error}", path.display()))?;
    }
    Ok(path)
}

/// Dynamically loaded, SHA-256-verified `opus.dll` library handle with RAII
/// `FreeLibrary` cleanup on drop.
pub struct OpusLibrary {
    #[cfg(target_os = "windows")]
    inner: win32_impl::LoadedOpusModule,
}

impl OpusLibrary {
    /// Loads the DLL embedded in this build. Like the original, it is written
    /// to `%LocalAppData%\noxa\native`, which only the user can change, and its
    /// bytes are verified again on every load. Loaded once per process.
    pub fn load_default() -> Result<Arc<Self>, String> {
        #[cfg(target_os = "windows")]
        {
            static LOADED: std::sync::Mutex<Option<Arc<OpusLibrary>>> = std::sync::Mutex::new(None);
            let mut loaded = LOADED
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(library) = &*loaded {
                return Ok(Arc::clone(library));
            }
            let library =
                Self::load_bundled().map_err(|error| format!("voice unavailable: {error}"))?;
            *loaded = Some(Arc::clone(&library));
            Ok(library)
        }
        #[cfg(not(target_os = "windows"))]
        {
            Err("voice unavailable: only supported on Windows".to_owned())
        }
    }

    #[cfg(target_os = "windows")]
    fn load_bundled() -> Result<Arc<Self>, String> {
        let bytes = BUNDLED_OPUS_DLL.ok_or("this build does not contain opus.dll")?;
        let expected = pinned_opus_sha256()?;
        let base = std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .ok_or("%LocalAppData% is not set")?;
        let path = extract_opus_dll(&base.join("noxa").join("native"), bytes, &expected)?;
        Self::load_verified(&path, &expected)
    }

    /// Verifies `path` against `expected_sha256` and loads `opus.dll` using
    /// `LoadLibraryExW(..., LOAD_LIBRARY_SEARCH_SYSTEM32)` while holding a
    /// `FILE_SHARE_READ` lock on the verified file handle.
    pub fn load_verified(path: &Path, expected_sha256: &[u8; 32]) -> Result<Arc<Self>, String> {
        #[cfg(target_os = "windows")]
        {
            let inner = win32_impl::LoadedOpusModule::load_verified(path, expected_sha256)?;
            Ok(Arc::new(Self { inner }))
        }
        #[cfg(not(target_os = "windows"))]
        {
            verify_opus_file_sha256(path, expected_sha256)?;
            Err("opus.dll dynamic loading is only supported on Windows".to_owned())
        }
    }

    /// Resolves another libopus export of the verified DLL. The address stays
    /// valid while this library is alive.
    #[cfg(target_os = "windows")]
    pub(crate) fn symbol(
        &self,
        name: &std::ffi::CStr,
    ) -> Result<unsafe extern "system" fn() -> isize, String> {
        self.inner.symbol(name)
    }
}

/// RAII wrapper around one `libopus` 48 kHz stereo encoder instance.
///
/// Calls `opus_encoder_destroy` on drop and holds an `Arc<OpusLibrary>` so the
/// DLL stays mapped until every encoder using it has been destroyed.
/// Intentionally `Send + !Sync` consistently across all target platforms.
pub struct OpusEncoder {
    #[cfg(target_os = "windows")]
    inner: win32_impl::Win32OpusEncoder,
    _not_sync: PhantomData<Cell<()>>,
}

impl OpusEncoder {
    /// Creates a 48 kHz stereo Opus encoder configured identically to
    /// `opus_windows.go` (VBR, complexity 9, in-band FEC, 5% expected packet
    /// loss, DTX disabled, music signal hint).
    pub fn new(lib: Arc<OpusLibrary>, bitrate: i32) -> Result<Self, String> {
        #[cfg(target_os = "windows")]
        {
            let inner = win32_impl::Win32OpusEncoder::new(lib, bitrate)?;
            Ok(Self {
                inner,
                _not_sync: PhantomData,
            })
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = (lib, bitrate);
            Err("OpusEncoder is only supported on Windows".to_owned())
        }
    }

    /// Encodes one 20 ms interleaved stereo PCM frame (`AUDIO_FRAME *
    /// AUDIO_CHANNELS` = 1920 `i16` samples) into an Opus packet.
    pub fn encode_frame(&mut self, pcm: &[i16]) -> Result<Vec<u8>, String> {
        if pcm.len() != AUDIO_FRAME * AUDIO_CHANNELS {
            return Err(format!(
                "opus: wrong frame size {} (expected {})",
                pcm.len(),
                AUDIO_FRAME * AUDIO_CHANNELS
            ));
        }
        #[cfg(target_os = "windows")]
        {
            self.inner.encode_frame(pcm)
        }
        #[cfg(not(target_os = "windows"))]
        {
            Err("OpusEncoder is only supported on Windows".to_owned())
        }
    }
}

#[cfg(target_os = "windows")]
mod win32_impl {
    use std::ffi::{CStr, c_void};
    use std::io;
    use std::mem;
    use std::os::windows::ffi::OsStrExt as _;
    use std::path::Path;
    use std::ptr;
    use std::sync::Arc;

    use noxa_client::desktop::{AUDIO_CHANNELS, AUDIO_FRAME, AUDIO_RATE};
    use sha2::{Digest as _, Sha256};
    use windows_sys::Win32::Foundation::{
        CloseHandle, FreeLibrary, GENERIC_READ, HANDLE, HMODULE, INVALID_HANDLE_VALUE,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, CreateFileW, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL,
        FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ,
        FILE_TYPE_DISK, GetFileInformationByHandle, GetFileType, GetFinalPathNameByHandleW,
        OPEN_EXISTING, ReadFile, VOLUME_NAME_DOS,
    };
    use windows_sys::Win32::System::LibraryLoader::{
        GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
    };

    use super::{
        MAX_OPUS_DLL_BYTES, MAX_OPUS_PACKET_BYTES, OpusLibrary, normalize_load_library_path_wide,
    };

    // libopus constants (matching `opus_defines.h` and `opus_windows.go`).
    const OPUS_APPLICATION_AUDIO: i32 = 2049;
    const OPUS_SET_BITRATE: i32 = 4002;
    const OPUS_SET_VBR: i32 = 4006;
    const OPUS_SET_COMPLEXITY: i32 = 4010;
    const OPUS_SET_INBAND_FEC: i32 = 4012;
    const OPUS_SET_PACKET_LOSS_PERC: i32 = 4014;
    const OPUS_SET_DTX: i32 = 4016;
    const OPUS_SET_SIGNAL: i32 = 4024;
    const OPUS_SIGNAL_MUSIC: i32 = 3002;

    type RawProc = unsafe extern "system" fn() -> isize;
    type OpusEncoderCreateFn = unsafe extern "C" fn(
        fs: i32,
        channels: i32,
        application: i32,
        error: *mut i32,
    ) -> *mut c_void;
    type OpusEncoderCtlFn = unsafe extern "C" fn(st: *mut c_void, request: i32, ...) -> i32;
    type OpusEncodeFn = unsafe extern "C" fn(
        st: *mut c_void,
        pcm: *const i16,
        frame_size: i32,
        data: *mut u8,
        max_data_bytes: i32,
    ) -> i32;
    type OpusEncoderDestroyFn = unsafe extern "C" fn(st: *mut c_void);

    pub(super) struct FileHandleGuard(HANDLE);

    impl Drop for FileHandleGuard {
        #[allow(unsafe_code)]
        fn drop(&mut self) {
            if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
                // SAFETY: `self.0` is an owned Win32 file handle from `CreateFileW`.
                unsafe {
                    CloseHandle(self.0);
                }
                self.0 = INVALID_HANDLE_VALUE;
            }
        }
    }

    fn path_to_wide_nul(path: &Path) -> Result<Vec<u16>, String> {
        let mut out = Vec::new();
        for unit in path.as_os_str().encode_wide() {
            if unit == 0 {
                return Err("opus.dll path contains interior NUL".to_owned());
            }
            out.push(unit);
        }
        if out.is_empty() {
            return Err("opus.dll path is empty".to_owned());
        }
        out.push(0);
        Ok(out)
    }

    #[allow(unsafe_code)]
    fn final_path_wide_from_handle(
        handle: HANDLE,
        display_path: &Path,
    ) -> Result<Vec<u16>, String> {
        const MAX_FINAL_PATH_UNITS: usize = 32_768;
        let mut buf = vec![0u16; 512];
        loop {
            // SAFETY: `buf` has capacity `buf.len()` UTF-16 code units.
            let len = unsafe {
                GetFinalPathNameByHandleW(
                    handle,
                    buf.as_mut_ptr(),
                    buf.len() as u32,
                    VOLUME_NAME_DOS,
                )
            };
            if len == 0 {
                return Err(format!(
                    "GetFinalPathNameByHandleW({}): {}",
                    display_path.display(),
                    io::Error::last_os_error()
                ));
            }
            let len_usize = len as usize;
            if len_usize > MAX_FINAL_PATH_UNITS {
                return Err(format!(
                    "GetFinalPathNameByHandleW({}) exceeded maximum path length",
                    display_path.display()
                ));
            }
            if len_usize < buf.len() {
                buf.truncate(len_usize);
                return Ok(buf);
            }
            // Buffer was too small; `len` includes the terminating NUL.
            buf.resize(len_usize.saturating_add(1), 0);
        }
    }

    /// Opens `path` directly without following reparse points, denies writers
    /// (`FILE_SHARE_READ`), verifies it is a regular disk file within
    /// [`MAX_OPUS_DLL_BYTES`], checks its SHA-256 against `expected` from the
    /// open handle, and resolves the final Win32 path from that same handle.
    #[allow(unsafe_code)]
    pub(super) fn open_and_verify_handle(
        path: &Path,
        expected: &[u8; 32],
    ) -> Result<(FileHandleGuard, Vec<u16>), String> {
        let path_w = path_to_wide_nul(path)?;

        // Open directly without following symlinks/reparse points and deny
        // writers (`FILE_SHARE_READ`) so the verified file cannot be swapped
        // before `LoadLibraryExW` maps it.
        // SAFETY: `path_w` is NUL-terminated UTF-16.
        let handle = unsafe {
            CreateFileW(
                path_w.as_ptr(),
                GENERIC_READ,
                FILE_SHARE_READ,
                ptr::null(),
                OPEN_EXISTING,
                FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OPEN_REPARSE_POINT,
                ptr::null_mut(),
            )
        };
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            return Err(format!(
                "CreateFileW({}): {}",
                path.display(),
                io::Error::last_os_error()
            ));
        }
        let lock_guard = FileHandleGuard(handle);

        // Reject named pipes, character devices, and unknown handle types that
        // could block or hang `ReadFile`.
        // SAFETY: `handle` is an open file handle owned by `lock_guard`.
        let file_type = unsafe { GetFileType(handle) };
        if file_type != FILE_TYPE_DISK {
            return Err(format!(
                "opus.dll at {} must be a regular disk file (file_type={file_type})",
                path.display()
            ));
        }

        // Inspect attributes and size directly on the opened handle so symlinks,
        // junctions, reparse points, and directories are rejected atomically.
        // SAFETY: Zero-initialized POD `BY_HANDLE_FILE_INFORMATION` populated by Win32.
        let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { mem::zeroed() };
        let ok = unsafe { GetFileInformationByHandle(handle, &mut info) };
        if ok == 0 {
            return Err(format!(
                "GetFileInformationByHandle({}): {}",
                path.display(),
                io::Error::last_os_error()
            ));
        }
        if (info.dwFileAttributes & (FILE_ATTRIBUTE_REPARSE_POINT | FILE_ATTRIBUTE_DIRECTORY)) != 0
        {
            return Err(format!(
                "opus.dll at {} must be a regular non-reparse file",
                path.display()
            ));
        }
        let file_size = (u64::from(info.nFileSizeHigh) << 32) | u64::from(info.nFileSizeLow);
        if file_size == 0 || file_size > MAX_OPUS_DLL_BYTES {
            return Err(format!(
                "opus.dll at {} has invalid size {file_size} bytes",
                path.display()
            ));
        }

        let mut hasher = Sha256::new();
        let mut buf = [0u8; 64 * 1024];
        let mut total = 0u64;
        loop {
            let mut read = 0u32;
            // SAFETY: `handle` is an open read handle and `buf` is valid for `buf.len()` bytes.
            let ok = unsafe {
                ReadFile(
                    handle,
                    buf.as_mut_ptr(),
                    buf.len() as u32,
                    &mut read,
                    ptr::null_mut(),
                )
            };
            if ok == 0 {
                return Err(format!(
                    "ReadFile({}): {}",
                    path.display(),
                    io::Error::last_os_error()
                ));
            }
            if read == 0 {
                break;
            }
            total = total.saturating_add(u64::from(read));
            if total > MAX_OPUS_DLL_BYTES {
                return Err(format!(
                    "opus.dll at {} exceeds maximum size {MAX_OPUS_DLL_BYTES} bytes",
                    path.display()
                ));
            }
            hasher.update(&buf[..read as usize]);
        }
        if total == 0 {
            return Err(format!("opus.dll at {} is empty", path.display()));
        }

        let actual: [u8; 32] = hasher.finalize().into();
        if actual != *expected {
            return Err(format!(
                "opus.dll SHA-256 mismatch at {}: expected {}, got {}",
                path.display(),
                hex::encode(expected),
                hex::encode(actual)
            ));
        }

        let final_wide = final_path_wide_from_handle(handle, path)?;
        let load_path_w = normalize_load_library_path_wide(&final_wide);
        Ok((lock_guard, load_path_w))
    }

    pub(super) struct LoadedOpusModule {
        module: HMODULE,
        create: OpusEncoderCreateFn,
        ctl: OpusEncoderCtlFn,
        encode: OpusEncodeFn,
        destroy: OpusEncoderDestroyFn,
    }

    // SAFETY: `HMODULE` and exported C function pointers from a loaded DLL are
    // immutable process-wide addresses safe to share across threads until
    // `FreeLibrary` runs when the final `Arc<OpusLibrary>` drops.
    #[allow(unsafe_code)]
    unsafe impl Send for LoadedOpusModule {}
    // SAFETY: Function pointers are stateless and `FreeLibrary` runs only on
    // exclusive drop of `LoadedOpusModule`.
    #[allow(unsafe_code)]
    unsafe impl Sync for LoadedOpusModule {}

    impl Drop for LoadedOpusModule {
        #[allow(unsafe_code)]
        fn drop(&mut self) {
            if !self.module.is_null() {
                // SAFETY: All `Win32OpusEncoder` instances hold an `Arc<OpusLibrary>`,
                // so no encoder remains alive when `LoadedOpusModule::drop` runs.
                unsafe {
                    FreeLibrary(self.module);
                }
                self.module = ptr::null_mut();
            }
        }
    }

    #[allow(unsafe_code)]
    fn resolve_proc(module: HMODULE, symbol: &CStr) -> Result<RawProc, String> {
        // SAFETY: `module` is a live `HMODULE` and `symbol` is NUL-terminated ASCII.
        let proc = unsafe { GetProcAddress(module, symbol.as_ptr().cast::<u8>()) };
        proc.ok_or_else(|| {
            format!(
                "opus.dll missing required symbol {:?}: {}",
                symbol,
                io::Error::last_os_error()
            )
        })
    }

    impl LoadedOpusModule {
        pub(super) fn symbol(&self, name: &CStr) -> Result<RawProc, String> {
            resolve_proc(self.module, name)
        }

        #[allow(unsafe_code)]
        pub(super) fn load_verified(path: &Path, expected: &[u8; 32]) -> Result<Self, String> {
            let (_lock_guard, load_path_w) = open_and_verify_handle(path, expected)?;

            // SAFETY: File is pinned by `_lock_guard` (`FILE_SHARE_READ` denying
            // writers), verified via `GetFileType` + `GetFileInformationByHandle`
            // + SHA-256 on the exact open handle, and loaded by its handle-resolved
            // normalized Win32 path with `LOAD_LIBRARY_SEARCH_SYSTEM32` only
            // (matching `opus_windows.go`).
            let module = unsafe {
                LoadLibraryExW(
                    load_path_w.as_ptr(),
                    ptr::null_mut(),
                    LOAD_LIBRARY_SEARCH_SYSTEM32,
                )
            };
            if module.is_null() {
                return Err(format!(
                    "LoadLibraryExW({}): {}",
                    path.display(),
                    io::Error::last_os_error()
                ));
            }

            let resolve_all = || -> Result<Self, String> {
                let create_p = resolve_proc(module, c"opus_encoder_create")?;
                let ctl_p = resolve_proc(module, c"opus_encoder_ctl")?;
                let encode_p = resolve_proc(module, c"opus_encode")?;
                let destroy_p = resolve_proc(module, c"opus_encoder_destroy")?;
                // SAFETY: Each non-null symbol was resolved by exact C export
                // name from the SHA-256-verified `opus.dll` matching `opus.h` ABI.
                unsafe {
                    Ok(Self {
                        module,
                        create: mem::transmute::<RawProc, OpusEncoderCreateFn>(create_p),
                        ctl: mem::transmute::<RawProc, OpusEncoderCtlFn>(ctl_p),
                        encode: mem::transmute::<RawProc, OpusEncodeFn>(encode_p),
                        destroy: mem::transmute::<RawProc, OpusEncoderDestroyFn>(destroy_p),
                    })
                }
            };

            match resolve_all() {
                Ok(loaded) => Ok(loaded),
                Err(err) => {
                    // SAFETY: Free `module` if any required symbol resolution failed.
                    unsafe {
                        FreeLibrary(module);
                    }
                    Err(err)
                }
            }
        }
    }

    pub(super) struct Win32OpusEncoder {
        lib: Arc<OpusLibrary>,
        state: *mut c_void,
        out_buf: Vec<u8>,
    }

    // SAFETY: `Win32OpusEncoder` exclusively owns `state` and requires `&mut self`
    // for encoding; `libopus` encoder instances are safe to move between threads.
    #[allow(unsafe_code)]
    unsafe impl Send for Win32OpusEncoder {}

    impl Win32OpusEncoder {
        #[allow(unsafe_code)]
        pub(super) fn new(lib: Arc<OpusLibrary>, bitrate: i32) -> Result<Self, String> {
            let mut err_code: i32 = 0;
            // SAFETY: Calls `opus_encoder_create(48000, 2, OPUS_APPLICATION_AUDIO, &err_code)`.
            let state = unsafe {
                (lib.inner.create)(
                    AUDIO_RATE as i32,
                    AUDIO_CHANNELS as i32,
                    OPUS_APPLICATION_AUDIO,
                    &mut err_code,
                )
            };
            if state.is_null() || err_code != 0 {
                if !state.is_null() {
                    // SAFETY: Release partially initialized encoder on non-zero error code.
                    unsafe {
                        (lib.inner.destroy)(state);
                    }
                }
                return Err(format!("opus_encoder_create failed (code={err_code})"));
            }

            let enc = Self {
                lib,
                state,
                out_buf: vec![0u8; MAX_OPUS_PACKET_BYTES],
            };

            for (req, val) in [
                (OPUS_SET_BITRATE, bitrate),
                (OPUS_SET_VBR, 1),
                (OPUS_SET_COMPLEXITY, 9),
                (OPUS_SET_INBAND_FEC, 1),
                (OPUS_SET_PACKET_LOSS_PERC, 5),
                (OPUS_SET_DTX, 0),
                (OPUS_SET_SIGNAL, OPUS_SIGNAL_MUSIC),
            ] {
                // SAFETY: `enc.state` is a valid `OpusEncoder*` and each `OPUS_SET_*`
                // request expects a single `opus_int32` (`i32`) variadic argument.
                let r = unsafe { (enc.lib.inner.ctl)(enc.state, req, val) };
                if r != 0 {
                    // Dropping `enc` invokes `opus_encoder_destroy`.
                    return Err(format!("opus_encoder_ctl({req}) failed (code={r})"));
                }
            }

            Ok(enc)
        }

        #[allow(unsafe_code)]
        pub(super) fn encode_frame(&mut self, pcm: &[i16]) -> Result<Vec<u8>, String> {
            debug_assert_eq!(pcm.len(), AUDIO_FRAME * AUDIO_CHANNELS);
            // SAFETY: `self.state` is valid, `pcm` has `AUDIO_FRAME * AUDIO_CHANNELS`
            // samples, and `self.out_buf` has `MAX_OPUS_PACKET_BYTES` writable bytes.
            let written = unsafe {
                (self.lib.inner.encode)(
                    self.state,
                    pcm.as_ptr(),
                    AUDIO_FRAME as i32,
                    self.out_buf.as_mut_ptr(),
                    self.out_buf.len() as i32,
                )
            };
            if written <= 0 || (written as usize) > self.out_buf.len() {
                return Err(format!("opus_encode failed (code={written})"));
            }
            Ok(self.out_buf[..written as usize].to_vec())
        }
    }

    impl Drop for Win32OpusEncoder {
        #[allow(unsafe_code)]
        fn drop(&mut self) {
            if !self.state.is_null() {
                // SAFETY: `self.state` is owned by `self` and `self.lib` stays
                // loaded until after `Drop::drop` finishes.
                unsafe {
                    (self.lib.inner.destroy)(self.state);
                }
                self.state = ptr::null_mut();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_embedded_opus_sha256_pin() {
        let digest = pinned_opus_sha256().expect("parse embedded opus.dll.sha256");
        assert_eq!(
            hex::encode(digest),
            "1ef09ef514e2556847e56758602f0013960ca49d2e01dd19b719a171b0751885"
        );
    }

    #[test]
    fn sha256_pin_parser_rejects_malformed_inputs() {
        assert!(parse_sha256_pin("").is_err());
        assert!(parse_sha256_pin("   \n").is_err());
        assert!(parse_sha256_pin("deadbeef  opus.dll").is_err());
        assert!(parse_sha256_pin(&format!("{}  opus.dll", "g".repeat(64))).is_err());
    }

    #[test]
    fn verify_sha256_bytes_and_file_mismatch_rejected() {
        let payload = b"not-a-real-opus-dll";
        let expected: [u8; 32] = Sha256::digest(payload).into();
        verify_sha256_bytes(payload, &expected).expect("matching digest passes");

        let mut wrong = expected;
        wrong[0] ^= 0xFF;
        let err = verify_sha256_bytes(payload, &wrong).expect_err("mismatch must fail");
        assert!(err.contains("SHA-256 mismatch"), "unexpected error: {err}");

        let tmp = std::env::temp_dir().join(format!(
            "noxa-opus-test-{}-{}.dll",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        std::fs::write(&tmp, payload).expect("write temp opus test file");
        verify_opus_file_sha256(&tmp, &expected).expect("matching file verifies");
        let file_err = verify_opus_file_sha256(&tmp, &wrong).expect_err("wrong file hash fails");
        assert!(
            file_err.contains("SHA-256 mismatch"),
            "unexpected file error: {file_err}"
        );

        // `OpusLibrary::load_verified` must reject hash mismatch on EVERY OS before touching LoadLibrary.
        let load_err = OpusLibrary::load_verified(&tmp, &wrong)
            .err()
            .expect("load_verified must fail on digest mismatch");
        assert!(
            load_err.contains("SHA-256 mismatch"),
            "unexpected load error: {load_err}"
        );
        let _ = std::fs::remove_file(&tmp);
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn extraction_repairs_altered_files_and_refuses_wrong_bytes() {
        let dir = std::env::temp_dir().join(format!("noxa-opus-extract-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let bytes = b"stand-in for opus.dll";
        let digest: [u8; 32] = Sha256::digest(bytes).into();
        let path = extract_opus_dll(&dir, bytes, &digest).expect("first extraction");
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        std::fs::write(&path, b"altered").unwrap();
        assert_eq!(extract_opus_dll(&dir, bytes, &digest).unwrap(), path);
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1, "no leftovers");

        assert!(extract_opus_dll(&dir, b"other bytes", &digest).is_err());
        // Something that cannot be replaced is an error, never loaded.
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir_all(path.join("sub")).unwrap();
        assert!(extract_opus_dll(&dir, bytes, &digest).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn bundled_library_loads_or_says_voice_is_unavailable() {
        #[cfg(target_os = "windows")]
        if BUNDLED_OPUS_DLL.is_some() {
            let first = OpusLibrary::load_default().expect("bundled opus.dll");
            assert!(Arc::ptr_eq(&first, &OpusLibrary::load_default().unwrap()));
            OpusEncoder::new(first, 64_000).expect("encoder from the bundled DLL");
            return;
        }
        let error = OpusLibrary::load_default().err().expect("no voice here");
        assert!(error.starts_with("voice unavailable"), "{error}");
    }

    #[test]
    fn normalize_load_library_path_wide_handles_drive_unc_and_long_paths() {
        let to_utf16 = |s: &str| -> Vec<u16> { s.encode_utf16().collect() };
        let from_nul_utf16 = |w: &[u16]| -> String {
            assert_eq!(w.last(), Some(&0), "must be NUL-terminated");
            String::from_utf16_lossy(&w[..w.len() - 1])
        };

        // Standard short drive path strips `\\?\`.
        let short_drive = normalize_load_library_path_wide(&to_utf16(r"\\?\C:\Users\me\opus.dll"));
        assert_eq!(from_nul_utf16(&short_drive), r"C:\Users\me\opus.dll");

        // Long drive path (>= 260 UTF-16 code units) retains `\\?\`.
        let long_tail = "a".repeat(260);
        let long_drive_in = format!(r"\\?\C:\{long_tail}\opus.dll");
        let long_drive = normalize_load_library_path_wide(&to_utf16(&long_drive_in));
        assert_eq!(from_nul_utf16(&long_drive), long_drive_in);

        // Short verbatim UNC path converts `\\?\UNC\server\share\...` -> `\\server\share\...`.
        let short_unc =
            normalize_load_library_path_wide(&to_utf16(r"\\?\UNC\filesrv\share\opus.dll"));
        assert_eq!(from_nul_utf16(&short_unc), r"\\filesrv\share\opus.dll");

        let lower_unc =
            normalize_load_library_path_wide(&to_utf16(r"\\?\unc\filesrv\share\opus.dll"));
        assert_eq!(from_nul_utf16(&lower_unc), r"\\filesrv\share\opus.dll");

        // Long verbatim UNC path (>= 260 UTF-16 code units) remains verbatim.
        let long_unc_in = format!(r"\\?\UNC\filesrv\share\{long_tail}\opus.dll");
        let long_unc = normalize_load_library_path_wide(&to_utf16(&long_unc_in));
        assert_eq!(from_nul_utf16(&long_unc), long_unc_in);

        // Volume GUID verbatim path remains verbatim.
        let vol_in = r"\\?\Volume{12345678-1234-1234-1234-1234567890ab}\opus.dll";
        let vol_out = normalize_load_library_path_wide(&to_utf16(vol_in));
        assert_eq!(from_nul_utf16(&vol_out), vol_in);

        // Already normalized path stays unchanged.
        let plain_in = r"D:\apps\noxa\opus.dll";
        let plain_out = normalize_load_library_path_wide(&to_utf16(plain_in));
        assert_eq!(from_nul_utf16(&plain_out), plain_in);
    }

    #[test]
    fn rejects_symlinks_reparse_points_and_non_regular_files() {
        let payload = b"fake-opus-dll-bytes";
        let expected: [u8; 32] = Sha256::digest(payload).into();
        let unique = format!(
            "noxa-opus-reparse-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        );
        let dir = std::env::temp_dir().join(unique);
        std::fs::create_dir_all(&dir).expect("create temp test dir");
        let target = dir.join("real_opus.dll");
        std::fs::write(&target, payload).expect("write target file");

        // Directories must always be rejected.
        assert!(verify_opus_file_sha256(&dir, &expected).is_err());

        #[cfg(unix)]
        {
            let link = dir.join("link_opus.dll");
            std::os::unix::fs::symlink(&target, &link).expect("create unix symlink");
            let err =
                verify_opus_file_sha256(&link, &expected).expect_err("symlink must be rejected");
            assert!(
                err.contains("regular") || err.contains("symlink"),
                "unexpected error: {err}"
            );
            assert!(OpusLibrary::load_verified(&link, &expected).is_err());
        }

        #[cfg(target_os = "windows")]
        {
            // Non-disk device handles (`\\.\NUL`) must be rejected by `GetFileType`.
            let dev_err = verify_opus_file_sha256(Path::new(r"\\.\NUL"), &expected)
                .expect_err("character device must be rejected");
            assert!(
                dev_err.contains("regular disk file") || dev_err.contains("CreateFileW"),
                "unexpected device error: {dev_err}"
            );

            // Symlink rejection (when Developer Mode / SeCreateSymbolicLinkPrivilege permits creation).
            let link = dir.join("link_opus.dll");
            if std::os::windows::fs::symlink_file(&target, &link).is_ok() {
                let err = verify_opus_file_sha256(&link, &expected)
                    .expect_err("Windows symlink must be rejected");
                assert!(
                    err.contains("non-reparse") || err.contains("CreateFileW"),
                    "unexpected symlink error: {err}"
                );
                assert!(OpusLibrary::load_verified(&link, &expected).is_err());
            }
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn opus_encoder_is_send() {
        fn assert_send<T: Send>() {}
        assert_send::<OpusEncoder>();
        assert_send::<OpusLibrary>();
    }
}
