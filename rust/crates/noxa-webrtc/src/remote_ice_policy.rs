//! Remote ICE candidate IP address policy preventing SSRF against loopback,
//! link-local, metadata, private, CGNAT, reserved, and IPv4-embedded IPv6
//! destinations (`remote_ice_policy.go`).

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

/// Parsed IP prefix (CIDR) matching Go's `netip.Prefix`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IpPrefix {
    addr: IpAddr,
    bits: u8,
}

impl IpPrefix {
    /// Parses a strict CIDR string (rejecting IPv4-mapped IPv6 prefixes,
    /// matching `remote_ice_policy.go`).
    pub fn parse(raw: &str) -> Result<Self, String> {
        let err = || format!("webrtc: invalid allowed remote ICE CIDR {raw:?}");
        let (ip_str, bits_str) = raw.split_once('/').ok_or_else(err)?;
        // Reject leading zeros or signs in prefix length like Go's netip.ParsePrefix.
        if bits_str.is_empty()
            || !bits_str.bytes().all(|b| b.is_ascii_digit())
            || (bits_str.len() > 1 && bits_str.starts_with('0'))
        {
            return Err(err());
        }
        let bits: u8 = bits_str.parse().map_err(|_| err())?;
        // Reject IPv4-mapped IPv6 strings (e.g. ::ffff:10.0.0.0/104 or ::ffff:a00:0/104).
        let addr: IpAddr = ip_str.parse().map_err(|_| err())?;
        match addr {
            IpAddr::V4(v4) => {
                if bits > 32 {
                    return Err(err());
                }
                let mask = if bits == 0 {
                    0u32
                } else {
                    u32::MAX << (32 - bits)
                };
                Ok(Self {
                    addr: IpAddr::V4(Ipv4Addr::from(u32::from(v4) & mask)),
                    bits,
                })
            }
            IpAddr::V6(v6) => {
                if bits > 128 || v6.to_ipv4_mapped().is_some() {
                    return Err(err());
                }
                let mask = if bits == 0 {
                    0u128
                } else {
                    u128::MAX << (128 - bits)
                };
                Ok(Self {
                    addr: IpAddr::V6(Ipv6Addr::from(u128::from(v6) & mask)),
                    bits,
                })
            }
        }
    }

    /// Reports whether `ip` falls inside this masked prefix.
    pub fn contains(&self, ip: IpAddr) -> bool {
        match (self.addr, ip) {
            (IpAddr::V4(net), IpAddr::V4(v4)) => {
                let mask = if self.bits == 0 {
                    0u32
                } else {
                    u32::MAX << (32 - self.bits)
                };
                (u32::from(v4) & mask) == u32::from(net)
            }
            (IpAddr::V6(net), IpAddr::V6(v6)) => {
                let mask = if self.bits == 0 {
                    0u128
                } else {
                    u128::MAX << (128 - self.bits)
                };
                (u128::from(v6) & mask) == u128::from(net)
            }
            _ => false,
        }
    }
}

/// Result of inspecting an IPv6 address for an embedded IPv4 destination
/// (`remote_ice_policy.go:embeddedIPv4`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EmbeddedIpv4 {
    /// Not an IPv4-embedding prefix.
    None,
    /// Local-use NAT64 (`64:ff9b:1::/48`) with operator-chosen layout: refused.
    RefusedLocalNat64,
    /// Well-known NAT64 (`64:ff9b::/96`), 6to4 (`2002::/16`), or Teredo (`2001::/32`).
    Ipv4(Ipv4Addr),
}

/// Extracts an embedded IPv4 destination from IPv6 translation/tunneling
/// prefixes (`remote_ice_policy.go:embeddedIPv4`).
pub fn embedded_ipv4(addr: Ipv6Addr) -> EmbeddedIpv4 {
    let b = addr.octets();
    // 64:ff9b::/96
    if b[0..12] == [0x00, 0x64, 0xff, 0x9b, 0, 0, 0, 0, 0, 0, 0, 0] {
        return EmbeddedIpv4::Ipv4(Ipv4Addr::new(b[12], b[13], b[14], b[15]));
    }
    // 64:ff9b:1::/48
    if b[0..6] == [0x00, 0x64, 0xff, 0x9b, 0x00, 0x01] {
        return EmbeddedIpv4::RefusedLocalNat64;
    }
    // 2002::/16 (6to4)
    if b[0] == 0x20 && b[1] == 0x02 {
        return EmbeddedIpv4::Ipv4(Ipv4Addr::new(b[2], b[3], b[4], b[5]));
    }
    // 2001::/32 (Teredo: inverted client IPv4 in last 32 bits)
    if b[0..4] == [0x20, 0x01, 0x00, 0x00] {
        return EmbeddedIpv4::Ipv4(Ipv4Addr::new(!b[12], !b[13], !b[14], !b[15]));
    }
    EmbeddedIpv4::None
}

/// Remote ICE candidate IP filter (`remote_ice_policy.go:remoteICEPolicy`).
#[derive(Debug, Clone)]
pub struct RemoteIcePolicy {
    allowed: Vec<IpPrefix>,
    loopback: bool,
}

impl RemoteIcePolicy {
    /// Builds a remote ICE policy with optional private/loopback/CGNAT
    /// exceptions (`allowed_cidrs`) and explicit `loopback` flag.
    pub fn new(allowed_cidrs: &[&str], loopback: bool) -> Result<Self, String> {
        let mut allowed = Vec::with_capacity(allowed_cidrs.len());
        for &raw in allowed_cidrs {
            allowed.push(IpPrefix::parse(raw)?);
        }
        Ok(Self { allowed, loopback })
    }

    /// Reports whether `ip` is permitted as a remote ICE candidate destination.
    pub fn permits(&self, ip: IpAddr) -> bool {
        self.permitted(ip, false)
    }

    fn permitted(&self, ip: IpAddr, embedded: bool) -> bool {
        // Unmap IPv4-mapped IPv6 addresses (`::ffff:a.b.c.d` -> `a.b.c.d`).
        let addr = match ip {
            IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
                Some(v4) => IpAddr::V4(v4),
                None => IpAddr::V6(v6),
            },
            IpAddr::V4(v4) => IpAddr::V4(v4),
        };

        if is_unspecified_multicast_or_link_local(addr) {
            return false;
        }
        if let IpAddr::V4(v4) = addr {
            let b = v4.octets();
            if b[0] == 0 || b[0] >= 240 {
                return false;
            }
        }
        if addr.is_loopback() && self.loopback && !embedded {
            return true;
        }
        if is_private_loopback_or_shared(addr) {
            return self.allowed.iter().any(|p| p.contains(addr));
        }
        if let IpAddr::V6(v6) = addr
            && !embedded
        {
            match embedded_ipv4(v6) {
                EmbeddedIpv4::None => {}
                EmbeddedIpv4::RefusedLocalNat64 => return false,
                EmbeddedIpv4::Ipv4(inner) => return self.permitted(IpAddr::V4(inner), true),
            }
        }
        is_global_unicast_go(addr)
    }
}

fn is_unspecified_multicast_or_link_local(addr: IpAddr) -> bool {
    match addr {
        IpAddr::V4(v4) => {
            let b = v4.octets();
            v4.is_unspecified()
                || v4.is_multicast()
                || (b[0] == 169 && b[1] == 254)
                || (b[0] == 224 && b[1] == 0 && b[2] == 0)
        }
        IpAddr::V6(v6) => {
            let s = v6.segments();
            v6.is_unspecified()
                || v6.is_multicast()
                || (s[0] & 0xffc0) == 0xfe80 // link-local unicast
                || ((s[0] & 0xff00) == 0xff00 && (s[0] & 0x000f) == 0x0002) // link-local multicast
        }
    }
}

fn is_private_loopback_or_shared(addr: IpAddr) -> bool {
    match addr {
        IpAddr::V4(v4) => {
            let b = v4.octets();
            v4.is_private() || v4.is_loopback() || (b[0] == 100 && (b[1] & 0xc0) == 64) // 100.64.0.0/10
        }
        IpAddr::V6(v6) => {
            let s = v6.segments();
            v6.is_loopback() || (s[0] & 0xfe00) == 0xfc00 // fc00::/7 ULA (Go IsPrivate)
        }
    }
}

/// Matches Go's `netip.Addr.IsGlobalUnicast()`.
fn is_global_unicast_go(addr: IpAddr) -> bool {
    match addr {
        IpAddr::V4(v4) => {
            !v4.is_unspecified()
                && !v4.is_loopback()
                && !v4.is_multicast()
                && !v4.is_link_local()
                && v4 != Ipv4Addr::BROADCAST
        }
        IpAddr::V6(v6) => {
            let s = v6.segments();
            !v6.is_unspecified()
                && !v6.is_loopback()
                && !v6.is_multicast()
                && (s[0] & 0xffc0) != 0xfe80
        }
    }
}
