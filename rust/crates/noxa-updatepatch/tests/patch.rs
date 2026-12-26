//! The tests of internal/updatepatch/patch_test.go.

use noxa_updatepatch::{Error, apply, create};

/// 3 MiB that do not compress on their own.
fn random_file() -> Vec<u8> {
    let mut state = 1u64;
    let mut out = Vec::with_capacity(3 << 20);
    while out.len() < 3 << 20 {
        state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        out.extend((z ^ (z >> 31)).to_le_bytes());
    }
    out
}

fn changed(old: &[u8]) -> Vec<u8> {
    let mut new = old.to_vec();
    let change = b"a small change in the middle";
    new[1 << 20..(1 << 20) + change.len()].copy_from_slice(change);
    new.extend(b"appended tail");
    new
}

#[test]
fn round_trip_is_small_and_exact() {
    let old = random_file();
    let new = changed(&old);

    let patch = create(&old, &new).expect("create");
    // The file is incompressible on its own, so a small patch proves the
    // old file was used as history.
    assert!(patch.len() <= 64 << 10, "patch is {} bytes", patch.len());
    let got = apply(&old, &patch[..], new.len() as i64).expect("apply");
    assert!(got == new, "patched output differs from the new file");
    assert_eq!(create(&old, &new).expect("create"), patch);
}

#[test]
fn apply_rejects_bad_input() {
    let old = random_file();
    let new = changed(&old);
    let patch = create(&old, &new).expect("create");

    assert!(matches!(apply(&old, &patch[..], -1), Err(Error::Limit)));

    // Go's test changes the first byte. libzstd's patch does not copy the
    // first bytes of the old file, so change one it has to copy.
    let mut wrong_base = old.clone();
    wrong_base[2 << 20] ^= 0xff;
    match apply(&wrong_base, &patch[..], new.len() as i64) {
        Ok(got) => assert!(got != new, "patch applied cleanly to the wrong base"),
        Err(error) => assert!(error.to_string().starts_with("apply patch: ")),
    }

    let mut corrupt = patch.clone();
    let middle = corrupt.len() / 2;
    corrupt[middle] ^= 0xff;
    match apply(&old, &corrupt[..], new.len() as i64) {
        Ok(got) => assert!(got != new, "corrupt patch reproduced the new file"),
        Err(error) => assert!(error.to_string().starts_with("apply patch: ")),
    }
}
