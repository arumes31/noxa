mod common;

use std::collections::BTreeMap;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use common::{TempDir, apply_test, context_for, gen_ed25519_key, read_test, trusted};
use noxa_admission::digest as admission_digest;
use noxa_e2ee_durable::{
    ACCOUNT, Error, KeyClosure, Namespace, OBLIGATION, OTKObligation, PUBLICATION, Ref, SESSION,
    SendCandidate, SessionState, Store, TRANSITION, TRUST, encode_key_closure, encode_reset,
    identity_protection,
};
use noxa_e2ee_ratchet::{Engine, OP_NEW_ACCOUNT, OP_RETIRE_PRE_KEY, Request};
use noxa_olmdir::{
    Bundle, Key, PROTOCOL, RESET_VERSION, Reset, ResetReceipt, VERSION, publication_digest,
};

fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_secs() as i64
}

#[test]
fn test_account_transition_fences_and_promotes_exact_receipt() {
    let ns = Namespace::new(format!("tls-sha256:{}", "a".repeat(64)), "alice", "device");
    let dir = TempDir::new("acct-transition");
    let s = Store::open(
        dir.path(),
        ns.clone(),
        identity_protection(&[7u8; 32]),
        Duration::ZERO,
    )
    .expect("open");
    let core = Engine::new();

    let mut req = Request::new(OP_NEW_ACCOUNT, s.core_key().unwrap());
    req.count = 1;
    let old = apply_test(&core, &req);
    let fresh = apply_test(&core, &req);
    let secret = gen_ed25519_key(1);
    let now = now_unix();
    let fresh_bundle = fresh.bundle.as_ref().unwrap();
    let old_bundle = old.bundle.as_ref().unwrap();

    let b = Bundle {
        version: VERSION.to_owned(),
        protocol: PROTOCOL.to_owned(),
        server: ns.server.clone(),
        principal: ns.principal.clone(),
        device_id: ns.device.clone(),
        account_epoch: 2,
        generation: 2,
        issued_at: now,
        expires_at: now + 3600,
        identity: fresh_bundle.identity.clone(),
        signing: fresh_bundle.signing.clone(),
        one_time_keys: vec![Key {
            id: fresh_bundle.one_time_keys[0].id.clone(),
            key: fresh_bundle.one_time_keys[0].key.clone(),
        }],
        signature: Vec::new(),
    }
    .sign(&secret)
    .expect("sign bundle");
    let digest = publication_digest(&b).expect("pub digest");
    let r = Reset {
        version: RESET_VERSION.to_owned(),
        server: ns.server.clone(),
        principal: ns.principal.clone(),
        device: ns.device.clone(),
        transition_id: "reset".to_owned(),
        old_epoch: 1,
        old_identity: old_bundle.identity.clone(),
        old_signing: old_bundle.signing.clone(),
        new_epoch: 2,
        new_identity: b.identity.clone(),
        new_signing: b.signing.clone(),
        generation: 2,
        publication_digest: digest.clone(),
        reason: "restored".to_owned(),
        signature: Vec::new(),
    }
    .sign(&secret)
    .expect("sign reset");

    let sn = read_test(&s, &[Ref::new(ACCOUNT, "local")]);
    let old_key = &old_bundle.one_time_keys[0];
    let mut old_otks = BTreeMap::new();
    old_otks.insert(
        "oldkey".to_owned(),
        OTKObligation {
            publication_id: "oldpub".to_owned(),
            key_id: old_key.id.clone(),
            public_key: old_key.key.clone(),
            expires_at: b.expires_at,
            ..OTKObligation::default()
        },
    );
    s.commit_publication(
        &sn,
        "oldpub",
        old.account.as_bytes(),
        b"old verified publication",
        &old_otks,
    )
    .expect("commit old pub");

    let sn = read_test(&s, &[]);
    let token = s.account_authority(sn.fence).expect("authority");
    let k = &b.one_time_keys[0];
    let mut otks = BTreeMap::new();
    otks.insert(
        "newkey".to_owned(),
        OTKObligation {
            account_id: "epoch-2".to_owned(),
            account_epoch: 2,
            publication_id: r.transition_id.clone(),
            key_id: k.id.clone(),
            public_key: k.key.clone(),
            expires_at: b.expires_at,
            ..OTKObligation::default()
        },
    );
    s.prepare_account_transition(&sn, "epoch-2", fresh.account.as_bytes(), &r, &b, &otks)
        .expect("prepare transition");
    assert_eq!(s.check_account_authority(&token), Err(Error::Fenced));

    let fetched = s
        .account_transition_request(sn.fence, &r.transition_id)
        .expect("fetch transition");
    assert_eq!(fetched.account_id, "epoch-2");

    let receipt = ResetReceipt {
        server: ns.server.clone(),
        device: ns.device.clone(),
        transition_id: r.transition_id.clone(),
        account_epoch: 2,
        digest: admission_digest(&encode_reset(&r)),
        publication_digest: digest,
    };
    let sn = read_test(&s, &[Ref::new(TRANSITION, &r.transition_id)]);
    let mut bad = receipt.clone();
    bad.digest = "wrong".to_owned();
    assert_eq!(
        s.promote_account(&sn, &r.transition_id, &bad),
        Err(Error::Conflict)
    );
    s.promote_account(&sn, &r.transition_id, &receipt)
        .expect("promote");

    let sn = read_test(
        &s,
        &[
            Ref::new(ACCOUNT, "local"),
            Ref::new(ACCOUNT, "epoch-2"),
            Ref::new(OBLIGATION, "oldkey"),
        ],
    );
    assert_eq!(
        sn.records[&Ref::new(ACCOUNT, "local")].data,
        old.account.as_bytes()
    );
    assert_eq!(sn.records[&Ref::new(OBLIGATION, "oldkey")].revision, 1);

    let current = s.account_authority(sn.fence).expect("current authority");
    assert_eq!(current.epoch, 2);
    assert_eq!(current.account_id, "epoch-2");
    assert!(!current.blocked);
    assert_eq!(current.next_attempt, 0);
}

#[test]
fn test_recovery_transition_from_older_local_epoch() {
    let ns = Namespace::new(format!("tls-sha256:{}", "b".repeat(64)), "alice", "device");
    let dir = TempDir::new("recovery-older");
    let s = Store::open(
        dir.path(),
        ns.clone(),
        identity_protection(&[9u8; 32]),
        Duration::ZERO,
    )
    .expect("open");
    let core = Engine::new();
    let mut req = Request::new(OP_NEW_ACCOUNT, s.core_key().unwrap());
    req.count = 1;
    let lost = apply_test(&core, &req);
    let fresh = apply_test(&core, &req);
    let secret = gen_ed25519_key(2);
    let now = now_unix();
    let lost_b = lost.bundle.as_ref().unwrap();
    let fresh_b = fresh.bundle.as_ref().unwrap();

    let b = Bundle {
        version: VERSION.to_owned(),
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
        one_time_keys: vec![Key {
            id: fresh_b.one_time_keys[0].id.clone(),
            key: fresh_b.one_time_keys[0].key.clone(),
        }],
        signature: Vec::new(),
    }
    .sign(&secret)
    .expect("sign bundle");
    let digest = publication_digest(&b).expect("digest");
    let make_reset = |reason: &str| {
        Reset {
            version: RESET_VERSION.to_owned(),
            server: ns.server.clone(),
            principal: ns.principal.clone(),
            device: ns.device.clone(),
            transition_id: "pub:epoch-4:0000000008".to_owned(),
            old_epoch: 3,
            old_identity: lost_b.identity.clone(),
            old_signing: lost_b.signing.clone(),
            new_epoch: 4,
            new_identity: b.identity.clone(),
            new_signing: b.signing.clone(),
            generation: 8,
            publication_digest: digest.clone(),
            reason: reason.to_owned(),
            signature: Vec::new(),
        }
        .sign(&secret)
        .expect("sign reset")
    };
    let k = &b.one_time_keys[0];
    let mut otks = BTreeMap::new();
    otks.insert(
        format!("epoch-4:{}", k.id),
        OTKObligation {
            account_id: "epoch-4".to_owned(),
            account_epoch: 4,
            publication_id: "pub:epoch-4:0000000008".to_owned(),
            key_id: k.id.clone(),
            public_key: k.key.clone(),
            expires_at: b.expires_at,
            ..OTKObligation::default()
        },
    );
    let sn = read_test(&s, &[]);
    assert_eq!(
        s.prepare_account_transition(
            &sn,
            "epoch-4",
            fresh.account.as_bytes(),
            &make_reset("restored"),
            &b,
            &otks,
        ),
        Err(Error::Fenced)
    );
    let mut rotated = make_reset("restored");
    rotated.reason = "rotated".to_owned();
    assert_eq!(
        s.prepare_recovery_transition(
            &sn,
            "epoch-4",
            fresh.account.as_bytes(),
            &rotated,
            &b,
            &otks,
        ),
        Err(Error::Invalid)
    );
    let r = make_reset("restored");
    s.prepare_recovery_transition(&sn, "epoch-4", fresh.account.as_bytes(), &r, &b, &otks)
        .expect("prepare recovery");
    let a = s.account_authority(sn.fence).expect("authority");
    assert!(a.blocked && a.epoch == 1);

    let receipt = ResetReceipt {
        server: ns.server.clone(),
        device: ns.device.clone(),
        transition_id: r.transition_id.clone(),
        account_epoch: 4,
        digest: admission_digest(&encode_reset(&r)),
        publication_digest: digest,
    };
    let sn = read_test(&s, &[Ref::new(TRANSITION, &r.transition_id)]);
    s.promote_account(&sn, &r.transition_id, &receipt)
        .expect("promote recovery");
    let a = s.account_authority(sn.fence).expect("after recovery");
    assert_eq!(a.epoch, 4);
    assert_eq!(a.account_id, "epoch-4");
    assert!(!a.blocked);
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
            version: VERSION.to_owned(),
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
    proofs.insert(keys[0].id.clone(), closure.clone());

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
            context: ctx.clone(),
            ..SendCandidate::default()
        }],
        b"archive",
    )
    .expect("commit send");

    let peer_reset = Reset {
        server: ns.server.clone(),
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
