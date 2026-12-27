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
        if host_display.is_empty() {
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
        let norm_base = normalized_update_host(&host_without_brackets(&base_host));
        let is_loopback = norm_base == "localhost"
            || norm_base.parse::<IpAddr>().ok().is_some_and(is_loopback_ip);
        if !is_loopback {
            return false;
        }
        let norm_target = normalized_update_host(&host_without_brackets(&target_host));
        if norm_base != norm_target {
            return false;
        }
        match (update_origin_port(&base), update_origin_port(u)) {
            (Some(bp), Some(tp)) => bp == tp,
            _ => false,
        }
    }
}

/// Normalizes a hostname for update policy comparison (lowercased, trailing dot
/// stripped, canonical IP formatting including IPv4-mapped IPv6).
#[must_use]
pub fn normalized_update_host(host: &str) -> String {
    let trimmed = host.trim_end_matches('.').to_ascii_lowercase();
    let bare = trimmed
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(&trimmed);
    if let Ok(ip) = bare.parse::<IpAddr>() {
        return canonical_ip(ip).to_string();
    }
    trimmed
}

/// Reports whether `host` is a permitted GitHub release/asset host.
#[must_use]
pub fn is_permitted_update_host(host: &str) -> bool {
    let host = normalized_update_host(host);
    host == "github.com"
        || host.ends_with(".github.com")
        || host == "githubusercontent.com"
        || host.ends_with(".githubusercontent.com")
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

fn has_raw_userinfo(raw: &str) -> bool {
    let Some((_, after_scheme)) = raw.split_once("://") else {
        return false;
    };
    let authority_end = after_scheme
        .find(['/', '?', '#'])
        .unwrap_or(after_scheme.len());
    after_scheme[..authority_end].contains('@')
}
