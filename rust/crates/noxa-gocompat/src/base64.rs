//! `encoding/base64`.

use std::fmt;

/// Go's `base64.CorruptInputError`: the offset of the first bad input byte.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CorruptInputError(pub usize);

impl fmt::Display for CorruptInputError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "illegal base64 data at input byte {}", self.0)
    }
}

impl std::error::Error for CorruptInputError {}

fn sextet(c: u8) -> Option<u8> {
    match c {
        b'A'..=b'Z' => Some(c - b'A'),
        b'a'..=b'z' => Some(c - b'a' + 26),
        b'0'..=b'9' => Some(c - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    }
}

fn skip_newlines(src: &[u8], mut si: usize) -> usize {
    while si < src.len() && (src[si] == b'\n' || src[si] == b'\r') {
        si += 1;
    }
    si
}

/// `base64.StdEncoding.Strict().DecodeString`. Like Go it skips `\r` and `\n`
/// anywhere, requires padding and rejects non-zero trailing bits. The error
/// offsets follow Go's `decodeQuantum`.
pub fn decode_std_strict(src: &[u8]) -> Result<Vec<u8>, CorruptInputError> {
    let mut out = Vec::with_capacity(src.len() / 4 * 3);
    let mut si = 0;
    while si < src.len() {
        let mut quantum = [0u8; 4];
        let mut len = 4;
        let mut trailing = None;
        let mut j = 0;
        while j < 4 {
            if si == src.len() {
                if j == 0 {
                    return Ok(out);
                }
                return Err(CorruptInputError(si - j));
            }
            let c = src[si];
            si += 1;
            if let Some(v) = sextet(c) {
                quantum[j] = v;
                j += 1;
                continue;
            }
            if c == b'\n' || c == b'\r' {
                continue;
            }
            if c != b'=' || j < 2 {
                return Err(CorruptInputError(si - 1));
            }
            if j == 2 {
                si = skip_newlines(src, si);
                if si == src.len() {
                    return Err(CorruptInputError(src.len()));
                }
                if src[si] != b'=' {
                    return Err(CorruptInputError(si - 1));
                }
                si += 1;
            }
            si = skip_newlines(src, si);
            if si < src.len() {
                trailing = Some(CorruptInputError(si));
            }
            len = j;
            break;
        }
        let val = u32::from(quantum[0]) << 18
            | u32::from(quantum[1]) << 12
            | u32::from(quantum[2]) << 6
            | u32::from(quantum[3]);
        let [_, b0, b1, b2] = val.to_be_bytes();
        match len {
            4 => out.extend([b0, b1, b2]),
            3 => {
                if b2 != 0 {
                    return Err(CorruptInputError(si - 1));
                }
                out.extend([b0, b1]);
            }
            _ => {
                if b1 != 0 || b2 != 0 {
                    return Err(CorruptInputError(si - 2));
                }
                out.push(b0);
            }
        }
        if let Some(err) = trailing {
            return Err(err);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_like_go() {
        // Expected values come from Go 1.27.5.
        assert_eq!(decode_std_strict(b"").unwrap(), b"");
        assert_eq!(decode_std_strict(b"Zm9vYg==").unwrap(), b"foob");
        assert_eq!(decode_std_strict(b"Zm9v\r\nYmE=\n").unwrap(), b"fooba");
        assert_eq!(decode_std_strict(b"Zm9vYg"), Err(CorruptInputError(4)));
        assert_eq!(decode_std_strict(b"Zm9vYh=="), Err(CorruptInputError(6)));
        assert_eq!(decode_std_strict(b"Zm9vYmF="), Err(CorruptInputError(7)));
        assert_eq!(decode_std_strict(b"Zm9v!"), Err(CorruptInputError(4)));
        assert_eq!(decode_std_strict(b"Zg==Zg=="), Err(CorruptInputError(4)));
        assert_eq!(decode_std_strict(b"Zg=x"), Err(CorruptInputError(2)));
        assert_eq!(decode_std_strict(b"Z"), Err(CorruptInputError(0)));
    }
}
