//! Direct-message device directory, key binding, multi-device fanout,
//! device endorsements, and sealed history transfer chunks (port of
//! `internal/server/dm_devices.go` and `dm_binding.go`).

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use noxa_auth::load_public_key;
use noxa_e2ee::decode_key_record;
use noxa_gocompat_ed25519::verify as ed25519_verify;
use noxa_netproto::{
    CHAT_QUEUED, ChatAccepted, ChatBroadcast, ChatSend, ConversationRequest,
    DEVICE_ACTION_HISTORY_GET, DEVICE_ACTION_HISTORY_PUT, DEVICE_EVENT_ENDORSED,
    DEVICE_EVENT_HISTORY_READY, DeviceEvent, DeviceRequest, DeviceResult, DmDevice,
    Error as WireError, Frame, HistoryChunk, MAX_DM_COPIES, MAX_HISTORY_BYTES, MSG_CHAT_ACCEPTED,
    MSG_CHAT_SEND, MSG_DEVICE_RESULT, MSG_ERROR, MSG_EVENT, MessageType,
    device_approval_transcript, device_envelope_key, valid_dm_action,
};
use noxa_store::{DEVICE_KIND_WEB, DMKeyBinding, HistoryChunk as StoreHistoryChunk, dm_trusted};
use time::OffsetDateTime;

use crate::deps::BackendError;
use crate::devices::device_info;
use crate::hub::{
    COMMITTED_REPLY_TIMEOUT, Client, DispatchError, ERR_CODE_CONFLICT, ERR_CODE_MALFORMED,
    ERR_CODE_NOT_FOUND, ERR_CODE_PERMISSION_DENIED, ERR_CODE_UNAVAILABLE, EVENT_CHAT, TcpServer,
    event_envelope,
};

/// Bounds how long uploaded history waits for its target device (24 hours).
pub const HISTORY_TTL: Duration = Duration::from_secs(24 * 60 * 60);

/// Bounds the chunks returned by one `history_get` request.
pub const HISTORY_PAGE: i64 = 2;

/// Default maximum chat message body size (matching `maxChatBytes` in Go).
pub const MAX_CHAT_BYTES: usize = 64 * 1024;

pub const ERR_GUEST_OFFLINE: &str =
    "this person is offline; guests can message only people who are online";

pub const ERR_DM_UPDATE_REQUIRED: &str =
    "this person uses noXa on several devices; update noXa to send them direct messages";

/// Normalizes a DM encryption key: accepts either a valid signed `KeyRecord`
/// or a 32-byte standard-base64 X25519 public key (`canonicalDMKey` in
/// `dm_binding.go`).
#[must_use]
pub fn canonical_dm_key(encoded: &str) -> Option<String> {
    if decode_key_record(encoded).is_ok() {
        return Some(encoded.to_owned());
    }
    let raw = STANDARD.decode(encoded).ok()?;
    if raw.len() != 32 {
        return None;
    }
    Some(STANDARD.encode(raw))
}

impl TcpServer {
    /// Returns the authenticated client's published DM key record (or canonical
    /// raw X25519 key from state) (`senderDMKey` in `dm_binding.go`).
    #[must_use]
    pub fn sender_dm_key(&self, client: &Client) -> Option<String> {
        let sm = self.deps.state.as_ref()?;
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

    /// Selects a live authenticated session that owns `key` (`boundDMRecipient`
    /// in `dm_binding.go`). Returns `(matching_client, any_online)` so callers
    /// distinguish an offline account from a rotated device key.
    #[must_use]
    pub fn bound_dm_recipient(
        &self,
        uid: &str,
        client_id: &str,
        key: &str,
    ) -> (Option<Arc<Client>>, bool) {
        if self.deps.state.is_none() {
            return (None, false);
        }
        let mut online = false;
        for client in self.all_clients() {
            if !client.is_authed()
                || (!uid.is_empty() && client.unique_id() != uid)
                || (!client_id.is_empty() && client.id() != client_id)
            {
                continue;
            }
            online = true;
            if self.sender_dm_key(&client).as_deref() == Some(key) {
                return (Some(client), true);
            }
        }
        (None, online)
    }

    /// Rejects a DM encrypted for an outdated recipient key (`rejectStaleDMKey`).
    pub async fn reject_stale_dm_key(&self, client: &Client) -> Result<(), DispatchError> {
        self.write_message(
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

    /// Lists `principal`'s active devices trusted to receive direct messages:
    /// the first device and devices chained to it by active approvals
    /// (`dmDevices` in `dm_devices.go`).
    pub async fn dm_devices(&self, principal: &str) -> Result<Vec<DmDevice>, BackendError> {
        if principal.is_empty() {
            return Ok(Vec::new());
        }
        let Some(devices) = self.deps.devices.as_ref() else {
            return Ok(Vec::new());
        };
        let list = devices.list_devices(principal, false).await?;
        let trusted = dm_trusted(principal, &list);
        let mut out = Vec::with_capacity(trusted.len());
        for d in trusted {
            if d.x25519_public.is_empty() {
                continue;
            }
            out.push(DmDevice {
                revoked_at: 0,
                device_id: d.device_id,
                kind: d.kind,
                ed25519_public: d.ed25519_public,
                x25519_public: d.x25519_public,
                first_device: d.first_device,
                approved_by: d.approved_by,
                approval_signature: d.approval_signature,
            });
        }
        Ok(out)
    }

    /// Reports whether direct messages to `principal` must be sent per device
    /// because it has a trusted web device (`requiresDeviceCopies`).
    pub async fn requires_device_copies(&self, principal: &str) -> Result<bool, BackendError> {
        let devices = self.dm_devices(principal).await?;
        Ok(devices.iter().any(|d| d.kind == DEVICE_KIND_WEB))
    }

    /// Rejects a multi-device DM or conversation message whose device list is stale.
    pub async fn reject_stale_devices(
        &self,
        client: &Client,
        origin: MessageType,
        message: &str,
    ) -> Result<(), DispatchError> {
        self.write_message(
            client,
            MSG_ERROR,
            &WireError {
                code: ERR_CODE_CONFLICT,
                origin_type: origin.raw(),
                recipient_devices_stale: true,
                message: message.to_string(),
                ..Default::default()
            },
        )
        .await
    }

    /// Delivers a direct message sealed once per target device (`sendDirectCopies`
    /// in `dm_devices.go`).
    pub async fn send_direct_copies(
        &self,
        client: &Client,
        origin: MessageType,
        msg: &ChatSend,
    ) -> Result<(), DispatchError> {
        if msg.to_unique_id.is_empty()
            || !msg.to_client_id.is_empty()
            || !msg.text.is_empty()
            || !msg.recipient_public_key.is_empty()
            || msg.copies.len() > MAX_DM_COPIES
            || !valid_dm_action(&msg.dm_action, &msg.ref_client_msg_id)
        {
            return self
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_MALFORMED,
                    "invalid direct-message copies",
                )
                .await;
        }
        let sender_device = client.current_device_id();
        let principal = client.unique_id();
        if sender_device.is_empty() {
            return self
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_PERMISSION_DENIED,
                    "this device is not registered for direct messages",
                )
                .await;
        }
        let recipient_devices = match self.dm_devices(&msg.to_unique_id).await {
            Ok(v) => v,
            Err(_) => {
                return self
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_UNAVAILABLE,
                        "device directory unavailable",
                    )
                    .await;
            }
        };
        if recipient_devices.is_empty() {
            return self
                .reject_stale_devices(
                    client,
                    origin,
                    "the recipient has no devices; send one copy to the account key",
                )
                .await;
        }
        let own_devices = if msg.to_unique_id == principal {
            recipient_devices.clone()
        } else {
            match self.dm_devices(&principal).await {
                Ok(v) => v,
                Err(_) => {
                    return self
                        .send_error_for(
                            client,
                            origin,
                            ERR_CODE_UNAVAILABLE,
                            "device directory unavailable",
                        )
                        .await;
                }
            }
        };

        struct Target {
            device: DmDevice,
            principal: String,
        }
        let mut targets: HashMap<String, Target> = HashMap::new();
        for d in own_devices {
            targets.insert(
                d.device_id.clone(),
                Target {
                    device: d,
                    principal: principal.clone(),
                },
            );
        }
        for d in &recipient_devices {
            targets.insert(
                d.device_id.clone(),
                Target {
                    device: d.clone(),
                    principal: msg.to_unique_id.clone(),
                },
            );
        }

        let Some(sender_target) = targets.get(&sender_device) else {
            return self
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_PERMISSION_DENIED,
                    "confirm this device on your desktop before sending direct messages",
                )
                .await;
        };
        if sender_target.principal != principal {
            return self
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_PERMISSION_DENIED,
                    "confirm this device on your desktop before sending direct messages",
                )
                .await;
        }
        let sender_x25519 = sender_target.device.x25519_public.clone();

        let mut seen = HashSet::with_capacity(msg.copies.len());
        for c in &msg.copies {
            if !targets.contains_key(&c.device_id) || !seen.insert(c.device_id.as_str()) {
                return self
                    .reject_stale_devices(
                        client,
                        origin,
                        "direct-message devices changed; refresh them before retrying",
                    )
                    .await;
            }
            if c.text.is_empty() || c.text.len() > MAX_CHAT_BYTES {
                return self
                    .send_error_for(client, origin, ERR_CODE_MALFORMED, "chat message too large")
                    .await;
            }
        }
        for d in &recipient_devices {
            if !seen.contains(d.device_id.as_str()) {
                return self
                    .reject_stale_devices(
                        client,
                        origin,
                        "direct-message devices changed; refresh them before retrying",
                    )
                    .await;
            }
        }

        let mut user_ids = HashMap::new();
        user_ids.insert(principal.clone(), client.user_id());
        if msg.to_unique_id != principal
            && let Some(auth_backend) = self.deps.auth.as_ref()
        {
            match auth_backend.lookup_user(&msg.to_unique_id).await {
                Ok(user) => {
                    user_ids.insert(msg.to_unique_id.clone(), user.id);
                }
                Err(BackendError::UserNotFound) => {}
                Err(_) => {
                    return self
                        .send_error_for(client, origin, ERR_CODE_UNAVAILABLE, "user lookup failed")
                        .await;
                }
            }
        }

        let is_live = |p: &str, dev: &str| {
            self.sessions_of(p)
                .iter()
                .any(|s| s.current_device_id() == dev)
        };

        // Pre-flight: never send partial live copies if any required copy
        // cannot be delivered live or spooled.
        for c in &msg.copies {
            if c.device_id == sender_device {
                continue;
            }
            let t = &targets[&c.device_id];
            if is_live(&t.principal, &c.device_id) {
                continue;
            }
            let to_uid = *user_ids.get(&t.principal).unwrap_or(&0);
            if client.user_id() <= 0 && (to_uid > 0 || t.principal == msg.to_unique_id) {
                return self
                    .send_error_for(client, origin, ERR_CODE_NOT_FOUND, ERR_GUEST_OFFLINE)
                    .await;
            }
            if t.principal == msg.to_unique_id {
                if to_uid <= 0 {
                    return self
                        .send_error_for(client, origin, ERR_CODE_NOT_FOUND, "recipient is offline")
                        .await;
                }
                if self.deps.spool.is_none() {
                    return self
                        .send_error_for(
                            client,
                            origin,
                            ERR_CODE_UNAVAILABLE,
                            "offline message delivery is unavailable",
                        )
                        .await;
                }
            }
        }

        for c in &msg.copies {
            let t = &targets[&c.device_id];
            let broadcast = ChatBroadcast {
                direct: true,
                to_unique_id: msg.to_unique_id.clone(),
                from_client_id: client.id(),
                from_unique_id: principal.clone(),
                from: client.nickname(),
                text: c.text.clone(),
                enc: true,
                e2e: true,
                client_msg_id: msg.client_msg_id.clone(),
                sender_device_id: sender_device.clone(),
                sender_device_key: sender_x25519.clone(),
                recipient_device_id: c.device_id.clone(),
                dm_action: msg.dm_action.clone(),
                ref_client_msg_id: msg.ref_client_msg_id.clone(),
                ..Default::default()
            };
            let raw_broadcast =
                noxa_netproto::encode(noxa_netproto::MSG_CHAT_BROADCAST, &broadcast)
                    .map_err(|e| DispatchError::Protocol(e.to_string()))?;
            let payload_val: serde_json::Value = serde_json::from_slice(&raw_broadcast.payload)
                .map_err(|e| DispatchError::Protocol(e.to_string()))?;
            let payload = event_envelope(EVENT_CHAT, &payload_val)
                .map_err(|e| DispatchError::Protocol(e.to_string()))?;

            if c.device_id == sender_device {
                if msg.ack_requested {
                    // Match Go's echoAcceptedDirect: write acknowledged self-echo
                    // directly before MsgChatAccepted so a full broadcast queue
                    // cannot silently drop sender history.
                    self.write_frame_with_ceiling(
                        client,
                        &Frame::new(MSG_EVENT.raw(), payload),
                        COMMITTED_REPLY_TIMEOUT,
                    )
                    .await?;
                } else if let Some(bc) = self.deps.broadcast.as_ref()
                    && let Err(err) = bc.broadcast_to_client(&client.id(), &payload)
                {
                    tracing::debug!(
                        client_id = %client.id(),
                        error = %err,
                        "self-echo direct copy broadcast failed"
                    );
                }
                continue;
            }
            let mut delivered = false;
            if let Some(bc) = self.deps.broadcast.as_ref() {
                for session in self.sessions_of(&t.principal) {
                    if session.current_device_id() == c.device_id
                        && bc.broadcast_to_client(&session.id(), &payload).is_ok()
                    {
                        delivered = true;
                    }
                }
            }
            if delivered {
                continue;
            }
            let to_user_id = *user_ids.get(&t.principal).unwrap_or(&0);
            if client.user_id() <= 0 && (to_user_id > 0 || t.principal == msg.to_unique_id) {
                return self
                    .send_error_for(client, origin, ERR_CODE_NOT_FOUND, ERR_GUEST_OFFLINE)
                    .await;
            }
            if t.principal == msg.to_unique_id {
                if to_user_id <= 0 {
                    return self
                        .send_error_for(client, origin, ERR_CODE_NOT_FOUND, "recipient is offline")
                        .await;
                }
                if self.deps.spool.is_none() {
                    return self
                        .send_error_for(
                            client,
                            origin,
                            ERR_CODE_UNAVAILABLE,
                            "offline message delivery is unavailable",
                        )
                        .await;
                }
            }
            let Some(spool) = self.deps.spool.as_ref() else {
                continue;
            };
            if to_user_id <= 0 || client.user_id() <= 0 {
                continue;
            }
            let binding = DMKeyBinding {
                sender_public_key: sender_x25519.clone(),
                recipient_public_key: t.device.x25519_public.clone(),
                client_msg_id: msg.client_msg_id.clone(),
                sender_device_id: sender_device.clone(),
                recipient_device_id: c.device_id.clone(),
                dm_action: msg.dm_action.clone(),
                ref_client_msg_id: msg.ref_client_msg_id.clone(),
                peer_unique_id: msg.to_unique_id.clone(),
            };
            if let Err(err) = spool
                .spool_message(client.user_id(), to_user_id, &principal, &c.text, &binding)
                .await
            {
                if matches!(err, BackendError::SpoolFull) {
                    return self
                        .send_error_for(client, origin, ERR_CODE_UNAVAILABLE, &err.to_string())
                        .await;
                }
                tracing::warn!(
                    client_id = %client.id(),
                    error = %err,
                    "spooling device copy failed"
                );
                return self
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_UNAVAILABLE,
                        "spooling message failed",
                    )
                    .await;
            }
        }
        self.metrics_sink().inc_chat_message("direct");
        if msg.dm_action.is_empty() {
            self.push_direct(client, &msg.to_unique_id);
        }
        if msg.ack_requested {
            self.write_committed_reply(
                client,
                MSG_CHAT_ACCEPTED,
                &ChatAccepted {
                    to_unique_id: msg.to_unique_id.clone(),
                    client_msg_id: msg.client_msg_id.clone(),
                    disposition: CHAT_QUEUED.to_string(),
                    ..Default::default()
                },
            )
            .await?;
        }
        Ok(())
    }

    /// Enforces group-conversation device envelope coverage (`checkConversationDevices`
    /// in `dm_devices.go`). Returns `Ok(true)` if the message passed or `Ok(false)`
    /// after writing a rejection error to `client`.
    pub async fn check_conversation_devices(
        &self,
        client: &Client,
        origin: MessageType,
        request: &ConversationRequest,
    ) -> Result<bool, DispatchError> {
        let Some(backend) = self.deps.conversation_members.as_ref() else {
            return Ok(true);
        };
        let Some(message) = request.message.as_ref() else {
            return Ok(true);
        };
        let members = match backend
            .conversation_members(&client.unique_id(), &request.id)
            .await
        {
            Ok(v) => v,
            Err(_) => {
                self.send_error_for(
                    client,
                    origin,
                    ERR_CODE_UNAVAILABLE,
                    "conversation membership unavailable",
                )
                .await?;
                return Ok(false);
            }
        };
        if client.is_web_transport() {
            let own = match self.dm_devices(&client.unique_id()).await {
                Ok(v) => v,
                Err(_) => {
                    self.send_error_for(
                        client,
                        origin,
                        ERR_CODE_UNAVAILABLE,
                        "device directory unavailable",
                    )
                    .await?;
                    return Ok(false);
                }
            };
            let current = client.current_device_id();
            if !own.iter().any(|d| d.device_id == current) {
                self.send_error_for(
                    client,
                    origin,
                    ERR_CODE_PERMISSION_DENIED,
                    "confirm this device on your desktop before sending group messages",
                )
                .await?;
                return Ok(false);
            }
        }
        let mut needed = HashSet::new();
        for member in members {
            if member.pending {
                continue;
            }
            let devices = match self.dm_devices(&member.unique_id).await {
                Ok(v) => v,
                Err(_) => {
                    self.send_error_for(
                        client,
                        origin,
                        ERR_CODE_UNAVAILABLE,
                        "device directory unavailable",
                    )
                    .await?;
                    return Ok(false);
                }
            };
            for d in devices {
                if !d.first_device {
                    needed.insert(device_envelope_key(&member.unique_id, &d.device_id));
                }
            }
        }
        let self_key = device_envelope_key(&client.unique_id(), &client.current_device_id());
        needed.remove(&self_key);

        let mut stale = false;
        for key in &needed {
            if !message.device_envelopes.contains_key(key) {
                stale = true;
            }
        }
        for key in message.device_envelopes.keys() {
            if !needed.contains(key) && key != &self_key {
                stale = true;
            }
        }
        if !stale {
            return Ok(true);
        }
        let err_msg = if message.device_envelopes.is_empty() {
            "this group has members with several devices; update noXa to send to them"
        } else {
            "group members' devices changed; refresh them before retrying"
        };
        self.reject_stale_devices(client, origin, err_msg).await?;
        Ok(false)
    }

    /// Records a trusted device's endorsement signature for a passkey-linked
    /// device of the same account (`handleEndorse` in `dm_devices.go`).
    pub(crate) async fn handle_endorse(
        &self,
        client: &Client,
        origin: MessageType,
        req: DeviceRequest,
    ) -> Result<(), DispatchError> {
        let (Some(messages), Some(devices)) = (
            self.deps.device_messages.as_ref(),
            self.deps.devices.as_ref(),
        ) else {
            return self
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_UNAVAILABLE,
                    "device management is unavailable",
                )
                .await;
        };
        let principal = client.unique_id();
        let approver = client.current_device_id();
        let trusted = match self.dm_devices(&principal).await {
            Ok(v) => v,
            Err(err) => return self.device_failure(client, origin, &err).await,
        };
        let approver_key = trusted
            .iter()
            .find(|d| d.device_id == approver)
            .map(|d| d.ed25519_public.clone())
            .unwrap_or_default();
        if approver_key.is_empty() {
            return self
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_PERMISSION_DENIED,
                    "only a confirmed device can confirm another device",
                )
                .await;
        }
        let target = match devices.device_by_id(&principal, &req.device_id).await {
            Ok(d) => d,
            Err(err) => return self.device_failure(client, origin, &err).await,
        };
        let Ok(signer) = load_public_key(&approver_key) else {
            return self
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_PERMISSION_DENIED,
                    "invalid confirmation signature",
                )
                .await;
        };
        let transcript = device_approval_transcript(
            &principal,
            &approver,
            &target.ed25519_public,
            &target.x25519_public,
        );
        if !ed25519_verify(&signer, &transcript, &req.signature) {
            return self
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_PERMISSION_DENIED,
                    "invalid confirmation signature",
                )
                .await;
        }
        let d = match messages
            .endorse_device(&principal, &req.device_id, &approver, &req.signature)
            .await
        {
            Ok(d) => d,
            Err(err) => return self.device_failure(client, origin, &err).await,
        };
        let info = device_info(&d, "");
        self.notify_devices(
            &principal,
            DeviceEvent {
                event: DEVICE_EVENT_ENDORSED.to_string(),
                device: Some(info.clone()),
                ..Default::default()
            },
        );
        self.write_message(
            client,
            MSG_DEVICE_RESULT,
            &DeviceResult {
                action: req.action,
                device: Some(info),
                ..Default::default()
            },
        )
        .await
    }

    /// Serves `history_put`, `history_get`, and `history_ack` (`handleHistory`).
    pub(crate) async fn handle_history(
        &self,
        client: &Client,
        origin: MessageType,
        req: DeviceRequest,
    ) -> Result<(), DispatchError> {
        let Some(messages) = self.deps.device_messages.as_ref() else {
            return self
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_UNAVAILABLE,
                    "device management is unavailable",
                )
                .await;
        };
        let principal = client.unique_id();
        let device = client.current_device_id();
        if device.is_empty() {
            return self
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_PERMISSION_DENIED,
                    "this device is not registered",
                )
                .await;
        }
        match req.action.as_str() {
            DEVICE_ACTION_HISTORY_PUT => {
                if req.device_id == device {
                    return self
                        .send_error_for(
                            client,
                            origin,
                            ERR_CODE_MALFORMED,
                            "a device cannot copy history to itself",
                        )
                        .await;
                }
                let trusted = match self.dm_devices(&principal).await {
                    Ok(v) => v,
                    Err(err) => return self.device_failure(client, origin, &err).await,
                };
                if !trusted.iter().any(|d| d.device_id == device) {
                    return self
                        .send_error_for(
                            client,
                            origin,
                            ERR_CODE_PERMISSION_DENIED,
                            "only a confirmed device can copy history",
                        )
                        .await;
                }
                let Some(h) = req.history else {
                    return self
                        .send_error_for(
                            client,
                            origin,
                            ERR_CODE_MALFORMED,
                            "invalid device request",
                        )
                        .await;
                };
                let chunk = StoreHistoryChunk {
                    device_id: req.device_id.clone(),
                    seq: h.seq as i32,
                    total: h.total as i32,
                    from_device_id: device,
                    data: h.data,
                    created_at: OffsetDateTime::now_utc(),
                };
                if let Err(err) = messages
                    .put_history_chunk(&principal, chunk, MAX_HISTORY_BYTES as i64)
                    .await
                {
                    if matches!(err, BackendError::HistoryLimit) {
                        return self
                            .send_error_for(
                                client,
                                origin,
                                ERR_CODE_MALFORMED,
                                "history copy exceeds 50 MB",
                            )
                            .await;
                    }
                    return self.device_failure(client, origin, &err).await;
                }
                if h.seq == h.total - 1 {
                    let event = DeviceEvent {
                        event: DEVICE_EVENT_HISTORY_READY.to_string(),
                        history_total: h.total,
                        ..Default::default()
                    };
                    for session in self.sessions_of(&principal) {
                        if session.current_device_id() == req.device_id {
                            self.send_device_event_async(
                                session,
                                event.clone(),
                                "history ready delivery failed",
                            );
                        }
                    }
                }
                self.write_message(
                    client,
                    MSG_DEVICE_RESULT,
                    &DeviceResult {
                        action: req.action,
                        ..Default::default()
                    },
                )
                .await
            }
            DEVICE_ACTION_HISTORY_GET => {
                let chunks = match messages
                    .history_chunks(&principal, &device, req.seq as i32, HISTORY_PAGE)
                    .await
                {
                    Ok(v) => v,
                    Err(err) => return self.device_failure(client, origin, &err).await,
                };
                let history = chunks
                    .into_iter()
                    .map(|c| HistoryChunk {
                        seq: i64::from(c.seq),
                        total: i64::from(c.total),
                        from_device_id: c.from_device_id,
                        data: c.data,
                    })
                    .collect();
                self.write_message(
                    client,
                    MSG_DEVICE_RESULT,
                    &DeviceResult {
                        action: req.action,
                        history,
                        ..Default::default()
                    },
                )
                .await
            }
            _ => {
                if let Err(err) = messages
                    .ack_history_chunks(&principal, &device, req.seq as i32)
                    .await
                {
                    return self.device_failure(client, origin, &err).await;
                }
                self.write_message(
                    client,
                    MSG_DEVICE_RESULT,
                    &DeviceResult {
                        action: req.action,
                        ..Default::default()
                    },
                )
                .await
            }
        }
    }

    /// Drops history copies nobody fetched within [`HISTORY_TTL`].
    pub async fn expire_history_copies(&self, now: OffsetDateTime) {
        let Some(messages) = self.deps.device_messages.as_ref() else {
            return;
        };
        let cutoff = now - time::Duration::seconds(HISTORY_TTL.as_secs() as i64);
        match messages.expire_history_chunks(cutoff).await {
            Ok(n) if n > 0 => tracing::info!(chunks = n, "expired history copies"),
            Ok(_) => {}
            Err(err) => tracing::warn!(error = %err, "expiring history copies failed"),
        }
    }
}
