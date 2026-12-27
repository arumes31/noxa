//! AES-256-GCM field encryption for user PII (port of `internal/store/pii.go`).
//!
//! Ciphertext format matches Go's `crypto/aes` + `crypto/cipher.NewGCM`
//! byte-for-byte: 12-byte CSPRNG nonce concatenated with the GCM ciphertext
//! and 16-byte authentication tag, authenticated with AAD
//! `voicx:pii:<user_id>:<field>`.

use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::path::{Path, PathBuf};

use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Nonce};
use zeroize::{Zeroize, Zeroizing};

use crate::error::Error;
use crate::store::Store;

const PII_KEY_LEN: usize = 32;
const PII_NONCE_LEN: usize = 12;
const PII_TAG_LEN: usize = 16;

/// Encrypts individual user PII columns with AES-256-GCM.
pub struct PIICipher {
    aead: Aes256Gcm,
}

impl std::fmt::Debug for PIICipher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PIICipher(..)")
    }
}

impl PIICipher {
    /// Constructs a [`PIICipher`] from a raw 32-byte AES-256 key.
    pub fn new(key: &[u8]) -> Result<Self, Error> {
        if key.len() != PII_KEY_LEN {
            return Err(Error::message("PII key must be exactly 32 bytes"));
        }
        let aead = Aes256Gcm::new_from_slice(key)
            .map_err(|_| Error::message("PII key must be exactly 32 bytes"))?;
        Ok(Self { aead })
    }

    /// Loads an existing 32-byte key from `path` (refusing group/world
    /// permissions on Unix and replacing empty files left by a prior crash),
    /// or atomically creates a new `0600` key file via temp-file + hard link.
    pub fn load_or_create(path: impl AsRef<Path>) -> Result<Self, Error> {
        load_or_create_inner(path.as_ref(), 0)
    }

    /// Encrypts `plain` with a fresh 12-byte random nonce and associated data
    /// `aad`. Output is `nonce (12 bytes) || ciphertext || tag (16 bytes)`.
    pub fn seal(&self, plain: &str, aad: &[u8]) -> Result<Vec<u8>, Error> {
        self.seal_bytes(plain.as_bytes(), aad)
    }

    /// Encrypts arbitrary bytes `plain` (such as a 16-byte Web Push auth
    /// secret) with a fresh 12-byte random nonce and associated data `aad`.
    pub fn seal_bytes(&self, plain: &[u8], aad: &[u8]) -> Result<Vec<u8>, Error> {
        let mut nonce_bytes = [0u8; PII_NONCE_LEN];
        getrandom::fill(&mut nonce_bytes)
            .map_err(|e| Error::message(format!("generating PII nonce: {e}")))?;
        let nonce = Nonce::from(nonce_bytes);
        let ciphertext = self
            .aead
            .encrypt(&nonce, Payload { msg: plain, aad })
            .map_err(|_| Error::message("encrypting PII failed"))?;
        let mut out = Vec::with_capacity(PII_NONCE_LEN + ciphertext.len());
        out.extend_from_slice(&nonce_bytes);
        out.extend_from_slice(&ciphertext);
        Ok(out)
    }

    /// Decrypts and authenticates a blob produced by [`Self::seal`] (or Go's
    /// `PIICipher.seal`) with `aad`.
    pub fn open(&self, blob: &[u8], aad: &[u8]) -> Result<String, Error> {
        let plain = self.open_bytes(blob, aad)?;
        String::from_utf8(plain).map_err(|e| {
            let mut b = e.into_bytes();
            b.zeroize();
            Error::message("PII authentication failed")
        })
    }

    /// Decrypts and authenticates raw bytes produced by [`Self::seal_bytes`]
    /// (or Go's `PIICipher.seal`) with `aad`.
    pub fn open_bytes(&self, blob: &[u8], aad: &[u8]) -> Result<Vec<u8>, Error> {
        if blob.len() < PII_NONCE_LEN + PII_TAG_LEN {
            return Err(Error::message("invalid encrypted PII"));
        }
        let nonce_arr: [u8; PII_NONCE_LEN] =
            blob[..PII_NONCE_LEN].try_into().expect("length checked");
        let nonce = Nonce::from(nonce_arr);
        self.aead
            .decrypt(
                &nonce,
                Payload {
                    msg: &blob[PII_NONCE_LEN..],
                    aad,
                },
            )
            .map_err(|_| Error::message("PII authentication failed"))
    }
}

/// Builds the exact associated data Go uses to bind a ciphertext to its user
/// row and column name (`voicx:pii:<user_id>:<field>`).
#[must_use]
pub fn pii_aad(user_id: i64, field: &str) -> Vec<u8> {
    format!("voicx:pii:{user_id}:{field}").into_bytes()
}

enum ExistingKey {
    Missing,
    Empty,
    Ready(Box<PIICipher>),
}

fn read_existing_key(path: &Path) -> Result<ExistingKey, Error> {
    let lmeta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(ExistingKey::Missing),
        Err(err) => return Err(Error::io("reading PII key", err)),
    };
    if lmeta.file_type().is_symlink() {
        return Err(Error::message("PII key path must not be a symlink"));
    }
    if !lmeta.file_type().is_file() {
        return Err(Error::message("PII key path must be a regular file"));
    }

    let rf = match File::open(path) {
        Ok(f) => f,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(ExistingKey::Missing),
        Err(err) => return Err(Error::io("reading PII key", err)),
    };
    let meta = rf
        .metadata()
        .map_err(|e| Error::io("checking PII key permissions", e))?;
    if !meta.file_type().is_file() {
        return Err(Error::message("PII key path must be a regular file"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        if meta.dev() != lmeta.dev() || meta.ino() != lmeta.ino() {
            return Err(Error::message(
                "PII key path changed concurrently while opening",
            ));
        }
        let perm = meta.permissions().mode() & 0o777;
        if perm & 0o077 != 0 {
            return Err(Error::message(format!(
                "PII key permissions {perm:o} are too broad; want 0600"
            )));
        }
    }

    let mut key = Zeroizing::new(Vec::with_capacity(PII_KEY_LEN + 1));
    rf.take((PII_KEY_LEN + 1) as u64)
        .read_to_end(&mut key)
        .map_err(|e| Error::io("reading PII key", e))?;
    if key.is_empty() {
        return Ok(ExistingKey::Empty);
    }
    Ok(ExistingKey::Ready(Box::new(PIICipher::new(&key)?)))
}

fn open_key_lock_file(dir: &Path, base_name: &str) -> Result<File, Error> {
    let lock_path = dir.join(format!(".{base_name}.lock"));
    if let Ok(lmeta) = fs::symlink_metadata(&lock_path)
        && (lmeta.file_type().is_symlink() || !lmeta.file_type().is_file())
    {
        return Err(Error::message("PII key lock path must be a regular file"));
    }
    let mut opts = OpenOptions::new();
    opts.read(true).write(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let lock_file = opts
        .open(&lock_path)
        .map_err(|e| Error::io("opening PII key lock", e))?;
    lock_file
        .lock()
        .map_err(|e| Error::io("locking PII key creation", e))?;
    Ok(lock_file)
}

fn load_or_create_inner(path: &Path, depth: u8) -> Result<PIICipher, Error> {
    // Fast path: load an existing non-empty key without creating a lock file.
    if let ExistingKey::Ready(cipher) = read_existing_key(path)? {
        return Ok(*cipher);
    }

    let dir_path = parent_dir(path);
    create_dir_all_restricted(&dir_path)?;

    let base_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("pii.key");

    // Serialize empty-file replacement and key creation across competing
    // processes so a racing caller can never unlink a freshly linked key.
    let _lock = open_key_lock_file(&dir_path, base_name)?;

    match read_existing_key(path)? {
        ExistingKey::Ready(cipher) => return Ok(*cipher),
        ExistingKey::Empty => match fs::remove_file(path) {
            Ok(()) => {}
            Err(err) if err.kind() == ErrorKind::NotFound => {}
            Err(err) => return Err(Error::io("removing empty PII key", err)),
        },
        ExistingKey::Missing => {}
    }

    let mut new_key = Zeroizing::new([0u8; PII_KEY_LEN]);
    getrandom::fill(&mut *new_key)
        .map_err(|e| Error::message(format!("generating PII key: {e}")))?;

    let (mut wf, tmp_path) = create_temp_file(&dir_path, base_name)?;

    let write_res: Result<(), Error> = (|| {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            wf.set_permissions(fs::Permissions::from_mode(0o600))
                .map_err(|e| Error::io("setting PII key permissions", e))?;
        }
        wf.write_all(&*new_key)
            .map_err(|e| Error::io("writing PII key", e))?;
        wf.sync_all().map_err(|e| Error::io("syncing PII key", e))?;
        Ok(())
    })();
    drop(wf);

    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    let link_res = fs::hard_link(&tmp_path, path);
    let _ = fs::remove_file(&tmp_path);

    match link_res {
        Ok(()) => {}
        Err(err) if err.kind() == ErrorKind::AlreadyExists => {
            drop(_lock);
            if depth >= 4 {
                return Err(Error::io("creating PII key", err));
            }
            return load_or_create_inner(path, depth + 1);
        }
        Err(err) => return Err(Error::io("creating PII key", err)),
    }

    #[cfg(unix)]
    {
        let dir = File::open(&dir_path)
            .map_err(|e| Error::io("opening PII key directory for sync", e))?;
        dir.sync_all()
            .map_err(|e| Error::io("syncing PII key directory", e))?;
    }

    PIICipher::new(&*new_key)
}

fn parent_dir(path: &Path) -> PathBuf {
    #[cfg(unix)]
    {
        if let Some(s) = path.to_str() {
            return PathBuf::from(noxa_gocompat_filepath::dir(s));
        }
    }
    match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
        _ => PathBuf::from("."),
    }
}

fn create_dir_all_restricted(dir: &Path) -> Result<(), Error> {
    if dir.exists() {
        return Ok(());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
            .map_err(|e| Error::io("creating PII key directory", e))
    }
    #[cfg(not(unix))]
    {
        fs::create_dir_all(dir).map_err(|e| Error::io("creating PII key directory", e))
    }
}

fn create_temp_file(dir: &Path, base_name: &str) -> Result<(File, PathBuf), Error> {
    let mut rand_buf = [0u8; 8];
    for _ in 0..32 {
        getrandom::fill(&mut rand_buf)
            .map_err(|e| Error::message(format!("creating PII key: {e}")))?;
        let suffix = u64::from_le_bytes(rand_buf);
        let candidate = dir.join(format!(".{base_name}.tmp-{suffix:016x}"));
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        match opts.open(&candidate) {
            Ok(file) => return Ok((file, candidate)),
            Err(err) if err.kind() == ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(Error::io("creating PII key", err)),
        }
    }
    Err(Error::message(
        "creating PII key: exhausted temporary file attempts",
    ))
}

impl Store {
    /// Stores encrypted PII fields for `user_id`. Passing `None` leaves the
    /// column untouched; passing `Some("")` clears the column to SQL `NULL`.
    pub async fn set_user_pii(
        &self,
        user_id: i64,
        email: Option<&str>,
        last_ip: Option<&str>,
    ) -> Result<(), Error> {
        let Some(cipher) = self.pii_cipher() else {
            return Err(Error::message("PII cipher is not configured"));
        };
        let email_enc = match email {
            Some(val) if !val.is_empty() => Some(
                cipher
                    .seal(val, &pii_aad(user_id, "email"))
                    .map_err(|e| Error::message(format!("encrypting email: {e}")))?,
            ),
            _ => None,
        };
        let ip_enc = match last_ip {
            Some(val) if !val.is_empty() => Some(
                cipher
                    .seal(val, &pii_aad(user_id, "last_ip"))
                    .map_err(|e| Error::message(format!("encrypting IP: {e}")))?,
            ),
            _ => None,
        };
        let has_email = email.is_some();
        let has_ip = last_ip.is_some();
        let email_slice = email_enc.as_deref();
        let ip_slice = ip_enc.as_deref();

        let client = self.get_client("storing encrypted PII").await?;
        client
            .execute(
                "INSERT INTO user_private_data (user_id, email_enc, last_ip_enc) \
                 VALUES ($1, CASE WHEN $2 THEN $3::bytea ELSE NULL END, \
                         CASE WHEN $4 THEN $5::bytea ELSE NULL END) \
                 ON CONFLICT (user_id) DO UPDATE SET \
                 email_enc = CASE WHEN $2 THEN EXCLUDED.email_enc ELSE user_private_data.email_enc END, \
                 last_ip_enc = CASE WHEN $4 THEN EXCLUDED.last_ip_enc ELSE user_private_data.last_ip_enc END, \
                 updated_at = NOW()",
                &[&user_id, &has_email, &email_slice, &has_ip, &ip_slice],
            )
            .await
            .map_err(|e| Error::database("storing encrypted PII", e))?;
        Ok(())
    }

    /// Loads and decrypts `(email, last_ip)` for `user_id`, returning
    /// [`Error::NoPii`] if no row exists.
    pub async fn user_pii(&self, user_id: i64) -> Result<(String, String), Error> {
        let Some(cipher) = self.pii_cipher() else {
            return Err(Error::message("PII cipher is not configured"));
        };
        let client = self.get_client("reading encrypted PII").await?;
        let row = client
            .query_opt(
                "SELECT COALESCE(email_enc, ''::bytea), COALESCE(last_ip_enc, ''::bytea) \
                 FROM user_private_data WHERE user_id = $1",
                &[&user_id],
            )
            .await
            .map_err(|e| Error::database("reading encrypted PII", e))?;

        let Some(row) = row else {
            return Err(Error::NoPii);
        };
        let email_enc: Vec<u8> = row.get(0);
        let ip_enc: Vec<u8> = row.get(1);

        let email = if email_enc.is_empty() {
            String::new()
        } else {
            cipher.open(&email_enc, &pii_aad(user_id, "email"))?
        };
        let last_ip = if ip_enc.is_empty() {
            String::new()
        } else {
            cipher.open(&ip_enc, &pii_aad(user_id, "last_ip"))?
        };
        Ok((email, last_ip))
    }
}
