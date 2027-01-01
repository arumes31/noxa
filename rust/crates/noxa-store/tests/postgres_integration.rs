//! Live PostgreSQL integration tests for `noxa-store`.
//!
//! Skipped unless `NOXA_TEST_DATABASE_URL` is set in the environment.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD};
use ed25519_dalek::{Signer as _, SigningKey};
use noxa_admission::{
    Copy as AdmissionCopy, MAX_PENDING_CONTROLS, Manifest, VERSION as ADMISSION_VERSION,
    expected_binding, freeze,
};
use noxa_authorization::{
    Capability, ChannelChangeKind, ChannelPolicy, ChannelTreeChange, Error as AuthError,
    MemberQuery, OverrideEffect, Role, RoleChange, RoleChangeKind, RoleOverride,
};
use noxa_e2ee::{generate_x25519, new_pre_key_bundle};
use noxa_e2ee_ratchet::{Envelope as RatchetEnvelope, VERSION as RATCHET_VERSION};
use noxa_netproto::{
    CallParticipant, CallSession, ChannelInviteRequest, ConversationError, ConversationRequest,
    ConversationSend, DiscussionError, DiscussionRequest, PollDefinition, PollError,
    WebhookRequest, device_approval_transcript, device_envelope_key, device_revocation_transcript,
};
use noxa_olmdir::{
    Bundle as OlmBundle, Key as OlmKey, PROTOCOL as OLM_PROTOCOL, RESET_VERSION, Reset as OlmReset,
    ResetPin, VERSION as OLM_VERSION, publication_digest, verify_reset_chain,
};
use noxa_store::{
    DEVICE_KIND_DESKTOP, DEVICE_KIND_WEB, DEVICE_REVOKED_BY_ADMIN_RESET, DEVICE_REVOKED_BY_USER,
    DMKeyBinding, FileRecord, HistoryChunk, LEGACY_CHAT_CONSISTENCY_CHECKSUM,
    LEGACY_CHAT_CONSISTENCY_FILENAME, MAX_OPEN_COMPLAINTS, NewDevice, OlmSource, PIICipher,
    Passkey, PendingFilter, PreKey, PreKeyBundle, PushSubscription, RoleChannelCreate,
    RoleChannelSettings, SignedRevocation, Store, acquire_role_process_lease, add_months,
    audit_partition_for, load_embedded_migrations, month_start, olm_key_lifecycle_proof,
    olm_reset_digest, parse_audit_partition, quote_identifier,
};
use noxa_traffic::{Bucket, Counter, Counts, Recorder};
use time::OffsetDateTime;
use url::Url;

fn test_base_dsn() -> Option<String> {
    std::env::var("NOXA_TEST_DATABASE_URL")
        .ok()
        .filter(|s| !s.trim().is_empty())
}

fn with_dbname(base: &str, dbname: &str) -> String {
    let mut u = Url::parse(base).expect("valid NOXA_TEST_DATABASE_URL");
    u.set_path(&format!("/{dbname}"));
    u.into()
}

fn with_user_pass_db(base: &str, user: &str, pass: &str, dbname: &str) -> String {
    let mut u = Url::parse(base).expect("valid NOXA_TEST_DATABASE_URL");
    u.set_username(user).unwrap();
    u.set_password(Some(pass)).unwrap();
    u.set_path(&format!("/{dbname}"));
    u.into()
}

fn unique_suffix() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos()
}

async fn create_scratch_db(base: &str, prefix: &str) -> (Store, String, String) {
    let admin = Store::new(base, 2, 1, Duration::from_secs(60))
        .await
        .expect("connect admin db");
    let dbname = format!("{prefix}_{}", unique_suffix());
    let client = admin.pool().get().await.unwrap();
    client
        .batch_execute(&format!("CREATE DATABASE {}", quote_identifier(&dbname)))
        .await
        .expect("create scratch db");
    let scratch_dsn = with_dbname(base, &dbname);
    (admin, dbname, scratch_dsn)
}

async fn drop_scratch_db(admin: &Store, dbname: &str) {
    if let Ok(client) = admin.pool().get().await {
        let _ = client
            .batch_execute(&format!(
                "DROP DATABASE IF EXISTS {} WITH (FORCE)",
                quote_identifier(dbname)
            ))
            .await;
    }
    admin.close();
}

#[tokio::test]
async fn fresh_install_migrations_schema_privileges_and_pii() {
    let Some(base) = test_base_dsn() else {
        eprintln!("NOXA_TEST_DATABASE_URL not set; skipping live postgres test");
        return;
    };

    let (admin, dbname, dsn) = create_scratch_db(&base, "noxa_rs_store").await;
    let store = Store::new(&dsn, 5, 2, Duration::from_secs(60))
        .await
        .expect("open scratch store");

    // Pool stats & ping.
    store.ping().await.expect("ping");
    let stats = store.stats();
    assert_eq!(stats.max_open_connections, 5);
    assert!(stats.open_connections >= 1);

    // Unmarked DB fails CheckFreshInstall.
    let err = store.check_fresh_install().await.unwrap_err();
    assert!(err.is_fresh_database_required());

    // Claim empty DB, then migrate all embedded files.
    store.ensure_fresh_install().await.expect("ensure fresh");
    store.check_fresh_install().await.expect("check fresh");
    store
        .ensure_fresh_install()
        .await
        .expect("repeat ensure fresh");

    // Capture a pooled backend PID before migration.
    let before_pid: i32 = store
        .pool()
        .get()
        .await
        .unwrap()
        .query_one("SELECT pg_catalog.pg_backend_pid()", &[])
        .await
        .unwrap()
        .get(0);

    store
        .migrate_context(Duration::from_secs(120))
        .await
        .expect("initial migrate");

    // Verify SchemaVersion matches last embedded migration.
    let migrations = load_embedded_migrations();
    let version = store.schema_version().await.expect("schema version");
    assert_eq!(version, migrations.last().unwrap().filename);

    // Idempotent second migrate.
    store.migrate().await.expect("repeat migrate");

    // Pool connection still works (and migration used a dedicated session).
    let after_pid: i32 = store
        .pool()
        .get()
        .await
        .unwrap()
        .query_one("SELECT pg_catalog.pg_backend_pid()", &[])
        .await
        .unwrap()
        .get(0);
    assert_eq!(before_pid, after_pid);

    // Superuser fails CheckRuntimePrivileges.
    assert!(store.check_runtime_privileges().await.is_err());

    // Create a DML-only runtime role and verify CheckSchema + CheckRuntimePrivileges pass.
    let role = format!("noxa_rs_rt_{}", unique_suffix());
    let quoted_role = quote_identifier(&role);
    let quoted_db = quote_identifier(&dbname);
    let password = "test-runtime-password";
    {
        let c = store.pool().get().await.unwrap();
        c.batch_execute(&format!(
            "CREATE ROLE {quoted_role} LOGIN PASSWORD '{password}'; \
             REVOKE ALL ON DATABASE {quoted_db} FROM PUBLIC; \
             GRANT CONNECT ON DATABASE {quoted_db} TO {quoted_role}; \
             REVOKE CREATE ON SCHEMA public FROM PUBLIC; \
             GRANT USAGE ON SCHEMA public TO {quoted_role}; \
             GRANT SELECT,INSERT,UPDATE,DELETE ON ALL TABLES IN SCHEMA public TO {quoted_role}; \
             GRANT USAGE,SELECT ON ALL SEQUENCES IN SCHEMA public TO {quoted_role}; \
             REVOKE ALL ON public.schema_migrations,public.noxa_install_generation FROM {quoted_role}; \
             GRANT SELECT ON public.schema_migrations,public.noxa_install_generation TO {quoted_role};"
        ))
        .await
        .expect("create runtime role");
    }

    let rt_dsn = with_user_pass_db(&base, &role, password, &dbname);
    let rt_store = Store::new(&rt_dsn, 2, 1, Duration::from_secs(60))
        .await
        .expect("open runtime store");
    rt_store
        .verify_runtime_schema()
        .await
        .expect("runtime schema + privileges");
    rt_store.close();

    // Test PII set/omit/clear/get against real user_private_data table.
    let cipher = Arc::new(PIICipher::new(&[0x11u8; 32]).unwrap());
    store.set_pii_cipher(Some(cipher));
    let user_id: i64 = store
        .pool()
        .get()
        .await
        .unwrap()
        .query_one(
            "INSERT INTO users(unique_id, nickname) VALUES('rs-pii-u1', 'PII User') RETURNING id",
            &[],
        )
        .await
        .unwrap()
        .get(0);

    assert!(store.user_pii(user_id).await.unwrap_err().is_no_pii());
    store
        .set_user_pii(user_id, Some("person@example.test"), Some("192.0.2.10"))
        .await
        .unwrap();
    store
        .set_user_pii(user_id, None, Some("192.0.2.11"))
        .await
        .unwrap();
    assert_eq!(
        store.user_pii(user_id).await.unwrap(),
        ("person@example.test".to_owned(), "192.0.2.11".to_owned())
    );
    store.set_user_pii(user_id, Some(""), None).await.unwrap();
    assert_eq!(
        store.user_pii(user_id).await.unwrap(),
        (String::new(), "192.0.2.11".to_owned())
    );

    // Mismatched checksum constraint is repaired by migrate().
    {
        let c = store.pool().get().await.unwrap();
        c.batch_execute(
            "ALTER TABLE public.schema_migrations DROP CONSTRAINT schema_migrations_checksum_sha256; \
             ALTER TABLE public.schema_migrations ADD CONSTRAINT schema_migrations_checksum_sha256 CHECK (pg_catalog.length(checksum) = 64);",
        )
        .await
        .unwrap();
    }
    store.migrate().await.expect("repair checksum constraint");
    {
        let c = store.pool().get().await.unwrap();
        let bad = "A".repeat(64);
        assert!(
            c.execute(
                "UPDATE public.schema_migrations SET checksum = $1 WHERE filename = '001_init.sql'",
                &[&bad]
            )
            .await
            .is_err(),
            "repaired constraint must reject uppercase hex"
        );
    }

    // Checksum drift is rejected.
    {
        let c = store.pool().get().await.unwrap();
        let drifted = "0".repeat(64);
        c.execute(
            "UPDATE public.schema_migrations SET checksum = $1 WHERE filename = '001_init.sql'",
            &[&drifted],
        )
        .await
        .unwrap();
    }
    let drift_err = store.migrate().await.unwrap_err();
    assert!(
        drift_err.to_string().contains("checksum drift"),
        "unexpected drift error: {drift_err}"
    );

    // Cleanup role and database.
    {
        let c = store.pool().get().await.unwrap();
        let _ = c
            .batch_execute(&format!(
                "DROP OWNED BY {quoted_role}; DROP ROLE IF EXISTS {quoted_role};"
            ))
            .await;
    }
    store.close();
    drop_scratch_db(&admin, &dbname).await;
}

/// A limit that only drops the waiting left the query running in PostgreSQL and
/// gave its connection to the next caller, who then waited for it too.
#[tokio::test]
async fn an_abandoned_query_ends_and_its_connection_is_never_handed_out_busy() {
    let Some(base) = test_base_dsn() else {
        return;
    };
    let (admin, dbname, dsn) = create_scratch_db(&base, "noxa_rs_abandoned").await;
    let other = Store::new(&dsn, 1, 1, Duration::from_secs(60))
        .await
        .expect("open the other store");
    let blocker = other.pool().get().await.unwrap();
    blocker
        .batch_execute(
            "CREATE TABLE t (n int); INSERT INTO t VALUES (1); SELECT pg_advisory_lock(7)",
        )
        .await
        .unwrap();
    let store = Store::new(&dsn, 2, 2, Duration::from_secs(60))
        .await
        .expect("open store");
    let limit = Duration::from_millis(300);
    let wait = "SELECT pg_advisory_xact_lock(7)";

    // One waits inside a transaction that already changed a row, one outside.
    let in_transaction = async {
        let mut client = store.pool().get().await.unwrap();
        let tx = client.transaction().await.unwrap();
        tx.execute("UPDATE t SET n = 2", &[]).await.unwrap();
        tx.execute(wait, &[]).await.unwrap();
        tx.commit().await.unwrap();
    };
    let alone = async {
        let client = store.pool().get().await.unwrap();
        client.query_one(wait, &[]).await.unwrap();
    };
    let (first, second) = tokio::join!(
        tokio::time::timeout(limit, in_transaction),
        tokio::time::timeout(limit, alone),
    );
    assert!(first.is_err() && second.is_err(), "both must hit the limit");

    // The lock is still held, and yet both connections answer at once.
    let both = async {
        let a = store.pool().get().await.unwrap();
        let b = store.pool().get().await.unwrap();
        let n: i32 = a.query_one("SELECT n FROM t", &[]).await.unwrap().get(0);
        assert_eq!(n, 1, "the abandoned transaction was rolled back");
        b.execute("UPDATE t SET n = 3", &[]).await.unwrap();
    };
    tokio::time::timeout(Duration::from_secs(3), both)
        .await
        .expect("no connection is stuck on an abandoned query");
    assert_eq!(store.stats().in_use, 0);
    let busy: i64 = blocker
        .query_one(
            "SELECT count(*) FROM pg_stat_activity \
             WHERE datname = current_database() AND pid <> pg_backend_pid() \
               AND (state <> 'idle' OR wait_event_type = 'Lock')",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    assert_eq!(busy, 0, "no query and no transaction is left in PostgreSQL");

    drop(blocker);
    other.close();
    store.close();
    drop_scratch_db(&admin, &dbname).await;
}

#[tokio::test]
async fn many_requests_that_run_out_together_open_no_flood_of_connections() {
    const POOL: usize = 8;
    let Some(base) = test_base_dsn() else {
        return;
    };
    let (admin, dbname, dsn) = create_scratch_db(&base, "noxa_rs_storm").await;
    let other = Store::new(&dsn, 1, 1, Duration::from_secs(60))
        .await
        .expect("open the other store");
    let blocker = other.pool().get().await.unwrap();
    blocker
        .batch_execute("SELECT pg_advisory_lock(7)")
        .await
        .unwrap();
    let store = Arc::new(
        Store::new(&dsn, POOL, POOL, Duration::from_secs(60))
            .await
            .expect("open store"),
    );
    let mut requests = tokio::task::JoinSet::new();
    for _ in 0..40 {
        let store = Arc::clone(&store);
        requests.spawn(tokio::time::timeout(
            Duration::from_millis(300),
            async move {
                let mut client = store.pool().get().await.unwrap();
                let tx = client.transaction().await.unwrap();
                tx.execute("SELECT pg_advisory_xact_lock(7)", &[])
                    .await
                    .unwrap();
            },
        ));
    }
    let answers = async {
        while let Some(request) = requests.join_next().await {
            request.unwrap().unwrap_err();
        }
        // Every place of the pool is usable again, all at once.
        let mut held = Vec::new();
        for _ in 0..POOL {
            let client = store.pool().get().await.unwrap();
            client.query_one("SELECT 1", &[]).await.unwrap();
            held.push(client);
        }
    };
    tokio::pin!(answers);
    let mut most = 0;
    let limit = tokio::time::sleep(Duration::from_secs(10));
    tokio::pin!(limit);
    loop {
        tokio::select! {
            () = &mut answers => break,
            () = &mut limit => panic!("the pool stayed used up"),
            () = tokio::time::sleep(Duration::from_millis(5)) => {}
        }
        assert!(store.stats().open_connections <= POOL);
        let open: i64 = blocker
            .query_one(
                "SELECT count(*) FROM pg_stat_activity \
                 WHERE datname = current_database() AND pid <> pg_backend_pid()",
                &[],
            )
            .await
            .unwrap()
            .get(0);
        most = most.max(open);
    }
    // A closed connection may still be ending while its successor starts.
    // The short connections that carry the cancellations are not listed here.
    assert!(most <= 2 * POOL as i64, "{most} connections at once");

    drop(blocker);
    other.close();
    store.close();
    drop_scratch_db(&admin, &dbname).await;
}

/// The task that ends an abandoned query is dropped with the runtime.
#[test]
fn a_shutdown_does_not_wait_for_abandoned_queries() {
    let Some(base) = test_base_dsn() else {
        return;
    };
    let outer = tokio::runtime::Runtime::new().unwrap();
    let (admin, dbname, dsn) = outer.block_on(create_scratch_db(&base, "noxa_rs_shutdown"));
    let other = outer
        .block_on(Store::new(&dsn, 1, 1, Duration::from_secs(60)))
        .unwrap();
    let blocker = outer.block_on(other.pool().get()).unwrap();
    outer
        .block_on(blocker.batch_execute("SELECT pg_advisory_lock(7)"))
        .unwrap();

    let server = tokio::runtime::Runtime::new().unwrap();
    server.block_on(async {
        let store = Store::new(&dsn, 1, 1, Duration::from_secs(60))
            .await
            .unwrap();
        let client = store.pool().get().await.unwrap();
        let wait = client.batch_execute("SELECT pg_advisory_xact_lock(7)");
        tokio::time::timeout(Duration::from_millis(200), wait)
            .await
            .unwrap_err();
        drop(client);
        store.close();
    });
    drop(server);
    // Had it waited, the query would have been cancelled by now.
    let row = outer
        .block_on(blocker.query_one(
            "SELECT count(*) FROM pg_stat_activity \
             WHERE datname = current_database() AND wait_event = 'advisory'",
            &[],
        ))
        .unwrap();
    assert_eq!(row.get::<_, i64>(0), 1);

    outer.block_on(async {
        drop(blocker);
        other.close();
        drop_scratch_db(&admin, &dbname).await;
    });
}

#[tokio::test]
async fn ordinary_use_keeps_the_same_connection() {
    let Some(base) = test_base_dsn() else {
        return;
    };
    let (admin, dbname, dsn) = create_scratch_db(&base, "noxa_rs_reuse").await;
    let store = Store::new(&dsn, 1, 1, Duration::from_secs(60))
        .await
        .expect("open store");
    // Right after the drop, before any other task runs: back without a check.
    let back = || assert_eq!(store.stats().in_use, 0);
    let pid = async || -> i32 {
        let client = store.pool().get().await.unwrap();
        let row = client.query_one("SELECT pg_backend_pid()", &[]).await;
        row.unwrap().get(0)
    };
    let first = pid().await;
    back();
    store.ping().await.unwrap();
    back();
    {
        let mut client = store.pool().get().await.unwrap();
        let tx = client.transaction().await.unwrap();
        tx.batch_execute("CREATE TABLE kept (n int)").await.unwrap();
        tx.commit().await.unwrap();
        let tx = client
            .build_transaction()
            .isolation_level(tokio_postgres::IsolationLevel::RepeatableRead)
            .read_only(true)
            .start()
            .await
            .unwrap();
        tx.query("SELECT n FROM kept", &[]).await.unwrap();
        tx.rollback().await.unwrap();
        client.batch_execute("no such statement").await.unwrap_err();
    }
    back();
    assert_eq!(pid().await, first);
    {
        let mut client = store.pool().get().await.unwrap();
        let tx = client.transaction().await.unwrap();
        tx.batch_execute("CREATE TABLE gone (n int)").await.unwrap();
        // Dropped without an answer to its rollback, like after a `?`.
    }
    assert_eq!(store.stats().in_use, 1);
    let client = store.pool().get().await.unwrap();
    let row = client
        .query_one(
            "SELECT to_regclass('gone') IS NULL AND to_regclass('kept') IS NOT NULL",
            &[],
        )
        .await
        .unwrap();
    assert!(row.get::<_, bool>(0));

    drop(client);
    store.close();
    drop_scratch_db(&admin, &dbname).await;
}

#[tokio::test]
async fn conn_max_lifetime_retires_aged_pool_connections() {
    let Some(base) = test_base_dsn() else {
        return;
    };
    let (admin, dbname, dsn) = create_scratch_db(&base, "noxa_rs_lifetime").await;
    let store = Store::new(&dsn, 1, 1, Duration::from_millis(80))
        .await
        .expect("open lifetime store");

    let first_pid: i32 = store
        .pool()
        .get()
        .await
        .unwrap()
        .query_one("SELECT pg_catalog.pg_backend_pid()", &[])
        .await
        .unwrap()
        .get(0);

    tokio::time::sleep(Duration::from_millis(120)).await;

    let second_pid: i32 = store
        .pool()
        .get()
        .await
        .unwrap()
        .query_one("SELECT pg_catalog.pg_backend_pid()", &[])
        .await
        .unwrap()
        .get(0);

    assert_ne!(
        first_pid, second_pid,
        "expired connection should be replaced by a new backend session"
    );
    assert!(
        store.stats().max_lifetime_closed >= 1,
        "max_lifetime_closed should count expired connection retirements"
    );

    store.close();
    drop_scratch_db(&admin, &dbname).await;
}

#[tokio::test]
async fn unused_connections_above_the_idle_limit_are_closed() {
    let Some(base) = test_base_dsn() else {
        return;
    };
    let (admin, dbname, dsn) = create_scratch_db(&base, "noxa_rs_idle").await;
    let store = Store::new(&dsn, 4, 1, Duration::ZERO).await.unwrap();
    let mut held = Vec::new();
    for _ in 0..4 {
        held.push(store.pool().get().await.unwrap());
    }
    tokio::time::sleep(noxa_store::IDLE_TRIM_INTERVAL + Duration::from_secs(1)).await;
    assert_eq!(store.stats().open_connections, 4, "in use, not idle");

    drop(held);
    tokio::time::sleep(noxa_store::IDLE_TRIM_INTERVAL + Duration::from_secs(1)).await;
    let stats = store.stats();
    assert_eq!((stats.open_connections, stats.idle), (1, 1));
    assert_eq!(stats.max_idle_closed, 3);

    store.close();
    drop_scratch_db(&admin, &dbname).await;
}

#[tokio::test]
async fn fresh_install_rejects_non_empty_unmarked_database() {
    let Some(base) = test_base_dsn() else {
        return;
    };
    let (admin, dbname, dsn) = create_scratch_db(&base, "noxa_rs_nonempty").await;
    let store = Store::new(&dsn, 2, 1, Duration::from_secs(60))
        .await
        .unwrap();

    store
        .pool()
        .get()
        .await
        .unwrap()
        .batch_execute("CREATE TABLE public.users (id BIGINT PRIMARY KEY)")
        .await
        .unwrap();

    let err = store.ensure_fresh_install().await.unwrap_err();
    assert!(err.is_fresh_database_required());

    let has_marker: bool = store
        .pool()
        .get()
        .await
        .unwrap()
        .query_one(
            "SELECT pg_catalog.to_regclass('public.noxa_install_generation') IS NOT NULL",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    assert!(!has_marker);

    store.close();
    drop_scratch_db(&admin, &dbname).await;
}

#[tokio::test]
async fn role_process_lease_excludes_competitors_and_reacquires_after_close() {
    let Some(base) = test_base_dsn() else {
        return;
    };
    let (admin, dbname, dsn) = create_scratch_db(&base, "noxa_rs_lease").await;

    let serving = acquire_role_process_lease(&dsn)
        .await
        .expect("acquire serving lease");
    serving.check().await.expect("check serving lease");

    let busy = acquire_role_process_lease(&dsn).await.err().expect("busy");
    assert!(busy.is_role_process_busy());

    serving.check().await.expect("serving still held");
    serving.close().await.expect("close serving lease");

    let lost = serving.check().await.unwrap_err();
    assert!(lost.is_role_process_lease_lost());

    let offline = acquire_role_process_lease(&dsn)
        .await
        .expect("reacquire after close");
    offline.check().await.expect("check offline lease");
    offline.close().await.expect("close offline lease");

    drop_scratch_db(&admin, &dbname).await;
}

#[tokio::test]
async fn audit_partitions_create_move_default_and_drop_retention() {
    let Some(base) = test_base_dsn() else {
        return;
    };
    let (admin, dbname, dsn) = create_scratch_db(&base, "noxa_rs_audit").await;
    let store = Store::new(&dsn, 4, 1, Duration::from_secs(60))
        .await
        .unwrap();
    store.ensure_fresh_install().await.unwrap();
    store.migrate().await.unwrap();

    let now = OffsetDateTime::now_utc();
    let future = add_months(month_start(now), 14);
    {
        let c = store.pool().get().await.unwrap();
        let future_ts = future + time::Duration::hours(48);
        c.execute(
            "INSERT INTO public.audit_log (action, created_at) VALUES ('test.future', $1)",
            &[&future_ts],
        )
        .await
        .unwrap();
    }

    let report = store
        .maintain_audit_partitions(add_months(now, 2), 0)
        .await
        .expect("maintain partitions");
    assert_eq!(report.moved_rows, 1);

    let cov = store.audit_partition_coverage(now).await.expect("coverage");
    assert!(cov.partitioned);
    assert!(cov.next_month_ready);
    assert!(!cov.default_has_rows);

    // Old partition retention drop.
    let old = add_months(month_start(now), -10);
    store
        .maintain_audit_partitions(old, 0)
        .await
        .expect("create old partition");
    {
        let c = store.pool().get().await.unwrap();
        let old_ts = old + time::Duration::hours(1);
        c.execute(
            "INSERT INTO public.audit_log (action, created_at) VALUES ('test.old', $1), ('test.old', $1), ('test.now', $2)",
            &[&old_ts, &now],
        )
        .await
        .unwrap();
    }
    let dropped = store
        .maintain_audit_partitions(now, 6)
        .await
        .expect("drop old partitions");
    let cutoff = add_months(month_start(now), -6);
    for name in &dropped.dropped {
        let m = parse_audit_partition(name).expect("valid name");
        assert!(add_months(m, 1) <= cutoff);
    }
    let old_name = audit_partition_for(old);
    assert!(dropped.dropped.contains(&old_name));
    assert_eq!(dropped.dropped_rows, 2);

    assert!(store.maintain_audit_partitions(now, -1).await.is_err());

    store.close();
    drop_scratch_db(&admin, &dbname).await;
}

#[tokio::test]
async fn legacy_016_chat_consistency_repairs_in_public() {
    let Some(base) = test_base_dsn() else {
        return;
    };
    let (admin, dbname, dsn) = create_scratch_db(&base, "noxa_rs_legacy16").await;
    let store = Store::new(&dsn, 2, 1, Duration::from_secs(60))
        .await
        .unwrap();

    // Apply migrations up to 015_server_rules.sql manually without 015z/016/016z.
    let migrations = load_embedded_migrations();
    {
        let c = store.pool().get().await.unwrap();
        c.batch_execute(
            "CREATE TABLE public.schema_migrations ( \
                filename TEXT PRIMARY KEY, \
                checksum TEXT, \
                applied_at TIMESTAMPTZ NOT NULL DEFAULT pg_catalog.now() \
             )",
        )
        .await
        .unwrap();
        for m in &migrations {
            if m.filename.as_str() >= "015z_chat_consistency_columns.sql" {
                break;
            }
            c.batch_execute(std::str::from_utf8(&m.content).unwrap())
                .await
                .unwrap();
            c.execute(
                "INSERT INTO public.schema_migrations (filename, checksum) VALUES ($1, $2)",
                &[&m.filename, &m.checksum],
            )
            .await
            .unwrap();
        }
        c.execute(
            "INSERT INTO public.schema_migrations (filename, checksum) VALUES ($1, $2)",
            &[
                &LEGACY_CHAT_CONSISTENCY_FILENAME,
                &LEGACY_CHAT_CONSISTENCY_CHECKSUM,
            ],
        )
        .await
        .unwrap();
    }

    store.migrate().await.expect("repair legacy 016 and finish");
    let stored: String = store
        .pool()
        .get()
        .await
        .unwrap()
        .query_one(
            "SELECT checksum FROM public.schema_migrations WHERE filename = $1",
            &[&LEGACY_CHAT_CONSISTENCY_FILENAME],
        )
        .await
        .unwrap()
        .get(0);
    let want = &migrations
        .iter()
        .find(|m| m.filename == LEGACY_CHAT_CONSISTENCY_FILENAME)
        .unwrap()
        .checksum;
    assert_eq!(&stored, want);

    store.close();
    drop_scratch_db(&admin, &dbname).await;
}

#[tokio::test]
async fn tls_sslmodes_require_verify_ca_and_verify_full_against_postgres() {
    let Ok(base) = std::env::var("NOXA_TEST_DATABASE_TLS_URL") else {
        return;
    };
    let Ok(ca_file) = std::env::var("NOXA_TEST_DATABASE_CA_FILE") else {
        return;
    };
    if base.trim().is_empty() || ca_file.trim().is_empty() {
        return;
    }

    // 1. sslmode=require connects over TLS without CA file.
    let require_dsn = format!("{base}?sslmode=require");
    let s = Store::new(&require_dsn, 2, 1, Duration::from_secs(30))
        .await
        .expect("sslmode=require should connect over TLS");
    s.ping().await.expect("ping over require TLS");
    s.close();

    // 2. sslmode=verify-full with valid CA + matching hostname succeeds.
    let verify_full_dsn = format!("{base}?sslmode=verify-full&sslrootcert={ca_file}");
    let s = Store::new(&verify_full_dsn, 2, 1, Duration::from_secs(30))
        .await
        .expect("sslmode=verify-full with matching CA and host should succeed");
    s.ping().await.expect("ping over verify-full TLS");
    s.close();

    // 3. sslmode=verify-ca with valid CA succeeds even when connecting by IP/alias
    //    that differs from SAN (tested via NOXA_TEST_DATABASE_TLS_ALT_URL if provided).
    if let Ok(alt_base) = std::env::var("NOXA_TEST_DATABASE_TLS_ALT_URL")
        && !alt_base.trim().is_empty()
    {
        let verify_ca_dsn = format!("{alt_base}?sslmode=verify-ca&sslrootcert={ca_file}");
        let s = Store::new(&verify_ca_dsn, 2, 1, Duration::from_secs(30))
            .await
            .expect("sslmode=verify-ca should accept valid CA despite hostname mismatch");
        s.ping().await.expect("ping over verify-ca TLS");
        s.close();

        // verify-full on the mismatched hostname MUST fail!
        let bad_full_dsn = format!("{alt_base}?sslmode=verify-full&sslrootcert={ca_file}");
        assert!(
            Store::new(&bad_full_dsn, 2, 1, Duration::from_secs(30))
                .await
                .is_err(),
            "sslmode=verify-full must reject hostname mismatch"
        );
    }
}

#[tokio::test]
async fn users_spool_e2e_keys_and_default_role_assignment() {
    let Some(base) = test_base_dsn() else {
        return;
    };
    let (admin, dbname, dsn) = create_scratch_db(&base, "noxa_rs_users_spool").await;
    let store = Store::new(&dsn, 4, 1, Duration::from_secs(60))
        .await
        .unwrap();
    store.ensure_fresh_install().await.unwrap();
    store.migrate().await.unwrap();

    // Register users before roles-v1 is configured.
    let u1 = store
        .register_user_with_default_role("u1-uid", "Alice", "hash1", "pem1")
        .await
        .expect("register u1");
    let u2 = store
        .register_user_with_flags(
            "u2-uid",
            "BotBob",
            "hash2",
            "pem2",
            true,
            true,
            Some(&["events:read".to_owned()]),
        )
        .await
        .expect("register u2");
    assert_ne!(u1, u2);

    // Duplicate unique_id triggers unique violation.
    let dup_err = store
        .register_user_with_default_role("u1-uid", "Alice2", "h", "p")
        .await
        .unwrap_err();
    assert!(dup_err.is_unique_violation());

    // E2E public key roundtrip.
    assert_eq!(store.get_e2e_public_key("u1-uid").await.unwrap(), "");
    store
        .set_e2e_public_key(u1, "x25519-pub-b64")
        .await
        .unwrap();
    assert_eq!(
        store.get_e2e_public_key("u1-uid").await.unwrap(),
        "x25519-pub-b64"
    );

    // Offline spool + filtering + delivery + quotas.
    store.set_spool_quotas(3, 2);
    let dev_binding = DMKeyBinding {
        sender_public_key: "sk1".to_owned(),
        recipient_public_key: "rk1".to_owned(),
        client_msg_id: "c1".to_owned(),
        sender_device_id: "sd1".to_owned(),
        recipient_device_id: "dev-a".to_owned(),
        dm_action: String::new(),
        ref_client_msg_id: String::new(),
        peer_unique_id: "u2-uid".to_owned(),
    };
    store
        .spool_message(u1, u2, "u1-uid", "cipher-1", Some(&dev_binding))
        .await
        .unwrap();
    store
        .spool_message(u1, u2, "u1-uid", "cipher-2", Some(&dev_binding))
        .await
        .unwrap();
    // Per-sender cap (2) triggers SpoolFull for another sender.
    let full = store
        .spool_message(u1, u2, "u1-uid", "cipher-3", Some(&dev_binding))
        .await
        .unwrap_err();
    assert!(full.is_spool_full());
    // Self-spool bypasses per-sender cap up to mailbox cap (3).
    store
        .spool_message(u2, u2, "u2-uid", "self-msg", Some(&dev_binding))
        .await
        .unwrap();
    // Mailbox cap (3) now blocks even self-spool.
    assert!(
        store
            .spool_message(u2, u2, "u2-uid", "self-overflow", Some(&dev_binding))
            .await
            .unwrap_err()
            .is_spool_full()
    );

    // PendingMessages returns all 3 in order.
    let all = store.pending_messages(u2).await.unwrap();
    assert_eq!(all.len(), 3);
    assert_eq!(all[0].from_name, "Alice");
    assert_eq!(all[0].client_msg_id, "c1");

    // PendingMessagesFor filters by device and paginates by after_id.
    let page1 = store
        .pending_messages_for(
            u2,
            &PendingFilter {
                device_id: "dev-a".to_owned(),
                web: true,
                recipient_key: String::new(),
                after_id: 0,
                limit: 2,
            },
        )
        .await
        .unwrap();
    assert_eq!(page1.len(), 2);
    let wrong_dev = store
        .pending_messages_for(
            u2,
            &PendingFilter {
                device_id: "dev-b".to_owned(),
                web: true,
                recipient_key: String::new(),
                after_id: 0,
                limit: 10,
            },
        )
        .await
        .unwrap();
    assert!(wrong_dev.is_empty());

    // Mark delivered clears delivered rows from pending.
    store.mark_messages_delivered(&[]).await.unwrap();
    store
        .mark_messages_delivered(&[all[0].id, all[1].id])
        .await
        .unwrap();
    let remaining = store.pending_messages(u2).await.unwrap();
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].id, all[2].id);

    store.close();
    drop_scratch_db(&admin, &dbname).await;
}

#[tokio::test]
async fn full_roles_rbac_lifecycle_channels_home_echo_and_invites() {
    let Some(base) = test_base_dsn() else {
        return;
    };
    let (admin, dbname, dsn) = create_scratch_db(&base, "noxa_rs_rbac").await;
    let store = Store::new(&dsn, 4, 1, Duration::from_secs(60))
        .await
        .unwrap();
    store.ensure_fresh_install().await.unwrap();
    store.migrate().await.unwrap();

    let owner_id = store
        .register_user_with_default_role("owner-uid", "Owner", "hash-o", "pem-o")
        .await
        .unwrap();
    let member_id = store
        .register_user_with_default_role("member-uid", "Member", "hash-m", "pem-m")
        .await
        .unwrap();

    // Unprepared inspection + owner not found.
    assert!(
        store
            .inspect_role_setup("missing-uid")
            .await
            .unwrap_err()
            .is_role_setup_owner_not_found()
    );
    let report = store.inspect_role_setup("owner-uid").await.unwrap();
    assert_eq!(report.state, "unprepared");
    assert!(!report.configured);
    assert_eq!(report.counts.get("users"), Some(&2));

    // Active policy refuses before prepare/activate.
    assert!(matches!(
        store
            .active_role_policy()
            .await
            .unwrap_err()
            .as_authorization(),
        Some(AuthError::RolesNotConfigured)
    ));

    // Prepare role policy.
    let prepared = store.prepare_role_policy(owner_id).await.unwrap();
    assert_eq!(prepared.revision, 1);
    assert_eq!(prepared.owner_id, owner_id);
    assert_eq!(prepared.roles.len(), 4);
    assert!(matches!(
        store
            .active_role_policy()
            .await
            .unwrap_err()
            .as_authorization(),
        Some(AuthError::RolesInactive)
    ));
    let prep_report = store.inspect_role_setup("owner-uid").await.unwrap();
    assert_eq!(prep_report.state, "prepared_inactive");

    // Activate prepared policy (rotates global scope 0).
    let act = store
        .activate_prepared_role_policy("owner-uid", || Ok((1, vec![0xAA; 72])))
        .await
        .unwrap();
    assert_eq!(act.rotated_scopes, 1);
    assert_eq!(store.count_scope_keys().await.unwrap(), 1);
    assert!(
        store
            .activate_prepared_role_policy("owner-uid", || Ok((1, vec![0xBB; 72])))
            .await
            .unwrap_err()
            .is_role_setup_already_active()
    );

    let mut policy = store.active_role_policy().await.unwrap();
    assert_eq!(policy.revision, 1);

    // Create a custom role, update it, set default member role, and verify new user auto-gets it.
    policy = store
        .change_role_policy(
            owner_id,
            RoleChange {
                kind: RoleChangeKind::ROLE_CREATE,
                expected_revision: policy.revision,
                role: Role {
                    name: "Helper".to_owned(),
                    color: "#336699".to_owned(),
                    hoist: true,
                    mentionable: true,
                    permissions: vec![Capability::VIEW_CHANNEL, Capability::SEND_MESSAGES],
                    ..Role::default()
                },
                ..RoleChange::default()
            },
        )
        .await
        .unwrap();
    let helper = policy
        .roles
        .iter()
        .find(|r| r.name == "Helper")
        .unwrap()
        .clone();

    policy = store
        .change_role_policy(
            owner_id,
            RoleChange {
                kind: RoleChangeKind::DEFAULT_MEMBER_ROLE_SET,
                expected_revision: policy.revision,
                role_id: helper.id,
                ..RoleChange::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(policy.default_member_role_id, helper.id);

    // Register a new user while active with default role configured.
    let newcomer_id = store
        .register_user_with_default_role("new-uid", "Newcomer", "h-n", "p-n")
        .await
        .unwrap();
    policy = store.role_policy().await.unwrap();
    let newcomer_entry = policy
        .members
        .iter()
        .find(|m| m.user_id == newcomer_id)
        .expect("newcomer auto-assigned default role");
    assert_eq!(newcomer_entry.role_ids, vec![helper.id]);

    // Assign role to an existing member + enroll a guest atomically.
    policy = store
        .change_role_policy(
            owner_id,
            RoleChange {
                kind: RoleChangeKind::MEMBER_ROLES_SET,
                expected_revision: policy.revision,
                user_id: member_id,
                role_ids: vec![helper.id],
                ..RoleChange::default()
            },
        )
        .await
        .unwrap();

    let (guest_policy, guest_id) = store
        .assign_guest_roles(
            owner_id,
            "guest-uid-1",
            "guest-pem-1",
            "GuestOne",
            RoleChange {
                kind: RoleChangeKind::MEMBER_ROLES_SET,
                expected_revision: policy.revision,
                member_unique_id: "guest-uid-1".to_owned(),
                role_ids: vec![helper.id],
                ..RoleChange::default()
            },
        )
        .await
        .unwrap();
    assert!(guest_id > 0);
    policy = guest_policy;

    // Duplicate public key on another guest enroll is rejected as RoleInvalid.
    let dup_guest = store
        .assign_guest_roles(
            owner_id,
            "guest-uid-2",
            "guest-pem-1",
            "GuestTwo",
            RoleChange {
                kind: RoleChangeKind::MEMBER_ROLES_SET,
                expected_revision: policy.revision,
                member_unique_id: "guest-uid-2".to_owned(),
                role_ids: vec![helper.id],
                ..RoleChange::default()
            },
        )
        .await
        .unwrap_err();
    assert!(matches!(
        dup_guest.as_authorization(),
        Some(AuthError::RoleInvalid(_))
    ));

    // RoleMembers pagination & search.
    let members_page = store
        .role_members(
            owner_id,
            &MemberQuery {
                channel_id: 0,
                expected_revision: policy.revision,
                search: "Guest".to_owned(),
                after_id: 0,
            },
        )
        .await
        .unwrap();
    assert_eq!(members_page.entries.len(), 1);
    assert_eq!(members_page.entries[0].user_id, guest_id);
    assert_eq!(members_page.entries[0].role_ids, vec![helper.id]);

    // Home channels & Public pool reconciliation.
    policy = store.ensure_home_channels().await.unwrap();
    let home_id = policy
        .channels
        .iter()
        .find(|c| c.system_kind == "home")
        .expect("home Lobby")
        .channel_id;
    let public_ids: Vec<i64> = policy
        .channels
        .iter()
        .filter(|c| c.system_kind == "public")
        .map(|c| c.channel_id)
        .collect();
    assert_eq!(public_ids.len(), 2);

    // Occupying one public room causes ReconcilePublicChannels to create a 3rd.
    let occupied = HashSet::from([public_ids[0]]);
    policy = store
        .reconcile_public_channels(policy.revision, &occupied)
        .await
        .unwrap();
    assert_eq!(
        policy
            .channels
            .iter()
            .filter(|c| c.system_kind == "public")
            .count(),
        3
    );

    // EnsureEchoChannel creates loopback channel and is idempotent.
    let echo_id = store.ensure_echo_channel("Echo Test").await.unwrap();
    assert_eq!(
        store.ensure_echo_channel("Echo Test").await.unwrap(),
        echo_id
    );
    policy = store.role_policy().await.unwrap();

    // Channel CRUD via ChangeRoleChannel / EditRoleChannel / PruneTemporaryRoleChannel.
    let (p_after_create, custom_ch_id) = store
        .change_role_channel(
            owner_id,
            ChannelTreeChange {
                kind: ChannelChangeKind::CREATE,
                expected_revision: policy.revision,
                parent_id: home_id,
                temporary: false,
                access: ChannelPolicy {
                    parent_id: home_id,
                    synced: false,
                    overrides: vec![RoleOverride {
                        role_id: policy.everyone_id,
                        user_id: 0,
                        capability: Capability::VIEW_CHANNEL,
                        effect: OverrideEffect::ALLOW,
                    }],
                    ..ChannelPolicy::default()
                },
                ..ChannelTreeChange::default()
            },
            Some(&RoleChannelCreate {
                name: "General".to_owned(),
                topic: "Welcome".to_owned(),
                channel_type: 2,
                opus_bitrate: 48_000,
                opus_fec: true,
                ..RoleChannelCreate::default()
            }),
        )
        .await
        .unwrap();
    policy = p_after_create;

    policy = store
        .edit_role_channel(
            owner_id,
            custom_ch_id,
            policy.revision,
            &RoleChannelSettings {
                password_hash: Some("secret-ch-hash".to_owned()),
                name: "General Chat".to_owned(),
                topic: "Updated".to_owned(),
                description: "Desc".to_owned(),
                order_index: 5,
                max_clients: 20,
                slow_mode_seconds: 2,
                opus_bitrate: 64_000,
                opus_fec: true,
                opus_dtx: false,
                opus_stereo: true,
            },
        )
        .await
        .unwrap();

    // Create temporary channel and prune it.
    let (p_temp, temp_ch_id) = store
        .change_role_channel(
            owner_id,
            ChannelTreeChange {
                kind: ChannelChangeKind::CREATE,
                expected_revision: policy.revision,
                parent_id: custom_ch_id,
                temporary: true,
                access: ChannelPolicy {
                    parent_id: custom_ch_id,
                    synced: true,
                    ..ChannelPolicy::default()
                },
                ..ChannelTreeChange::default()
            },
            Some(&RoleChannelCreate {
                name: "TempRoom".to_owned(),
                channel_type: 0,
                ..RoleChannelCreate::default()
            }),
        )
        .await
        .unwrap();
    policy = store
        .prune_temporary_role_channel(temp_ch_id, p_temp.revision)
        .await
        .unwrap();
    assert!(!policy.channels.iter().any(|c| c.channel_id == temp_ch_id));

    // Move custom channel to root with explicit order_index, then move it back under home.
    let (p_moved, _) = store
        .change_role_channel(
            owner_id,
            ChannelTreeChange {
                kind: ChannelChangeKind::MOVE,
                expected_revision: policy.revision,
                channel_id: custom_ch_id,
                parent_id: 0,
                sync_to_parent: false,
                order_index: Some(9),
                ..ChannelTreeChange::default()
            },
            None,
        )
        .await
        .unwrap();
    assert_eq!(
        p_moved
            .channels
            .iter()
            .find(|c| c.channel_id == custom_ch_id)
            .unwrap()
            .parent_id,
        0
    );
    let policy = p_moved;

    // Channel invites: get (inactive) -> regenerate -> resolve (ok & wrong hash) -> revoke.
    let token_hash = [0x5Au8; 32];
    let valid_token = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"; // 43 raw base64url chars = 32 zero bytes
    let got_empty = store
        .channel_invite(
            &ChannelInviteRequest {
                action: "get".to_owned(),
                channel_id: custom_ch_id,
                ..ChannelInviteRequest::default()
            },
            &[],
        )
        .await
        .unwrap();
    assert!(!got_empty.active);

    let regen = store
        .channel_invite(
            &ChannelInviteRequest {
                action: "regenerate".to_owned(),
                channel_id: custom_ch_id,
                access: "member".to_owned(),
                token: String::new(),
            },
            &token_hash,
        )
        .await
        .unwrap();
    assert!(regen.active);
    assert_eq!(regen.access, "member");

    let resolved = store
        .channel_invite(
            &ChannelInviteRequest {
                action: "resolve".to_owned(),
                channel_id: custom_ch_id,
                access: String::new(),
                token: valid_token.to_owned(),
            },
            &token_hash,
        )
        .await
        .unwrap();
    assert!(resolved.active);
    assert_eq!(resolved.access, "member");

    assert!(
        store
            .channel_invite(
                &ChannelInviteRequest {
                    action: "resolve".to_owned(),
                    channel_id: custom_ch_id,
                    access: String::new(),
                    token: valid_token.to_owned(),
                },
                &[0x99u8; 32],
            )
            .await
            .unwrap_err()
            .is_channel_invite_unavailable()
    );

    let revoked = store
        .channel_invite(
            &ChannelInviteRequest {
                action: "revoke".to_owned(),
                channel_id: custom_ch_id,
                ..ChannelInviteRequest::default()
            },
            &[],
        )
        .await
        .unwrap();
    assert!(!revoked.active);

    // Delete custom channel atomically via ChangeRoleChannel.
    let (p_deleted, _) = store
        .change_role_channel(
            owner_id,
            ChannelTreeChange {
                kind: ChannelChangeKind::DELETE,
                expected_revision: policy.revision,
                channel_id: custom_ch_id,
                ..ChannelTreeChange::default()
            },
            None,
        )
        .await
        .unwrap();
    assert!(
        !p_deleted
            .channels
            .iter()
            .any(|c| c.channel_id == custom_ch_id)
    );

    store.close();
    drop_scratch_db(&admin, &dbname).await;
}

#[tokio::test]
async fn bans_complaints_custom_audit_traffic_retention_and_files() {
    let Some(base) = test_base_dsn() else {
        return;
    };
    let (admin, dbname, dsn) = create_scratch_db(&base, "noxa_rs_ops").await;
    let store = Store::new(&dsn, 4, 1, Duration::from_secs(60))
        .await
        .unwrap();
    store.ensure_fresh_install().await.unwrap();
    store.migrate().await.unwrap();

    let u1 = store
        .register_user_with_default_role("ops-u1", "OpsUser1", "h1", "p1")
        .await
        .unwrap();
    let ch1: i64 = store
        .pool()
        .get()
        .await
        .unwrap()
        .query_one(
            "INSERT INTO channels(name, channel_type) VALUES('FilesCh', 2) RETURNING id",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    let ch2: i64 = store
        .pool()
        .get()
        .await
        .unwrap()
        .query_one(
            "INSERT INTO channels(name, channel_type) VALUES('FilesCh2', 2) RETURNING id",
            &[],
        )
        .await
        .unwrap()
        .get(0);

    // 1. Bans: list, pagination, issuer, and companion IP lift.
    let (ban_uid_id, ban_solo_id): (i64, i64) = {
        let c = store.pool().get().await.unwrap();
        let rows = c
            .query(
                "INSERT INTO bans(ban_type, value, reason, banned_by) \
                 VALUES (1, 'bad-uid', 'spam', $1), (0, '198.51.100.7', 'spam', $1) \
                 RETURNING id",
                &[&u1],
            )
            .await
            .unwrap();
        let uid_id: i64 = rows[0].get(0);
        let solo_id: i64 = c
            .query_one(
                "INSERT INTO bans(ban_type, value, reason) VALUES (2, 'bad-nick', 'abuse') RETURNING id",
                &[],
            )
            .await
            .unwrap()
            .get(0);
        (uid_id, solo_id)
    };
    assert_eq!(store.ban_issuer(ban_uid_id).await.unwrap(), Some(u1));
    assert_eq!(store.ban_issuer(ban_solo_id).await.unwrap(), Some(0));
    assert_eq!(store.ban_issuer(999_999).await.unwrap(), None);

    let bans = store.list_bans().await.unwrap();
    assert_eq!(bans.len(), 3);
    let ban_page = store.list_ban_page(0, 2).await.unwrap();
    assert_eq!(ban_page.len(), 3); // limit + 1 detects next page
    assert!(store.list_ban_page(-1, 10).await.is_err());

    // Deleting the unique-ID ban also deletes its companion IP ban.
    store.delete_ban(ban_uid_id).await.unwrap();
    let remaining_bans = store.list_bans().await.unwrap();
    assert_eq!(remaining_bans.len(), 1);
    assert_eq!(remaining_bans[0].id, ban_solo_id);

    // 2. Complaints: cap at MAX_OPEN_COMPLAINTS, list, page, delete.
    for i in 0..MAX_OPEN_COMPLAINTS {
        store
            .add_complaint("rep-1", "tgt-1", &format!("reason-{i}"))
            .await
            .unwrap();
    }
    assert!(
        store
            .add_complaint("rep-1", "tgt-1", "overflow")
            .await
            .unwrap_err()
            .is_complaint_limit()
    );
    store
        .add_complaint("rep-2", "tgt-1", "from-rep-2")
        .await
        .unwrap();
    let all_complaints = store.list_complaints().await.unwrap();
    assert_eq!(all_complaints.len(), 6);
    let cpage = store.list_complaint_page(0, 2).await.unwrap();
    assert_eq!(cpage.len(), 3);
    assert_eq!(
        store
            .delete_complaints_against("tgt-1", "rep-2")
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        store.delete_complaints_against("tgt-1", "").await.unwrap(),
        5
    );

    // 3. Custom metadata: set, info, page, delete.
    store.custom_set("ops-u1", "a_key", "val1").await.unwrap();
    store.custom_set("ops-u1", "b_key", "val2").await.unwrap();
    store
        .custom_set("ops-u1", "a_key", "val1-updated")
        .await
        .unwrap();
    let info = store.custom_info("ops-u1").await.unwrap();
    assert_eq!(info.len(), 2);
    assert_eq!(info[0].value, "val1-updated");
    let custom_page = store.list_custom_page("ops-u1", "", 1).await.unwrap();
    assert_eq!(custom_page.len(), 2);
    store.custom_del("ops-u1", "a_key").await.unwrap();
    assert_eq!(store.custom_info("ops-u1").await.unwrap().len(), 1);

    // 4. Audit scoped & audit list.
    store
        .audit_scoped("ops-u1", "test.null", "t1", "d1", None)
        .await;
    store
        .audit_scoped("ops-u1", "test.server", "t2", "d2", Some(&[]))
        .await;
    store
        .audit_scoped("ops-u1", "test.channel", "t3", "d3", Some(&[ch1]))
        .await;
    let audits = store.audit_list(0, 10).await.unwrap();
    assert_eq!(audits.len(), 3);
    assert_eq!(audits[0].channel_ids, Some(vec![ch1]));
    assert_eq!(audits[1].channel_ids, Some(vec![]));
    assert_eq!(audits[2].channel_ids, None);
    let older = store.audit_list(audits[0].id, 10).await.unwrap();
    assert_eq!(older.len(), 2);

    // 5. Traffic checkpoint + history + Recorder integration.
    let now_unix = OffsetDateTime::now_utc().unix_timestamp();
    let bucket_start = (now_unix / 300) * 300;
    let instance_a = "0123456789abcdef0123456789abcdef";
    store
        .save_traffic_checkpoint(
            instance_a,
            now_unix - 600,
            Counts::new(1000, 2000),
            &[Bucket {
                start: bucket_start,
                counts: Counts::new(100, 200),
            }],
        )
        .await
        .unwrap();
    // Retry with lower count keeps GREATEST.
    store
        .save_traffic_checkpoint(
            instance_a,
            now_unix - 600,
            Counts::new(500, 3000),
            &[Bucket {
                start: bucket_start,
                counts: Counts::new(50, 250),
            }],
        )
        .await
        .unwrap();
    let hist = store.load_traffic_history(now_unix).await.unwrap();
    assert_eq!(hist.total, Counts::new(1000, 3000));
    assert_eq!(hist.buckets.len(), 1);
    assert_eq!(hist.buckets[0].counts, Counts::new(100, 250));

    // Also verify noxa_traffic::Store trait impl with Recorder<Store>.
    let store_arc = Arc::new(
        Store::new(&dsn, 2, 1, Duration::from_secs(60))
            .await
            .unwrap(),
    );
    let counter = Arc::new(Counter::new());
    counter.record_in(42);
    counter.record_out(84);
    let recorder = Recorder::new(counter, Arc::clone(&store_arc))
        .await
        .unwrap();
    recorder.flush().await.unwrap();
    let summary = recorder.snapshot();
    assert!(summary.storage_ok);
    assert_eq!(summary.all_time, Some(Counts::new(1042, 3084)));
    store_arc.close();

    // 6. Retention pruning (offline_messages >30d delivered, audit_log >180d, audit_log_daily >180d).
    let now = OffsetDateTime::now_utc();
    let old_35d = now - time::Duration::days(35);
    let old_200d = now - time::Duration::days(200);
    {
        let c = store.pool().get().await.unwrap();
        c.execute(
            "INSERT INTO offline_messages(from_user_id, to_user_id, from_unique_id, message, delivered_at) \
             VALUES ($1, $1, 'ops-u1', 'old-delivered', $2), ($1, $1, 'ops-u1', 'still-pending', NULL)",
            &[&u1, &old_35d],
        )
        .await
        .unwrap();
        c.execute(
            "INSERT INTO audit_log(action, created_at) VALUES ('old.audit', $1)",
            &[&old_200d],
        )
        .await
        .unwrap();
        let old_day = old_200d.date();
        let fresh_day = now.date();
        c.execute(
            "INSERT INTO audit_log_daily(day, action, target, event_count) \
             VALUES ($1, 'a', 't', 1), ($2, 'a', 't', 2)",
            &[&old_day, &fresh_day],
        )
        .await
        .unwrap();
    }
    let zero_err = store
        .prune_expired_data_with_budget(now, Some(Duration::ZERO))
        .await
        .unwrap_err();
    assert!(
        zero_err.is_deadline_exceeded(),
        "zero budget must return deadline exceeded: {zero_err}"
    );
    store.prune_expired_data(now).await.unwrap();
    {
        let c = store.pool().get().await.unwrap();
        let remaining_offline: i64 = c
            .query_one("SELECT count(*) FROM offline_messages", &[])
            .await
            .unwrap()
            .get(0);
        assert_eq!(remaining_offline, 1, "pending offline message must survive");
        let remaining_old_audit: i64 = c
            .query_one(
                "SELECT count(*) FROM audit_log WHERE action = 'old.audit'",
                &[],
            )
            .await
            .unwrap()
            .get(0);
        assert_eq!(remaining_old_audit, 0);
        let remaining_daily: i64 = c
            .query_one("SELECT count(*) FROM audit_log_daily", &[])
            .await
            .unwrap()
            .get(0);
        assert_eq!(remaining_daily, 1);
    }

    // 7. Files: add, get, list, folders, versions, dedup usage, rename, move, collision, delete.
    let sha_a = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let sha_b = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    let rec = |channel_id: i64, folder: &str, name: &str, size: i64, sha: &str, uploader: &str| {
        FileRecord {
            id: 0,
            channel_id,
            folder: folder.to_owned(),
            name: name.to_owned(),
            size,
            sha256: sha.to_owned(),
            uploader: uploader.to_owned(),
            encrypted: false,
            uploaded_at: now,
        }
    };
    store
        .add_file(&rec(ch1, "", "doc.txt", 100, sha_a, "ops-u1"))
        .await
        .unwrap();
    store
        .add_file(&rec(ch1, "", "doc.txt.v1", 100, sha_a, "ops-u1"))
        .await
        .unwrap();
    store
        .add_file(&rec(ch1, "", "doc.txt.vfoo", 50, sha_b, "ops-u1"))
        .await
        .unwrap();
    store
        .add_file(&rec(ch1, "docs", "copy.txt", 100, sha_a, "ops-u2"))
        .await
        .unwrap();
    store
        .add_file(&rec(ch2, "", "other.txt", 100, sha_a, "ops-u1"))
        .await
        .unwrap();

    let fetched = store.get_file(ch1, "", "doc.txt").await.unwrap();
    assert_eq!(fetched.size, 100);
    assert_eq!(store.list_files(ch1, "").await.unwrap().len(), 3);
    assert_eq!(
        store.list_file_folders(ch1).await.unwrap(),
        vec!["docs".to_owned()]
    );
    let versions = store.list_file_versions(ch1, "", "doc.txt").await.unwrap();
    assert_eq!(versions.len(), 1);
    assert_eq!(versions[0].name, "doc.txt.v1");

    // Dedup usage: ch1 has sha_a (100) + sha_b (50) = 150.
    assert_eq!(store.channel_file_usage(ch1).await.unwrap(), 150);
    // ops-u1 has sha_a (100) + sha_b (50) in ch1 and sha_a (100) in ch2 = 250.
    assert_eq!(store.uploader_file_usage("ops-u1").await.unwrap(), 250);
    assert_eq!(
        store
            .file_content_usage(ch1, sha_a, "ops-u2")
            .await
            .unwrap(),
        (100, 100)
    );
    assert_eq!(
        store
            .uploader_content_usage_except(ch1, sha_a, "ops-u1", "", "doc.txt")
            .await
            .unwrap(),
        100
    );
    assert!(
        store
            .find_file_by_sha(ch1, sha_a, "", "doc.txt")
            .await
            .unwrap()
            .is_some()
    );

    // Rename, move collision, and delete.
    store
        .rename_file(ch1, "docs", "copy.txt", "archive", "copy2.txt")
        .await
        .unwrap();
    assert!(
        store
            .move_file(ch1, "archive", "copy2.txt", ch2, "", "other.txt")
            .await
            .unwrap_err()
            .is_file_exists()
    );
    store
        .delete_file(ch1, "archive", "copy2.txt")
        .await
        .unwrap();
    assert!(
        store
            .delete_file(ch1, "archive", "copy2.txt")
            .await
            .unwrap_err()
            .is_file_not_found()
    );

    store.close();
    drop_scratch_db(&admin, &dbname).await;
}

fn gen_test_ed25519(seed: u8) -> (SigningKey, [u8; 64], String) {
    let mut s = [0u8; 32];
    s[0] = seed;
    s[31] = seed.wrapping_mul(31).wrapping_add(7);
    let sk = SigningKey::from_bytes(&s);
    let pk = sk.verifying_key().to_bytes();
    let mut go_priv = [0u8; 64];
    go_priv[..32].copy_from_slice(&s);
    go_priv[32..].copy_from_slice(&pk);
    let pem = format!(
        "-----BEGIN PUBLIC KEY-----\n{}\n-----END PUBLIC KEY-----\n",
        STANDARD.encode(pk)
    );
    (sk, go_priv, pem)
}

fn gen_test_x25519_b64() -> String {
    let kp = generate_x25519().expect("generate x25519");
    STANDARD.encode(&kp.public)
}

fn gen_test_olm_curve_nopad() -> String {
    let kp = generate_x25519().expect("generate x25519");
    STANDARD_NO_PAD.encode(&kp.public)
}

fn gen_test_olm_signing_nopad(seed: u8) -> String {
    let (sk, _, _) = gen_test_ed25519(seed);
    STANDARD_NO_PAD.encode(sk.verifying_key().to_bytes())
}

fn olm_key_id(n: u64) -> String {
    STANDARD_NO_PAD.encode(n.to_be_bytes())
}

#[tokio::test]
async fn chat_chatkeys_and_discussions_lifecycle() {
    let Some(base) = test_base_dsn() else {
        return;
    };
    let (admin, dbname, dsn) = create_scratch_db(&base, "noxa_rs_chat").await;
    let store = Store::new(&dsn, 4, 2, Duration::from_secs(60))
        .await
        .expect("open scratch store");
    store.ensure_fresh_install().await.unwrap();
    store.migrate().await.unwrap();

    let ch_id: i64 = store
        .pool()
        .get()
        .await
        .unwrap()
        .query_one(
            "INSERT INTO channels(name, topic, description, order_index, channel_type) VALUES('general', '', '', 0, 0) RETURNING id",
            &[],
        )
        .await
        .unwrap()
        .get(0);

    // --- chatkeys ---
    assert_eq!(store.count_scope_keys().await.unwrap(), 0);
    assert!(store.current_scope_key(ch_id).await.unwrap().is_none());
    let k1 = store.alloc_scope_key_id(ch_id).await.unwrap();
    let k2 = store.alloc_scope_key_id(ch_id).await.unwrap();
    assert_eq!(k1, 1);
    assert_eq!(k2, 2);

    store
        .insert_scope_key(ch_id, k1, &[1u8; 56], 1)
        .await
        .unwrap();
    assert!(
        store
            .insert_scope_key(ch_id, k1, &[2u8; 56], 1)
            .await
            .unwrap_err()
            .is_unique_violation()
    );
    let cur = store.current_scope_key(ch_id).await.unwrap().unwrap();
    assert_eq!(cur.key_id, 1);
    assert_eq!(cur.kek_id, 1);
    assert!(cur.retired_at.is_none());

    store
        .rotate_scope_key(ch_id, k2, &[3u8; 56], 2)
        .await
        .unwrap();
    assert_eq!(store.count_scope_keys().await.unwrap(), 2);
    let cur2 = store.current_scope_key(ch_id).await.unwrap().unwrap();
    assert_eq!(cur2.key_id, 2);
    assert_eq!(cur2.kek_id, 2);
    let old1 = store.get_scope_key(ch_id, k1).await.unwrap().unwrap();
    assert!(old1.retired_at.is_some());

    // --- chat messages, history windows, edits, pins, reactions, settings, bulk delete ---
    let (m1, ins1) = store
        .store_chat_message(ch_id, "u1", "Alice", "enc-1", 1, 0, "cid-1")
        .await
        .unwrap();
    assert!(ins1);
    let (m1_dup, ins1_dup) = store
        .store_chat_message(ch_id, "u1", "Alice", "enc-1", 1, 0, "cid-1")
        .await
        .unwrap();
    assert!(!ins1_dup);
    assert_eq!(m1_dup, m1);

    let (m2, _) = store
        .store_chat_message(ch_id, "u2", "Bob", "enc-2", 1, m1, "cid-2")
        .await
        .unwrap();
    let (m3, _) = store
        .store_chat_message(ch_id, "u1", "Alice", "enc-3", 2, 0, "cid-3")
        .await
        .unwrap();
    let (gm1, _) = store
        .store_chat_message(0, "u1", "Alice", "global-1", 1, 0, "")
        .await
        .unwrap();
    assert!(gm1 > 0);

    let got_m2 = store.get_chat_message(m2).await.unwrap().unwrap();
    assert_eq!(got_m2.reply_to_id, m1);
    assert_eq!(got_m2.version, 1);

    let hist = store.chat_history(ch_id, 0, 10).await.unwrap();
    assert_eq!(
        hist.iter().map(|m| m.id).collect::<Vec<_>>(),
        vec![m3, m2, m1]
    );
    let before_m3 = store.chat_history(ch_id, m3, 10).await.unwrap();
    assert_eq!(
        before_m3.iter().map(|m| m.id).collect::<Vec<_>>(),
        vec![m2, m1]
    );
    let around = store.chat_history_around(ch_id, m2, 3).await.unwrap();
    assert_eq!(
        around.iter().map(|m| m.id).collect::<Vec<_>>(),
        vec![m3, m2, m1]
    );
    let after = store.chat_history_after(ch_id, m1, 10).await.unwrap();
    assert_eq!(after.iter().map(|m| m.id).collect::<Vec<_>>(), vec![m3, m2]);

    // Edit & optimistic version conflict.
    let v2 = store
        .edit_chat_message(m1, "enc-1-edited", 2, 1)
        .await
        .unwrap();
    assert_eq!(v2, 2);
    assert!(
        store
            .edit_chat_message(m1, "stale", 2, 1)
            .await
            .unwrap_err()
            .is_chat_edit_conflict()
    );

    // Pins.
    store.pin_chat_message(ch_id, m1, "u1").await.unwrap();
    store.pin_chat_message(ch_id, m1, "u1").await.unwrap(); // idempotent
    store.pin_chat_message(ch_id, m2, "u1").await.unwrap();
    let pins = store.chat_pins(ch_id).await.unwrap();
    assert_eq!(pins.len(), 2);
    assert_eq!(pins[0].message.as_ref().unwrap().body_enc, "enc-1-edited");
    store.unpin_chat_message(ch_id, m1).await.unwrap();
    assert_eq!(store.chat_pins(ch_id).await.unwrap().len(), 1);

    // Reactions.
    let (counts, added) = store.toggle_reaction(m1, "u1", "👍").await.unwrap();
    assert!(added);
    assert_eq!(counts.get("👍"), Some(&1));
    let (counts, added) = store.toggle_reaction(m1, "u2", "👍").await.unwrap();
    assert!(added);
    assert_eq!(counts.get("👍"), Some(&2));
    let page_reacts = store.reactions_for(&[m1, m2]).await.unwrap();
    assert_eq!(page_reacts[&m1].get("👍"), Some(&2));
    assert!(page_reacts[&m2].is_empty());
    let (counts, added) = store.toggle_reaction(m1, "u1", "👍").await.unwrap();
    assert!(!added);
    assert_eq!(counts.get("👍"), Some(&1));

    // Server settings.
    store
        .set_server_setting("motd", "sealed-motd", 1)
        .await
        .unwrap();
    assert_eq!(
        store.get_server_setting("motd").await.unwrap(),
        ("sealed-motd".to_owned(), 1)
    );
    let mut plain_map = HashMap::new();
    plain_map.insert("server_name".to_owned(), "noXa".to_owned());
    plain_map.insert("empty_val".to_owned(), String::new());
    store.set_server_settings(&plain_map, 0).await.unwrap();
    let loaded = store
        .get_plain_server_settings(&[
            "server_name".to_owned(),
            "empty_val".to_owned(),
            "missing".to_owned(),
        ])
        .await
        .unwrap();
    assert_eq!(loaded.get("server_name").map(String::as_str), Some("noXa"));
    assert_eq!(loaded.get("empty_val").map(String::as_str), Some(""));
    assert!(!loaded.contains_key("missing"));
    assert!(
        store
            .get_plain_server_settings(&["motd".to_owned()])
            .await
            .is_err()
    );

    // Bulk delete rollback on denied callback, then approve.
    let denied = store
        .bulk_delete_chat_messages(
            ch_id,
            &[m2, m3],
            Some(|authors: &HashMap<i64, String>| {
                assert_eq!(authors.get(&m2).map(String::as_str), Some("u2"));
                Err(noxa_store::Error::NotFound)
            }),
        )
        .await;
    assert!(denied.is_err());
    assert!(
        store
            .get_chat_message(m2)
            .await
            .unwrap()
            .unwrap()
            .deleted_at
            .is_none()
    );

    let deleted_ids = store
        .bulk_delete_chat_messages::<fn(&HashMap<i64, String>) -> Result<(), noxa_store::Error>>(
            ch_id,
            &[m2, m3],
            None,
        )
        .await
        .unwrap();
    assert_eq!(deleted_ids, vec![m2, m3]);
    assert!(store.chat_pins(ch_id).await.unwrap().is_empty()); // unpinned automatically

    // Single delete + double delete error.
    store.delete_chat_message(m1).await.unwrap();
    assert!(store.delete_chat_message(m1).await.is_err());
    assert_eq!(store.count_plaintext_bodies().await.unwrap(), 0);
    store.validate_chat_no_plaintext().await.unwrap();
    assert!(store.legacy_plaintext_page(0, 10).await.unwrap().is_empty());
    let purged = store.purge_legacy_plaintext().await.unwrap();
    assert!(purged >= 1);

    // --- discussions ---
    let cfg = store
        .discussion(
            &DiscussionRequest {
                action: "configure".to_owned(),
                channel_id: ch_id,
                forum: true,
                tags: vec!["bug".to_owned(), "help".to_owned()],
                auto_archive_hours: 24,
                ..DiscussionRequest::default()
            },
            "u1",
            "Alice",
        )
        .await
        .unwrap();
    assert!(cfg.forum);
    assert_eq!(cfg.auto_archive_hours, 24);
    assert_eq!(cfg.tags, vec!["bug".to_owned(), "help".to_owned()]);

    let created = store
        .discussion(
            &DiscussionRequest {
                action: "create".to_owned(),
                channel_id: ch_id,
                title: "First Thread".to_owned(),
                tags: vec!["bug".to_owned()],
                body_enc: "enc-thread-1".to_owned(),
                key_id: 1,
                request_id: "req-create-1".to_owned(),
                ..DiscussionRequest::default()
            },
            "u1",
            "Alice",
        )
        .await
        .unwrap();
    let tid = created.thread_id;
    assert!(tid > 0);
    assert!(created.message_id > 0);
    assert_eq!(created.threads.len(), 1);
    assert_eq!(created.messages.len(), 1);

    // Non-member cannot send before joining.
    let err = store
        .discussion(
            &DiscussionRequest {
                action: "send".to_owned(),
                channel_id: ch_id,
                thread_id: tid,
                body_enc: "enc-reply".to_owned(),
                key_id: 1,
                request_id: "req-reply-1".to_owned(),
                ..DiscussionRequest::default()
            },
            "u2",
            "Bob",
        )
        .await
        .unwrap_err();
    assert_eq!(err.as_discussion(), Some(DiscussionError::Membership));

    // Join, send, followers, archive, reopen, delete_message, delete.
    store
        .discussion(
            &DiscussionRequest {
                action: "join".to_owned(),
                channel_id: ch_id,
                thread_id: tid,
                ..DiscussionRequest::default()
            },
            "u2",
            "Bob",
        )
        .await
        .unwrap();
    let reply = store
        .discussion(
            &DiscussionRequest {
                action: "send".to_owned(),
                channel_id: ch_id,
                thread_id: tid,
                body_enc: "enc-reply-2".to_owned(),
                key_id: 1,
                request_id: "req-reply-2".to_owned(),
                ..DiscussionRequest::default()
            },
            "u2",
            "Bob",
        )
        .await
        .unwrap();
    assert_eq!(reply.messages.len(), 2);

    let followers = store
        .discussion_followers(tid, &["u1".to_owned(), "u2".to_owned(), "u3".to_owned()])
        .await
        .unwrap();
    assert!(followers.contains("u1"));
    assert!(followers.contains("u2"));
    assert!(!followers.contains("u3"));

    store
        .discussion(
            &DiscussionRequest {
                action: "archive".to_owned(),
                channel_id: ch_id,
                thread_id: tid,
                ..DiscussionRequest::default()
            },
            "u1",
            "Alice",
        )
        .await
        .unwrap();
    let arch_err = store
        .discussion(
            &DiscussionRequest {
                action: "send".to_owned(),
                channel_id: ch_id,
                thread_id: tid,
                body_enc: "enc-blocked".to_owned(),
                key_id: 1,
                request_id: "req-blocked".to_owned(),
                ..DiscussionRequest::default()
            },
            "u1",
            "Alice",
        )
        .await
        .unwrap_err();
    assert_eq!(arch_err.as_discussion(), Some(DiscussionError::Archived));

    store
        .discussion(
            &DiscussionRequest {
                action: "reopen".to_owned(),
                channel_id: ch_id,
                thread_id: tid,
                ..DiscussionRequest::default()
            },
            "u1",
            "Alice",
        )
        .await
        .unwrap();
    store
        .discussion(
            &DiscussionRequest {
                action: "delete_message".to_owned(),
                channel_id: ch_id,
                thread_id: tid,
                message_id: reply.message_id,
                ..DiscussionRequest::default()
            },
            "u1",
            "Alice",
        )
        .await
        .unwrap();
    store
        .discussion(
            &DiscussionRequest {
                action: "delete".to_owned(),
                channel_id: ch_id,
                thread_id: tid,
                ..DiscussionRequest::default()
            },
            "u1",
            "Alice",
        )
        .await
        .unwrap();
    let listed = store
        .discussion(
            &DiscussionRequest {
                action: "list".to_owned(),
                channel_id: ch_id,
                ..DiscussionRequest::default()
            },
            "u1",
            "Alice",
        )
        .await
        .unwrap();
    assert!(listed.threads.is_empty());

    store.close();
    drop_scratch_db(&admin, &dbname).await;
}

#[tokio::test]
async fn conversations_read_receipts_and_history_devices_lifecycle() {
    let Some(base) = test_base_dsn() else {
        return;
    };
    let (admin, dbname, dsn) = create_scratch_db(&base, "noxa_rs_conv").await;
    let store = Store::new(&dsn, 4, 2, Duration::from_secs(60))
        .await
        .expect("open scratch store");
    store.ensure_fresh_install().await.unwrap();
    store.migrate().await.unwrap();

    let alice_id = store
        .register_user_with_default_role("uid-alice", "alice", "pw", "")
        .await
        .unwrap();
    let bob_id = store
        .register_user_with_default_role("uid-bob", "bob", "pw", "")
        .await
        .unwrap();

    let (a_root_sk, _, a_root_pem) = gen_test_ed25519(11);
    let a_root_x = gen_test_x25519_b64();
    let a_root = store
        .add_device(
            NewDevice {
                principal: "uid-alice".to_owned(),
                user_id: alice_id,
                kind: DEVICE_KIND_DESKTOP.to_owned(),
                name: "Alice Desktop".to_owned(),
                ed25519_public: a_root_pem,
                x25519_public: a_root_x,
                ..NewDevice::default()
            },
            5,
        )
        .await
        .unwrap();

    let (_, _, a_web_pem) = gen_test_ed25519(12);
    let a_web_x = gen_test_x25519_b64();
    let a_web_sig = a_root_sk
        .sign(&device_approval_transcript(
            "uid-alice",
            &a_root.device_id,
            &a_web_pem,
            &a_web_x,
        ))
        .to_bytes()
        .to_vec();
    let a_web = store
        .add_device(
            NewDevice {
                principal: "uid-alice".to_owned(),
                user_id: alice_id,
                kind: DEVICE_KIND_WEB.to_owned(),
                name: "Alice Web".to_owned(),
                ed25519_public: a_web_pem,
                x25519_public: a_web_x,
                approved_by: a_root.device_id.clone(),
                approval_signature: a_web_sig,
                ..NewDevice::default()
            },
            5,
        )
        .await
        .unwrap();

    let (_, _, b_root_pem) = gen_test_ed25519(13);
    let b_root = store
        .add_device(
            NewDevice {
                principal: "uid-bob".to_owned(),
                user_id: bob_id,
                kind: DEVICE_KIND_DESKTOP.to_owned(),
                name: "Bob Desktop".to_owned(),
                ed25519_public: b_root_pem,
                x25519_public: gen_test_x25519_b64(),
                ..NewDevice::default()
            },
            5,
        )
        .await
        .unwrap();

    let conv = store
        .create_conversation("uid-alice", "Secret Group")
        .await
        .unwrap();
    let (rcpts, deleted) = store
        .change_conversation(
            "uid-alice",
            &ConversationRequest {
                action: "invite".to_owned(),
                id: conv.id.clone(),
                revision: conv.revision,
                target: "uid-bob".to_owned(),
                ..ConversationRequest::default()
            },
        )
        .await
        .unwrap();
    assert!(!deleted);
    assert!(rcpts.contains(&"uid-bob".to_owned()));

    let (_, deleted) = store
        .change_conversation(
            "uid-bob",
            &ConversationRequest {
                action: "accept".to_owned(),
                id: conv.id.clone(),
                revision: 2,
                ..ConversationRequest::default()
            },
        )
        .await
        .unwrap();
    assert!(!deleted);

    let env_body = STANDARD.encode([0x5au8; 64]);
    let dev_env_body = STANDARD.encode([0x7bu8; 64]);
    let mut envelopes = HashMap::new();
    envelopes.insert("uid-alice".to_owned(), env_body.clone());
    envelopes.insert("uid-bob".to_owned(), env_body.clone());
    let mut device_envelopes = HashMap::new();
    device_envelopes.insert(
        device_envelope_key("uid-bob", &b_root.device_id),
        dev_env_body.clone(),
    );

    let (msg_id, send_rcpts) = store
        .send_conversation(
            "uid-alice",
            &ConversationRequest {
                action: "send".to_owned(),
                id: conv.id.clone(),
                revision: 3,
                device_id: a_web.device_id.clone(),
                message: Some(ConversationSend {
                    epoch: 2,
                    reference: "ref-1".to_owned(),
                    envelopes,
                    device_envelopes,
                }),
                ..ConversationRequest::default()
            },
        )
        .await
        .unwrap();
    assert!(msg_id > 0);
    assert_eq!(send_rcpts.len(), 2);

    // Sign out Alice's web device: history must STILL attach the 2-device sender chain!
    store
        .sign_out_device("uid-alice", &a_web.device_id)
        .await
        .unwrap();

    let bob_unread = Arc::new(std::sync::Mutex::new(-1i64));
    let bob_unread_ref = Arc::clone(&bob_unread);
    store
        .with_conversations(
            "uid-bob",
            &ConversationRequest {
                action: "list".to_owned(),
                ..ConversationRequest::default()
            },
            move |res| async move {
                assert_eq!(res.conversations.len(), 1);
                *bob_unread_ref.lock().unwrap() = res.conversations[0].unread_count;
                Ok(())
            },
        )
        .await
        .unwrap();
    assert_eq!(*bob_unread.lock().unwrap(), 1);

    store
        .with_conversations(
            "uid-bob",
            &ConversationRequest {
                action: "history".to_owned(),
                id: conv.id.clone(),
                device_id: b_root.device_id.clone(),
                ..ConversationRequest::default()
            },
            |res| {
                let expected_dev_body = dev_env_body.clone();
                let web_id = a_web.device_id.clone();
                let root_id = a_root.device_id.clone();
                async move {
                    assert_eq!(res.messages.len(), 1);
                    let m = &res.messages[0];
                    assert!(m.device_envelope);
                    assert_eq!(m.body, expected_dev_body);
                    assert_eq!(m.sender_device_chain.len(), 2);
                    assert_eq!(m.sender_device_chain[0].device_id, web_id);
                    assert_eq!(m.sender_device_chain[1].device_id, root_id);
                    Ok(())
                }
            },
        )
        .await
        .unwrap();

    store
        .mark_conversation_read("uid-bob", &conv.id, msg_id)
        .await
        .unwrap();
    let (audience, seen, advanced) = store
        .share_conversation_read("uid-bob", &conv.id, msg_id)
        .await
        .unwrap();
    assert_eq!(audience, vec!["uid-alice".to_owned()]);
    assert_eq!(seen, msg_id);
    assert!(advanced);
    let (_, _, advanced_again) = store
        .share_conversation_read("uid-bob", &conv.id, msg_id)
        .await
        .unwrap();
    assert!(!advanced_again);

    store
        .change_conversation(
            "uid-alice",
            &ConversationRequest {
                action: "delete_message".to_owned(),
                id: conv.id.clone(),
                revision: 3,
                message_id: msg_id,
                ..ConversationRequest::default()
            },
        )
        .await
        .unwrap();
    let (_, deleted) = store
        .change_conversation(
            "uid-alice",
            &ConversationRequest {
                action: "delete".to_owned(),
                id: conv.id.clone(),
                revision: 4,
                ..ConversationRequest::default()
            },
        )
        .await
        .unwrap();
    assert!(deleted);

    store.close();
    drop_scratch_db(&admin, &dbname).await;
}

#[tokio::test]
async fn devices_passkeys_prekeys_and_device_messages_lifecycle() {
    let Some(base) = test_base_dsn() else {
        return;
    };
    let (admin, dbname, dsn) = create_scratch_db(&base, "noxa_rs_dev").await;
    let store = Store::new(&dsn, 4, 2, Duration::from_secs(60))
        .await
        .expect("open scratch store");
    store.ensure_fresh_install().await.unwrap();
    store.migrate().await.unwrap();

    let uid = "uid-dev-1";
    let user_id = store
        .register_user_with_default_role(uid, "devuser", "pw", "")
        .await
        .unwrap();

    let (root_sk, root_go_priv, root_pem) = gen_test_ed25519(21);
    let root_x = gen_test_x25519_b64();
    let root = store
        .add_device(
            NewDevice {
                principal: uid.to_owned(),
                user_id,
                kind: DEVICE_KIND_DESKTOP.to_owned(),
                name: "  My   Laptop  ".to_owned(),
                ed25519_public: format!("junk\n{root_pem}"),
                x25519_public: root_x.clone(),
                ..NewDevice::default()
            },
            2,
        )
        .await
        .unwrap();
    assert!(root.first_device);
    assert_eq!(root.name, "My Laptop");
    assert_eq!(root.ed25519_public, root_pem);

    let by_key = store.device_by_key(&root_pem).await.unwrap();
    assert_eq!(by_key.device_id, root.device_id);
    let renamed = store
        .rename_device(uid, &root.device_id, "Workstation")
        .await
        .unwrap();
    assert_eq!(renamed.name, "Workstation");
    store
        .touch_device(&root.device_id, OffsetDateTime::now_utc())
        .await
        .unwrap();
    let claim = [0x42u8; 64];
    let claimed = store
        .set_device_key_claim(uid, &root.device_id, &claim)
        .await
        .unwrap();
    assert_eq!(claimed.key_claim, claim);

    assert!(
        store
            .add_device(
                NewDevice {
                    principal: uid.to_owned(),
                    user_id,
                    kind: DEVICE_KIND_WEB.to_owned(),
                    name: "Dup".to_owned(),
                    ed25519_public: root_pem.clone(),
                    x25519_public: gen_test_x25519_b64(),
                    ..NewDevice::default()
                },
                5,
            )
            .await
            .unwrap_err()
            .is_device_key_in_use()
    );

    let handle = store.passkey_user_handle(uid).await.unwrap();
    assert_eq!(handle.len(), 32);
    let cred_id = b"cred-1".to_vec();
    store
        .add_passkey(&Passkey {
            credential_id: cred_id.clone(),
            principal: uid.to_owned(),
            user_handle: handle.clone(),
            device_id: root.device_id.clone(),
            name: "YubiKey".to_owned(),
            credential: br#"{"counter":0}"#.to_vec(),
            dm_certificate: vec![1, 2, 3],
            created_at: OffsetDateTime::UNIX_EPOCH,
            last_used_at: None,
        })
        .await
        .unwrap();
    assert_eq!(store.passkey_user_handle(uid).await.unwrap(), handle);
    assert!(
        store
            .add_passkey(&Passkey {
                credential_id: b"cred-bad".to_vec(),
                principal: uid.to_owned(),
                user_handle: vec![0x99u8; 32],
                device_id: root.device_id.clone(),
                name: "Wrong Handle".to_owned(),
                credential: br#"{}"#.to_vec(),
                dm_certificate: Vec::new(),
                created_at: OffsetDateTime::UNIX_EPOCH,
                last_used_at: None,
            })
            .await
            .unwrap_err()
            .is_passkey_handle_conflict()
    );
    assert_eq!(store.passkeys(uid).await.unwrap().len(), 1);
    assert_eq!(store.passkeys_by_handle(&handle).await.unwrap().len(), 1);
    store
        .record_passkey_use(&cred_id, br#"{"counter":5}"#)
        .await
        .unwrap();
    let updated_pk = &store.passkeys(uid).await.unwrap()[0];
    assert!(updated_pk.last_used_at.is_some());

    let (_, _, web_pem) = gen_test_ed25519(22);
    let web_x = gen_test_x25519_b64();
    let web = store
        .add_device(
            NewDevice {
                principal: uid.to_owned(),
                user_id,
                kind: DEVICE_KIND_WEB.to_owned(),
                name: "Phone Web".to_owned(),
                ed25519_public: web_pem.clone(),
                x25519_public: web_x.clone(),
                require_credential_id: Some(cred_id.clone()),
                ..NewDevice::default()
            },
            2,
        )
        .await
        .unwrap();
    assert!(!web.first_device);
    let (_, _, extra_pem) = gen_test_ed25519(23);
    assert!(
        store
            .add_device(
                NewDevice {
                    principal: uid.to_owned(),
                    user_id,
                    kind: DEVICE_KIND_WEB.to_owned(),
                    name: "Third".to_owned(),
                    ed25519_public: extra_pem,
                    x25519_public: gen_test_x25519_b64(),
                    ..NewDevice::default()
                },
                2,
            )
            .await
            .unwrap_err()
            .is_device_limit()
    );

    let endorse_sig = root_sk
        .sign(&device_approval_transcript(
            uid,
            &root.device_id,
            &web_pem,
            &web_x,
        ))
        .to_bytes()
        .to_vec();
    let endorsed = store
        .endorse_device(uid, &web.device_id, &root.device_id, &endorse_sig)
        .await
        .unwrap();
    assert_eq!(endorsed.approved_by, root.device_id);

    let chunk0 = HistoryChunk {
        device_id: web.device_id.clone(),
        seq: 0,
        total: 2,
        from_device_id: root.device_id.clone(),
        data: vec![0xaa; 32],
        created_at: OffsetDateTime::UNIX_EPOCH,
    };
    store.put_history_chunk(uid, &chunk0, 48).await.unwrap();
    let chunk1_too_big = HistoryChunk {
        seq: 1,
        data: vec![0xbb; 32],
        ..chunk0.clone()
    };
    assert!(
        store
            .put_history_chunk(uid, &chunk1_too_big, 48)
            .await
            .unwrap_err()
            .is_history_limit()
    );
    let chunks = store
        .history_chunks(uid, &web.device_id, 0, 10)
        .await
        .unwrap();
    assert_eq!(chunks.len(), 1);
    store
        .ack_history_chunks(uid, &web.device_id, 0)
        .await
        .unwrap();
    assert!(
        store
            .history_chunks(uid, &web.device_id, 0, 10)
            .await
            .unwrap()
            .is_empty()
    );
    store.put_history_chunk(uid, &chunk0, 100).await.unwrap();
    let expired_chunks = store
        .expire_history_chunks(OffsetDateTime::now_utc() + time::Duration::hours(1))
        .await
        .unwrap();
    assert_eq!(expired_chunks, 1);

    let signed_at = OffsetDateTime::now_utc().unix_timestamp();
    let rev_sig = root_sk
        .sign(&device_revocation_transcript(
            uid,
            &root.device_id,
            &web.device_id,
            &web_pem,
            &web_x,
            signed_at,
            DEVICE_REVOKED_BY_USER,
        ))
        .to_bytes()
        .to_vec();
    store
        .revoke_device_signed(
            uid,
            &web.device_id,
            &SignedRevocation {
                signer_device_id: root.device_id.clone(),
                signed_at,
                signature: rev_sig.clone(),
            },
        )
        .await
        .unwrap();
    let revs = store.list_device_revocations(uid, 10).await.unwrap();
    assert_eq!(revs.len(), 1);
    assert_eq!(revs[0].device_id, web.device_id);
    assert_eq!(revs[0].signed.signature, rev_sig);

    let (_, _, idle_pem) = gen_test_ed25519(24);
    let idle_dev = store
        .add_device(
            NewDevice {
                principal: uid.to_owned(),
                user_id,
                kind: DEVICE_KIND_WEB.to_owned(),
                name: "Idle".to_owned(),
                ed25519_public: idle_pem,
                x25519_public: gen_test_x25519_b64(),
                ..NewDevice::default()
            },
            5,
        )
        .await
        .unwrap();
    store.set_idle_expiry_batch(1);
    let future = OffsetDateTime::now_utc() + time::Duration::days(10);
    let past = OffsetDateTime::now_utc() - time::Duration::days(10);
    let (warned, revoked) = store.expire_idle_devices(future, past).await.unwrap();
    assert_eq!(warned.len(), 1);
    assert_eq!(warned[0].device_id, idle_dev.device_id);
    assert!(revoked.is_empty());
    let (warned2, revoked2) = store.expire_idle_devices(future, future).await.unwrap();
    assert!(warned2.is_empty());
    assert_eq!(revoked2.len(), 1);
    assert_eq!(revoked2[0].device_id, idle_dev.device_id);
    assert!(
        store
            .device_by_id(uid, &root.device_id)
            .await
            .unwrap()
            .active()
    );

    store.delete_passkey(uid, &cred_id).await.unwrap();
    assert!(
        store
            .delete_passkey(uid, &cred_id)
            .await
            .unwrap_err()
            .is_passkey_not_found()
    );
    let reset = store
        .reset_devices(uid, "", DEVICE_REVOKED_BY_ADMIN_RESET)
        .await
        .unwrap();
    assert_eq!(reset.len(), 1);
    assert_eq!(reset[0].device_id, root.device_id);

    // --- X3DH prekeys ---
    let id_kp = generate_x25519().unwrap();
    let spk_kp = generate_x25519().unwrap();
    let otk_kp1 = generate_x25519().unwrap();
    let otk_kp2 = generate_x25519().unwrap();
    let signed_bundle = new_pre_key_bundle(&id_kp, &root_go_priv, 7, &spk_kp, 1, &otk_kp1).unwrap();
    let store_bundle = PreKeyBundle {
        identity_dh: signed_bundle.identity_dh.clone(),
        signing_public: signed_bundle.signing_public.clone(),
        signed_prekey_id: signed_bundle.signed_pre_key_id,
        signed_prekey: signed_bundle.signed_pre_key.clone(),
        signature: signed_bundle.signature.clone(),
        one_time_prekey: None,
    };
    let otks = vec![
        PreKey {
            key_id: 10,
            public_key: otk_kp1.public.clone(),
            signature: Vec::new(),
            one_time: true,
        },
        PreKey {
            key_id: 11,
            public_key: otk_kp2.public.clone(),
            signature: Vec::new(),
            one_time: true,
        },
    ];
    store
        .publish_prekey_bundle(user_id, &store_bundle, &otks)
        .await
        .unwrap();
    assert_eq!(store.prekey_identity(user_id).await.unwrap(), id_kp.public);
    let c1 = store.consume_prekey_bundle(user_id).await.unwrap();
    assert_eq!(c1.one_time_prekey.as_ref().unwrap().key_id, 10);
    let c2 = store.consume_prekey(user_id).await.unwrap();
    assert_eq!(c2.key_id, 11);
    assert!(
        store
            .consume_prekey(user_id)
            .await
            .unwrap_err()
            .is_no_prekey_bundle()
    );
    store.publish_prekeys(user_id, &otks[..1]).await.unwrap();
    assert!(
        store
            .consume_prekey(user_id)
            .await
            .unwrap_err()
            .is_no_prekey_bundle()
    );

    store.close();
    drop_scratch_db(&admin, &dbname).await;
}

#[tokio::test]
async fn push_webhooks_polls_and_calls_lifecycle() {
    let Some(base) = test_base_dsn() else {
        return;
    };
    let (admin, dbname, dsn) = create_scratch_db(&base, "noxa_rs_pwpc").await;
    let store = Store::new(&dsn, 4, 2, Duration::from_secs(60))
        .await
        .expect("open scratch store");
    store.ensure_fresh_install().await.unwrap();
    store.migrate().await.unwrap();
    store.set_pii_cipher(Some(Arc::new(PIICipher::new(&[0x33u8; 32]).unwrap())));

    let alice_uid = "uid-pwpc-alice";
    let bob_uid = "uid-pwpc-bob";
    let alice_id = store
        .register_user_with_default_role(alice_uid, "pwpc_alice", "pw", "")
        .await
        .unwrap();
    let _bob_id = store
        .register_user_with_default_role(bob_uid, "pwpc_bob", "pw", "")
        .await
        .unwrap();
    let ch_id: i64 = store
        .pool()
        .get()
        .await
        .unwrap()
        .query_one(
            "INSERT INTO channels(name, topic, description, order_index, channel_type) VALUES('alerts', '', '', 0, 0) RETURNING id",
            &[],
        )
        .await
        .unwrap()
        .get(0);

    // --- Web Push with sealed binary (non-UTF-8) auth secret ---
    let (_, _, web_pem) = gen_test_ed25519(31);
    let web = store
        .add_device(
            NewDevice {
                principal: alice_uid.to_owned(),
                user_id: alice_id,
                kind: DEVICE_KIND_WEB.to_owned(),
                name: "Phone".to_owned(),
                ed25519_public: web_pem,
                x25519_public: gen_test_x25519_b64(),
                ..NewDevice::default()
            },
            5,
        )
        .await
        .unwrap();
    let raw_auth = vec![
        0xff, 0x00, 0xfe, 0x80, 0x7f, 0x01, 0x99, 0xab, 0xcd, 0xef, 0x10, 0x20, 0x30, 0x40, 0x50,
        0x60,
    ];
    let sub = PushSubscription {
        device_id: web.device_id.clone(),
        principal: alice_uid.to_owned(),
        endpoint: "https://push.example.test/sub/1".to_owned(),
        p256dh: vec![4u8; 65],
        auth: raw_auth.clone(),
        hide_details: false,
        always_notify: true,
        filters: Vec::new(),
        created_at: OffsetDateTime::UNIX_EPOCH,
        updated_at: OffsetDateTime::UNIX_EPOCH,
        failures: 0,
    };
    store.save_push_subscription(&sub).await.unwrap();

    let raw_db_auth: Vec<u8> = store
        .pool()
        .get()
        .await
        .unwrap()
        .query_one(
            "SELECT auth_secret FROM push_subscriptions WHERE device_id = $1",
            &[&web.device_id],
        )
        .await
        .unwrap()
        .get(0);
    assert_eq!(raw_db_auth.len(), 12 + 16 + 16);

    let got_sub = store
        .push_subscription_for_device(alice_uid, &web.device_id)
        .await
        .unwrap();
    assert_eq!(got_sub.auth, raw_auth);
    store
        .set_push_preferences(alice_uid, &web.device_id, true, false)
        .await
        .unwrap();
    store
        .set_push_filters(alice_uid, &web.device_id, br#"{"chat_level":"mentions"}"#)
        .await
        .unwrap();
    let subs = store.push_subscriptions(alice_uid).await.unwrap();
    assert_eq!(subs.len(), 1);
    assert!(subs[0].hide_details);
    assert!(!subs[0].always_notify);
    assert_eq!(store.push_accounts().await.unwrap().len(), 1);

    store
        .record_push_result(&sub.endpoint, false, 2)
        .await
        .unwrap();
    assert_eq!(
        store
            .push_subscription_for_device(alice_uid, &web.device_id)
            .await
            .unwrap()
            .failures,
        1
    );
    store
        .record_push_result(&sub.endpoint, true, 2)
        .await
        .unwrap();
    assert_eq!(
        store
            .push_subscription_for_device(alice_uid, &web.device_id)
            .await
            .unwrap()
            .failures,
        0
    );
    store
        .record_push_result(&sub.endpoint, false, 2)
        .await
        .unwrap();
    store
        .record_push_result(&sub.endpoint, false, 2)
        .await
        .unwrap();
    assert!(
        store
            .push_subscription_for_device(alice_uid, &web.device_id)
            .await
            .unwrap_err()
            .is_device_not_found()
    );

    // --- Webhooks ---
    let hook_hash = [0x77u8; 32];
    let created_hook = store
        .manage_webhook(
            &WebhookRequest {
                action: "create".to_owned(),
                channel_id: ch_id,
                id: 0,
                name: "CI Bot".to_owned(),
            },
            alice_id,
            &hook_hash,
        )
        .await
        .unwrap();
    assert!(created_hook.id > 0);
    assert_eq!(created_hook.hooks.len(), 1);
    assert!(
        store
            .authenticate_webhook(created_hook.id, &hook_hash)
            .await
            .unwrap()
    );
    assert!(
        !store
            .authenticate_webhook(created_hook.id, &[0x11u8; 32])
            .await
            .unwrap()
    );

    for i in 0..4 {
        let (ident, msg_id, _, _) = store
            .deliver_webhook(created_hook.id, &hook_hash, |_h| {
                Ok((format!("enc-wh-{i}"), 1))
            })
            .await
            .unwrap();
        assert!(msg_id > 0);
        assert_eq!(ident.rate_remaining, 4 - i);
    }
    assert!(
        store
            .deliver_webhook(created_hook.id, &hook_hash, |_h| {
                Err(noxa_store::Error::WebhookDenied)
            })
            .await
            .unwrap_err()
            .is_webhook_denied()
    );
    assert!(
        store
            .deliver_webhook(created_hook.id, &hook_hash, |_h| Ok(("late".to_owned(), 1)))
            .await
            .unwrap_err()
            .is_webhook_rate()
    );
    let revoked = store
        .manage_webhook(
            &WebhookRequest {
                action: "revoke".to_owned(),
                channel_id: ch_id,
                id: created_hook.id,
                name: String::new(),
            },
            alice_id,
            &[],
        )
        .await
        .unwrap();
    assert!(revoked.hooks.is_empty());

    // --- Polls ---
    let closes_at = OffsetDateTime::now_utc().unix_timestamp() + 3600;
    let poll_def = PollDefinition {
        question: "Lunch?".to_owned(),
        options: vec!["Pizza".to_owned(), "Sushi".to_owned(), "Tacos".to_owned()],
        multiple: false,
        closes_at,
    };
    let (poll_id, inserted) = store
        .store_chat_poll(
            ch_id,
            alice_uid,
            "Alice",
            "enc-poll",
            1,
            "poll-cid-1",
            &poll_def,
        )
        .await
        .unwrap();
    assert!(inserted);
    let (poll_id_dup, inserted_dup) = store
        .store_chat_poll(
            ch_id,
            alice_uid,
            "Alice",
            "enc-poll",
            1,
            "poll-cid-1",
            &poll_def,
        )
        .await
        .unwrap();
    assert!(!inserted_dup);
    assert_eq!(poll_id_dup, poll_id);

    assert_eq!(
        store
            .change_poll(poll_id, alice_uid, &[0, 1], false)
            .await
            .unwrap_err()
            .as_poll(),
        Some(PollError::Invalid)
    );
    let s1 = store
        .change_poll(poll_id, alice_uid, &[1], false)
        .await
        .unwrap();
    assert_eq!(s1.counts, vec![0, 1, 0]);
    assert_eq!(s1.total_voters, 1);
    assert_eq!(s1.choices, vec![1]);
    let s_read = store.read_poll(poll_id, bob_uid).await.unwrap();
    assert_eq!(s_read.counts, vec![0, 1, 0]);
    assert!(s_read.choices.is_empty());

    let s_closed = store
        .change_poll(poll_id, alice_uid, &[], true)
        .await
        .unwrap();
    assert!(s_closed.closed);
    assert_eq!(
        store
            .change_poll(poll_id, bob_uid, &[0], false)
            .await
            .unwrap_err()
            .as_poll(),
        Some(PollError::Closed)
    );

    // --- Private calls ---
    let conv = store
        .create_conversation(alice_uid, "Call Group")
        .await
        .unwrap();
    let call_id_1 = "11111111-1111-4111-8111-111111111111".to_owned();
    let call_id_2 = "22222222-2222-4222-8222-222222222222".to_owned();

    assert_eq!(
        store
            .start_private_group_call(bob_uid, &conv.id, |_| Ok(CallSession::default()))
            .await
            .unwrap_err()
            .as_conversation(),
        Some(ConversationError::Denied)
    );

    let c1 = store
        .start_private_group_call(alice_uid, &conv.id, |group| {
            Ok(CallSession {
                id: call_id_1.clone(),
                conversation_id: group.id.clone(),
                caller: alice_uid.to_owned(),
                created_at: 1_700_000_100,
                ring_until: 1_700_000_130,
                ended_at: 0,
                revision: 1,
                key_binding: true,
                participants: vec![CallParticipant {
                    unique_id: alice_uid.to_owned(),
                    client_id: "c1".to_owned(),
                    state: "accepted".to_owned(),
                    public_key: String::new(),
                    device_id: web.device_id.clone(),
                }],
            })
        })
        .await
        .unwrap();
    assert_eq!(c1.id, call_id_1);

    let mut c1_end = c1.clone();
    c1_end.revision = 2;
    c1_end.ended_at = 1_700_000_200;
    store.save_private_call(&c1_end).await.unwrap();
    store.save_private_call(&c1).await.unwrap();

    let c2 = CallSession {
        id: call_id_2.clone(),
        conversation_id: String::new(),
        caller: alice_uid.to_owned(),
        created_at: 1_700_000_300,
        ring_until: 1_700_000_330,
        ended_at: 1_700_000_400,
        revision: 1,
        key_binding: false,
        participants: vec![
            CallParticipant {
                unique_id: alice_uid.to_owned(),
                client_id: "c1".to_owned(),
                state: "left".to_owned(),
                ..CallParticipant::default()
            },
            CallParticipant {
                unique_id: bob_uid.to_owned(),
                client_id: "c2".to_owned(),
                state: "left".to_owned(),
                ..CallParticipant::default()
            },
        ],
    };
    store.save_private_call(&c2).await.unwrap();

    let alice_hist = store.private_call_history(alice_uid).await.unwrap();
    assert_eq!(alice_hist.len(), 2);
    assert_eq!(alice_hist[0].id, call_id_2);
    assert_eq!(alice_hist[1].id, call_id_1);
    assert_eq!(alice_hist[1].revision, 2);

    let before_c2 = store
        .private_call_history_before(alice_uid, &call_id_2)
        .await
        .unwrap();
    assert_eq!(before_c2.len(), 1);
    assert_eq!(before_c2[0].id, call_id_1);
    assert_eq!(store.private_call_history(bob_uid).await.unwrap().len(), 1);

    store.close();
    drop_scratch_db(&admin, &dbname).await;
}

#[tokio::test]
async fn olm_full_lifecycle_directory_admission_delivery_reset_retirement_retention() {
    let Some(base) = test_base_dsn() else {
        return;
    };
    let (admin, dbname, dsn) = create_scratch_db(&base, "noxa_rs_olm").await;
    let store = Store::new(&dsn, 4, 2, Duration::from_secs(60))
        .await
        .expect("open scratch store");
    store.ensure_fresh_install().await.unwrap();
    store.migrate().await.unwrap();

    let server = format!("tls-sha256:{}", "a".repeat(64));
    let alice_uid = "olm-alice";
    let bob_uid = "olm-bob";
    let alice_id = store
        .register_user_with_default_role(alice_uid, "olm_alice", "pw", "")
        .await
        .unwrap();
    let bob_id = store
        .register_user_with_default_role(bob_uid, "olm_bob", "pw", "")
        .await
        .unwrap();

    let (_, alice_go_priv, alice_pem) = gen_test_ed25519(41);
    let (_, bob_go_priv, bob_pem) = gen_test_ed25519(42);
    let alice_dev = store
        .add_device(
            NewDevice {
                principal: alice_uid.to_owned(),
                user_id: alice_id,
                kind: DEVICE_KIND_DESKTOP.to_owned(),
                name: "Alice".to_owned(),
                ed25519_public: alice_pem.clone(),
                x25519_public: gen_test_x25519_b64(),
                ..NewDevice::default()
            },
            5,
        )
        .await
        .unwrap();
    let bob_dev = store
        .add_device(
            NewDevice {
                principal: bob_uid.to_owned(),
                user_id: bob_id,
                kind: DEVICE_KIND_DESKTOP.to_owned(),
                name: "Bob".to_owned(),
                ed25519_public: bob_pem.clone(),
                x25519_public: gen_test_x25519_b64(),
                ..NewDevice::default()
            },
            5,
        )
        .await
        .unwrap();

    let now = OffsetDateTime::now_utc().unix_timestamp();

    let alice_id_curve = gen_test_olm_curve_nopad();
    let alice_sign_curve = gen_test_olm_signing_nopad(51);
    let alice_bundle = OlmBundle {
        version: OLM_VERSION.to_owned(),
        protocol: OLM_PROTOCOL.to_owned(),
        server: server.clone(),
        principal: alice_uid.to_owned(),
        device_id: alice_dev.device_id.clone(),
        account_epoch: 1,
        generation: 1,
        issued_at: now - 10,
        expires_at: now + 3600,
        identity: alice_id_curve.clone(),
        signing: alice_sign_curve.clone(),
        one_time_keys: vec![
            OlmKey {
                id: olm_key_id(1),
                key: gen_test_olm_curve_nopad(),
            },
            OlmKey {
                id: olm_key_id(2),
                key: gen_test_olm_curve_nopad(),
            },
        ],
        signature: Vec::new(),
    }
    .sign(&alice_go_priv)
    .unwrap();
    store
        .publish_olm_bundle(alice_uid, &alice_dev.device_id, &server, &alice_bundle)
        .await
        .unwrap();
    store
        .publish_olm_bundle(alice_uid, &alice_dev.device_id, &server, &alice_bundle)
        .await
        .unwrap();
    assert_eq!(
        store
            .own_olm_bundle(alice_uid, &alice_dev.device_id)
            .await
            .unwrap()
            .identity,
        alice_id_curve
    );

    let bob_id_curve = gen_test_olm_curve_nopad();
    let bob_sign_curve = gen_test_olm_signing_nopad(52);
    let bob_bundle = OlmBundle {
        version: OLM_VERSION.to_owned(),
        protocol: OLM_PROTOCOL.to_owned(),
        server: server.clone(),
        principal: bob_uid.to_owned(),
        device_id: bob_dev.device_id.clone(),
        account_epoch: 1,
        generation: 1,
        issued_at: now - 10,
        expires_at: now + 3600,
        identity: bob_id_curve.clone(),
        signing: bob_sign_curve.clone(),
        one_time_keys: vec![
            OlmKey {
                id: olm_key_id(1),
                key: gen_test_olm_curve_nopad(),
            },
            OlmKey {
                id: olm_key_id(2),
                key: gen_test_olm_curve_nopad(),
            },
        ],
        signature: Vec::new(),
    }
    .sign(&bob_go_priv)
    .unwrap();
    store
        .publish_olm_bundle(bob_uid, &bob_dev.device_id, &server, &bob_bundle)
        .await
        .unwrap();

    let alice_src = OlmSource {
        server: server.clone(),
        principal: alice_uid.to_owned(),
        device: alice_dev.device_id.clone(),
        signing: alice_pem.clone(),
        account_epoch: 1,
        allow_groups: true,
    };
    let bob_src = OlmSource {
        server: server.clone(),
        principal: bob_uid.to_owned(),
        device: bob_dev.device_id.clone(),
        signing: bob_pem.clone(),
        account_epoch: 1,
        allow_groups: true,
    };

    let snap = store
        .olm_snapshot(&alice_src, "direct", bob_uid, "")
        .await
        .unwrap();
    assert_eq!(snap.rosters.len(), 2);
    assert_eq!(snap.targets.len(), 2);

    let ctrl_snap = store
        .olm_control_snapshot(&alice_src, bob_uid, &bob_dev.device_id)
        .await
        .unwrap();
    assert_eq!(ctrl_snap.targets.len(), 2);

    let claim_id = "claim-1";
    let claim = store
        .claim_olm_key(
            alice_uid,
            &alice_dev.device_id,
            bob_uid,
            &bob_dev.device_id,
            claim_id,
            now + 600,
            &server,
            Some(1),
        )
        .await
        .unwrap();
    assert_eq!(claim.key_id, olm_key_id(1));

    let mut manifest = Manifest {
        version: ADMISSION_VERSION.to_owned(),
        server: server.clone(),
        sender: alice_uid.to_owned(),
        device: alice_dev.device_id.clone(),
        account_epoch: 1,
        attempt_id: "1".to_owned(),
        logical_id: "logical-msg-1".to_owned(),
        purpose: "chat".to_owned(),
        reference: String::new(),
        scope: "direct".to_owned(),
        peer: bob_uid.to_owned(),
        conversation: String::new(),
        revision: 0,
        epoch: 0,
        deadline: now + 300,
        rosters: snap.rosters.clone(),
        targets: snap.targets.clone(),
        parts: Vec::new(),
    };
    let bob_target = snap.targets.iter().find(|t| !t.local).unwrap();
    let binding = expected_binding(&manifest, bob_target);
    let env_json = serde_json::json!({
        "version": RATCHET_VERSION,
        "session_id": "sess-1",
        "binding": {
            "server": binding.server,
            "conversation": binding.conversation,
            "sender": binding.sender,
            "sender_device": binding.sender_device,
            "recipient": binding.recipient,
            "recipient_device": binding.recipient_device,
            "message_id": binding.message_id,
            "purpose": binding.purpose,
        },
        "message": {"type": "prekey", "body": "ciphertext"}
    });
    let _ = std::mem::size_of::<RatchetEnvelope>();
    let env_bytes = serde_json::to_vec(&env_json).unwrap();
    let copy = AdmissionCopy {
        principal: bob_uid.to_owned(),
        device: bob_dev.device_id.clone(),
        account_epoch: 1,
        session_id: "sess-1".to_owned(),
        claim_id: claim_id.to_owned(),
        envelope: Some(env_bytes),
    };
    let parts = freeze(&mut manifest, &[copy]).unwrap();
    assert_eq!(parts.len(), 1);

    let rcpt_begin = store
        .begin_olm_attempt(&alice_src, &manifest)
        .await
        .unwrap();
    assert_eq!(rcpt_begin.state, "staging");
    store
        .put_olm_part(&alice_src, "1", 0, &parts[0])
        .await
        .unwrap();
    let (rcpt_fin, delivered) = store
        .finalize_olm_attempt_delivered(&alice_src, "1")
        .await
        .unwrap();
    assert_eq!(rcpt_fin.state, "accepted");
    assert!(!rcpt_fin.message_id.is_empty());
    assert_eq!(delivered.len(), 1);
    assert_eq!(delivered[0].device, bob_dev.device_id);

    let (used_bytes, global_limit) = store.olm_pending_usage().await.unwrap();
    assert!(used_bytes > 0);
    assert!(global_limit > used_bytes);

    let delivery_pair = Arc::new(std::sync::Mutex::new((String::new(), String::new())));
    let delivery_pair_ref = Arc::clone(&delivery_pair);
    let expected_alice_dev = alice_dev.device_id.clone();
    let expected_bob_dev = bob_dev.device_id.clone();
    store
        .with_olm_deliveries(&bob_src, "", move |page| async move {
            assert_eq!(page.deliveries.len(), 1);
            let d = &page.deliveries[0];
            assert_eq!(d.source_bundle.device_id, expected_alice_dev);
            assert_eq!(d.target_bundle.device_id, expected_bob_dev);
            *delivery_pair_ref.lock().unwrap() = (d.id.clone(), d.digest.clone());
            Ok(())
        })
        .await
        .unwrap();
    let (delivery_id, delivery_digest) = delivery_pair.lock().unwrap().clone();
    assert!(!delivery_id.is_empty());

    assert!(
        store
            .ack_olm_delivery(&bob_src, &delivery_id, "0".repeat(64).as_str())
            .await
            .unwrap_err()
            .is_olm_conflict()
    );
    store
        .ack_olm_delivery(&bob_src, &delivery_id, &delivery_digest)
        .await
        .unwrap();

    let fence = store
        .retire_olm_receipt(&alice_src, "1", &rcpt_fin.digest)
        .await
        .unwrap();
    assert_eq!(fence, 1);
    let retired_status = store.olm_attempt_status(&alice_src, "1").await.unwrap();
    assert_eq!(retired_status.state, "retired");

    // More of the same session, from begin to the receipt.
    let accept = async |attempt: usize, logical_id: &str, purpose: &str| {
        let attempt = attempt.to_string();
        let mut m = manifest.clone();
        m.attempt_id = attempt.clone();
        m.logical_id = logical_id.to_owned();
        m.purpose = purpose.to_owned();
        m.parts = Vec::new();
        let binding = expected_binding(&m, bob_target);
        let envelope = serde_json::json!({
            "version": RATCHET_VERSION,
            "session_id": "sess-1",
            "binding": {
                "server": binding.server,
                "conversation": binding.conversation,
                "sender": binding.sender,
                "sender_device": binding.sender_device,
                "recipient": binding.recipient,
                "recipient_device": binding.recipient_device,
                "message_id": binding.message_id,
                "purpose": binding.purpose,
            },
            "message": {"type": "normal", "body": "ciphertext"}
        });
        let copy = AdmissionCopy {
            principal: bob_uid.to_owned(),
            device: bob_dev.device_id.clone(),
            account_epoch: 1,
            session_id: "sess-1".to_owned(),
            claim_id: String::new(),
            envelope: Some(serde_json::to_vec(&envelope).unwrap()),
        };
        let parts = freeze(&mut m, &[copy]).unwrap();
        store.begin_olm_attempt(&alice_src, &m).await?;
        store
            .put_olm_part(&alice_src, &attempt, 0, &parts[0])
            .await?;
        store.finalize_olm_attempt(&alice_src, &attempt).await
    };

    // Messages that wait come in the order in which they were accepted.
    let sent: Vec<String> = (0..60).map(|i| format!("waiting-{i}")).collect();
    for (i, logical_id) in sent.iter().enumerate() {
        let receipt = accept(i + 10, logical_id, "chat").await.unwrap();
        assert_eq!(receipt.state, "accepted");
        if i == 0 {
            // This one already waited before the update: any random ID.
            let sql = store.pool().get().await.unwrap();
            let renamed = sql
                .execute(
                    "UPDATE olm_deliveries SET id = 'ffffffff-ffff-4fff-bfff-ffffffffffff' \
                     WHERE message_id = $1",
                    &[&receipt.message_id],
                )
                .await
                .unwrap();
            assert_eq!(renamed, 1);
        }
    }
    let mut waiting = Vec::new();
    let mut after = String::new();
    loop {
        let page = Arc::new(std::sync::Mutex::new(None));
        let read = Arc::clone(&page);
        store
            .with_olm_deliveries(&bob_src, &after, move |p| async move {
                *read.lock().unwrap() = Some(p);
                Ok(())
            })
            .await
            .unwrap();
        let page = page.lock().unwrap().take().unwrap();
        waiting.extend(page.deliveries);
        if !page.has_more {
            break;
        }
        after = page.after;
    }
    let order: Vec<&str> = waiting
        .iter()
        .map(|d| d.manifest.logical_id.as_str())
        .collect();
    assert_eq!(order, sent);
    for d in &waiting {
        store
            .ack_olm_delivery(&bob_src, &d.id, &d.digest)
            .await
            .unwrap();
    }

    // Voice keys nobody fetched block their sender only while they are of use.
    for i in 0..MAX_PENDING_CONTROLS {
        let receipt = accept(i + 100, &format!("key-{i}"), "control").await;
        assert_eq!(receipt.unwrap().state, "accepted");
    }
    assert!(matches!(
        accept(200, "key-refused", "control").await,
        Err(noxa_store::Error::OlmLimit)
    ));
    let sql = store.pool().get().await.unwrap();
    // As if the first one had opened the session.
    let opened = "UPDATE olm_sessions SET initial_delivery = d.id \
                  FROM olm_deliveries d JOIN olm_messages m ON m.id = d.message_id \
                  WHERE m.logical_id = 'key-0'";
    assert_eq!(sql.execute(opened, &[]).await.unwrap(), 1);
    let expired_since = async |seconds: i64| {
        sql.execute(
            "UPDATE olm_messages SET manifest = convert_to(jsonb_set(\
                 convert_from(manifest, 'UTF8')::jsonb, '{deadline}', \
                 to_jsonb(EXTRACT(EPOCH FROM now())::bigint - $1))::text, 'UTF8') \
             WHERE logical_id LIKE 'key-%'",
            &[&seconds],
        )
        .await
        .unwrap();
    };
    expired_since(500).await;
    assert_eq!(store.expire_pending_olm_controls().await.unwrap(), 0);
    expired_since(600).await;
    let cleared = store.expire_pending_olm_controls().await.unwrap();
    assert_eq!(cleared, MAX_PENDING_CONTROLS as i64 - 1);
    // A device that had fetched one before can still confirm it.
    let row = sql
        .query_one(
            "SELECT d.id, d.digest FROM olm_deliveries d \
             JOIN olm_messages m ON m.id = d.message_id WHERE m.logical_id = 'key-1'",
            &[],
        )
        .await
        .unwrap();
    store
        .ack_olm_delivery(&bob_src, row.get(0), row.get(1))
        .await
        .unwrap();
    let receipt = accept(201, "new-key", "control").await.unwrap();
    assert_eq!(receipt.state, "accepted");
    expired_since(86_400).await;
    assert_eq!(store.expire_pending_olm_controls().await.unwrap(), 1);
    drop(sql);

    let mut m2 = manifest.clone();
    m2.attempt_id = "2".to_owned();
    m2.logical_id = "logical-msg-2".to_owned();
    let aborted = store.abort_olm_attempt(&alice_src, &m2).await.unwrap();
    assert_eq!(aborted.state, "aborted");

    let bob_new_id = gen_test_olm_curve_nopad();
    let bob_new_sign = gen_test_olm_signing_nopad(53);
    let bob_bundle_e2 = OlmBundle {
        version: OLM_VERSION.to_owned(),
        protocol: OLM_PROTOCOL.to_owned(),
        server: server.clone(),
        principal: bob_uid.to_owned(),
        device_id: bob_dev.device_id.clone(),
        account_epoch: 2,
        generation: 2,
        issued_at: now,
        expires_at: now + 3600,
        identity: bob_new_id.clone(),
        signing: bob_new_sign.clone(),
        one_time_keys: vec![OlmKey {
            id: olm_key_id(1),
            key: gen_test_olm_curve_nopad(),
        }],
        signature: Vec::new(),
    }
    .sign(&bob_go_priv)
    .unwrap();
    let pub_dig = publication_digest(&bob_bundle_e2).unwrap();
    let reset_rec = OlmReset {
        version: RESET_VERSION.to_owned(),
        server: server.clone(),
        principal: bob_uid.to_owned(),
        device: bob_dev.device_id.clone(),
        transition_id: "reset-1".to_owned(),
        old_epoch: 1,
        old_identity: bob_id_curve.clone(),
        old_signing: bob_sign_curve.clone(),
        new_epoch: 2,
        new_identity: bob_new_id.clone(),
        new_signing: bob_new_sign.clone(),
        generation: 2,
        publication_digest: pub_dig.clone(),
        reason: "lost".to_owned(),
        signature: Vec::new(),
    }
    .sign(&bob_go_priv)
    .unwrap();
    let reset_rcpt = store
        .reset_olm_account(&bob_src, &reset_rec, &bob_bundle_e2)
        .await
        .unwrap();
    assert_eq!(reset_rcpt.account_epoch, 2);
    assert_eq!(reset_rcpt.publication_digest, pub_dig);
    assert_eq!(reset_rcpt.digest, olm_reset_digest(&reset_rec).unwrap());

    // Verify Error::Context preserves real PostgreSQL SQLSTATE & Error::source().
    let dup_err = store
        .register_user_with_default_role(bob_uid, "dup_bob_ctx", "pw", "")
        .await
        .unwrap_err();
    assert_eq!(dup_err.sql_state(), Some("23505"));
    let ctx_err = noxa_store::Error::Context {
        context: "wrapping unique violation".to_owned(),
        source: Box::new(dup_err),
    };
    assert_eq!(ctx_err.sql_state(), Some("23505"));
    assert!(ctx_err.is_unique_violation());
    assert!(ctx_err.unique_violation_constraint().is_some());
    assert!(std::error::Error::source(&ctx_err).is_some());

    let chain = store
        .olm_reset_chain(&alice_src, &bob_dev.device_id, 1)
        .await
        .unwrap();
    assert_eq!(chain.len(), 1);
    let (promoted, passed) = verify_reset_chain(
        &ResetPin {
            epoch: 1,
            identity: bob_id_curve,
            signing: bob_sign_curve,
        },
        &ResetPin {
            epoch: 2,
            identity: bob_new_id,
            signing: bob_new_sign,
        },
        &bob_go_priv[32..],
        &server,
        bob_uid,
        &bob_dev.device_id,
        |_| Ok::<_, ()>(chain.clone()),
    )
    .unwrap();
    assert_eq!(promoted.epoch, 2);
    assert_eq!(passed.len(), 1);

    let closed = store
        .close_olm_keys(&bob_src, &[olm_key_id(2)])
        .await
        .unwrap();
    assert_eq!(closed.len(), 1);
    assert_eq!(closed[0].state, "closed");
    assert_eq!(
        closed[0].proof,
        olm_key_lifecycle_proof(&server, &bob_dev.device_id, 1, &olm_key_id(2), "closed")
    );

    let swept_dir = store.expire_olm_directory().await.unwrap();
    assert!(swept_dir >= 1);
    assert_eq!(store.expire_olm_attempts().await.unwrap(), 0);
    assert_eq!(store.expire_pending_olm_controls().await.unwrap(), 0);
    assert_eq!(store.expire_abandoned_olm_deliveries().await.unwrap(), 0);

    store
        .pool()
        .get()
        .await
        .unwrap()
        .execute(
            "UPDATE olm_deliveries SET received_at = now() - interval '31 days' WHERE id = $1",
            &[&delivery_id],
        )
        .await
        .unwrap();
    assert_eq!(store.expire_received_olm().await.unwrap(), 1);

    store.close();
    drop_scratch_db(&admin, &dbname).await;
}

#[tokio::test]
async fn rules_acceptance_sql_and_service_lifecycle() {
    let Some(base) = test_base_dsn() else {
        return;
    };
    let (admin, dbname, dsn) = create_scratch_db(&base, "noxa_rs_rules").await;
    let store = Arc::new(
        Store::new(&dsn, 4, 2, Duration::from_secs(60))
            .await
            .expect("open scratch store"),
    );
    store.ensure_fresh_install().await.unwrap();
    store.migrate().await.unwrap();

    let alice_id = store
        .register_user_with_default_role("uid-rules-alice", "rules_alice", "pw", "")
        .await
        .unwrap();
    let bob_id = store
        .register_user_with_default_role("uid-rules-bob", "rules_bob", "pw", "")
        .await
        .unwrap();

    assert_eq!(store.rules_accepted(alice_id).await.unwrap(), None);
    assert_eq!(store.count_rules_acceptance("unused").await.unwrap(), 0);

    #[derive(Clone)]
    struct ArcStore(Arc<Store>);
    impl noxa_rules::Settings for ArcStore {
        async fn get_server_setting(
            &self,
            key: &str,
        ) -> Result<(String, u32), noxa_rules::StoreError> {
            noxa_rules::Settings::get_server_setting(self.0.as_ref(), key).await
        }
        async fn set_server_setting(
            &self,
            key: &str,
            value: &str,
            key_id: u32,
        ) -> Result<(), noxa_rules::StoreError> {
            noxa_rules::Settings::set_server_setting(self.0.as_ref(), key, value, key_id).await
        }
    }
    impl noxa_rules::Acceptance for ArcStore {
        async fn accepted(&self, user_id: i64) -> Result<Option<String>, noxa_rules::StoreError> {
            noxa_rules::Acceptance::accepted(self.0.as_ref(), user_id).await
        }
        async fn accept(&self, user_id: i64, hash: &str) -> Result<(), noxa_rules::StoreError> {
            noxa_rules::Acceptance::accept(self.0.as_ref(), user_id, hash).await
        }
        async fn count(&self, hash: &str) -> Result<usize, noxa_rules::StoreError> {
            noxa_rules::Acceptance::count(self.0.as_ref(), hash).await
        }
    }

    let svc = noxa_rules::Service::new(ArcStore(Arc::clone(&store)), ArcStore(Arc::clone(&store)));
    assert!(!svc.pending(alice_id).await.unwrap().pending);
    assert_eq!(svc.accepted_count().await.unwrap(), 0);

    let v1 = "Be respectful.";
    let h1 = noxa_rules::hash(v1);
    svc.set(v1).await.unwrap();

    let p_alice = svc.pending(alice_id).await.unwrap();
    assert!(p_alice.pending);
    assert_eq!(p_alice.text, v1);
    assert_eq!(p_alice.hash, h1);

    assert!(matches!(
        svc.accept(alice_id, "stale").await,
        Err(noxa_rules::Error::Changed)
    ));

    svc.accept(alice_id, &h1).await.unwrap();
    assert!(!svc.pending(alice_id).await.unwrap().pending);
    assert!(svc.pending(bob_id).await.unwrap().pending);
    assert_eq!(
        store.rules_accepted(alice_id).await.unwrap(),
        Some(h1.clone())
    );
    assert_eq!(store.count_rules_acceptance(&h1).await.unwrap(), 1);
    assert_eq!(svc.inspect().await.unwrap(), (v1.to_owned(), h1.clone(), 1));

    svc.accept(bob_id, &h1).await.unwrap();
    assert_eq!(svc.accepted_count().await.unwrap(), 2);

    let v2 = "Be respectful and kind.";
    let h2 = noxa_rules::hash(v2);
    svc.set(v2).await.unwrap();
    assert!(svc.pending(alice_id).await.unwrap().pending);
    assert_eq!(svc.accepted_count().await.unwrap(), 0);

    svc.accept(alice_id, &h2).await.unwrap();
    assert_eq!(
        store.rules_accepted(alice_id).await.unwrap(),
        Some(h2.clone())
    );
    assert_eq!(svc.accepted_count().await.unwrap(), 1);

    store.close();
    drop_scratch_db(&admin, &dbname).await;
}

// --- Many Olm admissions at once ---

/// Asks again after a lock timeout, like a client does: a slow machine may keep
/// somebody waiting for longer than the server lets them.
macro_rules! patient {
    ($call:expr) => {
        loop {
            match $call.await {
                Err(e) if e.sql_state() == Some("55P03") => {}
                result => break result,
            }
        }
    };
}

/// People in a ring who write to the next one. Every session exists already.
struct Ring {
    store: Arc<Store>,
    admin: Store,
    dbname: String,
    people: Vec<OlmSource>,
}

impl Ring {
    async fn new(n: usize) -> Option<Self> {
        let base = test_base_dsn()?;
        let (admin, dbname, dsn) = create_scratch_db(&base, "noxa_rs_olm_ring").await;
        let store = Store::new(&dsn, 40, 40, Duration::from_secs(60))
            .await
            .unwrap();
        store.ensure_fresh_install().await.unwrap();
        store.migrate().await.unwrap();
        let mut ring = Self {
            store: Arc::new(store),
            admin,
            dbname,
            people: Vec::new(),
        };
        for i in 0..n {
            let source = ring.person(i as u8).await;
            ring.people.push(source);
        }
        for i in 0..n {
            for to in [(i + 1) % n, (i + n - 1) % n] {
                let id = if to == (i + 1) % n { "1" } else { "2" };
                let claim = ring.claim(i, to).await;
                let (m, part) = ring.message(i, to, id, id, &claim).await;
                let source = &ring.people[i];
                ring.store.begin_olm_attempt(source, &m).await.unwrap();
                ring.store.put_olm_part(source, id, 0, &part).await.unwrap();
                let r = ring.store.finalize_olm_attempt(source, id).await.unwrap();
                assert_eq!(r.state, "accepted", "{}", r.reason);
                let fence = ring.store.retire_olm_receipt(source, id, &r.digest);
                assert_eq!(fence.await.unwrap().to_string(), id);
            }
        }
        Some(ring)
    }

    async fn person(&self, i: u8) -> OlmSource {
        let uid = format!("ring-{i:02}");
        let user_id = self
            .store
            .register_user_with_default_role(&uid, &format!("ring_{i}"), "pw", "")
            .await
            .unwrap();
        let (_, private, pem) = gen_test_ed25519(100 + i);
        let device = NewDevice {
            principal: uid.clone(),
            user_id,
            kind: DEVICE_KIND_DESKTOP.to_owned(),
            name: "Ring".to_owned(),
            ed25519_public: pem.clone(),
            x25519_public: gen_test_x25519_b64(),
            ..NewDevice::default()
        };
        let device = self.store.add_device(device, 5).await.unwrap().device_id;
        let server = format!("tls-sha256:{}", "b".repeat(64));
        let now = OffsetDateTime::now_utc().unix_timestamp();
        let key = |n| OlmKey {
            id: olm_key_id(n),
            key: gen_test_olm_curve_nopad(),
        };
        let bundle = OlmBundle {
            version: OLM_VERSION.to_owned(),
            protocol: OLM_PROTOCOL.to_owned(),
            server: server.clone(),
            principal: uid.clone(),
            device_id: device.clone(),
            account_epoch: 1,
            generation: 1,
            issued_at: now - 10,
            expires_at: now + 3600,
            identity: gen_test_olm_curve_nopad(),
            signing: gen_test_olm_signing_nopad(100 + i),
            one_time_keys: vec![key(1), key(2)],
            signature: Vec::new(),
        }
        .sign(&private)
        .unwrap();
        self.store
            .publish_olm_bundle(&uid, &device, &server, &bundle)
            .await
            .unwrap();
        OlmSource {
            server,
            principal: uid,
            device,
            signing: pem,
            account_epoch: 1,
            allow_groups: true,
        }
    }

    fn copy(&self, m: &Manifest, from: usize, to: usize, claim: &str) -> AdmissionCopy {
        let target = m.targets.iter().find(|t| !t.local).unwrap();
        let b = expected_binding(m, target);
        let session = format!("session-{from:02}-{to:02}");
        let envelope = serde_json::json!({
            "version": RATCHET_VERSION,
            "session_id": session,
            "binding": {
                "server": b.server,
                "conversation": b.conversation,
                "sender": b.sender,
                "sender_device": b.sender_device,
                "recipient": b.recipient,
                "recipient_device": b.recipient_device,
                "message_id": b.message_id,
                "purpose": b.purpose,
            },
            "message": {"type": "prekey", "body": "ciphertext"}
        });
        AdmissionCopy {
            principal: target.principal.clone(),
            device: target.device.clone(),
            account_epoch: 1,
            session_id: session,
            claim_id: claim.to_owned(),
            envelope: Some(serde_json::to_vec(&envelope).unwrap()),
        }
    }

    async fn message(
        &self,
        from: usize,
        to: usize,
        id: &str,
        logical: &str,
        claim: &str,
    ) -> (Manifest, Vec<u8>) {
        let (source, peer) = (&self.people[from], &self.people[to]);
        let store = &self.store;
        let snap =
            patient!(store.olm_control_snapshot(source, &peer.principal, &peer.device)).unwrap();
        let mut m = Manifest {
            version: ADMISSION_VERSION.to_owned(),
            server: source.server.clone(),
            sender: source.principal.clone(),
            device: source.device.clone(),
            account_epoch: 1,
            attempt_id: id.to_owned(),
            logical_id: logical.to_owned(),
            purpose: "chat".to_owned(),
            reference: String::new(),
            scope: "direct".to_owned(),
            peer: peer.principal.clone(),
            conversation: String::new(),
            revision: 0,
            epoch: 0,
            deadline: OffsetDateTime::now_utc().unix_timestamp() + 300,
            rosters: snap.rosters,
            targets: snap.targets,
            parts: Vec::new(),
        };
        let copy = self.copy(&m, from, to, claim);
        let mut parts = freeze(&mut m, &[copy]).unwrap();
        (m, parts.remove(0))
    }

    async fn claim(&self, from: usize, to: usize) -> String {
        let (source, peer) = (&self.people[from], &self.people[to]);
        let claim = format!("claim-{from}-{to}");
        let until = OffsetDateTime::now_utc().unix_timestamp() + 600;
        self.store
            .claim_olm_key(
                &source.principal,
                &source.device,
                &peer.principal,
                &peer.device,
                &claim,
                until,
                &source.server,
                Some(1),
            )
            .await
            .unwrap();
        claim
    }

    async fn number(&self, query: &str) -> i64 {
        let client = self.store.pool().get().await.unwrap();
        client.query_one(query, &[]).await.unwrap().get(0)
    }

    async fn no_deadlock(self) {
        // The statistics of a connection arrive when it is idle.
        tokio::time::sleep(Duration::from_millis(1_500)).await;
        let query = "SELECT deadlocks FROM pg_stat_database WHERE datname = current_database()";
        assert_eq!(self.number(query).await, 0, "deadlocks");
        self.store.close();
        drop_scratch_db(&self.admin, &self.dbname).await;
    }
}

/// A whole send from A to B finishes while the one from C to D waits for its row.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_send_does_not_wait_behind_one_that_waits_for_somebody_else() {
    let Some(ring) = Ring::new(4).await else {
        return;
    };
    let ring = Arc::new(ring);
    let (m, part) = ring.message(2, 3, "3", "held up", "").await;
    let c = &ring.people[2];
    ring.store.begin_olm_attempt(c, &m).await.unwrap();
    ring.store.put_olm_part(c, "3", 0, &part).await.unwrap();

    let mut holder = ring.store.pool().get().await.unwrap();
    let held = holder.transaction().await.unwrap();
    let row = "SELECT 1 FROM olm_rosters WHERE principal = $1 FOR UPDATE";
    held.execute(row, &[&c.principal]).await.unwrap();
    let mut passed = false;
    // C waits for a second at most; a slow machine gets more than one chance.
    for round in 0..5 {
        let id = (3 + round).to_string();
        let (m, part) = ring.message(0, 1, &id, &id, "").await;
        let waits = tokio::spawn({
            let ring = Arc::clone(&ring);
            async move { ring.store.finalize_olm_attempt(&ring.people[2], "3").await }
        });
        let blocked = "SELECT count(*) FROM pg_stat_activity \
                       WHERE datname = current_database() AND wait_event_type = 'Lock'";
        while ring.number(blocked).await == 0 && !waits.is_finished() {}
        let a = &ring.people[0];
        let start = std::time::Instant::now();
        patient!(ring.store.begin_olm_attempt(a, &m)).unwrap();
        patient!(ring.store.put_olm_part(a, &id, 0, &part)).unwrap();
        let r = patient!(ring.store.finalize_olm_attempt(a, &id)).unwrap();
        assert_eq!(r.state, "accepted", "{}", r.reason);
        passed = !waits.is_finished() && start.elapsed() < Duration::from_millis(900);
        let refused = waits.await.unwrap().unwrap_err();
        assert_eq!(refused.sql_state(), Some("55P03"), "{refused}");
        if passed {
            break;
        }
    }
    assert!(passed, "A waited for C");
    held.rollback().await.unwrap();
    drop(holder);
    let r = patient!(ring.store.finalize_olm_attempt(&ring.people[2], "3")).unwrap();
    assert_eq!(r.state, "accepted", "{}", r.reason);
    let Ok(ring) = Arc::try_unwrap(ring) else {
        panic!("somebody still sends")
    };
    ring.no_deadlock().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn parallel_sends_fill_the_server_wide_byte_limit_exactly() {
    let Some(ring) = Ring::new(9).await else {
        return;
    };
    // Every copy is as big as this one: `sent` when it is checked, and `stored`
    // when it counts.
    let (m, part) = ring.message(8, 0, "3", "probe", "").await;
    let sent = ring.copy(&m, 8, 0, "").envelope.unwrap().len() as i64;
    let (before, _) = ring.store.olm_pending_usage().await.unwrap();
    let probe = &ring.people[8];
    ring.store.begin_olm_attempt(probe, &m).await.unwrap();
    ring.store.put_olm_part(probe, "3", 0, &part).await.unwrap();
    ring.store.finalize_olm_attempt(probe, "3").await.unwrap();
    let stored = ring.store.olm_pending_usage().await.unwrap().0 - before;
    let ring = Arc::new(ring);
    for (round, fits) in [(0u64, 10usize), (1, 1), (2, 23), (3, 0)] {
        let mut ready = Vec::new();
        for n in 0..24usize {
            let (from, nth) = (n % 8, (n / 8) as u64);
            let id = (3 + round * 3 + nth).to_string();
            let logical = format!("r{round}-{n:02}");
            let (m, part) = ring.message(from, from + 1, &id, &logical, "").await;
            let source = &ring.people[from];
            ring.store.begin_olm_attempt(source, &m).await.unwrap();
            ring.store
                .put_olm_part(source, &id, 0, &part)
                .await
                .unwrap();
            ready.push((from, id));
        }
        let (used, _) = ring.store.olm_pending_usage().await.unwrap();
        let mut budgets = ring.store.olm_pending_budgets();
        // The smallest limit that lets `fits` in; chat gets 15/16 of it.
        let wanted = used + stored * fits as i64 - stored + sent;
        budgets.global_bytes = (wanted..)
            .find(|&l| noxa_store::pending_limit(l, false) >= wanted)
            .unwrap();
        ring.store.set_olm_pending_budgets(budgets);
        let mut sends = Vec::new();
        for (from, id) in ready {
            let ring = Arc::clone(&ring);
            sends.push(tokio::spawn(async move {
                patient!(ring.store.finalize_olm_attempt(&ring.people[from], &id))
            }));
        }
        let mut accepted = 0;
        for send in sends {
            match send.await.unwrap() {
                Ok(r) => {
                    assert_eq!(r.state, "accepted", "{}", r.reason);
                    accepted += 1;
                }
                Err(e) => assert!(e.is_olm_limit(), "{e}"),
            }
        }
        assert_eq!(accepted, fits, "round {round}");
        // Who was refused is still open, and fits after the limit was raised.
        budgets.global_bytes = i64::MAX / 32;
        ring.store.set_olm_pending_budgets(budgets);
        for n in 0..24usize {
            let id = (3 + round * 3 + (n / 8) as u64).to_string();
            let r = ring
                .store
                .finalize_olm_attempt(&ring.people[n % 8], &id)
                .await
                .unwrap();
            assert_eq!(r.state, "accepted", "{}", r.reason);
        }
    }
    let Ok(ring) = Arc::try_unwrap(ring) else {
        panic!("somebody still sends")
    };
    ring.no_deadlock().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn parallel_begins_fill_the_server_wide_attempt_limit_exactly() {
    let Some(ring) = Ring::new(8).await else {
        return;
    };
    let ring = Arc::new(ring);
    let fill = "INSERT INTO olm_attempts(server, sender, device_id, account_epoch, attempt_id, \
                logical_id, manifest, digest, deadline, state, receipt) \
                SELECT 's', 'p', 'other-' || n, 1, '1', 'l', ''::bytea, 'd', \
                       EXTRACT(EPOCH FROM now())::bigint + 600, 'staging', ''::bytea \
                FROM generate_series(1, 1024 - 13) n";
    let client = ring.store.pool().get().await.unwrap();
    client.batch_execute(fill).await.unwrap();
    drop(client);
    let mut begins = Vec::new();
    for n in 0..32usize {
        let ring = Arc::clone(&ring);
        begins.push(tokio::spawn(async move {
            let id = (3 + n / 8).to_string();
            let (from, logical) = (n % 8, format!("begin-{n:02}"));
            let (m, _) = ring.message(from, (from + 1) % 8, &id, &logical, "").await;
            patient!(ring.store.begin_olm_attempt(&ring.people[from], &m))
        }));
    }
    let mut begun = 0;
    for begin in begins {
        match begin.await.unwrap() {
            Ok(r) => {
                assert_eq!(r.state, "staging");
                begun += 1;
            }
            Err(e) => assert!(e.is_olm_limit(), "{e}"),
        }
    }
    assert_eq!(begun, 13);
    let open = "SELECT count(*) FROM olm_attempts WHERE state = 'staging'";
    assert_eq!(ring.number(open).await, 1024);
    let Ok(ring) = Arc::try_unwrap(ring) else {
        panic!("somebody still sends")
    };
    ring.no_deadlock().await;
}

/// Everything that takes these locks at once, on the same rows, in both
/// directions; some attempts run out or stop halfway, like after a crash.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn olm_admissions_of_everybody_at_once_never_deadlock() {
    const TURNS: usize = 30;
    let Some(ring) = Ring::new(6).await else {
        return;
    };
    let ring = Arc::new(ring);
    let busy = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let mut sweeps = Vec::new();
    for sweep in 0..3 {
        let (ring, busy) = (Arc::clone(&ring), Arc::clone(&busy));
        sweeps.push(tokio::spawn(async move {
            while busy.load(std::sync::atomic::Ordering::Relaxed) {
                if sweep == 0 {
                    // Every fifth attempt runs out while somebody works on it.
                    let client = ring.store.pool().get().await.unwrap();
                    let late = "UPDATE olm_attempts SET deadline = 1 WHERE ctid = ANY(ARRAY(\
                                SELECT ctid FROM olm_attempts WHERE state = 'staging' \
                                AND attempt_id::int % 5 = 0 AND deadline > 1 \
                                FOR UPDATE SKIP LOCKED))";
                    client.execute(late, &[]).await.unwrap();
                } else {
                    ring.store.expire_olm_attempts().await.unwrap();
                }
                tokio::time::sleep(Duration::from_millis(3)).await;
            }
        }));
    }
    let mut people = Vec::new();
    for from in 0..6usize {
        let ring = Arc::clone(&ring);
        people.push(tokio::spawn(async move {
            let (store, source) = (&ring.store, &ring.people[from]);
            let mut accepted = 0;
            for turn in 0..TURNS {
                let id = (3 + turn).to_string();
                let to = (from + if turn % 2 == 0 { 1 } else { 5 }) % 6;
                let logical = format!("mix-{from}-{turn}");
                let (m, part) = ring.message(from, to, &id, &logical, "").await;
                patient!(store.begin_olm_attempt(source, &m)).unwrap();
                let begin_again = async { patient!(store.begin_olm_attempt(source, &m)) };
                let status = async { patient!(store.olm_attempt_status(source, &id)) };
                let put = async { patient!(store.put_olm_part(source, &id, 0, &part)) };
                let (again, status, put) = tokio::join!(begin_again, status, put);
                again.unwrap();
                status.unwrap();
                if let Err(e) = put {
                    assert!(e.is_olm_conflict(), "put: {e}");
                }
                if turn % 7 == 6 {
                    // Interrupted in the middle, and then asked again.
                    let cut = store.finalize_olm_attempt(source, &id);
                    let _ = tokio::time::timeout(Duration::from_millis(turn as u64 / 3), cut).await;
                }
                let r = if turn % 4 == 3 {
                    let (abort, last) = tokio::join!(
                        async { patient!(store.abort_olm_attempt(source, &m)) },
                        async { patient!(store.finalize_olm_attempt(source, &id)) }
                    );
                    match last {
                        Ok(last) => assert_eq!(last.state, abort.as_ref().unwrap().state),
                        Err(e) => assert!(e.is_olm_incomplete(), "finalize: {e}"),
                    }
                    abort.unwrap()
                } else {
                    match patient!(store.finalize_olm_attempt(source, &id)) {
                        Ok(r) => r,
                        Err(e) => panic!("finalize {from} {turn}: {e}"),
                    }
                };
                assert_ne!(r.state, "staging");
                accepted += i64::from(r.state == "accepted");
                let again = patient!(store.finalize_olm_attempt(source, &id));
                assert_eq!(again.unwrap(), r);
                let fence = patient!(store.retire_olm_receipt(source, &id, &r.digest));
                assert_eq!(fence.unwrap(), 3 + turn as i64);
            }
            accepted
        }));
    }
    let mut accepted = 0;
    for person in people {
        accepted += person.await.unwrap();
    }
    busy.store(false, std::sync::atomic::Ordering::Relaxed);
    for sweep in sweeps {
        sweep.await.unwrap();
    }
    assert!(accepted > 60, "{accepted} accepted");
    let messages = "SELECT count(*) FROM olm_messages WHERE logical_id LIKE 'mix-%'";
    assert_eq!(ring.number(messages).await, accepted);
    let left = "SELECT count(*) FROM olm_parts";
    assert_eq!(ring.number(left).await, 0);
    let Ok(ring) = Arc::try_unwrap(ring) else {
        panic!("somebody still sends")
    };
    ring.no_deadlock().await;
}
