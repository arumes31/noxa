mod common;

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

use common::{
    TempDir, apply_test, context_for, encode_envelope, open_test, read_test, test_ns, trusted,
};
use noxa_e2ee_durable::{
    ACCOUNT, Error, INBOX, MAX_FANOUT, Namespace, OBLIGATION, OTKObligation, OUTBOX,
    OutboundRecord, ReceiveCandidate, Ref, SESSION, SendCandidate, Store, TRUST,
    identity_protection, lock_for_destroy, open_shared, probe_unlocked,
};
use noxa_e2ee_ratchet::{Binding, Engine, OP_INBOUND, OP_NEW_ACCOUNT, OP_OUTBOUND, Request};
use redb::{Database, TableDefinition};

const KEY_TABLE: TableDefinition<'static, &'static [u8], &'static [u8]> =
    TableDefinition::new("key-v1");
const DATA_TABLE: TableDefinition<'static, &'static [u8], &'static [u8]> =
    TableDefinition::new("protected-v1");
const UNEXPECTED_TABLE: TableDefinition<'static, &'static [u8], &'static [u8]> =
    TableDefinition::new("unexpected");

#[test]
fn test_real_core_atomic_fanout_receive() {
    let dir_a = TempDir::new("fanout-a");
    let dir_b = TempDir::new("fanout-b");
    let a = open_test(dir_a.path());
    let b = open_test(dir_b.path());
    trusted(&a, "bob");
    trusted(&b, "alice");
    let core = Engine::new();

    let mut req_a = Request::new(OP_NEW_ACCOUNT, a.core_key().unwrap());
    req_a.count = 1;
    let alice = apply_test(&core, &req_a);

    let mut req_b = Request::new(OP_NEW_ACCOUNT, b.core_key().unwrap());
    req_b.count = 1;
    let bob = apply_test(&core, &req_b);

    for (s, r) in [(&a, &alice), (&b, &bob)] {
        let snap = read_test(s, &[Ref::new(ACCOUNT, "local")]);
        let id = &r.bundle.as_ref().unwrap().one_time_keys[0].id;
        let mut otks = BTreeMap::new();
        otks.insert(
            id.clone(),
            OTKObligation {
                publication_id: "pub1".to_owned(),
                expires_at: 1,
                ..OTKObligation::default()
            },
        );
        s.commit_publication(
            &snap,
            "pub1",
            r.account.as_bytes(),
            b"exact signed publication",
            &otks,
        )
        .expect("commit pub");
    }

    let binding = Binding {
        server: test_ns().server,
        conversation: "alice:bob".to_owned(),
        sender: "alice".to_owned(),
        sender_device: "a".to_owned(),
        recipient: "bob".to_owned(),
        recipient_device: "b".to_owned(),
        message_id: "first".to_owned(),
        purpose: "message".to_owned(),
    };
    let bob_bundle = bob.bundle.as_ref().unwrap();
    let alice_bundle = alice.bundle.as_ref().unwrap();

    let mut out_req = Request::new(OP_OUTBOUND, a.core_key().unwrap());
    out_req.account = alice.account.clone();
    out_req.peer_identity = bob_bundle.identity.clone();
    out_req.one_time_key = bob_bundle.one_time_keys[0].key.clone();
    out_req.binding = Some(binding.clone());
    out_req.plaintext = "readable original".to_owned();
    let sent = apply_test(&core, &out_req);
    let sent_env = encode_envelope(sent.envelope.as_ref().unwrap());

    let snap = read_test(&a, &[Ref::new(TRUST, "bob"), Ref::new(SESSION, "bob")]);
    let out = a
        .commit_send(
            &snap,
            "first",
            &[SendCandidate {
                session_id: "bob".to_owned(),
                trust_id: "bob".to_owned(),
                state: sent.session.as_bytes().to_vec(),
                envelope: sent_env.clone(),
                context: context_for("bob"),
                ..SendCandidate::default()
            }],
            b"readable original",
        )
        .expect("commit send");
    assert!(!out.reused);

    // Real authenticated incoming candidate consumes account/prekey only in commit.
    let mut in_req = Request::new(OP_INBOUND, b.core_key().unwrap());
    in_req.account = bob.account.clone();
    in_req.peer_identity = alice_bundle.identity.clone();
    in_req.binding = Some(binding.clone());
    in_req.envelope = sent.envelope.clone();
    let received_core = apply_test(&core, &in_req);
    let key_id = bob_bundle.one_time_keys[0].id.clone();
    let receive_snap = read_test(
        &b,
        &[
            Ref::new(TRUST, "alice"),
            Ref::new(SESSION, "alice"),
            Ref::new(ACCOUNT, "local"),
            Ref::new(OBLIGATION, &key_id),
        ],
    );
    let mut receive = ReceiveCandidate {
        account_id: String::new(),
        session_id: "alice".to_owned(),
        trust_id: "alice".to_owned(),
        session: received_core.session.as_bytes().to_vec(),
        account: received_core.account.as_bytes().to_vec(),
        archive: received_core.plaintext.as_bytes().to_vec(),
        envelope: sent_env.clone(),
        consumed_otk: key_id.clone(),
        context: context_for("alice"),
    };
    let archive = b
        .commit_receive(&receive_snap, "first", &receive)
        .expect("commit receive");
    assert_eq!(archive, b"readable original");

    receive.archive = b"changed untrusted caller text".to_vec();
    let archive = b
        .commit_receive(&receive_snap, "first", &receive)
        .expect("duplicate receive");
    assert_eq!(archive, b"readable original");

    let after = read_test(
        &b,
        &[
            Ref::new(ACCOUNT, "local"),
            Ref::new(SESSION, "alice"),
            Ref::new(INBOX, "first"),
            Ref::new(OBLIGATION, &key_id),
        ],
    );
    assert_eq!(after.records[&Ref::new(ACCOUNT, "local")].revision, 2);
    assert_eq!(after.records[&Ref::new(SESSION, "alice")].revision, 1);

    let mut replay_req = Request::new(OP_INBOUND, b.core_key().unwrap());
    replay_req.account =
        String::from_utf8(after.records[&Ref::new(ACCOUNT, "local")].data.clone()).unwrap();
    replay_req.peer_identity = alice_bundle.identity.clone();
    replay_req.binding = Some(binding);
    replay_req.envelope = sent.envelope.clone();
    assert!(core.apply(&replay_req).is_err(), "consumed OTK reusable");

    let mut bad_env = sent.envelope.clone().unwrap();
    bad_env.binding.message_id = "tampered".to_owned();
    let before = after.records[&Ref::new(SESSION, "alice")].revision;
    let mut bad_req = Request::new(OP_INBOUND, b.core_key().unwrap());
    bad_req.account = bob.account.clone();
    bad_req.peer_identity = alice_bundle.identity.clone();
    bad_req.binding = Some(bad_env.binding.clone());
    bad_req.envelope = Some(bad_env);
    assert!(core.apply(&bad_req).is_err(), "bad auth accepted");
    assert_eq!(
        read_test(&b, &[Ref::new(SESSION, "alice")]).records[&Ref::new(SESSION, "alice")].revision,
        before
    );

    // Ten-device fanout is all-or-none even if the last peer is revoked.
    let mut refs = Vec::new();
    let mut packets = Vec::new();
    for i in 0..10 {
        let id = format!("device-{i}");
        trusted(&a, &id);
        refs.push(Ref::new(TRUST, &id));
        refs.push(Ref::new(SESSION, &id));
        packets.push(SendCandidate {
            session_id: id.clone(),
            trust_id: id.clone(),
            state: sent.session.as_bytes().to_vec(),
            envelope: sent_env.clone(),
            context: context_for(&id),
            ..SendCandidate::default()
        });
    }
    let fan = read_test(&a, &refs);
    let rev = read_test(&a, &[Ref::new(TRUST, "device-9")]);
    a.set_trust(&rev, "device-9", b"revoked", true)
        .expect("revoke");
    assert_eq!(
        a.commit_send(&fan, "fanout", &packets, b"group archive"),
        Err(Error::Conflict)
    );
    let mut check_refs = refs.clone();
    check_refs.push(Ref::new(OUTBOX, "fanout"));
    let current = read_test(&a, &check_refs);
    for p in &packets {
        assert_eq!(
            current.records[&Ref::new(SESSION, &p.session_id)].revision,
            0
        );
    }

    // Fresh roster with all ten trusted devices commits together.
    packets.truncate(9);
    packets.push(SendCandidate {
        session_id: "device-10".to_owned(),
        trust_id: "device-10".to_owned(),
        state: sent.session.as_bytes().to_vec(),
        envelope: sent_env,
        context: context_for("device-10"),
        ..SendCandidate::default()
    });
    trusted(&a, "device-10");
    refs.truncate(18);
    refs.push(Ref::new(TRUST, "device-10"));
    refs.push(Ref::new(SESSION, "device-10"));
    let fan = read_test(&a, &refs);
    a.commit_send(&fan, "fanout", &packets, b"group archive")
        .expect("commit 10-device fanout");
    let ack = read_test(&a, &[Ref::new(OUTBOX, "fanout")]);
    a.ack(&ack, "fanout").expect("ack");
    assert_eq!(
        read_test(&a, &[Ref::new(SESSION, "device-0")]).records[&Ref::new(SESSION, "device-0")]
            .revision,
        1
    );
}

#[test]
fn test_corruption_and_backend_capacity_failure() {
    let dir = TempDir::new("corrupt-capacity");
    let s = open_test(dir.path());
    trusted(&s, "bob");
    let snap = read_test(&s, &[Ref::new(TRUST, "bob"), Ref::new(SESSION, "bob")]);

    // Simulated backend allocation failure after candidate writes, before DB commit.
    s.set_max_db_size_for_test(32768);
    let res = s.commit_send(
        &snap,
        "too-large",
        &[SendCandidate {
            session_id: "bob".to_owned(),
            trust_id: "bob".to_owned(),
            state: vec![11u8; 1 << 20],
            envelope: b"exact cipher".to_vec(),
            context: context_for("bob"),
            ..SendCandidate::default()
        }],
        b"archive",
    );
    assert!(res.is_err(), "backend allocation unexpectedly succeeded");
    // redb reports PreviousIo on close() after a backend I/O error while still
    // releasing the file handle and locks; reopen from disk to verify rollback.
    let _ = s.close();

    // Reopen and verify zero partial state was committed.
    let s = open_test(dir.path());
    let got = read_test(
        &s,
        &[Ref::new(SESSION, "bob"), Ref::new(OUTBOX, "too-large")],
    );
    for v in got.records.values() {
        assert_eq!(v.revision, 0, "failed commit published partial state");
    }

    s.corrupt_record_for_test(&Ref::new(TRUST, "bob"))
        .expect("corrupt record");
    assert_eq!(s.read(&[Ref::new(TRUST, "bob")]), Err(Error::Corrupt));

    let file = s.path().to_path_buf();
    s.close().expect("close");

    let raw = fs::read(&file).expect("read db bytes");
    assert!(
        !raw.windows(b"independently verified peer".len())
            .any(|w| w == b"independently verified peer"),
        "plaintext on disk"
    );

    // Key corruption is fatal and never overwritten with a newly generated key.
    let db = Database::open(&file).expect("open raw redb");
    let tx = db.begin_write().expect("begin write");
    {
        let mut kt = tx.open_table(KEY_TABLE).expect("open key table");
        kt.insert(b"master".as_slice(), b"broken".as_slice())
            .expect("corrupt master");
    }
    tx.commit().expect("commit corrupt master");
    db.close().expect("close raw redb");

    assert_eq!(
        Store::open(
            dir.path(),
            test_ns(),
            identity_protection(&[7u8; 32]),
            Duration::ZERO,
        )
        .unwrap_err(),
        Error::Corrupt
    );
}

#[test]
fn test_private_otk_obligations_never_expire() {
    let dir = TempDir::new("otk-never-expire");
    let s = open_test(dir.path());
    let mut otks = BTreeMap::new();
    for i in 0..100 {
        otks.insert(
            i.to_string(),
            OTKObligation {
                publication_id: "pub".to_owned(),
                expires_at: 1,
                ..OTKObligation::default()
            },
        );
    }
    let snap = read_test(&s, &[Ref::new(ACCOUNT, "local")]);
    s.commit_publication(
        &snap,
        "pub",
        b"account with private keys",
        b"signed pub",
        &otks,
    )
    .expect("commit 100 otks");

    let snap = read_test(&s, &[Ref::new(ACCOUNT, "local")]);
    let mut extra = BTreeMap::new();
    extra.insert(
        "new".to_owned(),
        OTKObligation {
            publication_id: "next".to_owned(),
            expires_at: 1,
            ..OTKObligation::default()
        },
    );
    assert_eq!(
        s.commit_publication(&snap, "next", b"next account", b"signed next", &extra),
        Err(Error::Exhausted)
    );
    assert!(
        !read_test(&s, &[Ref::new(OBLIGATION, "0")]).records[&Ref::new(OBLIGATION, "0")]
            .data
            .is_empty()
    );
}

/// Real OS subprocess helper (mirroring Go's `TestStoreSubprocess`).
#[test]
fn test_store_subprocess() {
    let Ok(mode) = std::env::var("NOXA_STORE_HELPER") else {
        return;
    };
    let dir = PathBuf::from(std::env::var("NOXA_STORE_DIR").expect("NOXA_STORE_DIR"));
    let mut protection = identity_protection(&[7u8; 32]);
    if mode == "initialize" {
        let ready_dir = dir.clone();
        protection = protection.with_seal(move |_| {
            fs::write(ready_dir.join("ready"), b"before first commit").expect("write ready");
            loop {
                thread::sleep(Duration::from_secs(3600));
            }
        });
    }
    let res = Store::open(&dir, test_ns(), protection, Duration::from_millis(100));
    if mode == "lock" {
        assert_eq!(res.unwrap_err(), Error::InUse);
        return;
    }
    let s = res.expect("open in subprocess");
    let snap = read_test(&s, &[Ref::new(TRUST, "bob"), Ref::new(SESSION, "bob")]);
    if mode == "before" {
        let ready_path = dir.join("ready");
        s.stage_uncommitted_for_test(
            &[
                (Ref::new(SESSION, "bob"), b"uncommitted state".to_vec()),
                (
                    Ref::new(OUTBOX, "crash"),
                    b"uncommitted ciphertext".to_vec(),
                ),
            ],
            move || {
                fs::write(&ready_path, b"ready").expect("write ready");
                loop {
                    thread::sleep(Duration::from_secs(3600));
                }
            },
        )
        .expect("stage");
    } else {
        s.commit_send(
            &snap,
            "crash",
            &[SendCandidate {
                session_id: "bob".to_owned(),
                trust_id: "bob".to_owned(),
                state: b"committed state".to_vec(),
                envelope: b"committed ciphertext".to_vec(),
                context: context_for("bob"),
                ..SendCandidate::default()
            }],
            b"original archive",
        )
        .expect("commit in subprocess");
        fs::write(dir.join("ready"), b"ready").expect("write ready");
        loop {
            thread::sleep(Duration::from_secs(3600));
        }
    }
}

#[test]
fn test_actual_process_lock_and_kill() {
    let exe = std::env::current_exe().expect("current_exe");
    for mode in ["initialize", "before", "after"] {
        let dir = TempDir::new(&format!("proc-kill-{mode}"));
        if mode != "initialize" {
            let s = open_test(dir.path());
            trusted(&s, "bob");
            let out = Command::new(&exe)
                .args(["--exact", "test_store_subprocess", "--nocapture"])
                .env("NOXA_STORE_HELPER", "lock")
                .env("NOXA_STORE_DIR", dir.path())
                .output()
                .expect("run lock child");
            assert!(
                out.status.success(),
                "lock child failed ({mode}): stdout={} stderr={}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            s.close().expect("close before child");
        }
        let mut child = Command::new(&exe)
            .args(["--exact", "test_store_subprocess", "--nocapture"])
            .env("NOXA_STORE_HELPER", mode)
            .env("NOXA_STORE_DIR", dir.path())
            .spawn()
            .expect("spawn child");
        let ready_path = dir.path().join("ready");
        let deadline = Instant::now() + Duration::from_secs(10);
        while !ready_path.exists() {
            if Instant::now() > deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("helper not ready for mode {mode}");
            }
            thread::sleep(Duration::from_millis(10));
        }
        child.kill().expect("kill child");
        let _ = child.wait();

        let s = open_test(dir.path());
        let got = read_test(&s, &[Ref::new(SESSION, "bob"), Ref::new(OUTBOX, "crash")]);
        for v in got.records.values() {
            if mode != "after" {
                assert_eq!(v.revision, 0, "uncommitted bytes visible in mode {mode}");
            } else {
                assert_eq!(v.revision, 1, "committed bytes lost in mode after");
            }
        }
        if mode == "after" {
            let b: OutboundRecord =
                serde_json::from_slice(&got.records[&Ref::new(OUTBOX, "crash")].data)
                    .expect("decode outbox");
            assert_eq!(b.packets[0].envelope, b"committed ciphertext");
        }
        s.close().expect("close");
    }
}

#[test]
fn test_namespace_replacement_recovery_and_bounds() {
    let dir1 = TempDir::new("ns-bounds-1");
    let dir2 = TempDir::new("ns-bounds-2");
    let s = open_test(dir1.path());
    trusted(&s, "peer");
    let other = Store::open(
        dir2.path(),
        Namespace::new("other-server", "alice", "local-device"),
        identity_protection(&[7u8; 32]),
        Duration::ZERO,
    )
    .expect("open other");

    let snap = read_test(&s, &[Ref::new(TRUST, "peer"), Ref::new(SESSION, "old")]);
    assert_eq!(
        other.set_trust(&snap, "peer", b"must not cross namespace", false),
        Err(Error::Invalid)
    );

    let mut packet = SendCandidate {
        session_id: "old".to_owned(),
        trust_id: "peer".to_owned(),
        state: b"opaque protected snapshot".to_vec(),
        envelope: b"exact cipher".to_vec(),
        context: context_for("peer"),
        ..SendCandidate::default()
    };
    let committed = s
        .commit_send(
            &snap,
            "old-send",
            std::slice::from_ref(&packet),
            b"original readable archive",
        )
        .expect("commit old-send");
    let retry = s.retry_send(snap.fence, "old-send").expect("retry");
    assert_eq!(retry.data, committed.data);
    assert!(retry.reused);

    let refs = s.pending_refs(OUTBOX, "", 1).expect("pending refs");
    assert_eq!(refs, vec![Ref::new(OUTBOX, "old-send")]);

    let snap = read_test(
        &s,
        &[
            Ref::new(TRUST, "peer"),
            Ref::new(SESSION, "old"),
            Ref::new(SESSION, "new"),
        ],
    );
    packet.session_id = "new".to_owned();
    packet.replaces = "old".to_owned();
    s.commit_send(
        &snap,
        "new-send",
        std::slice::from_ref(&packet),
        b"new readable archive",
    )
    .expect("replace session");

    let snap = read_test(&s, &[Ref::new(TRUST, "peer"), Ref::new(SESSION, "old")]);
    packet.session_id = "old".to_owned();
    packet.replaces.clear();
    assert_eq!(
        s.commit_send(
            &snap,
            "retired-send",
            std::slice::from_ref(&packet),
            b"must fail"
        ),
        Err(Error::Conflict)
    );
    // Delayed receives still update retired sessions.
    s.commit_receive(
        &snap,
        "late-receive",
        &ReceiveCandidate {
            account_id: String::new(),
            session_id: "old".to_owned(),
            trust_id: "peer".to_owned(),
            session: packet.state.clone(),
            account: Vec::new(),
            archive: b"late readable".to_vec(),
            envelope: packet.envelope.clone(),
            consumed_otk: String::new(),
            context: packet.context.clone(),
        },
    )
    .expect("late receive");

    // 160-device large-envelope bound.
    let mut refs = Vec::with_capacity(MAX_FANOUT + 1);
    let mut packets = Vec::with_capacity(MAX_FANOUT);
    for i in 0..MAX_FANOUT {
        let id = format!("group-{i}");
        refs.push(Ref::new(SESSION, &id));
        packets.push(SendCandidate {
            session_id: id,
            trust_id: "peer".to_owned(),
            state: b"protected core snapshot".to_vec(),
            envelope: vec![65u8; 90_000],
            context: context_for("peer"),
            ..SendCandidate::default()
        });
    }
    refs.push(Ref::new(TRUST, "peer"));
    let snap = read_test(&s, &refs);
    s.commit_send(&snap, "group160", &packets, &vec![66u8; 65536])
        .expect("default 160-device bound");
    packets.push(packet);
    assert_eq!(
        s.commit_send(&snap, "group161", &packets, b"archive"),
        Err(Error::Exhausted)
    );

    // Arbitrary account IDs cannot bypass current account authority.
    let snap = read_test(&s, &[Ref::new(ACCOUNT, "other")]);
    let mut otks = BTreeMap::new();
    otks.insert(
        "unused".to_owned(),
        OTKObligation {
            publication_id: "pub-other".to_owned(),
            ..OTKObligation::default()
        },
    );
    assert_eq!(
        s.commit_publication_for_account(
            &snap,
            "other",
            "pub-other",
            b"candidate",
            b"signed",
            &otks
        ),
        Err(Error::Fenced)
    );

    let old_fence = snap.fence;
    s.logout(old_fence).expect("logout");
    assert_eq!(
        s.read(&[Ref::new(ACCOUNT, "epoch-1"), Ref::new(ACCOUNT, "epoch-2")]),
        Err(Error::Fenced)
    );
}

#[test]
fn test_initialization_does_not_reset_partial_or_unknown_state() {
    for damage in [
        "unexpected bucket",
        "extra bucket",
        "missing master",
        "missing control",
        "missing payload",
        "missing key bucket",
    ] {
        let dir = TempDir::new(&format!("init-damage-{}", damage.replace(' ', "-")));
        let s = open_test(dir.path());
        let file = s.path().to_path_buf();
        s.close().expect("close");

        let db = Database::open(&file).expect("open raw redb");
        let tx = db.begin_write().expect("begin write");
        match damage {
            "extra bucket" => {
                let _t = tx.open_table(UNEXPECTED_TABLE).expect("open unexpected");
            }
            "unexpected bucket" => {
                tx.delete_table(KEY_TABLE).expect("del key");
                tx.delete_table(DATA_TABLE).expect("del data");
                let _t = tx.open_table(UNEXPECTED_TABLE).expect("open unexpected");
            }
            "missing master" => {
                let mut kt = tx.open_table(KEY_TABLE).expect("open key");
                kt.remove(b"master".as_slice()).expect("del master");
            }
            "missing control" => {
                let mut dt = tx.open_table(DATA_TABLE).expect("open data");
                dt.remove(br#"{"Kind":"control","ID":"identity"}"#.as_slice())
                    .expect("del control");
            }
            "missing payload" => {
                tx.delete_table(DATA_TABLE).expect("del data");
            }
            "missing key bucket" => {
                tx.delete_table(KEY_TABLE).expect("del key");
            }
            _ => unreachable!(),
        }
        tx.commit().expect("commit damage");
        db.close().expect("close raw");

        assert_eq!(
            Store::open(
                dir.path(),
                test_ns(),
                identity_protection(&[7u8; 32]),
                Duration::ZERO,
            )
            .unwrap_err(),
            Error::Corrupt,
            "damage case: {damage}"
        );
    }
}

#[test]
fn test_lock_for_destroy() {
    let dir = TempDir::new("destroy-lock");
    let missing = dir.path().join("missing");
    let guard = lock_for_destroy(&missing).expect("missing dir");
    guard.release();

    let ns = Namespace::new(format!("tls-sha256:{}", "c".repeat(64)), "p", "d");
    let s = Store::open(
        dir.path(),
        ns,
        identity_protection(&[4u8; 32]),
        Duration::ZERO,
    )
    .expect("open");
    assert_eq!(lock_for_destroy(dir.path()).unwrap_err(), Error::InUse);
    let mut file = s.path().to_path_buf();
    s.close().expect("close");

    let guard = lock_for_destroy(dir.path()).expect("lock for destroy");
    #[cfg(unix)]
    {
        // While held, no opener gets in and the lock survives renaming the directory.
        assert!(
            Database::open(&file).is_err(),
            "an opener got in while the destroy lock was held"
        );
        let moved = PathBuf::from(format!("{}.deleted-x", dir.path().display()));
        fs::rename(dir.path(), &moved).expect("rename dir");
        let moved_file = moved.join(file.file_name().unwrap());
        assert!(
            Database::open(&moved_file).is_err(),
            "the lock must survive the rename"
        );
        file = moved_file;
        guard.release();
        let db = Database::open(&file).expect("released lock must let openers in");
        db.close().expect("close");
        let _ = fs::remove_dir_all(&moved);
    }
    #[cfg(not(unix))]
    {
        guard.release();
        let db = Database::open(&file).expect("released lock must let openers in");
        db.close().expect("close");
    }
}

#[cfg(unix)]
#[test]
fn test_lock_for_destroy_blocks_late_namespace_and_stale_opener() {
    let p = identity_protection(&[4u8; 32]);
    let ns_a = Namespace::new(format!("tls-sha256:{}", "c".repeat(64)), "p", "d");
    let ns_b = Namespace::new(format!("tls-sha256:{}", "d".repeat(64)), "p", "d");

    let root1 = TempDir::new("destroy-late-1");
    let dir = root1.path().join("s");
    let s = Store::open(&dir, ns_a.clone(), p.clone(), Duration::ZERO).expect("open");
    s.close().expect("close");

    let guard = lock_for_destroy(&dir).expect("destroy lock");
    assert_eq!(
        Store::open(&dir, ns_b, p.clone(), Duration::from_millis(200)).unwrap_err(),
        Error::InUse
    );
    guard.release();

    let root2 = TempDir::new("destroy-late-2");
    let dir2 = root2.path().join("s");
    let s = Store::open(&dir2, ns_a.clone(), p.clone(), Duration::ZERO).expect("open");
    s.close().expect("close");
    let guard = lock_for_destroy(&dir2).expect("destroy lock 2");
    let dir2_clone = dir2.clone();
    let ns_a_clone = ns_a.clone();
    let p_clone = p.clone();
    let handle = thread::spawn(move || {
        Store::open(&dir2_clone, ns_a_clone, p_clone, Duration::from_secs(2))
    });
    thread::sleep(Duration::from_millis(100));
    let deleted = PathBuf::from(format!("{}.deleted-x", dir2.display()));
    fs::rename(&dir2, &deleted).expect("rename dir2");
    let _ = fs::remove_dir_all(&deleted);
    guard.release();
    assert!(
        handle.join().expect("thread").is_err(),
        "an opener blocked behind the destroy lock opened the deleted store"
    );

    let root3 = TempDir::new("destroy-late-3");
    let dir3 = root3.path().join("s");
    let _s = Store::open(&dir3, ns_a, p, Duration::ZERO).expect("open 3");
    assert_eq!(lock_for_destroy(&dir3).unwrap_err(), Error::InUse);
}

#[test]
fn test_truncated_store_does_not_block_probe() {
    let p = identity_protection(&[4u8; 32]);
    let ns = Namespace::new(format!("tls-sha256:{}", "c".repeat(64)), "p", "d");
    let root = TempDir::new("truncated-probe");
    let dir = root.path().join("s");
    let s = Store::open(&dir, ns, p, Duration::ZERO).expect("open");
    let db_path = s.path().to_path_buf();
    s.close().expect("close");

    let data = fs::read(&db_path).expect("read db");
    fs::write(&db_path, &data[..4096]).expect("truncate to 1 page");
    probe_unlocked(&dir).expect("probe on truncated first-page-only store");
}

#[test]
fn test_open_failure_releases_dir_lock() {
    let p = identity_protection(&[4u8; 32]);
    let wrong = identity_protection(&[5u8; 32]);
    let ns = Namespace::new(format!("tls-sha256:{}", "c".repeat(64)), "p", "d");
    let root = TempDir::new("open-fail-dir-lock");
    let dir = root.path().join("s");
    let s = Store::open(&dir, ns.clone(), p, Duration::ZERO).expect("open");
    s.close().expect("close");

    assert_eq!(
        Store::open(&dir, ns, wrong, Duration::ZERO).unwrap_err(),
        Error::Corrupt
    );
    let guard = lock_for_destroy(&dir).expect("failed open must release shared dir lock");
    guard.release();
}

#[cfg(unix)]
#[test]
fn test_shared_missing_directory_through_link() {
    let root = TempDir::new("shared-symlink");
    let actual = root.path().join("actual");
    let link = root.path().join("link");
    fs::create_dir(&actual).expect("mkdir actual");
    std::os::unix::fs::symlink(&actual, &link).expect("symlink");

    let p = identity_protection(&[7u8; 32]);
    let a = open_shared(link.join("new"), test_ns(), p.clone()).expect("open via link");
    let b = open_shared(actual.join("new"), test_ns(), p).expect("open via actual");
    assert_eq!(a.store_ptr(), b.store_ptr());
    a.close().expect("close a");
    b.close().expect("close b");
}

#[test]
fn test_probe_unlocked_detects_held_store() {
    let dir = TempDir::new("probe-held");
    probe_unlocked(dir.path().join("missing")).expect("missing dir");
    let ns = Namespace::new(format!("tls-sha256:{}", "a".repeat(64)), "p", "d");
    let s = Store::open(
        dir.path(),
        ns,
        identity_protection(&[5u8; 32]),
        Duration::ZERO,
    )
    .expect("open");
    assert_eq!(probe_unlocked(dir.path()), Err(Error::InUse));
    s.close().expect("close");
    probe_unlocked(dir.path()).expect("released store probes clean");
}

#[test]
fn test_probe_unlocked_skips_unusable_store_files() {
    let cases: [(&str, Vec<u8>); 3] = [
        ("zero-byte", Vec::new()),
        ("garbage", b"garbage-not-redb-garbage-not-redb".to_vec()),
        ("zeros8k", vec![0u8; 8192]),
    ];
    for (name, content) in cases {
        let dir = TempDir::new(&format!("probe-unusable-{name}"));
        fs::write(dir.path().join("a.db"), &content).expect("write broken db");
        probe_unlocked(dir.path())
            .unwrap_or_else(|e| panic!("unusable store file {name} blocked probe: {e}"));
    }

    // A held store next to a broken one is still detected.
    let dir = TempDir::new("probe-broken-plus-held");
    fs::write(dir.path().join("broken.db"), b"").expect("write broken");
    let ns = Namespace::new(format!("tls-sha256:{}", "b".repeat(64)), "p", "d");
    let s = Store::open(
        dir.path(),
        ns,
        identity_protection(&[6u8; 32]),
        Duration::ZERO,
    )
    .expect("open");
    assert_eq!(probe_unlocked(dir.path()), Err(Error::InUse));
    s.close().expect("close");
}
