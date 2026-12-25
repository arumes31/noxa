//! Adapter between the rust-anything bridge and `noxa_update::manifest`.
//! The port itself lives in `rust/crates/noxa-update`.
//!
//! The bridge carries Go strings as JSON, so an expected version or key list
//! with invalid UTF-8 cannot be recorded. The Rust API takes `&str` there.

#![forbid(unsafe_code)]

use noxa_update::manifest;

/// The bridge passes a Go `[]byte` as a list of integers.
fn bytes(values: Vec<i64>) -> Vec<u8> {
    values.into_iter().map(|v| v as u8).collect()
}

/// Port of `Verify` (`internal/updatemanifest/manifest.go:22`).
pub fn verify(
    manifest: Vec<i64>,
    signature: Vec<i64>,
    encoded_public_keys: String,
    expected_version: String,
) -> Result<(), String> {
    manifest::verify(
        &bytes(manifest),
        &bytes(signature),
        &encoded_public_keys,
        &expected_version,
    )
    .map_err(|e| e.to_string())
}

/// Port of `DecodeSignature` (`internal/updatemanifest/manifest.go:69`).
pub fn decode_signature(signature: Vec<i64>) -> Result<Vec<i64>, String> {
    manifest::decode_signature(&bytes(signature))
        .map(|sig| sig.into_iter().map(i64::from).collect())
        .map_err(|e| e.to_string())
}

/// Port of `VerifyVersion` (`internal/updatemanifest/manifest.go:83`).
pub fn verify_version(manifest: Vec<i64>, expected_version: String) -> Result<(), String> {
    manifest::verify_version(&bytes(manifest), &expected_version).map_err(|e| e.to_string())
}
