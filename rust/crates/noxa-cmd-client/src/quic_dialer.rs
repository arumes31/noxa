//! Real QUIC control-channel client transport (`QuinnQuicDialer`) built on
//! `noxa-quicconn` / `quinn` (`aws-lc-rs`, zero `ring`, 100% safe Rust).

use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use noxa_client::runtime::{
    BoxFuture, ConnError, DEFAULT_DIAL_TIMEOUT, DialedStream, QuicDialer, TofuHandshakeState,
    TransportKind,
};
use noxa_quicconn::quinn::crypto::rustls::QuicClientConfig;
use noxa_quicconn::{ALPN as QUIC_ALPN, QuicConn, quinn};
use rustls::ClientConfig;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

/// Wraps a [`QuicConn`] alongside its owning client [`quinn::Endpoint`] so the
/// UDP socket remains live for the full connection lifetime and shuts down
/// cleanly once the connection drops.
struct ClientQuicStream {
    conn: QuicConn,
    _endpoint: quinn::Endpoint,
}

impl AsyncRead for ClientQuicStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.conn).poll_read(cx, buf)
    }
}

impl AsyncWrite for ClientQuicStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.conn).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.conn).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.conn).poll_shutdown(cx)
    }
}

/// Real [`QuicDialer`] implementation dialing noXa servers over QUIC/TLS 1.3
/// using `noxa-quicconn` + `quinn` with the caller's `aws-lc-rs` TOFU/pinned
/// `rustls::ClientConfig` and ALPN `noxa-control/1`.
#[derive(Debug, Clone, Copy)]
pub struct QuinnQuicDialer {
    dial_timeout: Duration,
}

impl Default for QuinnQuicDialer {
    fn default() -> Self {
        Self::new()
    }
}

impl QuinnQuicDialer {
    /// Creates a [`QuinnQuicDialer`] with [`DEFAULT_DIAL_TIMEOUT`].
    #[must_use]
    pub const fn new() -> Self {
        Self {
            dial_timeout: DEFAULT_DIAL_TIMEOUT,
        }
    }

    /// Creates a [`QuinnQuicDialer`] with an explicit handshake timeout.
    #[must_use]
    pub const fn with_timeout(dial_timeout: Duration) -> Self {
        Self { dial_timeout }
    }
}

/// Extracts the SNI host string from `host:port` or `[ipv6]:port`.
fn server_name_str(addr: &str) -> String {
    let host = if let Some(rest) = addr.strip_prefix('[') {
        rest.split(']').next().unwrap_or("localhost")
    } else {
        addr.rsplit_once(':').map_or(addr, |(h, _)| h)
    };
    if host.is_empty() {
        "localhost".to_owned()
    } else {
        host.to_owned()
    }
}

/// Selects an ephemeral unspecified UDP bind address matching `target`'s IP family.
fn bind_addr_for_target(target: SocketAddr) -> SocketAddr {
    match target.ip() {
        IpAddr::V4(_) => SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0),
        IpAddr::V6(_) => SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 0),
    }
}

impl QuicDialer for QuinnQuicDialer {
    fn dial_quic<'a>(
        &'a self,
        addr: &'a str,
        mut tls_config: ClientConfig,
        state: Arc<Mutex<TofuHandshakeState>>,
    ) -> BoxFuture<'a, Result<DialedStream, ConnError>> {
        let timeout = self.dial_timeout;
        Box::pin(async move {
            let deadline = Instant::now() + timeout;

            // Ensure the noXa control ALPN (`noxa-control/1`) is negotiated.
            let expected_alpn = QUIC_ALPN.as_bytes();
            if !tls_config
                .alpn_protocols
                .iter()
                .any(|p| p.as_slice() == expected_alpn)
            {
                tls_config.alpn_protocols = vec![expected_alpn.to_vec()];
            }

            let quic_crypto = QuicClientConfig::try_from(tls_config)
                .map_err(|e| ConnError::Tls(format!("quic TLS client config: {e}")))?;
            let client_cfg = quinn::ClientConfig::new(Arc::new(quic_crypto));

            let resolve_budget = deadline.saturating_duration_since(Instant::now());
            if resolve_budget.is_zero() {
                return Err(ConnError::Timeout("dial quic resolve timeout".to_owned()));
            }
            let addrs: Vec<SocketAddr> =
                tokio::time::timeout(resolve_budget, tokio::net::lookup_host(addr))
                    .await
                    .map_err(|_| ConnError::Timeout("dial quic resolve timeout".to_owned()))?
                    .map_err(|e| ConnError::Io(format!("dial quic resolve {addr}: {e}")))?
                    .collect();
            if addrs.is_empty() {
                return Err(ConnError::Io(format!("dial quic: no addresses for {addr}")));
            }

            let sni = server_name_str(addr);
            let mut last_err: Option<ConnError> = None;

            for (idx, remote_addr) in addrs.iter().copied().enumerate() {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    last_err.get_or_insert_with(|| {
                        ConnError::Timeout("QUIC handshake timeout".to_owned())
                    });
                    break;
                }
                let remaining_addrs = (addrs.len() - idx) as u32;
                let addr_budget = if remaining_addrs > 1 {
                    (remaining / remaining_addrs)
                        .max(Duration::from_millis(250))
                        .min(remaining)
                } else {
                    remaining
                };
                let addr_deadline = Instant::now() + addr_budget;

                let bind_addr = bind_addr_for_target(remote_addr);
                let mut endpoint = match quinn::Endpoint::client(bind_addr) {
                    Ok(ep) => ep,
                    Err(e) => {
                        last_err = Some(ConnError::Io(format!("dial quic bind {bind_addr}: {e}")));
                        continue;
                    }
                };
                endpoint.set_default_client_config(client_cfg.clone());

                let connecting = match endpoint.connect(remote_addr, &sni) {
                    Ok(c) => c,
                    Err(e) => {
                        endpoint.close(quinn::VarInt::from_u32(0), b"");
                        last_err = Some(ConnError::Transport(format!("dial quic connect: {e}")));
                        continue;
                    }
                };

                let hs_budget = addr_deadline.saturating_duration_since(Instant::now());
                let conn = match tokio::time::timeout(hs_budget, connecting).await {
                    Ok(Ok(conn)) => conn,
                    Ok(Err(e)) => {
                        endpoint.close(quinn::VarInt::from_u32(0), b"");
                        let err = ConnError::Transport(format!("QUIC handshake failed: {e}"));
                        // Fail-closed TOFU trust error is terminal: do not retry other addresses.
                        if state
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .trust_err
                            .is_some()
                        {
                            return Err(err);
                        }
                        last_err = Some(err);
                        continue;
                    }
                    Err(_) => {
                        endpoint.close(quinn::VarInt::from_u32(0), b"");
                        last_err = Some(ConnError::Timeout("QUIC handshake timeout".to_owned()));
                        continue;
                    }
                };

                let stream_budget = addr_deadline.saturating_duration_since(Instant::now());
                let (send, recv) = match tokio::time::timeout(stream_budget, conn.open_bi()).await {
                    Ok(Ok(pair)) => pair,
                    Ok(Err(err)) => {
                        conn.close(quinn::VarInt::from_u32(0), b"");
                        endpoint.close(quinn::VarInt::from_u32(0), b"");
                        last_err = Some(ConnError::Transport(format!(
                            "QUIC open control stream: {err}"
                        )));
                        continue;
                    }
                    Err(_) => {
                        conn.close(quinn::VarInt::from_u32(0), b"");
                        endpoint.close(quinn::VarInt::from_u32(0), b"");
                        last_err = Some(ConnError::Timeout(
                            "QUIC open control stream timeout".to_owned(),
                        ));
                        continue;
                    }
                };

                let quic_conn = match endpoint.local_addr() {
                    Ok(local) => QuicConn::with_local_addr(conn, send, recv, local),
                    Err(_) => QuicConn::new(conn, send, recv),
                };
                let stream = ClientQuicStream {
                    conn: quic_conn,
                    _endpoint: endpoint,
                };

                return Ok(DialedStream {
                    stream: Box::new(stream),
                    transport: TransportKind::Quic,
                    remote_addr: Some(remote_addr.to_string()),
                });
            }

            Err(last_err.unwrap_or_else(|| ConnError::Timeout("QUIC handshake timeout".to_owned())))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quic_dialer_helpers_match_ip_family_and_sni() {
        let v4: SocketAddr = "127.0.0.1:12333".parse().unwrap();
        assert_eq!(
            bind_addr_for_target(v4),
            "0.0.0.0:0".parse::<SocketAddr>().unwrap()
        );
        let v6: SocketAddr = "[::1]:12333".parse().unwrap();
        assert_eq!(
            bind_addr_for_target(v6),
            "[::]:0".parse::<SocketAddr>().unwrap()
        );
        assert_eq!(
            server_name_str("voice.example.com:12333"),
            "voice.example.com"
        );
        assert_eq!(server_name_str("[::1]:12333"), "::1");
        assert_eq!(server_name_str("127.0.0.1:12333"), "127.0.0.1");
    }
}
