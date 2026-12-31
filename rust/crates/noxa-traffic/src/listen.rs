//! Dual-stack server sockets. A wildcard IPv6 address (`[::]:port`) also serves
//! IPv4, like Go's `net.Listen` with `":port"`; every other address binds as
//! written.

use std::io;
use std::net::{Ipv4Addr, SocketAddr};

use socket2::{Domain, Protocol, Socket, Type};
use tokio::net::{TcpListener, lookup_host};

/// Accept backlog, the same as `tokio::net::TcpListener::bind`.
const BACKLOG: i32 = 1024;

/// Returns `addr` with an IPv4-mapped IPv6 address reduced to plain IPv4. Peers
/// of a dual-stack socket must pass through this before bans, limits, allow
/// lists and loopback checks see them.
#[must_use]
pub fn canonical(addr: SocketAddr) -> SocketAddr {
    SocketAddr::new(addr.ip().to_canonical(), addr.port())
}

/// Binds a TCP listener. Pass accepted peer addresses through [`canonical`].
pub async fn bind_tcp(addr: &str) -> io::Result<TcpListener> {
    let socket = bind_first(addr, Type::STREAM, Protocol::TCP).await?;
    socket.listen(BACKLOG)?;
    TcpListener::from_std(socket.into())
}

/// Binds a non-blocking UDP socket. Reply to the address as received; pass it
/// through [`canonical`] everywhere else.
pub async fn bind_udp(addr: &str) -> io::Result<std::net::UdpSocket> {
    Ok(bind_first(addr, Type::DGRAM, Protocol::UDP).await?.into())
}

async fn bind_first(addr: &str, ty: Type, protocol: Protocol) -> io::Result<Socket> {
    let mut last = None;
    for addr in lookup_host(addr).await? {
        match bind(addr, ty, protocol) {
            Ok(socket) => return Ok(socket),
            Err(err) => last = Some(err),
        }
    }
    Err(last.unwrap_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "address resolved to no socket address",
        )
    }))
}

fn bind(addr: SocketAddr, ty: Type, protocol: Protocol) -> io::Result<Socket> {
    let wildcard = addr.is_ipv6() && addr.ip().is_unspecified();
    match bind_one(addr, wildcard, ty, protocol) {
        // A host without IPv6 still serves IPv4. A taken port must not fall
        // back: it would hide the conflict and serve half of the clients.
        Err(err)
            if wildcard
                && !matches!(
                    err.kind(),
                    io::ErrorKind::AddrInUse | io::ErrorKind::PermissionDenied
                ) =>
        {
            let v4 = SocketAddr::from((Ipv4Addr::UNSPECIFIED, addr.port()));
            bind_one(v4, false, ty, protocol)
        }
        result => result,
    }
}

fn bind_one(
    addr: SocketAddr,
    dual_stack: bool,
    ty: Type,
    protocol: Protocol,
) -> io::Result<Socket> {
    let socket = Socket::new(Domain::for_address(addr), ty, Some(protocol))?;
    if dual_stack {
        socket.set_only_v6(false)?;
    }
    // Windows gives SO_REUSEADDR another meaning: it would share a taken port.
    #[cfg(unix)]
    if ty == Type::STREAM {
        socket.set_reuse_address(true)?;
    }
    socket.set_nonblocking(true)?;
    socket.bind(&addr.into())?;
    Ok(socket)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::{TcpStream, UdpSocket};

    #[tokio::test]
    async fn wildcard_serves_ipv4_with_canonical_peers() {
        let listener = bind_tcp("[::]:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let client = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let (_, peer) = listener.accept().await.unwrap();
        assert_eq!(canonical(peer), client.local_addr().unwrap());

        let udp = UdpSocket::from_std(bind_udp("[::]:0").await.unwrap()).unwrap();
        let port = udp.local_addr().unwrap().port();
        let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        client.send_to(b"ping", ("127.0.0.1", port)).await.unwrap();
        let mut buf = [0; 8];
        let (n, peer) = udp.recv_from(&mut buf).await.unwrap();
        assert_eq!(canonical(peer), client.local_addr().unwrap());
        // Replying to the address as received reaches the IPv4 peer.
        udp.send_to(&buf[..n], peer).await.unwrap();
        assert_eq!(client.recv(&mut buf).await.unwrap(), 4);
    }

    #[tokio::test]
    async fn taken_port_is_an_error_and_explicit_addresses_stay_as_written() {
        let taken = bind_tcp("127.0.0.1:0").await.unwrap();
        let addr = taken.local_addr().unwrap();
        assert!(addr.is_ipv4());
        assert!(bind_tcp(&addr.to_string()).await.is_err());
        assert!(bind_tcp("not an address").await.is_err());
    }
}
