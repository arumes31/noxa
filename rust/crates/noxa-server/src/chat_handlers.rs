//! Live chat routing, end-to-end direct messages, offline spool delivery &
//! receipt acknowledgement, acknowledged send replies, and custom role
//! mentions (port of `handlers_chat.go`, `chat_send_ack.go`,
//! `custom_role_mentions.go`, and `dm_binding.go`).

use std::collections::HashSet;
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use noxa_authorization::{Capability, RoleEvaluator};
use noxa_e2ee::decode_key_record;
use noxa_netproto::{
    CHAT_QUEUED, CHAT_RELAYED, ChatAccepted, ChatBroadcast, ChatSend, Error as WireError, Frame,
    MSG_CHAT_ACCEPTED, MSG_CHAT_SEND, MSG_ERROR, MSG_EVENT, MessageType, READ_SCOPE_DM, WireEncode,
    decode, encode,
};
use noxa_store::{DMKeyBinding, PendingFilter, SpooledMessage};

use crate::chat_keys::ChatKeyError;
use crate::content_ext::ChatContentExtension;
use crate::content_store::ContentStoreError;
use crate::deps::BackendError;
use crate::hub::{
    COMMITTED_REPLY_TIMEOUT, Client, DispatchError, ERR_CODE_CONFLICT, ERR_CODE_MALFORMED,
    ERR_CODE_NOT_FOUND, ERR_CODE_PERMISSION_DENIED, ERR_CODE_UNAVAILABLE, EVENT_CHAT,
    ROLE_WRITE_CEILING, TcpServer, event_envelope,
};

/// Encodes a [`WireEncode`] payload (such as [`ChatBroadcast`]) into the
/// `{"type": event_type, "data": <wire_json>}` event envelope.
pub(crate) fn wire_event_envelope<T: WireEncode>(
    event_type: &str,
    payload: &T,
) -> Result<Vec<u8>, DispatchError> {
    let encoded = encode(MSG_EVENT, payload).map_err(|e| DispatchError::Protocol(e.to_string()))?;
    let val: serde_json::Value = serde_json::from_slice(&encoded.payload)
        .map_err(|e| DispatchError::Protocol(e.to_string()))?;
    event_envelope(event_type, &val).map_err(|e| DispatchError::Protocol(e.to_string()))
}

/// Caps chat body size in bytes (base64 ciphertext for encrypted messages).
pub const MAX_CHAT_BYTES: usize = 16 * 1024;

/// Maximum `client_msg_id` / `ref_client_msg_id` byte length.
pub const MAX_CLIENT_MSG_ID_BYTES: usize = 128;

/// Maximum `to_unique_id` / `to_client_id` byte length.
pub const MAX_UNIQUE_ID_BYTES: usize = 256;

/// Error message refusing plaintext chat bodies.
pub const ERR_PLAINTEXT_CHAT: &str = "plaintext chat is not allowed \u{2014} chat messages must be end-to-end or channel encrypted (update your client)";

/// Error message refusing scope-key-sealed direct messages.
pub const ERR_SERVER_SEALED_DM: &str = "direct messages must be end-to-end encrypted";

/// Error message when a guest attempts to DM an unreachable/offline principal.
pub const ERR_GUEST_OFFLINE: &str = "target user is offline";

/// Error message when a legacy single-copy DM targets a multi-device / web user.
pub const ERR_DM_UPDATE_REQUIRED: &str = "recipient uses linked devices; update your client to send per-device encrypted direct messages";

/// Offline spool delivery bounds (`handlers_chat.go`).
pub const SPOOL_PAGE_SIZE: i64 = 256;
pub const SPOOL_DELIVERY_BUDGET: usize = 512;
pub const SPOOL_DELIVERY_PASSES: usize = 8;
pub const SPOOL_DELIVERY_TIMEOUT: Duration = Duration::from_secs(10);
pub const SPOOL_AWAIT_TTL: Duration = Duration::from_secs(24 * 3600);
pub const SPOOL_AWAIT_MAX_STALE: usize = 10_000;
const SPOOL_AWAIT_HARD_LIMIT: usize = 20_000;

/// Tracks one spooled DM row written to a session awaiting a `chat_delivered` receipt.
pub(crate) struct SpoolWait {
    pub client_id: Option<String>,
    pub from: String,
    pub msg_id: String,
    pub at: Instant,
}

// --- chat_send_ack.go ---

/// Reports whether every identifier a `ChatSend` carries fits its byte cap.
#[must_use]
pub fn bounded_chat_ids(msg: &ChatSend) -> bool {
    msg.client_msg_id.len() <= MAX_CLIENT_MSG_ID_BYTES
        && msg.ref_client_msg_id.len() <= MAX_CLIENT_MSG_ID_BYTES
        && msg.to_unique_id.len() <= MAX_UNIQUE_ID_BYTES
        && msg.to_client_id.len() <= MAX_UNIQUE_ID_BYTES
}

/// Validates destination & reference constraints when `ack_requested` is set.
#[must_use]
pub fn valid_acknowledged_chat(msg: &ChatSend) -> bool {
    if msg.client_msg_id.is_empty() || msg.client_msg_id.len() > MAX_CLIENT_MSG_ID_BYTES {
        return false;
    }
    if !msg.to_unique_id.is_empty() || !msg.to_client_id.is_empty() {
        return msg.channel_id.is_empty()
            && msg.reply_to_id == 0
            && (msg.to_unique_id.is_empty() || msg.to_client_id.is_empty());
    }
    if msg.channel_id.is_empty() {
        return true;
    }
    msg.channel_id.parse::<i64>().is_ok_and(|id| id > 0)
}

// --- dm_binding.go ---

/// Canonicalizes a DM public key (either a signed `noxa_e2ee::KeyRecord` or
/// raw 32-byte standard base64 X25519 key).
#[must_use]
pub fn canonical_dm_key(encoded: &str) -> Option<String> {
    if encoded.is_empty() {
        return None;
    }
    if decode_key_record(encoded).is_ok() {
        return Some(encoded.to_string());
    }
    let raw = BASE64_STANDARD.decode(encoded).ok()?;
    if raw.len() != 32 {
        return None;
    }
    Some(BASE64_STANDARD.encode(raw))
}

/// Parses `<@&([1-9][0-9]{0,18})>` role mention tokens without regex backtracking.
#[must_use]
pub fn extract_role_mention_ids(body: &str) -> Vec<i64> {
    let mut ids = Vec::new();
    let bytes = body.as_bytes();
    let mut i = 0;
    while i + 4 < bytes.len() {
        if &bytes[i..i + 3] == b"<@&" {
            let start = i + 3;
            let mut end = start;
            if end < bytes.len() && (b'1'..=b'9').contains(&bytes[end]) {
                end += 1;
                while end < bytes.len() && bytes[end].is_ascii_digit() && (end - start) < 19 {
                    end += 1;
                }
                if end < bytes.len()
                    && bytes[end] == b'>'
                    && let Ok(id) = body[start..end].parse::<i64>()
                {
                    ids.push(id);
                    i = end + 1;
                    continue;
                }
            }
        }
        i += 1;
    }
    ids
}

fn spool_peer(m: &SpooledMessage, recipient: &str) -> String {
    if !m.peer_unique_id.is_empty() {
        m.peer_unique_id.clone()
    } else {
        recipient.to_string()
    }
}

fn device_copy_key(m: &SpooledMessage) -> String {
    if m.recipient_device_id.is_empty() {
        String::new()
    } else {
        m.sender_public_key.clone()
    }
}

impl ChatContentExtension {
    /// Returns the caller's canonical published DM encryption key if present.
    #[must_use]
    pub fn sender_dm_key(&self, server: &TcpServer, client: &Client) -> Option<String> {
        let sm = server.deps.state.as_ref()?;
        let current = sm.get_client(&client.id())?;
        if current.unique_id != client.unique_id() {
            return None;
        }
        let record = client.dm_key_record();
        if !record.is_empty() {
            return Some(record);
        }
        canonical_dm_key(&current.e2e_public_key)
    }

    /// Selects a live authenticated session matching `(uid, client_id)` whose
    /// published key equals `key`. Second bool reports whether any matching
    /// session is online (`boundDMRecipient` in `dm_binding.go`).
    #[must_use]
    pub fn bound_dm_recipient(
        &self,
        server: &TcpServer,
        uid: &str,
        client_id: &str,
        key: &str,
    ) -> (Option<Arc<Client>>, bool) {
        if server.deps.state.is_none() {
            return (None, false);
        }
        let mut online = false;
        for c in server.all_clients() {
            if !c.is_authed()
                || (!uid.is_empty() && c.unique_id() != uid)
                || (!client_id.is_empty() && c.id() != client_id)
            {
                continue;
            }
            online = true;
            if c.is_web_transport() {
                continue;
            }
            if self
                .sender_dm_key(server, &c)
                .is_some_and(|pub_k| pub_k == key)
            {
                return (Some(c), true);
            }
        }
        (None, online)
    }

    pub(crate) async fn reject_stale_dm_key(
        &self,
        server: &TcpServer,
        client: &Client,
    ) -> Result<(), DispatchError> {
        server
            .write_message(
                client,
                MSG_ERROR,
                &WireError {
                    code: ERR_CODE_CONFLICT,
                    origin_type: MSG_CHAT_SEND.raw(),
                    recipient_key_stale: true,
                    message: "recipient encryption key changed; refresh the key before retrying"
                        .to_string(),
                    ..Default::default()
                },
            )
            .await
    }

    pub(crate) async fn reject_stale_devices(
        &self,
        server: &TcpServer,
        client: &Client,
        message: &str,
    ) -> Result<(), DispatchError> {
        server
            .write_message(
                client,
                MSG_ERROR,
                &WireError {
                    code: ERR_CODE_CONFLICT,
                    origin_type: MSG_CHAT_SEND.raw(),
                    recipient_devices_stale: true,
                    message: message.to_string(),
                    ..Default::default()
                },
            )
            .await
    }

    /// Returns all online authenticated sessions belonging to `unique_id`.
    #[must_use]
    pub fn sessions_of(&self, server: &TcpServer, unique_id: &str) -> Vec<Arc<Client>> {
        server
            .all_clients()
            .into_iter()
            .filter(|c| c.is_authed() && c.unique_id() == unique_id)
            .collect()
    }

    /// Reports whether `client` may read `channel_id`'s scope messages
    /// (`scopeReadable` in `e2e.go`: `roleAllowed(VIEW_CHANNEL)`).
    #[must_use]
    pub fn scope_readable(&self, server: &TcpServer, client: &Client, channel_id: i64) -> bool {
        server
            .require_role_access(client, channel_id, &Capability::VIEW_CHANNEL)
            .is_ok()
    }

    /// Reports whether a keyless guest shares at least one visible channel with
    /// an online session of `target_unique_id`.
    #[must_use]
    pub fn guest_shares_scope(
        &self,
        server: &TcpServer,
        evaluator: &RoleEvaluator,
        guest: &Client,
        target_unique_id: &str,
    ) -> bool {
        let Some(sm) = server.deps.state.as_ref() else {
            return false;
        };
        let show_invisible = evaluator
            .evaluate(guest.user_id(), 0, &Capability::VIEW_CONNECTION_INFO)
            .allowed;
        for m in sm.list_clients() {
            if m.unique_id != target_unique_id {
                continue;
            }
            if sm.presence_hidden(&m) && !show_invisible {
                continue;
            }
            if evaluator
                .evaluate(guest.user_id(), m.channel_id, &Capability::VIEW_CHANNEL)
                .allowed
            {
                return true;
            }
        }
        false
    }

    /// Resolves `<@&role_id>` mentions under `evaluator` (`parseRoleMentions`
    /// in `custom_role_mentions.go`).
    #[must_use]
    pub fn parse_role_mentions(
        &self,
        server: &TcpServer,
        evaluator: &RoleEvaluator,
        sender: &Client,
        channel_id: i64,
        body: &str,
    ) -> Vec<String> {
        let Some(sm) = server.deps.state.as_ref() else {
            return Vec::new();
        };
        if sender.session_revoked() {
            return Vec::new();
        }
        let policy = evaluator.policy();
        let mass = evaluator
            .evaluate(sender.user_id(), channel_id, &Capability::MENTION_EVERYONE)
            .allowed;

        let mut requested = HashSet::new();
        for id in extract_role_mention_ids(body) {
            if id != policy.everyone_id {
                requested.insert(id);
            }
        }
        if requested.is_empty() {
            return Vec::new();
        }

        let mut allowed_roles = HashSet::new();
        for role in &policy.roles {
            if requested.contains(&role.id) && (role.mentionable || mass) {
                allowed_roles.insert(role.id);
            }
        }
        if allowed_roles.is_empty() {
            return Vec::new();
        }

        let mut members = HashSet::new();
        for m in &policy.members {
            if m.role_ids.iter().any(|rid| allowed_roles.contains(rid)) {
                members.insert(m.user_id);
            }
        }
        let show_invisible = evaluator
            .evaluate(sender.user_id(), 0, &Capability::VIEW_CONNECTION_INFO)
            .allowed;
        let sender_uid = sender.unique_id();
        let mut seen = HashSet::new();
        let mut result = Vec::new();
        for m in sm.list_clients() {
            if !members.contains(&m.user_id)
                || m.unique_id.is_empty()
                || m.unique_id == sender_uid
                || seen.contains(&m.unique_id)
            {
                continue;
            }
            if !evaluator
                .evaluate(m.user_id, channel_id, &Capability::VIEW_CHANNEL)
                .allowed
                || !evaluator
                    .evaluate(sender.user_id(), m.channel_id, &Capability::VIEW_CHANNEL)
                    .allowed
                || (sm.presence_hidden(&m) && !show_invisible)
            {
                continue;
            }
            seen.insert(m.unique_id.clone());
            result.push(m.unique_id);
        }
        result.sort();
        result
    }

    pub(crate) async fn acknowledge_chat(
        &self,
        client: &Client,
        msg: &ChatSend,
        disposition: &str,
        message_id: i64,
    ) -> Result<(), DispatchError> {
        if !msg.ack_requested {
            return Ok(());
        }
        // Queued: the caller may hold a policy lease.
        client.queue_message(
            MSG_CHAT_ACCEPTED,
            &ChatAccepted {
                client_msg_id: msg.client_msg_id.clone(),
                channel_id: msg.channel_id.clone(),
                to_unique_id: msg.to_unique_id.clone(),
                to_client_id: msg.to_client_id.clone(),
                disposition: disposition.to_string(),
                message_id,
            },
            COMMITTED_REPLY_TIMEOUT,
        )
    }

    pub(crate) async fn echo_accepted_direct(
        &self,
        server: &TcpServer,
        client: &Client,
        msg: &ChatSend,
        payload: &[u8],
    ) -> Result<(), DispatchError> {
        if msg.ack_requested {
            let frame = Frame::new(MSG_EVENT.raw(), payload.to_vec());
            client.queue_frame(frame, COMMITTED_REPLY_TIMEOUT);
            return Ok(());
        }
        if let Some(bc) = server.deps.broadcast.as_ref() {
            let _ = bc.broadcast_to_client(&client.id(), payload);
        }
        Ok(())
    }

    /// Handles `MsgChatSend` (`handleChatSend` in `handlers_chat.go`).
    pub async fn handle_chat_send(
        &self,
        server: &TcpServer,
        client: &Client,
        origin: MessageType,
        frame: &Frame,
    ) -> Result<(), DispatchError> {
        let mut msg = match decode::<ChatSend>(Some(frame)) {
            Ok(m) => m,
            Err(err) => {
                return server
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_MALFORMED,
                        &format!("malformed chat_send: {err}"),
                    )
                    .await;
            }
        };
        // Kept until the message is delivered: a policy change that starts in
        // between would make a later check fail and the message disappear.
        let policy = match server.lease_role_session(client).await {
            Ok(policy) => policy,
            Err(err) => return server.send_role_error(client, origin, err).await,
        };
        let evaluator = policy.evaluator.clone();
        if !msg.to_unique_id.is_empty() && !msg.to_client_id.is_empty() {
            return server
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_MALFORMED,
                    "choose a single direct-message destination",
                )
                .await;
        }
        if !bounded_chat_ids(&msg) {
            return server
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_MALFORMED,
                    "chat identifier too long",
                )
                .await;
        }
        if msg.ack_requested && !valid_acknowledged_chat(&msg) {
            return server
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_MALFORMED,
                    "invalid acknowledged chat destination or reference",
                )
                .await;
        }
        if server.deps.broadcast.is_none() {
            return server
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_UNAVAILABLE,
                    "broadcast backend unavailable",
                )
                .await;
        }
        if client.rules_blocked() {
            return server
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_PERMISSION_DENIED,
                    "accept the server rules before sending messages",
                )
                .await;
        }
        if msg.text.len() > MAX_CHAT_BYTES {
            return server
                .send_error_for(client, origin, ERR_CODE_MALFORMED, "chat message too large")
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
        if msg.enc && msg.key_id == 0 && !msg.channel_id.is_empty() {
            return server
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_MALFORMED,
                    "channel chat requires a scope key id",
                )
                .await;
        }

        let is_dm = !msg.to_unique_id.is_empty() || !msg.to_client_id.is_empty();
        if !server.chat_rate.allow(&client.unique_id(), Instant::now()) {
            server.metrics_sink().inc_chat_message("rejected");
            return server
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_MALFORMED,
                    "chat rate limit exceeded \u{2014} slow down",
                )
                .await;
        }

        // Channel / global chat path.
        if !is_dm {
            let channel_id = if msg.channel_id.is_empty() {
                0
            } else {
                match msg.channel_id.parse::<i64>() {
                    Ok(id) => id,
                    Err(_) => {
                        return server
                            .send_error_for(
                                client,
                                origin,
                                ERR_CODE_MALFORMED,
                                &format!("invalid channel_id: {}", msg.channel_id),
                            )
                            .await;
                    }
                }
            };
            let evaluator =
                match server.require_role_access(client, channel_id, &Capability::SEND_MESSAGES) {
                    Ok(e) => e,
                    Err(err) => return server.send_role_error(client, origin, err).await,
                };
            if channel_id != 0 {
                if server.deps.state.is_none() {
                    return server
                        .send_error_for(
                            client,
                            origin,
                            ERR_CODE_UNAVAILABLE,
                            "state backend unavailable",
                        )
                        .await;
                }
                if !self.scope_readable(server, client, channel_id) {
                    return server
                        .send_error_for(
                            client,
                            origin,
                            ERR_CODE_PERMISSION_DENIED,
                            "not a member or subscriber of this channel",
                        )
                        .await;
                }
            }
            if msg.enc {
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
                match keys.current(channel_id).await {
                    Ok((current_id, _)) => {
                        if msg.key_id != current_id {
                            let scope = if channel_id == 0 {
                                "global scope"
                            } else {
                                "channel"
                            };
                            return server
                                .send_error_for(
                                    client,
                                    origin,
                                    ERR_CODE_MALFORMED,
                                    &format!(
                                        "stale chat key for {scope} (key rotated; wait for re-key)"
                                    ),
                                )
                                .await;
                        }
                    }
                    Err(ChatKeyError::NoScopeKey) => {
                        return server
                            .send_error_for(
                                client,
                                origin,
                                ERR_CODE_UNAVAILABLE,
                                "no chat key for this channel yet \u{2014} rejoin the channel",
                            )
                            .await;
                    }
                    Err(_) => {
                        return server
                            .send_error_for(
                                client,
                                origin,
                                ERR_CODE_UNAVAILABLE,
                                "chat key unavailable",
                            )
                            .await;
                    }
                }
            }
            return self
                .route_scoped_chat(server, &evaluator, client, origin, &msg, channel_id)
                .await;
        }

        // Direct message path: strictly end-to-end encrypted, never scope-key sealed.
        if msg.key_id != 0 {
            return server
                .send_error_for(client, origin, ERR_CODE_MALFORMED, ERR_SERVER_SEALED_DM)
                .await;
        }
        if !msg.to_unique_id.is_empty()
            && client.user_id() == 0
            && client.device_id().is_empty()
            && msg.to_unique_id != client.unique_id()
            && !self.guest_shares_scope(server, &evaluator, client, &msg.to_unique_id)
        {
            return server
                .send_error_for(client, origin, ERR_CODE_NOT_FOUND, ERR_GUEST_OFFLINE)
                .await;
        }
        if !msg.copies.is_empty() {
            if let Some(hooks) = self.extra_hooks.as_ref()
                && hooks.send_direct_copies(server, client, &msg).await?
            {
                return Ok(());
            }
            return server
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_UNAVAILABLE,
                    "per-device direct messages unavailable",
                )
                .await;
        }
        if !msg.dm_action.is_empty() || !msg.ref_client_msg_id.is_empty() {
            return server
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_MALFORMED,
                    "direct-message edits need per-device copies",
                )
                .await;
        }

        let mut chat = ChatBroadcast {
            direct: true,
            to_unique_id: msg.to_unique_id.clone(),
            channel_id: msg.channel_id.clone(),
            from_client_id: client.id(),
            from_unique_id: client.unique_id(),
            from: client.nickname(),
            text: msg.text.clone(),
            enc: msg.enc,
            key_id: msg.key_id,
            e2e: msg.enc,
            client_msg_id: msg.client_msg_id.clone(),
            ..Default::default()
        };

        // Hold role_metadata_mu only while validating & enqueueing a by-client-ID DM.
        let mut meta_guard = if msg.to_unique_id.is_empty() {
            let guard = server.role_metadata_mu.lock().await;
            let fresh_eval = match server.require_role_session(client) {
                Ok(e) => e,
                Err(err) => {
                    drop(guard);
                    return server.send_role_error(client, origin, err).await;
                }
            };
            if client.rules_blocked() {
                drop(guard);
                return server
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_PERMISSION_DENIED,
                        "accept the server rules before sending messages",
                    )
                    .await;
            }
            let Some(target) = server.client_by_id(&msg.to_client_id) else {
                drop(guard);
                return server
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_NOT_FOUND,
                        "target client not reachable",
                    )
                    .await;
            };
            if !target.is_authed()
                || !server.role_poke_target_visible(&fresh_eval, client, &msg.to_client_id)
            {
                drop(guard);
                return server
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_NOT_FOUND,
                        "target client not reachable",
                    )
                    .await;
            }
            if target.is_web_transport() {
                drop(guard);
                return server
                    .send_error_for(client, origin, ERR_CODE_UNAVAILABLE, ERR_DM_UPDATE_REQUIRED)
                    .await;
            }
            chat.to_unique_id = target.unique_id();
            Some(guard)
        } else {
            None
        };

        let mut binding: Option<DMKeyBinding> = if !msg.client_msg_id.is_empty() {
            Some(DMKeyBinding {
                client_msg_id: msg.client_msg_id.clone(),
                ..Default::default()
            })
        } else {
            None
        };
        if !msg.recipient_public_key.is_empty() {
            let Some(recipient_key) = canonical_dm_key(&msg.recipient_public_key) else {
                drop(meta_guard);
                return server
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_MALFORMED,
                        "invalid direct-message key binding",
                    )
                    .await;
            };
            if !msg.enc || msg.key_id != 0 {
                drop(meta_guard);
                return server
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_MALFORMED,
                        "invalid direct-message key binding",
                    )
                    .await;
            }
            let Some(sender_key) = self.sender_dm_key(server, client) else {
                drop(meta_guard);
                return server
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_UNAVAILABLE,
                        "publish an encryption key before sending a bound direct message",
                    )
                    .await;
            };
            msg.recipient_public_key = recipient_key.clone();
            chat.sender_public_key = sender_key.clone();
            chat.recipient_public_key = recipient_key.clone();
            binding = Some(DMKeyBinding {
                sender_public_key: sender_key,
                recipient_public_key: recipient_key.clone(),
                client_msg_id: msg.client_msg_id.clone(),
                ..Default::default()
            });
            if !msg.to_client_id.is_empty() {
                let (bound, _) = self.bound_dm_recipient(
                    server,
                    &chat.to_unique_id,
                    &msg.to_client_id,
                    &recipient_key,
                );
                if bound.is_none() {
                    drop(meta_guard);
                    return self.reject_stale_dm_key(server, client).await;
                }
            }
        }

        let payload = wire_event_envelope(EVENT_CHAT, &chat)?;

        if !msg.to_unique_id.is_empty() {
            drop(meta_guard);
            return self
                .send_direct_by_unique_id(server, client, origin, &msg, &payload, binding.as_ref())
                .await;
        }

        let send_err = server
            .deps
            .broadcast
            .as_ref()
            .expect("checked above")
            .broadcast_to_client(&msg.to_client_id, &payload)
            .err();
        drop(meta_guard.take());
        if send_err.is_some() {
            return server
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_NOT_FOUND,
                    "target client not reachable",
                )
                .await;
        }
        self.echo_accepted_direct(server, client, &msg, &payload)
            .await?;
        server.metrics_sink().inc_chat_message("direct");
        self.push_direct(client, &chat.to_unique_id);
        self.acknowledge_chat(client, &msg, CHAT_RELAYED, 0).await
    }

    async fn send_direct_by_unique_id(
        &self,
        server: &TcpServer,
        client: &Client,
        origin: MessageType,
        msg: &ChatSend,
        payload: &[u8],
        binding: Option<&DMKeyBinding>,
    ) -> Result<(), DispatchError> {
        if let Some(hooks) = self.extra_hooks.as_ref() {
            match hooks.requires_device_copies(&msg.to_unique_id).await {
                Ok(true) => {
                    return self
                        .reject_stale_devices(server, client, ERR_DM_UPDATE_REQUIRED)
                        .await;
                }
                Ok(false) => {}
                Err(_) => {
                    return server
                        .send_error_for(
                            client,
                            origin,
                            ERR_CODE_UNAVAILABLE,
                            "device directory unavailable",
                        )
                        .await;
                }
            }
        }

        let mut tc = server
            .client_by_unique_id(&msg.to_unique_id)
            .filter(|c| !c.is_web_transport());

        if !msg.recipient_public_key.is_empty() {
            if let Some(auth) = server.deps.auth.as_ref() {
                match auth.get_e2e_public_key(&msg.to_unique_id).await {
                    Ok(stored) => {
                        if tc.as_ref().is_none_or(|c| c.user_id() > 0)
                            && canonical_dm_key(&stored).as_deref()
                                != Some(msg.recipient_public_key.as_str())
                        {
                            return self.reject_stale_dm_key(server, client).await;
                        }
                    }
                    Err(BackendError::UserNotFound) => {
                        if tc.as_ref().is_none_or(|c| c.user_id() > 0) {
                            return self.reject_stale_dm_key(server, client).await;
                        }
                    }
                    Err(_) => {
                        return server
                            .send_error_for(
                                client,
                                origin,
                                ERR_CODE_UNAVAILABLE,
                                "recipient encryption key unavailable",
                            )
                            .await;
                    }
                }
            }
            let (bound, online) =
                self.bound_dm_recipient(server, &msg.to_unique_id, "", &msg.recipient_public_key);
            tc = bound;
            if tc.is_none() && online {
                let Some(auth) = server.deps.auth.as_ref() else {
                    return self.reject_stale_dm_key(server, client).await;
                };
                if auth.lookup_user(&msg.to_unique_id).await.is_err() {
                    return self.reject_stale_dm_key(server, client).await;
                }
            }
        }

        if let Some(target_client) = tc {
            if server
                .deps
                .broadcast
                .as_ref()
                .expect("checked above")
                .broadcast_to_client(&target_client.id(), payload)
                .is_err()
            {
                return server
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_NOT_FOUND,
                        "target client not reachable",
                    )
                    .await;
            }
            self.echo_accepted_direct(server, client, msg, payload)
                .await?;
            server.metrics_sink().inc_chat_message("direct");
            self.push_direct(client, &msg.to_unique_id);
            return self.acknowledge_chat(client, msg, CHAT_QUEUED, 0).await;
        }

        let Some(auth) = server.deps.auth.as_ref() else {
            return server
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_UNAVAILABLE,
                    "authentication backend unavailable",
                )
                .await;
        };
        let target = match auth.lookup_user(&msg.to_unique_id).await {
            Ok(u) => u,
            Err(BackendError::UserNotFound) => {
                return server
                    .send_error_for(client, origin, ERR_CODE_NOT_FOUND, "target user not found")
                    .await;
            }
            Err(err) => {
                tracing::warn!(client_id = %client.id(), error = %err, "user lookup failed");
                return server
                    .send_error_for(client, origin, ERR_CODE_UNAVAILABLE, "user lookup failed")
                    .await;
            }
        };
        let Some(spool) = self.spool_store.as_ref() else {
            return server
                .send_error_for(client, origin, ERR_CODE_NOT_FOUND, "target user is offline")
                .await;
        };
        if client.user_id() <= 0 {
            return server
                .send_error_for(client, origin, ERR_CODE_NOT_FOUND, ERR_GUEST_OFFLINE)
                .await;
        }
        if !msg.recipient_public_key.is_empty() {
            match auth.get_e2e_public_key(&msg.to_unique_id).await {
                Ok(stored_key)
                    if canonical_dm_key(&stored_key).as_deref()
                        == Some(msg.recipient_public_key.as_str()) => {}
                Ok(_) => return self.reject_stale_dm_key(server, client).await,
                Err(_) => {
                    return server
                        .send_error_for(
                            client,
                            origin,
                            ERR_CODE_UNAVAILABLE,
                            "recipient encryption key unavailable",
                        )
                        .await;
                }
            }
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
        if msg.key_id != 0 {
            return server
                .send_error_for(client, origin, ERR_CODE_MALFORMED, ERR_SERVER_SEALED_DM)
                .await;
        }
        if let Err(err) = spool
            .spool_message(
                client.user_id(),
                target.id,
                &client.unique_id(),
                &msg.text,
                binding,
            )
            .await
        {
            if matches!(err, ContentStoreError::SpoolFull) {
                return server
                    .send_error_for(client, origin, ERR_CODE_UNAVAILABLE, &err.to_string())
                    .await;
            }
            tracing::warn!(client_id = %client.id(), error = %err, "spooling message failed");
            return server
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_UNAVAILABLE,
                    "spooling message failed",
                )
                .await;
        }
        tracing::info!(
            client_id = %client.id(),
            to_unique_id = %msg.to_unique_id,
            "message spooled for offline user"
        );
        self.echo_accepted_direct(server, client, msg, payload)
            .await?;
        self.push_direct(client, &msg.to_unique_id);
        self.acknowledge_chat(client, msg, CHAT_QUEUED, 0).await
    }

    pub(crate) fn push_direct(&self, client: &Client, to_unique_id: &str) {
        if to_unique_id.is_empty() || to_unique_id == client.unique_id() {
            return;
        }
        if let Some(hooks) = self.extra_hooks.as_ref() {
            hooks.push_notify(
                to_unique_id,
                "dm",
                &format!("{READ_SCOPE_DM}:{}", client.unique_id()),
                &client.nickname(),
            );
        }
    }

    // --- Offline spool replay & receipt acks (handlers_chat.go) ---

    /// Replays eligible offline spooled DMs directly to `client` in bounded passes.
    /// Uses an explicit deadline passed into each pass so an expiring deadline
    /// stops writes cleanly and still marks every already-written row delivered.
    pub async fn deliver_spooled(&self, server: &TcpServer, client: &Client, user_id: i64) {
        self.deliver_spooled_with_timeout(server, client, user_id, SPOOL_DELIVERY_TIMEOUT)
            .await;
    }

    /// Testable entry point for [`Self::deliver_spooled`] with an explicit budget.
    pub async fn deliver_spooled_with_timeout(
        &self,
        server: &TcpServer,
        client: &Client,
        user_id: i64,
        budget: Duration,
    ) {
        if user_id <= 0 || self.spool_store.is_none() {
            return;
        }
        let deadline = Instant::now()
            .checked_add(budget)
            .unwrap_or_else(Instant::now);
        let mut after_id = 0i64;
        for _ in 0..SPOOL_DELIVERY_PASSES {
            if client.session_revoked() || client.is_closed() || Instant::now() >= deadline {
                return;
            }
            let (next, more) = self
                .deliver_spooled_pass(server, client, user_id, after_id, deadline)
                .await;
            if !more {
                return;
            }
            after_id = next;
        }
    }

    /// Marks delivered the spooled rows previously written to `client` matching
    /// `(from_unique_id, client_msg_id)`.
    pub async fn ack_spooled(&self, client: &Client, from_unique_id: &str, client_msg_id: &str) {
        let Some(spool) = self.spool_store.as_ref() else {
            return;
        };
        let cid = client.id();
        let ids: Vec<i64> = {
            let map = self.spool_await.lock().unwrap_or_else(|e| e.into_inner());
            map.iter()
                .filter(|(_, w)| {
                    w.client_id.as_deref() == Some(cid.as_str())
                        && w.msg_id == client_msg_id
                        && w.from == from_unique_id
                })
                .map(|(&id, _)| id)
                .collect()
        };
        if ids.is_empty() {
            return;
        }
        if let Err(err) = spool.mark_messages_delivered(&ids).await {
            tracing::warn!(
                client_id = %cid,
                error = %err,
                "marking spooled messages delivered failed"
            );
            return;
        }
        let mut map = self.spool_await.lock().unwrap_or_else(|e| e.into_inner());
        for id in ids {
            if map
                .get(&id)
                .is_some_and(|w| w.client_id.as_deref() == Some(cid.as_str()))
            {
                map.remove(&id);
            }
        }
    }

    /// Detaches a closed session from awaited spool receipts and prunes stale entries.
    pub fn forget_spool_waits(&self, client: &Client) {
        let now = Instant::now();
        let cid = client.id();
        let mut map = self.spool_await.lock().unwrap_or_else(|e| e.into_inner());
        map.retain(|_, w| {
            if w.client_id.as_deref() == Some(cid.as_str()) {
                w.client_id = None;
                w.at = now;
                true
            } else {
                !(w.client_id.is_none() && now.duration_since(w.at) > SPOOL_AWAIT_TTL)
            }
        });
    }

    fn await_spool_receipt(
        &self,
        client: &Client,
        m: &SpooledMessage,
        user_id: i64,
    ) -> (bool, bool) {
        if m.client_msg_id.is_empty() || !m.dm_action.is_empty() || m.from_user_id == user_id {
            return (false, false);
        }
        let now = Instant::now();
        let cid = client.id();
        let mut map = self.spool_await.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(prev) = map.get(&m.id) {
            if prev.client_id.as_deref() == Some(cid.as_str()) {
                return (false, true);
            }
            map.remove(&m.id);
            return (false, false);
        }
        if map.len() >= SPOOL_AWAIT_MAX_STALE {
            map.retain(|_, w| {
                !(w.client_id.is_none() && now.duration_since(w.at) > SPOOL_AWAIT_TTL)
            });
        }
        if map.len() >= SPOOL_AWAIT_HARD_LIMIT {
            // Hard bound against unbounded growth: evict the oldest detached entry
            // first, or mark delivered immediately if still full.
            if let Some(oldest_detached) = map
                .iter()
                .filter(|(_, w)| w.client_id.is_none())
                .min_by_key(|(_, w)| w.at)
                .map(|(&id, _)| id)
            {
                map.remove(&oldest_detached);
            } else {
                return (false, false);
            }
        }
        map.insert(
            m.id,
            SpoolWait {
                client_id: Some(cid),
                from: m.from_unique_id.clone(),
                msg_id: m.client_msg_id.clone(),
                at: now,
            },
        );
        (true, false)
    }

    async fn deliver_spooled_pass(
        &self,
        server: &TcpServer,
        client: &Client,
        user_id: i64,
        mut after_id: i64,
        deadline: Instant,
    ) -> (i64, bool) {
        let Some(spool) = self.spool_store.as_ref() else {
            return (after_id, false);
        };
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return (after_id, false);
        }
        let stripe = (user_id.unsigned_abs() as usize) % self.spool_delivery.len();
        let Ok(_stripe_guard) =
            tokio::time::timeout(remaining, self.spool_delivery[stripe].lock()).await
        else {
            return (after_id, false);
        };

        let device_key = self.sender_dm_key(server, client).unwrap_or_default();
        let device = client.device_id();
        let mut msgs = Vec::new();
        let mut cursor = after_id;
        while msgs.len() < SPOOL_DELIVERY_BUDGET {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                break;
            }
            let filter = PendingFilter {
                device_id: device.clone(),
                web: client.is_web_transport(),
                recipient_key: device_key.clone(),
                after_id: cursor,
                limit: SPOOL_PAGE_SIZE,
            };
            let page = match tokio::time::timeout(rem, spool.pending_messages_for(user_id, &filter))
                .await
            {
                Ok(Ok(p)) => p,
                Ok(Err(err)) => {
                    tracing::warn!(client_id = %client.id(), error = %err, "loading spooled messages failed");
                    return (after_id, false);
                }
                Err(_) => return (after_id, false),
            };
            let page_len = page.len();
            if let Some(last) = page.last() {
                cursor = last.id;
            }
            msgs.extend(page);
            if (page_len as i64) < SPOOL_PAGE_SIZE {
                break;
            }
        }
        if msgs.is_empty() {
            return (after_id, false);
        }
        let mut more = msgs.len() >= SPOOL_DELIVERY_BUDGET;
        let mut delivered_ids = Vec::with_capacity(msgs.len());
        let mut written = 0usize;

        for m in &msgs {
            if client.session_revoked() || client.is_closed() {
                more = false;
                break;
            }
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                more = false;
                break;
            }
            after_id = m.id;
            if !m.recipient_device_id.is_empty() {
                if m.recipient_device_id != device {
                    continue;
                }
            } else if client.is_web_transport() {
                continue;
            } else if !m.sender_public_key.is_empty() || !m.recipient_public_key.is_empty() {
                let sender_valid = canonical_dm_key(&m.sender_public_key).is_some();
                let recipient = canonical_dm_key(&m.recipient_public_key);
                if !sender_valid || recipient.as_deref() != Some(device_key.as_str()) {
                    continue;
                }
            }

            let Ok(payload) = wire_event_envelope(
                EVENT_CHAT,
                &ChatBroadcast {
                    from_client_id: m.from_user_id.to_string(),
                    from_unique_id: m.from_unique_id.clone(),
                    from: m.from_name.clone(),
                    to_unique_id: spool_peer(m, &client.unique_id()),
                    text: m.message.clone(),
                    direct: true,
                    offline: true,
                    enc: true,
                    e2e: true,
                    sender_public_key: m.sender_public_key.clone(),
                    recipient_public_key: m.recipient_public_key.clone(),
                    client_msg_id: m.client_msg_id.clone(),
                    sender_device_id: m.sender_device_id.clone(),
                    sender_device_key: device_copy_key(m),
                    recipient_device_id: m.recipient_device_id.clone(),
                    dm_action: m.dm_action.clone(),
                    ref_client_msg_id: m.ref_client_msg_id.clone(),
                    ..Default::default()
                },
            ) else {
                continue;
            };

            let (await_receipt, skip) = self.await_spool_receipt(client, m, user_id);
            if skip {
                continue;
            }
            let frame = Frame::new(MSG_EVENT.raw(), payload);
            let write_ceiling = ROLE_WRITE_CEILING.min(rem);
            if let Err(err) = server
                .write_frame_with_ceiling(client, &frame, write_ceiling)
                .await
            {
                tracing::warn!(
                    client_id = %client.id(),
                    message_id = m.id,
                    error = %err,
                    "delivering spooled message failed"
                );
                if await_receipt {
                    self.spool_await
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .remove(&m.id);
                }
                more = false;
                break;
            }
            if !await_receipt {
                delivered_ids.push(m.id);
            }
            written += 1;
            if written >= SPOOL_DELIVERY_BUDGET {
                more = true;
                break;
            }
        }
        // Always mark delivered every row that was actually written, even if the
        // delivery budget expired mid-pass (bounded by an independent 5s timeout).
        if !delivered_ids.is_empty()
            && !matches!(
                tokio::time::timeout(
                    Duration::from_secs(5),
                    spool.mark_messages_delivered(&delivered_ids),
                )
                .await,
                Ok(Ok(()))
            )
        {
            tracing::warn!(client_id = %client.id(), "marking spooled messages delivered failed");
            return (after_id, false);
        }
        (after_id, more)
    }
}
