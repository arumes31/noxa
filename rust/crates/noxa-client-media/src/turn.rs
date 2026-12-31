//! One TURN allocation: connects over UDP, TCP or TLS, keeps the allocation
//! and its permissions alive and relays datagrams for one peer connection.
//! The protocol itself is `rtc::turn::client`.

use std::collections::HashSet;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::{Buf, BytesMut};
use rtc::ice::url::{ProtoType, SchemeType, Url};
use rtc::sansio::Protocol;
use rtc::shared::{TaggedBytesMut, TransportContext, TransportProtocol};
use rtc::turn::client::{Client, ClientConfig, Event};
use rustls::RootCertStore;
use rustls_pki_types::ServerName;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpStream, UdpSocket};
use tokio::sync::mpsc;
use tokio::time::{sleep_until, timeout};
use tokio_rustls::TlsConnector;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// How long an address may take to make the allocation while there are others.
const ADDRESS_TIMEOUT: Duration = Duration::from_secs(3);
const NO_ANSWER: &str = "the relay server did not answer";
const WRITE_TIMEOUT: Duration = Duration::from_secs(5);
/// Datagrams waiting for the relay; more are dropped like on a full socket.
const QUEUE: usize = 512;
const MAX_DATAGRAM: usize = 65_536;

pub(crate) enum RelayEvent {
    Ready(SocketAddr),
    Data(SocketAddr, BytesMut),
    /// The allocation could not be made or was lost.
    Failed(String),
}

/// A running allocation. Dropping it releases the allocation on the server.
pub(crate) struct Relay {
    pub(crate) addr: Option<SocketAddr>,
    pub(crate) url: String,
    /// 0 UDP, 1 TCP, 2 TLS: the first one that works is used.
    pub(crate) rank: u32,
    outbound: mpsc::Sender<(SocketAddr, BytesMut)>,
}

impl Relay {
    pub(crate) fn send(&self, peer: SocketAddr, data: BytesMut) {
        let _ = self.outbound.try_send((peer, data));
    }
}

/// The TURN URLs of an ICE server list with their credentials. STUN entries
/// are skipped: the relay server and a direct server both learn the public
/// address from the connectivity checks themselves.
pub(crate) fn turn_urls(servers: &[noxa_netproto::IceServer]) -> Vec<(Url, String, String)> {
    let mut out = Vec::new();
    for server in servers {
        for raw in &server.urls {
            match Url::parse_url(raw) {
                Ok(url) if matches!(url.scheme, SchemeType::Turn | SchemeType::Turns) => {
                    out.push((url, server.username.clone(), server.credential.clone()));
                }
                Ok(_) => {}
                Err(_) => tracing::warn!("ignoring an invalid ICE server URL"),
            }
        }
    }
    out
}

pub(crate) fn rank(url: &Url) -> u32 {
    match (url.scheme, url.proto) {
        (SchemeType::Turns, _) => 2,
        (_, ProtoType::Tcp) => 1,
        _ => 0,
    }
}

/// Starts an allocation. `deliver` gets its events with `id`; a slower
/// transport starts later, so it is only used when the faster one fails.
pub(crate) fn spawn<M: Send + 'static>(
    url: Url,
    username: String,
    password: String,
    events: mpsc::Sender<M>,
    wrap: impl Fn(RelayEvent) -> M + Send + Sync + 'static,
) -> Relay {
    let (outbound, mut inbound) = mpsc::channel(QUEUE);
    let rank = rank(&url);
    let label = format!("{}:{}:{}", url.scheme, url.host, url.port);
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(750) * rank).await;
        if inbound.is_closed() {
            return;
        }
        let user = (username, password);
        let result = match resolve(&url).await {
            Ok(servers) => run_any(&url, servers, user, &mut inbound, &events, &wrap).await,
            Err(e) => Err(e),
        };
        if let Err(reason) = result {
            let _ = events.send(wrap(RelayEvent::Failed(reason))).await;
        }
    });
    Relay {
        addr: None,
        url: label,
        rank,
        outbound,
    }
}

trait Stream: AsyncRead + AsyncWrite + Send + Unpin {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin> Stream for T {}

enum Link {
    Udp(UdpSocket, Vec<u8>),
    Stream(Box<dyn Stream>, BytesMut),
}

impl Link {
    async fn send(&mut self, data: &[u8]) -> io::Result<()> {
        match self {
            Self::Udp(socket, _) => match socket.send(data).await {
                // An ICMP error of an earlier datagram; the protocol resends.
                Err(e) if e.kind() == io::ErrorKind::ConnectionRefused => Ok(()),
                other => other.map(|_| ()),
            },
            Self::Stream(stream, _) => timeout(WRITE_TIMEOUT, stream.write_all(data))
                .await
                .map_err(|_| io::Error::from(io::ErrorKind::TimedOut))?,
        }
    }

    /// Cancel-safe: a partial message stays in the buffer.
    async fn recv(&mut self) -> io::Result<BytesMut> {
        match self {
            Self::Udp(socket, buf) => loop {
                match socket.recv(buf).await {
                    Ok(n) => return Ok(BytesMut::from(&buf[..n])),
                    Err(e)
                        if matches!(
                            e.kind(),
                            io::ErrorKind::ConnectionReset | io::ErrorKind::ConnectionRefused
                        ) =>
                    {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                    Err(e) => return Err(e),
                }
            },
            Self::Stream(stream, buf) => loop {
                if let Some(message) = take_message(buf)? {
                    return Ok(message);
                }
                if stream.read_buf(buf).await? == 0 {
                    return Err(io::ErrorKind::UnexpectedEof.into());
                }
            },
        }
    }
}

/// Splits one STUN message or ChannelData message off a TURN byte stream
/// (RFC 8656 section 12.5: ChannelData is padded to four bytes on a stream).
fn take_message(buf: &mut BytesMut) -> io::Result<Option<BytesMut>> {
    if buf.len() < 4 {
        return Ok(None);
    }
    let length = usize::from(u16::from_be_bytes([buf[2], buf[3]]));
    let (message, padding) = match buf[0] >> 6 {
        0 => (20 + length, 0),
        1 => (4 + length, (4 - length % 4) % 4),
        _ => return Err(io::ErrorKind::InvalidData.into()),
    };
    if buf.len() < message + padding {
        return Ok(None);
    }
    let out = buf.split_to(message);
    buf.advance(padding);
    Ok(Some(out))
}

fn host(url: &Url) -> &str {
    url.host.trim_matches(['[', ']'])
}

async fn resolve(url: &Url) -> Result<Vec<SocketAddr>, String> {
    let found = timeout(
        CONNECT_TIMEOUT,
        tokio::net::lookup_host((host(url), url.port)),
    );
    let found = found.await.map_err(|_| NO_ANSWER.to_owned())?;
    let found = found.map_err(|e| format!("resolving the relay server: {e}"))?;
    let mut found: Vec<SocketAddr> = found.collect();
    found.sort_by_key(SocketAddr::is_ipv6);
    Ok(found)
}

async fn connect_to(url: &Url, server: SocketAddr) -> io::Result<(Link, SocketAddr)> {
    if rank(url) == 0 {
        let any = if server.is_ipv4() {
            IpAddr::V4(Ipv4Addr::UNSPECIFIED)
        } else {
            IpAddr::V6(Ipv6Addr::UNSPECIFIED)
        };
        let socket = UdpSocket::bind((any, 0)).await?;
        crate::peer::enlarge_buffers(&socket);
        socket.connect(server).await?;
        let local = socket.local_addr()?;
        return Ok((Link::Udp(socket, vec![0; MAX_DATAGRAM]), local));
    }
    let tcp = TcpStream::connect(server).await?;
    tcp.set_nodelay(true)?;
    let local = tcp.local_addr()?;
    let stream: Box<dyn Stream> = if url.scheme == SchemeType::Turns {
        let name = ServerName::try_from(host(url).to_owned()).map_err(io::Error::other)?;
        Box::new(tls_connector()?.connect(name, tcp).await?)
    } else {
        Box::new(tcp)
    };
    Ok((Link::Stream(stream, BytesMut::new()), local))
}

/// Certificates are checked against the system store, like in a browser.
fn tls_connector() -> io::Result<TlsConnector> {
    let mut roots = RootCertStore::empty();
    for cert in rustls_native_certs::load_native_certs().certs {
        let _ = roots.add(cert);
    }
    if roots.is_empty() {
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    }
    let config = rustls::ClientConfig::builder_with_provider(Arc::new(noxa_tlscert::provider()))
        .with_safe_default_protocol_versions()
        .map_err(io::Error::other)?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(TlsConnector::from(Arc::new(config)))
}

/// [`run`] on the first address that makes the allocation: a local connect
/// does not prove that anybody answers.
async fn run_any<M>(
    url: &Url,
    servers: Vec<SocketAddr>,
    user: (String, String),
    inbound: &mut mpsc::Receiver<(SocketAddr, BytesMut)>,
    events: &mpsc::Sender<M>,
    wrap: &impl Fn(RelayEvent) -> M,
) -> Result<(), String> {
    let mut result = Err("the relay server has no address".to_owned());
    for (left, server) in (0..servers.len()).rev().zip(servers) {
        let limit = if left > 0 {
            ADDRESS_TIMEOUT
        } else {
            CONNECT_TIMEOUT
        };
        let mut ready = false;
        let on = (url, server, limit);
        result = run(on, user.clone(), inbound, events, wrap, &mut ready).await;
        if ready || result.is_ok() {
            break;
        }
    }
    result
}

/// Keeps an allocation on one address until it is lost or not needed.
async fn run<M>(
    (url, server, limit): (&Url, SocketAddr, Duration),
    (username, password): (String, String),
    inbound: &mut mpsc::Receiver<(SocketAddr, BytesMut)>,
    events: &mpsc::Sender<M>,
    wrap: &impl Fn(RelayEvent) -> M,
    ready: &mut bool,
) -> Result<(), String> {
    let give_up = Instant::now() + limit;
    let (mut link, local) = timeout(limit, connect_to(url, server))
        .await
        .map_err(|_| NO_ANSWER.to_owned())?
        .map_err(|e| format!("connecting to the relay server: {e}"))?;
    let protocol = match link {
        Link::Udp(..) => TransportProtocol::UDP,
        Link::Stream(..) => TransportProtocol::TCP,
    };
    let provider = rtc::crypto::default_provider().map_err(|e| e.to_string())?;
    let mut client = Client::new(
        ClientConfig {
            turn_serv_addr: server.to_string(),
            local_addr: local,
            transport_protocol: protocol,
            username,
            password,
            ..ClientConfig::default()
        },
        provider,
    )
    .map_err(|e| e.to_string())?;
    client.allocate(Instant::now()).map_err(|e| e.to_string())?;
    let mut relayed: Option<SocketAddr> = None;
    let mut refused: HashSet<IpAddr> = HashSet::new();
    loop {
        while let Some(event) = client.poll_event() {
            match event {
                Event::AllocateResponse(_, addr) => {
                    relayed = Some(addr);
                    *ready = true;
                    if events.send(wrap(RelayEvent::Ready(addr))).await.is_err() {
                        break;
                    }
                }
                Event::AllocateError(_, e) => return Err(format!("relay allocation refused: {e}")),
                Event::TransactionTimeout(_) if relayed.is_none() => {
                    return Err(NO_ANSWER.to_owned());
                }
                Event::DataIndicationOrChannelData(_, from, data) => {
                    let _ = events.try_send(wrap(RelayEvent::Data(from, data)));
                }
                Event::RefreshAllocationError(_, _, e) => {
                    tracing::warn!("relay refresh failed: {e}");
                }
                _ => {}
            }
        }
        while let Some(message) = client.poll_write() {
            link.send(&message.message)
                .await
                .map_err(|e| format!("relay connection lost: {e}"))?;
        }
        let mut wake = client
            .poll_timeout()
            .unwrap_or_else(|| Instant::now() + Duration::from_secs(5));
        if relayed.is_none() {
            if give_up <= Instant::now() {
                return Err(NO_ANSWER.to_owned());
            }
            wake = wake.min(give_up);
        }
        tokio::select! {
            data = link.recv() => {
                let message = data.map_err(|e| format!("relay connection lost: {e}"))?;
                // A server's mistake, or a late answer: neither ends the relay.
                let _ = client.handle_read(TaggedBytesMut {
                    now: Instant::now(),
                    transport: TransportContext {
                        local_addr: local,
                        peer_addr: server,
                        ecn: None,
                        transport_protocol: protocol,
                    },
                    message,
                });
            }
            send = inbound.recv() => {
                let Some((peer, data)) = send else {
                    if let Some(addr) = relayed
                        && let Ok(mut relay) = client.relay(addr)
                    {
                        let _ = relay.close(Instant::now());
                        while let Some(message) = client.poll_write() {
                            let _ = link.send(&message.message).await;
                        }
                    }
                    return Ok(());
                };
                let (Some(addr), now) = (relayed, Instant::now()) else { continue };
                if refused.contains(&peer.ip()) {
                    continue;
                }
                let Ok(mut relay) = client.relay(addr) else {
                    return Err("the relay allocation expired".to_owned());
                };
                // Data before the permission is granted is lost; ICE resends.
                if relay.create_permission(now, peer).is_err() {
                    refused.insert(peer.ip());
                } else {
                    let _ = relay.send_to(now, &data, peer);
                }
            }
            () = sleep_until(wake.into()) => {
                let _ = client.handle_timeout(Instant::now());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::call::common::Turn;

    #[test]
    fn stream_messages_are_split_with_padding() {
        let mut buf = BytesMut::new();
        buf.extend_from_slice(&[0x40, 0, 0, 5, 1, 2, 3, 4, 5, 0, 0, 0]);
        let mut stun = vec![0, 1, 0, 4];
        stun.extend_from_slice(&[7; 20]);
        buf.extend_from_slice(&stun);
        buf.extend_from_slice(&[0x40, 0]);
        assert_eq!(
            &take_message(&mut buf).unwrap().unwrap()[..],
            [0x40, 0, 0, 5, 1, 2, 3, 4, 5]
        );
        assert_eq!(&take_message(&mut buf).unwrap().unwrap()[..], &stun[..]);
        assert!(take_message(&mut buf).unwrap().is_none());
        assert!(take_message(&mut BytesMut::from(&[0x80u8, 0, 0, 0][..])).is_err());
    }

    #[test]
    fn only_turn_urls_are_used_and_ranked() {
        let servers = [noxa_netproto::IceServer {
            urls: [
                "stun:s.example:3478",
                "turns:t.example:5349?transport=tcp",
                "turn:t.example:3478?transport=udp",
                "turn:t.example:3478?transport=tcp",
                "nonsense",
            ]
            .map(str::to_owned)
            .to_vec(),
            username: "u".into(),
            credential: "c".into(),
        }];
        let ranks: Vec<u32> = turn_urls(&servers).iter().map(|(u, ..)| rank(u)).collect();
        assert_eq!(ranks, [2, 0, 1]);
    }

    /// A datagram goes out of the relay and the reply comes back.
    async fn round_trip(tcp: bool) {
        let far = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let far_addr = far.local_addr().unwrap();
        let manager = noxa_turn::Manager::new("test", 4, 1 << 20);
        let cfg = noxa_config::TurnConfig {
            managed: true,
            listen_addr: "127.0.0.1:0".to_owned(),
            public_ip: "127.0.0.1".to_owned(),
            relay_min_port: 30000,
            relay_max_port: 39999,
            allowed_peers: vec![far_addr.to_string()],
            max_allocations: 4,
            bytes_per_second: 1 << 20,
            realm: "test".to_owned(),
            ..noxa_config::TurnConfig::default()
        };
        let server = noxa_turn::listen(cfg, Arc::clone(&manager), None).await;
        let server = server.unwrap();
        manager.register("s", "a");
        manager.authorize("s", true);
        let lease = manager.issue("s").unwrap();
        let (addr, transport) = if tcp {
            (server.tcp_addr(), "tcp")
        } else {
            (server.udp_addr(), "udp")
        };
        let ice = [noxa_netproto::IceServer {
            urls: vec![format!("turn:{addr}?transport={transport}")],
            username: lease.username,
            credential: lease.password,
        }];
        let (url, user, pass) = turn_urls(&ice).pop().unwrap();
        let (tx, mut events) = mpsc::channel(8);
        let relay = spawn(url, user, pass, tx, |e| e);
        let next = timeout(Duration::from_secs(5), events.recv()).await;
        let addr = match next.unwrap().unwrap() {
            RelayEvent::Ready(addr) => addr,
            RelayEvent::Failed(e) => panic!("{e}"),
            RelayEvent::Data(..) => panic!("data first"),
        };
        let mut buf = [0; 64];
        // The first datagram may precede the permission.
        let (n, from) = loop {
            relay.send(far_addr, BytesMut::from(&b"ping"[..]));
            let wait = Duration::from_millis(300);
            if let Ok(got) = timeout(wait, far.recv_from(&mut buf)).await {
                break got.unwrap();
            }
        };
        assert_eq!((&buf[..n], from), (&b"ping"[..], addr));
        far.send_to(b"pong", from).await.unwrap();
        let next = timeout(Duration::from_secs(5), events.recv()).await;
        let RelayEvent::Data(from, data) = next.unwrap().unwrap() else {
            panic!("no data");
        };
        assert_eq!((from, &data[..]), (far_addr, &b"pong"[..]));
        server.close();
    }

    /// The user's network reaches only one of the server's addresses.
    #[tokio::test]
    async fn an_address_that_does_not_answer_is_not_the_last_one() {
        let silent_udp = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let silent_tcp = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let server = Turn::start(Vec::new()).await;
        for (tcp, silent) in [
            (false, silent_udp.local_addr().unwrap()),
            (true, silent_tcp.local_addr().unwrap()),
        ] {
            let (url, username, password) = turn_urls(&server.servers("s", tcp)).remove(0);
            let answers = SocketAddr::new(silent.ip(), url.port);
            let (_keep, mut inbound) = mpsc::channel(1);
            let (tx, mut events) = mpsc::channel(8);
            let servers = vec![silent, answers];
            let user = (username, password);
            let running = run_any(&url, servers, user, &mut inbound, &tx, &|e| e);
            tokio::select! {
                end = running => panic!("tcp {tcp}: {end:?}"),
                event = timeout(Duration::from_secs(8), events.recv()) => {
                    let event = event.expect("the second address").unwrap();
                    assert!(matches!(event, RelayEvent::Ready(_)), "tcp {tcp}");
                }
            }
        }
    }

    #[tokio::test]
    async fn relays_over_udp() {
        round_trip(false).await;
    }

    #[tokio::test]
    async fn relays_over_tcp() {
        round_trip(true).await;
    }
}
