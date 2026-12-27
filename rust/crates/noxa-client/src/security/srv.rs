//! DNS SRV server address canonicalization and target selection helpers
//! (port of `client/srv.go`).

use std::fmt;
use std::net::{IpAddr, Ipv6Addr};

use crate::tofu::{join_host_port, normalize_server_addr, split_host_port};

/// Default noXa control-channel port (`client/srv.go`).
pub const DEFAULT_CONTROL_PORT: &str = "12333";

/// One DNS SRV record (equivalent to Go's `net.SRV`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SrvRecord {
    pub target: String,
    pub port: u16,
    pub priority: u16,
    pub weight: u16,
}

/// Error returned by an SRV lookup callback.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SrvLookupError {
    /// DNS NXDOMAIN / no SRV records (`net.DNSError{IsNotFound: true}`).
    NotFound,
    /// Transient or authoritative lookup failure (never falls back silently).
    Other(String),
}

impl fmt::Display for SrvLookupError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFound => f.write_str("no such host"),
            Self::Other(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for SrvLookupError {}

/// Parses an IP literal matching Go's `netip.ParseAddr` (IPv4, IPv6, or scoped
/// IPv6 `addr%non_empty_zone`).
fn is_valid_netip_addr(host: &str) -> bool {
    if host.parse::<IpAddr>().is_ok() {
        return true;
    }
    if let Some((ip_part, zone)) = host.split_once('%') {
        return !zone.is_empty() && ip_part.parse::<Ipv6Addr>().is_ok();
    }
    false
}

/// Supplies the default port without DNS.
/// Returns `(trust_addr, srv_host)` where `srv_host` is non-empty only for a
/// bare hostname whose port should be discovered via `_noxa._tcp.<host>`.
pub fn server_address(addr: &str) -> Result<(String, String), String> {
    let addr = addr.trim();
    if split_host_port(addr).is_ok() {
        normalize_server_addr(addr)?;
        return Ok((addr.to_string(), String::new()));
    }
    let host = if addr.starts_with('[') && addr.ends_with(']') && addr.len() >= 2 {
        &addr[1..addr.len() - 1]
    } else {
        addr
    };
    if is_valid_netip_addr(host) {
        return Ok((join_host_port(host, DEFAULT_CONTROL_PORT), String::new()));
    }
    if addr.is_empty() || addr == "." || addr.chars().any(|c| " :/\\?#[]@\t\r\n".contains(c)) {
        return Err("server address must be a hostname or IP, optionally with a port".to_string());
    }
    Ok((join_host_port(addr, DEFAULT_CONTROL_PORT), addr.to_string()))
}

/// Canonicalizes a server destination for local-data scoping without performing
/// DNS SRV lookup (matches `canonicalServerDestination`).
pub fn canonical_server_destination(addr: &str) -> Result<String, String> {
    let (destination, _) = server_address(addr)?;
    normalize_server_addr(&destination)
}

/// Resolves target dial addresses while preserving the user's original
/// destination as `trust_addr` (so DNS SRV changes can never bypass TOFU).
pub fn resolve_server_addresses<F>(addr: &str, lookup: F) -> Result<(Vec<String>, String), String>
where
    F: FnOnce(&str, &str, &str) -> Result<Vec<Option<SrvRecord>>, SrvLookupError>,
{
    let (trust_addr, host) = server_address(addr)?;
    let fallback = vec![trust_addr.clone()];
    if host.is_empty() {
        return Ok((fallback, trust_addr));
    }
    let records = match lookup("noxa", "tcp", &host) {
        Ok(records) => records,
        Err(SrvLookupError::NotFound) => return Ok((fallback, trust_addr)),
        Err(err) => return Err(format!("resolve _noxa._tcp.{host}: {err}")),
    };
    if records.is_empty() {
        return Ok((fallback, trust_addr));
    }
    let mut addresses = Vec::with_capacity(records.len());
    for record in records {
        if let Some(rec) = &record
            && rec.target == "."
        {
            return Err(format!("noxa service is unavailable for {host}"));
        }
        let Some(rec) = record else {
            return Err(format!("invalid noxa SRV record for {host}"));
        };
        if rec.port == 0 || rec.target.is_empty() {
            return Err(format!("invalid noxa SRV record for {host}"));
        }
        let target = rec.target.strip_suffix('.').unwrap_or(&rec.target);
        if target.is_empty()
            || target == "."
            || target.chars().any(|c| c.is_whitespace() || c.is_control())
        {
            return Err(format!("invalid noxa SRV record for {host}"));
        }
        addresses.push(join_host_port(target, &rec.port.to_string()));
    }
    Ok((addresses, trust_addr))
}
