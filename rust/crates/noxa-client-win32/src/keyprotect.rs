//! Windows DPAPI [`KeyProtector`] implementation (`client/keyprotect_windows.go`).

use noxa_client::{KeyProtectError, KeyProtector, NoopKeyProtector};
use zeroize::Zeroizing;

/// Windows DPAPI (`CryptProtectData` / `CryptUnprotectData`) key protector
/// bound to the current Windows user account (`CRYPTPROTECT_UI_FORBIDDEN`).
#[derive(Debug, Default, Clone, Copy)]
pub struct Win32KeyProtector;

impl KeyProtector for Win32KeyProtector {
    fn available(&self) -> bool {
        cfg!(target_os = "windows")
    }

    fn protection_name(&self) -> &str {
        NoopKeyProtector::WINDOWS_PROTECTION_NAME
    }

    fn protect(&self, plain: &[u8]) -> Result<Vec<u8>, KeyProtectError> {
        #[cfg(target_os = "windows")]
        {
            win32_impl::protect_bytes(plain)
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = plain;
            Err(KeyProtectError(
                "OS key protection is not available on this platform".to_owned(),
            ))
        }
    }

    fn unprotect(&self, blob: &[u8]) -> Result<Zeroizing<Vec<u8>>, KeyProtectError> {
        #[cfg(target_os = "windows")]
        {
            win32_impl::unprotect_bytes(blob)
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = blob;
            Err(KeyProtectError(
                "this identity is protected by Windows DPAPI and cannot be unlocked on this platform"
                    .to_owned(),
            ))
        }
    }
}

#[cfg(target_os = "windows")]
mod win32_impl {
    use std::io;
    use std::ptr;

    use noxa_client::KeyProtectError;
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Cryptography::{
        CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData,
    };
    use zeroize::Zeroizing;

    #[allow(unsafe_code)]
    pub(super) fn protect_bytes(plain: &[u8]) -> Result<Vec<u8>, KeyProtectError> {
        if plain.is_empty() {
            return Err(KeyProtectError("empty input".to_owned()));
        }
        let len = u32::try_from(plain.len())
            .map_err(|_| KeyProtectError("input is too large".to_owned()))?;
        let in_blob = CRYPT_INTEGER_BLOB {
            cbData: len,
            pbData: plain.as_ptr().cast_mut(),
        };
        let mut out_blob = CRYPT_INTEGER_BLOB {
            cbData: 0,
            pbData: ptr::null_mut(),
        };

        // SAFETY: `in_blob` points to valid immutable input bytes of length `len`
        // for the synchronous duration of `CryptProtectData` (Win32 does not mutate
        // `pDataIn->pbData`), and `out_blob` is a valid writable stack struct.
        let ok = unsafe {
            CryptProtectData(
                &in_blob,
                ptr::null(),
                ptr::null(),
                ptr::null_mut(),
                ptr::null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut out_blob,
            )
        };
        if ok == 0 {
            let err = io::Error::last_os_error();
            return Err(KeyProtectError(format!("CryptProtectData: {err}")));
        }

        // SAFETY: On success, DPAPI allocated `out_blob.cbData` bytes at
        // `out_blob.pbData` via `LocalAlloc`. We copy before calling `LocalFree`.
        let result = unsafe {
            let out = if out_blob.pbData.is_null() || out_blob.cbData == 0 {
                Vec::new()
            } else {
                std::slice::from_raw_parts(out_blob.pbData, out_blob.cbData as usize).to_vec()
            };
            if !out_blob.pbData.is_null() {
                LocalFree(out_blob.pbData.cast());
            }
            out
        };
        Ok(result)
    }

    #[allow(unsafe_code)]
    pub(super) fn unprotect_bytes(blob: &[u8]) -> Result<Zeroizing<Vec<u8>>, KeyProtectError> {
        if blob.is_empty() {
            return Err(KeyProtectError("empty input".to_owned()));
        }
        let len = u32::try_from(blob.len())
            .map_err(|_| KeyProtectError("input is too large".to_owned()))?;
        let in_blob = CRYPT_INTEGER_BLOB {
            cbData: len,
            pbData: blob.as_ptr().cast_mut(),
        };
        let mut out_blob = CRYPT_INTEGER_BLOB {
            cbData: 0,
            pbData: ptr::null_mut(),
        };

        // SAFETY: `in_blob` points to valid input bytes of length `len` for the
        // synchronous duration of `CryptUnprotectData`, and `out_blob` is a valid
        // writable stack struct.
        let ok = unsafe {
            CryptUnprotectData(
                &in_blob,
                ptr::null_mut(),
                ptr::null(),
                ptr::null_mut(),
                ptr::null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut out_blob,
            )
        };
        if ok == 0 {
            let err = io::Error::last_os_error();
            return Err(KeyProtectError(format!("CryptUnprotectData: {err}")));
        }

        // SAFETY: On success, DPAPI allocated `out_blob.cbData` plaintext bytes
        // at `out_blob.pbData` via `LocalAlloc`. We copy into a `Zeroizing<Vec<u8>>`,
        // volatile-zero the Win32 buffer in place via `zeroize::Zeroize`, and
        // release it with `LocalFree`.
        let result = unsafe {
            let mut out = Zeroizing::new(Vec::with_capacity(out_blob.cbData as usize));
            if !out_blob.pbData.is_null() && out_blob.cbData > 0 {
                let slice =
                    std::slice::from_raw_parts_mut(out_blob.pbData, out_blob.cbData as usize);
                out.extend_from_slice(slice);
                zeroize::Zeroize::zeroize(slice);
            }
            if !out_blob.pbData.is_null() {
                LocalFree(out_blob.pbData.cast());
            }
            out
        };
        Ok(result)
    }
}

#[cfg(all(test, target_os = "windows"))]
mod windows_tests {
    use super::*;

    #[test]
    fn dpapi_round_trip_and_error_handling() {
        let kp = Win32KeyProtector;
        assert!(kp.available());
        assert_eq!(
            kp.protection_name(),
            NoopKeyProtector::WINDOWS_PROTECTION_NAME
        );
        assert!(kp.protect(b"").is_err());
        assert!(kp.unprotect(b"").is_err());

        let secret = b"noXa-dpapi-roundtrip-secret-key-material-0123456789";
        let blob = kp.protect(secret).expect("CryptProtectData");
        assert_ne!(blob.as_slice(), secret);

        let recovered = kp.unprotect(&blob).expect("CryptUnprotectData");
        assert_eq!(recovered.as_slice(), secret);

        let mut corrupted = blob.clone();
        corrupted[0] ^= 0xFF;
        assert!(kp.unprotect(&corrupted).is_err());
    }
}
