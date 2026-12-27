//! Signed release manifest verification and SHA-256 checksum validation
//! (port of manifest/checksum helpers in `client/updater.go`, backed by
//! `noxa-update`).

use std::io::Read;

use cap_std::fs::Dir;
use sha2::{Digest, Sha256};

use crate::Error;

/// Maximum signed manifest size (1 MiB, matching `updatemanifest.MaxSize`).
pub const MAX_MANIFEST_SIZE: usize = noxa_update::manifest::MAX_SIZE;

/// Maximum detached signature size (16 KiB).
pub const MAX_SIGNATURE_SIZE: usize = 16 << 10;

/// Authenticates a signed manifest against `encoded_public_keys` and binds it
/// to `expected_version` via `noxa_update::manifest::verify`.
pub fn verify_signed_manifest(
    manifest: &[u8],
    signature: &[u8],
    encoded_public_keys: &str,
    expected_version: &str,
) -> Result<(), Error> {
    noxa_update::manifest::verify(manifest, signature, encoded_public_keys, expected_version)?;
    Ok(())
}

/// Returns the SHA-256 hex digest listed for `asset_name` in `checksums_text`
/// (`"<hex>  <name>"` per line), or `None` if absent.
#[must_use]
pub fn manifest_checksum<'a>(checksums_text: &'a str, asset_name: &str) -> Option<&'a str> {
    for line in checksums_text.split('\n') {
        let mut fields = line.split_whitespace();
        let (Some(sum), Some(name), None) = (fields.next(), fields.next(), fields.next()) else {
            continue;
        };
        if name == asset_name {
            return Some(sum);
        }
    }
    None
}

/// Decodes the 32-byte SHA-256 digest listed for `asset_name` in `checksums_text`.
pub fn decode_manifest_checksum(checksums_text: &str, asset_name: &str) -> Result<[u8; 32], Error> {
    let hex_str = manifest_checksum(checksums_text, asset_name)
        .ok_or_else(|| Error::msg(format!("no checksum found for {asset_name}")))?;
    let bytes =
        hex::decode(hex_str).map_err(|_| Error::msg("invalid checksum in signed manifest"))?;
    let arr: [u8; 32] = bytes
        .try_into()
        .map_err(|_| Error::msg("invalid checksum in signed manifest"))?;
    Ok(arr)
}

/// Verifies that the file `file_name` inside `root` matches the SHA-256 line
/// for `asset_name` in `checksums_text`, returning the verified 32-byte digest.
pub fn verify_checksum(
    root: &Dir,
    file_name: &str,
    checksums_text: &str,
    asset_name: &str,
) -> Result<[u8; 32], Error> {
    let want = manifest_checksum(checksums_text, asset_name)
        .ok_or_else(|| Error::msg(format!("no checksum found for {asset_name}")))?;
    let mut file = root
        .open(file_name)
        .map_err(|e| Error::msg(format!("open update for checksum: {e}")))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|e| Error::msg(format!("hash update: {e}")))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let digest: [u8; 32] = hasher.finalize().into();
    let got = hex::encode(digest);
    if !got.eq_ignore_ascii_case(want) {
        return Err(Error::msg(format!(
            "checksum mismatch: got {got}, want {want}"
        )));
    }
    Ok(digest)
}

/// Verifies an in-memory byte slice against the SHA-256 entry for `asset_name`.
pub fn verify_checksum_bytes(
    bytes: &[u8],
    checksums_text: &str,
    asset_name: &str,
) -> Result<[u8; 32], Error> {
    let want = manifest_checksum(checksums_text, asset_name)
        .ok_or_else(|| Error::msg(format!("no checksum found for {asset_name}")))?;
    let digest: [u8; 32] = Sha256::digest(bytes).into();
    let got = hex::encode(digest);
    if !got.eq_ignore_ascii_case(want) {
        return Err(Error::msg(format!(
            "checksum mismatch: got {got}, want {want}"
        )));
    }
    Ok(digest)
}
