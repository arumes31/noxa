//! SSH front-end for ServerQuery: persistent Ed25519 host key lifecycle,
//! OpenSSH SHA-256 fingerprint, handshake & session-channel quotas, per-channel
//! `NOXA_AUTHORIZATION_MODEL` state, and the SSH-2 listener (port of
//! `internal/query/ssh.go`).

use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::{self, Read as _, Write as _};
use std::path::Path;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD as BASE64_STANDARD, STANDARD_NO_PAD};
use ed25519_dalek::SigningKey;
use noxa_auth::{
    IntegrationPrincipal, account_password_scope, host_only, login_failure_scope,
    source_address_key,
};
use noxa_netproto::AUTHORIZATION_MODEL_ROLES_V1;
use noxa_traffic::listen::canonical;
use russh::keys::ssh_key::private::{Ed25519Keypair, KeypairData};
use russh::keys::{PrivateKey, decode_secret_key};
use russh::server::{Auth, ChannelOpenHandle, Msg, Session as SshSession};
use russh::{
    Channel, ChannelId, ChannelMsg, ChannelOpenFailure, ChannelReadHalf, ChannelWriteHalf,
    MethodKind, MethodSet, SshId,
};
use sha2::{Digest, Sha256};
use tokio::io::BufReader;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, watch};
use tokio::time::{Instant, sleep, sleep_until, timeout};
use tracing::{debug, info, warn};

use crate::backend::BackendError;
use crate::server::{Server, Session, TaskGuard, wait_stopped};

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

    /// Parses an Ed25519 private key in PKCS#8 or OpenSSH (`ssh-keygen`) form.
    pub fn parse(raw: &[u8]) -> io::Result<Self> {
        Self::from_pkcs8_pem(raw).or_else(|pkcs8_err| {
            let key = std::str::from_utf8(raw)
                .ok()
                .and_then(|text| decode_secret_key(text, None).ok());
            match key.as_ref().map(PrivateKey::key_data) {
                Some(KeypairData::Ed25519(pair)) => Ok(Self::from_seed(pair.private.to_bytes())),
                _ => Err(pkcs8_err),
            }
        })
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
        Ok(raw) => return HostKey::parse(&raw),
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
            HostKey::parse(&raw)
        }
        Err(e) => Err(e),
    }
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

/// State shared by every channel of one SSH connection.
#[derive(Debug)]
pub struct SshTransport {
    /// When the connection closes: the handshake deadline first, then the idle
    /// deadline, which every channel re-arms.
    deadline: watch::Sender<Option<Instant>>,
    /// Commands run one at a time per connection.
    pub(crate) commands: tokio::sync::Mutex<()>,
}

impl SshTransport {
    fn new(lifetime: Duration) -> Self {
        Self {
            deadline: watch::Sender::new(Some(Instant::now() + lifetime)),
            commands: tokio::sync::Mutex::default(),
        }
    }

    /// Restarts the deadline; a zero timeout removes it.
    pub(crate) fn arm(&self, idle: Duration) {
        self.deadline
            .send_replace((!idle.is_zero()).then(|| Instant::now() + idle));
    }

    fn close(&self) {
        self.deadline.send_replace(Some(Instant::now()));
    }

    async fn expired(&self) {
        let mut rx = self.deadline.subscribe();
        loop {
            let at = *rx.borrow_and_update();
            let Some(at) = at else {
                let _ = rx.changed().await;
                continue;
            };
            tokio::select! {
                _ = rx.changed() => {}
                () = sleep_until(at) => return,
            }
        }
    }
}

struct HandshakeSlot {
    quotas: Arc<SshQuotaTracker>,
    id: u64,
}

impl Drop for HandshakeSlot {
    fn drop(&mut self) {
        self.quotas.end_handshake(self.id);
    }
}

struct ChannelSlot {
    quotas: Arc<SshQuotaTracker>,
    per_conn: Arc<AtomicI64>,
}

impl Drop for ChannelSlot {
    fn drop(&mut self) {
        self.quotas.release_channel(&self.per_conn);
    }
}

/// SSH front end for a ServerQuery [`Server`]. It shares the backend, the
/// connection limits and the brute-force lockout state of the base server and
/// stops with it.
pub struct SshServer {
    base: Arc<Server>,
    host_key: HostKey,
    quotas: Arc<SshQuotaTracker>,
    next_conn_id: AtomicU64,
    setup_timeout: Duration,
}

impl SshServer {
    pub fn new(base: Arc<Server>, host_key: HostKey) -> Self {
        Self {
            base,
            host_key,
            quotas: Arc::new(SshQuotaTracker::new()),
            next_conn_id: AtomicU64::new(1),
            setup_timeout: CHANNEL_SETUP_TIMEOUT,
        }
    }

    /// Changes how long a channel may stay without a shell or command, and how
    /// long the peer may take to confirm its close.
    #[must_use]
    pub fn with_setup_timeout(mut self, setup_timeout: Duration) -> Self {
        self.setup_timeout = setup_timeout;
        self
    }

    fn max_auth_tries(&self) -> usize {
        match self.base.max_login_failures() {
            // Go's SSH library reads 0 as its own default.
            0 => 6,
            n => n,
        }
    }

    fn config(&self) -> russh::server::Config {
        let mut cfg = russh::server::Config::default();
        cfg.server_id = SshId::Standard(format!("SSH-2.0-noxa_{}", self.base.version()).into());
        cfg.methods = password_only();
        cfg.auth_rejection_time = Duration::ZERO;
        cfg.keys = vec![PrivateKey::from(Ed25519Keypair::from_seed(
            self.host_key.seed_bytes(),
        ))];
        // One more than the password limit: russh also counts the free "none"
        // probe. `Connection::failures` enforces the exact limit.
        cfg.max_auth_attempts = self.max_auth_tries() + 1;
        // `SshTransport` owns the handshake and idle deadlines.
        cfg.inactivity_timeout = None;
        // shortcut: more than this many window changes queued behind one running
        // command stall its connection until the write timeout; pump the channel
        // from its own task if a client ever needs more.
        cfg.channel_buffer_size = 256;
        cfg
    }

    /// Serves SSH connections until the base server closes, then waits for the
    /// running sessions to end.
    pub async fn serve_listener(self: &Arc<Self>, listener: TcpListener) -> io::Result<()> {
        let config = Arc::new(self.config());
        let mut stop_rx = self.base.subscribe_stop();
        // Every task holds a clone of `running`; `drained` ends with the last.
        let (running, mut drained) = mpsc::channel::<()>(1);
        let result = loop {
            let accepted = tokio::select! {
                biased;
                () = wait_stopped(&mut stop_rx) => break Ok(()),
                res = listener.accept() => res,
            };
            let (stream, peer) = match accepted {
                Ok((stream, peer)) => (stream, canonical(peer)),
                Err(e) => break Err(e),
            };
            if !self.base.source_allowed(peer) {
                warn!(remote = %peer, "query ssh connection refused: source not in query_allowed_cidrs");
                continue;
            }
            let remote = peer.to_string();
            let id = self.next_conn_id.fetch_add(1, Ordering::Relaxed);
            if !self.quotas.begin_handshake(id, &remote) {
                warn!(remote = %peer, "query ssh connection refused: too many pending handshakes");
                continue;
            }
            let transport = Arc::new(SshTransport::new(HANDSHAKE_TIMEOUT));
            let connection = Connection {
                srv: Arc::clone(self),
                transport: Arc::clone(&transport),
                remote,
                handshake: Some(HandshakeSlot {
                    quotas: Arc::clone(&self.quotas),
                    id,
                }),
                query_slot: None,
                failures: 0,
                login: None,
                per_conn: Arc::new(AtomicI64::new(0)),
                waiting: HashMap::new(),
                running: running.clone(),
            };
            let config = Arc::clone(&config);
            let mut stop_rx = self.base.subscribe_stop();
            let running = running.clone();
            tokio::spawn(async move {
                let _running = running;
                tokio::select! {
                    biased;
                    () = wait_stopped(&mut stop_rx) => {}
                    () = transport.expired() => {}
                    res = serve_connection(config, stream, connection) => {
                        if let Err(err) = res {
                            debug!(remote = %peer, error = %err, "query ssh connection ended");
                        }
                    }
                }
            });
        };
        drop(running);
        if result.is_ok() {
            let _ = drained.recv().await;
        }
        result
    }

    /// Runs the shell loop or one command on a channel, reports a clean exit and
    /// closes it.
    async fn run_channel(&self, waiting: WaitingChannel, command: Option<String>) {
        let WaitingChannel {
            channel,
            mut sess,
            slot,
        } = waiting;
        let Some(transport) = sess.ssh.clone() else {
            return;
        };
        let (mut read, write) = channel.split();
        let mut writer = write.make_writer();
        match command {
            None => {
                if self
                    .base
                    .write_bounded(&mut writer, &self.base.greeting())
                    .await
                {
                    let mut reader = BufReader::new(read.make_reader());
                    self.base
                        .run_session(&mut reader, &mut writer, &mut sess)
                        .await;
                }
            }
            Some(line) => {
                let mut stop_rx = self.base.subscribe_stop();
                tokio::select! {
                    biased;
                    () = wait_stopped(&mut stop_rx) => {}
                    _ = self.base.execute(&mut sess, &mut writer, &line) => {}
                }
            }
        }
        let _ = timeout(self.setup_timeout, write.exit_status(0)).await;
        drop(slot);
        self.close_channel(read, write, &transport).await;
    }

    /// Closes a channel. A peer that does not confirm the close loses its
    /// connection, so finished channels cannot pile up.
    async fn close_channel(
        &self,
        mut read: ChannelReadHalf,
        write: ChannelWriteHalf<Msg>,
        transport: &SshTransport,
    ) {
        let confirmed = timeout(self.setup_timeout, async {
            let _ = write.close().await;
            while !matches!(read.wait().await, None | Some(ChannelMsg::Close)) {}
        })
        .await;
        if confirmed.is_err() {
            transport.close();
        }
    }
}

fn password_only() -> MethodSet {
    MethodSet::from(&[MethodKind::Password][..])
}

async fn serve_connection(
    config: Arc<russh::server::Config>,
    stream: TcpStream,
    connection: Connection,
) -> Result<(), russh::Error> {
    let (_handle, session) = russh::server::start_stream(config, stream, connection).await?;
    session.await
}

/// An open session channel that has not started a shell or command yet.
struct WaitingChannel {
    channel: Channel<Msg>,
    sess: Session,
    slot: ChannelSlot,
}

/// Handler of one SSH connection. The login proof belongs to this connection
/// only and is never rebuilt from a user name or a channel request.
struct Connection {
    srv: Arc<SshServer>,
    transport: Arc<SshTransport>,
    remote: String,
    handshake: Option<HandshakeSlot>,
    query_slot: Option<TaskGuard>,
    failures: usize,
    login: Option<(String, IntegrationPrincipal)>,
    per_conn: Arc<AtomicI64>,
    waiting: HashMap<ChannelId, Arc<Mutex<Option<WaitingChannel>>>>,
    running: mpsc::Sender<()>,
}

impl Connection {
    fn reject(&mut self) -> Auth {
        self.failures += 1;
        Auth::Reject {
            proceed_with_methods: Some(password_only()),
            partial_success: false,
        }
    }

    fn check_tries(&self) -> Result<(), russh::Error> {
        if self.failures >= self.srv.max_auth_tries() {
            return Err(russh::Error::Disconnect);
        }
        Ok(())
    }

    fn start(
        &mut self,
        id: ChannelId,
        command: Option<String>,
        session: &mut SshSession,
    ) -> Result<(), russh::Error> {
        let waiting = self
            .waiting
            .remove(&id)
            .and_then(|slot| slot.lock().expect("ssh channel lock").take());
        let Some(waiting) = waiting else {
            return session.channel_failure(id);
        };
        session.channel_success(id)?;
        let srv = Arc::clone(&self.srv);
        let running = self.running.clone();
        tokio::spawn(async move {
            let _running = running;
            srv.run_channel(waiting, command).await;
        });
        Ok(())
    }

    /// Answers a request that only means something before the shell starts.
    fn answer(
        &self,
        id: ChannelId,
        session: &mut SshSession,
        apply: impl FnOnce(&mut Session) -> bool,
    ) -> Result<(), russh::Error> {
        let accepted = self.waiting.get(&id).is_some_and(|slot| {
            slot.lock()
                .expect("ssh channel lock")
                .as_mut()
                .is_some_and(|waiting| apply(&mut waiting.sess))
        });
        if accepted {
            session.channel_success(id)
        } else {
            session.channel_failure(id)
        }
    }
}

impl russh::server::Handler for Connection {
    type Error = russh::Error;

    /// Authenticates with the query credentials and feeds the same
    /// source-and-principal limiter as the TCP query port.
    async fn auth_password(&mut self, user: &str, password: &str) -> Result<Auth, russh::Error> {
        self.check_tries()?;
        let base = Arc::clone(&self.srv.base);
        let ip = host_only(&self.remote).to_owned();
        let source_scope = login_failure_scope(&format!("ssh:{}", source_address_key(&ip)), "");
        let principal_scope = login_failure_scope("ssh", user);
        let account_scope = account_password_scope(user);
        let Some(attempt) =
            base.reserve_login_attempt(&[&source_scope, &principal_scope, &account_scope])
        else {
            base.record_auth_failure("ssh", "locked_out");
            return Ok(self.reject());
        };
        let Some(backend) = base.role_backend() else {
            attempt.cancel();
            return Ok(self.reject());
        };
        match backend.authenticate_integration(user, password, &ip).await {
            Ok(principal) => {
                attempt.succeed(&[&principal_scope, &account_scope]);
                self.login = Some((user.to_owned(), principal));
                Ok(Auth::Accept)
            }
            Err(BackendError::IntegrationDenied) => {
                attempt.fail();
                base.record_auth_failure("ssh", "invalid_credentials");
                Ok(self.reject())
            }
            Err(err) => {
                attempt.cancel();
                warn!(error = %err, "query ssh integration login error");
                Ok(self.reject())
            }
        }
    }

    async fn auth_publickey_offered(
        &mut self,
        _user: &str,
        _offer: russh::server::PublicKeyOffer<'_>,
    ) -> Result<Auth, russh::Error> {
        self.check_tries()?;
        Ok(self.reject())
    }

    /// Only an authenticated connection takes one of the shared query slots.
    async fn auth_succeeded(&mut self, _session: &mut SshSession) -> Result<(), russh::Error> {
        self.handshake = None;
        let base = &self.srv.base;
        let Ok(Some(conn_id)) = base.register_conn(&self.remote) else {
            warn!(remote = %self.remote, "query ssh connection refused: too many connections");
            return Err(russh::Error::Disconnect);
        };
        self.query_slot = Some(TaskGuard::new(Arc::clone(base), conn_id));
        self.transport.arm(base.idle_timeout());
        if let Some((user, _)) = &self.login {
            info!(unique_id = %user, remote = %host_only(&self.remote), "query ssh client logged in");
        }
        Ok(())
    }

    async fn channel_open_session(
        &mut self,
        channel: Channel<Msg>,
        reply: ChannelOpenHandle,
        _session: &mut SshSession,
    ) -> Result<(), russh::Error> {
        self.transport.arm(self.srv.base.idle_timeout());
        let Some((username, principal)) = self.login.clone() else {
            return Ok(());
        };
        if !self.srv.quotas.reserve_channel(&self.per_conn) {
            reply.reject(ChannelOpenFailure::ResourceShortage).await;
            return Ok(());
        }
        let id = channel.id();
        let mut sess = Session::new(host_only(&self.remote));
        sess.authed = true;
        sess.username = username;
        sess.principal = principal;
        sess.ssh_model_required = true;
        sess.ssh = Some(Arc::clone(&self.transport));
        let waiting = Arc::new(Mutex::new(Some(WaitingChannel {
            channel,
            sess,
            slot: ChannelSlot {
                quotas: Arc::clone(&self.srv.quotas),
                per_conn: Arc::clone(&self.per_conn),
            },
        })));
        // A channel that never starts a shell or command is closed, not held.
        let expiring = Arc::downgrade(&waiting);
        let srv = Arc::clone(&self.srv);
        let transport = Arc::clone(&self.transport);
        tokio::spawn(async move {
            sleep(srv.setup_timeout).await;
            let expired = expiring
                .upgrade()
                .and_then(|slot| slot.lock().expect("ssh channel lock").take());
            if let Some(expired) = expired {
                // The quota stays taken until the peer confirms, as in Go.
                let _slot = expired.slot;
                let (read, write) = expired.channel.split();
                srv.close_channel(read, write, &transport).await;
            }
        });
        self.waiting.insert(id, waiting);
        reply.accept().await;
        Ok(())
    }

    async fn channel_close(
        &mut self,
        channel: ChannelId,
        _session: &mut SshSession,
    ) -> Result<(), russh::Error> {
        self.waiting.remove(&channel);
        Ok(())
    }

    async fn shell_request(
        &mut self,
        channel: ChannelId,
        session: &mut SshSession,
    ) -> Result<(), russh::Error> {
        self.start(channel, None, session)
    }

    async fn exec_request(
        &mut self,
        channel: ChannelId,
        data: &[u8],
        session: &mut SshSession,
    ) -> Result<(), russh::Error> {
        let command = String::from_utf8_lossy(data).into_owned();
        self.start(channel, Some(command), session)
    }

    async fn env_request(
        &mut self,
        channel: ChannelId,
        name: &str,
        value: &str,
        session: &mut SshSession,
    ) -> Result<(), russh::Error> {
        self.answer(channel, session, |sess| apply_ssh_env(sess, name, value))
    }

    // Terminal requests are accepted and ignored: the protocol is line-based.
    async fn pty_request(
        &mut self,
        channel: ChannelId,
        _term: &str,
        _col_width: u32,
        _row_height: u32,
        _pix_width: u32,
        _pix_height: u32,
        _modes: &[(russh::Pty, u32)],
        session: &mut SshSession,
    ) -> Result<(), russh::Error> {
        self.answer(channel, session, |_| true)
    }

    async fn window_change_request(
        &mut self,
        channel: ChannelId,
        _col_width: u32,
        _row_height: u32,
        _pix_width: u32,
        _pix_height: u32,
        session: &mut SshSession,
    ) -> Result<(), russh::Error> {
        self.answer(channel, session, |_| true)
    }

    async fn x11_request(
        &mut self,
        channel: ChannelId,
        _single_connection: bool,
        _x11_auth_protocol: &str,
        _x11_auth_cookie: &str,
        _x11_screen_number: u32,
        session: &mut SshSession,
    ) -> Result<(), russh::Error> {
        session.channel_failure(channel)
    }

    async fn subsystem_request(
        &mut self,
        channel: ChannelId,
        _name: &str,
        session: &mut SshSession,
    ) -> Result<(), russh::Error> {
        session.channel_failure(channel)
    }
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
