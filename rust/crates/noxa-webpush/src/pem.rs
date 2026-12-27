//! Go-compatible PEM encode/decode and SEC1 EC private key curve inspection.

use aws_lc_rs::signature::{
    ECDSA_P384_SHA384_FIXED_SIGNING, ECDSA_P521_SHA512_FIXED_SIGNING, EcdsaKeyPair,
};
use noxa_gocompat_base64::decode_std_strict;
use num_bigint::BigUint;

const BEGIN: &[u8] = b"-----BEGIN ";
const END: &[u8] = b"\n-----END ";
const END_OF_LINE: &[u8] = b"-----";

fn find(data: &[u8], what: &[u8]) -> Option<usize> {
    data.windows(what.len()).position(|window| window == what)
}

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

/// Decodes the first valid PEM block in `data`, matching Go's `pem.Decode`.
pub(crate) fn decode_first(data: &[u8]) -> Option<(String, Vec<u8>)> {
    let mut rest = data;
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
            match decode_std_strict(&base64) {
                Ok(decoded) => bytes = decoded,
                Err(_) => continue,
            }
        }
        return Some((String::from_utf8_lossy(kind).into_owned(), bytes));
    }
}

/// Encodes one PEM block identically to Go's `pem.EncodeToMemory`.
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

/// Reads one minimal DER TLV element: `(tag, content, rest)`.
fn der_element(data: &[u8]) -> Option<(u8, &[u8], &[u8])> {
    let (&tag, after_tag) = data.split_first()?;
    let (&first, mut rest) = after_tag.split_first()?;
    let mut len = usize::from(first);
    if first >= 0x80 {
        let count = usize::from(first & 0x7f);
        if count == 0 || count > 4 || rest.len() < count || rest[0] == 0 {
            return None;
        }
        len = rest[..count]
            .iter()
            .fold(0, |acc, &b| acc << 8 | usize::from(b));
        if len < 0x80 {
            return None;
        }
        rest = &rest[count..];
    }
    if rest.len() < len {
        return None;
    }
    Some((tag, &rest[..len], &rest[len..]))
}

const OID_P224: &[u8] = &[0x2b, 0x81, 0x04, 0x00, 0x21];
const OID_P256: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07];
const OID_P384: &[u8] = &[0x2b, 0x81, 0x04, 0x00, 0x22];
const OID_P521: &[u8] = &[0x2b, 0x81, 0x04, 0x00, 0x23];

const P224_N_HEX: &str = "ffffffffffffffffffffffffffff16a2e0b8f03e13dd29455c5c2a3d";
const P224_P_HEX: &str = "ffffffffffffffffffffffffffffffff000000000000000000000001";
const P224_B_HEX: &str = "b4050a850c04b3abf54132565044b0b7d7bfd8ba270b39432355ffb4";

fn valid_p224_sec1(priv_bytes: &[u8], pub_bits: Option<&[u8]>) -> bool {
    if priv_bytes.is_empty() || priv_bytes.len() > 28 {
        return false;
    }
    let n = BigUint::parse_bytes(P224_N_HEX.as_bytes(), 16).expect("constant");
    let d = BigUint::from_bytes_be(priv_bytes);
    if d == BigUint::from(0u8) || d >= n {
        return false;
    }
    if let Some(bits) = pub_bits {
        let Some((&unused, point)) = bits.split_first() else {
            return false;
        };
        if unused != 0 || point.len() != 57 || point[0] != 0x04 {
            return false;
        }
        let p = BigUint::parse_bytes(P224_P_HEX.as_bytes(), 16).expect("constant");
        let b = BigUint::parse_bytes(P224_B_HEX.as_bytes(), 16).expect("constant");
        let x = BigUint::from_bytes_be(&point[1..29]);
        let y = BigUint::from_bytes_be(&point[29..57]);
        if x >= p || y >= p {
            return false;
        }
        let three = BigUint::from(3u8);
        let rhs = (&x * &x * &x + b + &p * &three - &three * &x) % &p;
        if (&y * &y) % &p != rhs {
            return false;
        }
    }
    true
}

/// Result of inspecting a SEC1 `ECPrivateKey` DER structure.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Sec1Curve {
    P256,
    OtherKnownCurve,
    Invalid(&'static str),
}

/// Inspects `der` as an RFC 5915 SEC1 `ECPrivateKey` (as Go's
/// `x509.ParseECPrivateKey` accepts) so we can distinguish a valid non-P-256
/// EC key from malformed or non-SEC1 DER (such as PKCS#8 or corrupt P-384).
pub(crate) fn inspect_sec1_curve(der: &[u8]) -> Sec1Curve {
    let Some((0x30, body, [])) = der_element(der) else {
        return Sec1Curve::Invalid("x509: failed to parse EC private key");
    };
    let Some((0x02, version, rest)) = der_element(body) else {
        return Sec1Curve::Invalid("x509: failed to parse EC private key");
    };
    if version != [1] {
        return Sec1Curve::Invalid("x509: unknown EC private key version");
    }
    let Some((0x04, priv_bytes, mut rest)) = der_element(rest) else {
        return Sec1Curve::Invalid("x509: failed to parse EC private key");
    };
    if priv_bytes.is_empty() {
        return Sec1Curve::Invalid("x509: invalid EC private key");
    }
    let mut curve_oid = None;
    if let Some((0xa0, params, after)) = der_element(rest) {
        let Some((0x06, oid, [])) = der_element(params) else {
            return Sec1Curve::Invalid("x509: failed to parse EC private key");
        };
        curve_oid = Some(oid);
        rest = after;
    }
    let mut pub_bits = None;
    if let Some((0xa1, pub_ctx, after)) = der_element(rest) {
        let Some((0x03, bits, [])) = der_element(pub_ctx) else {
            return Sec1Curve::Invalid("x509: failed to parse EC private key");
        };
        if bits.is_empty() || bits[0] != 0 {
            return Sec1Curve::Invalid("x509: invalid EC public key bitstring");
        }
        pub_bits = Some(bits);
        rest = after;
    }
    if !rest.is_empty() {
        return Sec1Curve::Invalid("x509: trailing data after EC private key");
    }
    match curve_oid {
        Some(OID_P256) => Sec1Curve::P256,
        Some(OID_P384) => {
            if EcdsaKeyPair::from_private_key_der(&ECDSA_P384_SHA384_FIXED_SIGNING, der).is_ok() {
                Sec1Curve::OtherKnownCurve
            } else {
                Sec1Curve::Invalid("x509: invalid EC private key")
            }
        }
        Some(OID_P521) => {
            if EcdsaKeyPair::from_private_key_der(&ECDSA_P521_SHA512_FIXED_SIGNING, der).is_ok() {
                Sec1Curve::OtherKnownCurve
            } else {
                Sec1Curve::Invalid("x509: invalid EC private key")
            }
        }
        Some(OID_P224) => {
            if valid_p224_sec1(priv_bytes, pub_bits) {
                Sec1Curve::OtherKnownCurve
            } else {
                Sec1Curve::Invalid("x509: invalid EC private key")
            }
        }
        _ => Sec1Curve::Invalid("x509: unknown elliptic curve"),
    }
}
