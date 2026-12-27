//! What Go's `x509.ParseCertificate` refuses and x509-parser takes: the
//! version, the serial number, the two signature algorithms, the public
//! key and extensions written twice. Read from the DER with Go's rules
//! (those of `cryptobyte`), and refused with Go's texts.

use num_bigint::BigUint;

/// A public key as Go's `tls.X509KeyPair` compares it with the key.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Key {
    Rsa {
        n: Vec<u8>,
        e: Vec<u8>,
    },
    Ecdsa {
        curve: &'static str,
        point: Vec<u8>,
    },
    Ed25519(Vec<u8>),
    MlDsa(Vec<u8>, Vec<u8>),
    /// A key crypto/tls does not use: "tls: unknown public key algorithm".
    Other,
}

impl Key {
    /// Whether two keys are of the same kind.
    pub(crate) fn same_kind(&self, other: &Self) -> bool {
        std::mem::discriminant(self) == std::mem::discriminant(other)
    }
}

/// One DER element with minimal lengths: tag, content, the whole element
/// and what follows.
type Element<'a> = (u8, &'a [u8], &'a [u8], &'a [u8]);

fn element(data: &[u8]) -> Option<Element<'_>> {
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
            .fold(0, |len, &byte| len << 8 | usize::from(byte));
        if len < 0x80 {
            return None;
        }
        rest = &rest[count..];
    }
    if tag & 0x1f == 0x1f || rest.len() < len {
        return None;
    }
    let whole = data.len() - rest.len() + len;
    Some((tag, &rest[..len], &data[..whole], &rest[len..]))
}

/// The element with this tag, and what follows.
fn read(data: &[u8], tag: u8) -> Option<(&[u8], &[u8])> {
    let (found, content, _, rest) = element(data)?;
    (found == tag).then_some((content, rest))
}

/// An INTEGER as `cryptobyte` takes it: minimal, not empty.
fn integer(data: &[u8]) -> Option<(&[u8], &[u8])> {
    let (content, rest) = read(data, 0x02)?;
    match content {
        [] => None,
        [0, next, ..] if next & 0x80 == 0 => None,
        [0xff, next, ..] if next & 0x80 != 0 => None,
        _ => Some((content, rest)),
    }
}

fn negative(integer: &[u8]) -> bool {
    integer[0] & 0x80 != 0
}

fn positive(integer: &[u8]) -> bool {
    !negative(integer) && integer != [0]
}

/// Whether an OBJECT IDENTIFIER's content is one `cryptobyte` reads.
fn valid_oid(content: &[u8]) -> bool {
    if content.is_empty() {
        return false;
    }
    let mut at = 0;
    while at < content.len() {
        let mut value: u32 = 0;
        let mut index = 0;
        loop {
            let Some(&byte) = content.get(at) else {
                return false;
            };
            if index == 5 || value >= 1 << (31 - 7) || (index == 0 && byte == 0x80) {
                return false;
            }
            value = value << 7 | u32::from(byte & 0x7f);
            at += 1;
            index += 1;
            if byte & 0x80 == 0 {
                break;
            }
        }
    }
    true
}

/// An OBJECT IDENTIFIER in dots, as Go writes it.
fn dotted(content: &[u8]) -> String {
    let mut parts = Vec::new();
    let mut value: u64 = 0;
    for &byte in content {
        value = value << 7 | u64::from(byte & 0x7f);
        if byte & 0x80 == 0 {
            if parts.is_empty() {
                let first = (value / 40).min(2);
                parts.push(first);
                parts.push(value - 40 * first);
            } else {
                parts.push(value);
            }
            value = 0;
        }
    }
    let parts: Vec<String> = parts.iter().map(u64::to_string).collect();
    parts.join(".")
}

const RSA: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x01];
const EC: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01];
const ED25519: &[u8] = &[0x2b, 0x65, 0x70];
const DSA: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x38, 0x04, 0x01];
const ML_DSA: &[u8] = &[0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x03];

/// A curve: name, OID, p and b of y² = x³ - 3x + b, and the start of
/// Go's text for a coordinate not below p (crypto/internal/fips140/nistec;
/// P-256 has its assembly form on amd64 and arm64).
struct Curve {
    name: &'static str,
    oid: &'static [u8],
    p: &'static str,
    b: &'static str,
    element: &'static str,
}

const CURVES: [Curve; 4] = [
    Curve {
        name: "P224",
        oid: &[0x2b, 0x81, 0x04, 0x00, 0x21],
        p: "ffffffffffffffffffffffffffffffff000000000000000000000001",
        b: "b4050a850c04b3abf54132565044b0b7d7bfd8ba270b39432355ffb4",
        element: "invalid P224Element encoding",
    },
    Curve {
        name: "P256",
        oid: &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07],
        p: "ffffffff00000001000000000000000000000000ffffffffffffffffffffffff",
        b: "5ac635d8aa3a93e7b3ebbd55769886bc651d06b0cc53b0f63bce3c3e27d2604b",
        element: "invalid P256 element encoding",
    },
    Curve {
        name: "P384",
        oid: &[0x2b, 0x81, 0x04, 0x00, 0x22],
        p: "fffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffeffffffff0000000000000000ffffffff",
        b: "b3312fa7e23ee7e4988e056be3f82d19181d9c6efe8141120314088f5013875ac656398d8a2ed19d2a85c8edd3ec2aef",
        element: "invalid P384Element encoding",
    },
    Curve {
        name: "P521",
        oid: &[0x2b, 0x81, 0x04, 0x00, 0x23],
        p: "1ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff",
        b: "51953eb9618e1c9a1f929a21a0b68540eea2da725b99b315f3b8b489918ef109e156193951ec7e937b1652c0bd3bb1bf073573df883d2c34f1ef451fd46b503f00",
        element: "invalid P521Element encoding",
    },
];

fn hex(text: &str) -> BigUint {
    BigUint::parse_bytes(text.as_bytes(), 16).expect("constant")
}

/// Go's `ecdsa.ParseUncompressedPublicKey`.
fn ec_point(curve: &Curve, data: &[u8]) -> Result<(), String> {
    if data.first() != Some(&4) {
        return Err("ecdsa: invalid uncompressed public key".into());
    }
    let p = hex(curve.p);
    let size = p.bits().div_ceil(8) as usize;
    if data.len() != 1 + 2 * size {
        return Err(format!("invalid {} point encoding", curve.name));
    }
    let x = BigUint::from_bytes_be(&data[1..=size]);
    let y = BigUint::from_bytes_be(&data[1 + size..]);
    if x >= p || y >= p {
        return Err(curve.element.into());
    }
    let three = BigUint::from(3u8);
    let right = (&x * &x * &x + hex(curve.b) + &p * &three - &three * &x) % &p;
    if (&y * &y) % &p != right {
        return Err(format!("{} point not on curve", curve.name));
    }
    Ok(())
}

/// The key of a SubjectPublicKeyInfo element as Go's `parsePublicKey`
/// reads it, or Go's text for why it does not.
pub(crate) fn public_key(spki: &[u8]) -> Result<Key, String> {
    let malformed = || "x509: malformed subjectPublicKey".to_owned();
    let (spki, _) = read(spki, 0x30).ok_or_else(malformed)?;
    let (algorithm, rest) = read(spki, 0x30).ok_or_else(malformed)?;
    let (oid, params) = read(algorithm, 0x06).ok_or_else(malformed)?;
    if !valid_oid(oid) {
        return Err("x509: malformed OID".into());
    }
    let params = if params.is_empty() {
        &[][..]
    } else {
        match element(params) {
            Some((_, _, whole, [])) => whole,
            _ => return Err("x509: malformed parameters".into()),
        }
    };
    let (bits, _) = read(rest, 0x03).ok_or_else(malformed)?;
    // cryptobyte's ReadASN1BitString, then asn1.BitString.RightAlign.
    let (&unused, bytes) = bits.split_first().ok_or_else(malformed)?;
    if unused > 7
        || (bytes.is_empty() && unused > 0)
        || bytes
            .last()
            .is_some_and(|last| last & ((1 << unused) - 1) != 0)
    {
        return Err(malformed());
    }
    let data: Vec<u8> = if unused == 0 {
        bytes.to_vec()
    } else {
        (0..bytes.len())
            .map(|at| {
                let high = if at == 0 {
                    0
                } else {
                    bytes[at - 1] << (8 - unused)
                };
                high | bytes[at] >> unused
            })
            .collect()
    };

    match oid {
        RSA => {
            if params != [5, 0] {
                return Err("x509: RSA key missing NULL parameters".into());
            }
            let (key, _) = read(&data, 0x30).ok_or("x509: invalid RSA public key")?;
            let (n, key) = integer(key).ok_or("x509: invalid RSA modulus")?;
            let (e, _) = integer(key)
                .filter(|(e, _)| e.len() <= 8)
                .ok_or("x509: invalid RSA public exponent")?;
            if !positive(n) {
                return Err("x509: RSA modulus is not a positive number".into());
            }
            if !positive(e) {
                return Err("x509: RSA public exponent is not a positive number".into());
            }
            Ok(Key::Rsa {
                n: n.to_vec(),
                e: e.to_vec(),
            })
        }
        EC => {
            let curve_oid = read(params, 0x06)
                .map(|(content, _)| content)
                .filter(|content| valid_oid(content))
                .ok_or("x509: invalid ECDSA parameters")?;
            let curve = CURVES
                .iter()
                .find(|curve| curve.oid == curve_oid)
                .ok_or("x509: unsupported elliptic curve")?;
            ec_point(curve, &data)?;
            Ok(Key::Ecdsa {
                curve: curve.name,
                point: data,
            })
        }
        ED25519 => {
            if !params.is_empty() {
                return Err("x509: Ed25519 key encoded with illegal parameters".into());
            }
            if data.len() != 32 {
                return Err("x509: wrong Ed25519 public key size".into());
            }
            Ok(Key::Ed25519(data))
        }
        [prefix @ .., last] if prefix == ML_DSA && (0x11..=0x13).contains(last) => {
            if !params.is_empty() {
                return Err("x509: ML-DSA key encoded with illegal parameters".into());
            }
            let size = [1312, 1952, 2592][usize::from(last - 0x11)];
            if data.len() != size {
                return Err("mldsa: invalid public key length".into());
            }
            Ok(Key::MlDsa(oid.to_vec(), data))
        }
        DSA => {
            let (y, _) = integer(&data).ok_or("x509: invalid DSA public key")?;
            let parameters = read(params, 0x30).and_then(|(params, _)| {
                let (p, params) = integer(params)?;
                let (q, params) = integer(params)?;
                let (g, _) = integer(params)?;
                Some([p, q, g])
            });
            let [p, q, g] = parameters.ok_or("x509: invalid DSA parameters")?;
            if [y, p, q, g].iter().any(|value| !positive(value)) {
                return Err("x509: zero or negative DSA parameter".into());
            }
            Ok(Key::Other)
        }
        _ => Ok(Key::Other),
    }
}

/// What Go refuses in a certificate that x509-parser has read, in Go's
/// order and with Go's text.
pub(crate) fn check(der: &[u8]) -> Result<Key, String> {
    let malformed = || "x509: malformed certificate".to_owned();
    let (certificate, _) = read(der, 0x30).ok_or_else(malformed)?;
    let (tbs, rest) = read(certificate, 0x30).ok_or_else(malformed)?;
    let (_, _, outer_algorithm, _) = element(rest).ok_or_else(malformed)?;

    let mut tbs = tbs;
    let mut version = 0u64;
    if let Some((0xa0, content, _, rest)) = element(tbs) {
        let (value, tail) = integer(content).ok_or("x509: malformed version")?;
        if !tail.is_empty() || negative(value) || value.len() > 8 {
            return Err("x509: malformed version".into());
        }
        version = value.iter().fold(0, |v, &byte| v << 8 | u64::from(byte));
        tbs = rest;
    }
    if version + 1 > 3 {
        return Err("x509: invalid version".into());
    }
    let (serial, rest) = integer(tbs).ok_or("x509: malformed serial number")?;
    if negative(serial) {
        return Err("x509: negative serial number".into());
    }
    let (_, _, inner_algorithm, rest) = element(rest).ok_or_else(malformed)?;
    if let Some((alg_body, _)) = read(inner_algorithm, 0x30)
        && let Some((alg_oid, _)) = read(alg_body, 0x06)
        && !valid_oid(alg_oid)
    {
        return Err("x509: malformed OID".into());
    }
    if inner_algorithm != outer_algorithm {
        return Err("x509: inner and outer signature algorithm identifiers don't match".into());
    }
    let mut rest = rest;
    for _ in 0..3 {
        rest = element(rest).ok_or_else(malformed)?.3; // issuer, validity, subject
    }
    let (_, _, spki, mut rest) = element(rest).ok_or_else(malformed)?;
    let key = public_key(spki)?;

    // Go reads extensions only in a version 3 certificate.
    while let Some((tag, content, _, after)) = element(rest) {
        rest = after;
        if tag != 0xa3 || version != 2 {
            continue;
        }
        let (mut list, _) = read(content, 0x30).ok_or_else(malformed)?;
        let mut seen: Vec<&[u8]> = Vec::new();
        while let Some((extension, after)) = read(list, 0x30) {
            list = after;
            let (oid, _) = read(extension, 0x06).ok_or_else(malformed)?;
            if !valid_oid(oid) {
                return Err("x509: malformed extension OID field".into());
            }
            if seen.contains(&oid) {
                return Err(format!(
                    "x509: certificate contains duplicate extension with OID \"{}\"",
                    dotted(oid)
                ));
            }
            seen.push(oid);
        }
    }
    Ok(key)
}
