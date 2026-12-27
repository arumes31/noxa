//! Transport source address normalization (port of `internal/auth/source.go`).

use std::net::{IpAddr, Ipv6Addr};

/// Strips the port from a `host:port` (or `[ipv6]:port`) address, matching
/// Go's `net.SplitHostPort`; any other input is returned unchanged.
#[must_use]
pub fn host_only(addr: &str) -> &str {
    match split_host_port(addr) {
        Some((host, _)) => host,
        None => addr,
    }
}

/// Exact port of Go's `net.SplitHostPort`.
pub(crate) fn split_host_port(hostport: &str) -> Option<(&str, &str)> {
    let i = hostport.rfind(':')?;
    let (host, j, k) = if let Some(rest) = hostport.strip_prefix('[') {
        let end = rest.find(']')? + 1;
        if end + 1 == hostport.len() {
            return None;
        }
        if end + 1 != i {
            return None;
        }
        (&hostport[1..end], 1, end + 1)
    } else {
        let host = &hostport[..i];
        if host.contains(':') {
            return None;
        }
        (host, 0, 0)
    };
    if hostport[j..].contains('[') && j == 0 {
        return None;
    }
    if hostport[k..].contains(']') {
        return None;
    }
    if hostport[j..].contains('[') {
        return None;
    }
    Some((host, &hostport[i + 1..]))
}

/// Parses an IP address with an optional `%zone` suffix on IPv6 (matching
/// Go's `netip.ParseAddr`). Returns `(ip, zone)` where IPv4-in-IPv6 is NOT
/// unmapped yet.
pub(crate) fn parse_addr_with_zone(s: &str) -> Option<(IpAddr, Option<&str>)> {
    if let Some((addr_part, zone)) = s.split_once('%') {
        // Go's netip.ParseAddr rejects empty zones and zones on IPv4.
        if zone.is_empty() {
            return None;
        }
        let v6: Ipv6Addr = addr_part.parse().ok()?;
        Some((IpAddr::V6(v6), Some(zone)))
    } else {
        let ip: IpAddr = s.parse().ok()?;
        Some((ip, None))
    }
}

/// Unmaps IPv4-mapped IPv6 addresses (`::ffff:a.b.c.d` -> `a.b.c.d`),
/// matching Go's `netip.Addr.Unmap()`.
pub(crate) fn unmap_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V4(v4) => IpAddr::V4(v4),
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => IpAddr::V4(v4),
            None => IpAddr::V6(v6),
        },
    }
}

/// Returns the per-source rate-limit key for `host`:
/// - IPv4 (and IPv4-mapped IPv6) unchanged as canonical IPv4 string,
/// - IPv6 (with or without `%zone`) reduced to its `/64` prefix,
/// - non-IP input returned unchanged.
#[must_use]
pub fn source_address_key(host: &str) -> String {
    let Some((ip, _zone)) = parse_addr_with_zone(host) else {
        return host.to_owned();
    };
    match unmap_ip(ip) {
        IpAddr::V4(v4) => v4.to_string(),
        IpAddr::V6(v6) => {
            let octets = v6.octets();
            let masked = Ipv6Addr::from([
                octets[0], octets[1], octets[2], octets[3], octets[4], octets[5], octets[6],
                octets[7], 0, 0, 0, 0, 0, 0, 0, 0,
            ]);
            format!("{masked}/64")
        }
    }
}
