//! Checks `noxa_gocompat_strings` against values that come from running Go.

use noxa_gocompat_strings::trim_space;

#[test]
fn trims_like_go() {
    assert_eq!(trim_space(b" \t\r\n a b \x0b\x0c"), b"a b");
    assert_eq!(trim_space("\u{a0}\u{2003}x\u{3000}\u{85}".as_bytes()), b"x");
    assert_eq!(trim_space(b" \xff \xc2"), b"\xff \xc2");
    assert_eq!(trim_space("\u{200b}".as_bytes()), "\u{200b}".as_bytes());
    assert_eq!(trim_space(b"   "), b"");
}
