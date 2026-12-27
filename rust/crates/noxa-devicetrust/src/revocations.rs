//! Signed revocation verification (port of `internal/devicetrust/revocations.go`).

use std::collections::{HashMap, HashSet};

use noxa_gocompat_ed25519::verify;
use noxa_netproto::{
    DeviceRevocation, MAX_LISTED_REVOCATIONS, device_revocation_transcript, valid_revocation_fields,
};

use crate::{Device, load_public_key};

/// A revocation whose signature chains to the account's pinned identity: a
/// device of the trusted set signed it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedRevocation {
    pub device_id: String,
    pub ed25519_public: String,
    pub signer_id: String,
    pub signed_at: i64,
}

/// Returns the signed revocations of `principal` that a device in `trusted`
/// signed over `device_revocation_transcript`.
#[must_use]
pub fn verify_revocations(
    principal: &str,
    trusted: &[Device],
    list: &[DeviceRevocation],
) -> Vec<VerifiedRevocation> {
    let list = if list.len() > MAX_LISTED_REVOCATIONS {
        &list[..MAX_LISTED_REVOCATIONS]
    } else {
        list
    };
    let mut by_id = HashMap::with_capacity(trusted.len());
    let mut root = "";
    let mut root_key: Option<[u8; 32]> = None;
    for d in trusted {
        by_id.insert(d.id.as_str(), d);
        if d.first {
            root = d.id.as_str();
            root_key = Some(d.signing);
        }
    }
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for r in list {
        if !r.signed() || !valid_revocation_fields(r) || seen.contains(r.device_id.as_str()) {
            continue;
        }
        let Some(signer) = by_id.get(r.signer_device_id.as_str()) else {
            continue;
        };
        let Ok(key) = load_public_key(&r.ed25519_public) else {
            continue;
        };
        if (r.device_id == root || root_key.is_some_and(|rk| key == rk))
            && (r.device_id != root || r.signer_device_id != root)
        {
            continue;
        }
        let transcript = device_revocation_transcript(
            principal,
            &r.signer_device_id,
            &r.device_id,
            &r.ed25519_public,
            &r.x25519_public,
            r.signed_at,
            &r.reason,
        );
        if !verify(&signer.signing, &transcript, &r.signature) {
            continue;
        }
        seen.insert(r.device_id.as_str());
        out.push(VerifiedRevocation {
            device_id: r.device_id.clone(),
            ed25519_public: r.ed25519_public.clone(),
            signer_id: r.signer_device_id.clone(),
            signed_at: r.signed_at,
        });
    }
    out
}
