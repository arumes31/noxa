//! White-box unit tests that exercise internal test hooks (`*_for_test`) and
//! private modules (`BoundedFileBackend`, `json_wire`) without exposing any
//! test-only methods in the public production API.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use ed25519_dalek::SigningKey;
use noxa_admission::{
    Copy as AdmissionCopy, Manifest, Receipt, Roster, Target, VERSION as ADMISSION_VERSION,
    digest as admission_digest, expected_binding, freeze,
};
use noxa_e2ee_ratchet::{
    Binding as RatchetBinding, Engine, Envelope as RatchetEnvelope, OP_NEW_ACCOUNT,
    OP_RETIRE_PRE_KEY, Request, Response, VERSION as RATCHET_VERSION,
};
use noxa_olmdir::{
    Bundle, Key, PROTOCOL, RESET_VERSION, Reset, ResetReceipt, VERSION as OLMDIR_VERSION,
    publication_digest,
};
use redb::{BackendError, Database, StorageBackend, TableDefinition};
use serde_json::value::RawValue;

use crate::backend::BoundedFileBackend;
use crate::{
    ACCOUNT, AttemptDescriptor, DEVICE_PAIR_SCOPE, Error, KeyClosure, LOGICAL, Namespace,
    OBLIGATION, OTKObligation, OUTBOX, OutboundRecord, PUBLICATION, Protection, ReceiveCandidate,
    Ref, RetiredMark, SESSION, SendCandidate, SessionClaim, SessionContext, SessionState, Snapshot,
    Store, TRANSITION, TRUST, attempt_id, encode_key_closure, encode_reset, identity_protection,
};

const KEY_TABLE: TableDefinition<'static, &'static [u8], &'static [u8]> =
    TableDefinition::new("key-v1");

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(prefix: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let path = std::env::temp_dir().join(format!("noxa-durable-wb-{prefix}-{pid}-{id}"));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn test_ns() -> Namespace {
    Namespace::new("authenticated-server", "alice", "local-device")
}

fn test_protection(byte: u8) -> Protection {
    identity_protection(&[byte; 32])
}

fn open_test(dir: &Path) -> Store {
    Store::open(
        dir,
        test_ns(),
        test_protection(7),
        Duration::from_millis(100),
    )
    .expect("open test store")
}

fn read_test(s: &Store, refs: &[Ref]) -> Snapshot {
    s.read(refs).expect("read snapshot")
}

fn trusted(s: &Store, id: &str) {
    let snap = read_test(s, &[Ref::new(TRUST, id)]);
    s.set_trust(&snap, id, b"independently verified peer", false)
        .expect("set trust");
}

fn apply_test(core: &Engine, req: &Request) -> Response {
    core.apply(req).expect("ratchet apply")
}

fn context_for(peer: &str) -> SessionContext {
    SessionContext {
        local_account_id: "local".to_owned(),
        local_epoch: 1,
        peer_epoch: 1,
        peer_principal: peer.to_owned(),
        peer_device: format!("{peer}-device"),
        peer_identity: format!("{peer}-olm"),
        scope: DEVICE_PAIR_SCOPE.to_owned(),
        protocol: "noxa-olm-v1".to_owned(),
    }
}

fn gen_ed25519_key(seed_byte: u8) -> [u8; 64] {
    let seed = [seed_byte; 32];
    let sk = SigningKey::from_bytes(&seed);
    let pk = sk.verifying_key().to_bytes();
    let mut out = [0u8; 64];
    out[..32].copy_from_slice(&seed);
    out[32..].copy_from_slice(&pk);
    out
}

fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_secs() as i64
}

fn to_ratchet_binding(b: noxa_admission::Binding) -> RatchetBinding {
    RatchetBinding {
        server: b.server,
        conversation: b.conversation,
        sender: b.sender,
        sender_device: b.sender_device,
        recipient: b.recipient,
        recipient_device: b.recipient_device,
        message_id: b.message_id,
        purpose: b.purpose,
    }
}

fn make_env(m: &Manifest, target: &Target, session_id: &str, msg_json: &str) -> Vec<u8> {
    let env = RatchetEnvelope {
        version: RATCHET_VERSION.to_owned(),
        session_id: session_id.to_owned(),
        binding: to_ratchet_binding(expected_binding(m, target)),
        message: RawValue::from_string(msg_json.to_owned()).expect("valid raw json"),
    };
    serde_json::to_vec(&env).expect("marshal envelope")
}

#[test]
fn test_abandoned_recovery_releases_only_candidate_obligations() {
    let ns = Namespace::new(format!("tls-sha256:{}", "c".repeat(64)), "alice", "device");
    let dir = TempDir::new("abandon-recovery");
    let s = Store::open(
        dir.path(),
        ns.clone(),
        identity_protection(&[8u8; 32]),
        Duration::ZERO,
    )
    .expect("open");
    let core = Engine::new();
    let secret = gen_ed25519_key(3);

    let mut req = Request::new(OP_NEW_ACCOUNT, s.core_key().unwrap());
    req.count = 20;
    let old = apply_test(&core, &req);
    let old_bundle = old.bundle.as_ref().unwrap();
    let mut old_otks = BTreeMap::new();
    let mut old_refs = vec![Ref::new(ACCOUNT, "local"), Ref::new(PUBLICATION, "old")];
    for k in &old_bundle.one_time_keys {
        let id = format!("old-{}", k.id);
        old_otks.insert(
            id.clone(),
            OTKObligation {
                publication_id: "old".to_owned(),
                key_id: k.id.clone(),
                public_key: k.key.clone(),
                ..OTKObligation::default()
            },
        );
        old_refs.push(Ref::new(OBLIGATION, id));
    }
    s.commit_publication(
        &read_test(&s, &[Ref::new(ACCOUNT, "local")]),
        "old",
        old.account.as_bytes(),
        b"old publication",
        &old_otks,
    )
    .expect("commit old");
    let preserved = read_test(&s, &old_refs);
    let now = now_unix();

    for cycle in 0..9usize {
        let account_id = format!("candidate-{cycle}");
        let transition_id = format!("recovery-{cycle}");
        let fresh = apply_test(&core, &req);
        let fresh_b = fresh.bundle.as_ref().unwrap();
        let b = Bundle {
            version: OLMDIR_VERSION.to_owned(),
            protocol: PROTOCOL.to_owned(),
            server: ns.server.clone(),
            principal: ns.principal.clone(),
            device_id: ns.device.clone(),
            account_epoch: 4,
            generation: 8,
            issued_at: now,
            expires_at: now + 3600,
            identity: fresh_b.identity.clone(),
            signing: fresh_b.signing.clone(),
            one_time_keys: fresh_b
                .one_time_keys
                .iter()
                .map(|k| Key {
                    id: k.id.clone(),
                    key: k.key.clone(),
                })
                .collect(),
            signature: Vec::new(),
        }
        .sign(&secret)
        .expect("sign bundle");
        let digest = publication_digest(&b).expect("digest");
        let r = Reset {
            version: RESET_VERSION.to_owned(),
            server: ns.server.clone(),
            principal: ns.principal.clone(),
            device: ns.device.clone(),
            transition_id: transition_id.clone(),
            old_epoch: 3,
            old_identity: old_bundle.identity.clone(),
            old_signing: old_bundle.signing.clone(),
            new_epoch: 4,
            new_identity: b.identity.clone(),
            new_signing: b.signing.clone(),
            generation: 8,
            publication_digest: digest.clone(),
            reason: "restored".to_owned(),
            signature: Vec::new(),
        }
        .sign(&secret)
        .expect("sign reset");
        let mut otks = BTreeMap::new();
        let mut refs = vec![
            Ref::new(TRANSITION, &transition_id),
            Ref::new(ACCOUNT, &account_id),
        ];
        for (i, k) in b.one_time_keys.iter().enumerate() {
            let id = format!("opaque-{cycle}-{i}");
            otks.insert(
                id.clone(),
                OTKObligation {
                    account_id: account_id.clone(),
                    account_epoch: 4,
                    publication_id: transition_id.clone(),
                    key_id: k.id.clone(),
                    public_key: k.key.clone(),
                    ..OTKObligation::default()
                },
            );
            refs.push(Ref::new(OBLIGATION, id));
        }
        s.prepare_recovery_transition(
            &read_test(&s, &[]),
            &account_id,
            fresh.account.as_bytes(),
            &r,
            &b,
            &otks,
        )
        .expect("prepare recovery cycle");
        let pending = read_test(&s, &refs);
        for id in otks.keys() {
            let o: OTKObligation =
                serde_json::from_slice(&pending.records[&Ref::new(OBLIGATION, id)].data).unwrap();
            assert!(!o.closed && !o.consumed);
        }
        if cycle == 8 {
            let receipt = ResetReceipt {
                server: ns.server.clone(),
                device: ns.device.clone(),
                transition_id: transition_id.clone(),
                account_epoch: 4,
                digest: admission_digest(&encode_reset(&r)),
                publication_digest: digest,
            };
            s.promote_account(&pending, &transition_id, &receipt)
                .expect("promote final cycle");
            assert_eq!(
                s.abandon_recovery_transition(&read_test(&s, &refs), &transition_id),
                Err(Error::Invalid)
            );
            for id in otks.keys() {
                let got =
                    &read_test(&s, &[Ref::new(OBLIGATION, id)]).records[&Ref::new(OBLIGATION, id)];
                assert_eq!(got.data, pending.records[&Ref::new(OBLIGATION, id)].data);
            }
        } else {
            s.abandon_recovery_transition(&pending, &transition_id)
                .expect("abandon cycle");
            let closed = read_test(&s, &refs);
            for id in otks.keys() {
                let o: OTKObligation =
                    serde_json::from_slice(&closed.records[&Ref::new(OBLIGATION, id)].data)
                        .unwrap();
                assert!(o.closed && !o.consumed);
                assert_eq!(
                    o.closure_proof,
                    format!("abandoned-recovery:{transition_id}")
                );
            }
            s.abandon_recovery_transition(&closed, &transition_id)
                .expect("idempotent abandon");
            let repeated = read_test(&s, &refs);
            for rf in &refs {
                assert_eq!(repeated.records[rf].revision, closed.records[rf].revision);
            }
            assert_eq!(
                closed.records[&Ref::new(ACCOUNT, &account_id)].data,
                fresh.account.as_bytes()
            );
        }
        for rf in &old_refs {
            let got = &read_test(&s, std::slice::from_ref(rf)).records[rf];
            assert_eq!(got.revision, preserved.records[rf].revision);
            assert_eq!(got.data, preserved.records[rf].data);
        }
        let (outstanding, blocked) = s.outstanding_obligations_for_test().unwrap();
        let want_outstanding = if cycle == 8 { 40 } else { 20 };
        assert_eq!(outstanding, want_outstanding);
        assert!(!blocked);
    }
}

#[test]
fn test_retire_unsubmitted_keys_peer_sessions_and_reserve_claim() {
    let ns = Namespace::new(format!("tls-sha256:{}", "d".repeat(64)), "alice", "device");
    let dir = TempDir::new("retire-keys-sessions");
    let s = Store::open(
        dir.path(),
        ns.clone(),
        identity_protection(&[6u8; 32]),
        Duration::ZERO,
    )
    .expect("open");
    let core = Engine::new();

    let mut req = Request::new(OP_NEW_ACCOUNT, s.core_key().unwrap());
    req.count = 2;
    let acc = apply_test(&core, &req);
    let keys = &acc.bundle.as_ref().unwrap().one_time_keys;
    let mut otks = BTreeMap::new();
    for k in keys {
        otks.insert(
            k.id.clone(),
            OTKObligation {
                publication_id: "pub1".to_owned(),
                key_id: k.id.clone(),
                public_key: k.key.clone(),
                expires_at: 1000,
                ..OTKObligation::default()
            },
        );
    }
    s.commit_publication(
        &read_test(&s, &[Ref::new(ACCOUNT, "local")]),
        "pub1",
        acc.account.as_bytes(),
        b"signed-pub",
        &otks,
    )
    .expect("commit pub");

    // Retire one unsubmitted prekey with an authenticated KeyClosure proof.
    let mut retire_req = Request::new(OP_RETIRE_PRE_KEY, s.core_key().unwrap());
    retire_req.account = acc.account.clone();
    retire_req.one_time_key = keys[0].key.clone();
    let retired_acc = apply_test(&core, &retire_req);
    let mut closure = KeyClosure {
        server: ns.server.clone(),
        device: ns.device.clone(),
        account_epoch: 1,
        key_id: keys[0].id.clone(),
        state: "closed".to_owned(),
        proof: String::new(),
    };
    closure.proof = admission_digest(&encode_key_closure(&closure));
    let mut proofs = BTreeMap::new();
    proofs.insert(keys[0].id.clone(), closure);

    let snap = read_test(
        &s,
        &[
            Ref::new(ACCOUNT, "local"),
            Ref::new(OBLIGATION, &keys[0].id),
        ],
    );
    s.retire_unsubmitted_keys(&snap, "local", retired_acc.account.as_bytes(), &proofs)
        .expect("retire unsubmitted key");
    let (outstanding, _) = s.outstanding_obligations_for_test().unwrap();
    assert_eq!(outstanding, 1);

    // Repeating closure on already-closed key conflicts.
    let snap2 = read_test(
        &s,
        &[
            Ref::new(ACCOUNT, "local"),
            Ref::new(OBLIGATION, &keys[0].id),
        ],
    );
    assert_eq!(
        s.retire_unsubmitted_keys(&snap2, "local", retired_acc.account.as_bytes(), &proofs),
        Err(Error::Conflict)
    );

    // ReserveClaim idempotent retry and trust-change conflict.
    trusted(&s, "bob");
    let snap = read_test(&s, &[Ref::new(TRUST, "bob")]);
    let req_bytes = b"exact-claim-request";
    assert_eq!(
        s.reserve_claim(&snap, "claim-1", "bob", req_bytes).unwrap(),
        req_bytes
    );
    assert_eq!(
        s.reserve_claim(&snap, "claim-1", "bob", b"different-request")
            .unwrap(),
        req_bytes
    );
    trusted(&s, "bob");
    let snap_after = read_test(&s, &[Ref::new(TRUST, "bob")]);
    assert_eq!(
        s.reserve_claim(&snap_after, "claim-1", "bob", req_bytes),
        Err(Error::Conflict)
    );

    // RetirePeerSessions retires old-epoch sessions while preserving receive material.
    let snap = read_test(&s, &[Ref::new(TRUST, "bob"), Ref::new(SESSION, "s-bob")]);
    let ctx = context_for("bob");
    s.commit_send(
        &snap,
        "msg-1",
        &[SendCandidate {
            session_id: "s-bob".to_owned(),
            trust_id: "bob".to_owned(),
            state: b"session-state".to_vec(),
            envelope: b"env".to_vec(),
            context: ctx,
            ..SendCandidate::default()
        }],
        b"archive",
    )
    .expect("commit send");

    let peer_reset = Reset {
        server: ns.server,
        principal: "bob".to_owned(),
        device: "bob-device".to_owned(),
        old_epoch: 1,
        old_identity: "bob-olm".to_owned(),
        ..Reset::default()
    };
    let snap = read_test(&s, &[Ref::new(TRUST, "bob"), Ref::new(SESSION, "s-bob")]);
    s.retire_peer_sessions(&snap, "bob", &peer_reset, &["s-bob".to_owned()])
        .expect("retire peer sessions");
    let st: SessionState = serde_json::from_slice(
        &read_test(&s, &[Ref::new(SESSION, "s-bob")]).records[&Ref::new(SESSION, "s-bob")].data,
    )
    .unwrap();
    assert!(st.retired);
}

#[test]
fn test_retired_controls_are_forgotten() {
    let server = format!("tls-sha256:{}", "a".repeat(64));
    let dir = TempDir::new("retired-controls");
    let s = Store::open(
        dir.path(),
        Namespace::new(&server, "alice", "local-device"),
        identity_protection(&[7u8; 32]),
        Duration::ZERO,
    )
    .expect("open");
    trusted(&s, "bob");
    let big = "c".repeat(256 << 10);
    s.set_max_namespace_bytes_for_test(8 << 20);

    let send = |n: i64, archive: &str, retire: bool| -> Result<(), Error> {
        let logical = format!("ctl-{n}");
        let mut m = Manifest {
            version: ADMISSION_VERSION.to_owned(),
            server: server.clone(),
            sender: "alice".to_owned(),
            device: "local-device".to_owned(),
            account_epoch: 1,
            attempt_id: n.to_string(),
            logical_id: logical.clone(),
            purpose: "control".to_owned(),
            scope: "direct".to_owned(),
            peer: "bob".to_owned(),
            deadline: 1_900_000_000,
            rosters: vec![
                Roster {
                    principal: "alice".to_owned(),
                    version: 1,
                },
                Roster {
                    principal: "bob".to_owned(),
                    version: 1,
                },
            ],
            targets: vec![
                Target {
                    principal: "alice".to_owned(),
                    device: "local-device".to_owned(),
                    account_epoch: 1,
                    identity: "alice-key".to_owned(),
                    local: true,
                },
                Target {
                    principal: "bob".to_owned(),
                    device: "bob-device".to_owned(),
                    account_epoch: 1,
                    identity: "bob-olm".to_owned(),
                    local: false,
                },
            ],
            ..Manifest::default()
        };
        let msg_type = (n - 1).min(1);
        let env = make_env(
            &m,
            &m.targets[1],
            "session",
            &format!(r#"{{"type":{msg_type},"body":"cipher"}}"#),
        );
        let (claim_id, claim) = if n == 1 {
            (
                "c1".to_owned(),
                Some(SessionClaim {
                    claim_id: "c1".to_owned(),
                    claim_until: 1_900_000_000,
                }),
            )
        } else {
            (String::new(), None)
        };
        let parts = freeze(
            &mut m,
            &[AdmissionCopy {
                principal: "bob".to_owned(),
                device: "bob-device".to_owned(),
                account_epoch: 1,
                session_id: "session".to_owned(),
                claim_id,
                envelope: Some(env.clone()),
            }],
        )
        .expect("freeze");
        let id = attempt_id(&m);
        let snap = read_test(
            &s,
            &[
                Ref::new(TRUST, "bob"),
                Ref::new(SESSION, "olm:session"),
                Ref::new(LOGICAL, &logical),
            ],
        );
        s.commit_attempt(
            &snap,
            m.clone(),
            parts,
            &[SendCandidate {
                session_id: "olm:session".to_owned(),
                trust_id: "bob".to_owned(),
                state: b"state".to_vec(),
                envelope: env,
                context: context_for("bob"),
                claim,
                ..SendCandidate::default()
            }],
            archive.as_bytes(),
        )?;
        let mbytes = m.bytes().unwrap();
        let r = Receipt {
            state: "accepted".to_owned(),
            attempt_id: m.attempt_id.clone(),
            digest: admission_digest(&mbytes),
            server: server.clone(),
            account_epoch: 1,
            logical_id: logical.clone(),
            message_id: format!("message-{logical}"),
            reason: String::new(),
        };
        s.apply_attempt_result(
            &read_test(&s, &[Ref::new(OUTBOX, &id), Ref::new(LOGICAL, &logical)]),
            &id,
            &r,
        )
        .expect("apply");
        if retire {
            s.note_retired(&read_test(&s, &[Ref::new(OUTBOX, &id)]), &id)
                .expect("note retired");
        }
        Ok(())
    };

    send(1, "x", true).expect("send 1");
    let (count, size) = s.usage().unwrap();
    send(2, "x", true).expect("send 2");
    assert_eq!(s.usage().unwrap(), (count, size));
    let v = read_test(&s, &[Ref::new(OUTBOX, "1:2"), Ref::new(LOGICAL, "ctl-2")]);
    assert_eq!(v.records[&Ref::new(OUTBOX, "1:2")].revision, 0);
    assert_eq!(v.records[&Ref::new(LOGICAL, "ctl-2")].revision, 0);

    // Fill the namespace the way earlier versions did: retired, but kept.
    let mut n = 3i64;
    loop {
        match send(n, &big, false) {
            Err(Error::Exhausted) => break,
            Ok(()) => n += 1,
            Err(e) => panic!("unexpected err: {e}"),
        }
    }
    assert!(n >= 10, "namespace full after {n} sends");
    s.set_retired_mark_for_test(RetiredMark {
        epoch: 1,
        through: n - 2,
        above: Vec::new(),
    })
    .expect("set retired mark");

    let mut freed = 0usize;
    let mut after = String::new();
    loop {
        let (k, next) = s
            .forget_retired_controls(read_test(&s, &[]).fence, &after, 16)
            .expect("forget");
        freed += k;
        after = next;
        if after.is_empty() {
            break;
        }
    }
    let (c, _) = s.usage().unwrap();
    assert_eq!(freed, (n - 4) as usize);
    assert_eq!(c, count + 2);
    send(n, &big, true).expect("send after sweep");

    // Received control record goes once the caller has its acknowledgment.
    let snap = read_test(
        &s,
        &[Ref::new(TRUST, "bob"), Ref::new(SESSION, "olm:session")],
    );
    s.commit_receive(
        &snap,
        "delivery",
        &ReceiveCandidate {
            account_id: String::new(),
            session_id: "olm:session".to_owned(),
            trust_id: "bob".to_owned(),
            session: b"state".to_vec(),
            account: Vec::new(),
            archive: b"disposition".to_vec(),
            envelope: b"envelope".to_vec(),
            consumed_otk: String::new(),
            context: context_for("bob"),
        },
    )
    .expect("commit receive");
    let (before, _) = s.usage().unwrap();
    s.forget_received(&read_test(&s, &[]), "delivery")
        .expect("forget received");
    let (after_count, _) = s.usage().unwrap();
    assert_eq!(after_count, before - 1);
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
                .args([
                    "--exact",
                    "whitebox_tests::test_store_subprocess",
                    "--nocapture",
                ])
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
            .args([
                "--exact",
                "whitebox_tests::test_store_subprocess",
                "--nocapture",
            ])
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
fn test_null_as_empty_vec_deserialization() {
    let mark: RetiredMark = serde_json::from_str(r#"{"epoch":1,"through":5,"above":null}"#)
        .expect("RetiredMark with null above");
    assert_eq!(mark.epoch, 1);
    assert_eq!(mark.through, 5);
    assert!(mark.above.is_empty());

    let out: OutboundRecord =
        serde_json::from_str(r#"{"packets":null,"status":"pending","archive":null}"#)
            .expect("OutboundRecord with null packets");
    assert!(out.packets.is_empty());
    assert_eq!(out.status, "pending");
    assert!(out.archive.is_empty());

    let desc: AttemptDescriptor = serde_json::from_str(
        r#"{
            "manifest": {
                "version": "v1",
                "server": "s",
                "sender": "a",
                "device": "d",
                "account_epoch": 1,
                "attempt_id": "1",
                "logical_id": "l",
                "purpose": "chat",
                "scope": "direct",
                "deadline": 1,
                "rosters": null,
                "targets": null,
                "parts": null
            },
            "parts": null
        }"#,
    )
    .expect("AttemptDescriptor with null manifest slices");
    assert!(desc.manifest.rosters.is_empty());
    assert!(desc.manifest.targets.is_empty());
    assert!(desc.manifest.parts.is_empty());
    assert!(desc.parts.is_empty());
}

#[test]
fn test_bounded_file_backend_write_offset_overflow() {
    let dir = TempDir::new("backend-overflow");
    let path = dir.path().join("b.db");
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(&path)
        .expect("open file");
    let backend = BoundedFileBackend::new(file, Arc::new(AtomicU64::new(4096)));
    let err = backend.write(u64::MAX, b"x").unwrap_err();
    assert!(
        matches!(err, BackendError::Io(_)),
        "expected BackendError::Io on offset overflow, got {err:?}"
    );
}
