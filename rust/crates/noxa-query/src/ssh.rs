//! SSH front-end helpers for ServerQuery: persistent Ed25519 PKCS#8 host key
//! lifecycle, OpenSSH SHA-256 fingerprint, `exec` payload decoding, handshake &
//! session-channel quotas, and per-channel `NOXA_AUTHORIZATION_MODEL` state
//! (port of `internal/query/ssh.go`).

use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::{self, Read as _, Write as _};
use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD as BASE64_STANDARD, STANDARD_NO_PAD};
use ed25519_dalek::SigningKey;
use noxa_auth::{host_only, source_address_key};
use noxa_netproto::AUTHORIZATION_MODEL_ROLES_V1;
use sha2::{Digest, Sha256};

use crate::server::Session;

pub const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(30);
pub const MAX_SSH_CHANNELS_PER_CONN: i64 = 8;
pub const MAX_SSH_CHANNELS: i64 = 256;
pub const CHANNEL_SETUP_TIMEOUT: Duration = Duration::from_secs(30);
pub const MAX_SSH_HANDSHAKES_PER_SOURCE: usize = 2;
pub const MAX_SSH_HANDSHAKES: usize = 16;

// Fixed DER prefix for RFC 8410 Ed25519 PKCS#8 PrivateKeyInfo (16 bytes + 32-byte seed).
const ED25519_PKCS8_PREFIX: [u8; 16] = [
    0x30, 0x2e, 0x02, 0x01, 0x00, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x04, 0x22, 0x04, 0x20,
];
const PEM_PRIVATE_KEY_LABEL: &str = "PRIVATE KEY";

/// An Ed25519 SSH host key with its OpenSSH `SHA256:...` fingerprint.
#[derive(Clone)]
pub struct HostKey {
    seed: [u8; 32],
    public_key: [u8; 32],
}

impl HostKey {
    pub fn from_seed(seed: [u8; 32]) -> Self {
        let sk = SigningKey::from_bytes(&seed);
        let public_key = sk.verifying_key().to_bytes();
        Self { seed, public_key }
    }

    pub fn public_key_bytes(&self) -> &[u8; 32] {
        &self.public_key
    }

    pub fn seed_bytes(&self) -> &[u8; 32] {
        &self.seed
    }

    /// Computes the standard OpenSSH `SHA256:<base64-no-pad>` host key
    /// fingerprint matching `golang.org/x/crypto/ssh.FingerprintSHA256`.
    pub fn fingerprint_sha256(&self) -> String {
        let mut wire = Vec::with_capacity(4 + 11 + 4 + 32);
        wire.extend_from_slice(&(11u32.to_be_bytes()));
        wire.extend_from_slice(b"ssh-ed25519");
        wire.extend_from_slice(&(32u32.to_be_bytes()));
        wire.extend_from_slice(&self.public_key);
        let digest = Sha256::digest(&wire);
        format!("SHA256:{}", STANDARD_NO_PAD.encode(digest))
    }

    /// Encodes the private key as PKCS#8 PEM (`PRIVATE KEY` block),
    /// matching Go's `x509.MarshalPKCS8PrivateKey` + `pem.EncodeToMemory`.
    pub fn to_pkcs8_pem(&self) -> String {
        let mut der = Vec::with_capacity(48);
        der.extend_from_slice(&ED25519_PKCS8_PREFIX);
        der.extend_from_slice(&self.seed);
        let b64 = BASE64_STANDARD.encode(&der);
        let mut out = format!("-----BEGIN {PEM_PRIVATE_KEY_LABEL}-----\n");
        for chunk in b64.as_bytes().chunks(64) {
            out.push_str(std::str::from_utf8(chunk).expect("ascii base64"));
            out.push('\n');
        }
        out.push_str(&format!("-----END {PEM_PRIVATE_KEY_LABEL}-----\n"));
        out
    }

    /// Parses a PKCS#8 PEM Ed25519 private key.
    pub fn from_pkcs8_pem(pem_bytes: &[u8]) -> io::Result<Self> {
        let text = std::str::from_utf8(pem_bytes)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid PEM UTF-8"))?;
        let begin = format!("-----BEGIN {PEM_PRIVATE_KEY_LABEL}-----");
        let end = format!("-----END {PEM_PRIVATE_KEY_LABEL}-----");
        let body = text
            .split_once(&begin)
            .and_then(|(_, rest)| rest.split_once(&end))
            .map(|(body, _)| body)
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidData, "missing PRIVATE KEY PEM block")
            })?;
        let compact: String = body.chars().filter(|c| !c.is_whitespace()).collect();
        let der = BASE64_STANDARD
            .decode(compact.as_bytes())
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        if der.len() != 48 || der[..16] != ED25519_PKCS8_PREFIX {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unsupported SSH host key PKCS#8 DER",
            ));
        }
        let mut seed = [0u8; 32];
        seed.copy_from_slice(&der[16..48]);
        Ok(Self::from_seed(seed))
    }
}

/// Reads a private key file from one opened descriptor, failing closed on POSIX
/// when group or other permission bits (`0o077`) are set.
pub fn read_private_key_file(path: &Path, label: &str) -> io::Result<Vec<u8>> {
    let mut f = fs::File::open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = f.metadata()?.permissions().mode() & 0o777;
        if mode & 0o077 != 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "{label} {:?} permissions {:o} are too permissive; remove group and other access",
                    path, mode
                ),
            ));
        }
    }
    #[cfg(not(unix))]
    let _ = label;
    let mut raw = Vec::new();
    f.read_to_end(&mut raw)?;
    Ok(raw)
}

/// Loads the persistent Ed25519 SSH host key at `path`, generating and
/// persisting one atomically (`O_EXCL`, `0o600` on POSIX) if it does not exist.
pub fn load_or_create_host_key(path: &Path) -> io::Result<HostKey> {
    if path.as_os_str().is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "no host key path configured",
        ));
    }
    match read_private_key_file(path, "SSH host key") {
        Ok(raw) => return HostKey::from_pkcs8_pem(&raw),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }

    let mut seed = [0u8; 32];
    getrandom::fill(&mut seed).map_err(|e| io::Error::other(e.to_string()))?;
    let key = HostKey::from_seed(seed);
    let encoded = key.to_pkcs8_pem();

    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        let mut dir_builder = fs::DirBuilder::new();
        dir_builder.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt as _;
            dir_builder.mode(0o700);
        }
        dir_builder.create(parent)?;
    }

    let mut suffix = [0u8; 8];
    getrandom::fill(&mut suffix).map_err(|e| io::Error::other(e.to_string()))?;
    let hex_suffix: String = suffix.iter().map(|b| format!("{b:02x}")).collect();
    let base_name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("host_key");
    let tmp_name = format!(".{base_name}.tmp.{hex_suffix}");
    let tmp_path = match path.parent().filter(|p| !p.as_os_str().is_empty()) {
        Some(parent) => parent.join(tmp_name),
        None => Path::new(&tmp_name).to_path_buf(),
    };

    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.mode(0o600);
    }

    let mut tmp_file = opts.open(&tmp_path)?;
    if let Err(err) = tmp_file
        .write_all(encoded.as_bytes())
        .and_then(|()| tmp_file.sync_all())
    {
        drop(tmp_file);
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    drop(tmp_file);

    let link_res = fs::hard_link(&tmp_path, path);
    let _ = fs::remove_file(&tmp_path);
    match link_res {
        Ok(()) => Ok(key),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            let raw = read_private_key_file(path, "SSH host key")?;
            HostKey::from_pkcs8_pem(&raw)
        }
        Err(e) => Err(e),
    }
}

/// Extracts the command string from an SSH `"exec"` request payload (a 4-byte
/// big-endian length prefix followed by the command bytes).
pub fn exec_command(payload: &[u8]) -> String {
    if payload.len() < 4 {
        return String::new();
    }
    let declared = u32::from_be_bytes([payload[0], payload[1], payload[2], payload[3]]);
    let Ok(n) = noxa_safecast::u32_to_isize(declared) else {
        return String::new();
    };
    let Ok(n) = usize::try_from(n) else {
        return String::new();
    };
    if n > payload.len() - 4 {
        return String::new();
    }
    String::from_utf8_lossy(&payload[4..4 + n]).into_owned()
}

/// Tracks SSH pre-auth handshakes and per-connection / global session channel
/// reservations (matching `SSHServer` bounds in `internal/query/ssh.go`).
#[derive(Default)]
pub struct SshQuotaTracker {
    mu: Mutex<HandshakeState>,
    channels: AtomicI64,
}

#[derive(Default)]
struct HandshakeState {
    handshaking: HashMap<u64, String>,
    pending_by_source: HashMap<String, usize>,
}

impl SshQuotaTracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// Admits an unauthenticated SSH handshake within global and per-source caps.
    pub fn begin_handshake(&self, conn_id: u64, remote: &str) -> bool {
        let source = source_address_key(host_only(remote));
        let mut st = self.mu.lock().expect("handshake lock");
        if st.handshaking.contains_key(&conn_id) {
            return false;
        }
        let per = st.pending_by_source.get(&source).copied().unwrap_or(0);
        if st.handshaking.len() >= MAX_SSH_HANDSHAKES || per >= MAX_SSH_HANDSHAKES_PER_SOURCE {
            return false;
        }
        st.handshaking.insert(conn_id, source.clone());
        *st.pending_by_source.entry(source).or_insert(0) += 1;
        true
    }

    /// Idempotently releases an admitted SSH handshake slot.
    pub fn end_handshake(&self, conn_id: u64) {
        let mut st = self.mu.lock().expect("handshake lock");
        if let Some(source) = st.handshaking.remove(&conn_id)
            && let Some(count) = st.pending_by_source.get_mut(&source)
        {
            if *count <= 1 {
                st.pending_by_source.remove(&source);
            } else {
                *count -= 1;
            }
        }
    }

    /// Reserves one SSH session channel within per-connection and global bounds.
    pub fn reserve_channel(&self, per_conn: &AtomicI64) -> bool {
        if per_conn.fetch_add(1, Ordering::SeqCst) + 1 > MAX_SSH_CHANNELS_PER_CONN {
            per_conn.fetch_sub(1, Ordering::SeqCst);
            return false;
        }
        if self.channels.fetch_add(1, Ordering::SeqCst) + 1 > MAX_SSH_CHANNELS {
            self.channels.fetch_sub(1, Ordering::SeqCst);
            per_conn.fetch_sub(1, Ordering::SeqCst);
            return false;
        }
        true
    }

    /// Releases a previously reserved SSH session channel.
    pub fn release_channel(&self, per_conn: &AtomicI64) {
        per_conn.fetch_sub(1, Ordering::SeqCst);
        self.channels.fetch_sub(1, Ordering::SeqCst);
    }

    pub fn active_channels(&self) -> i64 {
        self.channels.load(Ordering::SeqCst)
    }
}

/// Applies an SSH `"env"` request (`name`, `value`) to an SSH channel's
/// [`Session`], enforcing per-channel `NOXA_AUTHORIZATION_MODEL=roles-v1`
/// negotiation (an invalid replacement clears prior acceptance).
pub fn apply_ssh_env(sess: &mut Session, name: &str, value: &str) -> bool {
    if name == "NOXA_AUTHORIZATION_MODEL" {
        sess.authorization_model.clear();
        sess.ssh_model_accepted = false;
        if value == AUTHORIZATION_MODEL_ROLES_V1 {
            sess.authorization_model = value.to_string();
            sess.ssh_model_accepted = true;
            return true;
        }
        return false;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn duplicate_conn_id_rejected_without_leaking_quota() {
        let tracker = SshQuotaTracker::new();
        assert!(tracker.begin_handshake(1, "198.51.100.10:1111"));
        assert!(!tracker.begin_handshake(1, "198.51.100.10:1111"));
        assert!(!tracker.begin_handshake(1, "198.51.100.11:2222"));
        // Second distinct conn_id from same source still fits (limit = 2).
        assert!(tracker.begin_handshake(2, "198.51.100.10:1112"));
        assert!(!tracker.begin_handshake(3, "198.51.100.10:1113"));
        tracker.end_handshake(1);
        tracker.end_handshake(2);
        // Both slots cleanly freed.
        assert!(tracker.begin_handshake(4, "198.51.100.10:1114"));
        assert!(tracker.begin_handshake(5, "198.51.100.10:1115"));
    }

    #[cfg(unix)]
    #[test]
    fn load_or_create_host_key_preserves_existing_parent_permissions() {
        use std::os::unix::fs::PermissionsExt as _;

        let mut rand_bytes = [0u8; 8];
        getrandom::fill(&mut rand_bytes).unwrap();
        let hex: String = rand_bytes.iter().map(|b| format!("{b:02x}")).collect();
        let base = std::env::temp_dir().join(format!("noxa-ssh-perm-test-{hex}"));
        fs::create_dir_all(&base).unwrap();
        fs::set_permissions(&base, fs::Permissions::from_mode(0o755)).unwrap();

        let key_path = base.join("host_key");
        let k1 = load_or_create_host_key(&key_path).unwrap();
        let parent_mode = fs::metadata(&base).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            parent_mode, 0o755,
            "existing parent directory permissions must not be overwritten"
        );
        let key_mode = fs::metadata(&key_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(key_mode, 0o600);

        // Nested newly created directory gets 0o700 (modulo umask).
        let nested_dir = base.join("newly-created");
        let nested_key = nested_dir.join("host_key");
        let _k2 = load_or_create_host_key(&nested_key).unwrap();
        let nested_mode = fs::metadata(&nested_dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(nested_mode & 0o077, 0, "new parent dir must be private");

        // Reload returns identical key.
        let k1_again = load_or_create_host_key(&key_path).unwrap();
        assert_eq!(k1.fingerprint_sha256(), k1_again.fingerprint_sha256());

        let _ = fs::remove_dir_all(&base);
    }
}
