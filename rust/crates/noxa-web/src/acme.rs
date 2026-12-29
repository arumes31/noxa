//! Built-in RFC 8555 ACME v2 client and RFC 8737 TLS-ALPN-01 (`acme-tls/1`)
//! certificate manager for `noxa-web` (matching Go `autocert.Manager`).
//!
//! Uses `aws-lc-rs` for ES256 JWS signatures and SHA-256 digests, `rcgen` for
//! ephemeral TLS-ALPN-01 challenge certificates and leaf CSRs, `cap-std` for
//! confined atomic cache persistence (`0600` on Unix), and `hyper` +
//! `tokio-rustls` (`noxa-tlscert::provider()`, zero `ring`, zero `unsafe`).

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::io::{Read as _, Write as _};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use aws_lc_rs::digest::{SHA256, digest};
use aws_lc_rs::rand::{SecureRandom as _, SystemRandom};
use aws_lc_rs::signature::{ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair, KeyPair as _};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use bytes::Bytes;
use cap_std::fs::{Dir, OpenOptions};
use http::header::{ACCEPT, CONTENT_TYPE, HOST, LOCATION, RETRY_AFTER, USER_AGENT};
use http::{HeaderMap, HeaderValue, Method, Request, StatusCode};
use http_body_util::{BodyExt as _, Full, Limited};
use hyper::client::conn::http1;
use hyper_util::rt::TokioIo;
use rcgen::{
    CertificateParams, CustomExtension, DistinguishedName, ExtendedKeyUsagePurpose,
    KeyPair as RcgenKeyPair, KeyUsagePurpose, PKCS_ECDSA_P256_SHA256, SanType,
};
use rustls::server::{ClientHello, ResolvesServerCert};
use rustls::sign::CertifiedKey;
use rustls::{ClientConfig, RootCertStore, ServerConfig};
use rustls_pki_types::{
    CertificateDer, PrivateKeyDer, PrivatePkcs1KeyDer, PrivatePkcs8KeyDer, PrivateSec1KeyDer,
    ServerName,
};
use serde::{Deserialize, Serialize};
use time::{Date, Month, OffsetDateTime, PrimitiveDateTime, Time};
use tokio::net::TcpStream;
use tokio::sync::{Mutex as AsyncMutex, Notify, watch};
use tokio_rustls::TlsConnector;
use url::Url;
use x509_parser::prelude::{FromDer as _, GeneralName, X509Certificate};
use zeroize::{Zeroize as _, Zeroizing};

/// Default Let's Encrypt ACME v2 production directory URL.
pub const LETS_ENCRYPT_PRODUCTION_DIRECTORY: &str =
    "https://acme-v02.api.letsencrypt.org/directory";

/// RFC 8737 ALPN protocol identifier for `tls-alpn-01` validation.
pub const ACME_TLS_ALPN: &[u8] = b"acme-tls/1";

/// RFC 8737 `id-pe-acmeIdentifier` X.509 extension OID (`1.3.6.1.5.5.7.1.31`).
pub const ACME_IDENTIFIER_OID: &[u64] = &[1, 3, 6, 1, 5, 5, 7, 1, 31];

/// Default renewal window matching Go `autocert.Manager` (30 days).
pub const DEFAULT_RENEW_BEFORE: time::Duration = time::Duration::days(30);

const ACCOUNT_KEY_CACHE_NAME: &str = "acme_account+key";
const MAX_CACHE_FILE_BYTES: u64 = 512 * 1024;
const MAX_ACME_RESPONSE_BYTES: usize = 512 * 1024;
const MAX_CERT_CHAIN_LEN: usize = 16;
const MAX_ORDER_AUTHORIZATIONS: usize = 16;
const MAX_POLL_ATTEMPTS: usize = 60;
const MAX_BAD_NONCE_ATTEMPTS: usize = 3;
const MAX_TMP_FILE_ATTEMPTS: usize = 64;
const MAX_POLL_WAIT: Duration = Duration::from_secs(10);
const MAX_RETRY_AFTER_SECS: u64 = 24 * 3600;
const INITIAL_FAILURE_BACKOFF: Duration = Duration::from_secs(5);
const DEFAULT_HTTP_TIMEOUT: Duration = Duration::from_secs(30);
const DEFAULT_POLL_INTERVAL: Duration = Duration::from_secs(1);
const DEFAULT_ORDER_TIMEOUT: Duration = Duration::from_secs(90);
const DEFAULT_RENEWAL_CHECK_INTERVAL: Duration = Duration::from_secs(12 * 3600);
const DEFAULT_RENEWAL_RETRY_BACKOFF: Duration = Duration::from_secs(300);
const ACME_USER_AGENT: &str = "noxa-web-acme/1.0";
const BAD_NONCE_TYPE: &str = "urn:ietf:params:acme:error:badNonce";

/// Tunable ACME client & renewal options (defaults to Let's Encrypt production
/// with Mozilla `webpki-roots`).
#[derive(Debug, Clone)]
pub struct AcmeOptions {
    pub directory_url: String,
    /// Optional custom root CAs (primarily for testing against a local ACME CA).
    /// When `None`, `webpki_roots::TLS_SERVER_ROOTS` is used.
    pub root_certs: Option<Vec<CertificateDer<'static>>>,
    pub http_timeout: Duration,
    pub poll_interval: Duration,
    pub order_timeout: Duration,
    pub renewal_check_interval: Duration,
    pub renewal_retry_backoff: Duration,
}

impl Default for AcmeOptions {
    fn default() -> Self {
        Self {
            directory_url: LETS_ENCRYPT_PRODUCTION_DIRECTORY.to_owned(),
            root_certs: None,
            http_timeout: DEFAULT_HTTP_TIMEOUT,
            poll_interval: DEFAULT_POLL_INTERVAL,
            order_timeout: DEFAULT_ORDER_TIMEOUT,
            renewal_check_interval: DEFAULT_RENEWAL_CHECK_INTERVAL,
            renewal_retry_backoff: DEFAULT_RENEWAL_RETRY_BACKOFF,
        }
    }
}

/// Errors produced by ACME configuration, cache I/O, or RFC 8555 operations.
#[derive(Debug, Clone)]
pub enum AcmeError {
    InvalidHost(String),
    HostNotAllowed(String),
    Cache(String),
    Crypto(String),
    Http(String),
    Protocol(String),
    Timeout(String),
    Cancelled,
}

impl fmt::Display for AcmeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidHost(h) => write!(f, "invalid ACME host {h:?}"),
            Self::HostNotAllowed(h) => write!(f, "ACME host not allowed: {h:?}"),
            Self::Cache(msg) => write!(f, "ACME cache: {msg}"),
            Self::Crypto(msg) => write!(f, "ACME crypto: {msg}"),
            Self::Http(msg) => write!(f, "ACME HTTP: {msg}"),
            Self::Protocol(msg) => write!(f, "ACME protocol: {msg}"),
            Self::Timeout(msg) => write!(f, "ACME timeout: {msg}"),
            Self::Cancelled => f.write_str("ACME operation cancelled"),
        }
    }
}

impl std::error::Error for AcmeError {}

/// Normalizes an ASCII DNS hostname for ACME host-policy and cache-key safety.
///
/// Strips at most one trailing dot, lowercases ASCII characters, and rejects
/// empty strings, IP literals, single-label names, path separators, control
/// characters, and invalid DNS labels.
#[must_use]
pub fn normalize_host(raw: &str) -> Option<String> {
    let host = raw.strip_suffix('.').unwrap_or(raw);
    if host.is_empty() || host.len() > 253 || !host.is_ascii() {
        return None;
    }
    if host.contains(['/', '\\', '\0', ':', ' ', '\t', '\r', '\n', '[', ']']) || host.contains("..")
    {
        return None;
    }
    if host.parse::<IpAddr>().is_ok() {
        return None;
    }
    let mut labels = 0usize;
    let mut last_label = "";
    for label in host.split('.') {
        if label.is_empty() || label.len() > 63 {
            return None;
        }
        let bytes = label.as_bytes();
        if bytes[0] == b'-' || bytes[bytes.len() - 1] == b'-' {
            return None;
        }
        if !bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || *b == b'-')
        {
            return None;
        }
        last_label = label;
        labels += 1;
    }
    if labels < 2 || last_label.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some(host.to_ascii_lowercase())
}

/// Strict host allowlist matching Go `autocert.HostWhitelist`.
#[derive(Debug, Clone)]
pub struct HostWhitelist {
    allowed: HashSet<String>,
}

impl HostWhitelist {
    /// Builds a whitelist from one or more DNS hostnames.
    pub fn new<I, S>(hosts: I) -> Result<Self, AcmeError>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut allowed = HashSet::new();
        for raw in hosts {
            let norm = normalize_host(raw.as_ref())
                .ok_or_else(|| AcmeError::InvalidHost(raw.as_ref().to_owned()))?;
            allowed.insert(norm);
        }
        if allowed.is_empty() {
            return Err(AcmeError::InvalidHost(
                "at least one allowed ACME hostname is required".to_owned(),
            ));
        }
        Ok(Self { allowed })
    }

    /// Normalizes `sni` and returns it if allowed by the whitelist.
    pub fn check(&self, sni: &str) -> Result<String, AcmeError> {
        let norm = normalize_host(sni).ok_or_else(|| AcmeError::HostNotAllowed(sni.to_owned()))?;
        if self.allowed.contains(&norm) {
            Ok(norm)
        } else {
            Err(AcmeError::HostNotAllowed(sni.to_owned()))
        }
    }

    /// Returns all allowed normalized hostnames in sorted order.
    #[must_use]
    pub fn hosts(&self) -> Vec<String> {
        let mut out: Vec<String> = self.allowed.iter().cloned().collect();
        out.sort_unstable();
        out
    }
}

#[must_use]
fn is_cert_valid_at(
    not_before: OffsetDateTime,
    not_after: OffsetDateTime,
    now: OffsetDateTime,
) -> bool {
    not_before < not_after && now >= not_before && now < not_after
}

/// Reports whether a certificate should be renewed at `now`: true when expired,
/// not yet valid, or when remaining validity is below `min(30 days, lifetime / 3)`.
#[must_use]
pub fn needs_renewal(
    not_before: OffsetDateTime,
    not_after: OffsetDateTime,
    now: OffsetDateTime,
) -> bool {
    if !is_cert_valid_at(not_before, not_after, now) {
        return true;
    }
    let remaining = not_after - now;
    let lifetime = not_after - not_before;
    let threshold = if lifetime > time::Duration::ZERO {
        (lifetime / 3i32).min(DEFAULT_RENEW_BEFORE)
    } else {
        DEFAULT_RENEW_BEFORE
    };
    remaining < threshold
}

/// Reports whether a TLS `ClientHello` exclusively offers the RFC 8737
/// `acme-tls/1` ALPN protocol.
#[must_use]
pub fn is_acme_tls_alpn(client_hello: &ClientHello<'_>) -> bool {
    let Some(mut protos) = client_hello.alpn() else {
        return false;
    };
    matches!((protos.next(), protos.next()), (Some(ACME_TLS_ALPN), None))
}

/// Capability-confined directory cache for ACME account keys and leaf
/// certificate bundles (`0600` on Unix, atomic temp-file writes).
pub struct DirCache {
    root_path: PathBuf,
    dir: Dir,
}

impl fmt::Debug for DirCache {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DirCache")
            .field("root_path", &self.root_path)
            .finish()
    }
}

impl DirCache {
    /// Opens or creates `path` with `0700` permissions on Unix and confines all
    /// subsequent file operations to that directory handle.
    pub fn open(path: &Path) -> Result<Self, AcmeError> {
        if path.as_os_str().is_empty() {
            return Err(AcmeError::Cache(
                "acme_cache_dir must not be empty".to_owned(),
            ));
        }
        create_dir_all_private(path).map_err(|e| AcmeError::Cache(format!("create dir: {e}")))?;
        let dir = Dir::open_ambient_dir(path, cap_std::ambient_authority())
            .map_err(|e| AcmeError::Cache(format!("open dir {}: {e}", path.display())))?;
        #[cfg(unix)]
        {
            use cap_std::fs::PermissionsExt as _;
            let meta = dir
                .dir_metadata()
                .map_err(|e| AcmeError::Cache(format!("stat dir {}: {e}", path.display())))?;
            if meta.permissions().mode() & 0o077 != 0 {
                dir.set_permissions(".", cap_std::fs::Permissions::from_mode(0o700))
                    .map_err(|e| AcmeError::Cache(format!("chmod 0700 {}: {e}", path.display())))?;
            }
        }
        Ok(Self {
            root_path: path.to_path_buf(),
            dir,
        })
    }

    /// Reads a cached entry if present, rejecting symlinks, non-regular files,
    /// and oversized entries.
    pub fn get(&self, key: &str) -> Result<Option<Zeroizing<Vec<u8>>>, AcmeError> {
        validate_cache_key(key)?;
        let sym_meta = match self.dir.symlink_metadata(key) {
            Ok(m) => m,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(AcmeError::Cache(format!("lstat {key}: {err}"))),
        };
        if sym_meta.file_type().is_symlink() {
            return Err(AcmeError::Cache(format!("{key} is a symlink")));
        }
        if !sym_meta.is_file() {
            return Err(AcmeError::Cache(format!("{key} is not a regular file")));
        }
        let file = match self.dir.open(key) {
            Ok(f) => f,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(AcmeError::Cache(format!("open {key}: {err}"))),
        };
        let meta = file
            .metadata()
            .map_err(|e| AcmeError::Cache(format!("stat {key}: {e}")))?;
        if !meta.is_file() {
            return Err(AcmeError::Cache(format!("{key} is not a regular file")));
        }
        if meta.len() > MAX_CACHE_FILE_BYTES {
            return Err(AcmeError::Cache(format!(
                "{key} exceeds maximum cache size ({MAX_CACHE_FILE_BYTES} bytes)"
            )));
        }
        let mut buf = Zeroizing::new(Vec::with_capacity(meta.len() as usize));
        file.take(MAX_CACHE_FILE_BYTES + 1)
            .read_to_end(&mut buf)
            .map_err(|e| AcmeError::Cache(format!("read {key}: {e}")))?;
        if buf.len() as u64 > MAX_CACHE_FILE_BYTES {
            return Err(AcmeError::Cache(format!(
                "{key} exceeds maximum cache size ({MAX_CACHE_FILE_BYTES} bytes)"
            )));
        }
        Ok(Some(buf))
    }

    /// Atomically writes `data` to `key` via a synced temp file with `0600`
    /// Unix permissions.
    pub fn put(&self, key: &str, data: &[u8]) -> Result<(), AcmeError> {
        validate_cache_key(key)?;
        if data.len() as u64 > MAX_CACHE_FILE_BYTES {
            return Err(AcmeError::Cache(format!(
                "{key} payload exceeds maximum cache size"
            )));
        }
        let rng = SystemRandom::new();
        let mut rand_bytes = [0u8; 8];
        let mut written = false;
        for _ in 0..MAX_TMP_FILE_ATTEMPTS {
            rng.fill(&mut rand_bytes)
                .map_err(|_| AcmeError::Crypto("random bytes unavailable".to_owned()))?;
            let candidate = format!(".acme-tmp-{:016x}", u64::from_le_bytes(rand_bytes));
            let mut opts = OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use cap_std::fs::OpenOptionsExt as _;
                opts.mode(0o600);
            }
            match self.dir.open_with(&candidate, &opts) {
                Ok(mut file) => {
                    let cleanup = TempFileCleanup {
                        dir: &self.dir,
                        name: candidate.clone(),
                        active: true,
                    };
                    let write_res = (|| -> std::io::Result<()> {
                        #[cfg(unix)]
                        {
                            use cap_std::fs::PermissionsExt as _;
                            file.set_permissions(cap_std::fs::Permissions::from_mode(0o600))?;
                        }
                        file.write_all(data)?;
                        file.sync_all()
                    })();
                    drop(file);
                    write_res
                        .map_err(|e| AcmeError::Cache(format!("write temp for {key}: {e}")))?;
                    self.dir
                        .rename(&candidate, &self.dir, key)
                        .map_err(|e| AcmeError::Cache(format!("rename temp to {key}: {e}")))?;
                    cleanup.disarm();
                    written = true;
                    break;
                }
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(err) => {
                    return Err(AcmeError::Cache(format!(
                        "create temp file for {key}: {err}"
                    )));
                }
            }
        }
        if !written {
            return Err(AcmeError::Cache(format!(
                "failed to allocate unique temp file for {key} after {MAX_TMP_FILE_ATTEMPTS} attempts"
            )));
        }
        #[cfg(unix)]
        if let Ok(dir_file) = self.dir.open(".") {
            let _ = dir_file.sync_all();
        }
        Ok(())
    }
}

struct TempFileCleanup<'a> {
    dir: &'a Dir,
    name: String,
    active: bool,
}

impl TempFileCleanup<'_> {
    fn disarm(mut self) {
        self.active = false;
    }
}

impl Drop for TempFileCleanup<'_> {
    fn drop(&mut self) {
        if self.active {
            let _ = self.dir.remove_file(&self.name);
        }
    }
}

fn create_dir_all_private(path: &Path) -> std::io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        builder.mode(0o700);
    }
    builder.create(path)
}

fn validate_cache_key(key: &str) -> Result<(), AcmeError> {
    if key == ACCOUNT_KEY_CACHE_NAME {
        return Ok(());
    }
    if normalize_host(key).as_deref() == Some(key) {
        return Ok(());
    }
    Err(AcmeError::Cache(format!("unsafe cache key {key:?}")))
}

#[derive(Clone)]
struct CachedCert {
    certified_key: Arc<CertifiedKey>,
    not_before: OffsetDateTime,
    not_after: OffsetDateTime,
}

fn parse_and_verify_cert_bundle(
    pem_bytes: &[u8],
    expected_host: Option<&str>,
) -> Result<CachedCert, AcmeError> {
    let blocks = pem::parse_many(pem_bytes)
        .map_err(|e| AcmeError::Crypto(format!("invalid PEM bundle: {e}")))?;

    let mut chain: Vec<CertificateDer<'static>> = Vec::new();
    let mut key_der: Option<PrivateKeyDer<'static>> = None;

    for block in blocks {
        match block.tag() {
            "CERTIFICATE" => {
                chain.push(CertificateDer::from(block.into_contents()));
            }
            "PRIVATE KEY" if key_der.is_none() => {
                key_der = Some(PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(
                    block.into_contents(),
                )));
            }
            "EC PRIVATE KEY" if key_der.is_none() => {
                key_der = Some(PrivateKeyDer::Sec1(PrivateSec1KeyDer::from(
                    block.into_contents(),
                )));
            }
            "RSA PRIVATE KEY" if key_der.is_none() => {
                key_der = Some(PrivateKeyDer::Pkcs1(PrivatePkcs1KeyDer::from(
                    block.into_contents(),
                )));
            }
            "PRIVATE KEY" | "EC PRIVATE KEY" | "RSA PRIVATE KEY" => {
                let mut ignored = block.into_contents();
                ignored.zeroize();
            }
            _ => {}
        }
    }

    if chain.len() > MAX_CERT_CHAIN_LEN {
        return Err(AcmeError::Crypto(format!(
            "certificate chain exceeds maximum length ({} > {MAX_CERT_CHAIN_LEN})",
            chain.len()
        )));
    }

    let first_cert = chain
        .first()
        .ok_or_else(|| AcmeError::Crypto("PEM bundle contains no CERTIFICATE blocks".to_owned()))?;
    let key_der = key_der
        .ok_or_else(|| AcmeError::Crypto("PEM bundle contains no PRIVATE KEY block".to_owned()))?;

    let (rest, leaf) = X509Certificate::from_der(first_cert.as_ref())
        .map_err(|e| AcmeError::Crypto(format!("parse leaf certificate: {e}")))?;
    if !rest.is_empty() {
        return Err(AcmeError::Crypto(
            "trailing bytes after leaf certificate DER".to_owned(),
        ));
    }

    for (idx, inter) in chain.iter().enumerate().skip(1) {
        let (inter_rest, _) = X509Certificate::from_der(inter.as_ref()).map_err(|e| {
            AcmeError::Crypto(format!("parse intermediate certificate #{idx}: {e}"))
        })?;
        if !inter_rest.is_empty() {
            return Err(AcmeError::Crypto(format!(
                "trailing bytes after intermediate certificate #{idx} DER"
            )));
        }
    }

    if let Some(host) = expected_host {
        let mut matched = false;
        if let Ok(Some(san)) = leaf.subject_alternative_name() {
            for gn in &san.value.general_names {
                if let GeneralName::DNSName(dns) = gn
                    && dns.eq_ignore_ascii_case(host)
                {
                    matched = true;
                    break;
                }
            }
        }
        if !matched {
            return Err(AcmeError::Crypto(format!(
                "issued certificate SAN does not include {host:?}"
            )));
        }
    }

    let provider = noxa_tlscert::provider();
    let signer = provider
        .key_provider
        .load_private_key(key_der)
        .map_err(|e| AcmeError::Crypto(format!("load leaf private key: {e}")))?;

    let signer_spki = signer
        .public_key()
        .ok_or_else(|| AcmeError::Crypto("leaf signing key has no public key".to_owned()))?;
    if signer_spki.as_ref() != leaf.public_key().raw {
        return Err(AcmeError::Crypto(
            "leaf private key does not match leaf certificate public key".to_owned(),
        ));
    }

    let not_before = leaf.validity().not_before.to_datetime();
    let not_after = leaf.validity().not_after.to_datetime();
    let now = OffsetDateTime::now_utc();
    if not_before >= not_after {
        return Err(AcmeError::Crypto(
            "certificate has invalid validity interval (not_before >= not_after)".to_owned(),
        ));
    }
    if now < not_before {
        return Err(AcmeError::Crypto(
            "certificate is not yet valid (now < not_before)".to_owned(),
        ));
    }
    if now >= not_after {
        return Err(AcmeError::Crypto(
            "certificate is expired (now >= not_after)".to_owned(),
        ));
    }

    let certified_key = Arc::new(CertifiedKey::new(chain, signer));

    Ok(CachedCert {
        certified_key,
        not_before,
        not_after,
    })
}

/// Builds an ephemeral self-signed RFC 8737 `tls-alpn-01` challenge
/// certificate for `host` with critical `id-pe-acmeIdentifier` extension
/// containing DER `OCTET STRING(key_auth_sha256)`.
pub fn build_tls_alpn_01_cert(
    host: &str,
    key_auth_sha256: &[u8; 32],
) -> Result<Arc<CertifiedKey>, AcmeError> {
    let norm_host = normalize_host(host).ok_or_else(|| AcmeError::InvalidHost(host.to_owned()))?;
    let key_pair = RcgenKeyPair::generate_for(&PKCS_ECDSA_P256_SHA256)
        .map_err(|e| AcmeError::Crypto(format!("generate tls-alpn-01 key: {e}")))?;
    let mut params = CertificateParams::default();
    params.distinguished_name = DistinguishedName::new();
    params.subject_alt_names =
        vec![SanType::DnsName(norm_host.as_str().try_into().map_err(
            |e| AcmeError::Crypto(format!("tls-alpn-01 DNS SAN: {e}")),
        )?)];
    let now = OffsetDateTime::now_utc();
    params.not_before = now - time::Duration::hours(1);
    params.not_after = now + time::Duration::hours(24);
    params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
    params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];

    // RFC 8737 §3: id-pe-acmeIdentifier extnValue is DER OCTET STRING of the
    // 32-byte SHA-256 digest: tag 0x04, length 0x20, followed by 32 bytes.
    let mut der_octet = Vec::with_capacity(34);
    der_octet.push(0x04);
    der_octet.push(0x20);
    der_octet.extend_from_slice(key_auth_sha256);

    let mut ext = CustomExtension::from_oid_content(ACME_IDENTIFIER_OID, der_octet);
    ext.set_criticality(true);
    params.custom_extensions.push(ext);

    let cert = params
        .self_signed(&key_pair)
        .map_err(|e| AcmeError::Crypto(format!("self-sign tls-alpn-01 cert: {e}")))?;

    let signer = noxa_tlscert::provider()
        .key_provider
        .load_private_key(PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(
            key_pair.serialized_der().to_vec(),
        )))
        .map_err(|e| AcmeError::Crypto(format!("load tls-alpn-01 key: {e}")))?;

    Ok(Arc::new(CertifiedKey::new(
        vec![cert.der().clone()],
        signer,
    )))
}

struct AccountKey {
    key_pair: EcdsaKeyPair,
    jwk_x: String,
    jwk_y: String,
    thumbprint: String,
}

impl AccountKey {
    fn load_or_create(cache: &DirCache) -> Result<Self, AcmeError> {
        if let Some(pem_bytes) = cache.get(ACCOUNT_KEY_CACHE_NAME)? {
            let parsed = pem::parse(pem_bytes.as_slice())
                .map_err(|e| AcmeError::Crypto(format!("parse account key PEM: {e}")))?;
            let tag = parsed.tag().to_owned();
            let der = Zeroizing::new(parsed.into_contents());
            return match tag.as_str() {
                "PRIVATE KEY" => Self::from_pkcs8_der(&der),
                "EC PRIVATE KEY" => Self::from_sec1_der(&der),
                other => Err(AcmeError::Crypto(format!(
                    "unexpected account key PEM tag {other:?}"
                ))),
            };
        }

        let rng = SystemRandom::new();
        let doc = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &rng)
            .map_err(|_| AcmeError::Crypto("generate ECDSA P-256 account key".to_owned()))?;
        let pem_block = pem::Pem::new("PRIVATE KEY", doc.as_ref().to_vec());
        let pem_text = Zeroizing::new(pem::encode(&pem_block));
        let mut pem_contents = pem_block.into_contents();
        pem_contents.zeroize();
        cache.put(ACCOUNT_KEY_CACHE_NAME, pem_text.as_bytes())?;
        Self::from_pkcs8_der(doc.as_ref())
    }

    fn from_pkcs8_der(der: &[u8]) -> Result<Self, AcmeError> {
        let key_pair = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, der)
            .map_err(|e| AcmeError::Crypto(format!("parse ECDSA P-256 PKCS#8 account key: {e}")))?;
        Self::from_key_pair(key_pair)
    }

    fn from_sec1_der(der: &[u8]) -> Result<Self, AcmeError> {
        let key_pair = EcdsaKeyPair::from_private_key_der(&ECDSA_P256_SHA256_FIXED_SIGNING, der)
            .map_err(|e| AcmeError::Crypto(format!("parse ECDSA P-256 SEC1 account key: {e}")))?;
        Self::from_key_pair(key_pair)
    }

    fn from_key_pair(key_pair: EcdsaKeyPair) -> Result<Self, AcmeError> {
        let pub_bytes = key_pair.public_key().as_ref();
        if pub_bytes.len() != 65 || pub_bytes[0] != 0x04 {
            return Err(AcmeError::Crypto(
                "unexpected ECDSA P-256 uncompressed public key length".to_owned(),
            ));
        }
        let jwk_x = URL_SAFE_NO_PAD.encode(&pub_bytes[1..33]);
        let jwk_y = URL_SAFE_NO_PAD.encode(&pub_bytes[33..65]);
        // RFC 7638 §3.2 canonical EC JWK with lexicographically sorted keys and no whitespace.
        let canonical_jwk = format!(r#"{{"crv":"P-256","kty":"EC","x":"{jwk_x}","y":"{jwk_y}"}}"#);
        let sum = digest(&SHA256, canonical_jwk.as_bytes());
        let thumbprint = URL_SAFE_NO_PAD.encode(sum.as_ref());
        Ok(Self {
            key_pair,
            jwk_x,
            jwk_y,
            thumbprint,
        })
    }

    fn sign_jws(
        &self,
        url: &str,
        nonce: &str,
        kid: Option<&str>,
        payload_json: Option<&[u8]>,
    ) -> Result<Vec<u8>, AcmeError> {
        #[derive(Serialize)]
        struct EcJwk<'a> {
            crv: &'static str,
            kty: &'static str,
            x: &'a str,
            y: &'a str,
        }

        #[derive(Serialize)]
        struct ProtectedHeader<'a> {
            alg: &'static str,
            #[serde(skip_serializing_if = "Option::is_none")]
            jwk: Option<EcJwk<'a>>,
            #[serde(skip_serializing_if = "Option::is_none")]
            kid: Option<&'a str>,
            nonce: &'a str,
            url: &'a str,
        }

        #[derive(Serialize)]
        struct FlattenedJws {
            protected: String,
            payload: String,
            signature: String,
        }

        let header = ProtectedHeader {
            alg: "ES256",
            jwk: if kid.is_none() {
                Some(EcJwk {
                    crv: "P-256",
                    kty: "EC",
                    x: &self.jwk_x,
                    y: &self.jwk_y,
                })
            } else {
                None
            },
            kid,
            nonce,
            url,
        };
        let protected_json = serde_json::to_vec(&header)
            .map_err(|e| AcmeError::Crypto(format!("serialize JWS protected header: {e}")))?;
        let protected_b64 = URL_SAFE_NO_PAD.encode(&protected_json);
        let payload_b64 = match payload_json {
            Some(bytes) => URL_SAFE_NO_PAD.encode(bytes),
            None => String::new(),
        };

        let signing_input = format!("{protected_b64}.{payload_b64}");
        let rng = SystemRandom::new();
        let sig = self
            .key_pair
            .sign(&rng, signing_input.as_bytes())
            .map_err(|_| AcmeError::Crypto("ES256 JWS signing failed".to_owned()))?;
        let signature_b64 = URL_SAFE_NO_PAD.encode(sig.as_ref());

        serde_json::to_vec(&FlattenedJws {
            protected: protected_b64,
            payload: payload_b64,
            signature: signature_b64,
        })
        .map_err(|e| AcmeError::Crypto(format!("serialize JWS envelope: {e}")))
    }
}

/// `rustls::server::ResolvesServerCert` implementation serving active
/// `tls-alpn-01` challenge certificates for ALPN `acme-tls/1` and cached/issued
/// leaf certificates for whitelisted SNI hosts.
pub struct AcmeCertResolver {
    whitelist: HostWhitelist,
    certs: RwLock<HashMap<String, CachedCert>>,
    challenges: RwLock<HashMap<String, Arc<CertifiedKey>>>,
    renewal_notify: Arc<Notify>,
}

impl fmt::Debug for AcmeCertResolver {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AcmeCertResolver")
            .field("whitelist", &self.whitelist)
            .finish()
    }
}

impl AcmeCertResolver {
    fn new(whitelist: HostWhitelist, renewal_notify: Arc<Notify>) -> Self {
        Self {
            whitelist,
            certs: RwLock::new(HashMap::new()),
            challenges: RwLock::new(HashMap::new()),
            renewal_notify,
        }
    }

    fn set_cert(&self, host: &str, cert: CachedCert) {
        self.certs
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(host.to_owned(), cert);
    }

    fn get_cert(&self, host: &str) -> Option<CachedCert> {
        self.certs
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(host)
            .cloned()
    }

    fn install_challenge<'a>(&'a self, host: &str, cert: Arc<CertifiedKey>) -> ChallengeGuard<'a> {
        self.challenges
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(host.to_owned(), cert);
        ChallengeGuard {
            resolver: self,
            host: host.to_owned(),
        }
    }

    fn resolve_challenge(&self, client_hello: &ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        if !is_acme_tls_alpn(client_hello) {
            return None;
        }
        let sni = client_hello.server_name()?;
        let host = self.whitelist.check(sni).ok()?;
        self.challenges
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(&host)
            .cloned()
    }

    fn resolve_leaf(&self, client_hello: &ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        if is_acme_tls_alpn(client_hello) {
            return None;
        }
        let sni = client_hello.server_name()?;
        let host = self.whitelist.check(sni).ok()?;
        let cert = self
            .certs
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(&host)
            .cloned()?;
        let now = OffsetDateTime::now_utc();
        if !is_cert_valid_at(cert.not_before, cert.not_after, now) {
            self.renewal_notify.notify_one();
            return None;
        }
        if needs_renewal(cert.not_before, cert.not_after, now) {
            self.renewal_notify.notify_one();
        }
        Some(cert.certified_key)
    }
}

struct ChallengeGuard<'a> {
    resolver: &'a AcmeCertResolver,
    host: String,
}

impl Drop for ChallengeGuard<'_> {
    fn drop(&mut self) {
        self.resolver
            .challenges
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.host);
    }
}

impl ResolvesServerCert for AcmeCertResolver {
    fn resolve(&self, client_hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        if is_acme_tls_alpn(&client_hello) {
            return self.resolve_challenge(&client_hello);
        }
        self.resolve_leaf(&client_hello)
    }
}

/// Cert resolver strictly for HTTP/HTTPS handshakes: serves only valid
/// production leaf certificates and never `acme-tls/1` challenge certs.
#[derive(Debug)]
struct HttpCertResolver(Arc<AcmeCertResolver>);

impl ResolvesServerCert for HttpCertResolver {
    fn resolve(&self, client_hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        self.0.resolve_leaf(&client_hello)
    }
}

/// Cert resolver strictly for RFC 8737 `acme-tls/1` handshakes: serves only
/// active ephemeral challenge certificates and never production leaf certs.
#[derive(Debug)]
struct ChallengeCertResolver(Arc<AcmeCertResolver>);

impl ResolvesServerCert for ChallengeCertResolver {
    fn resolve(&self, client_hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        self.0.resolve_challenge(&client_hello)
    }
}

#[derive(Debug, Clone, Deserialize)]
struct AcmeDirectory {
    #[serde(rename = "newNonce")]
    new_nonce: String,
    #[serde(rename = "newAccount")]
    new_account: String,
    #[serde(rename = "newOrder")]
    new_order: String,
}

#[derive(Debug, Clone, Deserialize)]
struct AcmeProblem {
    #[serde(rename = "type", default)]
    problem_type: String,
    #[serde(default)]
    detail: String,
}

#[derive(Debug, Clone, Deserialize)]
struct AcmeOrder {
    status: String,
    #[serde(default)]
    authorizations: Vec<String>,
    #[serde(default)]
    finalize: String,
    #[serde(default)]
    certificate: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct AcmeAuthorization {
    status: String,
    #[serde(default)]
    challenges: Vec<AcmeChallenge>,
}

#[derive(Debug, Clone, Deserialize)]
struct AcmeChallenge {
    #[serde(rename = "type")]
    kind: String,
    url: String,
    #[serde(default)]
    token: String,
    #[serde(default)]
    status: String,
}

struct AcmeHttpResponse {
    status: StatusCode,
    headers: HeaderMap,
    body: Vec<u8>,
}

struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

struct DirectoryOrigin {
    host: String,
    port: u16,
    is_ip: bool,
    allow_non_public_ip: bool,
}

impl DirectoryOrigin {
    fn from_url(url: &Url) -> Result<Self, AcmeError> {
        let raw_host = url
            .host_str()
            .ok_or_else(|| AcmeError::Http("ACME directory URL missing host".to_owned()))?;
        let unbracketed = raw_host
            .trim_start_matches('[')
            .trim_end_matches(']')
            .to_ascii_lowercase();
        let port = url.port_or_known_default().unwrap_or(443);
        let parsed_ip = unbracketed.parse::<IpAddr>().ok();
        let allow_non_public_ip = match parsed_ip {
            Some(ip) => is_non_public_ip(ip),
            None => unbracketed == "localhost" || unbracketed.ends_with(".localhost"),
        };
        Ok(Self {
            host: unbracketed,
            port,
            is_ip: parsed_ip.is_some(),
            allow_non_public_ip,
        })
    }

    fn validate_endpoint(&self, raw: &str) -> Result<Url, AcmeError> {
        let parsed = validate_https_url(raw)?;
        let raw_host = parsed
            .host_str()
            .ok_or_else(|| AcmeError::Http(format!("ACME URL missing host: {raw:?}")))?;
        let host = raw_host
            .trim_start_matches('[')
            .trim_end_matches(']')
            .to_ascii_lowercase();
        let port = parsed.port_or_known_default().unwrap_or(443);

        if port != self.port {
            return Err(AcmeError::Http(format!(
                "ACME URL port {port} does not match directory port {}: {raw:?}",
                self.port
            )));
        }

        if let Ok(ip) = host.parse::<IpAddr>() {
            if !self.allow_non_public_ip && is_non_public_ip(ip) {
                return Err(AcmeError::Http(format!(
                    "ACME URL targets non-public IP {ip}: {raw:?}"
                )));
            }
            if !self.is_ip || host != self.host {
                return Err(AcmeError::Http(format!(
                    "ACME URL IP host {host:?} does not match directory host {:?}: {raw:?}",
                    self.host
                )));
            }
            return Ok(parsed);
        }

        if !self.allow_non_public_ip && (host == "localhost" || host.ends_with(".localhost")) {
            return Err(AcmeError::Http(format!(
                "ACME URL targets localhost: {raw:?}"
            )));
        }

        if host == self.host {
            return Ok(parsed);
        }

        if !self.is_ip
            && let (Some(a), Some(b)) = (registrable_domain(&host), registrable_domain(&self.host))
            && a == b
        {
            return Ok(parsed);
        }

        Err(AcmeError::Http(format!(
            "ACME URL host {host:?} is outside directory origin {:?}: {raw:?}",
            self.host
        )))
    }
}

struct OrderCtx<'a> {
    deadline: Instant,
    shutdown: &'a mut watch::Receiver<bool>,
}

struct OrderError {
    error: AcmeError,
    retry_after: Option<Duration>,
}

impl From<AcmeError> for OrderError {
    fn from(error: AcmeError) -> Self {
        Self {
            error,
            retry_after: None,
        }
    }
}

struct AcmeClient {
    options: AcmeOptions,
    directory_origin: DirectoryOrigin,
    tls: TlsConnector,
    email: String,
    account_key: Arc<AccountKey>,
    directory: AsyncMutex<Option<AcmeDirectory>>,
    account_kid: AsyncMutex<Option<String>>,
    nonce: Mutex<Option<String>>,
}

impl AcmeClient {
    fn new(
        options: AcmeOptions,
        email: String,
        account_key: Arc<AccountKey>,
    ) -> Result<Self, AcmeError> {
        let dir_url = validate_https_url(&options.directory_url)?;
        let directory_origin = DirectoryOrigin::from_url(&dir_url)?;
        let roots = match &options.root_certs {
            Some(custom) => {
                let mut store = RootCertStore::empty();
                let (added, _) = store.add_parsable_certificates(custom.iter().cloned());
                if added == 0 {
                    return Err(AcmeError::Crypto(
                        "custom ACME root_certs contains no valid certificates".to_owned(),
                    ));
                }
                store
            }
            None => RootCertStore {
                roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
            },
        };
        let mut tls_cfg = ClientConfig::builder_with_provider(Arc::new(noxa_tlscert::provider()))
            .with_safe_default_protocol_versions()
            .map_err(|e| AcmeError::Crypto(format!("configure ACME TLS client: {e}")))?
            .with_root_certificates(roots)
            .with_no_client_auth();
        tls_cfg.alpn_protocols = vec![b"http/1.1".to_vec()];

        Ok(Self {
            options,
            directory_origin,
            tls: TlsConnector::from(Arc::new(tls_cfg)),
            email,
            account_key,
            directory: AsyncMutex::new(None),
            account_kid: AsyncMutex::new(None),
            nonce: Mutex::new(None),
        })
    }

    async fn http_request(
        &self,
        method: Method,
        raw_url: &str,
        body: Option<Vec<u8>>,
        content_type: Option<&str>,
        accept: Option<&str>,
        ctx: &mut OrderCtx<'_>,
    ) -> Result<AcmeHttpResponse, AcmeError> {
        let parsed = self.directory_origin.validate_endpoint(raw_url)?;
        let now = Instant::now();
        if now >= ctx.deadline {
            return Err(AcmeError::Timeout(format!(
                "ACME order deadline exceeded before HTTP request to {raw_url}"
            )));
        }
        let req_timeout = self
            .options
            .http_timeout
            .min(ctx.deadline.saturating_duration_since(now));
        let host = parsed
            .host_str()
            .ok_or_else(|| AcmeError::Http(format!("missing host in URL {raw_url}")))?
            .to_owned();
        let port = parsed.port_or_known_default().unwrap_or(443);
        let dial_host = host.trim_start_matches('[').trim_end_matches(']');
        let server_name = ServerName::try_from(dial_host.to_owned())
            .map_err(|e| AcmeError::Http(format!("invalid TLS server name {dial_host:?}: {e}")))?;

        let host_header = if port == 443 {
            host.clone()
        } else {
            format!("{host}:{port}")
        };
        let mut path_and_query = parsed.path().to_owned();
        if path_and_query.is_empty() {
            path_and_query.push('/');
        }
        if let Some(q) = parsed.query() {
            path_and_query.push('?');
            path_and_query.push_str(q);
        }

        let fut = async {
            let tcp = TcpStream::connect((dial_host, port))
                .await
                .map_err(|e| AcmeError::Http(format!("connect {dial_host}:{port}: {e}")))?;
            let tls_stream =
                self.tls.connect(server_name, tcp).await.map_err(|e| {
                    AcmeError::Http(format!("TLS handshake {dial_host}:{port}: {e}"))
                })?;
            let io = TokioIo::new(tls_stream);
            let (mut sender, conn) = http1::handshake(io)
                .await
                .map_err(|e| AcmeError::Http(format!("HTTP/1.1 handshake: {e}")))?;
            let _conn_task = AbortOnDrop(tokio::spawn(async move {
                let _ = conn.await;
            }));

            let mut req_builder = Request::builder()
                .method(method)
                .uri(&path_and_query)
                .header(HOST, &host_header)
                .header(USER_AGENT, ACME_USER_AGENT)
                .header("connection", "close");
            if let Some(ct) = content_type {
                req_builder = req_builder.header(CONTENT_TYPE, ct);
            }
            if let Some(acc) = accept {
                req_builder = req_builder.header(ACCEPT, acc);
            }
            let req = req_builder
                .body(Full::new(Bytes::from(body.unwrap_or_default())))
                .map_err(|e| AcmeError::Http(format!("build request: {e}")))?;

            let resp = sender
                .send_request(req)
                .await
                .map_err(|e| AcmeError::Http(format!("send request to {raw_url}: {e}")))?;
            let status = resp.status();
            let headers = resp.headers().clone();
            let body_bytes = Limited::new(resp.into_body(), MAX_ACME_RESPONSE_BYTES)
                .collect()
                .await
                .map_err(|e| AcmeError::Http(format!("read response from {raw_url}: {e}")))?
                .to_bytes()
                .to_vec();

            Ok::<AcmeHttpResponse, AcmeError>(AcmeHttpResponse {
                status,
                headers,
                body: body_bytes,
            })
        };

        tokio::select! {
            biased;
            _ = wait_shutdown(ctx.shutdown) => Err(AcmeError::Cancelled),
            res = tokio::time::timeout(req_timeout, fut) => {
                match res {
                    Ok(inner) => inner,
                    Err(_) => Err(AcmeError::Timeout(format!("HTTP request to {raw_url} timed out"))),
                }
            }
        }
    }

    async fn get_directory(&self, ctx: &mut OrderCtx<'_>) -> Result<AcmeDirectory, OrderError> {
        let mut guard = self.directory.lock().await;
        if let Some(dir) = guard.as_ref() {
            return Ok(dir.clone());
        }
        let resp = self
            .http_request(
                Method::GET,
                &self.options.directory_url,
                None,
                None,
                Some("application/json"),
                ctx,
            )
            .await?;
        if !resp.status.is_success() {
            return Err(problem_order_error("directory GET", &resp));
        }
        let dir: AcmeDirectory = serde_json::from_slice(&resp.body)
            .map_err(|e| AcmeError::Protocol(format!("parse directory JSON: {e}")))?;
        self.directory_origin.validate_endpoint(&dir.new_nonce)?;
        self.directory_origin.validate_endpoint(&dir.new_account)?;
        self.directory_origin.validate_endpoint(&dir.new_order)?;
        *guard = Some(dir.clone());
        Ok(dir)
    }

    async fn take_or_fetch_nonce(
        &self,
        dir: &AcmeDirectory,
        ctx: &mut OrderCtx<'_>,
    ) -> Result<String, OrderError> {
        if let Some(n) = self.nonce.lock().unwrap_or_else(|e| e.into_inner()).take() {
            return Ok(n);
        }
        let resp = self
            .http_request(Method::HEAD, &dir.new_nonce, None, None, None, ctx)
            .await?;
        if resp.status.is_success()
            && let Some(nonce) = extract_replay_nonce(&resp.headers)
        {
            return Ok(nonce);
        }
        let get_resp = self
            .http_request(Method::GET, &dir.new_nonce, None, None, None, ctx)
            .await?;
        if !get_resp.status.is_success() {
            return Err(problem_order_error("newNonce", &get_resp));
        }
        extract_replay_nonce(&get_resp.headers)
            .ok_or_else(|| AcmeError::Protocol("newNonce response missing Replay-Nonce".to_owned()))
            .map_err(OrderError::from)
    }

    async fn post_jws(
        &self,
        dir: &AcmeDirectory,
        url: &str,
        kid: Option<&str>,
        payload: Option<&[u8]>,
        accept: Option<&str>,
        ctx: &mut OrderCtx<'_>,
    ) -> Result<AcmeHttpResponse, OrderError> {
        // RFC 8555 §6.5: retry up to 3 total attempts on urn:ietf:params:acme:error:badNonce.
        let mut direct_nonce: Option<String> = None;
        for attempt in 0..MAX_BAD_NONCE_ATTEMPTS {
            let nonce = match direct_nonce.take() {
                Some(n) => n,
                None => self.take_or_fetch_nonce(dir, ctx).await?,
            };
            let jws_body = self.account_key.sign_jws(url, &nonce, kid, payload)?;
            let resp = self
                .http_request(
                    Method::POST,
                    url,
                    Some(jws_body),
                    Some("application/jose+json"),
                    accept,
                    ctx,
                )
                .await?;
            if !resp.status.is_success()
                && attempt + 1 < MAX_BAD_NONCE_ATTEMPTS
                && serde_json::from_slice::<AcmeProblem>(&resp.body)
                    .is_ok_and(|p| p.problem_type == BAD_NONCE_TYPE)
            {
                direct_nonce = extract_replay_nonce(&resp.headers);
                tracing::debug!(
                    url = %url,
                    attempt = attempt + 1,
                    "ACME server returned badNonce; retrying with fresh nonce"
                );
                continue;
            }
            if let Some(next_nonce) = extract_replay_nonce(&resp.headers) {
                *self.nonce.lock().unwrap_or_else(|e| e.into_inner()) = Some(next_nonce);
            }
            return Ok(resp);
        }
        unreachable!("loop returns on final attempt")
    }

    async fn ensure_account(
        &self,
        dir: &AcmeDirectory,
        ctx: &mut OrderCtx<'_>,
    ) -> Result<String, OrderError> {
        let mut guard = self.account_kid.lock().await;
        if let Some(kid) = guard.as_ref() {
            return Ok(kid.clone());
        }

        #[derive(Serialize)]
        struct NewAccountReq {
            #[serde(rename = "termsOfServiceAgreed")]
            terms_of_service_agreed: bool,
            #[serde(skip_serializing_if = "Vec::is_empty")]
            contact: Vec<String>,
        }

        let trimmed_email = self.email.trim();
        let contact = if trimmed_email.is_empty() {
            Vec::new()
        } else if trimmed_email
            .get(..7)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("mailto:"))
        {
            vec![format!("mailto:{}", &trimmed_email[7..])]
        } else {
            vec![format!("mailto:{trimmed_email}")]
        };
        let payload = serde_json::to_vec(&NewAccountReq {
            terms_of_service_agreed: true,
            contact,
        })
        .map_err(|e| AcmeError::Protocol(format!("serialize newAccount: {e}")))?;

        let resp = self
            .post_jws(
                dir,
                &dir.new_account,
                None,
                Some(&payload),
                Some("application/json"),
                ctx,
            )
            .await?;
        if resp.status != StatusCode::OK && resp.status != StatusCode::CREATED {
            return Err(problem_order_error("newAccount", &resp));
        }
        let kid = header_str(&resp.headers, LOCATION)
            .ok_or_else(|| AcmeError::Protocol("newAccount response missing Location".to_owned()))?
            .to_owned();
        self.directory_origin.validate_endpoint(&kid)?;
        *guard = Some(kid.clone());
        Ok(kid)
    }

    async fn order_certificate(
        &self,
        host: &str,
        resolver: &AcmeCertResolver,
        shutdown: &mut watch::Receiver<bool>,
    ) -> Result<(Zeroizing<Vec<u8>>, CachedCert), OrderError> {
        let mut ctx = OrderCtx {
            deadline: Instant::now() + self.options.order_timeout,
            shutdown,
        };
        match tokio::time::timeout(
            self.options.order_timeout,
            self.order_certificate_inner(host, resolver, &mut ctx),
        )
        .await
        {
            Ok(res) => res,
            Err(_) => Err(AcmeError::Timeout(format!(
                "ACME order for {host} timed out after {:?}",
                self.options.order_timeout
            ))
            .into()),
        }
    }

    async fn order_certificate_inner(
        &self,
        host: &str,
        resolver: &AcmeCertResolver,
        ctx: &mut OrderCtx<'_>,
    ) -> Result<(Zeroizing<Vec<u8>>, CachedCert), OrderError> {
        let norm_host =
            normalize_host(host).ok_or_else(|| AcmeError::InvalidHost(host.to_owned()))?;
        let dir = self.get_directory(ctx).await?;
        let kid = self.ensure_account(&dir, ctx).await?;

        #[derive(Serialize)]
        struct NewOrderReq<'a> {
            identifiers: [AcmeIdentifierRef<'a>; 1],
        }
        #[derive(Serialize)]
        struct AcmeIdentifierRef<'a> {
            #[serde(rename = "type")]
            kind: &'static str,
            value: &'a str,
        }

        let order_payload = serde_json::to_vec(&NewOrderReq {
            identifiers: [AcmeIdentifierRef {
                kind: "dns",
                value: &norm_host,
            }],
        })
        .map_err(|e| AcmeError::Protocol(format!("serialize newOrder: {e}")))?;

        let order_resp = self
            .post_jws(
                &dir,
                &dir.new_order,
                Some(&kid),
                Some(&order_payload),
                Some("application/json"),
                ctx,
            )
            .await?;
        if order_resp.status != StatusCode::CREATED && order_resp.status != StatusCode::OK {
            return Err(problem_order_error("newOrder", &order_resp));
        }
        let order_url = header_str(&order_resp.headers, LOCATION).map(str::to_owned);
        if let Some(ref u) = order_url {
            self.directory_origin.validate_endpoint(u)?;
        }
        let mut order: AcmeOrder = serde_json::from_slice(&order_resp.body)
            .map_err(|e| AcmeError::Protocol(format!("parse newOrder response: {e}")))?;
        if order.authorizations.len() > MAX_ORDER_AUTHORIZATIONS {
            return Err(AcmeError::Protocol(format!(
                "ACME order returned too many authorizations ({} > {MAX_ORDER_AUTHORIZATIONS})",
                order.authorizations.len()
            ))
            .into());
        }
        if !order.finalize.is_empty() {
            self.directory_origin.validate_endpoint(&order.finalize)?;
        }

        for authz_url in &order.authorizations {
            self.directory_origin.validate_endpoint(authz_url)?;
            let authz_resp = self
                .post_jws(
                    &dir,
                    authz_url,
                    Some(&kid),
                    None,
                    Some("application/json"),
                    ctx,
                )
                .await?;
            if !authz_resp.status.is_success() {
                return Err(problem_order_error("authorization fetch", &authz_resp));
            }
            let authz: AcmeAuthorization = serde_json::from_slice(&authz_resp.body)
                .map_err(|e| AcmeError::Protocol(format!("parse authorization: {e}")))?;

            if authz.status == "valid" {
                continue;
            }
            if authz.status != "pending" {
                return Err(AcmeError::Protocol(format!(
                    "authorization for {norm_host} in unexpected status {:?}",
                    authz.status
                ))
                .into());
            }

            let challenge = authz
                .challenges
                .iter()
                .find(|c| c.kind == "tls-alpn-01")
                .ok_or_else(|| {
                    AcmeError::Protocol(format!(
                        "ACME authorization for {norm_host} offers no tls-alpn-01 challenge"
                    ))
                })?;
            self.directory_origin.validate_endpoint(&challenge.url)?;
            validate_challenge_token(&challenge.token)?;

            let key_auth = format!("{}.{}", challenge.token, self.account_key.thumbprint);
            let sum = digest(&SHA256, key_auth.as_bytes());
            let mut sha_arr = [0u8; 32];
            sha_arr.copy_from_slice(sum.as_ref());
            let challenge_cert = build_tls_alpn_01_cert(&norm_host, &sha_arr)?;

            // RAII guard lives inside the timed future so cancellation always removes the cert.
            let _guard = resolver.install_challenge(&norm_host, challenge_cert);

            let trig_resp = self
                .post_jws(
                    &dir,
                    &challenge.url,
                    Some(&kid),
                    Some(b"{}"),
                    Some("application/json"),
                    ctx,
                )
                .await?;
            if !trig_resp.status.is_success() {
                return Err(problem_order_error("tls-alpn-01 trigger", &trig_resp));
            }

            if parse_retry_after_header(&trig_resp.headers).is_some() {
                sleep_for_retry(
                    &trig_resp.headers,
                    self.options.poll_interval,
                    ctx,
                    "authorization validation",
                )
                .await?;
            }

            let mut authz_valid = false;
            for _ in 0..MAX_POLL_ATTEMPTS {
                let poll = self
                    .post_jws(
                        &dir,
                        authz_url,
                        Some(&kid),
                        None,
                        Some("application/json"),
                        ctx,
                    )
                    .await?;
                if !poll.status.is_success() {
                    return Err(problem_order_error("authorization poll", &poll));
                }
                let updated: AcmeAuthorization = serde_json::from_slice(&poll.body)
                    .map_err(|e| AcmeError::Protocol(format!("parse authorization poll: {e}")))?;
                match updated.status.as_str() {
                    "valid" => {
                        authz_valid = true;
                        break;
                    }
                    "pending" => {}
                    other => {
                        let chall_status = updated
                            .challenges
                            .iter()
                            .find(|c| c.kind == "tls-alpn-01")
                            .map(|c| c.status.as_str())
                            .unwrap_or("unknown");
                        return Err(AcmeError::Protocol(format!(
                            "authorization for {norm_host} failed with status {other:?} (tls-alpn-01: {chall_status:?})"
                        ))
                        .into());
                    }
                }
                sleep_for_retry(
                    &poll.headers,
                    self.options.poll_interval,
                    ctx,
                    "authorization validation",
                )
                .await?;
            }
            if !authz_valid {
                return Err(AcmeError::Timeout(format!(
                    "authorization for {norm_host} did not validate within {MAX_POLL_ATTEMPTS} polls"
                ))
                .into());
            }
        }

        // Wait until the order reaches ready (or valid).
        let mut last_order_headers = HeaderMap::new();
        if order.status != "ready" && order.status != "valid" {
            let poll_url = order_url.as_deref().ok_or_else(|| {
                AcmeError::Protocol("order is not ready and has no Location URL".to_owned())
            })?;
            let mut order_ready = false;
            for _ in 0..MAX_POLL_ATTEMPTS {
                let poll = self
                    .post_jws(
                        &dir,
                        poll_url,
                        Some(&kid),
                        None,
                        Some("application/json"),
                        ctx,
                    )
                    .await?;
                if !poll.status.is_success() {
                    return Err(problem_order_error("order poll", &poll));
                }
                order = serde_json::from_slice(&poll.body)
                    .map_err(|e| AcmeError::Protocol(format!("parse order poll: {e}")))?;
                last_order_headers = poll.headers;
                match order.status.as_str() {
                    "ready" | "valid" => {
                        order_ready = true;
                        break;
                    }
                    "pending" => {}
                    other => {
                        return Err(AcmeError::Protocol(format!(
                            "order for {norm_host} entered unexpected status {other:?}"
                        ))
                        .into());
                    }
                }
                sleep_for_retry(
                    &last_order_headers,
                    self.options.poll_interval,
                    ctx,
                    "order ready",
                )
                .await?;
            }
            if !order_ready {
                return Err(AcmeError::Timeout(format!(
                    "order for {norm_host} did not become ready within {MAX_POLL_ATTEMPTS} polls"
                ))
                .into());
            }
        }

        // Generate fresh leaf ECDSA P-256 keypair and CSR with empty Subject DN.
        let leaf_key = RcgenKeyPair::generate_for(&PKCS_ECDSA_P256_SHA256)
            .map_err(|e| AcmeError::Crypto(format!("generate leaf key: {e}")))?;

        let mut post_finalize_headers = last_order_headers;
        if order.status == "ready" {
            self.directory_origin.validate_endpoint(&order.finalize)?;
            let mut csr_params = CertificateParams::default();
            csr_params.distinguished_name = DistinguishedName::new();
            csr_params.subject_alt_names =
                vec![SanType::DnsName(norm_host.as_str().try_into().map_err(
                    |e| AcmeError::Crypto(format!("CSR DNS SAN: {e}")),
                )?)];
            let csr = csr_params
                .serialize_request(&leaf_key)
                .map_err(|e| AcmeError::Crypto(format!("serialize CSR: {e}")))?;

            #[derive(Serialize)]
            struct FinalizeReq {
                csr: String,
            }
            let finalize_payload = serde_json::to_vec(&FinalizeReq {
                csr: URL_SAFE_NO_PAD.encode(csr.der().as_ref()),
            })
            .map_err(|e| AcmeError::Protocol(format!("serialize finalize: {e}")))?;

            let fin_resp = self
                .post_jws(
                    &dir,
                    &order.finalize,
                    Some(&kid),
                    Some(&finalize_payload),
                    Some("application/json"),
                    ctx,
                )
                .await?;
            if !fin_resp.status.is_success() {
                return Err(problem_order_error("order finalize", &fin_resp));
            }
            order = serde_json::from_slice(&fin_resp.body)
                .map_err(|e| AcmeError::Protocol(format!("parse finalize response: {e}")))?;
            post_finalize_headers = fin_resp.headers;
        } else if order.status != "valid" {
            return Err(AcmeError::Protocol(format!(
                "order for {norm_host} must be ready or valid before finalization, got {:?}",
                order.status
            ))
            .into());
        }

        let mut finalize_polls = 0usize;
        while order.status != "valid" || order.certificate.is_none() {
            if !matches!(order.status.as_str(), "processing" | "ready" | "valid") {
                return Err(AcmeError::Protocol(format!(
                    "finalized order for {norm_host} in unexpected status {:?}",
                    order.status
                ))
                .into());
            }
            if finalize_polls >= MAX_POLL_ATTEMPTS {
                return Err(AcmeError::Timeout(format!(
                    "finalized order for {norm_host} did not issue certificate within {MAX_POLL_ATTEMPTS} polls"
                ))
                .into());
            }
            finalize_polls += 1;
            let poll_url = order_url.as_deref().ok_or_else(|| {
                AcmeError::Protocol("order processing without Location URL".to_owned())
            })?;
            sleep_for_retry(
                &post_finalize_headers,
                self.options.poll_interval,
                ctx,
                "order finalization",
            )
            .await?;
            let poll = self
                .post_jws(
                    &dir,
                    poll_url,
                    Some(&kid),
                    None,
                    Some("application/json"),
                    ctx,
                )
                .await?;
            if !poll.status.is_success() {
                return Err(problem_order_error("finalized order poll", &poll));
            }
            order = serde_json::from_slice(&poll.body)
                .map_err(|e| AcmeError::Protocol(format!("parse finalized order poll: {e}")))?;
            post_finalize_headers = poll.headers;
        }

        let cert_url = order
            .certificate
            .as_deref()
            .ok_or_else(|| AcmeError::Protocol("valid order missing certificate URL".to_owned()))?;
        self.directory_origin.validate_endpoint(cert_url)?;

        let cert_resp = self
            .post_jws(
                &dir,
                cert_url,
                Some(&kid),
                None,
                Some("application/pem-certificate-chain"),
                ctx,
            )
            .await?;
        if !cert_resp.status.is_success() {
            return Err(problem_order_error("certificate download", &cert_resp));
        }

        let key_pem_block = pem::Pem::new("PRIVATE KEY", leaf_key.serialized_der().to_vec());
        let key_pem = Zeroizing::new(pem::encode(&key_pem_block));
        let mut key_pem_contents = key_pem_block.into_contents();
        key_pem_contents.zeroize();

        let mut bundle =
            Zeroizing::new(Vec::with_capacity(key_pem.len() + cert_resp.body.len() + 2));
        bundle.extend_from_slice(key_pem.as_bytes());
        if !bundle.ends_with(b"\n") {
            bundle.push(b'\n');
        }
        bundle.extend_from_slice(&cert_resp.body);

        let verified = parse_and_verify_cert_bundle(&bundle, Some(&norm_host))?;
        Ok((bundle, verified))
    }
}

fn validate_https_url(raw: &str) -> Result<Url, AcmeError> {
    let parsed =
        Url::parse(raw).map_err(|e| AcmeError::Http(format!("invalid URL {raw:?}: {e}")))?;
    if parsed.scheme() != "https" {
        return Err(AcmeError::Http(format!(
            "ACME URL must use https scheme: {raw:?}"
        )));
    }
    if parsed.host_str().is_none() {
        return Err(AcmeError::Http(format!("ACME URL missing host: {raw:?}")));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(AcmeError::Http(format!(
            "ACME URL must not contain userinfo: {raw:?}"
        )));
    }
    if parsed.fragment().is_some() {
        return Err(AcmeError::Http(format!(
            "ACME URL must not contain fragment: {raw:?}"
        )));
    }
    Ok(parsed)
}

fn is_non_public_ipv4(ip: Ipv4Addr) -> bool {
    let octets = ip.octets();
    ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_unspecified()
        || ip.is_broadcast()
        || ip.is_multicast()
        || ip.is_documentation()
        || (octets[0] == 100 && (octets[1] & 0b1100_0000) == 64)
}

fn is_non_public_ipv6(ip: Ipv6Addr) -> bool {
    let segs = ip.segments();
    ip.is_loopback()
        || ip.is_unspecified()
        || ip.is_multicast()
        || (segs[0] & 0xfe00) == 0xfc00
        || (segs[0] & 0xffc0) == 0xfe80
        || ip.to_ipv4_mapped().is_some_and(is_non_public_ipv4)
}

fn is_non_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_non_public_ipv4(v4),
        IpAddr::V6(v6) => is_non_public_ipv6(v6),
    }
}

fn registrable_domain(host: &str) -> Option<String> {
    let trimmed = host.strip_suffix('.').unwrap_or(host);
    let mut parts = trimmed.rsplit('.');
    let tld = parts.next()?;
    let sld = parts.next()?;
    if tld.is_empty() || sld.is_empty() {
        return None;
    }
    Some(format!("{sld}.{tld}"))
}

fn validate_challenge_token(token: &str) -> Result<(), AcmeError> {
    if token.is_empty()
        || token.len() > 256
        || !token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(AcmeError::Protocol(format!(
            "invalid ACME challenge token {token:?}"
        )));
    }
    Ok(())
}

fn header_str(headers: &HeaderMap, name: http::header::HeaderName) -> Option<&str> {
    headers
        .get(name)
        .and_then(|v: &HeaderValue| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn extract_replay_nonce(headers: &HeaderMap) -> Option<String> {
    headers
        .get("replay-nonce")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

/// Parses an RFC 7231 / RFC 9110 IMF-fixdate (e.g. `Sun, 06 Nov 1994 08:49:37 GMT`).
fn parse_http_date(raw: &str) -> Option<OffsetDateTime> {
    let parts: Vec<&str> = raw.split_ascii_whitespace().collect();
    if parts.len() != 6 || !parts[5].eq_ignore_ascii_case("GMT") {
        return None;
    }
    let dow = parts[0].strip_suffix(',')?;
    if !matches!(dow, "Mon" | "Tue" | "Wed" | "Thu" | "Fri" | "Sat" | "Sun") {
        return None;
    }
    if parts[1].len() != 2 || parts[3].len() != 4 {
        return None;
    }
    let day: u8 = parts[1].parse().ok()?;
    let month = match parts[2] {
        "Jan" => Month::January,
        "Feb" => Month::February,
        "Mar" => Month::March,
        "Apr" => Month::April,
        "May" => Month::May,
        "Jun" => Month::June,
        "Jul" => Month::July,
        "Aug" => Month::August,
        "Sep" => Month::September,
        "Oct" => Month::October,
        "Nov" => Month::November,
        "Dec" => Month::December,
        _ => return None,
    };
    let year: i32 = parts[3].parse().ok()?;
    let mut hms = parts[4].split(':');
    let h_str = hms.next()?;
    let m_str = hms.next()?;
    let s_str = hms.next()?;
    if hms.next().is_some() || h_str.len() != 2 || m_str.len() != 2 || s_str.len() != 2 {
        return None;
    }
    let date = Date::from_calendar_date(year, month, day).ok()?;
    let time = Time::from_hms(
        h_str.parse().ok()?,
        m_str.parse().ok()?,
        s_str.parse().ok()?,
    )
    .ok()?;
    Some(PrimitiveDateTime::new(date, time).assume_utc())
}

fn parse_retry_after_header_at(headers: &HeaderMap, now: OffsetDateTime) -> Option<Duration> {
    let raw = header_str(headers, RETRY_AFTER)?;
    if let Ok(secs) = raw.parse::<u64>() {
        return Some(Duration::from_secs(secs.min(MAX_RETRY_AFTER_SECS)));
    }
    let target = parse_http_date(raw)?;
    if target <= now {
        return Some(Duration::ZERO);
    }
    let delta = target - now;
    let secs = u64::try_from(delta.whole_seconds())
        .unwrap_or(MAX_RETRY_AFTER_SECS)
        .min(MAX_RETRY_AFTER_SECS);
    Some(Duration::from_secs(secs))
}

fn parse_retry_after_header(headers: &HeaderMap) -> Option<Duration> {
    parse_retry_after_header_at(headers, OffsetDateTime::now_utc())
}

fn retry_delay(headers: &HeaderMap, base_floor: Duration) -> Duration {
    let local_floor = base_floor.max(Duration::from_millis(10));
    if let Some(requested) = parse_retry_after_header(headers) {
        return requested.max(local_floor);
    }
    local_floor.min(MAX_POLL_WAIT.max(local_floor))
}

fn format_problem_error(op: &str, resp: &AcmeHttpResponse) -> AcmeError {
    if let Ok(problem) = serde_json::from_slice::<AcmeProblem>(&resp.body)
        && (!problem.problem_type.is_empty() || !problem.detail.is_empty())
    {
        return AcmeError::Protocol(format!(
            "{op} failed (HTTP {}): {} {}",
            resp.status, problem.problem_type, problem.detail
        ));
    }
    AcmeError::Protocol(format!("{op} failed (HTTP {})", resp.status))
}

fn problem_order_error(op: &str, resp: &AcmeHttpResponse) -> OrderError {
    OrderError {
        error: format_problem_error(op, resp),
        retry_after: parse_retry_after_header(&resp.headers),
    }
}

async fn wait_shutdown(shutdown: &mut watch::Receiver<bool>) {
    if *shutdown.borrow() {
        return;
    }
    let _ = shutdown.wait_for(|&s| s).await;
}

async fn sleep_for_retry(
    headers: &HeaderMap,
    base_floor: Duration,
    ctx: &mut OrderCtx<'_>,
    stage: &str,
) -> Result<(), AcmeError> {
    let now = Instant::now();
    if now >= ctx.deadline {
        return Err(AcmeError::Timeout(format!(
            "ACME order timed out during {stage}"
        )));
    }
    let remaining = ctx.deadline.saturating_duration_since(now);
    if let Some(requested) = parse_retry_after_header(headers)
        && requested > remaining
    {
        return Err(AcmeError::Timeout(format!(
            "ACME Retry-After ({}s) exceeds remaining order timeout during {stage}",
            requested.as_secs()
        )));
    }
    let delay = retry_delay(headers, base_floor);
    if delay > remaining {
        return Err(AcmeError::Timeout(format!(
            "ACME poll delay exceeds remaining order timeout during {stage}"
        )));
    }
    tokio::select! {
        biased;
        _ = wait_shutdown(ctx.shutdown) => Err(AcmeError::Cancelled),
        () = tokio::time::sleep(delay) => Ok(()),
    }
}

#[derive(Clone)]
enum FlightState {
    InProgress,
    Done(Result<(), String>),
}

struct FlightEntry {
    rx: watch::Receiver<FlightState>,
}

struct InflightTaskTracker {
    active: AtomicUsize,
    zero_notify: Notify,
}

impl InflightTaskTracker {
    fn new() -> Self {
        Self {
            active: AtomicUsize::new(0),
            zero_notify: Notify::new(),
        }
    }

    fn increment(&self) {
        self.active.fetch_add(1, Ordering::AcqRel);
    }

    fn decrement(&self) {
        if self.active.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.zero_notify.notify_waiters();
        }
    }

    async fn wait_idle(&self) {
        loop {
            let notified = self.zero_notify.notified();
            if self.active.load(Ordering::Acquire) == 0 {
                return;
            }
            notified.await;
        }
    }
}

/// Manages ACME v2 certificate acquisition, on-disk caching, singleflight
/// deduplication, TLS-ALPN-01 challenge serving, and background renewal.
pub struct AcmeManager {
    whitelist: HostWhitelist,
    cache: Arc<DirCache>,
    resolver: Arc<AcmeCertResolver>,
    client: Arc<AcmeClient>,
    inflight: Arc<Mutex<HashMap<String, Arc<FlightEntry>>>>,
    backoff: Arc<Mutex<HashMap<String, (Instant, u32)>>>,
    task_tracker: Arc<InflightTaskTracker>,
    renewal_notify: Arc<Notify>,
    options: AcmeOptions,
}

impl fmt::Debug for AcmeManager {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AcmeManager")
            .field("whitelist", &self.whitelist)
            .field("cache", &self.cache)
            .finish()
    }
}

impl AcmeManager {
    /// Creates an ACME manager, opens its confined `DirCache`, loads or creates
    /// the ECDSA P-256 account key, and preloads any valid cached leaf
    /// certificates from disk.
    pub fn new(
        hosts: Vec<String>,
        cache_dir: &Path,
        email: String,
        options: AcmeOptions,
    ) -> Result<Self, AcmeError> {
        let whitelist = HostWhitelist::new(hosts)?;
        let cache = Arc::new(DirCache::open(cache_dir)?);
        let account_key = Arc::new(AccountKey::load_or_create(&cache)?);
        let renewal_notify = Arc::new(Notify::new());
        let resolver = Arc::new(AcmeCertResolver::new(
            whitelist.clone(),
            Arc::clone(&renewal_notify),
        ));

        for host in whitelist.hosts() {
            match cache.get(&host) {
                Ok(Some(bytes)) => match parse_and_verify_cert_bundle(&bytes, Some(&host)) {
                    Ok(cert) => {
                        let now = OffsetDateTime::now_utc();
                        if is_cert_valid_at(cert.not_before, cert.not_after, now) {
                            resolver.set_cert(&host, cert);
                        } else {
                            tracing::info!(host = %host, "cached ACME certificate is outside validity interval; will renew");
                        }
                    }
                    Err(err) => {
                        tracing::warn!(host = %host, error = %err, "ignoring invalid cached ACME certificate");
                    }
                },
                Ok(None) => {}
                Err(err) => {
                    tracing::warn!(host = %host, error = %err, "failed to read cached ACME certificate");
                }
            }
        }

        let client = Arc::new(AcmeClient::new(options.clone(), email, account_key)?);

        Ok(Self {
            whitelist,
            cache,
            resolver,
            client,
            inflight: Arc::new(Mutex::new(HashMap::new())),
            backoff: Arc::new(Mutex::new(HashMap::new())),
            task_tracker: Arc::new(InflightTaskTracker::new()),
            renewal_notify,
            options,
        })
    }

    /// Builds the rustls [`ServerConfig`] for HTTP/HTTPS traffic using
    /// `noxa_tlscert::provider()`, TLS 1.2 + TLS 1.3, production-only leaf
    /// certificate resolution, and ALPN protocols `["h2", "http/1.1"]`.
    pub fn http_tls_config(&self) -> Result<Arc<ServerConfig>, AcmeError> {
        let mut cfg = ServerConfig::builder_with_provider(Arc::new(noxa_tlscert::provider()))
            .with_protocol_versions(&[&rustls::version::TLS13, &rustls::version::TLS12])
            .map_err(|e| AcmeError::Crypto(format!("configure ACME HTTP TLS server: {e}")))?
            .with_no_client_auth()
            .with_cert_resolver(Arc::new(HttpCertResolver(Arc::clone(&self.resolver))));
        cfg.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
        Ok(Arc::new(cfg))
    }

    /// Builds the rustls [`ServerConfig`] strictly for RFC 8737 `acme-tls/1`
    /// validation handshakes: serves only active challenge certificates and
    /// advertises only `["acme-tls/1"]`.
    pub fn challenge_tls_config(&self) -> Result<Arc<ServerConfig>, AcmeError> {
        let mut cfg = ServerConfig::builder_with_provider(Arc::new(noxa_tlscert::provider()))
            .with_protocol_versions(&[&rustls::version::TLS13, &rustls::version::TLS12])
            .map_err(|e| AcmeError::Crypto(format!("configure ACME challenge TLS server: {e}")))?
            .with_no_client_auth()
            .with_cert_resolver(Arc::new(ChallengeCertResolver(Arc::clone(&self.resolver))));
        cfg.alpn_protocols = vec![ACME_TLS_ALPN.to_vec()];
        Ok(Arc::new(cfg))
    }

    /// Waits for all spawned in-flight singleflight ACME tasks to unwind and
    /// clean up ephemeral challenge / temp state.
    pub async fn shutdown(&self) {
        self.task_tracker.wait_idle().await;
    }

    /// Exposes the underlying [`AcmeCertResolver`] (for tests & inspection).
    #[must_use]
    pub fn resolver(&self) -> Arc<AcmeCertResolver> {
        Arc::clone(&self.resolver)
    }

    /// Ensures a valid certificate for `raw_sni` is loaded in memory, serving
    /// from cache when valid or joining a deduplicated singleflight ACME order
    /// when missing or expired.
    pub async fn ensure_cert_for_host(
        self: &Arc<Self>,
        raw_sni: &str,
        shutdown: watch::Receiver<bool>,
    ) -> Result<(), AcmeError> {
        let host = self.whitelist.check(raw_sni)?;
        let now = OffsetDateTime::now_utc();
        if let Some(cert) = self.resolver.get_cert(&host)
            && is_cert_valid_at(cert.not_before, cert.not_after, now)
        {
            if needs_renewal(cert.not_before, cert.not_after, now) {
                self.renewal_notify.notify_one();
            }
            return Ok(());
        }
        self.acquire_singleflight(&host, shutdown, true).await
    }

    async fn acquire_singleflight(
        self: &Arc<Self>,
        host: &str,
        mut shutdown: watch::Receiver<bool>,
        skip_if_valid: bool,
    ) -> Result<(), AcmeError> {
        if *shutdown.borrow() {
            return Err(AcmeError::Cancelled);
        }
        let mut rx = {
            let mut map = self.inflight.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(existing) = map.get(host) {
                existing.rx.clone()
            } else {
                if skip_if_valid
                    && let Some(cert) = self.resolver.get_cert(host)
                    && is_cert_valid_at(cert.not_before, cert.not_after, OffsetDateTime::now_utc())
                {
                    return Ok(());
                }
                {
                    let bo = self.backoff.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(&(until, _)) = bo.get(host) {
                        let now = Instant::now();
                        if now < until {
                            let remaining = until.saturating_duration_since(now);
                            return Err(AcmeError::Protocol(format!(
                                "ACME order for {host} is in failure backoff for {}ms",
                                remaining.as_millis()
                            )));
                        }
                    }
                }

                let (tx, rx) = watch::channel(FlightState::InProgress);
                let entry = Arc::new(FlightEntry { rx: rx.clone() });
                map.insert(host.to_owned(), Arc::clone(&entry));

                self.task_tracker.increment();
                let mgr = Arc::clone(self);
                let host_owned = host.to_owned();
                let mut task_shutdown = shutdown.clone();
                tokio::spawn(async move {
                    struct FlightGuard {
                        inflight: Arc<Mutex<HashMap<String, Arc<FlightEntry>>>>,
                        host: String,
                        entry: Arc<FlightEntry>,
                        tx: Option<watch::Sender<FlightState>>,
                        tracker: Arc<InflightTaskTracker>,
                    }
                    impl FlightGuard {
                        fn finish(mut self, res: Result<(), String>) {
                            self.remove_entry();
                            if let Some(tx) = self.tx.take() {
                                let _ = tx.send(FlightState::Done(res));
                            }
                        }

                        fn remove_entry(&self) {
                            let mut map = self.inflight.lock().unwrap_or_else(|e| e.into_inner());
                            if map
                                .get(&self.host)
                                .is_some_and(|cur| Arc::ptr_eq(cur, &self.entry))
                            {
                                map.remove(&self.host);
                            }
                        }
                    }
                    impl Drop for FlightGuard {
                        fn drop(&mut self) {
                            self.remove_entry();
                            if let Some(tx) = self.tx.take() {
                                let _ = tx.send(FlightState::Done(Err(
                                    "ACME order task aborted".to_owned()
                                )));
                            }
                            self.tracker.decrement();
                        }
                    }

                    let guard = FlightGuard {
                        inflight: Arc::clone(&mgr.inflight),
                        host: host_owned.clone(),
                        entry,
                        tx: Some(tx),
                        tracker: Arc::clone(&mgr.task_tracker),
                    };

                    let res = match mgr
                        .client
                        .order_certificate(&host_owned, &mgr.resolver, &mut task_shutdown)
                        .await
                    {
                        Ok((bundle, cert)) => {
                            // Publish the verified cert before attempting cache persistence so a
                            // transient disk error never discards a valid issued certificate.
                            mgr.resolver.set_cert(&host_owned, cert);
                            mgr.backoff
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .remove(&host_owned);
                            let mgr_for_cache = Arc::clone(&mgr);
                            let host_for_cache = host_owned.clone();
                            let persist_res = tokio::task::spawn_blocking(move || {
                                mgr_for_cache.cache.put(&host_for_cache, &bundle)
                            })
                            .await;
                            match persist_res {
                                Ok(Ok(())) => {
                                    tracing::info!(host = %host_owned, "ACME TLS certificate issued and cached");
                                }
                                Ok(Err(err)) => {
                                    tracing::warn!(
                                        host = %host_owned,
                                        error = %err,
                                        "ACME TLS certificate issued and activated, but failed to persist to cache"
                                    );
                                }
                                Err(err) => {
                                    tracing::warn!(
                                        host = %host_owned,
                                        error = %err,
                                        "ACME TLS certificate issued and activated, but cache persistence task failed"
                                    );
                                }
                            }
                            Ok(())
                        }
                        Err(order_err) => {
                            if !matches!(order_err.error, AcmeError::Cancelled) {
                                let mut bo = mgr.backoff.lock().unwrap_or_else(|e| e.into_inner());
                                let failures =
                                    bo.get(&host_owned).map_or(0, |&(_, n)| n).saturating_add(1);
                                let shift = failures.saturating_sub(1).min(16);
                                let exp = INITIAL_FAILURE_BACKOFF.saturating_mul(1u32 << shift);
                                let base_delay = exp.min(mgr.options.renewal_retry_backoff);
                                let delay = order_err
                                    .retry_after
                                    .map_or(base_delay, |ra| ra.max(base_delay));
                                bo.insert(host_owned.clone(), (Instant::now() + delay, failures));
                            }
                            Err(order_err.error.to_string())
                        }
                    };

                    guard.finish(res);
                });

                rx
            }
        };

        tokio::select! {
            biased;
            _ = wait_shutdown(&mut shutdown) => Err(AcmeError::Cancelled),
            res = rx.wait_for(|state| !matches!(state, FlightState::InProgress)) => {
                match res {
                    Ok(guard) => match &*guard {
                        FlightState::Done(Ok(())) => Ok(()),
                        FlightState::Done(Err(msg)) => Err(AcmeError::Protocol(msg.clone())),
                        FlightState::InProgress => Err(AcmeError::Cancelled),
                    },
                    Err(_) => Err(AcmeError::Cancelled),
                }
            }
        }
    }

    /// Spawns the background renewal task, cancelling cleanly when `shutdown`
    /// transitions to `true`.
    pub fn spawn_renewal_loop(
        self: &Arc<Self>,
        mut shutdown: watch::Receiver<bool>,
    ) -> tokio::task::JoinHandle<()> {
        let mgr = Arc::clone(self);
        tokio::spawn(async move {
            loop {
                if *shutdown.borrow() {
                    break;
                }
                let mut had_error = false;
                for host in mgr.whitelist.hosts() {
                    if *shutdown.borrow() {
                        return;
                    }
                    let should_renew = mgr.resolver.get_cert(&host).is_some_and(|cert| {
                        needs_renewal(cert.not_before, cert.not_after, OffsetDateTime::now_utc())
                    });
                    if should_renew
                        && let Err(err) = mgr
                            .acquire_singleflight(&host, shutdown.clone(), false)
                            .await
                    {
                        if matches!(err, AcmeError::Cancelled) || *shutdown.borrow() {
                            return;
                        }
                        tracing::warn!(host = %host, error = %err, "ACME background certificate renewal failed");
                        had_error = true;
                    }
                }

                if had_error {
                    tokio::select! {
                        biased;
                        _ = wait_shutdown(&mut shutdown) => break,
                        () = tokio::time::sleep(mgr.options.renewal_retry_backoff) => {}
                    }
                } else {
                    tokio::select! {
                        biased;
                        _ = wait_shutdown(&mut shutdown) => break,
                        () = mgr.renewal_notify.notified() => {}
                        () = tokio::time::sleep(mgr.options.renewal_check_interval) => {}
                    }
                }
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_host_and_whitelist_policy() {
        assert_eq!(
            normalize_host("Chat.Example.TEST."),
            Some("chat.example.test".to_owned())
        );
        assert_eq!(
            normalize_host("sub-1.chat.example"),
            Some("sub-1.chat.example".to_owned())
        );
        for bad in [
            "",
            ".",
            "localhost",
            "127.0.0.1",
            "::1",
            "[::1]",
            "chat.example/etc/passwd",
            "chat.example\\foo",
            "../chat.example",
            "chat..example",
            "-bad.example",
            "bad-.example",
            "chat.example:443",
            "chat.example\0",
            " chat.example",
            "bücher.example",
            "example.123",
            "1.2.3.4.5",
        ] {
            assert_eq!(normalize_host(bad), None, "expected reject for {bad:?}");
        }

        let wl = HostWhitelist::new(["Chat.Example.Test."]).unwrap();
        assert_eq!(wl.check("chat.example.test").unwrap(), "chat.example.test");
        assert_eq!(wl.check("CHAT.EXAMPLE.TEST.").unwrap(), "chat.example.test");
        assert!(wl.check("evil.example.test").is_err());
        assert!(wl.check("").is_err());
        assert!(wl.check("127.0.0.1").is_err());
    }

    #[test]
    fn renewal_threshold_handles_standard_and_short_lived_certs() {
        let now = OffsetDateTime::now_utc();
        // 90-day cert: 30-day threshold.
        assert!(!needs_renewal(
            now - time::Duration::days(10),
            now + time::Duration::days(80),
            now
        ));
        assert!(needs_renewal(
            now - time::Duration::days(65),
            now + time::Duration::days(25),
            now
        ));
        // Short-lived 6-day cert: 1/3 lifetime = 2 days.
        assert!(!needs_renewal(
            now - time::Duration::days(1),
            now + time::Duration::days(5),
            now
        ));
        assert!(needs_renewal(
            now - time::Duration::days(5),
            now + time::Duration::days(1),
            now
        ));
        // Expired cert always needs renewal.
        assert!(needs_renewal(
            now - time::Duration::days(90),
            now - time::Duration::seconds(1),
            now
        ));
    }

    #[test]
    fn dir_cache_confinement_and_permissions() {
        let dir = std::env::temp_dir().join(format!("noxa-acme-cache-unit-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let cache = DirCache::open(&dir).unwrap();

        assert!(cache.get("../escape").is_err());
        assert!(cache.get("a/b").is_err());
        assert!(cache.put("a\\b", b"x").is_err());
        assert!(cache.put(".hidden", b"x").is_err());
        assert!(cache.put("127.0.0.1", b"x").is_err());

        cache.put("acme_account+key", b"secret-key").unwrap();
        assert_eq!(
            cache.get("acme_account+key").unwrap().unwrap().as_slice(),
            b"secret-key"
        );
        cache.put("chat.example.test", b"cert-bundle").unwrap();
        assert_eq!(
            cache.get("chat.example.test").unwrap().unwrap().as_slice(),
            b"cert-bundle"
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let key_mode = std::fs::metadata(dir.join("acme_account+key"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(key_mode, 0o600);
            let cert_mode = std::fs::metadata(dir.join("chat.example.test"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(cert_mode, 0o600);
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tls_alpn_01_cert_carries_critical_acme_identifier_extension() {
        let digest_bytes = [0xABu8; 32];
        let ck = build_tls_alpn_01_cert("chat.example.test", &digest_bytes).unwrap();
        let (_, parsed) = X509Certificate::from_der(ck.cert[0].as_ref()).unwrap();

        assert!(
            parsed.subject().iter_common_name().next().is_none(),
            "tls-alpn-01 challenge cert must not carry rcgen default CN"
        );
        assert!(build_tls_alpn_01_cert("127.0.0.1", &digest_bytes).is_err());

        let acme_ext = parsed
            .extensions()
            .iter()
            .find(|ext| ext.oid.to_id_string() == "1.3.6.1.5.5.7.1.31")
            .expect("missing id-pe-acmeIdentifier extension");
        assert!(acme_ext.critical, "id-pe-acmeIdentifier must be critical");
        let mut expected = vec![0x04, 0x20];
        expected.extend_from_slice(&digest_bytes);
        assert_eq!(acme_ext.value, expected.as_slice());

        let san = parsed
            .subject_alternative_name()
            .unwrap()
            .expect("missing SAN");
        assert_eq!(san.value.general_names.len(), 1);
        assert!(matches!(
            san.value.general_names[0],
            GeneralName::DNSName("chat.example.test")
        ));
    }

    #[test]
    fn retry_delay_handles_large_poll_interval_and_http_date_without_panic() {
        let mut headers = HeaderMap::new();
        headers.insert(RETRY_AFTER, HeaderValue::from_static("5"));
        // poll_interval (20s) > MAX_POLL_WAIT (10s) must never panic in clamp().
        assert_eq!(
            retry_delay(&headers, Duration::from_secs(20)),
            Duration::from_secs(20)
        );

        headers.insert(RETRY_AFTER, HeaderValue::from_static("60"));
        assert_eq!(
            retry_delay(&headers, Duration::from_secs(20)),
            Duration::from_secs(60)
        );
        assert_eq!(
            retry_delay(&headers, Duration::from_secs(1)),
            Duration::from_secs(60)
        );

        // RFC 7231 IMF-fixdate parsing: past date => 0s, future date => delta seconds.
        let now = PrimitiveDateTime::new(
            Date::from_calendar_date(2026, Month::May, 10).unwrap(),
            Time::from_hms(12, 0, 0).unwrap(),
        )
        .assume_utc();
        let mut past_headers = HeaderMap::new();
        past_headers.insert(
            RETRY_AFTER,
            HeaderValue::from_static("Sun, 10 May 2026 11:59:30 GMT"),
        );
        assert_eq!(
            parse_retry_after_header_at(&past_headers, now),
            Some(Duration::ZERO)
        );

        let mut future_headers = HeaderMap::new();
        future_headers.insert(
            RETRY_AFTER,
            HeaderValue::from_static("Sun, 10 May 2026 12:00:45 GMT"),
        );
        assert_eq!(
            parse_retry_after_header_at(&future_headers, now),
            Some(Duration::from_secs(45))
        );
    }

    #[test]
    fn account_key_and_cert_bundle_support_sec1_ec_private_key() {
        use aws_lc_rs::encoding::AsDer as _;

        let dir = std::env::temp_dir().join(format!(
            "noxa-acme-sec1-unit-{}-{}",
            std::process::id(),
            OffsetDateTime::now_utc().unix_timestamp_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let cache = DirCache::open(&dir).unwrap();

        let rng = SystemRandom::new();
        let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &rng).unwrap();
        let expected = AccountKey::from_pkcs8_der(pkcs8.as_ref()).unwrap();
        let sec1_der = expected.key_pair.private_key().as_der().unwrap();
        let sec1_pem = pem::encode(&pem::Pem::new("EC PRIVATE KEY", sec1_der.as_ref().to_vec()));
        cache
            .put(ACCOUNT_KEY_CACHE_NAME, sec1_pem.as_bytes())
            .unwrap();

        let loaded = AccountKey::load_or_create(&cache).unwrap();
        assert_eq!(loaded.jwk_x, expected.jwk_x);
        assert_eq!(loaded.jwk_y, expected.jwk_y);
        assert_eq!(loaded.thumbprint, expected.thumbprint);
        assert!(
            loaded
                .sign_jws(
                    "https://acme.example.test/order",
                    "nonce-1",
                    None,
                    Some(b"{}")
                )
                .is_ok()
        );

        // Also verify SEC1 leaf private key works in parse_and_verify_cert_bundle.
        let leaf_rcgen = RcgenKeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).unwrap();
        let leaf_ec = EcdsaKeyPair::from_pkcs8(
            &ECDSA_P256_SHA256_FIXED_SIGNING,
            leaf_rcgen.serialized_der(),
        )
        .unwrap();
        let leaf_sec1 = leaf_ec.private_key().as_der().unwrap();
        let mut params = CertificateParams::default();
        params.distinguished_name = DistinguishedName::new();
        params.subject_alt_names = vec![SanType::DnsName("chat.example.test".try_into().unwrap())];
        let now = OffsetDateTime::now_utc();
        params.not_before = now - time::Duration::hours(1);
        params.not_after = now + time::Duration::days(30);
        let cert = params.self_signed(&leaf_rcgen).unwrap();
        let bundle = format!(
            "{}{}",
            pem::encode(&pem::Pem::new(
                "EC PRIVATE KEY",
                leaf_sec1.as_ref().to_vec()
            )),
            pem::encode(&pem::Pem::new("CERTIFICATE", cert.der().as_ref().to_vec()))
        );
        assert!(parse_and_verify_cert_bundle(bundle.as_bytes(), Some("chat.example.test")).is_ok());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn future_not_before_cert_is_rejected_by_bundle_parser_and_manager_preload() {
        let dir = std::env::temp_dir().join(format!(
            "noxa-acme-future-unit-{}-{}",
            std::process::id(),
            OffsetDateTime::now_utc().unix_timestamp_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let cache = DirCache::open(&dir).unwrap();

        let leaf_key = RcgenKeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).unwrap();
        let mut params = CertificateParams::default();
        params.distinguished_name = DistinguishedName::new();
        params.subject_alt_names = vec![SanType::DnsName("chat.example.test".try_into().unwrap())];
        let now = OffsetDateTime::now_utc();
        params.not_before = now + time::Duration::days(2);
        params.not_after = now + time::Duration::days(90);
        let cert = params.self_signed(&leaf_key).unwrap();
        let bundle = format!(
            "{}{}",
            pem::encode(&pem::Pem::new(
                "PRIVATE KEY",
                leaf_key.serialized_der().to_vec()
            )),
            pem::encode(&pem::Pem::new("CERTIFICATE", cert.der().as_ref().to_vec()))
        );

        assert!(
            parse_and_verify_cert_bundle(bundle.as_bytes(), Some("chat.example.test")).is_err(),
            "future not_before certificate must be rejected"
        );

        cache.put("chat.example.test", bundle.as_bytes()).unwrap();
        let mgr = AcmeManager::new(
            vec!["chat.example.test".to_owned()],
            &dir,
            "ops@chat.example.test".to_owned(),
            AcmeOptions::default(),
        )
        .unwrap();
        assert!(
            mgr.resolver().get_cert("chat.example.test").is_none(),
            "manager preload must ignore not-yet-valid cached certificates"
        );
        assert_eq!(
            mgr.http_tls_config().unwrap().alpn_protocols,
            vec![b"h2".to_vec(), b"http/1.1".to_vec()]
        );
        assert_eq!(
            mgr.challenge_tls_config().unwrap().alpn_protocols,
            vec![ACME_TLS_ALPN.to_vec()]
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn acme_url_ssrf_validation_rejects_userinfo_fragments_and_foreign_or_private_hosts() {
        let dir_url = validate_https_url(LETS_ENCRYPT_PRODUCTION_DIRECTORY).unwrap();
        let origin = DirectoryOrigin::from_url(&dir_url).unwrap();
        assert!(
            origin
                .validate_endpoint("https://acme-v02.api.letsencrypt.org/acme/new-order")
                .is_ok()
        );
        assert!(
            origin
                .validate_endpoint("https://acme-staging-v02.api.letsencrypt.org/acme/new-nonce")
                .is_ok()
        );
        for bad in [
            "http://acme-v02.api.letsencrypt.org/acme/new-order",
            "https://user:pass@acme-v02.api.letsencrypt.org/acme/new-order",
            "https://acme-v02.api.letsencrypt.org/acme/new-order#frag",
            "https://acme-v02.api.letsencrypt.org:8443/acme/new-order",
            "https://evil.example.net/acme/new-order",
            "https://169.254.169.254/latest/meta-data/",
            "https://127.0.0.1/acme/new-order",
            "https://[::1]/acme/new-order",
            "https://localhost/acme/new-order",
        ] {
            assert!(
                origin.validate_endpoint(bad).is_err(),
                "expected reject for {bad:?}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn dir_cache_tightens_directory_mode_and_rejects_symlinks() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = std::env::temp_dir().join(format!(
            "noxa-acme-unix-unit-{}-{}",
            std::process::id(),
            OffsetDateTime::now_utc().unix_timestamp_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();

        let cache = DirCache::open(&dir).unwrap();
        let mode = std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);

        let target = dir.join("real-target");
        std::fs::write(&target, b"secret").unwrap();
        std::os::unix::fs::symlink(&target, dir.join("chat.example.test")).unwrap();
        assert!(cache.get("chat.example.test").is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
