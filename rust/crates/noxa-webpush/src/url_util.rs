//! URL validation, VAPID audience origin extraction, and proxy host/address
//! helpers matching Go's `net/url` and `net/netip` behavior.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use url::Url;

/// Checks whether `endpoint` satisfies `Subscription::validate`'s URL rules
/// (matching Go's `url.Parse` + scheme/host/user/fragment/length checks).
pub(crate) fn validate_endpoint(endpoint: &str) -> bool {
    if endpoint.len() > 1024 {
        return false;
    }
    // Reject ASCII control characters and whitespace (`url::Url` strips leading/
    // trailing ASCII whitespace and tabs/newlines, whereas Go's net/url.Parse
    // rejects control chars and refuses leading whitespace in scheme / spaces
    // in host).
    if endpoint.bytes().any(|b| b <= 0x20 || b == 0x7f) {
        return false;
    }
    // Check raw scheme and authority before WHATWG url::Url parses backslashes
    // as `/` or normalizes away empty userinfo `@`.
    let Some((scheme_raw, after_scheme)) = endpoint.split_once("://") else {
        return false;
    };
    if !scheme_raw.eq_ignore_ascii_case("https") {
        return false;
    }
    let authority = after_scheme.split(['/', '?', '#']).next().unwrap_or("");
    // Reject empty authority (`https:///path`), empty host before port
    // (`https://:443/path`), any userinfo including empty `@`, and `\` (which
    // WHATWG url::Url treats as a path separator).
    if authority.is_empty()
        || authority.contains('@')
        || authority.contains('\\')
        || authority.starts_with(':')
    {
        return false;
    }
    if has_malformed_percent_escape(endpoint) {
        return false;
    }
    let Ok(parsed) = Url::parse(endpoint) else {
        return false;
    };
    if parsed.scheme() != "https" {
        return false;
    }
    if parsed.host_str().is_none_or(str::is_empty) {
        return false;
    }
    // Go checks `u.Fragment != ""` (an empty trailing `#` has Fragment == "").
    if parsed.fragment().is_some_and(|f| !f.is_empty()) {
        return false;
    }
    true
}

/// Returns `u.Scheme + "://" + u.Host` matching Go's `VAPID.token`.
/// Preserves explicit ports (including `:443`) and host spelling.
pub(crate) fn endpoint_origin(endpoint: &str) -> Result<String, String> {
    if endpoint.bytes().any(|b| b <= 0x20 || b == 0x7f) {
        return Err("invalid control or whitespace character in URL".into());
    }
    if has_malformed_percent_escape(endpoint) {
        return Err("invalid URL escape".into());
    }
    let parsed = Url::parse(endpoint).map_err(|e| e.to_string())?;
    let scheme = parsed.scheme();
    let host = if let Some((scheme_raw, rest)) = endpoint.split_once("://") {
        if scheme_raw.contains('\\') {
            return Err("invalid backslash in URL scheme".into());
        }
        let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
        if authority.contains('\\') {
            return Err("invalid backslash in URL authority".into());
        }
        authority
            .rsplit_once('@')
            .map_or(authority, |(_, host)| host)
    } else {
        parsed.host_str().unwrap_or("")
    };
    Ok(format!("{scheme}://{host}"))
}

fn has_malformed_percent_escape(s: &str) -> bool {
    // Go's url.Parse validates percent-escapes in path and fragment (not query).
    let before_query = s.split('?').next().unwrap_or(s);
    let check = |part: &str| {
        let bytes = part.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'%' {
                if i + 2 >= bytes.len()
                    || !bytes[i + 1].is_ascii_hexdigit()
                    || !bytes[i + 2].is_ascii_hexdigit()
                {
                    return true;
                }
                i += 3;
            } else {
                i += 1;
            }
        }
        false
    };
    if check(before_query) {
        return true;
    }
    if let Some((_, frag)) = s.split_once('#') {
        return check(frag);
    }
    false
}

fn parse_ip_with_zone(s: &str) -> Option<(IpAddr, &str)> {
    if s.contains(':') {
        let (addr_part, zone) = match s.split_once('%') {
            Some((addr, zone)) => {
                if zone.is_empty() {
                    return None;
                }
                (addr, zone)
            }
            None => (s, ""),
        };
        let v6: Ipv6Addr = addr_part.parse().ok()?;
        Some((IpAddr::V6(v6), zone))
    } else {
        let v4: Ipv4Addr = s.parse().ok()?;
        Some((IpAddr::V4(v4), ""))
    }
}

/// Screens the destination host of a proxied delivery: rejects empty hosts,
/// `localhost` / `*.localhost`, and non-public IP literals (without DNS).
#[must_use]
pub fn proxy_target_allowed(host: &str) -> bool {
    let lower = host.to_ascii_lowercase();
    let host = lower.strip_suffix('.').unwrap_or(&lower);
    if host.is_empty() || host == "localhost" || host.ends_with(".localhost") {
        return false;
    }
    if let Some((ip, zone)) = parse_ip_with_zone(host) {
        return noxa_netguard::public_in_zone(ip, zone);
    }
    true
}

/// Canonical `host:port` dial address for a proxy URL, mirroring Go's
/// `proxyDialAddr` (`strings.ToLower(net.JoinHostPort(u.Hostname(), port))`).
#[must_use]
pub fn proxy_dial_addr(proxy: &Url) -> String {
    let port = proxy
        .port()
        .map(|p| p.to_string())
        .unwrap_or_else(|| match proxy.scheme() {
            "https" => "443".to_owned(),
            "socks5" | "socks5h" => "1080".to_owned(),
            _ => "80".to_owned(),
        });
    let host = proxy.host_str().unwrap_or("");
    let bare = host
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host);
    let joined = if bare.contains(':') {
        format!("[{bare}]:{port}")
    } else {
        format!("{bare}:{port}")
    };
    joined.to_ascii_lowercase()
}

#[cfg(test)]
mod tests {
    use super::{endpoint_origin, validate_endpoint};

    #[test]
    fn test_validate_endpoint_rejects_whitespace_and_backslashes() {
        for bad in [
            " https://push.example/send",
            "https://push.example/send ",
            "https://push.example /send",
            "https://push.example/send a",
            "https://evil.example\\@push.example/send",
            "https://evil.example\\push.example/send",
            "https\\://push.example/send",
        ] {
            assert!(!validate_endpoint(bad), "should reject {bad:?}");
            assert!(
                endpoint_origin(bad).is_err(),
                "endpoint_origin should reject {bad:?}"
            );
        }

        // Valid endpoints agree between endpoint_origin and url::Url host.
        for (ep, want_origin) in [
            ("https://push.example/send", "https://push.example"),
            (
                "https://push.example:8443/send?x=1",
                "https://push.example:8443",
            ),
            (
                "https://[2001:db8::1]:9443/send",
                "https://[2001:db8::1]:9443",
            ),
        ] {
            assert!(validate_endpoint(ep), "should accept {ep:?}");
            assert_eq!(endpoint_origin(ep).expect("origin"), want_origin);
        }
    }
}
