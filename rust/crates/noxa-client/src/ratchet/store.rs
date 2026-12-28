//! Platform-aware durable ratchet store opening (port of
//! `client/ratchet_store.go`, `client/ratchet_store_windows.go`, and
//! `client/ratchet_store_other.go`).

use std::path::Path;
use std::sync::Arc;

use noxa_e2ee_durable::{self as durable, Error, Handle, Namespace, Protection};

use crate::keyprotect::KeyProtector;

/// Reports whether OS user-bound key protection (DPAPI on Windows) is
/// mandatory before opening a durable ratchet store.
#[must_use]
pub const fn key_protection_required() -> bool {
    #[cfg(target_os = "windows")]
    {
        true
    }
    #[cfg(not(target_os = "windows"))]
    {
        false
    }
}

/// Opens (or reuses within this process) the durable ratchet store for
/// `(dir, namespace)` using OS key protection when available, failing closed on
/// Windows when OS protection is unavailable, and falling back to
/// identity-derived local protection on non-Windows platforms.
pub fn open_durable_ratchets(
    dir: &Path,
    namespace: Namespace,
    identity_secret: &[u8],
    protector: Arc<dyn KeyProtector>,
) -> Result<Handle, Error> {
    open_durable_ratchets_with_policy(
        dir,
        namespace,
        identity_secret,
        protector,
        key_protection_required(),
    )
}

/// Same as [`open_durable_ratchets`] with an explicit `require_os_protection`
/// policy (used by cross-platform tests to verify Windows fail-closed behavior).
pub fn open_durable_ratchets_with_policy(
    dir: &Path,
    namespace: Namespace,
    identity_secret: &[u8],
    protector: Arc<dyn KeyProtector>,
    require_os_protection: bool,
) -> Result<Handle, Error> {
    let protection = if protector.available() {
        let seal_p = Arc::clone(&protector);
        let open_p = protector;
        Protection::new(
            move |plain| {
                seal_p
                    .protect(plain)
                    .map_err(|e| Error::Backend(e.to_string()))
            },
            move |blob| {
                let plain = open_p
                    .unprotect(blob)
                    .map_err(|e| Error::Backend(e.to_string()))?;
                Ok(plain.to_vec())
            },
        )
    } else if require_os_protection {
        return Err(Error::Unavailable);
    } else {
        durable::identity_protection(identity_secret)
    };
    durable::open_shared(dir, namespace, protection)
}
