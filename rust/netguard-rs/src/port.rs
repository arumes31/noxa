//! Adapter between the rust-anything bridge and `noxa_netguard`.
//! The port itself lives in `rust/crates/noxa-netguard`.
//!
//! The Go side of the bridge is `testdata/netguard`, which takes the address
//! as its bytes and its IPv6 zone, because the bridge cannot carry
//! `netip.Addr`. The bridge passes a Go `[]byte` as a list of integers.

#![forbid(unsafe_code)]

use std::net::IpAddr;

/// Port of `Public` (`netguard/adapter.go:15`).
pub fn public(ip: Vec<i64>, zone: String) -> Result<bool, String> {
    let bytes: Vec<u8> = ip.into_iter().map(|b| b as u8).collect();
    let ip = if let Ok(v4) = <[u8; 4]>::try_from(&bytes[..]) {
        IpAddr::from(v4)
    } else if let Ok(v6) = <[u8; 16]>::try_from(&bytes[..]) {
        IpAddr::from(v6)
    } else {
        // Go's zero `netip.Addr`, which is not public. `IpAddr` has no such value.
        return Ok(false);
    };
    Ok(noxa_netguard::public_in_zone(ip, &zone))
}
