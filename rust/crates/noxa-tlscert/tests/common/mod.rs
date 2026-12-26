//! What the tests of this crate share: a scratch folder and a TLS 1.3
//! handshake in memory with the provider of the crate.
#![allow(dead_code)]

use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use noxa_tlscert::{Certificate, fingerprint_der};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::aws_lc_rs::kx_group;
use rustls::crypto::{CryptoProvider, SupportedKxGroup};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{ClientConfig, ClientConnection, ServerConfig, ServerConnection};

/// A folder of this test that is removed at the end.
pub struct Scratch(pub PathBuf);

impl Scratch {
    pub fn new() -> Self {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).expect("clock");
        let path = std::env::temp_dir().join(format!(
            "noxa-tlscert-{}-{}",
            std::process::id(),
            nanos.as_nanos()
        ));
        fs::create_dir(&path).expect("scratch folder");
        Self(path)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

pub fn group(id: &str) -> &'static dyn SupportedKxGroup {
    match id {
        "4588" => kx_group::X25519MLKEM768,
        "4587" => kx_group::SECP256R1MLKEM768,
        "29" => kx_group::X25519,
        "23" => kx_group::SECP256R1,
        "24" => kx_group::SECP384R1,
        _ => panic!("group {id}"),
    }
}

/// A client's check of the server: the pinned fingerprint, as the noxa
/// clients do it, and the signature of the handshake.
#[derive(Debug)]
struct Pin(String, Arc<CryptoProvider>);

impl ServerCertVerifier for Pin {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        if fingerprint_der(end_entity) == self.0 {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(rustls::Error::General("another certificate".into()))
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        let algorithms = &self.1.signature_verification_algorithms;
        rustls::crypto::verify_tls12_signature(message, cert, dss, algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        let algorithms = &self.1.signature_verification_algorithms;
        rustls::crypto::verify_tls13_signature(message, cert, dss, algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.1.signature_verification_algorithms.supported_schemes()
    }
}

/// A TLS 1.3 server with the provider of the crate.
pub fn server_config(cert: &Certificate) -> Arc<ServerConfig> {
    let config = ServerConfig::builder_with_provider(Arc::new(noxa_tlscert::provider()))
        .with_protocol_versions(&[&rustls::version::TLS13])
        .expect("TLS 1.3")
        .with_no_client_auth()
        .with_single_cert(cert.chain.clone(), cert.key.clone_key())
        .expect("certificate");
    Arc::new(config)
}

/// The order in which Go's crypto/tls (1.27) uses the groups of a
/// configuration, whatever the order of its CurvePreferences: the hybrid
/// groups, P-384, X25519, P-256.
const GO_ORDER: [&str; 5] = ["4588", "4587", "24", "29", "23"];

/// A TLS 1.3 client that offers the groups and pins the fingerprint. Like
/// a Go client it offers them in Go's order, not in the order of the list:
/// a line of the golden file is what Go answers for a set of groups. An
/// offer that starts with `=` is sent as it is listed, which is what
/// rustls does with the groups of a provider.
pub fn client(offer: &str, fingerprint: &str) -> ClientConnection {
    let as_listed = offer.strip_prefix('=');
    let offered: Vec<&str> = as_listed.unwrap_or(offer).split(',').collect();
    assert!(offered.iter().all(|id| GO_ORDER.contains(id)), "{offer}");
    let in_go_order = GO_ORDER.iter().filter(|id| offered.contains(id));
    let ids: Vec<&str> = match as_listed {
        Some(_) => offered.clone(),
        None => in_go_order.copied().collect(),
    };
    let provider = Arc::new(CryptoProvider {
        kx_groups: ids.into_iter().map(group).collect(),
        ..noxa_tlscert::provider()
    });
    let config = ClientConfig::builder_with_provider(provider.clone())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .expect("TLS 1.3")
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(Pin(fingerprint.to_owned(), provider)))
        .with_no_client_auth();
    let name = ServerName::try_from("localhost").expect("name");
    ClientConnection::new(Arc::new(config), name).expect("client")
}

pub fn negotiated(group: Option<&'static dyn SupportedKxGroup>) -> String {
    u16::from(group.expect("a group").name()).to_string()
}

/// A handshake of the port with itself, in memory: the group, or
/// "refused".
pub fn handshake_in_memory(offer: &str, cert: &Certificate, fingerprint: &str) -> String {
    let mut server = ServerConnection::new(server_config(cert)).expect("server");
    let mut client = client(offer, fingerprint);
    let mut wire = Vec::new();
    while client.is_handshaking() || server.is_handshaking() {
        wire.clear();
        client.write_tls(&mut wire).expect("write");
        if !wire.is_empty() {
            server.read_tls(&mut &wire[..]).expect("read");
            if server.process_new_packets().is_err() {
                return "refused".into();
            }
        }
        wire.clear();
        server.write_tls(&mut wire).expect("write");
        if !wire.is_empty() {
            client.read_tls(&mut &wire[..]).expect("read");
            if client.process_new_packets().is_err() {
                return "refused".into();
            }
        }
    }
    let group = negotiated(client.negotiated_key_exchange_group());
    assert_eq!(group, negotiated(server.negotiated_key_exchange_group()));
    group
}
