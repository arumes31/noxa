//! PostgreSQL DSN parsing and TLS configuration backed by `noxa-tlscert::provider()` (`aws-lc-rs`).
//!
//! `tokio-postgres`'s built-in parser only recognizes `sslmode=disable|prefer|require`
//! and rejects `verify-ca`, `verify-full`, `sslrootcert`, `sslcert`, and `sslkey`.
//! This module extracts those libpq TLS parameters, builds the matching `rustls`
//! verifier using `noxa_tlscert::provider()`, and hands the rewritten connection
//! string to `tokio-postgres`.

use std::fmt;
use std::fs;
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
use url::Url;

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
        if trimmed.starts_with("postgres://") || trimmed.starts_with("postgresql://") {
            extract_uri_tls_params(trimmed)?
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

fn extract_uri_tls_params(raw: &str) -> Result<ExtractedDsn, Error> {
    let mut parsed =
        Url::parse(raw).map_err(|_| Error::InvalidConfig("invalid PostgreSQL URL".to_owned()))?;
    let mut ssl_mode = SslMode::Prefer;
    let mut ssl_root_cert = None;
    let mut ssl_cert = None;
    let mut ssl_key = None;
    let mut kept: Vec<(String, String)> = Vec::new();

    for (k, v) in parsed.query_pairs() {
        match k.as_ref() {
            "sslmode" => ssl_mode = SslMode::parse(v.as_ref())?,
            "sslrootcert" => {
                if !v.is_empty() {
                    ssl_root_cert = Some(v.into_owned());
                }
            }
            "sslcert" => {
                if !v.is_empty() {
                    ssl_cert = Some(v.into_owned());
                }
            }
            "sslkey" => {
                if !v.is_empty() {
                    ssl_key = Some(v.into_owned());
                }
            }
            _ => kept.push((k.into_owned(), v.into_owned())),
        }
    }

    {
        let mut serializer = parsed.query_pairs_mut();
        serializer.clear();
        for (k, v) in &kept {
            serializer.append_pair(k, v);
        }
        serializer.append_pair("sslmode", ssl_mode.to_tokio_postgres());
    }

    Ok((parsed.into(), ssl_mode, ssl_root_cert, ssl_cert, ssl_key))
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
            "sslrootcert" => {
                if !v.is_empty() {
                    ssl_root_cert = Some(v);
                }
            }
            "sslcert" => {
                if !v.is_empty() {
                    ssl_cert = Some(v);
                }
            }
            "sslkey" => {
                if !v.is_empty() {
                    ssl_key = Some(v);
                }
            }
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
                    val.push(bytes[i] as char);
                    i += 1;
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
                    val.push(bytes[i] as char);
                    i += 1;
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
            let key_bytes = fs::read(key_path)
                .map_err(|e| Error::io(format!("reading sslkey {key_path}"), e))?;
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

fn load_root_store(ssl_root_cert: Option<&str>) -> Result<RootCertStore, Error> {
    let mut store = RootCertStore::empty();
    if let Some(path) = ssl_root_cert {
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
        timeout: Duration,
        context: &str,
    ) -> Result<Self, Error> {
        if dsn.ssl_mode == SslMode::Disable {
            let (client, connection) = tokio::time::timeout(timeout, dsn.pg_config.connect(NoTls))
                .await
                .map_err(|_| Error::message(format!("{context}: context deadline exceeded")))?
                .map_err(|e| Error::database(context, e))?;
            let driver = tokio::spawn(async move {
                let _ = connection.await;
            });
            Ok(Self { client, driver })
        } else {
            let tls = MakeRustlsConnect::new(build_rustls_config(dsn)?);
            let (client, connection) = tokio::time::timeout(timeout, dsn.pg_config.connect(tls))
                .await
                .map_err(|_| Error::message(format!("{context}: context deadline exceeded")))?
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
