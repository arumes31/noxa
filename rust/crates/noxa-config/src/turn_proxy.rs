//! Managed TURN and TLS proxy backend configuration (`internal/config/turn_proxy.go`).

use std::net::{IpAddr, SocketAddr};

use crate::duration::GoDuration;

/// Configures the managed relay or an external coturn REST service.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnConfig {
    pub tls_proxy_listen_addr: String,
    pub tls_proxy_trusted_ips: Vec<String>,
    pub managed: bool,
    pub listen_addr: String,
    pub public_ip: String,
    pub relay_min_port: u16,
    pub relay_max_port: u16,
    pub allowed_peers: Vec<String>,
    pub allow_public_peers: bool,
    pub max_allocations: i64,
    pub bytes_per_second: i64,
    pub secret: String,
    pub realm: String,
    pub uris: Vec<String>,
    pub credentials_ttl: GoDuration,
}

impl Default for TurnConfig {
    fn default() -> Self {
        Self {
            tls_proxy_listen_addr: String::new(),
            tls_proxy_trusted_ips: Vec::new(),
            managed: false,
            listen_addr: "0.0.0.0:12340".to_string(),
            public_ip: String::new(),
            relay_min_port: 12342,
            relay_max_port: 12597,
            allowed_peers: Vec::new(),
            allow_public_peers: false,
            max_allocations: 256,
            bytes_per_second: 8_388_608,
            secret: String::new(),
            realm: "noxa".to_string(),
            uris: Vec::new(),
            credentials_ttl: GoDuration::from_hours(24),
        }
    }
}

impl TurnConfig {
    /// Validates the managed TURN TLS proxy backend settings.
    pub fn validate_tls_proxy(&self) -> Vec<String> {
        if self.tls_proxy_listen_addr.is_empty() && self.tls_proxy_trusted_ips.is_empty() {
            return Vec::new();
        }
        let mut errs = Vec::new();
        if !self.managed {
            errs.push("turn TLS proxy requires managed TURN".to_string());
        }
        let valid_endpoint = self
            .tls_proxy_listen_addr
            .parse::<SocketAddr>()
            .ok()
            .is_some_and(|ep| match ep {
                SocketAddr::V4(v4) => {
                    v4.port() != 0 && (v4.ip().is_private() || v4.ip().is_loopback())
                }
                SocketAddr::V6(_) => false,
            });
        if !valid_endpoint {
            errs.push(
                "turn.tls_proxy_listen_addr requires an explicit private or loopback IPv4:port"
                    .to_string(),
            );
        }
        if self.tls_proxy_listen_addr == self.listen_addr {
            errs.push("TURN proxy and public listeners must differ".to_string());
        }
        if self.tls_proxy_trusted_ips.is_empty() {
            errs.push("turn.tls_proxy_trusted_ips must name the TLS proxy peers".to_string());
        }
        for value in &self.tls_proxy_trusted_ips {
            let valid_ip = value.parse::<IpAddr>().ok().is_some_and(|ip| match ip {
                IpAddr::V4(v4) => v4.is_private() || v4.is_loopback(),
                IpAddr::V6(_) => false,
            });
            if !valid_ip {
                errs.push(
                    "turn.tls_proxy_trusted_ips requires exact private or loopback IPv4 addresses"
                        .to_string(),
                );
            }
        }
        errs
    }
}
