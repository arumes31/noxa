//! Validates a current device directory against an independently pinned noXa
//! signing identity and its authenticated keyrecord encryption key: port of
//! `internal/devicetrust`.

mod keys;
mod revocations;

use std::collections::{HashMap, HashSet};
use std::fmt;

use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD};
use noxa_gocompat_base64::decode_std_strict;
use noxa_gocompat_ed25519::verify as ed25519_verify;
use noxa_netproto::{DmDevice, device_approval_transcript};
use noxa_olmdir::{valid_curve, valid_signing, valid_text};

pub use keys::{KeyError, load_public_key, verify_key_claim};
pub use revocations::{VerifiedRevocation, verify_revocations};

/// Mirrors Go's `ErrUntrusted` ("untrusted device directory").
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UntrustedError;

impl fmt::Display for UntrustedError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("untrusted device directory")
    }
}

impl std::error::Error for UntrustedError {}

/// A validated device in an account's trust chain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Device {
    pub id: String,
    pub kind: String,
    pub signing: [u8; 32],
    pub encryption: [u8; 32],
    pub first: bool,
}

/// Validates `list` against `principal` and an independently pinned root
/// `signing` + `encryption` keypair.
pub fn verify(
    principal: &str,
    signing: &[u8],
    encryption: [u8; 32],
    list: &[DmDevice],
) -> Result<Vec<Device>, UntrustedError> {
    let out = chain(principal, list)?;
    if out.is_empty() {
        return Ok(out);
    }
    if signing.len() != 32
        || out[0].signing.as_slice() != signing
        || out[0].encryption != encryption
    {
        return Err(UntrustedError);
    }
    Ok(out)
}

/// Applies [`verify`]'s approval-chain rule with the listed first device
/// trusted by its own keys.
pub fn chain(principal: &str, list: &[DmDevice]) -> Result<Vec<Device>, UntrustedError> {
    if !valid_text(principal) || list.len() > 64 {
        return Err(UntrustedError);
    }
    if list.is_empty() {
        return Ok(Vec::new());
    }

    let mut seen_ids = HashSet::with_capacity(list.len());
    let mut keys: HashMap<&str, Device> = HashMap::new();
    let mut root: Option<&str> = None;

    for d in list {
        if !valid_text(&d.device_id) || !seen_ids.insert(d.device_id.as_str()) {
            return Err(UntrustedError);
        }
        if d.first_device {
            if root.is_some() {
                return Err(UntrustedError);
            }
            root = Some(d.device_id.as_str());
        }
        if d.ed25519_public.len() > 256 || d.x25519_public.len() != 44 {
            continue;
        }
        let Ok(k) = load_public_key(&d.ed25519_public) else {
            continue;
        };
        let Ok(x) = decode_std_strict(d.x25519_public.as_bytes()) else {
            continue;
        };
        let Ok(enc): Result<[u8; 32], _> = x.try_into() else {
            continue;
        };
        if d.revoked_at != 0
            || STANDARD.encode(enc) != d.x25519_public
            || !valid_signing(&STANDARD_NO_PAD.encode(k))
            || !valid_curve(&STANDARD_NO_PAD.encode(enc))
        {
            continue;
        }
        keys.insert(
            d.device_id.as_str(),
            Device {
                id: d.device_id.clone(),
                kind: d.kind.clone(),
                signing: k,
                encryption: enc,
                first: d.first_device,
            },
        );
    }

    let root = root.ok_or(UntrustedError)?;
    let first = keys.get(root).cloned().ok_or(UntrustedError)?;
    let mut trusted: HashSet<&str> = HashSet::from([root]);

    let mut changed = true;
    while changed {
        changed = false;
        for d in list {
            if trusted.contains(d.device_id.as_str()) || !trusted.contains(d.approved_by.as_str()) {
                continue;
            }
            if !keys.contains_key(d.device_id.as_str()) {
                continue;
            }
            let approver = &keys[d.approved_by.as_str()];
            if d.approval_signature.len() == 64
                && ed25519_verify(
                    &approver.signing,
                    &device_approval_transcript(
                        principal,
                        &d.approved_by,
                        &d.ed25519_public,
                        &d.x25519_public,
                    ),
                    &d.approval_signature,
                )
            {
                trusted.insert(d.device_id.as_str());
                changed = true;
            }
        }
    }

    let mut out = vec![first];
    for d in list {
        if d.device_id != root && trusted.contains(d.device_id.as_str()) {
            out.push(keys[d.device_id.as_str()].clone());
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use base64::engine::general_purpose::STANDARD;
    use ed25519_dalek::{Signer as _, SigningKey};
    use noxa_netproto::{
        DEVICE_REVOCATION_REASON_USER, DeviceRevocation, DmDevice, MAX_LISTED_REVOCATIONS,
        device_approval_transcript, device_revocation_transcript,
    };

    use super::*;

    fn pem_public_key(raw: &[u8]) -> String {
        format!(
            "-----BEGIN PUBLIC KEY-----\n{}\n-----END PUBLIC KEY-----\n",
            STANDARD.encode(raw)
        )
    }

    fn gen_device(seed_byte: u8) -> (String, SigningKey, [u8; 32], String, [u8; 32]) {
        let mut seed = [0u8; 32];
        seed[0] = seed_byte;
        seed[31] = seed_byte.wrapping_mul(17).wrapping_add(3);
        let sk = SigningKey::from_bytes(&seed);
        let pub_bytes = sk.verifying_key().to_bytes();
        let pem = pem_public_key(&pub_bytes);
        let mut x = [seed_byte.wrapping_add(7); 32];
        x[0] &= 248;
        x[31] = (x[31] & 127) | 64;
        (pem, sk, pub_bytes, STANDARD.encode(x), x)
    }

    #[test]
    fn verify_and_chain_edge_cases() {
        let (root_pem, root_sk, root_pub, root_x, root_x_raw) = gen_device(1);
        let (child_pem, child_sk, _, child_x, _) = gen_device(2);
        let sig = root_sk
            .sign(&device_approval_transcript(
                "alice", "root", &child_pem, &child_x,
            ))
            .to_bytes()
            .to_vec();
        let valid_list = vec![
            DmDevice {
                device_id: "root".into(),
                kind: "desktop".into(),
                ed25519_public: root_pem.clone(),
                x25519_public: root_x.clone(),
                first_device: true,
                ..Default::default()
            },
            DmDevice {
                device_id: "child".into(),
                kind: "mobile".into(),
                ed25519_public: child_pem.clone(),
                x25519_public: child_x.clone(),
                approved_by: "root".into(),
                approval_signature: sig,
                ..Default::default()
            },
        ];
        let devices = verify("alice", &root_pub, root_x_raw, &valid_list).unwrap();
        assert_eq!(devices.len(), 2);

        // Revoked root fails closed.
        let mut revoked_root = valid_list.clone();
        revoked_root[0].revoked_at = 1;
        assert_eq!(chain("alice", &revoked_root), Err(UntrustedError));

        // Duplicate device IDs fail closed.
        let dup = vec![valid_list[0].clone(), valid_list[0].clone()];
        assert_eq!(chain("alice", &dup), Err(UntrustedError));

        // Cyclic non-root devices are excluded.
        let cycle_sig = child_sk
            .sign(&device_approval_transcript(
                "alice", "child", &child_pem, &child_x,
            ))
            .to_bytes()
            .to_vec();
        let cyclic = vec![
            valid_list[0].clone(),
            DmDevice {
                device_id: "child".into(),
                kind: "mobile".into(),
                ed25519_public: child_pem,
                x25519_public: child_x,
                approved_by: "child".into(),
                approval_signature: cycle_sig,
                ..Default::default()
            },
        ];
        let out = chain("alice", &cyclic).unwrap();
        assert_eq!(out.len(), 1);

        // >64 devices fail closed.
        let too_many: Vec<DmDevice> = (0..65)
            .map(|i| DmDevice {
                device_id: format!("d{}{}", (b'a' + (i % 26) as u8) as char, i / 26),
                ..Default::default()
            })
            .collect();
        assert_eq!(chain("alice", &too_many), Err(UntrustedError));

        // Low-order X25519 root key fails closed.
        let low_x = vec![DmDevice {
            device_id: "root".into(),
            ed25519_public: root_pem,
            x25519_public: STANDARD.encode([0u8; 32]),
            first_device: true,
            ..Default::default()
        }];
        assert_eq!(chain("alice", &low_x), Err(UntrustedError));

        // Small-order Ed25519 root key fails closed.
        let mut small_ed = [0u8; 32];
        small_ed[0] = 1;
        let small_pem = pem_public_key(&small_ed);
        let small_list = vec![DmDevice {
            device_id: "root".into(),
            ed25519_public: small_pem,
            x25519_public: root_x,
            first_device: true,
            ..Default::default()
        }];
        assert_eq!(chain("alice", &small_list), Err(UntrustedError));
    }

    const TEST_X25519: &str = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";

    fn sign_revocation(
        principal: &str,
        signer_id: &str,
        signer_sk: &SigningKey,
        target_id: &str,
        target_pem: &str,
        signed_at: i64,
    ) -> DeviceRevocation {
        let tr = device_revocation_transcript(
            principal,
            signer_id,
            target_id,
            target_pem,
            TEST_X25519,
            signed_at,
            DEVICE_REVOCATION_REASON_USER,
        );
        let sig = signer_sk.sign(&tr).to_bytes().to_vec();
        DeviceRevocation {
            device_id: target_id.into(),
            ed25519_public: target_pem.into(),
            x25519_public: TEST_X25519.into(),
            revoked_at: signed_at,
            reason: DEVICE_REVOCATION_REASON_USER.into(),
            signer_device_id: signer_id.into(),
            signed_at,
            signature: sig,
        }
    }

    #[test]
    fn verify_revocations_accepts_only_chained_signatures() {
        let (root_pem, root_sk, root_pub, _, _) = gen_device(10);
        let (_laptop_pem, laptop_sk, laptop_pub, _, _) = gen_device(11);
        let (phone_pem, _, _, _, _) = gen_device(12);
        let (stranger_pem, stranger_sk, _, _, _) = gen_device(13);

        let trusted = vec![
            Device {
                id: "root".into(),
                kind: String::new(),
                signing: root_pub,
                encryption: [0; 32],
                first: true,
            },
            Device {
                id: "laptop".into(),
                kind: String::new(),
                signing: laptop_pub,
                encryption: [0; 32],
                first: false,
            },
        ];

        let good = sign_revocation(
            "alice",
            "laptop",
            &laptop_sk,
            "phone",
            &phone_pem,
            1_800_000_000,
        );
        let by_stranger = sign_revocation(
            "alice",
            "stranger",
            &stranger_sk,
            "phone",
            &phone_pem,
            1_800_000_000,
        );
        let other_account = sign_revocation(
            "mallory",
            "laptop",
            &laptop_sk,
            "phone",
            &phone_pem,
            1_800_000_000,
        );
        let root_by_laptop = sign_revocation(
            "alice",
            "laptop",
            &laptop_sk,
            "root",
            &root_pem,
            1_800_000_000,
        );
        let root_by_self =
            sign_revocation("alice", "root", &root_sk, "root", &root_pem, 1_800_000_000);
        let root_key_by_laptop = sign_revocation(
            "alice",
            "laptop",
            &laptop_sk,
            "other-id",
            &root_pem,
            1_800_000_000,
        );

        let mut retargeted = good.clone();
        retargeted.device_id = "tablet".into();
        let mut tampered_key = sign_revocation(
            "alice",
            "laptop",
            &laptop_sk,
            "phone",
            &phone_pem,
            1_800_000_000,
        );
        tampered_key.ed25519_public = stranger_pem;
        let mut tampered_time = good.clone();
        tampered_time.signed_at += 1;
        let unsigned = DeviceRevocation {
            device_id: "old".into(),
            ed25519_public: phone_pem,
            x25519_public: TEST_X25519.into(),
            revoked_at: 1,
            reason: "admin_reset".into(),
            ..Default::default()
        };

        let got = verify_revocations(
            "alice",
            &trusted,
            &[
                by_stranger,
                other_account,
                root_by_laptop,
                root_key_by_laptop,
                retargeted,
                tampered_key,
                tampered_time,
                unsigned,
                good.clone(),
                good,
                root_by_self,
            ],
        );
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].device_id, "phone");
        assert_eq!(got[0].signer_id, "laptop");
        assert_eq!(got[1].device_id, "root");
        assert_eq!(got[1].signer_id, "root");
    }

    #[test]
    fn verify_revocations_bounds_the_list() {
        let (_root_pem, root_sk, root_pub, _, _) = gen_device(20);
        let trusted = vec![Device {
            id: "root".into(),
            kind: String::new(),
            signing: root_pub,
            encryption: [0; 32],
            first: true,
        }];
        let mut list = Vec::new();
        for i in 0..MAX_LISTED_REVOCATIONS + 5 {
            let (pem, _, _, _, _) = gen_device(30 + i as u8);
            let id = format!("d{}{}", (b'a' + (i % 26) as u8) as char, i / 26);
            list.push(sign_revocation(
                "alice",
                "root",
                &root_sk,
                &id,
                &pem,
                1_800_000_000,
            ));
        }
        let got = verify_revocations("alice", &trusted, &list);
        assert_eq!(got.len(), MAX_LISTED_REVOCATIONS);
    }
}
