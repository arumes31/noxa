//! The tests of `internal/e2ee/admission`, ported.

use noxa_admission::*;
use noxa_e2ee_ratchet::{Engine, OP_NEW_ACCOUNT, OP_OUTBOUND, Request, Response};

fn manifest(purpose: &str) -> Manifest {
    Manifest {
        version: VERSION.into(),
        server: format!("tls-sha256:{}", "a".repeat(64)),
        sender: "a".into(),
        device: "d0".into(),
        account_epoch: 1,
        attempt_id: "1".into(),
        logical_id: "msg1".into(),
        purpose: purpose.into(),
        scope: "direct".into(),
        peer: "b".into(),
        deadline: 1900000000,
        rosters: vec![
            Roster {
                principal: "a".into(),
                version: 1,
            },
            Roster {
                principal: "b".into(),
                version: 1,
            },
        ],
        ..Manifest::default()
    }
}

fn target(principal: &str, device: &str, account_epoch: i64, local: bool) -> Target {
    Target {
        principal: principal.into(),
        device: device.into(),
        account_epoch,
        identity: "identity".into(),
        local,
    }
}

fn copy(device: &str, account_epoch: i64, envelope: &str) -> Copy {
    Copy {
        principal: "b".into(),
        device: device.into(),
        account_epoch,
        session_id: "session".into(),
        claim_id: String::new(),
        envelope: Some(envelope.into()),
    }
}

fn control_manifest() -> Manifest {
    let mut m = manifest("control");
    m.targets = vec![target("a", "d0", 1, true), target("b", "b1", 2, false)];
    m.parts = vec![Part {
        digest: digest(b"[]"),
        length: 2,
    }];
    m
}

#[test]
fn complete_immutable_wire() {
    for n in [20, 160] {
        let mut m = manifest("chat");
        let mut copies = Vec::new();
        for i in 0..n {
            let id = format!("d{i}");
            m.targets
                .push(target(if i == 0 { "a" } else { "b" }, &id, 1, i == 0));
            if i != 0 {
                copies.push(copy(
                    &id,
                    1,
                    &format!(r#"{{"body":"{}"}}"#, "a".repeat(20000)),
                ));
            }
        }
        let mut parts = freeze(&mut m, &copies).unwrap();
        assert!(parts.iter().all(|p| p.len() <= MAX_PART_BYTES));
        assert_eq!(open(&m, &parts).unwrap().len(), n - 1);
        parts[0][0] ^= 1;
        assert_eq!(open(&m, &parts), Err(Error::Invalid));
    }
}

#[test]
fn manifest_rejects_control_bypass() {
    let mut m = manifest("media-key");
    m.targets = vec![target("a", "d0", 1, true)];
    assert_eq!(freeze(&mut m, &[]), Err(Error::Invalid));
    m.purpose = "chat".into();
    assert!(freeze(&mut m.clone(), &[]).is_ok());
    m.targets.push(m.targets[0].clone());
    assert_eq!(freeze(&mut m, &[]), Err(Error::Invalid));
}

#[test]
fn payload_application_json() {
    let (m, t) = (Manifest::default(), Target::default());
    let deep = format!("{}0{}", "[".repeat(20), "]".repeat(20));
    for body in [
        r#"{"mentions":{"User-1":1,"é":2}}"#,
        &deep,
        r#"{"key":1,"key":2}"#,
    ] {
        let plain = seal_payload(&m, &t, Some(body.as_bytes())).unwrap();
        assert_eq!(open_payload(&m, &t, &plain).unwrap(), body.as_bytes());
    }
    let plain = String::from_utf8(seal_payload(&m, &t, Some(b"null")).unwrap()).unwrap();
    assert_eq!(open_payload(&m, &t, plain.as_bytes()).unwrap(), b"null");
    for (from, to) in [
        (r#""context":"#, r#""body":0,"context":"#),
        (r#""version":"#, r#""version":"bad","version":"#),
        (r#""version":"#, r#""unknown":0,"version":"#),
    ] {
        let bad = plain.replacen(from, to, 1);
        assert_ne!(bad, plain);
        assert_eq!(open_payload(&m, &t, bad.as_bytes()), Err(Error::Invalid));
    }
}

#[test]
fn shared_unicode_binding_vectors() {
    let vectors: serde_json::Value = serde_json::from_str(include_str!(
        "../../../../internal/e2ee/admission/testdata/binding-unicode.json"
    ))
    .unwrap();
    let vectors = vectors.as_array().unwrap();
    assert!(!vectors.is_empty());
    for v in vectors {
        let m = Manifest {
            scope: "direct".into(),
            sender: v["sender"].as_str().unwrap().into(),
            peer: v["peer"].as_str().unwrap().into(),
            ..Manifest::default()
        };
        assert_eq!(
            expected_binding(&m, &Target::default()).conversation,
            v["conversation"]
        );
    }
}

#[test]
fn control_manifest_single_target() {
    let m = control_manifest();
    m.validate().unwrap();
    let (t, ok) = control_target(&m);
    assert!(ok && t.device == "b1");
    assert_eq!(expected_binding(&m, &m.targets[1]).purpose, "media-key");
    // The sender's own other device is a valid single target.
    let mut own = control_manifest();
    own.peer = "a".into();
    own.rosters.truncate(1);
    own.targets[1].principal = "a".into();
    own.validate().unwrap();

    type Mutate = fn(&mut Manifest);
    let bad: [(&str, Mutate); 5] = [
        ("fanout to a second device", |m| {
            m.targets.push(target("b", "b2", 1, false))
        }),
        ("own linked device beside the peer", |m| {
            m.targets[1] = target("a", "d1", 1, false)
        }),
        ("no non-local target", |m| m.targets.truncate(1)),
        ("reference", |m| m.reference = "msg".into()),
        ("group scope", |m| {
            (m.scope, m.peer, m.conversation) = ("group".into(), String::new(), "g".into());
            (m.revision, m.epoch) = (1, 1);
        }),
    ];
    for (name, mutate) in bad {
        let mut m = control_manifest();
        mutate(&mut m);
        assert_eq!(m.validate(), Err(Error::Invalid), "{name}");
    }
    // Exactly one copy freezes and opens.
    let mut m = control_manifest();
    let parts = freeze(&mut m, &[copy("b1", 2, r#"{"x":1}"#)]).unwrap();
    assert_eq!(open(&m, &parts).unwrap().len(), 1);
}

#[test]
fn control_body() {
    let now = 1_800_000_000;
    let body = |rest: &str| {
        format!(r#"{{"kind":"media-key","scope":{{"type":"channel","id":"42"}},"epoch":3,{rest}}}"#)
    };
    let b = validate_control_send(
        body(r#""expires_at":1800000060,"data":{"key":"abc"}"#).as_bytes(),
        now,
    )
    .unwrap();
    assert_eq!(
        (b.kind.as_str(), b.scope.r#type.as_str(), b.epoch),
        ("media-key", "channel", 3)
    );
    for (name, text) in [
        ("expired", body(r#""expires_at":1800000000"#)),
        ("too long", body(r#""expires_at":1800000301"#)),
        ("unknown", body(r#""expires_at":1800000060,"x":1"#)),
        (
            "bad kind",
            body(r#""expires_at":1800000060"#).replace("media-key", "Media Key"),
        ),
        (
            "no scope id",
            body(r#""expires_at":1800000060"#).replace("42", ""),
        ),
        (
            "huge data",
            body(&format!(
                r#""expires_at":1800000060,"data":"{}""#,
                "a".repeat(MAX_CONTROL_DATA)
            )),
        ),
        ("not an object", "[1]".into()),
    ] {
        assert_eq!(
            validate_control_send(text.as_bytes(), now),
            Err(Error::Invalid),
            "{name}"
        );
    }
    // A receiver parses an expired control (to record its disposition).
    parse_control_body(
        br#"{"kind":"media-key","scope":{"type":"call","id":"c"},"epoch":0,"expires_at":5}"#,
    )
    .unwrap();
}

/// Go and JavaScript agree: case-sensitive names, an epoch JavaScript
/// holds, the compact size of the data, and no data at rest.
#[test]
fn control_body_parity_and_archive() {
    for (name, body) in [
        (
            "capitalised name",
            r#"{"Kind":"media-key","scope":{"type":"call","id":"c"},"epoch":1,"expires_at":5}"#,
        ),
        (
            "capitalised scope",
            r#"{"kind":"media-key","scope":{"Type":"call","id":"c"},"epoch":1,"expires_at":5}"#,
        ),
        (
            "duplicate name",
            r#"{"kind":"media-key","kind":"x","scope":{"type":"call","id":"c"},"epoch":1,"expires_at":5}"#,
        ),
        (
            "epoch above 2^53-1",
            r#"{"kind":"media-key","scope":{"type":"call","id":"c"},"epoch":9007199254740992,"expires_at":5}"#,
        ),
    ] {
        assert_eq!(
            parse_control_body(body.as_bytes()),
            Err(Error::Invalid),
            "{name}"
        );
    }
    // White space does not count toward the data bound.
    let spaced = format!(
        r#"{{"kind":"media-key","scope":{{"type":"call","id":"c"}},"epoch":1,"expires_at":5,"data":{{"k":"{}"   }}}}"#,
        "a".repeat(MAX_CONTROL_DATA - 12)
    );
    parse_control_body(spaced.as_bytes()).unwrap();
    let archived = control_archive_body(
        br#"{"kind":"media-key","scope":{"type":"call","id":"c"},"epoch":1,"expires_at":5,"data":{"key":"secret"}}"#,
    )
    .unwrap();
    assert_eq!(
        archived,
        br#"{"kind":"media-key","scope":{"type":"call","id":"c"},"epoch":1,"expires_at":5}"#
    );
}

/// The vectors Go and the JavaScript client share give the same disposition.
#[test]
fn control_vectors_shared() {
    let vectors: serde_json::Value = serde_json::from_str(include_str!(
        "../../../../internal/e2ee/admission/testdata/control-vectors.json"
    ))
    .unwrap();
    let vectors = vectors.as_array().unwrap();
    assert!(vectors.len() >= 20);
    for v in vectors {
        let got = control_disposition(
            v["body"].as_str().unwrap().as_bytes(),
            v["now"].as_i64().unwrap(),
        );
        assert_eq!(got, v["want"], "{}", v["name"]);
    }
}

/// Port of `TestMaxControlEnvelopeFitsCap`: the largest control a client can
/// produce (every text field at the 128-byte `valid_text` limit, principals at
/// 120 so the direct conversation binding stays within the core's 256-byte
/// field limit, control data at `MAX_CONTROL_DATA`, sealed as a session-opening
/// pre-key Olm message) must fit `MAX_CONTROL_ENVELOPE_BYTES`, and a realistic
/// channel media-key control stays under half the cap.
#[test]
fn max_control_envelope_fits_cap() {
    let engine = Engine::new();
    let key = vec![0u8; 32];
    let call = |mut r: Request| -> Response {
        r.key = key.clone();
        engine.apply(&r).unwrap()
    };
    let text = |c: &str| c.repeat(128);
    let m = Manifest {
        version: VERSION.into(),
        server: text("s"),
        sender: "a".repeat(120),
        device: text("d"),
        account_epoch: 9_007_199_254_740_991,
        attempt_id: "9007199254740991".into(),
        logical_id: text("l"),
        purpose: "control".into(),
        scope: "direct".into(),
        peer: "b".repeat(120),
        deadline: 9_007_199_254_740_991,
        ..Manifest::default()
    };
    let to = Target {
        principal: m.peer.clone(),
        device: text("t"),
        account_epoch: 9_007_199_254_740_991,
        ..Target::default()
    };
    let data = serde_json::to_vec(&serde_json::json!({
        "x": "k".repeat(MAX_CONTROL_DATA - 8),
    }))
    .unwrap();
    assert_eq!(data.len(), MAX_CONTROL_DATA);
    let body = serde_json::to_vec(&serde_json::json!({
        "kind": "k".repeat(64),
        "scope": { "type": "c".repeat(64), "id": text("i") },
        "epoch": MAX_CONTROL_EPOCH,
        "expires_at": 9_007_199_254_740_991_i64,
        "data": serde_json::from_slice::<serde_json::Value>(&data).unwrap(),
    }))
    .unwrap();
    parse_control_body(&body).expect("valid control body");
    let plaintext = String::from_utf8(seal_payload(&m, &to, Some(&body)).unwrap()).unwrap();

    let mut req_a = Request::new(OP_NEW_ACCOUNT, Vec::new());
    req_a.count = 1;
    let a = call(req_a);
    let mut req_b = Request::new(OP_NEW_ACCOUNT, Vec::new());
    req_b.count = 1;
    let b = call(req_b);
    let b_bundle = b.bundle.as_ref().unwrap();
    let binding = expected_binding(&m, &to);
    let mut req_send = Request::new(OP_OUTBOUND, Vec::new());
    req_send.account = a.account.clone();
    req_send.peer_identity = b_bundle.identity.clone();
    req_send.one_time_key = b_bundle.one_time_keys[0].key.clone();
    req_send.binding = Some(binding);
    req_send.plaintext = plaintext;
    let send = call(req_send);
    let envelope = serde_json::to_vec(send.envelope.as_ref().unwrap()).unwrap();
    assert!(
        envelope.len() <= MAX_CONTROL_ENVELOPE_BYTES,
        "largest valid control envelope {} exceeds cap {}",
        envelope.len(),
        MAX_CONTROL_ENVELOPE_BYTES
    );

    // A real channel media-key control (four slot keys, membership digest,
    // realistic identifiers), also pre-key.
    let real = Manifest {
        version: VERSION.into(),
        server: format!("tls-sha256:{}", "a".repeat(64)),
        sender: "u".repeat(44),
        device: format!("d-{}", "0".repeat(36)),
        account_epoch: 1,
        attempt_id: "123456789".into(),
        logical_id: format!("ctl-{}", "0".repeat(36)),
        purpose: "control".into(),
        scope: "direct".into(),
        peer: "p".repeat(44),
        deadline: 1_893_456_000,
        ..Manifest::default()
    };
    let real_target = Target {
        principal: real.peer.clone(),
        device: format!("d-{}", "1".repeat(36)),
        account_epoch: 1,
        ..Target::default()
    };
    let key44 = format!("{}=", "K".repeat(43));
    let media_data = serde_json::json!({
        "v": 1,
        "client": "c".repeat(36),
        "session": "s".repeat(36),
        "kid": 15,
        "members": "m".repeat(43),
        "n": 64,
        "keys": {
            "mic": key44,
            "cam": key44,
            "screen": key44,
            "screenaudio": key44,
        },
    });
    let media_body = serde_json::to_vec(&serde_json::json!({
        "kind": "media-key",
        "scope": { "type": "channel-media", "id": "1234567" },
        "epoch": 1_893_456_000_123_i64,
        "expires_at": 1_893_456_120_i64,
        "data": media_data,
    }))
    .unwrap();
    let media_plain =
        String::from_utf8(seal_payload(&real, &real_target, Some(&media_body)).unwrap()).unwrap();
    let real_binding = expected_binding(&real, &real_target);
    let mut req_c = Request::new(OP_NEW_ACCOUNT, Vec::new());
    req_c.count = 1;
    let c = call(req_c);
    let c_bundle = c.bundle.as_ref().unwrap();
    let mut req_media = Request::new(OP_OUTBOUND, Vec::new());
    req_media.account = a.account.clone();
    req_media.peer_identity = c_bundle.identity.clone();
    req_media.one_time_key = c_bundle.one_time_keys[0].key.clone();
    req_media.binding = Some(real_binding);
    req_media.plaintext = media_plain;
    let media = call(req_media);
    let media_envelope = serde_json::to_vec(media.envelope.as_ref().unwrap()).unwrap();
    assert!(
        media_envelope.len() <= MAX_CONTROL_ENVELOPE_BYTES / 2,
        "real media-key control ({}) should be far below the cap",
        media_envelope.len()
    );
}

/// The constants and the words of the port are the Go package's own:
/// `rust/admission-rs/proof/constants.txt` is what `constants.go` there
/// prints from `internal/e2ee/admission`, and `rust/tools/parity.sh` keeps
/// it current.
#[test]
fn constants_are_what_the_go_package_defines() {
    let proof = include_str!("../../../admission-rs/proof/constants.txt");
    let m = control_manifest();
    let to = target("b", "b1", 2, false);
    let answer = |r: Result<(), Error>| if r.is_ok() { "accepted" } else { "refused" };
    let text = |b: Vec<u8>| String::from_utf8(b).unwrap();
    let mut body = "";
    let mut seen = 0;
    for line in proof.lines() {
        let (name, value) = line.split_once('=').expect("name=value");
        // Where the line is a question and its answer.
        let (asked, said) = value.rsplit_once(' ').unwrap_or((value, ""));
        let word = asked.trim_matches('"');
        match name {
            "Version" => assert_eq!(VERSION, value),
            "MaxTargets" => assert_eq!(MAX_TARGETS.to_string(), value),
            "MaxPartBytes" => assert_eq!(MAX_PART_BYTES.to_string(), value),
            "MaxWireBytes" => assert_eq!(MAX_WIRE_BYTES.to_string(), value),
            "MaxEnvelopeBytes" => assert_eq!(MAX_ENVELOPE_BYTES.to_string(), value),
            "MaxParts" => assert_eq!(MAX_PARTS.to_string(), value),
            "MaxManifestBytes" => assert_eq!(MAX_MANIFEST_BYTES.to_string(), value),
            "ErrInvalid" => assert_eq!(Error::Invalid.to_string(), value),
            "MaxControlTTL" => assert_eq!(MAX_CONTROL_TTL.to_string(), value),
            "MaxControlData" => assert_eq!(MAX_CONTROL_DATA.to_string(), value),
            "MaxControlEnvelopeBytes" => assert_eq!(MAX_CONTROL_ENVELOPE_BYTES.to_string(), value),
            "MaxPendingControls" => assert_eq!(MAX_PENDING_CONTROLS.to_string(), value),
            "ControlPendingTTL" => assert_eq!(CONTROL_PENDING_TTL.to_string(), value),
            "MaxControlEpoch" => assert_eq!(MAX_CONTROL_EPOCH.to_string(), value),
            "ControlClockSkew" => assert_eq!(CONTROL_CLOCK_SKEW.to_string(), value),
            "RatchetVersion" => assert_eq!(RATCHET_VERSION, value),
            "RatchetMaxPlaintext" => assert_eq!(MAX_PLAINTEXT.to_string(), value),
            "Manifest" => assert_eq!(text(m.bytes().unwrap()), value),
            "Server" => {
                let changed = Manifest {
                    server: asked.into(),
                    ..m.clone()
                };
                assert_eq!(answer(changed.validate()), said, "{line}");
            }
            "Purpose" | "PurposeWithReference" => {
                let reference = if name == "Purpose" { "" } else { "r" };
                let changed = Manifest {
                    purpose: word.into(),
                    reference: reference.into(),
                    ..m.clone()
                };
                assert_eq!(answer(changed.validate()), said, "{line}");
            }
            "DirectScope" => {
                let changed = Manifest {
                    purpose: "chat".into(),
                    scope: word.into(),
                    ..m.clone()
                };
                assert_eq!(answer(changed.validate()), said, "{line}");
            }
            "GroupScope" => {
                let changed = Manifest {
                    purpose: "chat".into(),
                    scope: word.into(),
                    peer: String::new(),
                    conversation: "g".into(),
                    revision: 1,
                    epoch: 1,
                    ..m.clone()
                };
                assert_eq!(answer(changed.validate()), said, "{line}");
            }
            "BindingPurpose" => {
                let changed = Manifest {
                    purpose: asked.into(),
                    ..m.clone()
                };
                assert_eq!(expected_binding(&changed, &to).purpose, said, "{line}");
            }
            "BindingConversation" => {
                let changed = Manifest {
                    scope: asked.into(),
                    conversation: "g".into(),
                    ..m.clone()
                };
                assert_eq!(expected_binding(&changed, &to).conversation, said, "{line}");
            }
            "Payload" => assert_eq!(text(seal_payload(&m, &to, Some(b"{}")).unwrap()), value),
            "Part" => {
                let mut frozen = m.clone();
                let copied = Copy {
                    claim_id: "claim".into(),
                    ..copy("b1", 2, "{}")
                };
                assert_eq!(
                    text(freeze(&mut frozen, &[copied]).unwrap().remove(0)),
                    value
                );
            }
            "Envelope" => assert_eq!(answer(check_envelope(&m, &copy("b1", 2, asked))), said),
            "Receipt" => {
                let receipt = decode::<Receipt>(asked.as_bytes(), asked.len());
                assert_eq!(answer(receipt.map(|_| ())), said);
            }
            "ControlBody" => body = value,
            "ControlArchive" => {
                assert_eq!(text(control_archive_body(body.as_bytes()).unwrap()), value)
            }
            "ControlDisposition" => {
                assert_eq!(
                    control_disposition(body.as_bytes(), asked.parse().unwrap()),
                    said
                )
            }
            other => panic!("constants.txt names {other}, which this test does not know"),
        }
        seen += 1;
    }
    assert_eq!(seen, 63);
}
