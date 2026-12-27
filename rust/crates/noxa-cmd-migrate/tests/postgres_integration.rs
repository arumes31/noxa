//! Live PostgreSQL integration test for `noxa-cmd-migrate` (port of
//! `cmd/migrate/integration_test.go`).
//!
//! Skipped unless `NOXA_TEST_DATABASE_URL` is set in the environment.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use noxa_cmd_migrate::run_with_config;
use noxa_config::Config;
use noxa_store::{Store, acquire_role_process_lease, quote_identifier};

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
