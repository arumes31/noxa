//! Extended chat pipeline & features: moderation (slow mode, decrypt, length,
//! word/link filters, anti-spam, mentions, storage, relay), history windows,
//! edit/delete, pins, reactions, typing indicators, DM receipts, chat filter
//! management, custom emoji CRUD, chat key bundle requests, and sealed server
//! settings (port of `chatx.go` and `chat_filter_management.go`).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::net::IpAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use noxa_authorization::{Capability, Error as AuthzError, RoleEvaluator};
use noxa_netproto::{
    AssetMutationSaved, CHAT_STORED, ChatBroadcast, ChatDelete, ChatDelivered, ChatEdit,
    ChatFilterResponse, ChatFilterSet, ChatHistory, ChatHistoryEntry, ChatHistoryResponse,
    ChatKeyBundle, ChatKeyRequest, ChatMutationSaved, ChatPin, ChatPinEntry, ChatPins,
    ChatPinsResponse, ChatReact, ChatRead, ChatSend, EmojiData, EmojiDelete, EmojiEntry, EmojiGet,
    EmojiListResponse, EmojiRename, EmojiUpload, Error as WireError, Frame,
    MAX_CHAT_FILTER_LIST_BYTES, MSG_ASSET_MUTATION_SAVED, MSG_CHAT_DELETE, MSG_CHAT_EDIT,
    MSG_CHAT_FILTER_RESPONSE, MSG_CHAT_HISTORY_RESPONSE, MSG_CHAT_KEY_BUNDLE,
    MSG_CHAT_MUTATION_SAVED, MSG_CHAT_PIN, MSG_CHAT_PINS_RESPONSE, MSG_CHAT_REACT, MSG_EMOJI_DATA,
    MSG_EMOJI_DELETE, MSG_EMOJI_LIST_RESPONSE, MSG_EMOJI_RENAME, MSG_EMOJI_UPLOAD, MSG_ERROR,
    MessageType, POLL_PREFIX, READ_SCOPE_DM, ReadMarker, Typing, decode, decode_poll,
};
use noxa_state::Client as StateClient;
use noxa_store::ChatMessage;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use url::Url;

use crate::chat_handlers::{
    ERR_PLAINTEXT_CHAT, MAX_CHAT_BYTES, MAX_CLIENT_MSG_ID_BYTES, MAX_UNIQUE_ID_BYTES,
    wire_event_envelope,
};
use crate::chat_keys::{ChatKeyError, MAX_KEYS_PER_RESPONSE};
use crate::content_ext::ChatContentExtension;
use crate::content_store::{ContentStoreError, decode_asset_image_bounded};
use crate::hub::{
    Client, DispatchError, ERR_CODE_CONFLICT, ERR_CODE_MALFORMED, ERR_CODE_NOT_FOUND,
    ERR_CODE_PERMISSION_DENIED, ERR_CODE_UNAVAILABLE, EVENT_ANNOUNCEMENT, EVENT_CHAT,
    GLOBAL_CHAT_SCOPE, TcpServer, event_envelope,
};
use crate::shield::audit_with_detail;
use crate::sync_utils::ContextMutex;

// --- Broadcast event types (chatx.go) ---

pub const EVENT_CHAT_EDITED: &str = "chat_edited";
pub const EVENT_CHAT_DELETED: &str = "chat_deleted";
pub const EVENT_CHAT_PINNED: &str = "chat_pinned";
pub const EVENT_CHAT_UNPINNED: &str = "chat_unpinned";
pub const EVENT_CHAT_REACTION: &str = "chat_reaction";
pub const EVENT_TYPING: &str = "typing";
pub const EVENT_DM_DELIVERED: &str = "dm_delivered";
pub const EVENT_DM_READ: &str = "dm_read";
pub const EVENT_EMOJI_ADDED: &str = "emoji_added";
pub const EVENT_EMOJI_REMOVED: &str = "emoji_removed";
pub const EVENT_EMOJI_RENAMED: &str = "emoji_renamed";

/// Server settings row key storing runtime word/link moderation lists.
pub const CHAT_FILTERS_KEY: &str = "chat_filters";

const TRACKER_SOFT_LIMIT: usize = 10_000;
const TRACKER_HARD_LIMIT: usize = 50_000;
const TYPING_TRACKER_MAX_KEYS: usize = 50_000;
/// Caps slow-mode window so `Instant::checked_add` can never overflow/panic.
const MAX_SLOW_MODE_SECONDS: u64 = 86_400;

// --- Trackers: Anti-Spam, Slow Mode, Typing ---

#[derive(Clone, Debug)]
struct SpamEntry {
    sum: [u8; 32],
    at: Instant,
    client_msg_id: String,
}

/// Rejects the 3rd identical moderated message within 30 seconds (`spamTracker`).
/// Retains only SHA-256 digests so no message plaintext sits in server RAM.
pub struct SpamTracker {
    inner: Mutex<SpamTrackerInner>,
}

struct SpamTrackerInner {
    recent: HashMap<String, Vec<SpamEntry>>,
    last_cleanup: Instant,
}

impl Default for SpamTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl SpamTracker {
    #[must_use]
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(SpamTrackerInner {
                recent: HashMap::new(),
                last_cleanup: Instant::now(),
            }),
        }
    }

    /// Records `sum` for `uid` and returns `true` if this is the 3rd identical
    /// message within 30 seconds. Retries carrying the same non-empty
    /// `client_msg_id` are exempt.
    pub fn record(&self, uid: &str, sum: [u8; 32], client_msg_id: &str, now: Instant) -> bool {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let window = Duration::from_secs(30);
        if inner.recent.len() > TRACKER_SOFT_LIMIT
            && now.saturating_duration_since(inner.last_cleanup) >= Duration::from_secs(10)
        {
            inner.recent.retain(|_, entries| {
                entries
                    .last()
                    .is_some_and(|e| now.saturating_duration_since(e.at) <= window)
            });
            inner.last_cleanup = now;
        }
        if !inner.recent.contains_key(uid) && inner.recent.len() >= TRACKER_HARD_LIMIT {
            inner.recent.retain(|_, entries| {
                entries
                    .last()
                    .is_some_and(|e| now.saturating_duration_since(e.at) <= window)
            });
            inner.last_cleanup = now;
            if inner.recent.len() >= TRACKER_HARD_LIMIT
                && let Some(oldest_uid) = inner
                    .recent
                    .iter()
                    .min_by_key(|(_, entries)| entries.last().map(|e| e.at).unwrap_or(now))
                    .map(|(k, _)| k.clone())
            {
                inner.recent.remove(&oldest_uid);
            }
        }
        let entries = inner.recent.entry(uid.to_string()).or_default();
        entries.retain(|e| now.saturating_duration_since(e.at) <= window);
        let mut same = 0usize;
        for e in entries.iter() {
            if !client_msg_id.is_empty() && e.client_msg_id == client_msg_id {
                return false;
            }
            if e.sum == sum {
                same += 1;
            }
        }
        // Reject BEFORE recording so retrying a rejected spam message with the
        // same client_msg_id cannot bypass the filter.
        if same >= 2 {
            return true;
        }
        entries.push(SpamEntry {
            sum,
            at: now,
            client_msg_id: client_msg_id.to_string(),
        });
        false
    }
}

/// SHA-256 body digest for [`SpamTracker`].
#[must_use]
pub fn body_digest(body: &str) -> [u8; 32] {
    Sha256::digest(body.as_bytes()).into()
}

#[derive(Clone, Debug)]
struct SlowSend {
    at: Instant,
    until: Instant,
    client_msg_id: String,
    pending: bool,
}

/// Token returned by [`SlowTracker::reserve`]; callers must finish it with
/// `stored = true` once stored, or `stored = false` (or drop) to restore prior state.
pub struct SlowReservation<'a> {
    tracker: &'a SlowTracker,
    uid: String,
    channel_id: i64,
    seconds: u64,
    client_msg_id: String,
    prev: Option<SlowSend>,
    finished: bool,
}

impl SlowReservation<'_> {
    pub fn finish(mut self, stored: bool) {
        self.complete(stored);
        self.finished = true;
    }

    fn complete(&self, stored: bool) {
        complete_slow_reservation(
            self.tracker,
            &self.uid,
            self.channel_id,
            self.seconds,
            &self.client_msg_id,
            self.prev.as_ref(),
            stored,
        );
    }
}

impl Drop for SlowReservation<'_> {
    fn drop(&mut self) {
        if !self.finished {
            self.complete(false);
        }
    }
}

/// Owned variant of [`SlowReservation`] holding an `Arc<SlowTracker>` so
/// reservations can cross closure/transaction boundaries (e.g. webhooks).
pub struct OwnedSlowReservation {
    tracker: Arc<SlowTracker>,
    uid: String,
    channel_id: i64,
    seconds: u64,
    client_msg_id: String,
    prev: Option<SlowSend>,
    finished: bool,
}

impl OwnedSlowReservation {
    pub fn finish(mut self, stored: bool) {
        complete_slow_reservation(
            &self.tracker,
            &self.uid,
            self.channel_id,
            self.seconds,
            &self.client_msg_id,
            self.prev.as_ref(),
            stored,
        );
        self.finished = true;
    }
}

impl Drop for OwnedSlowReservation {
    fn drop(&mut self) {
        if !self.finished {
            complete_slow_reservation(
                &self.tracker,
                &self.uid,
                self.channel_id,
                self.seconds,
                &self.client_msg_id,
                self.prev.as_ref(),
                false,
            );
        }
    }
}

fn complete_slow_reservation(
    tracker: &SlowTracker,
    uid: &str,
    channel_id: i64,
    seconds: u64,
    client_msg_id: &str,
    prev: Option<&SlowSend>,
    stored: bool,
) {
    let mut inner = tracker.inner.lock().unwrap_or_else(|e| e.into_inner());
    let now = Instant::now();
    let window = Duration::from_secs(seconds.min(MAX_SLOW_MODE_SECONDS));
    let until = now.checked_add(window).unwrap_or(now);
    let sends = inner.sends_mut(uid, now);
    if stored {
        sends.insert(
            channel_id,
            SlowSend {
                at: now,
                until,
                client_msg_id: client_msg_id.to_string(),
                pending: false,
            },
        );
    } else if let Some(prev) = prev.cloned() {
        sends.insert(channel_id, prev);
    } else {
        sends.remove(&channel_id);
    }
}

/// Per-user, per-channel slow-mode reservation tracker (`slowTracker`).
pub struct SlowTracker {
    inner: Mutex<SlowTrackerInner>,
}

struct SlowTrackerInner {
    last: HashMap<String, HashMap<i64, SlowSend>>,
    last_cleanup: Instant,
}

impl SlowTrackerInner {
    fn sends_mut(&mut self, uid: &str, now: Instant) -> &mut HashMap<i64, SlowSend> {
        if self.last.len() > TRACKER_SOFT_LIMIT
            && now.saturating_duration_since(self.last_cleanup) >= Duration::from_secs(10)
        {
            self.last.retain(|_, sends| {
                sends.retain(|_, send| send.pending || now < send.until);
                !sends.is_empty()
            });
            self.last_cleanup = now;
        }
        if !self.last.contains_key(uid) && self.last.len() >= TRACKER_HARD_LIMIT {
            self.last.retain(|_, sends| {
                sends.retain(|_, send| send.pending || now < send.until);
                !sends.is_empty()
            });
            self.last_cleanup = now;
            if self.last.len() >= TRACKER_HARD_LIMIT
                && let Some(evict_uid) = self
                    .last
                    .iter()
                    .filter(|(_, sends)| sends.values().all(|s| !s.pending))
                    .min_by_key(|(_, sends)| sends.values().map(|s| s.until).max().unwrap_or(now))
                    .map(|(k, _)| k.clone())
            {
                self.last.remove(&evict_uid);
            }
        }
        self.last.entry(uid.to_string()).or_default()
    }
}

impl Default for SlowTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl SlowTracker {
    #[must_use]
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(SlowTrackerInner {
                last: HashMap::new(),
                last_cleanup: Instant::now(),
            }),
        }
    }

    fn reserve_inner(
        &self,
        uid: &str,
        channel_id: i64,
        seconds: u64,
        client_msg_id: &str,
        now: Instant,
    ) -> Result<(u64, Option<SlowSend>), Duration> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let clamped = seconds.min(MAX_SLOW_MODE_SECONDS);
        let window = Duration::from_secs(clamped);
        if let Some(prev) = inner.last.get(uid).and_then(|m| m.get(&channel_id)) {
            if prev.pending {
                return Err(window);
            }
            if client_msg_id.is_empty() || prev.client_msg_id != client_msg_id {
                let elapsed = now.saturating_duration_since(prev.at);
                if elapsed < window {
                    return Err(window - elapsed);
                }
            }
        }
        let until = now.checked_add(window).unwrap_or(now);
        let sends = inner.sends_mut(uid, now);
        let prev = sends.insert(
            channel_id,
            SlowSend {
                at: now,
                until,
                client_msg_id: client_msg_id.to_string(),
                pending: true,
            },
        );
        Ok((clamped, prev))
    }

    /// Claims the user's slow-mode slot while a send is validated and stored.
    /// Returns `Err(wait_remaining)` if throttled, or `Ok(reservation)`.
    pub fn reserve(
        &self,
        uid: &str,
        channel_id: i64,
        seconds: u64,
        client_msg_id: &str,
        now: Instant,
    ) -> Result<SlowReservation<'_>, Duration> {
        let (clamped, prev) = self.reserve_inner(uid, channel_id, seconds, client_msg_id, now)?;
        Ok(SlowReservation {
            tracker: self,
            uid: uid.to_string(),
            channel_id,
            seconds: clamped,
            client_msg_id: client_msg_id.to_string(),
            prev,
            finished: false,
        })
    }

    /// Owned variant of [`Self::reserve`] for closures and async transactions.
    pub fn reserve_owned(
        self: &Arc<Self>,
        uid: &str,
        channel_id: i64,
        seconds: u64,
        client_msg_id: &str,
        now: Instant,
    ) -> Result<OwnedSlowReservation, Duration> {
        let (clamped, prev) = self.reserve_inner(uid, channel_id, seconds, client_msg_id, now)?;
        Ok(OwnedSlowReservation {
            tracker: Arc::clone(self),
            uid: uid.to_string(),
            channel_id,
            seconds: clamped,
            client_msg_id: client_msg_id.to_string(),
            prev,
            finished: false,
        })
    }
}

/// Bounded typing-indicator throttle (`typingTracker` in `chatx.go`).
pub struct TypingTracker {
    inner: Mutex<TypingTrackerInner>,
}

struct TypingTrackerInner {
    last: HashMap<String, Instant>,
    last_cleanup: Instant,
}

impl Default for TypingTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl TypingTracker {
    #[must_use]
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(TypingTrackerInner {
                last: HashMap::new(),
                last_cleanup: Instant::now(),
            }),
        }
    }

    pub fn allow(&self, key: &str, now: Instant) -> bool {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(&prev) = inner.last.get(key) {
            if now.saturating_duration_since(prev) < Duration::from_secs(2) {
                return false;
            }
            inner.last.insert(key.to_string(), now);
            return true;
        }
        if inner.last.len() > TRACKER_SOFT_LIMIT
            && now.saturating_duration_since(inner.last_cleanup) >= Duration::from_secs(10)
        {
            inner
                .last
                .retain(|_, seen| now.saturating_duration_since(*seen) <= Duration::from_secs(10));
            inner.last_cleanup = now;
        }
        if inner.last.len() >= TYPING_TRACKER_MAX_KEYS {
            return false;
        }
        inner.last.insert(key.to_string(), now);
        true
    }
}

// --- Runtime Moderation Lists & Cache (chatx.go + chat_filter_management.go) ---

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ChatFilters {
    #[serde(default)]
    pub word_filter: String,
    #[serde(default)]
    pub link_blacklist: String,
    #[serde(default)]
    pub link_whitelist: String,
}

pub struct ChatFilterCache {
    pub(crate) state: Mutex<ChatFilterCacheState>,
    pub(crate) write_mu: ContextMutex,
}

#[derive(Default)]
pub(crate) struct ChatFilterCacheState {
    pub loaded: bool,
    pub from_config: bool,
    pub filters: ChatFilters,
    pub generation: u64,
}

impl Default for ChatFilterCache {
    fn default() -> Self {
        Self {
            state: Mutex::new(ChatFilterCacheState::default()),
            write_mu: ContextMutex::new(),
        }
    }
}

/// Splits a comma-separated moderation list into trimmed, lowercased non-empty items.
#[must_use]
pub fn split_list(raw: &str) -> Vec<String> {
    if raw.is_empty() {
        return Vec::new();
    }
    raw.split(',')
        .map(|s| s.trim().to_lowercase())
        .filter(|s| !s.is_empty())
        .collect()
}

/// Re-joins a comma-separated list with whitespace trimmed and empty items dropped.
#[must_use]
pub fn normalize_list(raw: &str) -> String {
    raw.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(",")
}

/// Rewrites `[file:<storage>#<key>#(nx1;...#)?<display>]` tokens to
/// `[file:<display>]` so random per-file keys don't defeat spam detection.
#[must_use]
pub fn strip_attachment_refs(body: &str) -> String {
    let mut out = String::with_capacity(body.len());
    let mut rest = body;
    while let Some(start) = rest.find("[file:") {
        out.push_str(&rest[..start]);
        let after_prefix = &rest[start + 6..];
        let Some(end_rel) = after_prefix.find(']') else {
            out.push_str(&rest[start..]);
            return out;
        };
        let inside = &after_prefix[..end_rel];
        let mut parts = inside.splitn(3, '#');
        let (Some(_storage), Some(_key), Some(tail)) = (parts.next(), parts.next(), parts.next())
        else {
            out.push_str(&rest[start..start + 6 + end_rel + 1]);
            rest = &after_prefix[end_rel + 1..];
            continue;
        };
        let display = if let Some(after_nx1) = tail.strip_prefix("nx1") {
            if let Some(after_hash) = after_nx1.strip_prefix('#') {
                after_hash
            } else if after_nx1.starts_with(';') {
                after_nx1
                    .find('#')
                    .map_or(tail, |idx| &after_nx1[idx + 1..])
            } else {
                tail
            }
        } else {
            tail
        };
        out.push_str("[file:");
        out.push_str(display);
        out.push(']');
        rest = &after_prefix[end_rel + 1..];
    }
    out.push_str(rest);
    out
}

/// Canonicalizes a hostname to lowercased IDNA ASCII (punycode) form, or `""`.
#[must_use]
pub fn canonical_link_host(host: &str) -> String {
    let trimmed = host.trim().to_lowercase();
    let trimmed = trimmed.trim_matches('.');
    if trimmed.is_empty() {
        return String::new();
    }
    let ip_candidate = trimmed
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(trimmed);
    if let Ok(ip) = ip_candidate.parse::<IpAddr>() {
        return ip.to_string();
    }
    match idna::domain_to_ascii_cow(trimmed.as_bytes(), idna::AsciiDenyList::EMPTY) {
        Ok(ascii) => ascii.trim_matches('.').to_lowercase(),
        Err(_) => String::new(),
    }
}

/// Extracts lowercased canonical hostnames of every `http(s)://` URL in `body`.
/// An unparseable URL yields `""` so it cannot bypass a blacklist or whitelist.
#[must_use]
pub fn link_hosts(body: &str) -> Vec<String> {
    let mut hosts = Vec::new();
    let bytes = body.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let rest = &body[i..];
        let scheme_len = if rest
            .get(..7)
            .is_some_and(|p| p.eq_ignore_ascii_case("http://"))
        {
            7
        } else if rest
            .get(..8)
            .is_some_and(|p| p.eq_ignore_ascii_case("https://"))
        {
            8
        } else {
            i += rest.chars().next().map_or(1, char::len_utf8);
            continue;
        };
        let after_scheme = &rest[scheme_len..];
        let mut end = 0usize;
        // Handle IPv6 bracketed literals like `http://[::1]:8080/x` without
        // stopping at the closing `]` (matching Go's linkURLRe).
        if let Some(after_bracket) = after_scheme.strip_prefix('[') {
            end = 1;
            let mut closed = false;
            for ch in after_bracket.chars() {
                if ch == ']' {
                    end += 1;
                    closed = true;
                    break;
                }
                if ch.is_ascii_hexdigit() || matches!(ch, ':' | '.' | '%') {
                    end += ch.len_utf8();
                } else {
                    break;
                }
            }
            if !closed {
                end = 0;
            }
        }
        for ch in after_scheme[end..].chars() {
            if ch.is_whitespace() || matches!(ch, '<' | '>' | '"' | '\'' | ']' | ')' | '}') {
                break;
            }
            end += ch.len_utf8();
        }
        if end == 0 {
            i += scheme_len;
            continue;
        }
        let raw_url = &rest[..scheme_len + end];
        // Strip trailing prose punctuation (commas, periods, exclamation marks,
        // semicolons) so `https://blocked.example, look` matches `blocked.example`.
        let trimmed_url = raw_url.trim_end_matches([',', ';', '!', '?', '.']);
        match Url::parse(trimmed_url) {
            Ok(parsed) => {
                let host = parsed.host_str().unwrap_or("");
                hosts.push(canonical_link_host(host));
            }
            Err(_) => hosts.push(String::new()),
        }
        i += scheme_len + end;
    }
    hosts
}

/// Reports whether `host` equals a list entry or is a subdomain of one.
#[must_use]
pub fn host_in_list(host: &str, list: &[String]) -> bool {
    if host.is_empty() {
        return false;
    }
    for entry in list {
        let canonical = canonical_link_host(entry);
        let target = if !canonical.is_empty() {
            canonical
        } else {
            let t = entry.trim_matches('.');
            if t.is_empty() {
                continue;
            }
            t.to_string()
        };
        if host == target || host.ends_with(&format!(".{target}")) {
            return true;
        }
    }
    false
}

fn is_unicode_combining_mark(c: char) -> bool {
    matches!(
        c,
        '\u{0300}'..='\u{036F}'
            | '\u{0483}'..='\u{0489}'
            | '\u{0591}'..='\u{05BD}'
            | '\u{05BF}'
            | '\u{05C1}'..='\u{05C2}'
            | '\u{05C4}'..='\u{05C5}'
            | '\u{05C7}'
            | '\u{0610}'..='\u{061A}'
            | '\u{064B}'..='\u{065F}'
            | '\u{0670}'
            | '\u{06D6}'..='\u{06DC}'
            | '\u{06DF}'..='\u{06E4}'
            | '\u{06E7}'..='\u{06E8}'
            | '\u{06EA}'..='\u{06ED}'
            | '\u{0900}'..='\u{0903}'
            | '\u{093A}'..='\u{094F}'
            | '\u{0951}'..='\u{0957}'
            | '\u{0962}'..='\u{0963}'
            | '\u{1AB0}'..='\u{1AFF}'
            | '\u{1DC0}'..='\u{1DFF}'
            | '\u{20D0}'..='\u{20FF}'
            | '\u{FE00}'..='\u{FE0F}'
            | '\u{FE20}'..='\u{FE2F}'
    )
}

fn is_mention_token_char(c: char) -> bool {
    c == '_' || c == '-' || c.is_alphanumeric() || is_unicode_combining_mark(c)
}

/// Reports whether `lower_body` (already lowercased) contains `@nickname` as a
/// complete token (`mentionsNickname` in `chatx.go`).
#[must_use]
pub fn mentions_nickname(lower_body: &str, nickname: &str) -> bool {
    if nickname.is_empty() {
        return false;
    }
    let needle = format!("@{}", nickname.to_lowercase());
    let mut offset = 0usize;
    while let Some(rel) = lower_body[offset..].find(&needle) {
        let pos = offset + rel;
        let prev_ok = if pos == 0 {
            true
        } else {
            lower_body[..pos]
                .chars()
                .next_back()
                .is_none_or(|c| !is_mention_token_char(c))
        };
        let end = pos + needle.len();
        let next_ok = lower_body[end..]
            .chars()
            .next()
            .is_none_or(|c| !is_mention_token_char(c));
        if prev_ok && next_ok {
            return true;
        }
        offset = end;
    }
    false
}

/// Validates custom emoji names (`^[a-z0-9_\-]{1,32}$`).
#[must_use]
pub fn valid_emoji_name(name: &str) -> bool {
    (1..=32).contains(&name.len())
        && name
            .bytes()
            .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'_' | b'-'))
}

/// Reports whether `key` is a sealed broadcast-text server setting (`motd` / `announcement`).
#[must_use]
pub fn sealed_setting(key: &str) -> bool {
    key == "motd" || key == "announcement"
}

/// Converts a stored [`ChatMessage`] to wire [`ChatHistoryEntry`].
#[must_use]
pub fn chat_history_entry(
    m: &ChatMessage,
    reactions: Option<&HashMap<String, i64>>,
) -> ChatHistoryEntry {
    let mut entry = ChatHistoryEntry {
        id: m.id,
        from_unique_id: m.from_unique_id.clone(),
        from_nickname: m.from_nickname.clone(),
        reply_to_id: m.reply_to_id,
        version: m.version,
        body_enc: m.body_enc.clone(),
        key_id: m.key_id,
        sent_at: m.sent_at.unix_timestamp(),
        reactions: reactions
            .map(|r| {
                r.iter()
                    .map(|(k, &v)| (k.clone(), v))
                    .collect::<BTreeMap<_, _>>()
            })
            .unwrap_or_default(),
        ..Default::default()
    };
    if let Some(edited) = m.edited_at {
        entry.edited_at = edited.unix_timestamp();
    }
    if m.deleted_at.is_some() {
        entry.deleted = true;
        entry.body_enc.clear();
        entry.key_id = 0;
    }
    entry
}

/// Broadcast payload for `typing` events (`typingEvent` in `chatx.go`).
#[derive(Debug, Clone, Serialize)]
pub struct TypingEvent {
    pub client_id: String,
    pub unique_id: String,
    pub nickname: String,
    pub channel_id: i64,
    #[serde(skip_serializing_if = "is_false")]
    pub direct: bool,
}

fn is_false(v: &bool) -> bool {
    !*v
}

impl ChatContentExtension {
    /// Returns the caller's published X25519 key from state, or `""`.
    #[must_use]
    pub fn published_key(&self, server: &TcpServer, client: &Client) -> String {
        let Some(sm) = server.deps.state.as_ref() else {
            return String::new();
        };
        sm.get_client(&client.id())
            .map(|c| c.e2e_public_key)
            .unwrap_or_default()
    }

    pub(crate) fn config_filters(&self, server: &TcpServer) -> ChatFilters {
        let cfg = server.cfg.read().unwrap_or_else(|e| e.into_inner());
        ChatFilters {
            word_filter: cfg.chat_word_filter.clone(),
            link_blacklist: cfg.chat_link_blacklist.clone(),
            link_whitelist: cfg.chat_link_whitelist.clone(),
        }
    }

    /// Returns the effective word/link moderation lists and whether they came from config.
    pub async fn effective_filters(&self, server: &TcpServer) -> (ChatFilters, bool) {
        let Some(chat_store) = self.chat_store.as_ref() else {
            return (self.config_filters(server), true);
        };
        let observed_gen = {
            let st = self
                .chat_filters
                .state
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if st.loaded {
                return (st.filters.clone(), st.from_config);
            }
            st.generation
        };
        let Ok((raw, _)) = chat_store.get_server_setting(CHAT_FILTERS_KEY).await else {
            return (self.config_filters(server), true);
        };
        let (filters, from_config) = if raw.is_empty() {
            (self.config_filters(server), true)
        } else {
            match serde_json::from_str::<ChatFilters>(&raw) {
                Ok(parsed) => (parsed, false),
                Err(_) => (self.config_filters(server), true),
            }
        };
        let mut st = self
            .chat_filters
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if st.generation == observed_gen && !st.loaded {
            st.filters = filters.clone();
            st.from_config = from_config;
            st.loaded = true;
        }
        (filters, from_config)
    }

    /// Drops cached moderation lists so the next send reloads from storage.
    pub fn invalidate_filters(&self) {
        let mut st = self
            .chat_filters
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        st.loaded = false;
        st.generation = st.generation.wrapping_add(1);
    }

    /// Runs the word filter and link blacklist/whitelist against `body`.
    pub async fn moderate_body(&self, server: &TcpServer, body: &str) -> Result<(), String> {
        let (f, _) = self.effective_filters(server).await;
        Self::moderate_body_with_filters(&f, body)
    }

    /// Pure synchronous moderation check against an explicit [`ChatFilters`] set.
    pub fn moderate_body_with_filters(f: &ChatFilters, body: &str) -> Result<(), String> {
        let lower = body.to_lowercase();
        for w in split_list(&f.word_filter) {
            if lower.contains(&w) {
                return Err("message rejected by the server word filter".to_string());
            }
        }
        let black = split_list(&f.link_blacklist);
        let white = split_list(&f.link_whitelist);
        if black.is_empty() && white.is_empty() {
            return Ok(());
        }
        let hosts = link_hosts(body);
        for h in &hosts {
            if (h.is_empty() && !black.is_empty()) || host_in_list(h, &black) {
                return Err("message contains a blocked link".to_string());
            }
        }
        if !white.is_empty() {
            for h in &hosts {
                if !host_in_list(h, &white) {
                    return Err("message contains a link outside the allowed domains".to_string());
                }
            }
        }
        Ok(())
    }

    /// Resolves `@nickname` and mass mentions (`@channel`/`@here`/`@everyone`)
    /// to online unique IDs (`parseMentions` in `chatx.go`).
    #[must_use]
    pub fn parse_mentions(
        &self,
        server: &TcpServer,
        evaluator: &RoleEvaluator,
        client: &Client,
        channel_id: i64,
        body: &str,
    ) -> Vec<String> {
        let Some(sm) = server.deps.state.as_ref() else {
            return Vec::new();
        };
        let mut out = HashSet::new();
        let show_invisible = evaluator
            .evaluate(client.user_id(), 0, &Capability::VIEW_CONNECTION_INFO)
            .allowed;

        let mut add_mention = |member: &StateClient| {
            if !evaluator
                .evaluate(
                    client.user_id(),
                    member.channel_id,
                    &Capability::VIEW_CHANNEL,
                )
                .allowed
            {
                return;
            }
            if sm.presence_hidden(member) && !show_invisible {
                return;
            }
            if channel_id != 0
                && !evaluator
                    .evaluate(member.user_id, channel_id, &Capability::VIEW_CHANNEL)
                    .allowed
            {
                return;
            }
            out.insert(member.unique_id.clone());
        };

        let lower = body.to_lowercase();
        let mention_all = (mentions_nickname(&lower, "channel")
            || mentions_nickname(&lower, "here")
            || mentions_nickname(&lower, "everyone"))
            && evaluator
                .evaluate(client.user_id(), channel_id, &Capability::MENTION_EVERYONE)
                .allowed;

        if mention_all {
            if channel_id != 0 {
                for m in sm.channel_members(channel_id) {
                    add_mention(&m);
                }
            } else {
                for c in sm.list_clients() {
                    add_mention(&c);
                }
            }
        } else {
            for c in sm.list_clients() {
                if !c.nickname.is_empty() && mentions_nickname(&lower, &c.nickname) {
                    add_mention(&c);
                }
            }
        }

        out.remove(&client.unique_id());
        let mut mentions: Vec<String> = out.into_iter().collect();
        mentions.sort();
        mentions
    }

    /// Channel/global chat moderation, storage, and broadcast pipeline
    /// (`routeScopedChat` in `chatx.go`).
    pub(crate) async fn route_scoped_chat(
        &self,
        server: &TcpServer,
        evaluator: &RoleEvaluator,
        client: &Client,
        origin: MessageType,
        msg: &ChatSend,
        channel_id: i64,
    ) -> Result<(), DispatchError> {
        let uid = client.unique_id();
        if msg.ack_requested && self.chat_store.is_none() {
            return server
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_UNAVAILABLE,
                    "chat store unavailable",
                )
                .await;
        }

        // (114) Slow mode reservation (released unless stored = true).
        let mut slow_guard = None;
        if channel_id != 0
            && let Some(sm) = server.deps.state.as_ref()
            && let Some(ch) = sm.get_channel(channel_id)
            && ch.slow_mode_seconds > 0
            && !evaluator
                .evaluate(client.user_id(), channel_id, &Capability::BYPASS_SLOWMODE)
                .allowed
        {
            match self.chat_slow.reserve(
                &uid,
                channel_id,
                ch.slow_mode_seconds as u64,
                &msg.client_msg_id,
                Instant::now(),
            ) {
                Ok(res) => slow_guard = Some(res),
                Err(wait) => {
                    server.metrics_sink().inc_chat_message("rejected");
                    return server
                        .send_error_for(
                            client,
                            origin,
                            ERR_CODE_MALFORMED,
                            &format!(
                                "slow mode: wait {}s before your next message in this channel",
                                wait.as_secs() + 1
                            ),
                        )
                        .await;
                }
            }
        }

        let Some(keys) = self.chat_keys.as_ref() else {
            return server
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_UNAVAILABLE,
                    "chat key manager unavailable",
                )
                .await;
        };
        let plain = match keys.open(channel_id, msg.key_id, &msg.text).await {
            Ok(p) => p,
            Err(_) => {
                return server
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_MALFORMED,
                        "message decryption failed (stale key?)",
                    )
                    .await;
            }
        };

        let max_len = {
            let cfg = server.cfg.read().unwrap_or_else(|e| e.into_inner());
            usize::try_from(cfg.chat_max_length).unwrap_or(0)
        };
        if max_len > 0 && plain.len() > max_len {
            server.metrics_sink().inc_chat_message("rejected");
            return server
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_MALFORMED,
                    &format!("message too long (max {max_len} bytes)"),
                )
                .await;
        }

        let poll_opt = match decode_poll(&plain) {
            Ok(Some(poll)) => {
                let now_unix = time::OffsetDateTime::now_utc().unix_timestamp();
                if poll.validate(now_unix).is_err() || msg.reply_to_id != 0 || client.user_id() <= 0
                {
                    return server
                        .send_error_for(client, origin, ERR_CODE_MALFORMED, "invalid poll")
                        .await;
                }
                if self.poll_store.is_none() {
                    return server
                        .send_error_for(
                            client,
                            origin,
                            ERR_CODE_UNAVAILABLE,
                            "poll storage unavailable",
                        )
                        .await;
                }
                Some(poll)
            }
            Ok(None) => None,
            Err(_) => {
                return server
                    .send_error_for(client, origin, ERR_CODE_MALFORMED, "invalid poll")
                    .await;
            }
        };

        let moderated = if let Some(ref poll) = poll_opt {
            format!("{}\n{}", poll.question, poll.options.join("\n"))
        } else {
            strip_attachment_refs(&plain)
        };

        if let Err(err) = self.moderate_body(server, &moderated).await {
            server.metrics_sink().inc_chat_message("rejected");
            return server
                .send_error_for(client, origin, ERR_CODE_MALFORMED, &err)
                .await;
        }

        if self.chat_spam.record(
            &uid,
            body_digest(&moderated),
            &msg.client_msg_id,
            Instant::now(),
        ) {
            server.metrics_sink().inc_chat_message("rejected");
            return server
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_MALFORMED,
                    "possible spam detected \u{2014} please vary your messages",
                )
                .await;
        }

        let mention_body = if poll_opt.is_some() {
            moderated.as_str()
        } else {
            plain.as_str()
        };
        let mentions = self.parse_mentions(server, evaluator, client, channel_id, mention_body);
        let role_mentions =
            self.parse_role_mentions(server, evaluator, client, channel_id, mention_body);

        let body_enc = msg.text.clone();
        let key_id = msg.key_id;
        let mut message_id = 0i64;

        if let Some(chat_store) = self.chat_store.as_ref() {
            if msg.reply_to_id != 0 {
                match chat_store.get_chat_message(msg.reply_to_id).await {
                    Ok(Some(parent))
                        if parent.deleted_at.is_none() && parent.channel_id == channel_id => {}
                    Ok(_) => {
                        return server
                            .send_error_for(
                                client,
                                origin,
                                ERR_CODE_MALFORMED,
                                "reply target is not in this chat",
                            )
                            .await;
                    }
                    Err(_) => {
                        return server
                            .send_error_for(
                                client,
                                origin,
                                ERR_CODE_UNAVAILABLE,
                                "reply target lookup failed",
                            )
                            .await;
                    }
                }
            }
            let store_res = if let Some(ref poll) = poll_opt {
                self.poll_store
                    .as_ref()
                    .expect("checked above")
                    .store_chat_poll(
                        channel_id,
                        &uid,
                        &client.nickname(),
                        &body_enc,
                        key_id,
                        &msg.client_msg_id,
                        poll,
                    )
                    .await
            } else {
                chat_store
                    .store_chat_message(
                        channel_id,
                        &uid,
                        &client.nickname(),
                        &body_enc,
                        key_id,
                        msg.reply_to_id,
                        &msg.client_msg_id,
                    )
                    .await
            };
            let (id, inserted) = match store_res {
                Ok(pair) => pair,
                Err(_) => {
                    server.metrics_sink().inc_chat_message("rejected");
                    return server
                        .send_error_for(
                            client,
                            origin,
                            ERR_CODE_UNAVAILABLE,
                            "message not stored \u{2014} not delivered",
                        )
                        .await;
                }
            };
            message_id = id;
            if !inserted {
                if let Some(guard) = slow_guard {
                    guard.finish(false);
                }
                return self
                    .acknowledge_chat(server, client, msg, CHAT_STORED, message_id)
                    .await;
            }
        }
        if let Some(guard) = slow_guard {
            guard.finish(true);
        }

        let channel_id_str = if channel_id == 0 {
            String::new()
        } else {
            channel_id.to_string()
        };
        let push_targets: Vec<String> = if self.extra_hooks.is_some() {
            let mut set = HashSet::new();
            for u in &mentions {
                set.insert(u.clone());
            }
            for u in &role_mentions {
                set.insert(u.clone());
            }
            set.remove(&uid);
            set.into_iter().collect()
        } else {
            Vec::new()
        };
        let sender_nick = client.nickname();
        let chat = ChatBroadcast {
            channel_id: channel_id_str,
            from_client_id: client.id(),
            from_unique_id: uid,
            from: sender_nick.clone(),
            text: body_enc,
            enc: true,
            key_id,
            id: message_id,
            reply_to_id: msg.reply_to_id,
            version: 1,
            mentions,
            role_mentions,
            client_msg_id: msg.client_msg_id.clone(),
            ..Default::default()
        };
        let payload = wire_event_envelope(EVENT_CHAT, &chat)?;
        server.broadcast_channel_scoped(channel_id, &payload);
        server
            .metrics_sink()
            .inc_chat_message(if channel_id == 0 { "global" } else { "channel" });
        if !push_targets.is_empty()
            && let Some(hooks) = self.extra_hooks.as_ref()
        {
            let tag = if channel_id == 0 {
                "global".to_string()
            } else {
                format!("channel:{channel_id}")
            };
            for target_uid in &push_targets {
                hooks.push_notify(target_uid, "mention", &tag, &sender_nick);
            }
        }
        self.acknowledge_chat(server, client, msg, CHAT_STORED, message_id)
            .await
    }

    pub(crate) fn broadcast_scope<T: Serialize>(
        &self,
        server: &TcpServer,
        channel_id: i64,
        event_type: &str,
        data: &T,
    ) {
        if let Ok(payload) = event_envelope(event_type, data) {
            server.broadcast_channel_scoped(channel_id, &payload);
        }
    }

    /// Authorizes an action on an existing chat message without leaking whether
    /// an inaccessible message ID exists (`messageRoleAction` in `role_access.go`).
    pub(crate) async fn authorize_message_action(
        &self,
        server: &TcpServer,
        client: &Client,
        origin: MessageType,
        message: Option<&ChatMessage>,
        capability: &Capability,
    ) -> Result<Option<RoleEvaluator>, DispatchError> {
        let Some(msg) = message else {
            server
                .send_error_for(client, origin, ERR_CODE_NOT_FOUND, "message not found")
                .await?;
            return Ok(None);
        };
        if msg.deleted_at.is_some() {
            server
                .send_error_for(client, origin, ERR_CODE_NOT_FOUND, "message not found")
                .await?;
            return Ok(None);
        }
        match server.require_role_access(client, msg.channel_id, capability) {
            Ok(e) => Ok(Some(e)),
            Err(AuthzError::RoleForbidden) => {
                server
                    .send_error_for(client, origin, ERR_CODE_NOT_FOUND, "message not found")
                    .await?;
                Ok(None)
            }
            Err(err) => {
                server.send_role_error(client, origin, err).await?;
                Ok(None)
            }
        }
    }

    // --- Chat Filter Management (chat_filter_management.go) ---

    async fn load_managed_chat_filters(
        &self,
        server: &TcpServer,
    ) -> Result<(ChatFilters, bool), ContentStoreError> {
        let Some(chat_store) = self.chat_store.as_ref() else {
            return Err(ContentStoreError::Unavailable(
                "chat store unavailable".into(),
            ));
        };
        let (raw, _) = chat_store.get_server_setting(CHAT_FILTERS_KEY).await?;
        if raw.is_empty() {
            return Ok((self.config_filters(server), true));
        }
        let val: serde_json::Value = serde_json::from_str(&raw)
            .map_err(|e| ContentStoreError::Unavailable(format!("decoding chat filters: {e}")))?;
        if !val.is_object() {
            return Err(ContentStoreError::Unavailable(
                "stored chat filters must be an object".into(),
            ));
        }
        let filters: ChatFilters = serde_json::from_value(val)
            .map_err(|e| ContentStoreError::Unavailable(format!("decoding chat filters: {e}")))?;
        Ok((filters, false))
    }

    /// Handles `MsgChatFilterGet`.
    pub async fn handle_chat_filter_get(
        &self,
        server: &TcpServer,
        client: &Client,
        origin: MessageType,
    ) -> Result<(), DispatchError> {
        if let Err(err) = server.require_role_access(client, 0, &Capability::MANAGE_CHAT_FILTERS) {
            return server.send_role_error(client, origin, err).await;
        }
        let Some(_guard) = self
            .chat_filters
            .write_mu
            .lock_timeout(Duration::from_secs(5))
            .await
        else {
            return server
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_UNAVAILABLE,
                    "reading chat filters failed",
                )
                .await;
        };
        match self.load_managed_chat_filters(server).await {
            Ok((filters, from_config)) => {
                server
                    .write_message(
                        client,
                        MSG_CHAT_FILTER_RESPONSE,
                        &ChatFilterResponse {
                            word_filter: filters.word_filter,
                            link_blacklist: filters.link_blacklist,
                            link_whitelist: filters.link_whitelist,
                            from_config,
                        },
                    )
                    .await
            }
            Err(_) => {
                server
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_UNAVAILABLE,
                        "reading chat filters failed",
                    )
                    .await
            }
        }
    }

    /// Handles `MsgChatFilterSet`.
    pub async fn handle_chat_filter_set(
        &self,
        server: &TcpServer,
        client: &Client,
        origin: MessageType,
        frame: &Frame,
    ) -> Result<(), DispatchError> {
        let msg = match decode::<ChatFilterSet>(Some(frame)) {
            Ok(m) => m,
            Err(err) => {
                return server
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_MALFORMED,
                        &format!("malformed chat_filter_set: {err}"),
                    )
                    .await;
            }
        };
        if let Err(err) = server.require_role_access(client, 0, &Capability::MANAGE_CHAT_FILTERS) {
            return server.send_role_error(client, origin, err).await;
        }
        if !msg.valid_lists() {
            return server
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_MALFORMED,
                    &format!("filter list too long (max {MAX_CHAT_FILTER_LIST_BYTES} bytes)"),
                )
                .await;
        }
        let Some(_guard) = self
            .chat_filters
            .write_mu
            .lock_timeout(Duration::from_secs(5))
            .await
        else {
            return server
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_UNAVAILABLE,
                    "saving chat filters failed",
                )
                .await;
        };
        let _action = client.lock_role_action().await;
        if let Err(err) = server.require_role_access(client, 0, &Capability::MANAGE_CHAT_FILTERS) {
            drop(_action);
            drop(_guard);
            return server.send_role_error(client, origin, err).await;
        }
        let Some(chat_store) = self.chat_store.as_ref() else {
            return server
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_UNAVAILABLE,
                    "saving chat filters failed",
                )
                .await;
        };
        let (mut next, _) = match self.load_managed_chat_filters(server).await {
            Ok(pair) => pair,
            Err(_) => {
                return server
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_UNAVAILABLE,
                        "saving chat filters failed",
                    )
                    .await;
            }
        };
        if let Some(w) = msg.word_filter.as_deref() {
            next.word_filter = normalize_list(w);
        }
        if let Some(b) = msg.link_blacklist.as_deref() {
            next.link_blacklist = normalize_list(b);
        }
        if let Some(w) = msg.link_whitelist.as_deref() {
            next.link_whitelist = normalize_list(w);
        }
        let Ok(raw) = serde_json::to_string(&next) else {
            return server
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_UNAVAILABLE,
                    "saving chat filters failed",
                )
                .await;
        };
        if chat_store
            .set_server_setting(CHAT_FILTERS_KEY, &raw, 0)
            .await
            .is_err()
        {
            return server
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_UNAVAILABLE,
                    "saving chat filters failed",
                )
                .await;
        }
        {
            let mut st = self
                .chat_filters
                .state
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            st.filters = next.clone();
            st.from_config = false;
            st.loaded = true;
            st.generation = st.generation.wrapping_add(1);
        }
        if let Some(audit) = server.deps.audit.as_ref() {
            audit_with_detail(
                audit,
                &client.unique_id(),
                "chat_filter_set",
                CHAT_FILTERS_KEY,
                &format!(
                    "words={} blacklist={} whitelist={}",
                    split_list(&next.word_filter).len(),
                    split_list(&next.link_blacklist).len(),
                    split_list(&next.link_whitelist).len()
                ),
                &[],
            )
            .await;
        }
        server
            .write_committed_reply(
                client,
                MSG_CHAT_FILTER_RESPONSE,
                &ChatFilterResponse {
                    word_filter: next.word_filter,
                    link_blacklist: next.link_blacklist,
                    link_whitelist: next.link_whitelist,
                    from_config: false,
                },
            )
            .await
    }

    // --- History (103) ---

    /// Handles `MsgChatHistory`.
    pub async fn handle_chat_history(
        &self,
        server: &TcpServer,
        client: &Client,
        origin: MessageType,
        frame: &Frame,
    ) -> Result<(), DispatchError> {
        let mut msg = match decode::<ChatHistory>(Some(frame)) {
            Ok(m) => m,
            Err(err) => {
                return server
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_MALFORMED,
                        &format!("malformed chat_history: {err}"),
                    )
                    .await;
            }
        };
        if let Err(err) =
            server.require_role_access(client, msg.channel_id, &Capability::READ_HISTORY)
        {
            return server.send_role_error(client, origin, err).await;
        }
        let Some(chat_store) = self.chat_store.as_ref() else {
            return server
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_UNAVAILABLE,
                    "chat store unavailable",
                )
                .await;
        };
        if server.deps.state.is_none() {
            return server
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_UNAVAILABLE,
                    "chat store unavailable",
                )
                .await;
        }
        if !self.scope_readable(server, client, msg.channel_id) {
            return server
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_PERMISSION_DENIED,
                    "not a member of this channel",
                )
                .await;
        }
        if client.user_id() == 0 && (msg.limit <= 0 || msg.limit > 50) {
            msg.limit = 50;
        }
        let member_pub = self.published_key(server, client);
        if member_pub.is_empty() {
            return server
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_PERMISSION_DENIED,
                    "publish an encryption key before reading history",
                )
                .await;
        }

        let mut set = 0usize;
        for id in [msg.before_id, msg.around_id, msg.after_id] {
            if id < 0 {
                return server
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_MALFORMED,
                        "malformed chat_history: negative message id",
                    )
                    .await;
            }
            if id > 0 {
                set += 1;
            }
        }
        if set > 1 {
            return server
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_MALFORMED,
                    "malformed chat_history: before_id, around_id and after_id are exclusive",
                )
                .await;
        }

        let msgs_res = if msg.around_id > 0 && chat_store.supports_history_windows() {
            chat_store
                .chat_history_around(msg.channel_id, msg.around_id, msg.limit)
                .await
        } else if msg.after_id > 0 && chat_store.supports_history_windows() {
            chat_store
                .chat_history_after(msg.channel_id, msg.after_id, msg.limit)
                .await
        } else {
            msg.around_id = 0;
            msg.after_id = 0;
            chat_store
                .chat_history(msg.channel_id, msg.before_id, msg.limit)
                .await
        };
        let msgs = match msgs_res {
            Ok(m) => m,
            Err(_) => {
                return server
                    .send_error_for(client, origin, ERR_CODE_UNAVAILABLE, "history query failed")
                    .await;
            }
        };
        let ids: Vec<i64> = msgs.iter().map(|m| m.id).collect();
        let reactions = chat_store.reactions_for(&ids).await.unwrap_or_default();

        let mut resp = ChatHistoryResponse {
            channel_id: msg.channel_id,
            messages: Vec::with_capacity(msgs.len()),
            around_id: msg.around_id,
            after_id: msg.after_id,
            ..Default::default()
        };
        let mut gens = HashSet::new();
        for m in &msgs {
            let entry = chat_history_entry(m, reactions.get(&m.id));
            if entry.key_id != 0 {
                gens.insert(entry.key_id);
            }
            resp.messages.push(entry);
        }
        if let Some(keys) = self.chat_keys.as_ref() {
            let (sealed, refused, truncated) = keys
                .scope_key_bundle(msg.channel_id, &member_pub, &gens)
                .await;
            resp.keys = sealed;
            resp.refused = refused;
            resp.truncated = truncated;
        }
        server
            .write_message(client, MSG_CHAT_HISTORY_RESPONSE, &resp)
            .await
    }

    /// Handles `MsgChatKeyRequest` — seals requested archival key generations
    /// for a scope the caller is entitled to read.
    pub async fn handle_chat_key_request(
        &self,
        server: &TcpServer,
        client: &Client,
        origin: MessageType,
        frame: &Frame,
    ) -> Result<(), DispatchError> {
        let msg = match decode::<ChatKeyRequest>(Some(frame)) {
            Ok(m) => m,
            Err(err) => {
                return server
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_MALFORMED,
                        &format!("malformed chat_key_request: {err}"),
                    )
                    .await;
            }
        };
        if let Err(err) =
            server.require_role_access(client, msg.channel_id, &Capability::READ_HISTORY)
        {
            return server.send_role_error(client, origin, err).await;
        }
        if msg.key_ids.is_empty() || msg.key_ids.len() > MAX_KEYS_PER_RESPONSE {
            return server
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_MALFORMED,
                    "key_ids count must be 1..64",
                )
                .await;
        }
        if !server.chat_rate.allow(&client.unique_id(), Instant::now()) {
            return server
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_MALFORMED,
                    "chat rate limit exceeded \u{2014} slow down",
                )
                .await;
        }
        if !self.scope_readable(server, client, msg.channel_id) {
            return server
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_PERMISSION_DENIED,
                    "not a member of this channel",
                )
                .await;
        }
        let member_pub = self.published_key(server, client);
        if member_pub.is_empty() {
            return server
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_PERMISSION_DENIED,
                    "publish an encryption key before requesting chat keys",
                )
                .await;
        }
        let Some(keys) = self.chat_keys.as_ref().filter(|k| k.configured()) else {
            return server
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_UNAVAILABLE,
                    "chat key manager unavailable",
                )
                .await;
        };
        let gens: HashSet<u32> = msg.key_ids.into_iter().filter(|&id| id != 0).collect();
        let (sealed, refused, truncated) = keys
            .scope_key_bundle(msg.channel_id, &member_pub, &gens)
            .await;
        server
            .write_message(
                client,
                MSG_CHAT_KEY_BUNDLE,
                &ChatKeyBundle {
                    channel_id: msg.channel_id,
                    keys: sealed,
                    refused,
                    truncated,
                },
            )
            .await
    }

    // --- Edit (101) + Delete (102) ---

    /// Handles `MsgChatEdit`.
    pub async fn handle_chat_edit(
        &self,
        server: &TcpServer,
        client: &Client,
        origin: MessageType,
        frame: &Frame,
    ) -> Result<(), DispatchError> {
        let msg = match decode::<ChatEdit>(Some(frame)) {
            Ok(m) => m,
            Err(err) => {
                return server
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_MALFORMED,
                        &format!("malformed chat_edit: {err}"),
                    )
                    .await;
            }
        };
        let Some(chat_store) = self.chat_store.as_ref() else {
            return server
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_UNAVAILABLE,
                    "chat store unavailable",
                )
                .await;
        };
        if client.rules_blocked() {
            return server
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_PERMISSION_DENIED,
                    "accept the server rules before continuing",
                )
                .await;
        }
        if !msg.enc {
            return server
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_PERMISSION_DENIED,
                    ERR_PLAINTEXT_CHAT,
                )
                .await;
        }
        if msg.new_text.len() > MAX_CHAT_BYTES {
            return server
                .send_error_for(client, origin, ERR_CODE_MALFORMED, "message too large")
                .await;
        }
        if let Err(retry) = server
            .chat_rate
            .allow_with_retry(&client.unique_id(), Instant::now())
        {
            return server
                .write_message(
                    client,
                    MSG_ERROR,
                    &WireError {
                        code: ERR_CODE_MALFORMED,
                        message: "chat rate limit exceeded".to_string(),
                        origin_type: origin.raw(),
                        retry_after_ms: retry.as_millis().clamp(1, i64::MAX as u128) as i64,
                        ..Default::default()
                    },
                )
                .await;
        }
        let stored = match chat_store.get_chat_message(msg.message_id).await {
            Ok(m) => m,
            Err(_) => {
                return server
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_UNAVAILABLE,
                        "message lookup failed",
                    )
                    .await;
            }
        };
        if self
            .authorize_message_action(
                server,
                client,
                origin,
                stored.as_ref(),
                &Capability::SEND_MESSAGES,
            )
            .await?
            .is_none()
        {
            return Ok(());
        }
        let stored = stored.expect("authorized present");
        if stored.from_unique_id != client.unique_id() {
            return server
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_PERMISSION_DENIED,
                    "you can only edit your own messages",
                )
                .await;
        }
        let Some(keys) = self.chat_keys.as_ref() else {
            return server
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_UNAVAILABLE,
                    "chat key manager unavailable",
                )
                .await;
        };
        let Ok((current_id, _)) = keys.current(stored.channel_id).await else {
            return server
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_UNAVAILABLE,
                    "no chat key for this channel yet \u{2014} rejoin the channel",
                )
                .await;
        };
        if msg.key_id != current_id {
            return server
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_MALFORMED,
                    "stale chat key for channel (key rotated; wait for re-key)",
                )
                .await;
        }
        let Ok(plain) = keys
            .open(stored.channel_id, msg.key_id, &msg.new_text)
            .await
        else {
            return server
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_MALFORMED,
                    "message decryption failed (stale key?)",
                )
                .await;
        };
        let mut is_poll = false;
        if let Some(polls) = self.poll_store.as_ref() {
            match polls.read_poll(stored.id, &client.unique_id()).await {
                Ok(_) => is_poll = true,
                Err(ContentStoreError::NotFound) => {}
                Err(_) => {
                    return server
                        .send_error_for(
                            client,
                            origin,
                            ERR_CODE_UNAVAILABLE,
                            "message type unavailable",
                        )
                        .await;
                }
            }
        }
        if is_poll || plain.starts_with(POLL_PREFIX) {
            return server
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_MALFORMED,
                    "poll questions and options cannot be edited; close the poll and create a new one",
                )
                .await;
        }
        let max_len = {
            let cfg = server.cfg.read().unwrap_or_else(|e| e.into_inner());
            usize::try_from(cfg.chat_max_length).unwrap_or(0)
        };
        if max_len > 0 && plain.len() > max_len {
            return server
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_MALFORMED,
                    &format!("message too long (max {max_len} bytes)"),
                )
                .await;
        }
        if let Err(err) = self
            .moderate_body(server, &strip_attachment_refs(&plain))
            .await
        {
            return server
                .send_error_for(client, origin, ERR_CODE_MALFORMED, &err)
                .await;
        }

        let version = match chat_store
            .edit_chat_message(
                msg.message_id,
                &msg.new_text,
                msg.key_id,
                msg.expected_version,
            )
            .await
        {
            Ok(v) => v,
            Err(ContentStoreError::ChatEditConflict) => {
                return server
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_CONFLICT,
                        "message changed on another client; reload before editing",
                    )
                    .await;
            }
            Err(_) => {
                return server
                    .send_error_for(client, origin, ERR_CODE_NOT_FOUND, "message edit failed")
                    .await;
            }
        };

        self.broadcast_scope(
            server,
            stored.channel_id,
            EVENT_CHAT_EDITED,
            &serde_json::json!({
                "message_id": msg.message_id,
                "channel_id": stored.channel_id,
                "body": msg.new_text,
                "enc": true,
                "key_id": msg.key_id,
                "edited_by": client.unique_id(),
                "version": version,
            }),
        );
        self.ack_chat_mutation(
            server,
            client,
            msg.ack_requested,
            MSG_CHAT_EDIT,
            msg.message_id,
        )
        .await
    }

    /// Handles `MsgChatDelete`.
    pub async fn handle_chat_delete(
        &self,
        server: &TcpServer,
        client: &Client,
        origin: MessageType,
        frame: &Frame,
    ) -> Result<(), DispatchError> {
        let msg = match decode::<ChatDelete>(Some(frame)) {
            Ok(m) => m,
            Err(err) => {
                return server
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_MALFORMED,
                        &format!("malformed chat_delete: {err}"),
                    )
                    .await;
            }
        };
        let Some(chat_store) = self.chat_store.as_ref() else {
            return server
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_UNAVAILABLE,
                    "chat store unavailable",
                )
                .await;
        };
        if client.rules_blocked() {
            return server
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_PERMISSION_DENIED,
                    "accept the server rules before continuing",
                )
                .await;
        }
        let stored = match chat_store.get_chat_message(msg.message_id).await {
            Ok(m) => m,
            Err(_) => {
                return server
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_UNAVAILABLE,
                        "message lookup failed",
                    )
                    .await;
            }
        };
        let cap = if stored
            .as_ref()
            .is_some_and(|m| m.from_unique_id == client.unique_id())
        {
            Capability::VIEW_CHANNEL
        } else {
            Capability::MANAGE_MESSAGES
        };
        if self
            .authorize_message_action(server, client, origin, stored.as_ref(), &cap)
            .await?
            .is_none()
        {
            return Ok(());
        }
        let stored = stored.expect("authorized present");
        if chat_store
            .delete_chat_message(msg.message_id)
            .await
            .is_err()
        {
            return server
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_NOT_FOUND,
                    "message deletion failed",
                )
                .await;
        }
        if stored.from_unique_id != client.unique_id()
            && let Some(audit) = server.deps.audit.as_ref()
        {
            audit_with_detail(
                audit,
                &client.unique_id(),
                "message_delete",
                &msg.message_id.to_string(),
                "",
                &[stored.channel_id],
            )
            .await;
        }
        self.broadcast_scope(
            server,
            stored.channel_id,
            EVENT_CHAT_DELETED,
            &serde_json::json!({
                "message_id": msg.message_id,
                "channel_id": stored.channel_id,
                "deleted_by": client.unique_id(),
            }),
        );
        self.ack_chat_mutation(
            server,
            client,
            msg.ack_requested,
            MSG_CHAT_DELETE,
            msg.message_id,
        )
        .await
    }

    // --- Pins (109) ---

    /// Handles `MsgChatPin`.
    pub async fn handle_chat_pin(
        &self,
        server: &TcpServer,
        client: &Client,
        origin: MessageType,
        frame: &Frame,
    ) -> Result<(), DispatchError> {
        let msg = match decode::<ChatPin>(Some(frame)) {
            Ok(m) => m,
            Err(err) => {
                return server
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_MALFORMED,
                        &format!("malformed chat_pin: {err}"),
                    )
                    .await;
            }
        };
        if let Err(err) =
            server.require_role_access(client, msg.channel_id, &Capability::MANAGE_MESSAGES)
        {
            return server.send_role_error(client, origin, err).await;
        }
        let Some(chat_store) = self.chat_store.as_ref() else {
            return server
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_UNAVAILABLE,
                    "chat store unavailable",
                )
                .await;
        };
        if msg.pinned {
            let stored = match chat_store.get_chat_message(msg.message_id).await {
                Ok(m) => m,
                Err(_) => {
                    return server
                        .send_error_for(client, origin, ERR_CODE_UNAVAILABLE, "pin failed")
                        .await;
                }
            };
            let Some(stored) = stored.filter(|m| m.deleted_at.is_none()) else {
                return server
                    .send_error_for(client, origin, ERR_CODE_NOT_FOUND, "message not found")
                    .await;
            };
            if stored.channel_id != msg.channel_id {
                return server
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_MALFORMED,
                        "message is not in this channel",
                    )
                    .await;
            }
            if let Err(err) = chat_store
                .pin_chat_message(msg.channel_id, msg.message_id, &client.unique_id())
                .await
            {
                return match err {
                    ContentStoreError::NotFound => {
                        server
                            .send_error_for(client, origin, ERR_CODE_NOT_FOUND, "message not found")
                            .await
                    }
                    ContentStoreError::PinLimit => {
                        server
                            .send_error_for(client, origin, ERR_CODE_MALFORMED, &err.to_string())
                            .await
                    }
                    _ => {
                        server
                            .send_error_for(client, origin, ERR_CODE_UNAVAILABLE, "pin failed")
                            .await
                    }
                };
            }
        } else if chat_store
            .unpin_chat_message(msg.channel_id, msg.message_id)
            .await
            .is_err()
        {
            return server
                .send_error_for(client, origin, ERR_CODE_UNAVAILABLE, "unpin failed")
                .await;
        }

        let event = if msg.pinned {
            EVENT_CHAT_PINNED
        } else {
            EVENT_CHAT_UNPINNED
        };
        self.broadcast_scope(
            server,
            msg.channel_id,
            event,
            &serde_json::json!({
                "message_id": msg.message_id,
                "channel_id": msg.channel_id,
                "by": client.unique_id(),
            }),
        );
        self.ack_chat_mutation(
            server,
            client,
            msg.ack_requested,
            MSG_CHAT_PIN,
            msg.message_id,
        )
        .await
    }

    /// Handles `MsgChatPins`.
    pub async fn handle_chat_pins(
        &self,
        server: &TcpServer,
        client: &Client,
        origin: MessageType,
        frame: &Frame,
    ) -> Result<(), DispatchError> {
        let msg = match decode::<ChatPins>(Some(frame)) {
            Ok(m) => m,
            Err(err) => {
                return server
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_MALFORMED,
                        &format!("malformed chat_pins: {err}"),
                    )
                    .await;
            }
        };
        if let Err(err) =
            server.require_role_access(client, msg.channel_id, &Capability::READ_HISTORY)
        {
            return server.send_role_error(client, origin, err).await;
        }
        let Some(chat_store) = self.chat_store.as_ref() else {
            return server
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_UNAVAILABLE,
                    "chat store unavailable",
                )
                .await;
        };
        if !self.scope_readable(server, client, msg.channel_id) {
            return server
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_PERMISSION_DENIED,
                    "not a member of this channel",
                )
                .await;
        }
        let member_pub = self.published_key(server, client);
        if member_pub.is_empty() {
            return server
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_PERMISSION_DENIED,
                    "publish an encryption key before reading history",
                )
                .await;
        }
        let pins = match chat_store.chat_pins(msg.channel_id).await {
            Ok(p) => p,
            Err(_) => {
                return server
                    .send_error_for(client, origin, ERR_CODE_UNAVAILABLE, "pins query failed")
                    .await;
            }
        };
        let mut resp = ChatPinsResponse {
            channel_id: msg.channel_id,
            pins: Vec::with_capacity(pins.len()),
            ..Default::default()
        };
        let mut gens = HashSet::new();
        for p in &pins {
            let mut entry = ChatPinEntry {
                message_id: p.message_id,
                pinned_by: p.pinned_by.clone(),
                pinned_at: p.pinned_at.unix_timestamp(),
                message: None,
            };
            if let Some(m) = p.message.as_ref() {
                let hist = chat_history_entry(m, None);
                if hist.key_id != 0 {
                    gens.insert(hist.key_id);
                }
                entry.message = Some(hist);
            }
            resp.pins.push(entry);
        }
        if let Some(keys) = self.chat_keys.as_ref() {
            let (sealed, refused, truncated) = keys
                .scope_key_bundle(msg.channel_id, &member_pub, &gens)
                .await;
            resp.keys = sealed;
            resp.refused = refused;
            resp.truncated = truncated;
        }
        server
            .write_message(client, MSG_CHAT_PINS_RESPONSE, &resp)
            .await
    }

    // --- Reactions (97) ---

    /// Handles `MsgChatReact`.
    pub async fn handle_chat_react(
        &self,
        server: &TcpServer,
        client: &Client,
        origin: MessageType,
        frame: &Frame,
    ) -> Result<(), DispatchError> {
        let msg = match decode::<ChatReact>(Some(frame)) {
            Ok(m) => m,
            Err(err) => {
                return server
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_MALFORMED,
                        &format!("malformed chat_react: {err}"),
                    )
                    .await;
            }
        };
        let Some(chat_store) = self.chat_store.as_ref() else {
            return server
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_UNAVAILABLE,
                    "chat store unavailable",
                )
                .await;
        };
        if client.rules_blocked() {
            return server
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_PERMISSION_DENIED,
                    "accept the server rules before continuing",
                )
                .await;
        }
        if msg.emoji.is_empty() || msg.emoji.chars().count() > 32 {
            return server
                .send_error_for(client, origin, ERR_CODE_MALFORMED, "invalid emoji")
                .await;
        }
        if let Err(retry) = server
            .chat_rate
            .allow_with_retry(&client.unique_id(), Instant::now())
        {
            return server
                .write_message(
                    client,
                    MSG_ERROR,
                    &WireError {
                        code: ERR_CODE_MALFORMED,
                        message: "chat rate limit exceeded".to_string(),
                        origin_type: origin.raw(),
                        retry_after_ms: retry.as_millis().clamp(1, i64::MAX as u128) as i64,
                        ..Default::default()
                    },
                )
                .await;
        }
        let stored = match chat_store.get_chat_message(msg.message_id).await {
            Ok(m) => m,
            Err(_) => {
                return server
                    .send_error_for(client, origin, ERR_CODE_NOT_FOUND, "message not found")
                    .await;
            }
        };
        if self
            .authorize_message_action(
                server,
                client,
                origin,
                stored.as_ref(),
                &Capability::SEND_MESSAGES,
            )
            .await?
            .is_none()
        {
            return Ok(());
        }
        let stored = stored.expect("authorized present");
        let (counts, added) = match chat_store
            .toggle_reaction(msg.message_id, &client.unique_id(), &msg.emoji)
            .await
        {
            Ok(pair) => pair,
            Err(ContentStoreError::ReactionLimit) => {
                return server
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_MALFORMED,
                        noxa_store::ERR_REACTION_LIMIT,
                    )
                    .await;
            }
            Err(_) => {
                return server
                    .send_error_for(client, origin, ERR_CODE_UNAVAILABLE, "reaction failed")
                    .await;
            }
        };
        self.broadcast_scope(
            server,
            stored.channel_id,
            EVENT_CHAT_REACTION,
            &serde_json::json!({
                "message_id": msg.message_id,
                "channel_id": stored.channel_id,
                "reactions": counts,
                "by": client.unique_id(),
                "added": added,
                "emoji": msg.emoji,
            }),
        );
        self.ack_chat_mutation(
            server,
            client,
            msg.ack_requested,
            MSG_CHAT_REACT,
            msg.message_id,
        )
        .await
    }

    async fn ack_chat_mutation(
        &self,
        server: &TcpServer,
        client: &Client,
        requested: bool,
        operation: MessageType,
        message_id: i64,
    ) -> Result<(), DispatchError> {
        if !requested {
            return Ok(());
        }
        server
            .write_committed_reply(
                client,
                MSG_CHAT_MUTATION_SAVED,
                &ChatMutationSaved {
                    operation,
                    message_id,
                },
            )
            .await
    }

    // --- Typing (120) + DM Receipts (124) ---

    /// Handles `MsgTyping`.
    pub async fn handle_typing(
        &self,
        server: &TcpServer,
        client: &Client,
        origin: MessageType,
        frame: &Frame,
    ) -> Result<(), DispatchError> {
        let msg = match decode::<Typing>(Some(frame)) {
            Ok(m) => m,
            Err(err) => {
                return server
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_MALFORMED,
                        &format!("malformed typing: {err}"),
                    )
                    .await;
            }
        };
        let evaluator = match server.require_role_session(client) {
            Ok(e) => e,
            Err(err) => return server.send_role_error(client, origin, err).await,
        };
        let Some(bc) = server.deps.broadcast.as_ref() else {
            return server
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_UNAVAILABLE,
                    "broadcast backend unavailable",
                )
                .await;
        };
        if !msg.conversation_id.is_empty() {
            return self.relay_conversation_typing(server, client, &msg).await;
        }
        if msg.to_unique_id.len() > MAX_UNIQUE_ID_BYTES {
            return Ok(());
        }
        let scope_key = if !msg.to_unique_id.is_empty() {
            format!("dm:{}", msg.to_unique_id)
        } else if msg.channel_id != 0 {
            format!("channel:{}", msg.channel_id)
        } else {
            "global".to_string()
        };
        if !self.typing_rate.allow(
            &format!("{}\0{scope_key}", client.unique_id()),
            Instant::now(),
        ) {
            return Ok(());
        }
        let mut data = TypingEvent {
            client_id: client.id(),
            unique_id: client.unique_id(),
            nickname: client.nickname(),
            channel_id: msg.channel_id,
            direct: !msg.to_unique_id.is_empty(),
        };
        if msg.to_unique_id.is_empty() {
            if evaluator
                .evaluate(client.user_id(), msg.channel_id, &Capability::SEND_MESSAGES)
                .allowed
            {
                self.broadcast_scope(server, msg.channel_id, EVENT_TYPING, &data);
            }
            return Ok(());
        }
        data.channel_id = 0;
        if client.user_id() == 0
            && client.device_id().is_empty()
            && msg.to_unique_id != client.unique_id()
            && !self.guest_shares_scope(server, &evaluator, client, &msg.to_unique_id)
        {
            return Ok(());
        }
        let payload = event_envelope(EVENT_TYPING, &data)
            .map_err(|e| DispatchError::Protocol(e.to_string()))?;
        for tc in self.sessions_of(server, &msg.to_unique_id) {
            let _ = bc.broadcast_to_client(&tc.id(), &payload);
        }
        Ok(())
    }

    /// Handles `MsgChatDelivered`.
    pub async fn handle_chat_delivered(
        &self,
        server: &TcpServer,
        client: &Client,
        origin: MessageType,
        frame: &Frame,
    ) -> Result<(), DispatchError> {
        let msg = match decode::<ChatDelivered>(Some(frame)) {
            Ok(m) => m,
            Err(err) => {
                return server
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_MALFORMED,
                        &format!("malformed chat_delivered: {err}"),
                    )
                    .await;
            }
        };
        if msg.client_msg_id.is_empty() {
            return server
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_MALFORMED,
                    "invalid receipt identifier",
                )
                .await;
        }
        if msg.client_msg_id.len() > MAX_CLIENT_MSG_ID_BYTES
            || msg.to_unique_id.len() > MAX_UNIQUE_ID_BYTES
        {
            return server
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_MALFORMED,
                    "receipt identifier too long",
                )
                .await;
        }
        let evaluator = match server.require_role_session(client) {
            Ok(e) => e,
            Err(err) => return server.send_role_error(client, origin, err).await,
        };
        self.ack_spooled(client, &msg.to_unique_id, &msg.client_msg_id)
            .await;
        self.relay_receipt(
            server,
            &evaluator,
            client,
            origin,
            &msg.to_unique_id,
            EVENT_DM_DELIVERED,
            &msg.client_msg_id,
        )
        .await
    }

    /// Handles `MsgChatRead`.
    pub async fn handle_chat_read(
        &self,
        server: &TcpServer,
        client: &Client,
        origin: MessageType,
        frame: &Frame,
    ) -> Result<(), DispatchError> {
        let msg = match decode::<ChatRead>(Some(frame)) {
            Ok(m) => m,
            Err(err) => {
                return server
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_MALFORMED,
                        &format!("malformed chat_read: {err}"),
                    )
                    .await;
            }
        };
        if msg.client_msg_id.is_empty() {
            return server
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_MALFORMED,
                    "invalid receipt identifier",
                )
                .await;
        }
        if msg.client_msg_id.len() > MAX_CLIENT_MSG_ID_BYTES
            || msg.to_unique_id.len() > MAX_UNIQUE_ID_BYTES
        {
            return server
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_MALFORMED,
                    "receipt identifier too long",
                )
                .await;
        }
        let evaluator = match server.require_role_session(client) {
            Ok(e) => e,
            Err(err) => return server.send_role_error(client, origin, err).await,
        };
        if !msg.to_unique_id.is_empty()
            && let Some(hooks) = self.extra_hooks.as_ref()
        {
            hooks.sync_read(
                client,
                ReadMarker {
                    scope: READ_SCOPE_DM.to_string(),
                    id: msg.to_unique_id.clone(),
                    message_id: String::new(),
                },
            );
        }
        self.relay_receipt(
            server,
            &evaluator,
            client,
            origin,
            &msg.to_unique_id,
            EVENT_DM_READ,
            &msg.client_msg_id,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn relay_receipt(
        &self,
        server: &TcpServer,
        evaluator: &RoleEvaluator,
        client: &Client,
        origin: MessageType,
        to_unique_id: &str,
        event_type: &str,
        client_msg_id: &str,
    ) -> Result<(), DispatchError> {
        let Some(bc) = server.deps.broadcast.as_ref() else {
            return server
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_UNAVAILABLE,
                    "broadcast backend unavailable",
                )
                .await;
        };
        if client.user_id() == 0
            && client.device_id().is_empty()
            && to_unique_id != client.unique_id()
            && !self.guest_shares_scope(server, evaluator, client, to_unique_id)
        {
            return Ok(());
        }
        let payload = event_envelope(
            event_type,
            &serde_json::json!({
                "from_unique_id": client.unique_id(),
                "client_id": client.id(),
                "client_msg_id": client_msg_id,
            }),
        )
        .map_err(|e| DispatchError::Protocol(e.to_string()))?;
        for tc in self.sessions_of(server, to_unique_id) {
            let _ = bc.broadcast_to_client(&tc.id(), &payload);
        }
        Ok(())
    }

    // --- Custom Emoji (96 / 272) ---

    /// Handles `MsgEmojiUpload`.
    pub async fn handle_emoji_upload(
        &self,
        server: &TcpServer,
        client: &Client,
        origin: MessageType,
        frame: &Frame,
    ) -> Result<(), DispatchError> {
        let msg = match decode::<EmojiUpload>(Some(frame)) {
            Ok(m) => m,
            Err(err) => {
                return server
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_MALFORMED,
                        &format!("malformed emoji_upload: {err}"),
                    )
                    .await;
            }
        };
        if let Err(err) = server.require_role_access(client, 0, &Capability::MANAGE_EMOJI) {
            return server.send_role_error(client, origin, err).await;
        }
        if !valid_emoji_name(&msg.name) {
            return server
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_MALFORMED,
                    "invalid emoji name (1-32 of a-z 0-9 _ -)",
                )
                .await;
        }
        let (raw, ext, _) = match decode_asset_image_bounded(msg.data_base64.clone()).await {
            Ok(img) => img,
            Err(err) => {
                return server
                    .send_error_for(client, origin, ERR_CODE_MALFORMED, &err.to_string())
                    .await;
            }
        };
        let Some(assets) = self.emoji_store.as_ref() else {
            return server
                .send_error_for(client, origin, ERR_CODE_UNAVAILABLE, "emoji write failed")
                .await;
        };
        let assets_arc = Arc::clone(assets);
        let name_owned = msg.name.clone();
        let file_name = match tokio::task::spawn_blocking(move || {
            assets_arc.write_image("emojis", &name_owned, ext, &raw)
        })
        .await
        {
            Ok(Ok(name)) => name,
            _ => {
                return server
                    .send_error_for(client, origin, ERR_CODE_UNAVAILABLE, "emoji write failed")
                    .await;
            }
        };
        server
            .audit(&client.unique_id(), "emoji_upload", &msg.name, ext)
            .await;
        server.broadcast_event(
            EVENT_EMOJI_ADDED,
            &serde_json::json!({
                "name": msg.name,
                "file_name": file_name,
                "by": client.unique_id(),
            }),
        );
        self.acknowledge_asset(
            server,
            client,
            msg.ack_requested,
            MSG_EMOJI_UPLOAD,
            &msg.name,
            "",
        )
        .await
    }

    /// Handles `MsgEmojiDelete`.
    pub async fn handle_emoji_delete(
        &self,
        server: &TcpServer,
        client: &Client,
        origin: MessageType,
        frame: &Frame,
    ) -> Result<(), DispatchError> {
        let msg = match decode::<EmojiDelete>(Some(frame)) {
            Ok(m) => m,
            Err(err) => {
                return server
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_MALFORMED,
                        &format!("malformed emoji_delete: {err}"),
                    )
                    .await;
            }
        };
        if let Err(err) = server.require_role_access(client, 0, &Capability::MANAGE_EMOJI) {
            return server.send_role_error(client, origin, err).await;
        }
        if !valid_emoji_name(&msg.name) {
            return server
                .send_error_for(client, origin, ERR_CODE_MALFORMED, "invalid emoji name")
                .await;
        }
        let Some(assets) = self.emoji_store.as_ref() else {
            return server
                .send_error_for(client, origin, ERR_CODE_UNAVAILABLE, "emoji delete failed")
                .await;
        };
        let assets_arc = Arc::clone(assets);
        let name_owned = msg.name.clone();
        match tokio::task::spawn_blocking(move || assets_arc.remove_image("emojis", &name_owned))
            .await
        {
            Ok(Ok(_)) => {}
            Ok(Err(ContentStoreError::NotFound)) => {
                return server
                    .send_error_for(client, origin, ERR_CODE_NOT_FOUND, "emoji not found")
                    .await;
            }
            _ => {
                return server
                    .send_error_for(client, origin, ERR_CODE_UNAVAILABLE, "emoji delete failed")
                    .await;
            }
        }
        server
            .audit(&client.unique_id(), "emoji_delete", &msg.name, "")
            .await;
        server.broadcast_event(
            EVENT_EMOJI_REMOVED,
            &serde_json::json!({ "name": msg.name, "by": client.unique_id() }),
        );
        self.acknowledge_asset(
            server,
            client,
            msg.ack_requested,
            MSG_EMOJI_DELETE,
            &msg.name,
            "",
        )
        .await
    }

    /// Handles `MsgEmojiRename`.
    pub async fn handle_emoji_rename(
        &self,
        server: &TcpServer,
        client: &Client,
        origin: MessageType,
        frame: &Frame,
    ) -> Result<(), DispatchError> {
        let msg = match decode::<EmojiRename>(Some(frame)) {
            Ok(m) => m,
            Err(err) => {
                return server
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_MALFORMED,
                        &format!("malformed emoji_rename: {err}"),
                    )
                    .await;
            }
        };
        if let Err(err) = server.require_role_access(client, 0, &Capability::MANAGE_EMOJI) {
            return server.send_role_error(client, origin, err).await;
        }
        if !valid_emoji_name(&msg.name) || !valid_emoji_name(&msg.new_name) {
            return server
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_MALFORMED,
                    "invalid emoji name (1-32 of a-z 0-9 _ -)",
                )
                .await;
        }
        if msg.name == msg.new_name {
            return server
                .send_error_for(client, origin, ERR_CODE_MALFORMED, "new name is the same")
                .await;
        }
        let Some(assets) = self.emoji_store.as_ref() else {
            return server
                .send_error_for(client, origin, ERR_CODE_UNAVAILABLE, "emoji rename failed")
                .await;
        };
        let assets_arc = Arc::clone(assets);
        let name_owned = msg.name.clone();
        let new_name_owned = msg.new_name.clone();
        let file_name = match tokio::task::spawn_blocking(move || {
            assets_arc.rename_image("emojis", &name_owned, &new_name_owned)
        })
        .await
        {
            Ok(Ok(name)) => name,
            Ok(Err(ContentStoreError::NotFound)) => {
                return server
                    .send_error_for(client, origin, ERR_CODE_NOT_FOUND, "emoji not found")
                    .await;
            }
            Ok(Err(ContentStoreError::AlreadyExists)) => {
                return server
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_MALFORMED,
                        "an emoji with that name already exists",
                    )
                    .await;
            }
            _ => {
                return server
                    .send_error_for(client, origin, ERR_CODE_UNAVAILABLE, "emoji rename failed")
                    .await;
            }
        };
        server
            .audit(
                &client.unique_id(),
                "emoji_rename",
                &msg.name,
                &format!("to {}", msg.new_name),
            )
            .await;
        server.broadcast_event(
            EVENT_EMOJI_RENAMED,
            &serde_json::json!({
                "name": msg.name,
                "new_name": msg.new_name,
                "file_name": file_name,
                "by": client.unique_id(),
            }),
        );
        self.acknowledge_asset(
            server,
            client,
            msg.ack_requested,
            MSG_EMOJI_RENAME,
            &msg.name,
            &msg.new_name,
        )
        .await
    }

    /// Handles `MsgEmojiList`.
    pub async fn handle_emoji_list(
        &self,
        server: &TcpServer,
        client: &Client,
        origin: MessageType,
    ) -> Result<(), DispatchError> {
        if let Err(err) = server.require_role_session(client) {
            return server.send_role_error(client, origin, err).await;
        }
        let mut emojis = Vec::new();
        if let Some(assets) = self.emoji_store.as_ref() {
            let assets_arc = Arc::clone(assets);
            if let Ok(Ok(images)) =
                tokio::task::spawn_blocking(move || assets_arc.list_images("emojis")).await
            {
                for image in images {
                    if valid_emoji_name(&image.base) {
                        emojis.push(EmojiEntry {
                            name: image.base,
                            file_name: image.file_name,
                        });
                    }
                }
            }
        }
        server
            .write_message(
                client,
                MSG_EMOJI_LIST_RESPONSE,
                &EmojiListResponse { emojis },
            )
            .await
    }

    /// Handles `MsgEmojiGet`.
    pub async fn handle_emoji_get(
        &self,
        server: &TcpServer,
        client: &Client,
        origin: MessageType,
        frame: &Frame,
    ) -> Result<(), DispatchError> {
        let msg = match decode::<EmojiGet>(Some(frame)) {
            Ok(m) => m,
            Err(err) => {
                return server
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_MALFORMED,
                        &format!("malformed emoji_get: {err}"),
                    )
                    .await;
            }
        };
        if let Err(err) = server.require_role_session(client) {
            return server.send_role_error(client, origin, err).await;
        }
        if !valid_emoji_name(&msg.name) {
            return server
                .send_error_for(client, origin, ERR_CODE_MALFORMED, "invalid emoji name")
                .await;
        }
        if let Some(assets) = self.emoji_store.as_ref() {
            let assets_arc = Arc::clone(assets);
            let name_owned = msg.name.clone();
            if let Ok(Ok((raw, info))) =
                tokio::task::spawn_blocking(move || assets_arc.read_image("emojis", &name_owned))
                    .await
            {
                return server
                    .write_message(
                        client,
                        MSG_EMOJI_DATA,
                        &EmojiData {
                            name: msg.name,
                            data_base64: BASE64_STANDARD.encode(raw),
                            content_type: info.content_type,
                        },
                    )
                    .await;
            }
        }
        server
            .send_error_for(client, origin, ERR_CODE_NOT_FOUND, "emoji not found")
            .await
    }

    async fn acknowledge_asset(
        &self,
        server: &TcpServer,
        client: &Client,
        requested: bool,
        operation: MessageType,
        name: &str,
        new_name: &str,
    ) -> Result<(), DispatchError> {
        if !requested {
            return Ok(());
        }
        server
            .write_committed_reply(
                client,
                MSG_ASSET_MUTATION_SAVED,
                &AssetMutationSaved {
                    operation,
                    client_id: client.id(),
                    name: name.to_string(),
                    new_name: new_name.to_string(),
                },
            )
            .await
    }

    // --- Sealed Server Settings (MOTD / Announcement, chatx.go) ---

    /// Returns a sealed setting `(ciphertext, key_id)`, re-sealing it under the
    /// current global generation if retired or unsealed.
    pub async fn server_setting_sealed_reseal(
        &self,
        key: &str,
    ) -> Result<(String, u32), ContentStoreError> {
        let Some(chat_store) = self.chat_store.as_ref() else {
            return Ok((String::new(), 0));
        };
        let Some(_guard) = self
            .server_text_mu
            .lock_timeout(Duration::from_secs(5))
            .await
        else {
            return Err(ContentStoreError::Unavailable(
                "server text lock timed out".into(),
            ));
        };
        let (v, generation) = chat_store.get_server_setting(key).await?;
        if v.is_empty() {
            return Ok((String::new(), 0));
        }
        let Some(keys) = self.chat_keys.as_ref().filter(|k| k.configured()) else {
            return Err(ContentStoreError::Unavailable(
                ChatKeyError::Unconfigured.to_string(),
            ));
        };
        let (current_id, _) = keys
            .current(GLOBAL_CHAT_SCOPE)
            .await
            .map_err(|e| ContentStoreError::Unavailable(e.to_string()))?;
        if generation == current_id {
            return Ok((v, generation));
        }
        let plain = if generation != 0 {
            keys.open(GLOBAL_CHAT_SCOPE, generation, &v)
                .await
                .map_err(|e| ContentStoreError::Unavailable(e.to_string()))?
        } else {
            v
        };
        let (id, ct) = keys
            .seal(GLOBAL_CHAT_SCOPE, &plain)
            .await
            .map_err(|e| ContentStoreError::Unavailable(e.to_string()))?;
        let _ = chat_store.set_server_setting(key, &ct, id).await;
        Ok((ct, id))
    }

    /// Decrypts a sealed broadcast-text setting (or returns plaintext if `gen == 0`).
    pub async fn server_setting_plain_open(&self, key: &str) -> String {
        let Some(chat_store) = self.chat_store.as_ref() else {
            return String::new();
        };
        let Ok((v, generation)) = chat_store.get_server_setting(key).await else {
            return String::new();
        };
        if v.is_empty() || generation == 0 {
            return v;
        }
        let Some(keys) = self.chat_keys.as_ref() else {
            return String::new();
        };
        keys.open(GLOBAL_CHAT_SCOPE, generation, &v)
            .await
            .unwrap_or_default()
    }

    /// Encrypts operator text under the global scope key (`sealGlobalText`).
    pub async fn seal_global_text(&self, value: &str) -> Result<(String, u32), ContentStoreError> {
        let Some(keys) = self.chat_keys.as_ref().filter(|k| k.configured()) else {
            return Err(ContentStoreError::Unavailable(
                ChatKeyError::Unconfigured.to_string(),
            ));
        };
        keys.ensure_scope(GLOBAL_CHAT_SCOPE)
            .await
            .map_err(|e| ContentStoreError::Unavailable(e.to_string()))?;
        let (id, ct) = keys
            .seal(GLOBAL_CHAT_SCOPE, value)
            .await
            .map_err(|e| ContentStoreError::Unavailable(e.to_string()))?;
        Ok((ct, id))
    }

    /// Stores a server setting (sealing `motd`/`announcement` under global scope),
    /// invalidates filters if `chat_filters`, broadcasts announcements, and audits.
    pub async fn set_server_setting_and_announce(
        &self,
        server: &TcpServer,
        key: &str,
        value: &str,
        actor: &str,
    ) -> Result<(), ContentStoreError> {
        let Some(chat_store) = self.chat_store.as_ref() else {
            return Err(ContentStoreError::Unavailable(
                "chat store unavailable".into(),
            ));
        };
        let _text_guard = if sealed_setting(key) || key == "server_name" || key == "server_rules" {
            Some(
                self.server_text_mu
                    .lock_timeout(Duration::from_secs(5))
                    .await
                    .ok_or_else(|| {
                        ContentStoreError::Unavailable("server text lock timed out".into())
                    })?,
            )
        } else {
            None
        };
        let _filter_guard = if key == CHAT_FILTERS_KEY {
            Some(
                self.chat_filters
                    .write_mu
                    .lock_timeout(Duration::from_secs(5))
                    .await
                    .ok_or_else(|| {
                        ContentStoreError::Unavailable("chat filter lock timed out".into())
                    })?,
            )
        } else {
            None
        };

        let plain_bytes = value.len();
        let (stored_value, key_id) = if sealed_setting(key) && !value.is_empty() {
            self.seal_global_text(value).await?
        } else {
            (value.to_string(), 0u32)
        };
        chat_store
            .set_server_setting(key, &stored_value, key_id)
            .await?;
        if key == CHAT_FILTERS_KEY {
            self.invalidate_filters();
        }
        if key == "announcement" && !stored_value.is_empty() {
            server.broadcast_event(
                EVENT_ANNOUNCEMENT,
                &serde_json::json!({
                    "text": stored_value,
                    "enc": key_id > 0,
                    "key_id": key_id,
                }),
            );
        }
        if !actor.is_empty() {
            server
                .audit(
                    actor,
                    "server_text_set",
                    key,
                    &format!("bytes={plain_bytes} cleared={}", plain_bytes == 0),
                )
                .await;
        }
        Ok(())
    }
}
