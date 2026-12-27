//! Argon2id password hashing and constant-time verification
//! (port of `internal/auth/password.go`).

use std::sync::OnceLock;

use argon2::{Algorithm, Argon2, Params, Version};
use base64::Engine as _;
use base64::alphabet::STANDARD;
use base64::engine::general_purpose::{GeneralPurpose, PAD, STANDARD as BASE64_STANDARD};
use noxa_gocompat_strconv::quote;
use subtle::ConstantTimeEq;
use zeroize::Zeroizing;

use crate::error::Error;

/// Default Argon2id iterations (passes over memory).
pub const ARGON_TIME: u32 = 3;
/// Default Argon2id memory cost in KiB (64 MiB).
pub const ARGON_MEMORY: u32 = 64 * 1024;
/// Default Argon2id parallelism (threads).
pub const ARGON_THREADS: u8 = 4;
/// Default Argon2id derived key length in bytes.
pub const ARGON_KEY_LEN: u32 = 32;
/// Default random salt length in bytes.
pub const ARGON_SALT_LEN: usize = 16;

/// Argon2 version 0x13 (19).
pub const ARGON2ID_VERSION: u32 = 19;
/// Maximum password length in bytes before Argon2 work.
pub const MAX_PASSWORD_BYTES: usize = 256;
/// Maximum encoded hash length in bytes.
pub const ARGON_MAX_ENCODED_LENGTH: usize = 1024;
/// Maximum memory cost accepted during verification (256 MiB in KiB).
pub const ARGON_MAX_MEMORY: u32 = 256 * 1024;
/// Maximum iteration count accepted during verification.
pub const ARGON_MAX_TIME: u32 = 10;
/// Maximum parallelism accepted during verification.
pub const ARGON_MAX_THREADS: u8 = 16;
/// Maximum decoded salt length accepted during verification.
pub const ARGON_MAX_SALT_LENGTH: usize = 64;
/// Maximum decoded hash length accepted during verification.
pub const ARGON_MAX_HASH_LENGTH: usize = 64;

/// Go `base64.StdEncoding.DecodeString` ignores `\r` and `\n` and tolerates
/// non-zero trailing bits in the final base64 quantum.
const GO_STD_BASE64: GeneralPurpose =
    GeneralPurpose::new(&STANDARD, PAD.with_decode_allow_trailing_bits(true));

/// Configurable Argon2id parameters (defaults match production Go values;
/// tests may pass cheaper parameters without mutating global state).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ArgonParams {
    pub time: u32,
    pub memory: u32,
    pub threads: u8,
    pub key_len: u32,
    pub salt_len: usize,
}

impl Default for ArgonParams {
    fn default() -> Self {
        Self {
            time: ARGON_TIME,
            memory: ARGON_MEMORY,
            threads: ARGON_THREADS,
            key_len: ARGON_KEY_LEN,
            salt_len: ARGON_SALT_LEN,
        }
    }
}

/// Parsed fields of an encoded Argon2id password hash.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedHash {
    pub salt: Vec<u8>,
    pub hash: Vec<u8>,
    pub memory: u32,
    pub time: u32,
    pub threads: u8,
}

/// Returns `n` cryptographically random bytes from the OS CSPRNG.
pub fn generate_salt(n: usize) -> Result<Vec<u8>, Error> {
    if n == 0 {
        return Err(Error::message("salt length must be positive"));
    }
    let mut salt = vec![0u8; n];
    getrandom::fill(&mut salt).map_err(|e| Error::message(format!("generating salt: {e}")))?;
    Ok(salt)
}

/// Derives an Argon2id hash of `password` using default parameters and a fresh
/// 16-byte random salt:
///
/// `argon2id$v=19$m=65536,t=3,p=4$<base64 salt>$<base64 hash>`
pub fn hash_password(password: &str) -> Result<String, Error> {
    hash_password_with_params(password, ArgonParams::default())
}

/// Derives an Argon2id hash of `password` using explicit `params` and a fresh
/// random salt of length `params.salt_len`.
pub fn hash_password_with_params(password: &str, params: ArgonParams) -> Result<String, Error> {
    if password.is_empty() {
        return Err(Error::PasswordEmpty);
    }
    if password.len() > MAX_PASSWORD_BYTES {
        return Err(Error::PasswordTooLong);
    }
    if params.salt_len == 0 || params.salt_len > 64 {
        return Err(Error::malformed(format!(
            "invalid salt length: {}",
            params.salt_len
        )));
    }
    if params.key_len == 0 || params.key_len > 64 {
        return Err(Error::malformed(format!(
            "invalid hash length: {}",
            params.key_len
        )));
    }
    if params.time == 0 || params.time > 10 {
        return Err(Error::malformed(format!(
            "invalid time parameter: {}",
            params.time
        )));
    }
    if params.memory == 0 || params.memory > ARGON_MAX_MEMORY {
        return Err(Error::malformed(format!(
            "invalid memory parameter: {}",
            params.memory
        )));
    }
    if params.threads == 0 || params.threads > 16 {
        return Err(Error::malformed(format!(
            "invalid threads parameter: {}",
            params.threads
        )));
    }
    let salt = generate_salt(params.salt_len)?;
    let derived = derive_argon2id(
        password.as_bytes(),
        &salt,
        params.time,
        params.memory,
        params.threads,
        params.key_len,
    )?;
    Ok(encode_hash(
        &salt,
        &derived,
        params.memory,
        params.time,
        params.threads,
    ))
}

fn encode_hash(salt: &[u8], hash: &[u8], memory: u32, time: u32, threads: u8) -> String {
    format!(
        "argon2id$v={ARGON2ID_VERSION}$m={memory},t={time},p={threads}${}${}",
        BASE64_STANDARD.encode(salt),
        BASE64_STANDARD.encode(hash),
    )
}

fn derive_argon2id(
    password: &[u8],
    salt: &[u8],
    time: u32,
    memory: u32,
    threads: u8,
    key_len: u32,
) -> Result<Zeroizing<Vec<u8>>, Error> {
    // Copy password into a zeroizing buffer so stack/heap temporaries are wiped.
    let pw_buf = Zeroizing::new(password.to_vec());
    // Go's `golang.org/x/crypto/argon2.IDKey` clamps memory internally to
    // `max(memory, 8 * threads)`. Match that clamp for valid low-memory test hashes.
    let min_mem = 8u32.saturating_mul(u32::from(threads));
    let effective_memory = memory.max(min_mem);
    let key_len_usize = usize::try_from(key_len)
        .map_err(|_| Error::malformed(format!("invalid hash length: {key_len}")))?;
    let argon_params = Params::new(
        effective_memory,
        time,
        u32::from(threads),
        Some(key_len_usize),
    )
    .map_err(|e| Error::malformed(format!("invalid argon2 parameters: {e}")))?;
    let hasher = Argon2::new(Algorithm::Argon2id, Version::V0x13, argon_params);
    let mut out = Zeroizing::new(vec![0u8; key_len_usize]);
    hasher
        .hash_password_into(&pw_buf, salt, &mut out)
        .map_err(|e| Error::malformed(format!("argon2 derivation failed: {e}")))?;
    Ok(out)
}

/// Parses `encoded_hash`, re-derives the Argon2id key with the stored salt and
/// parameters, and compares in constant time.
pub fn verify_password(password: &str, encoded_hash: &str) -> Result<(), Error> {
    if password.len() > MAX_PASSWORD_BYTES {
        return Err(Error::PasswordTooLong);
    }
    let parsed = parse_encoded_hash(encoded_hash)?;
    let key_len = noxa_safecast::i64_to_u32(parsed.hash.len() as i64)
        .map_err(|e| Error::malformed(format!("invalid hash length: {e}")))?;
    let other = derive_argon2id(
        password.as_bytes(),
        &parsed.salt,
        parsed.time,
        parsed.memory,
        parsed.threads,
        key_len,
    )?;
    if bool::from(parsed.hash.as_slice().ct_eq(other.as_slice())) {
        Ok(())
    } else {
        Err(Error::PasswordMismatch)
    }
}

/// Returns the process-wide dummy Argon2id hash computed once at first use to
/// equalize missing-account and empty-hash password verification timing.
pub fn dummy_password_hash() -> &'static str {
    static DUMMY: OnceLock<String> = OnceLock::new();
    DUMMY.get_or_init(|| {
        const DUMMY_INPUT: &[u8] = b"noxa-dummy-password";
        const DUMMY_SALT: &[u8] = b"noxa-dummy-salt";
        let derived = derive_argon2id(
            DUMMY_INPUT,
            DUMMY_SALT,
            ARGON_TIME,
            ARGON_MEMORY,
            ARGON_THREADS,
            ARGON_KEY_LEN,
        )
        .expect("dummy argon2id hash");
        encode_hash(
            DUMMY_SALT,
            &derived,
            ARGON_MEMORY,
            ARGON_TIME,
            ARGON_THREADS,
        )
    })
}

/// Parses an `"argon2id$v=19$m=...,t=...,p=...$<salt>$<hash>"` string and
/// enforces all Go parameter and length caps.
pub fn parse_encoded_hash(encoded: &str) -> Result<ParsedHash, Error> {
    if encoded.len() > ARGON_MAX_ENCODED_LENGTH {
        return Err(Error::malformed("encoded hash is too long"));
    }
    let parts: Vec<&str> = encoded.split('$').collect();
    if parts.len() != 5 || parts[0] != "argon2id" {
        return Err(Error::malformed(format!(
            "expected 5 fields separated by '$', got {}",
            parts.len()
        )));
    }

    let Some(v_field) = parts[1].strip_prefix("v=") else {
        return Err(Error::malformed("missing version field"));
    };
    let version: i64 = v_field
        .parse()
        .map_err(|e| Error::malformed(format!("invalid version: {e}")))?;
    if version != i64::from(ARGON2ID_VERSION) {
        return Err(Error::malformed(format!(
            "unsupported argon2 version {version}"
        )));
    }

    let (memory, time, threads) = parse_params(parts[2])?;

    let salt = decode_go_std_base64(parts[3])
        .map_err(|e| Error::malformed(format!("invalid base64 salt: {e}")))?;
    if salt.is_empty() || salt.len() > ARGON_MAX_SALT_LENGTH {
        return Err(Error::malformed(format!(
            "salt length must be between 1 and {ARGON_MAX_SALT_LENGTH} bytes"
        )));
    }
    let hash = decode_go_std_base64(parts[4])
        .map_err(|e| Error::malformed(format!("invalid base64 hash: {e}")))?;
    if hash.is_empty() || hash.len() > ARGON_MAX_HASH_LENGTH {
        return Err(Error::malformed(format!(
            "hash length must be between 1 and {ARGON_MAX_HASH_LENGTH} bytes"
        )));
    }
    Ok(ParsedHash {
        salt,
        hash,
        memory,
        time,
        threads,
    })
}

fn decode_go_std_base64(s: &str) -> Result<Vec<u8>, base64::DecodeError> {
    if s.contains(['\r', '\n']) {
        let stripped: Vec<u8> = s.bytes().filter(|&b| b != b'\r' && b != b'\n').collect();
        GO_STD_BASE64.decode(&stripped)
    } else {
        GO_STD_BASE64.decode(s.as_bytes())
    }
}

fn parse_params(s: &str) -> Result<(u32, u32, u8), Error> {
    let mut seen_m = false;
    let mut seen_t = false;
    let mut seen_p = false;
    let mut memory: u32 = 0;
    let mut time: u32 = 0;
    let mut threads: u8 = 0;

    for field in s.split(',') {
        let Some((key, val_str)) = field.split_once('=') else {
            return Err(Error::malformed(format!(
                "invalid parameter {}",
                quote(field.as_bytes())
            )));
        };
        match key {
            "m" => {
                if seen_m {
                    return Err(Error::malformed("duplicate parameter \"m\""));
                }
                seen_m = true;
                let val = parse_argon_u32(val_str)?;
                if val == 0 || val > ARGON_MAX_MEMORY {
                    return Err(Error::malformed(format!(
                        "memory must be between 1 and {ARGON_MAX_MEMORY} KiB"
                    )));
                }
                memory = val;
            }
            "t" => {
                if seen_t {
                    return Err(Error::malformed("duplicate parameter \"t\""));
                }
                seen_t = true;
                let val = parse_argon_u32(val_str)?;
                if val == 0 || val > ARGON_MAX_TIME {
                    return Err(Error::malformed(format!(
                        "time must be between 1 and {ARGON_MAX_TIME}"
                    )));
                }
                time = val;
            }
            "p" => {
                if seen_p {
                    return Err(Error::malformed("duplicate parameter \"p\""));
                }
                seen_p = true;
                let val = parse_argon_u8(val_str)?;
                if val == 0 || val > ARGON_MAX_THREADS {
                    return Err(Error::malformed(format!(
                        "parallelism must be between 1 and {ARGON_MAX_THREADS}"
                    )));
                }
                threads = val;
            }
            other => {
                return Err(Error::malformed(format!(
                    "unknown parameter {}",
                    quote(other.as_bytes())
                )));
            }
        }
    }

    if memory == 0 || time == 0 || threads == 0 {
        return Err(Error::malformed("missing parameters"));
    }
    Ok((memory, time, threads))
}

fn parse_argon_u32(value: &str) -> Result<u32, Error> {
    // Reject '+' prefix that Rust's `u32::from_str` accepts but Go's
    // `strconv.ParseUint` rejects.
    if value.starts_with('+') {
        return Err(Error::malformed(format!(
            "invalid parameter value {}: invalid syntax",
            quote(value.as_bytes())
        )));
    }
    value.parse::<u32>().map_err(|e| {
        Error::malformed(format!(
            "invalid parameter value {}: {e}",
            quote(value.as_bytes())
        ))
    })
}

fn parse_argon_u8(value: &str) -> Result<u8, Error> {
    if value.starts_with('+') {
        return Err(Error::malformed(format!(
            "invalid parameter value {}: invalid syntax",
            quote(value.as_bytes())
        )));
    }
    value.parse::<u8>().map_err(|e| {
        Error::malformed(format!(
            "invalid parameter value {}: {e}",
            quote(value.as_bytes())
        ))
    })
}
