//! Contact identity pinning, explicit change confirmation, key-derived
//! substitution refusal, and durable ratchet trust-reset intent
//! (port of `client/dm_identity_trust.go`).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use noxa_e2ee::{decode_key_record, fingerprint_certifies_uid, parse_key_record};
use serde::{Deserialize, Serialize};

use crate::fs_util::write_private_file_atomic;
use crate::identity::Identity;
use crate::identity_local_data::{
    DeletionFence, ERR_IDENTITY_DELETED, dm_pin_owner_tag, dm_pin_path_for,
};
use crate::security::srv::canonical_server_destination;

use super::nacl::{lock_state_dir, read_private_regular_file, reject_existing_symlink};

/// Error returned when a contact's signing identity changed and has not yet
/// been explicitly confirmed (`errDMIdentityChanged`).
pub const ERR_DM_IDENTITY_CHANGED: &str =
    "contact identity changed; confirm the new fingerprint before messaging or calling";

/// Error returned when the server offers a different key for a contact whose
/// unique ID is derived from the pinned key (`errDMIdentitySubstituted`).
pub const ERR_DM_IDENTITY_SUBSTITUTED: &str =
    "the server offered a key that does not belong to this contact; refusing it";

/// Maximum contact trust pin file size in bytes (matching `io.LimitReader(f, 16385)`).
pub const MAX_DM_PIN_BYTES: usize = 16_384;

/// Maximum retired identity fingerprints retained per contact pin.
pub const MAX_RETIRED_IDENTITIES: usize = 128;

/// Maximum pending confirmation dialogs tracked concurrently.
pub const MAX_PENDING_CONFIRMATIONS: usize = 256;

/// Maximum declined change records kept in memory.
pub const MAX_DECLINED_RECORDS: usize = 4096;

/// Default timeout for waiting on a user confirmation dialog (`peerConfirmationTimeout`).
pub const PEER_CONFIRMATION_TIMEOUT: Duration = Duration::from_secs(10 * 60);
/// How long a declined identity is not asked about again by itself.
const DECLINE_QUIET: Duration = Duration::from_secs(10 * 60);

/// Persisted trust pin for one `(local_identity, server, peer_uid)` triple
/// (`dmIdentityPin`).
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DmIdentityPin {
    #[serde(default)]
    pub version: i32,
    #[serde(default)]
    pub fingerprint: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub pending: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub retired: Vec<String>,
    /// Fingerprint the user explicitly confirmed while `noxa-olm-v1` trust
    /// records still pin the previous noXa keys.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub ratchet_reset: String,
    /// Owner tag (`dm_pin_owner_tag`) identifying the local identity for
    /// identity-deletion cleanup.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub owner: String,
}

/// Payload of the `"contact_identity_changed"` event (`ContactIdentityChange`).
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContactIdentityChange {
    pub request_id: String,
    pub server: String,
    pub contact: String,
    pub old_fingerprint: String,
    pub new_fingerprint: String,
    /// The safety number of both sides with the old key.
    #[serde(default)]
    pub old_number: String,
    /// The number that both encryption dialogs show with the new key.
    #[serde(default)]
    pub new_number: String,
}

/// Callback asking the UI/user whether a contact's changed signing key should
/// be trusted: `(server, uid, old_fingerprint, new_fingerprint) -> bool`.
pub type PeerChangeConfirmer = Arc<dyn Fn(&str, &str, &str, &str) -> bool + Send + Sync>;

/// Native confirmation prompt callback outside the webview (`nativeContactKeyConfirmation`).
pub type NativeKeyConfirmer = Arc<dyn Fn(&ContactIdentityChange) -> bool + Send + Sync>;

/// Event emitter callback for `"contact_identity_changed"`.
pub type ChangeEventEmitter = Arc<dyn Fn(&ContactIdentityChange) + Send + Sync>;

struct PendingPeerConfirmation {
    answer: Sender<bool>,
    change: ContactIdentityChange,
}

struct RegistryState {
    serial: u64,
    shut_down: bool,
    pending: HashMap<String, PendingPeerConfirmation>,
}

/// Tracks in-flight contact identity change confirmation dialogs
/// (`peerConfirmationRegistry`).
#[derive(Clone)]
pub struct PeerConfirmationRegistry {
    state: Arc<Mutex<RegistryState>>,
}

impl Default for PeerConfirmationRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl PeerConfirmationRegistry {
    #[must_use]
    pub fn new() -> Self {
        Self {
            state: Arc::new(Mutex::new(RegistryState {
                serial: 0,
                shut_down: false,
                pending: HashMap::new(),
            })),
        }
    }

    /// Registers a pending confirmation dialog and returns
    /// `Some((change_with_id, rx))`, or `None` if the pending table is at
    /// [`MAX_PENDING_CONFIRMATIONS`] (protecting existing active prompts).
    #[must_use]
    pub fn open(
        &self,
        mut change: ContactIdentityChange,
    ) -> Option<(ContactIdentityChange, Receiver<bool>)> {
        let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if st.shut_down || st.pending.len() >= MAX_PENDING_CONFIRMATIONS {
            return None;
        }
        st.serial = st.serial.wrapping_add(1);
        change.request_id = st.serial.to_string();
        let (tx, rx) = mpsc::channel();
        st.pending.insert(
            change.request_id.clone(),
            PendingPeerConfirmation {
                answer: tx,
                change: change.clone(),
            },
        );
        Some((change, rx))
    }

    /// Returns the change a still-pending request asks about.
    #[must_use]
    pub fn lookup(&self, id: &str) -> Option<ContactIdentityChange> {
        let st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        st.pending.get(id).map(|p| p.change.clone())
    }

    /// The oldest change that still waits for the user.
    #[must_use]
    pub fn first(&self) -> Option<ContactIdentityChange> {
        let st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        st.pending
            .values()
            .map(|p| &p.change)
            .min_by_key(|c| c.request_id.parse::<u64>().unwrap_or(u64::MAX))
            .cloned()
    }

    /// Removes a pending request without answering it.
    pub fn close(&self, id: &str) {
        let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        st.pending.remove(id);
    }

    /// Answers every open question with no and lets nobody ask again: a
    /// waiting question would keep the closing program alive.
    pub fn shut_down(&self) {
        let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        st.shut_down = true;
        // Whoever waits sees the closed channel, which counts as no.
        st.pending.clear();
    }

    /// Delivers a dialog decision. Returns `false` for unknown, expired, or
    /// already answered requests.
    pub fn answer(&self, id: &str, trust: bool) -> bool {
        let pending = {
            let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            st.pending.remove(id)
        };
        let Some(p) = pending else {
            return false;
        };
        let _ = p.answer.send(trust);
        true
    }

    /// Handles `AnswerContactIdentityChange`: trusting additionally requires a
    /// native confirmation outside the webview (`native_confirm`).
    pub fn answer_with_native_check(
        &self,
        request_id: &str,
        trust: bool,
        native_confirm: Option<&NativeKeyConfirmer>,
    ) -> Result<(), String> {
        if trust {
            let Some(change) = self.lookup(request_id) else {
                return Err("this key change is no longer waiting for a decision".to_owned());
            };
            let confirmed = native_confirm.is_some_and(|f| f(&change));
            if !confirmed {
                let _ = self.answer(request_id, false);
                return Err("the new key was not confirmed".to_owned());
            }
        }
        if !self.answer(request_id, trust) {
            return Err("this key change is no longer waiting for a decision".to_owned());
        }
        Ok(())
    }

    /// Builds a [`PeerChangeConfirmer`] that emits `"contact_identity_changed"`
    /// and waits up to `timeout` for an explicit `true` answer
    /// (`frontendPeerConfirmation`).
    pub fn frontend_confirmer(
        &self,
        emitter: ChangeEventEmitter,
        timeout: Duration,
    ) -> PeerChangeConfirmer {
        self.numbered_confirmer(emitter, timeout, |_, _| Some(String::new()))
    }

    /// [`Self::frontend_confirmer`] that also shows the safety numbers with
    /// the old and the new key. `number` gets the contact and the fingerprint
    /// of a signing key; without both numbers nobody is asked: that is a no.
    pub fn numbered_confirmer(
        &self,
        emitter: ChangeEventEmitter,
        timeout: Duration,
        number: impl Fn(&str, &str) -> Option<String> + Send + Sync + 'static,
    ) -> PeerChangeConfirmer {
        let reg = self.clone();
        Arc::new(move |server, uid, old_fp, new_fp| {
            let (Some(old_number), Some(new_number)) = (number(uid, old_fp), number(uid, new_fp))
            else {
                return false;
            };
            let Some((change, rx)) = reg.open(ContactIdentityChange {
                request_id: String::new(),
                server: server.to_owned(),
                contact: uid.to_owned(),
                old_fingerprint: old_fp.to_owned(),
                new_fingerprint: new_fp.to_owned(),
                old_number,
                new_number,
            }) else {
                return false;
            };
            let req_id = change.request_id.clone();
            emitter(&change);
            let res = rx.recv_timeout(timeout).unwrap_or(false);
            reg.close(&req_id);
            res
        })
    }
}

/// Reads and validates a contact trust pin from `path` (`readDMPin`).
/// Missing files yield `DmIdentityPin::default()` (`version == 0`).
pub fn read_dm_pin(path: &Path) -> Result<DmIdentityPin, String> {
    let Some(raw) = read_private_regular_file(path, MAX_DM_PIN_BYTES)
        .map_err(|e| format!("cannot read contact trust store: {e}"))?
    else {
        return Ok(DmIdentityPin::default());
    };
    let pin: DmIdentityPin =
        serde_json::from_slice(&raw).map_err(|_| "invalid contact trust store".to_owned())?;
    if pin.version != 1 || pin.fingerprint.len() != 64 {
        return Err("invalid contact trust store".to_owned());
    }
    if hex::decode(&pin.fingerprint).is_err() {
        return Err("invalid contact fingerprint".to_owned());
    }
    if pin.retired.len() > MAX_RETIRED_IDENTITIES {
        return Err("invalid retired identities".to_owned());
    }
    for fp in &pin.retired {
        let Ok(bytes) = hex::decode(fp) else {
            return Err("invalid retired identity".to_owned());
        };
        if bytes.len() != 32 {
            return Err("invalid retired identity".to_owned());
        }
    }
    if !pin.pending.is_empty() && decode_key_record(&pin.pending).is_err() {
        return Err("invalid pending contact identity".to_owned());
    }
    Ok(pin)
}

/// Resolved contact pin path together with its canonical server name and
/// owning local identity metadata, carrying the deletion-fence binding
/// directly without an evictable global map.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PinTarget {
    pub path: PathBuf,
    pub server: String,
    pub owner_tag: String,
    pub owner_public_key: String,
}

/// Shared contact identity trust store scoped to one storage root directory
/// (analogous to `dmTrustRootOverride`, `dmTrustMu`, `contactPinMoveMu`,
/// `dmDeclined`, and `peerConfirmations` in Go).
pub struct DmTrustStore {
    root: PathBuf,
    fence: Arc<DeletionFence>,
    trust_mu: Mutex<()>,
    pin_move_mu: Mutex<()>,
    declined: Mutex<HashMap<String, Instant>>,
    confirmations: PeerConfirmationRegistry,
}

impl DmTrustStore {
    /// Creates a new trust store rooted at `root` (pins live under
    /// `<root>/dm-identities/`).
    #[must_use]
    pub fn new(root: impl Into<PathBuf>, fence: Arc<DeletionFence>) -> Self {
        Self {
            root: root.into(),
            fence,
            trust_mu: Mutex::new(()),
            pin_move_mu: Mutex::new(()),
            declined: Mutex::new(HashMap::new()),
            confirmations: PeerConfirmationRegistry::new(),
        }
    }

    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    #[must_use]
    pub fn fence(&self) -> &Arc<DeletionFence> {
        &self.fence
    }

    #[must_use]
    pub fn confirmations(&self) -> &PeerConfirmationRegistry {
        &self.confirmations
    }

    /// Acquires the pin-move mutex (used by revocation writers as well).
    pub(crate) fn lock_pin_move(&self) -> std::sync::MutexGuard<'_, ()> {
        self.pin_move_mu
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Computes the typed [`PinTarget`] (pin path, canonical server name, and
    /// owner metadata) for `(identity, addr, uid)` (`peerPinPath`).
    pub fn peer_pin_path(
        &self,
        identity: &Identity,
        addr: &str,
        uid: &str,
    ) -> Result<PinTarget, String> {
        if self.fence.is_deleted(&identity.public_key) {
            return Err(ERR_IDENTITY_DELETED.to_owned());
        }
        let local = noxa_auth::load_public_key(&identity.public_key).map_err(|e| e.to_string())?;
        let server = canonical_server_destination(addr)
            .map_err(|_| "server identity unavailable".to_owned())?;
        if server.is_empty() {
            return Err("server identity unavailable".to_owned());
        }
        let path = dm_pin_path_for(&self.root, &local, &server, uid);
        Ok(PinTarget {
            path,
            server,
            owner_tag: dm_pin_owner_tag(&local),
            owner_public_key: identity.public_key.clone(),
        })
    }

    /// Reads a contact pin under `trust_mu`.
    pub fn read_pin(&self, path: &Path) -> Result<DmIdentityPin, String> {
        let _guard = self.trust_mu.lock().unwrap_or_else(PoisonError::into_inner);
        read_dm_pin(path)
    }

    /// Writes `pin` atomically under `pin_move_mu` + cross-process lock,
    /// re-checking `target`'s deletion fence and rejecting symlinks (`writeDMPin`).
    pub fn write_pin(&self, target: &PinTarget, mut pin: DmIdentityPin) -> Result<(), String> {
        let _move_guard = self
            .pin_move_mu
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if !target.owner_public_key.is_empty() && self.fence.is_deleted(&target.owner_public_key) {
            return Err(ERR_IDENTITY_DELETED.to_owned());
        }
        if !target.owner_tag.is_empty() {
            pin.owner = target.owner_tag.clone();
        }
        let parent = target
            .path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let _flock = lock_state_dir(parent, ".dm-identities.lock").map_err(|e| e.to_string())?;
        reject_existing_symlink(&target.path).map_err(|e| e.to_string())?;
        let raw = serde_json::to_vec(&pin).map_err(|e| e.to_string())?;
        write_private_file_atomic(&target.path, &raw).map_err(|e| e.to_string())
    }

    /// Returns whether the user previously explicitly declined `(path, fingerprint)`.
    #[must_use]
    pub fn was_declined(&self, path: &Path, fingerprint: &str) -> bool {
        let key = format!("{}\x00{fingerprint}", path.display());
        self.declined
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains_key(&key)
    }

    /// Whether the user declined the contact's waiting new identity within the
    /// last ten minutes (`recentlyDeclined`).
    #[must_use]
    pub fn recently_declined(&self, target: &PinTarget, uid: &str) -> bool {
        let Ok(pin) = self.read_pin(&target.path) else {
            return false;
        };
        let Ok(record) = parse_key_record(&pin.pending, uid) else {
            return false;
        };
        let key = format!("{}\x00{}", target.path.display(), record.fingerprint());
        self.declined
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&key)
            .is_some_and(|at| at.elapsed() < DECLINE_QUIET)
    }

    /// Verifies `encoded` against the persistent trust pin at `target`
    /// (`verifyPeerRecordAt`).
    ///
    /// - `on_confirmed` is invoked **once**, **after** `write_pin` succeeds and
    ///   **after** `trust_mu` is released, so callers can safely forget cached
    ///   device lists and call back into [`DmTrustStore`] (e.g.
    ///   `ratchet_reset_pending` / `clear_ratchet_reset`) without deadlocking.
    #[allow(clippy::too_many_arguments)]
    pub fn verify_peer_record_at<F>(
        &self,
        uid: &str,
        encoded: &str,
        prompt: bool,
        target: &PinTarget,
        confirmer: Option<&PeerChangeConfirmer>,
        mut on_confirmed: F,
    ) -> Result<[u8; 32], String>
    where
        F: FnMut(),
    {
        let record = parse_key_record(encoded, uid).map_err(|e| e.to_string())?;
        let fingerprint = record.fingerprint();

        let expected = {
            let _guard = self.trust_mu.lock().unwrap_or_else(PoisonError::into_inner);
            let mut pin = read_dm_pin(&target.path)?;
            if pin.version == 0 {
                let fresh = DmIdentityPin {
                    version: 1,
                    fingerprint,
                    ..Default::default()
                };
                self.write_pin(target, fresh)?;
                return Ok(record.public_key());
            }
            // Key-derived UID: a different key can only be a substitution.
            if fingerprint_certifies_uid(&pin.fingerprint, uid) {
                if pin.fingerprint != fingerprint {
                    return Err(ERR_DM_IDENTITY_SUBSTITUTED.to_owned());
                }
                if !pin.pending.is_empty() {
                    pin.pending.clear();
                    self.write_pin(target, pin.clone())?;
                }
            }
            if pin.pending.is_empty() && pin.fingerprint == fingerprint {
                return Ok(record.public_key());
            }
            if !prompt && pin.retired.iter().any(|fp| fp == &fingerprint) {
                return Err(ERR_DM_IDENTITY_CHANGED.to_owned());
            }
            // Matches Go `client/dm_identity_trust.go::verifyPeerRecordAt`:
            // A detected change intentionally blocks BOTH identities until an
            // explicit confirmation decision (never clearing `pending` when a
            // stale/original key is re-offered for non-key-derived UIDs).
            if pin.fingerprint != fingerprint && pin.pending != encoded {
                pin.pending = encoded.to_owned();
                self.write_pin(target, pin.clone())?;
            }
            pin
        };

        if !prompt || confirmer.is_none() || expected.pending != encoded {
            return Err(ERR_DM_IDENTITY_CHANGED.to_owned());
        }
        let confirm = confirmer.expect("checked is_some");
        let decline_key = format!("{}\x00{fingerprint}", target.path.display());
        if !confirm(&target.server, uid, &expected.fingerprint, &fingerprint) {
            let mut dec = self.declined.lock().unwrap_or_else(PoisonError::into_inner);
            if dec.len() >= MAX_DECLINED_RECORDS {
                dec.clear();
            }
            dec.insert(decline_key, Instant::now());
            return Err(ERR_DM_IDENTITY_CHANGED.to_owned());
        }
        self.declined
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&decline_key);

        {
            let _guard = self.trust_mu.lock().unwrap_or_else(PoisonError::into_inner);
            let current = read_dm_pin(&target.path)?;
            if current.fingerprint != expected.fingerprint || current.pending != expected.pending {
                return Err("contact identity changed again; retry verification".to_owned());
            }
            let mut retired = current.retired;
            if !retired.iter().any(|fp| fp == &current.fingerprint) {
                if retired.len() >= MAX_RETIRED_IDENTITIES {
                    return Err("contact identity history is full".to_owned());
                }
                retired.push(current.fingerprint);
            }
            self.write_pin(
                target,
                DmIdentityPin {
                    version: 1,
                    fingerprint: fingerprint.clone(),
                    pending: String::new(),
                    retired,
                    ratchet_reset: fingerprint,
                    owner: String::new(),
                },
            )?;
        }
        // Invoked exactly once after `write_pin` commits and `trust_mu` is dropped.
        on_confirmed();
        Ok(record.public_key())
    }

    /// Verifies a message's sender/recipient key record (`verifyMessageKey`).
    pub fn verify_message_key(
        &self,
        identity: &Identity,
        addr: &str,
        uid: &str,
        encoded: &str,
        own_uid: &str,
        own_pub: [u8; 32],
    ) -> Result<[u8; 32], String> {
        if uid != own_uid {
            let target = self.peer_pin_path(identity, addr, uid)?;
            return self.verify_peer_record_at(uid, encoded, false, &target, None, || {});
        }
        let record = parse_key_record(encoded, uid).map_err(|e| e.to_string())?;
        let signing =
            noxa_auth::load_public_key(&identity.public_key).map_err(|e| e.to_string())?;
        if signing.as_slice() != record.signing_key.as_slice() || record.public_key() != own_pub {
            return Err("message belongs to another identity".to_owned());
        }
        Ok(record.public_key())
    }

    /// Checks whether a cached `(uid, key, encoded_record)` still matches the
    /// settled persistent pin (`verifiedCachedPeer`).
    #[must_use]
    pub fn is_cached_record_trusted(
        &self,
        identity: &Identity,
        addr: &str,
        uid: &str,
        key: [u8; 32],
        encoded_record: &str,
    ) -> bool {
        let Ok(record) = parse_key_record(encoded_record, uid) else {
            return false;
        };
        if record.public_key() != key {
            return false;
        }
        let Ok(target) = self.peer_pin_path(identity, addr, uid) else {
            return false;
        };
        let Ok(pin) = self.read_pin(&target.path) else {
            return false;
        };
        pin.pending.is_empty() && pin.fingerprint == record.fingerprint()
    }

    /// Checks whether a cached peer device list verified under `cached_pin` may
    /// still be used (`cachedDevicesStillPinned`).
    pub fn cached_devices_still_pinned(
        &self,
        pin_path: &Path,
        cached_pin: &str,
    ) -> Result<(), String> {
        let pin = self.read_pin(pin_path)?;
        if !pin.pending.is_empty() || (!cached_pin.is_empty() && pin.fingerprint != cached_pin) {
            return Err(ERR_DM_IDENTITY_CHANGED.to_owned());
        }
        Ok(())
    }

    /// Reports whether the user explicitly confirmed `uid`'s current pinned
    /// identity and its ratchet trust reset is not yet applied (`ratchetResetPending`).
    pub fn ratchet_reset_pending(
        &self,
        identity: &Identity,
        addr: &str,
        uid: &str,
    ) -> Result<Option<String>, String> {
        let target = self.peer_pin_path(identity, addr, uid)?;
        let pin = self.read_pin(&target.path)?;
        if pin.version == 1
            && pin.pending.is_empty()
            && !pin.ratchet_reset.is_empty()
            && pin.ratchet_reset == pin.fingerprint
        {
            Ok(Some(pin.ratchet_reset))
        } else {
            Ok(None)
        }
    }

    /// Compare-and-clears the applied ratchet reset intent (`clearRatchetReset`).
    pub fn clear_ratchet_reset(
        &self,
        identity: &Identity,
        addr: &str,
        uid: &str,
        token: &str,
    ) -> Result<(), String> {
        let target = self.peer_pin_path(identity, addr, uid)?;
        let _guard = self.trust_mu.lock().unwrap_or_else(PoisonError::into_inner);
        let mut pin = read_dm_pin(&target.path)?;
        if pin.version != 1
            || pin.ratchet_reset.is_empty()
            || pin.ratchet_reset != token
            || pin.fingerprint != token
        {
            return Ok(());
        }
        pin.ratchet_reset.clear();
        self.write_pin(&target, pin)
    }
}
