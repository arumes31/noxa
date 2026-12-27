//! Repeats every line of `rust/golden/devicetrust/golden.txt`.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use ed25519_dalek::{Signer as _, SigningKey};
use noxa_devicetrust::{
    Device, VerifiedRevocation, chain, load_public_key, verify, verify_key_claim,
    verify_revocations,
};
use noxa_netproto::{
    DEVICE_REVOCATION_REASON_USER, DeviceRevocation, DmDevice, device_approval_transcript,
    device_key_claim_transcript, device_revocation_transcript,
};

const GOLDEN: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../golden/devicetrust/golden.txt"
);

struct Fixture {
    id: &'static str,
    kind: &'static str,
    priv_key: SigningKey,
    pub_bytes: [u8; 32],
    pem: String,
    x_raw: [u8; 32],
    x_b64: String,
    first: bool,
}

fn pem_block(typ: &str, body: &[u8]) -> String {
    let b64 = STANDARD.encode(body);
    let mut out = format!("-----BEGIN {typ}-----\n");
    for chunk in b64.as_bytes().chunks(64) {
        out.push_str(std::str::from_utf8(chunk).unwrap());
        out.push('\n');
    }
    out.push_str(&format!("-----END {typ}-----\n"));
    out
}

fn make_fixture(id: &'static str, kind: &'static str, seed_byte: u8, first: bool) -> Fixture {
    let mut seed = [0u8; 32];
    seed[0] = seed_byte;
    seed[31] = seed_byte.wrapping_mul(17).wrapping_add(3);
    let priv_key = SigningKey::from_bytes(&seed);
    let pub_bytes = priv_key.verifying_key().to_bytes();
    let pem = pem_block("PUBLIC KEY", &pub_bytes);
    let mut x = [seed_byte.wrapping_add(7); 32];
    x[0] &= 248;
    x[31] = (x[31] & 127) | 64;
    Fixture {
        id,
        kind,
        priv_key,
        pub_bytes,
        pem,
        x_raw: x,
        x_b64: STANDARD.encode(x),
        first,
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn fmt_devices(res: Result<Vec<Device>, noxa_devicetrust::UntrustedError>) -> String {
    match res {
        Err(err) => format!("err\t{err}"),
        Ok(devs) => {
            let parts: Vec<String> = devs
                .iter()
                .map(|d| {
                    format!(
                        "{}:{}:{}:{}:{}",
                        d.id,
                        d.kind,
                        d.first,
                        hex(&d.signing),
                        hex(&d.encryption)
                    )
                })
                .collect();
            format!("ok\t{}\t{}", devs.len(), parts.join(","))
        }
    }
}

fn fmt_revocations(revs: &[VerifiedRevocation]) -> String {
    let parts: Vec<String> = revs
        .iter()
        .map(|r| format!("{}:{}:{}", r.device_id, r.signer_id, r.signed_at))
        .collect();
    format!("{}\t{}", revs.len(), parts.join(","))
}

#[test]
fn golden() {
    let text = std::fs::read_to_string(GOLDEN).expect("golden file");
    let root = make_fixture("root", "desktop", 1, true);
    let laptop = make_fixture("laptop", "desktop", 2, false);
    let phone = make_fixture("phone", "mobile", 3, false);
    let stranger = make_fixture("stranger", "web", 4, false);

    let mut small_order_identity = [0u8; 32];
    small_order_identity[0] = 1;
    let mut small_order_two = [0xffu8; 32];
    small_order_two[0] = 0xec;
    small_order_two[31] = 0x7f;
    let mut non_point = [0u8; 32];
    non_point[0] = 0x02;

    let claim_sig = root
        .priv_key
        .sign(&device_key_claim_transcript(
            "device:alice",
            &root.pem,
            &root.x_b64,
        ))
        .to_bytes()
        .to_vec();
    let mut bad_claim = claim_sig.clone();
    bad_claim[0] ^= 0x01;

    let approve = |principal: &str, approver: &Fixture, target: &Fixture| -> DmDevice {
        let sig = approver
            .priv_key
            .sign(&device_approval_transcript(
                principal,
                approver.id,
                &target.pem,
                &target.x_b64,
            ))
            .to_bytes()
            .to_vec();
        DmDevice {
            device_id: target.id.into(),
            kind: target.kind.into(),
            ed25519_public: target.pem.clone(),
            x25519_public: target.x_b64.clone(),
            first_device: target.first,
            approved_by: approver.id.into(),
            approval_signature: sig,
            ..Default::default()
        }
    };
    let root_dev = DmDevice {
        device_id: root.id.into(),
        kind: root.kind.into(),
        ed25519_public: root.pem.clone(),
        x25519_public: root.x_b64.clone(),
        first_device: true,
        ..Default::default()
    };
    let laptop_dev = approve("alice", &root, &laptop);
    let phone_dev = approve("alice", &laptop, &phone);
    let chain_out_of_order = vec![phone_dev.clone(), laptop_dev.clone(), root_dev.clone()];

    let mut count = 0usize;
    for (index, line) in text.lines().enumerate() {
        let fields: Vec<&str> = line.split('\t').collect();
        let got = match (fields[0], fields[1]) {
            ("load_key", name) => {
                let pem_input = match name {
                    "valid" => root.pem.clone(),
                    "no_pem" => "not a pem block".into(),
                    "wrong_type" => pem_block("PRIVATE KEY", &root.pub_bytes),
                    "wrong_type_quote" => pem_block(r#"BAD"KEY"#, &root.pub_bytes),
                    "short_31" => pem_block("PUBLIC KEY", &root.pub_bytes[..31]),
                    "long_33" => {
                        let mut v = root.pub_bytes.to_vec();
                        v.push(0);
                        pem_block("PUBLIC KEY", &v)
                    }
                    "empty_0" => pem_block("PUBLIC KEY", &[]),
                    "small_order_id" => pem_block("PUBLIC KEY", &small_order_identity),
                    "small_order_2" => pem_block("PUBLIC KEY", &small_order_two),
                    "non_point" => pem_block("PUBLIC KEY", &non_point),
                    "with_prefix_and_crlf" => {
                        format!("leading garbage\r\n{}", root.pem.replace('\n', "\r\n"))
                    }
                    other => panic!("unknown load_key {other}"),
                };
                match load_public_key(&pem_input) {
                    Ok(k) => format!("load_key\t{name}\tok\t{}", hex(&k)),
                    Err(e) => format!("load_key\t{name}\terr\t{e}"),
                }
            }
            ("key_claim", name) => {
                let ok = match name {
                    "valid" => verify_key_claim("device:alice", &root.pem, &root.x_b64, &claim_sig),
                    "wrong_ref" => {
                        verify_key_claim("device:bob", &root.pem, &root.x_b64, &claim_sig)
                    }
                    "wrong_x" => {
                        verify_key_claim("device:alice", &root.pem, &laptop.x_b64, &claim_sig)
                    }
                    "tampered_sig" => {
                        verify_key_claim("device:alice", &root.pem, &root.x_b64, &bad_claim)
                    }
                    "short_sig" => {
                        verify_key_claim("device:alice", &root.pem, &root.x_b64, &claim_sig[..63])
                    }
                    "bad_pem" => verify_key_claim("device:alice", "nope", &root.x_b64, &claim_sig),
                    other => panic!("unknown key_claim {other}"),
                };
                format!("key_claim\t{name}\t{ok}")
            }
            ("verify", name) => {
                let res = match name {
                    "out_of_order_3" => {
                        verify("alice", &root.pub_bytes, root.x_raw, &chain_out_of_order)
                    }
                    "wrong_signing" => {
                        verify("alice", &laptop.pub_bytes, root.x_raw, &chain_out_of_order)
                    }
                    "short_signing" => verify(
                        "alice",
                        &root.pub_bytes[..16],
                        root.x_raw,
                        &chain_out_of_order,
                    ),
                    "wrong_enc" => {
                        verify("alice", &root.pub_bytes, laptop.x_raw, &chain_out_of_order)
                    }
                    "empty" => verify("alice", &[], [0; 32], &[]),
                    other => panic!("unknown verify {other}"),
                };
                format!("verify\t{name}\t{}", fmt_devices(res))
            }
            ("chain", name) => {
                let res = match name {
                    "out_of_order_3" => chain("alice", &chain_out_of_order),
                    "empty" => chain("alice", &[]),
                    "bad_principal_empty" => chain("", std::slice::from_ref(&root_dev)),
                    "bad_principal_ctrl" => chain("al\nice", std::slice::from_ref(&root_dev)),
                    "dup_id" => chain("alice", &[root_dev.clone(), root_dev.clone()]),
                    "two_roots" => {
                        let mut second_root = laptop_dev.clone();
                        second_root.first_device = true;
                        chain("alice", &[root_dev.clone(), second_root])
                    }
                    "no_root" => chain("alice", std::slice::from_ref(&laptop_dev)),
                    "revoked_root" => {
                        let mut rr = root_dev.clone();
                        rr.revoked_at = 1;
                        chain("alice", &[rr, laptop_dev.clone()])
                    }
                    "revoked_child_breaks_grandchild" => {
                        let mut rc = laptop_dev.clone();
                        rc.revoked_at = 1_700_000_000;
                        chain("alice", &[root_dev.clone(), rc, phone_dev.clone()])
                    }
                    "cyclic_children" => {
                        let ca = approve("alice", &phone, &laptop);
                        let cb = approve("alice", &laptop, &phone);
                        chain("alice", &[root_dev.clone(), ca, cb])
                    }
                    "unapproved_ignored" => {
                        let unapproved = DmDevice {
                            device_id: stranger.id.into(),
                            kind: stranger.kind.into(),
                            ed25519_public: stranger.pem.clone(),
                            x25519_public: stranger.x_b64.clone(),
                            approved_by: "root".into(),
                            approval_signature: vec![0u8; 64],
                            ..Default::default()
                        };
                        chain("alice", &[root_dev.clone(), unapproved])
                    }
                    "low_order_x" => {
                        let mut lx = root_dev.clone();
                        lx.x25519_public = STANDARD.encode([0u8; 32]);
                        chain("alice", &[lx])
                    }
                    "small_order_ed" => {
                        let mut se = root_dev.clone();
                        se.ed25519_public = pem_block("PUBLIC KEY", &small_order_identity);
                        chain("alice", &[se])
                    }
                    other => panic!("unknown chain {other}"),
                };
                format!("chain\t{name}\t{}", fmt_devices(res))
            }
            ("revocations", "mixed") => {
                let trusted = vec![
                    Device {
                        id: root.id.into(),
                        kind: String::new(),
                        signing: root.pub_bytes,
                        encryption: [0; 32],
                        first: true,
                    },
                    Device {
                        id: laptop.id.into(),
                        kind: String::new(),
                        signing: laptop.pub_bytes,
                        encryption: [0; 32],
                        first: false,
                    },
                ];
                let sign_rev = |principal: &str,
                                signer: &Fixture,
                                target_id: &str,
                                target_pem: &str,
                                target_x: &str,
                                signed_at: i64|
                 -> DeviceRevocation {
                    let tr = device_revocation_transcript(
                        principal,
                        signer.id,
                        target_id,
                        target_pem,
                        target_x,
                        signed_at,
                        DEVICE_REVOCATION_REASON_USER,
                    );
                    let sig = signer.priv_key.sign(&tr).to_bytes().to_vec();
                    DeviceRevocation {
                        device_id: target_id.into(),
                        ed25519_public: target_pem.into(),
                        x25519_public: target_x.into(),
                        revoked_at: signed_at,
                        reason: DEVICE_REVOCATION_REASON_USER.into(),
                        signer_device_id: signer.id.into(),
                        signed_at,
                        signature: sig,
                    }
                };
                let good = sign_rev(
                    "alice",
                    &laptop,
                    phone.id,
                    &phone.pem,
                    &phone.x_b64,
                    1_800_000_000,
                );
                let by_stranger = sign_rev(
                    "alice",
                    &stranger,
                    phone.id,
                    &phone.pem,
                    &phone.x_b64,
                    1_800_000_000,
                );
                let other_acct = sign_rev(
                    "mallory",
                    &laptop,
                    phone.id,
                    &phone.pem,
                    &phone.x_b64,
                    1_800_000_000,
                );
                let root_by_laptop = sign_rev(
                    "alice",
                    &laptop,
                    root.id,
                    &root.pem,
                    &root.x_b64,
                    1_800_000_000,
                );
                let root_by_self = sign_rev(
                    "alice",
                    &root,
                    root.id,
                    &root.pem,
                    &root.x_b64,
                    1_800_000_000,
                );
                let root_key_alias = sign_rev(
                    "alice",
                    &laptop,
                    "alias",
                    &root.pem,
                    &root.x_b64,
                    1_800_000_000,
                );
                let mut retargeted = good.clone();
                retargeted.device_id = "tablet".into();
                let unsigned = DeviceRevocation {
                    device_id: "old".into(),
                    ed25519_public: phone.pem.clone(),
                    x25519_public: phone.x_b64.clone(),
                    revoked_at: 1,
                    reason: "admin_reset".into(),
                    ..Default::default()
                };
                let revs = verify_revocations(
                    "alice",
                    &trusted,
                    &[
                        by_stranger,
                        other_acct,
                        root_by_laptop,
                        root_key_alias,
                        retargeted,
                        unsigned,
                        good.clone(),
                        good,
                        root_by_self,
                    ],
                );
                format!("revocations\tmixed\t{}", fmt_revocations(&revs))
            }
            other => panic!("line {}: unknown case {other:?}", index + 1),
        };
        assert_eq!(got, line, "line {}", index + 1);
        count += 1;
    }

    println!("golden devicetrust: {count} lines");
}
