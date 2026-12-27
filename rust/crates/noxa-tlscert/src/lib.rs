//! The self-signed TLS certificate of the noxa control channel, a port of
//! the Go package `internal/tlscert`.
//!
//! On first start a certificate is made (ECDSA P-256, valid 10 years, with
//! names for localhost and the server) and written to disk; on later starts
//! it is loaded, so the SHA-256 fingerprint that clients pin stays the same.
//!
//! The crypto provider is aws-lc-rs (ADR-012): [`provider`] is the one every
//! noxa TLS endpoint uses, with the key exchange groups of
//! [`curve_preferences`].
//!
//! Known differences from Go are listed in `rust/BRIDGE.md`.

use std::collections::HashSet;
use std::fmt;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::net::IpAddr;
use std::path::{Path, PathBuf};

use aws_lc_rs::encoding::AsDer;
use aws_lc_rs::signature::{ECDSA_P256_SHA256_ASN1_SIGNING, EcdsaKeyPair};
use rustls::crypto::{CryptoProvider, SupportedKxGroup, aws_lc_rs as provider_impl};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivateSec1KeyDer};
use sha2::{Digest, Sha256};
use time::{Duration, OffsetDateTime};
use x509_parser::prelude::{FromDer, X509Certificate};

mod pair;
mod pem;
mod strict;

pub use pair::PairError;

/// How long a certificate made here is valid: about 10 years.
const CERT_LIFETIME: Duration = Duration::days(10 * 365);

/// The largest private key file that is read.
const MAX_PRIVATE_KEY_BYTES: u64 = 1 << 20;

/// The key exchange groups of every noxa TLS endpoint, in order.
///
/// X25519MLKEM768 (hybrid post-quantum) comes first, so a TLS 1.3 peer
/// that has it negotiates a session that stays confidential against a
/// future quantum adversary recording traffic today. The classical groups
/// remain for peers without ML-KEM.
#[must_use]
pub fn curve_preferences() -> Vec<&'static dyn SupportedKxGroup> {
    use provider_impl::kx_group::{SECP256R1, X25519, X25519MLKEM768};
    vec![X25519MLKEM768, X25519, SECP256R1]
}

/// The crypto provider of every noxa TLS endpoint: aws-lc-rs with the
/// groups of [`curve_preferences`] and no others. rustls takes the groups
/// from its provider, so this is where Go's pinned list lives.
#[must_use]
pub fn provider() -> CryptoProvider {
    CryptoProvider {
        kx_groups: curve_preferences(),
        ..provider_impl::default_provider()
    }
}

/// A certificate chain, leaf first, and the private key of the leaf.
#[derive(Debug)]
pub struct Certificate {
    pub chain: Vec<CertificateDer<'static>>,
    pub key: PrivateKeyDer<'static>,
}

impl Certificate {
    /// The parsed leaf certificate. No I/O.
    pub fn leaf(&self) -> Result<X509Certificate<'_>, Error> {
        leaf(&self.chain)
    }

    /// When the leaf certificate expires. The clock is not read.
    pub fn not_after(&self) -> Result<OffsetDateTime, Error> {
        Ok(self.leaf()?.validity().not_after.to_datetime())
    }

    /// Whether the certificate has expired or expires at or before
    /// `deadline`. The boundary is inclusive, so a certificate exactly 30
    /// days from expiry shows in the operator's rotation warning.
    pub fn expires_by(&self, deadline: OffsetDateTime) -> Result<bool, Error> {
        Ok(self.not_after()? <= deadline)
    }

    /// The SHA-256 fingerprint of the leaf, as [`fingerprint_der`] writes
    /// it: the value clients pin.
    pub fn fingerprint(&self) -> Result<String, Error> {
        Ok(fingerprint_der(self.leaf()?.as_raw()))
    }
}

/// The leaf of a chain. Like Go, it wants the whole of the first entry to
/// be one certificate.
pub fn leaf<'a>(chain: &'a [CertificateDer<'_>]) -> Result<X509Certificate<'a>, Error> {
    let first = chain.first().ok_or(Error::NoChain)?;
    match X509Certificate::from_der(first) {
        Ok(([], leaf)) => {
            strict::check(first).map_err(Error::ParseLeaf)?;
            Ok(leaf)
        }
        Ok(_) => Err(Error::ParseLeaf("x509: trailing data".into())),
        Err(error) => Err(Error::ParseLeaf(format!("x509: {error}"))),
    }
}

/// The SHA-256 fingerprint of a DER-encoded certificate as lowercase hex
/// with colons between the bytes.
#[must_use]
pub fn fingerprint_der(der: &[u8]) -> String {
    let parts: Vec<String> = Sha256::digest(der)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    parts.join(":")
}

/// What [`ensure`] and the methods of [`Certificate`] refuse. The text is
/// Go's up to the colon; what follows is the text of the cause, which is
/// Go's only for [`PairError`] and [`KeyFileError`].
#[derive(Debug)]
pub enum Error {
    /// The two files are there and are not a certificate with its key.
    Pair(PairError),
    /// The key is there and the certificate is not.
    CertificateMissing(io::Error),
    /// The certificate is there and the key is not.
    KeyMissing(io::Error),
    /// The certificate file cannot be read.
    ReadCertificate(io::Error),
    /// The key file cannot be read or may not be used.
    ReadKey(KeyFileError),
    /// No certificate could be made.
    Generate(Box<dyn std::error::Error + Send + Sync>),
    /// The folder of the certificate cannot be made.
    CreateDir(io::Error),
    /// The folder of the key cannot be made.
    CreateKeyDir(io::Error),
    /// The key cannot be written.
    WriteKey(io::Error),
    /// The certificate cannot be written.
    WriteCertificate(io::Error),
    /// The chain is empty.
    NoChain,
    /// The first entry of the chain is not a certificate.
    ParseLeaf(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Pair(error) => write!(f, "loading TLS certificate: {error}"),
            Self::CertificateMissing(error) => write!(
                f,
                "TLS certificate is missing while private key exists: {error}"
            ),
            Self::KeyMissing(error) => write!(
                f,
                "TLS private key is missing while certificate exists: {error}"
            ),
            Self::ReadCertificate(error) => write!(f, "loading TLS certificate: {error}"),
            Self::ReadKey(error) => write!(f, "loading TLS private key: {error}"),
            Self::Generate(error) => write!(f, "generating TLS certificate: {error}"),
            Self::CreateDir(error) => write!(f, "creating TLS dir: {error}"),
            Self::CreateKeyDir(error) => write!(f, "creating TLS key dir: {error}"),
            Self::WriteKey(error) => write!(f, "writing private key: {error}"),
            Self::WriteCertificate(error) => write!(f, "writing certificate: {error}"),
            Self::NoChain => f.write_str("tlscert: certificate has no chain"),
            Self::ParseLeaf(error) => write!(f, "parsing leaf certificate: {error}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Pair(error) => Some(error),
            Self::ReadKey(error) => Some(error),
            Self::Generate(error) => Some(error.as_ref()),
            Self::CertificateMissing(error)
            | Self::KeyMissing(error)
            | Self::ReadCertificate(error)
            | Self::CreateDir(error)
            | Self::CreateKeyDir(error)
            | Self::WriteKey(error)
            | Self::WriteCertificate(error) => Some(error),
            Self::NoChain | Self::ParseLeaf(_) => None,
        }
    }
}

/// Why a private key file is not read.
#[derive(Debug)]
pub enum KeyFileError {
    Io(io::Error),
    /// A folder, a pipe or the like.
    NotRegular(PathBuf),
    /// The group or others may use the file; with its permission bits.
    TooPermissive(PathBuf, u32),
    /// More than 1 MiB.
    TooLarge(PathBuf),
}

impl fmt::Display for KeyFileError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let quoted =
            |path: &Path| noxa_gocompat_strconv::quote(path.as_os_str().as_encoded_bytes());
        match self {
            Self::Io(error) => error.fmt(f),
            Self::NotRegular(path) => {
                write!(f, "TLS private key {} is not a regular file", quoted(path))
            }
            Self::TooPermissive(path, mode) => write!(
                f,
                "TLS private key {} permissions {mode:o} are too permissive; remove group and other access",
                quoted(path)
            ),
            Self::TooLarge(path) => write!(
                f,
                "TLS private key {} exceeds {MAX_PRIVATE_KEY_BYTES} bytes",
                quoted(path)
            ),
        }
    }
}

impl std::error::Error for KeyFileError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            _ => None,
        }
    }
}

impl KeyFileError {
    fn is_missing(&self) -> bool {
        matches!(self, Self::Io(error) if error.kind() == io::ErrorKind::NotFound)
    }
}

/// Loads the certificate from `cert_file` and `key_file`, or makes a
/// self-signed one and writes it there when neither file exists. Without a
/// path the files are `cert.pem` and `key.pem` in `dir`. `hosts` become
/// names of a new certificate; localhost, 127.0.0.1 and ::1 always are. It
/// returns the certificate and its fingerprint.
///
/// A pair of which only one file exists is an operator's mistake and is
/// refused: only a pair that is absent as a whole is made anew.
pub fn ensure(
    dir: &Path,
    cert_file: Option<&Path>,
    key_file: Option<&Path>,
    hosts: &[&str],
) -> Result<(Certificate, String), Error> {
    let cert_file = cert_file.map_or_else(|| dir.join("cert.pem"), Path::to_path_buf);
    let key_file = key_file.map_or_else(|| dir.join("key.pem"), Path::to_path_buf);

    let missing = |error: &io::Error| error.kind() == io::ErrorKind::NotFound;
    match (fs::read(&cert_file), read_private_key_file(&key_file)) {
        (Ok(cert_pem), Ok(key_pem)) => {
            let cert = pair::key_pair(&cert_pem, &key_pem).map_err(Error::Pair)?;
            let fingerprint = cert.fingerprint()?;
            return Ok((cert, fingerprint));
        }
        (Err(error), Ok(_)) if missing(&error) => return Err(Error::CertificateMissing(error)),
        (Ok(_), Err(KeyFileError::Io(error))) if missing(&error) => {
            return Err(Error::KeyMissing(error));
        }
        (Err(error), Err(key_error)) if missing(&error) && key_error.is_missing() => {}
        (Err(error), _) => return Err(Error::ReadCertificate(error)),
        (_, Err(error)) => return Err(Error::ReadKey(error)),
    }

    let (cert_der, key_der) = generate(hosts).map_err(Error::Generate)?;
    create_dir_all(parent(&cert_file), 0o750).map_err(Error::CreateDir)?;
    write_pem(&cert_der, &key_der, &cert_file, &key_file)?;
    let cert = Certificate {
        chain: vec![CertificateDer::from(cert_der)],
        key: PrivateKeyDer::Sec1(PrivateSec1KeyDer::from(key_der)),
    };
    let fingerprint = cert.fingerprint()?;
    Ok((cert, fingerprint))
}

/// Reads an existing private key through one open file and checks it. It
/// never changes the permissions of a file the operator manages.
fn read_private_key_file(path: &Path) -> Result<Vec<u8>, KeyFileError> {
    let file = File::open(path).map_err(KeyFileError::Io)?;
    let metadata = file.metadata().map_err(KeyFileError::Io)?;
    if !metadata.is_file() {
        return Err(KeyFileError::NotRegular(path.to_path_buf()));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = metadata.permissions().mode() & 0o777;
        if mode & 0o077 != 0 {
            return Err(KeyFileError::TooPermissive(path.to_path_buf(), mode));
        }
    }
    let mut data = Vec::new();
    file.take(MAX_PRIVATE_KEY_BYTES + 1)
        .read_to_end(&mut data)
        .map_err(KeyFileError::Io)?;
    if data.len() as u64 > MAX_PRIVATE_KEY_BYTES {
        return Err(KeyFileError::TooLarge(path.to_path_buf()));
    }
    Ok(data)
}

/// An address as Go's `net.ParseIP` followed by `To4` reads it: an IPv4
/// address written as IPv6 (`::ffff:1.2.3.4`) is the IPv4 address.
fn parse_ip(host: &str) -> Option<IpAddr> {
    match host.parse().ok()? {
        IpAddr::V6(v6) => Some(v6.to_ipv4_mapped().map_or(IpAddr::V6(v6), IpAddr::V4)),
        v4 => Some(v4),
    }
}

/// Makes a self-signed ECDSA P-256 certificate, valid for
/// [`CERT_LIFETIME`], for localhost, the loopback addresses and `hosts`.
/// Returns the certificate and the key (SEC1), both DER.
fn generate(
    hosts: &[&str],
) -> Result<(Vec<u8>, Vec<u8>), Box<dyn std::error::Error + Send + Sync>> {
    use rcgen::string::PrintableString;
    use rcgen::{DnType, DnValue, SanType};

    let key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256)?;
    // 128 random bits, as Go's rand.Int below 2^128.
    let mut serial = [0u8; 16];
    provider_impl::default_provider()
        .secure_random
        .fill(&mut serial)
        .map_err(|_| "no random bytes for the serial number")?;

    let mut names = vec![SanType::DnsName("localhost".try_into()?)];
    let mut addresses = vec![
        IpAddr::from([127, 0, 0, 1]),
        IpAddr::from([0, 0, 0, 0, 0, 0, 0, 1]),
    ];
    let mut seen = HashSet::from(["localhost", "127.0.0.1", "::1"]);
    for &host in hosts {
        if host.is_empty() || !seen.insert(host) {
            continue;
        }
        match parse_ip(host) {
            Some(address) => addresses.push(address),
            None => names.push(SanType::DnsName(host.try_into()?)),
        }
    }
    names.extend(addresses.into_iter().map(SanType::IpAddress));

    let mut params = rcgen::CertificateParams::default();
    params.serial_number = Some(rcgen::SerialNumber::from_slice(&serial));
    // Go writes the organization before the common name, both as
    // PrintableString.
    let mut subject = rcgen::DistinguishedName::new();
    subject.push(
        DnType::OrganizationName,
        DnValue::PrintableString(PrintableString::try_from("noxa (self-signed)")?),
    );
    subject.push(
        DnType::CommonName,
        DnValue::PrintableString(PrintableString::try_from("noxa")?),
    );
    params.distinguished_name = subject;
    let now = OffsetDateTime::now_utc();
    params.not_before = now - Duration::HOUR;
    params.not_after = now + CERT_LIFETIME;
    params.key_usages = vec![rcgen::KeyUsagePurpose::DigitalSignature];
    params.extended_key_usages = vec![rcgen::ExtendedKeyUsagePurpose::ServerAuth];
    params.subject_alt_names = names;
    let cert = params.self_signed(&key)?;

    // rcgen has the key as PKCS#8 only; Go writes SEC1 ("EC PRIVATE KEY").
    let sec1 = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, key.serialized_der())
        .map_err(|error| format!("reading the new key: {error}"))?
        .private_key()
        .as_der()
        .map_err(|_| "writing the new key as SEC1")?;
    Ok((cert.der().to_vec(), sec1.as_ref().to_vec()))
}

/// `fs::create_dir_all` with Go's mode for the folders it makes.
fn create_dir_all(dir: &Path, mode: u32) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, mode);
    #[cfg(not(unix))]
    let _ = mode; // Windows has no POSIX modes; the folder inherits its ACL.
    builder.create(dir)
}

fn parent(path: &Path) -> &Path {
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    }
}

/// A staged file that is removed again unless it was renamed away.
struct Staged(PathBuf);

impl Drop for Staged {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

/// Writes `data` to a synced temporary file next to `path`.
fn stage(path: &Path, data: &[u8], mode: u32) -> io::Result<Staged> {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    loop {
        let mut random = [0u8; 8];
        provider_impl::default_provider()
            .secure_random
            .fill(&mut random)
            .map_err(|_| io::Error::other("no random bytes for a file name"))?;
        let temp = parent(path).join(format!(".{name}.tmp-{}", u64::from_le_bytes(random)));
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let mut file = match options.open(&temp) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        };
        let staged = Staged(temp);
        let written = (|| {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                file.set_permissions(fs::Permissions::from_mode(mode))?;
            }
            #[cfg(not(unix))]
            let _ = mode; // Windows has no POSIX modes; the file inherits its ACL.
            file.write_all(data)?;
            file.sync_all()
        })();
        // Closed before a failure removes it, as Go does: Windows cannot
        // remove a file that is open.
        drop(file);
        written?;
        return Ok(staged);
    }
}

/// Writes the certificate and the key as PEM. Both are staged in full
/// before either is put in place, and a failure while putting them in
/// place removes the half already there: [`ensure`] refuses a partial pair
/// forever, so an interrupted first run must leave nothing behind.
fn write_pem(
    cert_der: &[u8],
    key_der: &[u8],
    cert_file: &Path,
    key_file: &Path,
) -> Result<(), Error> {
    let cert_pem = pem::encode("CERTIFICATE", cert_der);
    let key_pem = pem::encode("EC PRIVATE KEY", key_der);
    create_dir_all(parent(key_file), 0o700).map_err(Error::CreateKeyDir)?;
    let key_temp = stage(key_file, &key_pem, 0o600).map_err(Error::WriteKey)?;
    // A certificate is public and may be read by everyone.
    let cert_temp = stage(cert_file, &cert_pem, 0o644).map_err(Error::WriteCertificate)?;
    fs::rename(&key_temp.0, key_file).map_err(Error::WriteKey)?;
    if let Err(error) = fs::rename(&cert_temp.0, cert_file) {
        let _ = fs::remove_file(key_file);
        return Err(Error::WriteCertificate(error));
    }
    #[cfg(unix)]
    for dir in [parent(key_file), parent(cert_file)] {
        if let Ok(dir) = File::open(dir) {
            let _ = dir.sync_all();
        }
    }
    Ok(())
}
