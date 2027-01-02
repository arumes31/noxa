//! Channel chat: messages, history, composer, reactions, pins, and scope keys.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use noxa_client::app::chat_tools::ChatOutboxRequest;
use noxa_client::e2ee::{DECRYPT_FAILED_TEXT, MISSING_KEY_TEXT, open_scope, unseal_channel_key};
use noxa_client::ratchet::new_client_msg_id;
use noxa_client::security::external_url::external_url;
use noxa_netproto::{
    ChannelKey, ChatBroadcast, ChatHistoryEntry, ChatHistoryResponse, ChatKeyBundle,
};
use noxa_ui::{
    CenterViewMode, ChatMessageItem, ComposerScope, ConfirmDialogState, ConversationKey,
    DialogState, DmConversationItem, E2eeBadgeState, OlderMessages, ReactionChip, ReplyPreview,
    ServerTabState, ToastTone, sanitize_display_text, thread_root,
};
use serde::Deserialize;
use serde_json::Value;
use zeroize::Zeroizing;

use crate::e2ee_hooks::DmDecryptOutcome;

use super::activity::{lists_user, preview_line};
use super::channels::initials_of;
use super::chat_tools::{ChatOutcome, message_preview};
use super::events::{BridgeAsyncOutcome, BridgeEvent, LOCAL_RATCHET_MSG_ID_BASE, wake_repaint};
use super::files::extract_file_attachments;
use super::helpers::{
    current_unix_ms, format_unix_ms_timestamp, json_u64, normalize_unix_ms, parse_json_payload,
    shorten_uid,
};
use super::outbox::Delivery;
use super::polls::poll_from_text;
use super::saved_messages::JUMP_PAGES;
use super::subscriptions::subscribe;
use super::{ChatScope, ClientUiBridge, PendingConfirmAction, SentText};

pub(super) fn extract_message_text(payload: &Value) -> String {
    match payload {
        Value::String(s) => s.clone(),
        Value::Object(map) => map
            .get("message")
            .or_else(|| map.get("error"))
            .and_then(Value::as_str)
            .unwrap_or("unknown error")
            .to_owned(),
        other => other.to_string(),
    }
}

pub(super) fn current_view_scope(srv: &ServerTabState) -> Option<ChatScope> {
    match srv.center_mode {
        CenterViewMode::DirectMessages => srv
            .active_dm_id
            .as_ref()
            .map(|id| ChatScope::Dm(id.clone())),
        CenterViewMode::ChannelChat | CenterViewMode::ChannelFiles | CenterViewMode::Stage => {
            if srv.composer_scope == ComposerScope::Server {
                Some(ChatScope::Channel(0))
            } else {
                Some(ChatScope::Channel(srv.active_channel_id))
            }
        }
    }
}

fn recompute_thread_counts(messages: &mut [ChatMessageItem]) {
    let parent_map: HashMap<u64, u64> = messages
        .iter()
        .filter_map(|m| m.reply_to.as_ref().map(|r| (m.id, r.message_id)))
        .collect();
    let mut counts: HashMap<u64, u32> = HashMap::new();
    for msg in messages.iter() {
        let mut cur = msg.id;
        let mut root = None;
        for _ in 0..64 {
            let Some(&parent) = parent_map.get(&cur) else {
                break;
            };
            if parent == 0 || parent == cur {
                break;
            }
            root = Some(parent);
            cur = parent;
        }
        if let Some(r) = root {
            *counts.entry(r).or_insert(0) += 1;
        }
    }
    for msg in messages.iter_mut() {
        msg.thread_count = counts.get(&msg.id).copied().unwrap_or(0);
    }
}

/// Messages that one request for channel history returns at most.
const CHANNEL_PAGE: usize = 50;

fn oldest_server_id(messages: &[ChatMessageItem]) -> Option<i64> {
    let ids = messages.iter().map(|m| m.id);
    ids.filter(|&id| id > 0 && id < LOCAL_RATCHET_MSG_ID_BASE)
        .min()
        .and_then(|id| i64::try_from(id).ok())
}

/// Longest part of an answered message that travels along as a quote.
const QUOTE_CHARS: usize = 80;

/// Prefixes `text` with a short Markdown quote of the message it answers.
pub(super) fn quote_reply(reply: &ReplyPreview, text: &str) -> String {
    let excerpt = reply
        .excerpt
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let excerpt = match excerpt.char_indices().nth(QUOTE_CHARS) {
        Some((end, _)) => format!("{}…", excerpt[..end].trim_end()),
        None => excerpt,
    };
    format!("> {}: {excerpt}\n\n{text}", reply.author_name)
}

#[derive(Deserialize)]
struct RawBundle {
    #[serde(default)]
    channel_id: i64,
    // null when the server refused all of them.
    keys: Option<Vec<RawChannelKey>>,
    #[serde(default)]
    refused: Vec<u32>,
}
#[derive(Deserialize)]
struct RawChannelKey {
    #[serde(default)]
    channel_id: i64,
    #[serde(default)]
    key_id: u32,
    #[serde(default)]
    sealed_key: String,
}

/// What the user can switch on and off at a channel message.
#[derive(Clone, PartialEq, Eq, Hash)]
pub enum Mark {
    Reaction(String),
    Pin,
}

impl Mark {
    fn is_on(&self, msg: &ChatMessageItem) -> bool {
        match self {
            Self::Reaction(emoji) => has_own_reaction(msg, emoji),
            Self::Pin => msg.pinned,
        }
    }

    fn set(&self, msg: &mut ChatMessageItem, on: bool) {
        match self {
            Self::Reaction(emoji) => set_own_reaction(msg, emoji, on),
            Self::Pin => msg.pinned = on,
        }
    }
}

/// A mark the server has not answered yet.
pub(super) struct OpenMark {
    /// As the server last had it.
    confirmed: bool,
    /// What is shown may differ from that: a click was refused, or the server
    /// told of a change.
    settle: bool,
    /// Clicks without an answer.
    open: u32,
}

fn has_own_reaction(msg: &ChatMessageItem, emoji: &str) -> bool {
    let mut chips = msg.reactions.iter();
    chips.any(|r| r.emoji == emoji && r.reacted_by_self)
}

/// Adds or takes back the user's own reaction; nothing happens when it is so already.
fn set_own_reaction(msg: &mut ChatMessageItem, emoji: &str, on: bool) {
    if has_own_reaction(msg, emoji) == on {
        return;
    }
    match msg.reactions.iter_mut().find(|r| r.emoji == emoji) {
        Some(chip) => {
            chip.reacted_by_self = on;
            chip.count = chip.count.saturating_add_signed(if on { 1 } else { -1 });
        }
        None => msg.reactions.push(ReactionChip {
            emoji: emoji.to_owned(),
            count: 1,
            reacted_by_self: true,
        }),
    }
    msg.reactions.retain(|r| r.count > 0);
}

impl ClientUiBridge {
    pub(super) fn server_event_chat(&mut self, origin_tab_id: Option<&str>, data: &Value) {
        let is_dm = data.get("direct").and_then(Value::as_bool).unwrap_or(false)
            || data
                .get("to_unique_id")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.is_empty());
        self.project_chat_message(origin_tab_id, data, is_dm);
    }

    pub(super) fn server_event_chat_edited(&mut self, origin_tab_id: Option<&str>, data: &Value) {
        let msg_id = json_u64(data.get("message_id").or_else(|| data.get("id")));
        if msg_id == 0 || msg_id >= LOCAL_RATCHET_MSG_ID_BASE {
            return;
        }
        let Some(tab_id) = self.target_tab_id(origin_tab_id) else {
            return;
        };
        // Only channels: private messages, which can have the same number,
        // change through `project_local_ratchet_message`.
        let is_existing_encrypted = self.channel_message_is_encrypted(&tab_id, msg_id);
        let enc = data.get("enc").and_then(Value::as_bool).unwrap_or(false);
        if is_existing_encrypted && !enc {
            return;
        }
        // `App` writes decrypted edited text into `body` (removing `enc` & `key_id`).
        let raw_body = data
            .get("body")
            .or_else(|| data.get("new_text"))
            .or_else(|| data.get("text"))
            .and_then(Value::as_str);
        let (resolved_text, decrypted_ok): (Option<String>, bool) = if enc {
            let channel_id = data.get("channel_id").and_then(Value::as_i64).unwrap_or(0);
            let key_id_opt = data
                .get("key_id")
                .and_then(Value::as_u64)
                .and_then(|v| u32::try_from(v).ok());
            if let Some(raw) = raw_body
                && let Some(key_id) = key_id_opt.filter(|&k| k > 0)
                && let Some(cm) = self.cm_for_tab(&tab_id, origin_tab_id)
                && let Some(key) = cm.scope_keys().get(channel_id, key_id)
            {
                match open_scope(raw, &key) {
                    Ok(plain) => (Some(plain), true),
                    Err(_) => (Some(DECRYPT_FAILED_TEXT.to_owned()), false),
                }
            } else {
                (Some(MISSING_KEY_TEXT.to_owned()), false)
            }
        } else {
            (raw_body.map(str::to_owned), false)
        };
        if is_existing_encrypted && !decrypted_ok {
            return;
        }
        if msg_id > 0
            && let Some(new_text) = resolved_text
        {
            let (clean_text, attachments) = extract_file_attachments(&new_text);
            let version = data.get("version").and_then(Value::as_u64);
            self.mutate_tab_message(&tab_id, ChatScope::is_channel, msg_id, |m| {
                m.text = clean_text.clone();
                m.attachments = attachments.clone();
                m.edited = true;
                m.version = version.unwrap_or(m.version + 1);
            });
            let srv = self.ui_state.servers.iter().find(|s| s.tab_id == tab_id);
            if srv.is_some_and(|s| {
                s.editing_msg_id == Some(msg_id)
                    && current_view_scope(s).is_some_and(|scope| scope.is_channel())
            }) {
                self.push_toast(
                    "Edit message",
                    "This message was just changed on another device. Saving replaces that text.",
                    ToastTone::Warn,
                );
            }
        }
    }

    pub(super) fn server_event_chat_deleted(&mut self, origin_tab_id: Option<&str>, data: &Value) {
        let msg_id = json_u64(data.get("message_id").or_else(|| data.get("id")));
        if msg_id > 0
            && msg_id < LOCAL_RATCHET_MSG_ID_BASE
            && let Some(tab_id) = self.target_tab_id(origin_tab_id)
        {
            // Only in channels: private messages are deleted over the
            // authenticated ratchet channel.
            self.delete_channel_message(&tab_id, msg_id);
        }
    }

    pub(super) fn server_event_chat_pinned(
        &mut self,
        origin_tab_id: Option<&str>,
        data: &Value,
        kind: &str,
    ) {
        let msg_id = json_u64(data.get("message_id").or_else(|| data.get("id")));
        let pinned = if kind == "chat_unpinned" {
            false
        } else {
            data.get("pinned").and_then(Value::as_bool).unwrap_or(true)
        };
        if msg_id > 0
            && msg_id < LOCAL_RATCHET_MSG_ID_BASE
            && let Some(tab_id) = self.target_tab_id(origin_tab_id)
        {
            self.mutate_tab_message(&tab_id, ChatScope::is_channel, msg_id, |m| {
                m.pinned = pinned;
            });
            let channel_id = data.get("channel_id").and_then(Value::as_i64).unwrap_or(0);
            self.note_pin(&tab_id, channel_id, msg_id, pinned);
            self.confirm_mark(&tab_id, msg_id, Mark::Pin, pinned);
        }
    }

    pub(super) fn server_event_chat_reaction(&mut self, origin_tab_id: Option<&str>, data: &Value) {
        let msg_id = json_u64(data.get("message_id"));
        if msg_id == 0 || msg_id >= LOCAL_RATCHET_MSG_ID_BASE {
            return;
        }
        let Some(tab_id) = self.target_tab_id(origin_tab_id) else {
            return;
        };
        let emoji = data.get("emoji").and_then(Value::as_str).unwrap_or("");
        let added = data.get("added").and_then(Value::as_bool);
        let by = data.get("by").and_then(Value::as_str).unwrap_or("");
        let (self_cid, self_uid) = self.self_ids_for_tab(&tab_id, origin_tab_id);
        let by_self = !by.is_empty()
            && ((!self_uid.is_empty() && by == self_uid)
                || (!self_cid.is_empty() && by == self_cid));
        let reactions_map = data.get("reactions").and_then(Value::as_object);

        if reactions_map.is_none() && emoji.is_empty() {
            return;
        }
        if by_self && let Some(added) = added {
            let mark = Mark::Reaction(emoji.to_owned());
            self.confirm_mark(&tab_id, msg_id, mark, added);
        }

        self.mutate_tab_message(&tab_id, ChatScope::is_channel, msg_id, |m| {
            if let Some(map) = reactions_map {
                // Sync every reaction chip to the server's authoritative emoji->count map.
                for chip in &mut m.reactions {
                    chip.count = map
                        .get(&chip.emoji)
                        .and_then(Value::as_u64)
                        .map(|c| u32::try_from(c).unwrap_or(u32::MAX))
                        .unwrap_or(0);
                }
                for (em, val) in map {
                    let cnt = val
                        .as_u64()
                        .map(|c| u32::try_from(c).unwrap_or(u32::MAX))
                        .unwrap_or(0);
                    if cnt > 0 && !m.reactions.iter().any(|r| r.emoji == *em) {
                        m.reactions.push(ReactionChip {
                            emoji: em.clone(),
                            count: cnt,
                            reacted_by_self: false,
                        });
                    }
                }
                if !emoji.is_empty()
                    && by_self
                    && let Some(is_added) = added
                    && let Some(chip) = m.reactions.iter_mut().find(|r| r.emoji == emoji)
                {
                    chip.reacted_by_self = is_added;
                }
            } else if !emoji.is_empty() {
                let is_added = added.unwrap_or(true);
                if let Some(chip) = m.reactions.iter_mut().find(|r| r.emoji == emoji) {
                    if is_added {
                        chip.count = chip.count.saturating_add(1);
                    } else {
                        chip.count = chip.count.saturating_sub(1);
                    }
                    if by_self {
                        chip.reacted_by_self = is_added;
                    }
                } else if is_added {
                    m.reactions.push(ReactionChip {
                        emoji: emoji.to_owned(),
                        count: 1,
                        reacted_by_self: by_self,
                    });
                }
            }
            m.reactions.retain(|r| r.count > 0);
        });
    }

    pub(super) fn install_channel_key_event(&self, origin_tab_id: Option<&str>, payload: &Value) {
        let obj = parse_json_payload(payload);
        let Some(cm) = self.cm_for_origin(origin_tab_id) else {
            return;
        };
        let Ok(id) = cm.identity() else {
            return;
        };
        let Ok((own_pub, own_priv)) = id.x25519() else {
            return;
        };
        let own_priv = Zeroizing::new(own_priv);
        let Some(key_id) = obj
            .get("key_id")
            .and_then(Value::as_u64)
            .and_then(|v| u32::try_from(v).ok())
        else {
            return;
        };
        let ck = ChannelKey {
            channel_id: obj.get("channel_id").and_then(Value::as_i64).unwrap_or(0),
            key_id,
            sealed_key: obj
                .get("sealed_key")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
        };
        if !ck.sealed_key.is_empty()
            && let Some(raw) = unseal_channel_key(&ck, &own_pub, &own_priv)
        {
            cm.scope_keys().put(ck.channel_id, ck.key_id, *raw);
        }
    }

    pub(super) fn install_chat_key_bundle_event(
        &self,
        origin_tab_id: Option<&str>,
        payload: &Value,
    ) {
        let obj = parse_json_payload(payload);
        let Some(cm) = self.cm_for_origin(origin_tab_id) else {
            return;
        };
        let Ok(raw) = serde_json::from_value::<RawBundle>(obj) else {
            return;
        };
        let bundle = ChatKeyBundle {
            channel_id: raw.channel_id,
            keys: raw
                .keys
                .unwrap_or_default()
                .into_iter()
                .map(|k| ChannelKey {
                    channel_id: if k.channel_id != 0 {
                        k.channel_id
                    } else {
                        raw.channel_id
                    },
                    key_id: k.key_id,
                    sealed_key: k.sealed_key,
                })
                .collect(),
            refused: raw.refused,
            truncated: false,
        };
        cm.install_archival_keys(bundle.channel_id, &bundle.keys);
        cm.scope_keys()
            .mark_refused(bundle.channel_id, &bundle.refused);
    }

    pub(super) fn project_chat_message(
        &mut self,
        origin_tab_id: Option<&str>,
        payload: &Value,
        force_dm: bool,
    ) {
        let obj = parse_json_payload(payload);
        let target_idx = if let Some(tid) = origin_tab_id.filter(|s| !s.is_empty()) {
            let Some(pos) = self.ui_state.servers.iter().position(|s| s.tab_id == tid) else {
                return;
            };
            pos
        } else {
            let _ = self.ensure_active_server_mut();
            self.ui_state
                .active_server_idx
                .min(self.ui_state.servers.len() - 1)
        };
        let tab_id = self.ui_state.servers[target_idx].tab_id.clone();

        let raw_text = obj
            .get("text")
            .or_else(|| obj.get("body"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let is_dm = force_dm
            || obj.get("direct").and_then(Value::as_bool).unwrap_or(false)
            || obj
                .get("to_unique_id")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.is_empty());

        let channel_id: i64 = obj
            .get("channel_id")
            .and_then(|v| {
                v.as_i64()
                    .or_else(|| v.as_str().and_then(|s| s.parse::<i64>().ok()))
            })
            .unwrap_or(0);
        let enc = obj.get("enc").and_then(Value::as_bool).unwrap_or(false);
        let key_id_opt = obj
            .get("key_id")
            .and_then(Value::as_u64)
            .and_then(|v| u32::try_from(v).ok());
        let claims_e2e = obj.get("e2e").and_then(Value::as_bool).unwrap_or(false);

        let author_name = obj
            .get("from")
            .or_else(|| obj.get("author_name"))
            .and_then(Value::as_str)
            .unwrap_or("Unknown");
        let author_uid = obj
            .get("from_unique_id")
            .or_else(|| obj.get("author_uid"))
            .or_else(|| obj.get("from_client_id"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let to_uid = obj
            .get("to_unique_id")
            .and_then(Value::as_str)
            .unwrap_or("");
        let sender_pub_key = obj
            .get("sender_public_key")
            .and_then(Value::as_str)
            .unwrap_or("");
        let recipient_pub_key = obj
            .get("recipient_public_key")
            .and_then(Value::as_str)
            .unwrap_or("");
        let recipient_device_id = obj
            .get("recipient_device_id")
            .and_then(Value::as_str)
            .unwrap_or("");
        let sender_device_id = obj
            .get("sender_device_id")
            .and_then(Value::as_str)
            .unwrap_or("");
        let sender_device_key = obj
            .get("sender_device_key")
            .and_then(Value::as_str)
            .unwrap_or("");
        let dm_action = obj.get("dm_action").and_then(Value::as_str).unwrap_or("");
        let (self_cid, self_uid) = self.self_ids_for_tab(&tab_id, origin_tab_id);
        let is_self = (!self_uid.is_empty() && author_uid == self_uid)
            || (!self_cid.is_empty()
                && obj.get("from_client_id").and_then(Value::as_str) == Some(self_cid.as_str()));

        // Only mark E2eeBadgeState::Encrypted when local cryptographic decryption
        // actually succeeds. Never trust a server-supplied `e2e: true` flag and
        // never render undecrypted ciphertext as message text.
        let (text, e2ee_state) = if enc {
            if !is_dm
                && let Some(key_id) = key_id_opt.filter(|&k| k > 0)
                && let Some(cm) = self.cm_for_tab(&tab_id, origin_tab_id)
                && let Some(key) = cm.scope_keys().get(channel_id, key_id)
            {
                match open_scope(raw_text, &key) {
                    Ok(plain) => (plain, E2eeBadgeState::Encrypted),
                    Err(_) => (DECRYPT_FAILED_TEXT.to_owned(), E2eeBadgeState::Warning),
                }
            } else if is_dm
                && let Some(hooks) = self.e2ee_hooks.as_ref().cloned()
                && let Some(cm) = self.cm_for_tab(&tab_id, origin_tab_id)
            {
                let chat = ChatBroadcast {
                    from_unique_id: author_uid.to_owned(),
                    to_unique_id: to_uid.to_owned(),
                    sender_public_key: sender_pub_key.to_owned(),
                    recipient_public_key: recipient_pub_key.to_owned(),
                    recipient_device_id: recipient_device_id.to_owned(),
                    sender_device_id: sender_device_id.to_owned(),
                    sender_device_key: sender_device_key.to_owned(),
                    dm_action: dm_action.to_owned(),
                    text: raw_text.to_owned(),
                    direct: true,
                    enc: true,
                    ..Default::default()
                };
                match hooks.decrypt_incoming_dm_broadcast(&cm, &chat) {
                    Ok(DmDecryptOutcome::Plaintext(plain)) => (plain, E2eeBadgeState::Encrypted),
                    Ok(DmDecryptOutcome::Replay) => {
                        // Silently drop replayed legacy DM ciphertexts.
                        return;
                    }
                    Ok(DmDecryptOutcome::NeedAsyncDeviceLookup) => {
                        let tx = self.event_tx.clone();
                        let repaint_ctx = Arc::clone(&self.repaint_ctx);
                        let tab_for_task = tab_id.clone();
                        let payload_for_task = obj.clone();
                        if self.spawn_task(async move {
                            let result = hooks.decrypt_incoming_dm_async(&cm, &chat).await;
                            let _ = tx
                                .send(BridgeEvent::AsyncOutcome(
                                    BridgeAsyncOutcome::MultiDeviceDmDecrypted {
                                        tab_id: tab_for_task,
                                        payload: payload_for_task,
                                        result,
                                    },
                                ))
                                .await;
                            wake_repaint(&repaint_ctx);
                        }) {
                            return;
                        }
                        (MISSING_KEY_TEXT.to_owned(), E2eeBadgeState::Warning)
                    }
                    Err(err) if err.contains("unavailable") => {
                        (MISSING_KEY_TEXT.to_owned(), E2eeBadgeState::Warning)
                    }
                    Err(_) => (DECRYPT_FAILED_TEXT.to_owned(), E2eeBadgeState::Warning),
                }
            } else {
                (MISSING_KEY_TEXT.to_owned(), E2eeBadgeState::Warning)
            }
        } else if claims_e2e {
            (MISSING_KEY_TEXT.to_owned(), E2eeBadgeState::Warning)
        } else {
            (raw_text.to_owned(), E2eeBadgeState::None)
        };

        let id =
            self.allocate_server_msg_id(json_u64(obj.get("id").or_else(|| obj.get("message_id"))));
        let raw_sent_at = obj.get("sent_at").and_then(Value::as_i64).unwrap_or(0);
        let sent_at_ms = normalize_unix_ms(raw_sent_at).unwrap_or_else(current_unix_ms);
        let explicit_ts = obj
            .get("timestamp")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        let timestamp = explicit_ts
            .map(str::to_owned)
            .unwrap_or_else(|| format_unix_ms_timestamp(sent_at_ms));
        let reply_to_id = json_u64(obj.get("reply_to_id"));

        let peer_uid = if is_self {
            obj.get("to_unique_id")
                .and_then(Value::as_str)
                .unwrap_or(author_uid)
        } else {
            author_uid
        };
        let dm_id_opt = is_dm.then(|| {
            obj.get("dm_id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(if !peer_uid.is_empty() {
                    peer_uid
                } else {
                    author_name
                })
                .to_owned()
        });
        let msg_scope = match &dm_id_opt {
            Some(dm_id) => ChatScope::Dm(dm_id.clone()),
            None => ChatScope::Channel(channel_id),
        };

        let reply_to = if reply_to_id > 0 {
            let parent = self
                .scoped_messages
                .get(&(tab_id.clone(), msg_scope.clone()))
                .and_then(|msgs| msgs.iter().find(|m| m.id == reply_to_id))
                .or_else(|| {
                    self.ui_state.servers[target_idx]
                        .messages
                        .iter()
                        .find(|m| m.id == reply_to_id)
                });
            let (parent_author, parent_excerpt) = match parent {
                Some(p) => (
                    p.author_name.clone(),
                    sanitize_display_text(&p.text).chars().take(80).collect(),
                ),
                None => ("Message".to_owned(), format!("Reply to #{reply_to_id}")),
            };
            Some(ReplyPreview {
                message_id: reply_to_id,
                author_name: parent_author,
                excerpt: parent_excerpt,
            })
        } else {
            None
        };

        let poll = if is_dm {
            None
        } else {
            poll_from_text(id, &text)
        };
        // The card replaces the raw definition, also in previews.
        let text = poll.as_ref().map_or(text, |p| p.question.clone());
        let (clean_text, attachments) = if poll.is_some() {
            (String::new(), Vec::new())
        } else {
            extract_file_attachments(&text)
        };
        let has_poll = poll.is_some();
        let item = ChatMessageItem {
            id,
            author_uid: author_uid.to_owned(),
            author_name: sanitize_display_text(author_name),
            author_initials: initials_of(author_name),
            timestamp: timestamp.clone(),
            sent_at_ms,
            text: clean_text.clone(),
            is_self,
            e2ee_state,
            reply_to,
            attachments,
            poll,
            read_only: is_dm,
            version: obj.get("version").and_then(Value::as_u64).unwrap_or(1),
            ..Default::default()
        };

        let already_seen = self
            .scoped_messages
            .get(&(tab_id.clone(), msg_scope.clone()))
            .is_some_and(|msgs| msgs.iter().any(|m| m.id == item.id));

        let is_active_tab = target_idx == self.ui_state.active_server_idx;
        let view_matches = {
            let srv = &mut self.ui_state.servers[target_idx];
            let matches = current_view_scope(srv).as_ref() == Some(&msg_scope);
            if matches && !srv.messages.iter().any(|m| m.id == item.id) {
                srv.messages.push(item.clone());
                if reply_to_id > 0 {
                    recompute_thread_counts(&mut srv.messages);
                }
            }
            matches && is_active_tab
        };

        if is_self && let Some(id) = obj.get("client_msg_id").and_then(Value::as_str) {
            self.text_arrived(id);
        }

        // Replayed / duplicate messages (e.g. tab-switch journal replay) must not
        // re-increment unread counters, show duplicate toasts, or replay sound cues.
        if already_seen {
            return;
        }
        let scoped = self
            .scoped_messages
            .entry((tab_id.clone(), msg_scope))
            .or_default();
        scoped.push(item);
        if reply_to_id > 0 {
            recompute_thread_counts(scoped);
        }
        if has_poll {
            self.request_poll(&tab_id, id, "get", Vec::new());
        }

        if let Some(dm_id) = dm_id_opt {
            let srv = &mut self.ui_state.servers[target_idx];
            if let Some(dm) = srv.dm_conversations.iter_mut().find(|d| d.id == dm_id) {
                dm.last_preview = message_preview(&text);
                dm.last_timestamp = timestamp;
                if !is_self && !view_matches {
                    dm.unread_count = dm.unread_count.saturating_add(1);
                }
            } else {
                srv.dm_conversations.push(DmConversationItem {
                    id: dm_id.clone(),
                    peer_uid: peer_uid.to_owned(),
                    title: sanitize_display_text(author_name),
                    last_preview: message_preview(&text),
                    last_timestamp: timestamp,
                    unread_count: u32::from(!is_self && !view_matches),
                    e2ee_state,
                    ..Default::default()
                });
            }
            let client_msg_id = obj
                .get("client_msg_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            if is_self {
                self.track_own_dm(&tab_id, client_msg_id, id);
            } else {
                if !view_matches {
                    srv.unread_count = srv.unread_count.saturating_add(1);
                }
                let title = sanitize_display_text(author_name);
                let ts_label = srv
                    .dm_conversations
                    .iter()
                    .find(|d| d.id == dm_id)
                    .map(|d| d.last_timestamp.clone())
                    .unwrap_or_default();
                self.dm_received(&tab_id, author_uid, client_msg_id);
                if obj.get("offline").and_then(Value::as_bool) == Some(true) {
                    self.batch_offline_dm(&tab_id, &dm_id, &title);
                } else {
                    let preview = preview_line(&text);
                    self.notify_message(&tab_id, &dm_id, &title, &preview, &ts_label, author_uid);
                }
            }
        } else if !is_self {
            self.clear_typing(&tab_id, author_uid);
            let muted = self.is_channel_muted(&tab_id, channel_id);
            let mentioned = lists_user(&obj, "mentions", &self_uid)
                || lists_user(&obj, "role_mentions", &self_uid);
            let srv = &mut self.ui_state.servers[target_idx];
            let count_unread = channel_id != 0 && !view_matches && !muted;
            if count_unread {
                if let Some(ch) = srv.channels.iter_mut().find(|c| c.id == channel_id) {
                    ch.unread_count = ch.unread_count.saturating_add(1);
                    ch.mention_count = ch.mention_count.saturating_add(u32::from(mentioned));
                }
                srv.unread_count = srv.unread_count.saturating_add(1);
                srv.has_mention |= mentioned && !is_active_tab;
            }
            self.notify_channel_message(
                &tab_id, channel_id, id, &obj, &self_uid, author_uid, &text, e2ee_state,
            );
        }
        self.sync_unread_tray();
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn outcome_send_message_failed(
        &mut self,
        tab_id: String,
        send_seq: u64,
        conversation: ConversationKey,
        text: String,
        reply_to: Option<ReplyPreview>,
        error: String,
        in_outbox: bool,
    ) {
        if let Some(sent) = self.sent_texts.get_mut(&send_seq) {
            if sent.arrived {
                // Only the answer got lost.
                self.outcome_send_message_succeeded(tab_id, send_seq);
                return;
            }
            sent.failed = true;
        }
        let Some(srv) = self
            .ui_state
            .servers
            .iter_mut()
            .find(|s| s.tab_id == tab_id)
        else {
            return;
        };
        if self.latest_send_seq_by_tab.get(&tab_id) == Some(&send_seq) {
            srv.last_submitted_draft = None;
        }
        // Its "Retry" is there; a second one would send the text twice.
        if in_outbox {
            self.sent_texts.remove(&send_seq);
            let body = format!("{error} The message is in the outbox.");
            self.push_answer_toast("Message not confirmed", &body, ToastTone::Error);
            return;
        }
        srv.restore_failed_send(&conversation, text, reply_to, error.clone());
        self.push_answer_toast("Message not sent", &error, ToastTone::Error);
    }

    pub(super) fn outcome_send_message_succeeded(&mut self, tab_id: String, send_seq: u64) {
        self.sent_texts.remove(&send_seq);
        let Some(srv) = self
            .ui_state
            .servers
            .iter_mut()
            .find(|s| s.tab_id == tab_id)
        else {
            return;
        };
        if self.latest_send_seq_by_tab.get(&tab_id) == Some(&send_seq) {
            srv.send_error = None;
            srv.last_submitted_draft = None;
        }
    }

    pub(super) fn outcome_channel_history_loaded(
        &mut self,
        tab_id: String,
        channel_id: i64,
        before_id: i64,
        result: Result<ChatHistoryResponse, String>,
    ) {
        self.channel_history_in_flight
            .remove(&(tab_id.clone(), channel_id));
        if !self.ui_state.servers.iter().any(|s| s.tab_id == tab_id) {
            return;
        }
        match result {
            Ok(resp) => {
                self.channel_history_loaded
                    .insert((tab_id.clone(), channel_id));
                let scope = ChatScope::Channel(channel_id);
                let ids: Vec<i64> = resp.messages.iter().map(|m| m.id).collect();
                self.note_history_page(&tab_id, scope, before_id, &ids, CHANNEL_PAGE);
                self.merge_channel_history(&tab_id, channel_id, resp.messages);
                if before_id == 0 {
                    self.load_pins(&tab_id, channel_id);
                }
            }
            Err(err) => {
                if before_id > 0 {
                    let scope = ChatScope::Channel(channel_id);
                    self.set_older_messages(&tab_id, scope, OlderMessages::Failed);
                }
                tracing::warn!(
                    tab_id = %tab_id,
                    channel_id,
                    error = %err,
                    "loading channel chat history failed"
                );
            }
        }
    }

    pub(super) fn action_set_composer_scope(&mut self, scope: ComposerScope) {
        let mut fetch_target: Option<(String, i64)> = None;
        if let Some(srv) = self.ui_state.active_server_mut() {
            srv.composer_scope = scope;
            if !srv.tab_id.is_empty() {
                match scope {
                    ComposerScope::Server => {
                        fetch_target = Some((srv.tab_id.clone(), 0));
                    }
                    ComposerScope::Channel if srv.active_channel_id > 0 => {
                        fetch_target = Some((srv.tab_id.clone(), srv.active_channel_id));
                    }
                    _ => {}
                }
            }
        }
        self.refresh_active_server_messages();
        if let Some((tab_id, ch_id)) = fetch_target
            && self.app.connected()
        {
            self.ensure_channel_history_loaded(&tab_id, ch_id);
        }
    }

    pub(super) fn action_load_older_messages(&mut self) {
        let Some(srv) = self.ui_state.active_server().filter(|s| s.connected) else {
            return;
        };
        let Some(scope) = current_view_scope(srv) else {
            return;
        };
        let key = (srv.tab_id.clone(), scope);
        if !matches!(
            self.older_messages.get(&key),
            Some(OlderMessages::More | OlderMessages::Failed)
        ) {
            return;
        }
        let Some(before_id) = self
            .scoped_messages
            .get(&key)
            .and_then(|m| oldest_server_id(m))
        else {
            return;
        };
        let (tab_id, scope) = key;
        match &scope {
            ChatScope::Channel(id) => {
                if self
                    .channel_history_in_flight
                    .contains(&(tab_id.clone(), *id))
                {
                    return;
                }
                self.fetch_channel_history_for_tab(&tab_id, *id, before_id);
            }
            ChatScope::Dm(id) => self.fetch_conversation_history(&tab_id, id, before_id),
        }
        self.set_older_messages(&tab_id, scope, OlderMessages::Loading);
    }

    pub(super) fn set_older_messages(
        &mut self,
        tab_id: &str,
        scope: ChatScope,
        older: OlderMessages,
    ) {
        self.older_messages
            .insert((tab_id.to_owned(), scope), older);
        self.refresh_active_server_messages();
    }

    /// Notes what lies before a page that is about to be merged. The loaded
    /// messages stay without a gap, because paging goes on from the oldest one.
    pub(super) fn note_history_page(
        &mut self,
        tab_id: &str,
        scope: ChatScope,
        before_id: i64,
        ids: &[i64],
        page_size: usize,
    ) {
        let key = (tab_id.to_owned(), scope);
        let full = ids.len() >= page_size;
        let loaded = self.scoped_messages.entry(key.clone()).or_default();
        let known = |id: &i64| loaded.iter().any(|m| i64::try_from(m.id) == Ok(*id));
        let older = if before_id > 0 {
            // A page without news would be asked for again and again.
            full && !ids.iter().all(known)
        } else if full && !ids.iter().any(known) {
            // More than one page was missed: what was loaded is behind a gap.
            loaded.retain(|m| m.id >= LOCAL_RATCHET_MSG_ID_BASE);
            true
        } else {
            full && self.older_messages.get(&key) != Some(&OlderMessages::None)
        };
        let older = if older {
            OlderMessages::More
        } else {
            OlderMessages::None
        };
        self.older_messages.insert(key, older);
    }

    // Keep the draft and any attachments until this chat's new timer is known.
    fn timer_blocks_send(&mut self, tab: &str, peer: Option<&str>, text: &str) -> bool {
        let Some((pending_tab, pending_peer)) = &self.disappearing.sending_timer else {
            return false;
        };
        let Some(peer) = peer.filter(|_| pending_tab == tab) else {
            return false;
        };
        let Some(srv) = self.ui_state.servers.iter_mut().find(|s| s.tab_id == tab) else {
            return false;
        };
        let id = srv
            .dm_conversations
            .iter()
            .find(|d| d.id == peer || d.peer_uid == peer)
            .map_or(peer, |d| d.id.as_str());
        if id != pending_peer {
            return false;
        }
        let key = ConversationKey::for_send(0, Some(id), ComposerScope::Direct);
        let reply = srv.last_submitted_draft.take().and_then(|(_, r)| r);
        let error = "Wait for the timer change, then send again.";
        srv.restore_failed_send(&key, text.to_owned(), reply, error.to_owned());
        self.push_answer_toast("Disappearing messages", error, ToastTone::Warn);
        true
    }

    pub(super) fn action_send_message(
        &mut self,
        channel_id: i64,
        dm_id: Option<String>,
        scope: ComposerScope,
        text: String,
        reply_to_id: Option<u64>,
    ) {
        let tab_id = self
            .ui_state
            .active_server()
            .map(|s| s.tab_id.clone())
            .unwrap_or_default();
        if scope == ComposerScope::Direct
            && self.timer_blocks_send(&tab_id, dm_id.as_deref(), &text)
        {
            return;
        }
        let to = dm_id.clone();
        let Some(text) = self.send_files_first(channel_id, to, scope, text, reply_to_id) else {
            return;
        };
        let how = Delivery::AfterUndoTime;
        self.send_message_for_tab(tab_id, channel_id, dm_id, scope, text, reply_to_id, how);
    }

    pub(super) fn action_copy_message_text(&mut self, msg_id: u64) {
        if let Some(srv) = self.ui_state.active_server()
            && let Some(msg) = srv.messages.iter().find(|m| m.id == msg_id)
        {
            self.clipboard_last_copied = Some(msg.text.clone());
        }
    }

    pub(super) fn action_reply_to_message(&mut self, msg_id: u64) {
        if let Some(srv) = self.ui_state.active_server_mut()
            && let Some(msg) = srv.messages.iter().find(|m| m.id == msg_id).cloned()
        {
            if msg.unquotable {
                self.push_toast(
                    "Reply",
                    "Deleted, disappearing and hidden messages cannot be quoted.",
                    ToastTone::Warn,
                );
                return;
            }
            srv.sync_composer();
            srv.reply_to = Some(ReplyPreview {
                message_id: msg.id,
                author_name: msg.author_name,
                excerpt: msg.text.chars().take(120).collect(),
            });
        }
    }

    /// Tab, channel and server-side number of a message in the open channel.
    fn channel_message(&self, message_id: u64) -> Option<(String, i64, i64)> {
        let srv = self.ui_state.active_server()?;
        let ChatScope::Channel(channel_id) = current_view_scope(srv)? else {
            return None;
        };
        let id = i64::try_from(message_id).ok()?;
        Some((srv.tab_id.clone(), channel_id, id))
    }

    pub(super) fn action_toggle_reaction(&mut self, message_id: u64, emoji: String) {
        let Some((tab_id, _, id)) = self.channel_message(message_id) else {
            return;
        };
        let mark = Mark::Reaction(emoji.clone());
        self.switch_mark(&tab_id, message_id, &mark);
        let (app, report) = (Arc::clone(&self.app), self.reporter());
        self.spawn_task(async move {
            let result = app.chat_react_for_tab(&tab_id, id, &emoji).await;
            report
                .send(ChatOutcome::MarkAnswered {
                    tab_id,
                    message_id,
                    mark,
                    result,
                })
                .await;
        });
    }

    /// Shows the other state at once and returns it.
    fn switch_mark(&mut self, tab_id: &str, message_id: u64, mark: &Mark) -> bool {
        let mut was = false;
        self.mutate_tab_message(tab_id, ChatScope::is_channel, message_id, |msg| {
            was = mark.is_on(msg);
            mark.set(msg, !was);
        });
        let key = (tab_id.to_owned(), message_id, mark.clone());
        let entry = self.open_marks.entry(key).or_insert(OpenMark {
            confirmed: was,
            settle: false,
            open: 0,
        });
        entry.open += 1;
        !was
    }

    /// The event of a change comes before the answer to the request.
    fn confirm_mark(&mut self, tab_id: &str, message_id: u64, mark: Mark, on: bool) {
        let key = (tab_id.to_owned(), message_id, mark);
        if let Some(mark) = self.open_marks.get_mut(&key) {
            mark.confirmed = on;
            mark.settle = true;
        }
    }

    /// What the server did not take is not shown either. The answers may come in
    /// another order than the clicks: the last one settles what is shown.
    pub(super) fn outcome_mark_answered(
        &mut self,
        tab_id: String,
        message_id: u64,
        mark: Mark,
        result: Result<(), String>,
    ) {
        let title = match mark {
            Mark::Reaction(_) => "Reaction not saved",
            Mark::Pin => "Pin not saved",
        };
        let key = (tab_id, message_id, mark);
        let last = self.open_marks.get_mut(&key).is_some_and(|mark| {
            mark.open -= 1;
            mark.settle |= result.is_err();
            mark.open == 0
        });
        let done = last.then(|| self.open_marks.remove(&key)).flatten();
        if let Some(done) = done
            && done.settle
        {
            let (tab_id, _, mark) = &key;
            self.mutate_tab_message(tab_id, ChatScope::is_channel, message_id, |msg| {
                mark.set(msg, done.confirmed);
            });
        }
        if let Err(error) = result {
            self.push_toast(title, &sanitize_display_text(&error), ToastTone::Error);
        }
    }

    pub(super) fn action_open_thread(&mut self, msg_id: u64) {
        if let Some(srv) = self.ui_state.active_server_mut() {
            srv.active_thread_msg_id = Some(msg_id);
        }
        self.thread_pages = JUMP_PAGES;
        self.continue_thread(true);
    }

    /// Loads older pages until the first message of the open thread is there.
    /// The history has no gaps, so all replies are loaded by then.
    fn continue_thread(&mut self, retry: bool) {
        let Some(srv) = self.ui_state.active_server_mut() else {
            return;
        };
        let Some(open) = srv.active_thread_msg_id else {
            return;
        };
        let root = thread_root(&srv.messages, open).unwrap_or(open);
        srv.active_thread_msg_id = Some(root);
        let more = match srv.older_messages {
            OlderMessages::More => self.thread_pages > 0,
            OlderMessages::Failed => retry,
            _ => false,
        };
        if more && !srv.messages.iter().any(|m| m.id == root) {
            self.thread_pages = self.thread_pages.saturating_sub(1);
            self.action_load_older_messages();
        }
    }

    pub(super) fn action_toggle_pin_message(&mut self, message_id: u64) {
        let Some((tab_id, channel_id, id)) = self.channel_message(message_id) else {
            return;
        };
        let pinned = self.switch_mark(&tab_id, message_id, &Mark::Pin);
        let (app, report) = (Arc::clone(&self.app), self.reporter());
        self.spawn_task(async move {
            let result = app
                .chat_pin_message_for_tab(&tab_id, channel_id, id, pinned)
                .await;
            report
                .send(ChatOutcome::MarkAnswered {
                    tab_id,
                    message_id,
                    mark: Mark::Pin,
                    result,
                })
                .await;
        });
    }

    /// Peer and ratchet ID of an own direct message; `None` for messages whose
    /// protocol knows no edit or delete.
    pub(super) fn direct_message_target(
        &self,
        tab_id: &str,
        msg_id: u64,
    ) -> Option<(String, String)> {
        let logical_id = self
            .chat_tools
            .logical_ids
            .get(&(tab_id.to_owned(), msg_id))?;
        self.scoped_messages
            .iter()
            .find_map(|((tab, scope), msgs)| {
                let ChatScope::Dm(peer) = scope else {
                    return None;
                };
                (tab == tab_id && msgs.iter().any(|m| m.id == msg_id))
                    .then(|| (peer.clone(), logical_id.clone()))
            })
    }

    /// Sends an encrypted edit or delete of an own direct message.
    pub(super) fn change_direct_message(
        &mut self,
        tab_id: String,
        msg_id: u64,
        edit: Option<(ConversationKey, String)>,
    ) {
        let title = if edit.is_some() {
            "Edit message"
        } else {
            "Delete message"
        };
        let (Some((peer, logical_id)), Some(hooks), Some(cm)) = (
            self.direct_message_target(&tab_id, msg_id),
            self.e2ee_hooks.clone(),
            self.cm_for_tab(&tab_id, Some(&tab_id)),
        ) else {
            let text = "This message can no longer be changed.";
            self.push_toast(title, text, ToastTone::Warn);
            return;
        };
        let report = self.reporter();
        self.spawn_task(async move {
            let text = edit.as_ref().map(|(_, text)| text.clone());
            let result = tokio::task::spawn_blocking(move || {
                let action = if text.is_some() { "edit" } else { "delete" };
                hooks.ensure_ratchet_manager(&cm)?.change_ratchet_direct(
                    &peer,
                    &logical_id,
                    action,
                    &text.unwrap_or_default(),
                )
            })
            .await
            .unwrap_or_else(|e| Err(e.to_string()));
            report
                .send(ChatOutcome::Changed {
                    tab_id,
                    edit: edit.map(|(conversation, text)| (conversation, msg_id, text)),
                    title,
                    result,
                })
                .await;
        });
    }

    pub(super) fn action_edit_message(&mut self, message_id: u64, new_text: String) {
        let Some(srv) = self.ui_state.active_server() else {
            return;
        };
        let tab_id = srv.tab_id.clone();
        let conversation = srv.visible_conversation();
        let shown = srv.messages.iter().find(|m| m.id == message_id);
        // 0 would replace whatever the server has.
        let version = shown.map_or(1, |m| m.version.max(1));
        let channel_id = match &conversation {
            ConversationKey::Channel(id) => *id,
            ConversationKey::Server => 0,
            ConversationKey::Direct(_) => {
                self.change_direct_message(tab_id, message_id, Some((conversation, new_text)));
                return;
            }
            ConversationKey::Nowhere => return,
        };
        let Ok(id) = i64::try_from(message_id) else {
            return;
        };
        let (app, report) = (Arc::clone(&self.app), self.reporter());
        self.spawn_task(async move {
            let result = app
                .chat_edit_message_for_tab(&tab_id, channel_id, id, &new_text, version)
                .await
                .map(|_| ());
            report
                .send(ChatOutcome::Changed {
                    tab_id,
                    edit: Some((conversation, message_id, new_text)),
                    title: "Edit message",
                    result,
                })
                .await;
        });
    }

    pub(super) fn action_delete_message(&mut self, msg_id: u64) {
        let Some(srv) = self.ui_state.active_server() else {
            return;
        };
        let tab_id = srv.tab_id.clone();
        let direct = matches!(srv.visible_conversation(), ConversationKey::Direct(_));
        let action = if direct {
            PendingConfirmAction::DeleteDirectMessage {
                tab_id: tab_id.clone(),
                msg_id,
            }
        } else {
            let Ok(msg_id) = i64::try_from(msg_id) else {
                return;
            };
            PendingConfirmAction::DeleteMessage {
                tab_id: tab_id.clone(),
                msg_id,
            }
        };
        let other = srv.messages.iter().find(|m| m.id == msg_id && !m.is_self);
        let other = other.map(|m| m.author_name.clone());
        let id = format!("delete-msg-{msg_id}");
        self.pending_confirm = Some((id.clone(), action));
        if other.is_none() && self.app.get_settings().skip_own_delete_confirm {
            self.action_confirm_dialog_result(id, true);
            return;
        }
        let body = match &other {
            Some(name) => format!(
                "This removes the message of {} for everyone. This cannot be undone.",
                sanitize_display_text(name)
            ),
            None if direct => {
                "This removes the message on every device of both of you. This cannot be undone."
                    .to_owned()
            }
            None => "This removes the message for everyone. This cannot be undone.".to_owned(),
        };
        self.ui_state.dialog = DialogState::Confirm(ConfirmDialogState {
            id,
            title: "Delete message?".to_owned(),
            body,
            confirm_label: "Delete".to_owned(),
            danger: true,
            // Deleting what somebody else wrote always asks.
            dont_ask_again: other.is_none().then_some(false),
        });
    }

    pub(super) fn action_open_link_url(&mut self, raw_url: String) {
        match external_url(&raw_url) {
            Some(validated) => {
                if let Err(err) = self.host.open_external_url(&validated) {
                    self.push_toast("Open link failed", &err, ToastTone::Error);
                }
            }
            None => {
                self.push_toast(
                    "Blocked unsafe URL",
                    "Only http:// and https:// URLs may be opened externally.",
                    ToastTone::Warn,
                );
            }
        }
    }

    pub(super) fn allocate_server_msg_id(&self, wire_id: u64) -> u64 {
        if wire_id > 0 && wire_id < LOCAL_RATCHET_MSG_ID_BASE {
            return wire_id;
        }
        loop {
            let raw = self.next_msg_id.fetch_add(1, Ordering::Relaxed);
            let masked = raw & (LOCAL_RATCHET_MSG_ID_BASE - 1);
            if masked > 0 {
                return masked;
            }
        }
    }

    /// Resolves the wire scope, target, and message store of a composer send, or
    /// the toast title and reason why it must not be sent.
    fn resolve_send_target(
        &self,
        target_idx: usize,
        channel_id: i64,
        dm_id: Option<&str>,
        scope: ComposerScope,
    ) -> Result<(&'static str, String, ChatScope), (&'static str, &'static str)> {
        let srv = &self.ui_state.servers[target_idx];
        match scope {
            ComposerScope::Server => Ok(("global", String::new(), ChatScope::Channel(0))),
            ComposerScope::Channel => {
                let ch = if channel_id > 0 {
                    channel_id
                } else {
                    srv.active_channel_id
                };
                if ch <= 0 {
                    return Err(("Channel required", "Select a channel first."));
                }
                Ok(("channel", ch.to_string(), ChatScope::Channel(ch)))
            }
            ComposerScope::Direct => {
                // Privacy guard: never silently fall back to the last opened DM
                // when no explicit recipient was passed by the caller.
                let Some(dm_id) = dm_id.map(str::trim).filter(|id| !id.is_empty()) else {
                    return Err((
                        "Direct message recipient required",
                        "Select a direct-message recipient first.",
                    ));
                };
                let conv = srv
                    .dm_conversations
                    .iter()
                    .find(|d| d.id == dm_id || (!d.peer_uid.is_empty() && d.peer_uid == dm_id));
                let msg_scope =
                    ChatScope::Dm(conv.map_or_else(|| dm_id.to_owned(), |c| c.id.clone()));
                Ok(match conv {
                    Some(c) if c.is_group => ("group", c.id.clone(), msg_scope),
                    Some(c) if !c.peer_uid.is_empty() => ("direct", c.peer_uid.clone(), msg_scope),
                    _ => ("direct", dm_id.to_owned(), msg_scope),
                })
            }
        }
    }

    /// The message a reply may quote. The store keeps the words of blocked
    /// people, and they may be blocked after the reply was started.
    pub(super) fn quotable_message(
        &self,
        tab_id: &str,
        scope: ChatScope,
        id: u64,
    ) -> Option<&ChatMessageItem> {
        self.scoped_messages
            .get(&(tab_id.to_owned(), scope))?
            .iter()
            .find(|m| m.id == id && !m.unquotable && !self.app.is_blocked(&m.author_uid))
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn send_message_for_tab(
        &mut self,
        tab_id: String,
        channel_id: i64,
        dm_id: Option<String>,
        scope: ComposerScope,
        text: String,
        reply_to_id: Option<u64>,
        delivery: Delivery,
    ) {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return;
        }
        // Notification replies and text after attachments also arrive here.
        if scope == ComposerScope::Direct
            && self.timer_blocks_send(&tab_id, dm_id.as_deref(), &text)
        {
            return;
        }
        // Never fall back to another server: the text was written for this tab.
        let Some(target_idx) = self
            .ui_state
            .servers
            .iter()
            .position(|s| !tab_id.is_empty() && s.tab_id == tab_id)
        else {
            self.push_answer_toast(
                "Message not sent",
                "The server tab for this message is no longer open.",
                ToastTone::Error,
            );
            return;
        };
        let conversation = {
            let known_id = dm_id.as_deref().and_then(|id| {
                self.ui_state.servers[target_idx]
                    .dm_conversations
                    .iter()
                    .find(|d| d.id == id || (!d.peer_uid.is_empty() && d.peer_uid == id))
                    .map(|d| d.id.clone())
            });
            ConversationKey::for_send(channel_id, known_id.as_deref().or(dm_id.as_deref()), scope)
        };
        if scope == ComposerScope::Direct && !self.dm_e2ee_supported {
            let err = "E2EE direct-message encryption hooks are not configured in this headless host build.";
            self.ui_state.servers[target_idx].restore_failed_send(
                &conversation,
                text,
                None,
                err.to_owned(),
            );
            self.push_toast("Direct messages unavailable", err, ToastTone::Error);
            return;
        }
        let (wire_scope, target, msg_scope) =
            match self.resolve_send_target(target_idx, channel_id, dm_id.as_deref(), scope) {
                Ok(resolved) => resolved,
                Err((title, err)) => {
                    let srv = &mut self.ui_state.servers[target_idx];
                    let reply = srv.last_submitted_draft.take().and_then(|(_, r)| r);
                    srv.restore_failed_send(&conversation, text, reply, err.to_owned());
                    self.push_toast(title, err, ToastTone::Warn);
                    return;
                }
            };
        let is_group_conversation = wire_scope == "group";

        let srv = &mut self.ui_state.servers[target_idx];
        let scope_changed =
            scope == ComposerScope::Server && srv.composer_scope != ComposerScope::Server;
        if scope_changed {
            srv.composer_scope = ComposerScope::Server;
        }
        // The parent must belong to the conversation the message goes to, so a
        // stale reply can never carry text of another chat along.
        let draft_reply = srv.last_submitted_draft.take().and_then(|(_, r)| r);
        let reply_preview = reply_to_id.and_then(|rid| {
            self.quotable_message(&tab_id, msg_scope, rid)
                .map(|m| ReplyPreview {
                    message_id: m.id,
                    author_name: m.author_name.clone(),
                    excerpt: m.text.chars().take(120).collect(),
                })
                .or_else(|| {
                    draft_reply.filter(|r| r.message_id == rid && scope != ComposerScope::Direct)
                })
        });
        if scope_changed && target_idx == self.ui_state.active_server_idx {
            self.refresh_active_server_messages();
        }

        let send_seq = self.next_send_seq.fetch_add(1, Ordering::Relaxed);
        self.latest_send_seq_by_tab.insert(tab_id.clone(), send_seq);

        // Neither ratchet nor group messages have a reply field on the wire, so
        // the reference travels as a quote inside the encrypted text.
        let (body, reply_i64) = match (&reply_preview, scope) {
            (Some(reply), ComposerScope::Direct) => (quote_reply(reply, &text), 0),
            _ => (
                text.clone(),
                reply_to_id.and_then(|v| i64::try_from(v).ok()).unwrap_or(0),
            ),
        };
        let operation_id = self.sent_text(send_seq, &tab_id, &conversation, &body, reply_i64);
        let to_outbox = match delivery {
            Delivery::Now => false,
            Delivery::AfterUndoTime => {
                self.ui_state.servers[target_idx].connected
                    && self.app.get_settings().chat_undo_seconds > 0
            }
            Delivery::WhenOnline => true,
        };
        let (wake, report) = (self.outbox.wake(), self.reporter());
        let app = Arc::clone(&self.app);
        let tx = self.event_tx.clone();
        let draft = text.clone();
        let tab_for_task = tab_id.clone();
        let reply_for_task = reply_preview.clone();
        let conversation_for_task = conversation.clone();
        // Reserve the staging order on the UI thread, before Tokio can reorder tasks.
        let (done, next) = tokio::sync::oneshot::channel();
        let previous = self.outbox.previous_stage.replace(next);
        if !self.spawn_task(async move {
            if let Some(previous) = previous {
                let _ = previous.await;
            }
            // Only text waits behind earlier messages. Attachments are already uploaded.
            let staged = delivery != Delivery::Now
                && !is_group_conversation
                && (to_outbox || app.outbox_waits_for(&tab_for_task, wire_scope, &target));
            let res = if staged {
                let request = ChatOutboxRequest {
                    action: "stage".to_owned(),
                    id: operation_id.clone(),
                    scope: wire_scope.to_owned(),
                    target,
                    text: body,
                    reply_to_id: reply_i64,
                    queue_offline: delivery == Delivery::WhenOnline,
                    ..Default::default()
                };
                let staged = app.chat_outbox_for_tab(&tab_for_task, request).await;
                drop(done);
                let result = match staged {
                    Ok(outbox) => {
                        // At once, as the time to undo is short.
                        let (tab_id, listed) = (tab_for_task.clone(), Ok(outbox.entries));
                        let left = None;
                        report
                            .send(ChatOutcome::Outbox {
                                tab_id,
                                listed,
                                left,
                            })
                            .await;
                        Ok(())
                    }
                    Err(error) => Err(error),
                };
                wake.notify_one();
                result
            } else if is_group_conversation {
                drop(done);
                app.send_conversation_for_tab(&tab_for_task, &target, &body, &operation_id)
                    .await
                    .map(|_| ())
            } else {
                drop(done);
                app.send_chat_operation_for_tab(
                    &tab_for_task,
                    wire_scope,
                    &target,
                    &body,
                    reply_i64,
                    &operation_id,
                )
                .await
            };
            match res {
                Ok(()) => {
                    let _ = tx
                        .send(BridgeEvent::AsyncOutcome(
                            BridgeAsyncOutcome::SendMessageSucceeded {
                                tab_id: tab_for_task,
                                send_seq,
                            },
                        ))
                        .await;
                }
                Err(error) => {
                    let request = ChatOutboxRequest {
                        action: "list".to_owned(),
                        ..Default::default()
                    };
                    let kept = app.chat_outbox_for_tab(&tab_for_task, request).await;
                    let in_outbox =
                        kept.is_ok_and(|kept| kept.entries.iter().any(|e| e.id == operation_id));
                    wake.notify_one();
                    let _ = tx
                        .send(BridgeEvent::AsyncOutcome(
                            BridgeAsyncOutcome::SendMessageFailed {
                                tab_id: tab_for_task,
                                send_seq,
                                in_outbox,
                                conversation: conversation_for_task,
                                text: draft,
                                reply_to: reply_for_task,
                                error,
                            },
                        ))
                        .await;
                }
            }
        }) {
            let err = "Cannot send message: async runtime is unavailable.".to_owned();
            if let Some(srv) = self
                .ui_state
                .servers
                .iter_mut()
                .find(|s| s.tab_id == tab_id)
            {
                srv.restore_failed_send(&conversation, text, reply_preview, err.clone());
            }
            self.push_answer_toast("Message not sent", &err, ToastTone::Error);
        }
    }

    /// The server has this text; the next one is a new message, even the same.
    pub(super) fn text_arrived(&mut self, operation_id: &str) {
        self.sent_texts.retain(|_, s| {
            let this = s.operation_id == operation_id;
            s.arrived |= this;
            !(this && s.failed)
        });
    }

    /// Notes a text that is about to be sent and returns its number: the old one
    /// when the same text failed before, as the server may have got it.
    fn sent_text(
        &mut self,
        send_seq: u64,
        tab_id: &str,
        conversation: &ConversationKey,
        body: &str,
        reply_to_id: i64,
    ) -> String {
        let mut operation_id = new_client_msg_id();
        self.sent_texts.retain(|_, s| {
            let old = s.failed && s.tab_id == tab_id && s.conversation == *conversation;
            if old && s.body == body && s.reply_to_id == reply_to_id {
                operation_id.clone_from(&s.operation_id);
            }
            !old
        });
        let sent = SentText {
            tab_id: tab_id.to_owned(),
            conversation: conversation.clone(),
            body: body.to_owned(),
            reply_to_id,
            operation_id: operation_id.clone(),
            failed: false,
            arrived: false,
        };
        self.sent_texts.insert(send_seq, sent);
        operation_id
    }

    pub(super) fn refresh_active_server_messages(&mut self) {
        let Some((tab_id, scope)) = self
            .ui_state
            .active_server()
            .and_then(|srv| current_view_scope(srv).map(|sc| (srv.tab_id.clone(), sc)))
        else {
            if let Some(srv) = self.ui_state.active_server_mut() {
                srv.messages.clear();
            }
            return;
        };
        let key = (tab_id, scope);
        let older = self.older_messages.get(&key).copied();
        let cached = self.scoped_messages.get(&key).cloned().unwrap_or_default();
        if let Some(srv) = self.ui_state.active_server_mut() {
            srv.messages = cached;
            // The log on this device is all there is of a 1:1 conversation.
            let local =
                matches!(key.1, ChatScope::Dm(_)) && srv.active_dm().is_some_and(|dm| !dm.is_group);
            srv.older_messages = if local {
                OlderMessages::None
            } else {
                older.unwrap_or_default()
            };
        }
        self.mark_saved_messages();
        self.continue_jump();
        self.continue_thread(false);
    }

    fn channel_message_is_encrypted(&self, tab_id: &str, msg_id: u64) -> bool {
        self.scoped_messages.iter().any(|((tid, scope), msgs)| {
            tid == tab_id
                && scope.is_channel()
                && msgs
                    .iter()
                    .any(|m| m.id == msg_id && m.e2ee_state == E2eeBadgeState::Encrypted)
        })
    }

    /// Changes a message in the conversations `in_scope` accepts: channels,
    /// private chats and groups each have a message with the same number.
    pub(super) fn mutate_tab_message(
        &mut self,
        tab_id: &str,
        in_scope: impl Fn(&ChatScope) -> bool,
        msg_id: u64,
        mut f: impl FnMut(&mut ChatMessageItem),
    ) {
        if let Some(srv) = self
            .ui_state
            .servers
            .iter_mut()
            .find(|s| s.tab_id == tab_id && current_view_scope(s).is_some_and(|c| in_scope(&c)))
            && let Some(m) = srv.messages.iter_mut().find(|m| m.id == msg_id)
        {
            f(m);
        }
        for ((tid, scope), msgs) in &mut self.scoped_messages {
            if tid == tab_id
                && in_scope(scope)
                && let Some(m) = msgs.iter_mut().find(|m| m.id == msg_id)
            {
                f(m);
            }
        }
    }

    fn delete_channel_message(&mut self, tab_id: &str, msg_id: u64) {
        self.forget_notification(tab_id, msg_id, false);
        if let Some(srv) =
            self.ui_state.servers.iter_mut().find(|s| {
                s.tab_id == tab_id && current_view_scope(s).is_some_and(|c| c.is_channel())
            })
        {
            srv.messages.retain(|m| m.id != msg_id);
        }
        for ((tid, scope), msgs) in &mut self.scoped_messages {
            if tid == tab_id && scope.is_channel() {
                msgs.retain(|m| m.id != msg_id);
            }
        }
    }

    pub(super) fn ensure_channel_history_loaded(&mut self, tab_id: &str, channel_id: i64) {
        self.load_message_rights(tab_id, channel_id);
        let key = (tab_id.to_owned(), channel_id);
        if self.channel_history_loaded.contains(&key)
            || self.channel_history_in_flight.contains(&key)
        {
            self.follow_channel(tab_id, channel_id);
            return;
        }
        self.fetch_channel_history_for_tab(tab_id, channel_id, 0);
    }

    fn fetch_channel_history_for_tab(&mut self, tab_id: &str, channel_id: i64, before_id: i64) {
        let key = (tab_id.to_owned(), channel_id);
        if !self.channel_history_in_flight.insert(key.clone()) {
            return;
        }
        let follow = self.wants_subscription(tab_id, channel_id);
        let app = Arc::clone(&self.app);
        let tx = self.event_tx.clone();
        let repaint = Arc::clone(&self.repaint_ctx);
        let tid = tab_id.to_owned();
        if !self.spawn_task(async move {
            if follow {
                // First, because the answer brings the key of the channel.
                subscribe(&app, &tid, channel_id).await;
            }
            let result = app
                .chat_history_for_tab(&tid, channel_id, before_id, CHANNEL_PAGE as i64)
                .await;
            let _ = tx
                .send(BridgeEvent::AsyncOutcome(
                    BridgeAsyncOutcome::ChannelHistoryLoaded {
                        tab_id: tid,
                        channel_id,
                        before_id,
                        result,
                    },
                ))
                .await;
            wake_repaint(&repaint);
        }) {
            self.channel_history_in_flight.remove(&key);
        }
    }

    fn merge_channel_history(
        &mut self,
        tab_id: &str,
        channel_id: i64,
        entries: Vec<ChatHistoryEntry>,
    ) {
        let (_, self_uid) = self.self_ids_for_tab(tab_id, Some(tab_id));
        let scope = ChatScope::Channel(channel_id);
        let scoped = self
            .scoped_messages
            .entry((tab_id.to_owned(), scope.clone()))
            .or_default();
        let pins = self.pins.get(&(tab_id.to_owned(), channel_id));
        let mut polls = Vec::new();
        for entry in entries {
            let msg_id = u64::try_from(entry.id).unwrap_or(0);
            if msg_id == 0 {
                continue;
            }
            // What was changed while this client was away replaces the old text.
            let known = scoped.iter().position(|m| m.id == msg_id);
            if known.is_some_and(|i| {
                let m = &scoped[i];
                m.version >= entry.version && (m.read_only || !entry.deleted)
            }) {
                continue;
            }
            let known = known.map(|i| scoped.remove(i)).unwrap_or_default();
            let sent_at_ms = normalize_unix_ms(entry.sent_at).unwrap_or(0);
            let timestamp = if sent_at_ms > 0 {
                format_unix_ms_timestamp(sent_at_ms)
            } else {
                String::new()
            };
            let raw_body = if entry.deleted {
                "[Message deleted]".to_owned()
            } else {
                entry.body
            };
            let poll = poll_from_text(msg_id, &raw_body);
            let (clean_text, attachments) = if poll.is_some() {
                polls.push(msg_id);
                (String::new(), Vec::new())
            } else {
                extract_file_attachments(&raw_body)
            };
            let author_name = if !entry.from_nickname.is_empty() {
                sanitize_display_text(&entry.from_nickname)
            } else {
                shorten_uid(&entry.from_unique_id)
            };
            let e2ee_state = if entry.deleted {
                E2eeBadgeState::None
            } else if entry.enc_verified {
                E2eeBadgeState::Encrypted
            } else {
                E2eeBadgeState::Warning
            };
            let reactions: Vec<ReactionChip> = entry
                .reactions
                .into_iter()
                .filter(|(_, count)| *count > 0)
                .map(|(emoji, count)| ReactionChip {
                    emoji,
                    count: u32::try_from(count).unwrap_or(u32::MAX),
                    reacted_by_self: false,
                })
                .collect();
            let reply_to = (entry.reply_to_id > 0).then(|| ReplyPreview {
                message_id: u64::try_from(entry.reply_to_id).unwrap_or(0),
                author_name: "Message".to_owned(),
                excerpt: format!("Reply to #{}", entry.reply_to_id),
            });
            scoped.push(ChatMessageItem {
                id: msg_id,
                author_uid: entry.from_unique_id.clone(),
                author_name: author_name.clone(),
                author_initials: initials_of(&author_name),
                timestamp,
                sent_at_ms,
                text: clean_text,
                edited: entry.edited_at > 0,
                is_self: !self_uid.is_empty() && entry.from_unique_id == self_uid,
                e2ee_state,
                reply_to,
                reactions,
                attachments,
                poll,
                read_only: entry.deleted,
                version: entry.version,
                pinned: known.pinned || pins.is_some_and(|pins| pins.contains(&msg_id)),
                saved: known.saved,
                ..Default::default()
            });
        }
        scoped.sort_by_key(|m| (m.sent_at_ms, m.id));
        recompute_thread_counts(scoped);
        self.refresh_active_server_messages();
        for id in polls {
            self.request_poll(tab_id, id, "get", Vec::new());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bridge() -> ClientUiBridge {
        let host = Arc::new(crate::host::HeadlessWindowHost::default());
        let mut bridge = ClientUiBridge::new(crate::bridge::BridgeConfig::with_host(host));
        bridge.ui_state.servers = vec![ServerTabState {
            tab_id: "a".to_owned(),
            ..Default::default()
        }];
        bridge.ui_state.settings_draft.identity_uid = "me".to_owned();
        bridge
    }

    #[test]
    fn a_text_that_was_seen_is_neither_failed_nor_a_retry() {
        let mut bridge = bridge();
        let chat = ConversationKey::Channel(1);
        let (_, me) = bridge.self_ids_for_tab("a", None);
        let number = bridge.sent_text(1, "a", &chat, "Hello", 0);
        let echo = serde_json::json!({ "type": "chat", "data": {
            "id": 9, "channel_id": "1", "from": "Me", "from_unique_id": me,
            "text": "Hello", "client_msg_id": number,
        } });
        bridge.apply_app_event_for_tab(Some("a"), "event", &echo);
        // Only the answer to the request got lost.
        let text = "Hello".to_owned();
        let error = "timeout".to_owned();
        let tab = "a".to_owned();
        bridge.outcome_send_message_failed(tab, 1, chat.clone(), text, None, error, false);
        let toasts = &bridge.ui_state.toasts;
        assert!(
            toasts.iter().all(|t| t.title != "Message not sent"),
            "{toasts:?}"
        );
        assert_ne!(bridge.sent_text(2, "a", &chat, "Hello", 0), number);
    }

    #[test]
    fn a_pin_ends_as_the_server_has_it_whatever_the_order_of_the_answers() {
        let orders = [
            [0, 1, 2],
            [0, 2, 1],
            [1, 0, 2],
            [1, 2, 0],
            [2, 0, 1],
            [2, 1, 0],
        ];
        for refused in 0..8_u8 {
            for order in orders {
                let mut bridge = bridge();
                bridge.ui_state.servers[0].active_channel_id = 1;
                bridge.ui_state.servers[0].messages = vec![ChatMessageItem {
                    id: 7,
                    ..Default::default()
                }];
                let is_refused = |click: u8| refused >> click & 1 == 1;
                let clicks = [0, 1, 2].map(|_| bridge.switch_mark("a", 7, &Mark::Pin));
                let mut server = false;
                for (click, on) in (0..).zip(clicks) {
                    if !is_refused(click) && server != on {
                        server = on;
                        bridge.confirm_mark("a", 7, Mark::Pin, on);
                    }
                }
                for click in order {
                    let answer = if is_refused(click) {
                        Err("no".to_owned())
                    } else {
                        Ok(())
                    };
                    bridge.outcome_mark_answered("a".to_owned(), 7, Mark::Pin, answer);
                }
                let shown = bridge.ui_state.servers[0].messages[0].pinned;
                assert_eq!(shown, server, "refused {refused:03b}, answers {order:?}");
            }
        }
    }

    #[test]
    fn a_deleted_channel_message_keeps_the_private_notification_with_its_number() {
        let mut bridge = bridge();
        let notice = |id, event: &str| noxa_ui::NotificationEntry {
            id,
            tab_id: "a".to_owned(),
            event: event.to_owned(),
            message_id: 7,
            ..Default::default()
        };
        bridge.ui_state.notifications = vec![notice(1, "dm"), notice(2, "channel_message")];
        bridge.delete_channel_message("a", 7);
        let left = bridge.ui_state.notifications.iter().map(|n| n.id);
        assert_eq!(left.collect::<Vec<_>>(), [1]);
    }

    #[tokio::test]
    async fn older_pages_follow_each_other_without_a_gap() {
        let host = Arc::new(crate::host::HeadlessWindowHost::default());
        let mut bridge = ClientUiBridge::new(crate::bridge::BridgeConfig::with_host(host));
        bridge.ui_state.servers = vec![ServerTabState {
            tab_id: "a".to_owned(),
            connected: true,
            active_channel_id: 1,
            center_mode: CenterViewMode::ChannelChat,
            ..Default::default()
        }];
        bridge.ui_state.active_server_idx = 0;
        let page = |bridge: &mut ClientUiBridge, before_id, ids: std::ops::Range<i64>| {
            let messages = ids.rev().map(|id| ChatHistoryEntry {
                id,
                sent_at: id,
                ..Default::default()
            });
            let page = ChatHistoryResponse {
                messages: messages.collect(),
                ..Default::default()
            };
            bridge.outcome_channel_history_loaded("a".to_owned(), 1, before_id, Ok(page));
            let srv = bridge.ui_state.active_server().unwrap();
            let ids: Vec<u64> = srv.messages.iter().map(|m| m.id).collect();
            (ids[0], ids.len(), srv.older_messages)
        };
        assert_eq!(
            page(&mut bridge, 0, 200..250),
            (200, 50, OlderMessages::More)
        );

        // The tab has no connection behind it, so the request fails.
        bridge.push_system_line("a", "Bob joined");
        bridge.dispatch_ui_action(noxa_ui::UiAction::LoadOlderMessages);
        let older = |b: &ClientUiBridge| b.ui_state.active_server().unwrap().older_messages;
        assert_eq!(older(&bridge), OlderMessages::Loading);
        for _ in 0..200 {
            bridge.drain_events();
            if older(&bridge) == OlderMessages::Failed {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(older(&bridge), OlderMessages::Failed);

        assert_eq!(
            page(&mut bridge, 200, 150..200),
            (150, 101, OlderMessages::More)
        );
        assert_eq!(
            page(&mut bridge, 150, 140..150),
            (140, 111, OlderMessages::None)
        );
        // The newest page again after a short disconnect: nothing is lost.
        assert_eq!(
            page(&mut bridge, 0, 210..260),
            (140, 121, OlderMessages::None)
        );
        // More than a page was missed: paging starts anew behind the gap.
        assert_eq!(
            page(&mut bridge, 0, 400..450),
            (400, 51, OlderMessages::More)
        );
        // A server that repeats a page does not start an endless loop.
        assert_eq!(
            page(&mut bridge, 400, 400..450),
            (400, 51, OlderMessages::None)
        );
    }

    #[tokio::test]
    async fn an_open_thread_loads_back_to_its_first_message() {
        let host = Arc::new(crate::host::HeadlessWindowHost::default());
        let mut bridge = ClientUiBridge::new(crate::bridge::BridgeConfig::with_host(host));
        let key = ("a".to_owned(), ChatScope::Channel(1));
        bridge.ui_state.servers = vec![ServerTabState {
            tab_id: "a".to_owned(),
            connected: true,
            active_channel_id: 1,
            center_mode: CenterViewMode::ChannelChat,
            ..Default::default()
        }];
        bridge.ui_state.active_server_idx = 0;
        bridge.ui_state.toasts.clear();
        let message = |id, parent| ChatMessageItem {
            id,
            reply_to: Some(ReplyPreview {
                message_id: parent,
                ..Default::default()
            }),
            ..Default::default()
        };
        let show = |bridge: &mut ClientUiBridge, messages, older| {
            // As when the page asked for before has arrived.
            bridge.channel_history_in_flight.clear();
            bridge.scoped_messages.insert(key.clone(), messages);
            bridge.older_messages.insert(key.clone(), older);
            bridge.refresh_active_server_messages();
            let srv = bridge.ui_state.active_server().unwrap();
            (srv.active_thread_msg_id, srv.older_messages)
        };
        show(&mut bridge, vec![message(9, 7)], OlderMessages::More);
        bridge.dispatch_ui_action(noxa_ui::UiAction::OpenThread(9));
        let srv = bridge.ui_state.active_server().unwrap();
        assert_eq!(srv.active_thread_msg_id, Some(7));
        assert_eq!(srv.older_messages, OlderMessages::Loading);
        assert!(bridge.ui_state.toasts.is_empty());

        // A failed page is only asked for again by the user.
        let failed = show(&mut bridge, vec![message(9, 7)], OlderMessages::Failed);
        assert_eq!(failed, (Some(7), OlderMessages::Failed));
        bridge.dispatch_ui_action(noxa_ui::UiAction::OpenThread(7));
        let srv = bridge.ui_state.active_server().unwrap();
        assert_eq!(srv.older_messages, OlderMessages::Loading);

        // The next page shows that the thread starts even earlier.
        let page = vec![message(7, 3), message(9, 7)];
        let next = show(&mut bridge, page, OlderMessages::More);
        assert_eq!(next, (Some(3), OlderMessages::Loading));
        let page = vec![message(3, 0), message(7, 3), message(9, 7)];
        let done = show(&mut bridge, page, OlderMessages::More);
        assert_eq!(done, (Some(3), OlderMessages::More));
    }

    #[test]
    fn quoted_reply_keeps_author_and_stays_on_one_line() {
        let reply = ReplyPreview {
            message_id: LOCAL_RATCHET_MSG_ID_BASE | 7,
            author_name: "Alice".to_owned(),
            excerpt: "first\nsecond".to_owned(),
        };
        assert_eq!(quote_reply(&reply, "yes"), "> Alice: first second\n\nyes");
        let long = ReplyPreview {
            excerpt: "ä".repeat(QUOTE_CHARS + 1),
            ..reply
        };
        let quoted = format!("> Alice: {}…\n\nyes", "ä".repeat(QUOTE_CHARS));
        assert_eq!(quote_reply(&long, "yes"), quoted);
    }

    #[test]
    fn a_bundle_with_only_refused_keys_is_read() {
        let raw: super::RawBundle =
            serde_json::from_str(r#"{"channel_id":3,"keys":null,"refused":[2]}"#).unwrap();
        assert!(raw.keys.is_none());
        assert_eq!(raw.refused, [2]);
    }
}
