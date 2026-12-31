//! PostgreSQL DSN parsing and TLS configuration backed by `noxa-tlscert::provider()` (`aws-lc-rs`).
//!
//! `tokio-postgres`'s built-in parser only recognizes `sslmode=disable|prefer|require`
//! and rejects `verify-ca`, `verify-full`, `sslrootcert`, `sslcert`, and `sslkey`.
//! This module extracts those libpq TLS parameters, builds the matching `rustls`
//! verifier using `noxa_tlscert::provider()`, and hands the rewritten connection
//! string to `tokio-postgres`.

use std::fmt;
use std::fs::{self, File};
use std::io::Read;
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use rustls::client::WebPkiServerVerifier;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{CryptoProvider, verify_tls12_signature, verify_tls13_signature};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, IpAddr as PkiIpAddr, PrivateKeyDer, ServerName, UnixTime};
use rustls::{
    CertificateError, ClientConfig, DigitallySignedStruct, Error as TlsError, RootCertStore,
    SignatureScheme,
};
use tokio::task::JoinHandle;
use tokio_postgres::{Client, Config as PgConfig, NoTls};
use tokio_postgres_rustls::MakeRustlsConnect;
use x509_parser::extensions::{GeneralName, ParsedExtension};
use zeroize::Zeroizing;

use crate::error::Error;

/// PostgreSQL TLS verification mode supported by `noxa-store`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SslMode {
    Disable,
    Prefer,
    Require,
    VerifyCa,
    VerifyFull,
}

impl SslMode {
    /// Parses a libpq `sslmode` parameter value.
    pub fn parse(raw: &str) -> Result<Self, Error> {
        match raw {
            "disable" => Ok(Self::Disable),
            "prefer" | "" => Ok(Self::Prefer),
            "require" => Ok(Self::Require),
            "verify-ca" => Ok(Self::VerifyCa),
            "verify-full" => Ok(Self::VerifyFull),
            other => Err(Error::InvalidConfig(format!(
                "unsupported sslmode {other:?}; want disable, prefer, require, verify-ca, or verify-full"
            ))),
        }
    }

    /// Canonical libpq parameter spelling.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Disable => "disable",
            Self::Prefer => "prefer",
            Self::Require => "require",
            Self::VerifyCa => "verify-ca",
            Self::VerifyFull => "verify-full",
        }
    }

    fn to_tokio_postgres(self) -> &'static str {
        match self {
            Self::Disable => "disable",
            Self::Prefer => "prefer",
            Self::Require | Self::VerifyCa | Self::VerifyFull => "require",
        }
    }
}

impl fmt::Display for SslMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Parsed PostgreSQL DSN with extracted TLS settings and sanitized `tokio_postgres::Config`.
#[derive(Debug, Clone)]
pub struct ParsedDsn {
    pub(crate) pg_config: PgConfig,
    pub ssl_mode: SslMode,
    pub ssl_root_cert: Option<String>,
    pub ssl_cert: Option<String>,
    pub ssl_key: Option<String>,
}

/// Parses a PostgreSQL URI (`postgres://...` / `postgresql://...`) or libpq
/// `key=value` connection string without echoing credentials on error.
pub fn parse_dsn(database_url: &str) -> Result<ParsedDsn, Error> {
    let trimmed = database_url.trim();
    if trimmed.is_empty() {
        return Err(Error::InvalidConfig("database_url is empty".to_owned()));
    }
    let (sanitized, ssl_mode, ssl_root_cert, ssl_cert, ssl_key) =
        if let Some((scheme, rest)) = strip_postgres_scheme(trimmed) {
            extract_uri_tls_params(scheme, rest)?
        } else {
            extract_kv_tls_params(trimmed)?
        };

    let pg_config = PgConfig::from_str(&sanitized)
        .map_err(|_| Error::InvalidConfig("invalid PostgreSQL connection string".to_owned()))?;

    Ok(ParsedDsn {
        pg_config,
        ssl_mode,
        ssl_root_cert,
        ssl_cert,
        ssl_key,
    })
}

type ExtractedDsn = (
    String,
    SslMode,
    Option<String>,
    Option<String>,
    Option<String>,
);

fn strip_postgres_scheme(raw: &str) -> Option<(&'static str, &str)> {
    for scheme in ["postgres://", "postgresql://"] {
        let len = scheme.len();
        if raw.len() >= len && raw.as_bytes()[..len].eq_ignore_ascii_case(scheme.as_bytes()) {
            return Some((scheme, &raw[len..]));
        }
    }
    None
}

fn percent_decode_utf8(input: &str) -> Result<String, Error> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return Err(Error::InvalidConfig(
                    "invalid percent-encoding in PostgreSQL URL".to_owned(),
                ));
            }
            let hi = hex_nibble(bytes[i + 1]).ok_or_else(|| {
                Error::InvalidConfig("invalid percent-encoding in PostgreSQL URL".to_owned())
            })?;
            let lo = hex_nibble(bytes[i + 2]).ok_or_else(|| {
                Error::InvalidConfig("invalid percent-encoding in PostgreSQL URL".to_owned())
            })?;
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out)
        .map_err(|_| Error::InvalidConfig("invalid UTF-8 in PostgreSQL URL parameter".to_owned()))
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn extract_uri_tls_params(scheme: &str, rest: &str) -> Result<ExtractedDsn, Error> {
    let before_fragment = rest.split_once('#').map_or(rest, |(head, _)| head);
    let (base, query_opt) = match before_fragment.split_once('?') {
        Some((base, query)) => (base, Some(query)),
        None => (before_fragment, None),
    };

    let mut ssl_mode = SslMode::Prefer;
    let mut ssl_root_cert = None;
    let mut ssl_cert = None;
    let mut ssl_key = None;
    let mut kept: Vec<&str> = Vec::new();

    if let Some(query) = query_opt {
        for pair in query.split('&') {
            if pair.is_empty() {
                continue;
            }
            let Some((raw_key, raw_val)) = pair.split_once('=') else {
                kept.push(pair);
                continue;
            };
            let key = percent_decode_utf8(raw_key)?;
            match key.as_str() {
                "sslmode" => {
                    let v = percent_decode_utf8(raw_val)?;
                    ssl_mode = SslMode::parse(&v)?;
                }
                "sslrootcert" => {
                    let v = percent_decode_utf8(raw_val)?;
                    ssl_root_cert = (!v.is_empty()).then_some(v);
                }
                "sslcert" => {
                    let v = percent_decode_utf8(raw_val)?;
                    ssl_cert = (!v.is_empty()).then_some(v);
                }
                "sslkey" => {
                    let v = percent_decode_utf8(raw_val)?;
                    ssl_key = (!v.is_empty()).then_some(v);
                }
                _ => kept.push(pair),
            }
        }
    }

    let mut sanitized = String::with_capacity(scheme.len() + before_fragment.len() + 20);
    sanitized.push_str(scheme);
    sanitized.push_str(base);
    sanitized.push('?');
    for pair in kept {
        sanitized.push_str(pair);
        sanitized.push('&');
    }
    sanitized.push_str("sslmode=");
    sanitized.push_str(ssl_mode.to_tokio_postgres());

    Ok((sanitized, ssl_mode, ssl_root_cert, ssl_cert, ssl_key))
}

fn extract_kv_tls_params(raw: &str) -> Result<ExtractedDsn, Error> {
    let pairs = parse_libpq_kv(raw)?;
    let mut ssl_mode = SslMode::Prefer;
    let mut ssl_root_cert = None;
    let mut ssl_cert = None;
    let mut ssl_key = None;
    let mut rebuilt = String::with_capacity(raw.len() + 16);

    for (k, v) in pairs {
        match k.as_str() {
            "sslmode" => ssl_mode = SslMode::parse(&v)?,
            "sslrootcert" => ssl_root_cert = (!v.is_empty()).then_some(v),
            "sslcert" => ssl_cert = (!v.is_empty()).then_some(v),
            "sslkey" => ssl_key = (!v.is_empty()).then_some(v),
            _ => {
                if !rebuilt.is_empty() {
                    rebuilt.push(' ');
                }
                rebuilt.push_str(&k);
                rebuilt.push('=');
                push_libpq_value(&mut rebuilt, &v);
            }
        }
    }

    if !rebuilt.is_empty() {
        rebuilt.push(' ');
    }
    rebuilt.push_str("sslmode=");
    rebuilt.push_str(ssl_mode.to_tokio_postgres());

    Ok((rebuilt, ssl_mode, ssl_root_cert, ssl_cert, ssl_key))
}

fn parse_libpq_kv(raw: &str) -> Result<Vec<(String, String)>, Error> {
    let bytes = raw.as_bytes();
    let mut i = 0;
    let mut out = Vec::new();
    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let key_start = i;
        while i < bytes.len() && !bytes[i].is_ascii_whitespace() && bytes[i] != b'=' {
            i += 1;
        }
        let key = raw[key_start..i].to_owned();
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] != b'=' {
            return Err(Error::InvalidConfig(
                "invalid PostgreSQL connection string: expected '='".to_owned(),
            ));
        }
        i += 1;
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let value = if i < bytes.len() && bytes[i] == b'\'' {
            i += 1;
            let mut val = String::new();
            let mut closed = false;
            while i < bytes.len() {
                if bytes[i] == b'\\' && i + 1 < bytes.len() {
                    i += 1;
                    let ch = raw[i..].chars().next().ok_or_else(|| {
                        Error::InvalidConfig("invalid UTF-8 in connection string".to_owned())
                    })?;
                    val.push(ch);
                    i += ch.len_utf8();
                    continue;
                }
                if bytes[i] == b'\'' {
                    i += 1;
                    closed = true;
                    break;
                }
                let ch = raw[i..].chars().next().ok_or_else(|| {
                    Error::InvalidConfig("invalid UTF-8 in connection string".to_owned())
                })?;
                val.push(ch);
                i += ch.len_utf8();
            }
            if !closed {
                return Err(Error::InvalidConfig(
                    "invalid PostgreSQL connection string: unterminated single quote".to_owned(),
                ));
            }
            val
        } else {
            let mut val = String::new();
            while i < bytes.len() && !bytes[i].is_ascii_whitespace() {
                if bytes[i] == b'\\' && i + 1 < bytes.len() {
                    i += 1;
                    let ch = raw[i..].chars().next().ok_or_else(|| {
                        Error::InvalidConfig("invalid UTF-8 in connection string".to_owned())
                    })?;
                    val.push(ch);
                    i += ch.len_utf8();
                    continue;
                }
                let ch = raw[i..].chars().next().ok_or_else(|| {
                    Error::InvalidConfig("invalid UTF-8 in connection string".to_owned())
                })?;
                val.push(ch);
                i += ch.len_utf8();
            }
            val
        };
        if key.is_empty() {
            return Err(Error::InvalidConfig(
                "invalid PostgreSQL connection string: empty key".to_owned(),
            ));
        }
        out.push((key, value));
    }
    Ok(out)
}

fn push_libpq_value(dst: &mut String, val: &str) {
    let needs_quotes = val.is_empty()
        || val
            .bytes()
            .any(|b| b.is_ascii_whitespace() || b == b'\'' || b == b'\\');
    if !needs_quotes {
        dst.push_str(val);
        return;
    }
    dst.push('\'');
    for ch in val.chars() {
        if ch == '\'' || ch == '\\' {
            dst.push('\\');
        }
        dst.push(ch);
    }
    dst.push('\'');
}

/// Builds a `rustls::ClientConfig` using `noxa_tlscert::provider()` (`aws-lc-rs`)
/// matching `dsn.ssl_mode` and optional `sslrootcert`/`sslcert`/`sslkey`.
pub(crate) fn build_rustls_config(dsn: &ParsedDsn) -> Result<ClientConfig, Error> {
    let provider = Arc::new(noxa_tlscert::provider());
    let builder = ClientConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()
        .map_err(|e| Error::Tls(format!("configuring PostgreSQL TLS versions: {e}")))?;

    let with_verifier = match dsn.ssl_mode {
        SslMode::Disable => unreachable!("build_rustls_config called for sslmode=disable"),
        SslMode::Prefer | SslMode::Require => builder
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(NoCertificateVerification { provider })),
        SslMode::VerifyCa | SslMode::VerifyFull => {
            let verify_hostname = dsn.ssl_mode == SslMode::VerifyFull;
            let (roots, pinned_roots) = load_root_store(dsn.ssl_root_cert.as_deref())?;
            let inner = WebPkiServerVerifier::builder_with_provider(Arc::new(roots), provider)
                .build()
                .map_err(|e| Error::Tls(format!("building PostgreSQL CA verifier: {e}")))?;
            builder
                .dangerous()
                .with_custom_certificate_verifier(Arc::new(PgServerVerifier {
                    inner,
                    verify_hostname,
                    pinned_roots,
                }))
        }
    };

    match (dsn.ssl_cert.as_deref(), dsn.ssl_key.as_deref()) {
        (Some(cert_path), Some(key_path)) => {
            let cert_bytes = fs::read(cert_path)
                .map_err(|e| Error::io(format!("reading sslcert {cert_path}"), e))?;
            let certs: Vec<CertificateDer<'static>> = CertificateDer::pem_slice_iter(&cert_bytes)
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| Error::Tls(format!("parsing sslcert {cert_path}: {e}")))?;
            let key_bytes = read_client_key(key_path)?;
            let key = PrivateKeyDer::from_pem_slice(&key_bytes)
                .map_err(|e| Error::Tls(format!("parsing sslkey {key_path}: {e}")))?;
            with_verifier
                .with_client_auth_cert(certs, key)
                .map_err(|e| Error::Tls(format!("configuring PostgreSQL client cert: {e}")))
        }
        (None, None) => Ok(with_verifier.with_no_client_auth()),
        _ => Err(Error::InvalidConfig(
            "sslcert and sslkey must both be set when configuring client certificates".to_owned(),
        )),
    }
}

fn read_client_key(key_path: &str) -> Result<Zeroizing<Vec<u8>>, Error> {
    let mut file =
        File::open(key_path).map_err(|e| Error::io(format!("reading sslkey {key_path}"), e))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let meta = file
            .metadata()
            .map_err(|e| Error::io(format!("checking sslkey permissions {key_path}"), e))?;
        let perm = meta.permissions().mode() & 0o777;
        if perm & 0o077 != 0 {
            return Err(Error::InvalidConfig(format!(
                "sslkey {key_path} permissions {perm:o} are too broad; want 0600"
            )));
        }
    }
    let mut key_bytes = Zeroizing::new(Vec::new());
    file.read_to_end(&mut key_bytes)
        .map_err(|e| Error::io(format!("reading sslkey {key_path}"), e))?;
    Ok(key_bytes)
}

fn load_root_store(
    ssl_root_cert: Option<&str>,
) -> Result<(RootCertStore, Vec<CertificateDer<'static>>), Error> {
    let mut store = RootCertStore::empty();
    if let Some(path) = ssl_root_cert
        && path != "system"
    {
        let bytes =
            fs::read(path).map_err(|e| Error::io(format!("reading sslrootcert {path}"), e))?;
        let mut pinned = Vec::new();
        for cert in CertificateDer::pem_slice_iter(&bytes) {
            let cert = cert.map_err(|e| Error::Tls(format!("parsing sslrootcert {path}: {e}")))?;
            store
                .add(cert.clone())
                .map_err(|e| Error::Tls(format!("adding sslrootcert {path}: {e}")))?;
            pinned.push(cert);
        }
        if pinned.is_empty() {
            return Err(Error::Tls(format!(
                "sslrootcert {path} contains no PEM certificates"
            )));
        }
        return Ok((store, pinned));
    }

    let native = rustls_native_certs::load_native_certs();
    for cert in native.certs {
        let _ = store.add(cert);
    }
    if store.is_empty() {
        return Err(Error::Tls(
            "no native root certificates available for PostgreSQL TLS verification".to_owned(),
        ));
    }
    // Native OS roots are never treated as directly pinned leaf certificates.
    Ok((store, Vec::new()))
}

/// TLS verifier for `sslmode=prefer` and `sslmode=require`: skips server
/// certificate chain/hostname checks (matching libpq and Go's `lib/pq`) while
/// still validating TLS 1.2/1.3 handshake signatures via `aws-lc-rs`.
#[derive(Debug)]
struct NoCertificateVerification {
    provider: Arc<CryptoProvider>,
}

impl ServerCertVerifier for NoCertificateVerification {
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
        verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// TLS verifier for `sslmode=verify-ca` and `sslmode=verify-full`.
///
/// Delegates to `WebPkiServerVerifier` first. When `rustls-webpki` rejects an
/// explicitly configured `sslrootcert` certificate with `CaUsedAsEndEntity`
/// (surfaced as `CertificateError::Other(_)` for the standard self-issued
/// `CA:TRUE` PostgreSQL server certificate accepted by libpq and Go's
/// `crypto/x509`), accepts it ONLY when the server's presented leaf certificate
/// is an exact byte-for-byte match to one of the operator's explicitly pinned
/// `sslrootcert` certificates, is self-issued (`subject == issuer`) with
/// `CA:TRUE`, has no unhandled critical extensions, satisfies Key Usage /
/// Extended Key Usage (when present), is within its validity window, and (for
/// `verify-full`) matches `server_name` via Subject Alternative Name.
/// Proof-of-possession of the private key is still enforced by
/// `verify_tls12_signature` / `verify_tls13_signature`.
#[derive(Debug)]
struct PgServerVerifier {
    inner: Arc<WebPkiServerVerifier>,
    verify_hostname: bool,
    pinned_roots: Vec<CertificateDer<'static>>,
}

impl PgServerVerifier {
    fn verify_pinned_self_signed_ca(
        &self,
        end_entity: &CertificateDer<'_>,
        server_name: &ServerName<'_>,
        now: UnixTime,
        original_err: TlsError,
    ) -> Result<ServerCertVerified, TlsError> {
        if !self
            .pinned_roots
            .iter()
            .any(|root| root.as_ref() == end_entity.as_ref())
        {
            return Err(original_err);
        }

        let (rem, cert) = x509_parser::parse_x509_certificate(end_entity.as_ref())
            .map_err(|_| TlsError::InvalidCertificate(CertificateError::BadEncoding))?;
        if !rem.is_empty() {
            return Err(TlsError::InvalidCertificate(CertificateError::BadEncoding));
        }

        let is_ca = cert
            .basic_constraints()
            .map_err(|_| TlsError::InvalidCertificate(CertificateError::BadEncoding))?
            .is_some_and(|bc| bc.value.ca);
        if !is_ca || cert.subject() != cert.issuer() {
            return Err(original_err);
        }

        // Reject any unrecognized critical extension per RFC 5280 §4.2.
        for ext in cert.extensions() {
            if !ext.critical {
                continue;
            }
            let supported = matches!(
                ext.parsed_extension(),
                ParsedExtension::BasicConstraints(_)
                    | ParsedExtension::KeyUsage(_)
                    | ParsedExtension::ExtendedKeyUsage(_)
                    | ParsedExtension::SubjectAlternativeName(_)
                    | ParsedExtension::SubjectKeyIdentifier(_)
                    | ParsedExtension::AuthorityKeyIdentifier(_)
            );
            if !supported {
                return Err(original_err);
            }
        }

        // Enforce Extended Key Usage when present (must allow serverAuth or anyEKU).
        match cert.extended_key_usage() {
            Ok(Some(eku)) => {
                if !(eku.value.server_auth || eku.value.any) {
                    return Err(TlsError::InvalidCertificate(
                        CertificateError::InvalidPurpose,
                    ));
                }
            }
            Ok(None) => {}
            Err(_) => return Err(TlsError::InvalidCertificate(CertificateError::BadEncoding)),
        }

        // Enforce Key Usage when present: rustls only negotiates signing key
        // exchanges (TLS 1.3 and TLS 1.2 ECDHE), which require digitalSignature
        // per RFC 8446 §4.4.2.2 when Key Usage is present.
        match cert.key_usage() {
            Ok(Some(ku)) => {
                if !ku.value.digital_signature() {
                    return Err(TlsError::InvalidCertificate(
                        CertificateError::InvalidPurpose,
                    ));
                }
            }
            Ok(None) => {}
            Err(_) => return Err(TlsError::InvalidCertificate(CertificateError::BadEncoding)),
        }

        let now_secs = i64::try_from(now.as_secs())
            .map_err(|_| TlsError::InvalidCertificate(CertificateError::Expired))?;
        let not_before = cert.validity().not_before.timestamp();
        let not_after = cert.validity().not_after.timestamp();
        if now_secs < not_before {
            return Err(TlsError::InvalidCertificate(CertificateError::NotValidYet));
        }
        if now_secs > not_after {
            return Err(TlsError::InvalidCertificate(CertificateError::Expired));
        }

        if self.verify_hostname && !pinned_cert_matches_server_name(&cert, server_name) {
            return Err(TlsError::InvalidCertificate(
                CertificateError::NotValidForName,
            ));
        }

        Ok(ServerCertVerified::assertion())
    }
}

fn pinned_cert_matches_server_name(
    cert: &x509_parser::certificate::X509Certificate<'_>,
    server_name: &ServerName<'_>,
) -> bool {
    let Ok(Some(san_ext)) = cert.subject_alternative_name() else {
        return false;
    };
    match server_name {
        ServerName::DnsName(dns) => {
            let host = dns.as_ref();
            san_ext.value.general_names.iter().any(|name| match name {
                GeneralName::DNSName(pattern) => dns_san_matches(pattern, host),
                _ => false,
            })
        }
        ServerName::IpAddress(ip) => {
            let expected: &[u8] = match ip {
                PkiIpAddr::V4(v4) => v4.as_ref(),
                PkiIpAddr::V6(v6) => v6.as_ref(),
            };
            san_ext.value.general_names.iter().any(|name| match name {
                GeneralName::IPAddress(raw) => *raw == expected,
                _ => false,
            })
        }
        _ => false,
    }
}

fn dns_san_matches(pattern: &str, host: &str) -> bool {
    if pattern.is_empty() || host.is_empty() {
        return false;
    }
    if pattern.eq_ignore_ascii_case(host) {
        return true;
    }
    if let Some(suffix) = pattern.strip_prefix("*.") {
        // RFC 6125 single-label leftmost wildcard, requiring at least two
        // remaining labels (rejecting bare `*` or `*.tld`).
        if !suffix.contains('.') || suffix.starts_with('.') || suffix.ends_with('.') {
            return false;
        }
        if let Some(dot) = host.find('.') {
            return dot > 0 && host[dot + 1..].eq_ignore_ascii_case(suffix);
        }
    }
    false
}

impl ServerCertVerifier for PgServerVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp_response: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, TlsError> {
        match self.inner.verify_server_cert(
            end_entity,
            intermediates,
            server_name,
            ocsp_response,
            now,
        ) {
            Ok(verified) => Ok(verified),
            Err(TlsError::InvalidCertificate(
                CertificateError::NotValidForName | CertificateError::NotValidForNameContext { .. },
            )) if !self.verify_hostname => Ok(ServerCertVerified::assertion()),
            Err(err @ TlsError::InvalidCertificate(CertificateError::Other(_))) => {
                self.verify_pinned_self_signed_ca(end_entity, server_name, now, err)
            }
            Err(err) => Err(err),
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        self.inner.verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        self.inner.verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.inner.supported_verify_schemes()
    }
}

/// Builds a `deadpool_postgres::Manager` for `dsn`.
pub(crate) fn build_pool_manager(dsn: &ParsedDsn) -> Result<deadpool_postgres::Manager, Error> {
    let manager_cfg = deadpool_postgres::ManagerConfig {
        recycling_method: deadpool_postgres::RecyclingMethod::Fast,
    };
    if dsn.ssl_mode == SslMode::Disable {
        Ok(deadpool_postgres::Manager::from_config(
            dsn.pg_config.clone(),
            NoTls,
            manager_cfg,
        ))
    } else {
        let tls = MakeRustlsConnect::new(build_rustls_config(dsn)?);
        Ok(deadpool_postgres::Manager::from_config(
            dsn.pg_config.clone(),
            tls,
            manager_cfg,
        ))
    }
}

/// Asks PostgreSQL over a connection of its own to end what `client` runs.
pub(crate) async fn cancel_query(dsn: &ParsedDsn, client: &Client) -> Result<(), Error> {
    let token = client.cancel_token();
    if dsn.ssl_mode == SslMode::Disable {
        token.cancel_query(NoTls).await
    } else {
        let tls = MakeRustlsConnect::new(build_rustls_config(dsn)?);
        token.cancel_query(tls).await
    }
    .map_err(|e| Error::database("cancelling a query", e))
}

/// A standalone, non-pooled PostgreSQL client whose physical session closes
/// when dropped (used by migrations and `RoleProcessLease`).
pub(crate) struct DedicatedClient {
    pub(crate) client: Client,
    driver: JoinHandle<()>,
}

impl DedicatedClient {
    pub(crate) async fn connect(
        dsn: &ParsedDsn,
        timeout: Option<Duration>,
        context: &str,
    ) -> Result<Self, Error> {
        if dsn.ssl_mode == SslMode::Disable {
            let connect_fut = dsn.pg_config.connect(NoTls);
            let (client, connection) = match timeout {
                Some(limit) => tokio::time::timeout(limit, connect_fut)
                    .await
                    .map_err(|_| {
                        Error::DeadlineExceeded(format!("{context}: context deadline exceeded"))
                    })?,
                None => connect_fut.await,
            }
            .map_err(|e| Error::database(context, e))?;
            let driver = tokio::spawn(async move {
                let _ = connection.await;
            });
            Ok(Self { client, driver })
        } else {
            let tls = MakeRustlsConnect::new(build_rustls_config(dsn)?);
            let connect_fut = dsn.pg_config.connect(tls);
            let (client, connection) = match timeout {
                Some(limit) => tokio::time::timeout(limit, connect_fut)
                    .await
                    .map_err(|_| {
                        Error::DeadlineExceeded(format!("{context}: context deadline exceeded"))
                    })?,
                None => connect_fut.await,
            }
            .map_err(|e| Error::database(context, e))?;
            let driver = tokio::spawn(async move {
                let _ = connection.await;
            });
            Ok(Self { client, driver })
        }
    }

    pub(crate) fn close(self) {
        drop(self);
    }
}

impl Drop for DedicatedClient {
    fn drop(&mut self) {
        self.driver.abort();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio_postgres::config::Host;

    #[test]
    fn uri_preserves_multihost_unix_socket_plus_and_percent20() {
        let multi = parse_dsn("postgres://u:p%20word@host1:5432,host2:5433/noxa?application_name=my%20app&options=-c%20search_path%3Dpublic&sslmode=verify-full&sslrootcert=/etc/pg/ca+bundle.pem#frag")
            .expect("multi-host URI");
        assert_eq!(multi.ssl_mode, SslMode::VerifyFull);
        assert_eq!(
            multi.ssl_root_cert.as_deref(),
            Some("/etc/pg/ca+bundle.pem")
        );
        assert_eq!(
            multi.pg_config.get_hosts(),
            &[Host::Tcp("host1".to_owned()), Host::Tcp("host2".to_owned()),]
        );
        assert_eq!(multi.pg_config.get_ports(), &[5432, 5433]);
        assert_eq!(multi.pg_config.get_password(), Some(b"p word".as_slice()));
        assert_eq!(multi.pg_config.get_application_name(), Some("my app"));
        assert_eq!(multi.pg_config.get_options(), Some("-c search_path=public"));

        let tz_uri = parse_dsn(
            "postgres://app@db.example/noxa?options=-c%20TimeZone%3DGMT+2&sslmode=disable",
        )
        .expect("options with literal plus");
        assert_eq!(
            tz_uri.pg_config.get_options(),
            Some("-c TimeZone=GMT+2"),
            "RFC 3986 options must preserve literal '+' verbatim"
        );

        let tz_kv =
            parse_dsn("host=db.example dbname=noxa options='-c TimeZone=GMT+2' sslmode=disable")
                .expect("kv options with literal plus");
        assert_eq!(tz_kv.pg_config.get_options(), Some("-c TimeZone=GMT+2"));

        #[cfg(unix)]
        {
            use std::path::PathBuf;
            let sock =
                parse_dsn("postgres://%2Fvar%2Frun%2Fpostgresql/noxa").expect("unix socket URI");
            assert_eq!(
                sock.pg_config.get_hosts(),
                &[Host::Unix(PathBuf::from("/var/run/postgresql"))]
            );
            assert_eq!(sock.pg_config.get_dbname(), Some("noxa"));
        }
    }

    #[test]
    fn uri_scheme_case_insensitive_and_later_empty_clears_tls_path() {
        let upper = parse_dsn(
            "POSTGRES://app:pw@db.example:5432/noxa?sslmode=verify-full&sslrootcert=/a.pem&sslrootcert=",
        )
        .expect("uppercase POSTGRES://");
        assert_eq!(upper.ssl_mode, SslMode::VerifyFull);
        assert_eq!(upper.ssl_root_cert, None);

        let mixed = parse_dsn(
            "PostgreSQL://app:pw@db.example:5432/noxa?sslmode=verify-ca&sslrootcert=system&sslcert=/c.pem&sslcert=",
        )
        .expect("mixed-case PostgreSQL://");
        assert_eq!(mixed.ssl_mode, SslMode::VerifyCa);
        assert_eq!(mixed.ssl_root_cert.as_deref(), Some("system"));
        assert_eq!(mixed.ssl_cert, None);
    }

    #[test]
    fn kv_escapes_multibyte_utf8_without_panicking_or_corrupting() {
        let quoted = parse_dsn(
            "host=localhost dbname=noxa password='p\\éss\\—wörd' sslmode=verify-full sslrootcert='/etc/pg/ca\\—1.pem'",
        )
        .expect("quoted escaped UTF-8");
        assert_eq!(quoted.ssl_root_cert.as_deref(), Some("/etc/pg/ca—1.pem"));
        assert_eq!(
            quoted.pg_config.get_password(),
            Some("péss—wörd".as_bytes())
        );

        let unquoted = parse_dsn(
            "host=localhost dbname=noxa sslmode=verify-ca sslrootcert=/etc/pg/ca\\—2.pem",
        )
        .expect("unquoted escaped UTF-8");
        assert_eq!(unquoted.ssl_root_cert.as_deref(), Some("/etc/pg/ca—2.pem"));

        let cleared = parse_dsn(
            "host=localhost dbname=noxa sslmode=verify-full sslrootcert=/a.pem sslrootcert=''",
        )
        .expect("kv cleared sslrootcert");
        assert_eq!(cleared.ssl_root_cert, None);
    }

    #[test]
    fn sslrootcert_system_uses_native_roots() {
        let parsed =
            parse_dsn("postgres://app@db.example/noxa?sslmode=verify-full&sslrootcert=system")
                .expect("parse system root cert");
        // Succeeds if OS has native certs; either way must NOT try to open a file named "system".
        match build_rustls_config(&parsed) {
            Ok(_) => {}
            Err(err) => assert!(
                err.to_string().contains("no native root certificates"),
                "unexpected error for sslrootcert=system: {err}"
            ),
        }
    }

    #[cfg(unix)]
    #[test]
    fn sslkey_rejects_broad_permissions_and_accepts_0600() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!("noxa-store-dsn-key-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let cert_path = dir.join("client.crt");
        let key_path = dir.join("client.key");
        let _ = noxa_tlscert::ensure(&dir, Some(&cert_path), Some(&key_path), &["localhost"])
            .expect("generate test cert/key");

        // Broad permissions (0644) must be rejected.
        fs::set_permissions(&key_path, fs::Permissions::from_mode(0o644)).unwrap();
        let dsn = format!(
            "postgres://app@localhost/noxa?sslmode=require&sslcert={}&sslkey={}",
            cert_path.display(),
            key_path.display()
        );
        let parsed = parse_dsn(&dsn).expect("parse client cert DSN");
        let err = build_rustls_config(&parsed).unwrap_err();
        assert!(
            err.to_string().contains("permissions 644 are too broad"),
            "unexpected broad sslkey error: {err}"
        );

        // Restrictive permissions (0600) must succeed.
        fs::set_permissions(&key_path, fs::Permissions::from_mode(0o600)).unwrap();
        build_rustls_config(&parsed).expect("0600 sslkey should load");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn pinned_self_signed_ca_cert_verifies_under_verify_full_and_verify_ca() {
        use rcgen::{BasicConstraints, CertificateParams, IsCa, KeyPair, SanType};
        use time::OffsetDateTime;

        let make_self_signed_ca =
            |sans: Vec<SanType>, not_before: OffsetDateTime, not_after: OffsetDateTime| {
                let mut params = CertificateParams::default();
                params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
                params.subject_alt_names = sans;
                params.not_before = not_before;
                params.not_after = not_after;
                let key = KeyPair::generate().expect("generate key");
                params
                    .self_signed(&key)
                    .expect("self-sign ca cert")
                    .der()
                    .clone()
            };

        let now_dt = OffsetDateTime::now_utc();
        let now_unix = UnixTime::since_unix_epoch(Duration::from_secs(
            u64::try_from(now_dt.unix_timestamp()).expect("positive unix timestamp"),
        ));
        let valid_before = now_dt - time::Duration::hours(1);
        let valid_after = now_dt + time::Duration::hours(24);

        let pg_der = make_self_signed_ca(
            vec![
                SanType::DnsName("postgres".try_into().unwrap()),
                SanType::DnsName("*.db.internal".try_into().unwrap()),
                SanType::IpAddress(std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)),
                SanType::IpAddress(std::net::IpAddr::V6(std::net::Ipv6Addr::LOCALHOST)),
            ],
            valid_before,
            valid_after,
        );
        let other_ca_der = make_self_signed_ca(
            vec![SanType::DnsName("postgres".try_into().unwrap())],
            valid_before,
            valid_after,
        );

        let mut store = RootCertStore::empty();
        store.add(pg_der.clone()).unwrap();
        let provider = Arc::new(noxa_tlscert::provider());
        let inner = WebPkiServerVerifier::builder_with_provider(Arc::new(store), provider)
            .build()
            .unwrap();

        let full_verifier = PgServerVerifier {
            inner: Arc::clone(&inner),
            verify_hostname: true,
            pinned_roots: vec![pg_der.clone()],
        };
        let ca_only_verifier = PgServerVerifier {
            inner,
            verify_hostname: false,
            pinned_roots: vec![pg_der.clone()],
        };

        // Matching DNS SAN (case-insensitive), wildcard SAN, and IP SAN pass verify-full.
        let pg_name = ServerName::try_from("postgres").unwrap();
        full_verifier
            .verify_server_cert(&pg_der, &[], &pg_name, &[], now_unix)
            .expect("pinned self-signed CA cert with matching DNS SAN must pass verify-full");
        let pg_upper = ServerName::try_from("POSTGRES").unwrap();
        full_verifier
            .verify_server_cert(&pg_der, &[], &pg_upper, &[], now_unix)
            .expect("case-insensitive DNS SAN must pass verify-full");
        let wild_ok = ServerName::try_from("pg1.db.internal").unwrap();
        full_verifier
            .verify_server_cert(&pg_der, &[], &wild_ok, &[], now_unix)
            .expect("single-label wildcard SAN must pass verify-full");
        let ip_ok = ServerName::try_from("127.0.0.1").unwrap();
        full_verifier
            .verify_server_cert(&pg_der, &[], &ip_ok, &[], now_unix)
            .expect("matching IPv4 SAN must pass verify-full");
        let ip6_ok = ServerName::try_from("::1").unwrap();
        full_verifier
            .verify_server_cert(&pg_der, &[], &ip6_ok, &[], now_unix)
            .expect("matching IPv6 SAN must pass verify-full");

        // Mismatched DNS, multi-label wildcard, bare suffix, and mismatched IP fail verify-full.
        for bad in [
            "evil.example",
            "a.b.db.internal",
            "db.internal",
            "127.0.0.2",
            "::2",
        ] {
            let name = ServerName::try_from(bad).unwrap();
            let err = full_verifier
                .verify_server_cert(&pg_der, &[], &name, &[], now_unix)
                .expect_err("mismatched server name must fail verify-full");
            assert!(
                matches!(
                    err,
                    TlsError::InvalidCertificate(CertificateError::NotValidForName)
                ),
                "unexpected error for {bad}: {err:?}"
            );
        }

        // verify-ca allows hostname mismatch on pinned cert.
        let evil = ServerName::try_from("evil.example").unwrap();
        ca_only_verifier
            .verify_server_cert(&pg_der, &[], &evil, &[], now_unix)
            .expect("verify-ca ignores hostname mismatch on pinned cert");

        // Expired and not-yet-valid times must fail closed even on pinned cert.
        let expired_time = UnixTime::since_unix_epoch(Duration::from_secs(
            u64::try_from((valid_after + time::Duration::hours(1)).unix_timestamp()).unwrap(),
        ));
        let err = full_verifier
            .verify_server_cert(&pg_der, &[], &pg_name, &[], expired_time)
            .expect_err("expired pinned cert must fail");
        assert!(matches!(
            err,
            TlsError::InvalidCertificate(
                CertificateError::Expired | CertificateError::ExpiredContext { .. }
            )
        ));
        let early_time = UnixTime::since_unix_epoch(Duration::from_secs(
            u64::try_from((valid_before - time::Duration::hours(1)).unix_timestamp()).unwrap(),
        ));
        let err = full_verifier
            .verify_server_cert(&pg_der, &[], &pg_name, &[], early_time)
            .expect_err("not-yet-valid pinned cert must fail");
        assert!(matches!(
            err,
            TlsError::InvalidCertificate(
                CertificateError::NotValidYet | CertificateError::NotValidYetContext { .. }
            )
        ));

        // An unpinned self-signed CA cert MUST fail even with matching SAN.
        full_verifier
            .verify_server_cert(&other_ca_der, &[], &pg_name, &[], now_unix)
            .expect_err("unpinned CA cert must never pass");

        // A pinned self-signed CA cert with clientAuth-only EKU must be rejected.
        let mut client_eku_params = CertificateParams::default();
        client_eku_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        client_eku_params.subject_alt_names =
            vec![SanType::DnsName("postgres".try_into().unwrap())];
        client_eku_params.extended_key_usages = vec![rcgen::ExtendedKeyUsagePurpose::ClientAuth];
        client_eku_params.not_before = valid_before;
        client_eku_params.not_after = valid_after;
        let client_eku_der = client_eku_params
            .self_signed(&KeyPair::generate().unwrap())
            .unwrap()
            .der()
            .clone();
        let mut eku_store = RootCertStore::empty();
        eku_store.add(client_eku_der.clone()).unwrap();
        let eku_inner = WebPkiServerVerifier::builder_with_provider(
            Arc::new(eku_store),
            Arc::new(noxa_tlscert::provider()),
        )
        .build()
        .unwrap();
        let eku_verifier = PgServerVerifier {
            inner: eku_inner,
            verify_hostname: true,
            pinned_roots: vec![client_eku_der.clone()],
        };
        let err = eku_verifier
            .verify_server_cert(&client_eku_der, &[], &pg_name, &[], now_unix)
            .expect_err("clientAuth-only EKU must be rejected");
        assert!(matches!(
            err,
            TlsError::InvalidCertificate(CertificateError::InvalidPurpose)
        ));

        // Pinned self-signed CA certs with non-signing KeyUsage must be rejected.
        for bad_ku in [
            rcgen::KeyUsagePurpose::KeyCertSign,
            rcgen::KeyUsagePurpose::KeyEncipherment,
            rcgen::KeyUsagePurpose::KeyAgreement,
        ] {
            let mut ku_params = CertificateParams::default();
            ku_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
            ku_params.subject_alt_names = vec![SanType::DnsName("postgres".try_into().unwrap())];
            ku_params.key_usages = vec![bad_ku];
            ku_params.not_before = valid_before;
            ku_params.not_after = valid_after;
            let ku_der = ku_params
                .self_signed(&KeyPair::generate().unwrap())
                .unwrap()
                .der()
                .clone();
            let mut ku_store = RootCertStore::empty();
            ku_store.add(ku_der.clone()).unwrap();
            let ku_inner = WebPkiServerVerifier::builder_with_provider(
                Arc::new(ku_store),
                Arc::new(noxa_tlscert::provider()),
            )
            .build()
            .unwrap();
            let ku_verifier = PgServerVerifier {
                inner: ku_inner,
                verify_hostname: true,
                pinned_roots: vec![ku_der.clone()],
            };
            let err = ku_verifier
                .verify_server_cert(&ku_der, &[], &pg_name, &[], now_unix)
                .expect_err("non-signing KeyUsage must be rejected");
            assert!(matches!(
                err,
                TlsError::InvalidCertificate(CertificateError::InvalidPurpose)
            ));
        }

        // A pinned self-signed CA cert with an unrecognized critical extension must be rejected.
        let mut crit_params = CertificateParams::default();
        crit_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        crit_params.subject_alt_names = vec![SanType::DnsName("postgres".try_into().unwrap())];
        let mut custom_ext = rcgen::CustomExtension::from_oid_content(
            &[1, 2, 840, 113549, 1, 9, 99],
            vec![0x05, 0x00],
        );
        custom_ext.set_criticality(true);
        crit_params.custom_extensions = vec![custom_ext];
        crit_params.not_before = valid_before;
        crit_params.not_after = valid_after;
        let crit_der = crit_params
            .self_signed(&KeyPair::generate().unwrap())
            .unwrap()
            .der()
            .clone();
        let mut crit_store = RootCertStore::empty();
        crit_store.add(crit_der.clone()).unwrap();
        let crit_inner = WebPkiServerVerifier::builder_with_provider(
            Arc::new(crit_store),
            Arc::new(noxa_tlscert::provider()),
        )
        .build()
        .unwrap();
        let crit_verifier = PgServerVerifier {
            inner: crit_inner,
            verify_hostname: true,
            pinned_roots: vec![crit_der.clone()],
        };
        crit_verifier
            .verify_server_cert(&crit_der, &[], &pg_name, &[], now_unix)
            .expect_err("unrecognized critical extension must be rejected");
    }
}
