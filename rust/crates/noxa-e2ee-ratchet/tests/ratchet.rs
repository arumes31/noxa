use base64::{Engine as _, prelude::BASE64_STANDARD};
use noxa_e2ee_ratchet::{
    Binding, Engine, Envelope, MAX_PLAINTEXT, MAX_PRE_KEYS, OP_ENCRYPT, OP_INBOUND, OP_NEW_ACCOUNT,
    OP_OUTBOUND, OP_PRE_KEYS, OP_RETIRE_PRE_KEY, Request, Response, VERSION,
};
use serde::Deserialize;

fn test_key(first: u8) -> Vec<u8> {
    let mut k = vec![0u8; 32];
    k[0] = first;
    k
}

#[test]
fn handshake_and_authentication() {
    let e = Engine::new();
    let key = test_key(42);
    let call = |r: &Request| -> Response { e.apply(r).unwrap() };

    let mut r_a = Request::new(OP_NEW_ACCOUNT, key.clone());
    r_a.count = 1;
    let a = call(&r_a);

    let mut r_b = Request::new(OP_NEW_ACCOUNT, key.clone());
    r_b.count = 1;
    let b = call(&r_b);

    let b_bundle = b.bundle.as_ref().unwrap();
    let a_bundle = a.bundle.as_ref().unwrap();
    let binding = Binding {
        server: "server-fingerprint".into(),
        conversation: "alice:bob".into(),
        sender: "alice".into(),
        sender_device: "desktop".into(),
        recipient: "bob".into(),
        recipient_device: "phone".into(),
        message_id: "message-1".into(),
        purpose: "message".into(),
    };

    let mut r_send = Request::new(OP_OUTBOUND, key.clone());
    r_send.account = a.account.clone();
    r_send.peer_identity = b_bundle.identity.clone();
    r_send.one_time_key = b_bundle.one_time_keys[0].key.clone();
    r_send.binding = Some(binding.clone());
    r_send.plaintext = "hello".into();
    let send = call(&r_send);

    let mut r_recv = Request::new(OP_INBOUND, key.clone());
    r_recv.account = b.account.clone();
    r_recv.peer_identity = a_bundle.identity.clone();
    r_recv.binding = Some(binding.clone());
    r_recv.envelope = send.envelope.clone();
    let receive = call(&r_recv);
    assert_eq!(receive.plaintext, "hello");
    assert_eq!(receive.session_id, send.session_id);

    let mut changed = binding.clone();
    changed.conversation = "other conversation".into();
    let mut r_cross = Request::new(OP_INBOUND, key.clone());
    r_cross.account = b.account.clone();
    r_cross.peer_identity = a_bundle.identity.clone();
    r_cross.binding = Some(changed);
    r_cross.envelope = send.envelope.clone();
    assert!(e.apply(&r_cross).is_err());

    let mut r_replay = Request::new(OP_INBOUND, key);
    r_replay.account = receive.account.clone();
    r_replay.peer_identity = a_bundle.identity.clone();
    r_replay.binding = Some(binding);
    r_replay.envelope = send.envelope.clone();
    assert!(e.apply(&r_replay).is_err());

    let raw = serde_json::to_string(&send).unwrap();
    assert!(!raw.contains("hello"));
}

#[test]
fn input_limits() {
    let e = Engine::new();
    let r1 = Request::new(OP_NEW_ACCOUNT, Vec::new());
    let mut r2 = Request::new(OP_NEW_ACCOUNT, vec![0; 32]);
    r2.count = MAX_PRE_KEYS + 1;
    let r3 = Request::new(OP_NEW_ACCOUNT, vec![0; 32]);
    let r4 = Request::new("unsupported", vec![0; 32]);
    let mut r5 = Request::new(OP_ENCRYPT, vec![0; 32]);
    r5.plaintext = "x".repeat(MAX_PLAINTEXT + 1);
    for case in [r1, r2, r3, r4, r5] {
        assert!(e.apply(&case).is_err());
    }
}

#[test]
fn protected_snapshots_and_retirement() {
    let e = Engine::new();
    let key = test_key(0);
    let mut r_a = Request::new(OP_NEW_ACCOUNT, key.clone());
    r_a.count = 100;
    let a = e.apply(&r_a).unwrap();

    let mut r_full = Request::new(OP_PRE_KEYS, key.clone());
    r_full.account = a.account.clone();
    r_full.count = 1;
    assert!(e.apply(&r_full).is_err());

    let mut r_wrong = Request::new(OP_PRE_KEYS, test_key(1));
    r_wrong.account = a.account.clone();
    r_wrong.count = 1;
    assert!(e.apply(&r_wrong).is_err());

    let first_key = a.bundle.as_ref().unwrap().one_time_keys[0].key.clone();
    let mut r_ret = Request::new(OP_RETIRE_PRE_KEY, key.clone());
    r_ret.account = a.account.clone();
    r_ret.one_time_key = first_key.clone();
    let next = e.apply(&r_ret).unwrap();

    let mut r_add = Request::new(OP_PRE_KEYS, key.clone());
    r_add.account = next.account.clone();
    r_add.count = 1;
    e.apply(&r_add).unwrap();

    let mut r_ret2 = Request::new(OP_RETIRE_PRE_KEY, key.clone());
    r_ret2.account = next.account.clone();
    r_ret2.one_time_key = first_key;
    assert!(e.apply(&r_ret2).is_err());

    let mut r_old = Request::new(OP_PRE_KEYS, key);
    r_old.account = a.account.clone();
    r_old.count = 1;
    assert!(e.apply(&r_old).is_err());
}

#[derive(Deserialize)]
struct VectorRequest {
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
struct InteropVector {
    inbound: VectorRequest,
    decrypt: VectorRequest,
    first_plaintext: String,
    reply_plaintext: String,
}

#[test]
fn go_and_browser_interop_vector() {
    let raw = include_str!("../../../../internal/e2ee/ratchet/testdata/interop-vector.json");
    let vec: InteropVector = serde_json::from_str(raw).unwrap();
    let e = Engine::new();

    let to_req = |vr: VectorRequest| {
        let mut r = Request::new(vr.op, BASE64_STANDARD.decode(vr.key).unwrap());
        r.account = vr.account;
        r.session = vr.session;
        r.peer_identity = vr.peer_identity;
        r.binding = vr.binding;
        r.envelope = vr.envelope;
        r
    };

    let in_res = e.apply(&to_req(vec.inbound)).unwrap();
    assert_eq!(in_res.plaintext, vec.first_plaintext);
    assert_eq!(VERSION, "noxa-olm-v1");

    let dec_res = e.apply(&to_req(vec.decrypt)).unwrap();
    assert_eq!(dec_res.plaintext, vec.reply_plaintext);
    assert_eq!(in_res.session_id, dec_res.session_id);
}

#[test]
fn debug_redacts_secrets() {
    let mut req = Request::new("encrypt", vec![0x42; 32]);
    req.plaintext = "super-secret-plaintext".into();
    req.account = "secret-account-pickle".into();
    req.session = "secret-session-pickle".into();
    let req_dbg = format!("{req:?}");
    assert!(!req_dbg.contains("66, 66"));
    assert!(!req_dbg.contains("super-secret-plaintext"));
    assert!(!req_dbg.contains("secret-account-pickle"));
    assert!(!req_dbg.contains("secret-session-pickle"));

    let mut resp = noxa_e2ee_ratchet::Response::default();
    resp.account = "resp-account-pickle".into();
    resp.session = "resp-session-pickle".into();
    resp.plaintext = "decrypted-secret-text".into();
    let resp_dbg = format!("{resp:?}");
    assert!(!resp_dbg.contains("decrypted-secret-text"));
    assert!(!resp_dbg.contains("resp-account-pickle"));
    assert!(!resp_dbg.contains("resp-session-pickle"));
}
