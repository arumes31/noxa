mod common;

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use common::{TempDir, apply_test, encode_envelope, gen_ed25519_key};
use noxa_admission::{
    Copy as AdmissionCopy, Manifest, Part, Receipt, Roster, Target, VERSION as ADMISSION_VERSION,
    digest as admission_digest, expected_binding, freeze,
};
use noxa_e2ee_durable::{
    ACCOUNT, CLAIM, DEVICE_PAIR_SCOPE, Error, INBOX, KeyClosure, LOGICAL, MAX_BATCH_BYTES,
    MAX_FANOUT, MAX_NAMESPACE_BYTES, MAX_READS, MAX_RECORD_BYTES, MAX_RECORDS, Namespace,
    OBLIGATION, OTKObligation, OUTBOX, PUBLICATION, ReceiveCandidate, Ref, SESSION, SendCandidate,
    SessionClaim, SessionContext, Store, TRANSITION, TRUST, attempt_id, encode_key_closure,
    encode_reset, identity_protection, lock_for_destroy, open_shared, probe_unlocked, session_ref,
};
use noxa_e2ee_ratchet::{
    Binding as RatchetBinding, Engine, Envelope as RatchetEnvelope, OP_INBOUND, OP_NEW_ACCOUNT,
    OP_OUTBOUND, OP_RETIRE_PRE_KEY, Request, VERSION as RATCHET_VERSION,
};
use noxa_olmdir::{
    Bundle, Key, PROTOCOL, RESET_VERSION, Reset, ResetReceipt, VERSION as OLMDIR_VERSION,
    publication_digest,
};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;

fn err_tag<T>(res: &Result<T, Error>) -> String {
    match res {
        Ok(_) => "ok".to_owned(),
        Err(Error::Conflict) => "conflict".to_owned(),
        Err(Error::Fenced) => "fenced".to_owned(),
        Err(Error::Revoked) => "revoked".to_owned(),
        Err(Error::Corrupt) => "corrupt".to_owned(),
        Err(Error::Exhausted) => "exhausted".to_owned(),
        Err(Error::Invalid) => "invalid".to_owned(),
        Err(Error::InUse) => "in_use".to_owned(),
        Err(Error::Unavailable) => "unavailable".to_owned(),
        Err(Error::Backend(msg)) => format!("other:{msg}"),
    }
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

#[derive(Serialize, Deserialize)]
struct WireRoster {
    principal: String,
    version: i64,
}

#[derive(Serialize, Deserialize)]
struct WireTarget {
    principal: String,
    device: String,
    account_epoch: i64,
    identity: String,
    #[serde(default, skip_serializing_if = "is_false")]
    local: bool,
}

fn is_false(b: &bool) -> bool {
    !*b
}

fn is_zero_i64(n: &i64) -> bool {
    *n == 0
}

#[derive(Serialize, Deserialize)]
struct WirePart {
    digest: String,
    length: i64,
}

#[derive(Serialize, Deserialize)]
struct WireManifest {
    version: String,
    server: String,
    sender: String,
    device: String,
    account_epoch: i64,
    attempt_id: String,
    logical_id: String,
    purpose: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    reference: String,
    scope: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    peer: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    conversation: String,
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    revision: i64,
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    epoch: i64,
    deadline: i64,
    #[serde(default)]
    rosters: Vec<WireRoster>,
    #[serde(default)]
    targets: Vec<WireTarget>,
    #[serde(default)]
    parts: Vec<WirePart>,
}

impl From<&Manifest> for WireManifest {
    fn from(m: &Manifest) -> Self {
        Self {
            version: m.version.clone(),
            server: m.server.clone(),
            sender: m.sender.clone(),
            device: m.device.clone(),
            account_epoch: m.account_epoch,
            attempt_id: m.attempt_id.clone(),
            logical_id: m.logical_id.clone(),
            purpose: m.purpose.clone(),
            reference: m.reference.clone(),
            scope: m.scope.clone(),
            peer: m.peer.clone(),
            conversation: m.conversation.clone(),
            revision: m.revision,
            epoch: m.epoch,
            deadline: m.deadline,
            rosters: m
                .rosters
                .iter()
                .map(|r| WireRoster {
                    principal: r.principal.clone(),
                    version: r.version,
                })
                .collect(),
            targets: m
                .targets
                .iter()
                .map(|t| WireTarget {
                    principal: t.principal.clone(),
                    device: t.device.clone(),
                    account_epoch: t.account_epoch,
                    identity: t.identity.clone(),
                    local: t.local,
                })
                .collect(),
            parts: m
                .parts
                .iter()
                .map(|p| WirePart {
                    digest: p.digest.clone(),
                    length: p.length,
                })
                .collect(),
        }
    }
}

impl From<WireManifest> for Manifest {
    fn from(w: WireManifest) -> Self {
        Self {
            version: w.version,
            server: w.server,
            sender: w.sender,
            device: w.device,
            account_epoch: w.account_epoch,
            attempt_id: w.attempt_id,
            logical_id: w.logical_id,
            purpose: w.purpose,
            reference: w.reference,
            scope: w.scope,
            peer: w.peer,
            conversation: w.conversation,
            revision: w.revision,
            epoch: w.epoch,
            deadline: w.deadline,
            rosters: w
                .rosters
                .into_iter()
                .map(|r| Roster {
                    principal: r.principal,
                    version: r.version,
                })
                .collect(),
            targets: w
                .targets
                .into_iter()
                .map(|t| Target {
                    principal: t.principal,
                    device: t.device,
                    account_epoch: t.account_epoch,
                    identity: t.identity,
                    local: t.local,
                })
                .collect(),
            parts: w
                .parts
                .into_iter()
                .map(|p| Part {
                    digest: p.digest,
                    length: p.length,
                })
                .collect(),
        }
    }
}

#[derive(Serialize, Deserialize)]
struct WireReceipt {
    state: String,
    attempt_id: String,
    digest: String,
    server: String,
    account_epoch: i64,
    logical_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    message_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    reason: String,
}

impl From<&Receipt> for WireReceipt {
    fn from(r: &Receipt) -> Self {
        Self {
            state: r.state.clone(),
            attempt_id: r.attempt_id.clone(),
            digest: r.digest.clone(),
            server: r.server.clone(),
            account_epoch: r.account_epoch,
            logical_id: r.logical_id.clone(),
            message_id: r.message_id.clone(),
            reason: r.reason.clone(),
        }
    }
}

impl From<WireReceipt> for Receipt {
    fn from(w: WireReceipt) -> Self {
        Self {
            state: w.state,
            attempt_id: w.attempt_id,
            digest: w.digest,
            server: w.server,
            account_epoch: w.account_epoch,
            logical_id: w.logical_id,
            message_id: w.message_id,
            reason: w.reason,
        }
    }
}

#[derive(Serialize, Deserialize)]
struct InteropArtifact {
    server: String,
    principal: String,
    device: String,
    peer: String,
    peer_device: String,
    core_key: String,
    bob_account: String,
    bob_identity: String,
    bob_otk_id: String,
    bob_otk_key: String,
    alice_identity: String,
    #[serde(default)]
    alice_signing: String,
    manifest: WireManifest,
    parts: Vec<String>,
    envelope: String,
    session_id: String,
    claim_id: String,
    receipt: WireReceipt,
    fresh_account: String,
    transition_bundle: Bundle,
    transition_reset: Reset,
    reset_receipt: ResetReceipt,
    key_closure: KeyClosure,
    closure_key_id: String,
    closure_pub_key: String,
    retired_account: String,
}

fn verify_go_interop(in_dir: &Path, core: &Engine) {
    let raw = fs::read_to_string(in_dir.join("go_durable.json")).expect("read go_durable.json");
    let art: InteropArtifact = serde_json::from_str(&raw).expect("parse go_durable.json");
    let core_key = STANDARD.decode(&art.core_key).expect("decode core_key");
    let env_bytes = STANDARD.decode(&art.envelope).expect("decode envelope");
    let parts: Vec<Vec<u8>> = art
        .parts
        .iter()
        .map(|p| STANDARD.decode(p).expect("decode part"))
        .collect();
    let manifest: Manifest = art.manifest.into();
    let receipt: Receipt = art.receipt.into();

    // 1. Decrypt Go's Olm envelope and CommitReceive on Bob's Rust durable store.
    let env: RatchetEnvelope = serde_json::from_slice(&env_bytes).expect("parse ratchet env");
    let mut in_req = Request::new(OP_INBOUND, core_key);
    in_req.account = art.bob_account.clone();
    in_req.peer_identity = art.alice_identity.clone();
    in_req.binding = Some(env.binding.clone());
    in_req.envelope = Some(env);
    let inb = apply_test(core, &in_req);
    assert_eq!(inb.plaintext, "hello from go durable");

    let tmp = TempDir::new("golden-go-interop");
    let bob_ns = Namespace::new(&art.server, &art.peer, &art.peer_device);
    let bob_store = Store::open(
        tmp.path().join("bob"),
        bob_ns,
        identity_protection(&[3u8; 32]),
        Duration::ZERO,
    )
    .expect("open bob");
    let sn = bob_store
        .read(&[Ref::new(TRUST, &art.principal)])
        .expect("read");
    bob_store
        .set_trust(&sn, &art.principal, b"verified-alice", false)
        .expect("trust");
    let sn = bob_store.read(&[Ref::new(ACCOUNT, "local")]).expect("read");
    let mut bob_otks = BTreeMap::new();
    bob_otks.insert(
        art.bob_otk_id.clone(),
        OTKObligation {
            publication_id: "pub-bob".to_owned(),
            key_id: art.bob_otk_id.clone(),
            public_key: art.bob_otk_key.clone(),
            expires_at: 1_900_000_000,
            ..OTKObligation::default()
        },
    );
    bob_store
        .commit_publication(
            &sn,
            "pub-bob",
            art.bob_account.as_bytes(),
            b"bob-signed",
            &bob_otks,
        )
        .expect("bob pub");
    let sn = bob_store
        .read(&[
            Ref::new(TRUST, &art.principal),
            Ref::new(SESSION, session_ref(&art.session_id)),
            Ref::new(ACCOUNT, "local"),
            Ref::new(OBLIGATION, &art.bob_otk_id),
        ])
        .expect("read");
    let got = bob_store
        .commit_receive(
            &sn,
            "go-msg-1",
            &ReceiveCandidate {
                account_id: String::new(),
                session_id: session_ref(&art.session_id),
                trust_id: art.principal.clone(),
                session: inb.session.as_bytes().to_vec(),
                account: inb.account.as_bytes().to_vec(),
                archive: inb.plaintext.as_bytes().to_vec(),
                envelope: env_bytes.clone(),
                consumed_otk: art.bob_otk_id.clone(),
                context: SessionContext {
                    local_account_id: "local".to_owned(),
                    local_epoch: 1,
                    peer_epoch: 1,
                    peer_principal: art.principal.clone(),
                    peer_device: art.device.clone(),
                    peer_identity: art.alice_identity.clone(),
                    scope: DEVICE_PAIR_SCOPE.to_owned(),
                    protocol: "noxa-olm-v1".to_owned(),
                },
            },
        )
        .expect("rust CommitReceive on Go envelope");
    assert_eq!(got, b"hello from go durable");

    // 2. Verify Go's KeyClosure, Manifest/Parts/Receipt, Bundle/Reset/ResetReceipt
    //    on Alice's Rust durable store.
    let alice_ns = Namespace::new(&art.server, &art.principal, &art.device);
    let alice_store = Store::open(
        tmp.path().join("alice"),
        alice_ns,
        identity_protection(&[4u8; 32]),
        Duration::ZERO,
    )
    .expect("open alice");
    let sn = alice_store
        .read(&[Ref::new(TRUST, &art.peer)])
        .expect("read");
    alice_store
        .set_trust(&sn, &art.peer, b"verified-bob", false)
        .expect("trust");
    let sn = alice_store
        .read(&[Ref::new(ACCOUNT, "local")])
        .expect("read");
    let mut alice_otks = BTreeMap::new();
    alice_otks.insert(
        art.closure_key_id.clone(),
        OTKObligation {
            publication_id: "pub-alice".to_owned(),
            key_id: art.closure_key_id.clone(),
            public_key: art.closure_pub_key.clone(),
            expires_at: 1_900_000_000,
            ..OTKObligation::default()
        },
    );
    alice_store
        .commit_publication(
            &sn,
            "pub-alice",
            art.bob_account.as_bytes(),
            b"alice-signed",
            &alice_otks,
        )
        .expect("alice pub");

    let sn = alice_store
        .read(&[
            Ref::new(ACCOUNT, "local"),
            Ref::new(OBLIGATION, &art.closure_key_id),
        ])
        .expect("read");
    let mut proofs = BTreeMap::new();
    proofs.insert(art.closure_key_id.clone(), art.key_closure);
    alice_store
        .retire_unsubmitted_keys(&sn, "local", art.retired_account.as_bytes(), &proofs)
        .expect("rust RetireUnsubmittedKeys on Go KeyClosure");

    let sn = alice_store
        .read(&[
            Ref::new(TRUST, &art.peer),
            Ref::new(SESSION, session_ref(&art.session_id)),
            Ref::new(LOGICAL, &manifest.logical_id),
        ])
        .expect("read");
    alice_store
        .commit_attempt(
            &sn,
            manifest.clone(),
            parts,
            &[SendCandidate {
                session_id: session_ref(&art.session_id),
                trust_id: art.peer.clone(),
                state: b"go-session-state".to_vec(),
                envelope: env_bytes,
                context: SessionContext {
                    local_account_id: "local".to_owned(),
                    local_epoch: 1,
                    peer_epoch: 1,
                    peer_principal: art.peer.clone(),
                    peer_device: art.peer_device.clone(),
                    peer_identity: art.bob_identity.clone(),
                    scope: DEVICE_PAIR_SCOPE.to_owned(),
                    protocol: "noxa-olm-v1".to_owned(),
                },
                claim: Some(SessionClaim {
                    claim_id: art.claim_id.clone(),
                    claim_until: 1_900_000_000,
                }),
                ..SendCandidate::default()
            }],
            b"go-archive",
        )
        .expect("rust CommitAttempt on Go Manifest/Parts");

    let aid = attempt_id(&manifest);
    let sn = alice_store
        .read(&[
            Ref::new(OUTBOX, &aid),
            Ref::new(LOGICAL, &manifest.logical_id),
        ])
        .expect("read");
    alice_store
        .apply_attempt_result(&sn, &aid, &receipt)
        .expect("rust ApplyAttemptResult on Go Receipt");

    let sn = alice_store.read(&[]).expect("read");
    let tk = &art.transition_bundle.one_time_keys[0];
    let mut tr_otks = BTreeMap::new();
    tr_otks.insert(
        "new-otk".to_owned(),
        OTKObligation {
            account_id: "epoch-2".to_owned(),
            account_epoch: 2,
            publication_id: art.transition_reset.transition_id.clone(),
            key_id: tk.id.clone(),
            public_key: tk.key.clone(),
            expires_at: art.transition_bundle.expires_at,
            ..OTKObligation::default()
        },
    );
    alice_store
        .prepare_account_transition(
            &sn,
            "epoch-2",
            art.fresh_account.as_bytes(),
            &art.transition_reset,
            &art.transition_bundle,
            &tr_otks,
        )
        .expect("rust PrepareAccountTransition on Go Reset/Bundle");
    let sn = alice_store
        .read(&[Ref::new(TRANSITION, &art.transition_reset.transition_id)])
        .expect("read");
    alice_store
        .promote_account(&sn, &art.transition_reset.transition_id, &art.reset_receipt)
        .expect("rust PromoteAccount on Go ResetReceipt");
}

fn write_rust_interop(out_dir: &Path, core: &Engine) {
    let server = format!("tls-sha256:{}", "a".repeat(64));
    let h_key = vec![56u8; 32];
    let mut req2 = Request::new(OP_NEW_ACCOUNT, h_key.clone());
    req2.count = 2;
    let r_alice = apply_test(core, &req2);
    let mut req1 = Request::new(OP_NEW_ACCOUNT, h_key.clone());
    req1.count = 1;
    let r_bob = apply_test(core, &req1);
    let r_fresh = apply_test(core, &req1);

    let r_alice_b = r_alice.bundle.as_ref().unwrap();
    let r_bob_b = r_bob.bundle.as_ref().unwrap();
    let r_fresh_b = r_fresh.bundle.as_ref().unwrap();

    let mut ret_req = Request::new(OP_RETIRE_PRE_KEY, h_key.clone());
    ret_req.account = r_alice.account.clone();
    ret_req.one_time_key = r_alice_b.one_time_keys[0].key.clone();
    let r_ret = apply_test(core, &ret_req);

    let mut m = Manifest {
        version: ADMISSION_VERSION.to_owned(),
        server: server.clone(),
        sender: "alice".to_owned(),
        device: "alice-dev".to_owned(),
        account_epoch: 1,
        attempt_id: "1".to_owned(),
        logical_id: "rust-to-go-1".to_owned(),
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
                device: "alice-dev".to_owned(),
                account_epoch: 1,
                identity: r_alice_b.identity.clone(),
                local: true,
            },
            Target {
                principal: "bob".to_owned(),
                device: "bob-dev".to_owned(),
                account_epoch: 1,
                identity: r_bob_b.identity.clone(),
                local: false,
            },
        ],
        ..Manifest::default()
    };
    let bind = to_ratchet_binding(expected_binding(&m, &m.targets[1]));
    let mut out_req = Request::new(OP_OUTBOUND, h_key.clone());
    out_req.account = r_alice.account.clone();
    out_req.peer_identity = r_bob_b.identity.clone();
    out_req.one_time_key = r_bob_b.one_time_keys[0].key.clone();
    out_req.binding = Some(bind);
    out_req.plaintext = "hello from rust durable".to_owned();
    let r_out = apply_test(core, &out_req);
    let r_env = encode_envelope(r_out.envelope.as_ref().unwrap());
    let r_parts = freeze(
        &mut m,
        &[AdmissionCopy {
            principal: "bob".to_owned(),
            device: "bob-dev".to_owned(),
            account_epoch: 1,
            session_id: r_out.session_id.clone(),
            claim_id: "rust-claim-1".to_owned(),
            envelope: Some(r_env.clone()),
        }],
    )
    .expect("freeze");
    let r_mb = m.bytes().expect("manifest bytes");
    let r_rcpt = Receipt {
        state: "accepted".to_owned(),
        attempt_id: m.attempt_id.clone(),
        digest: admission_digest(&r_mb),
        server: server.clone(),
        account_epoch: 1,
        logical_id: m.logical_id.clone(),
        message_id: "rust-msg-1".to_owned(),
        reason: String::new(),
    };
    let dev_priv = gen_ed25519_key(43);
    let now = 1_800_000_000i64;
    let r_bundle = Bundle {
        version: OLMDIR_VERSION.to_owned(),
        protocol: PROTOCOL.to_owned(),
        server: server.clone(),
        principal: "alice".to_owned(),
        device_id: "alice-dev".to_owned(),
        account_epoch: 2,
        generation: 2,
        issued_at: now,
        expires_at: now + 3600,
        identity: r_fresh_b.identity.clone(),
        signing: r_fresh_b.signing.clone(),
        one_time_keys: vec![Key {
            id: r_fresh_b.one_time_keys[0].id.clone(),
            key: r_fresh_b.one_time_keys[0].key.clone(),
        }],
        signature: Vec::new(),
    }
    .sign(&dev_priv)
    .expect("sign bundle");
    let r_pub_digest = publication_digest(&r_bundle).expect("pub digest");
    let r_reset = Reset {
        version: RESET_VERSION.to_owned(),
        server: server.clone(),
        principal: "alice".to_owned(),
        device: "alice-dev".to_owned(),
        transition_id: "rust-tr-2".to_owned(),
        old_epoch: 1,
        old_identity: r_alice_b.identity.clone(),
        old_signing: r_alice_b.signing.clone(),
        new_epoch: 2,
        new_identity: r_bundle.identity.clone(),
        new_signing: r_bundle.signing.clone(),
        generation: 2,
        publication_digest: r_pub_digest.clone(),
        reason: "restored".to_owned(),
        signature: Vec::new(),
    }
    .sign(&dev_priv)
    .expect("sign reset");
    let r_reset_rcpt = ResetReceipt {
        server: server.clone(),
        device: "alice-dev".to_owned(),
        transition_id: r_reset.transition_id.clone(),
        account_epoch: 2,
        digest: admission_digest(&encode_reset(&r_reset)),
        publication_digest: r_pub_digest,
    };
    let mut r_closure = KeyClosure {
        server: server.clone(),
        device: "alice-dev".to_owned(),
        account_epoch: 1,
        key_id: r_alice_b.one_time_keys[0].id.clone(),
        state: "closed".to_owned(),
        proof: String::new(),
    };
    r_closure.proof = admission_digest(&encode_key_closure(&r_closure));

    let art = InteropArtifact {
        server,
        principal: "alice".to_owned(),
        device: "alice-dev".to_owned(),
        peer: "bob".to_owned(),
        peer_device: "bob-dev".to_owned(),
        core_key: STANDARD.encode(&h_key),
        bob_account: r_bob.account.clone(),
        bob_identity: r_bob_b.identity.clone(),
        bob_otk_id: r_bob_b.one_time_keys[0].id.clone(),
        bob_otk_key: r_bob_b.one_time_keys[0].key.clone(),
        alice_identity: r_alice_b.identity.clone(),
        alice_signing: r_alice_b.signing.clone(),
        manifest: WireManifest::from(&m),
        parts: r_parts.iter().map(|p| STANDARD.encode(p)).collect(),
        envelope: STANDARD.encode(&r_env),
        session_id: r_out.session_id.clone(),
        claim_id: "rust-claim-1".to_owned(),
        receipt: WireReceipt::from(&r_rcpt),
        fresh_account: r_fresh.account.clone(),
        transition_bundle: r_bundle,
        transition_reset: r_reset,
        reset_receipt: r_reset_rcpt,
        key_closure: r_closure,
        closure_key_id: r_alice_b.one_time_keys[0].id.clone(),
        closure_pub_key: r_alice_b.one_time_keys[0].key.clone(),
        retired_account: r_ret.account.clone(),
    };
    let data = serde_json::to_vec_pretty(&art).expect("encode rust_durable.json");
    fs::write(out_dir.join("rust_durable.json"), data).expect("write rust_durable.json");
}

#[test]
fn golden() {
    let expected: Vec<&str> = include_str!("../../../golden/e2ee-durable/golden.txt")
        .lines()
        .collect();
    let mut actual: Vec<String> = Vec::with_capacity(expected.len());

    // 1. Constants & error texts.
    actual.push(format!(
        "const\t{ACCOUNT}\t{SESSION}\t{TRUST}\t{OUTBOX}\t{INBOX}\t{PUBLICATION}\t{CLAIM}\t{OBLIGATION}\t{LOGICAL}\t{TRANSITION}\t{DEVICE_PAIR_SCOPE}\t{MAX_FANOUT}\t{MAX_READS}\t{MAX_RECORD_BYTES}\t{MAX_BATCH_BYTES}\t{MAX_NAMESPACE_BYTES}\t{MAX_RECORDS}"
    ));
    actual.push(format!(
        "errors\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
        Error::Conflict,
        Error::Fenced,
        Error::Revoked,
        Error::Corrupt,
        Error::Exhausted,
        Error::Invalid,
        Error::InUse,
        Error::Unavailable
    ));
    actual.push(format!(
        "helpers\t{}\t{}",
        session_ref("abc"),
        attempt_id(&Manifest {
            account_epoch: 3,
            attempt_id: "42".to_owned(),
            ..Manifest::default()
        })
    ));

    let tmp = TempDir::new("golden-e2ee-durable");
    let server = format!("tls-sha256:{}", "a".repeat(64));
    let ns_alice = Namespace::new(&server, "alice", "alice-dev");
    let ns_bob = Namespace::new(&server, "bob", "bob-dev");
    let prot = identity_protection(&[7u8; 32]);

    // 2. Open validation & protection errors.
    let e_short = Store::open(
        tmp.path().join("bad"),
        ns_alice.clone(),
        identity_protection(&[0u8; 31]),
        Duration::ZERO,
    );
    let e_bad_ns = Store::open(
        tmp.path().join("bad"),
        Namespace::new("", "alice", "d"),
        prot.clone(),
        Duration::ZERO,
    );
    actual.push(format!(
        "open_errors\t{}\t{}",
        err_tag(&e_short),
        err_tag(&e_bad_ns)
    ));

    // 3. Interrupted first initialization retries cleanly.
    let retry_dir = tmp.path().join("retry-init");
    let fail_prot = prot
        .clone()
        .with_seal(|_| Err(Error::Backend("vault unavailable".to_owned())));
    let e_fail = Store::open(&retry_dir, ns_alice.clone(), fail_prot, Duration::ZERO);
    let retry_store = Store::open(&retry_dir, ns_alice.clone(), prot.clone(), Duration::ZERO);
    let retry_str = retry_store
        .as_ref()
        .map(ToString::to_string)
        .unwrap_or_default();
    actual.push(format!(
        "init_retry\t{}\t{}\t{}",
        e_fail.is_err(),
        err_tag(&retry_store),
        retry_str
    ));
    if let Ok(s) = retry_store {
        let _ = s.close();
    }

    // 4. Open Alice and Bob stores + real ratchet engine.
    let alice_dir = tmp.path().join("alice");
    let bob_dir = tmp.path().join("bob");
    let alice_store = Store::open(&alice_dir, ns_alice.clone(), prot.clone(), Duration::ZERO)
        .expect("open alice");
    let bob_store = Store::open(
        &bob_dir,
        ns_bob,
        identity_protection(&[8u8; 32]),
        Duration::ZERO,
    )
    .expect("open bob");
    let core = Engine::new();

    let mut req_a = Request::new(OP_NEW_ACCOUNT, alice_store.core_key().unwrap());
    req_a.count = 2;
    let alice_acc = apply_test(&core, &req_a);
    let mut req_b = Request::new(OP_NEW_ACCOUNT, bob_store.core_key().unwrap());
    req_b.count = 2;
    let bob_acc = apply_test(&core, &req_b);
    let alice_b = alice_acc.bundle.as_ref().unwrap();
    let bob_b = bob_acc.bundle.as_ref().unwrap();

    // 5. CommitPublication + idempotent retry + fenced wrong account.
    let sn = alice_store.read(&[Ref::new(ACCOUNT, "local")]).unwrap();
    let ak0 = &alice_b.one_time_keys[0];
    let ak1 = &alice_b.one_time_keys[1];
    let mut a_otks = BTreeMap::new();
    a_otks.insert(
        ak0.id.clone(),
        OTKObligation {
            publication_id: "pub-1".to_owned(),
            key_id: ak0.id.clone(),
            public_key: ak0.key.clone(),
            expires_at: 1_900_000_000,
            ..OTKObligation::default()
        },
    );
    a_otks.insert(
        ak1.id.clone(),
        OTKObligation {
            publication_id: "pub-1".to_owned(),
            key_id: ak1.id.clone(),
            public_key: ak1.key.clone(),
            expires_at: 1_900_000_000,
            ..OTKObligation::default()
        },
    );
    let pub_res = alice_store.commit_publication(
        &sn,
        "pub-1",
        alice_acc.account.as_bytes(),
        b"alice-signed-pub",
        &a_otks,
    );
    let mut retry_otks = BTreeMap::new();
    retry_otks.insert(ak0.id.clone(), a_otks[&ak0.id].clone());
    let pub_retry =
        alice_store.commit_publication(&sn, "pub-1", b"ignored", b"changed", &retry_otks);
    let sn_wrong = alice_store.read(&[Ref::new(ACCOUNT, "other")]).unwrap();
    let mut wrong_otks = BTreeMap::new();
    wrong_otks.insert(
        "k".to_owned(),
        OTKObligation {
            publication_id: "pub-other".to_owned(),
            ..OTKObligation::default()
        },
    );
    let pub_fenced = alice_store.commit_publication_for_account(
        &sn_wrong,
        "other",
        "pub-other",
        b"acc",
        b"sig",
        &wrong_otks,
    );
    let pub_bytes = pub_res.as_ref().unwrap();
    assert_eq!(pub_bytes, pub_retry.as_ref().unwrap());
    actual.push(format!(
        "publication\t{}\t{}\t{}\t{}",
        err_tag(&pub_res),
        String::from_utf8_lossy(pub_bytes),
        err_tag(&pub_retry),
        err_tag(&pub_fenced)
    ));

    let sn_b = bob_store.read(&[Ref::new(ACCOUNT, "local")]).unwrap();
    let bk0 = &bob_b.one_time_keys[0];
    let mut b_otks = BTreeMap::new();
    b_otks.insert(
        bk0.id.clone(),
        OTKObligation {
            publication_id: "pub-bob".to_owned(),
            key_id: bk0.id.clone(),
            public_key: bk0.key.clone(),
            expires_at: 1_900_000_000,
            ..OTKObligation::default()
        },
    );
    bob_store
        .commit_publication(
            &sn_b,
            "pub-bob",
            bob_acc.account.as_bytes(),
            b"bob-signed-pub",
            &b_otks,
        )
        .unwrap();

    // 6. SetTrust + CommitSend + immutable retry + stale CAS + RetrySend + PendingRefs + Ack.
    let sn = alice_store.read(&[Ref::new(TRUST, "bob")]).unwrap();
    alice_store
        .set_trust(&sn, "bob", b"verified-bob", false)
        .unwrap();
    let sn_b = bob_store.read(&[Ref::new(TRUST, "alice")]).unwrap();
    bob_store
        .set_trust(&sn_b, "alice", b"verified-alice", false)
        .unwrap();
    let binding = RatchetBinding {
        server: server.clone(),
        conversation: "alice:bob".to_owned(),
        sender: "alice".to_owned(),
        sender_device: "alice-dev".to_owned(),
        recipient: "bob".to_owned(),
        recipient_device: "bob-dev".to_owned(),
        message_id: "dm-1".to_owned(),
        purpose: "message".to_owned(),
    };
    let mut out_req = Request::new(OP_OUTBOUND, alice_store.core_key().unwrap());
    out_req.account = alice_acc.account.clone();
    out_req.peer_identity = bob_b.identity.clone();
    out_req.one_time_key = bk0.key.clone();
    out_req.binding = Some(binding.clone());
    out_req.plaintext = "hello bob".to_owned();
    let sent = apply_test(&core, &out_req);
    let env_bytes = encode_envelope(sent.envelope.as_ref().unwrap());
    let bob_ctx = SessionContext {
        local_account_id: "local".to_owned(),
        local_epoch: 1,
        peer_epoch: 1,
        peer_principal: "bob".to_owned(),
        peer_device: "bob-dev".to_owned(),
        peer_identity: bob_b.identity.clone(),
        scope: DEVICE_PAIR_SCOPE.to_owned(),
        protocol: "noxa-olm-v1".to_owned(),
    };
    let sn = alice_store
        .read(&[Ref::new(TRUST, "bob"), Ref::new(SESSION, "dm-bob")])
        .unwrap();
    let send_res = alice_store.commit_send(
        &sn,
        "dm-1",
        &[SendCandidate {
            session_id: "dm-bob".to_owned(),
            trust_id: "bob".to_owned(),
            state: sent.session.as_bytes().to_vec(),
            envelope: env_bytes.clone(),
            context: bob_ctx.clone(),
            ..SendCandidate::default()
        }],
        b"hello bob",
    );
    let retry_res = alice_store.commit_send(
        &sn,
        "dm-1",
        &[SendCandidate {
            session_id: "dm-bob".to_owned(),
            trust_id: "bob".to_owned(),
            state: b"other".to_vec(),
            envelope: b"other".to_vec(),
            context: bob_ctx.clone(),
            ..SendCandidate::default()
        }],
        b"changed",
    );
    let stale_res = alice_store.commit_send(
        &sn,
        "dm-2",
        &[SendCandidate {
            session_id: "dm-bob".to_owned(),
            trust_id: "bob".to_owned(),
            state: sent.session.as_bytes().to_vec(),
            envelope: env_bytes.clone(),
            context: bob_ctx.clone(),
            ..SendCandidate::default()
        }],
        b"hello bob",
    );
    let retry_send_res = alice_store.retry_send(sn.fence, "dm-1");
    let p_refs = alice_store.pending_refs(OUTBOX, "", 10).unwrap();
    let sn_out = alice_store.read(&[Ref::new(OUTBOX, "dm-1")]).unwrap();
    let e_redact_unsent =
        alice_store.redact_archive(&sn_out, &Ref::new(OUTBOX, "dm-1"), b"redacted");
    let sn_ack = alice_store.read(&[Ref::new(OUTBOX, "dm-1")]).unwrap();
    let e_ack = alice_store.ack(&sn_ack, "dm-1");
    let sn_redact = alice_store.read(&[Ref::new(OUTBOX, "dm-1")]).unwrap();
    let e_redact_sent =
        alice_store.redact_archive(&sn_redact, &Ref::new(OUTBOX, "dm-1"), b"redacted");
    let sr = send_res.as_ref().unwrap();
    let rr = retry_res.as_ref().unwrap();
    assert_eq!(retry_send_res.as_ref().unwrap().data, sr.data);
    actual.push(format!(
        "send_flow\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
        err_tag(&send_res),
        sr.reused,
        err_tag(&retry_res),
        rr.reused,
        sr.data == rr.data,
        err_tag(&stale_res),
        err_tag(&retry_send_res),
        p_refs.len(),
        p_refs[0].id,
        err_tag(&e_redact_unsent),
        err_tag(&e_ack),
        err_tag(&e_redact_sent)
    ));

    // 7. CommitReceive + duplicate dedup + tampered conflict + RedactArchive inbox.
    let mut in_req = Request::new(OP_INBOUND, bob_store.core_key().unwrap());
    in_req.account = bob_acc.account.clone();
    in_req.peer_identity = alice_b.identity.clone();
    in_req.binding = Some(binding);
    in_req.envelope = sent.envelope.clone();
    let inb = apply_test(&core, &in_req);
    let alice_ctx = SessionContext {
        local_account_id: "local".to_owned(),
        local_epoch: 1,
        peer_epoch: 1,
        peer_principal: "alice".to_owned(),
        peer_device: "alice-dev".to_owned(),
        peer_identity: alice_b.identity.clone(),
        scope: DEVICE_PAIR_SCOPE.to_owned(),
        protocol: "noxa-olm-v1".to_owned(),
    };
    let sn_b = bob_store
        .read(&[
            Ref::new(TRUST, "alice"),
            Ref::new(SESSION, "dm-alice"),
            Ref::new(ACCOUNT, "local"),
            Ref::new(OBLIGATION, &bk0.id),
        ])
        .unwrap();
    let mut recv_cand = ReceiveCandidate {
        account_id: String::new(),
        session_id: "dm-alice".to_owned(),
        trust_id: "alice".to_owned(),
        session: inb.session.as_bytes().to_vec(),
        account: inb.account.as_bytes().to_vec(),
        archive: inb.plaintext.as_bytes().to_vec(),
        envelope: env_bytes,
        consumed_otk: bk0.id.clone(),
        context: alice_ctx,
    };
    let arch1 = bob_store.commit_receive(&sn_b, "dm-1", &recv_cand);
    recv_cand.archive = b"spoofed".to_vec();
    let arch_dup = bob_store.commit_receive(&sn_b, "dm-1", &recv_cand);
    let mut recv_bad = recv_cand.clone();
    recv_bad.envelope = b"tampered-ciphertext".to_vec();
    let recv_conflict = bob_store.commit_receive(&sn_b, "dm-1", &recv_bad);
    let sn_in = bob_store.read(&[Ref::new(INBOX, "dm-1")]).unwrap();
    let e_in_redact = bob_store.redact_archive(&sn_in, &Ref::new(INBOX, "dm-1"), b"expired");
    let arch_after = bob_store.commit_receive(&sn_b, "dm-1", &recv_cand);
    actual.push(format!(
        "recv_flow\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
        err_tag(&arch1),
        String::from_utf8_lossy(arch1.as_ref().unwrap()),
        err_tag(&arch_dup),
        String::from_utf8_lossy(arch_dup.as_ref().unwrap()),
        err_tag(&recv_conflict),
        err_tag(&e_in_redact),
        err_tag(&arch_after),
        String::from_utf8_lossy(arch_after.as_ref().unwrap())
    ));

    // 8. Session replacement & delayed receive on retired session.
    let sn = alice_store
        .read(&[
            Ref::new(TRUST, "bob"),
            Ref::new(SESSION, "dm-bob"),
            Ref::new(SESSION, "dm-bob-2"),
        ])
        .unwrap();
    let e_replace = alice_store.commit_send(
        &sn,
        "dm-rep",
        &[SendCandidate {
            session_id: "dm-bob-2".to_owned(),
            replaces: "dm-bob".to_owned(),
            trust_id: "bob".to_owned(),
            state: b"state-2".to_vec(),
            envelope: b"env-2".to_vec(),
            context: bob_ctx.clone(),
            ..SendCandidate::default()
        }],
        b"replaced",
    );
    let sn_old = alice_store
        .read(&[Ref::new(TRUST, "bob"), Ref::new(SESSION, "dm-bob")])
        .unwrap();
    let e_retired_send = alice_store.commit_send(
        &sn_old,
        "dm-old",
        &[SendCandidate {
            session_id: "dm-bob".to_owned(),
            trust_id: "bob".to_owned(),
            state: b"s".to_vec(),
            envelope: b"e".to_vec(),
            context: bob_ctx.clone(),
            ..SendCandidate::default()
        }],
        b"fail",
    );
    let e_late_recv = alice_store.commit_receive(
        &sn_old,
        "late-1",
        &ReceiveCandidate {
            account_id: String::new(),
            session_id: "dm-bob".to_owned(),
            trust_id: "bob".to_owned(),
            session: b"s-late".to_vec(),
            account: Vec::new(),
            archive: b"late".to_vec(),
            envelope: b"e-late".to_vec(),
            consumed_otk: String::new(),
            context: bob_ctx.clone(),
        },
    );
    actual.push(format!(
        "replace_retire\t{}\t{}\t{}",
        err_tag(&e_replace),
        err_tag(&e_retired_send),
        err_tag(&e_late_recv)
    ));

    // 9. ReserveClaim + Admission CommitAttempt + Accept + NoteRetired + ForgetReceived.
    let sn = alice_store.read(&[Ref::new(TRUST, "bob")]).unwrap();
    let cl1 = alice_store.reserve_claim(&sn, "claim-1", "bob", b"claim-req-1");
    let cl2 = alice_store.reserve_claim(&sn, "claim-1", "bob", b"claim-req-different");
    actual.push(format!(
        "claim\t{}\t{}\t{}\t{}",
        err_tag(&cl1),
        String::from_utf8_lossy(cl1.as_ref().unwrap()),
        err_tag(&cl2),
        cl1.as_ref().unwrap() == cl2.as_ref().unwrap()
    ));

    let mut m1 = Manifest {
        version: ADMISSION_VERSION.to_owned(),
        server: server.clone(),
        sender: "alice".to_owned(),
        device: "alice-dev".to_owned(),
        account_epoch: 1,
        attempt_id: "1".to_owned(),
        logical_id: "log-1".to_owned(),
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
                device: "alice-dev".to_owned(),
                account_epoch: 1,
                identity: alice_b.identity.clone(),
                local: true,
            },
            Target {
                principal: "bob".to_owned(),
                device: "bob-dev".to_owned(),
                account_epoch: 1,
                identity: bob_b.identity.clone(),
                local: false,
            },
        ],
        ..Manifest::default()
    };
    let adm_env = serde_json::to_vec(&RatchetEnvelope {
        version: RATCHET_VERSION.to_owned(),
        session_id: "pair1".to_owned(),
        binding: to_ratchet_binding(expected_binding(&m1, &m1.targets[1])),
        message: RawValue::from_string(r#"{"type":0,"body":"cipher"}"#.to_owned()).unwrap(),
    })
    .unwrap();
    let parts1 = freeze(
        &mut m1,
        &[AdmissionCopy {
            principal: "bob".to_owned(),
            device: "bob-dev".to_owned(),
            account_epoch: 1,
            session_id: "pair1".to_owned(),
            claim_id: "claim-1".to_owned(),
            envelope: Some(adm_env.clone()),
        }],
    )
    .unwrap();
    let sn = alice_store
        .read(&[
            Ref::new(TRUST, "bob"),
            Ref::new(SESSION, "olm:pair1"),
            Ref::new(LOGICAL, "log-1"),
        ])
        .unwrap();
    let e_att1 = alice_store.commit_attempt(
        &sn,
        m1.clone(),
        parts1,
        &[SendCandidate {
            session_id: "olm:pair1".to_owned(),
            trust_id: "bob".to_owned(),
            state: b"st-1".to_vec(),
            envelope: adm_env,
            context: bob_ctx,
            claim: Some(SessionClaim {
                claim_id: "claim-1".to_owned(),
                claim_until: 1_900_000_000,
            }),
            ..SendCandidate::default()
        }],
        b"adm-archive",
    );
    let aid1 = attempt_id(&m1);
    let meta1 = alice_store.attempt_status_request(sn.fence, &aid1);
    let mb1 = m1.bytes().unwrap();
    let rcpt1 = Receipt {
        state: "accepted".to_owned(),
        attempt_id: m1.attempt_id.clone(),
        digest: admission_digest(&mb1),
        server: server.clone(),
        account_epoch: 1,
        logical_id: m1.logical_id.clone(),
        message_id: "srv-msg-1".to_owned(),
        reason: String::new(),
    };
    let sn_apply = alice_store
        .read(&[Ref::new(OUTBOX, &aid1), Ref::new(LOGICAL, &m1.logical_id)])
        .unwrap();
    let e_apply1 = alice_store.apply_attempt_result(&sn_apply, &aid1, &rcpt1);
    let ack1 = alice_store.attempt_retirement_request(sn_apply.fence, &aid1);
    let sn_note = alice_store.read(&[Ref::new(OUTBOX, &aid1)]).unwrap();
    let e_note = alice_store.note_retired(&sn_note, &aid1);
    let auth_after_note = alice_store.account_authority(sn_note.fence).unwrap();
    actual.push(format!(
        "admission\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
        err_tag(&e_att1),
        err_tag(&meta1),
        meta1.as_ref().unwrap().digest == rcpt1.digest,
        err_tag(&e_apply1),
        err_tag(&ack1),
        ack1.as_ref().unwrap().digest == rcpt1.digest,
        err_tag(&e_note),
        auth_after_note.retired.through,
        auth_after_note.retired.has(1)
    ));

    let sn_f = alice_store.read(&[]).unwrap();
    let e_forget_bound = alice_store.forget_retired_controls(sn_f.fence, "", 0);
    let e_forget_recv = alice_store.forget_received(&sn_f, "late-1");
    actual.push(format!(
        "forget\t{}\t{}",
        err_tag(&e_forget_bound),
        err_tag(&e_forget_recv)
    ));

    // 10. RetireUnsubmittedKeys with exact KeyClosure proof.
    let mut ret_req = Request::new(OP_RETIRE_PRE_KEY, alice_store.core_key().unwrap());
    ret_req.account = alice_acc.account.clone();
    ret_req.one_time_key = ak0.key.clone();
    let retired_acc = apply_test(&core, &ret_req);
    let mut closure = KeyClosure {
        server: server.clone(),
        device: "alice-dev".to_owned(),
        account_epoch: 1,
        key_id: ak0.id.clone(),
        state: "closed".to_owned(),
        proof: String::new(),
    };
    closure.proof = admission_digest(&encode_key_closure(&closure));
    let mut proofs = BTreeMap::new();
    proofs.insert(ak0.id.clone(), closure);
    let sn_ret = alice_store
        .read(&[Ref::new(ACCOUNT, "local"), Ref::new(OBLIGATION, &ak0.id)])
        .unwrap();
    let e_retire_key = alice_store.retire_unsubmitted_keys(
        &sn_ret,
        "local",
        retired_acc.account.as_bytes(),
        &proofs,
    );
    let sn_ret2 = alice_store
        .read(&[Ref::new(ACCOUNT, "local"), Ref::new(OBLIGATION, &ak0.id)])
        .unwrap();
    let e_retire_dup = alice_store.retire_unsubmitted_keys(
        &sn_ret2,
        "local",
        retired_acc.account.as_bytes(),
        &proofs,
    );
    actual.push(format!(
        "retire_key\t{}\t{}",
        err_tag(&e_retire_key),
        err_tag(&e_retire_dup)
    ));

    // 11. PrepareRecoveryTransition + Abandon + PrepareAccountTransition + PromoteAccount.
    let dev_priv = gen_ed25519_key(42);
    let mut req1 = Request::new(OP_NEW_ACCOUNT, alice_store.core_key().unwrap());
    req1.count = 1;
    let fresh_acc = apply_test(&core, &req1);
    let fresh_b = fresh_acc.bundle.as_ref().unwrap();
    let fk0 = &fresh_b.one_time_keys[0];
    let now = 1_800_000_000i64;
    let rec_bundle = Bundle {
        version: OLMDIR_VERSION.to_owned(),
        protocol: PROTOCOL.to_owned(),
        server: server.clone(),
        principal: "alice".to_owned(),
        device_id: "alice-dev".to_owned(),
        account_epoch: 4,
        generation: 4,
        issued_at: now,
        expires_at: now + 3600,
        identity: fresh_b.identity.clone(),
        signing: fresh_b.signing.clone(),
        one_time_keys: vec![Key {
            id: fk0.id.clone(),
            key: fk0.key.clone(),
        }],
        signature: Vec::new(),
    }
    .sign(&dev_priv)
    .unwrap();
    let rec_digest = publication_digest(&rec_bundle).unwrap();
    let rec_reset = Reset {
        version: RESET_VERSION.to_owned(),
        server: server.clone(),
        principal: "alice".to_owned(),
        device: "alice-dev".to_owned(),
        transition_id: "rec-1".to_owned(),
        old_epoch: 3,
        old_identity: alice_b.identity.clone(),
        old_signing: alice_b.signing.clone(),
        new_epoch: 4,
        new_identity: rec_bundle.identity.clone(),
        new_signing: rec_bundle.signing.clone(),
        generation: 4,
        publication_digest: rec_digest,
        reason: "restored".to_owned(),
        signature: Vec::new(),
    }
    .sign(&dev_priv)
    .unwrap();
    let sn_rec = alice_store.read(&[]).unwrap();
    let mut rec_otks = BTreeMap::new();
    rec_otks.insert(
        "rec-otk".to_owned(),
        OTKObligation {
            account_id: "cand-rec".to_owned(),
            account_epoch: 4,
            publication_id: "rec-1".to_owned(),
            key_id: fk0.id.clone(),
            public_key: fk0.key.clone(),
            expires_at: rec_bundle.expires_at,
            ..OTKObligation::default()
        },
    );
    let e_prep_rec = alice_store.prepare_recovery_transition(
        &sn_rec,
        "cand-rec",
        fresh_acc.account.as_bytes(),
        &rec_reset,
        &rec_bundle,
        &rec_otks,
    );
    let sn_ab = alice_store.read(&[Ref::new(TRANSITION, "rec-1")]).unwrap();
    let e_abandon = alice_store.abandon_recovery_transition(&sn_ab, "rec-1");
    let sn_ab2 = alice_store.read(&[Ref::new(TRANSITION, "rec-1")]).unwrap();
    let e_abandon2 = alice_store.abandon_recovery_transition(&sn_ab2, "rec-1");

    let fresh_acc2 = apply_test(&core, &req1);
    let fresh_b2 = fresh_acc2.bundle.as_ref().unwrap();
    let fk2 = &fresh_b2.one_time_keys[0];
    let tr_bundle = Bundle {
        version: OLMDIR_VERSION.to_owned(),
        protocol: PROTOCOL.to_owned(),
        server: server.clone(),
        principal: "alice".to_owned(),
        device_id: "alice-dev".to_owned(),
        account_epoch: 2,
        generation: 2,
        issued_at: now,
        expires_at: now + 3600,
        identity: fresh_b2.identity.clone(),
        signing: fresh_b2.signing.clone(),
        one_time_keys: vec![Key {
            id: fk2.id.clone(),
            key: fk2.key.clone(),
        }],
        signature: Vec::new(),
    }
    .sign(&dev_priv)
    .unwrap();
    let tr_digest = publication_digest(&tr_bundle).unwrap();
    let tr_reset = Reset {
        version: RESET_VERSION.to_owned(),
        server: server.clone(),
        principal: "alice".to_owned(),
        device: "alice-dev".to_owned(),
        transition_id: "tr-2".to_owned(),
        old_epoch: 1,
        old_identity: alice_b.identity.clone(),
        old_signing: alice_b.signing.clone(),
        new_epoch: 2,
        new_identity: tr_bundle.identity.clone(),
        new_signing: tr_bundle.signing.clone(),
        generation: 2,
        publication_digest: tr_digest.clone(),
        reason: "restored".to_owned(),
        signature: Vec::new(),
    }
    .sign(&dev_priv)
    .unwrap();
    let sn_tr = alice_store.read(&[]).unwrap();
    let old_token = alice_store.account_authority(sn_tr.fence).unwrap();
    let mut tr_otks = BTreeMap::new();
    tr_otks.insert(
        "tr-otk".to_owned(),
        OTKObligation {
            account_id: "epoch-2".to_owned(),
            account_epoch: 2,
            publication_id: "tr-2".to_owned(),
            key_id: fk2.id.clone(),
            public_key: fk2.key.clone(),
            expires_at: tr_bundle.expires_at,
            ..OTKObligation::default()
        },
    );
    let e_prep_tr = alice_store.prepare_account_transition(
        &sn_tr,
        "epoch-2",
        fresh_acc2.account.as_bytes(),
        &tr_reset,
        &tr_bundle,
        &tr_otks,
    );
    let e_check_fenced = alice_store.check_account_authority(&old_token);
    let tr_receipt = ResetReceipt {
        server: server.clone(),
        device: "alice-dev".to_owned(),
        transition_id: "tr-2".to_owned(),
        account_epoch: 2,
        digest: admission_digest(&encode_reset(&tr_reset)),
        publication_digest: tr_digest,
    };
    let sn_prom = alice_store.read(&[Ref::new(TRANSITION, "tr-2")]).unwrap();
    let mut bad_receipt = tr_receipt.clone();
    bad_receipt.digest = "bad".to_owned();
    let e_prom_bad = alice_store.promote_account(&sn_prom, "tr-2", &bad_receipt);
    let e_prom_ok = alice_store.promote_account(&sn_prom, "tr-2", &tr_receipt);
    let new_auth = alice_store.account_authority(sn_prom.fence).unwrap();
    actual.push(format!(
        "transitions\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
        err_tag(&e_prep_rec),
        err_tag(&e_abandon),
        err_tag(&e_abandon2),
        err_tag(&e_prep_tr),
        err_tag(&e_check_fenced),
        err_tag(&e_prom_bad),
        err_tag(&e_prom_ok),
        new_auth.account_id,
        new_auth.epoch,
        new_auth.blocked,
        new_auth.next_attempt
    ));

    // 12. RetirePeerSessions + sticky revocation.
    let sn_rev = alice_store
        .read(&[Ref::new(TRUST, "bob"), Ref::new(SESSION, "olm:pair1")])
        .unwrap();
    let e_ret_peer = alice_store.retire_peer_sessions(
        &sn_rev,
        "bob",
        &Reset {
            server,
            principal: "bob".to_owned(),
            device: "bob-dev".to_owned(),
            old_epoch: 1,
            old_identity: bob_b.identity.clone(),
            ..Reset::default()
        },
        &["olm:pair1".to_owned()],
    );
    let sn_rev2 = alice_store.read(&[Ref::new(TRUST, "bob")]).unwrap();
    let e_do_rev = alice_store.set_trust(&sn_rev2, "bob", b"revoked", true);
    let sn_rev3 = alice_store.read(&[Ref::new(TRUST, "bob")]).unwrap();
    let e_un_rev = alice_store.set_trust(&sn_rev3, "bob", b"unrevoke", false);
    actual.push(format!(
        "peer_retire_revoke\t{}\t{}\t{}",
        err_tag(&e_ret_peer),
        err_tag(&e_do_rev),
        err_tag(&e_un_rev)
    ));

    // 13. ProbeUnlocked, LockForDestroy, Logout, OpenShared.
    let e_probe_held = probe_unlocked(&alice_dir);
    let e_destroy_held = lock_for_destroy(&alice_dir);
    let e_logout = alice_store.logout(sn_rev3.fence);
    let e_read_after_logout = alice_store.read(&[]);
    let _ = alice_store.close();
    let _ = bob_store.close();
    let e_probe_free = probe_unlocked(&alice_dir);
    let e_destroy_free = lock_for_destroy(&alice_dir);
    let destroy_free_tag = err_tag(&e_destroy_free);
    if let Ok(guard) = e_destroy_free {
        guard.release();
    }
    let shared_dir = tmp.path().join("shared");
    let h1 = open_shared(&shared_dir, ns_alice.clone(), prot.clone());
    let h2 = open_shared(&shared_dir, ns_alice.clone(), prot);
    let h_wrong = open_shared(&shared_dir, ns_alice, identity_protection(&[99u8; 32]));
    let same_ptr = match (&h1, &h2) {
        (Ok(a), Ok(b)) => a.store_ptr() == b.store_ptr(),
        _ => false,
    };
    let (sh1_tag, sh2_tag, sh_wrong_tag) = (err_tag(&h1), err_tag(&h2), err_tag(&h_wrong));
    if let Ok(a) = h1 {
        let _ = a.close();
    }
    if let Ok(b) = h2 {
        let _ = b.close();
    }
    actual.push(format!(
        "locks_logout_shared\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
        err_tag(&e_probe_held),
        err_tag(&e_destroy_held),
        err_tag(&e_logout),
        err_tag(&e_read_after_logout),
        err_tag(&e_probe_free),
        destroy_free_tag,
        sh1_tag,
        sh2_tag,
        sh_wrong_tag,
        same_ptr
    ));

    // 14. Cross-language interop verification (when driven by golden.sh).
    if let Some(in_dir) = std::env::var_os("NOXA_GOLDEN_IN").map(PathBuf::from) {
        verify_go_interop(&in_dir, &core);
    }
    if let Some(out_dir) = std::env::var_os("NOXA_GOLDEN_OUT").map(PathBuf::from) {
        write_rust_interop(&out_dir, &core);
    }
    actual.push("interop\tok".to_owned());

    assert_eq!(actual.len(), expected.len(), "golden line count mismatch");
    for (idx, (got, want)) in actual.iter().zip(expected.iter()).enumerate() {
        assert_eq!(got, want, "golden line {} mismatch", idx + 1);
    }
    println!("golden e2ee-durable: {} lines", actual.len());
}
