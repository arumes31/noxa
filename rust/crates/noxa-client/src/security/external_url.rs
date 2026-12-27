//! Strict external URL allowlist validation (port of `client/external_url.go`).

use std::fmt::Write as _;
use std::net::Ipv6Addr;

/// Accepts only absolute `http` or `https` URLs with a valid non-empty host
/// and no opaque body or control bytes, returning the normalized form matching
/// Go's `net/url.Parse` + `u.String()` (strict RFC 3986 authority validation
/// plus percent-encoding of unsafe bytes in path and fragment).
pub fn external_url(raw: &str) -> Option<String> {
    if raw.is_empty() {
        return None;
    }
    // Reject ASCII control characters (`0x00..=0x1F`, `0x7F`) just like Go's
    // `net/url.Parse` (`invalid control character in URL`).
    if raw.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return None;
    }

    // Split optional fragment (`#...`) first, matching Go `url.Parse`.
    let (before_frag, frag) = match raw.split_once('#') {
        Some((head, f)) => (head, Some(f)),
        None => (raw, None),
    };

    // Extract scheme before ':'.
    let colon = before_frag.find(':')?;
    let scheme_raw = &before_frag[..colon];
    if !scheme_raw.eq_ignore_ascii_case("http") && !scheme_raw.eq_ignore_ascii_case("https") {
        return None;
    }
    let scheme = scheme_raw.to_ascii_lowercase();
    let rest = &before_frag[colon + 1..];

    // Must start with "//" (rejects opaque forms like "https:example.com").
    let after_slashes = rest.strip_prefix("//")?;

    // Split optional query (`?...`).
    let (before_query, query) = match after_slashes.split_once('?') {
        Some((head, q)) => (head, Some(q)),
        None => (after_slashes, None),
    };

    // Split authority from path.
    let (authority, path) = match before_query.find('/') {
        Some(idx) => (&before_query[..idx], &before_query[idx..]),
        None => (before_query, ""),
    };

    // Validate optional userinfo (`user[:pass]@host`).
    let (userinfo, hostport) = match authority.rfind('@') {
        Some(at) => {
            let ui = &authority[..at];
            if !valid_userinfo(ui) {
                return None;
            }
            (Some(ui), &authority[at + 1..])
        }
        None => (None, authority),
    };
    if hostport.is_empty() {
        return None;
    }

    // Validate host and optional port strictly (RFC 3986 + Go `net/url.parseHost`).
    validate_hostport(hostport)?;

    // Validate percent-escapes in path and fragment (Go rejects malformed `%XX`).
    if !valid_percent_escapes(path) {
        return None;
    }
    if let Some(f) = frag
        && !valid_percent_escapes(f)
    {
        return None;
    }

    // Reconstruct normalized URL matching Go's `u.String()`:
    // lowercased scheme, validated authority, percent-encoded path & fragment,
    // verbatim query.
    let mut out = String::with_capacity(raw.len() + 16);
    out.push_str(&scheme);
    out.push_str("://");
    if let Some(ui) = userinfo {
        out.push_str(ui);
        out.push('@');
    }
    out.push_str(hostport);
    if !path.is_empty() {
        escape_preserving_pct(&mut out, path, false);
    }
    if let Some(q) = query {
        out.push('?');
        out.push_str(q);
    }
    if let Some(f) = frag {
        out.push('#');
        escape_preserving_pct(&mut out, f, true);
    }
    Some(out)
}

/// Validates RFC 3986 / Go `net/url.validUserinfo` characters and `%XX` escapes.
fn valid_userinfo(s: &str) -> bool {
    if !valid_percent_escapes(s) {
        return false;
    }
    s.bytes().all(|b| {
        b.is_ascii_alphanumeric()
            || matches!(
                b,
                b'-' | b'.'
                    | b'_'
                    | b':'
                    | b'~'
                    | b'!'
                    | b'$'
                    | b'&'
                    | b'\''
                    | b'('
                    | b')'
                    | b'*'
                    | b'+'
                    | b','
                    | b';'
                    | b'='
                    | b'%'
            )
    })
}

/// Validates a host[:port] authority component against RFC 3986 and Go's
/// `net/url.parseHost`.
fn validate_hostport(hostport: &str) -> Option<()> {
    if let Some(bracketed) = hostport.strip_prefix('[') {
        let end = bracketed.find(']')?;
        let inner = &bracketed[..end];
        let after_bracket = &bracketed[end + 1..];
        if !after_bracket.is_empty() {
            let port = after_bracket.strip_prefix(':')?;
            if !port.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
        }
        validate_bracketed_ipv6(inner)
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
        validate_reg_name(host)
    }
}

/// Validates an IPv6 literal inside `[...]`, with optional RFC 6874 `%25<zone>`.
fn validate_bracketed_ipv6(inner: &str) -> Option<()> {
    if inner.is_empty() {
        return None;
    }
    let ip_part = if let Some(pct_idx) = inner.find('%') {
        let after_pct = &inner[pct_idx..];
        let zone = after_pct.strip_prefix("%25")?;
        if zone.is_empty() || !valid_percent_escapes(zone) {
            return None;
        }
        if !zone
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~' | b'%'))
        {
            return None;
        }
        &inner[..pct_idx]
    } else {
        inner
    };
    ip_part.parse::<Ipv6Addr>().ok()?;
    Some(())
}

/// Validates a non-bracketed hostname (`reg-name`), rejecting whitespace,
/// backslashes, quotes, brackets, control bytes, and disallowed RFC 3986
/// delimiters while preserving IDN non-ASCII UTF-8 and valid percent-escapes.
fn validate_reg_name(host: &str) -> Option<()> {
    if !valid_percent_escapes(host) {
        return None;
    }
    let bytes = host.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'%' {
            let decoded = (hex_val(bytes[i + 1])? << 4) | hex_val(bytes[i + 2])?;
            if decoded <= 0x20
                || decoded == 0x7f
                || matches!(
                    decoded,
                    b'"' | b'\\' | b'<' | b'>' | b'/' | b'?' | b'#' | b'@' | b'[' | b']'
                )
            {
                return None;
            }
            i += 3;
            continue;
        }
        if b.is_ascii() {
            let ok = b.is_ascii_alphanumeric()
                || matches!(
                    b,
                    b'-' | b'.'
                        | b'_'
                        | b'~'
                        | b'!'
                        | b'$'
                        | b'&'
                        | b'\''
                        | b'('
                        | b')'
                        | b'*'
                        | b'+'
                        | b','
                        | b';'
                        | b'='
                );
            if !ok {
                return None;
            }
        }
        i += 1;
    }
    Some(())
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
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

/// Appends `s` to `out`, preserving valid `%XX` escapes and percent-encoding
/// unsafe/non-ASCII bytes matching Go's `url.URL.String()` path/fragment rules.
fn escape_preserving_pct(out: &mut String, s: &str, is_fragment: bool) {
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'%'
            && i + 2 < bytes.len()
            && bytes[i + 1].is_ascii_hexdigit()
            && bytes[i + 2].is_ascii_hexdigit()
        {
            out.push('%');
            out.push(bytes[i + 1] as char);
            out.push(bytes[i + 2] as char);
            i += 3;
            continue;
        }
        let unescaped = b.is_ascii_alphanumeric()
            || matches!(
                b,
                b'-' | b'_'
                    | b'.'
                    | b'~'
                    | b'!'
                    | b'$'
                    | b'&'
                    | b'\''
                    | b'('
                    | b')'
                    | b'*'
                    | b'+'
                    | b','
                    | b';'
                    | b'='
                    | b':'
                    | b'@'
                    | b'/'
            )
            || (is_fragment && b == b'?');
        if unescaped {
            out.push(b as char);
        } else {
            let _ = write!(out, "%{b:02X}");
        }
        i += 1;
    }
}
