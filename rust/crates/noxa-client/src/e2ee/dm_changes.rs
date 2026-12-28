//! Direct-message edit and delete changes (`dm_devices_v1` + `noxa-olm-v1`
//! dispatch, pending out-of-order change queue, ownership validation)
//! (port of `client/dm_changes.go`).

use std::collections::HashMap;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use noxa_netproto::{ChatBroadcast, DM_ACTION_DELETE, DM_ACTION_EDIT, valid_dm_action};
use serde::{Deserialize, Serialize};
use tracing::warn;

use crate::ratchet::RATCHET_PROTOCOL;

use super::dm_context::{DmEntry, DmHistoryStore};

/// Error when per-device copies are unavailable (`errDMChangeUnsupported`).
pub const ERR_DM_CHANGE_UNSUPPORTED: &str = "editing needs an updated noXa on both sides";

/// Error refusing a change to an own undelivered ratchet message
/// (`errDMChangeNotDelivered`).
pub const ERR_DM_CHANGE_NOT_DELIVERED: &str =
    "this message is not delivered yet; it can be changed once it is sent";

/// Error refusing a change to another sender's message (`errDMChangeNotOwn`).
pub const ERR_DM_CHANGE_NOT_OWN: &str = "only your own messages can be edited or deleted";

/// Maximum age for pending changes whose original has not arrived yet
/// (`dmPendingTTL`).
pub const DM_PENDING_TTL: Duration = Duration::from_secs(10 * 60);

/// Maximum total queued pending changes (`dmPendingMax`).
pub const DM_PENDING_MAX: usize = 256;

/// One received edit or deletion (`dmChange`).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct DmChange {
    pub action: String,
    pub reference: String,
    pub from: String,
    pub body: String,
    /// Unix seconds.
    pub at: i64,
}

#[derive(Clone)]
struct DmPendingEntry {
    change: DmChange,
    expires: Instant,
}

/// Bounded queue of changes whose original message has not landed in the log
/// yet (`dmPendingChanges`).
#[derive(Default)]
pub struct DmPendingChanges {
    entries: HashMap<String, Vec<DmPendingEntry>>,
    count: usize,
}

fn dm_pending_key(path: &str, reference: &str) -> String {
    format!("{path}\x00{reference}")
}

impl DmPendingChanges {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.count
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    /// Enqueues a change for `(path, change.reference)` expiring at `now + DM_PENDING_TTL`.
    pub fn add(&mut self, path: &str, change: DmChange, now: Instant) {
        if self.count >= DM_PENDING_MAX {
            self.prune(now);
            if self.count >= DM_PENDING_MAX {
                self.entries.clear();
                self.count = 0;
            }
        }
        let key = dm_pending_key(path, &change.reference);
        self.entries.entry(key).or_default().push(DmPendingEntry {
            change,
            expires: now + DM_PENDING_TTL,
        });
        self.count += 1;
    }

    /// Removes and returns unexpired pending changes for `(path, reference)`,
    /// oldest first (`dmPendingChanges.take`).
    pub fn take(&mut self, path: &str, reference: &str, now: Instant) -> Vec<DmChange> {
        if reference.is_empty() || self.entries.is_empty() {
            return Vec::new();
        }
        let key = dm_pending_key(path, reference);
        let Some(waiting) = self.entries.remove(&key) else {
            return Vec::new();
        };
        self.count = self.count.saturating_sub(waiting.len());
        waiting
            .into_iter()
            .filter(|w| w.expires > now)
            .map(|w| w.change)
            .collect()
    }

    /// Drops expired entries across all keys (`dmPendingChanges.prune`).
    pub fn prune(&mut self, now: Instant) {
        let mut removed = 0usize;
        self.entries.retain(|_, waiting| {
            let before = waiting.len();
            waiting.retain(|w| w.expires > now);
            removed += before - waiting.len();
            !waiting.is_empty()
        });
        self.count = self.count.saturating_sub(removed);
    }
}

/// Applies one verified change to a stored DM entry whose sender was already
/// verified (`applyDMChange`). Deletions are final.
pub fn apply_dm_change_entry(entry: &mut DmEntry, change: &DmChange) {
    if entry.deleted {
        return;
    }
    match change.action.as_str() {
        DM_ACTION_EDIT => {
            entry.body = change.body.clone();
            entry.edited = true;
            entry.edited_at = change.at;
            entry.enc_verified = true;
            entry.enc_mode = "e2e".to_owned();
        }
        DM_ACTION_DELETE => {
            entry.body.clear();
            entry.deleted = true;
        }
        _ => {}
    }
}

/// Applies `change` to `peer`'s legacy log, or queues it in `pending` if the
/// original message is not yet present (`dmHistoryApplyChangeWith`).
/// Never touches `noxa-olm-v1` records or another sender's message.
pub fn dm_history_apply_change_with(
    dm_mu: &Mutex<()>,
    pending: &Mutex<DmPendingChanges>,
    store: &DmHistoryStore,
    peer: &str,
    change: DmChange,
    now: Instant,
) -> Result<bool, String> {
    if peer.is_empty() || change.reference.is_empty() || change.from.is_empty() {
        return Err("invalid direct-message change".to_owned());
    }
    let _guard = dm_mu.lock().unwrap_or_else(PoisonError::into_inner);
    let mut log = store.load(peer)?;
    let mut known = false;
    for entry in &mut log.messages {
        if entry.client_msg_id != change.reference || !entry.protocol.is_empty() {
            continue;
        }
        known = true;
        if entry.from_unique_id != change.from {
            continue;
        }
        apply_dm_change_entry(entry, &change);
        log.peer = peer.to_owned();
        store.save(log)?;
        return Ok(true);
    }
    if known {
        warn!(action = %change.action, "dm change: ignoring a change of another sender's message");
        return Ok(false);
    }
    let path_str = store.path(peer).to_string_lossy().into_owned();
    pending
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .add(&path_str, change, now);
    Ok(false)
}

/// Returns the protocol (`""` = legacy, `"noxa-olm-v1"` = ratchet) of this
/// account's own undeleted message `reference` in `peer`'s log
/// (`ownDirectMessageProtocol`).
pub fn own_direct_message_protocol(
    store: &DmHistoryStore,
    own_uid: &str,
    peer: &str,
    reference: &str,
) -> Result<String, String> {
    let entries = store.messages(peer)?;
    let mut found = false;
    let mut protocol = String::new();
    for e in &entries {
        let owned =
            e.from_unique_id == own_uid || (e.from_unique_id.is_empty() && e.protocol.is_empty());
        if e.client_msg_id == reference
            && e.is_self
            && !e.deleted
            && owned
            && (!found || e.protocol == RATCHET_PROTOCOL)
        {
            found = true;
            protocol = e.protocol.clone();
        }
    }
    if !found {
        return Err(ERR_DM_CHANGE_NOT_OWN.to_owned());
    }
    if protocol == RATCHET_PROTOCOL {
        for e in &entries {
            if e.protocol == RATCHET_PROTOCOL
                && e.client_msg_id == reference
                && e.from_unique_id == own_uid
                && !e.status.is_empty()
                && e.status != "accepted"
            {
                return Err(ERR_DM_CHANGE_NOT_DELIVERED.to_owned());
            }
        }
    }
    Ok(protocol)
}

/// Payload of the `"dm_changed"` event (`dmChangedEvent`).
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DmChangedEvent {
    pub peer: String,
    pub action: String,
    pub ref_client_msg_id: String,
    pub from_unique_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub body: String,
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub edited_at: i64,
}

fn is_zero_i64(v: &i64) -> bool {
    *v == 0
}

/// Builds a [`DmChange`] and `"dm_changed"` event envelope from an opened
/// per-device change copy (`receiveDMChange`).
/// `on_record` persists the change and returns the resolved peer UID (handling
/// echoes from another device of the same account).
pub fn process_received_dm_change<F>(
    own_uid: &str,
    chat: &ChatBroadcast,
    plain: &str,
    now_unix: i64,
    on_record: F,
) -> Option<(DmChangedEvent, String)>
where
    F: FnOnce(&str, &DmChange) -> String,
{
    let mut peer = chat.from_unique_id.as_str();
    if peer == own_uid {
        peer = chat.to_unique_id.as_str();
    }
    if peer.is_empty()
        || chat.from_unique_id.is_empty()
        || chat.dm_action.is_empty()
        || !valid_dm_action(&chat.dm_action, &chat.ref_client_msg_id)
    {
        return None;
    }
    let mut change = DmChange {
        action: chat.dm_action.clone(),
        reference: chat.ref_client_msg_id.clone(),
        from: chat.from_unique_id.clone(),
        body: String::new(),
        at: now_unix,
    };
    if change.action == DM_ACTION_EDIT {
        if plain.trim().is_empty() {
            return None;
        }
        change.body = plain.to_owned();
    }
    let resolved_peer = on_record(peer, &change);
    let event = DmChangedEvent {
        peer: resolved_peer,
        action: change.action,
        ref_client_msg_id: change.reference,
        from_unique_id: change.from,
        body: change.body,
        edited_at: change.at,
    };
    let env = serde_json::json!({
        "type": "dm_changed",
        "data": event,
    });
    let payload = serde_json::to_string(&env).ok()?;
    Some((event, payload))
}

/// Records a received DM change into `store`, resolving self-device spool
/// echoes via `store.peer_of` (`App.recordDMChange`).
pub fn record_dm_change(
    dm_mu: &Mutex<()>,
    pending: &Mutex<DmPendingChanges>,
    store: &DmHistoryStore,
    peer: &str,
    change: &DmChange,
    now: Instant,
) -> String {
    let resolved = if peer == change.from {
        store.peer_of(&change.reference, &change.from, peer)
    } else {
        peer.to_owned()
    };
    if let Err(err) =
        dm_history_apply_change_with(dm_mu, pending, store, &resolved, change.clone(), now)
    {
        warn!(error = %err, "dm change: failed to persist");
    }
    resolved
}
