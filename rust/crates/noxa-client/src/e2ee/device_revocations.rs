//! Locally initiated device revocations for this account
//! (port of `client/device_revocations.go`).
//!
//! Recorded per `(local_identity, server, principal)` next to contact trust
//! pins, independent of server metadata and whether a ratchet session is live,
//! so every send path honours them and future ratchet sessions receive
//! permanent revoked trust records.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STD;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use tracing::warn;

use crate::fs_util::write_private_file_atomic;
use crate::identity::Identity;
use crate::identity_local_data::{ERR_IDENTITY_DELETED, dm_pin_owner_tag, dm_pin_path_for};
use crate::ratchet::RatchetConsumer;
use crate::security::srv::canonical_server_destination;

use super::dm_devices::DmTrustedDevice;
use super::dm_identity_trust::DmTrustStore;
use super::nacl::{lock_state_dir, read_private_regular_file, reject_existing_symlink};

/// Maximum persisted own-device revocations file size (256 KiB).
const MAX_OWN_REVOCATIONS_BYTES: usize = 256 * 1024;

mod signing_keys_serde {
    use super::*;

    pub fn serialize<S: Serializer>(
        map: &BTreeMap<String, Vec<u8>>,
        s: S,
    ) -> Result<S::Ok, S::Error> {
        let encoded: BTreeMap<&str, String> = map
            .iter()
            .map(|(k, v)| (k.as_str(), BASE64_STD.encode(v)))
            .collect();
        encoded.serialize(s)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        d: D,
    ) -> Result<BTreeMap<String, Vec<u8>>, D::Error> {
        let opt: Option<BTreeMap<String, String>> = Option::deserialize(d)?;
        let Some(raw) = opt else {
            return Ok(BTreeMap::new());
        };
        let mut out = BTreeMap::new();
        for (k, v) in raw {
            let bytes = BASE64_STD.decode(&v).map_err(serde::de::Error::custom)?;
            out.insert(k, bytes);
        }
        Ok(out)
    }
}

/// Persisted list of this account's own devices revoked from this desktop
/// (`ownDeviceRevocations`).
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OwnDeviceRevocations {
    #[serde(default)]
    pub version: i32,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub owner: String,
    #[serde(default)]
    pub devices: Vec<String>,
    /// Verified 32-byte Ed25519 signing keys per revoked device ID so a
    /// revoked device cannot be relisted under another device ID.
    #[serde(
        default,
        skip_serializing_if = "BTreeMap::is_empty",
        with = "signing_keys_serde"
    )]
    pub signing_keys: BTreeMap<String, Vec<u8>>,
}

impl OwnDeviceRevocations {
    /// Reports whether the record revokes a device by its ID or by its 32-byte
    /// signing key under any ID (`ownDeviceRevocations.names`).
    #[must_use]
    pub fn names(&self, device_id: &str, signing: Option<&[u8]>) -> bool {
        if self.devices.iter().any(|d| d == device_id) {
            return true;
        }
        let Some(key) = signing else {
            return false;
        };
        if key.len() != 32 {
            return false;
        }
        self.signing_keys.values().any(|k| k.as_slice() == key)
    }
}

/// Computes the file path for this account's own device revocations
/// (`ownRevocationsPath`).
pub fn own_revocations_path(
    trust: &DmTrustStore,
    identity: &Identity,
    addr: &str,
    principal: &str,
) -> Result<PathBuf, String> {
    if trust.fence().is_deleted(&identity.public_key) {
        return Err(ERR_IDENTITY_DELETED.to_owned());
    }
    let local = noxa_auth::load_public_key(&identity.public_key).map_err(|e| e.to_string())?;
    let server =
        canonical_server_destination(addr).map_err(|_| "server identity unavailable".to_owned())?;
    if server.is_empty() || principal.is_empty() {
        return Err("server identity unavailable".to_owned());
    }
    Ok(dm_pin_path_for(
        trust.root(),
        &local,
        &server,
        &format!("\x00own-device-revocations\x00{principal}"),
    ))
}

/// Reads an own-device revocation record from `path` (`readOwnRevocations`).
pub fn read_own_revocations(path: &Path) -> Result<OwnDeviceRevocations, String> {
    let Some(raw) =
        read_private_regular_file(path, MAX_OWN_REVOCATIONS_BYTES).map_err(|e| e.to_string())?
    else {
        return Ok(OwnDeviceRevocations::default());
    };
    serde_json::from_slice(&raw).map_err(|_| "corrupt device revocation record".to_owned())
}

/// Coordinates thread-safe and cross-process access to own-device revocation records.
#[derive(Default)]
pub struct OwnRevocationsStore {
    mu: Mutex<()>,
}

impl OwnRevocationsStore {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Durably adds `device_id` (and its 32-byte `signing` key when known) to
    /// the local own-device revocation record (`recordOwnDeviceRevocation`).
    pub fn record(
        &self,
        trust: &DmTrustStore,
        identity: &Identity,
        addr: &str,
        principal: &str,
        device_id: &str,
        signing: Option<&[u8; 32]>,
    ) -> Result<(), String> {
        let root = noxa_auth::load_public_key(&identity.public_key).map_err(|e| e.to_string())?;
        let path = own_revocations_path(trust, identity, addr, principal)?;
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

        let mut r = read_own_revocations(&path)?;
        if r.devices.iter().any(|d| d == device_id) {
            return Ok(());
        }
        r.version = 1;
        r.owner = dm_pin_owner_tag(&root);
        r.devices.push(device_id.to_owned());
        if let Some(key) = signing {
            r.signing_keys.insert(device_id.to_owned(), key.to_vec());
        }
        let raw = serde_json::to_vec(&r).map_err(|e| e.to_string())?;
        write_private_file_atomic(&path, &raw).map_err(|e| e.to_string())
    }

    /// Returns the devices revoked from this desktop (`ownRevokedDevices`).
    /// Without an identity/server namespace, returns an empty record; an
    /// unreadable record or deleted identity is an error.
    pub fn load(
        &self,
        trust: &DmTrustStore,
        identity: &Identity,
        addr: &str,
        principal: &str,
    ) -> Result<OwnDeviceRevocations, String> {
        let path = match own_revocations_path(trust, identity, addr, principal) {
            Ok(p) => p,
            Err(err) if err == ERR_IDENTITY_DELETED => return Err(err),
            Err(_) => return Ok(OwnDeviceRevocations::default()),
        };
        let _guard = self.mu.lock().unwrap_or_else(PoisonError::into_inner);
        read_own_revocations(&path)
    }
}

/// Drops locally revoked devices from this account's verified device list
/// (`withoutOwnRevokedDevices`). The first device (account identity) is never
/// revoked by key.
#[must_use]
pub fn without_own_revoked_devices(
    devices: Vec<DmTrustedDevice>,
    revoked: &OwnDeviceRevocations,
) -> Vec<DmTrustedDevice> {
    if revoked.devices.is_empty() {
        return devices;
    }
    devices
        .into_iter()
        .filter(|d| {
            let key = if d.first {
                None
            } else {
                Some(d.signing.as_slice())
            };
            !revoked.names(&d.device_id, key)
        })
        .collect()
}

/// Writes every recorded own-device revocation into the secure-messaging store
/// (`syncOwnRevocationsToRatchet`).
pub fn sync_own_revocations_to_ratchet(
    store: &OwnRevocationsStore,
    trust: &DmTrustStore,
    identity: &Identity,
    addr: &str,
    principal: &str,
    consumer: &RatchetConsumer,
) -> Result<(), String> {
    let revoked = store.load(trust, identity, addr, principal)?;
    for device in &revoked.devices {
        consumer
            .revoke_device(principal, device)
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// Best-effort startup wrapper (`syncOwnRevocationsOnStart`).
pub fn sync_own_revocations_on_start(
    store: &OwnRevocationsStore,
    trust: &DmTrustStore,
    identity: &Identity,
    addr: &str,
    principal: &str,
    consumer: &RatchetConsumer,
) {
    if let Err(err) =
        sync_own_revocations_to_ratchet(store, trust, identity, addr, principal, consumer)
    {
        warn!(error = %err, "devices: applying recorded revocations to secure messaging failed");
    }
}
