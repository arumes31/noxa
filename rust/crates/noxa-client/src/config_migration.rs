//! Legacy profile migration (port of `client/config_migration.go`).

use std::fs;
use std::io;
use std::path::Path;

/// Moves the complete legacy `voicx` profile directory to `noxa` before any
/// startup code opens settings, identities, trust pins, or logs. An existing
/// `noxa` profile wins. Non-directory entries at either path fail closed.
pub fn migrate_legacy_config(base: &Path) -> io::Result<()> {
    let destination = base.join("noxa");
    match fs::metadata(&destination) {
        Ok(meta) => {
            if !meta.is_dir() {
                return Err(io::Error::other(format!(
                    "profile is not a directory: {}",
                    destination.display()
                )));
            }
            return Ok(());
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(err),
    }

    let legacy = base.join("voicx");
    let meta = match fs::metadata(&legacy) {
        Ok(meta) => meta,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err),
    };
    if !meta.is_dir() {
        return Err(io::Error::other(format!(
            "legacy profile is not a directory: {}",
            legacy.display()
        )));
    }
    fs::rename(&legacy, &destination)
}
