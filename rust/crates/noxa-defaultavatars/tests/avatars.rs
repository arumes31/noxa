//! The tests of internal/defaultavatars/avatars_test.go. Go decodes every
//! picture; this reads the WebP header only.

use std::collections::HashSet;

use noxa_defaultavatars::{COUNT, get};

/// Width and height of a lossy WebP.
fn dimensions(raw: &[u8]) -> Option<(u16, u16)> {
    let lossy = raw.get(..4)? == b"RIFF"
        && raw.get(8..16)? == b"WEBPVP8 "
        && raw.get(23..26)? == [0x9d, 0x01, 0x2a];
    let side = |at: usize| Some(u16::from_le_bytes([*raw.get(at)?, *raw.get(at + 1)?]) & 0x3fff);
    lossy.then_some((side(26)?, side(28)?))
}

#[test]
fn portrait_pool() {
    assert_eq!(COUNT, 100);
    let folder = concat!(env!("CARGO_MANIFEST_DIR"), "/portraits");
    assert_eq!(std::fs::read_dir(folder).expect("folder").count(), 100);
    let mut seen = HashSet::new();
    let mut total = 0;
    for number in 1..=100 {
        let name = format!("{folder}/{number:03}.webp");
        let raw = std::fs::read(&name).expect("picture");
        assert!(raw.len() <= 64 * 1024, "{name} exceeds 64 KiB");
        total += raw.len();
        assert_eq!(dimensions(&raw), Some((256, 256)), "{name}");
        assert!(seen.insert(raw), "duplicate portrait: {name}");
    }
    assert!(
        total <= 2 * 1024 * 1024,
        "portrait pool exceeds 2 MiB: {total}"
    );
}

#[test]
fn identity_assignment_is_stable() {
    let want = std::fs::read(concat!(env!("CARGO_MANIFEST_DIR"), "/portraits/033.webp"));
    let want = want.expect("picture");
    for _ in 0..3 {
        assert!(get("user-uid") == Some(&want[..]), "v1 assignment changed");
    }
    assert!(get("").is_none());
    // Arbitrary identifiers select embedded images, never filesystem paths.
    for uid in ["../outside", "a/b", "identity-with-unicode-雪"] {
        assert!(dimensions(get(uid).expect("picture")).is_some());
    }
}
