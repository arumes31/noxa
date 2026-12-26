//! A certificate file and a key file as one pair: what Go's
//! `tls.X509KeyPair` does for `Ensure`.

use std::fmt;

use rustls::crypto::aws_lc_rs::sign::any_supported_type;
use rustls::pki_types::{
    CertificateDer, PrivateKeyDer, PrivatePkcs1KeyDer, PrivatePkcs8KeyDer, PrivateSec1KeyDer,
};
use x509_parser::prelude::{FromDer, SubjectPublicKeyInfo};

use crate::{Certificate, leaf, pem};

/// Why two files are not a certificate with its key. The texts are those
/// of Go's `crypto/tls`, except after the colon of [`PairError::Certificate`]
/// and [`PairError::Key`], which name what the Rust libraries found.
#[derive(Debug, PartialEq, Eq)]
pub enum PairError {
    /// The certificate file has no PEM block.
    NoCertificatePem,
    /// The certificate file has one block, and it is a private key.
    CertificateIsKey,
    /// The certificate file has blocks of these types and no certificate.
    NoCertificateBlock(Vec<String>),
    /// The key file has no PEM block.
    NoKeyPem,
    /// The key file has one block, and it is a certificate.
    KeyIsCertificate,
    /// The key file has blocks of these types and no private key.
    NoKeyBlock(Vec<String>),
    /// The first certificate cannot be parsed.
    Certificate(String),
    /// The private key cannot be parsed.
    Key(String),
    /// The key is of another kind than the certificate's.
    KeyTypeMismatch,
    /// The key is not the certificate's.
    KeyMismatch,
}

impl fmt::Display for PairError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoCertificatePem => {
                f.write_str("tls: failed to find any PEM data in certificate input")
            }
            Self::CertificateIsKey => f.write_str(
                "tls: failed to find certificate PEM data in certificate input, but did find a private key; PEM inputs may have been switched",
            ),
            Self::NoCertificateBlock(skipped) => write!(
                f,
                "tls: failed to find \"CERTIFICATE\" PEM block in certificate input after skipping PEM blocks of the following types: [{}]",
                skipped.join(" ")
            ),
            Self::NoKeyPem => f.write_str("tls: failed to find any PEM data in key input"),
            Self::KeyIsCertificate => f.write_str(
                "tls: found a certificate rather than a key in the PEM for the private key",
            ),
            Self::NoKeyBlock(skipped) => write!(
                f,
                "tls: failed to find PEM block with type ending in \"PRIVATE KEY\" in key input after skipping PEM blocks of the following types: [{}]",
                skipped.join(" ")
            ),
            Self::Certificate(error) => write!(f, "x509: {error}"),
            Self::Key(error) => write!(f, "tls: failed to parse private key: {error}"),
            Self::KeyTypeMismatch => {
                f.write_str("tls: private key type does not match public key type")
            }
            Self::KeyMismatch => f.write_str("tls: private key does not match public key"),
        }
    }
}

impl std::error::Error for PairError {}

/// The algorithm and the key bits of a SubjectPublicKeyInfo.
fn public_key(spki: &[u8]) -> Option<(String, Vec<u8>)> {
    let (_, info) = SubjectPublicKeyInfo::from_der(spki).ok()?;
    Some((
        info.algorithm.algorithm.to_id_string(),
        info.subject_public_key.data.to_vec(),
    ))
}

/// Reads a certificate chain and a private key from PEM and checks that
/// the key is the one of the first certificate.
pub(crate) fn key_pair(cert_pem: &[u8], key_pem: &[u8]) -> Result<Certificate, PairError> {
    let mut chain = Vec::new();
    let mut skipped = Vec::new();
    for (kind, der) in pem::blocks(cert_pem) {
        if kind == "CERTIFICATE" {
            chain.push(CertificateDer::from(der));
        } else {
            skipped.push(kind);
        }
    }
    if chain.is_empty() {
        return Err(match &skipped[..] {
            [] => PairError::NoCertificatePem,
            [one] if one.ends_with("PRIVATE KEY") => PairError::CertificateIsKey,
            _ => PairError::NoCertificateBlock(skipped),
        });
    }

    let mut skipped = Vec::new();
    let mut key_der = None;
    for (kind, der) in pem::blocks(key_pem) {
        if kind == "PRIVATE KEY" || kind.ends_with(" PRIVATE KEY") {
            key_der = Some(der);
            break;
        }
        skipped.push(kind);
    }
    let Some(key_der) = key_der else {
        return Err(match &skipped[..] {
            [] => PairError::NoKeyPem,
            [one] if one == "CERTIFICATE" => PairError::KeyIsCertificate,
            _ => PairError::NoKeyBlock(skipped),
        });
    };

    let certificate = leaf(&chain).map_err(|error| match error {
        crate::Error::ParseLeaf(text) => PairError::Certificate(text),
        other => PairError::Certificate(other.to_string()),
    })?;
    let wanted = public_key(certificate.public_key().raw)
        .ok_or_else(|| PairError::Certificate("unreadable public key".into()))?;

    // The name of the block does not say what is in it: as Go, try PKCS#8,
    // PKCS#1 and SEC1 in turn.
    let forms = [
        PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key_der.clone())),
        PrivateKeyDer::Pkcs1(PrivatePkcs1KeyDer::from(key_der.clone())),
        PrivateKeyDer::Sec1(PrivateSec1KeyDer::from(key_der)),
    ];
    let mut failure = None;
    for key in forms {
        match any_supported_type(&key) {
            Ok(signer) => {
                let found = signer.public_key().and_then(|spki| public_key(&spki));
                return match found {
                    Some(found) if found == wanted => Ok(Certificate { chain, key }),
                    Some((kind, _)) if kind == wanted.0 => Err(PairError::KeyMismatch),
                    _ => Err(PairError::KeyTypeMismatch),
                };
            }
            Err(error) => failure = failure.or(Some(error.to_string())),
        }
    }
    Err(PairError::Key(failure.unwrap_or_default()))
}
