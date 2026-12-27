//! PostgreSQL connection pool wrapper and migration engine (port of
//! `internal/store/store.go`).

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use deadpool_postgres::{Hook, HookError, Object, Pool, Runtime, Timeouts};
use noxa_gocompat_strconv::quote;
use sha2::{Digest, Sha256};
use tokio_postgres::{Client, GenericClient};

use crate::dsn::{DedicatedClient, ParsedDsn, build_pool_manager, parse_dsn};
use crate::error::Error;
use crate::migration_index::apply_non_transactional_migration;
use crate::migration_legacy::{
    LEGACY_CHAT_CONSISTENCY_CHECKSUM, LEGACY_CHAT_CONSISTENCY_FILENAME,
    repair_legacy_chat_consistency,
};
use crate::migration_sql::{canonical_migration_sql, no_transaction_migration};
use crate::pii::PIICipher;

include!(concat!(env!("OUT_DIR"), "/embedded_migrations.rs"));

/// Stable PostgreSQL advisory lock ID ("voicxmig") serializing schema
/// migrations across processes.
pub const MIGRATION_ADVISORY_LOCK_ID: i64 = 0x766f_6963_786d_6967;

const MIGRATION_CHECKSUM_CONSTRAINT: &str = "schema_migrations_checksum_sha256";
const CHECKSUM_CONSTRAINT_PROBE: &str = "noxa_migration_checksum_probe_check";
const DEFAULT_POOL_MAX_OPEN: usize = 25;
const PING_TIMEOUT: Duration = Duration::from_secs(5);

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
    pool: Pool,
    dsn: ParsedDsn,
    pii: RwLock<Option<Arc<PIICipher>>>,
    wait_count: AtomicU64,
    wait_duration_nanos: AtomicU64,
    max_lifetime_closed: Arc<AtomicU64>,
    conn_max_lifetime: Duration,
    max_idle: usize,
}

impl Store {
    /// Opens a PostgreSQL connection pool for `database_url`, configures its
    /// size/timeouts, and pings PostgreSQL with a 5-second timeout.
    ///
    /// When `conn_max_lifetime > Duration::ZERO`, connections older than
    /// `conn_max_lifetime` are retired on recycle (and counted in
    /// [`DbPoolStats::max_lifetime_closed`]). `deadpool` does not maintain a
    /// separate idle-connection cap distinct from `max_open` (`max_size`), so
    /// `max_idle` is retained for configuration inspection via
    /// [`Self::max_idle_conns`].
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

        let store = Self {
            pool,
            dsn,
            pii: RwLock::new(None),
            wait_count: AtomicU64::new(0),
            wait_duration_nanos: AtomicU64::new(0),
            max_lifetime_closed,
            conn_max_lifetime,
            max_idle,
        };

        match tokio::time::timeout(PING_TIMEOUT, store.ping()).await {
            Ok(Ok(())) => Ok(store),
            Ok(Err(err)) => {
                store.close();
                Err(err)
            }
            Err(_) => {
                store.close();
                Err(Error::message(
                    "pinging database: context deadline exceeded",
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

    /// Returns a reference to the underlying `deadpool_postgres::Pool`.
    #[must_use]
    pub fn pool(&self) -> &Pool {
        &self.pool
    }

    /// Configured idle target retained for pool configuration inspection.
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
        let status = self.pool.status();
        let in_use = status.size.saturating_sub(status.available);
        DbPoolStats {
            max_open_connections: status.max_size,
            open_connections: status.size,
            in_use,
            idle: status.available,
            waiting: status.waiting,
            wait_count: self.wait_count.load(Ordering::Relaxed),
            wait_duration: Duration::from_nanos(self.wait_duration_nanos.load(Ordering::Relaxed)),
            max_idle_closed: 0,
            max_idle_time_closed: 0,
            max_lifetime_closed: self.max_lifetime_closed.load(Ordering::Relaxed),
        }
    }

    /// Closes the connection pool, preventing new checkouts and dropping idle
    /// connections.
    pub fn close(&self) {
        self.pool.close();
    }

    /// Verifies database connectivity (`SELECT 1`).
    pub async fn ping(&self) -> Result<(), Error> {
        let client = self.get_client("pinging database").await?;
        client
            .simple_query("SELECT 1")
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
            .map_err(|_| Error::message("migrating schema: context deadline exceeded"))?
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

    pub(crate) async fn get_client(&self, context: &str) -> Result<Object, Error> {
        let status_before = self.pool.status();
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
    .map_err(|_| Error::message("releasing migration advisory lock: context deadline exceeded"))?
    .map_err(|e| Error::database("releasing migration advisory lock", e))?;

    let unlocked: bool = row.get(0);
    if !unlocked {
        return Err(Error::message(
            "releasing migration advisory lock: lock was not held by the migration connection",
        ));
    }
    Ok(())
}
