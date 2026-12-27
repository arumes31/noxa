//! PEM public-key decoding, small-order filtering, and key-claim verification
//! (port of `internal/devicetrust/keys.go`).

use std::fmt;

use base64::Engine as _;
use base64::alphabet::STANDARD;
use base64::engine::general_purpose::{GeneralPurpose, PAD};
use curve25519_dalek::edwards::CompressedEdwardsY;
use noxa_gocompat_ed25519::{SIGNATURE_SIZE, verify};
use noxa_gocompat_strconv::quote;
use noxa_netproto::device_key_claim_transcript;

/// Go's `encoding/pem.Decode` uses `base64.StdEncoding` (trailing bits ignored).
const GO_PEM_BASE64: GeneralPurpose =
    GeneralPurpose::new(&STANDARD, PAD.with_decode_allow_trailing_bits(true));

const BEGIN: &[u8] = b"-----BEGIN ";
const END: &[u8] = b"\n-----END ";
const END_OF_LINE: &[u8] = b"-----";

/// Errors returned by [`load_public_key`], with Go's exact messages.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyError {
    DecodePem,
    UnexpectedBlockType(String),
    InvalidLength(usize),
    SmallOrder,
}

impl fmt::Display for KeyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::DecodePem => f.write_str("failed to decode public key PEM block"),
            Self::UnexpectedBlockType(kind) => write!(
                f,
                "unexpected PEM block type {}, want \"PUBLIC KEY\"",
                quote(kind.as_bytes())
            ),
            Self::InvalidLength(got) => {
                write!(f, "invalid ed25519 public key length: got {got}, want 32")
            }
            Self::SmallOrder => f.write_str("invalid ed25519 public key: small-order point"),
        }
    }
}

impl std::error::Error for KeyError {}

/// Parses a PEM-encoded Ed25519 public key and returns the raw 32-byte key.
pub fn load_public_key(public_key_pem: &str) -> Result<[u8; 32], KeyError> {
    let (block_type, bytes) = pem_decode(public_key_pem.as_bytes()).ok_or(KeyError::DecodePem)?;
    if block_type != "PUBLIC KEY" {
        return Err(KeyError::UnexpectedBlockType(block_type));
    }
    let raw: [u8; 32] = bytes
        .try_into()
        .map_err(|v: Vec<u8>| KeyError::InvalidLength(v.len()))?;
    if small_order_public_key(&raw) {
        return Err(KeyError::SmallOrder);
    }
    Ok(raw)
}

/// Reports whether `claim` is the signature of the Ed25519 key `ed25519_public`
/// over `device_key_claim_transcript(reference, ed25519_public, x25519_public)`.
#[must_use]
pub fn verify_key_claim(
    reference: &str,
    ed25519_public: &str,
    x25519_public: &str,
    claim: &[u8],
) -> bool {
    let Ok(key) = load_public_key(ed25519_public) else {
        return false;
    };
    claim.len() == SIGNATURE_SIZE
        && verify(
            &key,
            &device_key_claim_transcript(reference, ed25519_public, x25519_public),
            claim,
        )
}

/// Reports a key in the small torsion subgroup (such as the identity encoding
/// `01 00..00`). Encodings that are not curve points are left to `verify`,
/// which rejects them.
fn small_order_public_key(raw: &[u8; 32]) -> bool {
    CompressedEdwardsY(*raw)
        .decompress()
        .is_some_and(|p| p.is_small_order())
}

fn find(data: &[u8], what: &[u8]) -> Option<usize> {
    data.windows(what.len()).position(|w| w == what)
}

fn get_line(data: &[u8]) -> (&[u8], &[u8], usize) {
    let (mut end, next) = match data.iter().position(|&b| b == b'\n') {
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

/// Decodes the first valid PEM block in `data`, matching Go's `encoding/pem.Decode`.
fn pem_decode(data: &[u8]) -> Option<(String, Vec<u8>)> {
    let mut rest = data;
    let mut end_trailer_index: isize = 0;
    loop {
        let start = usize::try_from(end_trailer_index).unwrap_or(0);
        rest = rest.get(start..)?;

        let mut end_index = find(rest, END)? as isize;
        end_trailer_index = end_index + END.len() as isize;
        let before = &rest[..end_index as usize];
        let Some(begin_index) = before.windows(BEGIN.len()).rposition(|w| w == BEGIN) else {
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
        if headers {
            // RFC 1421 / Go encoding/pem requires an empty line after headers.
            let (line, next, consumed) = get_line(rest);
            if !line.is_empty() {
                continue;
            }
            rest = next;
            end_index -= consumed as isize;
            end_trailer_index -= consumed as isize;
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
            let b64: Vec<u8> = rest[..end_index as usize]
                .iter()
                .copied()
                .filter(|&b| !matches!(b, b' ' | b'\t' | b'\r' | b'\n'))
                .collect();
            match GO_PEM_BASE64.decode(&b64) {
                Ok(decoded) => bytes = decoded,
                Err(_) => continue,
            }
        }
        return Some((String::from_utf8_lossy(kind).into_owned(), bytes));
    }
}

#[cfg(test)]
mod tests {
    use ed25519_dalek::SigningKey;

    use super::*;

    fn valid_key_b64() -> ([u8; 32], String) {
        let sk = SigningKey::from_bytes(&[7u8; 32]);
        let pk = sk.verifying_key().to_bytes();
        (pk, GO_PEM_BASE64.encode(pk))
    }

    #[test]
    fn pem_headers_require_blank_line() {
        let (pk, b64) = valid_key_b64();
        let with_blank =
            format!("-----BEGIN PUBLIC KEY-----\nFoo: bar\n\n{b64}\n-----END PUBLIC KEY-----\n");
        assert_eq!(load_public_key(&with_blank), Ok(pk));

        let without_blank =
            format!("-----BEGIN PUBLIC KEY-----\nFoo: bar\n{b64}\n-----END PUBLIC KEY-----\n");
        assert_eq!(load_public_key(&without_blank), Err(KeyError::DecodePem));

        let headers_no_body_no_blank =
            "-----BEGIN PUBLIC KEY-----\nFoo: bar\n-----END PUBLIC KEY-----\n";
        assert_eq!(
            load_public_key(headers_no_body_no_blank),
            Err(KeyError::DecodePem)
        );
    }

    #[test]
    fn pem_malformed_earlier_block_does_not_abort_scan() {
        let (pk, b64) = valid_key_b64();
        let input = format!(
            "-----BEGIN FOO-----\n\
             -----END BAR: baz-----\n\
             -----BEGIN PUBLIC KEY-----\n\
             {b64}\n\
             -----END PUBLIC KEY-----\n"
        );
        assert_eq!(load_public_key(&input), Ok(pk));

        let missing_blank_then_valid = format!(
            "-----BEGIN FOO-----\n\
             Key: value\n\
             notblank\n\
             -----END FOO-----\n\
             -----BEGIN PUBLIC KEY-----\n\
             {b64}\n\
             -----END PUBLIC KEY-----\n"
        );
        assert_eq!(load_public_key(&missing_blank_then_valid), Ok(pk));
    }
}
