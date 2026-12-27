//! File-transfer listener, token/active/partial registries, file mutations,
//! channel deletion tombstones, orphan sweep, and startup reconciliation (port
//! of `server.go`, `authorization.go`, `quota.go`, `resume.go`, `orphan_sweep.go`,
//! and `reconciliation.go`).

use std::collections::{HashMap, HashSet};
use std::io;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use noxa_auth::source_address_key;
use noxa_store::FileRecord;
use noxa_tlscert::Certificate;
use noxa_traffic::{CountedIo, Counter};
use rustls::ServerConfig;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpListener;
use tokio::sync::{Notify, OwnedSemaphorePermit, RwLock, Semaphore, oneshot, watch};
use tokio_rustls::TlsAcceptor;

use crate::authorization::{AccessGuard, Principal, RequestContext};
use crate::error::Error;
use crate::fs_confined::{
    BlobRoot, blob_path, creatable_name, is_legacy_partial_name, is_resumable_partial_name,
    random_hex, rel_base, rel_parent, resumable_partial_path, sanitize_folder, sanitize_name,
    split_blob_path, valid_sha256,
};
use crate::links::LinkRegistry;
use crate::orphan_sweep::{
    MIN_ORPHAN_GRACE, ORPHAN_SWEEP_INTERVAL, OrphanPolicy, OrphanSweepResult, OrphanSweepState,
};
use crate::quota::{Quota, quota_for};
use crate::ratelimit::{RateLimiter, in_quiet_hours};
use crate::store_trait::FileStore;

/// Default token validity window (60 seconds).
pub const DEFAULT_TOKEN_TTL: Duration = Duration::from_secs(60);

/// Default connection cap when `Config::max_connections == 0`.
pub const DEFAULT_MAX_CONNECTIONS: usize = 128;

/// Maximum unconsumed pending transfer tokens.
pub const MAX_PENDING_TRANSFERS: usize = 16_384;

/// Maximum concurrent active transfers per principal.
pub const MAX_ACTIVE_PER_PRINCIPAL: usize = 8;

/// Maximum unauthenticated connections per source IP (or IPv6 `/64`).
pub const MAX_PREAUTH_PER_SOURCE: usize = 8;

/// How long an untouched resumable partial is kept (24 hours).
pub const RESUMABLE_PARTIAL_TTL: Duration = Duration::from_secs(24 * 3600);

/// How long a crashed legacy single-shot partial is kept (1 hour).
pub const LEGACY_PARTIAL_TTL: Duration = Duration::from_secs(3600);

/// Maximum resumable partials kept per uploader at once.
pub const MAX_RESUMABLE_PARTIALS_PER_UPLOADER: usize = 4;

/// How long a resumed transfer waits for a stale connection to release the partial.
pub const PARTIAL_TAKEOVER_WAIT: Duration = Duration::from_secs(5);

/// Maximum lifetime of one transfer connection (10 minutes).
pub const CONN_TIMEOUT: Duration = Duration::from_secs(10 * 60);

/// Default idle read timeout between upload frames (30 seconds).
pub const DEFAULT_UPLOAD_IDLE_TIMEOUT: Duration = Duration::from_secs(30);

/// Configuration for [`Server`].
pub struct Config {
    pub traffic: Option<Arc<Counter>>,
    pub addr: String,
    pub root_dir: PathBuf,
    pub max_kbps: i32,
    pub max_connections: usize,
    pub quiet_hours_start: i32,
    pub quiet_hours_end: i32,
    pub channel_quota_mb: i64,
    pub user_quota_mb: i64,
    pub max_size_mb: i64,
    pub tls_enabled: bool,
    pub cert: Option<Arc<Certificate>>,
    pub fingerprint: String,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            traffic: None,
            addr: "127.0.0.1:0".to_owned(),
            root_dir: PathBuf::new(),
            max_kbps: 0,
            max_connections: DEFAULT_MAX_CONNECTIONS,
            quiet_hours_start: 0,
            quiet_hours_end: 0,
            channel_quota_mb: 0,
            user_quota_mb: 0,
            max_size_mb: 0,
            tls_enabled: false,
            cert: None,
            fingerprint: String::new(),
        }
    }
}

/// Callback invoked when a transfer completes: `(direction, result)` where
/// `result` is `"ok"` or `"error"`.
pub type TransferCompleteHook = Arc<dyn Fn(&str, &str) + Send + Sync>;

/// Callback invoked after each completed orphan sweep pass.
pub type OrphanSweepHook = Arc<dyn Fn(OrphanSweepResult) + Send + Sync>;

/// Test hook overriding `BlobRoot::rename` during version rotation.
pub type RotateRenameHook = Arc<dyn Fn(&BlobRoot, &str, &str) -> io::Result<()> + Send + Sync>;

/// Test hook overriding `BlobRoot::move_blob`.
pub type MoveBlobHook = Arc<dyn Fn(&BlobRoot, &str, &str) -> Result<(), Error> + Send + Sync>;

/// Test hook overriding physical channel directory removal.
pub type RemoveChannelHook = Arc<dyn Fn(i64) -> Result<(), Error> + Send + Sync>;

/// Pending or active transfer record.
pub(crate) struct Transfer {
    pub revoked: AtomicBool,
    pub principal: Option<Principal>,
    pub id: String,
    pub direction: String,
    pub channel_id: i64,
    pub folder: String,
    pub name: String,
    pub size: i64,
    pub uploader: String,
    pub uploader_quota_mb: i64,
    pub expires: SystemTime,
    pub sha256: String,
    pub partial_path: String,
}

pub(crate) struct ActiveTransfer {
    pub authorization: Arc<Transfer>,
    pub channel_id: i64,
    pub cancel_tx: watch::Sender<bool>,
    pub done_rx: watch::Receiver<bool>,
}

pub(crate) struct PartialUpload {
    pub channel_id: i64,
    pub uploader: String,
    pub size: i64,
    pub active_id: Option<String>,
    pub active_cancel: Option<watch::Sender<bool>>,
    pub released_rx: Option<watch::Receiver<bool>>,
}

pub(crate) struct ChannelCleanup {
    done_rx: watch::Receiver<bool>,
    result: Arc<Mutex<Option<Result<(), String>>>>,
}

pub(crate) struct ServerState {
    pub access_guard: Option<Arc<dyn AccessGuard>>,
    pub transfers: HashMap<[u8; 32], Arc<Transfer>>,
    pub next_transfer_sweep: Option<SystemTime>,
    pub active_transfers: HashMap<String, Arc<ActiveTransfer>>,
    pub deleted_channels: HashMap<i64, ChannelCleanup>,
    pub partials: HashMap<String, PartialUpload>,
    pub sweep: OrphanSweepState,
    pub orphan_policy: OrphanPolicy,
    pub token_ttl: Duration,
    pub upload_idle_timeout: Duration,
    pub on_transfer_complete: Option<TransferCompleteHook>,
    pub on_orphan_sweep: Option<OrphanSweepHook>,
    pub rotate_rename_hook: Option<RotateRenameHook>,
    pub move_blob_hook: Option<MoveBlobHook>,
    pub remove_channel_hook: Option<RemoveChannelHook>,
}

struct LifecycleState {
    started: bool,
    closed: bool,
    accepted: HashMap<u64, watch::Sender<bool>>,
    preauth: HashMap<u64, String>,
    preauth_by_ip: HashMap<String, usize>,
    active_workers: usize,
}

/// Token-authorized file-transfer server.
pub struct Server<S: FileStore> {
    pub(crate) cfg: Config,
    pub(crate) store: Arc<S>,
    port: u16,
    addr_err: Option<String>,
    links: Arc<LinkRegistry>,
    stop_tx: watch::Sender<bool>,
    stop_rx: watch::Receiver<bool>,
    conn_slots: Arc<Semaphore>,
    max_connections: usize,
    next_conn_id: AtomicU64,
    lifecycle_mu: Mutex<LifecycleState>,
    workers_zero: Notify,
    pub(crate) file_ops_mu: RwLock<()>,
    pub(crate) mu: Mutex<ServerState>,
    sweep_mu: tokio::sync::Mutex<()>,
}

/// RAII guard for one admitted TCP or external connection. Guarantees global
/// slot, pre-auth per-IP budget, accepted table, and shutdown wait count never
/// leak on panic or cancellation.
pub(crate) struct ConnectionGuard<S: FileStore> {
    server: Arc<Server<S>>,
    conn_id: u64,
    pub cancel_rx: watch::Receiver<bool>,
    _permit: OwnedSemaphorePermit,
}

impl<S: FileStore> ConnectionGuard<S> {
    pub fn release_preauth(&self) {
        self.server.release_preauth(self.conn_id);
    }

    pub fn cancel_sender(&self) -> Option<watch::Sender<bool>> {
        self.server
            .lifecycle_mu
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .accepted
            .get(&self.conn_id)
            .cloned()
    }
}

impl<S: FileStore> Drop for ConnectionGuard<S> {
    fn drop(&mut self) {
        self.server.release_conn(self.conn_id);
    }
}

/// RAII guard for an active authenticated transfer slot.
pub(crate) struct ActiveTransferGuard<S: FileStore> {
    server: Arc<Server<S>>,
    transfer_id: String,
    done_tx: Option<watch::Sender<bool>>,
    released: bool,
}

impl<S: FileStore> ActiveTransferGuard<S> {
    pub fn release(&mut self) {
        if self.released {
            return;
        }
        self.released = true;
        {
            let mut st = self.server.mu.lock().unwrap_or_else(|e| e.into_inner());
            st.active_transfers.remove(&self.transfer_id);
        }
        if let Some(tx) = self.done_tx.take() {
            let _ = tx.send(true);
        }
    }
}

impl<S: FileStore> Drop for ActiveTransferGuard<S> {
    fn drop(&mut self) {
        self.release();
    }
}

/// RAII guard for exclusive ownership of a resumable partial upload file.
pub(crate) struct PartialClaimGuard<S: FileStore> {
    server: Arc<Server<S>>,
    path: String,
    transfer_id: String,
    released_tx: Option<watch::Sender<bool>>,
}

impl<S: FileStore> Drop for PartialClaimGuard<S> {
    fn drop(&mut self) {
        {
            let mut st = self.server.mu.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(partial) = st.partials.get_mut(&self.path)
                && partial.active_id.as_deref() == Some(self.transfer_id.as_str())
            {
                partial.active_id = None;
                partial.active_cancel = None;
                partial.released_rx = None;
            }
        }
        if let Some(tx) = self.released_tx.take() {
            let _ = tx.send(true);
        }
    }
}

impl<S: FileStore> Server<S> {
    /// Constructs a [`Server`] without opening sockets until [`Self::start`].
    #[must_use]
    pub fn new(mut cfg: Config, store: Arc<S>) -> Arc<Self> {
        if cfg.max_connections == 0 {
            cfg.max_connections = DEFAULT_MAX_CONNECTIONS;
        }
        let max_connections = cfg.max_connections;
        let (port, addr_err) = match parse_listen_port(&cfg.addr) {
            Ok(p) => (p, None),
            Err(e) => (0, Some(e)),
        };
        let links = Arc::new(LinkRegistry::new(&cfg.root_dir));
        let (stop_tx, stop_rx) = watch::channel(false);

        Arc::new(Self {
            cfg,
            store,
            port,
            addr_err,
            links,
            stop_tx,
            stop_rx,
            conn_slots: Arc::new(Semaphore::new(max_connections)),
            max_connections,
            next_conn_id: AtomicU64::new(1),
            lifecycle_mu: Mutex::new(LifecycleState {
                started: false,
                closed: false,
                accepted: HashMap::new(),
                preauth: HashMap::new(),
                preauth_by_ip: HashMap::new(),
                active_workers: 0,
            }),
            workers_zero: Notify::new(),
            file_ops_mu: RwLock::new(()),
            mu: Mutex::new(ServerState {
                access_guard: None,
                transfers: HashMap::new(),
                next_transfer_sweep: None,
                active_transfers: HashMap::new(),
                deleted_channels: HashMap::new(),
                partials: HashMap::new(),
                sweep: OrphanSweepState::default(),
                orphan_policy: OrphanPolicy::default(),
                token_ttl: DEFAULT_TOKEN_TTL,
                upload_idle_timeout: DEFAULT_UPLOAD_IDLE_TIMEOUT,
                on_transfer_complete: None,
                on_orphan_sweep: None,
                rotate_rename_hook: None,
                move_blob_hook: None,
                remove_channel_hook: None,
            }),
            sweep_mu: tokio::sync::Mutex::new(()),
        })
    }

    /// Configured file-transfer TCP port.
    #[must_use]
    pub const fn port(&self) -> u16 {
        self.port
    }

    /// Configured max connection slots.
    #[must_use]
    pub const fn max_connections(&self) -> usize {
        self.max_connections
    }

    /// SHA-256 fingerprint of the TLS certificate, or `""` when TLS is disabled.
    #[must_use]
    pub fn fingerprint(&self) -> &str {
        if !self.cfg.tls_enabled {
            return "";
        }
        &self.cfg.fingerprint
    }

    /// Root storage directory.
    #[must_use]
    pub fn root_dir(&self) -> &PathBuf {
        &self.cfg.root_dir
    }

    /// Expiring download-link registry.
    #[must_use]
    pub fn links(&self) -> &Arc<LinkRegistry> {
        &self.links
    }

    /// Installs an [`AccessGuard`] for transfers and download links.
    pub fn set_access_guard(&self, guard: Option<Arc<dyn AccessGuard>>) {
        self.mu
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .access_guard = guard.clone();
        self.links.set_access_guard(guard);
    }

    pub fn set_on_transfer_complete(&self, hook: Option<TransferCompleteHook>) {
        self.mu
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .on_transfer_complete = hook;
    }

    pub fn set_on_orphan_sweep(&self, hook: Option<OrphanSweepHook>) {
        self.mu
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .on_orphan_sweep = hook;
    }

    pub fn set_orphan_policy(&self, policy: OrphanPolicy) {
        self.mu
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .orphan_policy = policy.normalized();
    }

    pub fn set_token_ttl(&self, ttl: Duration) {
        self.mu.lock().unwrap_or_else(|e| e.into_inner()).token_ttl = ttl;
    }

    pub fn set_upload_idle_timeout(&self, timeout: Duration) {
        self.mu
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .upload_idle_timeout = timeout;
    }

    pub fn set_rotate_rename_hook(&self, hook: Option<RotateRenameHook>) {
        self.mu
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .rotate_rename_hook = hook;
    }

    pub fn set_move_blob_hook(&self, hook: Option<MoveBlobHook>) {
        self.mu
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .move_blob_hook = hook;
    }

    pub fn set_remove_channel_hook(&self, hook: Option<RemoveChannelHook>) {
        self.mu
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove_channel_hook = hook;
    }

    /// Number of unconsumed pending transfer tokens.
    #[must_use]
    pub fn pending_count(&self) -> usize {
        self.mu
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .transfers
            .len()
    }

    /// Number of currently accepted connections.
    #[must_use]
    pub fn accepted_count(&self) -> usize {
        self.lifecycle_mu
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .accepted
            .len()
    }

    /// Number of tracked resumable partials.
    #[must_use]
    pub fn partial_count(&self) -> usize {
        self.mu
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .partials
            .len()
    }

    /// Reports whether a live transfer is actively writing `rel_path`.
    #[must_use]
    pub fn partial_in_use(&self, rel_path: &str) -> bool {
        self.mu
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .partials
            .get(rel_path)
            .is_some_and(|p| p.active_id.is_some())
    }

    /// Returns the absolute on-disk path for a channel file.
    #[must_use]
    pub fn file_path(&self, channel_id: i64, folder: &str, name: &str) -> PathBuf {
        self.cfg.root_dir.join(blob_path(channel_id, folder, name))
    }

    pub(crate) fn open_blob_root(&self) -> Result<BlobRoot, Error> {
        BlobRoot::open_or_create(&self.cfg.root_dir)
    }

    /// Verifies the storage root exists and is writable at startup.
    pub fn check_root(&self) -> Result<(), Error> {
        let root = self.open_blob_root()?;
        let probe_id = random_hex(8)?;
        let probe = format!(".writetest-{probe_id}");
        let mut f = root.create_exclusive(&probe).map_err(|e| {
            Error::other(format!(
                "file root {} is not writable: {e}",
                self.cfg.root_dir.display()
            ))
        })?;
        use std::io::Write;
        if let Err(e) = f.write_all(b"ok") {
            drop(f);
            let _ = root.remove_file(&probe);
            return Err(Error::other(format!(
                "file root {} is not writable: {e}",
                self.cfg.root_dir.display()
            )));
        }
        drop(f);
        let _ = root.remove_file(&probe);
        Ok(())
    }

    pub(crate) fn limiter_for(&self, hour: i32) -> RateLimiter {
        if in_quiet_hours(hour, self.cfg.quiet_hours_start, self.cfg.quiet_hours_end) {
            RateLimiter::new(0)
        } else {
            RateLimiter::new(self.cfg.max_kbps)
        }
    }

    pub(crate) fn channel_deleted(&self, channel_id: i64) -> bool {
        self.mu
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .deleted_channels
            .contains_key(&channel_id)
    }

    pub(crate) async fn check_file_owner(
        &self,
        ctx: &RequestContext,
        scope: i64,
        folder: &str,
        name: &str,
    ) -> Result<(), Error> {
        let guarded = self
            .mu
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .access_guard
            .is_some();
        if !guarded {
            return Ok(());
        }
        let rec = match self.store.get_file(scope, folder, name).await {
            Ok(r) => r,
            Err(e) if e.is_file_not_found() => return Ok(()),
            Err(e) => return Err(e),
        };
        let Some(ref rights) = ctx.mutation_rights else {
            return Err(Error::AccessRevoked);
        };
        if rights.scope != scope
            || (!rights.manage_others
                && (rights.uploader.is_empty() || rights.uploader != rec.uploader))
        {
            return Err(Error::AccessRevoked);
        }
        Ok(())
    }

    pub(crate) async fn with_transfer_access<'a, F>(
        &'a self,
        ctx: RequestContext,
        tr: &'a Arc<Transfer>,
        effect: F,
    ) -> Result<(), Error>
    where
        F: FnOnce(RequestContext) -> crate::authorization::BoxFuture<'a, Result<(), Error>>
            + Send
            + 'a,
    {
        if tr.revoked.load(Ordering::SeqCst) {
            return Err(Error::AccessRevoked);
        }
        let guard = self
            .mu
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .access_guard
            .clone();
        let Some(guard) = guard else {
            return effect(ctx).await;
        };
        let Some(ref principal) = tr.principal else {
            return Err(Error::AccessRevoked);
        };
        let tr_check = Arc::clone(tr);
        guard
            .authorize(
                ctx.with_transfer_folder(tr.folder.clone()),
                principal.clone(),
                tr.channel_id,
                &tr.direction,
                Box::new(move |inner_ctx| {
                    Box::pin(async move {
                        if tr_check.revoked.load(Ordering::SeqCst) {
                            return Err(Error::AccessRevoked);
                        }
                        effect(inner_ctx).await
                    })
                }),
            )
            .await
    }

    /// Resolves the per-channel quota state. Scope 0 is global/DM storage and
    /// is never charged against a channel quota.
    pub async fn channel_quota_state(&self, channel_id: i64) -> Result<Quota, Error> {
        if channel_id == 0 {
            return Ok(Quota::default());
        }
        let used = self.store.channel_file_usage(channel_id).await?;
        Ok(quota_for(used, self.cfg.channel_quota_mb))
    }

    /// Resolves the per-uploader server-wide quota state.
    pub async fn uploader_quota_state(
        &self,
        uploader: &str,
        limit_mb: i64,
    ) -> Result<Quota, Error> {
        if limit_mb <= 0 || uploader.is_empty() {
            return Ok(Quota::default());
        }
        let used = self.store.uploader_file_usage(uploader).await?;
        Ok(quota_for(used, limit_mb))
    }

    /// Returns `(used_bytes, limit_bytes)` for `channel_id`.
    pub async fn channel_quota(&self, channel_id: i64) -> Result<(i64, i64), Error> {
        let q = self.channel_quota_state(channel_id).await?;
        Ok((q.used, q.limit))
    }

    /// Issues a single-use upload token after validating name, folder, size,
    /// ownership, and both quota axes.
    #[allow(clippy::too_many_arguments)]
    pub async fn init_upload(
        &self,
        ctx: &RequestContext,
        channel_id: i64,
        folder: &str,
        name: &str,
        size: i64,
        uploader: &str,
        uploader_quota_mb: i64,
    ) -> Result<(String, String), Error> {
        self.init_upload_inner(
            ctx,
            channel_id,
            folder,
            name,
            size,
            uploader,
            uploader_quota_mb,
            None,
        )
        .await
    }

    /// Issues a resumable upload token for a client declaring the file's
    /// SHA-256. Returns `(transfer_id, token, resume_offset, resumable)`.
    /// Falls back to a single-shot upload when partial limits or channel/uploader
    /// quotas would be exceeded.
    #[allow(clippy::too_many_arguments)]
    pub async fn init_resumable_upload(
        &self,
        ctx: &RequestContext,
        channel_id: i64,
        folder: &str,
        name: &str,
        size: i64,
        uploader: &str,
        uploader_quota_mb: i64,
        sum: &str,
    ) -> Result<(String, String, i64, bool), Error> {
        if !valid_sha256(sum) || uploader.is_empty() {
            let (id, token) = self
                .init_upload(
                    ctx,
                    channel_id,
                    folder,
                    name,
                    size,
                    uploader,
                    uploader_quota_mb,
                )
                .await?;
            return Ok((id, token, 0, false));
        }
        let sum_lower = sum.to_ascii_lowercase();
        let clean_name = sanitize_name(name)?;
        let clean_folder = sanitize_folder(folder)?;
        let path = resumable_partial_path(
            channel_id,
            &clean_folder,
            &clean_name,
            uploader,
            size,
            &sum_lower,
        );

        let mut offset = 0i64;
        let mut resumable = false;
        if !self
            .partial_is_stored_file(channel_id, &clean_folder, &path)
            .await
        {
            let mut channel_free = -1i64;
            if self.cfg.channel_quota_mb > 0 && channel_id != 0 {
                channel_free = 0;
                if let Ok(q) = self.channel_quota_state(channel_id).await {
                    channel_free = (q.limit - q.used).max(0);
                }
            }
            let effective_uploader_quota = if self.cfg.user_quota_mb > 0
                && (uploader_quota_mb <= 0 || self.cfg.user_quota_mb < uploader_quota_mb)
            {
                self.cfg.user_quota_mb
            } else {
                uploader_quota_mb
            };
            let (held, ok) = self.partial_offset(
                channel_id,
                &path,
                uploader,
                size,
                effective_uploader_quota,
                channel_free,
            );
            offset = held;
            resumable = ok;
        }
        let resume_meta = resumable.then_some((sum_lower, path));
        match self
            .init_upload_inner(
                ctx,
                channel_id,
                folder,
                name,
                size,
                uploader,
                uploader_quota_mb,
                resume_meta,
            )
            .await
        {
            Ok((id, token)) => Ok((id, token, if resumable { offset } else { 0 }, resumable)),
            Err(err) => {
                self.prune_idle_partials(uploader, SystemTime::now());
                Err(err)
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn init_upload_inner(
        &self,
        ctx: &RequestContext,
        channel_id: i64,
        folder: &str,
        name: &str,
        size: i64,
        uploader: &str,
        mut uploader_quota_mb: i64,
        resume_meta: Option<(String, String)>,
    ) -> Result<(String, String), Error> {
        if self.cfg.user_quota_mb > 0
            && (uploader_quota_mb <= 0 || self.cfg.user_quota_mb < uploader_quota_mb)
        {
            uploader_quota_mb = self.cfg.user_quota_mb;
        }
        if self.channel_deleted(channel_id) {
            return Err(Error::ChannelDeleted(None));
        }
        let name = creatable_name(name)?;
        let folder = sanitize_folder(folder)?;
        if size <= 0 {
            return Err(Error::too_large("size must be positive"));
        }
        if self.cfg.max_size_mb > 0 && size > (self.cfg.max_size_mb << 20) {
            return Err(Error::too_large(format!(
                "{size} bytes exceeds the {} MiB limit",
                self.cfg.max_size_mb
            )));
        }

        let _ops_write = self.file_ops_mu.write().await;
        self.check_file_owner(ctx, channel_id, &folder, &name)
            .await?;

        if self.cfg.channel_quota_mb > 0 {
            let q = self
                .channel_quota_state(channel_id)
                .await
                .map_err(|e| Error::other(format!("checking channel quota: {e}")))?;
            if q.exceeded(size) {
                return Err(Error::quota_exceeded(self.cfg.channel_quota_mb));
            }
        }
        if uploader_quota_mb > 0 {
            let q = self
                .uploader_quota_state(uploader, uploader_quota_mb)
                .await
                .map_err(|e| Error::other(format!("checking upload quota: {e}")))?;
            if q.exceeded(size) {
                return Err(Error::uploader_quota_exceeded(uploader_quota_mb));
            }
        }

        let (sha256, partial_path) = resume_meta.unwrap_or_default();
        self.register_transfer(Transfer {
            revoked: AtomicBool::new(false),
            principal: ctx.principal.clone(),
            id: String::new(),
            direction: "upload".to_owned(),
            channel_id,
            folder,
            name,
            size,
            uploader: uploader.to_owned(),
            uploader_quota_mb,
            expires: SystemTime::UNIX_EPOCH,
            sha256,
            partial_path,
        })
    }

    /// Issues a single-use download token for an existing file.
    pub async fn init_download(
        &self,
        ctx: &RequestContext,
        channel_id: i64,
        folder: &str,
        name: &str,
    ) -> Result<(String, String), Error> {
        let name = sanitize_name(name)?;
        let folder = sanitize_folder(folder)?;
        let rec = self.store.get_file(channel_id, &folder, &name).await?;
        self.register_transfer(Transfer {
            revoked: AtomicBool::new(false),
            principal: ctx.principal.clone(),
            id: String::new(),
            direction: "download".to_owned(),
            channel_id,
            folder,
            name: rec.name,
            size: rec.size,
            uploader: String::new(),
            uploader_quota_mb: 0,
            expires: SystemTime::UNIX_EPOCH,
            sha256: String::new(),
            partial_path: String::new(),
        })
    }

    pub(crate) async fn partial_is_stored_file(
        &self,
        channel_id: i64,
        folder: &str,
        path: &str,
    ) -> bool {
        !matches!(
            self.store
                .get_file(channel_id, folder, rel_base(path))
                .await,
            Err(e) if e.is_file_not_found()
        )
    }

    fn partial_offset(
        &self,
        channel_id: i64,
        path: &str,
        uploader: &str,
        size: i64,
        uploader_quota_mb: i64,
        channel_free: i64,
    ) -> (i64, bool) {
        if channel_free >= 0 {
            self.prune_idle_partials("", SystemTime::now());
        } else {
            self.prune_idle_partials(uploader, SystemTime::now());
        }
        let mut held = 0i64;
        if let Ok(root) = self.open_blob_root()
            && let Ok(info) = root.lstat(path)
            && !info.file_type().is_symlink()
            && info.is_file()
        {
            held = i64::try_from(info.len()).unwrap_or(i64::MAX);
            if held > size {
                let _ = root.remove_file(path);
                held = 0;
            }
        }
        let mut st = self.mu.lock().unwrap_or_else(|e| e.into_inner());
        if st.deleted_channels.contains_key(&channel_id) {
            return (0, false);
        }
        let mut count = 0usize;
        let mut other_bytes = 0i64;
        let mut channel_bytes = 0i64;
        for (p, partial) in &st.partials {
            if p == path {
                continue;
            }
            if partial.channel_id == channel_id {
                channel_bytes = channel_bytes.saturating_add(partial.size);
            }
            if partial.uploader != uploader {
                continue;
            }
            count += 1;
            other_bytes = other_bytes.saturating_add(partial.size);
        }
        if count >= MAX_RESUMABLE_PARTIALS_PER_UPLOADER {
            return (0, false);
        }
        if channel_free >= 0 && (size > channel_free || channel_bytes > channel_free - size) {
            return (0, false);
        }
        if uploader_quota_mb > 0 {
            let limit = if uploader_quota_mb <= (i64::MAX >> 20) {
                uploader_quota_mb << 20
            } else {
                i64::MAX
            };
            if size > limit || other_bytes > limit - size {
                return (0, false);
            }
        }
        st.partials
            .entry(path.to_owned())
            .or_insert_with(|| PartialUpload {
                channel_id,
                uploader: uploader.to_owned(),
                size,
                active_id: None,
                active_cancel: None,
                released_rx: None,
            });
        (held, true)
    }

    pub fn prune_idle_partials(&self, uploader: &str, now: SystemTime) {
        let candidates: Vec<String> = {
            let st = self.mu.lock().unwrap_or_else(|e| e.into_inner());
            st.partials
                .iter()
                .filter(|(p, partial)| {
                    (uploader.is_empty() || partial.uploader == uploader)
                        && partial.active_id.is_none()
                        && !pending_token_for_locked(&st, p, now)
                })
                .map(|(p, _)| p.clone())
                .collect()
        };
        if candidates.is_empty() {
            return;
        }
        let Ok(root) = self.open_blob_root() else {
            return;
        };
        let gone: Vec<String> = candidates
            .into_iter()
            .filter(|p| {
                matches!(
                    root.lstat(p),
                    Err(e) if e.kind() == io::ErrorKind::NotFound
                )
            })
            .collect();
        if gone.is_empty() {
            return;
        }
        let mut st = self.mu.lock().unwrap_or_else(|e| e.into_inner());
        for p in gone {
            let remove = st.partials.get(&p).is_some_and(|partial| {
                partial.active_id.is_none() && !pending_token_for_locked(&st, &p, now)
            });
            if remove {
                st.partials.remove(&p);
            }
        }
    }

    pub(crate) fn forget_partial(&self, path: &str) {
        self.mu
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .partials
            .remove(path);
    }

    pub(crate) async fn claim_partial(
        self: &Arc<Self>,
        tr: &Transfer,
        cancel_tx: watch::Sender<bool>,
    ) -> Result<PartialClaimGuard<S>, Error> {
        let (prev_id, prev_cancel, prev_released) = {
            let mut st = self.mu.lock().unwrap_or_else(|e| e.into_inner());
            let partial = st
                .partials
                .entry(tr.partial_path.clone())
                .or_insert_with(|| PartialUpload {
                    channel_id: tr.channel_id,
                    uploader: tr.uploader.clone(),
                    size: tr.size,
                    active_id: None,
                    active_cancel: None,
                    released_rx: None,
                });
            if partial.uploader != tr.uploader {
                return Err(Error::AccessRevoked);
            }
            (
                partial.active_id.clone(),
                partial.active_cancel.clone(),
                partial.released_rx.clone(),
            )
        };

        if let (Some(pid), Some(mut rx)) = (prev_id.as_ref(), prev_released)
            && pid != &tr.id
        {
            if let Some(cancel) = prev_cancel {
                let _ = cancel.send(true);
            }
            let wait_res = tokio::time::timeout(PARTIAL_TAKEOVER_WAIT, async {
                let _ = rx.wait_for(|&done| done).await;
            })
            .await;
            if wait_res.is_err() {
                return Err(Error::UploadInProgress);
            }
        }

        let (released_tx, released_rx) = watch::channel(false);
        {
            let mut st = self.mu.lock().unwrap_or_else(|e| e.into_inner());
            let partial = st
                .partials
                .entry(tr.partial_path.clone())
                .or_insert_with(|| PartialUpload {
                    channel_id: tr.channel_id,
                    uploader: tr.uploader.clone(),
                    size: tr.size,
                    active_id: None,
                    active_cancel: None,
                    released_rx: None,
                });
            if partial.active_id.is_some() && partial.active_id != prev_id {
                return Err(Error::UploadInProgress);
            }
            partial.active_id = Some(tr.id.clone());
            partial.active_cancel = Some(cancel_tx);
            partial.released_rx = Some(released_rx);
        }

        Ok(PartialClaimGuard {
            server: Arc::clone(self),
            path: tr.partial_path.clone(),
            transfer_id: tr.id.clone(),
            released_tx: Some(released_tx),
        })
    }

    fn register_transfer(&self, mut tr: Transfer) -> Result<(String, String), Error> {
        let id = random_hex(8)?;
        let token = random_hex(16)?;
        let digest = token_digest(&token);
        let now = SystemTime::now();

        let mut st = self.mu.lock().unwrap_or_else(|e| e.into_inner());
        if st.deleted_channels.contains_key(&tr.channel_id) {
            return Err(Error::ChannelDeleted(None));
        }
        let ttl = st.token_ttl;
        let should_sweep = st.next_transfer_sweep.is_none_or(|next| now >= next)
            || st.transfers.len() >= MAX_PENDING_TRANSFERS;
        if should_sweep {
            st.transfers.retain(|_, t| now <= t.expires);
            st.next_transfer_sweep = Some(now + ttl);
        }
        if st.transfers.len() >= MAX_PENDING_TRANSFERS {
            return Err(Error::TooManyPendingTransfers);
        }
        tr.id = id.clone();
        tr.expires = now + ttl;
        st.transfers.insert(digest, Arc::new(tr));
        Ok((id, token))
    }

    /// Expires all pending tokens immediately (test helper mirroring Go's direct map access).
    pub fn expire_all_pending_tokens(&self) {
        let past = SystemTime::UNIX_EPOCH;
        let mut st = self.mu.lock().unwrap_or_else(|e| e.into_inner());
        let old = std::mem::take(&mut st.transfers);
        for (k, tr) in old {
            st.transfers.insert(
                k,
                Arc::new(Transfer {
                    revoked: AtomicBool::new(tr.revoked.load(Ordering::SeqCst)),
                    principal: tr.principal.clone(),
                    id: tr.id.clone(),
                    direction: tr.direction.clone(),
                    channel_id: tr.channel_id,
                    folder: tr.folder.clone(),
                    name: tr.name.clone(),
                    size: tr.size,
                    uploader: tr.uploader.clone(),
                    uploader_quota_mb: tr.uploader_quota_mb,
                    expires: past,
                    sha256: tr.sha256.clone(),
                    partial_path: tr.partial_path.clone(),
                }),
            );
        }
    }

    pub(crate) fn consume_locked(
        st: &mut ServerState,
        token: &str,
        transfer_id: &str,
    ) -> Result<Arc<Transfer>, Error> {
        let digest = token_digest(token);
        let tr = st.transfers.remove(&digest);
        let deleted = tr
            .as_ref()
            .is_some_and(|t| st.deleted_channels.contains_key(&t.channel_id));
        let Some(tr) = tr else {
            return Err(Error::other("invalid transfer token"));
        };
        if !constant_time_str_eq(&tr.id, transfer_id) {
            return Err(Error::other("invalid transfer token"));
        }
        if deleted {
            return Err(Error::ChannelDeleted(None));
        }
        if SystemTime::now() > tr.expires {
            return Err(Error::other("transfer token expired"));
        }
        Ok(tr)
    }

    pub(crate) fn activate_transfer_locked(
        self: &Arc<Self>,
        st: &mut ServerState,
        tr: &Arc<Transfer>,
        cancel_tx: watch::Sender<bool>,
    ) -> Result<ActiveTransferGuard<S>, Error> {
        if st.deleted_channels.contains_key(&tr.channel_id) {
            return Err(Error::ChannelDeleted(None));
        }
        if let Some(ref principal) = tr.principal {
            let key = principal.key();
            let count = st
                .active_transfers
                .values()
                .filter(|a| {
                    a.authorization
                        .principal
                        .as_ref()
                        .is_some_and(|p| p.key() == key)
                })
                .count();
            if count >= MAX_ACTIVE_PER_PRINCIPAL {
                return Err(Error::TooManyActiveTransfers);
            }
        }
        let (done_tx, done_rx) = watch::channel(false);
        let active = Arc::new(ActiveTransfer {
            authorization: Arc::clone(tr),
            channel_id: tr.channel_id,
            cancel_tx,
            done_rx,
        });
        st.active_transfers.insert(tr.id.clone(), active);
        Ok(ActiveTransferGuard {
            server: Arc::clone(self),
            transfer_id: tr.id.clone(),
            done_tx: Some(done_tx),
            released: false,
        })
    }

    /// Consumes a token and registers it as active inside the same policy lease.
    pub(crate) async fn begin_transfer(
        self: &Arc<Self>,
        token: &str,
        transfer_id: &str,
        cancel_tx: watch::Sender<bool>,
    ) -> Result<(Arc<Transfer>, ActiveTransferGuard<S>), Error> {
        let tr = {
            let st = self.mu.lock().unwrap_or_else(|e| e.into_inner());
            st.transfers.get(&token_digest(token)).cloned()
        };
        let Some(tr) = tr else {
            return Err(Error::other("invalid transfer token"));
        };
        let slot: Arc<Mutex<Option<ActiveTransferGuard<S>>>> = Arc::new(Mutex::new(None));
        let slot_cb = Arc::clone(&slot);
        let token_owned = token.to_owned();
        let id_owned = transfer_id.to_owned();
        let this = Arc::clone(self);
        self.with_transfer_access(RequestContext::new(), &tr, move |_| {
            Box::pin(async move {
                let mut st = this.mu.lock().unwrap_or_else(|e| e.into_inner());
                let consumed = Self::consume_locked(&mut st, &token_owned, &id_owned)?;
                let guard = this.activate_transfer_locked(&mut st, &consumed, cancel_tx)?;
                *slot_cb.lock().unwrap_or_else(|e| e.into_inner()) = Some(guard);
                Ok(())
            })
        })
        .await?;
        let active = slot
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
            .ok_or_else(|| Error::other("invalid transfer token"))?;
        Ok((tr, active))
    }

    /// Revokes all pending transfers, active transfers, and download links for
    /// which `allowed` returns `false`.
    pub async fn revoke_transfers<F>(&self, allowed: F)
    where
        F: Fn(&Principal, i64, &str) -> bool,
    {
        let cancels: Vec<watch::Sender<bool>> = {
            let _ops_write = self.file_ops_mu.write().await;
            let mut st = self.mu.lock().unwrap_or_else(|e| e.into_inner());
            st.transfers.retain(|_, tr| {
                let keep = tr
                    .principal
                    .as_ref()
                    .is_some_and(|p| allowed(p, tr.channel_id, &tr.direction));
                if !keep {
                    tr.revoked.store(true, Ordering::SeqCst);
                }
                keep
            });
            let mut to_cancel = Vec::new();
            for active in st.active_transfers.values() {
                let tr = &active.authorization;
                let keep = tr
                    .principal
                    .as_ref()
                    .is_some_and(|p| allowed(p, tr.channel_id, &tr.direction));
                if !keep {
                    tr.revoked.store(true, Ordering::SeqCst);
                    to_cancel.push(active.cancel_tx.clone());
                }
            }
            to_cancel
        };
        for tx in cancels {
            let _ = tx.send(true);
        }
        self.links.revoke_access(allowed).await;
    }

    /// Lists files in one folder of a channel.
    pub async fn list_files(
        &self,
        channel_id: i64,
        folder: &str,
    ) -> Result<Vec<FileRecord>, Error> {
        let folder = sanitize_folder(folder)?;
        self.store.list_files(channel_id, &folder).await
    }

    /// Lists non-empty virtual folders in a channel.
    pub async fn list_file_folders(&self, channel_id: i64) -> Result<Vec<String>, Error> {
        self.store.list_file_folders(channel_id).await
    }

    /// Lists rotated versions of a file.
    pub async fn list_file_versions(
        &self,
        channel_id: i64,
        folder: &str,
        name: &str,
    ) -> Result<Vec<FileRecord>, Error> {
        let name = sanitize_name(name)?;
        let folder = sanitize_folder(folder)?;
        self.store
            .list_file_versions(channel_id, &folder, &name)
            .await
    }

    /// Returns one file record.
    pub async fn get_file(
        &self,
        channel_id: i64,
        folder: &str,
        name: &str,
    ) -> Result<FileRecord, Error> {
        let name = sanitize_name(name)?;
        let folder = sanitize_folder(folder)?;
        self.store.get_file(channel_id, &folder, &name).await
    }

    /// Removes a file record and its blob, pruning empty directories.
    pub async fn delete_file(
        &self,
        ctx: &RequestContext,
        channel_id: i64,
        folder: &str,
        name: &str,
    ) -> Result<(), Error> {
        let name = sanitize_name(name)?;
        let folder = sanitize_folder(folder)?;
        let _ops_write = self.file_ops_mu.write().await;
        self.check_file_owner(ctx, channel_id, &folder, &name)
            .await?;
        self.store.delete_file(channel_id, &folder, &name).await?;
        match self.open_blob_root() {
            Ok(root) => {
                let rel = blob_path(channel_id, &folder, &name);
                if let Err(e) = root.remove_file(&rel)
                    && e.kind() != io::ErrorKind::NotFound
                {
                    tracing::warn!(channel_id, name, error = %e, "removing file blob failed");
                }
                root.prune_empty_dirs(rel_parent(&rel));
            }
            Err(e) => {
                tracing::warn!(channel_id, name, error = %e, "opening file root failed while removing blob");
            }
        }
        Ok(())
    }

    /// Removes every file of one non-root virtual folder and its on-disk directory.
    pub async fn delete_folder(&self, channel_id: i64, folder: &str) -> Result<(), Error> {
        let folder = sanitize_folder(folder)?;
        if folder.is_empty() {
            return Err(Error::invalid_name("refusing to delete a scope root"));
        }
        let cancels: Vec<watch::Sender<bool>> = {
            let mut st = self.mu.lock().unwrap_or_else(|e| e.into_inner());
            st.transfers
                .retain(|_, tr| !(tr.channel_id == channel_id && tr.folder == folder));
            let mut to_cancel = Vec::new();
            for active in st.active_transfers.values() {
                if active.channel_id == channel_id && active.authorization.folder == folder {
                    to_cancel.push(active.cancel_tx.clone());
                }
            }
            let folder_prefix = format!("{channel_id}/{folder}/");
            st.partials.retain(|path, partial| {
                if partial.channel_id == channel_id && path.starts_with(&folder_prefix) {
                    if let Some(ref c) = partial.active_cancel {
                        to_cancel.push(c.clone());
                    }
                    false
                } else {
                    true
                }
            });
            to_cancel
        };
        for tx in cancels {
            let _ = tx.send(true);
        }

        let _ops_write = self.file_ops_mu.write().await;
        let files = self.store.list_files(channel_id, &folder).await?;
        for rec in files {
            match self.store.delete_file(channel_id, &folder, &rec.name).await {
                Ok(()) => {}
                Err(e) if e.is_file_not_found() => {}
                Err(e) => return Err(e),
            }
        }
        let root = self
            .open_blob_root()
            .map_err(|e| Error::other(format!("opening file root for folder cleanup: {e}")))?;
        let dir_rel = format!("{channel_id}/{folder}");
        root.remove_all(&dir_rel)
            .map_err(|e| Error::other(format!("removing folder {channel_id}:{folder}: {e}")))?;
        Ok(())
    }

    /// Renames/moves a file within the same channel.
    pub async fn rename_file(
        &self,
        ctx: &RequestContext,
        channel_id: i64,
        folder: &str,
        name: &str,
        new_folder: &str,
        new_name: &str,
    ) -> Result<(), Error> {
        self.move_file(
            ctx, channel_id, folder, name, channel_id, new_folder, new_name,
        )
        .await
    }

    /// Relocates a file and its blob, possibly across channels, enforcing quotas,
    /// dedup hard-linking, alias protection, and metadata rollback on disk error.
    #[allow(clippy::too_many_arguments)]
    pub async fn move_file(
        &self,
        ctx: &RequestContext,
        channel_id: i64,
        folder: &str,
        name: &str,
        mut new_channel_id: i64,
        new_folder: &str,
        new_name: &str,
    ) -> Result<(), Error> {
        let name = sanitize_name(name)?;
        let new_name = creatable_name(new_name)?;
        let folder = sanitize_folder(folder)?;
        let new_folder = sanitize_folder(new_folder)?;
        if new_channel_id == 0 {
            new_channel_id = channel_id;
        }
        let _ops_write = self.file_ops_mu.write().await;
        self.check_file_owner(ctx, channel_id, &folder, &name)
            .await?;
        if self.channel_deleted(channel_id) || self.channel_deleted(new_channel_id) {
            return Err(Error::ChannelDeleted(None));
        }
        if channel_id == new_channel_id && folder == new_folder && name == new_name {
            return Err(Error::other("nothing to rename"));
        }
        if channel_id != new_channel_id {
            self.check_move_quota(channel_id, &folder, &name, new_channel_id)
                .await?;
        }
        match self
            .store
            .get_file(new_channel_id, &new_folder, &new_name)
            .await
        {
            Ok(_) => {
                return Err(Error::FileExists(new_name));
            }
            Err(e) if e.is_file_not_found() => {}
            Err(e) => return Err(Error::other(format!("checking move destination: {e}"))),
        }

        let root = self.open_blob_root()?;
        let old_path = blob_path(channel_id, &folder, &name);
        let new_path = blob_path(new_channel_id, &new_folder, &new_name);

        let result = async {
            root.mkdir_all(rel_parent(&new_path))
                .map_err(|e| Error::other(format!("creating target folder: {e}")))?;
            self.store
                .move_file(
                    channel_id,
                    &folder,
                    &name,
                    new_channel_id,
                    &new_folder,
                    &new_name,
                )
                .await?;
            if let Err(err) = self
                .place_moved_blob(
                    &root,
                    channel_id,
                    new_channel_id,
                    &new_folder,
                    &new_name,
                    &old_path,
                    &new_path,
                )
                .await
            {
                let rb = tokio::time::timeout(
                    Duration::from_secs(5),
                    self.store.move_file(
                        new_channel_id,
                        &new_folder,
                        &new_name,
                        channel_id,
                        &folder,
                        &name,
                    ),
                )
                .await;
                match rb {
                    Ok(Ok(())) => return Err(Error::other(format!("moving file blob: {err}"))),
                    Ok(Err(rb_err)) => {
                        return Err(Error::other(format!(
                            "moving file blob: {err} (metadata rollback failed: {rb_err})"
                        )));
                    }
                    Err(_) => {
                        return Err(Error::other(format!(
                            "moving file blob: {err} (metadata rollback timed out)"
                        )));
                    }
                }
            }
            Ok(())
        }
        .await;

        root.prune_empty_dirs(rel_parent(&new_path));
        root.prune_empty_dirs(rel_parent(&old_path));
        result
    }

    async fn check_move_quota(
        &self,
        source: i64,
        folder: &str,
        name: &str,
        target: i64,
    ) -> Result<(), Error> {
        if self.cfg.channel_quota_mb <= 0 && self.cfg.user_quota_mb <= 0 {
            return Ok(());
        }
        let rec = self.store.get_file(source, folder, name).await?;
        let (channel_content, uploader_content) = self
            .store
            .file_content_usage(target, &rec.sha256, &rec.uploader)
            .await
            .map_err(|e| Error::other(format!("checking target content usage: {e}")))?;
        if self.cfg.channel_quota_mb > 0 {
            let q = self
                .channel_quota_state(target)
                .await
                .map_err(|e| Error::other(format!("checking target channel quota: {e}")))?;
            if q.exceeded((rec.size - channel_content).max(0)) {
                return Err(Error::quota_exceeded(self.cfg.channel_quota_mb));
            }
        }
        if self.cfg.user_quota_mb > 0 {
            let mut q = self
                .uploader_quota_state(&rec.uploader, self.cfg.user_quota_mb)
                .await
                .map_err(|e| Error::other(format!("checking upload quota: {e}")))?;
            let remaining = self
                .store
                .uploader_content_usage_except(source, &rec.sha256, &rec.uploader, folder, name)
                .await
                .map_err(|e| Error::other(format!("checking remaining source content: {e}")))?;
            q.used -= (rec.size - remaining).max(0);
            if q.exceeded((rec.size - uploader_content).max(0)) {
                return Err(Error::uploader_quota_exceeded(self.cfg.user_quota_mb));
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn place_moved_blob(
        &self,
        root: &BlobRoot,
        source: i64,
        target: i64,
        folder: &str,
        name: &str,
        old_path: &str,
        new_path: &str,
    ) -> Result<(), Error> {
        if source != target {
            if root.blob_alias(new_path, None)? {
                return Err(Error::NameAliasesExistingFile);
            }
            if let Ok(moved) = self.store.get_file(target, folder, name).await
                && let Ok(Some(ex)) = self
                    .store
                    .find_file_by_sha(target, &moved.sha256, folder, name)
                    .await
            {
                let existing_path = blob_path(target, &ex.folder, &ex.name);
                if let Ok(info) = root.lstat(&existing_path)
                    && !info.file_type().is_symlink()
                    && info.is_file()
                    && root.hard_link(&existing_path, new_path).is_ok()
                {
                    if let Err(e) = root.remove_file(old_path)
                        && e.kind() != io::ErrorKind::NotFound
                    {
                        tracing::warn!(
                            path = old_path,
                            error = %e,
                            "removing deduplicated move source failed"
                        );
                    }
                    return Ok(());
                }
            }
        }
        let hook = self
            .mu
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .move_blob_hook
            .clone();
        if let Some(hook) = hook {
            hook(root, old_path, new_path)
        } else {
            root.move_blob(old_path, new_path)
        }
    }

    /// Issues an expiring download link for a channel file.
    pub async fn create_link(
        &self,
        ctx: &RequestContext,
        channel_id: i64,
        folder: &str,
        name: &str,
    ) -> Result<(String, SystemTime), Error> {
        if self.channel_deleted(channel_id) {
            return Err(Error::ChannelDeleted(None));
        }
        let name = sanitize_name(name)?;
        let folder = sanitize_folder(folder)?;
        let _ops_read = self.file_ops_mu.read().await;
        if self.channel_deleted(channel_id) {
            return Err(Error::ChannelDeleted(None));
        }
        self.check_file_owner(ctx, channel_id, &folder, &name)
            .await?;
        let _ = self.store.get_file(channel_id, &folder, &name).await?;
        self.links.create_bound(
            &blob_path(channel_id, &folder, &name),
            &name,
            ctx.principal.clone(),
            channel_id,
            &folder,
        )
    }

    /// Permanently tombstones `channel_id`, revokes all capabilities, and starts
    /// asynchronous physical cleanup.
    pub async fn tombstone_channel_data(self: &Arc<Self>, channel_id: i64) -> Result<(), Error> {
        let _ = self.begin_channel_cleanup(channel_id).await?;
        Ok(())
    }

    /// Tombstones `channel_id` and waits until physical cleanup finishes (or
    /// `timeout` expires).
    pub async fn delete_channel_data(
        self: &Arc<Self>,
        channel_id: i64,
        timeout: Option<Duration>,
    ) -> Result<(), Error> {
        let (mut done_rx, result) = self.begin_channel_cleanup(channel_id).await?;
        let wait = async {
            let _ = done_rx.wait_for(|&done| done).await;
            let res = result
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
                .unwrap_or(Ok(()));
            res.map_err(Error::Other)
        };
        match timeout {
            Some(limit) => tokio::time::timeout(limit, wait).await.map_err(|_| {
                Error::other(format!(
                    "waiting for channel {channel_id} file cleanup: timed out"
                ))
            })?,
            None => wait.await,
        }
    }

    async fn begin_channel_cleanup(
        self: &Arc<Self>,
        channel_id: i64,
    ) -> Result<
        (
            watch::Receiver<bool>,
            Arc<Mutex<Option<Result<(), String>>>>,
        ),
        Error,
    > {
        if channel_id <= 0 {
            return Err(Error::channel_deleted(format!(
                "invalid channel id {channel_id}"
            )));
        }

        let (start_cleanup, done_tx_opt, done_rx, result_arc, active_list) = {
            let mut st = self.mu.lock().unwrap_or_else(|e| e.into_inner());
            let mut start = false;
            let mut tx_opt = None;
            let need_new = match st.deleted_channels.get(&channel_id) {
                None => true,
                Some(existing) => {
                    *existing.done_rx.borrow()
                        && existing
                            .result
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .as_ref()
                            .is_some_and(Result::is_err)
                }
            };
            if need_new {
                let (done_tx, done_rx) = watch::channel(false);
                let result = Arc::new(Mutex::new(None));
                st.deleted_channels
                    .insert(channel_id, ChannelCleanup { done_rx, result });
                start = true;
                tx_opt = Some(done_tx);
            }
            let entry = st.deleted_channels.get(&channel_id).expect("inserted");
            let done_rx = entry.done_rx.clone();
            let result_arc = Arc::clone(&entry.result);

            st.transfers.retain(|_, tr| tr.channel_id != channel_id);
            let active: Vec<Arc<ActiveTransfer>> = st
                .active_transfers
                .values()
                .filter(|a| a.channel_id == channel_id)
                .cloned()
                .collect();
            (start, tx_opt, done_rx, result_arc, active)
        };

        self.links.revoke_channel(channel_id).await;
        for active in &active_list {
            let _ = active.cancel_tx.send(true);
        }

        if start_cleanup && let Some(done_tx) = done_tx_opt {
            let this = Arc::clone(self);
            let result_worker = Arc::clone(&result_arc);
            tokio::spawn(async move {
                for active in active_list {
                    let mut rx = active.done_rx.clone();
                    let _ = rx.wait_for(|&d| d).await;
                }
                let retry_delays = [
                    Duration::from_millis(25),
                    Duration::from_millis(100),
                    Duration::from_millis(250),
                ];
                let mut last_res = Ok(());
                for attempt in 0..=retry_delays.len() {
                    let _ops_write = this.file_ops_mu.write().await;
                    let hook = this
                        .mu
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .remove_channel_hook
                        .clone();
                    last_res = match hook {
                        Some(h) => h(channel_id).map_err(|e| e.to_string()),
                        None => this
                            .remove_channel_data(channel_id)
                            .map_err(|e| e.to_string()),
                    };
                    drop(_ops_write);
                    if last_res.is_ok() || attempt == retry_delays.len() {
                        break;
                    }
                    tokio::time::sleep(retry_delays[attempt]).await;
                }
                *result_worker.lock().unwrap_or_else(|e| e.into_inner()) = Some(last_res);
                let _ = done_tx.send(true);
            });
        }

        Ok((done_rx, result_arc))
    }

    pub(crate) fn remove_channel_data(&self, channel_id: i64) -> Result<(), Error> {
        let root = self
            .open_blob_root()
            .map_err(|e| Error::other(format!("opening file root for channel cleanup: {e}")))?;
        root.remove_all(&channel_id.to_string())
            .map_err(|e| Error::other(format!("removing channel {channel_id} files: {e}")))?;
        Ok(())
    }

    /// Removes canonical positive-decimal channel directories that are not in
    /// `live_channel_ids` (port of `reconciliation.go`).
    pub async fn reconcile_channel_data(
        self: &Arc<Self>,
        live_channel_ids: &[i64],
    ) -> Result<usize, (usize, Error)> {
        let live: HashSet<i64> = live_channel_ids
            .iter()
            .copied()
            .filter(|&id| id > 0)
            .collect();
        let root = self.open_blob_root().map_err(|e| {
            (
                0,
                Error::other(format!("opening file root for reconciliation: {e}")),
            )
        })?;
        let entries = root.read_dir_entries(".").map_err(|e| {
            (
                0,
                Error::other(format!("reading file root for reconciliation: {e}")),
            )
        })?;

        let mut orphans = Vec::new();
        for (name, ft) in entries {
            if !ft.is_dir() {
                continue;
            }
            if let Ok(id) = name.parse::<i64>()
                && id > 0
                && id.to_string() == name
                && !live.contains(&id)
            {
                orphans.push(id);
            }
        }
        orphans.sort_unstable();

        let mut tombstoned = HashSet::with_capacity(orphans.len());
        let mut errs = Vec::new();
        for &id in &orphans {
            match self.tombstone_channel_data(id).await {
                Ok(()) => {
                    tombstoned.insert(id);
                }
                Err(e) => errs.push(format!("tombstoning channel {id}: {e}")),
            }
        }

        let mut removed = 0usize;
        for id in orphans {
            if !tombstoned.contains(&id) {
                continue;
            }
            match self.delete_channel_data(id, None).await {
                Ok(()) => removed += 1,
                Err(e) => errs.push(format!("channel {id}: {e}")),
            }
        }

        if errs.is_empty() {
            Ok(removed)
        } else {
            Err((removed, Error::other(errs.join("; "))))
        }
    }

    /// Bounded orphan-file retention sweep (port of `orphan_sweep.go`).
    pub async fn prune_orphaned_files(
        &self,
        now: SystemTime,
        cancelled: Option<&watch::Receiver<bool>>,
    ) -> Result<(), Error> {
        let Ok(_sweep_guard) = self.sweep_mu.try_lock() else {
            return Ok(());
        };
        let policy = {
            let mut st = self.mu.lock().unwrap_or_else(|e| e.into_inner());
            let mut policy = st.orphan_policy;
            if policy.grace < MIN_ORPHAN_GRACE {
                policy = policy.normalized();
            }
            if policy.disabled {
                return Ok(());
            }
            if !st.sweep.running {
                if st.sweep.next.is_some_and(|next| now < next) {
                    return Ok(());
                }
                st.sweep.running = true;
                st.sweep.total = OrphanSweepResult {
                    dry_run: policy.dry_run,
                    ..OrphanSweepResult::default()
                };
                st.sweep.pending.clear();
                drop(st);
                match self.channel_directories() {
                    Ok(channels) => {
                        let mut st = self.mu.lock().unwrap_or_else(|e| e.into_inner());
                        st.sweep.pending = channels;
                    }
                    Err(e) => {
                        let mut st = self.mu.lock().unwrap_or_else(|e| e.into_inner());
                        st.sweep.running = false;
                        st.sweep.next = Some(now + ORPHAN_SWEEP_INTERVAL);
                        return Err(e);
                    }
                }
            }
            policy
        };

        let is_cancelled = || cancelled.is_some_and(|rx| *rx.borrow());
        let mut errs = Vec::new();
        while !is_cancelled() {
            let next_channel = {
                let mut st = self.mu.lock().unwrap_or_else(|e| e.into_inner());
                if st.sweep.pending.is_empty() {
                    st.sweep.running = false;
                    st.sweep.next = Some(now + ORPHAN_SWEEP_INTERVAL);
                    st.sweep.total.pass_completed = true;
                    st.sweep.last_pass = st.sweep.total;
                    let result = st.sweep.total;
                    let hook = st.on_orphan_sweep.clone();
                    drop(st);
                    self.prune_idle_partials("", now);
                    if let Some(h) = hook {
                        h(result);
                    }
                    if result.stale_partials > 0
                        || result.orphan_blobs > 0
                        || result.missing_blobs > 0
                        || result.removal_failure > 0
                    {
                        tracing::info!(
                            dry_run = result.dry_run,
                            stale_partials = result.stale_partials,
                            orphan_blobs = result.orphan_blobs,
                            orphan_bytes = result.orphan_bytes,
                            rows_missing_blob = result.missing_blobs,
                            rows_removed = result.rows_removed,
                            removal_failures = result.removal_failure,
                            channels = result.channels_done,
                            "file storage reconciled"
                        );
                    }
                    return if errs.is_empty() {
                        Ok(())
                    } else {
                        Err(Error::other(errs.join("; ")))
                    };
                }
                st.sweep.pending[0]
            };

            match self
                .sweep_channel(next_channel, now, policy, cancelled)
                .await
            {
                Ok(res) => {
                    let mut st = self.mu.lock().unwrap_or_else(|e| e.into_inner());
                    if st.sweep.pending.first() == Some(&next_channel) {
                        st.sweep.pending.remove(0);
                    }
                    st.sweep.total.add(res);
                    st.sweep.total.channels_done += 1;
                }
                Err((partial_res, err)) => {
                    if is_cancelled() {
                        if !policy.dry_run {
                            let mut st = self.mu.lock().unwrap_or_else(|e| e.into_inner());
                            st.sweep.total.add(partial_res);
                        }
                        break;
                    }
                    errs.push(format!("channel {next_channel}: {err}"));
                    let mut st = self.mu.lock().unwrap_or_else(|e| e.into_inner());
                    if st.sweep.pending.first() == Some(&next_channel) {
                        st.sweep.pending.remove(0);
                    }
                    st.sweep.total.add(partial_res);
                    st.sweep.total.channels_done += 1;
                }
            }
        }
        if errs.is_empty() {
            Ok(())
        } else {
            Err(Error::other(errs.join("; ")))
        }
    }

    /// Returns the result of the most recent completed orphan sweep pass.
    #[must_use]
    pub fn last_orphan_sweep(&self) -> OrphanSweepResult {
        self.mu
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .sweep
            .last_pass
    }

    fn channel_directories(&self) -> Result<Vec<i64>, Error> {
        let root = self.open_blob_root()?;
        let entries = root.read_dir_entries(".")?;
        let mut out = Vec::new();
        for (name, ft) in entries {
            if !ft.is_dir() {
                continue;
            }
            if let Ok(id) = name.parse::<i64>()
                && id >= 0
                && id.to_string() == name
            {
                out.push(id);
            }
        }
        out.sort_unstable();
        Ok(out)
    }

    async fn channel_rows(&self, channel_id: i64) -> Result<Vec<FileRecord>, Error> {
        let folders = self.store.list_file_folders(channel_id).await?;
        let mut out = Vec::new();
        for folder in std::iter::once(String::new()).chain(folders) {
            let rows = self.store.list_files(channel_id, &folder).await?;
            out.extend(rows);
        }
        Ok(out)
    }

    async fn sweep_channel(
        &self,
        channel_id: i64,
        now: SystemTime,
        policy: OrphanPolicy,
        cancelled: Option<&watch::Receiver<bool>>,
    ) -> Result<OrphanSweepResult, (OrphanSweepResult, Error)> {
        let mut result = OrphanSweepResult {
            dry_run: policy.dry_run,
            ..OrphanSweepResult::default()
        };
        if self.channel_deleted(channel_id) {
            return Ok(result);
        }
        let rows = self
            .channel_rows(channel_id)
            .await
            .map_err(|e| (result, e))?;
        let mut referenced: HashMap<String, FileRecord> = HashMap::with_capacity(rows.len());
        for rec in rows {
            referenced.insert(blob_path(channel_id, &rec.folder, &rec.name), rec);
        }

        let root = self.open_blob_root().map_err(|e| (result, e))?;
        let channel_dir = channel_id.to_string();
        let mut seen = HashSet::with_capacity(referenced.len());
        let mut entries: Vec<(String, u64, SystemTime)> = Vec::new();

        let walk_res = root.walk_dir(&channel_dir, &mut |rel, meta| {
            if cancelled.is_some_and(|rx| *rx.borrow()) {
                return Err(Error::Interrupted("context canceled".into()));
            }
            if meta.is_dir() || meta.file_type().is_symlink() || !meta.is_file() {
                return Ok(());
            }
            if referenced.contains_key(rel) {
                seen.insert(rel.to_owned());
                return Ok(());
            }
            let mtime = meta
                .modified()
                .map(cap_std::time::SystemTime::into_std)
                .unwrap_or(SystemTime::UNIX_EPOCH);
            entries.push((rel.to_owned(), meta.len(), mtime));
            Ok(())
        });
        if let Err(e) = walk_res {
            return Err((result, e));
        }

        for (rel, size, mtime) in entries {
            if cancelled.is_some_and(|rx| *rx.borrow()) {
                return Err((result, Error::Interrupted("context canceled".into())));
            }
            let age = now.duration_since(mtime).unwrap_or(Duration::ZERO);
            let base = rel_base(&rel);
            if is_resumable_partial_name(base) {
                if age < RESUMABLE_PARTIAL_TTL || self.partial_in_use(&rel) {
                    continue;
                }
                if self
                    .remove_unreferenced(channel_id, &rel, policy.dry_run, &mut result)
                    .await
                {
                    result.stale_partials += 1;
                    if !policy.dry_run {
                        self.forget_partial(&rel);
                    }
                }
            } else if is_legacy_partial_name(base) {
                if age < LEGACY_PARTIAL_TTL {
                    continue;
                }
                if self
                    .remove_unreferenced(channel_id, &rel, policy.dry_run, &mut result)
                    .await
                {
                    result.stale_partials += 1;
                }
            } else {
                if age < policy.grace {
                    continue;
                }
                if self
                    .remove_unreferenced(channel_id, &rel, policy.dry_run, &mut result)
                    .await
                {
                    result.orphan_blobs += 1;
                    result.orphan_bytes += i64::try_from(size).unwrap_or(i64::MAX);
                }
            }
        }

        for (rel, rec) in referenced {
            if seen.contains(&rel) {
                continue;
            }
            match root.lstat(&rel) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                _ => continue,
            }
            result.missing_blobs += 1;
            tracing::warn!(
                channel_id,
                folder = %rec.folder,
                name = %rec.name,
                "file row has no stored blob"
            );
            if policy.delete_missing_rows
                && !policy.dry_run
                && self.delete_missing_row(channel_id, &rec, &rel).await
            {
                result.rows_removed += 1;
            }
        }

        Ok(result)
    }

    async fn remove_unreferenced(
        &self,
        channel_id: i64,
        rel: &str,
        dry_run: bool,
        result: &mut OrphanSweepResult,
    ) -> bool {
        let Some((folder, name)) = split_blob_path(channel_id, rel) else {
            return false;
        };
        let _ops_write = self.file_ops_mu.write().await;
        if self.channel_deleted(channel_id) {
            return false;
        }
        match self.store.get_file(channel_id, &folder, &name).await {
            Err(e) if e.is_file_not_found() => {}
            _ => return false,
        }
        if dry_run {
            tracing::info!(channel_id, path = rel, "orphan sweep would remove");
            return true;
        }
        let Ok(root) = self.open_blob_root() else {
            result.removal_failure += 1;
            return false;
        };
        let Ok(info) = root.lstat(rel) else {
            return false;
        };
        if info.file_type().is_symlink() || !info.is_file() {
            return false;
        }
        if let Err(e) = root.remove_file(rel)
            && e.kind() != io::ErrorKind::NotFound
        {
            result.removal_failure += 1;
            tracing::warn!(path = rel, error = %e, "orphan sweep could not remove a file");
            return false;
        }
        root.prune_empty_dirs(rel_parent(rel));
        true
    }

    async fn delete_missing_row(&self, channel_id: i64, rec: &FileRecord, rel: &str) -> bool {
        let _ops_write = self.file_ops_mu.write().await;
        let Ok(root) = self.open_blob_root() else {
            return false;
        };
        if !matches!(root.lstat(rel), Err(e) if e.kind() == io::ErrorKind::NotFound) {
            return false;
        }
        match self
            .store
            .delete_file(channel_id, &rec.folder, &rec.name)
            .await
        {
            Ok(()) => true,
            Err(e) => {
                tracing::warn!(
                    channel_id,
                    name = %rec.name,
                    error = %e,
                    "orphan sweep could not remove a file row"
                );
                false
            }
        }
    }

    /// Admits a connection enforcing global slot cap, per-source pre-auth cap
    /// (IPv6 `/64` grouped), and pre-auth half-slot cap, returning an RAII guard.
    pub(crate) fn admit_connection(
        self: &Arc<Self>,
        remote_addr: &str,
    ) -> Option<ConnectionGuard<S>> {
        if *self.stop_rx.borrow() {
            return None;
        }
        let permit = Arc::clone(&self.conn_slots).try_acquire_owned().ok()?;

        let mut lc = self.lifecycle_mu.lock().unwrap_or_else(|e| e.into_inner());
        if lc.closed || *self.stop_rx.borrow() {
            return None;
        }
        let ip = extract_ip(remote_addr);
        let key = source_address_key(&ip);
        let preauth_cap = (self.max_connections / 2).max(1);
        let per_ip = lc.preauth_by_ip.get(&key).copied().unwrap_or(0);
        if per_ip >= MAX_PREAUTH_PER_SOURCE || lc.preauth.len() >= preauth_cap {
            return None;
        }
        let conn_id = self.next_conn_id.fetch_add(1, Ordering::SeqCst);
        let (cancel_tx, cancel_rx) = watch::channel(false);
        lc.preauth.insert(conn_id, key.clone());
        *lc.preauth_by_ip.entry(key).or_insert(0) += 1;
        lc.accepted.insert(conn_id, cancel_tx);
        lc.active_workers += 1;
        drop(lc);

        Some(ConnectionGuard {
            server: Arc::clone(self),
            conn_id,
            cancel_rx,
            _permit: permit,
        })
    }

    fn release_preauth(&self, conn_id: u64) {
        let mut lc = self.lifecycle_mu.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(ip) = lc.preauth.remove(&conn_id)
            && let Some(count) = lc.preauth_by_ip.get_mut(&ip)
        {
            *count = count.saturating_sub(1);
            if *count == 0 {
                lc.preauth_by_ip.remove(&ip);
            }
        }
    }

    fn release_conn(&self, conn_id: u64) {
        let notify = {
            let mut lc = self.lifecycle_mu.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(ip) = lc.preauth.remove(&conn_id)
                && let Some(count) = lc.preauth_by_ip.get_mut(&ip)
            {
                *count = count.saturating_sub(1);
                if *count == 0 {
                    lc.preauth_by_ip.remove(&ip);
                }
            }
            lc.accepted.remove(&conn_id);
            lc.active_workers = lc.active_workers.saturating_sub(1);
            lc.active_workers == 0
        };
        if notify {
            self.workers_zero.notify_waiters();
        }
    }

    /// Binds the TCP (or TLS 1.3 via `noxa-tlscert::provider()`, zero `ring`)
    /// listener and serves connections until [`Self::close`] is called.
    pub async fn start(
        self: &Arc<Self>,
        listening: Option<oneshot::Sender<SocketAddr>>,
    ) -> Result<(), Error> {
        {
            let mut lc = self.lifecycle_mu.lock().unwrap_or_else(|e| e.into_inner());
            if lc.closed {
                return Ok(());
            }
            if let Some(ref err) = self.addr_err {
                return Err(Error::other(err.clone()));
            }
            if lc.started {
                return Err(Error::other("filetransfer server already started"));
            }
            lc.started = true;
            lc.active_workers += 1;
        }

        let _accept_guard = AcceptLoopGuard {
            server: Arc::clone(self),
        };

        let tls_acceptor = if self.cfg.tls_enabled {
            let cert = self
                .cfg
                .cert
                .as_ref()
                .ok_or_else(|| Error::other("TLS enabled without certificate"))?;
            let server_cfg =
                ServerConfig::builder_with_provider(Arc::new(noxa_tlscert::provider()))
                    .with_protocol_versions(&[&rustls::version::TLS13])
                    .map_err(|e| Error::other(format!("configuring TLS 1.3: {e}")))?
                    .with_no_client_auth()
                    .with_single_cert(cert.chain.clone(), cert.key.clone_key())
                    .map_err(|e| Error::other(format!("loading TLS certificate: {e}")))?;
            Some(TlsAcceptor::from(Arc::new(server_cfg)))
        } else {
            None
        };

        let listener = TcpListener::bind(&self.cfg.addr).await.map_err(|e| {
            let mut lc = self.lifecycle_mu.lock().unwrap_or_else(|e| e.into_inner());
            if !lc.closed {
                lc.started = false;
            }
            Error::other(format!("filetransfer listen on {}: {e}", self.cfg.addr))
        })?;
        let local_addr = listener.local_addr()?;

        if self.cfg.quiet_hours_start != self.cfg.quiet_hours_end {
            tracing::info!(
                start_hour = self.cfg.quiet_hours_start,
                end_hour = self.cfg.quiet_hours_end,
                max_kbps_outside = self.cfg.max_kbps,
                "file transfer quiet hours active"
            );
        }
        if self.cfg.tls_enabled {
            tracing::info!(
                addr = %local_addr,
                fingerprint = %self.cfg.fingerprint,
                "file transfer listener started"
            );
        } else {
            tracing::warn!(addr = %local_addr, "file transfer listener started (PLAINTEXT!)");
        }

        if let Some(tx) = listening {
            let _ = tx.send(local_addr);
        }

        let mut stop_rx = self.stop_rx.clone();
        loop {
            let accept = tokio::select! {
                biased;
                _ = wait_true(&mut stop_rx) => return Ok(()),
                res = listener.accept() => res,
            };
            let (tcp, peer_addr) = match accept {
                Ok(pair) => pair,
                Err(err) => {
                    if *self.stop_rx.borrow() {
                        return Ok(());
                    }
                    return Err(Error::other(format!("filetransfer accept: {err}")));
                }
            };
            let Some(guard) = self.admit_connection(&peer_addr.to_string()) else {
                drop(tcp);
                continue;
            };
            let this = Arc::clone(self);
            let acceptor = tls_acceptor.clone();
            let counter = self.cfg.traffic.clone();
            tokio::spawn(async move {
                let _ = tcp.set_nodelay(true);
                let metered = CountedIo::new(tcp, counter);
                if let Some(acceptor) = acceptor {
                    let mut cancel = guard.cancel_rx.clone();
                    let handshake = tokio::select! {
                        biased;
                        _ = wait_true(&mut cancel) => return,
                        res = tokio::time::timeout(Duration::from_secs(10), acceptor.accept(metered)) => res,
                    };
                    match handshake {
                        Ok(Ok(tls_stream)) => {
                            this.serve_stream(tls_stream, guard).await;
                        }
                        Ok(Err(err)) => {
                            tracing::debug!(error = %err, "filetransfer TLS handshake failed");
                        }
                        Err(_) => {
                            tracing::debug!("filetransfer TLS handshake timed out");
                        }
                    }
                } else {
                    this.serve_stream(metered, guard).await;
                }
            });
        }
    }

    /// Runs one transfer on an externally accepted stream (e.g., WebSocket
    /// byte stream or in-memory duplex pipe), enforcing the exact same slot,
    /// pre-auth, and token checks as the TCP listener.
    pub async fn serve_external_conn<IO>(
        self: &Arc<Self>,
        stream: IO,
        remote_addr: &str,
    ) -> Result<(), Error>
    where
        IO: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let Some(guard) = self.admit_connection(remote_addr) else {
            return Err(Error::ConnectionRejected);
        };
        let metered = CountedIo::new(stream, self.cfg.traffic.clone());
        self.serve_stream(metered, guard).await;
        Ok(())
    }

    /// Stops accepting new connections, cancels all active connections, and
    /// waits until every worker has exited. Safe to call multiple times.
    pub async fn close(&self) {
        let cancels: Vec<watch::Sender<bool>> = {
            let mut lc = self.lifecycle_mu.lock().unwrap_or_else(|e| e.into_inner());
            lc.closed = true;
            let _ = self.stop_tx.send(true);
            lc.accepted.values().cloned().collect()
        };
        for tx in cancels {
            let _ = tx.send(true);
        }
        loop {
            let notified = self.workers_zero.notified();
            {
                let lc = self.lifecycle_mu.lock().unwrap_or_else(|e| e.into_inner());
                if lc.active_workers == 0 {
                    return;
                }
            }
            notified.await;
        }
    }
}

struct AcceptLoopGuard<S: FileStore> {
    server: Arc<Server<S>>,
}

impl<S: FileStore> Drop for AcceptLoopGuard<S> {
    fn drop(&mut self) {
        let notify = {
            let mut lc = self
                .server
                .lifecycle_mu
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            lc.active_workers = lc.active_workers.saturating_sub(1);
            lc.active_workers == 0
        };
        if notify {
            self.server.workers_zero.notify_waiters();
        }
    }
}

fn pending_token_for_locked(st: &ServerState, path: &str, now: SystemTime) -> bool {
    st.transfers
        .values()
        .any(|tr| tr.partial_path == path && now <= tr.expires)
}

fn token_digest(token: &str) -> [u8; 32] {
    Sha256::digest(token.as_bytes()).into()
}

fn constant_time_str_eq(a: &str, b: &str) -> bool {
    a.len() == b.len() && bool::from(a.as_bytes().ct_eq(b.as_bytes()))
}

fn extract_ip(remote_addr: &str) -> String {
    if let Ok(sock) = remote_addr.parse::<SocketAddr>() {
        return sock.ip().to_string();
    }
    remote_addr.to_owned()
}

/// Parses the TCP port from an address like `":12336"` or `"127.0.0.1:0"`.
pub fn parse_listen_port(address: &str) -> Result<u16, String> {
    let (_host, port_str) = address
        .rsplit_once(':')
        .ok_or_else(|| format!("parsing file transfer address {address:?}: missing port"))?;
    port_str
        .parse::<u16>()
        .map_err(|e| format!("parsing file transfer port in {address:?}: {e}"))
}

async fn wait_true(rx: &mut watch::Receiver<bool>) {
    let _ = rx.wait_for(|&v| v).await;
}
