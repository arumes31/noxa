mod common;

use std::collections::BTreeMap;
use std::time::Duration;

use common::{TempDir, apply_test, context_for, encode_envelope, open_test, read_test, trusted};
use noxa_e2ee_durable::{
    ACCOUNT, DEVICE_PAIR_SCOPE, Error, INBOX, Namespace, OBLIGATION, OTKObligation, OUTBOX,
    ReceiveCandidate, Ref, SESSION, SendCandidate, SendResult, SessionContext, Store, TRUST,
    identity_protection,
};
use noxa_e2ee_ratchet::{Binding, Engine, OP_INBOUND, OP_NEW_ACCOUNT, OP_OUTBOUND, Request};

#[test]
fn test_commit_atomic_retry_and_fence() {
    let dir = TempDir::new("atomic-retry");
    let s = Store::open(
        dir.path(),
        Namespace::new("server", "alice", "device"),
        identity_protection(&[9u8; 32]),
        Duration::ZERO,
    )
    .expect("open");
    let snap = s
        .read(&[Ref::new(TRUST, "bob"), Ref::new(SESSION, "bob")])
        .expect("read");
    s.set_trust(&snap, "bob", b"verified identity", false)
        .expect("set trust");
    let snap = s
        .read(&[Ref::new(TRUST, "bob"), Ref::new(SESSION, "bob")])
        .expect("read");
    let mut batch = vec![SendCandidate {
        session_id: "bob".to_owned(),
        trust_id: "bob".to_owned(),
        state: b"next protected snapshot".to_vec(),
        envelope: b"ciphertext".to_vec(),
        context: SessionContext {
            local_account_id: "local".to_owned(),
            local_epoch: 1,
            peer_epoch: 1,
            peer_principal: "bob".to_owned(),
            peer_device: "device".to_owned(),
            peer_identity: "olm-key".to_owned(),
            scope: DEVICE_PAIR_SCOPE.to_owned(),
            protocol: "noxa-olm-v1".to_owned(),
        },
        ..SendCandidate::default()
    }];
    let out = s
        .commit_send(&snap, "message", &batch, b"original readable text")
        .expect("commit send");
    batch[0].envelope = b"different plaintext candidate".to_vec();
    let retry = s
        .commit_send(&snap, "message", &batch, b"changed caller draft")
        .expect("immutable retry");
    assert_eq!(out.data, retry.data);
    assert!(retry.reused);

    let err = s
        .commit_send(&snap, "other", &batch, b"original readable text")
        .unwrap_err();
    assert_eq!(err, Error::Conflict);

    s.logout(snap.fence).expect("logout");
    let err = s
        .commit_send(&snap, "message", &batch, b"original readable text")
        .unwrap_err();
    assert_eq!(err, Error::Fenced);
    s.close().expect("close");
}

#[test]
fn test_interrupted_first_initialization_retries() {
    let dir = TempDir::new("interrupted-init");
    let ns = Namespace::new("server", "alice", "device");
    let protection = identity_protection(&[9u8; 32]);
    let failed = protection
        .clone()
        .with_seal(|_| Err(Error::Backend("vault temporarily unavailable".to_owned())));
    let err = Store::open(dir.path(), ns.clone(), failed, Duration::ZERO).unwrap_err();
    assert_eq!(
        err,
        Error::Backend("vault temporarily unavailable".to_owned())
    );
    let s = Store::open(dir.path(), ns, protection, Duration::ZERO)
        .expect("retry after rolled-back initialization");
    s.read(&[]).expect("read empty");
    s.close().expect("close");
}

#[test]
fn test_redact_archive_keeps_dedupe_and_refuses_unsent_outbox() {
    let dir_a = TempDir::new("redact-a");
    let dir_b = TempDir::new("redact-b");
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
            b"signed publication",
            &otks,
        )
        .expect("commit publication");
    }

    let binding = Binding {
        server: "authenticated-server".to_owned(),
        conversation: "alice:bob".to_owned(),
        sender: "alice".to_owned(),
        sender_device: "a".to_owned(),
        recipient: "bob".to_owned(),
        recipient_device: "b".to_owned(),
        message_id: "m1".to_owned(),
        purpose: "message".to_owned(),
    };
    let bob_bundle = bob.bundle.as_ref().unwrap();
    let alice_bundle = alice.bundle.as_ref().unwrap();

    let mut out_req = Request::new(OP_OUTBOUND, a.core_key().unwrap());
    out_req.account = alice.account.clone();
    out_req.peer_identity = bob_bundle.identity.clone();
    out_req.one_time_key = bob_bundle.one_time_keys[0].key.clone();
    out_req.binding = Some(binding.clone());
    out_req.plaintext = "secret text".to_owned();
    let sent = apply_test(&core, &out_req);
    let sent_env_bytes = encode_envelope(sent.envelope.as_ref().unwrap());

    let snap = read_test(&a, &[Ref::new(TRUST, "bob"), Ref::new(SESSION, "bob")]);
    a.commit_send(
        &snap,
        "m1",
        &[SendCandidate {
            session_id: "bob".to_owned(),
            trust_id: "bob".to_owned(),
            state: sent.session.as_bytes().to_vec(),
            envelope: sent_env_bytes.clone(),
            context: context_for("bob"),
            ..SendCandidate::default()
        }],
        b"secret text",
    )
    .expect("commit send");

    // Outbox: a batch not yet sent can still be needed, so redaction waits.
    let out_ref = Ref::new(OUTBOX, "m1");
    assert_eq!(
        a.redact_archive(
            &read_test(&a, std::slice::from_ref(&out_ref)),
            &out_ref,
            b"expired"
        ),
        Err(Error::Conflict)
    );
    a.ack(&read_test(&a, std::slice::from_ref(&out_ref)), "m1")
        .expect("ack");
    a.redact_archive(
        &read_test(&a, std::slice::from_ref(&out_ref)),
        &out_ref,
        b"expired",
    )
    .expect("redact outbox");
    let op = SendResult {
        data: read_test(&a, std::slice::from_ref(&out_ref)).records[&out_ref]
            .data
            .clone(),
        reused: false,
    }
    .operation()
    .expect("decode op");
    assert_eq!(op.archive, b"expired");
    assert_eq!(op.status, "sent");
    assert_eq!(op.packets.len(), 1);

    // Inbox: original replaced; redelivery still matches digest and returns redacted archive.
    let mut in_req = Request::new(OP_INBOUND, b.core_key().unwrap());
    in_req.account = bob.account.clone();
    in_req.peer_identity = alice_bundle.identity.clone();
    in_req.binding = Some(binding);
    in_req.envelope = sent.envelope.clone();
    let received = apply_test(&core, &in_req);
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
    let candidate = ReceiveCandidate {
        account_id: String::new(),
        session_id: "alice".to_owned(),
        trust_id: "alice".to_owned(),
        session: received.session.as_bytes().to_vec(),
        account: received.account.as_bytes().to_vec(),
        archive: received.plaintext.as_bytes().to_vec(),
        envelope: sent_env_bytes,
        consumed_otk: key_id,
        context: context_for("alice"),
    };
    b.commit_receive(&receive_snap, "m1", &candidate)
        .expect("commit receive");

    let in_ref = Ref::new(INBOX, "m1");
    let stale = read_test(&b, std::slice::from_ref(&in_ref));
    b.redact_archive(&stale, &in_ref, b"expired")
        .expect("redact inbox");
    // Same snapshot is stale now: optimistic concurrency refuses it.
    assert_eq!(
        b.redact_archive(&stale, &in_ref, b"again"),
        Err(Error::Conflict)
    );
    let archive = b
        .commit_receive(&receive_snap, "m1", &candidate)
        .expect("redelivery");
    assert_eq!(archive, b"expired");

    let after = read_test(
        &b,
        &[Ref::new(SESSION, "alice"), Ref::new(ACCOUNT, "local")],
    );
    assert_eq!(after.records[&Ref::new(SESSION, "alice")].revision, 1);
    assert_eq!(after.records[&Ref::new(ACCOUNT, "local")].revision, 2);

    // Only existing inbox/outbox records in the snapshot can be redacted.
    for (bad_ref, bad_data) in [
        (Ref::new(SESSION, "alice"), b"x".as_slice()),
        (Ref::new(INBOX, "missing"), b"x".as_slice()),
        (in_ref, b"".as_slice()),
    ] {
        let snap = read_test(&b, std::slice::from_ref(&bad_ref));
        assert_eq!(
            b.redact_archive(&snap, &bad_ref, bad_data),
            Err(Error::Invalid)
        );
    }
}
