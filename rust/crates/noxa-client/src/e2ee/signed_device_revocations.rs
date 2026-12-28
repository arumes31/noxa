//! Signed device revocation pinning, filtering, and notification
//! (port of `client/signed_device_revocations.go`).

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

use noxa_devicetrust::{Device as TrustDevice, VerifiedRevocation, verify_revocations};
use noxa_netproto::{DeviceRevocation, DmDevice, MAX_LISTED_REVOCATIONS, valid_revocation_fields};
use serde::{Deserialize, Serialize};
use tracing::warn;

use crate::fs_util::write_private_file_atomic;
use crate::identity::Identity;
use crate::identity_local_data::{ERR_IDENTITY_DELETED, dm_pin_owner_tag, dm_pin_path_for};
use crate::ratchet::RatchetConsumer;
use crate::security::srv::canonical_server_destination;

use super::device_revocations::OwnDeviceRevocations;
use super::dm_devices::DmTrustedDevice;
use super::dm_identity_trust::DmTrustStore;
use super::nacl::{lock_state_dir, read_private_regular_file, reject_existing_symlink};

/// Maximum signed revocation pins kept per account (`maxSignedRevocationPins`).
pub const MAX_SIGNED_REVOCATION_PINS: usize = 256;

/// Maximum persisted signed-revocations file size (256 KiB).
const MAX_SIGNED_REVOCATIONS_BYTES: usize = 256 * 1024;

/// Maximum per-session revocation notice entries kept in memory.
const MAX_REVOCATION_NOTICES: usize = 4096;

/// Maximum per-session revocation baseline accounts kept in memory.
const MAX_REVOCATION_BASELINES: usize = 4096;

/// One verified signed device revocation (`signedRevocationPin`).
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignedRevocationPin {
    pub device_id: String,
    #[serde(rename = "ed25519_public_key")]
    pub ed25519_public: String,
    #[serde(rename = "signer_device_id")]
    pub signer_id: String,
    pub signed_at: i64,
}

/// Persisted signed-revocation record for one account (`signedRevocationRecord`).
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignedRevocationRecord {
    #[serde(default)]
    pub version: i32,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub owner: String,
    #[serde(default)]
    pub pins: Vec<SignedRevocationPin>,
}

/// Event payload emitted as `"device_revoked"` (`DeviceRevokedEvent`).
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceRevokedEvent {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub tab_id: String,
    pub unique_id: String,
    pub device_id: String,
    pub signed: bool,
    #[serde(
        default,
        rename = "signer_device_id",
        skip_serializing_if = "String::is_empty"
    )]
    pub signer_id: String,
}

/// Computes the file path for `uid`'s pinned signed device revocations
/// (`signedRevocationsPath`).
pub fn signed_revocations_path(
    trust: &DmTrustStore,
    identity: &Identity,
    addr: &str,
    uid: &str,
) -> Result<PathBuf, String> {
    if trust.fence().is_deleted(&identity.public_key) {
        return Err(ERR_IDENTITY_DELETED.to_owned());
    }
    let local = noxa_auth::load_public_key(&identity.public_key).map_err(|e| e.to_string())?;
    let server =
        canonical_server_destination(addr).map_err(|_| "server identity unavailable".to_owned())?;
    if server.is_empty() || uid.is_empty() {
        return Err("server identity unavailable".to_owned());
    }
    Ok(dm_pin_path_for(
        trust.root(),
        &local,
        &server,
        &format!("\x00signed-device-revocations\x00{uid}"),
    ))
}

/// Reads a signed revocation record from `path` (`readSignedRevocations`).
pub fn read_signed_revocations(path: &Path) -> Result<SignedRevocationRecord, String> {
    let Some(raw) =
        read_private_regular_file(path, MAX_SIGNED_REVOCATIONS_BYTES).map_err(|e| e.to_string())?
    else {
        return Ok(SignedRevocationRecord::default());
    };
    serde_json::from_slice(&raw).map_err(|_| "corrupt signed device revocation record".to_owned())
}

/// Coordinates thread-safe and cross-process access to signed revocation pins.
#[derive(Default)]
pub struct SignedRevocationsStore {
    mu: Mutex<()>,
}

impl SignedRevocationsStore {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Reads `uid`'s currently pinned signed revocations. Returns an empty
    /// list when no pin namespace is available; returns an error if the
    /// identity is deleted or the stored file is unreadable/corrupt.
    pub fn load_pins(
        &self,
        trust: &DmTrustStore,
        identity: &Identity,
        addr: &str,
        uid: &str,
    ) -> Result<Vec<SignedRevocationPin>, String> {
        let path = match signed_revocations_path(trust, identity, addr, uid) {
            Ok(p) => p,
            Err(err) if err == ERR_IDENTITY_DELETED => return Err(err),
            Err(_) => return Ok(Vec::new()),
        };
        let _guard = self.mu.lock().unwrap_or_else(PoisonError::into_inner);
        Ok(read_signed_revocations(&path)?.pins)
    }

    /// Adds `verified` revocations to `uid`'s persisted record and returns
    /// `(all_pins, newly_added_pins)` (`pinSignedRevocations`).
    pub fn pin(
        &self,
        trust: &DmTrustStore,
        identity: Option<&Identity>,
        addr: &str,
        uid: &str,
        verified: &[VerifiedRevocation],
    ) -> Result<(Vec<SignedRevocationPin>, Vec<SignedRevocationPin>), String> {
        let Some(identity) = identity else {
            return Ok((Vec::new(), Vec::new()));
        };
        if trust.fence().is_deleted(&identity.public_key) {
            return Err(ERR_IDENTITY_DELETED.to_owned());
        }
        let Ok(root) = noxa_auth::load_public_key(&identity.public_key) else {
            return Ok((Vec::new(), Vec::new()));
        };
        let path = match signed_revocations_path(trust, identity, addr, uid) {
            Ok(p) => p,
            Err(err) if err == ERR_IDENTITY_DELETED => return Err(err),
            Err(_) => return Ok((Vec::new(), Vec::new())),
        };
        let _move_guard = trust.lock_pin_move();
        if trust.fence().is_deleted(&identity.public_key) {
            return Err(ERR_IDENTITY_DELETED.to_owned());
        }
        let _guard = self.mu.lock().unwrap_or_else(PoisonError::into_inner);
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let _flock = lock_state_dir(parent, ".dm-identities.lock").map_err(|e| e.to_string())?;
        reject_existing_symlink(&path).map_err(|e| e.to_string())?;

        let mut r = read_signed_revocations(&path)?;
        let mut known: HashSet<String> = r.pins.iter().map(|p| p.device_id.clone()).collect();
        let mut added = Vec::new();
        for v in verified {
            if known.contains(&v.device_id) || r.pins.len() >= MAX_SIGNED_REVOCATION_PINS {
                continue;
            }
            let pin = SignedRevocationPin {
                device_id: v.device_id.clone(),
                ed25519_public: v.ed25519_public.clone(),
                signer_id: v.signer_id.clone(),
                signed_at: v.signed_at,
            };
            known.insert(pin.device_id.clone());
            r.pins.push(pin.clone());
            added.push(pin);
        }
        if !added.is_empty() {
            r.version = 1;
            r.owner = dm_pin_owner_tag(&root);
            let raw = serde_json::to_vec(&r).map_err(|e| e.to_string())?;
            write_private_file_atomic(&path, &raw).map_err(|e| e.to_string())?;
        }
        Ok((r.pins, added))
    }
}

/// Drops devices whose ID or signing key a pin names (`withoutPinnedRevocations`).
/// The first device is the account identity and is never dropped by key: only
/// a pin naming its ID that it signed itself removes it.
#[must_use]
pub fn without_pinned_revocations(
    devices: &[DmTrustedDevice],
    pins: &[SignedRevocationPin],
) -> Vec<DmTrustedDevice> {
    if pins.is_empty() {
        return devices.to_vec();
    }
    let mut ids = HashSet::with_capacity(pins.len());
    let mut self_revoked = HashSet::new();
    let mut keys = Vec::new();
    for p in pins {
        ids.insert(p.device_id.as_str());
        if p.signer_id == p.device_id {
            self_revoked.insert(p.device_id.as_str());
        }
        if let Ok(k) = noxa_auth::load_public_key(&p.ed25519_public) {
            keys.push(k);
        }
    }
    devices
        .iter()
        .filter(|d| {
            let mut revoked = ids.contains(d.device_id.as_str()) || keys.contains(&d.signing);
            if d.first {
                revoked = self_revoked.contains(d.device_id.as_str());
            }
            !revoked
        })
        .cloned()
        .collect()
}

/// Reports whether a signed pin or a local own-device revocation names `d` by
/// ID or signing key (`revokedDevice`). The first device is never treated as
/// revoked here because its approvals anchor every other device.
#[must_use]
pub fn revoked_device(
    d: &DmDevice,
    pins: &[SignedRevocationPin],
    own_revoked: &OwnDeviceRevocations,
) -> bool {
    if d.first_device {
        return false;
    }
    let key = noxa_auth::load_public_key(&d.ed25519_public).ok();
    if own_revoked.names(&d.device_id, key.as_ref().map(|k| k.as_slice())) {
        return true;
    }
    for p in pins {
        if p.device_id == d.device_id {
            return true;
        }
        if let (Some(k), Ok(pinned)) = (&key, noxa_auth::load_public_key(&p.ed25519_public))
            && pinned == *k
        {
            return true;
        }
    }
    false
}

/// Drops revoked devices from a directory listing before walking the approval
/// chain (`withoutRevokedApprovers`).
#[must_use]
pub fn without_revoked_approvers(
    list: &[DmDevice],
    pins: &[SignedRevocationPin],
    own_revoked: &OwnDeviceRevocations,
) -> Vec<DmDevice> {
    list.iter()
        .filter(|d| !revoked_device(d, pins, own_revoked))
        .cloned()
        .collect()
}

/// Converts trusted DM devices into `noxa_devicetrust::Device` records
/// (`trustedForRevocations`).
#[must_use]
pub fn trusted_for_revocations(devices: &[DmTrustedDevice]) -> Vec<TrustDevice> {
    devices
        .iter()
        .map(|d| TrustDevice {
            id: d.device_id.clone(),
            kind: d.kind.clone(),
            signing: d.signing,
            encryption: d.x25519,
            first: d.first,
        })
        .collect()
}

/// Per-session deduplication and baseline tracker for `"device_revoked"`
/// events (`revocationNotices` + `revocationBaseline`).
#[derive(Default)]
pub struct RevocationNoticeTracker {
    state: Mutex<NoticeState>,
}

#[derive(Default)]
struct NoticeState {
    notices: HashSet<String>,
    baseline: HashSet<String>,
}

impl RevocationNoticeTracker {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Clears session baselines/notices (e.g. on disconnect).
    pub fn clear(&self) {
        let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        st.notices.clear();
        st.baseline.clear();
    }

    /// Computes the new `DeviceRevokedEvent`s to emit for `uid`
    /// (`noticeDeviceRevocations`).
    pub fn collect_notices(
        &self,
        tab_id: &str,
        uid: &str,
        listed: &[DeviceRevocation],
        added: &[SignedRevocationPin],
    ) -> Vec<DeviceRevokedEvent> {
        let mut signed: HashMap<&str, &str> = HashMap::with_capacity(added.len());
        for p in added {
            signed.insert(p.device_id.as_str(), p.signer_id.as_str());
        }
        let capped = if listed.len() > MAX_LISTED_REVOCATIONS {
            &listed[..MAX_LISTED_REVOCATIONS]
        } else {
            listed
        };

        let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if !st.baseline.contains(uid) && st.baseline.len() >= MAX_REVOCATION_BASELINES {
            st.baseline.clear();
        }
        let baseline = st.baseline.insert(uid.to_owned());
        if st.notices.len() >= MAX_REVOCATION_NOTICES {
            st.notices.clear();
        }
        let mut events = Vec::new();
        for r in capped {
            if !valid_revocation_fields(r) {
                continue;
            }
            let key = format!("{uid}\x00{}", r.device_id);
            if st.notices.contains(&key) {
                continue;
            }
            let signer = signed.get(r.device_id.as_str()).copied();
            let is_signed = signer.is_some();
            if r.signed() && !is_signed {
                continue;
            }
            st.notices.insert(key);
            if baseline && !is_signed {
                continue;
            }
            events.push(DeviceRevokedEvent {
                tab_id: tab_id.to_owned(),
                unique_id: uid.to_owned(),
                device_id: r.device_id.clone(),
                signed: is_signed,
                signer_id: signer.unwrap_or("").to_owned(),
            });
        }
        events
    }
}

/// Result of [`apply_device_revocations`]: `(filtered_devices, applied_pins,
/// events_to_emit)`.
pub type AppliedRevocations = (
    Vec<DmTrustedDevice>,
    Vec<SignedRevocationPin>,
    Vec<DeviceRevokedEvent>,
);

/// Verifies `listed` revocations against `devices` of `uid`, pins newly
/// verified signed revocations, filters `devices`, propagates revocations into
/// `consumer` (when active), and returns `(filtered_devices, applied_pins,
/// events_to_emit)` (`applyDeviceRevocations`).
#[allow(clippy::too_many_arguments)]
pub fn apply_device_revocations(
    signed_store: &SignedRevocationsStore,
    notices: &RevocationNoticeTracker,
    trust: &DmTrustStore,
    identity: Option<&Identity>,
    addr: &str,
    tab_id: &str,
    uid: &str,
    devices: &[DmTrustedDevice],
    listed: &[DeviceRevocation],
    consumer: Option<&RatchetConsumer>,
) -> Result<AppliedRevocations, String> {
    let (stored, _) = signed_store.pin(trust, identity, addr, uid, &[])?;
    let active_for_verify = without_pinned_revocations(devices, &stored);
    let verified = verify_revocations(uid, &trusted_for_revocations(&active_for_verify), listed);
    let (mut pins, added) = signed_store.pin(trust, identity, addr, uid, &verified)?;
    for v in &verified {
        pins.push(SignedRevocationPin {
            device_id: v.device_id.clone(),
            ed25519_public: v.ed25519_public.clone(),
            signer_id: v.signer_id.clone(),
            signed_at: v.signed_at,
        });
    }
    let filtered = without_pinned_revocations(devices, &pins);
    if !pins.is_empty()
        && let Some(c) = consumer
    {
        let kept_ids: HashSet<&str> = filtered.iter().map(|d| d.device_id.as_str()).collect();
        let kept_first_ids: HashSet<&str> = filtered
            .iter()
            .filter(|d| d.first)
            .map(|d| d.device_id.as_str())
            .collect();
        let mut to_revoke: BTreeSet<&str> = BTreeSet::new();
        // Apply the same first-device self-revocation rule as
        // `without_pinned_revocations`: a pin naming the first device only
        // revokes it in ratchet if the first device was actually dropped
        // (i.e. self-revoked).
        for p in &pins {
            if !kept_first_ids.contains(p.device_id.as_str()) {
                to_revoke.insert(p.device_id.as_str());
            }
        }
        // Also propagate any relisted/renamed device IDs removed by
        // `without_pinned_revocations` via a matching signing key.
        for d in devices {
            if !kept_ids.contains(d.device_id.as_str()) {
                to_revoke.insert(d.device_id.as_str());
            }
        }
        for device_id in to_revoke {
            if let Err(err) = c.revoke_device(uid, device_id) {
                warn!(
                    uid = %uid,
                    device_id = %device_id,
                    error = %err,
                    "devices: recording signed revocation in secure messaging failed"
                );
            }
        }
    }
    let events = notices.collect_notices(tab_id, uid, listed, &added);
    Ok((filtered, pins, events))
}
