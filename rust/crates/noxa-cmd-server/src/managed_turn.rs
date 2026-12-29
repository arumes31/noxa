//! Co-located SFU UDP destination allowlist for managed TURN
//! (port of `cmd/server/managed_turn.go`).

use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};

use noxa_config::{Config, TurnConfig};

/// Returns the managed TURN configuration with the co-located SFU's exact
/// bound IPv4 UDP endpoint(s) appended to `allowed_peers`.
///
/// Discovering it on each boot avoids granting relay access to an entire
/// database/container network when container IP addresses change.
#[must_use]
pub fn managed_turn_config(cfg: &Config) -> TurnConfig {
    let local = discover_local_ipv4_addrs();
    managed_turn_config_with_addrs(cfg, &local)
}

/// Deterministic variant of [`managed_turn_config`] accepting explicit local
/// IPv4 interface addresses (used for unit testing).
#[must_use]
pub fn managed_turn_config_with_addrs(cfg: &Config, local_ipv4s: &[Ipv4Addr]) -> TurnConfig {
    let mut out = cfg.turn.clone();
    let Some((host, port_str)) = split_host_port(&cfg.webrtc.udp_addr) else {
        return out;
    };
    let Ok(port) = port_str.parse::<u16>() else {
        return out;
    };
    if port == 0 {
        return out;
    }

    let mut ips: Vec<String> = cfg.webrtc.external_ips.clone();
    if host.is_empty() || host == "0.0.0.0" {
        for &ip in local_ipv4s {
            ips.push(ip.to_string());
        }
    } else {
        ips.push(host.to_owned());
    }

    for ip in ips {
        if let Ok(IpAddr::V4(v4)) = ip.parse::<IpAddr>()
            && !v4.is_unspecified()
        {
            out.allowed_peers.push(format!("{v4}:{port}"));
        }
    }
    out
}

/// Discovers local IPv4 interface addresses without `unsafe` FFI.
///
/// On Linux reads `/proc/net/fib_trie` for all `LOCAL` `/32` host addresses;
/// falls back to a connected-UDP route probe plus loopback on other OSes.
#[must_use]
pub fn discover_local_ipv4_addrs() -> Vec<Ipv4Addr> {
    let mut addrs: Vec<Ipv4Addr> = Vec::new();
    let push_unique = |list: &mut Vec<Ipv4Addr>, ip: Ipv4Addr| {
        if !ip.is_unspecified() && !ip.is_multicast() && !list.contains(&ip) {
            list.push(ip);
        }
    };

    #[cfg(target_os = "linux")]
    {
        if let Ok(trie) = std::fs::read_to_string("/proc/net/fib_trie") {
            let mut in_local = false;
            let mut prev_ip: Option<Ipv4Addr> = None;
            for line in trie.lines() {
                let trimmed = line.trim();
                if trimmed == "Local:" {
                    in_local = true;
                    prev_ip = None;
                    continue;
                }
                if !in_local {
                    continue;
                }
                if let Some(rest) = trimmed.strip_prefix("|-- ") {
                    prev_ip = rest.trim().parse::<Ipv4Addr>().ok();
                } else if trimmed.starts_with("/32 host LOCAL")
                    && let Some(ip) = prev_ip.take()
                {
                    push_unique(&mut addrs, ip);
                }
            }
        }
    }

    if addrs.is_empty()
        && let Ok(probe) = UdpSocket::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0))
        && probe.connect("192.0.2.1:80").is_ok()
        && let Ok(SocketAddr::V4(v4)) = probe.local_addr()
    {
        push_unique(&mut addrs, *v4.ip());
    }

    push_unique(&mut addrs, Ipv4Addr::LOCALHOST);
    addrs
}

fn split_host_port(addr: &str) -> Option<(&str, &str)> {
    if let Some(rest) = addr.strip_prefix('[') {
        let (host, after) = rest.split_once(']')?;
        let port = after.strip_prefix(':')?;
        Some((host, port))
    } else {
        let idx = addr.rfind(':')?;
        let (host, port_with_colon) = addr.split_at(idx);
        if host.contains(':') {
            return None;
        }
        Some((host, &port_with_colon[1..]))
    }
}
