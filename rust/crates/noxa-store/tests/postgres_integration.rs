//! Live PostgreSQL integration tests for `noxa-store`.
//!
//! Skipped unless `NOXA_TEST_DATABASE_URL` is set in the environment.

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use noxa_store::{
    LEGACY_CHAT_CONSISTENCY_CHECKSUM, LEGACY_CHAT_CONSISTENCY_FILENAME, PIICipher, Store,
    acquire_role_process_lease, add_months, audit_partition_for, load_embedded_migrations,
    month_start, parse_audit_partition, quote_identifier,
};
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
