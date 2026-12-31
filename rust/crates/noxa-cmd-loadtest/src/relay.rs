//! TURN relaying for `-ice-relay-only` (`webrtc.ICETransportPolicyRelay` in
//! `cmd/loadtest/main.go`).
//!
//! The peer connection has no TURN client. It keeps talking plain UDP on
//! loopback: each server candidate is replaced by a local socket whose traffic
//! goes through the allocation, and only the relayed address is offered.

use std::collections::HashMap;
use std::io;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use noxa_netproto::IceServer;
use noxa_turn::{Error as TurnError, TurnClient};
use tokio::net::UdpSocket;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinSet;
use tokio::time::timeout;

use crate::protocol::ProtocolError;

/// Connecting and allocating on one address.
const ADDRESS_TIMEOUT: Duration = Duration::from_secs(10);
const ALLOCATION_LIFETIME_SECS: u32 = 600;
/// Permissions last five minutes.
const REFRESH_INTERVAL: Duration = Duration::from_secs(60);

type StandInRequest = (SocketAddr, oneshot::Sender<Option<SocketAddr>>);

/// One TURN allocation. Dropping it releases the allocation.
pub struct TurnRelay {
    relayed: SocketAddr,
    requests: mpsc::Sender<StandInRequest>,
}

impl TurnRelay {
    /// Allocates on the first supplied TURN server that accepts, for the peer
    /// connection bound to the loopback address `local`.
    ///
    /// shortcut: `turns:` URIs are skipped; add TLS to `TurnClient` when a test
    /// target offers nothing else.
    pub async fn allocate(
        servers: &[IceServer],
        local: SocketAddr,
    ) -> Result<Arc<Self>, ProtocolError> {
        let mut last = "the server supplied no usable turn: URI".to_owned();
        for server in servers {
            for uri in &server.urls {
                let Some((address, tcp)) = parse_turn_uri(uri) else {
                    continue;
                };
                match connect(&address, tcp, server).await {
                    Ok((client, relayed)) => {
                        let (requests, rx) = mpsc::channel(8);
                        tokio::spawn(run(client, local, rx));
                        return Ok(Arc::new(Self { relayed, requests }));
                    }
                    Err(e) => last = format!("{address}: {e}"),
                }
            }
        }
        Err(ProtocolError::Message(format!(
            "allocating a TURN relay: {last}"
        )))
    }

    /// Returns `sdp` with the relayed address as its only candidate.
    #[must_use]
    pub fn local_sdp(&self, sdp: &str) -> String {
        let candidate = format!(
            "a=candidate:1 1 udp 16777215 {} {} typ relay raddr 0.0.0.0 rport 0\r\n",
            self.relayed.ip(),
            self.relayed.port()
        );
        let mut out = String::with_capacity(sdp.len());
        for line in sdp.lines() {
            if line.starts_with("a=candidate:") {
                continue;
            }
            out.push_str(line);
            out.push_str("\r\n");
            if line.starts_with("a=ice-pwd:") {
                out.push_str(&candidate);
            }
        }
        out
    }

    /// Returns `sdp` with every candidate replaced by its local stand-in.
    pub async fn remote_sdp(&self, sdp: &str) -> String {
        let mut out = String::with_capacity(sdp.len());
        for line in sdp.lines() {
            if let Some(candidate) = line.strip_prefix("a=candidate:") {
                let Some(stand_in) = self.remote_candidate(candidate).await else {
                    continue;
                };
                out.push_str("a=");
                out.push_str(&stand_in);
            } else {
                out.push_str(line);
            }
            out.push_str("\r\n");
        }
        out
    }

    /// Returns the local stand-in for a server candidate, or `None` when the
    /// relay cannot or may not reach it.
    pub async fn remote_candidate(&self, candidate: &str) -> Option<String> {
        let fields: Vec<&str> = candidate
            .strip_prefix("candidate:")
            .unwrap_or(candidate)
            .split_whitespace()
            .collect();
        let &[foundation, component, transport, priority, ip, port, ..] = &fields[..] else {
            return None;
        };
        if !transport.eq_ignore_ascii_case("udp") {
            return None;
        }
        let peer = SocketAddr::new(ip.parse::<Ipv4Addr>().ok()?.into(), port.parse().ok()?);
        let (tx, rx) = oneshot::channel();
        self.requests.send((peer, tx)).await.ok()?;
        let stand_in = rx.await.ok()??;
        Some(format!(
            "candidate:{foundation} {component} udp {priority} {} {} typ host",
            stand_in.ip(),
            stand_in.port()
        ))
    }
}

/// Splits `turn:host[:port][?transport=udp|tcp]` into address and "is TCP".
fn parse_turn_uri(uri: &str) -> Option<(String, bool)> {
    let rest = uri.strip_prefix("turn:")?;
    let (host, query) = rest.split_once('?').unwrap_or((rest, ""));
    let tcp = match query {
        "" | "transport=udp" => false,
        "transport=tcp" => true,
        _ => return None,
    };
    let has_port = host.rsplit_once(':').is_some_and(|(name, port)| {
        !port.contains(']') && (name.ends_with(']') || !name.contains(':'))
    });
    Some(if has_port {
        (host.to_owned(), tcp)
    } else {
        (format!("{host}:3478"), tcp)
    })
}

async fn connect(
    address: &str,
    tcp: bool,
    server: &IceServer,
) -> Result<(TurnClient, SocketAddr), TurnError> {
    let targets = tokio::net::lookup_host(address).await?.collect();
    connect_any(targets, tcp, server).await
}

/// Allocates on the first address that accepts, IPv4 first.
async fn connect_any(
    mut targets: Vec<SocketAddr>,
    tcp: bool,
    server: &IceServer,
) -> Result<(TurnClient, SocketAddr), TurnError> {
    targets.sort_by_key(SocketAddr::is_ipv6);
    let mut last = TurnError::Io(io::Error::new(io::ErrorKind::NotFound, "no address"));
    for target in targets {
        match timeout(ADDRESS_TIMEOUT, connect_address(target, tcp, server)).await {
            Ok(Ok(allocated)) => return Ok(allocated),
            Ok(Err(e)) => last = e,
            Err(e) => last = TurnError::Io(e.into()),
        }
    }
    Err(last)
}

async fn connect_address(
    target: SocketAddr,
    tcp: bool,
    server: &IceServer,
) -> Result<(TurnClient, SocketAddr), TurnError> {
    // The realm comes with the server's challenge.
    let mut client = if tcp {
        TurnClient::connect_tcp(target, &server.username, &server.credential, "", None).await?
    } else {
        TurnClient::connect_udp(target, &server.username, &server.credential, "").await?
    };
    let relayed = client.allocate().await?;
    Ok((client, relayed))
}

async fn run(
    mut client: TurnClient,
    local: SocketAddr,
    mut requests: mpsc::Receiver<StandInRequest>,
) {
    let mut stand_ins: HashMap<SocketAddr, Arc<UdpSocket>> = HashMap::new();
    let mut readers = JoinSet::new();
    let (outbound_tx, mut outbound) = mpsc::channel::<(SocketAddr, Vec<u8>)>(256);
    let mut refresh = tokio::time::interval_at(
        tokio::time::Instant::now() + REFRESH_INTERVAL,
        REFRESH_INTERVAL,
    );
    loop {
        tokio::select! {
            request = requests.recv() => {
                let Some((peer, reply)) = request else { break };
                if !stand_ins.contains_key(&peer)
                    && let Ok(socket) = stand_in(&mut client, peer, local).await
                {
                    let socket = Arc::new(socket);
                    stand_ins.insert(peer, Arc::clone(&socket));
                    let tx = outbound_tx.clone();
                    readers.spawn(async move {
                        let mut buf = vec![0u8; 2048];
                        loop {
                            // An ICMP error from a closing peer is not final.
                            if let Ok(n) = socket.recv(&mut buf).await
                                && tx.send((peer, buf[..n].to_vec())).await.is_err()
                            {
                                return;
                            }
                        }
                    });
                }
                let address = stand_ins.get(&peer).and_then(|s| s.local_addr().ok());
                let _ = reply.send(address);
            }
            Some((peer, data)) = outbound.recv() => {
                if client.send_indication(peer, &data).await.is_err() {
                    break;
                }
            }
            received = client.recv_data(REFRESH_INTERVAL) => match received {
                Ok((Some(peer), data)) => {
                    if let Some(socket) = stand_ins.get(&peer) {
                        let _ = socket.send(&data).await;
                    }
                }
                Err(TurnError::Io(e)) if e.kind() != io::ErrorKind::TimedOut => break,
                _ => {}
            },
            _ = refresh.tick() => {
                let _ = client.refresh(ALLOCATION_LIFETIME_SECS).await;
                for &peer in stand_ins.keys() {
                    let _ = client.create_permission(peer).await;
                }
            }
        }
    }
    let _ = client.refresh(0).await;
}

async fn stand_in(
    client: &mut TurnClient,
    peer: SocketAddr,
    local: SocketAddr,
) -> Result<UdpSocket, TurnError> {
    client.create_permission(peer).await?;
    let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    socket.connect(local).await?;
    Ok(socket)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn every_resolved_address_is_tried_ipv4_first() {
        let (seen_tx, mut seen) = mpsc::channel(4);
        let mut targets = vec!["[::1]:1".parse().unwrap()];
        for _ in 0..2 {
            // Accepts and hangs up, so no address can allocate.
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            targets.push(address);
            let seen_tx = seen_tx.clone();
            tokio::spawn(async move {
                let _ = listener.accept().await;
                let _ = seen_tx.send(address).await;
            });
        }
        let want = targets[1..].to_vec();
        let server = IceServer::default();
        assert!(connect_any(targets, true, &server).await.is_err());
        assert_eq!(seen.recv().await, Some(want[0]));
        assert_eq!(seen.recv().await, Some(want[1]));
    }

    #[test]
    fn turn_uris() {
        for (uri, want) in [
            (
                "turn:127.0.0.1:12366?transport=tcp",
                Some(("127.0.0.1:12366", true)),
            ),
            (
                "turn:turn.example.org",
                Some(("turn.example.org:3478", false)),
            ),
            ("turn:[::1]:5?transport=udp", Some(("[::1]:5", false))),
            ("turn:[::1]", Some(("[::1]:3478", false))),
            ("turns:turn.example.org", None),
            ("stun:turn.example.org", None),
        ] {
            assert_eq!(
                parse_turn_uri(uri),
                want.map(|(address, tcp)| (address.to_owned(), tcp)),
                "{uri}"
            );
        }
    }
}
