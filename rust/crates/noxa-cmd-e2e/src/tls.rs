//! Control-channel and file-transfer TLS 1.3 configuration, exact SHA-256
//! certificate pinning, and loopback-only insecure test mode
//! (`noxa_tlscert::provider()`, zero `ring`).

use std::io;
use std::net::{IpAddr, SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use noxa_gocompat_strconv::quote;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{WebPkiSupportedAlgorithms, verify_tls12_signature, verify_tls13_signature};
use rustls::pki_types::{CertificateDer, IpAddr as PkiIpAddr, ServerName, UnixTime};
use rustls::{
    ClientConfig, ClientConnection, DigitallySignedStruct, Error as TlsError, RootCertStore,
    StreamOwned,
};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq as _;

use crate::READ_TIMEOUT;
use crate::stream::{ControlStream, DeadlineTcpStream, TcpControlStream, TlsControlStream};

/// TLS dial mode selected by `-tls`, `-tls-fingerprint`, or `-tls-insecure`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ControlTlsMode {
    pub verify: bool,
    pub pin: String,
    pub insecure: bool,
}

/// Resolved TLS configuration for control or file-transfer connections.
pub struct ControlTlsConfig {
    pub config: ClientConfig,
    pub server_name: ServerName<'static>,
    pub insecure_loopback: bool,
}

static LOGGED_FP: AtomicBool = AtomicBool::new(false);

/// Splits a Go-style `host:port` (including bracketed IPv6 `[::1]:12333`).
pub fn split_host_port(addr: &str) -> Result<(&str, &str), String> {
    if let Some(rest) = addr.strip_prefix('[') {
        let Some((host, tail)) = rest.split_once("]:") else {
            return Err(format!("missing port in address {addr}"));
        };
        if tail.is_empty() || tail.contains(':') {
            return Err(format!("invalid port in address {addr}"));
        }
        return Ok((host, tail));
    }
    let Some((host, port)) = addr.rsplit_once(':') else {
        return Err(format!("missing port in address {addr}"));
    };
    if host.contains(':') {
        return Err(format!("too many colons in address {addr}"));
    }
    if port.is_empty() {
        return Err(format!("missing port in address {addr}"));
    }
    Ok((host, port))
}

/// Joins host and port in Go's `net.JoinHostPort` format (bracketing IPv6).
#[must_use]
pub fn join_host_port(host: &str, port: &str) -> String {
    if host.contains(':') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

/// Reports whether `addr` resolves syntactically to a loopback host.
#[must_use]
pub fn is_loopback_endpoint(addr: &str) -> bool {
    let Ok((host, _)) = split_host_port(addr) else {
        return false;
    };
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

/// Parses a colon-separated or raw 64-hex-digit SHA-256 certificate fingerprint.
pub fn parse_tls_fingerprint(value: &str) -> Result<[u8; 32], String> {
    let compact: String = value.trim().replace(':', "");
    if compact.len() != 64 {
        return Err("TLS fingerprint must contain 32 SHA-256 bytes".to_owned());
    }
    let raw = hex::decode(&compact).map_err(|e| format!("decoding TLS fingerprint: {e}"))?;
    let mut fp = [0u8; 32];
    fp.copy_from_slice(&raw);
    Ok(fp)
}

/// Checks that `peer_certs` is non-empty and its leaf DER bytes match `expected`
/// in constant time, preserving Go's exact error messages.
pub fn verify_pinned_certs(
    expected: &[u8; 32],
    expected_display: &str,
    peer_certs: &[&[u8]],
) -> Result<(), String> {
    let Some(leaf) = peer_certs.first() else {
        return Err("server presented no TLS certificate".to_owned());
    };
    let got = Sha256::digest(leaf);
    if got.ct_eq(expected).unwrap_u8() != 1 {
        return Err(format!(
            "TLS fingerprint = {}, want {expected_display}",
            noxa_tlscert::fingerprint_der(leaf)
        ));
    }
    Ok(())
}

/// Builds a TLS 1.3-only `ClientConfig` backed by `noxa_tlscert::provider()`
/// (`aws-lc-rs`) enforcing an exact SHA-256 certificate pin.
pub fn fingerprint_verified_tls_config(fingerprint: &str) -> Result<ClientConfig, String> {
    let expected = parse_tls_fingerprint(fingerprint)?;
    let provider = Arc::new(noxa_tlscert::provider());
    let algorithms = provider.signature_verification_algorithms;
    let verifier = Arc::new(PinnedCertVerifier {
        expected,
        expected_display: fingerprint.to_owned(),
        algorithms,
    });
    Ok(ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .expect("aws-lc-rs supports TLS 1.3")
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_no_client_auth())
}

pub(crate) fn system_verified_tls_config() -> ClientConfig {
    let provider = Arc::new(noxa_tlscert::provider());
    let mut roots = RootCertStore::empty();
    let native = rustls_native_certs::load_native_certs();
    for cert in native.certs {
        let _ = roots.add(cert);
    }
    if roots.is_empty() {
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    }
    ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .expect("aws-lc-rs supports TLS 1.3")
        .with_root_certificates(roots)
        .with_no_client_auth()
}

fn loopback_insecure_tls_config() -> ClientConfig {
    let provider = Arc::new(noxa_tlscert::provider());
    let algorithms = provider.signature_verification_algorithms;
    let verifier = Arc::new(LoopbackInsecureVerifier { algorithms });
    ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .expect("aws-lc-rs supports TLS 1.3")
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_no_client_auth()
}

/// Validates TLS flags and constructs the `ControlTlsConfig` when TLS is
/// enabled, returning `Ok(None)` for plaintext mode.
pub fn control_tls_config(
    addr: &str,
    mode: &ControlTlsMode,
) -> Result<Option<ControlTlsConfig>, String> {
    let mut modes = 0usize;
    if mode.verify {
        modes += 1;
    }
    if !mode.pin.is_empty() {
        modes += 1;
    }
    if mode.insecure {
        modes += 1;
    }
    if modes > 1 {
        return Err("choose only one of -tls, -tls-fingerprint, or -tls-insecure".to_owned());
    }

    if !mode.pin.is_empty() {
        let config = fingerprint_verified_tls_config(&mode.pin)?;
        return Ok(Some(ControlTlsConfig {
            config,
            server_name: server_name_for_address(addr)?,
            insecure_loopback: false,
        }));
    }
    if mode.insecure {
        if !is_loopback_endpoint(addr) {
            return Err(format!(
                "-tls-insecure is restricted to loopback addresses, got {}",
                quote(addr.as_bytes())
            ));
        }
        return Ok(Some(ControlTlsConfig {
            config: loopback_insecure_tls_config(),
            server_name: server_name_for_address(addr)?,
            insecure_loopback: true,
        }));
    }
    if mode.verify {
        let (host, _) = split_host_port(addr).map_err(|_| {
            format!(
                "TLS address {} must include a host and port",
                quote(addr.as_bytes())
            )
        })?;
        if host.is_empty() {
            return Err(format!(
                "TLS address {} must include a host and port",
                quote(addr.as_bytes())
            ));
        }
        return Ok(Some(ControlTlsConfig {
            config: system_verified_tls_config(),
            server_name: server_name_for_host(host)?,
            insecure_loopback: false,
        }));
    }
    Ok(None)
}

/// Converts a `host:port` string to a validated `ServerName` for TLS SNI.
pub fn server_name_for_address(addr: &str) -> Result<ServerName<'static>, String> {
    let host = split_host_port(addr).map_or(addr, |(h, _)| h);
    server_name_for_host(host)
}

/// Converts a hostname or IP address to a validated `ServerName` for TLS SNI,
/// failing closed on invalid names instead of substituting a fallback.
pub fn server_name_for_host(host: &str) -> Result<ServerName<'static>, String> {
    if let Ok(ip) = host.parse::<IpAddr>() {
        let pki = match ip {
            IpAddr::V4(v4) => PkiIpAddr::V4(v4.into()),
            IpAddr::V6(v6) => PkiIpAddr::V6(v6.into()),
        };
        Ok(ServerName::IpAddress(pki))
    } else {
        if host.contains('_') {
            return Err(format!(
                "invalid TLS server name {}",
                quote(host.as_bytes())
            ));
        }
        ServerName::try_from(host.to_owned())
            .map_err(|e| format!("invalid TLS server name {}: {e}", quote(host.as_bytes())))
    }
}

/// Connects a TCP socket within a single shared `timeout` deadline across all
/// resolved addresses.
pub fn connect_tcp_timeout(addr: &str, timeout: Duration) -> Result<TcpStream, String> {
    let deadline = Instant::now() + timeout;
    let addrs: Vec<SocketAddr> = addr.to_socket_addrs().map_err(|e| e.to_string())?.collect();
    let mut last_err = None;
    for sa in addrs {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err("connect timeout".to_owned());
        }
        match TcpStream::connect_timeout(&sa, remaining) {
            Ok(sock) => return Ok(sock),
            Err(e) => last_err = Some(e),
        }
    }
    Err(last_err
        .map(|e| e.to_string())
        .unwrap_or_else(|| format!("unable to resolve {addr}")))
}

/// Drives a blocking rustls client handshake to completion within a single
/// absolute `deadline` enforced on every underlying socket read and write.
pub fn complete_tls_handshake(
    conn: &mut ClientConnection,
    sock: &mut DeadlineTcpStream,
    deadline: Instant,
) -> Result<(), String> {
    let res = (|| {
        sock.set_read_deadline(Some(deadline))
            .map_err(|e| e.to_string())?;
        sock.set_write_deadline(Some(deadline))
            .map_err(|e| e.to_string())?;
        while conn.is_handshaking() {
            if Instant::now() >= deadline {
                return Err("TLS handshake timeout".to_owned());
            }
            match conn.complete_io(sock) {
                Ok(_) => {}
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
                    ) =>
                {
                    return Err("TLS handshake timeout".to_owned());
                }
                Err(e) => return Err(e.to_string()),
            }
        }
        Ok(())
    })();
    let _ = sock.set_read_deadline(None);
    let _ = sock.set_write_deadline(None);
    res
}

/// Dials the control channel in plaintext or the selected TLS 1.3 mode.
pub fn dial_tcp(addr: &str, mode: &ControlTlsMode) -> Result<Box<dyn ControlStream>, String> {
    let tls_cfg = control_tls_config(addr, mode)?;
    let deadline = Instant::now() + READ_TIMEOUT;
    let tcp = connect_tcp_timeout(addr, deadline.saturating_duration_since(Instant::now()))?;
    let Some(tls_cfg) = tls_cfg else {
        return Ok(Box::new(TcpControlStream::new(tcp)));
    };
    let mut conn = ClientConnection::new(Arc::new(tls_cfg.config), tls_cfg.server_name)
        .map_err(|e| e.to_string())?;
    let mut sock = DeadlineTcpStream::new(tcp);
    complete_tls_handshake(&mut conn, &mut sock, deadline)?;
    if !LOGGED_FP.swap(true, Ordering::AcqRel)
        && let Some(certs) = conn.peer_certificates()
        && let Some(leaf) = certs.first()
    {
        println!(
            "e2e: server TLS fingerprint: {}",
            noxa_tlscert::fingerprint_der(leaf.as_ref())
        );
    }
    Ok(Box::new(TlsControlStream::new(StreamOwned::new(
        conn, sock,
    ))))
}

#[derive(Debug)]
struct PinnedCertVerifier {
    expected: [u8; 32],
    expected_display: String,
    algorithms: WebPkiSupportedAlgorithms,
}

impl ServerCertVerifier for PinnedCertVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, TlsError> {
        verify_pinned_certs(
            &self.expected,
            &self.expected_display,
            &[end_entity.as_ref()],
        )
        .map(|()| ServerCertVerified::assertion())
        .map_err(TlsError::General)
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        verify_tls12_signature(message, cert, dss, &self.algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        verify_tls13_signature(message, cert, dss, &self.algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.algorithms.supported_schemes()
    }
}

#[derive(Debug)]
struct LoopbackInsecureVerifier {
    algorithms: WebPkiSupportedAlgorithms,
}

impl ServerCertVerifier for LoopbackInsecureVerifier {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, TlsError> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        verify_tls12_signature(message, cert, dss, &self.algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        verify_tls13_signature(message, cert, dss, &self.algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.algorithms.supported_schemes()
    }
}
