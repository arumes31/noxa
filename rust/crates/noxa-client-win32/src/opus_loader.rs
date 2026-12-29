//! SHA-256-verified dynamic loader and RAII encoder wrapper for `opus.dll`
//! (port of `client/internal/nativecapture/opus_windows.go`).
//!
//! The expected SHA-256 digest is embedded at compile time from
//! `client/internal/nativecapture/libopus/opus.dll.sha256`. On Windows, the
//! DLL is opened read-only denying writers (`FILE_SHARE_READ`) while its
//! SHA-256 digest is verified and kept locked across `LoadLibraryExW` with
//! `LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32` to prevent
//! TOCTOU substitution and DLL search-order hijacking.

use std::fs::File;
use std::io::Read as _;
use std::path::{Path, PathBuf};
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

/// Verifies that `path` is a regular non-symlink file within
/// [`MAX_OPUS_DLL_BYTES`] whose SHA-256 digest equals `expected`.
pub fn verify_opus_file_sha256(path: &Path, expected: &[u8; 32]) -> Result<(), String> {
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

/// Resolves the default `opus.dll` path adjacent to `std::env::current_exe()`.
pub fn default_opus_dll_path() -> Result<PathBuf, String> {
    let exe = std::env::current_exe().map_err(|e| format!("locate current_exe: {e}"))?;
    let parent = exe
        .parent()
        .ok_or_else(|| "current_exe has no parent directory".to_owned())?;
    Ok(parent.join("opus.dll"))
}

/// Dynamically loaded, SHA-256-verified `opus.dll` library handle with RAII
/// `FreeLibrary` cleanup on drop.
pub struct OpusLibrary {
    #[cfg(target_os = "windows")]
    inner: win32_impl::LoadedOpusModule,
}

impl OpusLibrary {
    /// Loads and verifies `opus.dll` located next to the running executable
    /// against [`pinned_opus_sha256`].
    pub fn load_default() -> Result<Arc<Self>, String> {
        let path = default_opus_dll_path()?;
        let expected = pinned_opus_sha256()?;
        Self::load_verified(&path, &expected)
    }

    /// Verifies `path` against `expected_sha256` and loads `opus.dll` using
    /// `LoadLibraryExW(..., LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32)`.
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
}

/// RAII wrapper around one `libopus` 48 kHz stereo encoder instance.
///
/// Calls `opus_encoder_destroy` on drop and holds an `Arc<OpusLibrary>` so the
/// DLL stays mapped until every encoder using it has been destroyed.
pub struct OpusEncoder {
    #[cfg(target_os = "windows")]
    inner: win32_impl::Win32OpusEncoder,
}

impl OpusEncoder {
    /// Creates a 48 kHz stereo Opus encoder configured identically to
    /// `opus_windows.go` (VBR, complexity 9, in-band FEC, 5% expected packet
    /// loss, DTX disabled, music signal hint).
    pub fn new(lib: Arc<OpusLibrary>, bitrate: i32) -> Result<Self, String> {
        #[cfg(target_os = "windows")]
        {
            let inner = win32_impl::Win32OpusEncoder::new(lib, bitrate)?;
            Ok(Self { inner })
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
    use std::path::Path;
    use std::ptr;
    use std::sync::Arc;

    use noxa_client::desktop::{AUDIO_CHANNELS, AUDIO_FRAME, AUDIO_RATE};
    use sha2::{Digest as _, Sha256};
    use windows_sys::Win32::Foundation::{
        CloseHandle, FARPROC, FreeLibrary, GENERIC_READ, HANDLE, HMODULE, INVALID_HANDLE_VALUE,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_READ, OPEN_EXISTING, ReadFile,
    };
    use windows_sys::Win32::System::LibraryLoader::{
        GetProcAddress, LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR, LOAD_LIBRARY_SEARCH_SYSTEM32,
        LoadLibraryExW,
    };

    use super::{MAX_OPUS_DLL_BYTES, MAX_OPUS_PACKET_BYTES, OpusLibrary};
    use crate::system::to_wide_nul;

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

    struct FileHandleGuard(HANDLE);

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
    fn resolve_proc(module: HMODULE, symbol: &CStr) -> Result<FARPROC, String> {
        // SAFETY: `module` is a live `HMODULE` and `symbol` is NUL-terminated ASCII.
        let proc = unsafe { GetProcAddress(module, symbol.as_ptr().cast::<u8>()) };
        if proc.is_none() {
            return Err(format!(
                "opus.dll missing required symbol {:?}: {}",
                symbol,
                io::Error::last_os_error()
            ));
        }
        Ok(proc)
    }

    impl LoadedOpusModule {
        #[allow(unsafe_code)]
        pub(super) fn load_verified(path: &Path, expected: &[u8; 32]) -> Result<Self, String> {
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

            let abs_path = std::fs::canonicalize(path)
                .map_err(|e| format!("canonicalize opus.dll at {}: {e}", path.display()))?;
            let path_str = abs_path
                .to_str()
                .ok_or_else(|| "opus.dll path is not valid UTF-8".to_owned())?;
            let path_w = to_wide_nul(path_str);

            // Open with `FILE_SHARE_READ` (denying writers) and keep the handle
            // open across SHA-256 hashing and `LoadLibraryExW` to close TOCTOU.
            // SAFETY: `path_w` is NUL-terminated UTF-16.
            let handle = unsafe {
                CreateFileW(
                    path_w.as_ptr(),
                    GENERIC_READ,
                    FILE_SHARE_READ,
                    ptr::null(),
                    OPEN_EXISTING,
                    FILE_ATTRIBUTE_NORMAL,
                    ptr::null_mut(),
                )
            };
            if handle.is_null() || handle == INVALID_HANDLE_VALUE {
                return Err(format!(
                    "CreateFileW({}): {}",
                    abs_path.display(),
                    io::Error::last_os_error()
                ));
            }
            let _lock_guard = FileHandleGuard(handle);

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
                        abs_path.display(),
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
                        abs_path.display()
                    ));
                }
                hasher.update(&buf[..read as usize]);
            }

            let actual: [u8; 32] = hasher.finalize().into();
            if actual != *expected {
                return Err(format!(
                    "opus.dll SHA-256 mismatch at {}: expected {}, got {}",
                    abs_path.display(),
                    hex::encode(expected),
                    hex::encode(actual)
                ));
            }

            // SAFETY: File is pinned by `_lock_guard` (read-only share) and its
            // SHA-256 digest matches the expected pin; absolute path loaded with
            // restricted search flags.
            let module = unsafe {
                LoadLibraryExW(
                    path_w.as_ptr(),
                    ptr::null_mut(),
                    LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32,
                )
            };
            if module.is_null() {
                return Err(format!(
                    "LoadLibraryExW({}): {}",
                    abs_path.display(),
                    io::Error::last_os_error()
                ));
            }

            let resolve_all = || -> Result<Self, String> {
                let create_p = resolve_proc(module, c"opus_encoder_create")?;
                let ctl_p = resolve_proc(module, c"opus_encoder_ctl")?;
                let encode_p = resolve_proc(module, c"opus_encode")?;
                let destroy_p = resolve_proc(module, c"opus_encoder_destroy")?;
                // SAFETY: Each symbol was resolved by exact C export name from
                // the SHA-256-verified `opus.dll` matching `opus.h` ABI.
                unsafe {
                    Ok(Self {
                        module,
                        create: mem::transmute::<FARPROC, OpusEncoderCreateFn>(create_p),
                        ctl: mem::transmute::<FARPROC, OpusEncoderCtlFn>(ctl_p),
                        encode: mem::transmute::<FARPROC, OpusEncodeFn>(encode_p),
                        destroy: mem::transmute::<FARPROC, OpusEncoderDestroyFn>(destroy_p),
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

    #[test]
    fn default_opus_dll_path_points_next_to_exe() {
        let path = default_opus_dll_path().expect("resolve default opus.dll path");
        assert_eq!(path.file_name().and_then(|n| n.to_str()), Some("opus.dll"));
    }
}
