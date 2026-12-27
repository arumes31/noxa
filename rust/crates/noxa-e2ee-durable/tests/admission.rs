mod common;

use std::time::Duration;

use common::{TempDir, context_for, open_test, read_test, test_ns, trusted};
use noxa_admission::{
    Copy as AdmissionCopy, Manifest, Receipt, Roster, Target, VERSION, digest as admission_digest,
    expected_binding, freeze,
};
use noxa_e2ee_durable::{
    Error, LOGICAL, Namespace, OUTBOX, ReceiveCandidate, Ref, RetiredMark, SESSION, SendCandidate,
    SessionClaim, SessionContext, SessionState, Store, TRUST, attempt_id, identity_protection,
    open_shared,
};
use noxa_e2ee_ratchet::{
    Binding as RatchetBinding, Envelope as RatchetEnvelope, VERSION as RATCHET_VERSION,
};
use serde_json::value::RawValue;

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
fn test_attempt_receipt_and_historical_resolution() {
    let dir = TempDir::new("attempt-receipt");
    let server = format!("tls-sha256:{}", "a".repeat(64));
    let mut m = Manifest {
        version: VERSION.to_owned(),
        server: server.clone(),
        sender: "alice".to_owned(),
        device: "local-device".to_owned(),
        account_epoch: 1,
        attempt_id: "1".to_owned(),
        logical_id: "logical".to_owned(),
        purpose: "chat".to_owned(),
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

    let s = Store::open(
        dir.path(),
        Namespace::new(&server, "alice", "local-device"),
        identity_protection(&[7u8; 32]),
        Duration::ZERO,
    )
    .expect("open");
    trusted(&s, "bob");

    let env = make_env(
        &m,
        &m.targets[1],
        "session",
        r#"{"type":0,"body":"cipher"}"#,
    );
    let context = context_for("bob");
    let parts = freeze(
        &mut m,
        &[AdmissionCopy {
            principal: "bob".to_owned(),
            device: "bob-device".to_owned(),
            account_epoch: 1,
            session_id: "session".to_owned(),
            claim_id: "c1".to_owned(),
            envelope: Some(env.clone()),
        }],
    )
    .expect("freeze");
    let first = SessionClaim {
        claim_id: "c1".to_owned(),
        claim_until: 1_900_000_000,
    };
    let snap = read_test(
        &s,
        &[
            Ref::new(TRUST, "bob"),
            Ref::new(SESSION, "olm:session"),
            Ref::new(LOGICAL, "logical"),
        ],
    );
    let out = s
        .commit_attempt(
            &snap,
            m.clone(),
            parts.clone(),
            &[SendCandidate {
                session_id: "olm:session".to_owned(),
                trust_id: "bob".to_owned(),
                state: b"candidate".to_vec(),
                envelope: env.clone(),
                context: context.clone(),
                claim: Some(first.clone()),
                ..SendCandidate::default()
            }],
            b"readable secret",
        )
        .expect("commit attempt");
    let op = out.operation().expect("operation");
    assert!(op.attempt.is_some());

    let metadata = s
        .attempt_status_request(snap.fence, &attempt_id(&m))
        .expect("status");
    let meta_json = serde_json::to_string(&metadata).unwrap();
    assert!(!meta_json.contains("readable secret"));
    assert!(!meta_json.contains("cipher"));

    // Trust changes prohibit packet retry but preserve metadata-only resolution.
    trusted(&s, "bob");
    assert_eq!(
        s.retry_send(snap.fence, &attempt_id(&m)),
        Err(Error::Conflict)
    );

    let mbytes = m.bytes().expect("manifest bytes");
    let r = Receipt {
        state: "accepted".to_owned(),
        attempt_id: m.attempt_id.clone(),
        digest: admission_digest(&mbytes),
        server: m.server.clone(),
        account_epoch: 1,
        logical_id: m.logical_id.clone(),
        message_id: "message".to_owned(),
        reason: String::new(),
    };
    let snap = read_test(
        &s,
        &[
            Ref::new(OUTBOX, attempt_id(&m)),
            Ref::new(LOGICAL, "logical"),
        ],
    );
    s.apply_attempt_result(&snap, &attempt_id(&m), &r)
        .expect("apply receipt");
    let ack = s
        .attempt_retirement_request(snap.fence, &attempt_id(&m))
        .expect("retirement");
    assert_eq!(ack.digest, r.digest);

    m.attempt_id = "2".to_owned();
    let snap = read_test(
        &s,
        &[
            Ref::new(TRUST, "bob"),
            Ref::new(SESSION, "olm:session"),
            Ref::new(LOGICAL, "logical"),
        ],
    );
    assert_eq!(
        s.commit_attempt(
            &snap,
            m.clone(),
            parts,
            &[SendCandidate {
                session_id: "olm:session".to_owned(),
                trust_id: "bob".to_owned(),
                state: b"advance".to_vec(),
                envelope: env,
                context,
                claim: Some(first),
                ..SendCandidate::default()
            }],
            b"changed",
        ),
        Err(Error::Conflict)
    );

    // Durable retire_receipt progress.
    assert_eq!(
        s.note_retired(&read_test(&s, &[]), &attempt_id(&m)),
        Err(Error::Invalid)
    );
    assert_eq!(
        s.note_retired(&read_test(&s, &[Ref::new(OUTBOX, "1:7")]), "1:7"),
        Err(Error::Invalid)
    );
    for _ in 0..2 {
        s.note_retired(&read_test(&s, &[Ref::new(OUTBOX, "1:1")]), "1:1")
            .expect("note retired");
    }
    let a = s.account_authority(snap.fence).expect("authority");
    assert_eq!(a.retired.through, 1);
    assert!(a.retired.above.is_empty());
    assert!(a.retired.has(1));
    assert!(!a.retired.has(2));
}

#[test]
fn test_shared_store_references() {
    let dir = TempDir::new("shared-refs");
    let p = identity_protection(&[7u8; 32]);
    let a = open_shared(dir.path(), test_ns(), p.clone()).expect("open a");
    let b = open_shared(dir.path(), test_ns(), p).expect("open b");
    assert!(open_shared(dir.path(), test_ns(), identity_protection(&[9u8; 32])).is_err());
    assert_eq!(a.store_ptr(), b.store_ptr());
    a.close().expect("close a");
    b.read(&[]).expect("b still readable");
    b.close().expect("close b");
}

#[test]
fn test_forget_retired_controls_bounds_and_forget_received_cas() {
    let dir = TempDir::new("forget-bounds");
    let s = open_test(dir.path());
    let snap = read_test(&s, &[]);
    assert_eq!(
        s.forget_retired_controls(snap.fence, "", 0),
        Err(Error::Invalid)
    );
    assert_eq!(
        s.forget_retired_controls(snap.fence, "", 1001),
        Err(Error::Invalid)
    );
    assert_eq!(s.forget_received(&snap, ""), Err(Error::Invalid));
}

#[test]
fn test_device_pair_session_across_conversations() {
    let server = format!("tls-sha256:{}", "a".repeat(64));
    let dir = TempDir::new("device-pair");
    let s = Store::open(
        dir.path(),
        Namespace::new(&server, "alice", "local-device"),
        identity_protection(&[7u8; 32]),
        Duration::ZERO,
    )
    .expect("open");
    trusted(&s, "bob");
    let base = Manifest {
        version: VERSION.to_owned(),
        server,
        sender: "alice".to_owned(),
        device: "local-device".to_owned(),
        account_epoch: 1,
        purpose: "chat".to_owned(),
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
    let mut direct = base.clone();
    direct.attempt_id = "1".to_owned();
    direct.logical_id = "dm".to_owned();
    direct.scope = "direct".to_owned();
    direct.peer = "bob".to_owned();

    let mut group = base;
    group.attempt_id = "2".to_owned();
    group.logical_id = "group-msg".to_owned();
    group.scope = "group".to_owned();
    group.conversation = "g1".to_owned();
    group.revision = 1;
    group.epoch = 1;

    let commit = |mut m: Manifest, context: SessionContext| -> Result<(), Error> {
        let env = make_env(&m, &m.targets[1], "pair", r#"{"type":1,"body":"cipher"}"#);
        let parts = freeze(
            &mut m,
            &[AdmissionCopy {
                principal: "bob".to_owned(),
                device: "bob-device".to_owned(),
                account_epoch: 1,
                session_id: "pair".to_owned(),
                claim_id: "c-pair".to_owned(),
                envelope: Some(env.clone()),
            }],
        )
        .expect("freeze");
        let snap = read_test(
            &s,
            &[
                Ref::new(TRUST, "bob"),
                Ref::new(SESSION, "olm:pair"),
                Ref::new(LOGICAL, &m.logical_id),
            ],
        );
        let state = format!("state-{}", m.attempt_id).into_bytes();
        s.commit_attempt(
            &snap,
            m,
            parts,
            &[SendCandidate {
                session_id: "olm:pair".to_owned(),
                trust_id: "bob".to_owned(),
                state,
                envelope: env,
                context,
                claim: Some(SessionClaim {
                    claim_id: "c-pair".to_owned(),
                    claim_until: 1_900_000_000,
                }),
                ..SendCandidate::default()
            }],
            b"archive",
        )?;
        Ok(())
    };

    let mut legacy = context_for("bob");
    legacy.scope = expected_binding(&direct, &direct.targets[1]).conversation;
    assert_eq!(commit(direct.clone(), legacy), Err(Error::Invalid));
    commit(direct, context_for("bob")).expect("direct commit");
    commit(group, context_for("bob")).expect("group reuse");
}

#[test]
fn test_pending_first_contact_session_claim() {
    let server = format!("tls-sha256:{}", "a".repeat(64));
    let dir = TempDir::new("pending-claim");
    let s = Store::open(
        dir.path(),
        Namespace::new(&server, "alice", "local-device"),
        identity_protection(&[7u8; 32]),
        Duration::ZERO,
    )
    .expect("open");
    trusted(&s, "bob");
    let claim = SessionClaim {
        claim_id: "claim-1".to_owned(),
        claim_until: 1_900_000_000,
    };
    let mut seq = 0i64;
    let mut commit = |logical: &str, c: Option<SessionClaim>| -> Result<Manifest, Error> {
        seq += 1;
        let mut m = Manifest {
            version: VERSION.to_owned(),
            server: server.clone(),
            sender: "alice".to_owned(),
            device: "local-device".to_owned(),
            account_epoch: 1,
            attempt_id: seq.to_string(),
            logical_id: logical.to_owned(),
            purpose: "chat".to_owned(),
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
        let env = make_env(&m, &m.targets[1], "pair", r#"{"type":0,"body":"cipher"}"#);
        let copy_claim = c
            .as_ref()
            .map_or_else(String::new, |cl| cl.claim_id.clone());
        let parts = freeze(
            &mut m,
            &[AdmissionCopy {
                principal: "bob".to_owned(),
                device: "bob-device".to_owned(),
                account_epoch: 1,
                session_id: "pair".to_owned(),
                claim_id: copy_claim,
                envelope: Some(env.clone()),
            }],
        )
        .expect("freeze");
        let snap = read_test(
            &s,
            &[
                Ref::new(TRUST, "bob"),
                Ref::new(SESSION, "olm:pair"),
                Ref::new(LOGICAL, logical),
            ],
        );
        let state = format!("state-{}", m.attempt_id).into_bytes();
        let res = s.commit_attempt(
            &snap,
            m.clone(),
            parts,
            &[SendCandidate {
                session_id: "olm:pair".to_owned(),
                trust_id: "bob".to_owned(),
                state,
                envelope: env,
                context: context_for("bob"),
                claim: c,
                ..SendCandidate::default()
            }],
            b"archive",
        );
        if let Err(e) = res {
            seq -= 1;
            return Err(e);
        }
        Ok(m)
    };
    let apply = |m: &Manifest, state: &str| {
        let mb = m.bytes().unwrap();
        let mut r = Receipt {
            state: state.to_owned(),
            attempt_id: m.attempt_id.clone(),
            digest: admission_digest(&mb),
            server: server.clone(),
            account_epoch: 1,
            logical_id: m.logical_id.clone(),
            message_id: String::new(),
            reason: String::new(),
        };
        if state == "accepted" {
            r.message_id = "message".to_owned();
        }
        let snap = read_test(
            &s,
            &[
                Ref::new(OUTBOX, attempt_id(m)),
                Ref::new(LOGICAL, &m.logical_id),
            ],
        );
        s.apply_attempt_result(&snap, &attempt_id(m), &r)
            .expect("apply");
    };
    let pending = || -> Option<SessionClaim> {
        let st: SessionState = serde_json::from_slice(
            &read_test(&s, &[Ref::new(SESSION, "olm:pair")]).records
                [&Ref::new(SESSION, "olm:pair")]
                .data,
        )
        .unwrap();
        st.pending
    };

    let m1 = commit("first", Some(claim.clone())).expect("m1");
    assert_eq!(pending(), Some(claim.clone()));
    apply(&m1, "aborted");
    assert!(pending().is_some());
    assert_eq!(commit("first-resend", None), Err(Error::Conflict));
    assert_eq!(
        commit(
            "first-resend",
            Some(SessionClaim {
                claim_id: "other".to_owned(),
                claim_until: 1_900_000_000,
            }),
        ),
        Err(Error::Conflict)
    );
    let m2 = commit("first-resend", Some(claim.clone())).expect("m2");
    apply(&m2, "accepted");
    assert_eq!(pending(), None);
    assert_eq!(commit("later", Some(claim)), Err(Error::Conflict));
}

#[test]
fn test_attempt_binding_and_pending_replacement() {
    let server = format!("tls-sha256:{}", "a".repeat(64));
    let dir = TempDir::new("attempt-binding");
    let s = Store::open(
        dir.path(),
        Namespace::new(&server, "alice", "local-device"),
        identity_protection(&[7u8; 32]),
        Duration::ZERO,
    )
    .expect("open");
    trusted(&s, "bob");
    let mut seq = 0i64;
    let mut commit = |logical: &str,
                      session_ref: &str,
                      core_id: &str,
                      copy_claim: &str,
                      c: Option<SessionClaim>,
                      replaces: &str|
     -> Result<Manifest, Error> {
        seq += 1;
        let mut m = Manifest {
            version: VERSION.to_owned(),
            server: server.clone(),
            sender: "alice".to_owned(),
            device: "local-device".to_owned(),
            account_epoch: 1,
            attempt_id: seq.to_string(),
            logical_id: logical.to_owned(),
            purpose: "chat".to_owned(),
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
        let env = make_env(&m, &m.targets[1], core_id, r#"{"type":0,"body":"cipher"}"#);
        let parts = freeze(
            &mut m,
            &[AdmissionCopy {
                principal: "bob".to_owned(),
                device: "bob-device".to_owned(),
                account_epoch: 1,
                session_id: core_id.to_owned(),
                claim_id: copy_claim.to_owned(),
                envelope: Some(env.clone()),
            }],
        )
        .expect("freeze");
        let mut refs = vec![
            Ref::new(TRUST, "bob"),
            Ref::new(SESSION, session_ref),
            Ref::new(LOGICAL, logical),
        ];
        if !replaces.is_empty() {
            refs.push(Ref::new(SESSION, replaces));
        }
        let res = s.commit_attempt(
            &read_test(&s, &refs),
            m.clone(),
            parts,
            &[SendCandidate {
                session_id: session_ref.to_owned(),
                trust_id: "bob".to_owned(),
                replaces: replaces.to_owned(),
                state: b"state".to_vec(),
                envelope: env,
                context: context_for("bob"),
                claim: c,
                ..SendCandidate::default()
            }],
            b"archive",
        );
        if let Err(e) = res {
            seq -= 1;
            return Err(e);
        }
        Ok(m)
    };
    let c1 = SessionClaim {
        claim_id: "c1".to_owned(),
        claim_until: 1_900_000_000,
    };
    assert_eq!(
        commit("x", "olm:other", "s1", "c1", Some(c1.clone()), ""),
        Err(Error::Invalid)
    );
    assert_eq!(
        commit("x", "olm:s1", "s1", "c2", Some(c1.clone()), ""),
        Err(Error::Invalid)
    );
    assert_eq!(
        commit("x", "olm:s1", "s1", "", None, ""),
        Err(Error::Invalid)
    );

    let m1 = commit("first", "olm:s1", "s1", "c1", Some(c1), "").expect("m1");
    let mb = m1.bytes().unwrap();
    let snap = read_test(
        &s,
        &[
            Ref::new(OUTBOX, attempt_id(&m1)),
            Ref::new(LOGICAL, "first"),
        ],
    );
    s.apply_attempt_result(
        &snap,
        &attempt_id(&m1),
        &Receipt {
            state: "aborted".to_owned(),
            attempt_id: m1.attempt_id.clone(),
            digest: admission_digest(&mb),
            server: server.clone(),
            account_epoch: 1,
            logical_id: "first".to_owned(),
            message_id: String::new(),
            reason: String::new(),
        },
    )
    .expect("abort");

    let c2 = SessionClaim {
        claim_id: "c2".to_owned(),
        claim_until: 1_900_003_600,
    };
    commit(
        "first-again",
        "olm:s2",
        "s2",
        "c2",
        Some(c2.clone()),
        "olm:s1",
    )
    .expect("replace pending");

    let read_st = |id: &str| -> SessionState {
        serde_json::from_slice(
            &read_test(&s, &[Ref::new(SESSION, id)]).records[&Ref::new(SESSION, id)].data,
        )
        .unwrap()
    };
    let old = read_st("olm:s1");
    let next = read_st("olm:s2");
    assert!(old.retired);
    assert!(!next.retired);
    assert_eq!(next.pending, Some(c2));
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
            version: VERSION.to_owned(),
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
