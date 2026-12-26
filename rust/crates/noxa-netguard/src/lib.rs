//! Decides which addresses outbound fetches (link previews, web push) may
//! reach, so internal hosts stay out of reach of user URLs. Port of
//! `internal/netguard`.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

/// IPv4 space that is not globally routable unicast: what Go's
/// `IsGlobalUnicast`, `IsPrivate`, `IsLoopback` and `IsLinkLocalUnicast`
/// leave out, then the special-purpose blocks the Go unit lists.
const NON_PUBLIC_V4: [(Ipv4Addr, u32); 14] = [
    (Ipv4Addr::new(0, 0, 0, 0), 8),
    (Ipv4Addr::new(10, 0, 0, 0), 8),
    (Ipv4Addr::new(100, 64, 0, 0), 10),
    (Ipv4Addr::new(127, 0, 0, 0), 8),
    (Ipv4Addr::new(169, 254, 0, 0), 16),
    (Ipv4Addr::new(172, 16, 0, 0), 12),
    (Ipv4Addr::new(192, 0, 0, 0), 24),
    (Ipv4Addr::new(192, 0, 2, 0), 24),
    (Ipv4Addr::new(192, 168, 0, 0), 16),
    (Ipv4Addr::new(198, 18, 0, 0), 15),
    (Ipv4Addr::new(198, 51, 100, 0), 24),
    (Ipv4Addr::new(203, 0, 113, 0), 24),
    (Ipv4Addr::new(224, 0, 0, 0), 4),
    (Ipv4Addr::new(240, 0, 0, 0), 4),
];

/// Globally allocated IPv6 space; leaves out NAT64 and other translation,
/// unique local, link-local, loopback and multicast addresses.
const GLOBAL_V6: (Ipv6Addr, u32) = (Ipv6Addr::new(0x2000, 0, 0, 0, 0, 0, 0, 0), 3);

const NON_PUBLIC_V6: [(Ipv6Addr, u32); 4] = [
    (Ipv6Addr::new(0x2001, 0, 0, 0, 0, 0, 0, 0), 23),
    (Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 0), 32),
    (Ipv6Addr::new(0x2002, 0, 0, 0, 0, 0, 0, 0), 16),
    (Ipv6Addr::new(0x3fff, 0, 0, 0, 0, 0, 0, 0), 20),
];

fn contains_v6((network, bits): (Ipv6Addr, u32), ip: Ipv6Addr) -> bool {
    (ip.to_bits() ^ network.to_bits()) >> (128 - bits) == 0
}

/// Reports whether `ip` is a globally routable unicast address.
pub fn public(ip: IpAddr) -> bool {
    public_in_zone(ip, "")
}

/// [`public`] for an address with an IPv6 zone, such as `fe80::1%eth0`. As
/// in Go, no IPv6 address with a zone is public, and an IPv4-mapped IPv6
/// address loses its zone.
pub fn public_in_zone(ip: IpAddr, zone: &str) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(ip) => !NON_PUBLIC_V4
            .iter()
            .any(|(network, bits)| (ip.to_bits() ^ network.to_bits()) >> (32 - bits) == 0),
        IpAddr::V6(ip) => {
            zone.is_empty()
                && contains_v6(GLOBAL_V6, ip)
                && !NON_PUBLIC_V6.iter().any(|&prefix| contains_v6(prefix, ip))
        }
    }
}
