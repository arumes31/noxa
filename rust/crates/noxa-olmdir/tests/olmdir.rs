//! The tests of `internal/e2ee/olmdir`, ported, and what the recording in
//! `rust/olmdir-rs` cannot hold. The shared vectors are read from the Go
//! package's `testdata` when the tests run.

use std::convert::Infallible;

use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD};
use curve25519_dalek::montgomery::MontgomeryPoint;
use ed25519_dalek::SigningKey;
use noxa_olmdir::{
    Bundle, ChainError, Error, Key, MAX_RESET_CHAIN_PAGES, RESET_VERSION, Reset, ResetPin,
    ResetReceipt, publication_digest, server_binding, valid_curve, verify_reset_chain,
};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

const SERVER: &str = "tls-sha256:abababababababababababababababababababababababababababababababab";

/// An Ed25519 private key as Go holds it: the seed, then the public key.
fn private_key(seed: u8) -> [u8; 64] {
    SigningKey::from_bytes(&[seed; 32]).to_keypair_bytes()
}

fn signing(seed: u8) -> String {
    STANDARD_NO_PAD.encode(&private_key(seed)[32..])
}

fn curve(seed: u8) -> String {
    STANDARD_NO_PAD.encode(MontgomeryPoint::mul_base_clamped([seed; 32]).0)
}

fn pin(epoch: i64, seed: u8) -> ResetPin {
    ResetPin {
        epoch,
        identity: curve(seed),
        signing: signing(seed),
    }
}

fn vectors() -> Value {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../../internal/e2ee/olmdir/testdata/directory-v1.json"
    );
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}

fn bundle(value: &Value) -> Bundle {
    serde_json::from_value(value.clone()).unwrap()
}

/// TestSharedDirectoryVectors. The chain cases of the file belong to
/// `internal/devicetrust`; the device key is read from the device list.
#[test]
fn shared_directory_vectors() {
    let f = vectors();
    let text = |name: &str| f[name].as_str().unwrap();
    let (server, principal, device, key_id) = (
        text("server"),
        text("principal"),
        text("device_id"),
        text("key_id"),
    );
    let now = f["now"].as_i64().unwrap();
    let b = bundle(&f["bundle"]);
    assert_eq!(
        b.transcript().unwrap(),
        STANDARD.decode(text("transcript")).unwrap()
    );

    let pem = f["devices"][1]["ed25519_public_key"].as_str().unwrap();
    let key = STANDARD.decode(pem.lines().nth(1).unwrap()).unwrap();
    let claim = |b: &Bundle, pinned: &str| {
        b.verify_claim(&key, server, principal, device, pinned, key_id, now)
    };
    assert_eq!(claim(&b, &b.identity).unwrap().id, key_id);
    let cases = f["bundle_cases"].as_array().unwrap();
    assert!(!cases.is_empty());
    for case in cases {
        assert!(
            claim(&bundle(&case["bundle"]), &b.identity).is_err(),
            "accepted tampered bundle {}",
            case["name"]
        );
    }
    assert_eq!(claim(&b, "changed"), Err(Error::IdentityChanged));
    assert_eq!(server_binding(""), Err(Error::Invalid));
    assert!(!valid_curve(&STANDARD_NO_PAD.encode([0; 32])));
    // What Go's JSON writes is what is read back.
    assert_eq!(bundle(&serde_json::to_value(&b).unwrap()), b);
}

/// TestAuthenticatedServerBindingCanonicalization.
#[test]
fn authenticated_server_binding_canonicalization() {
    let want = format!("tls-sha256:{}", "a".repeat(64));
    for s in [
        "A".repeat(64),
        "AA:".repeat(32).trim_end_matches(':').to_owned(),
    ] {
        assert_eq!(server_binding(&s).as_ref(), Ok(&want));
    }
    for s in [
        String::new(),
        "display.example".into(),
        "a".repeat(63),
        "aa:".repeat(32),
    ] {
        assert_eq!(server_binding(&s), Err(Error::Invalid), "{s}");
    }
}

/// TestAccountEpochSignedAndRequired.
#[test]
fn account_epoch_signed_and_required() {
    let mut b = bundle(&vectors()["bundle"]);
    b.account_epoch = 1;
    let first = b.transcript().unwrap();
    b.account_epoch = 2;
    assert_ne!(b.transcript().unwrap(), first);
    b.account_epoch = 0;
    assert_eq!(b.transcript(), Err(Error::Invalid));
}

/// The pins of epochs 1..=n+1 and the n signed transitions.
fn build_chain(noxa: &[u8; 64], n: usize) -> (Vec<ResetPin>, Vec<Reset>) {
    let mut pins = vec![pin(1, 100)];
    let mut resets = Vec::new();
    for i in 0..n {
        let cur = pins[i].clone();
        let next = pin(cur.epoch + 1, 101 + i as u8);
        let reset = Reset {
            version: RESET_VERSION.into(),
            server: SERVER.into(),
            principal: "dave".into(),
            device: "dave-phone".into(),
            transition_id: format!("t{}", (b'a' + (i % 26) as u8) as char),
            old_epoch: cur.epoch,
            old_identity: cur.identity,
            old_signing: cur.signing,
            new_epoch: next.epoch,
            new_identity: next.identity.clone(),
            new_signing: next.signing.clone(),
            generation: 2,
            publication_digest: "cd".repeat(32),
            reason: "lost".into(),
            signature: Vec::new(),
        };
        resets.push(reset.sign(noxa).unwrap());
        pins.push(next);
    }
    (pins, resets)
}

/// Mimics reset_chain: old_epoch >= after, ordered, at most 32.
fn pager(resets: &[Reset]) -> impl FnMut(i64) -> Result<Vec<Reset>, Infallible> {
    move |after| {
        Ok(resets
            .iter()
            .filter(|r| r.old_epoch >= after)
            .take(32)
            .cloned()
            .collect())
    }
}

fn chain(
    from: &ResetPin,
    to: &ResetPin,
    key: &[u8],
    resets: &[Reset],
) -> Result<(ResetPin, Vec<ResetPin>), ChainError<Infallible>> {
    verify_reset_chain(from, to, key, SERVER, "dave", "dave-phone", pager(resets))
}

/// TestVerifyResetChain: a cached pin advances only through transitions
/// signed by the independently trusted noXa key and chained from that
/// exact pin.
#[test]
fn verify_reset_chain_follows_signed_transitions_only() {
    let noxa = private_key(b'n');
    let public = &noxa[32..];
    let (pins, resets) = build_chain(&noxa, 40); // more than one page
    let (got, passed) = chain(&pins[0], &pins[40], public, &resets).unwrap();
    assert_eq!(
        (got, passed.len(), &passed[0]),
        (pins[40].clone(), 40, &pins[0])
    );
    assert_eq!(passed, pins[..40]);
    assert_eq!(
        chain(&pins[3], &pins[4], public, &resets).unwrap().0,
        pins[4]
    );

    let fail = |name: &str, from: &ResetPin, to: &ResetPin, key: &[u8], resets: &[Reset]| {
        assert_eq!(
            chain(from, to, key, resets),
            Err(ChainError::Invalid),
            "{name} must not promote"
        );
    };
    let other = private_key(b'o');
    fail(
        "signed by another key",
        &pins[0],
        &pins[5],
        &other[32..],
        &resets,
    );
    fail(
        "gap",
        &pins[0],
        &pins[5],
        public,
        &[&resets[..2], &resets[3..]].concat(),
    );
    let to = |epoch, identity: &ResetPin, signing: &str| ResetPin {
        epoch,
        identity: identity.identity.clone(),
        signing: signing.to_owned(),
    };
    fail(
        "ends at a different identity",
        &pins[0],
        &to(6, &pins[1], ""),
        public,
        &resets,
    );
    fail(
        "ends at a different signing key",
        &pins[0],
        &to(6, &pins[5], &pins[1].signing),
        public,
        &resets,
    );
    assert_eq!(
        chain(&pins[0], &to(6, &pins[5], ""), public, &resets)
            .unwrap()
            .0,
        pins[5]
    );
    fail("not newer", &pins[5], &pins[5], public, &resets);
    fail("older", &pins[5], &pins[2], public, &resets);
    // An independent pin (not the chain's old identity) is never replaced.
    let independent = ResetPin {
        identity: curve(99),
        ..pins[0].clone()
    };
    fail(
        "from an independent pin",
        &independent,
        &pins[3],
        public,
        &resets,
    );
    // A forged transition with the right shape but another signer.
    let mut forged = resets.clone();
    forged[0] = forged[0].clone().sign(&other).unwrap();
    fail("forged first link", &pins[0], &pins[3], public, &forged);
    // A transition for another server, principal or device.
    let mut moved = resets.clone();
    moved[1].device = "eve-phone".into();
    moved[1] = moved[1].clone().sign(&noxa).unwrap();
    fail(
        "another device's transition",
        &pins[0],
        &pins[3],
        public,
        &moved,
    );
    // A second, differently signed successor of one epoch is a fork:
    // neither branch is adopted, whichever endpoint is asked for.
    let mut fork = resets[1].clone();
    (fork.transition_id, fork.new_identity) = ("fork".into(), curve(98));
    let fork = fork.sign(&noxa).unwrap();
    let forked = [&resets[..2], std::slice::from_ref(&fork), &resets[2..]].concat();
    fail(
        "fork, genuine endpoint",
        &pins[0],
        &pins[3],
        public,
        &forked,
    );
    let forked_to = ResetPin {
        epoch: 3,
        identity: curve(98),
        signing: pins[2].signing.clone(),
    };
    fail(
        "fork, forked endpoint",
        &pins[0],
        &forked_to,
        public,
        &forked,
    );
    // The exact same reset served twice is not a fork.
    let twice = [&resets[..2], &resets[1..]].concat();
    assert_eq!(
        chain(&pins[0], &pins[3], public, &twice).unwrap().0,
        pins[3]
    );
}

/// The error of `fetch` is handed on, and one promotion asks for at most
/// `MAX_RESET_CHAIN_PAGES` pages.
#[test]
fn verify_reset_chain_bounds_and_fetch_errors() {
    let noxa = private_key(b'n');
    let (pins, resets) = build_chain(&noxa, 65);
    let run = |to: usize, fail_at: usize| {
        let mut calls = Vec::new();
        let result = verify_reset_chain(
            &pins[0],
            &pins[to],
            &noxa[32..],
            SERVER,
            "dave",
            "dave-phone",
            |after| {
                calls.push(after);
                if calls.len() > fail_at {
                    Err("away")
                } else {
                    Ok(vec![resets[calls.len() - 1].clone()])
                }
            },
        );
        (result.map(|(pin, passed)| (pin, passed.len())), calls.len())
    };
    assert_eq!(
        run(64, usize::MAX),
        (Ok((pins[64].clone(), 64)), MAX_RESET_CHAIN_PAGES)
    );
    assert_eq!(
        run(65, usize::MAX),
        (Err(ChainError::Invalid), MAX_RESET_CHAIN_PAGES)
    );
    assert_eq!(run(5, 2), (Err(ChainError::Fetch("away")), 3));
    assert_eq!(ChainError::Fetch("away").to_string(), "away");
    assert_eq!(
        ChainError::<Infallible>::Invalid.to_string(),
        "invalid Olm directory bundle"
    );
}

/// Known difference from Go: a private key whose public half is not a
/// curve point is refused. Go signs with it, and nothing verifies the
/// result.
#[test]
fn signing_key_without_a_curve_point_is_refused() {
    let noxa = private_key(b'n');
    let (_, resets) = build_chain(&noxa, 1);
    let mut broken = noxa;
    broken[32..].copy_from_slice(&[2; 32]);
    let unsigned = Reset {
        signature: Vec::new(),
        ..resets[0].clone()
    };
    assert_eq!(unsigned.clone().sign(&broken), Err(Error::SigningKey));
    assert_eq!(unsigned.clone().sign(&noxa).unwrap(), resets[0]);
    assert_eq!(unsigned.sign(&noxa[..63]), Err(Error::Invalid));

    let b = bundle(&vectors()["bundle"]);
    assert_eq!(b.clone().sign(&broken), Err(Error::SigningKey));
    let signed = b.sign(&noxa).unwrap();
    assert_eq!(
        signed.verify_evidence(
            &noxa[32..],
            &signed.server,
            &signed.principal,
            &signed.device_id
        ),
        Ok(())
    );
    assert_eq!(publication_digest(&signed).unwrap().len(), 64);
}

/// Like Go, a missing field and a null signature are the zero value.
#[test]
fn json_layout_matches_go() {
    let reset: Reset = serde_json::from_str(r#"{"old_epoch":3,"signature":null}"#).unwrap();
    assert_eq!(
        reset,
        Reset {
            old_epoch: 3,
            ..Reset::default()
        }
    );
    let text = serde_json::to_string(&ResetPin {
        epoch: 2,
        identity: "i".into(),
        signing: "s".into(),
    })
    .unwrap();
    assert_eq!(text, r#"{"epoch":2,"identity":"i","signing":"s"}"#);
    let signed = Reset {
        signature: vec![0xfb, 0xff],
        ..Reset::default()
    };
    assert!(
        serde_json::to_string(&signed)
            .unwrap()
            .ends_with(r#""reason":"","signature":"+/8="}"#)
    );
}

/// The constants are the Go package's own: `rust/olmdir-rs/proof/constants.txt`
/// is what `constants.go` there prints from `internal/e2ee/olmdir`
/// (ADR-011), and `rust/tools/parity.sh` keeps it current.
#[test]
fn constants_are_what_the_go_package_defines() {
    let proof = include_str!("../../../olmdir-rs/proof/constants.txt");
    let (mut seen, mut different, mut unequal) = (0, 0, Vec::new());
    for line in proof.lines() {
        let (name, value) = line.split_once('=').expect("name=value");
        let fingerprint = "ab".repeat(32);
        match name {
            "Version" => assert_eq!(noxa_olmdir::VERSION, value),
            "Protocol" => assert_eq!(noxa_olmdir::PROTOCOL, value),
            "MaxKeys" => assert_eq!(noxa_olmdir::MAX_KEYS.to_string(), value),
            "MaxBytes" => assert_eq!(noxa_olmdir::MAX_BYTES.to_string(), value),
            "MaxLifetimeSeconds" => {
                assert_eq!(noxa_olmdir::MAX_LIFETIME.as_secs().to_string(), value)
            }
            "DeliveryGraceSeconds" => {
                assert_eq!(noxa_olmdir::DELIVERY_GRACE.as_secs().to_string(), value)
            }
            "ResetVersion" => assert_eq!(RESET_VERSION, value),
            "MaxResetChainPages" => assert_eq!(MAX_RESET_CHAIN_PAGES.to_string(), value),
            "ErrInvalid" => assert_eq!(Error::Invalid.to_string(), value),
            "ServerBindingPrefix" => assert_eq!(
                server_binding(&fingerprint).unwrap(),
                format!("{value}{fingerprint}")
            ),
            "ResetReason" => {
                let (reason, answer) = value.rsplit_once(' ').expect("reason and answer");
                let reset = Reset {
                    version: RESET_VERSION.into(),
                    server: SERVER.into(),
                    principal: "dave".into(),
                    device: "dave-phone".into(),
                    transition_id: "t".into(),
                    old_epoch: 1,
                    old_identity: curve(1),
                    old_signing: signing(1),
                    new_epoch: 2,
                    new_identity: curve(2),
                    new_signing: signing(2),
                    generation: 2,
                    publication_digest: fingerprint,
                    reason: reason.trim_matches('"').into(),
                    signature: Vec::new(),
                };
                assert_eq!(reset.transcript().is_ok(), answer == "accepted", "{line}");
            }
            "JSON" => {
                let mut parts = value.split('\t');
                let (kind, text, go) = (
                    parts.next().unwrap(),
                    parts.next().unwrap(),
                    parts.next().unwrap(),
                );
                let rust = match kind {
                    "Key" => json_answer::<Key>(text),
                    "Bundle" => json_answer::<Bundle>(text),
                    "Reset" => json_answer::<Reset>(text),
                    "ResetReceipt" => json_answer::<ResetReceipt>(text),
                    "ResetPin" => json_answer::<ResetPin>(text),
                    other => panic!("constants.txt has JSON of {other}"),
                };
                let known = JSON_DIFFERENT
                    .iter()
                    .find(|(k, t, _)| (*k, *t) == (kind, text));
                match known {
                    Some((_, _, answer)) => {
                        assert_eq!(rust, *answer, "{kind} {text}");
                        assert_ne!(rust, go, "no longer different: {kind} {text}");
                        different += 1;
                    }
                    None if rust != go => unequal.push(format!("{kind}\t{text}\t{rust}")),
                    None => {}
                }
            }
            other => panic!("constants.txt names {other}, which this test does not know"),
        }
        seen += 1;
    }
    assert_eq!(seen, 18 + 75);
    assert_eq!(different, JSON_DIFFERENT.len());
    assert!(
        unequal.is_empty(),
        "not Go's answer:\n{}",
        unequal.join("\n")
    );
}

/// What this crate reads from a JSON text and writes for it again, or
/// "refused"; `jsonVector` of `rust/olmdir-rs/proof/constants.go` in Rust.
fn json_answer<T: Serialize + DeserializeOwned>(text: &str) -> String {
    serde_json::from_str::<T>(text).map_or("refused".into(), |v| serde_json::to_string(&v).unwrap())
}

/// The inputs of the proof for which this crate does not answer as Go's
/// `encoding/json` does, with what it answers (`rust/MAP.md`): the type,
/// the input and the answer.
const JSON_DIFFERENT: &[(&str, &str, &str)] = &[
    ("Bundle", r#"null"#, "refused"),
    ("ResetPin", r#"null"#, "refused"),
    (
        "Bundle",
        r#"{"one_time_keys":[],"signature":""}"#,
        r#"{"version":"","protocol":"","server":"","principal":"","device_id":"","account_epoch":0,"generation":0,"issued_at":0,"expires_at":0,"identity":"","signing":"","one_time_keys":null,"signature":null}"#,
    ),
    (
        "Reset",
        r#"{"signature":""}"#,
        r#"{"version":"","server":"","principal":"","device":"","transition_id":"","old_epoch":0,"old_identity":"","old_signing":"","new_epoch":0,"new_identity":"","new_signing":"","generation":0,"publication_digest":"","reason":"","signature":null}"#,
    ),
    (
        "Reset",
        r#"{"signature":[]}"#,
        r#"{"version":"","server":"","principal":"","device":"","transition_id":"","old_epoch":0,"old_identity":"","old_signing":"","new_epoch":0,"new_identity":"","new_signing":"","generation":0,"publication_digest":"","reason":"","signature":null}"#,
    ),
    ("ResetPin", r#"{"epoch":-0}"#, "refused"),
    (
        "ResetPin",
        r#"{"identity":"<&>\u2028\u2029\u007f\u0000\b\f\n\r\t\"\\/\u00e9\ud83d\ude00"}"#,
        r#"{"epoch":0,"identity":"<&>  \u0000\b\f\n\r\t\"\\/é😀","signing":""}"#,
    ),
    ("ResetPin", r#"{"identity":"\ud800"}"#, "refused"),
    ("ResetPin", r#"{"identity":"\ude00x"}"#, "refused"),
    (
        "ResetPin",
        r#"{"Identity":"a","EPOCH":3}"#,
        r#"{"epoch":0,"identity":"","signing":""}"#,
    ),
    (
        "ResetPin",
        r#"{"identity":"a","identity":"b","epoch":1,"epoch":2}"#,
        "refused",
    ),
    (
        "ResetPin",
        r#"{"identity":"a","IDENTITY":"b"}"#,
        r#"{"epoch":0,"identity":"a","signing":""}"#,
    ),
    ("ResetPin", r#"{"identity":"a","identity":null}"#, "refused"),
    (
        "ResetPin",
        r#"[]"#,
        r#"{"epoch":0,"identity":"","signing":""}"#,
    ),
];
