//! Private E2EE group conversations, activity signals (typing + shared read
//! receipts), live call summaries, private-group file authorization/guards,
//! and channel discussions/forums (port of `conversation.go`,
//! `conversation_activity.go`, `conversation_call_summary.go`,
//! `conversation_files.go`, and `discussion.go`).

use std::collections::{HashMap, HashSet};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use noxa_authorization::Capability;
use noxa_netproto::{
    CallSession, Conversation, ConversationReadEvent, ConversationRequest, ConversationResult,
    ConversationTypingEvent, DiscussionRequest, Error as WireError, Frame, MSG_CONVERSATION_RESULT,
    MSG_DISCUSSION_RESULT, MSG_ERROR, MessageType, READ_SCOPE_CONVERSATION, ReadMarker, Typing,
    decode,
};
use noxa_store::FileRecord;
use serde::{Deserialize, Serialize};

use crate::chatx_handlers::{body_digest, strip_attachment_refs};
use crate::content_ext::ChatContentExtension;
use crate::content_store::ContentStoreError;
use crate::hub::{
    Client, DispatchError, ERR_CODE_MALFORMED, ERR_CODE_NOT_FOUND, ERR_CODE_PERMISSION_DENIED,
    ERR_CODE_UNAVAILABLE, ROLE_CHANNEL_DELIVERY, TcpServer, event_envelope,
};

// --- Event type constants ---

pub const EVENT_CONVERSATION_CHANGED: &str = "conversation_changed";
pub const EVENT_CONVERSATION_TYPING: &str = "conversation_typing";
pub const EVENT_CONVERSATION_READ: &str = "conversation_read";
pub const EVENT_DISCUSSION_CHANGED: &str = "discussion_changed";

/// How long a leave/remove suppresses already-queued activity events (30s).
pub const CONVERSATION_ACTIVITY_REVOCATION_WINDOW: Duration = Duration::from_secs(30);

/// Reserved scope-0 folder root for private-group attachments.
pub const CONVERSATION_FILE_ROOT: &str = "private-groups";

/// Positive membership cache TTL for per-chunk file-transfer guards (5s).
pub const CONVERSATION_FILE_ACCESS_TTL: Duration = Duration::from_secs(5);

/// Error message when a private-group file operation is denied.
pub const ERR_CONVERSATION_FILE_DENIED: &str = "private group file unavailable or access denied";

// --- UUID & naming helpers ---

/// Reports whether `id` is a canonical lowercase RFC 4122 UUID
/// (`8-4-4-4-12` lowercase hex).
#[must_use]
pub fn canonical_conversation_id(id: &str) -> bool {
    let bytes = id.as_bytes();
    if bytes.len() != 36 {
        return false;
    }
    for (idx, &b) in bytes.iter().enumerate() {
        if matches!(idx, 8 | 13 | 18 | 23) {
            if b != b'-' {
                return false;
            }
        } else if !matches!(b, b'0'..=b'9' | b'a'..=b'f') {
            return false;
        }
    }
    true
}

/// Validates a private-group attachment filename (`^[0-9a-f]{32}\.vcx$`).
#[must_use]
pub fn valid_conversation_attachment_name(name: &str) -> bool {
    let Some(hex_part) = name.strip_suffix(".vcx") else {
        return false;
    };
    hex_part.len() == 32
        && hex_part
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Reports whether a scope-0 folder lies inside the reserved private-group
/// namespace (case-insensitive first segment to defeat case-folding filesystems).
#[must_use]
pub fn conversation_folder_reserved(scope: i64, folder: &str) -> bool {
    if scope != 0 || folder.is_empty() {
        return false;
    }
    let first = folder.split('/').next().unwrap_or("");
    first.eq_ignore_ascii_case(CONVERSATION_FILE_ROOT)
}

/// Extracts the canonical conversation UUID from `"private-groups/<uuid>"`.
#[must_use]
pub fn conversation_folder_id(folder: &str) -> Option<&str> {
    let rest = folder
        .strip_prefix(CONVERSATION_FILE_ROOT)?
        .strip_prefix('/')?;
    if canonical_conversation_id(rest) {
        Some(rest)
    } else {
        None
    }
}

/// Hides private-group folders from scope-0 file listings (`filterConversationFolders`).
#[must_use]
pub fn filter_conversation_folders(scope: i64, folders: Vec<String>) -> Vec<String> {
    if scope != 0 {
        return folders;
    }
    folders
        .into_iter()
        .filter(|f| !conversation_folder_reserved(scope, f))
        .collect()
}

/// Drops other users' sealed attachments from scope-0 listings (`hideForeignSealedFiles`).
#[must_use]
pub fn hide_foreign_sealed_files(
    scope: i64,
    uploader: &str,
    files: Vec<FileRecord>,
) -> Vec<FileRecord> {
    if scope != 0 {
        return files;
    }
    files
        .into_iter()
        .filter(|rec| !rec.encrypted || rec.uploader == uploader)
        .collect()
}

fn conversation_access_key(uid: &str, group: &str) -> String {
    format!("{uid}\0{group}")
}

// --- conversation_call_summary.go ---

/// Annotates `conversation` with active accepted call counts for an accepted
/// (non-pending) viewer (`applyConversationCalls`).
pub fn apply_conversation_calls(c: &mut Conversation, uid: &str, calls: &[CallSession]) {
    let Some(viewer) = c.member(uid) else {
        return;
    };
    if viewer.pending {
        return;
    }
    for call in calls {
        if call.conversation_id != c.id || call.ended_at != 0 {
            continue;
        }
        let mut count = 0i64;
        for participant in &call.participants {
            if let Some(member) = c.member(&participant.unique_id)
                && !member.pending
                && participant.state == "accepted"
            {
                count += 1;
            }
        }
        if count > 0 {
            c.active_call_count += 1;
            c.call_participant_count += count;
        }
    }
}

// --- conversation_activity.go revocation & relay envelope ---

/// Tracks recent leave/remove revocations so queued typing/read events cannot
/// reach a departed member (`conversationActivityRevocations`).
pub struct ConversationActivityRevocations {
    inner: Mutex<ConversationActivityRevocationsInner>,
}

struct ConversationActivityRevocationsInner {
    revoked: HashMap<String, Instant>,
    last_cleanup: Instant,
}

const CONVERSATION_TRACKER_SOFT_LIMIT: usize = 2048;
const CONVERSATION_TRACKER_HARD_LIMIT: usize = 8192;

impl Default for ConversationActivityRevocations {
    fn default() -> Self {
        Self::new()
    }
}

impl ConversationActivityRevocations {
    #[must_use]
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(ConversationActivityRevocationsInner {
                revoked: HashMap::new(),
                last_cleanup: Instant::now(),
            }),
        }
    }

    pub fn revoke(&self, uid: &str, group: &str, now: Instant) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let need_sweep = inner.revoked.len() >= CONVERSATION_TRACKER_HARD_LIMIT
            || (inner.revoked.len() > CONVERSATION_TRACKER_SOFT_LIMIT
                && now.saturating_duration_since(inner.last_cleanup) >= Duration::from_secs(10));
        if need_sweep {
            inner.revoked.retain(|_, &mut at| {
                now.saturating_duration_since(at) <= CONVERSATION_ACTIVITY_REVOCATION_WINDOW
            });
            inner.last_cleanup = now;
        }
        let key = conversation_access_key(uid, group);
        if !inner.revoked.contains_key(&key)
            && inner.revoked.len() >= CONVERSATION_TRACKER_HARD_LIMIT
            && let Some(oldest) = inner
                .revoked
                .iter()
                .min_by_key(|(_, at)| *at)
                .map(|(k, _)| k.clone())
        {
            inner.revoked.remove(&oldest);
        }
        inner.revoked.insert(key, now);
    }

    #[must_use]
    pub fn recent(&self, uid: &str, group: &str, now: Instant) -> bool {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner
            .revoked
            .get(&conversation_access_key(uid, group))
            .is_some_and(|&at| {
                now.saturating_duration_since(at) <= CONVERSATION_ACTIVITY_REVOCATION_WINDOW
            })
    }
}

#[derive(Serialize)]
struct ConversationTypingRelay {
    conversation_id: String,
    client_id: String,
    unique_id: String,
    nickname: String,
    relayed_at: i64,
}

#[derive(Serialize)]
struct ConversationReadRelay {
    client_id: String,
    conversation_id: String,
    unique_id: String,
    message_id: i64,
    relayed_at: i64,
}

fn now_unix_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or(Duration::ZERO)
        .as_millis() as i64
}

// --- conversation_files.go positive cache with revocation epoch ---

/// Short-lived positive membership cache with monotonic revocation epoch
/// (`conversationFileAccess` in `conversation_files.go`).
pub struct ConversationFileAccess {
    inner: Mutex<ConversationFileAccessInner>,
}

struct ConversationFileAccessInner {
    granted: HashMap<String, Instant>,
    revocations: u64,
    last_cleanup: Instant,
}

impl Default for ConversationFileAccess {
    fn default() -> Self {
        Self::new()
    }
}

impl ConversationFileAccess {
    #[must_use]
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(ConversationFileAccessInner {
                granted: HashMap::new(),
                revocations: 0,
                last_cleanup: Instant::now(),
            }),
        }
    }

    #[must_use]
    pub fn cached(&self, uid: &str, group: &str, now: Instant) -> bool {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner
            .granted
            .get(&conversation_access_key(uid, group))
            .is_some_and(|&expiry| now < expiry)
    }

    #[must_use]
    pub fn epoch(&self) -> u64 {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .revocations
    }

    pub fn grant(&self, uid: &str, group: &str, now: Instant, epoch: u64) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if epoch != inner.revocations {
            return;
        }
        let need_sweep = inner.granted.len() >= CONVERSATION_TRACKER_HARD_LIMIT
            || (inner.granted.len() > CONVERSATION_TRACKER_SOFT_LIMIT
                && now.saturating_duration_since(inner.last_cleanup) >= Duration::from_secs(10));
        if need_sweep {
            inner.granted.retain(|_, &mut expiry| now < expiry);
            inner.last_cleanup = now;
        }
        let key = conversation_access_key(uid, group);
        if !inner.granted.contains_key(&key)
            && inner.granted.len() >= CONVERSATION_TRACKER_HARD_LIMIT
            && let Some(oldest) = inner
                .granted
                .iter()
                .min_by_key(|(_, exp)| *exp)
                .map(|(k, _)| k.clone())
        {
            inner.granted.remove(&oldest);
        }
        let expiry = now.checked_add(CONVERSATION_FILE_ACCESS_TTL).unwrap_or(now);
        inner.granted.insert(key, expiry);
    }

    pub fn revoke(&self, uid: &str, group: &str) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.revocations = inner.revocations.wrapping_add(1);
        inner.granted.remove(&conversation_access_key(uid, group));
    }

    /// Drops a cached grant contradicted by a fresh membership check, only
    /// bumping `revocations` if the key was actually cached.
    pub fn forget(&self, uid: &str, group: &str) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let key = conversation_access_key(uid, group);
        if inner.granted.remove(&key).is_some() {
            inner.revocations = inner.revocations.wrapping_add(1);
        }
    }
}

impl ChatContentExtension {
    // --- conversation.go ---

    /// Handles `MsgConversationRequest` (`handleConversation` in `conversation.go`).
    pub async fn handle_conversation(
        &self,
        server: &TcpServer,
        client: &Client,
        origin: MessageType,
        frame: &Frame,
    ) -> Result<(), DispatchError> {
        let mut req = match decode::<ConversationRequest>(Some(frame)) {
            Ok(r) => r,
            Err(_) => {
                return server
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_MALFORMED,
                        "invalid conversation request",
                    )
                    .await;
            }
        };
        let is_read = matches!(req.action.as_str(), "list" | "get" | "history");
        match req.action.as_str() {
            "list" | "create" | "get" | "history" | "invite" | "accept" | "decline" | "leave"
            | "remove" | "transfer" | "rename" | "delete" | "delete_message" | "send"
            | "mark_read" => {}
            _ => {
                return server
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_MALFORMED,
                        "invalid conversation action",
                    )
                    .await;
            }
        }
        if req.action != "list" && req.action != "create" && !canonical_conversation_id(&req.id) {
            return server
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_MALFORMED,
                    "invalid conversation id",
                )
                .await;
        }
        if req.message_id < 0
            || (req.action == "delete_message") != (req.message_id > 0)
            || req.before_id < 0
            || req.read_message_id < 0
            || (req.action == "mark_read" && req.read_message_id == 0)
            || (req.action == "send") != req.message.is_some()
        {
            return server
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_MALFORMED,
                    "invalid conversation request",
                )
                .await;
        }
        req.device_id.clear();

        if let Err(err) = server.require_role_session(client) {
            return server.send_role_error(client, origin, err).await;
        }
        if !client.is_authed() || client.user_id() <= 0 || client.rules_blocked() {
            return server
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_PERMISSION_DENIED,
                    "sign in and accept the rules to use private groups",
                )
                .await;
        }
        req.device_id = client.device_id();
        let Some(backend) = self.conversation_store.as_ref() else {
            return server
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_UNAVAILABLE,
                    "private groups unavailable",
                )
                .await;
        };

        let uid = client.unique_id();
        if req.action == "mark_read" && !self.conversation_read_rate.allow(&uid, Instant::now()) {
            return server
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_MALFORMED,
                    "group read rate limit exceeded",
                )
                .await;
        }
        if !is_read
            && req.action != "mark_read"
            && let Err(retry) = server.chat_rate.allow_with_retry(&uid, Instant::now())
        {
            return server
                .write_message(
                    client,
                    MSG_ERROR,
                    &WireError {
                        code: ERR_CODE_MALFORMED,
                        message: "group rate limit exceeded".to_string(),
                        origin_type: origin.raw(),
                        retry_after_ms: retry.as_millis().clamp(1, i64::MAX as u128) as i64,
                        ..Default::default()
                    },
                )
                .await;
        }
        if req.action == "send"
            && let Some(hooks) = self.extra_hooks.as_ref()
            && !hooks
                .check_conversation_devices(server, client, &req)
                .await?
        {
            return Ok(());
        }

        let calls = match self.extra_hooks.as_ref() {
            Some(hooks) => hooks.conversation_call_snapshot().await,
            None => Vec::new(),
        };

        if is_read {
            // Deliver inside the store's membership read transaction so a
            // concurrent removal cannot complete before the reply is written.
            let dispatch_err: std::sync::Arc<Mutex<Option<DispatchError>>> =
                std::sync::Arc::new(Mutex::new(None));
            let dispatch_err_cb = std::sync::Arc::clone(&dispatch_err);
            let uid_cb = uid.clone();
            let calls_ref = &calls;
            let deliver: crate::content_store::ConversationDeliverFn<'_> =
                Box::new(move |mut result| {
                    Box::pin(async move {
                        for c in &mut result.conversations {
                            apply_conversation_calls(c, &uid_cb, calls_ref);
                        }
                        if let Err(err) = server
                            .write_committed_reply(client, MSG_CONVERSATION_RESULT, &result)
                            .await
                        {
                            *dispatch_err_cb.lock().unwrap_or_else(|e| e.into_inner()) = Some(err);
                            return Err(ContentStoreError::Unavailable(
                                "conversation reply delivery failed".into(),
                            ));
                        }
                        Ok(())
                    })
                });
            let res = backend
                .read_conversations_deliver(&uid, &req, deliver)
                .await;
            if let Some(err) = dispatch_err
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take()
            {
                return Err(err);
            }
            return match res {
                Ok(()) => Ok(()),
                Err(err) => self.conversation_error(server, client, origin, err).await,
            };
        }

        let mut result = ConversationResult {
            action: req.action.clone(),
            ..Default::default()
        };
        let mut recipients = Vec::new();
        let mut deleted = false;

        let op_res: Result<(), ContentStoreError> = match req.action.as_str() {
            "mark_read" => {
                let shared_res = if req.share_read {
                    self.share_conversation_read(server, client, &req.id, req.read_message_id)
                        .await
                } else {
                    Ok(false)
                };
                match shared_res {
                    Ok(true) => {
                        if let Some(hooks) = self.extra_hooks.as_ref() {
                            hooks.sync_read(
                                client,
                                ReadMarker {
                                    scope: READ_SCOPE_CONVERSATION.to_string(),
                                    id: req.id.clone(),
                                    message_id: req.read_message_id.to_string(),
                                },
                            );
                        }
                        Ok(())
                    }
                    Ok(false) => {
                        let r = backend
                            .mark_conversation_read(&uid, &req.id, req.read_message_id)
                            .await;
                        if r.is_ok()
                            && let Some(hooks) = self.extra_hooks.as_ref()
                        {
                            hooks.sync_read(
                                client,
                                ReadMarker {
                                    scope: READ_SCOPE_CONVERSATION.to_string(),
                                    id: req.id.clone(),
                                    message_id: req.read_message_id.to_string(),
                                },
                            );
                        }
                        r
                    }
                    Err(err) => Err(err),
                }
            }
            "create" => match backend.create_conversation(&uid, &req.name).await {
                Ok(c) => {
                    result.conversations.push(c);
                    Ok(())
                }
                Err(err) => Err(err),
            },
            "send" => match backend.send_conversation(&uid, &req).await {
                Ok((msg_id, recips)) => {
                    result.message_id = msg_id;
                    recipients = recips;
                    Ok(())
                }
                Err(err) => Err(err),
            },
            _ => match backend.change_conversation(&uid, &req).await {
                Ok((recips, was_deleted)) => {
                    recipients = recips;
                    deleted = was_deleted;
                    Ok(())
                }
                Err(err) => Err(err),
            },
        };
        if let Err(err) = op_res {
            return self.conversation_error(server, client, origin, err).await;
        }

        let now = Instant::now();
        let arc_srv = server.self_arc();
        let ext_disp = server.deps.extension_dispatcher.as_ref();
        if req.action == "leave" {
            if let Some(hooks) = self.extra_hooks.as_ref() {
                hooks.remove_conversation_caller(&req.id, &uid);
            }
            if let (Some(srv), Some(ext)) = (arc_srv.as_ref(), ext_disp) {
                ext.on_conversation_member_removed(srv, &req.id, &uid).await;
            }
            self.conversation_files.revoke(&uid, &req.id);
            self.conversation_activity.revoke(&uid, &req.id, now);
        }
        if req.action == "remove" {
            if let Some(hooks) = self.extra_hooks.as_ref() {
                hooks.remove_conversation_caller(&req.id, &req.target);
            }
            if let (Some(srv), Some(ext)) = (arc_srv.as_ref(), ext_disp) {
                ext.on_conversation_member_removed(srv, &req.id, &req.target)
                    .await;
            }
            self.conversation_files.revoke(&req.target, &req.id);
            self.conversation_activity.revoke(&req.target, &req.id, now);
        }
        if deleted {
            for recip in &recipients {
                if let Some(hooks) = self.extra_hooks.as_ref() {
                    hooks.remove_conversation_caller(&req.id, recip);
                }
                if let (Some(srv), Some(ext)) = (arc_srv.as_ref(), ext_disp) {
                    ext.on_conversation_member_removed(srv, &req.id, recip)
                        .await;
                }
                self.conversation_files.revoke(recip, &req.id);
                self.conversation_activity.revoke(recip, &req.id, now);
            }
            self.delete_conversation_files(&req.id).await;
        }

        // Queue only an opaque invalidation (never message content or member lists).
        let payload = event_envelope(
            EVENT_CONVERSATION_CHANGED,
            &serde_json::json!({ "id": req.id, "message_id": result.message_id }),
        )
        .map_err(|e| DispatchError::Protocol(e.to_string()))?;
        if let Some(bc) = server.deps.broadcast.as_ref() {
            for recip in &recipients {
                if req.action == "send" && *recip == uid {
                    continue;
                }
                let addressed = if req.action == "invite" && *recip == req.target {
                    event_envelope(
                        EVENT_CONVERSATION_CHANGED,
                        &serde_json::json!({ "id": req.id, "invitation": true }),
                    )
                    .map_err(|e| DispatchError::Protocol(e.to_string()))?
                } else {
                    payload.clone()
                };
                for target in self.sessions_of(server, recip) {
                    let _ = bc.broadcast_to_client(&target.id(), &addressed);
                }
                if req.action == "send"
                    && let Some(hooks) = self.extra_hooks.as_ref()
                {
                    hooks.push_notify(
                        recip,
                        "conversation",
                        &format!("{READ_SCOPE_CONVERSATION}:{}", req.id),
                        &client.nickname(),
                    );
                }
            }
        }

        for c in &mut result.conversations {
            apply_conversation_calls(c, &uid, &calls);
        }
        server
            .write_committed_reply(client, MSG_CONVERSATION_RESULT, &result)
            .await
    }

    async fn conversation_error(
        &self,
        server: &TcpServer,
        client: &Client,
        origin: MessageType,
        err: ContentStoreError,
    ) -> Result<(), DispatchError> {
        match err {
            ContentStoreError::ConversationDenied | ContentStoreError::NotFound => {
                server
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_PERMISSION_DENIED,
                        "private group unavailable or access denied",
                    )
                    .await
            }
            ContentStoreError::ConversationConflict | ContentStoreError::ConversationInvalid => {
                server
                    .send_error_for(client, origin, ERR_CODE_MALFORMED, &err.to_string())
                    .await
            }
            _ => {
                server
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_UNAVAILABLE,
                        "private group request failed",
                    )
                    .await
            }
        }
    }

    // --- conversation_activity.go ---

    /// Enforces queue-age bound and recent leave/remove revocation suppression
    /// (`conversationActivityDeliverable` in `conversation_activity.go`).
    #[must_use]
    pub fn conversation_activity_deliverable(&self, recipient: &str, data: &[u8]) -> bool {
        #[derive(Deserialize)]
        struct ActivityEvent {
            #[serde(default)]
            conversation_id: String,
            #[serde(default)]
            relayed_at: i64,
        }
        let Ok(ev) = serde_json::from_slice::<ActivityEvent>(data) else {
            return false;
        };
        if ev.conversation_id.is_empty() {
            return false;
        }
        if ev.relayed_at != 0 {
            let now_ms = now_unix_millis();
            let age_ms = now_ms - ev.relayed_at;
            if age_ms < 0 || age_ms > CONVERSATION_ACTIVITY_REVOCATION_WINDOW.as_millis() as i64 {
                return false;
            }
        }
        !self
            .conversation_activity
            .recent(recipient, &ev.conversation_id, Instant::now())
    }

    /// Returns `(other_accepted_members, is_accepted_member)` reading the
    /// authoritative store (`conversationAudience`).
    pub async fn conversation_audience(&self, uid: &str, group: &str) -> (Vec<String>, bool) {
        if uid.is_empty() {
            return (Vec::new(), false);
        }
        let Some(backend) = self.conversation_store.as_ref() else {
            return (Vec::new(), false);
        };
        let req = ConversationRequest {
            action: "get".to_string(),
            id: group.to_string(),
            ..Default::default()
        };
        let Ok(result) = backend.read_conversations(uid, &req).await else {
            return (Vec::new(), false);
        };
        let mut audience = Vec::new();
        let mut member = false;
        for c in result.conversations {
            if c.id != group {
                continue;
            }
            for m in c.members {
                if m.pending {
                    continue;
                }
                if m.unique_id == uid {
                    member = true;
                } else {
                    audience.push(m.unique_id);
                }
            }
        }
        if !member {
            return (Vec::new(), false);
        }
        (audience, true)
    }

    fn relay_to_members<T: Serialize>(
        &self,
        server: &TcpServer,
        uids: &[String],
        event_type: &str,
        data: &T,
    ) -> Result<(), DispatchError> {
        let Some(bc) = server.deps.broadcast.as_ref() else {
            return Ok(());
        };
        if uids.is_empty() {
            return Ok(());
        }
        let payload =
            event_envelope(event_type, data).map_err(|e| DispatchError::Protocol(e.to_string()))?;
        for uid in uids {
            for target in self.sessions_of(server, uid) {
                let _ = bc.broadcast_to_client(&target.id(), &payload);
            }
        }
        Ok(())
    }

    /// Fire-and-forget private-group typing indicator relay (`relayConversationTyping`).
    pub(crate) async fn relay_conversation_typing(
        &self,
        server: &TcpServer,
        client: &Client,
        msg: &Typing,
    ) -> Result<(), DispatchError> {
        if msg.channel_id != 0
            || !msg.to_unique_id.is_empty()
            || !canonical_conversation_id(&msg.conversation_id)
        {
            return Ok(());
        }
        if !client.is_authed() || client.user_id() <= 0 || client.rules_blocked() {
            return Ok(());
        }
        let uid = client.unique_id();
        let now = Instant::now();
        if !self.conversation_signal_rate.allow(&uid, now) {
            return Ok(());
        }
        if !self
            .typing_rate
            .allow(&format!("{uid}\0group:{}", msg.conversation_id), now)
        {
            return Ok(());
        }
        let (audience, member) = self.conversation_audience(&uid, &msg.conversation_id).await;
        if !member {
            return Ok(());
        }
        let ev = ConversationTypingEvent {
            conversation_id: msg.conversation_id.clone(),
            client_id: client.id(),
            unique_id: uid,
            nickname: client.nickname(),
        };
        let relay = ConversationTypingRelay {
            conversation_id: ev.conversation_id,
            client_id: ev.client_id,
            unique_id: ev.unique_id,
            nickname: ev.nickname,
            relayed_at: now_unix_millis(),
        };
        self.relay_to_members(server, &audience, EVENT_CONVERSATION_TYPING, &relay)
    }

    async fn share_conversation_read(
        &self,
        server: &TcpServer,
        client: &Client,
        id: &str,
        message_id: i64,
    ) -> Result<bool, ContentStoreError> {
        let (uid, hidden) = {
            let _meta = server.role_metadata_mu.lock().await;
            let uid = client.unique_id();
            let hidden = match server.deps.state.as_ref() {
                None => true,
                Some(sm) => sm
                    .get_client(&client.id())
                    .is_none_or(|m| sm.presence_hidden(&m)),
            };
            (uid, hidden)
        };
        if hidden {
            return Ok(false);
        }
        let Some(backend) = self.conversation_store.as_ref() else {
            return Ok(false);
        };
        let Some((audience, seen, advanced)) = backend
            .share_conversation_read(&uid, id, message_id)
            .await?
        else {
            return Ok(false);
        };
        if advanced {
            let ev = ConversationReadEvent {
                conversation_id: id.to_string(),
                unique_id: uid,
                client_id: client.id(),
                message_id: seen,
            };
            let relay = ConversationReadRelay {
                client_id: ev.client_id,
                conversation_id: ev.conversation_id,
                unique_id: ev.unique_id,
                message_id: ev.message_id,
                relayed_at: now_unix_millis(),
            };
            let _ = self.relay_to_members(server, &audience, EVENT_CONVERSATION_READ, &relay);
        }
        Ok(true)
    }

    // --- conversation_files.go ---

    /// Authorizes a file upload/download/delete inside `"private-groups/<uuid>"`.
    pub async fn authorize_conversation_file(
        &self,
        uid: &str,
        folder: &str,
        direction: &str,
        name: &str,
    ) -> Result<(), &'static str> {
        let Some(group) = conversation_folder_id(folder) else {
            return Err(ERR_CONVERSATION_FILE_DENIED);
        };
        if direction == "upload" && !valid_conversation_attachment_name(name) {
            return Err(ERR_CONVERSATION_FILE_DENIED);
        }
        let epoch = self.conversation_files.epoch();
        let (_, is_member) = self.conversation_audience(uid, group).await;
        if !is_member {
            self.conversation_files.forget(uid, group);
            return Err(ERR_CONVERSATION_FILE_DENIED);
        }
        self.conversation_files
            .grant(uid, group, Instant::now(), epoch);
        Ok(())
    }

    /// Re-validates private-group membership while file chunks transfer
    /// (`guardConversationTransfer` in `conversation_files.go`).
    pub async fn guard_conversation_transfer(
        &self,
        client: &Client,
        scope: i64,
        folder: Option<&str>,
    ) -> Result<(), &'static str> {
        if scope != 0 {
            return Ok(());
        }
        let Some(folder) = folder else {
            return Err("access revoked");
        };
        if !conversation_folder_reserved(scope, folder) {
            return Ok(());
        }
        let Some(group) = conversation_folder_id(folder) else {
            return Err("access revoked");
        };
        let uid = client.unique_id();
        if self.conversation_files.cached(&uid, group, Instant::now()) {
            return Ok(());
        }
        let epoch = self.conversation_files.epoch();
        let (_, is_member) = self.conversation_audience(&uid, group).await;
        if !is_member {
            return Err("access revoked");
        }
        self.conversation_files
            .grant(&uid, group, Instant::now(), epoch);
        Ok(())
    }

    /// Gates deleting a private-group attachment (`conversationFileDeleteAllowed`).
    pub async fn conversation_file_delete_allowed(
        &self,
        server: &TcpServer,
        client: &Client,
        scope: i64,
        folder: &str,
        name: &str,
    ) -> Result<(), &'static str> {
        if conversation_folder_id(folder).is_none() {
            return Err(ERR_CONVERSATION_FILE_DENIED);
        }
        if server
            .require_role_access(client, scope, &Capability::MANAGE_FILES)
            .is_ok()
        {
            return Ok(());
        }
        self.authorize_conversation_file(&client.unique_id(), folder, "delete", name)
            .await
    }

    async fn delete_conversation_files(&self, group: &str) {
        let Some(hooks) = self.extra_hooks.as_ref() else {
            return;
        };
        let folder = format!("{CONVERSATION_FILE_ROOT}/{group}");
        if conversation_folder_id(&folder).is_none() {
            return;
        }
        if let Err(err) = hooks.delete_folder(0, &folder).await {
            tracing::warn!(
                conversation_id = group,
                error = %err,
                "removing deleted private group files failed"
            );
        }
    }

    // --- discussion.go ---

    /// Handles `MsgDiscussionRequest` (`handleDiscussion` in `discussion.go`).
    pub async fn handle_discussion(
        &self,
        server: &TcpServer,
        client: &Client,
        origin: MessageType,
        frame: &Frame,
    ) -> Result<(), DispatchError> {
        let req = match decode::<DiscussionRequest>(Some(frame)) {
            Ok(r) if r.validate().is_ok() && r.text.is_empty() => r,
            _ => {
                return server
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_MALFORMED,
                        "invalid discussion request",
                    )
                    .await;
            }
        };
        let Some(backend) = self.discussion_store.as_ref() else {
            return server
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_UNAVAILABLE,
                    "discussion storage unavailable",
                )
                .await;
        };
        let evaluator =
            match server.require_role_access(client, req.channel_id, &Capability::READ_HISTORY) {
                Ok(e) => e,
                Err(err) => return server.send_role_error(client, origin, err).await,
            };
        if !self.scope_readable(server, client, req.channel_id) {
            return server
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_PERMISSION_DENIED,
                    "channel unavailable",
                )
                .await;
        }
        if !matches!(req.action.as_str(), "list" | "state" | "configure")
            && self.published_key(server, client).is_empty()
        {
            return server
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_PERMISSION_DENIED,
                    "publish an encryption key before opening a thread",
                )
                .await;
        }
        let mutation = !matches!(req.action.as_str(), "list" | "get" | "history" | "state");
        if mutation {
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
            if client.user_id() <= 0 {
                return server
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_PERMISSION_DENIED,
                        "sign in to participate in discussions",
                    )
                    .await;
            }
            if !server.chat_rate.allow(&client.unique_id(), Instant::now()) {
                return server
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_MALFORMED,
                        "discussion rate limit exceeded \u{2014} slow down",
                    )
                    .await;
            }
        }

        let capability = match req.action.as_str() {
            "create" | "send" => Capability::SEND_MESSAGES,
            "configure" => Capability::MANAGE_CHANNELS,
            "pin" | "delete" | "delete_message" => Capability::MANAGE_MESSAGES,
            "archive" | "reopen" | "edit" | "resolve" => {
                if evaluator
                    .evaluate(
                        client.user_id(),
                        req.channel_id,
                        &Capability::MANAGE_MESSAGES,
                    )
                    .allowed
                {
                    Capability::MANAGE_MESSAGES
                } else {
                    let state_req = DiscussionRequest {
                        action: "state".to_string(),
                        channel_id: req.channel_id,
                        thread_id: req.thread_id,
                        ..Default::default()
                    };
                    let is_author = backend
                        .discussion(&state_req, &client.unique_id(), &client.nickname())
                        .await
                        .ok()
                        .is_some_and(|cur| {
                            cur.threads.len() == 1 && cur.threads[0].author == client.unique_id()
                        });
                    if !is_author {
                        return server
                            .send_error_for(
                                client,
                                origin,
                                ERR_CODE_PERMISSION_DENIED,
                                "only the author or a moderator can archive this thread",
                            )
                            .await;
                    }
                    Capability::SEND_MESSAGES
                }
            }
            _ => Capability::READ_HISTORY,
        };
        let evaluator = match server.require_role_access(client, req.channel_id, &capability) {
            Ok(e) => e,
            Err(err) => return server.send_role_error(client, origin, err).await,
        };

        let mut slow_guard = None;
        if req.action == "create" || req.action == "send" {
            match self
                .validate_discussion_body(server, &evaluator, client, &req)
                .await
            {
                Ok(guard) => slow_guard = guard,
                Err(reject) => {
                    return server
                        .send_error_for(client, origin, ERR_CODE_MALFORMED, &reject)
                        .await;
                }
            }
        }
        if req.action == "configure" || req.action == "edit" {
            let meta_text = format!("{}\n{}", req.title, req.tags.join("\n"));
            if let Err(err) = self.moderate_body(server, &meta_text).await {
                return server
                    .send_error_for(client, origin, ERR_CODE_MALFORMED, &err)
                    .await;
            }
        }

        let op_res = backend
            .discussion(&req, &client.unique_id(), &client.nickname())
            .await;
        if let Some(guard) = slow_guard {
            guard.finish(op_res.is_ok());
        }
        let mut result = match op_res {
            Ok(r) => r,
            Err(ContentStoreError::NotFound) => {
                return server
                    .send_error_for(client, origin, ERR_CODE_NOT_FOUND, "thread not found")
                    .await;
            }
            Err(
                err @ (ContentStoreError::DiscussionInvalid
                | ContentStoreError::DiscussionArchived
                | ContentStoreError::DiscussionMembership),
            ) => {
                return server
                    .send_error_for(client, origin, ERR_CODE_MALFORMED, &err.to_string())
                    .await;
            }
            Err(_) => {
                return server
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_UNAVAILABLE,
                        "discussion operation failed",
                    )
                    .await;
            }
        };

        if !result.messages.is_empty() {
            let pub_key = self.published_key(server, client);
            if pub_key.is_empty() {
                return server
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_PERMISSION_DENIED,
                        "publish an encryption key before reading discussions",
                    )
                    .await;
            }
            let mut gens = HashSet::new();
            for m in &result.messages {
                if !m.deleted && m.key_id != 0 {
                    gens.insert(m.key_id);
                }
            }
            if let Some(keys) = self.chat_keys.as_ref() {
                let (sealed, refused, _) =
                    keys.scope_key_bundle(req.channel_id, &pub_key, &gens).await;
                result.keys = sealed;
                result.refused = refused;
            }
        }
        result.can_manage = evaluator
            .evaluate(
                client.user_id(),
                req.channel_id,
                &Capability::MANAGE_CHANNELS,
            )
            .allowed;
        result.can_moderate = evaluator
            .evaluate(
                client.user_id(),
                req.channel_id,
                &Capability::MANAGE_MESSAGES,
            )
            .allowed;

        if mutation && !matches!(req.action.as_str(), "subscribe" | "join" | "leave") {
            let mut event = serde_json::Map::new();
            event.insert("channel_id".into(), serde_json::json!(req.channel_id));
            event.insert("thread_id".into(), serde_json::json!(result.thread_id));
            event.insert(
                "new_message".into(),
                serde_json::json!(req.action == "send" || req.action == "create"),
            );
            event.insert("author".into(), serde_json::json!(client.unique_id()));
            if (req.action == "send" || req.action == "create") && result.message_id > 0 {
                event.insert("message_id".into(), serde_json::json!(result.message_id));
            }
            if req.action == "delete" {
                event.insert("deleted".into(), serde_json::json!(true));
            }
            if req.action == "delete_message" {
                event.insert(
                    "deleted_message_id".into(),
                    serde_json::json!(req.message_id),
                );
            }
            let event_val = serde_json::Value::Object(event);
            let deleted = req.action == "delete" || req.action == "delete_message";
            if !deleted {
                self.broadcast_scope(server, req.channel_id, EVENT_DISCUSSION_CHANGED, &event_val);
            }
            if result.thread_id > 0 {
                self.notify_discussion_readers(
                    server,
                    req.channel_id,
                    result.thread_id,
                    &event_val,
                    deleted,
                )
                .await;
            }
        }

        if !mutation {
            return server
                .write_if_allowed(
                    client,
                    origin,
                    req.channel_id,
                    &Capability::READ_HISTORY,
                    MSG_DISCUSSION_RESULT,
                    &result,
                )
                .await;
        }
        server
            .write_committed_reply(client, MSG_DISCUSSION_RESULT, &result)
            .await
    }

    async fn notify_discussion_readers(
        &self,
        server: &TcpServer,
        channel_id: i64,
        thread_id: i64,
        event: &serde_json::Value,
        all_readers: bool,
    ) {
        let (Some(sm), Some(bc), Some(backend)) = (
            server.deps.state.as_ref(),
            server.deps.broadcast.as_ref(),
            self.discussion_store.as_ref(),
        ) else {
            return;
        };
        let clients = sm.list_clients();
        let followers = if !all_readers {
            let online: Vec<String> = clients.iter().map(|c| c.unique_id.clone()).collect();
            match backend.discussion_followers(thread_id, &online).await {
                Ok(f) => f,
                Err(_) => return,
            }
        } else {
            HashSet::new()
        };
        let Ok(payload) = event_envelope(EVENT_DISCUSSION_CHANGED, event) else {
            return;
        };
        let Ok(payload_val) = serde_json::from_slice::<serde_json::Value>(&payload) else {
            return;
        };
        let Ok(guarded) = event_envelope(
            ROLE_CHANNEL_DELIVERY,
            &serde_json::json!({
                "channel_id": channel_id,
                "payload": payload_val,
            }),
        ) else {
            return;
        };
        for sc in clients {
            if !all_readers
                && (!followers.contains(&sc.unique_id)
                    || sc.channel_id == channel_id
                    || sm.is_subscribed(&sc.client_id, channel_id))
            {
                continue;
            }
            if let Some(target) = server.client_by_id(&sc.client_id)
                && server
                    .require_role_access(&target, channel_id, &Capability::READ_HISTORY)
                    .is_ok()
            {
                let _ = bc.broadcast_to_client(&target.id(), &guarded);
            }
        }
    }

    async fn validate_discussion_body<'a>(
        &'a self,
        server: &TcpServer,
        evaluator: &noxa_authorization::RoleEvaluator,
        client: &Client,
        req: &DiscussionRequest,
    ) -> Result<Option<crate::chatx_handlers::SlowReservation<'a>>, String> {
        let Some(keys) = self.chat_keys.as_ref() else {
            return Err("encrypted discussion body required".to_string());
        };
        if req.body_enc.is_empty() || req.key_id == 0 {
            return Err("encrypted discussion body required".to_string());
        }
        let Ok((current, _)) = keys.current(req.channel_id).await else {
            return Err("stale chat key \u{2014} wait for re-key".to_string());
        };
        if current != req.key_id {
            return Err("stale chat key \u{2014} wait for re-key".to_string());
        }
        let Ok(plain) = keys.open(req.channel_id, req.key_id, &req.body_enc).await else {
            return Err("invalid discussion message".to_string());
        };
        let max_len = {
            let cfg = server.cfg.read().unwrap_or_else(|e| e.into_inner());
            usize::try_from(cfg.chat_max_length).unwrap_or(0)
        };
        if plain.trim().is_empty() || plain.len() > 12_000 || (max_len > 0 && plain.len() > max_len)
        {
            return Err("invalid discussion message".to_string());
        }
        let moderated = format!(
            "{}\n{}\n{}",
            req.title,
            req.tags.join("\n"),
            strip_attachment_refs(&plain)
        );
        self.moderate_body(server, &moderated).await?;

        let mut reservation = None;
        if let Some(sm) = server.deps.state.as_ref()
            && let Some(ch) = sm.get_channel(req.channel_id)
            && ch.slow_mode_seconds > 0
            && !evaluator
                .evaluate(
                    client.user_id(),
                    req.channel_id,
                    &Capability::BYPASS_SLOWMODE,
                )
                .allowed
        {
            match self.chat_slow.reserve(
                &client.unique_id(),
                req.channel_id,
                ch.slow_mode_seconds as u64,
                "",
                Instant::now(),
            ) {
                Ok(res) => reservation = Some(res),
                Err(_) => return Err("slow mode \u{2014} wait before sending".to_string()),
            }
        }
        if self.chat_spam.record(
            &client.unique_id(),
            body_digest(&moderated),
            "",
            Instant::now(),
        ) {
            if let Some(res) = reservation {
                res.finish(false);
            }
            return Err("possible spam detected".to_string());
        }
        Ok(reservation)
    }
}
