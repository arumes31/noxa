//! Live PostgreSQL integration tests for `noxa-cmd-adduser`.
//!
//! Skipped unless `NOXA_TEST_DATABASE_URL` is set in the environment.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use noxa_cmd_adduser::{DEFAULT_MIGRATION_TIMEOUT, RunError, run_with_cancel};
use noxa_store::{Store, quote_identifier};
use tokio::sync::watch;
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
async fn provision_normal_bot_integration_scoped_and_duplicate_users() {
    let Some(base) = test_base_dsn() else {
        eprintln!("NOXA_TEST_DATABASE_URL not set; skipping live postgres test");
        return;
    };
    let (admin, dbname, dsn) = create_scratch_db(&base, "noxa_rs_adduser").await;
    let (_tx, rx) = watch::channel(false);

    // 1. Provision normal user (also bootstraps fresh install + migrations).
    let mut out = Vec::new();
    let uid1 = run_with_cancel(
        "alice-provision",
        "integration-password-1",
        false,
        false,
        None,
        &dsn,
        DEFAULT_MIGRATION_TIMEOUT,
        |_| String::new(),
        &mut out,
        rx.clone(),
    )
    .await
    .expect("register normal user");
    let out_str = String::from_utf8(out).unwrap();
    assert!(out_str.contains("registered user \"alice-provision\""));
    assert!(out_str.contains(&format!("unique_id: {uid1}")));
    assert!(out_str.contains("bot: false\nintegration: false"));

    // 2. Duplicate nickname returns RunError::UserExists without mutating flags.
    let mut out = Vec::new();
    let dup = run_with_cancel(
        "alice-provision",
        "different-password-2",
        true,
        true,
        None,
        &dsn,
        DEFAULT_MIGRATION_TIMEOUT,
        |_| String::new(),
        &mut out,
        rx.clone(),
    )
    .await;
    assert_eq!(dup, Err(RunError::UserExists));
    assert!(out.is_empty());

    // 3. Provision scoped bot+integration user.
    let scopes = vec!["events:read".to_owned(), "messages:manage".to_owned()];
    let mut out = Vec::new();
    let uid2 = run_with_cancel(
        "bot-scoped",
        "integration-password-3",
        true,
        true,
        Some(&scopes),
        &dsn,
        DEFAULT_MIGRATION_TIMEOUT,
        |_| String::new(),
        &mut out,
        rx.clone(),
    )
    .await
    .expect("register scoped bot integration");
    assert!(!uid2.is_empty());

    // 4. Short password (<12 bytes) is rejected cleanly.
    let mut out = Vec::new();
    let short_err = run_with_cancel(
        "short-pw-user",
        "short",
        false,
        false,
        None,
        &dsn,
        DEFAULT_MIGRATION_TIMEOUT,
        |_| String::new(),
        &mut out,
        rx,
    )
    .await
    .unwrap_err();
    assert!(short_err.to_string().contains("at least 12 bytes"));

    // Inspect stored rows directly in Postgres.
    let store = Store::new(&dsn, 2, 1, Duration::from_secs(60))
        .await
        .unwrap();
    let client = store.pool().get().await.unwrap();

    let r1 = client
        .query_one(
            "SELECT unique_id, password_hash, public_key, is_bot, integration_enabled, \
                    integration_scopes \
             FROM users WHERE nickname = 'alice-provision'",
            &[],
        )
        .await
        .unwrap();
    let db_uid1: String = r1.get(0);
    let db_hash1: String = r1.get(1);
    let db_pem1: String = r1.get(2);
    let db_bot1: bool = r1.get(3);
    let db_int1: bool = r1.get(4);
    let db_scopes1: Option<Vec<String>> = r1.get(5);
    assert_eq!(db_uid1, uid1);
    assert!(db_hash1.starts_with("argon2id$v=19$m=65536,t=3,p=4$"));
    assert!(db_pem1.starts_with("-----BEGIN PUBLIC KEY-----\n"));
    assert!(!db_bot1);
    assert!(!db_int1);
    assert_eq!(db_scopes1, None);

    let r2 = client
        .query_one(
            "SELECT is_bot, integration_enabled, integration_scopes \
             FROM users WHERE nickname = 'bot-scoped'",
            &[],
        )
        .await
        .unwrap();
    assert!(r2.get::<_, bool>(0));
    assert!(r2.get::<_, bool>(1));
    assert_eq!(
        r2.get::<_, Option<Vec<String>>>(2),
        Some(vec!["events:read".to_owned(), "messages:manage".to_owned()])
    );

    store.close();
    drop_scratch_db(&admin, &dbname).await;
}
