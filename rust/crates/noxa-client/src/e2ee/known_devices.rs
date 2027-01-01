//! Devices this desktop once verified for an account, kept so that a server
//! cannot make one vanish silently: it would still get messages, or contacts
//! would still send to it.
//!
//! One file per `(local_identity, server, account)` next to the contact pins.
//! Like those it holds only public keys.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

use noxa_netproto::DeviceInfo;
use serde::{Deserialize, Serialize};

use crate::fs_util::write_private_file_atomic;
use crate::identity::Identity;
use crate::identity_local_data::{ERR_IDENTITY_DELETED, dm_pin_owner_tag, dm_pin_path_for};
use crate::security::srv::canonical_server_destination;

use super::device_revocations::OwnDeviceRevocations;
use super::devices::{DeviceWarning, listed_keys};
use super::dm_devices::DmTrustedDevice;
use super::dm_identity_trust::DmTrustStore;
use super::nacl::{lock_state_dir, read_private_regular_file, reject_existing_symlink};
use super::signed_device_revocations::SignedRevocationPin;

const MAX_KNOWN_DEVICES_BYTES: usize = 1024 * 1024;

#[derive(Default, Serialize, Deserialize)]
struct KnownDevices {
    version: i32,
    owner: String,
    devices: Vec<DmTrustedDevice>,
}

fn same_keys(a: &DmTrustedDevice, b: &DmTrustedDevice) -> bool {
    a.device_id == b.device_id && a.signing == b.signing && a.x25519 == b.x25519
}

fn merge(known: &mut Vec<DmTrustedDevice>, more: &[DmTrustedDevice]) -> bool {
    let before = known.len();
    for d in more {
        if !known.iter().any(|k| same_keys(k, d)) {
            known.push(d.clone());
        }
    }
    known.len() > before
}

fn read(path: &Path) -> Result<Option<KnownDevices>, String> {
    read_private_regular_file(path, MAX_KNOWN_DEVICES_BYTES)
        .map_err(|e| e.to_string())?
        .map(|raw| serde_json::from_slice(&raw).map_err(|_| "corrupt device record".to_owned()))
        .transpose()
}

/// Access to the records. What could not be written yet stays in memory.
#[derive(Default)]
pub struct KnownDevicesStore {
    unsaved: Mutex<HashMap<PathBuf, Vec<DmTrustedDevice>>>,
}

impl KnownDevicesStore {
    fn path(
        trust: &DmTrustStore,
        identity: &Identity,
        addr: &str,
        uid: &str,
    ) -> Result<PathBuf, String> {
        if trust.fence().is_deleted(&identity.public_key) {
            return Err(ERR_IDENTITY_DELETED.to_owned());
        }
        let local = noxa_auth::load_public_key(&identity.public_key).map_err(|e| e.to_string())?;
        let server = canonical_server_destination(addr).unwrap_or_default();
        if server.is_empty() || uid.is_empty() {
            return Err("server identity unavailable".to_owned());
        }
        let name = format!("\x00known-devices\x00{uid}");
        Ok(dm_pin_path_for(trust.root(), &local, &server, &name))
    }

    /// Adds `devices` to the record of `uid`. An unreadable record is an error
    /// and is never replaced.
    pub fn remember(
        &self,
        trust: &DmTrustStore,
        identity: &Identity,
        addr: &str,
        uid: &str,
        devices: &[DmTrustedDevice],
    ) -> Result<(), String> {
        let path = Self::path(trust, identity, addr, uid)?;
        let root = noxa_auth::load_public_key(&identity.public_key).map_err(|e| e.to_string())?;
        let _move_guard = trust.lock_pin_move();
        if trust.fence().is_deleted(&identity.public_key) {
            return Err(ERR_IDENTITY_DELETED.to_owned());
        }
        let mut unsaved = self.unsaved.lock().unwrap_or_else(PoisonError::into_inner);
        let pending = unsaved.entry(path.clone()).or_default();
        merge(pending, devices);
        let parent = path.parent().unwrap_or_else(|| Path::new("."));
        let _flock = lock_state_dir(parent, ".dm-identities.lock").map_err(|e| e.to_string())?;
        reject_existing_symlink(&path).map_err(|e| e.to_string())?;
        let stored = read(&path)?;
        let is_new = stored.is_none();
        let mut record = stored.unwrap_or_default();
        if merge(&mut record.devices, pending) || is_new {
            record.version = 1;
            record.owner = dm_pin_owner_tag(&root);
            let raw = serde_json::to_vec(&record).map_err(|e| e.to_string())?;
            if raw.len() > MAX_KNOWN_DEVICES_BYTES {
                return Err("known devices record exceeds the read limit".to_owned());
            }
            write_private_file_atomic(&path, &raw).map_err(|e| e.to_string())?;
        }
        unsaved.remove(&path);
        Ok(())
    }

    /// The devices once verified for `uid`; `None` when there is no record yet.
    pub fn load(
        &self,
        trust: &DmTrustStore,
        identity: &Identity,
        addr: &str,
        uid: &str,
    ) -> Result<Option<Vec<DmTrustedDevice>>, String> {
        let path = match Self::path(trust, identity, addr, uid) {
            Ok(path) => path,
            Err(err) if err == ERR_IDENTITY_DELETED => return Err(err),
            // Nothing can have been recorded without these.
            Err(_) => return Ok(None),
        };
        let unsaved = self.unsaved.lock().unwrap_or_else(PoisonError::into_inner);
        let pending = unsaved.get(&path);
        let stored = read(&path)?.map(|r| r.devices);
        if stored.is_none() && pending.is_none() {
            return Ok(None);
        }
        let mut known = stored.unwrap_or_default();
        if let Some(pending) = pending {
            merge(&mut known, pending);
            drop(unsaved);
            // Retry only staged records. New devices still need acknowledgement.
            self.remember(trust, identity, addr, uid, &[])?;
        }
        Ok(Some(known))
    }
}

/// The `known` devices of this account that the server does not list (`listed`)
/// with the same keys although their revocation was never recorded here.
/// `trusted` is the checked device directory, which messages are sealed to;
/// `None` when it could not be loaded, so that nobody can say a device is gone.
#[must_use]
pub fn hidden_devices(
    known: &[DmTrustedDevice],
    listed: &[DeviceInfo],
    trusted: Option<&[DmTrustedDevice]>,
    own_revoked: &OwnDeviceRevocations,
    pins: &[SignedRevocationPin],
) -> Vec<(DmTrustedDevice, DeviceWarning)> {
    let listed: Vec<&DeviceInfo> = listed.iter().filter(|d| d.revoked_at == 0).collect();
    known
        .iter()
        .filter(|k| {
            let revoked = own_revoked.names(&k.device_id, Some(&k.signing))
                || pins.iter().any(|p| {
                    p.device_id == k.device_id
                        || noxa_auth::load_public_key(&p.ed25519_public)
                            .is_ok_and(|key| key == k.signing)
                });
            !revoked
                && !listed.iter().any(|d| {
                    // A server that shares no keys can only be asked for the ID.
                    if d.ed25519_public.is_empty() && d.x25519_public.is_empty() {
                        d.device_id == k.device_id
                    } else {
                        listed_keys(d) == Some((k.signing, k.x25519))
                    }
                })
        })
        .filter_map(|k| {
            let same_id = listed.iter().find(|d| d.device_id == k.device_id);
            let sealed_to = trusted.map(|trusted| {
                trusted
                    .iter()
                    .any(|t| t.signing == k.signing && t.x25519 == k.x25519)
            });
            let warning = match (same_id, sealed_to) {
                // The row of the listed device says this itself.
                (Some(d), Some(true)) if !d.ed25519_public.is_empty() => return None,
                (_, Some(true)) => DeviceWarning::Hidden,
                (None, None) => DeviceWarning::HiddenUnclear,
                (Some(_), _) => DeviceWarning::HiddenRekeyed,
                (None, Some(false)) => DeviceWarning::HiddenGone,
            };
            Some((k.clone(), warning))
        })
        .collect()
}
