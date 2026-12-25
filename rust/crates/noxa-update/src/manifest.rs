//! Authenticates the signed release manifest consumed by the desktop updater
//! and produced by the release pipeline. Port of `internal/updatemanifest`;
//! error texts are part of the contract and match the Go original.

use std::fmt;

use ed25519_dalek::{Signature, Verifier, VerifyingKey};
use noxa_gocompat::{
    base64::{CorruptInputError, decode_std_strict},
    strconv::quote,
    strings::trim_space,
};

/// Bounds in-memory processing of a release manifest.
pub const MAX_SIZE: usize = 1 << 20;

/// Identifies the signed release version in a manifest.
pub const VERSION_PREFIX: &str = "# noxa-version: ";

const PUBLIC_KEY_SIZE: usize = 32;
const SIGNATURE_SIZE: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    ManifestSize,
    ExpectedVersionRequired,
    NoTrustedKey,
    KeyEncoding(CorruptInputError),
    KeyLength,
    SignatureEncoding(CorruptInputError),
    SignatureLength,
    Untrusted,
    VersionNotFirst,
    NoVersion,
    EmptyVersion,
    VersionMismatch { got: Vec<u8>, expected: String },
    MultipleVersions,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ManifestSize => {
                write!(f, "manifest size must be between 1 and {MAX_SIZE} bytes")
            }
            Self::ExpectedVersionRequired => f.write_str("expected release version is required"),
            Self::NoTrustedKey => f.write_str("no trusted update signing key is configured"),
            Self::KeyEncoding(e) => write!(f, "decode trusted update signing key: {e}"),
            Self::KeyLength => f.write_str("invalid trusted update signing key length"),
            Self::SignatureEncoding(e) => write!(f, "decode update signature: {e}"),
            Self::SignatureLength => f.write_str("invalid update signature length"),
            Self::Untrusted => f.write_str("update manifest signature is not trusted"),
            Self::VersionNotFirst => {
                f.write_str("signed manifest release version must be the first line")
            }
            Self::NoVersion => f.write_str("signed manifest has no release version"),
            Self::EmptyVersion => f.write_str("signed manifest release version is empty"),
            Self::VersionMismatch { got, expected } => write!(
                f,
                "signed manifest version {} does not match release {}",
                quote(got),
                quote(expected.as_bytes())
            ),
            Self::MultipleVersions => {
                f.write_str("signed manifest contains multiple release versions")
            }
        }
    }
}

impl std::error::Error for Error {}

/// Authenticates a detached, base64-encoded Ed25519 signature with one of
/// `encoded_public_keys` and binds the manifest to `expected_version`.
pub fn verify(
    manifest: &[u8],
    signature: &[u8],
    encoded_public_keys: &str,
    expected_version: &str,
) -> Result<(), Error> {
    if manifest.is_empty() || manifest.len() > MAX_SIZE {
        return Err(Error::ManifestSize);
    }
    if expected_version.trim().is_empty() {
        return Err(Error::ExpectedVersionRequired);
    }
    let keys = parse_public_keys(encoded_public_keys)?;
    let signature = Signature::from_bytes(&decode_signature(signature)?);
    // A key that is not a curve point verifies nothing, as in Go.
    let trusted = keys.iter().any(|key| {
        VerifyingKey::from_bytes(key).is_ok_and(|key| key.verify(manifest, &signature).is_ok())
    });
    if !trusted {
        return Err(Error::Untrusted);
    }
    verify_version(manifest, expected_version)
}

/// Decodes the comma-separated, base64-encoded Ed25519 public keys configured
/// for update verification.
pub fn parse_public_keys(encoded_public_keys: &str) -> Result<Vec<[u8; PUBLIC_KEY_SIZE]>, Error> {
    if encoded_public_keys.trim().is_empty() {
        return Err(Error::NoTrustedKey);
    }
    encoded_public_keys
        .split(',')
        .map(|encoded| {
            decode_std_strict(encoded.trim().as_bytes())
                .map_err(Error::KeyEncoding)?
                .try_into()
                .map_err(|_| Error::KeyLength)
        })
        .collect()
}

/// Decodes one base64-encoded Ed25519 signature.
pub fn decode_signature(signature: &[u8]) -> Result<[u8; SIGNATURE_SIZE], Error> {
    decode_std_strict(trim_space(signature))
        .map_err(Error::SignatureEncoding)?
        .try_into()
        .map_err(|_| Error::SignatureLength)
}

fn version_line(line: &[u8]) -> Option<&[u8]> {
    line.strip_suffix(b"\r")
        .unwrap_or(line)
        .strip_prefix(VERSION_PREFIX.as_bytes())
}

/// Binds a manifest to its expected release version. It requires exactly one
/// non-empty version header as the first line, so producers and consumers
/// share the same release-version contract.
pub fn verify_version(manifest: &[u8], expected_version: &str) -> Result<(), Error> {
    if expected_version.trim().is_empty() {
        return Err(Error::ExpectedVersionRequired);
    }
    let mut lines = manifest.split(|&b| b == b'\n');
    let first = lines.next().unwrap_or_default();
    let repeated = lines.any(|line| version_line(line).is_some());
    let Some(got) = version_line(first) else {
        return Err(if repeated {
            Error::VersionNotFirst
        } else {
            Error::NoVersion
        });
    };
    let got = trim_space(got);
    if got.is_empty() {
        return Err(Error::EmptyVersion);
    }
    if got != expected_version.as_bytes() {
        return Err(Error::VersionMismatch {
            got: got.to_vec(),
            expected: expected_version.to_owned(),
        });
    }
    if repeated {
        return Err(Error::MultipleVersions);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    // The recorded cases in rust/updatemanifest-rs cover the rest; a manifest
    // over the limit is too large to keep in the recording.
    #[test]
    fn rejects_manifests_outside_the_size_limit() {
        for manifest in [vec![], vec![b'a'; MAX_SIZE + 1]] {
            let err = verify(&manifest, b"", "", "v1").unwrap_err();
            assert_eq!(
                err.to_string(),
                "manifest size must be between 1 and 1048576 bytes"
            );
        }
        assert_eq!(
            verify(&vec![b'a'; MAX_SIZE], b"", "", "v1"),
            Err(Error::NoTrustedKey)
        );
    }
}
