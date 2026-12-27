//! Update URL allowlist and SSRF mitigation policy (port of URL policy
//! functions in `client/updater.go`).

use std::net::IpAddr;

use url::{Host, Url};

use crate::Error;

/// Default production GitHub API base URL.
pub const DEFAULT_UPDATE_API_BASE: &str = "https://api.github.com";

/// Maximum number of HTTP redirects followed for update metadata and assets.
pub const MAX_UPDATE_REDIRECTS: usize = 10;

/// Policy governing permitted hosts, schemes, and local test origins for update requests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateUrlPolicy {
    api_base: String,
}

impl Default for UpdateUrlPolicy {
    fn default() -> Self {
        Self::production()
    }
}

impl UpdateUrlPolicy {
    /// Production policy trusting only `https://` GitHub and GitHub CDN hosts.
    #[must_use]
    pub fn production() -> Self {
        Self {
            api_base: DEFAULT_UPDATE_API_BASE.to_owned(),
        }
    }

    /// Creates a policy anchored to `api_base`.
    ///
    /// If `api_base` is a valid loopback HTTP/HTTPS origin, ONLY that exact
    /// normalized `(scheme, host, port)` origin is additionally trusted (for
    /// local tests). Setting an arbitrary remote host NEVER trusts it.
    #[must_use]
    pub fn with_api_base(api_base: impl Into<String>) -> Self {
        Self {
            api_base: api_base.into(),
        }
    }

    /// Returns the configured API base URL string.
    #[must_use]
    pub fn api_base(&self) -> &str {
        &self.api_base
    }

    /// Parses and validates `raw` against this policy.
    pub fn parse_url(&self, raw: &str) -> Result<Url, Error> {
        if raw.is_empty() {
            return Err(Error::UrlPolicy("invalid update URL".into()));
        }
        if has_raw_userinfo(raw) {
            return Err(Error::UrlPolicy("invalid update URL".into()));
        }
        let u = Url::parse(raw).map_err(|e| Error::UrlPolicy(format!("parse update URL: {e}")))?;
        self.validate_url(&u)?;
        Ok(u)
    }

    /// Validates an already-parsed URL against this policy.
    pub fn validate_url(&self, u: &Url) -> Result<(), Error> {
        if u.cannot_be_a_base() || !u.username().is_empty() || u.password().is_some() {
            return Err(Error::UrlPolicy("invalid update URL".into()));
        }
        let Some(host) = u.host() else {
            return Err(Error::UrlPolicy("invalid update URL".into()));
        };
        let host_display = host_without_brackets(&host);
        if host_display.is_empty() || !is_valid_host_syntax(&host_display) {
            return Err(Error::UrlPolicy("invalid update URL".into()));
        }
        if is_permitted_update_host(&host_display) {
            if u.scheme().eq_ignore_ascii_case("https") {
                return Ok(());
            }
            return Err(Error::UrlPolicy("update URL must use HTTPS".into()));
        }
        if self.is_configured_loopback_origin(u) {
            return Ok(());
        }
        Err(Error::UrlPolicy(format!(
            "update URL host {host_display:?} is not permitted"
        )))
    }

    /// Trusts ONLY the exact normalized loopback `(scheme, host, port)` of
    /// `self.api_base`, matching `isConfiguredLoopbackUpdateOrigin` in Go.
    fn is_configured_loopback_origin(&self, u: &Url) -> bool {
        if has_raw_userinfo(&self.api_base) {
            return false;
        }
        let Ok(base) = Url::parse(&self.api_base) else {
            return false;
        };
        if base.cannot_be_a_base() || !base.username().is_empty() || base.password().is_some() {
            return false;
        }
        let Some(base_host) = base.host() else {
            return false;
        };
        let Some(target_host) = u.host() else {
            return false;
        };
        let base_scheme = base.scheme().to_ascii_lowercase();
        if (base_scheme != "http" && base_scheme != "https")
            || base_scheme != u.scheme().to_ascii_lowercase()
        {
            return false;
        }
        let base_host_str = host_without_brackets(&base_host);
        let target_host_str = host_without_brackets(&target_host);
        if !is_valid_host_syntax(&base_host_str) || !is_valid_host_syntax(&target_host_str) {
            return false;
        }
        let norm_base = normalized_update_host(&base_host_str);
        let is_loopback = norm_base == "localhost"
            || norm_base.parse::<IpAddr>().ok().is_some_and(is_loopback_ip);
        if !is_loopback {
            return false;
        }
        let norm_target = normalized_update_host(&target_host_str);
        if norm_base != norm_target {
            return false;
        }
        match (update_origin_port(&base), update_origin_port(u)) {
            (Some(bp), Some(tp)) => bp == tp,
            _ => false,
        }
    }
}

/// Normalizes a hostname for update policy comparison (lowercased, at most one
/// trailing dot stripped, canonical IP formatting including IPv4-mapped IPv6).
#[must_use]
pub fn normalized_update_host(host: &str) -> String {
    let lower = host.to_ascii_lowercase();
    let trimmed = lower.strip_suffix('.').unwrap_or(&lower);
    let bare = trimmed
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(trimmed);
    if let Ok(ip) = bare.parse::<IpAddr>() {
        return canonical_ip(ip).to_string();
    }
    trimmed.to_owned()
}

/// Reports whether `host` is a permitted GitHub release/asset host.
#[must_use]
pub fn is_permitted_update_host(host: &str) -> bool {
    if !is_valid_host_syntax(host) {
        return false;
    }
    let host = normalized_update_host(host);
    host == "github.com"
        || host.ends_with(".github.com")
        || host == "githubusercontent.com"
        || host.ends_with(".githubusercontent.com")
}

fn is_valid_host_syntax(host: &str) -> bool {
    let trimmed = host.strip_suffix('.').unwrap_or(host);
    !trimmed.is_empty()
        && !trimmed.starts_with('.')
        && !trimmed.ends_with('.')
        && !trimmed.contains("..")
}

/// Validates a GitHub owner or repository name segment (`validRepoPart` in Go).
#[must_use]
pub fn valid_repo_part(part: &str) -> bool {
    if part.is_empty() || part == "." || part == ".." || part.len() > 100 {
        return false;
    }
    part.bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

fn canonical_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => IpAddr::V4(v4),
            None => IpAddr::V6(v6),
        },
        IpAddr::V4(v4) => IpAddr::V4(v4),
    }
}

fn is_loopback_ip(ip: IpAddr) -> bool {
    canonical_ip(ip).is_loopback()
}

fn host_without_brackets(host: &Host<&str>) -> String {
    match host {
        Host::Domain(d) => (*d).to_owned(),
        Host::Ipv4(v4) => v4.to_string(),
        Host::Ipv6(v6) => canonical_ip(IpAddr::V6(*v6)).to_string(),
    }
}

fn update_origin_port(u: &Url) -> Option<u16> {
    if let Some(port) = u.port() {
        return (port != 0).then_some(port);
    }
    match u.scheme().to_ascii_lowercase().as_str() {
        "http" => Some(80),
        "https" => Some(443),
        _ => None,
    }
}

pub(crate) fn has_raw_userinfo(raw: &str) -> bool {
    let trimmed = raw.trim_start();
    let authority_start = if let Some(after_slashes) = trimmed.strip_prefix("//") {
        after_slashes
    } else if let Some((scheme, after_scheme)) = trimmed.split_once("://")
        && !scheme.is_empty()
        && scheme
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
    {
        after_scheme
    } else {
        return false;
    };
    let authority_start = authority_start.trim_start_matches(['/', '\\']);
    let authority_end = authority_start
        .find(['/', '?', '#', '\\'])
        .unwrap_or(authority_start.len());
    authority_start[..authority_end].contains('@')
}
