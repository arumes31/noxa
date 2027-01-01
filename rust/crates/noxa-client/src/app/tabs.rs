//! Multi-server tabs, bounded event journal & replay, transfer history
//! snapshots, in-place automatic reconnect, and tab-pinned request routing
//! (port of `client/tabs.go`, `client/tabs_reconnect.go`,
//! `client/tab_requests.go`, `client/tab_transfers.go`, and
//! `client/tab_transfer_reconnect.go`).

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Condvar, Mutex, PoisonError, Weak};
use std::thread::ThreadId;

use noxa_netproto::JoinChannel;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use zeroize::Zeroizing;

use crate::login_passwords::LoginPasswords;
use crate::runtime::session_control::join_channel_acknowledged;
use crate::runtime::{ConnConfig, ConnError, ConnManager, ConnectCredentials, EventSink};
use crate::settings::{Bookmark, deserialize_null_default};

use super::App;
use super::assets::apply_avatar_override_on;
use super::files::FtProgress;

/// Maximum buffered state-carrying events per tab (`journalCap`).
pub const JOURNAL_CAP: usize = 2000;

/// Maximum total payload bytes retained in one tab's replay journal (`journalByteCap`, 16 MiB).
pub const JOURNAL_BYTE_CAP: usize = 16 << 20;

/// Maximum completed transfers retained per tab (`recentTransferCount`).
pub const RECENT_TRANSFER_COUNT: usize = 20;

/// Error when a tab was closed before its dial completed (`errTabClosedWhileConnecting`).
pub const ERR_TAB_CLOSED_WHILE_CONNECTING: &str = "the tab was closed while connecting";

/// Error when a tab-bound binding targets an inactive or replaced tab (`requireTabCM`).
pub const ERR_SERVER_TAB_CHANGED: &str = "server tab changed; refresh the editor";

/// Identifies the tab created or recovered by a connection (`ConnectTabResult`).
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConnectTabResult {
    pub tab_id: String,
    pub error: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub terminal: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub warning: String,
}

fn is_false(b: &bool) -> bool {
    !*b
}

/// Tab bar model for one server tab (`TabInfo`).
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TabInfo {
    pub id: String,
    pub addr: String,
    pub nickname: String,
    pub display_name: String,
    pub connected: bool,
    pub active: bool,
    pub unread: usize,
    pub mentions: usize,
}

/// One buffered state-carrying event of a tab (`journalEntry`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JournalEntry {
    pub name: String,
    pub payload: String,
}

/// Shutdown reconnect-jitter advisory emitted for every tab (`tabShutdownHint`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TabShutdownHint {
    pub tab_id: String,
    pub seconds: i64,
    pub reconnect_jitter: i64,
}

/// Everything needed to sign a tab in again in another process.
pub struct SignedInTab {
    pub tab_id: String,
    pub addr: String,
    pub nickname: String,
    pub display_name: String,
    pub bookmark: String,
    /// Voice channel to rejoin, or 0.
    pub channel_id: i64,
    pub connected: bool,
    pub active: bool,
    /// `None` signs in with the active identity.
    pub identity: Option<crate::identity::Identity>,
    pub passwords: LoginPasswords,
    /// `(server, account, token)`; the token is only sent to that server.
    pub resume_token: (String, String, Zeroizing<String>),
}

/// Internal per-tab state guarded by `App::tabs_mu` (`tabState`).
pub(crate) struct TabState {
    pub(crate) cm: Arc<ConnManager>,
    pub(crate) info: TabInfo,
    pub(crate) journal: Vec<JournalEntry>,
    pub(crate) transfers: Vec<FtProgress>,
    pub(crate) bookmark: String,
    pub(crate) replacement: Option<Box<TabState>>,
    pub(crate) reconnect_allowed: bool,
    pub(crate) reconnect_suppressed: bool,
    pub(crate) last_voice_channel: i64,
    pub(crate) login_passwords: Option<LoginPasswords>,
}

impl TabState {
    pub(crate) fn new(id: String, cm: Arc<ConnManager>) -> Self {
        Self {
            cm,
            info: TabInfo {
                id,
                ..Default::default()
            },
            journal: Vec::new(),
            transfers: Vec::new(),
            bookmark: String::new(),
            replacement: None,
            reconnect_allowed: false,
            reconnect_suppressed: false,
            last_voice_channel: 0,
            login_passwords: None,
        }
    }

    /// Retains one entry per transfer ID plus at most [`RECENT_TRANSFER_COUNT`]
    /// finished transfers (`tabState.recordTransfer`).
    pub(crate) fn record_transfer(&mut self, progress: FtProgress) {
        if progress.id.is_empty() {
            return;
        }
        self.transfers.retain(|prev| prev.id != progress.id);
        self.transfers.push(progress);
        let mut finished = self
            .transfers
            .iter()
            .filter(|p| p.status != "active")
            .count();
        self.transfers.retain(|p| {
            if p.status != "active" && finished > RECENT_TRANSFER_COUNT {
                finished -= 1;
                return false;
            }
            true
        });
    }

    /// Snapshots transfer rows into an immutable `"ft_snapshot"` journal entry
    /// (`tabState.transferSnapshot`).
    pub(crate) fn transfer_snapshot(&self) -> JournalEntry {
        let payload = serde_json::to_string(&json!({ "transfers": self.transfers }))
            .unwrap_or_else(|_| r#"{"transfers":[]}"#.to_owned());
        JournalEntry {
            name: "ft_snapshot".to_owned(),
            payload,
        }
    }

    /// Copies transfer rows (marking active transfers canceled) and completed
    /// download folders from `source` into `self` (`inheritTransferHistory`).
    pub(crate) fn inherit_transfer_history(&mut self, source: &TabState) {
        for mut progress in source.transfers.iter().cloned() {
            if progress.status == "active" {
                progress.status = "canceled".to_owned();
                progress.error = "connection lost during transfer".to_owned();
                progress.bytes_per_sec = 0;
            }
            self.record_transfer(progress);
        }
        self.cm.inherit_downloads_from(&source.cm);
    }
}

/// Drops the oldest journal entries beyond [`JOURNAL_CAP`] or
/// [`JOURNAL_BYTE_CAP`], always retaining the newest entry as well as the
/// latest `"snapshot"` (and latest `"subscriptions"` / `"server_rules"`)
/// state entries so tab activation can reconstruct the tree (`trimJournal`).
pub fn trim_journal(journal: Vec<JournalEntry>) -> Vec<JournalEntry> {
    if journal.len() <= JOURNAL_CAP
        && journal
            .iter()
            .try_fold(0usize, |acc, e| acc.checked_add(e.payload.len()))
            .is_some_and(|total| total <= JOURNAL_BYTE_CAP)
    {
        return journal;
    }
    // Select the latest sticky base-state entries independently of the tail
    // boundary so reserving space for one sticky entry can never evict another.
    let mut required: Vec<usize> = Vec::with_capacity(4);
    for sticky_name in ["snapshot", "subscriptions", "server_rules"] {
        if let Some(idx) = journal.iter().rposition(|e| e.name == sticky_name) {
            required.push(idx);
        }
    }
    if let Some(last) = journal.len().checked_sub(1)
        && !required.contains(&last)
    {
        required.push(last);
    }

    let mut keep_flags = vec![false; journal.len()];
    let mut kept_bytes = 0usize;
    for &idx in &required {
        keep_flags[idx] = true;
        kept_bytes = kept_bytes.saturating_add(journal[idx].payload.len());
    }
    let mut kept_count = required.len();

    for idx in (0..journal.len()).rev() {
        if keep_flags[idx] {
            continue;
        }
        if kept_count >= JOURNAL_CAP {
            break;
        }
        let next_bytes = kept_bytes.saturating_add(journal[idx].payload.len());
        if next_bytes > JOURNAL_BYTE_CAP {
            break;
        }
        keep_flags[idx] = true;
        kept_count += 1;
        kept_bytes = next_bytes;
    }

    journal
        .into_iter()
        .enumerate()
        .filter_map(|(idx, entry)| keep_flags[idx].then_some(entry))
        .collect()
}

/// Recognizes an exact Unicode case-insensitive `@nickname` mention terminated
/// by whitespace, punctuation, or end-of-text (`containsMention`).
#[must_use]
pub fn contains_mention(text: &str, nickname: &str) -> bool {
    if nickname.is_empty() {
        return false;
    }
    let nick_chars: Vec<char> = nickname.chars().collect();
    let nick_len = nick_chars.len();
    let text_chars: Vec<char> = text.chars().collect();
    for (idx, &c) in text_chars.iter().enumerate() {
        if c != '@' {
            continue;
        }
        let start = idx + 1;
        let end = start + nick_len;
        if end > text_chars.len() {
            continue;
        }
        let candidate: String = text_chars[start..end].iter().collect();
        if !unicode_equal_fold(&candidate, nickname) {
            continue;
        }
        if end == text_chars.len() {
            return true;
        }
        let next = text_chars[end];
        if !next.is_alphabetic() && !next.is_numeric() && next != '_' && next != '-' {
            return true;
        }
    }
    false
}

/// Case-insensitive Unicode equality approximating Go's `strings.EqualFold`.
fn unicode_equal_fold(a: &str, b: &str) -> bool {
    a.to_lowercase() == b.to_lowercase()
}

/// Parses a `"server_shutdown_scheduled"` event into a bounded
/// [`TabShutdownHint`] (clamping `reconnect_jitter` to 60s) (`shutdownHint`).
#[must_use]
pub fn shutdown_hint(tab_id: &str, text: &str) -> Option<TabShutdownHint> {
    if !text.contains("\"server_shutdown_scheduled\"") {
        return None;
    }
    #[derive(Deserialize)]
    struct Env {
        #[serde(rename = "type", default)]
        kind: String,
        #[serde(default)]
        data: EnvData,
    }
    #[derive(Default, Deserialize)]
    struct EnvData {
        #[serde(default)]
        seconds: i64,
        #[serde(default)]
        reconnect_jitter: i64,
    }
    let env: Env = serde_json::from_str(text).ok()?;
    if env.kind != "server_shutdown_scheduled" || env.data.reconnect_jitter <= 0 {
        return None;
    }
    Some(TabShutdownHint {
        tab_id: tab_id.to_owned(),
        seconds: env.data.seconds,
        reconnect_jitter: env.data.reconnect_jitter.min(60),
    })
}

/// Reports whether an event suppresses automatic reconnect (server kick or ban
/// of `client_id`) (`tabReconnectSuppressed`).
#[must_use]
pub fn tab_reconnect_suppressed(name: &str, payload: &str, client_id: &str) -> bool {
    if name != "event" || client_id.is_empty() {
        return false;
    }
    #[derive(Deserialize)]
    struct Env {
        #[serde(rename = "type", default)]
        kind: String,
        #[serde(default)]
        data: KickData,
    }
    #[derive(Default, Deserialize)]
    struct KickData {
        #[serde(default)]
        client_id: String,
        #[serde(default)]
        from_server: bool,
        #[serde(default)]
        ban: bool,
    }
    let Ok(env) = serde_json::from_str::<Env>(payload) else {
        return false;
    };
    env.kind == "kicked"
        && env.data.client_id == client_id
        && (env.data.from_server || env.data.ban)
}

/// Updates `last_voice_channel` from a tree snapshot or membership event
/// (`rememberReconnectChannel` in `client/tabs_reconnect.go`).
pub fn remember_reconnect_channel(
    last_voice_channel: &mut i64,
    name: &str,
    payload: &str,
    client_id: &str,
) {
    if client_id.is_empty() {
        return;
    }
    if name == "snapshot" {
        #[derive(Deserialize)]
        struct Snapshot {
            #[serde(default, deserialize_with = "deserialize_null_default")]
            root_channels: Vec<ChannelNode>,
            #[serde(default, deserialize_with = "deserialize_null_default")]
            unassigned_clients: Vec<ClientEntry>,
        }
        #[derive(Deserialize)]
        struct ChannelNode {
            #[serde(default, deserialize_with = "deserialize_null_default")]
            clients: Vec<ClientEntry>,
            #[serde(default, deserialize_with = "deserialize_null_default")]
            children: Vec<ChannelNode>,
        }
        #[derive(Deserialize)]
        struct ClientEntry {
            #[serde(default)]
            client_id: String,
            #[serde(default)]
            channel_id: i64,
        }
        fn visit(nodes: &[ChannelNode], client_id: &str, out: &mut i64) {
            for node in nodes {
                for m in &node.clients {
                    if m.client_id == client_id {
                        *out = m.channel_id;
                    }
                }
                visit(&node.children, client_id, out);
            }
        }
        if let Ok(snap) = serde_json::from_str::<Snapshot>(payload) {
            visit(&snap.root_channels, client_id, last_voice_channel);
            for m in &snap.unassigned_clients {
                if m.client_id == client_id {
                    *last_voice_channel = 0;
                }
            }
        }
    } else if name == "event" {
        #[derive(Deserialize)]
        struct Env {
            #[serde(rename = "type", default)]
            kind: String,
            #[serde(default)]
            data: EventData,
        }
        #[derive(Default, Deserialize)]
        struct EventData {
            #[serde(default)]
            client_id: String,
            #[serde(default)]
            channel_id: i64,
            #[serde(default)]
            channel_ids: Vec<i64>,
        }
        let Ok(env) = serde_json::from_str::<Env>(payload) else {
            return;
        };
        match env.kind.as_str() {
            "user_moved" => {
                if env.data.client_id == client_id {
                    *last_voice_channel = env.data.channel_id;
                }
            }
            "kicked" => {
                if env.data.client_id == client_id {
                    *last_voice_channel = 0;
                }
            }
            "channel_deleted"
                if env.data.channel_id == *last_voice_channel
                    || env.data.channel_ids.contains(last_voice_channel) =>
            {
                *last_voice_channel = 0;
            }
            _ => {}
        }
    }
}

fn count_badge(info: &mut TabInfo, event_json: &str, nickname: &str) -> bool {
    #[derive(Deserialize)]
    struct Env {
        #[serde(rename = "type", default)]
        kind: String,
        #[serde(default)]
        data: ChatData,
    }
    #[derive(Default, Deserialize)]
    struct ChatData {
        #[serde(default)]
        text: String,
    }
    let Ok(env) = serde_json::from_str::<Env>(event_json) else {
        return false;
    };
    if env.kind != "chat" {
        return false;
    }
    info.unread = info.unread.saturating_add(1);
    if !nickname.is_empty() && contains_mention(&env.data.text, nickname) {
        info.mentions = info.mentions.saturating_add(1);
        return true;
    }
    false
}

/// `EventSink` routing a `ConnManager`'s events through `App::relay_tab_event_from`
/// (`tabSink` in `client/tabs.go`).
pub(crate) struct TabSink {
    app: Weak<App>,
    tab_id: String,
    owner: Mutex<Weak<ConnManager>>,
}

impl TabSink {
    pub(crate) fn new(app: Weak<App>, tab_id: String) -> Arc<Self> {
        Arc::new(Self {
            app,
            tab_id,
            owner: Mutex::new(Weak::new()),
        })
    }

    pub(crate) fn set_owner(&self, cm: &Arc<ConnManager>) {
        *self.owner.lock().unwrap_or_else(PoisonError::into_inner) = Arc::downgrade(cm);
    }
}

impl EventSink for TabSink {
    fn emit(&self, name: &str, payload: Value) {
        let Some(app) = self.app.upgrade() else {
            return;
        };
        let owner = self
            .owner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .upgrade();
        app.relay_tab_event_from(&self.tab_id, owner.as_ref(), name, payload);
    }
}

type PublishTask = Box<dyn FnOnce(&App) + Send>;

#[derive(Default)]
struct PublishSeqState {
    owner: Option<ThreadId>,
    queue: VecDeque<PublishTask>,
}

/// Serializes tab activation and event publication across threads without ever
/// holding a mutex while invoking external [`EventSink`] or [`DesktopHooks`]
/// callbacks. Same-thread re-entrant callbacks enqueue in FIFO order instead
/// of deadlocking.
#[derive(Default)]
pub(crate) struct PublishSequencer {
    state: Mutex<PublishSeqState>,
    cvar: Condvar,
}

impl PublishSequencer {
    pub(crate) fn serialize<R, F>(&self, app: &App, commit: F) -> R
    where
        F: FnOnce() -> (R, Option<PublishTask>),
    {
        let me = std::thread::current().id();
        let reentrant = {
            let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            while let Some(owner) = st.owner {
                if owner == me {
                    break;
                }
                st = self.cvar.wait(st).unwrap_or_else(PoisonError::into_inner);
            }
            if st.owner == Some(me) {
                true
            } else {
                st.owner = Some(me);
                false
            }
        };

        if reentrant {
            let (ret, task) = commit();
            if let Some(task) = task {
                let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
                st.queue.push_back(task);
            }
            return ret;
        }

        struct OwnerGuard<'a>(&'a PublishSequencer);
        impl Drop for OwnerGuard<'_> {
            fn drop(&mut self) {
                let mut st = self.0.state.lock().unwrap_or_else(PoisonError::into_inner);
                st.owner = None;
                self.0.cvar.notify_all();
            }
        }
        let _owner = OwnerGuard(self);

        let (ret, task) = commit();
        if let Some(task) = task {
            task(app);
        }
        loop {
            let next = {
                let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
                st.queue.pop_front()
            };
            match next {
                Some(task) => task(app),
                None => break,
            }
        }
        ret
    }
}

#[derive(Default)]
pub(crate) struct TabsState {
    pub(crate) tabs: HashMap<String, TabState>,
    pub(crate) reserved_ids: HashSet<String>,
    pub(crate) order: Vec<String>,
    pub(crate) active_id: String,
    pub(crate) activation_generation: u64,
}

impl App {
    /// Captures the active manager only if `tab_id` is currently active and
    /// owns the active manager (`requireTabCM` in `client/tab_requests.go`).
    pub fn require_tab_cm(&self, tab_id: &str) -> Result<Arc<ConnManager>, String> {
        let active_cm = self.cm_load();
        let st = self.tabs_mu.lock().unwrap_or_else(PoisonError::into_inner);
        let tab = st.tabs.get(tab_id);
        let valid = !tab_id.is_empty()
            && tab_id == st.active_id
            && tab.is_some_and(|t| {
                active_cm
                    .as_ref()
                    .is_some_and(|cur| Arc::ptr_eq(&t.cm, cur))
            });
        if !valid {
            return Err(ERR_SERVER_TAB_CHANGED.to_owned());
        }
        Ok(Arc::clone(&tab.expect("checked valid").cm))
    }

    fn next_unused_tab_id_locked(&self, st: &TabsState) -> String {
        loop {
            let candidate = format!("tab-{}", self.next_tab_seq());
            if !st.tabs.contains_key(&candidate) && !st.reserved_ids.contains(&candidate) {
                return candidate;
            }
        }
    }

    /// Registers a pre-built `ConnManager` as a new tab and optionally
    /// activates it (useful for tests and custom transport setups).
    pub fn register_tab_with_cm(
        &self,
        cm: Arc<ConnManager>,
        addr: &str,
        nickname: &str,
        bookmark: &str,
        activate: bool,
    ) -> String {
        let connected = cm.connected();
        let requested = cm.tab_id().to_owned();
        let id = {
            let mut st = self.tabs_mu.lock().unwrap_or_else(PoisonError::into_inner);
            let id = if !requested.is_empty()
                && !st.tabs.contains_key(&requested)
                && !st.reserved_ids.contains(&requested)
            {
                if let Some(n) = requested
                    .strip_prefix("tab-")
                    .and_then(|s| s.parse::<u64>().ok())
                {
                    self.bump_tab_seq_at_least(n);
                }
                requested
            } else {
                self.next_unused_tab_id_locked(&st)
            };
            let mut ts = TabState::new(id.clone(), cm);
            ts.info.addr = addr.to_owned();
            ts.info.nickname = nickname.to_owned();
            ts.info.connected = connected;
            ts.bookmark = bookmark.to_owned();
            st.tabs.insert(id.clone(), ts);
            st.order.push(id.clone());
            id
        };
        if activate {
            self.activate(&id);
        }
        id
    }

    /// Returns the `ConnManager` registered under `tab_id`, regardless of
    /// whether it is active.
    #[must_use]
    pub fn tab_cm_by_id(&self, tab_id: &str) -> Option<Arc<ConnManager>> {
        let st = self.tabs_mu.lock().unwrap_or_else(PoisonError::into_inner);
        st.tabs.get(tab_id).map(|t| Arc::clone(&t.cm))
    }

    /// Whether the server sent the user away, so the tab must stay disconnected.
    #[must_use]
    pub fn tab_sent_away(&self, tab_id: &str) -> bool {
        let st = self.tabs_mu.lock().unwrap_or_else(PoisonError::into_inner);
        st.tabs.get(tab_id).is_some_and(|t| t.reconnect_suppressed)
    }

    /// Returns all registered tab `ConnManager`s including pending reconnect
    /// replacements (detached snapshot).
    #[must_use]
    pub fn all_tab_managers(&self) -> Vec<Arc<ConnManager>> {
        let st = self.tabs_mu.lock().unwrap_or_else(PoisonError::into_inner);
        let mut out = Vec::with_capacity(st.tabs.len());
        for t in st.tabs.values() {
            out.push(Arc::clone(&t.cm));
            if let Some(ref rep) = t.replacement {
                out.push(Arc::clone(&rep.cm));
            }
        }
        out
    }

    /// Returns `(active_id, has_tab_cm, cm_matches_active, activation_gen)`
    /// for [`crate::e2ee::DmHistoryHost`].
    pub(crate) fn tab_dm_snapshot(
        &self,
        tab_id: &str,
        active_cm: &Option<Arc<ConnManager>>,
    ) -> (String, bool, bool, u64) {
        let st = self.tabs_mu.lock().unwrap_or_else(PoisonError::into_inner);
        let tab_cm = st.tabs.get(tab_id).map(|t| &t.cm);
        let has_cm = tab_cm.is_some();
        let matches =
            tab_cm.is_some_and(|cm| active_cm.as_ref().is_some_and(|cur| Arc::ptr_eq(cm, cur)));
        (
            st.active_id.clone(),
            has_cm,
            matches,
            st.activation_generation,
        )
    }

    /// Relays a tab event from `owner` (`relayTabEventFrom` in `client/tabs.go`).
    pub fn relay_tab_event_from(
        &self,
        tab_id: &str,
        owner: Option<&Arc<ConnManager>>,
        name: &str,
        payload: Value,
    ) {
        // Snapshot manager metadata BEFORE locking tabs_mu to preserve lock order.
        let cm = match owner {
            Some(o) => Some(Arc::clone(o)),
            None => self.tab_cm_by_id(tab_id),
        };
        let (nickname, client_id) = match cm {
            Some(ref m) => {
                let snap = m.session_snapshot();
                (snap.nickname, snap.client_id)
            }
            None => (String::new(), String::new()),
        };

        let text = match &payload {
            Value::String(s) => s.clone(),
            other => other.to_string(),
        };

        let (active, generation, provisional, mention, suppressed, owner_ptr) = {
            let mut st = self.tabs_mu.lock().unwrap_or_else(PoisonError::into_inner);
            let mut active = st.active_id == tab_id;
            let generation = st.activation_generation;
            let Some(reg) = st.tabs.get_mut(tab_id) else {
                return;
            };
            let registered_ptr = Arc::as_ptr(&reg.cm) as usize;
            let mut provisional = false;
            let target: &mut TabState = if let Some(o) = owner
                && !Arc::ptr_eq(&reg.cm, o)
            {
                let matches_rep = reg
                    .replacement
                    .as_ref()
                    .is_some_and(|r| Arc::ptr_eq(&r.cm, o));
                if !matches_rep {
                    return;
                }
                provisional = true;
                active = false;
                reg.replacement.as_mut().expect("checked replacement")
            } else {
                reg
            };
            if name == "disconnected" {
                target.info.connected = false;
                target.reconnect_allowed = !target.reconnect_suppressed;
            }
            remember_reconnect_channel(&mut target.last_voice_channel, name, &text, &client_id);
            let suppressed = tab_reconnect_suppressed(name, &text, &client_id);
            if suppressed {
                target.reconnect_suppressed = true;
                target.reconnect_allowed = false;
            }
            let mut mention = false;
            match name {
                "ft_progress" => {
                    if let Ok(progress) = serde_json::from_value::<FtProgress>(payload.clone()) {
                        target.record_transfer(progress);
                    }
                }
                "snapshot" => {
                    let latest_subs = target
                        .journal
                        .iter()
                        .rfind(|e| e.name == "subscriptions")
                        .cloned();
                    let latest_rules = target
                        .journal
                        .iter()
                        .rfind(|e| e.name == "server_rules")
                        .cloned();
                    target.journal.clear();
                    target.journal.push(JournalEntry {
                        name: name.to_owned(),
                        payload: text.clone(),
                    });
                    if let Some(subs) = latest_subs {
                        target.journal.push(subs);
                    }
                    if let Some(rules) = latest_rules {
                        target.journal.push(rules);
                    }
                }
                "subscriptions" | "server_rules" => {
                    target.journal.retain(|e| e.name != name);
                    target.journal.push(JournalEntry {
                        name: name.to_owned(),
                        payload: text.clone(),
                    });
                    target.journal = trim_journal(std::mem::take(&mut target.journal));
                }
                "event" => {
                    target.journal.push(JournalEntry {
                        name: name.to_owned(),
                        payload: text.clone(),
                    });
                    target.journal = trim_journal(std::mem::take(&mut target.journal));
                    if !active {
                        mention = count_badge(&mut target.info, &text, &nickname);
                    }
                }
                _ => {}
            }
            if suppressed && provisional {
                // Also mark the registered tab suppressed.
                if let Some(reg_again) = st.tabs.get_mut(tab_id) {
                    reg_again.reconnect_suppressed = true;
                    reg_again.reconnect_allowed = false;
                }
            }
            (
                active,
                generation,
                provisional,
                mention,
                suppressed,
                registered_ptr,
            )
        };

        if name == "event"
            && !provisional
            && let Some(hint) = shutdown_hint(tab_id, &text)
            && let Ok(val) = serde_json::to_value(hint)
        {
            self.emit_plain("tab_shutdown_hint", val);
        }
        if suppressed {
            let tab_id_owned = tab_id.to_owned();
            self.publish_seq.serialize(self, || {
                let current = {
                    let st = self.tabs_mu.lock().unwrap_or_else(PoisonError::into_inner);
                    st.tabs
                        .get(&tab_id_owned)
                        .is_some_and(|t| Arc::as_ptr(&t.cm) as usize == owner_ptr)
                };
                let task: Option<PublishTask> = current.then(|| {
                    Box::new(move |app: &App| {
                        app.emit_plain("tab_reconnect_disabled", Value::String(tab_id_owned));
                    }) as PublishTask
                });
                ((), task)
            });
        }
        if provisional {
            return;
        }
        if name == "disconnected" {
            let tab_id_owned = tab_id.to_owned();
            let name_owned = name.to_owned();
            self.publish_seq.serialize(self, || {
                let (current, selected, allowed) = {
                    let st = self.tabs_mu.lock().unwrap_or_else(PoisonError::into_inner);
                    match st.tabs.get(&tab_id_owned) {
                        Some(t) if Arc::as_ptr(&t.cm) as usize == owner_ptr => {
                            (true, st.active_id == tab_id_owned, t.reconnect_allowed)
                        }
                        _ => (false, false, false),
                    }
                };
                let task: Option<PublishTask> = current.then(|| {
                    Box::new(move |app: &App| {
                        if selected {
                            app.desktop_hooks.set_tray_connected(false);
                            app.emit_plain(&name_owned, payload);
                        }
                        if allowed {
                            app.emit_plain("tab_disconnected", Value::String(tab_id_owned));
                        }
                        app.emit_tabs_update();
                    }) as PublishTask
                });
                ((), task)
            });
            return;
        }
        if mention {
            self.desktop_hooks.flash_window();
            self.desktop_hooks.add_tray_mention();
        }
        if active {
            let tab_id_owned = tab_id.to_owned();
            let name_owned = name.to_owned();
            self.publish_seq.serialize(self, || {
                let still_active = {
                    let st = self.tabs_mu.lock().unwrap_or_else(PoisonError::into_inner);
                    st.active_id == tab_id_owned
                        && st.activation_generation == generation
                        && st
                            .tabs
                            .get(&tab_id_owned)
                            .is_some_and(|t| Arc::as_ptr(&t.cm) as usize == owner_ptr)
                };
                let task: Option<PublishTask> = still_active.then(|| {
                    Box::new(move |app: &App| {
                        app.emit_plain(&name_owned, payload);
                    }) as PublishTask
                });
                ((), task)
            });
            return;
        }
        if !matches!(
            name,
            "snapshot" | "subscriptions" | "server_rules" | "event"
        ) {
            return;
        }
        self.emit_tabs_update();
    }

    /// Emits `"tab_update"` with the current tab list (`emitTabsUpdate`).
    pub fn emit_tabs_update(&self) {
        if let Ok(val) = serde_json::to_value(self.list_tabs()) {
            self.emit_plain("tab_update", val);
        }
    }

    /// Returns the tab bar model in tab order (`ListTabs`).
    #[must_use]
    pub fn list_tabs(&self) -> Vec<TabInfo> {
        let (ordered, active_id) = {
            let st = self.tabs_mu.lock().unwrap_or_else(PoisonError::into_inner);
            let list: Vec<(TabInfo, Arc<ConnManager>)> = st
                .order
                .iter()
                .filter_map(|id| st.tabs.get(id).map(|t| (t.info.clone(), Arc::clone(&t.cm))))
                .collect();
            (list, st.active_id.clone())
        };
        let mut out = Vec::with_capacity(ordered.len());
        for (mut info, cm) in ordered {
            info.active = info.id == active_id;
            let snap = cm.session_snapshot();
            info.connected = snap.connected;
            info.display_name = snap.nickname.clone();
            if info.addr.is_empty() {
                info.addr = snap.addr;
            }
            if info.nickname.is_empty() {
                info.nickname = snap.nickname;
            }
            out.push(info);
        }
        out
    }

    /// Switches the active tab and replays its journaled state (`SetActiveTab`).
    pub fn set_active_tab(&self, tab_id: &str) {
        self.activate(tab_id);
    }

    pub(crate) fn activate(&self, tab_id: &str) {
        let tab_id_owned = tab_id.to_owned();
        self.publish_seq.serialize(self, || {
            let committed = {
                let mut st = self.tabs_mu.lock().unwrap_or_else(PoisonError::into_inner);
                self.activate_locked(&mut st, &tab_id_owned)
            };
            let task: Option<PublishTask> = committed.map(|(active_cm, journal, generation)| {
                Box::new(move |app: &App| {
                    app.finish_activate_serialized(
                        &tab_id_owned,
                        active_cm.as_ref(),
                        &journal,
                        generation,
                    );
                }) as PublishTask
            });
            ((), task)
        });
    }

    pub(crate) fn activate_locked(
        &self,
        st: &mut TabsState,
        tab_id: &str,
    ) -> Option<(Option<Arc<ConnManager>>, Vec<JournalEntry>, u64)> {
        if !tab_id.is_empty() && !st.tabs.contains_key(tab_id) {
            return None;
        }
        st.activation_generation = st.activation_generation.wrapping_add(1);
        let generation = st.activation_generation;
        st.active_id = tab_id.to_owned();
        if let Some(ts) = st.tabs.get_mut(tab_id) {
            let cm = Arc::clone(&ts.cm);
            self.cm_store(Some(Arc::clone(&cm)));
            ts.info.unread = 0;
            ts.info.mentions = 0;
            let mut journal = ts.journal.clone();
            journal.push(ts.transfer_snapshot());
            Some((Some(cm), journal, generation))
        } else {
            self.cm_store(None);
            Some((None, Vec::new(), generation))
        }
    }

    fn is_current_activation(&self, generation: u64) -> bool {
        let st = self.tabs_mu.lock().unwrap_or_else(PoisonError::into_inner);
        st.activation_generation == generation
    }

    fn finish_activate_serialized(
        &self,
        tab_id: &str,
        active_cm: Option<&Arc<ConnManager>>,
        journal: &[JournalEntry],
        generation: u64,
    ) {
        if !self.is_current_activation(generation) {
            return;
        }
        self.apply_active_tab_hotkeys();
        self.desktop_hooks
            .set_tray_connected(active_cm.is_some_and(|cm| cm.connected()));
        self.desktop_hooks.clear_tray_mentions();
        self.emit_plain("tab_reset", Value::String(tab_id.to_owned()));
        if let Some(cm) = active_cm
            && let Ok(id) = cm.identity()
            && let Ok(uid) = id.unique_id()
        {
            self.emit_plain(
                "tab_identity",
                json!({ "tab_id": tab_id, "identity_uid": uid }),
            );
        }
        for entry in journal {
            if !self.is_current_activation(generation) {
                return;
            }
            self.emit_plain(&entry.name, Value::String(entry.payload.clone()));
        }
        if !self.is_current_activation(generation) {
            return;
        }
        self.emit_plain("tab_replay_done", Value::String(tab_id.to_owned()));
        self.emit_tabs_update();
    }

    /// Resolves the unique bookmark matching `(name, addr, nickname)`.
    /// Ambiguous matches return `None` so foreign hotkey profiles or avatar
    /// overrides are never applied (`lookupBookmark`).
    #[must_use]
    pub fn lookup_bookmark(&self, name: &str, addr: &str, nickname: &str) -> Option<Bookmark> {
        let settings = self.get_settings();
        let mut matched: Option<Bookmark> = None;
        for b in settings.bookmarks {
            if b.addr != addr {
                continue;
            }
            if !name.is_empty() {
                if b.name != name {
                    continue;
                }
            } else if b.nickname != nickname && b.nickname_override != nickname {
                continue;
            }
            if matched.is_some() {
                return None;
            }
            matched = Some(b);
        }
        matched
    }

    fn apply_active_tab_hotkeys(&self) {
        let (bookmark, addr, nickname) = {
            let st = self.tabs_mu.lock().unwrap_or_else(PoisonError::into_inner);
            match st.tabs.get(&st.active_id) {
                Some(ts) => (
                    ts.bookmark.clone(),
                    ts.info.addr.clone(),
                    ts.info.nickname.clone(),
                ),
                None => (String::new(), String::new(), String::new()),
            }
        };
        let profile = self
            .lookup_bookmark(&bookmark, &addr, &nickname)
            .map(|b| b.profile)
            .unwrap_or_default();
        self.desktop_hooks.apply_hotkey_profile(&profile);
    }

    fn build_tab_manager(
        self: &Arc<Self>,
        id: &str,
        identity: Option<crate::identity::Identity>,
    ) -> Arc<ConnManager> {
        let settings = self.get_settings();
        let sink = TabSink::new(Arc::downgrade(self), id.to_owned());
        let app_weak = Arc::downgrade(self);
        let app_weak2 = Arc::downgrade(self);
        let cfg = ConnConfig {
            tab_id: id.to_owned(),
            sink: Some(Arc::clone(&sink) as Arc<dyn EventSink>),
            known_servers: self.known_servers.clone(),
            allow_plaintext: settings.allow_plaintext,
            quic_dialer: self.quic_dialer.clone(),
            srv_lookup: self.srv_lookup.clone(),
            identity,
            lobby_privacy_preference: Some(Arc::new(move || {
                app_weak
                    .upgrade()
                    .is_some_and(|a| a.get_settings().hide_lobby_presence)
            })),
            quic_disabled: Some(Arc::new(move || {
                app_weak2
                    .upgrade()
                    .is_some_and(|a| a.get_settings().disable_quic)
            })),
            ..Default::default()
        };
        let cm = ConnManager::new(cfg);
        sink.set_owner(&cm);
        cm
    }

    fn new_identity_tab(
        self: &Arc<Self>,
        identity: Option<crate::identity::Identity>,
    ) -> Result<(String, Arc<ConnManager>), String> {
        let id_val = match identity {
            Some(identity) => identity,
            None => self.active_identity()?,
        };
        let tab_id = {
            let mut st = self.tabs_mu.lock().unwrap_or_else(PoisonError::into_inner);
            if self.is_quitting() {
                return Err("application is shutting down".to_owned());
            }
            let id = self.next_unused_tab_id_locked(&st);
            st.reserved_ids.insert(id.clone());
            id
        };
        struct ReserveGuard<'a> {
            app: &'a App,
            tab_id: Option<String>,
        }
        impl Drop for ReserveGuard<'_> {
            fn drop(&mut self) {
                if let Some(id) = self.tab_id.take() {
                    let mut st = self
                        .app
                        .tabs_mu
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner);
                    st.reserved_ids.remove(&id);
                }
            }
        }
        let mut reserve_guard = ReserveGuard {
            app: self,
            tab_id: Some(tab_id.clone()),
        };
        let cm = self.build_tab_manager(&tab_id, Some(id_val));
        let ts = TabState::new(tab_id.clone(), Arc::clone(&cm));
        let mut st = self.tabs_mu.lock().unwrap_or_else(PoisonError::into_inner);
        st.reserved_ids.remove(&tab_id);
        reserve_guard.tab_id = None;
        if self.is_quitting() {
            return Err("application is shutting down".to_owned());
        }
        st.tabs.insert(tab_id.clone(), ts);
        st.order.push(tab_id.clone());
        Ok((tab_id, cm))
    }

    fn remove_pending_tab_sync(&self, tab_id: &str, cm: &Arc<ConnManager>) {
        let tab_id_owned = tab_id.to_owned();
        let cm_ref = Arc::clone(cm);
        self.publish_seq.serialize(self, || {
            let (removed, next_activation) = {
                let mut st = self.tabs_mu.lock().unwrap_or_else(PoisonError::into_inner);
                if !st
                    .tabs
                    .get(&tab_id_owned)
                    .is_some_and(|ts| Arc::ptr_eq(&ts.cm, &cm_ref))
                {
                    return (false, None);
                }
                st.tabs.remove(&tab_id_owned);
                let was_active = st.active_id == tab_id_owned;
                let idx = st.order.iter().position(|id| id == &tab_id_owned);
                if let Some(i) = idx {
                    st.order.remove(i);
                }
                let next_activation = if was_active {
                    let next = if let Some(i) = idx
                        && i < st.order.len()
                    {
                        st.order[i].clone()
                    } else {
                        st.order.last().cloned().unwrap_or_default()
                    };
                    let act = self.activate_locked(&mut st, &next);
                    Some((next, act))
                } else {
                    None
                };
                (true, next_activation)
            };
            if !removed {
                return (false, None);
            }
            let publish_tab_id = tab_id_owned.clone();
            let task: Option<PublishTask> =
                if let Some((next, Some((active_cm, journal, generation)))) = next_activation {
                    Some(Box::new(move |app: &App| {
                        app.emit_plain("tab_closed", Value::String(publish_tab_id));
                        app.finish_activate_serialized(
                            &next,
                            active_cm.as_ref(),
                            &journal,
                            generation,
                        );
                    }) as PublishTask)
                } else {
                    None
                };
            (true, task)
        });
    }

    /// Connects in a new tab with explicit bookmark and display name
    /// (`ConnectNamedBookmarkTabWithID`).
    pub async fn connect_named_bookmark_tab_with_id(
        self: &Arc<Self>,
        bookmark: &str,
        addr: &str,
        nickname: &str,
        display_name: &str,
        password: &str,
        server_password: &str,
    ) -> ConnectTabResult {
        let tab = SignedInTab {
            tab_id: String::new(),
            addr: addr.to_owned(),
            nickname: nickname.to_owned(),
            display_name: display_name.to_owned(),
            bookmark: bookmark.to_owned(),
            channel_id: 0,
            connected: false,
            active: true,
            identity: None,
            passwords: LoginPasswords {
                password: password.to_owned(),
                server_password: server_password.to_owned(),
            },
            resume_token: Default::default(),
        };
        self.connect_new_tab(tab, |_| {}).await
    }

    /// Every tab the user is signed in on, or that is about to reconnect.
    #[must_use]
    pub fn signed_in_tabs(&self) -> Vec<SignedInTab> {
        let st = self.tabs_mu.lock().unwrap_or_else(PoisonError::into_inner);
        let tabs: Vec<_> = st
            .order
            .iter()
            .filter_map(|id| Some((id, st.tabs.get(id)?)))
            .filter(|(_, ts)| !ts.reconnect_suppressed && !ts.info.addr.is_empty())
            .map(|(id, ts)| {
                (
                    id.clone(),
                    ts.info.addr.clone(),
                    ts.info.nickname.clone(),
                    ts.bookmark.clone(),
                    ts.last_voice_channel,
                    ts.reconnect_allowed,
                    *id == st.active_id,
                    ts.login_passwords.clone().unwrap_or_default(),
                    Arc::clone(&ts.cm),
                )
            })
            .collect();
        // Managers lock their own state; never under the tab lock.
        drop(st);
        tabs.into_iter()
            .filter_map(
                |(
                    tab_id,
                    addr,
                    login_name,
                    bookmark,
                    channel_id,
                    reconnecting,
                    active,
                    passwords,
                    cm,
                )| {
                    let snap = cm.session_snapshot();
                    if !snap.connected && !reconnecting {
                        return None;
                    }
                    Some(SignedInTab {
                        tab_id,
                        addr,
                        // The name used to sign in; the server may show another.
                        nickname: login_name,
                        display_name: snap.display_name,
                        bookmark,
                        channel_id,
                        connected: snap.connected,
                        active,
                        identity: Some(cm.identity().ok()?),
                        passwords,
                        resume_token: cm.scoped_resume_token_snapshot(),
                    })
                },
            )
            .collect()
    }

    /// Signs in again as `saved`, in a new tab. The tab is selected when
    /// `saved.active` is set or no other tab is. `prepare` gets its ID before
    /// anything is sent.
    pub async fn connect_new_tab(
        self: &Arc<Self>,
        saved: SignedInTab,
        prepare: impl FnOnce(&str) + Send,
    ) -> ConnectTabResult {
        let (addr, nickname, bookmark) = (&saved.addr, &saved.nickname, &saved.bookmark);
        if self.is_quitting() {
            return ConnectTabResult {
                error: "application is shutting down".to_owned(),
                ..Default::default()
            };
        }
        if self.desktop_hooks.update_startup_pending() {
            return ConnectTabResult {
                error: "update startup pending; wait a moment before connecting".to_owned(),
                ..Default::default()
            };
        }
        if addr.is_empty() || nickname.is_empty() {
            return ConnectTabResult {
                error: "server address and nickname are required".to_owned(),
                ..Default::default()
            };
        }
        let (tab_id, cm) = match self.new_identity_tab(saved.identity.clone()) {
            Ok(pair) => pair,
            Err(err) => {
                return ConnectTabResult {
                    error: err,
                    ..Default::default()
                };
            }
        };

        struct PendingTabGuard<'a> {
            app: &'a App,
            tab_id: String,
            cm: Arc<ConnManager>,
            armed: bool,
        }
        impl Drop for PendingTabGuard<'_> {
            fn drop(&mut self) {
                if !self.armed {
                    return;
                }
                self.app.remove_pending_tab_sync(&self.tab_id, &self.cm);
                self.cm.close_now();
            }
        }
        let mut pending_guard = PendingTabGuard {
            app: self,
            tab_id: tab_id.clone(),
            cm: Arc::clone(&cm),
            armed: true,
        };

        prepare(&tab_id);
        let (server, account, token) = &saved.resume_token;
        cm.set_resume_token(server, account, token.clone());
        let creds = ConnectCredentials {
            addr: addr.to_owned(),
            trust_addr: None,
            nickname: nickname.to_owned(),
            display_name: saved.display_name.clone(),
            password: Zeroizing::new(saved.passwords.password.clone()),
            server_password: Zeroizing::new(saved.passwords.server_password.clone()),
        };
        if let Err(err) = cm.connect_named(creds).await {
            pending_guard.armed = false;
            self.remove_pending_tab_sync(&tab_id, &cm);
            cm.disconnect().await;
            let msg = format_connect_error(&cm, &err);
            return ConnectTabResult {
                error: msg,
                ..Default::default()
            };
        }
        let still_registered = {
            let mut st = self.tabs_mu.lock().unwrap_or_else(PoisonError::into_inner);
            if self.is_quitting() {
                false
            } else if let Some(ts) = st.tabs.get_mut(&tab_id)
                && Arc::ptr_eq(&ts.cm, &cm)
            {
                ts.info.addr = addr.to_owned();
                ts.info.nickname = nickname.to_owned();
                ts.info.connected = true;
                ts.bookmark = bookmark.to_owned();
                ts.login_passwords = Some(saved.passwords.clone());
                if ts.last_voice_channel == 0 {
                    ts.last_voice_channel = saved.channel_id; // a reconnect rejoins it
                }
                true
            } else {
                false
            }
        };
        if !still_registered {
            pending_guard.armed = false;
            self.remove_pending_tab_sync(&tab_id, &cm);
            cm.disconnect().await;
            return ConnectTabResult {
                error: ERR_TAB_CLOSED_WHILE_CONNECTING.to_owned(),
                ..Default::default()
            };
        }
        pending_guard.armed = false;
        self.on_tab_connected(&cm, bookmark, addr, nickname);
        let select = saved.active || {
            let st = self.tabs_mu.lock().unwrap_or_else(PoisonError::into_inner);
            st.active_id.is_empty()
        };
        if select {
            self.activate(&tab_id);
        } else {
            self.emit_tabs_update();
        }
        ConnectTabResult {
            tab_id,
            ..Default::default()
        }
    }

    /// Connects in a new tab (`ConnectTab` / `Connect`).
    pub async fn connect_tab(
        self: &Arc<Self>,
        addr: &str,
        nickname: &str,
        password: &str,
        server_password: &str,
    ) -> Result<String, String> {
        let res = self
            .connect_named_bookmark_tab_with_id("", addr, nickname, "", password, server_password)
            .await;
        if res.error.is_empty() {
            Ok(res.tab_id)
        } else {
            Err(res.error)
        }
    }

    /// Connects as a guest in a new tab (`ConnectGuestBookmarkTabWithID`).
    pub async fn connect_guest_bookmark_tab_with_id(
        self: &Arc<Self>,
        bookmark: &str,
        addr: &str,
        nickname: &str,
    ) -> ConnectTabResult {
        self.connect_named_bookmark_tab_with_id(bookmark, addr, nickname, "", "", "")
            .await
    }

    fn on_tab_connected(&self, cm: &Arc<ConnManager>, bookmark: &str, addr: &str, nickname: &str) {
        if let Some(b) = self.lookup_bookmark(bookmark, addr, nickname)
            && !b.avatar_override_b64.is_empty()
        {
            let cm = Arc::clone(cm);
            let avatar = b.avatar_override_b64;
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move {
                    apply_avatar_override_on(&cm, &avatar).await;
                });
            }
        }
    }

    /// Silently removes a tab (`CloseTab`).
    pub async fn close_tab(&self, tab_id: &str) {
        self.close_tab_inner(tab_id, false).await;
    }

    /// Intentionally disconnects and removes a tab (`DisconnectTab`).
    pub async fn disconnect_tab(&self, tab_id: &str) {
        self.close_tab_inner(tab_id, true).await;
    }

    async fn close_tab_inner(&self, tab_id: &str, intentional: bool) {
        let tab_id_owned = tab_id.to_owned();
        let removed = self.publish_seq.serialize(self, || {
            let (old_cm, rep_cm, was_active, next_activation) = {
                let mut st = self.tabs_mu.lock().unwrap_or_else(PoisonError::into_inner);
                let Some(ts) = st.tabs.remove(&tab_id_owned) else {
                    return (None, None);
                };
                let was_active = st.active_id == tab_id_owned;
                let idx = st.order.iter().position(|id| id == &tab_id_owned);
                if let Some(i) = idx {
                    st.order.remove(i);
                }
                let next_activation = if was_active {
                    let next = if let Some(i) = idx
                        && i < st.order.len()
                    {
                        st.order[i].clone()
                    } else {
                        st.order.last().cloned().unwrap_or_default()
                    };
                    let act = self.activate_locked(&mut st, &next);
                    Some((next, act))
                } else {
                    None
                };
                (
                    ts.cm,
                    ts.replacement.map(|r| r.cm),
                    was_active,
                    next_activation,
                )
            };
            let was_connected = intentional && was_active && old_cm.connected();
            let publish_tab_id = tab_id_owned.clone();
            let task: PublishTask = Box::new(move |app: &App| {
                if was_connected {
                    app.emit_plain(
                        "intentional_disconnect",
                        Value::String(publish_tab_id.clone()),
                    );
                }
                app.emit_plain("tab_closed", Value::String(publish_tab_id));
                if let Some((next, Some((active_cm, journal, generation)))) = next_activation {
                    app.finish_activate_serialized(&next, active_cm.as_ref(), &journal, generation);
                } else {
                    app.emit_tabs_update();
                }
            });
            (Some((old_cm, rep_cm)), Some(task))
        });

        if let Some((old_cm, rep_cm)) = removed {
            old_cm.disconnect().await;
            if let Some(rcm) = rep_cm {
                rcm.disconnect().await;
            }
        }
    }

    /// Recovers an unexpectedly disconnected tab in place (`ReconnectTab` in
    /// `client/tabs_reconnect.go`).
    pub async fn reconnect_tab(
        self: &Arc<Self>,
        tab_id: &str,
        mut password: String,
        mut server_password: String,
    ) -> ConnectTabResult {
        if self.is_quitting() {
            return ConnectTabResult {
                error: "application is shutting down".to_owned(),
                ..Default::default()
            };
        }
        if !self.desktop_hooks.handover_settled() {
            return ConnectTabResult {
                error: "waiting for the previous version to close".to_owned(),
                ..Default::default()
            };
        }
        let (info, bookmark, old_cm, channel) = {
            let st = self.tabs_mu.lock().unwrap_or_else(PoisonError::into_inner);
            let Some(source) = st.tabs.get(tab_id) else {
                return ConnectTabResult {
                    error: "server tab is not available for automatic reconnect".to_owned(),
                    ..Default::default()
                };
            };
            if !source.reconnect_allowed || source.replacement.is_some() {
                return ConnectTabResult {
                    error: "server tab is not available for automatic reconnect".to_owned(),
                    ..Default::default()
                };
            }
            if let Some(ref lp) = source.login_passwords {
                password = lp.password.clone();
                server_password = lp.server_password.clone();
            }
            (
                source.info.clone(),
                source.bookmark.clone(),
                Arc::clone(&source.cm),
                source.last_voice_channel,
            )
        };
        let old_snap = old_cm.session_snapshot();
        if !self.get_settings().reconnect_on_loss || old_snap.connected {
            return ConnectTabResult {
                error: "automatic reconnect is no longer needed".to_owned(),
                ..Default::default()
            };
        }
        let identity = match old_cm.identity() {
            Ok(id) => id,
            Err(err) => {
                return ConnectTabResult {
                    error: err,
                    ..Default::default()
                };
            }
        };
        if info.addr.is_empty() || info.nickname.is_empty() {
            return ConnectTabResult {
                error: "the original server connection is unavailable".to_owned(),
                ..Default::default()
            };
        }
        let cm = self.build_tab_manager(tab_id, Some(identity));
        let (res_srv, res_acct, res_tok) = old_cm.scoped_resume_token_snapshot();
        if !res_tok.is_empty() {
            cm.set_resume_token(&res_srv, &res_acct, res_tok);
        }
        let mut candidate = TabState::new(tab_id.to_owned(), Arc::clone(&cm));
        candidate.info = info.clone();
        candidate.info.connected = false;
        candidate.bookmark = bookmark.clone();
        candidate.login_passwords = Some(LoginPasswords {
            password: password.clone(),
            server_password: server_password.clone(),
        });
        let candidate_ptr = Arc::as_ptr(&cm) as usize;
        let source_ptr = Arc::as_ptr(&old_cm) as usize;
        {
            let mut st = self.tabs_mu.lock().unwrap_or_else(PoisonError::into_inner);
            if self.is_quitting() {
                return ConnectTabResult {
                    error: "application is shutting down".to_owned(),
                    ..Default::default()
                };
            }
            let Some(source) = st.tabs.get_mut(tab_id) else {
                return ConnectTabResult {
                    error: "server tab changed before reconnect".to_owned(),
                    ..Default::default()
                };
            };
            if Arc::as_ptr(&source.cm) as usize != source_ptr
                || !source.reconnect_allowed
                || source.replacement.is_some()
            {
                return ConnectTabResult {
                    error: "server tab changed before reconnect".to_owned(),
                    ..Default::default()
                };
            }
            source.replacement = Some(Box::new(candidate));
        }

        struct PendingReplacementGuard<'a> {
            app: &'a App,
            tab_id: String,
            source_ptr: usize,
            candidate_ptr: usize,
            cm: Arc<ConnManager>,
            armed: bool,
        }
        impl Drop for PendingReplacementGuard<'_> {
            fn drop(&mut self) {
                if !self.armed {
                    return;
                }
                self.app
                    .clear_replacement(&self.tab_id, self.source_ptr, self.candidate_ptr);
                self.cm.close_now();
            }
        }
        let mut rep_guard = PendingReplacementGuard {
            app: self,
            tab_id: tab_id.to_owned(),
            source_ptr,
            candidate_ptr,
            cm: Arc::clone(&cm),
            armed: true,
        };

        let creds = ConnectCredentials {
            addr: info.addr.clone(),
            trust_addr: None,
            nickname: info.nickname.clone(),
            display_name: old_snap.display_name,
            password: Zeroizing::new(password),
            server_password: Zeroizing::new(server_password),
        };
        if let Err(err) = cm.connect_named(creds).await {
            rep_guard.armed = false;
            self.clear_replacement(tab_id, source_ptr, candidate_ptr);
            let terminal = cm.reconnect_terminal();
            let failure = format_connect_error(&cm, &err);
            cm.disconnect().await;
            return ConnectTabResult {
                error: failure,
                terminal,
                ..Default::default()
            };
        }

        let owned = {
            let enabled = self.get_settings().reconnect_on_loss;
            let st = self.tabs_mu.lock().unwrap_or_else(PoisonError::into_inner);
            !self.is_quitting()
                && enabled
                && st.tabs.get(tab_id).is_some_and(|source| {
                    Arc::as_ptr(&source.cm) as usize == source_ptr
                        && source.reconnect_allowed
                        && source.replacement.as_ref().is_some_and(|c| {
                            Arc::as_ptr(&c.cm) as usize == candidate_ptr && !c.reconnect_suppressed
                        })
                })
        };
        if !owned {
            rep_guard.armed = false;
            self.clear_replacement(tab_id, source_ptr, candidate_ptr);
            cm.disconnect().await;
            return ConnectTabResult {
                error: "server tab changed during reconnect".to_owned(),
                terminal: true,
                ..Default::default()
            };
        }

        let mut warning = String::new();
        if channel > 0
            && let Err(err) = join_channel_acknowledged(
                &cm,
                JoinChannel {
                    channel_id: channel,
                    ..Default::default()
                },
            )
            .await
        {
            warning = err;
        }
        if let Some(b) = self.lookup_bookmark(&bookmark, &info.addr, &info.nickname)
            && !b.avatar_override_b64.is_empty()
        {
            let cm_clone = Arc::clone(&cm);
            let avatar = b.avatar_override_b64;
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move {
                    apply_avatar_override_on(&cm_clone, &avatar).await;
                });
            }
        }

        let connected = cm.connected();
        let enabled = self.get_settings().reconnect_on_loss;
        let warning_empty = warning.is_empty();
        let tab_id_owned = tab_id.to_owned();
        let cm_for_publish = Arc::clone(&cm);
        let committed = self.publish_seq.serialize(self, || {
            let mut st = self.tabs_mu.lock().unwrap_or_else(PoisonError::into_inner);
            let can_commit = !self.is_quitting()
                && enabled
                && connected
                && st.tabs.get(&tab_id_owned).is_some_and(|source| {
                    Arc::as_ptr(&source.cm) as usize == source_ptr
                        && source.reconnect_allowed
                        && source.replacement.as_ref().is_some_and(|c| {
                            Arc::as_ptr(&c.cm) as usize == candidate_ptr
                                && !c.reconnect_suppressed
                                && !c.reconnect_allowed
                        })
                });
            if !can_commit {
                return (false, None);
            }
            let mut source = st.tabs.remove(&tab_id_owned).expect("checked present");
            let mut cand = *source.replacement.take().expect("checked replacement");
            cand.inherit_transfer_history(&source);
            cand.info.connected = true;
            st.tabs.insert(tab_id_owned.clone(), cand);
            let selected = st.active_id == tab_id_owned;
            let activation = if selected {
                self.activate_locked(&mut st, &tab_id_owned)
            } else {
                None
            };
            drop(st);
            let task: PublishTask = Box::new(move |app: &App| {
                if channel > 0 && warning_empty {
                    app.emit_plain(
                        "tab_voice_restored",
                        json!({
                            "tab_id": tab_id_owned,
                            "client_id": cm_for_publish.client_id_snapshot(),
                            "channel_id": channel,
                        }),
                    );
                }
                if selected {
                    if let Some((_, journal, generation)) = activation {
                        app.finish_activate_serialized(
                            &tab_id_owned,
                            Some(&cm_for_publish),
                            &journal,
                            generation,
                        );
                    }
                } else {
                    app.emit_tabs_update();
                }
            });
            (true, Some(task))
        });
        if !committed {
            rep_guard.armed = false;
            self.clear_replacement(tab_id, source_ptr, candidate_ptr);
            cm.disconnect().await;
            return ConnectTabResult {
                error: "server tab changed during reconnect".to_owned(),
                ..Default::default()
            };
        }

        rep_guard.armed = false;
        old_cm.disconnect().await;
        ConnectTabResult {
            tab_id: tab_id.to_owned(),
            warning,
            ..Default::default()
        }
    }

    fn clear_replacement(&self, tab_id: &str, source_ptr: usize, candidate_ptr: usize) {
        let mut st = self.tabs_mu.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(source) = st.tabs.get_mut(tab_id)
            && Arc::as_ptr(&source.cm) as usize == source_ptr
            && source
                .replacement
                .as_ref()
                .is_some_and(|c| Arc::as_ptr(&c.cm) as usize == candidate_ptr)
        {
            source.replacement = None;
        }
    }
}

fn format_connect_error(cm: &ConnManager, err: &ConnError) -> String {
    if err.is_fingerprint_mismatch() {
        let presented = cm.security_snapshot().fingerprint;
        return format!(
            "{err}: the server certificate changed (presented: {presented}). Possible MITM — only trust it if you expected the change"
        );
    }
    err.to_string()
}
