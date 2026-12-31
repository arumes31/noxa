//! Live PostgreSQL integration test for `noxa-cmd-migrate` (port of
//! `cmd/migrate/integration_test.go`).
//!
//! Skipped unless `NOXA_TEST_DATABASE_URL` is set in the environment.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use noxa_cmd_migrate::{run_with_config, run_with_config_and_cancel};
use noxa_config::Config;
use noxa_store::{
    MIGRATION_ADVISORY_LOCK_ID, ROLE_PROCESS_LOCK_ID, Store, acquire_role_process_lease,
    quote_identifier,
};
use tokio::sync::watch;

#[tokio::test]
async fn migrate_run_fresh_db_and_lease_contention() {
    let Ok(base) = std::env::var("NOXA_TEST_DATABASE_URL") else {
        return;
    };
    if base.trim().is_empty() {
        return;
    }

    let admin = Store::new(&base, 2, 1, Duration::from_secs(60))
        .await
        .expect("open admin db");
    let dbname = format!(
        "noxa_rs_migrate_{}",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    admin
        .pool()
        .get()
        .await
        .unwrap()
        .batch_execute(&format!("CREATE DATABASE {}", quote_identifier(&dbname)))
        .await
        .expect("create scratch db");

    // Build scratch DSN by swapping database path.
    let base_no_query = base.split('?').next().unwrap();
    let query = base.split_once('?').map(|(_, q)| q);
    let prefix = base_no_query
        .rsplit_once('/')
        .map(|(p, _)| p)
        .expect("url path");
    let scratch_dsn = match query {
        Some(q) => format!("{prefix}/{dbname}?{q}"),
        None => format!("{prefix}/{dbname}"),
    };

    let mut cfg = Config::default();
    cfg.dev_mode = true;
    cfg.database_url = scratch_dsn.clone();

    run_with_config(&cfg, Duration::from_secs(60))
        .await
        .expect("first migrate run");

    let lease = acquire_role_process_lease(&scratch_dsn)
        .await
        .expect("acquire competing lease");
    let err = run_with_config(&cfg, Duration::from_secs(10))
        .await
        .unwrap_err();
    assert!(
        err.contains("lease"),
        "expected lease contention error, got: {err}"
    );
    lease.close().await.expect("release lease");

    let _ = admin
        .pool()
        .get()
        .await
        .unwrap()
        .batch_execute(&format!(
            "DROP DATABASE IF EXISTS {} WITH (FORCE)",
            quote_identifier(&dbname)
        ))
        .await;
    admin.close();
}

#[tokio::test]
async fn migrate_cancellation_releases_role_process_lease() {
    let Ok(base) = std::env::var("NOXA_TEST_DATABASE_URL") else {
        return;
    };
    if base.trim().is_empty() {
        return;
    }

    let admin = Store::new(&base, 2, 1, Duration::from_secs(60))
        .await
        .expect("open admin db");
    let dbname = format!(
        "noxa_rs_migrate_cancel_{}",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    admin
        .pool()
        .get()
        .await
        .unwrap()
        .batch_execute(&format!("CREATE DATABASE {}", quote_identifier(&dbname)))
        .await
        .expect("create scratch db");

    let base_no_query = base.split('?').next().unwrap();
    let query = base.split_once('?').map(|(_, q)| q);
    let prefix = base_no_query
        .rsplit_once('/')
        .map(|(p, _)| p)
        .expect("url path");
    let scratch_dsn = match query {
        Some(q) => format!("{prefix}/{dbname}?{q}"),
        None => format!("{prefix}/{dbname}"),
    };

    // Hold the migration advisory lock on a separate connection so
    // run_with_config_and_cancel acquires the role process lease and blocks
    // inside Store::migrate().
    let locker = Store::new(&scratch_dsn, 1, 1, Duration::from_secs(60))
        .await
        .expect("open locker store");
    let locker_conn = locker.pool().get().await.unwrap();
    let locked: bool = locker_conn
        .query_one(
            "SELECT pg_catalog.pg_try_advisory_lock($1)",
            &[&MIGRATION_ADVISORY_LOCK_ID],
        )
        .await
        .unwrap()
        .get(0);
    assert!(locked, "failed to hold migration advisory lock for test");

    let mut cfg = Config::default();
    cfg.dev_mode = true;
    cfg.database_url = scratch_dsn.clone();

    let (cancel_tx, cancel_rx) = watch::channel(false);
    let handle = tokio::spawn(async move {
        run_with_config_and_cancel(&cfg, Duration::from_secs(60), cancel_rx).await
    });

    // Wait until the migrating task holds the role process lease. Only look at
    // pg_locks: a probe that takes the lease makes the task fail with "busy".
    let watcher = admin.pool().get().await.unwrap();
    let mut lease_observed = false;
    for _ in 0..400 {
        lease_observed = watcher
            .query_one(
                "SELECT EXISTS (
                    SELECT 1 FROM pg_catalog.pg_locks l
                    JOIN pg_catalog.pg_database d ON d.oid = l.database
                    WHERE l.locktype = 'advisory' AND l.granted AND d.datname = $1
                      AND l.objsubid = 1
                      AND (l.classid::bigint << 32) | l.objid::bigint = $2)",
                &[&dbname, &ROLE_PROCESS_LOCK_ID],
            )
            .await
            .expect("read pg_locks")
            .get(0);
        if lease_observed || handle.is_finished() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    drop(watcher);
    if !lease_observed && handle.is_finished() {
        panic!(
            "migrate task ended before it held the role process lease: {:?}",
            handle.await
        );
    }
    assert!(
        lease_observed,
        "migrate task never acquired role process lease"
    );

    // Signal cancellation and confirm migrate exits cleanly and releases the lease.
    cancel_tx.send(true).unwrap();
    let res = handle.await.expect("join migrate task");
    let err = res.expect_err("cancelled migrate should return error");
    assert!(
        err.contains("context canceled"),
        "expected cancellation error, got: {err}"
    );

    let reacquired = acquire_role_process_lease(&scratch_dsn)
        .await
        .expect("lease must be released after cancellation");
    reacquired.close().await.expect("close reacquired lease");

    let _ = locker_conn
        .query_one(
            "SELECT pg_catalog.pg_advisory_unlock($1)",
            &[&MIGRATION_ADVISORY_LOCK_ID],
        )
        .await;
    drop(locker_conn);
    locker.close();

    let _ = admin
        .pool()
        .get()
        .await
        .unwrap()
        .batch_execute(&format!(
            "DROP DATABASE IF EXISTS {} WITH (FORCE)",
            quote_identifier(&dbname)
        ))
        .await;
    admin.close();
}
