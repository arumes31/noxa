//! IP address and host:port parsing matching Go's `net/netip` semantics,
//! including IPv4-mapped IPv6 unmapping and scoped IPv6 zones (`::1%lo0`).

use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use ipnet::IpNet;

/// A parsed IP address with an optional IPv6 zone identifier, matching Go's
/// `netip.Addr`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ParsedAddr {
    pub ip: IpAddr,
    pub zone: String,
}

impl ParsedAddr {
    /// Go's `netip.Addr.Unmap`: converts an IPv4-mapped IPv6 address
    /// (`::ffff:a.b.c.d`, with or without zone) to IPv4 without zone.
    pub fn unmap(self) -> Self {
        match self.ip {
            IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
                Some(v4) => Self {
                    ip: IpAddr::V4(v4),
                    zone: String::new(),
                },
                None => self,
            },
            IpAddr::V4(_) => self,
        }
    }

    /// Go's `netip.Addr.IsLoopback`: `127.0.0.0/8` for IPv4, `::1` (with or
    /// without zone) for IPv6.
    pub fn is_loopback(&self) -> bool {
        self.ip.is_loopback()
    }

    /// Go's `netip.Prefix.Contains`: IPv6 addresses with a zone are never
    /// contained in any prefix.
    pub fn in_network(&self, network: &IpNet) -> bool {
        self.zone.is_empty() && network.prefix_len() > 0 && network.contains(&self.ip)
    }

    /// Go's `netip.AddrPortFrom(addr, port).String()`.
    pub fn format_with_port(&self, port: u16) -> String {
        match self.ip {
            IpAddr::V4(v4) => format!("{v4}:{port}"),
            IpAddr::V6(v6) if self.zone.is_empty() => format!("[{v6}]:{port}"),
            IpAddr::V6(v6) => format!("[{v6}%{}]:{port}", self.zone),
        }
    }
}

impl fmt::Display for ParsedAddr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.ip {
            IpAddr::V4(v4) => v4.fmt(f),
            IpAddr::V6(v6) if self.zone.is_empty() => v6.fmt(f),
            IpAddr::V6(v6) => write!(f, "{v6}%{}", self.zone),
        }
    }
}

/// Go's `netip.ParseAddr`: parses IPv4 or IPv6 (with optional non-empty `%zone`).
pub(crate) fn parse_addr(s: &str) -> Option<ParsedAddr> {
    if s.contains(':') {
        parse_v6(s)
    } else {
        let v4: Ipv4Addr = s.parse().ok()?;
        Some(ParsedAddr {
            ip: IpAddr::V4(v4),
            zone: String::new(),
        })
    }
}

fn parse_v6(s: &str) -> Option<ParsedAddr> {
    let (addr_part, zone) = match s.split_once('%') {
        Some((addr, zone)) => {
            if zone.is_empty() {
                return None;
            }
            (addr, zone.to_owned())
        }
        None => (s, String::new()),
    };
    let v6: Ipv6Addr = addr_part.parse().ok()?;
    Some(ParsedAddr {
        ip: IpAddr::V6(v6),
        zone,
    })
}

/// Go's `netip.ParseAddrPort`: `a.b.c.d:port` or `[ipv6%zone]:port`.
pub(crate) fn parse_addr_port(s: &str) -> Option<(ParsedAddr, u16)> {
    let colon = s.rfind(':')?;
    let host = &s[..colon];
    let port_str = &s[colon + 1..];
    if port_str.is_empty() || !port_str.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let port: u16 = port_str.parse().ok()?;
    if let Some(inner) = host.strip_prefix('[').and_then(|h| h.strip_suffix(']')) {
        let addr = parse_v6(inner)?;
        Some((addr, port))
    } else {
        let v4: Ipv4Addr = host.parse().ok()?;
        Some((
            ParsedAddr {
                ip: IpAddr::V4(v4),
                zone: String::new(),
            },
            port,
        ))
    }
}

pub(crate) fn remote_is_loopback(remote_addr: &str) -> bool {
    if let Some((addr, _)) = parse_addr_port(remote_addr) {
        return addr.unmap().is_loopback();
    }
    parse_addr(remote_addr).is_some_and(|addr| addr.unmap().is_loopback())
}

pub(crate) fn trusted_addr(addr: &ParsedAddr, trusted: &[IpNet]) -> bool {
    trusted.iter().any(|network| addr.in_network(network))
}
