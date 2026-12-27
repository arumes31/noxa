//! Ed25519 identity key generation, PEM encoding/decoding, double-base64
//! SHA-256 unique IDs, and domain-separated server-bound login challenges
//! (port of `internal/auth/identity.go`).

use base64::Engine as _;
use base64::alphabet::STANDARD;
use base64::engine::general_purpose::{GeneralPurpose, PAD, STANDARD as BASE64_STANDARD};
use ed25519_dalek::SigningKey;
use noxa_gocompat_ed25519::{PRIVATE_KEY_SIZE, SIGNATURE_SIZE};
use noxa_gocompat_strconv::quote;
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

use crate::error::Error;

/// Exact byte length of a server login challenge.
pub const LOGIN_CHALLENGE_SIZE: usize = 32;

/// Domain separator for bound login challenge signatures.
pub const LOGIN_CHALLENGE_DOMAIN: &str = "noxa-auth-challenge-v2\n";

/// Fixed Ed25519 test public key (RFC 8032, test 1) used on denied paths to
/// equalize signature verification work for missing/malformed account keys.
pub const DUMMY_CHALLENGE_PUBLIC_KEY: &str = "-----BEGIN PUBLIC KEY-----\n11qYAYKxCrfVS/7TyWQHOg7hcvPapiMlrwIaaPcHURo=\n-----END PUBLIC KEY-----\n";

const GO_PEM_BASE64: GeneralPurpose =
    GeneralPurpose::new(&STANDARD, PAD.with_decode_allow_trailing_bits(true));
const BEGIN: &[u8] = b"-----BEGIN ";
const END: &[u8] = b"\n-----END ";
const END_OF_LINE: &[u8] = b"-----";

/// Encodes `bytes` into a Go `encoding/pem.EncodeToMemory` PEM block
/// (64-character base64 lines, LF endings).
pub(crate) fn encode_pem(block_type: &str, bytes: &[u8]) -> String {
    let encoded = Zeroizing::new(BASE64_STANDARD.encode(bytes));
    let mut out = String::with_capacity(block_type.len() * 2 + encoded.len() + 40);
    out.push_str("-----BEGIN ");
    out.push_str(block_type);
    out.push_str("-----\n");
    for chunk in encoded.as_bytes().chunks(64) {
        out.push_str(std::str::from_utf8(chunk).expect("ascii base64"));
        out.push('\n');
    }
    out.push_str("-----END ");
    out.push_str(block_type);
    out.push_str("-----\n");
    out
}

/// Generates a fresh Ed25519 identity key pair and returns `(public_key_pem,
/// private_key_pem)` matching Go's `GenerateIdentityKeyPair`.
pub fn generate_identity_key_pair() -> Result<(String, Zeroizing<String>), Error> {
    let mut seed = Zeroizing::new([0u8; 32]);
    getrandom::fill(&mut *seed)
        .map_err(|e| Error::message(format!("generating ed25519 key pair: {e}")))?;
    let signing = SigningKey::from_bytes(&seed);
    let pub_bytes = signing.verifying_key().to_bytes();
    let mut priv_bytes = Zeroizing::new([0u8; PRIVATE_KEY_SIZE]);
    priv_bytes[..32].copy_from_slice(&*seed);
    priv_bytes[32..].copy_from_slice(&pub_bytes);

    let pub_pem = encode_pem("PUBLIC KEY", &pub_bytes);
    let priv_pem = Zeroizing::new(encode_pem("PRIVATE KEY", &*priv_bytes));
    Ok((pub_pem, priv_pem))
}

/// Parses a PEM-encoded Ed25519 public key via `noxa-devicetrust` (including
/// small-order point rejection).
pub fn load_public_key(public_key_pem: &str) -> Result<[u8; 32], Error> {
    noxa_devicetrust::load_public_key(public_key_pem).map_err(|e| Error::message(e.to_string()))
}

/// Returns the canonical PEM spelling of an Ed25519 public key.
pub fn canonical_public_key(public_key_pem: &str) -> Result<String, Error> {
    let pub_bytes = load_public_key(public_key_pem)?;
    Ok(encode_pem("PUBLIC KEY", &pub_bytes))
}

/// Parses a PEM-encoded 64-byte Go Ed25519 private key.
pub fn load_private_key(private_key_pem: &str) -> Result<Zeroizing<[u8; PRIVATE_KEY_SIZE]>, Error> {
    let Some((block_type, bytes)) = pem_decode(private_key_pem.as_bytes()) else {
        return Err(Error::message("failed to decode private key PEM block"));
    };
    if block_type != "PRIVATE KEY" {
        return Err(Error::message(format!(
            "unexpected PEM block type {}, want \"PRIVATE KEY\"",
            quote(block_type.as_bytes())
        )));
    }
    if bytes.len() != PRIVATE_KEY_SIZE {
        return Err(Error::message(format!(
            "invalid ed25519 private key length: got {}, want {PRIVATE_KEY_SIZE}",
            bytes.len()
        )));
    }
    let mut raw = Zeroizing::new([0u8; PRIVATE_KEY_SIZE]);
    raw.copy_from_slice(&bytes);
    Ok(raw)
}

/// Computes the TeamSpeak-style double-base64 SHA-256 unique ID from a
/// PEM-encoded Ed25519 public key.
pub fn unique_id_from_public_key(public_key_pem: &str) -> Result<String, Error> {
    let pub_bytes = load_public_key(public_key_pem)
        .map_err(|e| Error::message(format!("loading public key: {e}")))?;
    let digest = Sha256::digest(pub_bytes);
    let first = BASE64_STANDARD.encode(digest);
    Ok(BASE64_STANDARD.encode(first.as_bytes()))
}

/// Signs `challenge` bytes with a PEM-encoded Ed25519 private key.
pub fn sign_challenge(
    private_key_pem: &str,
    challenge: &[u8],
) -> Result<[u8; SIGNATURE_SIZE], Error> {
    let priv_bytes = load_private_key(private_key_pem)
        .map_err(|e| Error::message(format!("loading private key: {e}")))?;
    if challenge.is_empty() {
        return Err(Error::message("challenge must not be empty"));
    }
    noxa_gocompat_ed25519::sign(&priv_bytes, challenge)
        .ok_or_else(|| Error::message("invalid ed25519 private key public half"))
}

/// Builds the bound login challenge transcript:
/// `LoginChallengeDomain || server_binding || "\n" || challenge`.
#[must_use]
pub fn login_challenge_message(server_binding: &str, challenge: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(
        LOGIN_CHALLENGE_DOMAIN.len() + server_binding.len() + 1 + challenge.len(),
    );
    out.extend_from_slice(LOGIN_CHALLENGE_DOMAIN.as_bytes());
    out.extend_from_slice(server_binding.as_bytes());
    out.push(b'\n');
    out.extend_from_slice(challenge);
    out
}

fn valid_server_binding(server_binding: &str) -> bool {
    !server_binding.is_empty()
        && server_binding.len() <= 512
        && !server_binding.contains(['\r', '\n'])
}

/// Signs a server login challenge bound to `server_binding`. Refuses missing/
/// malformed bindings and any challenge that is not exactly 32 bytes or starts
/// with `"noxa-"`.
pub fn sign_login_challenge(
    private_key_pem: &str,
    server_binding: &str,
    challenge: &[u8],
) -> Result<[u8; SIGNATURE_SIZE], Error> {
    if !valid_server_binding(server_binding) {
        return Err(Error::NoServerBinding);
    }
    if challenge.len() != LOGIN_CHALLENGE_SIZE || challenge.starts_with(b"noxa-") {
        return Err(Error::UnsafeChallenge);
    }
    let msg = login_challenge_message(server_binding, challenge);
    sign_challenge(private_key_pem, &msg)
}

/// Verifies a login challenge signature bound to `server_binding`.
pub fn verify_login_challenge(
    public_key_pem: &str,
    server_binding: &str,
    challenge: &[u8],
    signature: &[u8],
) -> Result<(), Error> {
    if !valid_server_binding(server_binding) {
        return Err(Error::NoServerBinding);
    }
    if challenge.is_empty() {
        return Err(Error::message("challenge must not be empty"));
    }
    let msg = login_challenge_message(server_binding, challenge);
    verify_challenge(public_key_pem, &msg, signature)
}

/// Verifies a raw Ed25519 signature over `challenge` using `public_key_pem`.
pub fn verify_challenge(
    public_key_pem: &str,
    challenge: &[u8],
    signature: &[u8],
) -> Result<(), Error> {
    let pub_bytes = load_public_key(public_key_pem)
        .map_err(|e| Error::message(format!("loading public key: {e}")))?;
    if challenge.is_empty() {
        return Err(Error::message("challenge must not be empty"));
    }
    if signature.is_empty() {
        return Err(Error::message("signature must not be empty"));
    }
    if !noxa_gocompat_ed25519::verify(&pub_bytes, challenge, signature) {
        return Err(Error::message("signature verification failed"));
    }
    Ok(())
}

/// Generates 32 cryptographically random challenge bytes that never start with
/// `"noxa-"`.
pub fn generate_challenge() -> Result<[u8; LOGIN_CHALLENGE_SIZE], Error> {
    let mut challenge = [0u8; LOGIN_CHALLENGE_SIZE];
    loop {
        getrandom::fill(&mut challenge)
            .map_err(|e| Error::message(format!("generating challenge: {e}")))?;
        if !challenge.starts_with(b"noxa-") {
            return Ok(challenge);
        }
    }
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

fn pem_decode(data: &[u8]) -> Option<(String, Zeroizing<Vec<u8>>)> {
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

        let mut bytes = Zeroizing::new(Vec::new());
        if end_index > 0 {
            let b64 = Zeroizing::new(
                rest[..end_index as usize]
                    .iter()
                    .copied()
                    .filter(|&b| !matches!(b, b' ' | b'\t' | b'\r' | b'\n'))
                    .collect::<Vec<u8>>(),
            );
            match GO_PEM_BASE64.decode(&*b64) {
                Ok(decoded) => bytes = Zeroizing::new(decoded),
                Err(_) => continue,
            }
        }
        return Some((String::from_utf8_lossy(kind).into_owned(), bytes));
    }
}
