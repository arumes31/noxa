use std::fs;
use std::path::PathBuf;

use aws_lc_rs::encoding::AsDer;
use aws_lc_rs::rand::SystemRandom;
use aws_lc_rs::signature::{ECDSA_P256_SHA256_ASN1_SIGNING, EcdsaKeyPair, Ed25519KeyPair, KeyPair};
use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD as BASE64_STANDARD, URL_SAFE_NO_PAD};
use ed25519_dalek::SigningKey;
use noxa_deviceproof::{ErrProof, RevokedFn, certificate_issuer, verify};
use noxa_netproto::{
    DmDevice, PasskeyCertificate, PasskeyLoginProof, WireEncode as _, device_approval_transcript,
    passkey_device_challenge,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        use std::fmt::Write as _;
        let _ = write!(out, "{b:02x}");
    }
    out
}

fn hex_decode(s: &str) -> Vec<u8> {
    assert!(s.len().is_multiple_of(2));
    let mut out = Vec::with_capacity(s.len() / 2);
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        let hi = (b[i] as char).to_digit(16).unwrap() as u8;
        let lo = (b[i + 1] as char).to_digit(16).unwrap() as u8;
        out.push((hi << 4) | lo);
        i += 2;
    }
    out
}

fn pem_block(kind: &str, raw: &[u8]) -> String {
    let enc = BASE64_STANDARD.encode(raw);
    let mut out = format!("-----BEGIN {kind}-----\n");
    for chunk in enc.as_bytes().chunks(64) {
        out.push_str(std::str::from_utf8(chunk).unwrap());
        out.push('\n');
    }
    out.push_str(&format!("-----END {kind}-----\n"));
    out
}

fn deterministic_ed25519(tag: u8) -> (String, String, [u8; 32], [u8; 64]) {
    let mut seed = [0u8; 32];
    for (i, b) in seed.iter_mut().enumerate() {
        *b = tag.wrapping_add(i as u8);
    }
    let sk = SigningKey::from_bytes(&seed);
    let pub_raw = sk.verifying_key().to_bytes();
    let mut priv_raw = [0u8; 64];
    priv_raw[..32].copy_from_slice(&seed);
    priv_raw[32..].copy_from_slice(&pub_raw);
    (
        pem_block("PUBLIC KEY", &pub_raw),
        pem_block("PRIVATE KEY", &priv_raw),
        pub_raw,
        priv_raw,
    )
}

fn ed25519_spki(pub_raw: &[u8; 32]) -> Vec<u8> {
    // Standard RFC 8410 Ed25519 SubjectPublicKeyInfo prefix (12 bytes) + 32-byte key.
    let mut out = vec![
        0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00,
    ];
    out.extend_from_slice(pub_raw);
    out
}

#[allow(clippy::too_many_arguments)]
fn build_ed25519_proof(
    principal: &str,
    rp_id: &str,
    origin: &str,
    cred_pub: &[u8; 32],
    cred_priv: &[u8; 64],
    root_pem: &str,
    root_priv: &str,
    issuer_pem: &str,
    issuer_priv: &str,
    device_ed: &str,
    device_x: &str,
    flags: u8,
    cross: bool,
) -> (Vec<u8>, PasskeyCertificate) {
    let x = BASE64_STANDARD.encode([0u8; 32]);
    let app_sig = noxa_auth::sign_challenge(
        root_priv,
        &device_approval_transcript(principal, "master", issuer_pem, &x),
    )
    .unwrap()
    .to_vec();
    let issuer = DmDevice {
        device_id: "phone".into(),
        ed25519_public: issuer_pem.into(),
        x25519_public: x.clone(),
        approved_by: "master".into(),
        approval_signature: app_sig,
        ..Default::default()
    };
    let mut cert = PasskeyCertificate {
        algorithm: -8,
        principal: principal.into(),
        issuer: "phone".into(),
        credential_id: "Y3JlZC1lZA".into(),
        public_key: ed25519_spki(cred_pub),
        rp_id: rp_id.into(),
        origin: origin.into(),
        signature: Vec::new(),
        chain: vec![
            DmDevice {
                device_id: "master".into(),
                first_device: true,
                ed25519_public: root_pem.into(),
                x25519_public: x,
                ..Default::default()
            },
            issuer,
        ],
    };
    cert.signature = noxa_auth::sign_challenge(issuer_priv, &cert.transcript())
        .unwrap()
        .to_vec();

    let mut nonce = vec![0u8; 32];
    for (i, b) in nonce.iter_mut().enumerate() {
        *b = 0xa0u8.wrapping_add(i as u8);
    }
    let data = serde_json::to_vec(&serde_json::json!({
        "type": "webauthn.get",
        "challenge": URL_SAFE_NO_PAD.encode(passkey_device_challenge(&nonce, device_ed, device_x)),
        "origin": origin,
        "crossOrigin": cross,
    }))
    .unwrap();
    let rp_hash = Sha256::digest(rp_id.as_bytes());
    let mut ad = Vec::with_capacity(37);
    ad.extend_from_slice(&rp_hash);
    ad.extend_from_slice(&[flags, 0, 0, 0, 1]);
    let client_hash = Sha256::digest(&data);
    let mut signed = Vec::with_capacity(ad.len() + client_hash.len());
    signed.extend_from_slice(&ad);
    signed.extend_from_slice(&client_hash);
    let sig = noxa_gocompat_ed25519::sign(cred_priv, &signed).unwrap();
    let assertion = serde_json::to_vec(&serde_json::json!({
        "type": "public-key",
        "rawId": cert.credential_id,
        "response": {
            "clientDataJSON": URL_SAFE_NO_PAD.encode(&data),
            "authenticatorData": URL_SAFE_NO_PAD.encode(&ad),
            "signature": URL_SAFE_NO_PAD.encode(sig),
        }
    }))
    .unwrap();
    let proof = PasskeyLoginProof {
        certificate: cert.clone(),
        nonce,
        assertion: Some(assertion),
    };
    let mut raw = Vec::new();
    proof.wire_encode(&mut raw).unwrap();
    (raw, cert)
}

#[derive(Serialize, Deserialize)]
struct InteropBundle {
    principal: String,
    root_hex: String,
    device_ed: String,
    device_x: String,
    rp_host: String,
    proof_json: String,
}

#[test]
fn golden() {
    let text = include_str!("../../../golden/deviceproof/golden.txt");

    let (root_pem, root_priv, root_pub, _) = deterministic_ed25519(0x10);
    let (issuer_pem, issuer_priv, _, _) = deterministic_ed25519(0x30);
    let (device_ed, _, _, _) = deterministic_ed25519(0x50);
    let (_, _, cred_pub, cred_priv) = deterministic_ed25519(0x70);

    let mut target_x = [0u8; 32];
    target_x[0] = 9;
    let device_x = BASE64_STANDARD.encode(target_x);

    let (raw, cert) = build_ed25519_proof(
        "account",
        "example.test",
        "https://example.test",
        &cred_pub,
        &cred_priv,
        &root_pem,
        &root_priv,
        &issuer_pem,
        &issuer_priv,
        &device_ed,
        &device_x,
        5,
        false,
    );

    // Read Go-generated live ECDSA P-256 proof when NOXA_GOLDEN_IN is set.
    if let Ok(in_dir) = std::env::var("NOXA_GOLDEN_IN") {
        let path = PathBuf::from(in_dir).join("go_ecdsa_proof.json");
        let raw = fs::read(&path).unwrap_or_else(|e| {
            panic!(
                "NOXA_GOLDEN_IN set but failed to read {}: {e}",
                path.display()
            )
        });
        let b: InteropBundle = serde_json::from_slice(&raw).unwrap();
        let root = hex_decode(&b.root_hex);
        verify(
            &b.principal,
            &root,
            &b.device_ed,
            &b.device_x,
            b.proof_json.as_bytes(),
            &b.rp_host,
            None,
        )
        .expect("Rust verify rejected Go ECDSA proof");
    }

    let raw_no_uv = build_ed25519_proof(
        "account",
        "example.test",
        "https://example.test",
        &cred_pub,
        &cred_priv,
        &root_pem,
        &root_priv,
        &issuer_pem,
        &issuer_priv,
        &device_ed,
        &device_x,
        1,
        false,
    )
    .0;
    let raw_no_up = build_ed25519_proof(
        "account",
        "example.test",
        "https://example.test",
        &cred_pub,
        &cred_priv,
        &root_pem,
        &root_priv,
        &issuer_pem,
        &issuer_priv,
        &device_ed,
        &device_x,
        4,
        false,
    )
    .0;
    let raw_cross = build_ed25519_proof(
        "account",
        "example.test",
        "https://example.test",
        &cred_pub,
        &cred_priv,
        &root_pem,
        &root_priv,
        &issuer_pem,
        &issuer_priv,
        &device_ed,
        &device_x,
        5,
        true,
    )
    .0;
    let raw_single = build_ed25519_proof(
        "account",
        "localhost",
        "https://localhost",
        &cred_pub,
        &cred_priv,
        &root_pem,
        &root_priv,
        &issuer_pem,
        &issuer_priv,
        &device_ed,
        &device_x,
        5,
        false,
    )
    .0;
    let raw_ip = build_ed25519_proof(
        "account",
        "127.0.0.1",
        "https://127.0.0.1",
        &cred_pub,
        &cred_priv,
        &root_pem,
        &root_priv,
        &issuer_pem,
        &issuer_priv,
        &device_ed,
        &device_x,
        5,
        false,
    )
    .0;
    let raw_path = build_ed25519_proof(
        "account",
        "example.test",
        "https://example.test/",
        &cred_pub,
        &cred_priv,
        &root_pem,
        &root_priv,
        &issuer_pem,
        &issuer_priv,
        &device_ed,
        &device_x,
        5,
        false,
    )
    .0;
    let raw_port = build_ed25519_proof(
        "account",
        "example.test",
        "https://chat.example.test:8443",
        &cred_pub,
        &cred_priv,
        &root_pem,
        &root_priv,
        &issuer_pem,
        &issuer_priv,
        &device_ed,
        &device_x,
        5,
        false,
    )
    .0;

    let mut count = 0usize;
    for (idx, line) in text.lines().enumerate() {
        let fields: Vec<&str> = line.split('\t').collect();
        let got = match fields[0] {
            "err" if fields[1] == "ErrProof" => format!("err\tErrProof\t{ErrProof}"),
            "issuer" if fields[1] == "valid" => {
                let k = certificate_issuer(&cert, "account", &root_pub, None).unwrap();
                format!("issuer\tvalid\t{}", hex_encode(&k))
            }
            "verify" => {
                let name = fields[1];
                let rev_phone = |d: &DmDevice| d.device_id == "phone";
                let rev_master = |d: &DmDevice| d.device_id == "master";
                let rev_tablet = |d: &DmDevice| d.device_id == "tablet";
                let zero_x = BASE64_STANDARD.encode([0u8; 32]);
                let res = match name {
                    "valid_exact" => verify(
                        "account",
                        &root_pub,
                        &device_ed,
                        &device_x,
                        &raw,
                        "example.test",
                        None,
                    ),
                    "valid_subdomain" => verify(
                        "account",
                        &root_pub,
                        &device_ed,
                        &device_x,
                        &raw,
                        "chat.example.test",
                        None,
                    ),
                    "wrong_principal" => verify(
                        "other",
                        &root_pub,
                        &device_ed,
                        &device_x,
                        &raw,
                        "example.test",
                        None,
                    ),
                    "wrong_rphost" => verify(
                        "account",
                        &root_pub,
                        &device_ed,
                        &device_x,
                        &raw,
                        "attacker.test",
                        None,
                    ),
                    "empty_rphost" => {
                        verify("account", &root_pub, &device_ed, &device_x, &raw, "", None)
                    }
                    "revoked_issuer" => verify(
                        "account",
                        &root_pub,
                        &device_ed,
                        &device_x,
                        &raw,
                        "example.test",
                        Some(&rev_phone as RevokedFn<'_>),
                    ),
                    "revoked_root" => verify(
                        "account",
                        &root_pub,
                        &device_ed,
                        &device_x,
                        &raw,
                        "example.test",
                        Some(&rev_master as RevokedFn<'_>),
                    ),
                    "revoked_unrelated" => verify(
                        "account",
                        &root_pub,
                        &device_ed,
                        &device_x,
                        &raw,
                        "example.test",
                        Some(&rev_tablet as RevokedFn<'_>),
                    ),
                    "empty_raw" => verify(
                        "account",
                        &root_pub,
                        &device_ed,
                        &device_x,
                        b"",
                        "example.test",
                        None,
                    ),
                    "bad_json" => verify(
                        "account",
                        &root_pub,
                        &device_ed,
                        &device_x,
                        b"{",
                        "example.test",
                        None,
                    ),
                    "low_order_x25519" => verify(
                        "account",
                        &root_pub,
                        &device_ed,
                        &zero_x,
                        &raw,
                        "example.test",
                        None,
                    ),
                    other => panic!("unexpected verify case: {other}"),
                };
                match res {
                    Ok(()) => format!("verify\t{name}\tok"),
                    Err(e) => format!("verify\t{name}\terr\t{e}"),
                }
            }
            "verify_edge" => {
                let name = fields[1];
                let res = match name {
                    "no_uv" => verify(
                        "account",
                        &root_pub,
                        &device_ed,
                        &device_x,
                        &raw_no_uv,
                        "example.test",
                        None,
                    ),
                    "no_up" => verify(
                        "account",
                        &root_pub,
                        &device_ed,
                        &device_x,
                        &raw_no_up,
                        "example.test",
                        None,
                    ),
                    "cross_origin" => verify(
                        "account",
                        &root_pub,
                        &device_ed,
                        &device_x,
                        &raw_cross,
                        "example.test",
                        None,
                    ),
                    "single_label_rpid" => verify(
                        "account",
                        &root_pub,
                        &device_ed,
                        &device_x,
                        &raw_single,
                        "localhost",
                        None,
                    ),
                    "ip_rpid" => verify(
                        "account",
                        &root_pub,
                        &device_ed,
                        &device_x,
                        &raw_ip,
                        "127.0.0.1",
                        None,
                    ),
                    "origin_with_path" => verify(
                        "account",
                        &root_pub,
                        &device_ed,
                        &device_x,
                        &raw_path,
                        "example.test",
                        None,
                    ),
                    "origin_with_port" => verify(
                        "account",
                        &root_pub,
                        &device_ed,
                        &device_x,
                        &raw_port,
                        "example.test",
                        None,
                    ),
                    other => panic!("unexpected verify_edge case: {other}"),
                };
                match res {
                    Ok(()) => format!("verify_edge\t{name}\tok"),
                    Err(e) => format!("verify_edge\t{name}\terr\t{e}"),
                }
            }
            other => panic!("unexpected golden line {}: {other}", idx + 1),
        };
        assert_eq!(got, line, "golden mismatch on line {}", idx + 1);
        count += 1;
    }

    // Write Rust-generated Ed25519 and ECDSA P-256 proofs for Go -verify readback.
    if let Ok(out_dir) = std::env::var("NOXA_GOLDEN_OUT") {
        let rng = SystemRandom::new();
        let ec_pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &rng).unwrap();
        let ec_kp =
            EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, ec_pkcs8.as_ref()).unwrap();
        let ec_spki = ec_kp.public_key().as_der().unwrap().as_ref().to_vec();

        let mut ec_cert = cert.clone();
        ec_cert.algorithm = -7;
        ec_cert.credential_id = "cnVzdC1lYw".into();
        ec_cert.public_key = ec_spki;
        ec_cert.signature = noxa_auth::sign_challenge(&issuer_priv, &ec_cert.transcript())
            .unwrap()
            .to_vec();
        let ec_nonce = vec![0x55u8; 32];
        let ec_data = serde_json::to_vec(&serde_json::json!({
            "type": "webauthn.get",
            "challenge": URL_SAFE_NO_PAD.encode(passkey_device_challenge(&ec_nonce, &device_ed, &device_x)),
            "origin": "https://example.test",
            "crossOrigin": false,
        }))
        .unwrap();
        let rp_hash = Sha256::digest(b"example.test");
        let mut ad = Vec::with_capacity(37);
        ad.extend_from_slice(&rp_hash);
        ad.extend_from_slice(&[5, 0, 0, 0, 2]);
        let ch = Sha256::digest(&ec_data);
        let mut signed = Vec::with_capacity(ad.len() + ch.len());
        signed.extend_from_slice(&ad);
        signed.extend_from_slice(&ch);
        let ec_sig = ec_kp.sign(&rng, &signed).unwrap();
        let ec_assertion = serde_json::to_vec(&serde_json::json!({
            "type": "public-key",
            "rawId": ec_cert.credential_id,
            "response": {
                "clientDataJSON": URL_SAFE_NO_PAD.encode(&ec_data),
                "authenticatorData": URL_SAFE_NO_PAD.encode(&ad),
                "signature": URL_SAFE_NO_PAD.encode(ec_sig.as_ref()),
            }
        }))
        .unwrap();
        let mut ec_raw = Vec::new();
        PasskeyLoginProof {
            certificate: ec_cert,
            nonce: ec_nonce,
            assertion: Some(ec_assertion),
        }
        .wire_encode(&mut ec_raw)
        .unwrap();

        // Also build a fresh Ed25519 proof using aws-lc-rs Ed25519KeyPair SPKI.
        let ed_pkcs8 = Ed25519KeyPair::generate_pkcs8(&rng).unwrap();
        let ed_kp = Ed25519KeyPair::from_pkcs8(ed_pkcs8.as_ref()).unwrap();
        let mut ed_cert = cert;
        ed_cert.algorithm = -8;
        ed_cert.credential_id = "cnVzdC1lZA".into();
        ed_cert.public_key = ed_kp.public_key().as_der().unwrap().as_ref().to_vec();
        ed_cert.signature = noxa_auth::sign_challenge(&issuer_priv, &ed_cert.transcript())
            .unwrap()
            .to_vec();
        let ed_nonce = vec![0x77u8; 32];
        let ed_data = serde_json::to_vec(&serde_json::json!({
            "type": "webauthn.get",
            "challenge": URL_SAFE_NO_PAD.encode(passkey_device_challenge(&ed_nonce, &device_ed, &device_x)),
            "origin": "https://example.test",
            "crossOrigin": false,
        }))
        .unwrap();
        let ed_ch = Sha256::digest(&ed_data);
        let mut ed_signed = Vec::with_capacity(ad.len() + ed_ch.len());
        ed_signed.extend_from_slice(&ad);
        ed_signed.extend_from_slice(&ed_ch);
        let ed_sig = ed_kp.sign(&ed_signed);
        let ed_assertion = serde_json::to_vec(&serde_json::json!({
            "type": "public-key",
            "rawId": ed_cert.credential_id,
            "response": {
                "clientDataJSON": URL_SAFE_NO_PAD.encode(&ed_data),
                "authenticatorData": URL_SAFE_NO_PAD.encode(&ad),
                "signature": URL_SAFE_NO_PAD.encode(ed_sig.as_ref()),
            }
        }))
        .unwrap();
        let mut ed_raw = Vec::new();
        PasskeyLoginProof {
            certificate: ed_cert,
            nonce: ed_nonce,
            assertion: Some(ed_assertion),
        }
        .wire_encode(&mut ed_raw)
        .unwrap();

        let bundles = vec![
            InteropBundle {
                principal: "account".into(),
                root_hex: hex_encode(&root_pub),
                device_ed: device_ed.clone(),
                device_x: device_x.clone(),
                rp_host: "example.test".into(),
                proof_json: String::from_utf8(ec_raw).unwrap(),
            },
            InteropBundle {
                principal: "account".into(),
                root_hex: hex_encode(&root_pub),
                device_ed,
                device_x,
                rp_host: "sub.example.test".into(),
                proof_json: String::from_utf8(ed_raw).unwrap(),
            },
        ];
        fs::write(
            PathBuf::from(out_dir).join("deviceproof_interop.json"),
            serde_json::to_vec(&bundles).unwrap(),
        )
        .unwrap();
    }

    println!("golden deviceproof: {count} lines");
}
