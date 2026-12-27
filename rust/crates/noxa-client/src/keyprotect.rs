//! Platform key protection abstraction (port of `client/keyprotect_other.go`
//! and `client/keyprotect_windows.go`).
//!
//! Portable code stays 100% `unsafe`-free (`unsafe_code = "forbid"`). Callers
//! on Windows can inject a DPAPI implementation of [`KeyProtector`], while the
//! cross-platform default [`NoopKeyProtector`] mirrors `keyprotect_other.go`.

use std::fmt;
use std::sync::Arc;

use zeroize::Zeroizing;

/// Error returned by a [`KeyProtector`] implementation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyProtectError(pub String);

impl fmt::Display for KeyProtectError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for KeyProtectError {}

/// OS-level secret protection for private keys and saved login passwords.
pub trait KeyProtector: Send + Sync {
    /// Reports whether OS key protection is available on this host.
    fn available(&self) -> bool;

    /// Human-readable protection name shown in UI/error messages.
    fn protection_name(&self) -> &str;

    /// Protects `plain` for the current OS user.
    fn protect(&self, plain: &[u8]) -> Result<Vec<u8>, KeyProtectError>;

    /// Unprotects a blob previously produced by [`Self::protect`].
    fn unprotect(&self, blob: &[u8]) -> Result<Zeroizing<Vec<u8>>, KeyProtectError>;
}

/// Non-Windows fallback matching `client/keyprotect_other.go`.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopKeyProtector;

impl NoopKeyProtector {
    /// Protection display name on non-Windows hosts (`keyprotect_other.go`).
    pub const PROTECTION_NAME: &'static str = "Windows DPAPI";

    /// Protection display name on Windows hosts (`keyprotect_windows.go`).
    pub const WINDOWS_PROTECTION_NAME: &'static str = "Windows DPAPI (user account)";
}

impl KeyProtector for NoopKeyProtector {
    fn available(&self) -> bool {
        false
    }

    fn protection_name(&self) -> &str {
        Self::PROTECTION_NAME
    }

    fn protect(&self, _plain: &[u8]) -> Result<Vec<u8>, KeyProtectError> {
        Err(KeyProtectError(
            "OS key protection is not available on this platform".to_string(),
        ))
    }

    fn unprotect(&self, _blob: &[u8]) -> Result<Zeroizing<Vec<u8>>, KeyProtectError> {
        Err(KeyProtectError(
            "this identity is protected by Windows DPAPI and cannot be unlocked on this platform"
                .to_string(),
        ))
    }
}

/// Returns the default cross-platform key protector (`NoopKeyProtector`).
pub fn default_key_protector() -> Arc<dyn KeyProtector> {
    Arc::new(NoopKeyProtector)
}
