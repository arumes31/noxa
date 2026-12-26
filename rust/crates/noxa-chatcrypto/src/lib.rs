//! The key-encryption-key (KEK) ring that protects the per-scope chat keys at
//! rest. Port of `internal/chatcrypto`; the error texts match Go, except the
//! operating system's own wording inside a file error.
//!
//! Scope keys are persisted wrapped, and the KEK never lives in the database:
//! the threat this buys is precisely database read access (dumps, backups,
//! WAL, replicas, hosting access, SQL injection, log leakage). A dump alone
//! is therefore inert. It is not a defence against a compromised live
//! process.

use std::collections::BTreeMap;
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::hash::{BuildHasher, RandomState};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use base64::Engine as _;
use base64::engine::{
    DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig, general_purpose::STANDARD,
};
use crypto_secretbox::aead::{Aead, KeyInit};
use crypto_secretbox::{Nonce, XSalsa20Poly1305};
use noxa_gocompat_strings::trim_space;
use sha2::{Digest, Sha256};

const NONCE_LEN: usize = 24;

/// The exact size of a wrapped scope key: nonce\[24\] followed by
/// secretbox(key32, KEK).
pub const WRAPPED_LEN: usize = NONCE_LEN + 16 + 32;

/// Go's `bufio.MaxScanTokenSize`: a longer line fails the whole ring.
const MAX_LINE: usize = 64 * 1024;

const ENV_ORIGIN: &str = "NOXA_CHAT_MASTER_KEY";

/// What is wrong with one line of a ring.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LineError {
    KeyId,
    /// The only message an operator sees when a KEK is not 32 raw bytes.
    /// There is deliberately no passphrase mode: an unsalted, unstretched
    /// hash of operator-chosen text is dictionary-recoverable from exactly
    /// the database dump this crate exists to defend against.
    Material,
    Duplicate(u16),
}

#[derive(Debug)]
pub enum Error {
    NoSource,
    /// The key file could be read by other local accounts or is not a
    /// regular file. A key readable beside the dump would defeat the ring.
    UnsafeFile(String),
    /// `action` is "reading", "creating", "writing" or "syncing".
    File {
        action: &'static str,
        origin: String,
        source: io::Error,
    },
    CreateDirectory {
        dir: String,
        source: io::Error,
    },
    LineTooLong(String),
    Missing(String),
    Line {
        origin: String,
        line: usize,
        error: LineError,
    },
    NoKeys(String),
    UnknownKek(u16),
    WrappedLength(usize),
    Unwrap,
    /// The operating system gave no random numbers. `what` is "wrap nonce"
    /// or "chat master key".
    Random {
        what: &'static str,
        source: getrandom::Error,
    },
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoSource => f.write_str(
                "chat master key: chat_master_key_file is empty and NOXA_CHAT_MASTER_KEY is unset",
            ),
            Self::UnsafeFile(detail) => write!(f, "chat master key file is unsafe: {detail}"),
            Self::File {
                action,
                origin,
                source,
            } => write!(f, "{action} chat master key {origin}: {source}"),
            Self::CreateDirectory { dir, source } => {
                write!(f, "creating chat master key directory {dir}: {source}")
            }
            Self::LineTooLong(origin) => {
                write!(
                    f,
                    "reading chat master key {origin}: bufio.Scanner: token too long"
                )
            }
            Self::Missing(path) => write!(
                f,
                "chat master key missing: stored scope key generations cannot be unwrapped; \
                 restore {path} (or set NOXA_CHAT_MASTER_KEY) — it is backed up with the database; \
                 to abandon all chat history instead, run with --reset-chat-keys"
            ),
            Self::Line {
                origin,
                line,
                error,
            } => {
                write!(f, "chat master key {origin} line {line}: ")?;
                match error {
                    LineError::KeyId => f.write_str("key id must be a positive 16-bit integer"),
                    LineError::Material => f.write_str(
                        "chat master key must be 32 raw bytes, base64-encoded (generate with: openssl rand -base64 32)",
                    ),
                    LineError::Duplicate(id) => write!(f, "key id {id} appears twice"),
                }
            }
            Self::NoKeys(origin) => write!(f, "chat master key {origin} holds no keys"),
            Self::UnknownKek(id) => write!(f, "chat master key {id} is not in the ring"),
            Self::WrappedLength(n) => {
                write!(f, "wrapped scope key is {n} bytes, want {WRAPPED_LEN}")
            }
            Self::Unwrap => f.write_str("unwrapping scope key failed (wrong chat master key?)"),
            Self::Random { what, source } => write!(f, "generating {what}: {source}"),
        }
    }
}

impl std::error::Error for Error {}

/// The set of key-encryption keys. Wraps always use the newest; unwraps
/// dispatch on the id stored beside each wrapped key, so rotation is
/// append-only and never rewrites history.
pub struct KekRing {
    keys: BTreeMap<u16, [u8; 32]>,
    newest: u16,
}

/// Loads the ring from `env_b64` when it is not blank, otherwise from `path`.
/// `allow_create` must be true only when the database holds zero scope key
/// rows: silently minting a fresh KEK against existing rows would orphan
/// every stored message, so a missing ring is otherwise a fatal startup
/// error.
pub fn load_kek_ring(path: &Path, env_b64: &str, allow_create: bool) -> Result<KekRing, Error> {
    load_with(path, env_b64, allow_create, &mut getrandom::fill)
}

/// What fills a buffer with random bytes.
type Random<'a> = &'a mut dyn FnMut(&mut [u8]) -> Result<(), getrandom::Error>;

/// The functions that take the random bytes from the caller, for the
/// comparison with Go and for tests only: a nonce used twice under one key
/// breaks the ring. Go has no such functions.
#[cfg(feature = "deterministic-for-parity")]
pub mod deterministic {
    use super::{Error, KekRing, Path, Random};

    /// [`super::load_kek_ring`] with `random` in place of the operating
    /// system.
    pub fn load_kek_ring(
        path: &Path,
        env_b64: &str,
        allow_create: bool,
        random: Random,
    ) -> Result<KekRing, Error> {
        super::load_with(path, env_b64, allow_create, random)
    }

    /// [`KekRing::wrap`] with `random` in place of the operating system.
    pub fn wrap(ring: &KekRing, key: &[u8; 32], random: Random) -> Result<(u16, Vec<u8>), Error> {
        ring.wrap_with(key, random)
    }
}

fn load_with(
    path: &Path,
    env_b64: &str,
    allow_create: bool,
    random: Random,
) -> Result<KekRing, Error> {
    if !env_b64.trim().is_empty() {
        return parse_ring(env_b64.as_bytes(), ENV_ORIGIN);
    }
    if path.as_os_str().is_empty() {
        return Err(Error::NoSource);
    }
    let origin = path.display().to_string();
    match read_key_file(path) {
        Ok(raw) => parse_ring(&raw, &origin),
        Err(Error::File { source, .. }) if source.kind() == io::ErrorKind::NotFound => {
            if allow_create {
                create_ring(path, random)
            } else {
                Err(Error::Missing(origin))
            }
        }
        Err(e) => Err(e),
    }
}

fn file_error(action: &'static str, path: &Path) -> impl Fn(io::Error) -> Error {
    move |source| Error::File {
        action,
        origin: path.display().to_string(),
        source,
    }
}

fn read_key_file(path: &Path) -> Result<Vec<u8>, Error> {
    let not_regular = || Error::UnsafeFile(format!("{} is not a regular file", path.display()));
    let reading = file_error("reading", path);
    let mut options = OpenOptions::new();
    options.read(true);
    // Go opens a directory on Windows too, and refuses it by what it is.
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(0x0200_0000); // FILE_FLAG_BACKUP_SEMANTICS
    }
    let mut file = options.open(path).map_err(&reading)?;
    let info = file.metadata().map_err(&reading)?;
    if !info.is_file() {
        return Err(not_regular());
    }
    // Windows has no POSIX mode bits to check; the file inherits its ACL.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let perm = info.permissions().mode() & 0o777;
        if perm & 0o077 != 0 {
            let path = path.display();
            return Err(Error::UnsafeFile(format!(
                "{path} permissions {perm:o} are too broad; want 0600"
            )));
        }
    }
    let mut raw = Vec::new();
    file.read_to_end(&mut raw).map_err(&reading)?;
    Ok(raw)
}

/// Go's `strconv.ParseUint(s, 10, 16)`: digits only, no sign.
fn parse_id(s: &[u8]) -> Option<u16> {
    if s.is_empty() || !s.iter().all(u8::is_ascii_digit) {
        return None;
    }
    s.iter().try_fold(0u16, |n, d| {
        n.checked_mul(10)?.checked_add((d - b'0').into())
    })
}

/// Go's `base64.StdEncoding.DecodeString`: line breaks are skipped, padding
/// is required, and the unused bits of the last character may be set.
fn decode_key(b64: &[u8]) -> Option<[u8; 32]> {
    const GO_STD: GeneralPurpose = GeneralPurpose::new(
        &base64::alphabet::STANDARD,
        GeneralPurposeConfig::new()
            .with_decode_allow_trailing_bits(true)
            .with_decode_padding_mode(DecodePaddingMode::RequireCanonical),
    );
    let text: Vec<u8> = b64
        .iter()
        .copied()
        .filter(|b| !matches!(b, b'\r' | b'\n'))
        .collect();
    GO_STD.decode(text).ok()?.try_into().ok()
}

/// Reads `<decimal id>:<base64 32 raw bytes>` lines. A bare base64 value
/// with no `id:` prefix is accepted as id 1 so a single environment variable
/// stays copy-pasteable.
fn parse_ring(data: &[u8], origin: &str) -> Result<KekRing, Error> {
    let mut keys = BTreeMap::new();
    for (index, text) in data.split_inclusive(|&b| b == b'\n').enumerate() {
        let text = text.strip_suffix(b"\n").unwrap_or(text);
        if text.len() >= MAX_LINE {
            return Err(Error::LineTooLong(origin.to_owned()));
        }
        let fail = |error| Error::Line {
            origin: origin.to_owned(),
            line: index + 1,
            error,
        };
        let text = trim_space(text);
        if text.is_empty() || text[0] == b'#' {
            continue;
        }
        let (id, body) = match text.iter().position(|&b| b == b':') {
            Some(i) => {
                let id = parse_id(trim_space(&text[..i])).filter(|&id| id != 0);
                (
                    id.ok_or_else(|| fail(LineError::KeyId))?,
                    trim_space(&text[i + 1..]),
                )
            }
            None => (1, text),
        };
        let key = decode_key(body).ok_or_else(|| fail(LineError::Material))?;
        if keys.insert(id, key).is_some() {
            return Err(fail(LineError::Duplicate(id)));
        }
    }
    match keys.last_key_value() {
        Some((&newest, _)) => Ok(KekRing { keys, newest }),
        None => Err(Error::NoKeys(origin.to_owned())),
    }
}

/// Go's `filepath.Dir` and `filepath.Base` of the key path: the directory
/// is cleaned by its text, so `x/missing/../k` is staged in `x`.
fn dir_and_base(path: &Path) -> (PathBuf, String) {
    // shortcut: Go's rules for `/` only; elsewhere, and for a path that is
    // not UTF-8, the parent as Rust sees it. The server runs on Linux.
    #[cfg(unix)]
    if let Some(text) = path.to_str() {
        return (
            noxa_gocompat_filepath::dir(text).into(),
            noxa_gocompat_filepath::base(text).to_owned(),
        );
    }
    let dir = match path.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir,
        _ => Path::new("."),
    };
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    (dir.to_owned(), name.into_owned())
}

/// Writes a fresh single-key ring, private to the owner.
fn create_ring(path: &Path, random: Random) -> Result<KekRing, Error> {
    let (dir, name) = dir_and_base(path);
    let dir = dir.as_path();
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
        builder.mode(0o700);
        options.mode(0o600);
    }
    builder
        .create(dir)
        .map_err(|source| Error::CreateDirectory {
            dir: dir.display().to_string(),
            source,
        })?;
    let mut key = [0; 32];
    random(&mut key).map_err(|source| Error::Random {
        what: "chat master key",
        source,
    })?;
    let line = format!("1:{}\n", STANDARD.encode(key));
    // Stage and hard-link so a partial write never leaves a corrupt file at
    // path, and an existing file is never replaced.
    let unique = RandomState::new().hash_one(0);
    let tmp = dir.join(format!(".{name}.tmp-{unique:016x}"));
    let staged = (|| {
        let mut file = options.open(&tmp).map_err(file_error("creating", path))?;
        // The mode of the open is cut by the umask; Go sets it again too.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(fs::Permissions::from_mode(0o600))
                .map_err(file_error("creating", path))?;
        }
        file.write_all(line.as_bytes())
            .map_err(file_error("writing", path))?;
        file.sync_all().map_err(file_error("syncing", path))?;
        // Go also reports a failing close. Rust's standard library does not
        // return it; the data is already synced.
        drop(file);
        fs::hard_link(&tmp, path).map_err(file_error("creating", path))
    })();
    let _ = fs::remove_file(&tmp);
    staged?;
    if let Ok(dir) = File::open(dir) {
        let _ = dir.sync_all();
    }
    Ok(KekRing {
        keys: BTreeMap::from([(1, key)]),
        newest: 1,
    })
}

impl KekRing {
    fn cipher(kek: &[u8; 32]) -> XSalsa20Poly1305 {
        XSalsa20Poly1305::new(kek.into())
    }

    /// Seals a scope key under the newest KEK with a fresh random nonce and
    /// returns that KEK's id.
    pub fn wrap(&self, key: &[u8; 32]) -> Result<(u16, Vec<u8>), Error> {
        self.wrap_with(key, &mut getrandom::fill)
    }

    fn wrap_with(&self, key: &[u8; 32], random: Random) -> Result<(u16, Vec<u8>), Error> {
        let mut nonce = [0; NONCE_LEN];
        random(&mut nonce).map_err(|source| Error::Random {
            what: "wrap nonce",
            source,
        })?;
        let sealed = Self::cipher(&self.keys[&self.newest])
            .encrypt(&nonce.into(), key.as_slice())
            .expect("32 bytes are within the secretbox limit");
        Ok((self.newest, [nonce.as_slice(), &sealed].concat()))
    }

    /// Recovers a scope key wrapped under the KEK named by `kek_id`.
    pub fn unwrap(&self, kek_id: u16, wrapped: &[u8]) -> Result<[u8; 32], Error> {
        let kek = self.keys.get(&kek_id).ok_or(Error::UnknownKek(kek_id))?;
        if wrapped.len() != WRAPPED_LEN {
            return Err(Error::WrappedLength(wrapped.len()));
        }
        let (nonce, sealed) = wrapped.split_at(NONCE_LEN);
        let plain = Self::cipher(kek)
            .decrypt(Nonce::from_slice(nonce), sealed)
            .map_err(|_| Error::Unwrap)?;
        plain.try_into().map_err(|_| Error::Unwrap)
    }

    /// The KEK id new wraps use.
    pub fn newest_id(&self) -> u16 {
        self.newest
    }

    /// Every KEK id in the ring, ascending (rewrap tooling).
    pub fn ids(&self) -> Vec<u16> {
        self.keys.keys().copied().collect()
    }

    /// Identifies the newest KEK for startup logs. It is domain-separated so
    /// it can never collide with any other hash of the same bytes, and it
    /// must not be exposed on any unauthenticated surface: it is an oracle
    /// over the master key, however weak.
    pub fn fingerprint(&self) -> String {
        let sum = Sha256::new()
            .chain_update(b"voicx-kek-fp-v1")
            .chain_update(self.keys[&self.newest])
            .finalize();
        sum[..8].iter().map(|b| format!("{b:02x}")).collect()
    }
}
