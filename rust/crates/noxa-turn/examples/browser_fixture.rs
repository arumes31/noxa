//! Local, ephemeral TURN relay for Playwright private-call browser tests.
//!
//! Prints a single JSON line describing the ICE server configuration on stdout,
//! then relays traffic until stdin reaches EOF.

use std::io::{self, Write as _};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use noxa_config::TurnConfig;
use noxa_turn::{DestinationCheck, Manager, listen_with_destination_policy};

const REALM: &str = "playwright";
const SESSION_ID: &str = "fixture";

fn detect_host_ipv4() -> Ipv4Addr {
    // Chromium on Windows does not gather UDP on the loopback adapter.
    // Connecting a UDP socket queries the OS routing table without sending
    // packets; fall back to loopback in isolated/offline environments.
    if let Ok(sock) = std::net::UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))
        && sock.connect((Ipv4Addr::new(192, 0, 2, 1), 80)).is_ok()
        && let Ok(SocketAddr::V4(v4)) = sock.local_addr()
        && !v4.ip().is_loopback()
        && !v4.ip().is_unspecified()
        && !v4.ip().is_link_local()
    {
        return *v4.ip();
    }
    Ipv4Addr::LOCALHOST
}

fn turn_config(host: Ipv4Addr) -> TurnConfig {
    TurnConfig {
        managed: true,
        listen_addr: format!("{host}:0"),
        public_ip: host.to_string(),
        relay_min_port: 30000,
        relay_max_port: 59999,
        allowed_peers: Vec::new(),
        allow_public_peers: false,
        max_allocations: 64,
        bytes_per_second: 16 * 1024 * 1024,
        realm: REALM.to_owned(),
        ..TurnConfig::default()
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mgr = Manager::new(REALM, 64, 16 * 1024 * 1024);
    mgr.register(SESSION_ID, SESSION_ID);
    mgr.authorize(SESSION_ID, true);
    let lease = mgr.issue(SESSION_ID)?;

    let local_peer_policy = |allowed_host: Ipv4Addr| -> DestinationCheck {
        Arc::new(move |addr: SocketAddr| {
            addr.port() != 0
                && matches!(
                    addr.ip(),
                    IpAddr::V4(v4) if v4 == allowed_host || v4.is_loopback()
                )
        })
    };

    let host = detect_host_ipv4();
    let handle = match listen_with_destination_policy(
        turn_config(host),
        Arc::clone(&mgr),
        None,
        local_peer_policy(host),
    )
    .await
    {
        Ok(h) => h,
        Err(_) if host != Ipv4Addr::LOCALHOST => {
            listen_with_destination_policy(
                turn_config(Ipv4Addr::LOCALHOST),
                Arc::clone(&mgr),
                None,
                local_peer_policy(Ipv4Addr::LOCALHOST),
            )
            .await?
        }
        Err(err) => return Err(err.into()),
    };

    // Keep the fixture authorization lease active for the lifetime of the test worker.
    let renew_mgr = Arc::clone(&mgr);
    let renew_task = tokio::spawn(async move {
        let mut ticker = tokio::time::interval(Duration::from_secs(5));
        ticker.tick().await;
        loop {
            ticker.tick().await;
            renew_mgr.authorize(SESSION_ID, true);
        }
    });

    let servers = serde_json::json!([{
        "urls": format!("turn:{}?transport=udp", handle.udp_addr()),
        "username": lease.username,
        "credential": lease.password,
    }]);
    {
        let mut stdout = io::stdout().lock();
        serde_json::to_writer(&mut stdout, &servers)?;
        stdout.write_all(b"\n")?;
        stdout.flush()?;
    }

    let _ = tokio::task::spawn_blocking(|| {
        let mut stdin = io::stdin().lock();
        let _ = io::copy(&mut stdin, &mut io::sink());
    })
    .await;

    renew_task.abort();
    handle.close();
    Ok(())
}
