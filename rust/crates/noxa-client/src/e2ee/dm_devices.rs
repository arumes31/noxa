//! Direct-message multi-device verification, caching, per-device copy sealing,
//! and sender-device verification (port of `client/dm_devices.go`).

use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD as BASE64_STD, STANDARD_NO_PAD};
use noxa_devicetrust::verify as devicetrust_verify;
use noxa_netproto::{ChatBroadcast, DmCopy, DmDevice, MAX_DM_COPIES, is_history_envelope};
use noxa_olmdir::valid_curve;

use super::chat_e2ee::{MISSING_KEY_TEXT, PUB_KEY_CACHE_CAPACITY, open_dm, seal_dm};

/// How long a verified device list is reused before refreshing (`dmDeviceTTL`).
pub const DM_DEVICE_TTL: Duration = Duration::from_secs(5 * 60);

/// Error returned when an account's first device does not carry the pinned
/// identity key (`errDMDevicesUnverified`).
pub const ERR_DM_DEVICES_UNVERIFIED: &str =
    "the contact's device list does not match their verified identity";

/// One device whose keys chain to the account's pinned identity (`dmTrustedDevice`).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct DmTrustedDevice {
    pub device_id: String,
    pub kind: String,
    pub x25519: [u8; 32],
    pub signing: [u8; 32],
    /// Marks the account's first device, which opens what is sealed to the
    /// account key.
    pub first: bool,
}

#[derive(Clone)]
struct DmDeviceListEntry {
    devices: Vec<DmTrustedDevice>,
    expires_at: Instant,
    /// Contact identity fingerprint the list was verified under (empty for own).
    pin: String,
}

struct DmDeviceCacheInner {
    entries: HashMap<String, DmDeviceListEntry>,
    epoch: u64,
}

/// Bounded epoch-guarded cache of verified device lists per account (`dmDeviceCache`).
pub struct DmDeviceCache {
    inner: Mutex<DmDeviceCacheInner>,
}

impl Default for DmDeviceCache {
    fn default() -> Self {
        Self::new()
    }
}

impl DmDeviceCache {
    #[must_use]
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(DmDeviceCacheInner {
                entries: HashMap::new(),
                epoch: 0,
            }),
        }
    }

    /// Returns `(devices, epoch)` when a non-expired entry exists for `uid`.
    #[must_use]
    pub fn get(&self, uid: &str, now: Instant) -> (Option<Vec<DmTrustedDevice>>, u64) {
        let (devices, epoch, _) = self.get_pinned(uid, now);
        (devices, epoch)
    }

    /// Returns `(Some(devices), epoch, pin)` when a non-expired entry exists
    /// for `uid`, or `(None, epoch, String::new())` on miss/expiry.
    #[must_use]
    pub fn get_pinned(
        &self,
        uid: &str,
        now: Instant,
    ) -> (Option<Vec<DmTrustedDevice>>, u64, String) {
        let st = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        match st.entries.get(uid) {
            Some(entry) if entry.expires_at > now => {
                (Some(entry.devices.clone()), st.epoch, entry.pin.clone())
            }
            _ => (None, st.epoch, String::new()),
        }
    }

    /// Stores `devices` under `uid` if `epoch` is still current.
    pub fn put(&self, uid: &str, devices: Vec<DmTrustedDevice>, epoch: u64, now: Instant) {
        self.put_pinned(uid, devices, epoch, now, "");
    }

    /// Stores `devices` + `pin` under `uid` if `epoch` is still current.
    pub fn put_pinned(
        &self,
        uid: &str,
        devices: Vec<DmTrustedDevice>,
        epoch: u64,
        now: Instant,
        pin: &str,
    ) {
        let mut st = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        if st.epoch != epoch {
            return;
        }
        if st.entries.len() >= PUB_KEY_CACHE_CAPACITY {
            st.entries.clear();
        }
        st.entries.insert(
            uid.to_owned(),
            DmDeviceListEntry {
                devices,
                expires_at: now + DM_DEVICE_TTL,
                pin: pin.to_owned(),
            },
        );
    }

    /// Drops cached entries for `uids` and bumps the epoch so an in-flight
    /// fetch verified against an older pin cannot repopulate the cache.
    pub fn forget(&self, uids: &[&str]) {
        let mut st = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        for uid in uids {
            st.entries.remove(*uid);
        }
        st.epoch = st.epoch.wrapping_add(1);
    }

    /// Clears all entries and bumps the epoch (e.g. on disconnect).
    pub fn clear(&self) {
        let mut st = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        st.entries.clear();
        st.epoch = st.epoch.wrapping_add(1);
    }

    /// Returns the current cache epoch.
    #[must_use]
    pub fn epoch(&self) -> u64 {
        self.inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .epoch
    }
}

/// Validates `devices` against `principal` and an independently pinned root
/// `(signing, encryption)` keypair (`verifyDMDevices`).
pub fn verify_dm_devices(
    principal: &str,
    signing: &[u8],
    encryption: [u8; 32],
    devices: &[DmDevice],
) -> Result<Vec<DmTrustedDevice>, String> {
    let verified = devicetrust_verify(principal, signing, encryption, devices)
        .map_err(|_| ERR_DM_DEVICES_UNVERIFIED.to_owned())?;
    Ok(verified
        .into_iter()
        .map(|d| DmTrustedDevice {
            device_id: d.id,
            kind: d.kind,
            x25519: d.encryption,
            signing: d.signing,
            first: d.first,
        })
        .collect())
}

/// Decodes a directory X25519 public key (standard base64 of 32 bytes),
/// applying the directory's canonical non-low-order curve check
/// (`parseDeviceX25519`).
#[must_use]
pub fn parse_device_x25519(encoded: &str) -> Option<[u8; 32]> {
    let raw = BASE64_STD.decode(encoded.as_bytes()).ok()?;
    let key: [u8; 32] = raw.try_into().ok()?;
    if key == [0u8; 32] || !valid_curve(&STANDARD_NO_PAD.encode(key)) {
        return None;
    }
    Some(key)
}

/// Seals `text` once per recipient device and once per own device (prioritizing
/// `self_device_id` so the server echoes the sender's copy) (`buildDMCopies`).
/// Recipient copies are mandatory; own copies beyond `MAX_DM_COPIES` are
/// dropped (this device's last).
pub fn build_dm_copies(
    text: &str,
    sender_priv: &[u8; 32],
    recipients: &[DmTrustedDevice],
    own: &[DmTrustedDevice],
    self_device_id: &str,
) -> Result<Vec<DmCopy>, String> {
    let mut seen: HashSet<&str> = HashSet::new();
    let mut targets: Vec<&DmTrustedDevice> = Vec::with_capacity(recipients.len() + own.len());
    for d in recipients {
        if !d.device_id.is_empty() && seen.insert(d.device_id.as_str()) {
            targets.push(d);
        }
    }
    let recipient_count = targets.len();
    for d in own {
        if d.device_id == self_device_id
            && !d.device_id.is_empty()
            && seen.insert(d.device_id.as_str())
        {
            targets.push(d);
        }
    }
    for d in own {
        if !d.device_id.is_empty() && seen.insert(d.device_id.as_str()) {
            targets.push(d);
        }
    }
    if recipient_count == 0 || recipient_count > MAX_DM_COPIES {
        return Err("cannot address this contact's devices; try again".to_owned());
    }
    if targets.len() > MAX_DM_COPIES {
        targets.truncate(MAX_DM_COPIES);
    }
    let mut copies = Vec::with_capacity(targets.len());
    for d in targets {
        let blob = seal_dm(text, &d.x25519, sender_priv)?;
        copies.push(DmCopy {
            device_id: d.device_id.clone(),
            text: blob,
        });
    }
    Ok(copies)
}

/// Pure helper opening a per-device copy addressed to `self_device` once
/// `trusted_sender` confirms `(chat.from_unique_id, chat.sender_device_id,
/// sender_key)` (`openDeviceCopy`).
pub fn open_device_copy_with<F>(
    chat: &ChatBroadcast,
    self_device: &str,
    priv_key: &[u8; 32],
    mut trusted_sender: F,
) -> Option<String>
where
    F: FnMut(&str, &str, [u8; 32]) -> bool,
{
    if self_device.is_empty()
        || chat.recipient_device_id != self_device
        || chat.from_unique_id.is_empty()
        || chat.sender_device_id.is_empty()
    {
        return None;
    }
    let sender_key = parse_device_x25519(&chat.sender_device_key)?;
    if !trusted_sender(&chat.from_unique_id, &chat.sender_device_id, sender_key) {
        return None;
    }
    let plain = open_dm(&chat.text, &sender_key, priv_key).ok()?;
    if is_history_envelope(&plain) {
        return None;
    }
    Some(plain)
}

/// Same as [`open_device_copy_with`], substituting [`MISSING_KEY_TEXT`] on
/// failure (`decryptDeviceCopy`).
pub fn decrypt_device_copy_with<F>(
    chat: &ChatBroadcast,
    self_device: &str,
    priv_key: &[u8; 32],
    trusted_sender: F,
) -> String
where
    F: FnMut(&str, &str, [u8; 32]) -> bool,
{
    open_device_copy_with(chat, self_device, priv_key, trusted_sender)
        .unwrap_or_else(|| MISSING_KEY_TEXT.to_owned())
}
