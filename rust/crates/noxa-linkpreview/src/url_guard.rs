//! URL validation, SSRF host checks, public-suffix site keys, MIME parsing,
//! and text truncation matching `internal/linkpreview`.

use std::net::IpAddr;

use noxa_netproto::LinkPreviewRequest;
use url::Url;

use crate::{Error, MAX_URL_BYTES};

/// Validates that `value` is a public HTTPS URL suitable for server-side
/// fetching: length <= 2048, `https://` scheme, non-empty host, no userinfo,
/// omitted or explicit port 443, non-opaque, not localhost/`.local`/single-label,
/// and if an IP literal, globally routable per [`noxa_netguard::public_in_zone`].
/// Strips any URL fragment.
pub fn page_url(value: &str) -> Result<Url, Error> {
    if value.len() > MAX_URL_BYTES {
        return Err(Error::Unavailable);
    }
    if value.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err(Error::Unavailable);
    }
    // Require explicit `https://` (case-insensitive scheme, non-opaque, no leading space).
    let rest = strip_https_prefix(value).ok_or(Error::Unavailable)?;
    let authority = raw_authority(rest);
    if authority.is_empty() || authority.contains('@') || authority.contains('\\') {
        return Err(Error::Unavailable);
    }
    if let Some(port) = raw_authority_port(authority)?
        && !port.is_empty()
        && port != "443"
    {
        return Err(Error::Unavailable);
    }

    let mut parsed = Url::parse(value).map_err(|_| Error::Unavailable)?;
    if parsed.scheme() != "https"
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.port().is_some()
    {
        return Err(Error::Unavailable);
    }
    let raw_host = parsed.host_str().ok_or(Error::Unavailable)?;
    if raw_host.is_empty() {
        return Err(Error::Unavailable);
    }
    let host = unbracket_lowercase_trim_dot(raw_host);
    if host.is_empty()
        || host == "localhost"
        || host.ends_with(".localhost")
        || host.ends_with(".local")
        || (!host.contains('.') && !host.contains(':'))
    {
        return Err(Error::Unavailable);
    }
    let (addr_part, zone) = host.split_once('%').unwrap_or((&host, ""));
    if let Ok(ip) = addr_part.parse::<IpAddr>()
        && !noxa_netguard::public_in_zone(ip, zone)
    {
        return Err(Error::Unavailable);
    }
    parsed.set_fragment(None);
    Ok(parsed)
}

/// Checks whether a raw HTTPS URL string contains an explicit port (including `:443`).
pub(crate) fn has_explicit_port(value: &str) -> Result<bool, Error> {
    let rest = strip_https_prefix(value).ok_or(Error::Unavailable)?;
    let authority = raw_authority(rest);
    Ok(raw_authority_port(authority)?.is_some_and(|p| !p.is_empty()))
}

/// Extracts the raw host portion from an `https://` URL before lowercasing.
pub(crate) fn raw_https_host(value: &str) -> Option<&str> {
    let rest = strip_https_prefix(value)?;
    let authority = raw_authority(rest);
    if authority.contains('@') {
        return None;
    }
    if let Some(after_open) = authority.strip_prefix('[') {
        let close = after_open.find(']')?;
        return Some(&after_open[..close]);
    }
    Some(
        authority
            .split_once(':')
            .map_or(authority, |(host, _)| host),
    )
}

/// Returns `Some(rest)` when `value` starts with `https://` (ASCII case-insensitive).
pub(crate) fn strip_https_prefix(value: &str) -> Option<&str> {
    let prefix = value.get(..8)?;
    if prefix.eq_ignore_ascii_case("https://") {
        Some(&value[8..])
    } else {
        None
    }
}

pub(crate) fn raw_authority(after_scheme: &str) -> &str {
    let end = after_scheme
        .find(['/', '?', '#'])
        .unwrap_or(after_scheme.len());
    &after_scheme[..end]
}

/// Extracts the raw port text after `:` in an authority (without userinfo).
/// Returns `Ok(None)` if no colon/port is present, `Ok(Some(port))` if present,
/// or `Err` for malformed bracketed IPv6.
fn raw_authority_port(authority: &str) -> Result<Option<&str>, Error> {
    if let Some(after_open) = authority.strip_prefix('[') {
        let close = after_open.find(']').ok_or(Error::Unavailable)?;
        let tail = &after_open[close + 1..];
        if tail.is_empty() {
            return Ok(None);
        }
        let port = tail.strip_prefix(':').ok_or(Error::Unavailable)?;
        return Ok(Some(port));
    }
    if let Some((_, port)) = authority.split_once(':') {
        return Ok(Some(port));
    }
    Ok(None)
}

pub(crate) fn unbracket_lowercase_trim_dot(raw_host: &str) -> String {
    let unbracketed = raw_host
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(raw_host);
    let lower = unbracketed.to_ascii_lowercase();
    lower.strip_suffix('.').unwrap_or(&lower).to_owned()
}

/// Returns the site key for a `web` or `image` preview request, or `""` for
/// fixed providers. Ensures one slow site (and all its subdomains) holds at
/// most one slot.
pub fn site_key(req: &LinkPreviewRequest) -> String {
    if req.provider != "web" && req.provider != "image" {
        return String::new();
    }
    match Url::parse(&req.resource) {
        Ok(u) => site_of(&u),
        Err(_) => req.resource.clone(),
    }
}

/// Computes the eTLD+1 site identifier of `url`, falling back to the
/// normalized hostname when no public suffix applies.
pub fn site_of(url: &Url) -> String {
    let Some(raw_host) = url.host_str() else {
        return String::new();
    };
    let host = unbracket_lowercase_trim_dot(raw_host);
    if host.is_empty() {
        return host;
    }
    if let Some(domain) = psl::domain(host.as_bytes())
        && let Ok(site) = std::str::from_utf8(domain.as_bytes())
    {
        return site.to_owned();
    }
    host
}

/// Trims Unicode whitespace (matching Go's `strings.TrimSpace`) and caps the
/// result at `limit` Unicode scalar values.
pub fn limit_preview_text(value: &str, limit: usize) -> String {
    let trimmed = value.trim();
    if trimmed.chars().count() <= limit {
        return trimmed.to_owned();
    }
    trimmed.chars().take(limit).collect()
}

/// Parses the media type (`type/subtype`, lowercased) from a `Content-Type`
/// header value, matching Go's `mime.ParseMediaType` on the returned `mediatype`.
/// Returns `None` if the header is empty or syntactically invalid.
pub fn parse_media_type(value: &str) -> Option<String> {
    let (base, rest) = match value.split_once(';') {
        Some((b, r)) => (b.trim(), Some(r)),
        None => (value.trim(), None),
    };
    let (major, minor) = base.split_once('/')?;
    let major = major.trim();
    let minor = minor.trim();
    if !is_mime_token(major) || !is_mime_token(minor) {
        return None;
    }
    if let Some(params) = rest
        && !validate_mime_params(params)
    {
        return None;
    }
    Some(format!(
        "{}/{}",
        major.to_ascii_lowercase(),
        minor.to_ascii_lowercase()
    ))
}

fn is_mime_token(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(is_tspecial_safe_token_byte)
}

fn is_tspecial_safe_token_byte(b: u8) -> bool {
    b > 0x20
        && b < 0x7f
        && !matches!(
            b,
            b'(' | b')'
                | b'<'
                | b'>'
                | b'@'
                | b','
                | b';'
                | b':'
                | b'\\'
                | b'"'
                | b'/'
                | b'['
                | b']'
                | b'?'
                | b'='
        )
}

fn validate_mime_params(mut rest: &str) -> bool {
    loop {
        rest = rest.trim_start();
        if rest.is_empty() {
            return true;
        }
        let Some((name, after_eq)) = rest.split_once('=') else {
            return false;
        };
        let name = name.trim();
        if !is_mime_token(name) {
            return false;
        }
        let after_eq = after_eq.trim_start();
        if let Some(quoted) = after_eq.strip_prefix('"') {
            let mut chars = quoted.char_indices();
            let mut closed = None;
            let mut escaped = false;
            for (idx, ch) in chars.by_ref() {
                if escaped {
                    escaped = false;
                } else if ch == '\\' {
                    escaped = true;
                } else if ch == '"' {
                    closed = Some(idx);
                    break;
                }
            }
            let Some(end_quote) = closed else {
                return false;
            };
            let tail = quoted[end_quote + 1..].trim_start();
            if tail.is_empty() {
                return true;
            }
            let Some(next) = tail.strip_prefix(';') else {
                return false;
            };
            rest = next;
        } else {
            let (val, next) = match after_eq.split_once(';') {
                Some((v, n)) => (v.trim_end(), Some(n)),
                None => (after_eq.trim_end(), None),
            };
            if !is_mime_token(val) {
                return false;
            }
            match next {
                Some(n) => rest = n,
                None => return true,
            }
        }
    }
}

/// Encodes `(key, value)` query pairs identically to Go's `url.Values.Encode()`
/// (sorted by key, percent-encoded with space as `+`).
pub(crate) fn encode_query_sorted(pairs: &[(&str, &str)]) -> String {
    let mut sorted: Vec<(&str, &str)> = pairs.to_vec();
    sorted.sort_by_key(|(k, _)| *k);
    let mut serializer = url::form_urlencoded::Serializer::new(String::new());
    for (k, v) in sorted {
        serializer.append_pair(k, v);
    }
    serializer.finish()
}
