//! Checks `noxa_gocompat_strconv` against values that come from running Go.

use noxa_gocompat_strconv::quote;

#[test]
fn quotes_like_go() {
    // Expected values come from Go 1.27.5.
    assert_eq!(quote(b"v1.2.3"), r#""v1.2.3""#);
    assert_eq!(quote(b"a\"b\\c"), r#""a\"b\\c""#);
    assert_eq!(quote(b"\x00\x07\t\x7f"), r#""\x00\a\t\x7f""#);
    assert_eq!(
        quote("é\u{a0}\u{ad}☺\u{200b}".as_bytes()),
        "\"é\\u00a0\\u00ad☺\\u200b\""
    );
    assert_eq!(quote(b"\xff\xe2\x82"), r#""\xff\xe2\x82""#);
    assert_eq!(quote("😀\u{e0001}".as_bytes()), "\"😀\\U000e0001\"");
    // Assigned in Unicode 17, which Go 1.27 knows.
    assert_eq!(quote("\u{1faea}".as_bytes()), "\"\u{1faea}\"");
}
