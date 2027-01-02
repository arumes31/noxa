//! Local DM history bindings, sealed chat outbox, sealed chat tab layout,
//! saved message references, and paginated history search
//! (port of `client/chat_dm_history.go`, `client/chat_outbox.go`,
//! `client/chat_tab_layout.go`, and `client/message_tools.go`).

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io::{self, Read as _};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use cap_std::ambient_authority;
use cap_std::fs::Dir;
use noxa_netproto::{
    CHAT_RATE_LIMIT_MESSAGE, ChannelSubscribe, ChatHistoryEntry, DEVICE_ACTION_HISTORY_PUT,
    DeviceRequest, DeviceResult, DiscussionRequest, DiscussionResult, HistoryChunk,
    MAX_DISPLAY_NAME_LENGTH, MSG_CHANNEL_SUBSCRIBE, MSG_DEVICE_REQUEST, MSG_DEVICE_RESULT,
    MSG_DISCUSSION_REQUEST, MSG_DISCUSSION_RESULT, SLOW_MODE_MESSAGE, decode,
    normalize_display_name,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tracing::warn;
use zeroize::Zeroizing;

use crate::e2ee::{
    DM_HISTORY_LOG_MAX, DmChange, DmEntry, DmHistoryContext, DmHistoryHost, DmHistoryStore, DmLog,
    DmPeer, DmSearchResult, ERR_DM_HISTORY_CONTEXT_CHANGED, HistoryChunkEnv, build_history_chunks,
    history_messages_since, is_canonical_uuid, open_file_limited, open_scope, seal_file,
    seal_scope, sealed_attachment_size_for_plaintext,
};
use crate::fs_util::{create_dir_all_mode, write_private_file_atomic};
use crate::identity::Identity;
use crate::identity_local_data::{
    CHAT_TAB_LAYOUT_LABEL, ERR_IDENTITY_DELETED, chat_tab_layout_name, local_server_owner,
    local_server_scope,
};
use crate::ratchet::{
    ApplyRecordResult, DmLogIndex, RATCHET_PROTOCOL, RatchetRecord, apply_ratchet_record,
    new_client_msg_id, ratchet_body_disappearing, ratchet_pending_ref, ratchet_semantic_key,
};
use crate::runtime::ConnManager;
use crate::security::srv::canonical_server_destination;

use super::chat::{
    CHAT_SEARCH_PAGE, chat_history_with, install_page_keys, open_chat_entry, subscriptions_from_cm,
    valid_operation_id,
};
use super::{App, OutboxRuntimeState};

// --- Constants ---------------------------------------------------------------

/// Maximum regular entries in the chat outbox.
pub const OUTBOX_REGULAR_CAP: usize = 100;

/// Maximum entries including uncertain new-protocol composer sends
/// (`outboxUncertainCap`).
pub const OUTBOX_UNCERTAIN_CAP: usize = 200;

/// Maximum sealed outbox file size (1 MiB).
pub const OUTBOX_MAX_BYTES: usize = 1024 * 1024;

/// Sentinel returned by outbox pump when a ratchet session is not yet attached
/// and nothing was committed (`outboxStayQueued`).
pub const OUTBOX_STAY_QUEUED: &str = "\0stay-queued";

/// How long after its undo time a message still leaves by itself.
const OUTBOX_HELD_LIMIT: Duration = Duration::from_secs(4 * 60 * 60);

/// How long a channel may take to hand out its key after a subscription, and how
/// often it is asked: the server drops a request over its rate limit.
const OUTBOX_KEY_WAIT: Duration = Duration::from_secs(5);
const OUTBOX_KEY_ASKS: u32 = 3;

/// How long the outbox rests after the server had too much at once.
const OUTBOX_RATE_PAUSE: Duration = Duration::from_secs(4);

const OUTBOX_SLOW_MODE: &str = "Waiting for slow mode";

/// The longest undo time (ms), so nothing is due later than this.
const OUTBOX_MAX_UNDO: i64 = 30_000;

/// Maximum plaintext size for a chat tab layout (64 KiB) (`chatTabLayoutMaxBytes`).
pub const CHAT_TAB_LAYOUT_MAX_BYTES: usize = 64 * 1024;

/// Maximum saved message references per `(identity, server, cert)` scope.
pub const MAX_SAVED_MESSAGE_REFERENCES: usize = 1000;

/// Maximum saved messages JSON file size (1 MiB).
pub const MAX_SAVED_MESSAGES_BYTES: usize = 1024 * 1024;

// --- Outbox Types & Validation (`client/chat_outbox.go`) ---------------------

fn is_zero_i64(v: &i64) -> bool {
    *v == 0
}

fn is_false(b: &bool) -> bool {
    !*b
}

/// One queued, held, sending, or uncertain chat message (`ChatOutboxEntry`).
#[derive(Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatOutboxEntry {
    pub id: String,
    pub scope: String,
    pub target: String,
    pub text: String,
    #[serde(default)]
    pub reply_to_id: i64,
    #[serde(default)]
    pub created_at: i64,
    #[serde(default)]
    pub due_at: i64,
    pub state: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub error: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub attempted: bool,
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub ttl: i64,
    /// Queued in a version whose outbox sends by itself. Older entries lack it
    /// and wait until the user sends them.
    #[serde(default, skip_serializing_if = "is_false")]
    pub released: bool,
    /// The server the file belongs to, as the file name is only a hash.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub server: String,
    /// Written for an earlier certificate of this server; it is never sent.
    #[serde(skip)]
    pub left_behind: bool,
}

impl ChatOutboxEntry {
    /// Whether it goes out by itself once it is due.
    #[must_use]
    pub fn waits(&self) -> bool {
        self.released && matches!(self.state.as_str(), "held" | "queued")
    }

    fn goes_to(&self, scope: &str, target: &str) -> bool {
        self.scope == scope && self.target == target
    }
}

/// What the user must hear about a message that was due.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OutboxNotice {
    /// It was not sent.
    Refused(String),
    /// These do not leave by themselves any more.
    GivenUp(Vec<OutboxGivenUp>),
    /// Nobody knows whether it arrived.
    Unsure(String),
    /// It cannot be sent as the outbox cannot be written; it is tried again.
    NotSaved(String),
    /// It was sent, but the outbox cannot be written and still has it.
    SentNotSaved(String),
}

/// A message that was given up, by its place.
#[derive(Clone, PartialEq, Eq)]
pub struct OutboxGivenUp {
    pub scope: String,
    pub target: String,
    pub reason: String,
}

impl std::fmt::Debug for OutboxGivenUp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OutboxGivenUp")
            .field("scope", &self.scope)
            .field("reason", &self.reason)
            .finish_non_exhaustive()
    }
}

/// Why an entry did not leave.
enum OutboxFailure {
    StayQueued,
    /// The server had too much at once and stored nothing.
    TooEarly,
    /// The same for one channel, with the time to wait.
    SlowMode(Duration),
    Refused(String),
    Unsure(String),
}

/// The time to wait from a refusal because of slow mode.
fn slow_mode_wait(refusal: &str) -> Option<Duration> {
    let (_, wait) = refusal.split_once(SLOW_MODE_MESSAGE)?;
    let seconds = wait
        .split_once('s')
        .and_then(|(s, _)| s.parse::<u64>().ok());
    // Without a number it is tried again like after the rate limit.
    Some(seconds.map_or(OUTBOX_RATE_PAUSE, |s| {
        Duration::from_secs(s.min(24 * 60 * 60))
    }))
}

/// The key of the outbox file `owner` of the identity with this private key.
fn outbox_key(private: &[u8; 32], owner: &[u8; 32]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(b"noxa/chat-outbox/v1|");
    h.update(private);
    h.update(owner);
    h.finalize().into()
}

/// The files in the outbox folder with the owner in their names.
fn outbox_files(dir: &Path) -> Result<Vec<([u8; 32], PathBuf)>, String> {
    let files = match std::fs::read_dir(dir) {
        Ok(files) => files,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err.to_string()),
    };
    let mut found = Vec::new();
    for file in files {
        let path = file.map_err(|e| e.to_string())?.path();
        let mut owner = [0u8; 32];
        let name = path.file_name().and_then(|n| n.to_str());
        if let Some(name) = name.and_then(|n| n.get(..64))
            && hex::decode_to_slice(name, &mut owner).is_ok()
        {
            found.push((owner, path));
        }
    }
    Ok(found)
}

/// Every outbox file of an identity, backups included: those of `owners`, and
/// those its key opens.
pub(crate) fn outbox_files_of(
    dir: &Path,
    private: &[u8; 32],
    owners: &[[u8; 32]],
) -> Result<Vec<PathBuf>, String> {
    let mut files = outbox_files(dir)?;
    files.retain(|(owner, path)| {
        owners.contains(owner)
            || read_bounded_in_dir(path, OUTBOX_MAX_BYTES).is_ok_and(|raw| {
                raw.and_then(|raw| String::from_utf8(raw).ok())
                    .is_some_and(|raw| open_scope(&raw, &outbox_key(private, owner)).is_ok())
            })
    });
    Ok(files.into_iter().map(|(_, path)| path).collect())
}

impl std::fmt::Debug for ChatOutboxEntry {
    /// The text and the recipient stay out of logs.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ChatOutboxEntry")
            .field("id", &self.id)
            .field("scope", &self.scope)
            .field("state", &self.state)
            .field("error", &self.error)
            .field("released", &self.released)
            .finish_non_exhaustive()
    }
}

/// Outbox mutation/query request (`ChatOutboxRequest`). A `stage` may bring the
/// number of an earlier attempt as `id`, so that the message arrives only once.
#[derive(Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatOutboxRequest {
    pub action: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub scope: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub target: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub text: String,
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub reply_to_id: i64,
    #[serde(default, skip_serializing_if = "is_false")]
    pub queue_offline: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub acknowledge_undelivered: bool,
}

impl std::fmt::Debug for ChatOutboxRequest {
    /// The text and the recipient stay out of logs.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ChatOutboxRequest")
            .field("action", &self.action)
            .field("id", &self.id)
            .field("scope", &self.scope)
            .finish_non_exhaustive()
    }
}

/// Outbox query/mutation response (`ChatOutboxResult`).
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatOutboxResult {
    pub available: bool,
    pub entries: Vec<ChatOutboxEntry>,
}

/// Validates a staged outbox message's scope, target, reply ID, and text
/// (`validOutboxMessage`).
#[must_use]
pub fn valid_outbox_message(r: &ChatOutboxRequest) -> bool {
    if r.text.trim().is_empty() || r.text.len() > 65536 || r.reply_to_id < 0 {
        return false;
    }
    match r.scope.as_str() {
        "global" => r.target.is_empty(),
        "direct" => r.reply_to_id == 0 && !r.target.is_empty() && r.target.len() <= 128,
        "channel" => r.target.parse::<i64>().is_ok_and(|id| id > 0),
        _ => false,
    }
}

/// Bound local storage handle for one `(identity, canonical_server, fingerprint)`
/// chat outbox (`chatOutboxStore`).
#[derive(Clone)]
pub struct ChatOutboxStore {
    pub path: PathBuf,
    key: Zeroizing<[u8; 32]>,
    identity_key: String,
    server: String,
}

impl ChatOutboxStore {
    fn load(&self, sending: &HashSet<String>) -> Result<Vec<ChatOutboxEntry>, String> {
        let raw = match read_bounded_in_dir(&self.path, OUTBOX_MAX_BYTES) {
            Ok(Some(bytes)) => bytes,
            Ok(None) => return Ok(Vec::new()),
            Err(err) => return Err(err),
        };
        if raw.len() > OUTBOX_MAX_BYTES {
            return Err("outbox file too large".to_owned());
        }
        let raw_str =
            std::str::from_utf8(&raw).map_err(|_| "cannot decrypt this outbox".to_owned())?;
        let plain =
            open_scope(raw_str, &self.key).map_err(|_| "cannot decrypt this outbox".to_owned())?;
        let mut entries: Vec<ChatOutboxEntry> =
            serde_json::from_str(&plain).map_err(|_| "invalid outbox file".to_owned())?;
        if entries.len() > OUTBOX_UNCERTAIN_CAP {
            return Err("invalid outbox file".to_owned());
        }
        let prefix = self.path.to_string_lossy();
        for entry in &mut entries {
            let key = format!("{prefix}|{}", entry.id);
            if entry.state == "sending" && !sending.contains(&key) {
                entry.state = "uncertain".to_owned();
                entry.error = "Delivery was interrupted. Check history before retrying.".to_owned();
            }
        }
        Ok(entries)
    }

    fn save(
        &self,
        entries: &[ChatOutboxEntry],
        fence: &crate::identity_local_data::DeletionFence,
    ) -> Result<(), String> {
        if fence.is_deleted(&self.identity_key) {
            return Err(ERR_IDENTITY_DELETED.to_owned());
        }
        let mut entries = entries.to_vec();
        for entry in &mut entries {
            entry.server.clone_from(&self.server);
        }
        let raw = serde_json::to_string(&entries).map_err(|e| e.to_string())?;
        let sealed = seal_scope(&raw, &self.key)?;
        if sealed.len() > OUTBOX_MAX_BYTES {
            return Err("outbox storage limit reached".to_owned());
        }
        if let Some(parent) = self.path.parent() {
            create_dir_all_mode(parent, 0o700).map_err(|e| e.to_string())?;
        }
        write_private_file_atomic(&self.path, sealed.as_bytes()).map_err(|e| e.to_string())
    }
}

// --- Chat Tab Layout (`client/chat_tab_layout.go`) ---------------------------

/// Per-`(identity, server, cert)` sealed chat tab order, pinned tabs, and
/// pinned DM display names (`ChatTabLayout`).
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatTabLayout {
    #[serde(default)]
    pub order: Vec<String>,
    #[serde(default)]
    pub pinned: Vec<String>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub names: HashMap<String, String>,
}

/// Validates a single chat tab key (`ch:<pos_i64>`, `grp:<uuid>`, or `dm:<uid>`)
/// (`validChatTabKey`).
#[must_use]
pub fn valid_chat_tab_key(key: &str) -> bool {
    if let Some(channel) = key.strip_prefix("ch:") {
        return channel
            .parse::<i64>()
            .is_ok_and(|id| id > 0 && id.to_string() == channel);
    }
    if let Some(group) = key.strip_prefix("grp:") {
        return is_canonical_uuid(group);
    }
    if let Some(peer) = key.strip_prefix("dm:") {
        return !peer.is_empty()
            && peer.len() <= 128
            && !peer.chars().any(|c| c.is_whitespace() || c.is_control());
    }
    false
}

impl ChatTabLayout {
    /// Validates layout cardinality, uniqueness, pinning membership, and DM
    /// display names (`ChatTabLayout.valid`).
    #[must_use]
    pub fn valid(&self) -> bool {
        if self.order.len() > 256 || self.pinned.len() > 64 || self.names.len() > 64 {
            return false;
        }
        // true = present and not yet pinned; false = pinned.
        let mut keys: HashMap<&str, bool> = HashMap::with_capacity(self.order.len());
        for key in &self.order {
            if !valid_chat_tab_key(key) || keys.contains_key(key.as_str()) {
                return false;
            }
            keys.insert(key.as_str(), true);
        }
        for key in &self.pinned {
            match keys.get_mut(key.as_str()) {
                Some(unpinned) if *unpinned => *unpinned = false,
                _ => return false,
            }
        }
        for (key, name) in &self.names {
            let Some(&unpinned) = keys.get(key.as_str()) else {
                return false;
            };
            if unpinned
                || !key.starts_with("dm:")
                || name.len() > 4 * MAX_DISPLAY_NAME_LENGTH
                || name.contains(['\u{2028}', '\u{2029}'])
            {
                return false;
            }
            if normalize_display_name(name).is_err() {
                return false;
            }
        }
        true
    }

    /// Returns a cloned layout with trimmed DM display names (`canonicalized`).
    #[must_use]
    pub fn canonicalized(&self) -> Self {
        let mut out = self.clone();
        for name in out.names.values_mut() {
            *name = name.trim().to_owned();
        }
        out
    }
}

/// Standard RFC 2104 HMAC-SHA256 using `sha2::Sha256` (zero extra crates).
fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    const BLOCK: usize = 64;
    let mut k_block = Zeroizing::new([0u8; BLOCK]);
    if key.len() > BLOCK {
        let hashed = Zeroizing::new(Sha256::digest(key));
        k_block[..32].copy_from_slice(hashed.as_slice());
    } else {
        k_block[..key.len()].copy_from_slice(key);
    }
    let mut ipad = Zeroizing::new([0x36u8; BLOCK]);
    let mut opad = Zeroizing::new([0x5cu8; BLOCK]);
    for i in 0..BLOCK {
        ipad[i] ^= k_block[i];
        opad[i] ^= k_block[i];
    }
    let mut inner = Sha256::new();
    inner.update(*ipad);
    inner.update(data);
    let inner_hash = Zeroizing::new(inner.finalize());

    let mut outer = Sha256::new();
    outer.update(*opad);
    outer.update(inner_hash.as_slice());
    outer.finalize().into()
}

struct ChatTabLayoutStore {
    path: PathBuf,
    key: Zeroizing<[u8; 32]>,
    identity_key: String,
}

impl ChatTabLayoutStore {
    fn load(&self) -> Result<ChatTabLayout, String> {
        let limit = sealed_attachment_size_for_plaintext(CHAT_TAB_LAYOUT_MAX_BYTES);
        let blob = match read_bounded_in_dir(&self.path, limit) {
            Ok(Some(b)) => b,
            Ok(None) => return Ok(ChatTabLayout::default()),
            Err(err) => return Err(err),
        };
        if blob.len() > limit {
            return Err("chat tab layout file exceeds size limit".to_owned());
        }
        let plain =
            open_file_limited(&blob, &self.key, CHAT_TAB_LAYOUT_MAX_BYTES).map_err(|_| {
                "chat tab layout is unreadable with this server and identity".to_owned()
            })?;
        let layout: ChatTabLayout = serde_json::from_slice(&plain).map_err(|_| {
            "chat tab layout is unreadable with this server and identity".to_owned()
        })?;
        if !layout.valid() {
            return Err("chat tab layout is unreadable with this server and identity".to_owned());
        }
        Ok(layout.canonicalized())
    }
}

// --- Saved Message References & Paginated History Search (`message_tools.go`)

/// Pointer to a saved message containing no message text or key material
/// (`SavedMessageReference`).
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedMessageReference {
    pub kind: String,
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub channel_id: i64,
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub thread_id: i64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub group_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub peer_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub client_message_id: String,
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub local_seq: i64,
    pub message_id: i64,
    #[serde(default)]
    pub collection: String,
    #[serde(default)]
    pub saved_at: i64,
}

impl SavedMessageReference {
    /// Validates reference shape and collection name (`SavedMessageReference.valid`).
    #[must_use]
    pub fn valid(&self) -> bool {
        if self.collection.chars().count() > 60 || self.collection.chars().any(char::is_control) {
            return false;
        }
        if self.kind == "dm" {
            return self.message_id == 0
                && self.channel_id == 0
                && self.thread_id == 0
                && self.group_id.is_empty()
                && !self.peer_id.is_empty()
                && self.peer_id.len() <= 128
                && self.client_message_id.len() <= 128
                && self.local_seq >= 0
                && (!self.client_message_id.is_empty() || self.local_seq > 0);
        }
        if self.message_id <= 0
            || !self.peer_id.is_empty()
            || !self.client_message_id.is_empty()
            || self.local_seq != 0
        {
            return false;
        }
        match self.kind.as_str() {
            "channel" => self.channel_id >= 0 && self.thread_id == 0 && self.group_id.is_empty(),
            "thread" => self.channel_id > 0 && self.thread_id > 0 && self.group_id.is_empty(),
            "group" => {
                self.channel_id == 0
                    && self.thread_id == 0
                    && !self.group_id.is_empty()
                    && self.group_id.len() <= 128
            }
            _ => false,
        }
    }

    /// Reports whether two references point to the same message (`same`).
    #[must_use]
    pub fn same(&self, other: &Self) -> bool {
        if self.kind == "dm" || other.kind == "dm" {
            if self.kind != other.kind || self.peer_id != other.peer_id {
                return false;
            }
            if !self.client_message_id.is_empty() {
                return self.client_message_id == other.client_message_id;
            }
            return self.local_seq == other.local_seq && other.client_message_id.is_empty();
        }
        self.kind == other.kind
            && self.channel_id == other.channel_id
            && self.thread_id == other.thread_id
            && self.group_id == other.group_id
            && self.message_id == other.message_id
    }
}

/// Request to list, save, remove, or move saved message references
/// (`SavedMessageRequest`).
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedMessageRequest {
    pub action: String,
    #[serde(default)]
    pub reference: SavedMessageReference,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dm_owner: Option<DmHistoryContext>,
}

/// Result of a saved-messages operation (`SavedMessageResult`).
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedMessageResult {
    pub references: Vec<SavedMessageReference>,
}

/// Filter for single-page history search (`HistorySearchFilter`).
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistorySearchFilter {
    #[serde(default)]
    pub channel_id: i64,
    #[serde(default)]
    pub thread_id: i64,
    #[serde(default)]
    pub before_id: i64,
    #[serde(default)]
    pub query: String,
    #[serde(default)]
    pub sender: String,
    #[serde(default)]
    pub after: i64,
    #[serde(default)]
    pub before: i64,
    #[serde(default)]
    pub has_attachment: bool,
}

/// One bounded search page (`HistorySearchPage`).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct HistorySearchPage {
    pub messages: Vec<ChatHistoryEntry>,
    pub scanned: usize,
    pub undecryptable: usize,
    pub complete: bool,
    pub next_before_id: i64,
}

/// Reads up to `limit + 1` bytes from `path` inside a confined `cap-std::fs::Dir`
/// (`readSavedMessageReferences`). Returns `Ok(None)` if parent or file does
/// not exist.
fn read_bounded_in_dir(path: &Path, limit: usize) -> Result<Option<Vec<u8>>, String> {
    let parent = path
        .parent()
        .ok_or_else(|| "invalid local storage path".to_owned())?;
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| "invalid local storage file name".to_owned())?;
    let root = match Dir::open_ambient_dir(parent, ambient_authority()) {
        Ok(dir) => dir,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err.to_string()),
    };
    let file = match root.open(name) {
        Ok(f) => f,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err.to_string()),
    };
    let mut out = Vec::new();
    file.take((limit as u64).saturating_add(1))
        .read_to_end(&mut out)
        .map_err(|e| e.to_string())?;
    Ok(Some(out))
}

pub(crate) enum OutboxBeginError {
    AlreadySending,
    Storage,
}

pub(crate) struct OutboxSendGuard<'a> {
    outbox_mu: &'a Mutex<OutboxRuntimeState>,
    key: Option<String>,
    previous: Option<(String, String, bool)>,
}

impl OutboxSendGuard<'_> {
    pub(crate) fn release(mut self) -> Option<(String, String, bool)> {
        if let Some(key) = self.key.take() {
            let mut st = self
                .outbox_mu
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            st.sending.remove(&key);
        }
        self.previous.take()
    }
}

impl Drop for OutboxSendGuard<'_> {
    fn drop(&mut self) {
        if let Some(key) = self.key.take() {
            let mut st = self
                .outbox_mu
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            st.sending.remove(&key);
        }
    }
}

// --- DmHistoryHost implementation for App ------------------------------------

impl DmHistoryHost for App {
    fn dm_history_dir(&self) -> Result<PathBuf, String> {
        let base = self.settings_file_path()?;
        let parent = base
            .parent()
            .ok_or_else(|| "no local storage path for DM history".to_owned())?;
        Ok(parent.join("dmhistory"))
    }

    fn tab_snapshot(&self, tab_id: &str) -> (String, bool, bool, u64, u64) {
        let active_cm = self.cm_load();
        let (active_id, has_cm, cm_matches, activation_gen) =
            self.tab_dm_snapshot(tab_id, &active_cm);
        let id_gen = self.identity_generation();
        (active_id, has_cm, cm_matches, activation_gen, id_gen)
    }

    fn resolve_identity(&self, tab_id: &str) -> Result<Identity, String> {
        if !tab_id.is_empty()
            && let Some(cm) = self.tab_cm_by_id(tab_id)
        {
            return cm.identity();
        }
        self.active_identity()
    }

    fn erase_cleared_archive(&self, peer: &str, store: &DmHistoryStore) {
        self.erase_cleared_archive_for_peer(peer, store);
    }
}

// --- App DM History, Outbox, Tab Layout & Message Tools ----------------------

/// Keeps the newest [`DM_HISTORY_LOG_MAX`] messages, in the order of the log.
/// Nothing would erase the archive of a message with a timer without its entry.
fn drop_oldest(messages: &mut Vec<DmEntry>) {
    let excess = messages.len().saturating_sub(DM_HISTORY_LOG_MAX);
    if excess == 0 {
        return;
    }
    let mut by_age: Vec<usize> = (0..messages.len())
        .filter(|&i| messages[i].ttl == 0 || messages[i].redacted)
        .collect();
    by_age.sort_by_key(|&i| messages[i].sent_at);
    let old: HashSet<usize> = by_age.into_iter().take(excess).collect();
    let mut i = 0;
    messages.retain(|_| {
        i += 1;
        !old.contains(&(i - 1))
    });
}

impl App {
    // --- DM History (`client/chat_dm_history.go`) ---

    fn capture_dm_history_store(&self) -> Result<DmHistoryStore, String> {
        let dir = self.dm_history_dir()?;
        let id = if let Some(cm) = self.cm_load() {
            cm.identity()?
        } else {
            self.active_identity()?
        };
        DmHistoryStore::for_identity(dir, &id, Arc::clone(&self.deletion_fence))
    }

    /// Loads a peer's local DM history oldest-first (`DMHistoryLoad`).
    pub fn dm_history_load(&self, peer: &str) -> Result<Vec<DmEntry>, String> {
        if peer.is_empty() {
            return Err("peer is required".to_owned());
        }
        self.capture_dm_history_store()?.messages(peer)
    }

    /// Appends one DM entry to a peer's local log (`DMHistoryAppend`).
    pub fn dm_history_append(
        &self,
        peer: &str,
        nickname: &str,
        entry: DmEntry,
    ) -> Result<(), String> {
        if peer.is_empty() {
            return Err("peer is required".to_owned());
        }
        let store = self.capture_dm_history_store()?;
        let now_unix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs() as i64);
        store.append_locked(
            self.dm_guard.dm_mutex(),
            &self.dm_pending,
            peer,
            nickname,
            entry,
            now_unix,
            Instant::now(),
        )
    }

    /// Writes private messages, their edits and deletions from the archive of
    /// `server` into the local log of `identity` (`projectRatchetRecords`).
    /// Doing it again changes nothing: the archive repeats it at each start
    /// (`replay`).
    ///
    /// Returns the keys of the messages that must not be shown, because they
    /// disappeared or a deleted history keeps them out, and whose text is still
    /// in the archive.
    pub fn project_ratchet_records(
        &self,
        identity: &Identity,
        server: &str,
        records: &[RatchetRecord],
        replay: bool,
    ) -> BTreeSet<String> {
        let mut dropped = BTreeSet::new();
        let mut by_peer: BTreeMap<&str, Vec<&RatchetRecord>> = BTreeMap::new();
        for r in records {
            if r.protocol == RATCHET_PROTOCOL
                && r.scope == "direct"
                && !r.peer.is_empty()
                && matches!(r.purpose.as_str(), "chat" | "edit" | "delete")
            {
                by_peer.entry(&r.peer).or_default().push(r);
            }
        }
        if by_peer.is_empty() {
            return dropped;
        }
        let store = self.dm_history_dir().and_then(|dir| {
            DmHistoryStore::for_identity(dir, identity, Arc::clone(&self.deletion_fence))
        });
        let store = match store {
            Ok(store) => store,
            Err(err) => {
                warn!(error = %err, "private messages: no local log");
                return dropped;
            }
        };
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs() as i64);
        for (peer, records) in by_peer {
            let path = store.path(peer).to_string_lossy().into_owned();
            let _log = self
                .dm_guard
                .dm_mutex()
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let mut log = match store.load(peer) {
                Ok(log) => log,
                Err(err) => {
                    warn!(error = %err, "private messages: the local log cannot be read");
                    continue;
                }
            };
            peer.clone_into(&mut log.peer);
            let mut changed = false;
            let mut index = DmLogIndex::of(&log);
            let mut kept_out = BTreeSet::new();
            // Disappeared messages whose text the archive still has.
            let unerased = |log: &DmLog| {
                let waiting = |m: &&DmEntry| m.expired && !m.redacted;
                log.messages.iter().filter(waiting).count()
            };
            let before = unerased(&log);
            for r in &records {
                let mut pending = self
                    .dm_pending
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                let waiting = if r.purpose == "chat" {
                    pending.take(&path, &ratchet_pending_ref(&r.logical_id), Instant::now())
                } else {
                    Vec::new()
                };
                match apply_ratchet_record(&mut log, &mut index, r, replay, server, waiting, now) {
                    ApplyRecordResult::Unchanged => {}
                    ApplyRecordResult::Changed => changed = true,
                    ApplyRecordResult::PendingChange(change) => {
                        let reference = ratchet_pending_ref(&change.reference);
                        let change = DmChange {
                            reference,
                            ..change
                        };
                        pending.add(&path, change, Instant::now());
                    }
                    ApplyRecordResult::DroppedForRedaction(key) => {
                        kept_out.insert(key);
                    }
                }
            }
            // An edit of a message that is erased already.
            let erased: HashSet<String> = records
                .iter()
                .filter(|r| r.purpose == "chat" && ratchet_body_disappearing(&r.body).2)
                .map(|r| ratchet_semantic_key(&r.sender, &r.logical_id))
                .collect();
            for r in records.iter().filter(|r| r.purpose == "edit") {
                let key = ratchet_semantic_key(&r.sender, &r.reference);
                if erased.contains(&key) && !ratchet_body_disappearing(&r.body).2 {
                    kept_out.insert(key);
                }
            }
            // An edit can come before its message, which then was kept.
            kept_out.retain(|key| !index.has(key));
            dropped.append(&mut kept_out);
            if unerased(&log) > before {
                // A late edit. Before the save: a running sweep must not settle it.
                self.disappearing().bump_and_reopen_redaction();
            }
            let mut gone = HashSet::new();
            for m in log
                .messages
                .iter()
                .filter(|m| m.protocol == RATCHET_PROTOCOL)
            {
                if m.expired {
                    gone.insert(ratchet_semantic_key(&m.from_unique_id, &m.client_msg_id));
                } else {
                    self.disappearing().note_disappearing(m.expires_at);
                }
            }
            for r in records {
                let message = if r.purpose == "chat" {
                    &r.logical_id
                } else {
                    &r.reference
                };
                let key = ratchet_semantic_key(&r.sender, message);
                let (_, _, erased) = ratchet_body_disappearing(&r.body);
                if !erased && r.purpose != "delete" && gone.contains(&key) {
                    dropped.insert(key);
                }
            }
            drop_oldest(&mut log.messages);
            if changed && let Err(err) = store.save(log) {
                warn!(error = %err, "private messages: the local log was not saved");
            }
        }
        dropped
    }

    pub(crate) fn erase_cleared_archive_for_peer(&self, peer: &str, store: &DmHistoryStore) {
        let Some(ref hook) = self.ratchet_hook else {
            return;
        };
        let mut managers = self.all_tab_managers();
        if let Some(active) = self.cm_load()
            && !managers.iter().any(|m| Arc::ptr_eq(m, &active))
        {
            managers.push(active);
        }
        for cm in managers {
            hook.erase_cleared_archive(&cm, peer, store);
        }
    }

    /// Clears a peer's stored DM conversation while keeping tombstones
    /// (`DMHistoryClear`).
    pub fn dm_history_clear(&self, peer: &str) -> Result<(), String> {
        if peer.is_empty() {
            return Err("peer is required".to_owned());
        }
        let store = self.capture_dm_history_store()?;
        store.clear_locked(self.dm_guard.dm_mutex(), peer)?;
        self.erase_cleared_archive(peer, &store);
        Ok(())
    }

    /// Lists stored DM conversations most-recent first (`DMHistoryPeers`).
    #[must_use]
    pub fn dm_history_peers(&self) -> Vec<DmPeer> {
        self.capture_dm_history_store()
            .map(|s| s.peers())
            .unwrap_or_default()
    }

    /// Searches local DM logs newest-first (`DMSearch`).
    #[must_use]
    pub fn dm_search(&self, peer: &str, query: &str, max_messages: usize) -> DmSearchResult {
        match self.capture_dm_history_store() {
            Ok(store) => store.search(peer, query, max_messages),
            Err(_) => DmSearchResult {
                messages: Vec::new(),
                scanned: 0,
                undecryptable: 0,
                complete: false,
            },
        }
    }

    /// Captures a [`DmHistoryContext`] for `tab_id` (`DMHistoryContextForTab`).
    pub fn dm_history_context_for_tab(&self, tab_id: &str) -> Result<DmHistoryContext, String> {
        self.dm_guard.context_for_tab(self, tab_id)
    }

    /// Lists stored DM conversations strictly under `owner` (`DMHistoryPeersForContext`).
    pub fn dm_history_peers_for_context(
        &self,
        owner: &DmHistoryContext,
    ) -> Result<Vec<DmPeer>, String> {
        self.dm_guard.peers_for_context(self, owner)
    }

    /// Loads `peer`'s DM history strictly under `owner` (`DMHistoryLoadForContext`).
    pub fn dm_history_load_for_context(
        &self,
        owner: &DmHistoryContext,
        peer: &str,
    ) -> Result<Vec<DmEntry>, String> {
        self.dm_guard.load_for_context(self, owner, peer)
    }

    /// Searches `peer`'s DM log strictly under `owner` (`DMSearchForContext`).
    pub fn dm_search_for_context(
        &self,
        owner: &DmHistoryContext,
        peer: &str,
        query: &str,
        max_messages: usize,
    ) -> Result<DmSearchResult, String> {
        self.dm_guard
            .search_for_context(self, owner, peer, query, max_messages)
    }

    /// Appends one DM entry strictly under `owner` (`DMHistoryAppendForContext`).
    pub fn dm_history_append_for_context(
        &self,
        owner: &DmHistoryContext,
        peer: &str,
        nickname: &str,
        entry: DmEntry,
    ) -> Result<(), String> {
        self.dm_guard
            .append_for_context(self, owner, peer, nickname, entry)
    }

    /// Clears `peer`'s DM history strictly under `owner` (`DMHistoryClearForContext`).
    pub fn dm_history_clear_for_context(
        &self,
        owner: &DmHistoryContext,
        peer: &str,
    ) -> Result<(), String> {
        self.dm_guard.clear_for_context(self, owner, peer)
    }

    /// Copies the private messages of the last `days` days (-1: all) to another
    /// confirmed device of this account (`CopyHistoryToDeviceForTab`) and
    /// returns how many. The target's key comes from the verified device list,
    /// never from the caller. `on_progress` gets the sent and all parts.
    pub async fn copy_history_to_device_for_tab(
        &self,
        tab_id: &str,
        device_id: &str,
        days: i64,
        on_progress: impl Fn(usize, usize) + Send,
    ) -> Result<usize, String> {
        if days < -1 || days == 0 {
            return Err("invalid history range".to_owned());
        }
        let cm = self.require_tab_cm(tab_id)?;
        if !self.dm_devices_active(&cm) {
            return Err("this server cannot copy history to other devices yet".to_owned());
        }
        let epoch = cm.current_epoch();
        let snap = cm.session_snapshot();
        if device_id.is_empty() || device_id == snap.device_id {
            return Err("choose another device".to_owned());
        }
        let identity = cm.identity()?;
        let trusted = self
            .lookup_dm_device_list(&cm, &snap.unique_id, true)
            .await?;
        if !trusted.iter().any(|d| d.device_id == snap.device_id) {
            return Err("confirm this device before copying history".to_owned());
        }
        let recipient = trusted
            .iter()
            .find(|d| d.device_id == device_id)
            .ok_or_else(|| "this device is not confirmed for direct messages".to_owned())?
            .x25519;
        let dir = self.dm_history_dir()?;
        let store = DmHistoryStore::for_identity(dir, &identity, Arc::clone(&self.deletion_fence))?;
        let target = device_id.to_owned();
        let sealed = tokio::task::spawn_blocking(move || {
            let since = if days > 0 {
                let now = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map_or(0, |d| d.as_secs() as i64);
                now.saturating_sub(days.saturating_mul(24 * 3600))
            } else {
                0
            };
            let messages = history_messages_since(&store, since, &snap.unique_id);
            let (_, private) = identity.x25519()?;
            let private = Zeroizing::new(private);
            let env = HistoryChunkEnv {
                source: snap.device_id,
                target,
                transfer: new_client_msg_id(),
                sign: |t: &[u8]| {
                    noxa_auth::sign_challenge(&identity.private_key, t)
                        .map(|s| s.to_vec())
                        .map_err(|e| e.to_string())
                },
            };
            build_history_chunks(&messages, &recipient, &private, env)
        });
        let (chunks, kept) = sealed.await.map_err(|e| e.to_string())??;
        let total = chunks.len();
        for (seq, data) in chunks.into_iter().enumerate() {
            on_progress(seq, total);
            let req = DeviceRequest {
                action: DEVICE_ACTION_HISTORY_PUT.to_owned(),
                device_id: device_id.to_owned(),
                history: Some(HistoryChunk {
                    seq: seq as i64,
                    total: total as i64,
                    data,
                    ..Default::default()
                }),
                ..Default::default()
            };
            let part = |e: String| format!("part {} of {total}: {e}", seq + 1);
            let frame = cm
                .request_on(
                    epoch,
                    MSG_DEVICE_REQUEST,
                    MSG_DEVICE_RESULT,
                    &req,
                    Duration::from_secs(30),
                )
                .await
                .map_err(|e| part(e.to_string()))?;
            let res = decode::<DeviceResult>(Some(&frame)).map_err(|e| part(e.to_string()))?;
            if res.action != req.action {
                return Err(part("invalid device response".to_owned()));
            }
        }
        Ok(kept)
    }

    /// Reject a delayed confirmation if the log changed in the meantime.
    pub fn dm_history_clear_confirmed(
        &self,
        owner: &DmHistoryContext,
        peer: &str,
        confirmed: SystemTime,
    ) -> Result<(), String> {
        let (store, _) = self.dm_guard.capture(self, &owner.tab_id, Some(owner))?;
        store.clear_before(self.dm_guard.dm_mutex(), peer, Some(confirmed))?;
        self.erase_cleared_archive(peer, &store);
        Ok(())
    }

    // --- Outbox (`client/chat_outbox.go`) ---

    /// Reports supported local delivery features (`ChatDeliveryFeatures`).
    #[must_use]
    pub fn chat_delivery_features(&self) -> HashMap<String, bool> {
        HashMap::from([("outbox".to_owned(), true)])
    }

    /// Resolves the sealed outbox store bound to `cm`'s identity, canonical
    /// server address, and TLS fingerprint (`outboxStore`).
    pub fn outbox_store(&self, cm: &ConnManager) -> Result<ChatOutboxStore, String> {
        let base = self
            .settings_file_path()
            .map_err(|_| "local storage unavailable".to_owned())?;
        let parent = base
            .parent()
            .ok_or_else(|| "local storage unavailable".to_owned())?;
        let identity = cm.identity()?;
        let (pub_key, priv_key) = identity.x25519()?;
        let priv_key = Zeroizing::new(priv_key);
        let binding = cm.resolve_outbox_server_binding(pub_key)?;
        let canonical = canonical_server_destination(&binding.addr)
            .map_err(|_| "server identity unavailable".to_owned())?;
        if canonical.is_empty() {
            return Err("server identity unavailable".to_owned());
        }
        let owner = local_server_owner(pub_key, &canonical, &binding.fingerprint);
        let key = outbox_key(&priv_key, &owner);
        Ok(ChatOutboxStore {
            path: parent
                .join("outbox")
                .join(format!("{}.sealed", hex::encode(owner))),
            key: Zeroizing::new(key),
            identity_key: identity.public_key.clone(),
            server: canonical,
        })
    }

    /// Outboxes of this identity for the same server under another certificate.
    fn outboxes_left_behind(
        &self,
        cm: &ConnManager,
        current: &ChatOutboxStore,
    ) -> Result<Vec<(ChatOutboxStore, Vec<ChatOutboxEntry>)>, String> {
        let (_, private) = cm.identity()?.x25519()?;
        let private = Zeroizing::new(private);
        let dir = current.path.parent().unwrap_or(Path::new(""));
        let mut left = Vec::new();
        for (owner, path) in outbox_files(dir)? {
            if path == current.path || path.extension().is_none_or(|e| e != "sealed") {
                continue;
            }
            let store = ChatOutboxStore {
                path,
                key: Zeroizing::new(outbox_key(&private, &owner)),
                ..current.clone()
            };
            if let Ok(mut entries) = store.load(&HashSet::new())
                && entries.iter().any(|e| e.server == current.server)
            {
                for entry in &mut entries {
                    entry.left_behind = true;
                }
                left.push((store, entries));
            }
        }
        Ok(left)
    }

    /// Messages that wait under an earlier certificate of this server. They can
    /// be read and removed, but not sent.
    pub fn chat_outbox_left_behind(
        &self,
        cm: &ConnManager,
    ) -> Result<Vec<ChatOutboxEntry>, String> {
        let left = self.outboxes_left_behind(cm, &self.outbox_store(cm)?)?;
        Ok(left.into_iter().flat_map(|(_, entries)| entries).collect())
    }

    /// Whether messages for this conversation still wait, so that a new one has
    /// to line up behind them.
    #[must_use]
    pub fn outbox_waits_for(&self, tab_id: &str, scope: &str, target: &str) -> bool {
        let cm = self.require_tab_cm(tab_id);
        let Ok(store) = cm.and_then(|cm| self.outbox_store(&cm)) else {
            return false;
        };
        let st = self
            .outbox_mu
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        store.load(&st.sending).is_ok_and(|entries| {
            entries
                .iter()
                .any(|e| e.goes_to(scope, target) && (e.waits() || e.state == "sending"))
        })
    }

    /// Follows the channels of waiting messages, as the server takes no message
    /// for a channel that is not followed and hands out its key only then.
    /// Returns those with an answer still to come or refused (`true`).
    async fn follow_outbox_channels(
        &self,
        cm: &Arc<ConnManager>,
        store: &ChatOutboxStore,
        entries: &[ChatOutboxEntry],
    ) -> Option<HashMap<i64, bool>> {
        let snap = cm.session_snapshot();
        if !snap.connected || snap.client_id.is_empty() || cm.rules_pending() {
            return None;
        }
        let epoch = snap.epoch;
        let held = subscriptions_from_cm(cm);
        let path = store.path.to_string_lossy();
        let mut open = HashMap::new();
        let mut ask = Vec::new();
        {
            let mut st = self
                .outbox_mu
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            for id in entries
                .iter()
                .filter(|e| e.waits() && e.scope == "channel")
                .filter_map(|e| e.target.parse::<i64>().ok())
            {
                let has_key = cm.scope_keys().current(id).is_some();
                if (has_key && held.contains(&id)) || open.contains_key(&id) {
                    continue;
                }
                let key = (path.clone().into_owned(), id);
                // A replacement manager can start again at epoch one.
                let manager = Arc::downgrade(cm);
                match st
                    .asked
                    .get(&key)
                    .filter(|s| s.epoch == epoch && s.manager.ptr_eq(&manager))
                {
                    Some(s) if s.at.elapsed() < OUTBOX_KEY_WAIT => {
                        open.insert(id, false);
                    }
                    Some(s) if s.times >= OUTBOX_KEY_ASKS => {
                        open.insert(id, true);
                    }
                    _ if ask.len() >= 4 => {
                        open.insert(id, false);
                    }
                    before => {
                        let times = before.map_or(1, |s| s.times + 1);
                        st.asked.insert(
                            key,
                            super::OutboxSubscription {
                                manager,
                                epoch,
                                at: tokio::time::Instant::now(),
                                times,
                            },
                        );
                        open.insert(id, false);
                        ask.push(id);
                    }
                }
            }
        }
        if !ask.is_empty() {
            let ask = ChannelSubscribe {
                channel_ids: ask,
                subscribe: true,
            };
            // Without the connection the next one asks again.
            let _ = cm.write_on(epoch, MSG_CHANNEL_SUBSCRIBE, &ask).await;
        }
        Some(open)
    }

    /// Lists, stages, cancels, retries, sends, or resets the outbox for `tab_id`
    /// (`ChatOutboxForTab`).
    pub async fn chat_outbox_for_tab(
        &self,
        tab_id: &str,
        request: ChatOutboxRequest,
    ) -> Result<ChatOutboxResult, String> {
        let cm = self.require_tab_cm(tab_id)?;
        let store = self.outbox_store(&cm)?;

        // Check ratchet cancelability outside outbox_mu so we never hold the
        // app-wide outbox lock while waiting on the consumer.
        let mut cancel_checked: Option<ChatOutboxEntry> = None;
        if request.action == "cancel" && !request.acknowledge_undelivered {
            let pre = {
                let st = self
                    .outbox_mu
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                store.load(&st.sending).ok()
            };
            if let Some(entries) = pre {
                for entry in entries {
                    if entry.id == request.id {
                        self.check_ratchet_outbox_cancelable(&cm, &entry).await?;
                        cancel_checked = Some(entry);
                        break;
                    }
                }
            }
        }

        let changed = matches!(
            request.action.as_str(),
            "stage" | "cancel" | "retry" | "send"
        );
        let result = self.change_outbox(&cm, &store, request, cancel_checked)?;
        if changed {
            let _ = self
                .follow_outbox_channels(&cm, &store, &result.entries)
                .await;
        }
        Ok(result)
    }

    /// The part of [`Self::chat_outbox_for_tab`] that holds the outbox lock.
    fn change_outbox(
        &self,
        cm: &ConnManager,
        store: &ChatOutboxStore,
        request: ChatOutboxRequest,
        cancel_checked: Option<ChatOutboxEntry>,
    ) -> Result<ChatOutboxResult, String> {
        let mut st = self
            .outbox_mu
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let path_prefix = format!("{}|", store.path.to_string_lossy());

        if request.action == "reset" {
            if st.sending.iter().any(|k| k.starts_with(&path_prefix)) {
                return Err("sending in progress; wait before resetting the outbox".to_owned());
            }
            let parent = store
                .path
                .parent()
                .ok_or_else(|| "local storage unavailable".to_owned())?;
            let name = store
                .path
                .file_name()
                .and_then(|n| n.to_str())
                .ok_or_else(|| "local storage unavailable".to_owned())?;
            let backup = format!("{name}.backup-{}", new_client_msg_id());
            let dir =
                Dir::open_ambient_dir(parent, ambient_authority()).map_err(|e| e.to_string())?;
            dir.rename(name, &dir, &backup).map_err(|e| e.to_string())?;
            return Ok(ChatOutboxResult {
                available: true,
                entries: Vec::new(),
            });
        }

        let mut entries = store.load(&st.sending)?;
        let index = entries.iter().position(|e| e.id == request.id);
        match request.action.as_str() {
            "list" => {
                return Ok(ChatOutboxResult {
                    available: true,
                    entries,
                });
            }
            "stage" => {
                if !valid_outbox_message(&request) {
                    return Err("invalid outbox text or destination".to_owned());
                }
                let id = if valid_operation_id(&request.id) {
                    request.id
                } else {
                    new_client_msg_id()
                };
                if st.sending.contains(&format!("{path_prefix}{id}")) {
                    return Err("sending has started; check history".to_owned());
                }
                if index.is_none() && entries.len() >= OUTBOX_REGULAR_CAP {
                    return Err("outbox limit reached (100 messages)".to_owned());
                }
                let snap = cm.session_snapshot();
                let connected = snap.connected && !snap.client_id.is_empty();
                if !connected && !request.queue_offline {
                    return Err("offline: explicitly choose Queue when online".to_owned());
                }
                let seconds = self.get_settings().chat_undo_seconds.clamp(0, 30);
                let now = now_unix_millis();
                let state = if connected { "held" } else { "queued" };
                // Not before an earlier message to the same place.
                let due_at = entries
                    .iter()
                    .filter(|e| {
                        e.waits() && e.id != id && e.goes_to(&request.scope, &request.target)
                    })
                    .map(|e| e.due_at)
                    .fold(
                        now.saturating_add(i64::from(seconds).saturating_mul(1000)),
                        i64::max,
                    );
                // An attempt with this number did not get an answer: it stays one message.
                if let Some(idx) = index {
                    let entry = &mut entries[idx];
                    if (&entry.scope, &entry.target, &entry.text)
                        != (&request.scope, &request.target, &request.text)
                    {
                        return Err("this message changed; send it as a new one".to_owned());
                    }
                    entry.state = state.to_owned();
                    entry.due_at = due_at;
                    entry.error.clear();
                    entry.released = true;
                    store.save(&entries, &self.deletion_fence)?;
                    return Ok(ChatOutboxResult {
                        available: true,
                        entries,
                    });
                }
                let ttl = if request.scope == "direct" {
                    self.dm_disappearing_ttl(cm, &request.target)
                } else {
                    0
                };
                entries.push(ChatOutboxEntry {
                    id,
                    scope: request.scope,
                    target: request.target,
                    text: request.text,
                    reply_to_id: request.reply_to_id,
                    created_at: now,
                    due_at,
                    state: state.to_owned(),
                    error: String::new(),
                    attempted: false,
                    ttl,
                    released: true,
                    ..Default::default()
                });
            }
            "cancel" | "retry" | "send" => {
                let Some(idx) = index else {
                    if request.action == "cancel" {
                        for (left, mut old) in self.outboxes_left_behind(cm, store)? {
                            // A new connection cannot confirm delivery under the old certificate.
                            if !request.acknowledge_undelivered
                                && old.iter().any(|e| {
                                    e.id == request.id && e.attempted && e.scope == "direct"
                                })
                            {
                                return Err("this message may still be delivered".to_owned());
                            }
                            let count = old.len();
                            old.retain(|e| e.id != request.id);
                            if old.len() < count {
                                left.save(&old, &self.deletion_fence)?;
                                return Ok(ChatOutboxResult {
                                    available: true,
                                    entries,
                                });
                            }
                        }
                    }
                    return Err("outbox entry no longer exists".to_owned());
                };
                let key = format!("{path_prefix}{}", request.id);
                if st.sending.contains(&key) {
                    return Err("sending has started; check history".to_owned());
                }
                if request.action == "cancel" {
                    let e = &entries[idx];
                    if e.attempted
                        && !request.acknowledge_undelivered
                        && cancel_checked
                            .as_ref()
                            .is_none_or(|c| c.state != e.state || !c.attempted)
                    {
                        return Err("this message changed while checking; try again".to_owned());
                    }
                    entries.remove(idx);
                } else {
                    entries[idx].state = "queued".to_owned();
                    entries[idx].due_at = now_unix_millis();
                    entries[idx].error.clear();
                    entries[idx].released = true;
                    // The user may write in the channel again by now.
                    let path = store.path.to_string_lossy();
                    st.asked.retain(|(of, _), _| *of != path);
                }
            }
            _ => return Err("invalid outbox action".to_owned()),
        }
        store.save(&entries, &self.deletion_fence)?;
        Ok(ChatOutboxResult {
            available: true,
            entries,
        })
    }

    /// Sends the next due entry of `cm`'s outbox (`pumpChatOutbox`).
    pub async fn pump_chat_outbox_for_cm(&self, cm: &Arc<ConnManager>) -> Option<OutboxNotice> {
        let snap = cm.session_snapshot();
        if !snap.connected || snap.client_id.is_empty() || cm.rules_pending() {
            return None;
        }
        let store = self.outbox_store(cm).ok()?;
        let waiting = {
            let st = self
                .outbox_mu
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let path = store.path.to_string_lossy();
            let until = st.paused.get(path.as_ref());
            if until.is_some_and(|until| tokio::time::Instant::now() < *until) {
                return None;
            }
            store.load(&st.sending).ok()?
        };
        if !waiting.iter().any(ChatOutboxEntry::waits) {
            return None;
        }
        let ratchet_on = self.is_ratchet_configured(cm);
        let ratchet_ready = !ratchet_on || self.is_ratchet_ready(cm).await;
        let ratchet_waiting = ratchet_on && !ratchet_ready;
        let blocked_reason = if ratchet_waiting {
            self.ratchet_blocked_reason(cm).await
        } else {
            String::new()
        };
        let channels = self.follow_outbox_channels(cm, &store, &waiting).await?;

        let claim = {
            let mut st = self
                .outbox_mu
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let mut entries = store.load(&st.sending).ok()?;
            // Subscription results cover only the snapshot we checked.
            if entries != waiting || cm.current_epoch() != snap.epoch {
                return None;
            }
            let prefix = format!("{}|", store.path.to_string_lossy());
            if entries
                .iter()
                .any(|e| st.sending.contains(&format!("{prefix}{}", e.id)))
            {
                return None;
            }
            let now = now_unix_millis();
            let limit = OUTBOX_HELD_LIMIT.as_millis() as i64;
            let mut changed = false;
            let mut given_up = Vec::new();
            let undo = i64::from(self.get_settings().chat_undo_seconds.clamp(0, 30)) * 1000;
            let mut chosen = None;
            for (i, e) in entries.iter_mut().enumerate().filter(|(_, e)| e.waits()) {
                // The clock was ahead when this was written.
                if e.due_at > now.saturating_add(OUTBOX_MAX_UNDO) {
                    e.due_at = now.saturating_add(undo);
                    changed = true;
                }
                let channel = e.target.parse::<i64>().ok();
                let channel = channel.filter(|_| e.scope == "channel");
                let slow = channel.is_some()
                    && st
                        .paused
                        .get(&format!("{prefix}{}", e.target))
                        .is_some_and(|until| tokio::time::Instant::now() < *until);
                let channel = channel.and_then(|id| channels.get(&id));
                let gives_up = if e.state == "held" && now.saturating_sub(e.due_at) > limit {
                    e.released = false;
                    Some("It was held back for hours. Send it if it is still right.")
                } else if e.scope == "direct" && self.is_blocked(&e.target) {
                    e.state = "refused".to_owned();
                    Some("You have blocked this person.")
                } else if channel == Some(&true) {
                    e.state = "refused".to_owned();
                    Some("This channel no longer exists, or you may not write in it.")
                } else {
                    None
                };
                let reason = if let Some(reason) = gives_up {
                    given_up.push(OutboxGivenUp {
                        scope: e.scope.clone(),
                        target: e.target.clone(),
                        reason: reason.to_owned(),
                    });
                    reason
                } else if channel == Some(&false)
                    || (e.scope == "global" && cm.scope_keys().current(0).is_none())
                {
                    "Waiting for the key of this chat."
                } else if slow {
                    OUTBOX_SLOW_MODE
                } else if ratchet_waiting && e.scope == "direct" {
                    blocked_reason.as_str()
                } else {
                    if e.due_at <= now
                        && chosen.is_none()
                        && !waiting[..i]
                            .iter()
                            .any(|older| older.waits() && older.goes_to(&e.scope, &e.target))
                    {
                        chosen = Some(i);
                    }
                    continue;
                };
                if gives_up.is_some() || (!reason.is_empty() && e.error != reason) {
                    e.error = reason.to_owned();
                    changed = true;
                }
            }
            if changed && let Err(err) = store.save(&entries, &self.deletion_fence) {
                return Some(OutboxNotice::NotSaved(err));
            }
            if !given_up.is_empty() {
                return Some(OutboxNotice::GivenUp(given_up));
            }
            let idx = chosen?;
            let entry = entries[idx].clone();
            let key = format!("{prefix}{}", entry.id);
            entries[idx].state = "sending".to_owned();
            entries[idx].error.clear();
            entries[idx].attempted = true;
            if let Err(err) = store.save(&entries, &self.deletion_fence) {
                return Some(OutboxNotice::NotSaved(err));
            }
            st.sending.insert(key.clone());
            (entry, key)
        };

        struct SendingGuard<'a> {
            outbox_mu: &'a Mutex<OutboxRuntimeState>,
            key: Option<String>,
        }
        impl Drop for SendingGuard<'_> {
            fn drop(&mut self) {
                if let Some(key) = self.key.take() {
                    let mut st = self
                        .outbox_mu
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner);
                    st.sending.remove(&key);
                }
            }
        }

        let (entry, key) = claim;
        let mut guard = SendingGuard {
            outbox_mu: &self.outbox_mu,
            key: Some(key.clone()),
        };
        let failure = match self.send_outbox_entry(cm, &store, &entry).await {
            // An earlier attempt without an answer may still have arrived.
            Err(OutboxFailure::Refused(msg)) if entry.attempted => Err(OutboxFailure::Unsure(msg)),
            result => result,
        };

        let mut notice = None;
        let mut st = self
            .outbox_mu
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mut entries = match store.load(&st.sending) {
            Ok(entries) => entries,
            Err(err) => {
                return Some(match failure {
                    Ok(()) => OutboxNotice::SentNotSaved(err),
                    Err(OutboxFailure::Unsure(msg)) => OutboxNotice::Unsure(msg),
                    Err(OutboxFailure::Refused(msg)) => OutboxNotice::Refused(msg),
                    _ => OutboxNotice::NotSaved(err),
                });
            }
        };
        if let Some(pos) = entries.iter().position(|e| e.id == entry.id) {
            let sent = failure.is_ok();
            match failure {
                Ok(()) => {
                    entries.remove(pos);
                }
                Err(OutboxFailure::SlowMode(wait)) => {
                    entries[pos].state.clone_from(&entry.state);
                    entries[pos].error = OUTBOX_SLOW_MODE.to_owned();
                    entries[pos].attempted = entry.attempted;
                    let channel = format!("{}|{}", store.path.to_string_lossy(), entry.target);
                    st.paused
                        .insert(channel, tokio::time::Instant::now() + wait);
                }
                Err(OutboxFailure::TooEarly) => {
                    entries[pos].state.clone_from(&entry.state);
                    entries[pos].error =
                        "Too many messages at once. It is sent in a moment.".into();
                    entries[pos].attempted = entry.attempted;
                    let path = store.path.to_string_lossy().into_owned();
                    let until = tokio::time::Instant::now() + OUTBOX_RATE_PAUSE;
                    st.paused.insert(path, until);
                }
                Err(OutboxFailure::StayQueued) => {
                    entries[pos].state.clone_from(&entry.state);
                    entries[pos].error.clear();
                    entries[pos].attempted = entry.attempted;
                }
                Err(OutboxFailure::Refused(msg)) => {
                    entries[pos].state = "refused".to_owned();
                    entries[pos].error.clone_from(&msg);
                    entries[pos].attempted = false;
                    notice = Some(OutboxNotice::Refused(msg));
                }
                Err(OutboxFailure::Unsure(msg)) => {
                    entries[pos].state = "uncertain".to_owned();
                    entries[pos].error.clone_from(&msg);
                    notice = Some(OutboxNotice::Unsure(msg));
                }
            }
            if let Err(err) = store.save(&entries, &self.deletion_fence) {
                notice = Some(match notice {
                    _ if sent => OutboxNotice::SentNotSaved(err),
                    Some(unsure @ OutboxNotice::Unsure(_)) => unsure,
                    _ => OutboxNotice::NotSaved(err),
                });
            }
        }
        st.sending.remove(&key);
        guard.key = None;
        notice
    }

    async fn send_outbox_entry(
        &self,
        cm: &Arc<ConnManager>,
        store: &ChatOutboxStore,
        entry: &ChatOutboxEntry,
    ) -> Result<(), OutboxFailure> {
        let epoch = cm.session_snapshot().epoch;
        // Nothing left before this, so the message waits for the next connection.
        let still_same = || {
            cm.session_snapshot().connected
                && cm.is_epoch_active(epoch)
                && self.outbox_store(cm).is_ok_and(|now| {
                    now.path == store.path && now.identity_key == store.identity_key
                })
        };
        if !still_same() {
            return Err(OutboxFailure::StayQueued);
        }
        if entry.scope == "direct" && self.is_ratchet_configured(cm) {
            let (id, to) = (&entry.id, &entry.target);
            return self
                .send_ratchet_direct(cm, Some(epoch), id, to, &entry.text, entry.ttl)
                .await
                .map_err(|(msg, uncertain)| match msg {
                    msg if msg == OUTBOX_STAY_QUEUED => OutboxFailure::StayQueued,
                    msg if uncertain => OutboxFailure::Unsure(msg),
                    msg => OutboxFailure::Refused(msg),
                });
        }

        let mut msg = self
            .encrypt_chat_for_send(cm, &entry.scope, &entry.target, &entry.text)
            .await
            .map_err(|err| {
                // The key was still looked up: nothing left.
                if still_same() {
                    OutboxFailure::Refused(err)
                } else {
                    OutboxFailure::StayQueued
                }
            })?;
        if entry.scope != "direct" {
            msg.reply_to_id = entry.reply_to_id;
        }
        // A retry has the same number, so the server stores the message once.
        if valid_operation_id(&entry.id) {
            msg.client_msg_id.clone_from(&entry.id);
        }
        if !still_same() {
            return Err(OutboxFailure::StayQueued);
        }
        self.send_chat_with_key_retry_on(cm, epoch, msg, &entry.text)
            .await
            .map_err(|(msg, refused)| {
                if refused && msg.contains(CHAT_RATE_LIMIT_MESSAGE) {
                    OutboxFailure::TooEarly
                } else if let Some(wait) = slow_mode_wait(&msg).filter(|_| refused) {
                    OutboxFailure::SlowMode(wait)
                } else if refused {
                    OutboxFailure::Refused(format!("Refused: {msg}"))
                } else {
                    OutboxFailure::Unsure(msg)
                }
            })
    }

    /// Persists a tracked composer send in `"sending"` state and registers it in
    /// `outbox_mu.sending` BEFORE awaiting the ratchet hook so dropping the
    /// future mid-flight surfaces an `"uncertain"` entry for recovery.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn begin_outbox_operation<'a>(
        &'a self,
        cm: &ConnManager,
        store: &ChatOutboxStore,
        scope: &str,
        target: &str,
        text: &str,
        operation_id: &str,
        ttl: i64,
    ) -> Result<OutboxSendGuard<'a>, OutboxBeginError> {
        let current = self
            .outbox_store(cm)
            .map_err(|_| OutboxBeginError::Storage)?;
        if current.path != store.path {
            return Err(OutboxBeginError::Storage);
        }
        let mut st = self
            .outbox_mu
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let key = format!("{}|{operation_id}", store.path.to_string_lossy());
        if st.sending.contains(&key) {
            return Err(OutboxBeginError::AlreadySending);
        }
        let mut entries = store
            .load(&st.sending)
            .map_err(|_| OutboxBeginError::Storage)?;
        let now = now_unix_millis();
        let previous = if let Some(existing) = entries.iter_mut().find(|e| e.id == operation_id) {
            let prev = (
                existing.state.clone(),
                existing.error.clone(),
                existing.attempted,
            );
            existing.state = "sending".to_owned();
            existing.error.clear();
            existing.attempted = true;
            Some(prev)
        } else {
            if entries.len() >= OUTBOX_UNCERTAIN_CAP {
                return Err(OutboxBeginError::Storage);
            }
            entries.push(ChatOutboxEntry {
                id: operation_id.to_owned(),
                scope: scope.to_owned(),
                target: target.to_owned(),
                text: text.to_owned(),
                reply_to_id: 0,
                created_at: now,
                due_at: now,
                state: "sending".to_owned(),
                error: String::new(),
                attempted: true,
                ttl,
                ..Default::default()
            });
            None
        };
        store
            .save(&entries, &self.deletion_fence)
            .map_err(|_| OutboxBeginError::Storage)?;
        st.sending.insert(key.clone());
        Ok(OutboxSendGuard {
            outbox_mu: &self.outbox_mu,
            key: Some(key),
            previous,
        })
    }

    /// Restores a pre-existing outbox entry's `(state, error, attempted)` when
    /// a retried send fails definitively before committing (`uncertain == false`).
    pub(crate) fn restore_outbox_operation(
        &self,
        store: &ChatOutboxStore,
        operation_id: &str,
        previous: (String, String, bool),
    ) {
        let st = self
            .outbox_mu
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let key = format!("{}|{operation_id}", store.path.to_string_lossy());
        if st.sending.contains(&key) {
            return;
        }
        let Ok(mut entries) = store.load(&st.sending) else {
            return;
        };
        if let Some(existing) = entries.iter_mut().find(|e| e.id == operation_id) {
            existing.state = previous.0;
            existing.error = previous.1;
            existing.attempted = previous.2;
            let _ = store.save(&entries, &self.deletion_fence);
        }
    }

    /// Records an uncertain composer send under `operation_id` (`keepOutboxOperation`).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn keep_outbox_operation(
        &self,
        cm: &ConnManager,
        store: &ChatOutboxStore,
        scope: &str,
        target: &str,
        text: &str,
        operation_id: &str,
        reason: &str,
        ttl: i64,
    ) -> Result<(), String> {
        let current = self.outbox_store(cm)?;
        if current.path != store.path {
            return Err("connection or identity changed during the send".to_owned());
        }
        let st = self
            .outbox_mu
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mut entries = store.load(&st.sending)?;
        let now = now_unix_millis();
        if let Some(existing) = entries.iter_mut().find(|e| e.id == operation_id) {
            existing.state = "uncertain".to_owned();
            existing.error = reason.to_owned();
            existing.attempted = true;
            return store.save(&entries, &self.deletion_fence);
        }
        if entries.len() >= OUTBOX_UNCERTAIN_CAP {
            return Err("outbox full".to_owned());
        }
        entries.push(ChatOutboxEntry {
            id: operation_id.to_owned(),
            scope: scope.to_owned(),
            target: target.to_owned(),
            text: text.to_owned(),
            reply_to_id: 0,
            created_at: now,
            due_at: now,
            state: "uncertain".to_owned(),
            error: reason.to_owned(),
            attempted: true,
            ttl,
            ..Default::default()
        });
        store.save(&entries, &self.deletion_fence)
    }

    /// Removes `operation_id` from `store` after a successful retry (`forgetOutboxOperation`).
    pub(crate) fn forget_outbox_operation(&self, store: &ChatOutboxStore, operation_id: &str) {
        let st = self
            .outbox_mu
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let key = format!("{}|{operation_id}", store.path.to_string_lossy());
        if st.sending.contains(&key) {
            return;
        }
        let Ok(mut entries) = store.load(&st.sending) else {
            return;
        };
        if let Some(pos) = entries.iter().position(|e| e.id == operation_id) {
            entries.remove(pos);
            let _ = store.save(&entries, &self.deletion_fence);
        }
    }

    // --- Chat Tab Layout (`client/chat_tab_layout.go`) ---

    fn chat_tab_layout_store(
        &self,
        owner: &DmHistoryContext,
    ) -> Result<ChatTabLayoutStore, String> {
        let cm = self.require_tab_cm(&owner.tab_id)?;
        let (history, _) = self.dm_guard.capture(self, &owner.tab_id, Some(owner))?;
        let identity = self.resolve_identity(&owner.tab_id)?;
        if self.deletion_fence.is_deleted(&identity.public_key) {
            return Err(ERR_IDENTITY_DELETED.to_owned());
        }
        let snap = cm.session_snapshot();
        let ready = snap.connected && (!snap.tls_used || !snap.fingerprint.is_empty());
        if !ready || snap.addr.is_empty() {
            return Err("chat tab layout requires a connected server".to_owned());
        }
        let canonical = canonical_server_destination(&snap.addr)
            .map_err(|e| format!("chat tab layout server: {e}"))?;
        // Revalidate owner and active tab manager after snapshotting connection metadata.
        let _ = self.dm_guard.capture(self, &owner.tab_id, Some(owner))?;
        let current = self
            .require_tab_cm(&owner.tab_id)
            .map_err(|_| ERR_DM_HISTORY_CONTEXT_CHANGED.to_owned())?;
        if !Arc::ptr_eq(&current, &cm) {
            return Err(ERR_DM_HISTORY_CONTEXT_CHANGED.to_owned());
        }
        let pub_key = identity.x25519_public()?;
        let hist_key = crate::e2ee::dm_history_key(&identity)?;
        let scope = local_server_scope(pub_key, &canonical, &snap.fingerprint);
        let name = chat_tab_layout_name(pub_key, &canonical, &snap.fingerprint);
        let key_input = format!("{CHAT_TAB_LAYOUT_LABEL}|key|{scope}");
        let key = Zeroizing::new(hmac_sha256(&*hist_key, key_input.as_bytes()));
        let base = history
            .dir()
            .parent()
            .ok_or_else(|| "local storage unavailable".to_owned())?;
        Ok(ChatTabLayoutStore {
            path: base
                .join("chat-tab-layout")
                .join(format!("{}.sealed", hex::encode(name))),
            key,
            identity_key: identity.public_key.clone(),
        })
    }

    /// Reads the sealed chat tab layout for `owner` (`ChatTabLayoutForContext`).
    pub fn chat_tab_layout_for_context(
        &self,
        owner: &DmHistoryContext,
    ) -> Result<ChatTabLayout, String> {
        let store = self.chat_tab_layout_store(owner)?;
        let _guard = self
            .chat_tab_layout_mu
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        store.load()
    }

    /// Validates and persists the sealed chat tab layout for `owner`
    /// (`SaveChatTabLayoutForContext`). Refuses to overwrite a damaged or
    /// foreign ciphertext file.
    pub fn save_chat_tab_layout_for_context(
        &self,
        owner: &DmHistoryContext,
        layout: &ChatTabLayout,
    ) -> Result<(), String> {
        if !layout.valid() {
            return Err("invalid chat tab layout".to_owned());
        }
        let layout = layout.canonicalized();
        let store = self.chat_tab_layout_store(owner)?;
        let _guard = self
            .chat_tab_layout_mu
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let _ = store.load()?;
        let raw = serde_json::to_vec(&layout).map_err(|e| e.to_string())?;
        if raw.len() > CHAT_TAB_LAYOUT_MAX_BYTES {
            return Err("chat tab layout exceeds size limit".to_owned());
        }
        let sealed = seal_file(&raw, &store.key)?;
        if self.deletion_fence.is_deleted(&store.identity_key) {
            return Err(ERR_IDENTITY_DELETED.to_owned());
        }
        if let Some(parent) = store.path.parent() {
            create_dir_all_mode(parent, 0o700).map_err(|e| e.to_string())?;
        }
        write_private_file_atomic(&store.path, &sealed).map_err(|e| e.to_string())
    }

    // --- Saved Message References (`client/message_tools.go`) ---

    /// Lists, saves, removes, or moves saved message references for `tab_id`
    /// (`SavedMessagesForTab`).
    pub fn saved_messages_for_tab(
        &self,
        tab_id: &str,
        mut request: SavedMessageRequest,
    ) -> Result<SavedMessageResult, String> {
        if !matches!(request.action.as_str(), "list" | "save" | "remove" | "move") {
            return Err("invalid saved message action".to_owned());
        }
        request.reference.collection = request.reference.collection.trim().to_owned();
        if request.action != "list" && !request.reference.valid() {
            return Err("invalid saved message reference".to_owned());
        }
        let cm = self.require_tab_cm(tab_id)?;
        let base = self
            .settings_file_path()
            .map_err(|_| "local storage unavailable".to_owned())?;
        let parent = base
            .parent()
            .ok_or_else(|| "local storage unavailable".to_owned())?;
        let identity = cm.identity()?;
        let mut pub_key = identity.x25519_public()?;
        if request.reference.kind == "dm" && request.action != "list" {
            let Some(ref dm_owner) = request.dm_owner else {
                return Err(ERR_DM_HISTORY_CONTEXT_CHANGED.to_owned());
            };
            if dm_owner.tab_id != tab_id {
                return Err(ERR_DM_HISTORY_CONTEXT_CHANGED.to_owned());
            }
            let _ = self
                .dm_guard
                .capture(self, &dm_owner.tab_id, Some(dm_owner))?;
            let dm_id = self.resolve_identity(&dm_owner.tab_id)?;
            pub_key = dm_id.x25519_public()?;
        }
        let snap = cm.session_snapshot();
        if !snap.connected || snap.addr.is_empty() || (snap.tls_used && snap.fingerprint.is_empty())
        {
            return Err("server identity unavailable".to_owned());
        }
        let canonical = canonical_server_destination(&snap.addr)?;
        let owner = local_server_owner(pub_key, &canonical, &snap.fingerprint);
        let dir = parent.join("saved-messages");
        let path = dir.join(format!("{}.json", hex::encode(owner)));

        let _guard = self
            .saved_messages_mu
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mut references: Vec<SavedMessageReference> =
            match read_bounded_in_dir(&path, MAX_SAVED_MESSAGES_BYTES)? {
                Some(raw) => {
                    if raw.len() > MAX_SAVED_MESSAGES_BYTES {
                        return Err("invalid saved messages file".to_owned());
                    }
                    // The Go client wrote an empty list as `null`.
                    serde_json::from_slice::<Option<_>>(&raw)
                        .map_err(|_| "invalid saved messages file".to_owned())?
                        .unwrap_or_default()
                }
                None => Vec::new(),
            };
        if references.len() > MAX_SAVED_MESSAGE_REFERENCES {
            return Err("saved messages limit exceeded".to_owned());
        }
        if request.action == "list" {
            return Ok(SavedMessageResult { references });
        }
        let index = references.iter().position(|r| r.same(&request.reference));
        match request.action.as_str() {
            "remove" => {
                if let Some(i) = index {
                    references.remove(i);
                }
            }
            "move" => {
                let Some(i) = index else {
                    return Err("saved message no longer exists".to_owned());
                };
                references[i].collection = request.reference.collection;
            }
            "save" => {
                if index.is_some() {
                    return Ok(SavedMessageResult { references });
                }
                if references.len() >= MAX_SAVED_MESSAGE_REFERENCES {
                    return Err("saved messages limit reached (1000)".to_owned());
                }
                let mut r = request.reference;
                r.saved_at = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map_or(0, |d| d.as_secs() as i64);
                references.insert(0, r);
            }
            _ => unreachable!(),
        }
        let raw = serde_json::to_vec(&references).map_err(|e| e.to_string())?;
        if raw.len() > MAX_SAVED_MESSAGES_BYTES {
            return Err("saved messages size limit exceeded".to_owned());
        }
        create_dir_all_mode(&dir, 0o700).map_err(|e| e.to_string())?;
        if self.deletion_fence.is_deleted(&identity.public_key) {
            return Err(ERR_IDENTITY_DELETED.to_owned());
        }
        write_private_file_atomic(&path, &raw).map_err(|e| e.to_string())?;
        Ok(SavedMessageResult { references })
    }

    // --- Bounded History Search Page (`client/message_tools.go`) ---

    /// Scans one bounded history page (channel or discussion thread) on `tab_id`
    /// (`HistorySearchPageForTab`).
    pub async fn history_search_page_for_tab(
        &self,
        tab_id: &str,
        filter: HistorySearchFilter,
    ) -> Result<HistorySearchPage, String> {
        if filter.channel_id < 0
            || filter.thread_id < 0
            || filter.before_id < 0
            || filter.after < 0
            || filter.before < 0
            || filter.query.len() > 1024
            || filter.sender.len() > 256
            || (filter.after > 0 && filter.before > 0 && filter.after > filter.before)
        {
            return Err("invalid history search filter".to_owned());
        }
        let cm = self.require_tab_cm(tab_id)?;
        let (entries, mut complete) = if filter.thread_id > 0 {
            if filter.channel_id <= 0 {
                return Err("thread requires a channel".to_owned());
            }
            let req = DiscussionRequest {
                action: "history".to_owned(),
                channel_id: filter.channel_id,
                thread_id: filter.thread_id,
                before_id: filter.before_id,
                ..Default::default()
            };
            let frame = cm
                .request(
                    MSG_DISCUSSION_REQUEST,
                    MSG_DISCUSSION_RESULT,
                    &req,
                    Duration::from_secs(10),
                )
                .await
                .map_err(|e| e.to_string())?;
            let mut page = decode::<DiscussionResult>(Some(&frame)).map_err(|e| e.to_string())?;
            if page.action != req.action
                || page.channel_id != req.channel_id
                || page.thread_id != req.thread_id
                || page.messages.len() > 50
            {
                return Err("invalid discussion history response".to_owned());
            }
            let refused = install_page_keys(&cm, filter.channel_id, &page.keys, &page.refused);
            for msg in &mut page.messages {
                open_chat_entry(&cm, filter.channel_id, msg, &refused);
            }
            let has_more = page.has_more;
            (page.messages, !has_more)
        } else {
            let page =
                chat_history_with(&cm, filter.channel_id, filter.before_id, CHAT_SEARCH_PAGE)
                    .await?;
            let done = (page.messages.len() as i64) < CHAT_SEARCH_PAGE;
            (page.messages, done)
        };

        let query = filter.query.trim().to_lowercase();
        let sender = filter.sender.trim().to_lowercase();
        let mut result = HistorySearchPage {
            messages: Vec::new(),
            scanned: 0,
            undecryptable: 0,
            complete,
            next_before_id: 0,
        };
        let is_empty = entries.is_empty();
        for entry in entries {
            if entry.id <= 0 || (filter.before_id > 0 && entry.id >= filter.before_id) {
                return Err("history cursor did not advance".to_owned());
            }
            if result.next_before_id == 0 || entry.id < result.next_before_id {
                result.next_before_id = entry.id;
            }
            result.scanned += 1;
            if entry.deleted {
                continue;
            }
            if !entry.enc_verified {
                result.undecryptable += 1;
                continue;
            }
            if !query.is_empty() && !entry.body.to_lowercase().contains(&query) {
                continue;
            }
            if !sender.is_empty()
                && !entry.from_nickname.to_lowercase().contains(&sender)
                && entry.from_unique_id.to_lowercase() != sender
            {
                continue;
            }
            if (filter.after > 0 && entry.sent_at < filter.after)
                || (filter.before > 0 && entry.sent_at > filter.before)
            {
                continue;
            }
            if filter.has_attachment && !entry.body.contains("[file:") {
                continue;
            }
            result.messages.push(entry);
        }
        if is_empty {
            complete = true;
        }
        result.complete = complete;
        Ok(result)
    }
}

fn now_unix_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_millis()).ok())
        .unwrap_or(0)
}
