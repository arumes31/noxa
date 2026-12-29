//! The versions of noXa builds and how they compare.
//!
//! Release tags provide stable semantic versions. Development builds add
//! the Git revision and, when needed, a source fingerprint.

use std::cmp::Ordering;
use std::fmt;

mod detect;

pub use detect::{
    DetectError, current, current_with, detect, development_version, development_version_for_base,
    next_release, next_release_for_tags, read_base_version, reader_fingerprint,
    release_module_version, short, source_fingerprint, string,
};

/// The release line used by unstamped builds. rust/golden/version/golden.txt
/// holds Go's, so the two cannot differ.
pub const DECLARED_RELEASE: &str = "0.7.1";

/// Default development version for unstamped builds.
pub const DEFAULT_VERSION: &str = "0.7.1-dev";

/// GitHub "owner/repo" slug used for client auto-updates.
pub const UPDATE_REPO: &str = match option_env!("NOXA_UPDATE_REPO") {
    Some(repo) if !repo.is_empty() => repo,
    _ => "arumes31/noxa",
};

/// Comma-separated, base64-encoded Ed25519 public keys trusted to authenticate
/// client update manifests. Defaults to empty so non-release builds fail closed.
pub const UPDATE_PUBLIC_KEYS: &str = match option_env!("NOXA_UPDATE_PUBLIC_KEYS") {
    Some(keys) => keys,
    None => "",
};

/// Disables the recommended client version.
pub const CLIENT_RECOMMENDED_NONE: &str = "none";

pub(crate) fn normalize(value: &str) -> &str {
    let value = value.trim();
    value.strip_prefix('v').unwrap_or(value)
}

/// Go's `strconv.Atoi` without its error. Go reads the digits from the
/// left and stops at the first overflow with the limit, before it sees a
/// later character that is no digit; that character first gives zero.
fn atoi_or_limit(text: &str) -> i64 {
    let (negative, digits) = match text.as_bytes().first() {
        Some(b'-') => (true, &text[1..]),
        Some(b'+') => (false, &text[1..]),
        _ => (false, text),
    };
    let limit = if negative { i64::MIN } else { i64::MAX };
    if digits.is_empty() {
        return 0;
    }
    let mut n: u64 = 0;
    for b in digits.bytes() {
        if !b.is_ascii_digit() {
            return 0;
        }
        match n
            .checked_mul(10)
            .and_then(|n| n.checked_add(u64::from(b - b'0')))
        {
            Some(next) => n = next,
            None => return limit,
        }
    }
    match (negative, i64::try_from(n)) {
        (false, Ok(n)) => n,
        (true, _) if n <= 1 << 63 => 0i64.wrapping_sub_unsigned(n),
        _ => limit,
    }
}

/// Splits a version into its stable numeric base and legacy numeric build
/// metadata. For example, "v0.4.0+87" returns ("0.4.0", 87).
pub fn parse(value: &str) -> (&str, i64) {
    let value = normalize(value);
    let (main, metadata) = value.split_once('+').unwrap_or((value, ""));
    let base = main.split_once('-').map_or(main, |(base, _)| base);
    let build = metadata.split('.').next().unwrap_or("");
    (base, atoi_or_limit(build))
}

pub(crate) struct Semver<'a> {
    pub(crate) numbers: [i64; 3],
    pub(crate) prerelease: Vec<&'a str>,
}

fn valid_identifiers<'a>(
    mut values: impl Iterator<Item = &'a str>,
    reject_leading_zero: bool,
) -> bool {
    values.all(|value| {
        let numeric = value.bytes().all(|b| b.is_ascii_digit());
        !value.is_empty()
            && value
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
            && !(reject_leading_zero && numeric && value.len() > 1 && value.starts_with('0'))
    })
}

pub(crate) fn semver(value: &str) -> Option<Semver<'_>> {
    let value = normalize(value);
    let (main, metadata) = match value.split_once('+') {
        Some((main, metadata)) => (main, Some(metadata)),
        None => (value, None),
    };
    let (core, prerelease) = match main.split_once('-') {
        Some((core, prerelease)) => (core, Some(prerelease)),
        None => (main, None),
    };
    let parts: Vec<&str> = core.split('.').collect();
    if parts.len() != 3 {
        return None;
    }
    let mut numbers = [0; 3];
    for (number, part) in numbers.iter_mut().zip(parts) {
        let plain = !part.is_empty()
            && !(part.len() > 1 && part.starts_with('0'))
            && part.bytes().all(|b| b.is_ascii_digit());
        if !plain {
            return None;
        }
        *number = part.parse().ok()?;
    }
    let prerelease: Vec<&str> = prerelease.map_or(Vec::new(), |text| text.split('.').collect());
    let valid = valid_identifiers(prerelease.iter().copied(), true)
        && metadata.is_none_or(|text| valid_identifiers(text.split('.'), false));
    valid.then_some(Semver {
        numbers,
        prerelease,
    })
}

fn compare_prerelease(a: &[&str], b: &[&str]) -> Ordering {
    match (a.is_empty(), b.is_empty()) {
        (true, true) => return Ordering::Equal,
        (true, false) => return Ordering::Greater,
        (false, true) => return Ordering::Less,
        (false, false) => {}
    }
    for (a, b) in a.iter().zip(b) {
        if a == b {
            continue;
        }
        return match (a.parse::<i64>(), b.parse::<i64>()) {
            (Ok(a), Ok(b)) => a.cmp(&b),
            (Ok(_), Err(_)) => Ordering::Less,
            (Err(_), Ok(_)) => Ordering::Greater,
            (Err(_), Err(_)) => a.cmp(b),
        };
    }
    a.len().cmp(&b.len())
}

/// Reports whether release `a` is newer than version `b`. It follows SemVer
/// precedence, so build metadata does not affect ordering. A version that
/// is none is not newer and not older than any.
pub fn compare(a: &str, b: &str) -> bool {
    let (Some(a), Some(b)) = (semver(a), semver(b)) else {
        return false;
    };
    let order = a.numbers.cmp(&b.numbers);
    order.then_with(|| compare_prerelease(&a.prerelease, &b.prerelease)) == Ordering::Greater
}

/// Reports whether `value` is a valid semantic prerelease.
pub fn is_prerelease(value: &str) -> bool {
    semver(value).is_some_and(|parsed| !parsed.prerelease.is_empty())
}

/// Reports whether `value` is a valid semantic version without a prerelease
/// part. Development builds are prereleases.
pub fn is_release(value: &str) -> bool {
    semver(value).is_some_and(|parsed| parsed.prerelease.is_empty())
}

/// A configured version that is none. The texts are Go's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    ClientMinimum,
    ClientRecommended,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::ClientMinimum => {
                "client_min_version must be 0.0.0, 9.9.9 (a known server version), or a semantic version"
            }
            Self::ClientRecommended => {
                "client_recommended_version must be empty (the server version), none, or a semantic version"
            }
        })
    }
}

impl std::error::Error for Error {}

/// A native-client admission policy. Its default allows every version;
/// structural wire validation still applies independently.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ClientMinimum {
    required: String,
}

impl ClientMinimum {
    /// Resolves the exact sentinel 9.9.9 against the running server's
    /// version. All other values are concrete SemVer minima, except the
    /// exact opt-out 0.0.0. Build metadata never affects precedence.
    pub fn new(configured: &str, server_version: &str) -> Result<Self, Error> {
        if configured == "0.0.0" {
            return Ok(Self::default());
        }
        let configured = if configured == "9.9.9" {
            server_version
        } else {
            configured
        };
        if semver(configured).is_none() {
            return Err(Error::ClientMinimum);
        }
        Ok(Self {
            required: normalize(configured).into(),
        })
    }

    /// Returns a human-readable reason, or "" for a client that may connect.
    /// Missing and unparseable client versions are rejected whenever a
    /// minimum is enabled. Callers must apply their wire length and
    /// control-character checks first.
    pub fn rejection(&self, client_version: &str) -> String {
        let allowed = self.required.is_empty()
            || semver(client_version).is_some() && !compare(&self.required, client_version);
        if allowed {
            return String::new();
        }
        let installed = if client_version.is_empty() {
            "unknown"
        } else {
            client_version
        };
        format!(
            "client version rejected: installed {installed}; required >={}; update noXa to connect",
            self.required
        )
    }

    /// The normalized minimum, or "" when every version is allowed.
    pub fn required(&self) -> &str {
        &self.required
    }
}

/// Resolves client_recommended_version: empty means the running server's
/// own version, "none" disables, anything else must be a semantic version.
/// Clients below it update in the background. A server version that is not
/// a plain release (dev builds) recommends nothing.
pub fn client_recommended<'a>(
    configured: &'a str,
    server_version: &'a str,
) -> Result<&'a str, Error> {
    match configured {
        CLIENT_RECOMMENDED_NONE => Ok(""),
        "" if is_release(server_version) => Ok(normalize(server_version)),
        "" => Ok(""),
        _ if semver(configured).is_some() => Ok(normalize(configured)),
        _ => Err(Error::ClientRecommended),
    }
}

/// One complete, format-independent build identity.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Metadata {
    pub version: String,
    pub build: String,
    pub commit: String,
    pub build_date: String,
    pub dirty: bool,
}

impl Metadata {
    /// The same canonical identity as `to_string`. It remains as a named
    /// method for compatibility with the existing client API.
    pub fn short(&self) -> String {
        self.to_string()
    }
}

/// The canonical semantic version.
impl fmt::Display for Metadata {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let version = normalize(&self.version);
        if version.is_empty() || version.starts_with("0.0.0") {
            return write!(f, "{DECLARED_RELEASE}-dev+unknown");
        }
        f.write_str(version)
    }
}
