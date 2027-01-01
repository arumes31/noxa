//! Local direct-message history store and owner-captured context
//! (port of `client/dm_context.go` and the storage primitives of
//! `client/chat_dm_history.go` needed by DM changes, disappearing messages,
//! and history copy).

use std::collections::HashSet;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use noxa_netproto::ChatHistoryEntry;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use time::OffsetDateTime;
use time::macros::format_description;
use zeroize::Zeroizing;

use crate::fs_util::{open_parent_root, write_private_file_atomic};
use crate::identity::Identity;
use crate::identity_local_data::{DeletionFence, ERR_IDENTITY_DELETED};
use crate::ratchet::{RATCHET_PROTOCOL, ratchet_semantic_key};
use crate::settings::deserialize_null_default;

use super::chat_e2ee::{
    DM_HISTORY_KEY_LABEL, DM_MODE_DOWNGRADED, dm_history_key, open_file, seal_file,
};
use super::dm_changes::{DmPendingChanges, apply_dm_change_entry};
use super::nacl::{lock_state_dir, read_private_regular_file, reject_existing_symlink};

/// Maximum entries retained in one peer's local `.vcxdm` log (`dmHistoryMax`).
pub const DM_HISTORY_LOG_MAX: usize = 5000;

/// Extension for encrypted per-peer local DM logs (`dmHistoryExt`).
pub const DM_HISTORY_EXT: &str = ".vcxdm";

/// Default search scan cap (`chatSearchDefaultMax`).
pub const DM_SEARCH_DEFAULT_MAX: usize = 10_000;

/// Maximum per-peer `.vcxdm` file size read during `peers()` enumeration (64 MiB).
const MAX_DM_HISTORY_FILE_BYTES: usize = 64 * 1024 * 1024;

/// Maximum deduplicated `cleared_keys` tombstones retained per peer log: at
/// least those of a full one.
const MAX_CLEARED_KEYS: usize = DM_HISTORY_LOG_MAX;

/// Error returned when the tab, active identity, or activation generation
/// changed since the caller captured a [`DmHistoryContext`]
/// (`errDMHistoryContextChanged`).
pub const ERR_DM_HISTORY_CONTEXT_CHANGED: &str =
    "DM history owner changed; reopen the conversation";

fn is_false(b: &bool) -> bool {
    !*b
}

fn is_zero_i64(v: &i64) -> bool {
    *v == 0
}

fn is_zero_f64(v: &f64) -> bool {
    *v == 0.0
}

/// One direct message in the local encrypted `.vcxdm` log (`DMEntry`).
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DmEntry {
    #[serde(default)]
    pub seq: i64,
    #[serde(default)]
    pub from_unique_id: String,
    #[serde(default)]
    pub from_nickname: String,
    #[serde(default)]
    pub body: String,
    #[serde(default)]
    pub sent_at: i64,
    #[serde(default, rename = "self", skip_serializing_if = "is_false")]
    pub is_self: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub client_msg_id: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub offline: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub enc_verified: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub enc_mode: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub edited: bool,
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub edited_at: i64,
    #[serde(default, skip_serializing_if = "is_false")]
    pub deleted: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub protocol: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub key: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub status: String,
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub ttl: i64,
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub expires_at: i64,
    #[serde(default, skip_serializing_if = "is_false")]
    pub expired: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timer: Option<i64>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub redacted: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub archive: String,
}

/// Summary of one stored direct-message conversation (`DMPeer`).
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DmPeer {
    pub unique_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub nickname: String,
    pub messages: usize,
    pub last_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last: Option<DmEntry>,
}

/// Plaintext payload stored inside one encrypted `.vcxdm` file (`dmLog`).
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
pub struct DmLog {
    #[serde(default)]
    pub peer: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub nickname: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub messages: Vec<DmEntry>,
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub disappearing: i64,
    #[serde(default, skip_serializing_if = "is_zero_f64")]
    pub disappearing_at: f64,
    #[serde(default, skip_serializing_if = "is_zero_f64")]
    pub cleared_at: f64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cleared_keys: Vec<String>,
}

/// Result of searching DM history (`ChatSearchResult`).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct DmSearchResult {
    pub messages: Vec<ChatHistoryEntry>,
    pub scanned: usize,
    pub undecryptable: usize,
    pub complete: bool,
}

/// Result of exporting DM history (`ChatExportResult`).
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatExportResult {
    pub text: String,
    pub messages: usize,
    pub undecryptable: usize,
    pub complete: bool,
}

/// Identifies one local-history owner (`DMHistoryContext`). Revisions are
/// strings so JavaScript bridges do not truncate 64-bit counters.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DmHistoryContext {
    pub tab_id: String,
    pub identity_uid: String,
    pub activation: String,
    pub identity_revision: String,
}

/// Presents how a stored DM entry was protected (`dmEncState`).
#[must_use]
pub fn dm_enc_state(m: &DmEntry) -> (bool, &'static str) {
    if m.enc_verified {
        return match m.enc_mode.as_str() {
            "" | "e2e" => (true, "e2e"),
            "server" | DM_MODE_DOWNGRADED => (false, DM_MODE_DOWNGRADED),
            _ => (false, ""),
        };
    }
    if m.enc_mode == DM_MODE_DOWNGRADED {
        return (false, DM_MODE_DOWNGRADED);
    }
    (false, "")
}

/// Mode portion of [`dm_enc_state`] (`dmEncMode`).
#[must_use]
pub fn dm_enc_mode(m: &DmEntry) -> &'static str {
    dm_enc_state(m).1
}

/// Keeps stored encryption markers unambiguous on append (`normalizeDMEncryption`).
pub fn normalize_dm_encryption(e: &mut DmEntry) {
    if e.enc_verified && e.enc_mode.is_empty() {
        e.enc_verified = false;
        return;
    }
    let (verified, mode) = dm_enc_state(e);
    e.enc_verified = verified;
    e.enc_mode = mode.to_owned();
}

/// Escapes control characters and newlines so a sender-controlled name or body
/// stays on one transcript line (`escapeLogRecord`).
#[must_use]
fn escape_log_record(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => {
                use std::fmt::Write as _;
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out
}

/// Renders one chat transcript line (`chatExportLine`).
#[must_use]
pub fn chat_export_line(m: &ChatHistoryEntry, mode: &str) -> String {
    let mut body = if m.deleted {
        "(deleted)".to_owned()
    } else {
        m.body.clone()
    };
    if m.edited_at != 0 {
        body.push_str(" (edited)");
    }
    let name = if m.from_nickname.is_empty() {
        m.from_unique_id.as_str()
    } else {
        m.from_nickname.as_str()
    };
    let tag = if m.deleted {
        ""
    } else {
        match mode {
            "e2e" => "[end-to-end encrypted] ",
            "server" => "[server encrypted] ",
            DM_MODE_DOWNGRADED => "[unverified: server encrypted] ",
            _ => "[unverified] ",
        }
    };
    let fmt = format_description!("[year]-[month]-[day] [hour]:[minute]:[second]");
    let ts = OffsetDateTime::from_unix_timestamp(m.sent_at)
        .ok()
        .and_then(|dt| dt.format(&fmt).ok())
        .unwrap_or_else(|| m.sent_at.to_string());
    format!(
        "[{ts}] {tag}{}: {}",
        escape_log_record(name),
        escape_log_record(&body)
    )
}

/// Exports DM history rows into the same transcript format as channel export
/// (`dmExportMessages`).
#[must_use]
pub fn dm_export_messages(msgs: &[DmEntry]) -> ChatExportResult {
    let mut lines = Vec::with_capacity(msgs.len());
    for m in msgs {
        let edited_at = if m.edited && m.edited_at == 0 {
            m.sent_at.max(1)
        } else {
            m.edited_at
        };
        let entry = ChatHistoryEntry {
            from_unique_id: m.from_unique_id.clone(),
            from_nickname: m.from_nickname.clone(),
            body: m.body.clone(),
            sent_at: m.sent_at,
            edited_at,
            deleted: m.deleted,
            ..Default::default()
        };
        lines.push(chat_export_line(&entry, dm_enc_mode(m)));
    }
    let text = if lines.is_empty() {
        String::new()
    } else {
        format!("{}\n", lines.join("\n"))
    };
    ChatExportResult {
        text,
        messages: msgs.len(),
        undecryptable: 0,
        complete: true,
    }
}

/// Identity-bound encrypted local DM history store (`dmHistoryStore`).
#[derive(Clone)]
pub struct DmHistoryStore {
    dir: PathBuf,
    public_key: [u8; 32],
    key: Zeroizing<[u8; 32]>,
    identity_key: String,
    fence: Arc<DeletionFence>,
}

impl DmHistoryStore {
    pub(crate) fn belongs_to(&self, identity: &crate::identity::Identity) -> bool {
        self.identity_key == identity.public_key
    }

    /// Creates a store bound to `identity` rooted at `dir` (`dmHistoryStoreForIdentity`).
    pub fn for_identity(
        dir: impl Into<PathBuf>,
        identity: &Identity,
        fence: Arc<DeletionFence>,
    ) -> Result<Self, String> {
        let public_key = identity.x25519_public()?;
        let key = dm_history_key(identity)?;
        Ok(Self {
            dir: dir.into(),
            public_key,
            key,
            identity_key: identity.public_key.clone(),
            fence,
        })
    }

    #[must_use]
    pub fn belongs_to(&self, identity: &Identity) -> bool {
        self.identity_key == identity.public_key
    }

    #[must_use]
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Computes the hashed `.vcxdm` filename for `peer` (`dmHistoryStore.path`).
    #[must_use]
    pub fn path(&self, peer: &str) -> PathBuf {
        let mut h = Sha256::new();
        h.update(format!("{DM_HISTORY_KEY_LABEL}|name|").as_bytes());
        h.update(self.public_key);
        h.update(peer.as_bytes());
        let sum = h.finalize();
        let prefix = hex::encode(&sum[..16]);
        self.dir.join(format!("{prefix}{DM_HISTORY_EXT}"))
    }

    /// Opens a peer's `.vcxdm` log. Missing files yield an empty log
    /// (`dmHistoryStore.load`).
    pub fn load(&self, peer: &str) -> Result<DmLog, String> {
        let path = self.path(peer);
        let Some(blob) = read_private_regular_file(&path, 0).map_err(|e| e.to_string())? else {
            return Ok(DmLog {
                peer: peer.to_owned(),
                ..Default::default()
            });
        };
        self.open(&blob)
    }

    /// Decrypts and parses a `.vcxdm` blob (`dmHistoryStore.open`).
    pub fn open(&self, blob: &[u8]) -> Result<DmLog, String> {
        let plain = open_file(blob, &self.key)
            .map_err(|_| "DM history unreadable with this identity".to_owned())?;
        serde_json::from_slice(&plain).map_err(|e| e.to_string())
    }

    /// Seals and atomically persists `log` (keeping pending timers beyond [`DM_HISTORY_LOG_MAX`]),
    /// checking the deletion fence and rejecting symlinks (`dmHistoryStore.save`).
    pub fn save(&self, mut log: DmLog) -> Result<(), String> {
        if self.fence.is_deleted(&self.identity_key) {
            return Err(ERR_IDENTITY_DELETED.to_owned());
        }
        if log.messages.len() > DM_HISTORY_LOG_MAX {
            // Timed entries are also the work list for archive erasure.
            let mut excess = log.messages.len() - DM_HISTORY_LOG_MAX;
            log.messages.retain(|entry| {
                if excess > 0 && (entry.ttl == 0 || entry.redacted) {
                    excess -= 1;
                    false
                } else {
                    true
                }
            });
        }
        let path = self.path(&log.peer);
        let _flock = lock_state_dir(&self.dir, ".dmhistory.lock").map_err(|e| e.to_string())?;
        if self.fence.is_deleted(&self.identity_key) {
            return Err(ERR_IDENTITY_DELETED.to_owned());
        }
        reject_existing_symlink(&path).map_err(|e| e.to_string())?;
        let raw = Zeroizing::new(serde_json::to_vec(&log).map_err(|e| e.to_string())?);
        let blob = seal_file(&raw, &self.key)?;
        write_private_file_atomic(&path, &blob).map_err(|e| e.to_string())
    }

    /// Loads and normalizes all messages for `peer` (`dmHistoryStore.messages`).
    pub fn messages(&self, peer: &str) -> Result<Vec<DmEntry>, String> {
        if peer.is_empty() {
            return Err("peer is required".to_owned());
        }
        let mut l = self.load(peer)?;
        for m in &mut l.messages {
            let (verified, mode) = dm_enc_state(m);
            m.enc_verified = verified;
            m.enc_mode = mode.to_owned();
        }
        Ok(l.messages)
    }

    /// Lists all non-empty conversations readable by this identity, most recent
    /// first (`dmHistoryStore.peers`).
    #[must_use]
    pub fn peers(&self) -> Vec<DmPeer> {
        let Ok((root_dir, _)) = open_parent_root(&self.dir.join("sentinel")) else {
            return Vec::new();
        };
        let Ok(read_dir) = root_dir.entries() else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for entry in read_dir.flatten() {
            let file_name = entry.file_name();
            let Some(name_str) = file_name.to_str() else {
                continue;
            };
            if !name_str.ends_with(DM_HISTORY_EXT) {
                continue;
            }
            let Ok(meta) = root_dir.symlink_metadata(&file_name) else {
                continue;
            };
            if meta.is_symlink() || !meta.is_file() {
                continue;
            }
            let Ok(file) = root_dir.open(&file_name) else {
                continue;
            };
            if !file.metadata().is_ok_and(|m| m.is_file()) {
                continue;
            }
            let limit = (MAX_DM_HISTORY_FILE_BYTES as u64).saturating_add(1);
            let mut blob = Vec::new();
            if file.take(limit).read_to_end(&mut blob).is_err()
                || blob.len() > MAX_DM_HISTORY_FILE_BYTES
            {
                continue;
            }
            let Ok(l) = self.open(&blob) else {
                continue;
            };
            if l.peer.is_empty() || l.messages.is_empty() {
                continue;
            }
            let last = l.messages.last().cloned();
            let last_at = last.as_ref().map_or(0, |m| m.sent_at);
            out.push(DmPeer {
                unique_id: l.peer,
                nickname: l.nickname,
                messages: l.messages.len(),
                last_at,
                last,
            });
        }
        out.sort_by_key(|a| std::cmp::Reverse(a.last_at));
        out
    }

    /// Returns the conversation holding `ref_id` sent by `from`, or `fallback`
    /// (`dmHistoryStore.peerOf`).
    #[must_use]
    pub fn peer_of(&self, ref_id: &str, from: &str, fallback: &str) -> String {
        for p in self.peers() {
            if let Ok(entries) = self.messages(&p.unique_id) {
                for e in entries {
                    if e.client_msg_id == ref_id && e.from_unique_id == from {
                        return p.unique_id;
                    }
                }
            }
        }
        fallback.to_owned()
    }

    /// Searches one peer's log (or all peers if `peer` is empty) newest first
    /// (`dmHistoryStore.search`).
    #[must_use]
    pub fn search(&self, peer: &str, query: &str, max_messages: usize) -> DmSearchResult {
        let mut res = DmSearchResult {
            messages: Vec::new(),
            scanned: 0,
            undecryptable: 0,
            complete: true,
        };
        let q = query.trim().to_lowercase();
        let cap = if max_messages == 0 {
            DM_SEARCH_DEFAULT_MAX
        } else {
            max_messages
        };
        let peers: Vec<String> = if peer.is_empty() {
            self.peers().into_iter().map(|p| p.unique_id).collect()
        } else {
            vec![peer.to_owned()]
        };

        for uid in peers {
            let Ok(l) = self.load(&uid) else {
                res.complete = false;
                continue;
            };
            for m in l.messages.iter().rev() {
                if res.scanned >= cap {
                    res.complete = false;
                    return res;
                }
                res.scanned += 1;
                if m.deleted {
                    continue;
                }
                if !q.is_empty() && !m.body.to_lowercase().contains(&q) {
                    continue;
                }
                let (enc_verified, enc_mode) = dm_enc_state(m);
                res.messages.push(ChatHistoryEntry {
                    id: m.seq,
                    from_unique_id: m.from_unique_id.clone(),
                    from_nickname: m.from_nickname.clone(),
                    body: m.body.clone(),
                    sent_at: m.sent_at,
                    enc_verified,
                    enc_mode: enc_mode.to_owned(),
                    protocol: m.protocol.clone(),
                    ..Default::default()
                });
            }
        }
        res
    }

    /// Appends one message under `dm_mu`, enforcing clear-history tombstones,
    /// deduplicating by `(client_msg_id, is_self, protocol)`, and applying any
    /// pending legacy changes that arrived early (`App.dmHistoryAppendWith`).
    ///
    /// Lock order: acquires `dm_mu` first, then briefly locks `pending`
    /// (matching [`super::dm_changes::dm_history_apply_change_with`]).
    #[allow(clippy::too_many_arguments)]
    pub fn append_locked(
        &self,
        dm_mu: &Mutex<()>,
        pending: &Mutex<DmPendingChanges>,
        peer: &str,
        nickname: &str,
        mut entry: DmEntry,
        now_unix: i64,
        now_inst: std::time::Instant,
    ) -> Result<(), String> {
        if peer.is_empty() {
            return Err("peer is required".to_owned());
        }
        let _guard = dm_mu.lock().unwrap_or_else(PoisonError::into_inner);
        let mut l = self.load(peer)?;
        l.peer = peer.to_owned();
        if !nickname.is_empty() {
            l.nickname = nickname.to_owned();
        }
        let explicit_sent_at = entry.sent_at > 0;
        if entry.seq == 0 {
            entry.seq = l.messages.last().map_or(1, |m| m.seq.saturating_add(1));
        }
        if entry.sent_at == 0 {
            entry.sent_at = now_unix;
        }
        normalize_dm_encryption(&mut entry);
        // Enforce clear-history tombstones so replayed cleared records do not
        // return after a conversation clear.
        if l.cleared_at > 0.0 {
            if explicit_sent_at && (entry.sent_at as f64) <= l.cleared_at {
                return Ok(());
            }
            if !entry.client_msg_id.is_empty() && !l.cleared_keys.is_empty() {
                let semantic = ratchet_semantic_key(&entry.from_unique_id, &entry.client_msg_id);
                if l.cleared_keys.iter().any(|k| k == &semantic) {
                    return Ok(());
                }
            }
        }
        if !entry.client_msg_id.is_empty()
            && l.messages.iter().any(|old| {
                old.client_msg_id == entry.client_msg_id
                    && old.is_self == entry.is_self
                    && old.protocol == entry.protocol
            })
        {
            return Ok(());
        }
        // Only legacy entries consume pending legacy changes; ratchet records
        // are modified exclusively by authenticated noxa-olm-v1 edits/deletes.
        if entry.protocol.is_empty() && !entry.client_msg_id.is_empty() {
            let path_str = self.path(peer).to_string_lossy().into_owned();
            let pending_list = pending.lock().unwrap_or_else(PoisonError::into_inner).take(
                &path_str,
                &entry.client_msg_id,
                now_inst,
            );
            for change in pending_list {
                if change.from == entry.from_unique_id {
                    apply_dm_change_entry(&mut entry, &change);
                }
            }
        }
        l.messages.push(entry);
        self.save(l)
    }

    /// Clears a peer's stored conversation while retaining disappearing timer
    /// and `cleared_at` / `cleared_keys` tombstones (`App.dmHistoryClearWith`).
    pub fn clear_locked(&self, dm_mu: &Mutex<()>, peer: &str) -> Result<(), String> {
        self.clear_before(dm_mu, peer, None)
    }

    pub(crate) fn clear_before(
        &self,
        dm_mu: &Mutex<()>,
        peer: &str,
        confirmed: Option<SystemTime>,
    ) -> Result<(), String> {
        if peer.is_empty() {
            return Err("peer is required".to_owned());
        }
        let _guard = dm_mu.lock().unwrap_or_else(PoisonError::into_inner);
        let l = self.load(peer)?;
        // A message may have arrived while the worker was waiting for the log.
        if let Some(confirmed) = confirmed {
            match std::fs::metadata(self.path(peer)).and_then(|m| m.modified()) {
                Ok(changed) if changed > confirmed => {
                    return Err("The conversation changed. Review it before deleting.".to_owned());
                }
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.to_string()),
                _ => {}
            }
        }
        let cleared_at = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0.0, |d| (d.as_millis() as f64) / 1000.0);
        let mut seen_keys: HashSet<String> = HashSet::with_capacity(l.cleared_keys.len());
        let mut cleared_keys = Vec::with_capacity(l.cleared_keys.len());
        for k in l.cleared_keys {
            if seen_keys.insert(k.clone()) {
                cleared_keys.push(k);
            }
        }
        for e in &l.messages {
            // By its key and not only by date, because clocks can be wrong.
            if e.protocol == RATCHET_PROTOCOL {
                let key = ratchet_semantic_key(&e.from_unique_id, &e.client_msg_id);
                if seen_keys.insert(key.clone()) {
                    cleared_keys.push(key);
                }
            }
        }
        if cleared_keys.len() > MAX_CLEARED_KEYS {
            let excess = cleared_keys.len() - MAX_CLEARED_KEYS;
            cleared_keys.drain(..excess);
        }
        let cleared = DmLog {
            peer: peer.to_owned(),
            nickname: String::new(),
            messages: Vec::new(),
            disappearing: l.disappearing,
            disappearing_at: l.disappearing_at,
            cleared_at,
            cleared_keys,
        };
        self.save(cleared)
    }
}

/// Narrow host trait providing the active tab, activation/identity revisions,
/// active identity, and storage directory for [`DmHistoryContextGuard`]
/// (`client/dm_context.go`).
pub trait DmHistoryHost: Send + Sync {
    /// Returns the storage directory for `.vcxdm` files.
    fn dm_history_dir(&self) -> Result<PathBuf, String>;
    /// Returns `(active_tab_id, has_tab_cm, is_tab_cm_active, activation_gen, identity_gen)`.
    fn tab_snapshot(&self, tab_id: &str) -> (String, bool, bool, u64, u64);
    /// Resolves the identity for `tab_id` (tab connection manager if connected,
    /// otherwise active local identity).
    fn resolve_identity(&self, tab_id: &str) -> Result<Identity, String>;
    /// Optional archive-erasure hook invoked after `clear_for_context`.
    fn erase_cleared_archive(&self, _peer: &str, _store: &DmHistoryStore) {}
}

/// Enforces `client/dm_context.go` ownership capture across DM history
/// operations so an obsolete view can never read, append, clear, search, or
/// export under a switched tab or identity.
pub struct DmHistoryContextGuard {
    identity_mu: Mutex<()>,
    dm_mu: Mutex<()>,
    pending: Mutex<DmPendingChanges>,
    fence: Arc<DeletionFence>,
}

impl DmHistoryContextGuard {
    #[must_use]
    pub fn new(fence: Arc<DeletionFence>) -> Self {
        Self {
            identity_mu: Mutex::new(()),
            dm_mu: Mutex::new(()),
            pending: Mutex::new(DmPendingChanges::default()),
            fence,
        }
    }

    #[must_use]
    pub fn dm_mutex(&self) -> &Mutex<()> {
        &self.dm_mu
    }

    /// Captures and validates ownership for `tab_id`, optionally requiring an
    /// exact match against `expected` (`captureDMHistoryContext`).
    pub fn capture(
        &self,
        host: &dyn DmHistoryHost,
        tab_id: &str,
        expected: Option<&DmHistoryContext>,
    ) -> Result<(DmHistoryStore, DmHistoryContext), String> {
        if let Some(exp) = expected
            && (exp.identity_uid.is_empty()
                || exp.activation.is_empty()
                || exp.identity_revision.is_empty())
        {
            return Err(ERR_DM_HISTORY_CONTEXT_CHANGED.to_owned());
        }
        let _id_guard = self
            .identity_mu
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let dir = host.dm_history_dir()?;
        let (active_id, has_cm, cm_matches_active, activation_gen, identity_gen) =
            host.tab_snapshot(tab_id);
        let valid = tab_id == active_id
            && ((tab_id.is_empty() && !has_cm)
                || (!tab_id.is_empty() && has_cm && cm_matches_active));
        if !valid {
            return Err(ERR_DM_HISTORY_CONTEXT_CHANGED.to_owned());
        }
        let mut owner = DmHistoryContext {
            tab_id: tab_id.to_owned(),
            identity_uid: String::new(),
            activation: activation_gen.to_string(),
            identity_revision: identity_gen.to_string(),
        };
        if let Some(exp) = expected
            && (exp.activation != owner.activation
                || exp.identity_revision != owner.identity_revision)
        {
            return Err(ERR_DM_HISTORY_CONTEXT_CHANGED.to_owned());
        }
        let identity = host.resolve_identity(tab_id)?;
        owner.identity_uid = identity.unique_id()?;
        let store = DmHistoryStore::for_identity(dir, &identity, Arc::clone(&self.fence))?;

        let (active_id2, has_cm2, cm_matches_active2, activation_gen2, id_gen2) =
            host.tab_snapshot(tab_id);
        let still_valid = active_id2 == tab_id
            && has_cm2 == has_cm
            && cm_matches_active2 == cm_matches_active
            && activation_gen2 == activation_gen
            && id_gen2 == identity_gen;
        if !still_valid || expected.is_some_and(|exp| *exp != owner) {
            return Err(ERR_DM_HISTORY_CONTEXT_CHANGED.to_owned());
        }
        Ok((store, owner))
    }

    /// Establishes ownership for a new local-history view (`DMHistoryContextForTab`).
    pub fn context_for_tab(
        &self,
        host: &dyn DmHistoryHost,
        tab_id: &str,
    ) -> Result<DmHistoryContext, String> {
        let (_, owner) = self.capture(host, tab_id, None)?;
        Ok(owner)
    }

    /// Reads `peer`'s history only under `owner` (`DMHistoryLoadForContext`).
    pub fn load_for_context(
        &self,
        host: &dyn DmHistoryHost,
        owner: &DmHistoryContext,
        peer: &str,
    ) -> Result<Vec<DmEntry>, String> {
        let (store, _) = self.capture(host, &owner.tab_id, Some(owner))?;
        store.messages(peer)
    }

    /// Appends one entry only under `owner` (`DMHistoryAppendForContext`).
    pub fn append_for_context(
        &self,
        host: &dyn DmHistoryHost,
        owner: &DmHistoryContext,
        peer: &str,
        nickname: &str,
        entry: DmEntry,
    ) -> Result<(), String> {
        let (store, _) = self.capture(host, &owner.tab_id, Some(owner))?;
        let now_unix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs() as i64);
        store.append_locked(
            &self.dm_mu,
            &self.pending,
            peer,
            nickname,
            entry,
            now_unix,
            std::time::Instant::now(),
        )
    }

    /// Clears `peer`'s conversation only under `owner` (`DMHistoryClearForContext`).
    pub fn clear_for_context(
        &self,
        host: &dyn DmHistoryHost,
        owner: &DmHistoryContext,
        peer: &str,
    ) -> Result<(), String> {
        let (store, _) = self.capture(host, &owner.tab_id, Some(owner))?;
        store.clear_locked(&self.dm_mu, peer)?;
        host.erase_cleared_archive(peer, &store);
        Ok(())
    }

    /// Enumerates conversations only under `owner` (`DMHistoryPeersForContext`).
    pub fn peers_for_context(
        &self,
        host: &dyn DmHistoryHost,
        owner: &DmHistoryContext,
    ) -> Result<Vec<DmPeer>, String> {
        let (store, _) = self.capture(host, &owner.tab_id, Some(owner))?;
        Ok(store.peers())
    }

    /// Searches conversations only under `owner` (`DMSearchForContext`).
    pub fn search_for_context(
        &self,
        host: &dyn DmHistoryHost,
        owner: &DmHistoryContext,
        peer: &str,
        query: &str,
        max_messages: usize,
    ) -> Result<DmSearchResult, String> {
        let (store, _) = self.capture(host, &owner.tab_id, Some(owner))?;
        Ok(store.search(peer, query, max_messages))
    }

    /// Exports `peer`'s log only under `owner` (`DMExportHistoryForContext`).
    pub fn export_for_context(
        &self,
        host: &dyn DmHistoryHost,
        owner: &DmHistoryContext,
        peer: &str,
    ) -> Result<ChatExportResult, String> {
        let (store, _) = self.capture(host, &owner.tab_id, Some(owner))?;
        let rows = store.messages(peer)?;
        Ok(dm_export_messages(&rows))
    }
}
