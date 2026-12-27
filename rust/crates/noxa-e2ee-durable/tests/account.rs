mod common;

use std::collections::BTreeMap;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use common::{TempDir, apply_test, gen_ed25519_key, read_test};
use noxa_admission::digest as admission_digest;
use noxa_e2ee_durable::{
    ACCOUNT, Error, Namespace, OBLIGATION, OTKObligation, Ref, Store, TRANSITION, encode_reset,
    identity_protection,
};
use noxa_e2ee_ratchet::{Engine, OP_NEW_ACCOUNT, Request};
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
fn test_prepare_transition_old_epoch_i64_max_does_not_overflow() {
    let ns = Namespace::new(format!("tls-sha256:{}", "e".repeat(64)), "alice", "device");
    let dir = TempDir::new("epoch-max-overflow");
    let s = Store::open(
        dir.path(),
        ns.clone(),
        identity_protection(&[5u8; 32]),
        Duration::ZERO,
    )
    .expect("open");
    let core = Engine::new();
    let mut req = Request::new(OP_NEW_ACCOUNT, s.core_key().unwrap());
    req.count = 1;
    let fresh = apply_test(&core, &req);
    let fresh_b = fresh.bundle.as_ref().unwrap();
    let secret = gen_ed25519_key(4);
    let now = now_unix();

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
    let digest = publication_digest(&b).expect("pub digest");
    let r = Reset {
        version: RESET_VERSION.to_owned(),
        server: ns.server.clone(),
        principal: ns.principal.clone(),
        device: ns.device.clone(),
        transition_id: "overflow-reset".to_owned(),
        old_epoch: i64::MAX,
        old_identity: fresh_b.identity.clone(),
        old_signing: fresh_b.signing.clone(),
        new_epoch: 2,
        new_identity: b.identity.clone(),
        new_signing: b.signing.clone(),
        generation: 2,
        publication_digest: digest,
        reason: "restored".to_owned(),
        signature: vec![1u8; 64],
    };
    let k = &b.one_time_keys[0];
    let mut otks = BTreeMap::new();
    otks.insert(
        "k1".to_owned(),
        OTKObligation {
            account_id: "epoch-max".to_owned(),
            account_epoch: 2,
            publication_id: r.transition_id.clone(),
            key_id: k.id.clone(),
            public_key: k.key.clone(),
            expires_at: b.expires_at,
            ..OTKObligation::default()
        },
    );
    let sn = read_test(&s, &[]);
    assert_eq!(
        s.prepare_account_transition(&sn, "epoch-max", fresh.account.as_bytes(), &r, &b, &otks),
        Err(Error::Fenced)
    );
    assert_eq!(
        s.prepare_recovery_transition(&sn, "epoch-max", fresh.account.as_bytes(), &r, &b, &otks),
        Err(Error::Fenced)
    );
}
