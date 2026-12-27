use std::fs;
use std::path::PathBuf;

use base64::{Engine as _, prelude::BASE64_STANDARD};
use noxa_e2ee_ratchet::{
    Binding, Engine, Envelope, MAX_INPUT, MAX_OUTPUT, MAX_PLAINTEXT, MAX_PRE_KEYS, OP_DECRYPT,
    OP_ENCRYPT, OP_INBOUND, OP_NEW_ACCOUNT, OP_OUTBOUND, OP_PRE_KEYS, OP_RETIRE_PRE_KEY, Request,
    VERSION,
};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;

const NORMAL_OLM_MSG: &str = r#"{"type":1,"body":"AwoguUoOgkrHYdOyVmic4HxkufyRVOYnUicuuzWC9kJDeCYQACLgAkYsbf2Sd6WirWgtUQu9Tqc7dnahjGCXH7hojv8asFT69QnFjOJXyajaydayNTHIpQRgUvc4lPvMv9yyONYzuHozLeF1C0rTqzoJT3D36BQuObqMJglkYpTNDrKXdkh+Q0P3e4y3ATVvi8omneITthbz+060Dxs+sh6NitTpBvlrCkyRNNu05JRnJusnSRTMrAkmC6xHbY3yPDfYxerfy0hjjzvmPonRmCwu25dI25UCijtOtn94U4NwHkLc3kaZyUWV7h9DcpZEUQ0b7YjYPGWouMV+AXU62FKGoqSX9CaXql5mkLCzP1rNRk8TUXf4+bmxU3JUQB/ExGnNdcrnqJPc45nQxuxD/Owlpeo37nShbWH25Ce0vtYvZqjJwVVfP6mSwpzCLgPwfIYZ06sEoJgDOmMprzEnElN7+5N3UrDR9mlrt8ZRngkgovmBVKnt2sltLCQHwul4JsI8UOjvDI6oh6gPiFoREw"}"#;

#[derive(Deserialize)]
struct GoArtifact {
    key: String,
    alice_account: String,
    alice_identity: String,
    bob_account: String,
    bob_identity: String,
    outbound_envelope: Envelope,
    outbound_session: String,
    outbound_session_id: String,
    reply_session: String,
    reply_envelope: Envelope,
}

#[derive(Serialize)]
struct RustArtifact {
    key: String,
    alice_account: String,
    alice_identity: String,
    bob_account: String,
    bob_identity: String,
    bob_otk: String,
    outbound_envelope: Envelope,
    outbound_session: String,
    outbound_session_id: String,
    reply_envelope: Envelope,
    inbound_account: String,
}

#[test]
fn golden() {
    let text = include_str!("../../../golden/e2ee-ratchet/golden.txt");
    let engine = Engine::new();
    let in_dir = std::env::var_os("NOXA_GOLDEN_IN").map(PathBuf::from);
    let out_dir = std::env::var_os("NOXA_GOLDEN_OUT").map(PathBuf::from);

    let go_artifact: Option<GoArtifact> = in_dir.as_ref().map(|dir| {
        let data = fs::read_to_string(dir.join("go_ratchet.json")).unwrap();
        serde_json::from_str(&data).unwrap()
    });

    let mut skipped_handoff = false;
    let mut count = 0usize;
    for (index, line) in text.lines().enumerate() {
        let fields: Vec<&str> = line.split('\t').collect();
        if fields[0] == "go_handoff" && go_artifact.is_none() {
            skipped_handoff = true;
            continue;
        }
        let got = match fields[0] {
            "const" => format!(
                "const\t{VERSION}\t{MAX_INPUT}\t{MAX_OUTPUT}\t{MAX_PLAINTEXT}\t{MAX_PRE_KEYS}\t{OP_NEW_ACCOUNT}\t{OP_PRE_KEYS}\t{OP_RETIRE_PRE_KEY}\t{OP_OUTBOUND}\t{OP_INBOUND}\t{OP_ENCRYPT}\t{OP_DECRYPT}"
            ),
            "err" => {
                let case = fields[1];
                let req = build_error_case(case);
                let msg = match engine.apply(&req) {
                    Ok(_) => "ok".to_owned(),
                    Err(e) => e.to_string(),
                };
                format!("err\t{case}\t{msg}")
            }
            "interop_vector" => {
                let raw =
                    include_str!("../../../../internal/e2ee/ratchet/testdata/interop-vector.json");
                #[derive(Deserialize)]
                struct VR {
                    op: String,
                    key: String,
                    #[serde(default)]
                    account: String,
                    #[serde(default)]
                    session: String,
                    #[serde(default)]
                    peer_identity: String,
                    #[serde(default)]
                    binding: Option<Binding>,
                    #[serde(default)]
                    envelope: Option<Envelope>,
                }
                #[derive(Deserialize)]
                struct IV {
                    inbound: VR,
                    decrypt: VR,
                }
                let iv: IV = serde_json::from_str(raw).unwrap();
                let mut req1 = Request::new(
                    iv.inbound.op,
                    BASE64_STANDARD.decode(iv.inbound.key).unwrap(),
                );
                req1.account = iv.inbound.account;
                req1.peer_identity = iv.inbound.peer_identity;
                req1.binding = iv.inbound.binding;
                req1.envelope = iv.inbound.envelope;
                let r1 = engine.apply(&req1).unwrap();

                let mut req2 = Request::new(
                    iv.decrypt.op,
                    BASE64_STANDARD.decode(iv.decrypt.key).unwrap(),
                );
                req2.session = iv.decrypt.session;
                req2.binding = iv.decrypt.binding;
                req2.envelope = iv.decrypt.envelope;
                let r2 = engine.apply(&req2).unwrap();
                format!(
                    "interop_vector\t{}\t{}\t{}\t{}",
                    r1.session_id, r1.plaintext, r2.session_id, r2.plaintext
                )
            }
            "go_handoff" => {
                let Some(art) = &go_artifact else {
                    println!(
                        "golden e2ee-ratchet: {count} of {} lines",
                        text.lines().count()
                    );
                    return;
                };
                let key = BASE64_STANDARD.decode(&art.key).unwrap();
                let b1 = art.outbound_envelope.binding.clone();
                let mut r_in = Request::new(OP_INBOUND, key.clone());
                r_in.account = art.bob_account.clone();
                r_in.peer_identity = art.alice_identity.clone();
                r_in.binding = Some(b1);
                r_in.envelope = Some(art.outbound_envelope.clone());
                let recv = engine.apply(&r_in).unwrap();
                assert_eq!(recv.session_id, art.outbound_session_id);

                let b2 = art.reply_envelope.binding.clone();
                let mut r_dec = Request::new(OP_DECRYPT, key.clone());
                r_dec.session = art.outbound_session.clone();
                r_dec.binding = Some(b2);
                r_dec.envelope = Some(art.reply_envelope.clone());
                let dec = engine.apply(&r_dec).unwrap();

                let mut r_rep = Request::new(OP_PRE_KEYS, key.clone());
                r_rep.account = art.alice_account.clone();
                r_rep.count = 2;
                let rep = engine.apply(&r_rep).unwrap();
                let otks = &rep.bundle.as_ref().unwrap().one_time_keys;
                assert_eq!(otks.len(), 2);

                let mut r_ret = Request::new(OP_RETIRE_PRE_KEY, key.clone());
                r_ret.account = rep.account.clone();
                r_ret.one_time_key = otks[0].key.clone();
                let ret = engine.apply(&r_ret).unwrap();
                assert!(!ret.account.is_empty());

                let b3 = Binding {
                    server: "golden-server".into(),
                    conversation: "alice:bob".into(),
                    sender: "bob".into(),
                    sender_device: "b1".into(),
                    recipient: "alice".into(),
                    recipient_device: "a1".into(),
                    message_id: "m3".into(),
                    purpose: "edit".into(),
                };
                let mut r_m3 = Request::new(OP_ENCRYPT, key.clone());
                r_m3.session = art.reply_session.clone();
                r_m3.binding = Some(b3.clone());
                r_m3.plaintext = "from-go-session".into();
                let m3 = engine.apply(&r_m3).unwrap();

                let mut r_g3 = Request::new(OP_DECRYPT, key);
                r_g3.session = dec.session.clone();
                r_g3.binding = Some(b3);
                r_g3.envelope = m3.envelope.clone();
                let got3 = engine.apply(&r_g3).unwrap();
                assert_eq!(got3.plaintext, "from-go-session");
                assert_eq!(art.bob_identity.len(), 43);
                format!("go_handoff\t{}\t{}\tok", recv.plaintext, dec.plaintext)
            }
            other => panic!("line {}: unknown kind {other}", index + 1),
        };
        assert_eq!(got, line, "line {}", index + 1);
        count += 1;
    }

    if let Some(dir) = out_dir {
        let mut key = vec![0u8; 32];
        key[0] = 99;
        key[31] = 7;

        let mut r_a = Request::new(OP_NEW_ACCOUNT, key.clone());
        r_a.count = 2;
        let alice = engine.apply(&r_a).unwrap();

        let mut r_b = Request::new(OP_NEW_ACCOUNT, key.clone());
        r_b.count = 2;
        let bob = engine.apply(&r_b).unwrap();

        let a_bundle = alice.bundle.clone().unwrap();
        let b_bundle = bob.bundle.clone().unwrap();
        let b1 = Binding {
            server: "rust-server".into(),
            conversation: "alice:bob".into(),
            sender: "alice".into(),
            sender_device: "rust-a".into(),
            recipient: "bob".into(),
            recipient_device: "go-b".into(),
            message_id: "rust-m1".into(),
            purpose: "message".into(),
        };
        let mut r_out = Request::new(OP_OUTBOUND, key.clone());
        r_out.account = alice.account.clone();
        r_out.peer_identity = b_bundle.identity.clone();
        r_out.one_time_key = b_bundle.one_time_keys[0].key.clone();
        r_out.binding = Some(b1.clone());
        r_out.plaintext = "hello from rust".into();
        let out = engine.apply(&r_out).unwrap();

        let mut r_in = Request::new(OP_INBOUND, key.clone());
        r_in.account = bob.account.clone();
        r_in.peer_identity = a_bundle.identity.clone();
        r_in.binding = Some(b1);
        r_in.envelope = out.envelope.clone();
        let inb = engine.apply(&r_in).unwrap();

        let b2 = Binding {
            server: "rust-server".into(),
            conversation: "alice:bob".into(),
            sender: "bob".into(),
            sender_device: "go-b".into(),
            recipient: "alice".into(),
            recipient_device: "rust-a".into(),
            message_id: "rust-m2".into(),
            purpose: "media-key".into(),
        };
        let mut r_rep = Request::new(OP_ENCRYPT, key.clone());
        r_rep.session = inb.session.clone();
        r_rep.binding = Some(b2);
        r_rep.plaintext = "reply from rust".into();
        let rep = engine.apply(&r_rep).unwrap();

        let artifact = RustArtifact {
            key: BASE64_STANDARD.encode(&key),
            alice_account: alice.account.clone(),
            alice_identity: a_bundle.identity,
            bob_account: bob.account.clone(),
            bob_identity: b_bundle.identity,
            bob_otk: b_bundle.one_time_keys[1].key.clone(),
            outbound_envelope: out.envelope.clone().unwrap(),
            outbound_session: out.session.clone(),
            outbound_session_id: out.session_id.clone(),
            reply_envelope: rep.envelope.clone().unwrap(),
            inbound_account: inb.account.clone(),
        };
        fs::write(
            dir.join("rust_ratchet.json"),
            serde_json::to_vec_pretty(&artifact).unwrap(),
        )
        .unwrap();
    }

    if skipped_handoff {
        println!(
            "golden e2ee-ratchet: {count} of {} lines",
            text.lines().count()
        );
    } else {
        println!("golden e2ee-ratchet: {count} lines");
    }
}

fn build_error_case(case: &str) -> Request {
    let key = vec![7u8; 32];
    let valid_binding = Binding {
        server: "s".into(),
        conversation: "c".into(),
        sender: "a".into(),
        sender_device: "d1".into(),
        recipient: "b".into(),
        recipient_device: "d2".into(),
        message_id: "m1".into(),
        purpose: "message".into(),
    };
    match case {
        "short_key" => {
            let mut r = Request::new(OP_NEW_ACCOUNT, vec![1; 16]);
            r.count = 1;
            r
        }
        "plaintext_too_large" => {
            let mut r = Request::new(OP_ENCRYPT, key);
            r.plaintext = "a".repeat(MAX_PLAINTEXT + 1);
            r
        }
        "request_too_large" => {
            let mut r = Request::new(OP_PRE_KEYS, key);
            r.account = "x".repeat(MAX_INPUT);
            r.count = 1;
            r
        }
        "unsupported_op" => Request::new("bogus", key),
        "count_zero" => Request::new(OP_NEW_ACCOUNT, key),
        "count_101" => {
            let mut r = Request::new(OP_NEW_ACCOUNT, key);
            r.count = 101;
            r
        }
        "bad_account" => {
            let mut r = Request::new(OP_PRE_KEYS, key);
            r.account = "not-a-pickle".into();
            r.count = 1;
            r
        }
        "bad_session" => {
            let mut r = Request::new(OP_ENCRYPT, key);
            r.session = "not-a-pickle".into();
            r.binding = Some(valid_binding);
            r
        }
        "missing_envelope_inbound" => {
            let mut r = Request::new(OP_INBOUND, key);
            r.binding = Some(valid_binding);
            r
        }
        "bad_binding_purpose" => {
            let mut b = valid_binding;
            b.purpose = "other".into();
            let mut r = Request::new(OP_INBOUND, key);
            r.binding = Some(b);
            r
        }
        "bad_binding_ctrl" => {
            let mut b = valid_binding;
            b.server = "bad\nserver".into();
            let mut r = Request::new(OP_INBOUND, key);
            r.binding = Some(b);
            r
        }
        "bad_binding_len" => {
            let mut b = valid_binding;
            b.message_id = "x".repeat(257);
            let mut r = Request::new(OP_INBOUND, key);
            r.binding = Some(b);
            r
        }
        "bad_envelope_msg_json" => {
            let mut r = Request::new(OP_INBOUND, key);
            r.binding = Some(valid_binding.clone());
            r.envelope = Some(Envelope {
                version: VERSION.into(),
                session_id: "s".into(),
                binding: valid_binding,
                message: RawValue::from_string("{\"NotOlm\":1}".into()).unwrap(),
            });
            r
        }
        "bad_envelope_version" => {
            let mut r = Request::new(OP_INBOUND, key);
            r.binding = Some(valid_binding.clone());
            r.envelope = Some(Envelope {
                version: "wrong-v".into(),
                session_id: "s".into(),
                binding: valid_binding,
                message: RawValue::from_string(NORMAL_OLM_MSG.into()).unwrap(),
            });
            r
        }
        "expected_prekey_message" => {
            let mut r = Request::new(OP_INBOUND, key);
            r.binding = Some(valid_binding.clone());
            r.envelope = Some(Envelope {
                version: VERSION.into(),
                session_id: "s".into(),
                binding: valid_binding,
                message: RawValue::from_string(NORMAL_OLM_MSG.into()).unwrap(),
            });
            r
        }
        other => panic!("unknown err case {other}"),
    }
}
