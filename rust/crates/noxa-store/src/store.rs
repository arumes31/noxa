//! PostgreSQL connection pool wrapper and migration engine (port of
//! `internal/store/store.go`).

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use deadpool_postgres::{Hook, HookError, Pool, Runtime, Timeouts, WeakPool};
use noxa_gocompat_strconv::quote;
use sha2::{Digest, Sha256};
use time::OffsetDateTime;
use tokio_postgres::{Client, GenericClient};

use crate::dsn::{DedicatedClient, ParsedDsn, build_pool_manager, parse_dsn};
use crate::error::Error;
use crate::migration_index::apply_non_transactional_migration;
use crate::migration_legacy::{
    LEGACY_CHAT_CONSISTENCY_CHECKSUM, LEGACY_CHAT_CONSISTENCY_FILENAME,
    repair_legacy_chat_consistency,
};
use crate::migration_sql::{canonical_migration_sql, no_transaction_migration};
use crate::olm_pending::OlmPendingBudgets;
use crate::pii::PIICipher;
use crate::pool::{DbConn, DbPool};

include!(concat!(env!("OUT_DIR"), "/embedded_migrations.rs"));

/// Stable PostgreSQL advisory lock ID ("voicxmig") serializing schema
/// migrations across processes.
pub const MIGRATION_ADVISORY_LOCK_ID: i64 = 0x766f_6963_786d_6967;

const MIGRATION_CHECKSUM_CONSTRAINT: &str = "schema_migrations_checksum_sha256";
const CHECKSUM_CONSTRAINT_PROBE: &str = "noxa_migration_checksum_probe_check";
const DEFAULT_POOL_MAX_OPEN: usize = 25;
const PING_TIMEOUT: Duration = Duration::from_secs(5);

/// Default offline mailbox cap per recipient mailbox (account-wide or one
/// recipient device).
pub const DEFAULT_MAX_PENDING_PER_MAILBOX: i64 = 10_000;

/// Default offline mailbox share cap per non-self sender.
pub const DEFAULT_MAX_PENDING_PER_SENDER: i64 = 2_000;

/// An offline chat message awaiting delivery to a user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpooledMessage {
    pub id: i64,
    pub from_user_id: i64,
    pub from_unique_id: String,
    pub from_name: String,
    pub message: String,
    pub sent_at: OffsetDateTime,
    pub sender_public_key: String,
    pub recipient_public_key: String,
    pub client_msg_id: String,
    pub sender_device_id: String,
    pub recipient_device_id: String,
    pub dm_action: String,
    pub ref_client_msg_id: String,
    pub peer_unique_id: String,
}

/// Device/key binding attached to an encrypted offline direct message.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DMKeyBinding {
    pub sender_public_key: String,
    pub recipient_public_key: String,
    pub client_msg_id: String,
    pub sender_device_id: String,
    pub recipient_device_id: String,
    pub dm_action: String,
    pub ref_client_msg_id: String,
    pub peer_unique_id: String,
}

/// Filter selecting offline messages eligible for one session.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PendingFilter {
    pub device_id: String,
    pub web: bool,
    pub recipient_key: String,
    pub after_id: i64,
    pub limit: i64,
}

/// Embedded SQL migration normalized to LF line endings with its SHA-256
/// checksum and transaction mode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmbeddedMigration {
    pub filename: String,
    pub content: Vec<u8>,
    pub checksum: String,
    pub non_transactional: bool,
}

#[derive(Debug, Clone)]
pub(crate) struct AppliedMigration {
    pub(crate) filename: String,
    pub(crate) checksum: Option<String>,
}

/// Snapshot of connection pool pressure, mirroring Go's `sql.DBStats`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DbPoolStats {
    pub max_open_connections: usize,
    pub open_connections: usize,
    pub in_use: usize,
    pub idle: usize,
    pub waiting: usize,
    pub wait_count: u64,
    pub wait_duration: Duration,
    pub max_idle_closed: u64,
    pub max_idle_time_closed: u64,
    pub max_lifetime_closed: u64,
}

pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(out, "{b:02x}");
    }
    out
}

/// Generates an RFC 4122 version 4 UUID string matching `uuid.NewString()`.
pub(crate) fn new_uuid_v4() -> Result<String, Error> {
    let mut b = [0u8; 16];
    getrandom::fill(&mut b).map_err(|e| Error::message(format!("generating UUID: {e}")))?;
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    Ok(format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        b[0],
        b[1],
        b[2],
        b[3],
        b[4],
        b[5],
        b[6],
        b[7],
        b[8],
        b[9],
        b[10],
        b[11],
        b[12],
        b[13],
        b[14],
        b[15]
    ))
}

/// Returns every embedded migration in lexical filename order with canonical LF
/// bytes and SHA-256 checksums.
#[must_use]
pub fn load_embedded_migrations() -> Vec<EmbeddedMigration> {
    RAW_EMBEDDED_MIGRATIONS
        .iter()
        .map(|&(filename, raw)| {
            let content = canonical_migration_sql(raw);
            let checksum = sha256_hex(&content);
            let non_transactional = no_transaction_migration(&content);
            EmbeddedMigration {
                filename: filename.to_owned(),
                content,
                checksum,
                non_transactional,
            }
        })
        .collect()
}

/// PostgreSQL store wrapping a `deadpool-postgres` pool, parsed DSN for
/// dedicated migration sessions, and optional PII field cipher.
pub struct Store {
    pool: DbPool,
    dsn: Arc<ParsedDsn>,
    pii: RwLock<Option<Arc<PIICipher>>>,
    wait_count: AtomicU64,
    wait_duration_nanos: AtomicU64,
    max_lifetime_closed: Arc<AtomicU64>,
    max_idle_closed: Arc<AtomicU64>,
    conn_max_lifetime: Duration,
    max_idle: usize,
    max_pending_per_mailbox: AtomicI64,
    max_pending_per_sender: AtomicI64,
    idle_expiry_batch: AtomicI64,
    pending_warned_at: AtomicI64,
    olm_pending_budgets: RwLock<OlmPendingBudgets>,
}

/// How often idle connections above the configured limit are closed.
pub const IDLE_TRIM_INTERVAL: Duration = Duration::from_secs(5);

/// Enforces `db_max_idle_conns` until the pool is closed or dropped.
async fn trim_idle(pool: WeakPool, max_idle: usize, closed: Arc<AtomicU64>) {
    let mut ticker = tokio::time::interval(IDLE_TRIM_INTERVAL);
    loop {
        ticker.tick().await;
        let Some(pool) = pool.upgrade() else { return };
        if pool.is_closed() {
            return;
        }
        let mut kept = 0;
        let surplus = pool.retain(|_, _| {
            kept += 1;
            kept <= max_idle
        });
        closed.fetch_add(surplus.removed.len() as u64, Ordering::Relaxed);
    }
}

impl Store {
    /// Opens a PostgreSQL connection pool for `database_url`, configures its
    /// size/timeouts, and pings PostgreSQL with a 5-second timeout.
    ///
    /// When `conn_max_lifetime > Duration::ZERO`, connections older than
    /// `conn_max_lifetime` are retired on recycle (and counted in
    /// [`DbPoolStats::max_lifetime_closed`]). Idle connections above `max_idle`
    /// are closed every [`IDLE_TRIM_INTERVAL`] and counted in
    /// [`DbPoolStats::max_idle_closed`]; `deadpool` has no such limit itself.
    pub async fn new(
        database_url: &str,
        max_open: usize,
        max_idle: usize,
        conn_max_lifetime: Duration,
    ) -> Result<Self, Error> {
        let dsn = parse_dsn(database_url)
            .map_err(|e| Error::message(format!("opening database: {e}")))?;
        let manager = build_pool_manager(&dsn)
            .map_err(|e| Error::message(format!("opening database: {e}")))?;
        let max_size = if max_open > 0 {
            max_open
        } else {
            DEFAULT_POOL_MAX_OPEN
        };
        let timeouts = Timeouts {
            wait: None,
            create: Some(PING_TIMEOUT),
            recycle: Some(PING_TIMEOUT),
        };
        let max_lifetime_closed = Arc::new(AtomicU64::new(0));
        let mut builder = Pool::builder(manager)
            .max_size(max_size)
            .timeouts(timeouts)
            .runtime(Runtime::Tokio1);
        if conn_max_lifetime > Duration::ZERO {
            let closed_counter = Arc::clone(&max_lifetime_closed);
            builder = builder.pre_recycle(Hook::sync_fn(move |_client, metrics| {
                if metrics.age() >= conn_max_lifetime {
                    closed_counter.fetch_add(1, Ordering::Relaxed);
                    return Err(HookError::message("connection exceeded max lifetime"));
                }
                Ok(())
            }));
        }
        let pool = builder
            .build()
            .map_err(|e| Error::message(format!("opening database: {e}")))?;

        let max_idle_closed = Arc::new(AtomicU64::new(0));
        tokio::spawn(trim_idle(
            pool.weak(),
            max_idle,
            Arc::clone(&max_idle_closed),
        ));

        let dsn = Arc::new(dsn);
        let store = Self {
            pool: DbPool::new(pool, Arc::clone(&dsn)),
            dsn,
            pii: RwLock::new(None),
            wait_count: AtomicU64::new(0),
            wait_duration_nanos: AtomicU64::new(0),
            max_lifetime_closed,
            max_idle_closed,
            conn_max_lifetime,
            max_idle,
            max_pending_per_mailbox: AtomicI64::new(DEFAULT_MAX_PENDING_PER_MAILBOX),
            max_pending_per_sender: AtomicI64::new(DEFAULT_MAX_PENDING_PER_SENDER),
            idle_expiry_batch: AtomicI64::new(100),
            pending_warned_at: AtomicI64::new(0),
            olm_pending_budgets: RwLock::new(OlmPendingBudgets::default()),
        };

        match tokio::time::timeout(PING_TIMEOUT, store.ping()).await {
            Ok(Ok(())) => Ok(store),
            Ok(Err(err)) => {
                store.close();
                if err.is_deadline_exceeded() {
                    Err(Error::DeadlineExceeded(
                        "pinging database: context deadline exceeded".to_owned(),
                    ))
                } else {
                    Err(err)
                }
            }
            Err(_) => {
                store.close();
                Err(Error::DeadlineExceeded(
                    "pinging database: context deadline exceeded".to_owned(),
                ))
            }
        }
    }

    /// Installs (or clears) the process-local PII field cipher.
    pub fn set_pii_cipher(&self, cipher: Option<std::sync::Arc<PIICipher>>) {
        let mut guard = self.pii.write().unwrap_or_else(|e| e.into_inner());
        *guard = cipher;
    }

    pub(crate) fn pii_cipher(&self) -> Option<std::sync::Arc<PIICipher>> {
        let guard = self.pii.read().unwrap_or_else(|e| e.into_inner());
        guard.clone()
    }

    /// Overrides the per-transaction account batch limit used by
    /// [`Self::expire_idle_devices`] (default 100; values `<= 0` lock all).
    pub fn set_idle_expiry_batch(&self, batch: i64) {
        self.idle_expiry_batch.store(batch, Ordering::Relaxed);
    }

    pub(crate) fn idle_expiry_batch(&self) -> i64 {
        self.idle_expiry_batch.load(Ordering::Relaxed)
    }

    /// Overrides the Olm pending ciphertext budgets for this store instance.
    pub fn set_olm_pending_budgets(&self, budgets: OlmPendingBudgets) {
        let mut guard = self
            .olm_pending_budgets
            .write()
            .unwrap_or_else(|e| e.into_inner());
        *guard = budgets;
    }

    /// Returns the active Olm pending ciphertext budgets for this store instance.
    #[must_use]
    pub fn olm_pending_budgets(&self) -> OlmPendingBudgets {
        *self
            .olm_pending_budgets
            .read()
            .unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn pending_warned_at(&self) -> &AtomicI64 {
        &self.pending_warned_at
    }

    /// The connection pool.
    #[must_use]
    pub fn pool(&self) -> &DbPool {
        &self.pool
    }

    /// Most connections kept open while unused.
    #[must_use]
    pub fn max_idle_conns(&self) -> usize {
        self.max_idle
    }

    /// Configured connection max lifetime retained for pool configuration inspection.
    #[must_use]
    pub fn conn_max_lifetime(&self) -> Duration {
        self.conn_max_lifetime
    }

    /// Snapshots current pool statistics.
    #[must_use]
    pub fn stats(&self) -> DbPoolStats {
        let status = self.pool.inner.status();
        let in_use = status.size.saturating_sub(status.available);
        DbPoolStats {
            max_open_connections: status.max_size,
            open_connections: status.size,
            in_use,
            idle: status.available,
            waiting: status.waiting,
            wait_count: self.wait_count.load(Ordering::Relaxed),
            wait_duration: Duration::from_nanos(self.wait_duration_nanos.load(Ordering::Relaxed)),
            max_idle_closed: self.max_idle_closed.load(Ordering::Relaxed),
            max_idle_time_closed: 0,
            max_lifetime_closed: self.max_lifetime_closed.load(Ordering::Relaxed),
        }
    }

    /// Closes the connection pool, preventing new checkouts and dropping idle
    /// connections.
    pub fn close(&self) {
        self.pool.inner.close();
    }

    /// Verifies database connectivity (`SELECT 1`).
    pub async fn ping(&self) -> Result<(), Error> {
        let client = self.get_client("pinging database").await?;
        client
            .batch_execute("SELECT 1")
            .await
            .map_err(|e| Error::database("pinging database", e))?;
        Ok(())
    }

    /// Returns the newest applied migration filename, or `""` when the ledger
    /// is empty.
    pub async fn schema_version(&self) -> Result<String, Error> {
        let client = self.get_client("reading schema version").await?;
        let row = client
            .query_one(
                "SELECT COALESCE(MAX(filename), '') FROM public.schema_migrations",
                &[],
            )
            .await
            .map_err(|e| Error::database("reading schema version", e))?;
        Ok(row.get(0))
    }

    /// Applies every embedded migration exactly once in lexical order under
    /// the PostgreSQL advisory lock (`0x766f6963786d6967`).
    ///
    /// Uses a dedicated, non-pooled connection whose physical session is
    /// discarded upon return so hardened session GUCs and temp probe objects
    /// never leak into the application pool.
    pub async fn migrate(&self) -> Result<(), Error> {
        self.migrate_with_wait_hook(None::<fn()>).await
    }

    /// Like [`Self::migrate`], bounding connection establishment, advisory-lock
    /// wait, and migration execution to `timeout`.
    pub async fn migrate_context(&self, timeout: Duration) -> Result<(), Error> {
        tokio::time::timeout(timeout, self.migrate_inner(Some(timeout), None::<fn()>))
            .await
            .map_err(|_| {
                Error::DeadlineExceeded("migrating schema: context deadline exceeded".to_owned())
            })?
    }

    /// Runs migrations with an optional callback invoked whenever the advisory
    /// lock poll observes the lock held by another session.
    pub async fn migrate_with_wait_hook<F>(&self, on_wait: Option<F>) -> Result<(), Error>
    where
        F: FnMut(),
    {
        self.migrate_inner(None, on_wait).await
    }

    async fn migrate_inner<F>(
        &self,
        connect_timeout: Option<Duration>,
        on_wait: Option<F>,
    ) -> Result<(), Error>
    where
        F: FnMut(),
    {
        let mut dedicated =
            DedicatedClient::connect(&self.dsn, connect_timeout, "reserving migration connection")
                .await?;

        acquire_migration_lock(&dedicated.client, on_wait).await?;

        let run_res = migrate_locked(&mut dedicated.client).await;
        let unlock_res = release_migration_lock(&dedicated.client).await;
        // Always close the dedicated session so hardened GUCs and temp tables
        // never return to the application pool.
        dedicated.close();

        match Error::join(run_res.err(), unlock_res.err()) {
            None => Ok(()),
            Some(err) => Err(err),
        }
    }

    pub(crate) async fn get_client(&self, context: &str) -> Result<DbConn, Error> {
        let status_before = self.pool.inner.status();
        let started =
            if status_before.available == 0 && status_before.size >= status_before.max_size {
                Some(Instant::now())
            } else {
                None
            };
        let res = self.pool.get().await;
        if let Some(t0) = started {
            self.wait_count.fetch_add(1, Ordering::Relaxed);
            let elapsed_ns = u64::try_from(t0.elapsed().as_nanos()).unwrap_or(u64::MAX);
            self.wait_duration_nanos
                .fetch_add(elapsed_ns, Ordering::Relaxed);
        }
        res.map_err(|e| Error::pool(context, e))
    }

    /// Overrides the per-mailbox and per-sender offline spool quotas on this
    /// store instance (mirroring Go's mutable `MaxPendingPerMailbox` /
    /// `MaxPendingPerSender` variables used in tests).
    pub fn set_spool_quotas(&self, max_per_mailbox: i64, max_per_sender: i64) {
        self.max_pending_per_mailbox
            .store(max_per_mailbox, Ordering::Relaxed);
        self.max_pending_per_sender
            .store(max_per_sender, Ordering::Relaxed);
    }

    /// Stores an offline message for later delivery, enforcing per-mailbox and
    /// per-sender quotas under a transaction-scoped advisory lock.
    pub async fn spool_message(
        &self,
        from_user_id: i64,
        to_user_id: i64,
        from_unique_id: &str,
        message: &str,
        binding: Option<&DMKeyBinding>,
    ) -> Result<(), Error> {
        let default_binding = DMKeyBinding::default();
        let binding = binding.unwrap_or(&default_binding);
        let max_mailbox = self.max_pending_per_mailbox.load(Ordering::Relaxed);
        let max_sender = self.max_pending_per_sender.load(Ordering::Relaxed);

        let mut client = self.get_client("spooling offline message").await?;
        let tx = client
            .transaction()
            .await
            .map_err(|e| Error::database("spooling offline message", e))?;

        let body_res: Result<(), Error> = async {
            let lock_key = format!(
                "offline-spool:{to_user_id}:{}",
                quote(binding.recipient_device_id.as_bytes())
            );
            tx.execute(
                "SELECT pg_advisory_xact_lock(hashtextextended($1, 0))",
                &[&lock_key],
            )
            .await
            .map_err(|e| Error::database("spooling offline message", e))?;

            let row = tx
                .query_one(
                    "SELECT COUNT(*), COUNT(*) FILTER (WHERE from_user_id = $3) FROM ( \
                        SELECT from_user_id FROM offline_messages \
                        WHERE to_user_id = $1 AND to_device_id = $2 AND delivered_at IS NULL \
                        LIMIT $4) pending",
                    &[
                        &to_user_id,
                        &binding.recipient_device_id,
                        &from_user_id,
                        &max_mailbox,
                    ],
                )
                .await
                .map_err(|e| Error::database("counting offline messages", e))?;

            let mailbox: i64 = row.get(0);
            let from_sender: i64 = row.get(1);
            if mailbox >= max_mailbox || (from_user_id != to_user_id && from_sender >= max_sender) {
                return Err(Error::SpoolFull);
            }

            tx.execute(
                "INSERT INTO offline_messages \
                 (from_user_id, to_user_id, from_unique_id, message, sender_public_key, \
                  recipient_public_key, client_msg_id, from_device_id, to_device_id, \
                  dm_action, ref_client_msg_id, peer_unique_id) \
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)",
                &[
                    &from_user_id,
                    &to_user_id,
                    &from_unique_id,
                    &message,
                    &binding.sender_public_key,
                    &binding.recipient_public_key,
                    &binding.client_msg_id,
                    &binding.sender_device_id,
                    &binding.recipient_device_id,
                    &binding.dm_action,
                    &binding.ref_client_msg_id,
                    &binding.peer_unique_id,
                ],
            )
            .await
            .map_err(|e| Error::database("spooling offline message", e))?;
            Ok(())
        }
        .await;

        if let Err(err) = body_res {
            let _ = tx.rollback().await;
            return Err(err);
        }
        tx.commit()
            .await
            .map_err(|e| Error::database("spooling offline message", e))?;
        Ok(())
    }

    /// Returns all undelivered offline messages for a user, oldest first.
    pub async fn pending_messages(&self, to_user_id: i64) -> Result<Vec<SpooledMessage>, Error> {
        let client = self.get_client("querying offline messages").await?;
        let rows = client
            .query(
                "SELECT om.id, om.from_user_id, om.from_unique_id, COALESCE(u.nickname, ''), \
                        om.message, om.sent_at, om.sender_public_key, om.recipient_public_key, \
                        om.client_msg_id, om.from_device_id, om.to_device_id, om.dm_action, \
                        om.ref_client_msg_id, om.peer_unique_id \
                 FROM offline_messages om \
                 LEFT JOIN users u ON u.id = om.from_user_id \
                 WHERE om.to_user_id = $1 AND om.delivered_at IS NULL \
                 ORDER BY om.sent_at, om.id",
                &[&to_user_id],
            )
            .await
            .map_err(|e| Error::database("querying offline messages", e))?;
        Ok(rows.into_iter().map(scan_spooled_message).collect())
    }

    /// Returns one page of undelivered offline messages eligible for the
    /// session described by `filter`, in id order after `filter.after_id`.
    pub async fn pending_messages_for(
        &self,
        to_user_id: i64,
        filter: &PendingFilter,
    ) -> Result<Vec<SpooledMessage>, Error> {
        if filter.limit <= 0 {
            return Err(Error::message(
                "querying offline messages: invalid page size",
            ));
        }
        let client = self.get_client("querying offline messages").await?;
        let rows = client
            .query(
                "SELECT om.id, om.from_user_id, om.from_unique_id, COALESCE(u.nickname, ''), \
                        om.message, om.sent_at, om.sender_public_key, om.recipient_public_key, \
                        om.client_msg_id, om.from_device_id, om.to_device_id, om.dm_action, \
                        om.ref_client_msg_id, om.peer_unique_id \
                 FROM offline_messages om \
                 LEFT JOIN users u ON u.id = om.from_user_id \
                 WHERE om.to_user_id = $1 AND om.delivered_at IS NULL AND om.id > $2 \
                   AND ((om.to_device_id <> '' AND om.to_device_id = $3) \
                     OR (om.to_device_id = '' AND NOT $4 AND ((om.sender_public_key = '' AND om.recipient_public_key = '') \
                         OR ($6 <> '' AND om.recipient_public_key = $6)))) \
                 ORDER BY om.id \
                 LIMIT $5",
                &[
                    &to_user_id,
                    &filter.after_id,
                    &filter.device_id,
                    &filter.web,
                    &filter.limit,
                    &filter.recipient_key,
                ],
            )
            .await
            .map_err(|e| Error::database("querying offline messages", e))?;
        Ok(rows.into_iter().map(scan_spooled_message).collect())
    }

    /// Stores a user's X25519 public key (base64) for E2EE.
    pub async fn set_e2e_public_key(&self, user_id: i64, public_key: &str) -> Result<(), Error> {
        let client = self.get_client("storing e2e public key").await?;
        client
            .execute(
                "UPDATE users SET e2e_public_key = $1 WHERE id = $2",
                &[&public_key, &user_id],
            )
            .await
            .map_err(|e| Error::database("storing e2e public key", e))?;
        Ok(())
    }

    /// Returns a user's X25519 public key (`""` when never published).
    pub async fn get_e2e_public_key(&self, unique_id: &str) -> Result<String, Error> {
        let client = self.get_client("loading e2e public key").await?;
        let row = client
            .query_one(
                "SELECT COALESCE(e2e_public_key, '') FROM users WHERE unique_id = $1",
                &[&unique_id],
            )
            .await
            .map_err(|e| Error::database("loading e2e public key", e))?;
        Ok(row.get(0))
    }

    /// Marks the given offline messages as delivered. No-op for an empty slice.
    pub async fn mark_messages_delivered(&self, ids: &[i64]) -> Result<(), Error> {
        if ids.is_empty() {
            return Ok(());
        }
        let client = self
            .get_client("marking offline messages delivered")
            .await?;
        client
            .execute(
                "UPDATE offline_messages SET delivered_at = NOW() WHERE id = ANY($1)",
                &[&ids],
            )
            .await
            .map_err(|e| Error::database("marking offline messages delivered", e))?;
        Ok(())
    }
}

fn scan_spooled_message(row: tokio_postgres::Row) -> SpooledMessage {
    SpooledMessage {
        id: row.get(0),
        from_user_id: row.get(1),
        from_unique_id: row.get(2),
        from_name: row.get(3),
        message: row.get(4),
        sent_at: row.get(5),
        sender_public_key: row.get(6),
        recipient_public_key: row.get(7),
        client_msg_id: row.get(8),
        sender_device_id: row.get(9),
        recipient_device_id: row.get(10),
        dm_action: row.get(11),
        ref_client_msg_id: row.get(12),
        peer_unique_id: row.get(13),
    }
}

async fn migrate_locked(client: &mut Client) -> Result<(), Error> {
    client
        .query_one(
            "SELECT \
                pg_catalog.set_config('search_path', 'public, pg_temp', false), \
                pg_catalog.set_config('default_tablespace', '', false), \
                pg_catalog.set_config('temp_tablespaces', '', false), \
                pg_catalog.set_config('standard_conforming_strings', 'on', false)",
            &[],
        )
        .await
        .map_err(|e| Error::database("securing migration session", e))?;

    client
        .batch_execute(
            "CREATE TABLE IF NOT EXISTS public.schema_migrations ( \
                filename   TEXT PRIMARY KEY, \
                checksum   TEXT NOT NULL, \
                applied_at TIMESTAMPTZ NOT NULL DEFAULT pg_catalog.now(), \
                CONSTRAINT schema_migrations_checksum_sha256 \
                    CHECK (checksum OPERATOR(pg_catalog.~) '^[0-9a-f]{64}$') \
             )",
        )
        .await
        .map_err(|e| Error::database("creating schema_migrations", e))?;

    client
        .batch_execute(
            "ALTER TABLE public.schema_migrations ADD COLUMN IF NOT EXISTS checksum TEXT",
        )
        .await
        .map_err(|e| Error::database("adding schema_migrations checksum", e))?;

    let migrations = load_embedded_migrations();
    let embedded_by_name: HashMap<&str, &EmbeddedMigration> = migrations
        .iter()
        .map(|m| (m.filename.as_str(), m))
        .collect();

    let applied = applied_migrations_on(client).await?;
    let mut applied_names: HashSet<&str> = HashSet::with_capacity(applied.len());
    for record in &applied {
        if !embedded_by_name.contains_key(record.filename.as_str()) {
            return Err(Error::message(format!(
                "applied migration {} is not embedded; the database may have been migrated by a newer binary",
                quote(record.filename.as_bytes())
            )));
        }
        applied_names.insert(record.filename.as_str());
    }

    let mut legacy_baselines: HashSet<String> = HashSet::new();
    for record in &applied {
        let migration = embedded_by_name[record.filename.as_str()];
        let stored = record.checksum.as_deref().unwrap_or("");
        if record.filename == LEGACY_CHAT_CONSISTENCY_FILENAME
            && (stored.is_empty() || stored == LEGACY_CHAT_CONSISTENCY_CHECKSUM)
        {
            repair_legacy_chat_consistency(client, &embedded_by_name)
                .await
                .map_err(|e| {
                    Error::message(format!(
                        "establishing legacy {} compatibility: {e}",
                        record.filename
                    ))
                })?;
            legacy_baselines.insert(record.filename.clone());
            continue;
        }
        if stored.is_empty() {
            continue;
        }
        if stored != migration.checksum {
            return Err(Error::message(format!(
                "migration {} checksum drift: database has {}, embedded file has {}",
                quote(record.filename.as_bytes()),
                quote(stored.as_bytes()),
                quote(migration.checksum.as_bytes()),
            )));
        }
    }

    finalize_migration_ledger(client, &applied, &embedded_by_name, &legacy_baselines).await?;

    for migration in &migrations {
        if applied_names.contains(migration.filename.as_str()) {
            continue;
        }
        if migration.non_transactional {
            let sql = std::str::from_utf8(&migration.content).map_err(|e| {
                Error::message(format!(
                    "applying non-transactional migration {}: invalid UTF-8: {e}",
                    migration.filename
                ))
            })?;
            apply_non_transactional_migration(client, sql)
                .await
                .map_err(|e| {
                    Error::message(format!(
                        "applying non-transactional migration {}: {e}",
                        migration.filename
                    ))
                })?;
            client
                .execute(
                    "INSERT INTO public.schema_migrations (filename, checksum) VALUES ($1, $2)",
                    &[&migration.filename, &migration.checksum],
                )
                .await
                .map_err(|e| {
                    Error::database(format!("recording migration {}", migration.filename), e)
                })?;
        } else {
            apply_transactional_migration(client, migration).await?;
        }

        tracing::info!(file = %migration.filename, "migration applied");
    }

    Ok(())
}

async fn apply_transactional_migration(
    client: &mut Client,
    migration: &EmbeddedMigration,
) -> Result<(), Error> {
    let sql = std::str::from_utf8(&migration.content).map_err(|e| {
        Error::message(format!(
            "applying migration {}: invalid UTF-8: {e}",
            migration.filename
        ))
    })?;
    let tx = client
        .transaction()
        .await
        .map_err(|e| Error::database(format!("beginning migration {}", migration.filename), e))?;
    let body_res: Result<(), Error> = async {
        tx.batch_execute(sql).await.map_err(|e| {
            Error::database(format!("applying migration {}", migration.filename), e)
        })?;
        tx.execute(
            "INSERT INTO public.schema_migrations (filename, checksum) VALUES ($1, $2)",
            &[&migration.filename, &migration.checksum],
        )
        .await
        .map_err(|e| Error::database(format!("recording migration {}", migration.filename), e))?;
        Ok(())
    }
    .await;
    if let Err(err) = body_res {
        let _ = tx.rollback().await;
        return Err(err);
    }
    tx.commit()
        .await
        .map_err(|e| Error::database(format!("committing migration {}", migration.filename), e))?;
    Ok(())
}

pub(crate) async fn applied_migrations_on<C: GenericClient>(
    client: &C,
) -> Result<Vec<AppliedMigration>, Error> {
    let rows = client
        .query(
            "SELECT filename, checksum FROM public.schema_migrations ORDER BY filename",
            &[],
        )
        .await
        .map_err(|e| Error::database("reading schema_migrations", e))?;

    Ok(rows
        .into_iter()
        .map(|row| AppliedMigration {
            filename: row.get(0),
            checksum: row.get(1),
        })
        .collect())
}

async fn finalize_migration_ledger(
    client: &mut Client,
    applied: &[AppliedMigration],
    embedded_by_name: &HashMap<&str, &EmbeddedMigration>,
    legacy_baselines: &HashSet<String>,
) -> Result<(), Error> {
    let tx = client
        .transaction()
        .await
        .map_err(|e| Error::database("beginning migration checksum backfill", e))?;

    let body_res: Result<(), Error> = async {
        for record in applied {
            let legacy_baseline = legacy_baselines.contains(&record.filename);
            let stored = record.checksum.as_deref().unwrap_or("");
            if !stored.is_empty() && !legacy_baseline {
                continue;
            }
            let target_checksum = &embedded_by_name[record.filename.as_str()].checksum;
            let updated = if legacy_baseline {
                tx.execute(
                    "UPDATE public.schema_migrations \
                     SET checksum = $2 \
                     WHERE filename = $1 \
                       AND (checksum IS NULL OR checksum = '' OR checksum = $3)",
                    &[
                        &record.filename,
                        target_checksum,
                        &LEGACY_CHAT_CONSISTENCY_CHECKSUM,
                    ],
                )
                .await
            } else {
                tx.execute(
                    "UPDATE public.schema_migrations \
                     SET checksum = $2 \
                     WHERE filename = $1 AND (checksum IS NULL OR checksum = '')",
                    &[&record.filename, target_checksum],
                )
                .await
            }
            .map_err(|e| {
                Error::database(
                    format!("backfilling checksum for migration {}", record.filename),
                    e,
                )
            })?;

            if updated != 1 {
                return Err(Error::message(format!(
                    "backfilling checksum for migration {}: updated {updated} rows, want 1",
                    record.filename
                )));
            }
        }

        tx.batch_execute("ALTER TABLE public.schema_migrations ALTER COLUMN checksum SET NOT NULL")
            .await
            .map_err(|e| Error::database("requiring migration checksums", e))?;

        let expected_constraint = expected_checksum_constraint_definition(&tx).await?;
        let existing = tx
            .query_opt(
                "SELECT convalidated, pg_catalog.pg_get_constraintdef(oid, false) \
                 FROM pg_catalog.pg_constraint \
                 WHERE conrelid = 'public.schema_migrations'::pg_catalog.regclass \
                   AND conname = $1",
                &[&MIGRATION_CHECKSUM_CONSTRAINT],
            )
            .await
            .map_err(|e| Error::database("checking migration checksum constraint", e))?;

        let mut constraint_validated = false;
        let needs_add = match existing {
            Some(row) => {
                let validated: bool = row.get(0);
                let definition: String = row.get(1);
                if definition != expected_constraint {
                    tx.batch_execute(
                        "ALTER TABLE public.schema_migrations \
                         DROP CONSTRAINT schema_migrations_checksum_sha256",
                    )
                    .await
                    .map_err(|e| {
                        Error::database("replacing mismatched migration checksum constraint", e)
                    })?;
                    true
                } else {
                    constraint_validated = validated;
                    false
                }
            }
            None => true,
        };

        if needs_add {
            tx.batch_execute(
                "ALTER TABLE public.schema_migrations \
                 ADD CONSTRAINT schema_migrations_checksum_sha256 \
                 CHECK (checksum OPERATOR(pg_catalog.~) '^[0-9a-f]{64}$') NOT VALID",
            )
            .await
            .map_err(|e| Error::database("adding migration checksum constraint", e))?;
            constraint_validated = false;
        }

        if !constraint_validated {
            tx.batch_execute(
                "ALTER TABLE public.schema_migrations \
                 VALIDATE CONSTRAINT schema_migrations_checksum_sha256",
            )
            .await
            .map_err(|e| Error::database("validating migration checksum constraint", e))?;
        }
        Ok(())
    }
    .await;

    if let Err(err) = body_res {
        let _ = tx.rollback().await;
        return Err(err);
    }

    tx.commit()
        .await
        .map_err(|e| Error::database("committing migration checksum backfill", e))?;
    Ok(())
}

async fn expected_checksum_constraint_definition(
    tx: &tokio_postgres::Transaction<'_>,
) -> Result<String, Error> {
    tx.batch_execute("DROP TABLE IF EXISTS pg_temp.noxa_migration_checksum_probe")
        .await
        .map_err(|e| Error::database("dropping migration checksum constraint probe", e))?;

    tx.batch_execute(
        "CREATE TEMP TABLE pg_temp.noxa_migration_checksum_probe ( \
            checksum TEXT, \
            CONSTRAINT noxa_migration_checksum_probe_check \
                CHECK (checksum OPERATOR(pg_catalog.~) '^[0-9a-f]{64}$') \
         ) ON COMMIT DROP",
    )
    .await
    .map_err(|e| Error::database("creating migration checksum constraint probe", e))?;

    let row = tx
        .query_one(
            "SELECT pg_catalog.pg_get_constraintdef(c.oid, false) \
             FROM pg_catalog.pg_constraint AS c \
             JOIN pg_catalog.pg_class AS r ON r.oid = c.conrelid \
             WHERE r.relnamespace = pg_catalog.pg_my_temp_schema() \
               AND r.relname = 'noxa_migration_checksum_probe' \
               AND c.conname = $1",
            &[&CHECKSUM_CONSTRAINT_PROBE],
        )
        .await
        .map_err(|e| Error::database("reading migration checksum constraint probe", e))?;
    Ok(row.get(0))
}

async fn acquire_migration_lock<F>(client: &Client, mut on_wait: Option<F>) -> Result<(), Error>
where
    F: FnMut(),
{
    let mut ticker = tokio::time::interval(Duration::from_millis(100));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // Consume immediate initial tick so retries wait 100ms.
    ticker.tick().await;

    loop {
        let row = client
            .query_one(
                "SELECT pg_catalog.pg_try_advisory_lock($1)",
                &[&MIGRATION_ADVISORY_LOCK_ID],
            )
            .await
            .map_err(|e| Error::database("acquiring migration advisory lock", e))?;
        let acquired: bool = row.get(0);
        if acquired {
            return Ok(());
        }
        if let Some(ref mut cb) = on_wait {
            cb();
        }
        ticker.tick().await;
    }
}

async fn release_migration_lock(client: &Client) -> Result<(), Error> {
    let row = tokio::time::timeout(
        PING_TIMEOUT,
        client.query_one(
            "SELECT pg_catalog.pg_advisory_unlock($1)",
            &[&MIGRATION_ADVISORY_LOCK_ID],
        ),
    )
    .await
    .map_err(|_| {
        Error::DeadlineExceeded(
            "releasing migration advisory lock: context deadline exceeded".to_owned(),
        )
    })?
    .map_err(|e| Error::database("releasing migration advisory lock", e))?;

    let unlocked: bool = row.get(0);
    if !unlocked {
        return Err(Error::message(
            "releasing migration advisory lock: lock was not held by the migration connection",
        ));
    }
    Ok(())
}
