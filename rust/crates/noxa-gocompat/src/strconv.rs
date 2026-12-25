//! `strconv`.

use std::fmt::Write;

use crate::isprint_table::PRINT_RANGES;

/// `strconv.IsPrint`: letters, marks, numbers, punctuation, symbols and the
/// ASCII space. The table above U+00FF is generated from Go, so it follows
/// Go's Unicode version.
pub fn is_print(c: char) -> bool {
    match c as u32 {
        0x20..=0x7e => true,
        0xad => false,
        0xa1..=0xff => true,
        0..=0xff => false,
        c => PRINT_RANGES
            .binary_search_by(|&(lo, hi)| {
                if c < lo {
                    std::cmp::Ordering::Greater
                } else if c > hi {
                    std::cmp::Ordering::Less
                } else {
                    std::cmp::Ordering::Equal
                }
            })
            .is_ok(),
    }
}

/// `strconv.Quote`, which is what `%q` prints for a string.
pub fn quote(s: &[u8]) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for chunk in s.utf8_chunks() {
        for c in chunk.valid().chars() {
            match c {
                '"' | '\\' => out.extend(['\\', c]),
                c if is_print(c) => out.push(c),
                '\x07' => out.push_str("\\a"),
                '\x08' => out.push_str("\\b"),
                '\x0c' => out.push_str("\\f"),
                '\n' => out.push_str("\\n"),
                '\r' => out.push_str("\\r"),
                '\t' => out.push_str("\\t"),
                '\x0b' => out.push_str("\\v"),
                c if c < ' ' || c == '\x7f' => write!(out, "\\x{:02x}", c as u32).unwrap(),
                c if (c as u32) < 0x10000 => write!(out, "\\u{:04x}", c as u32).unwrap(),
                c => write!(out, "\\U{:08x}", c as u32).unwrap(),
            }
        }
        for b in chunk.invalid() {
            write!(out, "\\x{b:02x}").unwrap();
        }
    }
    out.push('"');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
