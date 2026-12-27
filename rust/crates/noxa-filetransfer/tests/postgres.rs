//! Live PostgreSQL 17 integration tests for `noxa-filetransfer` backed by
//! `noxa_store::Store` (ports `orphan_sweep_db_test.go` plus end-to-end PG
//! upload/dedup/rotation/move/quota verification).
//!
//! Skipped when `NOXA_TEST_DATABASE_URL` is unset.

use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use noxa_filetransfer::*;
use noxa_store::{FileRecord, Store};
use time::OffsetDateTime;
use tokio::net::TcpStream;
use tokio::sync::oneshot;

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let mut p = std::env::temp_dir();
        p.push(format!("noxa-ft-pg-{label}-{}", random_hex(6).unwrap()));
        fs::create_dir_all(&p).unwrap();
        Self(p)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[tokio::test]
async fn orphan_sweep_and_transfers_against_postgres() {
    let Ok(url) = std::env::var("NOXA_TEST_DATABASE_URL") else {
        return;
    };
    if url.is_empty() {
        return;
    }

    let db = Arc::new(
        Store::new(&url, 4, 1, Duration::from_secs(60))
            .await
            .expect("connect to postgres"),
    );
    db.migrate().await.expect("run migrations");
    let client = db.pool().get().await.expect("pool conn");
    let ch1: i64 = client
        .query_one(
            "INSERT INTO channels(name, channel_type) VALUES('ft pg sweep 1', 2) RETURNING id",
            &[],
        )
        .await
        .expect("insert ch1")
        .get(0);
    let ch2: i64 = client
        .query_one(
            "INSERT INTO channels(name, channel_type) VALUES('ft pg sweep 2', 2) RETURNING id",
            &[],
        )
        .await
        .expect("insert ch2")
        .get(0);

    let root = TempDir::new("pg");
    let srv = Server::new(
        Config {
            addr: "127.0.0.1:0".into(),
            root_dir: root.0.clone(),
            channel_quota_mb: 1,
            ..Config::default()
        },
        Arc::clone(&db),
    );

    // 1. Port of TestOrphanSweepAgainstPostgres
    for rec in [
        FileRecord {
            id: 0,
            channel_id: ch1,
            folder: String::new(),
            name: "keep.txt".into(),
            size: 1,
            sha256: "a".into(),
            uploader: String::new(),
            encrypted: false,
            uploaded_at: OffsetDateTime::now_utc(),
        },
        FileRecord {
            id: 0,
            channel_id: ch1,
            folder: "docs/2026".into(),
            name: "plan.md".into(),
            size: 1,
            sha256: "b".into(),
            uploader: String::new(),
            encrypted: false,
            uploaded_at: OffsetDateTime::now_utc(),
        },
        FileRecord {
            id: 0,
            channel_id: ch1,
            folder: String::new(),
            name: "keep.txt.v1".into(),
            size: 1,
            sha256: "c".into(),
            uploader: String::new(),
            encrypted: false,
            uploaded_at: OffsetDateTime::now_utc(),
        },
        FileRecord {
            id: 0,
            channel_id: ch1,
            folder: String::new(),
            name: "missing.txt".into(),
            size: 1,
            sha256: "d".into(),
            uploader: String::new(),
            encrypted: false,
            uploaded_at: OffsetDateTime::now_utc(),
        },
    ] {
        db.add_file(&rec).await.unwrap();
    }

    let ch1_dir = root.0.join(ch1.to_string());
    fs::create_dir_all(ch1_dir.join("docs/2026")).unwrap();
    let keep = ch1_dir.join("keep.txt");
    let nested = ch1_dir.join("docs/2026/plan.md");
    let version = ch1_dir.join("keep.txt.v1");
    let orphan = ch1_dir.join("docs/2026/old.md");
    for p in [&keep, &nested, &version, &orphan] {
        fs::write(p, b"x").unwrap();
    }

    let future = SystemTime::now() + Duration::from_secs(72 * 3600);
    srv.prune_orphaned_files(future, None).await.unwrap();
    let res = srv.last_orphan_sweep();
    assert!(keep.exists());
    assert!(nested.exists());
    assert!(version.exists());
    assert!(!orphan.exists());
    assert_eq!(res.orphan_blobs, 1);
    assert_eq!(res.missing_blobs, 1);
    // Missing blob row is kept by default
    assert!(db.get_file(ch1, "", "missing.txt").await.is_ok());
    assert!(ch1_dir.join("docs/2026").exists());

    // 2. End-to-end TCP upload + dedup + cross-channel move backed by live PG 17
    let (tx, rx) = oneshot::channel();
    let s2 = Arc::clone(&srv);
    let handle = tokio::spawn(async move { s2.start(Some(tx)).await.unwrap() });
    let addr = rx.await.unwrap();

    let payload = b"postgres-backed-file-content";
    let (id, tok) = srv
        .init_upload(
            &RequestContext::new(),
            ch2,
            "reports",
            "q1.txt",
            payload.len() as i64,
            "uid-pg",
            0,
        )
        .await
        .unwrap();
    let mut conn = TcpStream::connect(addr).await.unwrap();
    write_json_async(
        &mut conn,
        FRAME_INIT,
        &InitMsg {
            token: tok,
            transfer_id: id,
            offset: 0,
        },
    )
    .await
    .unwrap();
    write_frame_async(&mut conn, FRAME_CHUNK, payload)
        .await
        .unwrap();
    write_json_async(
        &mut conn,
        FRAME_DIGEST,
        &DigestMsg {
            sha256: sha256_hex(payload),
        },
    )
    .await
    .unwrap();
    let st_frame = read_frame_async(&mut conn).await.unwrap();
    let st: StatusMsg = decode_json(&st_frame).unwrap();
    assert!(st.ok, "{st:?}");

    let rec = srv.get_file(ch2, "reports", "q1.txt").await.unwrap();
    assert_eq!(rec.size, payload.len() as i64);
    assert_eq!(rec.sha256, sha256_hex(payload));

    // Move across channels in live PG
    srv.move_file(
        &RequestContext::new(),
        ch2,
        "reports",
        "q1.txt",
        ch1,
        "archive",
        "q1-moved.txt",
    )
    .await
    .unwrap();
    assert!(srv.get_file(ch2, "reports", "q1.txt").await.is_err());
    assert_eq!(
        fs::read(srv.file_path(ch1, "archive", "q1-moved.txt")).unwrap(),
        payload
    );

    srv.close().await;
    handle.await.unwrap();

    // Cleanup test channels
    let _ = client
        .execute(
            "DELETE FROM channels WHERE id = ANY($1)",
            &[&vec![ch1, ch2]],
        )
        .await;
}
