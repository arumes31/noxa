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
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime};
use rustls::{
    CertificateError, ClientConfig, DigitallySignedStruct, Error as TlsError, RootCertStore,
    SignatureScheme,
};
use tokio::task::JoinHandle;
use tokio_postgres::{Client, Config as PgConfig, NoTls};
use tokio_postgres_rustls::MakeRustlsConnect;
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
    let (sanitized, ssl_mode, ssl_root_cert, ssl_cert, ssl_key, options) =
        if let Some((scheme, rest)) = strip_postgres_scheme(trimmed) {
            extract_uri_tls_params(scheme, rest)?
        } else {
            extract_kv_tls_params(trimmed)?
        };

    let mut pg_config = PgConfig::from_str(&sanitized)
        .map_err(|_| Error::InvalidConfig("invalid PostgreSQL connection string".to_owned()))?;
    if let Some(ref opts) = options {
        pg_config.options(opts);
    }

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

fn query_unescape_utf8(input: &str) -> Result<String, Error> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'+' {
            out.push(b' ');
            i += 1;
        } else if bytes[i] == b'%' {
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
    let mut options = None;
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
                "options" => {
                    let v = query_unescape_utf8(raw_val)?;
                    options = (!v.is_empty()).then_some(v);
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

    Ok((
        sanitized,
        ssl_mode,
        ssl_root_cert,
        ssl_cert,
        ssl_key,
        options,
    ))
}

fn extract_kv_tls_params(raw: &str) -> Result<ExtractedDsn, Error> {
    let pairs = parse_libpq_kv(raw)?;
    let mut ssl_mode = SslMode::Prefer;
    let mut ssl_root_cert = None;
    let mut ssl_cert = None;
    let mut ssl_key = None;
    let mut options = None;
    let mut rebuilt = String::with_capacity(raw.len() + 16);

    for (k, v) in pairs {
        match k.as_str() {
            "sslmode" => ssl_mode = SslMode::parse(&v)?,
            "sslrootcert" => ssl_root_cert = (!v.is_empty()).then_some(v),
            "sslcert" => ssl_cert = (!v.is_empty()).then_some(v),
            "sslkey" => ssl_key = (!v.is_empty()).then_some(v),
            "options" => options = (!v.is_empty()).then_some(v),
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

    Ok((rebuilt, ssl_mode, ssl_root_cert, ssl_cert, ssl_key, options))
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
        SslMode::VerifyCa => {
            let roots = Arc::new(load_root_store(dsn.ssl_root_cert.as_deref())?);
            let inner = WebPkiServerVerifier::builder_with_provider(roots, provider)
                .build()
                .map_err(|e| Error::Tls(format!("building PostgreSQL CA verifier: {e}")))?;
            builder
                .dangerous()
                .with_custom_certificate_verifier(Arc::new(VerifyCaOnly { inner }))
        }
        SslMode::VerifyFull => {
            let roots = load_root_store(dsn.ssl_root_cert.as_deref())?;
            builder.with_root_certificates(roots)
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

fn load_root_store(ssl_root_cert: Option<&str>) -> Result<RootCertStore, Error> {
    let mut store = RootCertStore::empty();
    if let Some(path) = ssl_root_cert
        && path != "system"
    {
        let bytes =
            fs::read(path).map_err(|e| Error::io(format!("reading sslrootcert {path}"), e))?;
        let mut loaded = 0usize;
        for cert in CertificateDer::pem_slice_iter(&bytes) {
            let cert = cert.map_err(|e| Error::Tls(format!("parsing sslrootcert {path}: {e}")))?;
            store
                .add(cert)
                .map_err(|e| Error::Tls(format!("adding sslrootcert {path}: {e}")))?;
            loaded += 1;
        }
        if loaded == 0 {
            return Err(Error::Tls(format!(
                "sslrootcert {path} contains no PEM certificates"
            )));
        }
        return Ok(store);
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
    Ok(store)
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

/// TLS verifier for `sslmode=verify-ca`: validates certificate chain, validity
/// window, key usage, and handshake signatures via `WebPkiServerVerifier`,
/// allowing hostname mismatch only.
#[derive(Debug)]
struct VerifyCaOnly {
    inner: Arc<WebPkiServerVerifier>,
}

impl ServerCertVerifier for VerifyCaOnly {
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
            )) => Ok(ServerCertVerified::assertion()),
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
                    .map_err(|_| Error::message(format!("{context}: context deadline exceeded")))?,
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
                    .map_err(|_| Error::message(format!("{context}: context deadline exceeded")))?,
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
}
