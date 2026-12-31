//! DNS SRV server address canonicalization, RFC 2782 ordering, pure-Rust
//! RFC 1035 `/etc/resolv.conf` SRV fallback lookup, and target selection
//! helpers (port of `client/srv.go`).

use std::fmt;
use std::io::{Read as _, Write as _};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream, UdpSocket};
use std::sync::Arc;
use std::time::{Duration, Instant};

use noxa_traffic::udp::TimedUdpSocket;

use crate::tofu::{join_host_port, normalize_server_addr, split_host_port};

/// Default noXa control-channel port (`client/srv.go`).
pub const DEFAULT_CONTROL_PORT: &str = "12333";

/// DNS query type for SRV records (RFC 2782).
const DNS_TYPE_SRV: u16 = 33;

/// DNS query class IN.
const DNS_CLASS_IN: u16 = 1;

/// Per-nameserver UDP/TCP timeout for the portable RFC 1035 fallback resolver.
const RESOLV_QUERY_TIMEOUT: Duration = Duration::from_secs(3);

/// Overall wall-clock deadline across all nameservers and TCP reads for one
/// portable SRV lookup (matches the documented 5-second SRV lookup budget).
const RESOLV_TOTAL_DEADLINE: Duration = Duration::from_secs(5);

/// Maximum DNS compression pointer hops to prevent malformed pointer loops.
const MAX_DNS_NAME_JUMPS: usize = 32;

/// RFC 1035 maximum wire length of a domain name (including length octets and root).
const MAX_DNS_NAME_WIRE_BYTES: usize = 255;

/// RFC 1035 maximum number of labels in a single domain name.
const MAX_DNS_LABELS: usize = 128;

/// Maximum SRV records accepted from a single DNS response (bounds memory/dial amplification).
pub const MAX_SRV_RECORDS: usize = 64;

/// Maximum TCP DNS response bytes accepted by the portable SRV resolver.
const MAX_DNS_TCP_RESPONSE_BYTES: usize = 65_535;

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

/// Pluggable DNS SRV lookup callback (`service`, `proto`, `host`).
pub type SrvLookupFn =
    Arc<dyn Fn(&str, &str, &str) -> Result<Vec<Option<SrvRecord>>, SrvLookupError> + Send + Sync>;

/// Sorts SRV records in RFC 2782 preference order: ascending `priority`,
/// and weighted random selection without replacement within each priority tier.
pub fn sort_srv_records(records: &mut [SrvRecord]) {
    sort_srv_records_with_rng(records, |upper_inclusive| {
        if upper_inclusive == 0 {
            return 0;
        }
        let mut bytes = [0u8; 8];
        if getrandom::fill(&mut bytes).is_ok() {
            u64::from_le_bytes(bytes) % (upper_inclusive + 1)
        } else {
            0
        }
    });
}

/// RFC 2782 priority-tier sorting with pluggable RNG (`next_rand(max_inclusive)`
/// returns a value in `0..=max_inclusive`) for deterministic testing.
fn sort_srv_records_with_rng<R>(records: &mut [SrvRecord], mut next_rand: R)
where
    R: FnMut(u64) -> u64,
{
    records.sort_by_key(|r| r.priority);
    let mut start = 0usize;
    while start < records.len() {
        let prio = records[start].priority;
        let mut end = start + 1;
        while end < records.len() && records[end].priority == prio {
            end += 1;
        }
        let tier = &mut records[start..end];
        if tier.len() > 1 {
            // RFC 2782: place zero-weight records first in the candidate list,
            // then repeatedly draw r in [0, sum(weights)] and pick the first
            // candidate whose cumulative weight >= r.
            tier.sort_by_key(|r| (r.weight != 0, r.target.clone(), r.port));
            let mut remaining = tier.to_vec();
            let mut ordered = Vec::with_capacity(remaining.len());
            while !remaining.is_empty() {
                let total_weight: u64 = remaining.iter().map(|r| u64::from(r.weight)).sum();
                let pick = next_rand(total_weight);
                let mut running = 0u64;
                let mut chosen_idx = remaining.len() - 1;
                for (idx, rec) in remaining.iter().enumerate() {
                    running += u64::from(rec.weight);
                    if running >= pick {
                        chosen_idx = idx;
                        break;
                    }
                }
                ordered.push(remaining.remove(chosen_idx));
            }
            tier.clone_from_slice(&ordered);
        }
        start = end;
    }
}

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
            || target.ends_with('.')
            || target.contains("..")
            || target
                .chars()
                .any(|c| c.is_whitespace() || c.is_control() || ":/\\?#[]@".contains(c))
        {
            return Err(format!("invalid noxa SRV record for {host}"));
        }
        addresses.push(join_host_port(target, &rec.port.to_string()));
    }
    Ok((addresses, trust_addr))
}

/// Returns the portable default [`SrvLookupFn`]: queries system nameservers
/// from `/etc/resolv.conf` using RFC 1035 UDP (with TCP fallback on truncation).
///
/// On Windows, `noxa-client-win32::default_srv_lookup()` overrides this with
/// native Win32 `DnsQuery_W` so Windows DNS cache, Split-DNS/VPN, NRPT, and
/// DoH settings are honored.
#[must_use]
pub fn default_srv_lookup() -> SrvLookupFn {
    Arc::new(lookup_srv_via_resolv_conf)
}

fn lookup_srv_via_resolv_conf(
    service: &str,
    proto: &str,
    host: &str,
) -> Result<Vec<Option<SrvRecord>>, SrvLookupError> {
    let nameservers = read_resolv_conf_nameservers();
    if nameservers.is_empty() {
        return Err(SrvLookupError::Other(
            "no DNS nameservers configured in /etc/resolv.conf".to_owned(),
        ));
    }
    let svc = service.trim().trim_start_matches('_');
    let pr = proto.trim().trim_start_matches('_');
    let host_clean = host.trim().trim_end_matches('.');
    if svc.is_empty() || pr.is_empty() || host_clean.is_empty() {
        return Err(SrvLookupError::Other(
            "invalid SRV query parameters".to_owned(),
        ));
    }
    let qname = format!("_{svc}._{pr}.{host_clean}");
    let txid = next_dns_txid();
    let query = build_srv_query_packet(&qname, txid).map_err(SrvLookupError::Other)?;

    let deadline = Instant::now() + RESOLV_TOTAL_DEADLINE;
    let mut last_err = None;
    for ns in nameservers {
        if Instant::now() >= deadline {
            return Err(last_err.unwrap_or_else(|| {
                SrvLookupError::Other("DNS SRV lookup deadline exceeded".to_owned())
            }));
        }
        match send_dns_query(ns, &query, txid, deadline) {
            Ok(resp) => match parse_srv_response(&resp, txid) {
                Ok(mut records) => {
                    if records.is_empty() {
                        return Err(SrvLookupError::NotFound);
                    }
                    sort_srv_records(&mut records);
                    return Ok(records.into_iter().map(Some).collect());
                }
                Err(SrvLookupError::NotFound) => return Err(SrvLookupError::NotFound),
                Err(err) => last_err = Some(err),
            },
            Err(err) => last_err = Some(SrvLookupError::Other(err)),
        }
    }

    Err(last_err.unwrap_or(SrvLookupError::NotFound))
}

fn next_dns_txid() -> u16 {
    let mut bytes = [0u8; 2];
    if getrandom::fill(&mut bytes).is_ok() {
        u16::from_be_bytes(bytes)
    } else {
        0x4E58
    }
}

fn read_resolv_conf_nameservers() -> Vec<SocketAddr> {
    let Ok(contents) = std::fs::read_to_string("/etc/resolv.conf") else {
        return Vec::new();
    };
    parse_resolv_conf_nameservers(&contents)
}

fn parse_resolv_conf_nameservers(contents: &str) -> Vec<SocketAddr> {
    let mut out = Vec::new();
    for line in contents.lines() {
        let trimmed = line.split(['#', ';']).next().unwrap_or("").trim();
        let mut parts = trimmed.split_whitespace();
        if parts.next() != Some("nameserver") {
            continue;
        }
        if let Some(ip_str) = parts.next()
            && let Ok(ip) = ip_str.parse::<IpAddr>()
        {
            out.push(SocketAddr::new(ip, 53));
        }
    }
    out
}

fn build_srv_query_packet(qname: &str, txid: u16) -> Result<Vec<u8>, String> {
    let mut pkt = Vec::with_capacity(64);
    pkt.extend_from_slice(&txid.to_be_bytes());
    pkt.extend_from_slice(&0x0100u16.to_be_bytes()); // RD=1 standard query
    pkt.extend_from_slice(&1u16.to_be_bytes()); // QDCOUNT=1
    pkt.extend_from_slice(&0u16.to_be_bytes()); // ANCOUNT=0
    pkt.extend_from_slice(&0u16.to_be_bytes()); // NSCOUNT=0
    pkt.extend_from_slice(&0u16.to_be_bytes()); // ARCOUNT=0

    let trimmed = qname.trim_end_matches('.');
    if trimmed.is_empty() || trimmed.len() > 253 {
        return Err("invalid DNS query name".to_owned());
    }
    for label in trimmed.split('.') {
        if label.is_empty() || label.len() > 63 || !label.is_ascii() {
            return Err("invalid DNS label".to_owned());
        }
        pkt.push(label.len() as u8);
        pkt.extend_from_slice(label.as_bytes());
    }
    pkt.push(0); // root label
    pkt.extend_from_slice(&DNS_TYPE_SRV.to_be_bytes());
    pkt.extend_from_slice(&DNS_CLASS_IN.to_be_bytes());
    Ok(pkt)
}

fn remaining_budget(deadline: Instant, cap: Duration) -> Result<Duration, String> {
    let rem = deadline
        .checked_duration_since(Instant::now())
        .filter(|d| !d.is_zero())
        .ok_or_else(|| "DNS query deadline exceeded".to_owned())?;
    Ok(rem.min(cap))
}

fn send_dns_query(
    ns: SocketAddr,
    query: &[u8],
    expected_txid: u16,
    deadline: Instant,
) -> Result<Vec<u8>, String> {
    let bind_addr = match ns {
        SocketAddr::V4(_) => SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0),
        SocketAddr::V6(_) => SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 0),
    };
    let sock = UdpSocket::bind(bind_addr).map_err(|e| format!("bind udp socket: {e}"))?;
    let timeout = remaining_budget(deadline, RESOLV_QUERY_TIMEOUT)?;
    sock.set_write_timeout(Some(timeout))
        .map_err(|e| format!("set udp write timeout: {e}"))?;
    sock.connect(ns)
        .map_err(|e| format!("connect nameserver {ns}: {e}"))?;
    sock.send(query)
        .map_err(|e| format!("send dns query to {ns}: {e}"))?;
    let sock =
        TimedUdpSocket::new(sock, timeout).map_err(|e| format!("set udp read timeout: {e}"))?;

    let mut buf = vec![0u8; 4096];
    let (n, _) = sock
        .recv_from(&mut buf)
        .map_err(|e| format!("recv dns response from {ns}: {e}"))?;
    buf.truncate(n);

    if buf.len() >= 12 {
        let resp_txid = u16::from_be_bytes([buf[0], buf[1]]);
        let flags = u16::from_be_bytes([buf[2], buf[3]]);
        if resp_txid == expected_txid && (flags & 0x0200) != 0 {
            return send_dns_query_tcp(ns, query, deadline);
        }
    }
    Ok(buf)
}

fn write_all_with_deadline(
    stream: &mut TcpStream,
    mut buf: &[u8],
    deadline: Instant,
) -> Result<(), String> {
    while !buf.is_empty() {
        let rem = remaining_budget(deadline, RESOLV_TOTAL_DEADLINE)?;
        stream
            .set_write_timeout(Some(rem))
            .map_err(|e| format!("set tcp write timeout: {e}"))?;
        let n = stream
            .write(buf)
            .map_err(|e| format!("write tcp dns query: {e}"))?;
        if n == 0 {
            return Err("write tcp dns query: connection closed".to_owned());
        }
        buf = &buf[n..];
    }
    Ok(())
}

fn read_exact_with_deadline(
    stream: &mut TcpStream,
    mut buf: &mut [u8],
    deadline: Instant,
) -> Result<(), String> {
    while !buf.is_empty() {
        let rem = remaining_budget(deadline, RESOLV_TOTAL_DEADLINE)?;
        stream
            .set_read_timeout(Some(rem))
            .map_err(|e| format!("set tcp read timeout: {e}"))?;
        let n = stream
            .read(buf)
            .map_err(|e| format!("read tcp dns payload: {e}"))?;
        if n == 0 {
            return Err("read tcp dns payload: unexpected EOF".to_owned());
        }
        buf = &mut buf[n..];
    }
    Ok(())
}

fn send_dns_query_tcp(ns: SocketAddr, query: &[u8], deadline: Instant) -> Result<Vec<u8>, String> {
    let connect_timeout = remaining_budget(deadline, RESOLV_QUERY_TIMEOUT)?;
    let mut stream = TcpStream::connect_timeout(&ns, connect_timeout)
        .map_err(|e| format!("connect tcp nameserver {ns}: {e}"))?;
    let len = u16::try_from(query.len()).map_err(|_| "dns query too large".to_owned())?;
    write_all_with_deadline(&mut stream, &len.to_be_bytes(), deadline)?;
    write_all_with_deadline(&mut stream, query, deadline)?;

    let mut len_buf = [0u8; 2];
    read_exact_with_deadline(&mut stream, &mut len_buf, deadline)?;
    let resp_len = usize::from(u16::from_be_bytes(len_buf));
    if resp_len == 0 || resp_len > MAX_DNS_TCP_RESPONSE_BYTES {
        return Err("invalid tcp dns response length".to_owned());
    }
    let mut resp = vec![0u8; resp_len];
    read_exact_with_deadline(&mut stream, &mut resp, deadline)?;
    Ok(resp)
}

fn parse_srv_response(pkt: &[u8], expected_txid: u16) -> Result<Vec<SrvRecord>, SrvLookupError> {
    if pkt.len() < 12 {
        return Err(SrvLookupError::Other("truncated DNS header".to_owned()));
    }
    let txid = u16::from_be_bytes([pkt[0], pkt[1]]);
    if txid != expected_txid {
        return Err(SrvLookupError::Other(
            "mismatched DNS transaction ID".to_owned(),
        ));
    }
    let flags = u16::from_be_bytes([pkt[2], pkt[3]]);
    if (flags & 0x8000) == 0 {
        return Err(SrvLookupError::Other(
            "DNS packet is not a response".to_owned(),
        ));
    }
    let rcode = flags & 0x000F;
    if rcode == 3 {
        // NXDOMAIN
        return Err(SrvLookupError::NotFound);
    }
    if rcode != 0 {
        return Err(SrvLookupError::Other(format!("DNS server rcode {rcode}")));
    }

    let qdcount = usize::from(u16::from_be_bytes([pkt[4], pkt[5]]));
    let ancount = usize::from(u16::from_be_bytes([pkt[6], pkt[7]]));

    let mut pos = 12usize;
    for _ in 0..qdcount {
        pos = skip_dns_name(pkt, pos).map_err(SrvLookupError::Other)?;
        if pos + 4 > pkt.len() {
            return Err(SrvLookupError::Other("truncated DNS question".to_owned()));
        }
        pos += 4; // QTYPE + QCLASS
    }

    let mut records = Vec::new();
    for _ in 0..ancount {
        pos = skip_dns_name(pkt, pos).map_err(SrvLookupError::Other)?;
        if pos + 10 > pkt.len() {
            return Err(SrvLookupError::Other(
                "truncated DNS answer header".to_owned(),
            ));
        }
        let rtype = u16::from_be_bytes([pkt[pos], pkt[pos + 1]]);
        let rclass = u16::from_be_bytes([pkt[pos + 2], pkt[pos + 3]]);
        let rdlen = usize::from(u16::from_be_bytes([pkt[pos + 8], pkt[pos + 9]]));
        pos += 10;
        if pos + rdlen > pkt.len() {
            return Err(SrvLookupError::Other(
                "truncated DNS answer rdata".to_owned(),
            ));
        }
        if rtype == DNS_TYPE_SRV && rclass == DNS_CLASS_IN {
            if rdlen < 7 {
                return Err(SrvLookupError::Other("malformed SRV rdata".to_owned()));
            }
            let rdata_end = pos + rdlen;
            let priority = u16::from_be_bytes([pkt[pos], pkt[pos + 1]]);
            let weight = u16::from_be_bytes([pkt[pos + 2], pkt[pos + 3]]);
            let port = u16::from_be_bytes([pkt[pos + 4], pkt[pos + 5]]);
            let (target, name_end) =
                read_dns_name(pkt, pos + 6, rdata_end).map_err(SrvLookupError::Other)?;
            if name_end != rdata_end {
                return Err(SrvLookupError::Other(
                    "SRV target length does not match RDATA bounds".to_owned(),
                ));
            }
            let candidate = SrvRecord {
                target,
                port,
                priority,
                weight,
            };
            if records.len() < MAX_SRV_RECORDS {
                records.push(candidate);
            } else if let Some((worst_idx, worst)) =
                records.iter().enumerate().max_by_key(|(_, r)| r.priority)
                && candidate.priority < worst.priority
            {
                records[worst_idx] = candidate;
            }
        }
        pos += rdlen;
    }

    Ok(records)
}

fn skip_dns_name(pkt: &[u8], mut pos: usize) -> Result<usize, String> {
    let mut labels = 0usize;
    let mut wire_len = 0usize;
    while pos < pkt.len() {
        let len = pkt[pos];
        if len == 0 {
            return Ok(pos + 1);
        }
        if (len & 0xC0) == 0xC0 {
            if pos + 2 > pkt.len() {
                return Err("truncated DNS compression pointer".to_owned());
            }
            return Ok(pos + 2);
        }
        if (len & 0xC0) != 0 {
            return Err("invalid DNS label prefix".to_owned());
        }
        let step = 1 + usize::from(len);
        pos += step;
        wire_len += step;
        labels += 1;
        if labels > MAX_DNS_LABELS || wire_len >= MAX_DNS_NAME_WIRE_BYTES || pos > pkt.len() {
            return Err("malformed DNS name".to_owned());
        }
    }
    Err("unterminated DNS name".to_owned())
}

fn read_dns_name(
    pkt: &[u8],
    start: usize,
    unjumped_limit: usize,
) -> Result<(String, usize), String> {
    let mut labels = Vec::new();
    let mut pos = start;
    let mut end_pos = None;
    let mut jumps = 0usize;
    let mut wire_len = 0usize;

    loop {
        let limit = if end_pos.is_none() {
            unjumped_limit.min(pkt.len())
        } else {
            pkt.len()
        };
        if pos >= limit {
            return Err("truncated DNS name".to_owned());
        }
        let len = pkt[pos];
        if len == 0 {
            let final_pos = end_pos.unwrap_or(pos + 1);
            if labels.is_empty() {
                return Ok((".".to_owned(), final_pos));
            }
            return Ok((format!("{}.", labels.join(".")), final_pos));
        }
        if (len & 0xC0) == 0xC0 {
            if pos + 2 > limit {
                return Err("truncated DNS compression pointer".to_owned());
            }
            let ptr = usize::from(u16::from_be_bytes([len & 0x3F, pkt[pos + 1]]));
            if ptr >= pkt.len() {
                return Err("out-of-bounds DNS compression pointer".to_owned());
            }
            if end_pos.is_none() {
                end_pos = Some(pos + 2);
            }
            pos = ptr;
            jumps += 1;
            if jumps > MAX_DNS_NAME_JUMPS {
                return Err("DNS compression pointer loop".to_owned());
            }
            continue;
        }
        if (len & 0xC0) != 0 {
            return Err("invalid DNS label prefix".to_owned());
        }
        let label_len = usize::from(len);
        let label_start = pos + 1;
        let label_end = label_start + label_len;
        if label_end > limit {
            return Err("truncated DNS label".to_owned());
        }
        wire_len += 1 + label_len;
        if labels.len() >= MAX_DNS_LABELS || wire_len >= MAX_DNS_NAME_WIRE_BYTES {
            return Err("DNS name exceeds RFC 1035 limits".to_owned());
        }
        let label = std::str::from_utf8(&pkt[label_start..label_end])
            .map_err(|_| "non-UTF8 DNS label".to_owned())?;
        labels.push(label.to_owned());
        pos = label_end;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sort_srv_records_orders_priority_then_rfc2782_weight() {
        let base = vec![
            SrvRecord {
                target: "b.example.org.".to_owned(),
                port: 12333,
                priority: 20,
                weight: 100,
            },
            SrvRecord {
                target: "a2.example.org.".to_owned(),
                port: 12333,
                priority: 5,
                weight: 10,
            },
            SrvRecord {
                target: "a1.example.org.".to_owned(),
                port: 12333,
                priority: 5,
                weight: 50,
            },
        ];

        // Picking r=15 selects a1 (cumulative 50 >= 15); picking r=55 selects a2 (50+10 >= 55).
        let mut r1 = base.clone();
        sort_srv_records_with_rng(&mut r1, |max| 15.min(max));
        assert_eq!(r1[0].target, "a1.example.org.");
        assert_eq!(r1[1].target, "a2.example.org.");
        assert_eq!(r1[2].target, "b.example.org.");

        let mut r2 = base;
        sort_srv_records_with_rng(&mut r2, |max| 55.min(max));
        assert_eq!(r2[0].target, "a2.example.org.");
        assert_eq!(r2[1].target, "a1.example.org.");
        assert_eq!(r2[2].target, "b.example.org.");
    }

    #[test]
    fn parse_resolv_conf_extracts_v4_and_v6_nameservers() {
        let sample = "# comment\nsearch lan\nnameserver 1.1.1.1 # cloudflare\nnameserver 2001:4860:4860::8888\nnameserver invalid\n";
        let ns = parse_resolv_conf_nameservers(sample);
        assert_eq!(
            ns,
            vec![
                "1.1.1.1:53".parse::<SocketAddr>().unwrap(),
                "[2001:4860:4860::8888]:53".parse::<SocketAddr>().unwrap(),
            ]
        );
    }

    #[test]
    fn parse_srv_response_decodes_compressed_target_and_nxdomain() {
        let txid = 0x1234u16;
        let mut pkt = build_srv_query_packet("_noxa._tcp.wowcraft.pw", txid).unwrap();
        // Flip QR=1, ANCOUNT=1
        pkt[2] = 0x81;
        pkt[3] = 0x80;
        pkt[6] = 0x00;
        pkt[7] = 0x01;
        // Answer name pointer to offset 12 (_noxa._tcp.wowcraft.pw)
        pkt.extend_from_slice(&[0xC0, 0x0C]);
        pkt.extend_from_slice(&DNS_TYPE_SRV.to_be_bytes());
        pkt.extend_from_slice(&DNS_CLASS_IN.to_be_bytes());
        pkt.extend_from_slice(&300u32.to_be_bytes()); // TTL
        // Target: "noxa-srv" + compression pointer to offset 24 ("wowcraft.pw")
        let mut rdata = Vec::new();
        rdata.extend_from_slice(&5u16.to_be_bytes()); // priority
        rdata.extend_from_slice(&0u16.to_be_bytes()); // weight
        rdata.extend_from_slice(&12333u16.to_be_bytes()); // port
        rdata.push(8);
        rdata.extend_from_slice(b"noxa-srv");
        rdata.extend_from_slice(&[0xC0, 23]); // pointer to "wowcraft.pw" inside question (12 + 6 + 5)
        pkt.extend_from_slice(&(rdata.len() as u16).to_be_bytes());
        pkt.extend_from_slice(&rdata);

        let recs = parse_srv_response(&pkt, txid).expect("valid SRV packet");
        assert_eq!(
            recs,
            vec![SrvRecord {
                target: "noxa-srv.wowcraft.pw.".to_owned(),
                port: 12333,
                priority: 5,
                weight: 0,
            }]
        );

        // NXDOMAIN maps to NotFound
        let mut nx = build_srv_query_packet("_noxa._tcp.missing.invalid", txid).unwrap();
        nx[2] = 0x81;
        nx[3] = 0x83; // RCODE=3
        assert_eq!(parse_srv_response(&nx, txid), Err(SrvLookupError::NotFound));
    }

    #[test]
    fn parse_srv_response_rejects_pointer_loop() {
        let txid = 0x2222u16;
        let mut pkt = build_srv_query_packet("_noxa._tcp.example.org", txid).unwrap();
        pkt[2] = 0x81;
        pkt[3] = 0x80;
        pkt[6] = 0x00;
        pkt[7] = 0x01;
        let ans_offset = pkt.len();
        pkt.extend_from_slice(&[0xC0, 0x0C]);
        pkt.extend_from_slice(&DNS_TYPE_SRV.to_be_bytes());
        pkt.extend_from_slice(&DNS_CLASS_IN.to_be_bytes());
        pkt.extend_from_slice(&60u32.to_be_bytes());
        // RDATA target points to itself
        let target_offset = (ans_offset + 12 + 6) as u16;
        let ptr_hi = 0xC0 | ((target_offset >> 8) as u8 & 0x3F);
        let ptr_lo = (target_offset & 0xFF) as u8;
        let rdata = [0, 5, 0, 0, 0x30, 0x2D, ptr_hi, ptr_lo];
        pkt.extend_from_slice(&(rdata.len() as u16).to_be_bytes());
        pkt.extend_from_slice(&rdata);
        assert!(matches!(
            parse_srv_response(&pkt, txid),
            Err(SrvLookupError::Other(_))
        ));
    }

    #[test]
    fn parse_srv_response_rejects_trailing_rdata_and_oversized_name() {
        let txid = 0x3333u16;
        let mut pkt = build_srv_query_packet("_noxa._tcp.example.org", txid).unwrap();
        pkt[2] = 0x81;
        pkt[3] = 0x80;
        pkt[6] = 0x00;
        pkt[7] = 0x01;
        pkt.extend_from_slice(&[0xC0, 0x0C]);
        pkt.extend_from_slice(&DNS_TYPE_SRV.to_be_bytes());
        pkt.extend_from_slice(&DNS_CLASS_IN.to_be_bytes());
        pkt.extend_from_slice(&60u32.to_be_bytes());
        // Valid root target "." (0x00) followed by unexpected trailing byte
        let rdata = [0, 5, 0, 0, 0x30, 0x2D, 0x00, 0xFF];
        pkt.extend_from_slice(&(rdata.len() as u16).to_be_bytes());
        pkt.extend_from_slice(&rdata);
        assert!(matches!(
            parse_srv_response(&pkt, txid),
            Err(SrvLookupError::Other(_))
        ));

        // Oversized domain name (>255 wire bytes) rejected
        let mut big = Vec::new();
        for _ in 0..6 {
            big.push(50);
            big.extend_from_slice(&[b'a'; 50]);
        }
        big.push(0);
        assert!(read_dns_name(&big, 0, big.len()).is_err());
    }
}
