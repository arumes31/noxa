//! The test of `internal/netguard/netguard_test.go`.

use std::net::IpAddr;

use noxa_netguard::{public, public_in_zone};

#[test]
fn public_addresses() {
    for (ip, want) in [
        ("93.184.216.34", true),
        ("1.1.1.1", true),
        ("2606:2800:220:1:248:1893:25c8:1946", true),
        ("2001:4860:4860::8888", true),
        ("0.0.0.0", false),
        ("127.0.0.1", false),
        ("10.0.0.1", false),
        ("172.16.0.1", false),
        ("192.168.1.1", false),
        ("169.254.169.254", false),
        ("100.64.0.1", false),
        ("192.0.0.1", false),
        ("192.0.2.1", false),
        ("198.18.0.1", false),
        ("198.51.100.1", false),
        ("203.0.113.1", false),
        ("224.0.0.1", false),
        ("240.0.0.1", false),
        ("::1", false),
        ("::ffff:127.0.0.1", false),
        ("::ffff:169.254.169.254", false),
        ("::ffff:93.184.216.34", true),
        ("fc00::1", false),
        ("fd12:3456:789a::1", false),
        ("fe80::1", false),
        ("2001::1", false),
        ("2001:db8::1", false),
        ("2002:7f00:0001::", false),
        ("64:ff9b::127.0.0.1", false),
        ("3fff::1", false),
        ("ff02::1", false),
    ] {
        let parsed: IpAddr = ip.parse().unwrap();
        assert_eq!(public(parsed), want, "public({ip})");
    }
}

// `fe80::1%eth0` of the Go test: Rust's `IpAddr` has no zone, so it is passed next to it.
#[test]
fn zoned_addresses() {
    let zoned = |ip: &str| public_in_zone(ip.parse().unwrap(), "eth0");
    assert!(!zoned("fe80::1"));
    assert!(!zoned("2606:2800:220:1:248:1893:25c8:1946"));
    assert!(zoned("::ffff:93.184.216.34"));
    assert!(zoned("93.184.216.34"));
}
