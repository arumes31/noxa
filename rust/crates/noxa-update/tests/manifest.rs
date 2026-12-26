//! Limits of `noxa_update::manifest` that the recording cannot hold.

use noxa_update::manifest::{Error, MAX_SIZE, verify};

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
