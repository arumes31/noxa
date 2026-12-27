//! Live PostgreSQL integration tests for `noxa-cmd-role-setup`.
//!
//! Skipped unless `NOXA_TEST_DATABASE_URL` is set in the environment.

use std::collections::BTreeMap;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use noxa_cmd_role_setup::run_with_cancel;
use noxa_store::{RoleSetupReport, Store, acquire_role_process_lease, quote_identifier};
use sha2::{Digest, Sha256};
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

async fn database_digests(store: &Store) -> BTreeMap<String, [u8; 32]> {
    let client = store.pool().get().await.unwrap();
    let rows = client
        .query(
            "SELECT tablename FROM pg_tables WHERE schemaname = 'public' ORDER BY tablename",
            &[],
        )
        .await
        .unwrap();
    let mut digests = BTreeMap::new();
    for row in rows {
        let table: String = row.get(0);
        let q = format!(
            "SELECT COALESCE(jsonb_agg(to_jsonb(t) ORDER BY to_jsonb(t)::text), '[]'::jsonb)::text \
             FROM {} t",
            quote_identifier(&table)
        );
        let contents: String = client.query_one(&q, &[]).await.unwrap().get(0);
        let sum: [u8; 32] = Sha256::digest(contents.as_bytes()).into();
        digests.insert(table, sum);
    }
    digests
}

#[tokio::test]
async fn inspection_against_readonly_postgres_and_no_secret_leak() {
    let Some(base) = test_base_dsn() else {
        eprintln!("NOXA_TEST_DATABASE_URL not set; skipping live postgres test");
        return;
    };
    let (admin, dbname, dsn) = create_scratch_db(&base, "noxa_rs_setup_ro").await;
    let store = Store::new(&dsn, 3, 1, Duration::from_secs(60))
        .await
        .unwrap();
    store.ensure_fresh_install().await.unwrap();
    store.migrate().await.unwrap();

    {
        let c = store.pool().get().await.unwrap();
        c.batch_execute(
            "INSERT INTO users(unique_id, nickname, password_hash, public_key) \
                 VALUES('owner-uid', 'Owner', 'secret-password', 'secret-key'); \
             INSERT INTO channels(name, channel_type) VALUES('Private', 2); \
             INSERT INTO chat_messages(scope, from_unique_id, body_enc, key_id) \
                 VALUES(0, 'owner-uid', 'secret-ciphertext', 1); \
             INSERT INTO chat_scope_keys(scope_id, key_id, wrapped_key) \
                 VALUES(0, 1, convert_to('secret-wrapped-key', 'UTF8')); \
             INSERT INTO audit_log(action, detail) VALUES('fixture', 'secret-audit-detail');",
        )
        .await
        .unwrap();
    }

    let before = database_digests(&store).await;

    let mut ro_url = Url::parse(&dsn).unwrap();
    let next_query = match ro_url.query() {
        Some(existing) if !existing.is_empty() => {
            format!("{existing}&options=-c%20default_transaction_read_only%3Don")
        }
        _ => "options=-c%20default_transaction_read_only%3Don".to_owned(),
    };
    ro_url.set_query(Some(&next_query));
    let ro_dsn: String = ro_url.into();

    let (_tx, rx) = watch::channel(false);
    let args = vec!["-owner-uid".to_owned(), "owner-uid".to_owned()];
    let mut out = Vec::new();
    let mut diag = Vec::new();
    let code = run_with_cancel(
        &args,
        |k| {
            if k == "NOXA_DATABASE_URL" {
                ro_dsn.clone()
            } else {
                String::new()
            }
        },
        &mut out,
        &mut diag,
        rx,
    )
    .await;

    let out_str = String::from_utf8(out).unwrap();
    let diag_str = String::from_utf8(diag).unwrap();
    assert_eq!(code, 0, "inspection failed: {diag_str}");
    assert!(!format!("{out_str}{diag_str}").contains("secret-"));

    let report: RoleSetupReport = serde_json::from_str(&out_str).unwrap();
    assert_eq!(report.state, "unprepared");
    assert!(report.owner.password_configured);
    assert!(report.owner.identity_key_configured);
    assert_eq!(report.counts.get("users"), Some(&1));
    assert_eq!(before, database_digests(&store).await);

    store.close();
    drop_scratch_db(&admin, &dbname).await;
}

#[tokio::test]
async fn inspection_does_not_initialize_empty_database() {
    let Some(base) = test_base_dsn() else {
        return;
    };
    let (admin, dbname, dsn) = create_scratch_db(&base, "noxa_rs_setup_empty").await;
    let store = Store::new(&dsn, 2, 1, Duration::from_secs(60))
        .await
        .unwrap();

    let (_tx, rx) = watch::channel(false);
    let args = vec!["-owner-uid".to_owned(), "owner-uid".to_owned()];
    let mut out = Vec::new();
    let mut diag = Vec::new();
    let code = run_with_cancel(
        &args,
        |k| {
            if k == "NOXA_DATABASE_URL" {
                dsn.clone()
            } else {
                String::new()
            }
        },
        &mut out,
        &mut diag,
        rx,
    )
    .await;

    let diag_str = String::from_utf8(diag).unwrap();
    assert_eq!(code, 1);
    assert!(out.is_empty());
    assert!(diag_str.contains("fresh PostgreSQL database"), "{diag_str}");
    assert!(database_digests(&store).await.is_empty());

    store.close();
    drop_scratch_db(&admin, &dbname).await;
}

#[tokio::test]
async fn end_to_end_activation_rotates_keys_refuses_repeat_and_respects_lease() {
    let Some(base) = test_base_dsn() else {
        return;
    };
    let (admin, dbname, dsn) = create_scratch_db(&base, "noxa_rs_setup_act").await;
    let store = Store::new(&dsn, 3, 1, Duration::from_secs(60))
        .await
        .unwrap();
    store.ensure_fresh_install().await.unwrap();
    store.migrate().await.unwrap();

    {
        let c = store.pool().get().await.unwrap();
        c.batch_execute(
            "INSERT INTO users(unique_id, nickname, password_hash, public_key) \
                 VALUES('owner-act', 'Owner', 'hash', 'key'); \
             INSERT INTO channels(name, channel_type) VALUES('Lobby', 2);",
        )
        .await
        .unwrap();
    }

    let tmp_dir = std::env::temp_dir().join(format!("noxa-rs-role-setup-{}", unique_suffix()));
    let key_file = tmp_dir.join("chat_master.key");
    let key_file_str = key_file.to_string_lossy().into_owned();

    // While another process holds the lease, activation fails with busy diagnostic.
    let lease = acquire_role_process_lease(&dsn).await.unwrap();
    let (_tx, rx) = watch::channel(false);
    let args: Vec<String> = [
        "-owner-uid",
        "owner-act",
        "-activate",
        "-confirm",
        "ACTIVATE-ROLES-V1",
        "-chat-master-key-file",
        &key_file_str,
    ]
    .into_iter()
    .map(String::from)
    .collect();
    let mut out = Vec::new();
    let mut diag = Vec::new();
    let busy_code = run_with_cancel(
        &args,
        |k| {
            if k == "NOXA_DATABASE_URL" {
                dsn.clone()
            } else {
                String::new()
            }
        },
        &mut out,
        &mut diag,
        rx.clone(),
    )
    .await;
    assert_eq!(busy_code, 1);
    assert!(
        String::from_utf8(diag)
            .unwrap()
            .contains("stop it before activation")
    );
    lease.close().await.unwrap();

    // Now activation succeeds, creates KEK ring, rotates global + Lobby scope keys.
    let mut out = Vec::new();
    let mut diag = Vec::new();
    let code = run_with_cancel(
        &args,
        |k| {
            if k == "NOXA_DATABASE_URL" {
                dsn.clone()
            } else {
                String::new()
            }
        },
        &mut out,
        &mut diag,
        rx.clone(),
    )
    .await;
    let out_str = String::from_utf8(out).unwrap();
    let diag_str = String::from_utf8(diag).unwrap();
    assert_eq!(code, 0, "activation failed: {diag_str}");
    assert!(diag_str.is_empty());
    let report: RoleSetupReport = serde_json::from_str(&out_str).unwrap();
    assert_eq!(report.state, "active");
    assert!(report.active);
    assert!(report.configured);
    assert_eq!(store.count_scope_keys().await.unwrap(), 2);

    // Repeat activation is refused.
    let mut out = Vec::new();
    let mut diag = Vec::new();
    let repeat_code = run_with_cancel(
        &args,
        |k| {
            if k == "NOXA_DATABASE_URL" {
                dsn.clone()
            } else {
                String::new()
            }
        },
        &mut out,
        &mut diag,
        rx,
    )
    .await;
    assert_eq!(repeat_code, 1);
    assert!(
        String::from_utf8(diag)
            .unwrap()
            .contains("already active; repeated activation is refused")
    );

    let _ = std::fs::remove_dir_all(&tmp_dir);
    store.close();
    drop_scratch_db(&admin, &dbname).await;
}
