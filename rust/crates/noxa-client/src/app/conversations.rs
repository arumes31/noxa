//! Private group conversations, historical sender-device chain verification,
//! and channel discussion threads (port of `client/conversation.go`,
//! `client/conversation_history_devices.go`, and `client/discussion.go`).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use noxa_auth::load_public_key;
use noxa_e2ee::parse_key_record;
use noxa_netproto::{
    Conversation, ConversationError, ConversationMessage, ConversationRequest, ConversationResult,
    ConversationSend, DiscussionRequest, DiscussionResult, KeyRequest, KeyResponse,
    MAX_CONVERSATION_DEVICE_ENVELOPES, MAX_CONVERSATION_MEMBERS, MAX_CONVERSATION_SENDER_CHAIN,
    MSG_CONVERSATION_REQUEST, MSG_CONVERSATION_RESULT, MSG_DISCUSSION_REQUEST,
    MSG_DISCUSSION_RESULT, MSG_KEY_REQUEST, MSG_KEY_RESPONSE, decode, device_envelope_key,
    valid_conversation_name,
};
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use crate::e2ee::{
    is_canonical_uuid, open_dm, parse_device_x25519, seal_dm, seal_scope, verify_dm_devices,
};
use crate::ratchet::ConversationSendResult;
use crate::runtime::{ConnError, ConnManager};

use super::App;
use super::chat::{install_page_keys, open_chat_entry};
use super::chat_attachments::{AttachmentLocation, inline_chat_attachment};

/// Reserved scope-0 folder root for private group attachments
/// (`conversationAttachmentRoot` in `client/conversation.go`).
pub const CONVERSATION_ATTACHMENT_ROOT: &str = "private-groups";

/// Maximum plaintext bytes allowed inside a private group message envelope.
pub const MAX_CONVERSATION_TEXT_BYTES: usize = 8192;

/// Authenticated inner envelope binding server-visible routing metadata to the
/// NaCl ciphertext (`conversationPlaintext`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConversationPlaintext {
    pub conversation_id: String,
    pub epoch: i64,
    pub reference: String,
    pub from: String,
    pub to: String,
    pub text: String,
}

/// Validates `group_id` as a canonical lowercase UUID and maps it to its
/// scope-0 attachment folder (`conversationAttachmentLocation`).
pub fn conversation_attachment_location(group_id: &str) -> Result<AttachmentLocation, String> {
    if !is_canonical_uuid(group_id) {
        return Err("invalid private group".to_owned());
    }
    Ok(AttachmentLocation {
        channel_id: 0,
        folder: format!("{CONVERSATION_ATTACHMENT_ROOT}/{group_id}"),
    })
}

/// Opens and verifies a legacy private-group message envelope against the
/// outer server metadata (`openConversation`).
pub fn open_conversation(
    message: &ConversationMessage,
    own_uid: &str,
    sender_pub: &[u8; 32],
    own_priv: &[u8; 32],
) -> Result<String, String> {
    let plain = open_dm(&message.body, sender_pub, own_priv)?;
    let envelope: ConversationPlaintext =
        serde_json::from_str(&plain).map_err(|e| e.to_string())?;
    if envelope.conversation_id != message.conversation_id
        || envelope.epoch != message.epoch
        || envelope.reference != message.reference
        || envelope.from != message.from_unique_id
        || envelope.to != own_uid
        || envelope.text.len() > MAX_CONVERSATION_TEXT_BYTES
    {
        return Err("private group envelope mismatch".to_owned());
    }
    Ok(envelope.text)
}

/// Sends a `ConversationRequest` on `cm` and validates bounds & metadata
/// (`conversationRequest`).
pub async fn conversation_request_on(
    cm: &ConnManager,
    request: &ConversationRequest,
) -> Result<ConversationResult, ConnError> {
    let frame = cm
        .request(
            MSG_CONVERSATION_REQUEST,
            MSG_CONVERSATION_RESULT,
            request,
            Duration::from_secs(10),
        )
        .await?;
    let result = decode::<ConversationResult>(Some(&frame))
        .map_err(|e| ConnError::Protocol(e.to_string()))?;
    if result.action != request.action
        || result.conversations.len() > 64
        || result.messages.len() > 25
    {
        return Err(ConnError::Protocol(
            "invalid private group response".to_owned(),
        ));
    }
    for c in &result.conversations {
        if c.id.is_empty()
            || c.epoch <= 0
            || c.revision <= 0
            || c.members.len() > MAX_CONVERSATION_MEMBERS
            || !valid_conversation_name(&c.name)
        {
            return Err(ConnError::Protocol("invalid private group".to_owned()));
        }
        if request.action != "list" && request.action != "create" && c.id != request.id {
            return Err(ConnError::Protocol(
                "private group response mismatch".to_owned(),
            ));
        }
    }
    Ok(result)
}

/// Verifies a historical sender-device approval chain carried on a persisted
/// group message (`trustedHistoricalConversationSender` in
/// `client/conversation_history_devices.go`). Historical chains authenticate
/// persisted messages only and never populate live recipient device caches.
pub async fn trusted_historical_conversation_sender(
    cm: &ConnManager,
    message: &ConversationMessage,
    key: [u8; 32],
) -> bool {
    if message.sender_device_chain.is_empty()
        || message.sender_device_chain.len() > MAX_CONVERSATION_SENDER_CHAIN
    {
        return false;
    }
    let Ok(id) = cm.identity() else {
        return false;
    };
    let snap = cm.session_snapshot();
    let (signing, encryption) = if message.from_unique_id == snap.unique_id {
        let Ok(signing) = load_public_key(&id.public_key) else {
            return false;
        };
        let Ok(encryption) = id.x25519_public() else {
            return false;
        };
        (signing, encryption)
    } else {
        let frame = match cm
            .request_on(
                snap.epoch,
                MSG_KEY_REQUEST,
                MSG_KEY_RESPONSE,
                &KeyRequest {
                    unique_id: message.from_unique_id.clone(),
                    devices: true,
                },
                Duration::from_secs(5),
            )
            .await
        {
            Ok(f) => f,
            Err(_) => return false,
        };
        let Ok(resp) = decode::<KeyResponse>(Some(&frame)) else {
            return false;
        };
        let Ok(record) = parse_key_record(&resp.public_key, &message.from_unique_id) else {
            return false;
        };
        let encryption = record.public_key();
        let Ok(signing): Result<[u8; 32], _> = record.signing_key.try_into() else {
            return false;
        };
        (signing, encryption)
    };
    let Ok(devices) = verify_dm_devices(
        &message.from_unique_id,
        &signing,
        encryption,
        &message.sender_device_chain,
    ) else {
        return false;
    };
    devices
        .iter()
        .any(|d| d.device_id == message.sender_device_id && d.x25519 == key)
}

impl App {
    /// Seals and uploads an attachment into a private group's folder after
    /// verifying active (non-pending) membership (`UploadConversationAttachmentForTab`).
    pub async fn upload_conversation_attachment_for_tab(
        &self,
        tab_id: &str,
        group_id: &str,
        name: &str,
        data_base64: &str,
    ) -> Result<String, String> {
        let (cm, location) = self.group_attachment_target(tab_id, group_id).await?;
        self.upload_chat_attachment_to(&cm, location, name, data_base64)
            .await
    }

    /// Like [`App::upload_conversation_attachment_for_tab`], with `"ft_progress"`
    /// events and cancellation under `id`.
    pub async fn upload_conversation_attachment_progress_for_tab(
        &self,
        tab_id: &str,
        id: &str,
        group_id: &str,
        name: &str,
        data_base64: &str,
    ) -> Result<String, String> {
        let (cm, location) = self.group_attachment_target(tab_id, group_id).await?;
        self.upload_chat_attachment_progress_to(&cm, id, location, name, data_base64)
            .await
    }

    async fn group_attachment_target(
        &self,
        tab_id: &str,
        group_id: &str,
    ) -> Result<(Arc<ConnManager>, AttachmentLocation), String> {
        let location = conversation_attachment_location(group_id)?;
        let cm = self.require_tab_cm(tab_id)?;
        let result = conversation_request_on(
            &cm,
            &ConversationRequest {
                action: "get".to_owned(),
                id: group_id.to_owned(),
                ..Default::default()
            },
        )
        .await
        .map_err(|e| e.to_string())?;
        let uid = cm.session_snapshot().unique_id;
        if result.conversations.len() != 1 {
            return Err(ConversationError::Denied.to_string());
        }
        let Some(member) = result.conversations[0].member(&uid) else {
            return Err(ConversationError::Denied.to_string());
        };
        if member.pending {
            return Err(ConversationError::Denied.to_string());
        }
        Ok((cm, location))
    }

    /// Downloads and unseals a bounded inline preview of a private-group
    /// attachment (`DownloadConversationAttachmentForTab`).
    pub async fn download_conversation_attachment_for_tab(
        &self,
        tab_id: &str,
        group_id: &str,
        storage: &str,
        key_b64: &str,
    ) -> Result<String, String> {
        let location = conversation_attachment_location(group_id)?;
        let cm = self.require_tab_cm(tab_id)?;
        let plain = self
            .chat_attachment_bytes_at(&cm, location, storage, key_b64, &|_| {})
            .await?;
        inline_chat_attachment(plain)
    }

    /// Saves a decrypted private-group attachment atomically without overwrite
    /// (`SaveConversationAttachmentForTab`).
    pub async fn save_conversation_attachment_for_tab(
        &self,
        tab_id: &str,
        group_id: &str,
        storage: &str,
        key_b64: &str,
        dest: &Path,
    ) -> Result<PathBuf, String> {
        let location = conversation_attachment_location(group_id)?;
        let cm = self.require_tab_cm(tab_id)?;
        self.save_chat_attachment_at(Some(cm), location, storage, key_b64, dest)
            .await
    }

    /// Runs a private-group control or history action on `tab_id`
    /// (`ConversationForTab`). Refuses `"send"` (which must go through
    /// [`Self::send_conversation_for_tab`]), enforces `share_read` from backend
    /// settings, and decrypts history messages in place.
    pub async fn conversation_for_tab(
        &self,
        tab_id: &str,
        mut request: ConversationRequest,
    ) -> Result<ConversationResult, String> {
        let cm = self.require_tab_cm(tab_id)?;
        if request.action == "send" {
            return Err("use encrypted group messaging".to_owned());
        }
        request.share_read = request.action == "mark_read" && self.share_conversation_reads(&cm);
        let mut result = conversation_request_on(&cm, &request)
            .await
            .map_err(|e| e.to_string())?;
        if request.action != "history" {
            return Ok(result);
        }
        let id = cm.identity()?;
        let (own_pub, own_priv) = id.x25519()?;
        let own_priv = Zeroizing::new(own_priv);
        let uid = cm.session_snapshot().unique_id;
        let mut seen_sender_keys: HashMap<String, bool> = HashMap::new();
        for message in &mut result.messages {
            // Verification is local evidence, never accepted from the server.
            message.enc_verified = false;
            if message.conversation_id != request.id {
                return Err("private group history mismatch".to_owned());
            }
            let peer_key = self
                .resolve_conversation_sender_key(&cm, message, own_pub, &mut seen_sender_keys)
                .await
                .or_else(|| (message.from_unique_id == uid).then_some(own_pub));
            let peer_key = match peer_key {
                Some(k) => Some(k),
                None => self.lookup_peer_pub_key(&cm, &message.from_unique_id).await,
            };
            let Some(peer) = peer_key else {
                message.body = "[Encryption key unavailable]".to_owned();
                continue;
            };
            match open_conversation(message, &uid, &peer, &own_priv) {
                Ok(body) => {
                    message.body = body;
                    message.enc_verified = true;
                }
                Err(_) => {
                    message.body = "[Message authentication failed]".to_owned();
                }
            }
        }
        Ok(result)
    }

    async fn resolve_conversation_sender_key(
        &self,
        cm: &Arc<ConnManager>,
        message: &ConversationMessage,
        own_pub: [u8; 32],
        seen: &mut HashMap<String, bool>,
    ) -> Option<[u8; 32]> {
        if message.sender_device_id.is_empty()
            || message.sender_device_key.is_empty()
            || message.from_unique_id.is_empty()
        {
            return None;
        }
        let key = parse_device_x25519(&message.sender_device_key)?;
        let memo = format!(
            "{}/{}/{}",
            message.from_unique_id, message.sender_device_id, message.sender_device_key
        );
        let trusted = if let Some(&cached) = seen.get(&memo) {
            cached
        } else {
            let mut ok = self
                .is_trusted_sender_device(
                    cm,
                    &message.from_unique_id,
                    &message.sender_device_id,
                    key,
                    own_pub,
                )
                .await;
            if !ok {
                ok = trusted_historical_conversation_sender(cm, message, key).await;
            }
            seen.insert(memo, ok);
            ok
        };
        trusted.then_some(key)
    }

    /// Sends an encrypted private-group message on `tab_id`
    /// (`SendConversationForTab`). Uses the Olm double-ratchet group path when
    /// configured, otherwise legacy per-member + per-device NaCl sealing.
    pub async fn send_conversation_for_tab(
        &self,
        tab_id: &str,
        group_id: &str,
        text: &str,
        reference: &str,
    ) -> Result<ConversationSendResult, String> {
        if text.trim().is_empty()
            || text.len() > MAX_CONVERSATION_TEXT_BYTES
            || reference.is_empty()
            || reference.len() > 128
        {
            return Err("invalid group message".to_owned());
        }
        let cm = self.require_tab_cm(tab_id)?;
        if self.is_ratchet_configured(&cm) {
            return self
                .send_ratchet_group(&cm, group_id, reference, text)
                .await;
        }
        let id = self
            .send_legacy_conversation(&cm, group_id, text, reference)
            .await?;
        Ok(ConversationSendResult {
            protocol: "legacy".to_owned(),
            message_id: id,
            ..Default::default()
        })
    }

    async fn send_legacy_conversation(
        &self,
        cm: &Arc<ConnManager>,
        group_id: &str,
        text: &str,
        reference: &str,
    ) -> Result<i64, String> {
        let fetched = conversation_request_on(
            cm,
            &ConversationRequest {
                action: "get".to_owned(),
                id: group_id.to_owned(),
                ..Default::default()
            },
        )
        .await
        .map_err(|e| e.to_string())?;
        if fetched.conversations.len() != 1 {
            return Err("private group unavailable".to_owned());
        }
        let conv = &fetched.conversations[0];
        let id = cm.identity()?;
        let (own_pub, own_priv) = id.x25519()?;
        let own_priv = Zeroizing::new(own_priv);
        let snap = cm.session_snapshot();
        let uid = snap.unique_id.as_str();
        let Some(member) = conv.member(uid) else {
            return Err(ConversationError::Denied.to_string());
        };
        if member.pending {
            return Err(ConversationError::Denied.to_string());
        }

        let mut envelopes = HashMap::new();
        let mut plaintexts = HashMap::new();
        for recipient in &conv.members {
            if recipient.pending {
                continue;
            }
            let peer = if recipient.unique_id == uid {
                own_pub
            } else {
                self.lookup_peer_pub_key(cm, &recipient.unique_id)
                    .await
                    .ok_or_else(|| "a group member's encryption key is unavailable".to_owned())?
            };
            let plain = serde_json::to_string(&ConversationPlaintext {
                conversation_id: conv.id.clone(),
                epoch: conv.epoch,
                reference: reference.to_owned(),
                from: uid.to_owned(),
                to: recipient.unique_id.clone(),
                text: text.to_owned(),
            })
            .map_err(|e| e.to_string())?;
            let sealed = seal_dm(&plain, &peer, &own_priv)?;
            plaintexts.insert(recipient.unique_id.clone(), plain);
            envelopes.insert(recipient.unique_id.clone(), sealed);
        }

        let devices_active = snap.caps.dm_devices;
        let device_envelopes = if devices_active {
            self.build_conversation_device_envelopes(cm, conv, &plaintexts, &own_priv, false)
                .await?
        } else {
            HashMap::new()
        };

        let mut msg = ConversationSend {
            epoch: conv.epoch,
            reference: reference.to_owned(),
            envelopes,
            device_envelopes,
        };
        let mut req = ConversationRequest {
            action: "send".to_owned(),
            id: conv.id.clone(),
            revision: conv.revision,
            message: Some(msg.clone()),
            ..Default::default()
        };
        let res = match conversation_request_on(cm, &req).await {
            Ok(r) => r,
            Err(ConnError::Server(err)) if devices_active && err.recipient_devices_stale => {
                msg.device_envelopes = self
                    .build_conversation_device_envelopes(cm, conv, &plaintexts, &own_priv, true)
                    .await?;
                req.message = Some(msg);
                conversation_request_on(cm, &req)
                    .await
                    .map_err(|e| e.to_string())?
            }
            Err(err) => return Err(err.to_string()),
        };
        if res.message_id <= 0 {
            return Err("group message not acknowledged".to_owned());
        }
        Ok(res.message_id)
    }

    async fn build_conversation_device_envelopes(
        &self,
        cm: &Arc<ConnManager>,
        conv: &Conversation,
        plaintexts: &HashMap<String, String>,
        own_priv: &[u8; 32],
        force: bool,
    ) -> Result<HashMap<String, String>, String> {
        let snap = cm.session_snapshot();
        let mut out = HashMap::new();
        for member in &conv.members {
            if member.pending {
                continue;
            }
            let Some(plain) = plaintexts.get(&member.unique_id) else {
                continue;
            };
            let devices = match self
                .lookup_dm_device_list(cm, &member.unique_id, force)
                .await
            {
                Ok(list) => list,
                Err(err) if err == crate::e2ee::ERR_DM_DEVICES_UNVERIFIED => continue,
                Err(err) => {
                    return Err(format!(
                        "could not verify the devices of {}; try again: {err}",
                        member.unique_id
                    ));
                }
            };
            for d in devices {
                if d.first
                    || d.device_id.is_empty()
                    || (member.unique_id == snap.unique_id && d.device_id == snap.device_id)
                {
                    continue;
                }
                if out.len() >= MAX_CONVERSATION_DEVICE_ENVELOPES {
                    return Err("this group's members have too many devices to reach".to_owned());
                }
                let sealed = seal_dm(plain, &d.x25519, own_priv)?;
                out.insert(device_envelope_key(&member.unique_id, &d.device_id), sealed);
            }
        }
        Ok(out)
    }

    // --- Discussions (`client/discussion.go`) ---

    /// Runs a channel discussion-thread request on `tab_id`, sealing outgoing
    /// bodies for `"create"` / `"send"` and decrypting returned messages in
    /// place (`DiscussionForTab`).
    pub async fn discussion_for_tab(
        &self,
        tab_id: &str,
        mut req: DiscussionRequest,
    ) -> Result<DiscussionResult, String> {
        req.validate().map_err(|e| e.to_string())?;
        let cm = self.require_tab_cm(tab_id)?;
        if req.action == "create" || req.action == "send" {
            let Some((key_id, key)) = cm.scope_keys().current(req.channel_id) else {
                return Err("no chat key for this channel yet".to_owned());
            };
            let body = seal_scope(&req.text, &key)?;
            req.body_enc = body;
            req.key_id = key_id;
            req.text.clear();
        }
        let frame = cm
            .request(
                MSG_DISCUSSION_REQUEST,
                MSG_DISCUSSION_RESULT,
                &req,
                Duration::from_secs(10),
            )
            .await
            .map_err(|e| e.to_string())?;
        let mut result = decode::<DiscussionResult>(Some(&frame)).map_err(|e| e.to_string())?;
        if result.channel_id != req.channel_id
            || result.action != req.action
            || (req.thread_id > 0 && result.thread_id != req.thread_id)
            || result.threads.len() > 50
            || result.messages.len() > 50
        {
            return Err("invalid discussion response".to_owned());
        }
        let refused = install_page_keys(&cm, req.channel_id, &result.keys, &result.refused);
        for msg in &mut result.messages {
            open_chat_entry(&cm, req.channel_id, msg, &refused);
        }
        result.keys.clear();
        Ok(result)
    }
}
