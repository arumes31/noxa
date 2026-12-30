//! SSRF destination policy and top-level managed TURN listener wiring
//! (port of `internal/turn/listener.go`).

use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use noxa_config::TurnConfig;
use noxa_traffic::Counter;
use tokio::net::{TcpListener, UdpSocket};
use tokio::sync::watch;
use tokio::task::AbortHandle;

use crate::error::Error;
use crate::managed::{DestinationCheck, Generator, Manager, PortRangeConfig};
use crate::proxy_listener::ProxyListener;
use crate::stun_turn::TurnCore;
use crate::tcp_listener::{LimitedTcpListener, RawTcpListener};

/// Denied special IPv4 prefixes matching `internal/turn/listener.go`.
const DENIED_IPV4_CIDRS: [(Ipv4Addr, u8); 14] = [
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

/// Builds the SSRF destination filter matching Go's `DestinationPolicy`:
/// - exact `ip:port` entries in `exact` are always allowed (port > 0),
/// - any `self_ips` not in `exact` are denied,
/// - if `public` is true, non-special IPv4 addresses are allowed; IPv6 and
///   all 14 special IPv4 networks (loopback, RFC1918, CGNAT, link-local,
///   documentation, multicast, reserved) are denied.
#[must_use]
pub fn destination_policy(exact: &[String], public: bool, self_ips: &[IpAddr]) -> DestinationCheck {
    let mut allowed: HashSet<SocketAddr> = HashSet::new();
    for value in exact {
        if let Ok(ap) = value.parse::<SocketAddr>() {
            allowed.insert(SocketAddr::new(unmap_ip(ap.ip()), ap.port()));
        }
    }
    let own: Vec<IpAddr> = self_ips.iter().map(|&ip| unmap_ip(ip)).collect();

    Arc::new(move |address: SocketAddr| {
        if address.port() == 0 {
            return false;
        }
        let ip = unmap_ip(address.ip());
        let normalized = SocketAddr::new(ip, address.port());
        if allowed.contains(&normalized) {
            return true;
        }
        if own.contains(&ip) {
            return false;
        }
        if !public {
            return false;
        }
        let IpAddr::V4(v4) = ip else {
            return false;
        };
        for (net, prefix_len) in DENIED_IPV4_CIDRS {
            if ipv4_prefix_contains(net, prefix_len, v4) {
                return false;
            }
        }
        true
    })
}

fn ipv4_prefix_contains(network: Ipv4Addr, prefix_len: u8, addr: Ipv4Addr) -> bool {
    let mask = if prefix_len == 0 {
        0u32
    } else {
        u32::MAX << (32 - prefix_len)
    };
    (u32::from(network) & mask) == (u32::from(addr) & mask)
}

fn unmap_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V4(v4) => IpAddr::V4(v4),
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(IpAddr::V6(v6), IpAddr::V4),
    }
}

/// Running managed TURN server handle returned by [`listen`].
pub struct TurnServerHandle {
    udp_addr: SocketAddr,
    tcp_addr: SocketAddr,
    proxy_addr: Option<SocketAddr>,
    manager: Arc<Manager>,
    tcp_listener: Arc<LimitedTcpListener>,
    proxy_listener: Option<Arc<LimitedTcpListener>>,
    close_tx: watch::Sender<bool>,
    tasks: Vec<AbortHandle>,
    closed: AtomicBool,
}

impl TurnServerHandle {
    #[must_use]
    pub const fn udp_addr(&self) -> SocketAddr {
        self.udp_addr
    }

    #[must_use]
    pub const fn tcp_addr(&self) -> SocketAddr {
        self.tcp_addr
    }

    #[must_use]
    pub const fn proxy_addr(&self) -> Option<SocketAddr> {
        self.proxy_addr
    }

    /// Stops all listeners, cancels background sweepers, and closes the
    /// manager and all active relay allocations.
    pub fn close(&self) {
        if self.closed.swap(true, Ordering::AcqRel) {
            return;
        }
        let _ = self.close_tx.send(true);
        self.manager.close();
        self.tcp_listener.close();
        if let Some(p) = &self.proxy_listener {
            p.close();
        }
        for task in &self.tasks {
            task.abort();
        }
    }
}

impl Drop for TurnServerHandle {
    fn drop(&mut self) {
        self.close();
    }
}

/// Validates `cfg`, opens UDP, TCP, and optional TLS-proxy TCP TURN listeners,
/// starts the 1-second manager sweeper, and returns a [`TurnServerHandle`].
pub async fn listen(
    cfg: TurnConfig,
    manager: Arc<Manager>,
    counter: Option<Arc<Counter>>,
) -> Result<TurnServerHandle, Error> {
    let public_ip: IpAddr = cfg
        .public_ip
        .parse()
        .map_err(|e| Error::invalid(format!("invalid public_ip: {e}")))?;
    let allowed_peer = destination_policy(&cfg.allowed_peers, cfg.allow_public_peers, &[public_ip]);
    listen_with_destination_policy(cfg, manager, counter, allowed_peer).await
}

/// Starts a managed TURN server using an explicit peer [`DestinationCheck`].
///
/// Production callers should use [`listen`], which enforces the SSRF-hardened
/// [`destination_policy`]. Local test fixtures may supply a narrower policy
/// (such as allowing only the local host IP) to relay loopback/host peers.
pub async fn listen_with_destination_policy(
    cfg: TurnConfig,
    manager: Arc<Manager>,
    counter: Option<Arc<Counter>>,
    allowed_peer: DestinationCheck,
) -> Result<TurnServerHandle, Error> {
    let listen_addr = parse_listen_addr(&cfg.listen_addr)?;
    let public_ip: IpAddr = cfg
        .public_ip
        .parse()
        .map_err(|e| Error::invalid(format!("invalid public_ip: {e}")))?;
    let proxy_bind = if cfg.tls_proxy_listen_addr.is_empty() {
        None
    } else {
        Some(parse_listen_addr(&cfg.tls_proxy_listen_addr)?)
    };

    let generator = Arc::new(Generator {
        traffic: counter.clone(),
        manager: Arc::clone(&manager),
        port_range: PortRangeConfig {
            relay_address: public_ip,
            bind_address: listen_addr.ip(),
            min_port: cfg.relay_min_port,
            max_port: cfg.relay_max_port,
        },
        allowed_peer,
    });
    generator.validate()?;

    let core = TurnCore::new(
        cfg.realm.clone(),
        Arc::clone(&manager),
        Arc::clone(&generator),
    )?;

    let udp_sock = Arc::new(UdpSocket::bind(listen_addr).await?);
    let udp_addr = udp_sock.local_addr()?;

    let tcp_bind = if listen_addr.port() == 0 {
        SocketAddr::new(listen_addr.ip(), 0)
    } else {
        listen_addr
    };
    let raw_tcp = TcpListener::bind(tcp_bind).await?;
    let tcp_addr = raw_tcp.local_addr()?;

    let max_tcp = usize::try_from(cfg.max_allocations)
        .unwrap_or(256)
        .saturating_mul(2)
        .saturating_add(64);
    let limited_tcp =
        LimitedTcpListener::new(RawTcpListener::direct(raw_tcp)?, max_tcp, counter.clone());

    let (proxy_addr, proxy_listener) = if let Some(bind_addr) = proxy_bind {
        let backend = TcpListener::bind(bind_addr).await?;
        let proxy = ProxyListener::new(backend, &cfg.tls_proxy_trusted_ips)?;
        let addr = proxy.local_addr();
        let limited_proxy =
            LimitedTcpListener::new(RawTcpListener::Proxied(proxy), max_tcp, counter.clone());
        (Some(addr), Some(limited_proxy))
    } else {
        (None, None)
    };

    let (close_tx, close_rx) = watch::channel(false);
    let mut tasks = Vec::with_capacity(4);
    tasks.push(core.spawn_udp(udp_sock, counter, close_rx.clone()));
    tasks.push(core.spawn_tcp(Arc::clone(&limited_tcp), close_rx.clone()));
    if let Some(limited_proxy) = &proxy_listener {
        tasks.push(core.spawn_tcp(Arc::clone(limited_proxy), close_rx.clone()));
    }

    let sweep_mgr = Arc::clone(&manager);
    let mut sweep_close = close_rx;
    let sweep_task = tokio::spawn(async move {
        let mut ticker = tokio::time::interval(Duration::from_secs(1));
        ticker.tick().await;
        loop {
            tokio::select! {
                biased;
                _ = wait_closed(&mut sweep_close) => break,
                _ = ticker.tick() => {
                    sweep_mgr.sweep();
                }
            }
        }
    });
    tasks.push(sweep_task.abort_handle());

    Ok(TurnServerHandle {
        udp_addr,
        tcp_addr,
        proxy_addr,
        manager,
        tcp_listener: limited_tcp,
        proxy_listener,
        close_tx,
        tasks,
        closed: AtomicBool::new(false),
    })
}

fn parse_listen_addr(addr: &str) -> Result<SocketAddr, Error> {
    if let Ok(sa) = addr.parse::<SocketAddr>() {
        return Ok(sa);
    }
    if let Some(port_str) = addr.strip_prefix(':') {
        let port: u16 = port_str
            .parse()
            .map_err(|e| Error::invalid(format!("invalid listen port: {e}")))?;
        return Ok(SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), port));
    }
    Err(Error::invalid(format!("invalid listen_addr {addr:?}")))
}

async fn wait_closed(rx: &mut watch::Receiver<bool>) {
    if *rx.borrow() {
        return;
    }
    while rx.changed().await.is_ok() {
        if *rx.borrow() {
            return;
        }
    }
}
