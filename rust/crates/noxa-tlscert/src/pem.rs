//! PEM as Go's `encoding/pem` reads and writes it: `Decode` step by step,
//! so a file Go loads is loaded here, and `EncodeToMemory` for a block
//! without headers.

use noxa_gocompat_base64::decode_std_strict;

const BEGIN: &[u8] = b"-----BEGIN ";
const END: &[u8] = b"\n-----END ";
const END_OF_LINE: &[u8] = b"-----";

fn find(data: &[u8], what: &[u8]) -> Option<usize> {
    data.windows(what.len()).position(|window| window == what)
}

/// The first line without its end and without spaces and tabs at its end,
/// the rest, and how many bytes the line took.
fn get_line(data: &[u8]) -> (&[u8], &[u8], usize) {
    let (mut end, next) = match data.iter().position(|&byte| byte == b'\n') {
        Some(at) => (at, at + 1),
        None => (data.len(), data.len()),
    };
    if next > end && end > 0 && data[end - 1] == b'\r' {
        end -= 1;
    }
    let mut line = &data[..end];
    while let [head @ .., b' ' | b'\t'] = line {
        line = head;
    }
    (line, &data[next..], next)
}

/// A PEM block: its type and its bytes.
type Block = (String, Vec<u8>);

/// The next PEM block of `data` and what follows it: Go's `pem.Decode`.
/// A block that cannot be read is skipped.
fn decode(data: &[u8]) -> Option<(Block, &[u8])> {
    let mut rest = data;
    // Go counts with signed integers that go below zero on the way.
    let mut end_trailer_index: isize = 0;
    loop {
        let start = usize::try_from(end_trailer_index).ok()?;
        rest = rest.get(start..)?;

        let mut end_index = find(rest, END)? as isize;
        end_trailer_index = end_index + END.len() as isize;
        let before = &rest[..end_index as usize];
        let Some(begin_index) = before
            .windows(BEGIN.len())
            .rposition(|window| window == BEGIN)
        else {
            continue;
        };
        if begin_index > 0 && rest[begin_index - 1] != b'\n' {
            continue;
        }
        let skip = begin_index + BEGIN.len();
        rest = &rest[skip..];
        end_index -= skip as isize;
        end_trailer_index -= skip as isize;

        let (type_line, after, consumed) = get_line(rest);
        rest = after;
        end_index -= consumed as isize;
        end_trailer_index -= consumed as isize;
        let Some(kind) = type_line.strip_suffix(END_OF_LINE) else {
            continue;
        };

        let mut headers = false;
        loop {
            if rest.is_empty() {
                return None;
            }
            let (line, next, consumed) = get_line(rest);
            if !line.contains(&b':') {
                break;
            }
            headers = true;
            rest = next;
            end_index -= consumed as isize;
            end_trailer_index -= consumed as isize;
        }
        if headers && end_index < 0 {
            continue;
        }

        let Some(end_trailer) = usize::try_from(end_trailer_index)
            .ok()
            .and_then(|at| rest.get(at..))
        else {
            continue;
        };
        let end_trailer_len = kind.len() + END_OF_LINE.len();
        if end_trailer.len() < end_trailer_len {
            continue;
        }
        let (end_trailer, rest_of_end_line) = end_trailer.split_at(end_trailer_len);
        if !end_trailer.starts_with(kind) || !end_trailer.ends_with(END_OF_LINE) {
            continue;
        }
        if !get_line(rest_of_end_line).0.is_empty() {
            continue;
        }

        let mut bytes = Vec::new();
        if end_index > 0 {
            let base64: Vec<u8> = rest[..end_index as usize]
                .iter()
                .copied()
                .filter(|&byte| byte != b' ' && byte != b'\t')
                .collect();
            // shortcut: Go decodes without the strict check, so it takes a
            // last character with unused bits set and this does not. Add a
            // decoder without the check to noxa-gocompat-base64 if such a
            // file turns up.
            match decode_std_strict(&base64) {
                Ok(decoded) => bytes = decoded,
                Err(_) => continue,
            }
        }
        let after = usize::try_from(end_index + END.len() as isize - 1).ok()?;
        let (_, rest, _) = get_line(rest.get(after..)?);
        return Some(((String::from_utf8_lossy(kind).into_owned(), bytes), rest));
    }
}

/// Every PEM block of a file, its type and its bytes.
pub(crate) fn blocks(mut data: &[u8]) -> Vec<Block> {
    let mut out = Vec::new();
    while let Some((block, rest)) = decode(data) {
        out.push(block);
        data = rest;
    }
    out
}

/// One PEM block as Go's `pem.EncodeToMemory` writes it: base64 with
/// padding in lines of 64 characters.
pub(crate) fn encode(kind: &str, der: &[u8]) -> Vec<u8> {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut base64 = Vec::with_capacity(der.len().div_ceil(3) * 4);
    for chunk in der.chunks(3) {
        let bits = chunk
            .iter()
            .fold(0u32, |bits, &byte| bits << 8 | u32::from(byte))
            << (8 * (3 - chunk.len()));
        for at in 0..4 {
            base64.push(if at <= chunk.len() {
                ALPHABET[(bits >> (18 - 6 * at) & 63) as usize]
            } else {
                b'='
            });
        }
    }
    let mut out = format!("-----BEGIN {kind}-----\n").into_bytes();
    for line in base64.chunks(64) {
        out.extend_from_slice(line);
        out.push(b'\n');
    }
    out.extend_from_slice(format!("-----END {kind}-----\n").as_bytes());
    out
}
