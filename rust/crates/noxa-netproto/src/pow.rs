//! Anti-raid login proof-of-work and ingress-shield messages
//! (port of `internal/netproto/pow.go`).

use sha2::{Digest as _, Sha256};

use crate::wire_json::wire_struct;

// Client features announced in Authenticate.ClientFeatures.
pub const CLIENT_FEATURE_POW: &str = "pow-v1";
pub const CLIENT_FEATURE_RETRY_HINT: &str = "retry-hint-v1";
pub const CLIENT_FEATURE_BUSY: &str = "busy-v1";

pub const POW_ALGORITHM: &str = "sha256-noxa-pow-v1";
const POW_LABEL: &[u8] = b"noxa-pow-v1";
pub const POW_PREFIX_BYTES: usize = 16;
pub const MAX_POW_DIFFICULTY: i64 = 24;

pub const REASON_INGRESS_SHIELD_UPDATE: &str =
    "the server is under heavy load; update noXa to connect";
pub const REASON_SERVER_BUSY: &str = "server is busy, try again in a moment";
pub const REASON_INGRESS_SHIELD_BUSY: &str =
    "the server is under heavy load; try again in a few minutes";

const RESTARTING_REASON_PREFIX: &str = "server is restarting; try again in ";

pub const CAPABILITY_INGRESS_SHIELD: &str = "ingress_shield_control_v1";

/// Asks the client to find `nonce` with
/// `pow_leading_zero_bits(SHA-256(label || prefix || nonce_be64)) >= difficulty`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PowChallenge {
    pub algorithm: String,
    pub prefix: Vec<u8>,
    pub difficulty: i64,
    pub expires_in: i64,
}

/// The SHA-256 hash a PoW solution is judged by.
pub fn pow_digest(prefix: &[u8], nonce: u64) -> [u8; 32] {
    let mut input = [0u8; POW_LABEL.len() + POW_PREFIX_BYTES + 8];
    let mut n = POW_LABEL.len();
    input[..n].copy_from_slice(POW_LABEL);
    let prefix_len = prefix.len().min(POW_PREFIX_BYTES);
    input[n..n + prefix_len].copy_from_slice(&prefix[..prefix_len]);
    n += prefix_len;
    input[n..n + 8].copy_from_slice(&nonce.to_be_bytes());
    Sha256::digest(&input[..n + 8]).into()
}

/// Counts leading zero bits of `digest`.
pub fn pow_leading_zero_bits(digest: [u8; 32]) -> i64 {
    let mut total = 0i64;
    for b in digest {
        if b != 0 {
            return total + i64::from(b.leading_zeros());
        }
        total += 8;
    }
    total
}

/// Reports whether `nonce` solves `prefix` at `difficulty`.
pub fn pow_solution_valid(prefix: &[u8], nonce: u64, difficulty: i64) -> bool {
    if prefix.len() != POW_PREFIX_BYTES || !(1..=256).contains(&difficulty) {
        return false;
    }
    pow_leading_zero_bits(pow_digest(prefix, nonce)) >= difficulty
}

/// Searches nonces from `0` until a solution is found or `cancelled()` returns true.
/// Refuses malformed challenges or difficulties above `MAX_POW_DIFFICULTY`.
pub fn solve_pow(ch: &PowChallenge, mut cancelled: impl FnMut() -> bool) -> Option<u64> {
    if ch.algorithm != POW_ALGORITHM
        || ch.prefix.len() != POW_PREFIX_BYTES
        || ch.difficulty < 1
        || ch.difficulty > MAX_POW_DIFFICULTY
    {
        return None;
    }
    let mut nonce = 0u64;
    loop {
        if nonce & 0xfff == 0 && cancelled() {
            return None;
        }
        if pow_leading_zero_bits(pow_digest(&ch.prefix, nonce)) >= ch.difficulty {
            return Some(nonce);
        }
        nonce = nonce.wrapping_add(1);
    }
}

/// Formats the retry-hint reason sent while a shutdown is scheduled.
pub fn restarting_reason(seconds: i64) -> String {
    format!("{RESTARTING_REASON_PREFIX}{} seconds", seconds.max(1))
}

/// Extracts the delay from [`restarting_reason`].
pub fn parse_restarting_reason(reason: &str) -> Option<i64> {
    let rest = reason.strip_prefix(RESTARTING_REASON_PREFIX)?;
    let bytes = rest.as_bytes();
    let mut n = 0i64;
    let mut i = 0usize;
    while i < bytes.len() && bytes[i].is_ascii_digit() && i < 6 {
        n = n * 10 + i64::from(bytes[i] - b'0');
        i += 1;
    }
    if i == 0 || &rest[i..] != " seconds" {
        return None;
    }
    Some(n)
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IngressShieldStatus {
    pub mode: String,
    pub override_mode: String,
    pub active: bool,
    pub until_unix: i64,
    pub difficulty: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IngressShieldSet {
    pub override_mode: String,
}

impl IngressShieldSet {
    /// Reports a known override (`"on"`, `"off"`, or `"auto"`).
    pub fn valid(&self) -> bool {
        matches!(self.override_mode.as_str(), "on" | "off" | "auto")
    }
}

// --- WireEncode / WireDecode ---

wire_struct!(PowChallenge {
    algorithm: "algorithm",
    prefix: "prefix"(bytes),
    difficulty: "difficulty",
    expires_in: "expires_in",
});

wire_struct!(IngressShieldStatus {
    mode: "mode",
    override_mode: "override",
    active: "active",
    until_unix: "until_unix"(omit),
    difficulty: "difficulty",
});

wire_struct!(IngressShieldSet {
    override_mode: "override",
});
