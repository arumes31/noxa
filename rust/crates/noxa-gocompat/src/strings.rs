//! `strings`.

/// The first character of `s`, when `s` starts with valid UTF-8.
fn first_char(s: &[u8]) -> Option<char> {
    (1..=s.len().min(4)).find_map(|n| std::str::from_utf8(&s[..n]).ok()?.chars().next())
}

/// The last character of `s`, when `s` ends with valid UTF-8.
fn last_char(s: &[u8]) -> Option<char> {
    (1..=s.len().min(4)).find_map(|n| std::str::from_utf8(&s[s.len() - n..]).ok()?.chars().next())
}

/// `strings.TrimSpace`. Go's `unicode.IsSpace` and Rust's `char::is_whitespace`
/// are the same set. Invalid UTF-8 is not space, as in Go.
pub fn trim_space(mut s: &[u8]) -> &[u8] {
    while let Some(c) = first_char(s).filter(|c| c.is_whitespace()) {
        s = &s[c.len_utf8()..];
    }
    while let Some(c) = last_char(s).filter(|c| c.is_whitespace()) {
        s = &s[..s.len() - c.len_utf8()];
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trims_like_go() {
        assert_eq!(trim_space(b" \t\r\n a b \x0b\x0c"), b"a b");
        assert_eq!(trim_space("\u{a0}\u{2003}x\u{3000}\u{85}".as_bytes()), b"x");
        assert_eq!(trim_space(b" \xff \xc2"), b"\xff \xc2");
        assert_eq!(trim_space("\u{200b}".as_bytes()), "\u{200b}".as_bytes());
        assert_eq!(trim_space(b"   "), b"");
    }
}
