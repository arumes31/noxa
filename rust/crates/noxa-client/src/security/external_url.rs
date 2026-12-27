//! Strict external URL allowlist validation (port of `client/external_url.go`).

/// Accepts only absolute `http` or `https` URLs with a non-empty host and no
/// opaque body or control bytes, returning the normalized form matching Go's
/// `net/url.Parse` + `u.String()`.
pub fn external_url(raw: &str) -> Option<String> {
    if raw.is_empty() {
        return None;
    }
    // Reject ASCII control characters (`0x00..=0x1F`, `0x7F`) just like Go's
    // `net/url.Parse` (`invalid control character in URL`).
    if raw.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return None;
    }
    // Extract scheme before ':'.
    let colon = raw.find(':')?;
    let scheme_raw = &raw[..colon];
    if !scheme_raw.eq_ignore_ascii_case("http") && !scheme_raw.eq_ignore_ascii_case("https") {
        return None;
    }
    let scheme = scheme_raw.to_ascii_lowercase();
    let rest = &raw[colon + 1..];
    // Must start with "//" (rejects opaque forms like "https:example.com").
    let after_slashes = rest.strip_prefix("//")?;
    // Split authority from path/query/fragment.
    let auth_end = after_slashes
        .find(['/', '?', '#'])
        .unwrap_or(after_slashes.len());
    let authority = &after_slashes[..auth_end];
    let suffix = &after_slashes[auth_end..];

    // Strip optional userinfo (`user@host`).
    let hostport = match authority.rfind('@') {
        Some(at) => &authority[at + 1..],
        None => authority,
    };
    if hostport.is_empty() {
        return None;
    }

    // Validate host and optional port matching Go's `url.Parse` + `u.Hostname()`.
    if let Some(bracketed) = hostport.strip_prefix('[') {
        let end = bracketed.find(']')?;
        let host = &bracketed[..end];
        if host.is_empty() || host.contains('[') || host.contains(']') {
            return None;
        }
        let after_bracket = &bracketed[end + 1..];
        if !after_bracket.is_empty() {
            let port = after_bracket.strip_prefix(':')?;
            if !port.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
        }
    } else {
        if hostport.contains('[') || hostport.contains(']') {
            return None;
        }
        let host = match hostport.rfind(':') {
            Some(c) => {
                let port = &hostport[c + 1..];
                if !port.bytes().all(|b| b.is_ascii_digit()) {
                    return None;
                }
                &hostport[..c]
            }
            None => hostport,
        };
        if host.is_empty() || host.contains(':') {
            return None;
        }
        // Reject invalid percent-escapes in host (Go `net/url.parseHost`).
        if !valid_percent_escapes(host) {
            return None;
        }
    }

    // Validate percent-escapes in userinfo / path / query? Go's `url.Parse`
    // rejects malformed `%` escapes in userinfo and path.
    if let Some(at) = authority.rfind('@')
        && !valid_percent_escapes(&authority[..at])
    {
        return None;
    }
    let path_end = suffix.find(['?', '#']).unwrap_or(suffix.len());
    if !valid_percent_escapes(&suffix[..path_end]) {
        return None;
    }

    // Go's `url.URL.String()` lowercases only the scheme and preserves the
    // authority/path/query/fragment without inventing a trailing `/`.
    Some(format!("{scheme}://{after_slashes}"))
}

fn valid_percent_escapes(s: &str) -> bool {
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len()
                || !bytes[i + 1].is_ascii_hexdigit()
                || !bytes[i + 2].is_ascii_hexdigit()
            {
                return false;
            }
            i += 3;
        } else {
            i += 1;
        }
    }
    true
}
