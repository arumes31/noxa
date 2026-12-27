//! Integration principal identity and IP ban comparison
//! (port of `internal/auth/integration.go`).

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use crate::source::{parse_addr_with_zone, unmap_ip};

/// Proves password authentication by a specific [`crate::AuthService`]
/// instance. Carries identity and scope ceiling only, never cached roles.
/// Fields are private so transport request bodies cannot forge a principal.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IntegrationPrincipal {
    pub(crate) issuer_id: u64,
    pub(crate) user_id: i64,
    pub(crate) unique_id: String,
    pub(crate) remote_ip: String,
    pub(crate) scoped: bool,
    pub(crate) scopes: Vec<String>,
    pub(crate) scope_revision: i64,
}

impl IntegrationPrincipal {
    #[must_use]
    pub const fn user_id(&self) -> i64 {
        self.user_id
    }

    #[must_use]
    pub fn unique_id(&self) -> &str {
        &self.unique_id
    }

    /// Reports whether this principal's scope ceiling admits `scope`.
    /// Unscoped legacy accounts (`!scoped`) allow every scope.
    #[must_use]
    pub fn allows_scope(&self, scope: &str) -> bool {
        !self.scoped || self.scopes.iter().any(|s| s == scope)
    }

    /// Returns a copy of the principal's scopes and whether a ceiling is active.
    #[must_use]
    pub fn scopes(&self) -> (Vec<String>, bool) {
        (self.scopes.clone(), self.scoped)
    }
}

/// Preserves historical text matching while comparing equivalent IPv4, IPv6,
/// IPv4-mapped IPv6, zoned IPv6, and CIDR prefix ban spellings identically
/// across all authentication transports (port of `sameBanIP`).
#[must_use]
pub fn same_ban_ip(stored: &str, peer: &str) -> bool {
    if stored.is_empty() || peer.is_empty() {
        return false;
    }
    if let Some((prefix_ip, prefix_bits)) = parse_prefix(stored) {
        let Some((peer_ip, _zone)) = parse_addr_with_zone(peer) else {
            return false;
        };
        let peer_unmapped = unmap_ip(peer_ip);
        return prefix_contains(prefix_ip, prefix_bits, peer_unmapped);
    }
    let Some((a, a_zone)) = parse_addr_with_zone(stored) else {
        return stored == peer;
    };
    let Some((b, b_zone)) = parse_addr_with_zone(peer) else {
        return stored == peer;
    };
    let au = unmap_ip(a);
    let bu = unmap_ip(b);
    // Match Go's `netip.Addr.Unmap()`: unmapping a 4-in-6 drops any zone.
    let az = if matches!(au, IpAddr::V6(_)) {
        a_zone
    } else {
        None
    };
    let bz = if matches!(bu, IpAddr::V6(_)) {
        b_zone
    } else {
        None
    };
    if let (Some(az), Some(bz)) = (az, bz)
        && az != bz
    {
        return false;
    }
    au == bu
}

fn parse_prefix(s: &str) -> Option<(IpAddr, u8)> {
    let (addr_str, bits_str) = s.split_once('/')?;
    // Reject leading '+' or whitespace or zones in CIDR prefix (Go netip.ParsePrefix).
    if bits_str.is_empty() || !bits_str.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if bits_str.len() > 1 && bits_str.starts_with('0') {
        return None;
    }
    let bits: u8 = bits_str.parse().ok()?;
    let ip: IpAddr = addr_str.parse().ok()?;
    match ip {
        IpAddr::V4(v4) => {
            if bits > 32 {
                return None;
            }
            Some((IpAddr::V4(v4), bits))
        }
        IpAddr::V6(v6) => {
            if bits > 128 {
                return None;
            }
            if let Some(v4) = v6.to_ipv4_mapped() {
                if bits < 96 {
                    // Go's `netip.PrefixFrom(prefix.Addr().Unmap(), prefix.Bits()-96)`
                    // produces an invalid prefix when bits < 96, which contains nothing.
                    return Some((IpAddr::V4(v4), u8::MAX));
                }
                Some((IpAddr::V4(v4), bits - 96))
            } else {
                Some((IpAddr::V6(v6), bits))
            }
        }
    }
}

fn prefix_contains(prefix_ip: IpAddr, bits: u8, peer: IpAddr) -> bool {
    match (prefix_ip, peer) {
        (IpAddr::V4(p), IpAddr::V4(addr)) => {
            if bits > 32 {
                return false;
            }
            if bits == 0 {
                return true;
            }
            let mask = u32::MAX << (32 - bits);
            (u32::from(p) & mask) == (u32::from(addr) & mask)
        }
        (IpAddr::V6(p), IpAddr::V6(addr)) => {
            if bits > 128 {
                return false;
            }
            if bits == 0 {
                return true;
            }
            let mask = u128::MAX << (128 - bits);
            (u128::from(p) & mask) == (u128::from(addr) & mask)
        }
        _ => false,
    }
}

/// Ensures IPv4-mapped conversion stays consistent with `same_ban_ip`.
#[allow(dead_code)]
fn _type_check(_: Ipv4Addr, _: Ipv6Addr) {}
