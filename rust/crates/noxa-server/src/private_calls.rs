//! Private 1:1 and private group calls: call lifecycle, encrypted WebRTC
//! signaling relay, presence-privacy filtering, history pagination & crash
//! repair, push ringing hooks, and disconnect cleanup (port of
//! `private_calls.go`).

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use noxa_authorization::{Capability, Error as AuthzError, RoleEvaluator};
use noxa_e2ee::decode_key_record;
use noxa_netproto::{
    CALL_STATE_ELSEWHERE, CallError, CallParticipant, CallRequest, CallResult, CallSession,
    CallSignal, Conversation, Frame, MSG_CALL_RESULT, MessageType, decode,
};
use noxa_store::Store;

use crate::deps::BackendError;
use crate::hub::{
    Client, DispatchError, ERR_CODE_MALFORMED, ERR_CODE_PERMISSION_DENIED, ERR_CODE_UNAVAILABLE,
    TcpServer, event_envelope,
};
use crate::sync_utils::SlidingRateLimiter;

/// Broadcast invalidation event type for private call state changes.
pub const EVENT_PRIVATE_CALL: &str = "private_call";

/// Call starts and call history pages an account may request per chat rate window.
const CALL_ACTIONS_PER_WINDOW: usize = 4;

/// Directed signaling relay event type for encrypted private call signals.
pub const EVENT_PRIVATE_CALL_SIGNAL: &str = "private_call_signal";

/// Refusal error when a participant has no published DM encryption key.
pub const ERR_CALL_KEY_UNAVAILABLE: &str =
    "participant encryption key unavailable; reconnect and try again";

/// Maximum concurrent live private calls retained in memory.
pub const MAX_LIVE_PRIVATE_CALLS: usize = 1024;

/// Maximum base64-encoded call signal size (96,000 bytes).
pub const MAX_CALL_SIGNAL_BYTES: usize = 96_000;

/// Minimum decoded raw bytes for an encrypted call signal (40 bytes).
pub const MIN_CALL_SIGNAL_RAW_BYTES: usize = 40;

/// Default call ring timeout (30 seconds).
pub const PRIVATE_CALL_RING_TIMEOUT: Duration = Duration::from_secs(30);

/// Default post-end call retention window before retirement (60 seconds).
pub const PRIVATE_CALL_RETIRE_DELAY: Duration = Duration::from_secs(60);

/// Async builder callback invoked inside [`PrivateCallStore::start_private_group_call`].
pub type GroupCallBuilderFn = Box<
    dyn FnOnce(
            Conversation,
        ) -> Pin<Box<dyn Future<Output = Result<CallSession, BackendError>> + Send>>
        + Send,
>;

/// Storage hook for private call persistence and group call transactions
/// (`privateCallStore` in `private_calls.go`).
#[async_trait]
pub trait PrivateCallStore: Send + Sync {
    async fn save_private_call(&self, call: &CallSession) -> Result<(), BackendError>;

    async fn private_call_history(&self, uid: &str) -> Result<Vec<CallSession>, BackendError>;

    /// Optional cursor-paginated history. Returns `Ok(Some(rows))` when
    /// supported, or `Ok(None)` to fall back to [`Self::private_call_history`].
    async fn private_call_history_before(
        &self,
        _uid: &str,
        _before_id: &str,
    ) -> Result<Option<Vec<CallSession>>, BackendError> {
        Ok(None)
    }

    async fn start_private_group_call(
        &self,
        uid: &str,
        group_id: &str,
        build: GroupCallBuilderFn,
    ) -> Result<CallSession, BackendError>;
}

/// Production [`PrivateCallStore`] wrapping `Arc<noxa_store::Store>`.
pub struct PgPrivateCallStore {
    store: Arc<Store>,
}

impl PgPrivateCallStore {
    #[must_use]
    pub fn new(store: Arc<Store>) -> Self {
        Self { store }
    }
}

#[async_trait]
impl PrivateCallStore for PgPrivateCallStore {
    async fn save_private_call(&self, call: &CallSession) -> Result<(), BackendError> {
        self.store
            .save_private_call(call)
            .await
            .map_err(BackendError::from)
    }

    async fn private_call_history(&self, uid: &str) -> Result<Vec<CallSession>, BackendError> {
        self.store
            .private_call_history(uid)
            .await
            .map_err(BackendError::from)
    }

    async fn private_call_history_before(
        &self,
        uid: &str,
        before_id: &str,
    ) -> Result<Option<Vec<CallSession>>, BackendError> {
        self.store
            .private_call_history_before(uid, before_id)
            .await
            .map(Some)
            .map_err(BackendError::from)
    }

    async fn start_private_group_call(
        &self,
        uid: &str,
        group_id: &str,
        build: GroupCallBuilderFn,
    ) -> Result<CallSession, BackendError> {
        self.store
            .start_private_group_call_async(uid, group_id, move |group| async move {
                build(group)
                    .await
                    .map_err(|e| noxa_store::Error::Message(e.to_string()))
            })
            .await
            .map_err(BackendError::from)
    }
}

/// Push notification payload for ringing callees.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallPushNotice {
    pub kind: &'static str,
    pub tag: String,
    pub from: String,
}

/// Optional push notification hook for ringing mobile devices.
#[async_trait]
pub trait PushNotifyHook: Send + Sync {
    async fn push_reachable(&self, uid: &str) -> bool;
    fn push_notify(&self, uid: &str, notice: CallPushNotice);
    fn push_clear(&self, uid: &str, tag: &str);
}

fn now_unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or(Duration::ZERO)
        .as_secs() as i64
}

fn ring_timeout_secs(timeout: Duration) -> i64 {
    if timeout.is_zero() {
        return 0;
    }
    let secs = timeout.as_secs() + u64::from(timeout.subsec_nanos() > 0);
    i64::try_from(secs).unwrap_or(i64::MAX)
}

/// Generates an RFC 4122 UUIDv4 string without extra dependencies, failing
/// closed if OS randomness is unavailable.
pub fn new_uuid_v4() -> Result<String, getrandom::Error> {
    let mut b = [0u8; 16];
    getrandom::fill(&mut b)?;
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    Ok(format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        b[0],
        b[1],
        b[2],
        b[3],
        b[4],
        b[5],
        b[6],
        b[7],
        b[8],
        b[9],
        b[10],
        b[11],
        b[12],
        b[13],
        b[14],
        b[15]
    ))
}

/// Validates standard 36-character UUID syntax (`8-4-4-4-12` hex digits).
#[must_use]
pub fn is_valid_uuid(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.len() != 36 {
        return false;
    }
    for (i, &b) in bytes.iter().enumerate() {
        match i {
            8 | 13 | 18 | 23 => {
                if b != b'-' {
                    return false;
                }
            }
            _ => {
                if !b.is_ascii_hexdigit() {
                    return false;
                }
            }
        }
    }
    true
}

/// Validates and canonicalizes a participant's DM encryption key
/// (`canonicalDMKey` in `dm_binding.go`): accepts either a valid signed
/// `noxa-dm-key-v1:` key record (validated strictly via `noxa-e2ee`) or a
/// 32-byte standard base64 X25519 key.
#[must_use]
pub fn canonical_dm_key(encoded: &str) -> Option<String> {
    if decode_key_record(encoded).is_ok() {
        return Some(encoded.to_string());
    }
    if encoded.starts_with("noxa-dm-key-v1:") {
        return None;
    }
    let raw = STANDARD.decode(encoded.as_bytes()).ok()?;
    if raw.len() != 32 {
        return None;
    }
    Some(STANDARD.encode(raw))
}

/// Projects `call` for `client`: once another device of the same account
/// answered (or is bound), that participant reads as `"elsewhere"` so this
/// session neither rings nor starts media (`projectCall` in `private_calls.go`).
#[must_use]
pub fn project_call(call: &CallSession, client: &Client) -> CallSession {
    let mut view = call.clone();
    let uid = client.unique_id();
    let cid = client.id();
    for p in &mut view.participants {
        if p.unique_id == uid
            && !p.client_id.is_empty()
            && p.client_id != cid
            && (p.state == "accepted" || p.state == "ringing")
        {
            p.state = CALL_STATE_ELSEWHERE.to_string();
        }
    }
    view
}

#[derive(Debug, Default)]
struct PrivateCallsState {
    calls: HashMap<String, CallSession>,
    by_client: HashMap<String, String>,
    hidden: HashMap<String, HashSet<String>>,
    dirty: HashSet<String>,
    max_attempted_revision: HashMap<String, i64>,
}

#[derive(Debug, Default)]
struct PendingCallOps {
    clients: HashSet<String>,
    calls: HashSet<String>,
    starts: usize,
}

struct PendingOpGuard {
    pending: Arc<Mutex<PendingCallOps>>,
    clients: Vec<String>,
    call_id: Option<String>,
    count_start: bool,
}

impl Drop for PendingOpGuard {
    fn drop(&mut self) {
        let mut p = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        for cid in &self.clients {
            p.clients.remove(cid);
        }
        if let Some(ref call_id) = self.call_id {
            p.calls.remove(call_id);
        }
        if self.count_start {
            p.starts = p.starts.saturating_sub(1);
        }
    }
}

fn reserve_next_revision(st: &mut PrivateCallsState, next: &mut CallSession) {
    let floor = st
        .max_attempted_revision
        .get(&next.id)
        .copied()
        .unwrap_or(0);
    if next.revision <= floor {
        next.revision = floor.saturating_add(1);
    }
    st.max_attempted_revision
        .insert(next.id.clone(), next.revision);
}

/// Manages live private calls, call signaling, rate limits, expiry, retirement,
/// and disconnect cleanup (`private_calls.go`).
pub struct PrivateCallsManager {
    state: Arc<tokio::sync::Mutex<PrivateCallsState>>,
    pending: Arc<Mutex<PendingCallOps>>,
    dm_key_records: Mutex<HashMap<String, String>>,
    call_signal_rate: SlidingRateLimiter,
    ring_timeout: Duration,
    retire_delay: Duration,
}

impl Default for PrivateCallsManager {
    fn default() -> Self {
        Self::new()
    }
}

impl PrivateCallsManager {
    #[must_use]
    pub fn new() -> Self {
        Self::with_timeouts(PRIVATE_CALL_RING_TIMEOUT, PRIVATE_CALL_RETIRE_DELAY)
    }

    #[must_use]
    pub fn with_timeouts(ring_timeout: Duration, retire_delay: Duration) -> Self {
        Self {
            state: Arc::new(tokio::sync::Mutex::new(PrivateCallsState::default())),
            pending: Arc::new(Mutex::new(PendingCallOps::default())),
            dm_key_records: Mutex::new(HashMap::new()),
            call_signal_rate: SlidingRateLimiter::new(32, Duration::from_secs(1)),
            ring_timeout,
            retire_delay,
        }
    }

    /// Overrides the per-client signed DM key record (mirrors `client.dmKeyRecord`).
    pub fn set_dm_key_record(&self, client_id: &str, record: String) {
        self.dm_key_records
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(client_id.to_string(), record);
    }

    /// Clears a client's cached DM key record on disconnect.
    pub fn clear_dm_key_record(&self, client_id: &str) {
        self.dm_key_records
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(client_id);
    }

    /// Returns the sender's published DM encryption key (`senderDMKey`).
    /// Prefers the authenticated session's signed key record on `Client` (set
    /// by `e2e_handlers.rs`), falling back to `dm_key_records` and canonical
    /// raw state key.
    #[must_use]
    pub fn sender_dm_key(&self, server: &TcpServer, client: &Client) -> Option<String> {
        let state = server.deps.state.as_ref()?;
        let current = state.get_client(&client.id())?;
        if current.unique_id != client.unique_id() {
            return None;
        }
        let client_rec = client.dm_key_record();
        if !client_rec.is_empty() {
            return Some(client_rec);
        }
        if let Some(rec) = self
            .dm_key_records
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&client.id())
            .filter(|r| !r.is_empty())
            .cloned()
        {
            return Some(rec);
        }
        canonical_dm_key(&current.e2e_public_key)
    }

    fn sessions_of(server: &TcpServer, principal: &str) -> Vec<Arc<Client>> {
        server
            .all_clients()
            .into_iter()
            .filter(|c| c.is_authed() && c.unique_id() == principal)
            .collect()
    }

    fn call_targets(
        &self,
        st: &PrivateCallsState,
        server: &TcpServer,
        evaluator: &RoleEvaluator,
        caller: &Client,
        uid: &str,
    ) -> (Vec<Arc<Client>>, Vec<Arc<Client>>) {
        let mut sessions = Vec::new();
        let mut hidden = Vec::new();
        for target in Self::sessions_of(server, uid) {
            if !target.is_authed() || target.user_id() <= 0 {
                continue;
            }
            if !server.role_poke_target_visible(evaluator, caller, &target.id()) {
                hidden.push(target);
                continue;
            }
            if target.rules_blocked()
                || st.by_client.contains_key(&target.id())
                || self
                    .pending
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clients
                    .contains(&target.id())
            {
                continue;
            }
            sessions.push(target);
        }
        (sessions, hidden)
    }

    async fn callee_account_id_within(
        server: &TcpServer,
        uid: &str,
        budget: Duration,
    ) -> Result<Option<i64>, ()> {
        for session in Self::sessions_of(server, uid) {
            let id = session.user_id();
            if id > 0 {
                return Ok(Some(id));
            }
        }
        let Some(auth) = server.deps.auth.as_ref() else {
            return Ok(None);
        };
        if budget.is_zero() {
            return Err(());
        }
        match tokio::time::timeout(budget, auth.lookup_user(uid)).await {
            Ok(Ok(user)) => Ok(Some(user.id)),
            Ok(Err(_)) => Ok(None),
            Err(_) => Err(()),
        }
    }

    async fn push_reachable_within(
        push: Option<&Arc<dyn PushNotifyHook>>,
        uid: &str,
        budget: Duration,
    ) -> Result<bool, ()> {
        let Some(p) = push else {
            return Ok(false);
        };
        if budget.is_zero() {
            return Err(());
        }
        match tokio::time::timeout(budget, p.push_reachable(uid)).await {
            Ok(reachable) => Ok(reachable),
            Err(_) => Err(()),
        }
    }

    async fn callee_account_id(server: &TcpServer, uid: &str) -> Option<i64> {
        Self::callee_account_id_within(server, uid, Duration::from_secs(2))
            .await
            .ok()
            .flatten()
    }

    async fn push_reachable(push: Option<&Arc<dyn PushNotifyHook>>, uid: &str) -> bool {
        Self::push_reachable_within(push, uid, Duration::from_secs(2))
            .await
            .unwrap_or(false)
    }

    /// Evaluates whether a queued `private_call_signal` event may be delivered
    /// to `client` in role mode (`role_delivery.go:93-101, 226-240`). Acquires
    /// and releases `self.state` before returning so the lock is never held
    /// across socket writes.
    pub async fn allow_call_signal(
        &self,
        server: &TcpServer,
        client: &Client,
        data: &[u8],
    ) -> bool {
        #[derive(serde::Deserialize)]
        struct SignalData {
            #[serde(default)]
            call_id: String,
            #[serde(default)]
            from: String,
            #[serde(default)]
            to: String,
        }
        let Ok(signal) = serde_json::from_slice::<SignalData>(data) else {
            return false;
        };
        let recipient_uid = client.unique_id();
        if signal.to != recipient_uid {
            return false;
        }
        let sender_client_id = {
            let st = self.state.lock().await;
            let Some(call) = st.calls.get(&signal.call_id) else {
                return false;
            };
            if call.ended_at != 0 {
                return false;
            }
            let Some(sender) = call.participant(&signal.from) else {
                return false;
            };
            let Some(recipient) = call.participant(&recipient_uid) else {
                return false;
            };
            if sender.state != "accepted"
                || recipient.state != "accepted"
                || recipient.client_id != client.id()
            {
                return false;
            }
            sender.client_id.clone()
        };
        let Some(live_sender) = server.client_by_id(&sender_client_id) else {
            return false;
        };
        live_sender.is_authed()
            && !live_sender.session_revoked()
            && live_sender.unique_id() == signal.from
    }

    /// Handles `MsgCallRequest` (`handlePrivateCall` in `private_calls.go`).
    pub async fn handle_private_call(
        &self,
        server: &Arc<TcpServer>,
        store: Option<&Arc<dyn PrivateCallStore>>,
        push: Option<&Arc<dyn PushNotifyHook>>,
        client: &Arc<Client>,
        origin: MessageType,
        frame: &Frame,
    ) -> Result<(), DispatchError> {
        let request: CallRequest = match decode(Some(frame)) {
            Ok(r) => r,
            Err(_) => {
                return server
                    .send_error_for(client, origin, ERR_CODE_MALFORMED, "invalid call request")
                    .await;
            }
        };
        if !matches!(
            request.action.as_str(),
            "start" | "get" | "history" | "accept" | "decline" | "cancel" | "leave" | "signal"
        ) {
            return server
                .send_error_for(client, origin, ERR_CODE_MALFORMED, "invalid call action")
                .await;
        }
        let evaluator = match server.require_role_session(client) {
            Ok(e) => e,
            Err(err) => return server.send_role_error(client, origin, err).await,
        };
        if !client.is_authed() || client.user_id() <= 0 || client.rules_blocked() {
            return server
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_PERMISSION_DENIED,
                    "sign in and accept the rules before calling",
                )
                .await;
        }
        let Some(backend) = store else {
            return server
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_UNAVAILABLE,
                    "private calls unavailable",
                )
                .await;
        };

        if request.action == "history" {
            let key = format!("call-history:{}", client.unique_id());
            if !server
                .chat_rate
                .allow_limit(&key, Instant::now(), CALL_ACTIONS_PER_WINDOW)
            {
                return server
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_MALFORMED,
                        "call history rate limit exceeded",
                    )
                    .await;
            }
            return self
                .handle_history(server, backend, client, origin, &request)
                .await;
        }

        if request.action == "start" {
            let key = format!("call:{}", client.unique_id());
            if !server
                .chat_rate
                .allow_limit(&key, Instant::now(), CALL_ACTIONS_PER_WINDOW)
            {
                return server
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_MALFORMED,
                        "call rate limit exceeded",
                    )
                    .await;
            }
            if !evaluator
                .evaluate(client.user_id(), 0, &Capability::CONNECT)
                .allowed
            {
                return server
                    .send_role_error(client, origin, noxa_authorization::Error::RoleForbidden)
                    .await;
            }
            return self
                .start_private_call(server, backend, push, client, origin, &request)
                .await;
        }

        self.change_private_call(server, backend, push, client, origin, &request)
            .await
    }

    async fn handle_history(
        &self,
        server: &TcpServer,
        backend: &Arc<dyn PrivateCallStore>,
        client: &Client,
        origin: MessageType,
        request: &CallRequest,
    ) -> Result<(), DispatchError> {
        let uid = client.unique_id();
        if !request.before_id.is_empty() && !is_valid_uuid(&request.before_id) {
            return server
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_MALFORMED,
                    "invalid call history cursor",
                )
                .await;
        }
        let mut next_before_id = String::new();
        let mut history = match backend
            .private_call_history_before(&uid, &request.before_id)
            .await
        {
            Ok(Some(rows)) => {
                if rows.len() == 50
                    && let Some(last) = rows.last()
                {
                    next_before_id = last.id.clone();
                }
                rows
            }
            Ok(None) => match backend.private_call_history(&uid).await {
                Ok(rows) => rows,
                Err(_) => {
                    return server
                        .send_error_for(
                            client,
                            origin,
                            ERR_CODE_UNAVAILABLE,
                            "call history unavailable",
                        )
                        .await;
                }
            },
            Err(_) => {
                return server
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_UNAVAILABLE,
                        "call history unavailable",
                    )
                    .await;
            }
        };

        let stored_revisions: Vec<i64> = history.iter().map(|c| c.revision).collect();
        let mut repaired = vec![false; history.len()];
        {
            let st = self.state.lock().await;
            let now = now_unix_secs();
            for (i, item) in history.iter_mut().enumerate() {
                if let Some(live) = st.calls.get(&item.id) {
                    *item = project_call(live, client);
                } else if item.ended_at == 0 {
                    item.revision += 1;
                    item.ended_at = now;
                    for p in &mut item.participants {
                        match p.state.as_str() {
                            "ringing" => p.state = "missed".to_string(),
                            "accepted" => p.state = "left".to_string(),
                            _ => {}
                        }
                    }
                    repaired[i] = true;
                }
            }
        }
        for (i, item) in history.iter().enumerate() {
            if repaired[i] && item.revision > stored_revisions[i] {
                let saved =
                    tokio::time::timeout(Duration::from_secs(5), backend.save_private_call(item))
                        .await;
                if saved.is_err() || saved.is_ok_and(|r| r.is_err()) {
                    return server
                        .send_error_for(
                            client,
                            origin,
                            ERR_CODE_UNAVAILABLE,
                            "call history recovery unavailable",
                        )
                        .await;
                }
            }
        }
        server
            .write_committed_reply(
                client,
                MSG_CALL_RESULT,
                &CallResult {
                    action: "history".to_string(),
                    history,
                    next_before_id,
                    call: None,
                },
            )
            .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn start_private_call(
        &self,
        server: &Arc<TcpServer>,
        backend: &Arc<dyn PrivateCallStore>,
        push: Option<&Arc<dyn PushNotifyHook>>,
        client: &Client,
        origin: MessageType,
        request: &CallRequest,
    ) -> Result<(), DispatchError> {
        if request.target.is_empty() == request.conversation_id.is_empty() {
            return server
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_MALFORMED,
                    "choose a user or private group",
                )
                .await;
        }
        let Some(caller_key) = self.sender_dm_key(server, client) else {
            return server
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_UNAVAILABLE,
                    ERR_CALL_KEY_UNAVAILABLE,
                )
                .await;
        };

        // Pre-resolve direct callee account and push reachability outside locks.
        let mut pre_accounts: HashMap<String, i64> = HashMap::new();
        let mut pre_push: HashMap<String, bool> = HashMap::new();
        if !request.target.is_empty() {
            if let Some(id) = Self::callee_account_id(server, &request.target).await {
                pre_accounts.insert(request.target.clone(), id);
            }
            pre_push.insert(
                request.target.clone(),
                Self::push_reachable(push, &request.target).await,
            );
        }

        // Phase 1: Under `role_metadata_mu` + `self.state`, validate auth,
        // capacity, and session bindings, reserve participating client sessions
        // in `self.pending`, and build any direct candidate call — then release
        // BOTH locks BEFORE awaiting store persistence so slow DB I/O never
        // blocks server-wide snapshots, broadcasts, or disconnect cleanup.
        enum StartPlan {
            Direct {
                call: CallSession,
                hidden_ids: HashSet<String>,
            },
            Group {
                st_by_client: HashMap<String, String>,
                evaluator: RoleEvaluator,
                dm_records: HashMap<String, String>,
            },
        }

        let cid = client.id();
        let caller_uid = client.unique_id();
        let caller_dev = client.device_id();
        let ring_secs = ring_timeout_secs(self.ring_timeout);

        let (plan, _start_guard) = {
            let _meta = server.role_metadata_mu.lock().await;
            let st = self.state.lock().await;
            let evaluator = match server.require_role_session(client) {
                Ok(e) => e,
                Err(err) => {
                    drop(st);
                    drop(_meta);
                    return server.send_role_error(client, origin, err).await;
                }
            };
            if !client.is_authed()
                || client.user_id() <= 0
                || client.rules_blocked()
                || !evaluator
                    .evaluate(client.user_id(), 0, &Capability::CONNECT)
                    .allowed
            {
                drop(st);
                drop(_meta);
                return server
                    .send_role_error(client, origin, AuthzError::RoleForbidden)
                    .await;
            }
            let (already_pending, in_flight_starts) = {
                let p = self.pending.lock().unwrap_or_else(|e| e.into_inner());
                (p.clients.contains(&cid), p.starts)
            };
            if st.by_client.contains_key(&cid)
                || already_pending
                || st.calls.len() + in_flight_starts >= MAX_LIVE_PRIVATE_CALLS
            {
                drop(st);
                drop(_meta);
                return server
                    .send_metadata_error_for(
                        client,
                        origin,
                        ERR_CODE_UNAVAILABLE,
                        "already in a call or call capacity reached",
                    )
                    .await;
            }

            if request.conversation_id.is_empty() {
                let mut hidden_ids = HashSet::new();
                let built = self.build_call_participants(
                    &st,
                    server,
                    &evaluator,
                    client,
                    &caller_uid,
                    &cid,
                    &caller_key,
                    &caller_dev,
                    "",
                    std::slice::from_ref(&request.target),
                    &pre_accounts,
                    &pre_push,
                    &mut hidden_ids,
                );
                let call = match built {
                    Ok(c) => c,
                    Err(err) => {
                        drop(st);
                        drop(_meta);
                        let msg = err.to_string();
                        let wire_msg = if msg == ERR_CALL_KEY_UNAVAILABLE {
                            ERR_CALL_KEY_UNAVAILABLE
                        } else {
                            "call unavailable: no available participants or storage failure"
                        };
                        return server
                            .send_metadata_error_for(client, origin, ERR_CODE_UNAVAILABLE, wire_msg)
                            .await;
                    }
                };
                let reserved_opt: Option<Vec<String>> = {
                    let mut p = self.pending.lock().unwrap_or_else(|e| e.into_inner());
                    let mut reserved = Vec::new();
                    let mut conflict = false;
                    for part in &call.participants {
                        if !part.client_id.is_empty() {
                            if st.by_client.contains_key(&part.client_id)
                                || p.clients.contains(&part.client_id)
                            {
                                for prev in &reserved {
                                    p.clients.remove(prev);
                                }
                                conflict = true;
                                break;
                            }
                            p.clients.insert(part.client_id.clone());
                            reserved.push(part.client_id.clone());
                        }
                    }
                    if conflict {
                        None
                    } else {
                        p.starts += 1;
                        Some(reserved)
                    }
                };
                let Some(reserved) = reserved_opt else {
                    drop(st);
                    drop(_meta);
                    return server
                        .send_metadata_error_for(
                            client,
                            origin,
                            ERR_CODE_UNAVAILABLE,
                            "already in a call or call capacity reached",
                        )
                        .await;
                };
                let guard = PendingOpGuard {
                    pending: Arc::clone(&self.pending),
                    clients: reserved,
                    call_id: None,
                    count_start: true,
                };
                (StartPlan::Direct { call, hidden_ids }, guard)
            } else {
                let mut st_by_client = st.by_client.clone();
                {
                    let mut p = self.pending.lock().unwrap_or_else(|e| e.into_inner());
                    for pending_cid in &p.clients {
                        st_by_client
                            .entry(pending_cid.clone())
                            .or_insert_with(|| "__pending__".to_string());
                    }
                    p.clients.insert(cid.clone());
                    p.starts += 1;
                }
                let guard = PendingOpGuard {
                    pending: Arc::clone(&self.pending),
                    clients: vec![cid.clone()],
                    call_id: None,
                    count_start: true,
                };
                let dm_records = self
                    .dm_key_records
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone();
                (
                    StartPlan::Group {
                        st_by_client,
                        evaluator,
                        dm_records,
                    },
                    guard,
                )
            }
        };

        // Phase 2: Persist OUTSIDE `role_metadata_mu` and `self.state`.
        let mut hidden_ids: HashSet<String> = HashSet::new();
        let call_result: Result<CallSession, BackendError> = match plan {
            StartPlan::Direct {
                call,
                hidden_ids: h,
            } => {
                hidden_ids = h;
                match tokio::time::timeout(Duration::from_secs(5), backend.save_private_call(&call))
                    .await
                {
                    Ok(Ok(())) => Ok(call),
                    Ok(Err(err)) => Err(err),
                    Err(_) => Err(BackendError::Unavailable(
                        "saving private call timed out".to_string(),
                    )),
                }
            }
            StartPlan::Group {
                st_by_client,
                evaluator,
                dm_records,
            } => {
                // For group calls, run inside the store's locked transaction with a
                // shared 2s lookup budget for offline accounts and push reachability.
                let srv = Arc::clone(server);
                let eval_clone = evaluator;
                let caller_id = cid.clone();
                let caller_uid_c = caller_uid.clone();
                let caller_key_c = caller_key.clone();
                let caller_dev_c = caller_dev.clone();
                let conv_id = request.conversation_id.clone();
                let push_clone = push.cloned();
                let hidden_out = Arc::new(Mutex::new(HashSet::<String>::new()));
                let hidden_capture = Arc::clone(&hidden_out);
                let group_fut = backend.start_private_group_call(
                    &caller_uid,
                    &request.conversation_id,
                    Box::new(move |group: Conversation| {
                        Box::pin(async move {
                            let Some(caller_client) = srv.client_by_id(&caller_id) else {
                                return Err(BackendError::Unavailable(
                                    CallError::Denied.to_string(),
                                ));
                            };
                            let call_id = new_uuid_v4().map_err(|_| {
                                BackendError::Unavailable("call id unavailable".into())
                            })?;
                            let uids: Vec<String> = group
                                .members
                                .iter()
                                .filter(|m| !m.pending)
                                .map(|m| m.unique_id.clone())
                                .collect();
                            let lookup_deadline = Instant::now() + Duration::from_secs(2);
                            let now = now_unix_secs();
                            let mut call = CallSession {
                                id: call_id,
                                conversation_id: conv_id,
                                caller: caller_uid_c.clone(),
                                created_at: now,
                                ring_until: now + ring_secs,
                                ended_at: 0,
                                revision: 1,
                                key_binding: true,
                                participants: vec![CallParticipant {
                                    unique_id: caller_uid_c.clone(),
                                    client_id: caller_id.clone(),
                                    state: "accepted".to_string(),
                                    public_key: caller_key_c,
                                    device_id: caller_dev_c,
                                }],
                            };
                            let mut hidden_local = HashSet::new();
                            for uid in uids {
                                if uid == caller_uid_c {
                                    continue;
                                }
                                let remaining =
                                    lookup_deadline.saturating_duration_since(Instant::now());
                                if remaining.is_zero() {
                                    return Err(BackendError::Unavailable(
                                        "call participant lookup timed out".to_string(),
                                    ));
                                }
                                let account =
                                    match Self::callee_account_id_within(&srv, &uid, remaining)
                                        .await
                                    {
                                        Ok(Some(id)) => id,
                                        Ok(None) => continue,
                                        Err(()) => {
                                            return Err(BackendError::Unavailable(
                                                "call participant lookup timed out".to_string(),
                                            ));
                                        }
                                    };
                                if !eval_clone
                                    .evaluate(account, 0, &Capability::CONNECT)
                                    .allowed
                                {
                                    continue;
                                }
                                let mut sessions = Vec::new();
                                for target in Self::sessions_of(&srv, &uid) {
                                    if !target.is_authed() || target.user_id() <= 0 {
                                        continue;
                                    }
                                    if !srv.role_poke_target_visible(
                                        &eval_clone,
                                        &caller_client,
                                        &target.id(),
                                    ) {
                                        hidden_local.insert(target.id());
                                        continue;
                                    }
                                    if target.rules_blocked()
                                        || st_by_client.contains_key(&target.id())
                                    {
                                        continue;
                                    }
                                    sessions.push(target);
                                }
                                let remaining =
                                    lookup_deadline.saturating_duration_since(Instant::now());
                                let phones = match Self::push_reachable_within(
                                    push_clone.as_ref(),
                                    &uid,
                                    remaining,
                                )
                                .await
                                {
                                    Ok(r) => r,
                                    Err(()) => {
                                        return Err(BackendError::Unavailable(
                                            "call participant lookup timed out".to_string(),
                                        ));
                                    }
                                };
                                if sessions.len() == 1 && !phones {
                                    let target = &sessions[0];
                                    let client_rec = target.dm_key_record();
                                    let target_key = if !client_rec.is_empty() {
                                        Some(client_rec)
                                    } else {
                                        dm_records
                                            .get(&target.id())
                                            .filter(|r| !r.is_empty())
                                            .cloned()
                                            .or_else(|| {
                                                srv.deps
                                                    .state
                                                    .as_ref()
                                                    .and_then(|s| s.get_client(&target.id()))
                                                    .and_then(|sc| {
                                                        canonical_dm_key(&sc.e2e_public_key)
                                                    })
                                            })
                                    };
                                    let Some(key) = target_key else {
                                        continue;
                                    };
                                    call.participants.push(CallParticipant {
                                        unique_id: uid,
                                        client_id: target.id(),
                                        state: "ringing".to_string(),
                                        public_key: key,
                                        device_id: target.device_id(),
                                    });
                                } else if !sessions.is_empty() || phones {
                                    call.participants.push(CallParticipant {
                                        unique_id: uid,
                                        client_id: String::new(),
                                        state: "ringing".to_string(),
                                        public_key: String::new(),
                                        device_id: String::new(),
                                    });
                                }
                            }
                            if Instant::now() >= lookup_deadline {
                                return Err(BackendError::Unavailable(
                                    "call participant lookup timed out".to_string(),
                                ));
                            }
                            if call.participants.len() < 2 {
                                return Err(BackendError::Unavailable(
                                    CallError::Denied.to_string(),
                                ));
                            }
                            *hidden_capture.lock().unwrap_or_else(|e| e.into_inner()) =
                                hidden_local;
                            Ok(call)
                        })
                    }),
                );
                let res = match tokio::time::timeout(Duration::from_secs(5), group_fut).await {
                    Ok(r) => r,
                    Err(_) => Err(BackendError::Unavailable(
                        "starting private group call timed out".to_string(),
                    )),
                };
                if res.is_ok() {
                    hidden_ids =
                        std::mem::take(&mut *hidden_out.lock().unwrap_or_else(|e| e.into_inner()));
                }
                res
            }
        };

        let mut call = match call_result {
            Ok(c) => c,
            Err(err) => {
                drop(_start_guard);
                let msg = err.to_string();
                let wire_msg = if msg == ERR_CALL_KEY_UNAVAILABLE {
                    ERR_CALL_KEY_UNAVAILABLE
                } else {
                    "call unavailable: no available participants or storage failure"
                };
                return server
                    .send_metadata_error_for(client, origin, ERR_CODE_UNAVAILABLE, wire_msg)
                    .await;
            }
        };

        // Phase 3: Re-acquire locks, revalidate caller authorization and
        // session availability, and publish atomically.
        let abort_cleanup = {
            let _meta = server.role_metadata_mu.lock().await;
            let mut st = self.state.lock().await;
            let eval_ok = server.require_role_session(client).ok().is_some_and(|ev| {
                client.is_authed()
                    && !client.is_closed()
                    && client.user_id() > 0
                    && !client.rules_blocked()
                    && ev
                        .evaluate(client.user_id(), 0, &Capability::CONNECT)
                        .allowed
            });
            let caller_free = !st.by_client.contains_key(&cid);
            // If any bound callee session became busy during persistence, unbind
            // it to multi-device ringing or cancel if caller is gone.
            let mut valid = eval_ok && caller_free;
            if valid {
                for part in &mut call.participants {
                    if part.client_id != cid
                        && !part.client_id.is_empty()
                        && st.by_client.contains_key(&part.client_id)
                    {
                        if call.conversation_id.is_empty() {
                            valid = false;
                            break;
                        }
                        part.client_id.clear();
                        part.public_key.clear();
                        part.device_id.clear();
                    }
                }
            }
            if !valid {
                drop(st);
                drop(_meta);
                drop(_start_guard);
                let ended = call
                    .change(&caller_uid, "leave", now_unix_secs())
                    .ok()
                    .map(|mut c| {
                        c.revision = call.revision.saturating_add(1);
                        c
                    });
                Some(ended)
            } else {
                st.max_attempted_revision
                    .insert(call.id.clone(), call.revision);
                if !hidden_ids.is_empty() {
                    st.hidden.insert(call.id.clone(), hidden_ids);
                }
                self.publish_call_locked(&mut st, server, push, call.clone());
                drop(st);
                drop(_meta);
                drop(_start_guard);
                None
            }
        };
        if let Some(ended_opt) = abort_cleanup {
            if let Some(ended) = ended_opt {
                save_call_cleanup_inner(
                    Arc::clone(&self.state),
                    Arc::clone(server),
                    Some(Arc::clone(backend)),
                    vec![ended],
                )
                .await;
            }
            return server
                .send_metadata_error_for(
                    client,
                    origin,
                    ERR_CODE_UNAVAILABLE,
                    "call unavailable: session changed during setup",
                )
                .await;
        }
        let call_id = call.id.clone();

        // Schedule ring expiry timer from `call.ring_until`, accounting for
        // time already spent in participant lookups and persistence.
        let state_arc = Arc::clone(&self.state);
        let srv_weak = Arc::downgrade(server);
        let store_clone = Arc::clone(backend);
        let push_clone = push.cloned();
        let ring_until_time = UNIX_EPOCH + Duration::from_secs(call.ring_until.max(0) as u64);
        let ring_wait = ring_until_time
            .duration_since(SystemTime::now())
            .unwrap_or(Duration::ZERO)
            .min(self.ring_timeout);
        let retire_delay = self.retire_delay;
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                if !ring_wait.is_zero() {
                    tokio::time::sleep(ring_wait).await;
                }
                if let Some(srv) = srv_weak.upgrade() {
                    expire_private_call_inner(
                        state_arc,
                        srv,
                        Some(store_clone),
                        push_clone,
                        call_id,
                        retire_delay,
                    )
                    .await;
                }
            });
        }

        server
            .write_metadata_reply(
                client,
                MSG_CALL_RESULT,
                &CallResult {
                    action: "start".to_string(),
                    call: Some(call),
                    ..Default::default()
                },
            )
            .await
    }

    #[allow(clippy::too_many_arguments)]
    fn build_call_participants(
        &self,
        st: &PrivateCallsState,
        server: &TcpServer,
        evaluator: &RoleEvaluator,
        caller: &Client,
        caller_uid: &str,
        caller_id: &str,
        caller_key: &str,
        caller_dev: &str,
        conversation_id: &str,
        uids: &[String],
        accounts: &HashMap<String, i64>,
        pushes: &HashMap<String, bool>,
        hidden_out: &mut HashSet<String>,
    ) -> Result<CallSession, BackendError> {
        let now = now_unix_secs();
        let call_id =
            new_uuid_v4().map_err(|_| BackendError::Unavailable("call id unavailable".into()))?;
        let mut call = CallSession {
            id: call_id,
            conversation_id: conversation_id.to_string(),
            caller: caller_uid.to_string(),
            created_at: now,
            ring_until: now + ring_timeout_secs(self.ring_timeout),
            ended_at: 0,
            revision: 1,
            key_binding: true,
            participants: vec![CallParticipant {
                unique_id: caller_uid.to_string(),
                client_id: caller_id.to_string(),
                state: "accepted".to_string(),
                public_key: caller_key.to_string(),
                device_id: caller_dev.to_string(),
            }],
        };
        for uid in uids {
            if uid == caller_uid {
                continue;
            }
            let Some(&account) = accounts.get(uid) else {
                continue;
            };
            if !evaluator.evaluate(account, 0, &Capability::CONNECT).allowed {
                continue;
            }
            let (sessions, unseen) = self.call_targets(st, server, evaluator, caller, uid);
            for s in unseen {
                hidden_out.insert(s.id());
            }
            let phones = pushes.get(uid).copied().unwrap_or(false);
            if sessions.len() == 1 && !phones {
                let target = &sessions[0];
                let Some(key) = self.sender_dm_key(server, target) else {
                    if !conversation_id.is_empty() {
                        continue;
                    }
                    return Err(BackendError::Unavailable(
                        ERR_CALL_KEY_UNAVAILABLE.to_string(),
                    ));
                };
                call.participants.push(CallParticipant {
                    unique_id: uid.clone(),
                    client_id: target.id(),
                    state: "ringing".to_string(),
                    public_key: key,
                    device_id: target.device_id(),
                });
            } else if !sessions.is_empty() || phones {
                call.participants.push(CallParticipant {
                    unique_id: uid.clone(),
                    client_id: String::new(),
                    state: "ringing".to_string(),
                    public_key: String::new(),
                    device_id: String::new(),
                });
            }
        }
        if call.participants.len() < 2 {
            return Err(BackendError::Unavailable(CallError::Denied.to_string()));
        }
        Ok(call)
    }

    #[allow(clippy::too_many_arguments)]
    async fn change_private_call(
        &self,
        server: &Arc<TcpServer>,
        backend: &Arc<dyn PrivateCallStore>,
        push: Option<&Arc<dyn PushNotifyHook>>,
        client: &Client,
        origin: MessageType,
        request: &CallRequest,
    ) -> Result<(), DispatchError> {
        enum ActionOutcome {
            RoleError(AuthzError),
            Refuse(u16, String),
            Reply(CallSession),
            RelaySignal {
                target_client_id: String,
                payload: Vec<u8>,
                call: CallSession,
            },
        }

        let outcome = {
            let mut st = self.state.lock().await;
            let cid = client.id();
            let uid = client.unique_id();
            match server.require_role_session(client) {
                Err(err) => ActionOutcome::RoleError(err),
                Ok(evaluator) => match st.calls.get(&request.id).cloned() {
                    None => ActionOutcome::Refuse(
                        ERR_CODE_PERMISSION_DENIED,
                        CallError::Denied.to_string(),
                    ),
                    Some(call) => match call.participant(&uid).cloned() {
                        None => ActionOutcome::Refuse(
                            ERR_CODE_PERMISSION_DENIED,
                            CallError::Denied.to_string(),
                        ),
                        Some(participant) => {
                            let unbound =
                                participant.client_id.is_empty() && participant.state == "ringing";
                            if participant.client_id != cid && !unbound {
                                if request.action == "get" {
                                    ActionOutcome::Reply(call)
                                } else {
                                    ActionOutcome::Refuse(
                                        ERR_CODE_PERMISSION_DENIED,
                                        CallError::Denied.to_string(),
                                    )
                                }
                            } else if unbound
                                && !matches!(request.action.as_str(), "get" | "accept" | "decline")
                            {
                                ActionOutcome::Refuse(
                                    ERR_CODE_PERMISSION_DENIED,
                                    CallError::Denied.to_string(),
                                )
                            } else {
                                match request.action.as_str() {
                                    "get" => ActionOutcome::Reply(call),
                                    "signal" => {
                                        if !self.call_signal_rate.allow(&uid, Instant::now()) {
                                            ActionOutcome::Refuse(
                                                ERR_CODE_MALFORMED,
                                                "call signal rate limit exceeded".to_string(),
                                            )
                                        } else if call.ended_at != 0
                                            || participant.state != "accepted"
                                        {
                                            ActionOutcome::Refuse(
                                                ERR_CODE_PERMISSION_DENIED,
                                                CallError::Denied.to_string(),
                                            )
                                        } else {
                                            let target = call.participant(&request.target).cloned();
                                            match target {
                                                Some(t)
                                                    if t.state == "accepted"
                                                        && t.unique_id != uid
                                                        && request.signal.len()
                                                            <= MAX_CALL_SIGNAL_BYTES =>
                                                {
                                                    match STANDARD.decode(request.signal.as_bytes())
                                                    {
                                                        Ok(raw)
                                                            if raw.len()
                                                                >= MIN_CALL_SIGNAL_RAW_BYTES
                                                                && STANDARD.encode(&raw)
                                                                    == request.signal =>
                                                        {
                                                            let sig = CallSignal {
                                                                call_id: call.id.clone(),
                                                                from: uid.clone(),
                                                                to: t.unique_id.clone(),
                                                                body: request.signal.clone(),
                                                            };
                                                            let payload = event_envelope(
                                                                EVENT_PRIVATE_CALL_SIGNAL,
                                                                &serde_json::json!({
                                                                    "call_id": sig.call_id,
                                                                    "from": sig.from,
                                                                    "to": sig.to,
                                                                    "body": sig.body,
                                                                }),
                                                            )
                                                            .map_err(|e| {
                                                                DispatchError::Protocol(
                                                                    e.to_string(),
                                                                )
                                                            })?;
                                                            if server.deps.broadcast.is_none() {
                                                                return Err(
                                                                    DispatchError::Protocol(
                                                                        "call broadcaster unavailable"
                                                                            .to_string(),
                                                                    ),
                                                                );
                                                            }
                                                            ActionOutcome::RelaySignal {
                                                                target_client_id: t.client_id,
                                                                payload,
                                                                call,
                                                            }
                                                        }
                                                        _ => ActionOutcome::Refuse(
                                                            ERR_CODE_MALFORMED,
                                                            "invalid encrypted call signal"
                                                                .to_string(),
                                                        ),
                                                    }
                                                }
                                                _ => ActionOutcome::Refuse(
                                                    ERR_CODE_MALFORMED,
                                                    "invalid call signal".to_string(),
                                                ),
                                            }
                                        }
                                    }
                                    _ => {
                                        if request.action == "accept"
                                            && !evaluator
                                                .evaluate(client.user_id(), 0, &Capability::CONNECT)
                                                .allowed
                                        {
                                            ActionOutcome::Refuse(
                                                ERR_CODE_PERMISSION_DENIED,
                                                "calling is not permitted".to_string(),
                                            )
                                        } else if request.action == "accept"
                                            && st
                                                .by_client
                                                .get(&cid)
                                                .is_some_and(|bound| bound != &call.id)
                                        {
                                            ActionOutcome::Refuse(
                                                ERR_CODE_PERMISSION_DENIED,
                                                "this session is already in another call"
                                                    .to_string(),
                                            )
                                        } else {
                                            match call.change(
                                                &uid,
                                                &request.action,
                                                now_unix_secs(),
                                            ) {
                                                Err(err) => ActionOutcome::Refuse(
                                                    ERR_CODE_MALFORMED,
                                                    err.to_string(),
                                                ),
                                                Ok(mut next) => {
                                                    let mut key_ok = true;
                                                    if unbound && request.action == "accept" {
                                                        if let Some(key) =
                                                            self.sender_dm_key(server, client)
                                                        {
                                                            let dev = client.device_id();
                                                            for p in &mut next.participants {
                                                                if p.unique_id == uid {
                                                                    p.client_id = cid.clone();
                                                                    p.public_key = key.clone();
                                                                    p.device_id = dev.clone();
                                                                }
                                                            }
                                                        } else {
                                                            key_ok = false;
                                                        }
                                                    }
                                                    if !key_ok {
                                                        ActionOutcome::Refuse(
                                                            ERR_CODE_UNAVAILABLE,
                                                            ERR_CALL_KEY_UNAVAILABLE.to_string(),
                                                        )
                                                    } else {
                                                        // Advance revision strictly past any
                                                        // previously attempted save (never reusing
                                                        // a revision after an uncertain save outcome)
                                                        // and serialize per-call persistence.
                                                        let can_persist = {
                                                            let mut p = self
                                                                .pending
                                                                .lock()
                                                                .unwrap_or_else(|e| e.into_inner());
                                                            if p.calls.contains(&call.id)
                                                                || (unbound
                                                                    && request.action == "accept"
                                                                    && p.clients.contains(&cid))
                                                            {
                                                                false
                                                            } else {
                                                                p.calls.insert(call.id.clone());
                                                                if unbound
                                                                    && request.action == "accept"
                                                                {
                                                                    p.clients.insert(cid.clone());
                                                                }
                                                                true
                                                            }
                                                        };
                                                        if !can_persist {
                                                            ActionOutcome::Refuse(
                                                                ERR_CODE_UNAVAILABLE,
                                                                "call transition already in progress"
                                                                    .to_string(),
                                                            )
                                                        } else {
                                                            let _op_guard = PendingOpGuard {
                                                                pending: Arc::clone(&self.pending),
                                                                clients: if unbound
                                                                    && request.action == "accept"
                                                                {
                                                                    vec![cid.clone()]
                                                                } else {
                                                                    Vec::new()
                                                                },
                                                                call_id: Some(call.id.clone()),
                                                                count_start: false,
                                                            };
                                                            reserve_next_revision(
                                                                &mut st, &mut next,
                                                            );
                                                            let expected_rev = call.revision;
                                                            drop(st);
                                                            let save_res = tokio::time::timeout(
                                                                Duration::from_secs(5),
                                                                backend.save_private_call(&next),
                                                            )
                                                            .await;
                                                            if save_res.is_err()
                                                                || save_res
                                                                    .is_ok_and(|r| r.is_err())
                                                            {
                                                                ActionOutcome::Refuse(
                                                                    ERR_CODE_UNAVAILABLE,
                                                                    "call change could not be saved"
                                                                        .to_string(),
                                                                )
                                                            } else {
                                                                let mut st =
                                                                    self.state.lock().await;
                                                                let still_current = st
                                                                    .calls
                                                                    .get(&next.id)
                                                                    .is_some_and(|cur| {
                                                                        cur.revision == expected_rev
                                                                    });
                                                                if !still_current {
                                                                    ActionOutcome::Refuse(
                                                                        ERR_CODE_UNAVAILABLE,
                                                                        "call state changed during save"
                                                                            .to_string(),
                                                                    )
                                                                } else {
                                                                    self.publish_call_locked(
                                                                        &mut st,
                                                                        server,
                                                                        push,
                                                                        next.clone(),
                                                                    );
                                                                    ActionOutcome::Reply(next)
                                                                }
                                                            }
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    },
                },
            }
        };

        // Reply and signal delivery happen AFTER releasing private_calls lock.
        match outcome {
            ActionOutcome::RoleError(err) => server.send_role_error(client, origin, err).await,
            ActionOutcome::Refuse(code, msg) => {
                server.send_error_for(client, origin, code, &msg).await
            }
            ActionOutcome::Reply(call) => {
                let view = project_call(&call, client);
                server
                    .write_committed_reply(
                        client,
                        MSG_CALL_RESULT,
                        &CallResult {
                            action: request.action.clone(),
                            call: Some(view),
                            ..Default::default()
                        },
                    )
                    .await
            }
            ActionOutcome::RelaySignal {
                target_client_id,
                payload,
                call,
            } => {
                if let Some(bc) = server.deps.broadcast.as_ref()
                    && bc.broadcast_to_client(&target_client_id, &payload).is_err()
                {
                    return server
                        .send_error_for(
                            client,
                            origin,
                            ERR_CODE_UNAVAILABLE,
                            "call peer unavailable",
                        )
                        .await;
                }
                let view = project_call(&call, client);
                server
                    .write_committed_reply(
                        client,
                        MSG_CALL_RESULT,
                        &CallResult {
                            action: request.action.clone(),
                            call: Some(view),
                            ..Default::default()
                        },
                    )
                    .await
            }
        }
    }

    fn publish_call_locked(
        &self,
        st: &mut PrivateCallsState,
        server: &Arc<TcpServer>,
        push: Option<&Arc<dyn PushNotifyHook>>,
        call: CallSession,
    ) {
        publish_call_locked_inner(st, server, push, call, &self.state, self.retire_delay);
    }

    /// Cleans up a disconnecting session's participation in any live private
    /// call (`disconnectPrivateCall` in `private_calls.go`).
    pub async fn disconnect_client(
        &self,
        server: &Arc<TcpServer>,
        store: Option<&Arc<dyn PrivateCallStore>>,
        push: Option<&Arc<dyn PushNotifyHook>>,
        client_id: &str,
    ) {
        self.clear_dm_key_record(client_id);
        let to_save = {
            let mut st = self.state.lock().await;
            let Some(call_id) = st.by_client.get(client_id).cloned() else {
                return;
            };
            let Some(call) = st.calls.get(&call_id).cloned() else {
                st.by_client.remove(client_id);
                return;
            };
            let mut updated = None;
            for p in &call.participants {
                if p.client_id != client_id {
                    continue;
                }
                let action = if p.state == "ringing" {
                    "decline"
                } else {
                    "leave"
                };
                if let Ok(mut next) = call.change(&p.unique_id, action, now_unix_secs()) {
                    reserve_next_revision(&mut st, &mut next);
                    self.publish_call_locked(&mut st, server, push, next.clone());
                    updated = Some(next);
                }
                break;
            }
            updated
        };
        if let Some(call) = to_save {
            save_call_cleanup_inner(
                Arc::clone(&self.state),
                Arc::clone(server),
                store.cloned(),
                vec![call],
            )
            .await;
        }
    }

    /// The running private group calls, for the call counts of the group list
    /// (`conversationCallSnapshot` in `conversation_call_summary.go`).
    pub async fn conversation_call_snapshot(&self) -> Vec<CallSession> {
        let st = self.state.lock().await;
        st.calls
            .values()
            .filter(|c| !c.conversation_id.is_empty() && c.ended_at == 0)
            .cloned()
            .collect()
    }

    /// Revokes `uid`'s participation in any active private group call for
    /// `group_id` (`removeConversationCaller` in `private_calls.go`).
    pub async fn remove_conversation_caller(
        &self,
        server: &Arc<TcpServer>,
        store: Option<&Arc<dyn PrivateCallStore>>,
        push: Option<&Arc<dyn PushNotifyHook>>,
        group_id: &str,
        uid: &str,
    ) {
        let to_save = {
            let mut st = self.state.lock().await;
            let matching: Vec<CallSession> = st
                .calls
                .values()
                .filter(|c| c.conversation_id == group_id && c.ended_at == 0)
                .cloned()
                .collect();
            let mut updated = Vec::new();
            let now = now_unix_secs();
            for call in matching {
                let Some(p) = call.participant(uid) else {
                    continue;
                };
                let action = if p.state == "ringing" {
                    "decline"
                } else {
                    "leave"
                };
                if let Ok(mut next) = call.change(uid, action, now) {
                    reserve_next_revision(&mut st, &mut next);
                    self.publish_call_locked(&mut st, server, push, next.clone());
                    updated.push(next);
                }
            }
            updated
        };
        if !to_save.is_empty() {
            save_call_cleanup_inner(
                Arc::clone(&self.state),
                Arc::clone(server),
                store.cloned(),
                to_save,
            )
            .await;
        }
    }

    /// Returns a snapshot of a live call by ID (useful for tests/diagnostics).
    pub async fn live_call(&self, call_id: &str) -> Option<CallSession> {
        self.state.lock().await.calls.get(call_id).cloned()
    }
}

fn publish_call_locked_inner(
    st: &mut PrivateCallsState,
    server: &Arc<TcpServer>,
    push: Option<&Arc<dyn PushNotifyHook>>,
    call: CallSession,
    state_arc: &Arc<tokio::sync::Mutex<PrivateCallsState>>,
    retire_delay: Duration,
) {
    let previous = st.calls.get(&call.id).cloned().unwrap_or_default();
    st.calls.insert(call.id.clone(), call.clone());
    for p in &call.participants {
        if p.client_id.is_empty() {
            continue;
        }
        if call.ended_at == 0 && (p.state == "accepted" || p.state == "ringing") {
            st.by_client.insert(p.client_id.clone(), call.id.clone());
        } else if st.by_client.get(&p.client_id) == Some(&call.id) {
            st.by_client.remove(&p.client_id);
        }
    }
    if let Some(bc) = server.deps.broadcast.as_ref()
        && let Ok(payload) =
            event_envelope(EVENT_PRIVATE_CALL, &serde_json::json!({ "id": call.id }))
    {
        let mut sent = HashSet::new();
        let hidden = st.hidden.get(&call.id);
        for p in &call.participants {
            for session in PrivateCallsManager::sessions_of(server, &p.unique_id) {
                let sid = session.id();
                let is_hidden = hidden.is_some_and(|h| h.contains(&sid));
                if !sent.contains(&sid) && (!is_hidden || p.client_id == sid) {
                    sent.insert(sid.clone());
                    let _ = bc.broadcast_to_client(&sid, &payload);
                }
            }
        }
    }
    if call.ended_at != 0 && previous.ended_at == 0 {
        let state_clone = Arc::clone(state_arc);
        let srv_weak = Arc::downgrade(server);
        let call_id = call.id.clone();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                tokio::time::sleep(retire_delay).await;
                if let Some(srv) = srv_weak.upgrade() {
                    retire_private_call_inner(state_clone, srv, call_id).await;
                }
            });
        }
    }
    push_call_changes_locked(server, push, &previous, &call);
}

fn push_call_changes_locked(
    server: &TcpServer,
    push: Option<&Arc<dyn PushNotifyHook>>,
    previous: &CallSession,
    call: &CallSession,
) {
    let Some(push) = push else {
        return;
    };
    let is_ringing = |c: &CallSession, uid: &str| {
        c.ended_at == 0
            && c.participants
                .iter()
                .any(|p| p.unique_id == uid && p.state == "ringing")
    };
    let tag = format!("call:{}", call.id);
    for p in &call.participants {
        let was = is_ringing(previous, &p.unique_id);
        let is = is_ringing(call, &p.unique_id);
        if is && !was {
            let from = call
                .participants
                .iter()
                .find(|c| c.unique_id == call.caller)
                .and_then(|c| server.client_by_id(&c.client_id))
                .map(|c| c.nickname())
                .unwrap_or_default();
            push.push_notify(
                &p.unique_id,
                CallPushNotice {
                    kind: "call",
                    tag: tag.clone(),
                    from,
                },
            );
        } else if was && !is {
            push.push_clear(&p.unique_id, &tag);
        }
    }
}

async fn expire_private_call_inner(
    state_arc: Arc<tokio::sync::Mutex<PrivateCallsState>>,
    server: Arc<TcpServer>,
    store: Option<Arc<dyn PrivateCallStore>>,
    push: Option<Arc<dyn PushNotifyHook>>,
    call_id: String,
    retire_delay: Duration,
) {
    loop {
        if server.is_stopping() {
            return;
        }
        let outcome = {
            let mut st = state_arc.lock().await;
            let Some(call) = st.calls.get(&call_id).cloned() else {
                return;
            };
            if call.ended_at != 0 {
                return;
            }
            let now = now_unix_secs();
            if now < call.ring_until {
                Err((call.ring_until - now) as u64)
            } else {
                let (mut next, changed) = call.expire(now);
                if !changed {
                    return;
                }
                reserve_next_revision(&mut st, &mut next);
                publish_call_locked_inner(
                    &mut st,
                    &server,
                    push.as_ref(),
                    next.clone(),
                    &state_arc,
                    retire_delay,
                );
                Ok(next)
            }
        };
        match outcome {
            Ok(next) => {
                save_call_cleanup_inner(state_arc, server, store, vec![next]).await;
                return;
            }
            Err(wait_secs) => {
                // Wall clock has not yet reached `ring_until`; wait and retry so
                // sub-second timers or clock jitter never drop ring expiration.
                let sleep_for = Duration::from_secs(wait_secs).min(Duration::from_millis(250));
                tokio::time::sleep(sleep_for.max(Duration::from_millis(25))).await;
            }
        }
    }
}

async fn save_call_cleanup_inner(
    state_arc: Arc<tokio::sync::Mutex<PrivateCallsState>>,
    server: Arc<TcpServer>,
    store: Option<Arc<dyn PrivateCallStore>>,
    calls: Vec<CallSession>,
) {
    let Some(backend) = store else {
        return;
    };
    for call in calls {
        let saved =
            tokio::time::timeout(Duration::from_secs(5), backend.save_private_call(&call)).await;
        if saved.is_err() || saved.as_ref().is_ok_and(Result::is_err) {
            tracing::warn!(call_id = %call.id, "private call cleanup persistence failed");
            if server.is_stopping() {
                continue;
            }
            let should_retry = {
                let mut st = state_arc.lock().await;
                st.dirty.insert(call.id.clone())
            };
            if should_retry {
                let st_clone = Arc::clone(&state_arc);
                let srv_weak = Arc::downgrade(&server);
                let backend_clone = Arc::clone(&backend);
                let cid = call.id.clone();
                if let Ok(handle) = tokio::runtime::Handle::try_current() {
                    handle.spawn(async move {
                        loop {
                            tokio::time::sleep(Duration::from_secs(10)).await;
                            let Some(srv) = srv_weak.upgrade() else {
                                return;
                            };
                            if srv.is_stopping() {
                                return;
                            }
                            let current = st_clone.lock().await.calls.get(&cid).cloned();
                            let Some(cur) = current else {
                                st_clone.lock().await.dirty.remove(&cid);
                                return;
                            };
                            let retry_res = tokio::time::timeout(
                                Duration::from_secs(5),
                                backend_clone.save_private_call(&cur),
                            )
                            .await;
                            if retry_res.is_ok_and(|r| r.is_ok()) {
                                let mut st = st_clone.lock().await;
                                let unchanged = st
                                    .calls
                                    .get(&cid)
                                    .is_none_or(|latest| latest.revision == cur.revision);
                                if unchanged {
                                    st.dirty.remove(&cid);
                                    return;
                                }
                                // Call was mutated again during the save; keep dirty and retry.
                                continue;
                            }
                            tracing::warn!(
                                call_id = %cid,
                                "private call cleanup persistence retry failed"
                            );
                        }
                    });
                }
            }
            continue;
        }
        let mut st = state_arc.lock().await;
        if st
            .calls
            .get(&call.id)
            .is_none_or(|latest| latest.revision == call.revision)
        {
            st.dirty.remove(&call.id);
        }
    }
}

async fn retire_private_call_inner(
    state_arc: Arc<tokio::sync::Mutex<PrivateCallsState>>,
    server: Arc<TcpServer>,
    call_id: String,
) {
    loop {
        if server.is_stopping() {
            return;
        }
        let dirty = {
            let mut st = state_arc.lock().await;
            if st.dirty.contains(&call_id) {
                true
            } else {
                st.calls.remove(&call_id);
                st.hidden.remove(&call_id);
                st.max_attempted_revision.remove(&call_id);
                false
            }
        };
        if !dirty {
            return;
        }
        tokio::time::sleep(Duration::from_secs(10)).await;
    }
}
