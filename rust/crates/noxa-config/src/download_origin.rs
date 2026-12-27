//! HTTPS origin and trusted proxy CIDR validation (`internal/config/download_origin.go`).

use std::net::IpAddr;

use ipnet::IpNet;
use noxa_gocompat_strconv::quote;

use crate::url::GoUrl;

/// Accepts only a fixed HTTPS authority without userinfo, paths, queries or
/// fragments. Errors deliberately omit operator input.
pub fn validate_https_origin(value: &str) -> Result<String, String> {
    let invalid = || {
        "download_public_origin must be an HTTPS origin without credentials, path, query or fragment"
            .to_string()
    };
    let u = GoUrl::parse(value).map_err(|_| invalid())?;
    if u.scheme != "https"
        || u.hostname().is_empty()
        || u.user.is_some()
        || !u.opaque.is_empty()
        || (!u.path.is_empty() && u.path != "/")
        || !u.raw_path.is_empty()
        || !u.raw_query.is_empty()
        || u.force_query
        || !u.fragment.is_empty()
        || value.contains(['\\', '#', '?', ' ', '\t', '\r', '\n'])
        || u.host.ends_with(':')
    {
        return Err(invalid());
    }
    let host = u.hostname();
    if let Some((ip, has_zone)) = parse_ip_with_zone(host) {
        if has_zone || ip.is_unspecified() || ip.is_multicast() {
            return Err(invalid());
        }
    } else {
        if host.len() > 253 {
            return Err(invalid());
        }
        for label in host.split('.') {
            if label.is_empty()
                || label.len() > 63
                || label.starts_with('-')
                || label.ends_with('-')
            {
                return Err(invalid());
            }
            if !label
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
            {
                return Err(invalid());
            }
        }
    }
    if !u.port().is_empty() {
        let port = parse_go_atoi(u.port()).ok_or_else(invalid)?;
        if !(1..=65535).contains(&port) {
            return Err(invalid());
        }
    }
    Ok(format!("https://{}", u.host.to_lowercase()))
}

pub(crate) fn parse_ip_with_zone(host: &str) -> Option<(IpAddr, bool)> {
    if let Some((addr_part, zone)) = host.split_once('%') {
        if zone.is_empty() {
            return None;
        }
        let ip: std::net::Ipv6Addr = addr_part.parse().ok()?;
        return Some((IpAddr::V6(ip), true));
    }
    host.parse::<IpAddr>().ok().map(|ip| (ip, false))
}

pub(crate) fn parse_go_atoi(s: &str) -> Option<i64> {
    if s.is_empty() {
        return None;
    }
    let (neg, digits) = match s.as_bytes()[0] {
        b'-' => (true, &s[1..]),
        b'+' => (false, &s[1..]),
        _ => (false, s),
    };
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if neg {
        format!("-{digits}").parse::<i64>().ok()
    } else {
        digits.parse::<i64>().ok()
    }
}

pub(crate) fn is_4in6(net: IpNet) -> bool {
    matches!(net, IpNet::V6(v6) if v6.addr().to_ipv4_mapped().is_some())
}

/// Parses a CIDR prefix matching Go's `netip.ParsePrefix`: the prefix length
/// after `/` must be non-empty ASCII digits without `+`/`-` or leading zeros
/// (except `"0"` itself).
pub(crate) fn parse_go_prefix(s: &str) -> Option<IpNet> {
    let (_, bits_str) = s.split_once('/')?;
    if bits_str.is_empty()
        || !bits_str.bytes().all(|b| b.is_ascii_digit())
        || (bits_str.len() > 1 && bits_str.starts_with('0'))
    {
        return None;
    }
    s.parse::<IpNet>().ok()
}

pub(crate) fn parse_proxy_cidrs(raws: &[String]) -> Result<Vec<IpNet>, String> {
    let mut prefixes = Vec::new();
    for raw in raws {
        let p = parse_go_prefix(raw).ok_or_else(|| {
            "trusted proxy list must contain canonical, specific IPv4/IPv6 CIDRs (not /0 or mapped IPv6)".to_string()
        })?;
        if p.prefix_len() == 0 || is_4in6(p) || p != p.trunc() {
            return Err(
                "trusted proxy list must contain canonical, specific IPv4/IPv6 CIDRs (not /0 or mapped IPv6)".to_string(),
            );
        }
        prefixes.push(p);
    }
    Ok(prefixes)
}

/// Parses the ServerQuery source allowlist. Entries must be canonical IPv4/IPv6
/// CIDRs (host bits clear, no IPv4-mapped IPv6).
pub fn parse_query_allowed_cidrs(raw: &[String]) -> Result<Vec<IpNet>, String> {
    let mut prefixes = Vec::with_capacity(raw.len());
    for entry in raw {
        let entry = entry.trim();
        if entry.is_empty() {
            continue;
        }
        let valid = parse_go_prefix(entry).filter(|&p| !is_4in6(p) && p == p.trunc());
        match valid {
            Some(p) => prefixes.push(p),
            None => {
                return Err(format!(
                    "query_allowed_cidrs contains invalid CIDR {} (use canonical CIDRs such as 10.0.0.0/8 or 192.0.2.10/32)",
                    quote(entry.as_bytes())
                ));
            }
        }
    }
    if !raw.is_empty() && prefixes.is_empty() {
        return Err(
            "query_allowed_cidrs is set but contains no CIDR; remove it to allow every source"
                .to_string(),
        );
    }
    Ok(prefixes)
}
