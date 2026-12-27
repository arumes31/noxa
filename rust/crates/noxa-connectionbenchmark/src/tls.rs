//! Pinned TLS 1.3 client configuration matching Go's `trustedTLS` (using
//! `noxa_tlscert::provider()` / `aws-lc-rs`, zero `ring`).

use std::fmt;
use std::sync::Arc;

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{WebPkiSupportedAlgorithms, verify_tls12_signature, verify_tls13_signature};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{ClientConfig, DigitallySignedStruct, Error as TlsError};
use sha2::{Digest as _, Sha256};
use subtle::ConstantTimeEq as _;

/// Parses a hex SHA-256 certificate pin (with optional `:` separators).
pub fn parse_pin(pin: &str) -> Result<[u8; 32], PinError> {
    let clean: String = pin.chars().filter(|&c| c != ':').collect();
    if clean.len() != 64 {
        return Err(PinError::InvalidPin);
    }
    let mut out = [0u8; 32];
    let (pairs, _) = clean.as_bytes().as_chunks::<2>();
    for (slot, pair) in out.iter_mut().zip(pairs) {
        let hi = hex_nibble(pair[0]).ok_or(PinError::InvalidPin)?;
        let lo = hex_nibble(pair[1]).ok_or(PinError::InvalidPin)?;
        *slot = (hi << 4) | lo;
    }
    Ok(out)
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Errors returned by certificate-pin parsing and verification, with Go's exact
/// messages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PinError {
    InvalidPin,
    CertificateAbsent,
    CertificateMismatch,
}

impl fmt::Display for PinError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidPin => f.write_str("an existing trusted TLS connection is required"),
            Self::CertificateAbsent => f.write_str("server certificate absent"),
            Self::CertificateMismatch => {
                f.write_str("server certificate does not match the trusted connection")
            }
        }
    }
}

impl std::error::Error for PinError {}

/// Checks that `peer_certs` is non-empty and its leaf DER bytes match `want`
/// in constant time.
pub fn verify_pinned_certs(want: &[u8; 32], peer_certs: &[&[u8]]) -> Result<(), PinError> {
    let Some(leaf) = peer_certs.first() else {
        return Err(PinError::CertificateAbsent);
    };
    let actual = Sha256::digest(leaf);
    if actual.ct_eq(want).unwrap_u8() != 1 {
        return Err(PinError::CertificateMismatch);
    }
    Ok(())
}

/// Builds a TLS 1.3-only `rustls::ClientConfig` backed by
/// `noxa_tlscert::provider()` (`aws-lc-rs`) that accepts only the exact leaf
/// certificate matching `pin`.
pub fn trusted_tls_config(pin: &str) -> Result<ClientConfig, PinError> {
    let want = parse_pin(pin)?;
    let provider = Arc::new(noxa_tlscert::provider());
    let algorithms = provider.signature_verification_algorithms;
    let verifier = Arc::new(PinnedCertVerifier { want, algorithms });
    let cfg = ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .expect("aws-lc-rs supports TLS 1.3")
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_no_client_auth();
    Ok(cfg)
}

#[derive(Debug)]
struct PinnedCertVerifier {
    want: [u8; 32],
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
        verify_pinned_certs(&self.want, &[end_entity.as_ref()])
            .map(|()| ServerCertVerified::assertion())
            .map_err(|err| TlsError::General(err.to_string()))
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
