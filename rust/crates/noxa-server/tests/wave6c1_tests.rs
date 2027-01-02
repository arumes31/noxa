//! Comprehensive unit & integration tests for Phase 6 Wave 6C-1
//! (Channels, Invites, Access Preview, Chat, Chat Keys/Migrate/ChatX,
//! Filters, Mentions, Ack, Conversations, Activity, Call Summary, Files,
//! Discussions, Polls, Webhooks + SSRF Guard, Rules, Moderation).

use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD as BASE64_STANDARD, URL_SAFE_NO_PAD};
use noxa_auth::{ArgonParams, Ban, User, hash_password_with_params};
use noxa_authorization::{
    Capability, ChannelChangeKind, ChannelPolicy, ChannelTreeChange, OverrideEffect, Role,
    RoleChange, RoleChangeKind, RoleMember, RoleOverride, RolePolicy,
};
use noxa_broadcast::{Broadcaster, Observers};
use noxa_channels::{DeleteResult, DeletedMember};
use noxa_chatcrypto::load_kek_ring;
use noxa_config::Config;
use noxa_netproto::{
    AssetMutationSaved, BAN_SAVED, BAN_UNCONFIRMED, CAPABILITY_CONVERSATION_ACTIVITY, CHAT_QUEUED,
    CHAT_RELAYED, CHAT_STORED, CallParticipant, CallSession, ChannelAccessPreview,
    ChannelInviteRequest, ChannelInviteResult, ChannelJoined, ChatAccepted, ChatDelete,
    ChatDelivered, ChatEdit, ChatFilterGet, ChatFilterResponse, ChatFilterSet, ChatHistory,
    ChatHistoryEntry, ChatHistoryResponse, ChatKeyBundle, ChatKeyRequest, ChatMutationSaved,
    ChatPin, ChatPins, ChatPinsResponse, ChatReact, ChatRead, ChatSend, ClientMoved, ClientRemoved,
    Conversation, ConversationMember, ConversationMessage, ConversationRequest, ConversationResult,
    DiscussionRequest, DiscussionResult, DiscussionThread, EmojiData, EmojiDelete, EmojiGet,
    EmojiList, EmojiListResponse, EmojiRename, EmojiUpload, Error as WireError, Frame, JoinChannel,
    KickClient, MSG_ASSET_MUTATION_SAVED, MSG_CHANNEL_ACCESS_IMPACT, MSG_CHANNEL_ACCESS_PREVIEW,
    MSG_CHANNEL_INVITE_REQUEST, MSG_CHANNEL_INVITE_RESULT, MSG_CHANNEL_JOINED, MSG_CHAT_ACCEPTED,
    MSG_CHAT_DELETE, MSG_CHAT_DELIVERED, MSG_CHAT_EDIT, MSG_CHAT_FILTER_SET, MSG_CHAT_HISTORY,
    MSG_CHAT_KEY_REQUEST, MSG_CHAT_MUTATION_SAVED, MSG_CHAT_PIN, MSG_CHAT_PINS, MSG_CHAT_REACT,
    MSG_CHAT_READ, MSG_CHAT_SEND, MSG_CLIENT_MOVED, MSG_CLIENT_REMOVED, MSG_CONVERSATION_REQUEST,
    MSG_DISCUSSION_REQUEST, MSG_EMOJI_DELETE, MSG_EMOJI_GET, MSG_EMOJI_LIST, MSG_EMOJI_RENAME,
    MSG_EMOJI_UPLOAD, MSG_ERROR, MSG_EVENT, MSG_JOIN_CHANNEL, MSG_KICK_CLIENT,
    MSG_MEMBER_VOICE_SET, MSG_MEMBER_VOICE_STATE, MSG_MOVE_CLIENT, MSG_POLL_REQUEST,
    MSG_SERVER_RULES, MSG_SERVER_RULES_ACCEPT, MSG_SUBSCRIPTION_STATE, MSG_TYPING,
    MSG_WEBHOOK_REQUEST, MemberVoiceSet, MemberVoiceState, MessageType, MoveClient, POLL_PREFIX,
    PollDefinition, PollRequest, PollState, ServerRules, ServerRulesAccept, Typing, WebhookEntry,
    WebhookRequest, WebhookResult, WireEncode, decode, encode, encode_poll,
};
use noxa_rules::Pending as RulesPending;
use noxa_server::{
    AuditStore, AuthBackend, BACKFILL_MARKER, BackendError, BanWriteStore, ChannelInviteStore,
    ChatContentExtension, ChatFilters, ChatKeyError, ChatKeyManager, ChatKeySealer, ChatStore,
    CompositeExtensionDispatcher, ContentServerHooks, ContentStoreError, ConversationStore, Deps,
    DiscussionStore, ERR_CODE_CONFLICT, ERR_CODE_MALFORMED, ERR_CODE_NOT_FOUND,
    ERR_CODE_PERMISSION_DENIED, ERR_CODE_UNAVAILABLE, EVENT_CONVERSATION_TYPING, EmojiAssetStore,
    ExtensionDispatcher, FsEmojiAssetStore, GLOBAL_CHAT_SCOPE, InMemoryEmojiAssetStore,
    IncomingWebhookProcessor, IncomingWebhookRequest, MAX_IMAGE_BYTES, MAX_KEYS_PER_RESPONSE,
    PollStore, RoleAuthorityBackend, RulesBackend, ScopeKeyStore, SlowTracker, SpamTracker,
    SpoolStore, StaticRoleAuthority, TcpServer, WebhookAuthorizeFn, WebhookStore,
    apply_conversation_calls, ban_expiration, ban_expiration_millis, body_digest,
    box_open_anonymous, canonical_conversation_id, canonical_dm_key, canonical_link_host,
    conversation_folder_id, conversation_folder_reserved, decode_asset_image,
    encrypt_legacy_chat_history, event_envelope, extract_role_mention_ids,
    filter_conversation_folders, generate_x25519_keypair, guest_ban_ip, hide_foreign_sealed_files,
    host_in_list, link_hosts, mentions_nickname, open_scope_body, read_frame_limit_async,
    seal_scope_body, strip_attachment_refs, valid_conversation_attachment_name, valid_emoji_name,
    validate_webhook_resolved_ip, validate_webhook_url,
};
use noxa_state::{Channel, Client as StateClient, Manager as StateManager};
use noxa_store::{
    AuditEntry, ChatMessage, DMKeyBinding, FileRecord, LegacyChatRow, PendingFilter, PinnedMessage,
    ScopeKey, SpooledMessage, WEBHOOK_RATE_LIMIT, WebhookIdentity,
};
use time::OffsetDateTime;
use tokio::io::{AsyncRead, DuplexStream, duplex};

// =========================================================================
// In-Memory Fakes for Wave 6C-1 Integration Tests
// =========================================================================

/// Lets a test stop the next query and do something before it returns.
type Hold = Mutex<
    Option<(
        tokio::sync::oneshot::Sender<()>,
        tokio::sync::oneshot::Receiver<()>,
    )>,
>;

async fn pass(hold: &Hold) {
    let held = hold.lock().unwrap().take();
    if let Some((reached, go_on)) = held {
        reached.send(()).unwrap();
        go_on.await.unwrap();
    }
}

#[derive(Default)]
struct FakeScopeKeyStore {
    held: Hold,
    broken: std::sync::atomic::AtomicBool,
    next_id: Mutex<HashMap<i64, u32>>,
    rows: Mutex<HashMap<(i64, u32), ScopeKey>>,
}

#[async_trait]
impl ScopeKeyStore for FakeScopeKeyStore {
    async fn count_scope_keys(&self) -> Result<i64, BackendError> {
        Ok(self.rows.lock().unwrap().len() as i64)
    }

    async fn alloc_scope_key_id(&self, scope: i64) -> Result<u32, BackendError> {
        let mut map = self.next_id.lock().unwrap();
        let entry = map.entry(scope).or_insert(1);
        let id = *entry;
        *entry += 1;
        Ok(id)
    }

    async fn current_scope_key(&self, scope: i64) -> Result<Option<ScopeKey>, BackendError> {
        let map = self.rows.lock().unwrap();
        Ok(map
            .iter()
            .filter(|((s, _), v)| *s == scope && v.retired_at.is_none())
            .map(|(_, v)| v.clone())
            .next())
    }

    async fn get_scope_key(
        &self,
        scope: i64,
        key_id: u32,
    ) -> Result<Option<ScopeKey>, BackendError> {
        pass(&self.held).await;
        Ok(self.rows.lock().unwrap().get(&(scope, key_id)).cloned())
    }

    async fn insert_scope_key(
        &self,
        scope: i64,
        key_id: u32,
        wrapped: &[u8],
        kek_id: u16,
    ) -> Result<(), BackendError> {
        let mut map = self.rows.lock().unwrap();
        if map.contains_key(&(scope, key_id)) {
            return Err(BackendError::Internal("duplicate scope key".into()));
        }
        map.insert(
            (scope, key_id),
            ScopeKey {
                key_id,
                wrapped: wrapped.to_vec(),
                kek_id,
                created_at: OffsetDateTime::now_utc(),
                retired_at: None,
            },
        );
        Ok(())
    }

    async fn rotate_scope_key(
        &self,
        scope: i64,
        new_key_id: u32,
        wrapped: &[u8],
        kek_id: u16,
    ) -> Result<(), BackendError> {
        if self.broken.load(Ordering::SeqCst) {
            return Err(BackendError::Internal("database is away".into()));
        }
        let mut map = self.rows.lock().unwrap();
        let now = OffsetDateTime::now_utc();
        for ((s, _), row) in map.iter_mut() {
            if *s == scope && row.retired_at.is_none() {
                row.retired_at = Some(now);
            }
        }
        map.insert(
            (scope, new_key_id),
            ScopeKey {
                key_id: new_key_id,
                wrapped: wrapped.to_vec(),
                kek_id,
                created_at: now,
                retired_at: None,
            },
        );
        Ok(())
    }
}

type ReactionMap = HashMap<i64, HashSet<(String, String)>>;
type AuditEntryTuple = (String, String, String, String, Vec<i64>);

#[derive(Default)]
struct FakeChatAndContentStore {
    history_held: Hold,
    next_msg_id: AtomicI64,
    messages: Mutex<HashMap<i64, ChatMessage>>,
    legacy_bodies: Mutex<HashMap<i64, String>>,
    pins: Mutex<HashMap<i64, Vec<PinnedMessage>>>,
    reactions: Mutex<ReactionMap>,
    settings: Mutex<HashMap<String, (String, u32)>>,
    validated_no_plaintext: Mutex<bool>,
    // Spool
    next_spool_id: AtomicI64,
    spool: Mutex<Vec<SpooledMessage>>,
    delivered_spool: Mutex<HashSet<i64>>,
    // Invites
    invites: Mutex<HashMap<i64, (Vec<u8>, String)>>,
    // Polls
    polls: Mutex<HashMap<i64, FakePollRow>>,
    // Webhooks
    next_hook_id: AtomicI64,
    webhooks: Mutex<HashMap<i64, FakeWebhookRow>>,
    // Conversations
    conversations: Mutex<HashMap<String, Conversation>>,
    conv_messages: Mutex<HashMap<String, Vec<ConversationMessage>>>,
    next_conv_msg_id: AtomicI64,
    // Discussions
    next_thread_id: AtomicI64,
    threads: Mutex<HashMap<i64, DiscussionThread>>,
    thread_msgs: Mutex<HashMap<i64, Vec<ChatHistoryEntry>>>,
    thread_followers: Mutex<HashMap<i64, HashSet<String>>>,
    // Bans
    bans: Mutex<Vec<(String, String, String)>>,
    fail_ban_insert: Mutex<bool>,
}

struct FakePollRow {
    def: PollDefinition,
    closed: bool,
    version: u64,
    votes: HashMap<String, Vec<i64>>,
}

struct FakeWebhookRow {
    id: i64,
    channel_id: i64,
    creator_id: i64,
    creator_uid: String,
    name: String,
    hash: Vec<u8>,
    created_at: i64,
    rate_count: i32,
    rate_reset: OffsetDateTime,
}

impl FakeChatAndContentStore {
    fn new() -> Self {
        Self {
            next_msg_id: AtomicI64::new(1),
            next_spool_id: AtomicI64::new(1),
            next_hook_id: AtomicI64::new(1),
            next_conv_msg_id: AtomicI64::new(1),
            next_thread_id: AtomicI64::new(1),
            ..Default::default()
        }
    }

    fn seed_legacy_row(&self, id: i64, channel_id: i64, plain: &str) {
        self.messages.lock().unwrap().insert(
            id,
            ChatMessage {
                id,
                channel_id,
                from_unique_id: "u-legacy".into(),
                from_nickname: "Legacy".into(),
                reply_to_id: 0,
                version: 1,
                client_msg_id: String::new(),
                body_enc: String::new(),
                key_id: 0,
                sent_at: OffsetDateTime::now_utc(),
                edited_at: None,
                deleted_at: None,
            },
        );
        self.legacy_bodies
            .lock()
            .unwrap()
            .insert(id, plain.to_string());
    }
}

#[async_trait]
impl noxa_server::ServerSettingsStore for FakeChatAndContentStore {
    async fn get_plain_server_settings(
        &self,
        keys: &[&str],
    ) -> Result<HashMap<String, String>, BackendError> {
        let all = self.settings.lock().unwrap();
        Ok(keys
            .iter()
            .filter_map(|k| all.get(*k).map(|(v, _)| (k.to_string(), v.clone())))
            .collect())
    }
    async fn set_server_settings(
        &self,
        values: &HashMap<String, String>,
        key_id: u32,
    ) -> Result<(), BackendError> {
        let mut all = self.settings.lock().unwrap();
        for (k, v) in values {
            all.insert(k.clone(), (v.clone(), key_id));
        }
        Ok(())
    }
    async fn get_server_setting(&self, key: &str) -> Result<(String, u32), BackendError> {
        let all = self.settings.lock().unwrap();
        Ok(all.get(key).cloned().unwrap_or_default())
    }
    async fn set_server_setting(
        &self,
        key: &str,
        value: &str,
        key_id: u32,
    ) -> Result<(), BackendError> {
        let mut all = self.settings.lock().unwrap();
        all.insert(key.to_string(), (value.to_string(), key_id));
        Ok(())
    }
}

#[async_trait]
impl ChatStore for FakeChatAndContentStore {
    async fn store_chat_message(
        &self,
        channel_id: i64,
        from_unique_id: &str,
        from_nickname: &str,
        body_enc: &str,
        key_id: u32,
        reply_to_id: i64,
        client_msg_id: &str,
    ) -> Result<(i64, bool), ContentStoreError> {
        let mut msgs = self.messages.lock().unwrap();
        if !client_msg_id.is_empty()
            && let Some(existing) = msgs.values().find(|m| {
                m.channel_id == channel_id
                    && m.from_unique_id == from_unique_id
                    && m.client_msg_id == client_msg_id
            })
        {
            return Ok((existing.id, false));
        }
        let id = self.next_msg_id.fetch_add(1, Ordering::SeqCst);
        msgs.insert(
            id,
            ChatMessage {
                id,
                channel_id,
                from_unique_id: from_unique_id.to_string(),
                from_nickname: from_nickname.to_string(),
                reply_to_id,
                version: 1,
                client_msg_id: client_msg_id.to_string(),
                body_enc: body_enc.to_string(),
                key_id,
                sent_at: OffsetDateTime::now_utc(),
                edited_at: None,
                deleted_at: None,
            },
        );
        Ok((id, true))
    }

    async fn chat_history(
        &self,
        channel_id: i64,
        before_id: i64,
        limit: i64,
    ) -> Result<Vec<ChatMessage>, ContentStoreError> {
        pass(&self.history_held).await;
        let limit = if limit <= 0 || limit > 200 { 50 } else { limit } as usize;
        let msgs = self.messages.lock().unwrap();
        let mut list: Vec<ChatMessage> = msgs
            .values()
            .filter(|m| m.channel_id == channel_id && (before_id == 0 || m.id < before_id))
            .cloned()
            .collect();
        list.sort_by_key(|a| std::cmp::Reverse(a.id));
        list.truncate(limit);
        Ok(list)
    }

    async fn chat_history_around(
        &self,
        channel_id: i64,
        around_id: i64,
        limit: i64,
    ) -> Result<Vec<ChatMessage>, ContentStoreError> {
        let limit = if limit <= 0 || limit > 200 { 50 } else { limit } as usize;
        let msgs = self.messages.lock().unwrap();
        let mut older: Vec<ChatMessage> = msgs
            .values()
            .filter(|m| m.channel_id == channel_id && m.id <= around_id)
            .cloned()
            .collect();
        older.sort_by_key(|a| std::cmp::Reverse(a.id));
        let half = limit / 2 + 1;
        older.truncate(half);
        let mut newer: Vec<ChatMessage> = msgs
            .values()
            .filter(|m| m.channel_id == channel_id && m.id > around_id)
            .cloned()
            .collect();
        newer.sort_by_key(|m| m.id);
        newer.truncate(limit.saturating_sub(half));
        older.extend(newer);
        older.sort_by_key(|a| std::cmp::Reverse(a.id));
        Ok(older)
    }

    async fn chat_history_after(
        &self,
        channel_id: i64,
        after_id: i64,
        limit: i64,
    ) -> Result<Vec<ChatMessage>, ContentStoreError> {
        let limit = if limit <= 0 || limit > 200 { 50 } else { limit } as usize;
        let msgs = self.messages.lock().unwrap();
        let mut list: Vec<ChatMessage> = msgs
            .values()
            .filter(|m| m.channel_id == channel_id && m.id > after_id)
            .cloned()
            .collect();
        list.sort_by_key(|m| m.id);
        list.truncate(limit);
        list.sort_by_key(|a| std::cmp::Reverse(a.id));
        Ok(list)
    }

    async fn get_chat_message(&self, id: i64) -> Result<Option<ChatMessage>, ContentStoreError> {
        Ok(self.messages.lock().unwrap().get(&id).cloned())
    }

    async fn edit_chat_message(
        &self,
        id: i64,
        body_enc: &str,
        key_id: u32,
        expected_version: u64,
    ) -> Result<u64, ContentStoreError> {
        let mut msgs = self.messages.lock().unwrap();
        let Some(m) = msgs.get_mut(&id) else {
            return Err(ContentStoreError::ChatEditConflict);
        };
        if m.deleted_at.is_some() || (expected_version != 0 && m.version != expected_version) {
            return Err(ContentStoreError::ChatEditConflict);
        }
        m.body_enc = body_enc.to_string();
        m.key_id = key_id;
        m.edited_at = Some(OffsetDateTime::now_utc());
        m.version += 1;
        Ok(m.version)
    }

    async fn delete_chat_message(&self, id: i64) -> Result<(), ContentStoreError> {
        let mut msgs = self.messages.lock().unwrap();
        let Some(m) = msgs.get_mut(&id) else {
            return Err(ContentStoreError::NotFound);
        };
        if m.deleted_at.is_some() {
            return Err(ContentStoreError::NotFound);
        }
        m.body_enc.clear();
        m.key_id = 0;
        m.deleted_at = Some(OffsetDateTime::now_utc());
        Ok(())
    }

    async fn pin_chat_message(
        &self,
        channel_id: i64,
        message_id: i64,
        pinned_by: &str,
    ) -> Result<(), ContentStoreError> {
        let msg = self.messages.lock().unwrap().get(&message_id).cloned();
        let Some(msg) = msg.filter(|m| m.channel_id == channel_id && m.deleted_at.is_none()) else {
            return Err(ContentStoreError::NotFound);
        };
        let mut pins = self.pins.lock().unwrap();
        let list = pins.entry(channel_id).or_default();
        if list.iter().any(|p| p.message_id == message_id) {
            return Ok(());
        }
        list.push(PinnedMessage {
            message_id,
            pinned_by: pinned_by.to_string(),
            pinned_at: OffsetDateTime::now_utc(),
            message: Some(msg),
        });
        Ok(())
    }

    async fn unpin_chat_message(
        &self,
        channel_id: i64,
        message_id: i64,
    ) -> Result<(), ContentStoreError> {
        if let Some(list) = self.pins.lock().unwrap().get_mut(&channel_id) {
            list.retain(|p| p.message_id != message_id);
        }
        Ok(())
    }

    async fn chat_pins(&self, channel_id: i64) -> Result<Vec<PinnedMessage>, ContentStoreError> {
        Ok(self
            .pins
            .lock()
            .unwrap()
            .get(&channel_id)
            .cloned()
            .unwrap_or_default())
    }

    async fn toggle_reaction(
        &self,
        message_id: i64,
        unique_id: &str,
        emoji: &str,
    ) -> Result<(HashMap<String, i64>, bool), ContentStoreError> {
        let mut all = self.reactions.lock().unwrap();
        let entry = all.entry(message_id).or_default();
        let key = (unique_id.to_string(), emoji.to_string());
        let added = if entry.remove(&key) {
            false
        } else {
            entry.insert(key);
            true
        };
        let mut counts: HashMap<String, i64> = HashMap::new();
        for (_, e) in entry.iter() {
            *counts.entry(e.clone()).or_insert(0) += 1;
        }
        Ok((counts, added))
    }

    async fn reactions_for(
        &self,
        ids: &[i64],
    ) -> Result<HashMap<i64, HashMap<String, i64>>, ContentStoreError> {
        let all = self.reactions.lock().unwrap();
        let mut out = HashMap::new();
        for &id in ids {
            let mut counts: HashMap<String, i64> = HashMap::new();
            if let Some(entry) = all.get(&id) {
                for (_, e) in entry.iter() {
                    *counts.entry(e.clone()).or_insert(0) += 1;
                }
            }
            out.insert(id, counts);
        }
        Ok(out)
    }

    async fn get_server_setting(&self, key: &str) -> Result<(String, u32), ContentStoreError> {
        Ok(self
            .settings
            .lock()
            .unwrap()
            .get(key)
            .cloned()
            .unwrap_or_default())
    }

    async fn set_server_setting(
        &self,
        key: &str,
        value: &str,
        key_id: u32,
    ) -> Result<(), ContentStoreError> {
        self.settings
            .lock()
            .unwrap()
            .insert(key.to_string(), (value.to_string(), key_id));
        Ok(())
    }

    async fn legacy_plaintext_page(
        &self,
        after_id: i64,
        limit: i64,
    ) -> Result<Vec<LegacyChatRow>, ContentStoreError> {
        let msgs = self.messages.lock().unwrap();
        let bodies = self.legacy_bodies.lock().unwrap();
        let mut rows: Vec<LegacyChatRow> = msgs
            .values()
            .filter(|m| m.body_enc.is_empty() && m.deleted_at.is_none() && m.id > after_id)
            .map(|m| LegacyChatRow {
                id: m.id,
                channel_id: m.channel_id,
                body: bodies.get(&m.id).cloned().unwrap_or_default(),
            })
            .collect();
        rows.sort_by_key(|r| r.id);
        rows.truncate(limit as usize);
        Ok(rows)
    }

    async fn set_chat_ciphertext(
        &self,
        id: i64,
        body_enc: &str,
        key_id: u32,
    ) -> Result<(), ContentStoreError> {
        if let Some(m) = self.messages.lock().unwrap().get_mut(&id) {
            m.body_enc = body_enc.to_string();
            m.key_id = key_id;
        }
        self.legacy_bodies.lock().unwrap().remove(&id);
        Ok(())
    }

    async fn purge_legacy_plaintext(&self) -> Result<i64, ContentStoreError> {
        let mut msgs = self.messages.lock().unwrap();
        let mut bodies = self.legacy_bodies.lock().unwrap();
        let count = msgs.len() as i64;
        for m in msgs.values_mut() {
            m.body_enc.clear();
            m.key_id = 0;
            m.deleted_at = Some(OffsetDateTime::now_utc());
        }
        bodies.clear();
        Ok(count)
    }

    async fn count_plaintext_bodies(&self) -> Result<i64, ContentStoreError> {
        Ok(self
            .legacy_bodies
            .lock()
            .unwrap()
            .values()
            .filter(|v| !v.is_empty())
            .count() as i64)
    }

    async fn validate_chat_no_plaintext(&self) -> Result<(), ContentStoreError> {
        *self.validated_no_plaintext.lock().unwrap() = true;
        Ok(())
    }
}

#[async_trait]
impl SpoolStore for FakeChatAndContentStore {
    async fn spool_message(
        &self,
        from_user_id: i64,
        to_user_id: i64,
        from_unique_id: &str,
        message: &str,
        binding: Option<&DMKeyBinding>,
    ) -> Result<(), ContentStoreError> {
        let id = self.next_spool_id.fetch_add(1, Ordering::SeqCst);
        let b = binding.cloned().unwrap_or_default();
        self.spool.lock().unwrap().push(SpooledMessage {
            id,
            from_user_id,
            from_unique_id: from_unique_id.to_string(),
            from_name: from_unique_id.to_string(),
            message: message.to_string(),
            sent_at: OffsetDateTime::now_utc(),
            sender_public_key: b.sender_public_key,
            recipient_public_key: b.recipient_public_key,
            client_msg_id: b.client_msg_id,
            sender_device_id: b.sender_device_id,
            recipient_device_id: b.recipient_device_id,
            dm_action: b.dm_action,
            ref_client_msg_id: b.ref_client_msg_id,
            peer_unique_id: if b.peer_unique_id.is_empty() {
                format!("user-{to_user_id}")
            } else {
                b.peer_unique_id
            },
        });
        Ok(())
    }

    async fn pending_messages(
        &self,
        _to_user_id: i64,
    ) -> Result<Vec<SpooledMessage>, ContentStoreError> {
        let delivered = self.delivered_spool.lock().unwrap();
        Ok(self
            .spool
            .lock()
            .unwrap()
            .iter()
            .filter(|m| !delivered.contains(&m.id))
            .cloned()
            .collect())
    }

    async fn pending_messages_for(
        &self,
        to_user_id: i64,
        filter: &PendingFilter,
    ) -> Result<Vec<SpooledMessage>, ContentStoreError> {
        let mut all = self.pending_messages(to_user_id).await?;
        all.retain(|m| m.id > filter.after_id);
        all.truncate(filter.limit as usize);
        Ok(all)
    }

    async fn mark_messages_delivered(&self, ids: &[i64]) -> Result<(), ContentStoreError> {
        let mut delivered = self.delivered_spool.lock().unwrap();
        for &id in ids {
            delivered.insert(id);
        }
        Ok(())
    }
}

#[async_trait]
impl ChannelInviteStore for FakeChatAndContentStore {
    async fn channel_invite(
        &self,
        req: &ChannelInviteRequest,
        hash: &[u8],
    ) -> Result<ChannelInviteResult, ContentStoreError> {
        let mut out = ChannelInviteResult {
            action: req.action.clone(),
            channel_id: req.channel_id,
            ..Default::default()
        };
        let mut map = self.invites.lock().unwrap();
        match req.action.as_str() {
            "regenerate" => {
                map.insert(req.channel_id, (hash.to_vec(), req.access.clone()));
                out.active = true;
                out.access = req.access.clone();
                Ok(out)
            }
            "revoke" => {
                map.remove(&req.channel_id);
                Ok(out)
            }
            "get" => {
                if let Some((_, acc)) = map.get(&req.channel_id) {
                    out.active = true;
                    out.access = acc.clone();
                }
                Ok(out)
            }
            "resolve" => {
                let Some((stored, acc)) = map.get(&req.channel_id) else {
                    return Err(ContentStoreError::ChannelInviteUnavailable);
                };
                if stored.as_slice() != hash {
                    return Err(ContentStoreError::ChannelInviteUnavailable);
                }
                out.active = true;
                out.access = acc.clone();
                Ok(out)
            }
            _ => Err(ContentStoreError::ChannelInviteUnavailable),
        }
    }
}

#[async_trait]
impl PollStore for FakeChatAndContentStore {
    async fn store_chat_poll(
        &self,
        channel_id: i64,
        from_uid: &str,
        from_nickname: &str,
        body_enc: &str,
        key_id: u32,
        client_msg_id: &str,
        poll: &PollDefinition,
    ) -> Result<(i64, bool), ContentStoreError> {
        let (id, inserted) = self
            .store_chat_message(
                channel_id,
                from_uid,
                from_nickname,
                body_enc,
                key_id,
                0,
                client_msg_id,
            )
            .await?;
        if inserted {
            self.polls.lock().unwrap().insert(
                id,
                FakePollRow {
                    def: poll.clone(),
                    closed: false,
                    version: 1,
                    votes: HashMap::new(),
                },
            );
        }
        Ok((id, inserted))
    }

    async fn read_poll(
        &self,
        message_id: i64,
        unique_id: &str,
    ) -> Result<PollState, ContentStoreError> {
        let polls = self.polls.lock().unwrap();
        let Some(p) = polls.get(&message_id) else {
            return Err(ContentStoreError::NotFound);
        };
        let mut counts = vec![0i64; p.def.options.len()];
        for ballot in p.votes.values() {
            for &c in ballot {
                if let Some(slot) = counts.get_mut(c as usize) {
                    *slot += 1;
                }
            }
        }
        Ok(PollState {
            action: String::new(),
            message_id,
            counts,
            choices: p.votes.get(unique_id).cloned().unwrap_or_default(),
            total_voters: p.votes.len() as i64,
            closed: p.closed || p.def.closes_at <= OffsetDateTime::now_utc().unix_timestamp(),
            closes_at: p.def.closes_at,
            version: p.version,
        })
    }

    async fn change_poll(
        &self,
        message_id: i64,
        unique_id: &str,
        choices: &[i64],
        close_poll: bool,
    ) -> Result<PollState, ContentStoreError> {
        {
            let mut polls = self.polls.lock().unwrap();
            let Some(p) = polls.get_mut(&message_id) else {
                return Err(ContentStoreError::NotFound);
            };
            if close_poll {
                if !p.closed {
                    p.closed = true;
                    p.version += 1;
                }
            } else {
                if p.closed || p.def.closes_at <= OffsetDateTime::now_utc().unix_timestamp() {
                    return Err(ContentStoreError::PollClosed);
                }
                if !p.def.multiple && choices.len() > 1 {
                    return Err(ContentStoreError::PollInvalid);
                }
                for &c in choices {
                    if c < 0 || (c as usize) >= p.def.options.len() {
                        return Err(ContentStoreError::PollInvalid);
                    }
                }
                if choices.is_empty() {
                    p.votes.remove(unique_id);
                } else {
                    p.votes.insert(unique_id.to_string(), choices.to_vec());
                }
                p.version += 1;
            }
        }
        self.read_poll(message_id, unique_id).await
    }
}

#[async_trait]
impl WebhookStore for FakeChatAndContentStore {
    async fn authenticate_webhook(&self, id: i64, hash: &[u8]) -> Result<bool, ContentStoreError> {
        Ok(self.lookup_webhook(id, hash).await?.is_some())
    }

    async fn lookup_webhook(
        &self,
        id: i64,
        hash: &[u8],
    ) -> Result<Option<WebhookIdentity>, ContentStoreError> {
        let hooks = self.webhooks.lock().unwrap();
        let Some(h) = hooks.get(&id) else {
            return Ok(None);
        };
        if h.hash.as_slice() != hash {
            return Ok(None);
        }
        let now = OffsetDateTime::now_utc();
        let (count, reset) = if now > h.rate_reset {
            (0, now + time::Duration::seconds(3))
        } else {
            (h.rate_count, h.rate_reset)
        };
        Ok(Some(WebhookIdentity {
            id: h.id,
            channel_id: h.channel_id,
            creator_id: h.creator_id,
            creator_uid: h.creator_uid.clone(),
            name: h.name.clone(),
            rate_remaining: (WEBHOOK_RATE_LIMIT - count).max(0),
            rate_reset: reset,
        }))
    }

    async fn manage_webhook(
        &self,
        req: &WebhookRequest,
        creator_id: i64,
        hash: &[u8],
    ) -> Result<WebhookResult, ContentStoreError> {
        let mut hooks = self.webhooks.lock().unwrap();
        let mut out = WebhookResult {
            action: req.action.clone(),
            channel_id: req.channel_id,
            ..Default::default()
        };
        match req.action.as_str() {
            "create" => {
                let id = self.next_hook_id.fetch_add(1, Ordering::SeqCst);
                let now = OffsetDateTime::now_utc();
                hooks.insert(
                    id,
                    FakeWebhookRow {
                        id,
                        channel_id: req.channel_id,
                        creator_id,
                        creator_uid: format!("u-{creator_id}"),
                        name: req.name.clone(),
                        hash: hash.to_vec(),
                        created_at: now.unix_timestamp(),
                        rate_count: 0,
                        rate_reset: now + time::Duration::seconds(3),
                    },
                );
                out.id = id;
            }
            "revoke" => {
                hooks.retain(|_, h| !(h.id == req.id && h.channel_id == req.channel_id));
                out.id = req.id;
            }
            _ => {}
        }
        out.hooks = hooks
            .values()
            .filter(|h| h.channel_id == req.channel_id)
            .map(|h| WebhookEntry {
                id: h.id,
                channel_id: h.channel_id,
                name: h.name.clone(),
                created_at: h.created_at,
            })
            .collect();
        Ok(out)
    }

    async fn deliver_webhook(
        &self,
        id: i64,
        hash: &[u8],
        authorize: WebhookAuthorizeFn,
    ) -> Result<(WebhookIdentity, i64, String, u32), noxa_server::content_store::WebhookDeliveryError>
    {
        let hook_ident = {
            let mut hooks = self.webhooks.lock().unwrap();
            let Some(h) = hooks.get_mut(&id) else {
                return Err(Box::new((ContentStoreError::WebhookDenied, None)));
            };
            if h.hash.as_slice() != hash {
                return Err(Box::new((ContentStoreError::WebhookDenied, None)));
            }
            let now = OffsetDateTime::now_utc();
            if now > h.rate_reset {
                h.rate_count = 0;
                h.rate_reset = now + time::Duration::seconds(3);
            }
            if h.rate_count >= WEBHOOK_RATE_LIMIT {
                let rate_ident = WebhookIdentity {
                    id: h.id,
                    channel_id: h.channel_id,
                    creator_id: h.creator_id,
                    creator_uid: h.creator_uid.clone(),
                    name: h.name.clone(),
                    rate_remaining: 0,
                    rate_reset: h.rate_reset,
                };
                return Err(Box::new((ContentStoreError::WebhookRate, Some(rate_ident))));
            }
            h.rate_count += 1;
            WebhookIdentity {
                id: h.id,
                channel_id: h.channel_id,
                creator_id: h.creator_id,
                creator_uid: h.creator_uid.clone(),
                name: h.name.clone(),
                rate_remaining: WEBHOOK_RATE_LIMIT - h.rate_count,
                rate_reset: h.rate_reset,
            }
        };
        let (body, key_id) = match authorize(&hook_ident) {
            Ok(pair) => pair,
            Err(err) => return Err(Box::new((err, Some(hook_ident)))),
        };
        let (msg_id, _) = self
            .store_chat_message(
                hook_ident.channel_id,
                &format!("webhook:{}", hook_ident.id),
                &format!("{} [Webhook]", hook_ident.name),
                &body,
                key_id,
                0,
                "",
            )
            .await
            .map_err(|e| Box::new((e, Some(hook_ident.clone()))))?;
        Ok((hook_ident, msg_id, body, key_id))
    }
}

#[async_trait]
impl ConversationStore for FakeChatAndContentStore {
    async fn create_conversation(
        &self,
        uid: &str,
        name: &str,
    ) -> Result<Conversation, ContentStoreError> {
        if name.trim().is_empty() {
            return Err(ContentStoreError::ConversationInvalid);
        }
        let id = "11111111-2222-3333-4444-555555555555".to_string();
        let c = Conversation {
            id: id.clone(),
            name: name.trim().to_string(),
            owner: uid.to_string(),
            revision: 1,
            epoch: 1,
            members: vec![ConversationMember {
                unique_id: uid.to_string(),
                pending: false,
                joined_epoch: 1,
                seen_message_id: 0,
            }],
            ..Default::default()
        };
        self.conversations.lock().unwrap().insert(id, c.clone());
        Ok(c)
    }

    async fn change_conversation(
        &self,
        uid: &str,
        req: &ConversationRequest,
    ) -> Result<(Vec<String>, bool), ContentStoreError> {
        let mut map = self.conversations.lock().unwrap();
        let Some(cur) = map.get(&req.id) else {
            return Err(ContentStoreError::ConversationDenied);
        };
        let next = noxa_netproto::change_conversation(cur, uid, req).map_err(|e| match e {
            noxa_netproto::ConversationError::Denied => ContentStoreError::ConversationDenied,
            noxa_netproto::ConversationError::Conflict => ContentStoreError::ConversationConflict,
            noxa_netproto::ConversationError::Invalid => ContentStoreError::ConversationInvalid,
        })?;
        let mut recipients: Vec<String> = cur.members.iter().map(|m| m.unique_id.clone()).collect();
        for m in &next.members {
            if !recipients.contains(&m.unique_id) {
                recipients.push(m.unique_id.clone());
            }
        }
        let deleted = next.members.is_empty();
        if deleted {
            map.remove(&req.id);
        } else {
            map.insert(req.id.clone(), next);
        }
        Ok((recipients, deleted))
    }

    async fn send_conversation(
        &self,
        uid: &str,
        req: &ConversationRequest,
    ) -> Result<(i64, Vec<String>), ContentStoreError> {
        let Some(send) = req.message.as_ref() else {
            return Err(ContentStoreError::ConversationInvalid);
        };
        let map = self.conversations.lock().unwrap();
        let Some(c) = map.get(&req.id) else {
            return Err(ContentStoreError::ConversationDenied);
        };
        send.validate(c, uid).map_err(|e| match e {
            noxa_netproto::ConversationError::Denied => ContentStoreError::ConversationDenied,
            noxa_netproto::ConversationError::Conflict => ContentStoreError::ConversationConflict,
            noxa_netproto::ConversationError::Invalid => ContentStoreError::ConversationInvalid,
        })?;
        let id = self.next_conv_msg_id.fetch_add(1, Ordering::SeqCst);
        let body = send.envelopes.get(uid).cloned().unwrap_or_default();
        self.conv_messages
            .lock()
            .unwrap()
            .entry(req.id.clone())
            .or_default()
            .push(ConversationMessage {
                id,
                conversation_id: req.id.clone(),
                epoch: c.epoch,
                from_unique_id: uid.to_string(),
                reference: send.reference.clone(),
                body,
                created_at: OffsetDateTime::now_utc().unix_timestamp(),
                ..Default::default()
            });
        let recipients = c
            .members
            .iter()
            .filter(|m| !m.pending)
            .map(|m| m.unique_id.clone())
            .collect();
        Ok((id, recipients))
    }

    async fn mark_conversation_read(
        &self,
        uid: &str,
        id: &str,
        message_id: i64,
    ) -> Result<(), ContentStoreError> {
        let mut map = self.conversations.lock().unwrap();
        let Some(c) = map.get_mut(id) else {
            return Err(ContentStoreError::ConversationDenied);
        };
        if c.member(uid).is_none_or(|m| m.pending) {
            return Err(ContentStoreError::ConversationDenied);
        }
        c.read_message_id = c.read_message_id.max(message_id);
        Ok(())
    }

    async fn share_conversation_read(
        &self,
        uid: &str,
        id: &str,
        message_id: i64,
    ) -> Result<Option<(Vec<String>, i64, bool)>, ContentStoreError> {
        let mut map = self.conversations.lock().unwrap();
        let Some(c) = map.get_mut(id) else {
            return Err(ContentStoreError::ConversationDenied);
        };
        let mut advanced = false;
        let mut seen = 0i64;
        for m in &mut c.members {
            if m.unique_id == uid {
                if m.pending {
                    return Err(ContentStoreError::ConversationDenied);
                }
                if message_id > m.seen_message_id {
                    m.seen_message_id = message_id;
                    advanced = true;
                }
                seen = m.seen_message_id;
            }
        }
        let audience: Vec<String> = c
            .members
            .iter()
            .filter(|m| !m.pending && m.unique_id != uid)
            .map(|m| m.unique_id.clone())
            .collect();
        Ok(Some((audience, seen, advanced)))
    }

    async fn read_conversations(
        &self,
        uid: &str,
        req: &ConversationRequest,
    ) -> Result<ConversationResult, ContentStoreError> {
        let map = self.conversations.lock().unwrap();
        let mut res = ConversationResult {
            action: req.action.clone(),
            ..Default::default()
        };
        if req.action == "list" {
            for c in map.values() {
                if c.member(uid).is_some() {
                    res.conversations.push(c.clone());
                }
            }
        } else {
            let Some(c) = map.get(&req.id) else {
                return Err(ContentStoreError::ConversationDenied);
            };
            if c.member(uid).is_none() {
                return Err(ContentStoreError::ConversationDenied);
            }
            res.conversations.push(c.clone());
            if req.action == "history" {
                res.messages = self
                    .conv_messages
                    .lock()
                    .unwrap()
                    .get(&req.id)
                    .cloned()
                    .unwrap_or_default();
            }
        }
        Ok(res)
    }
}

#[async_trait]
impl DiscussionStore for FakeChatAndContentStore {
    async fn discussion(
        &self,
        req: &DiscussionRequest,
        uid: &str,
        nickname: &str,
    ) -> Result<DiscussionResult, ContentStoreError> {
        let mut threads = self.threads.lock().unwrap();
        let mut msgs = self.thread_msgs.lock().unwrap();
        let mut followers = self.thread_followers.lock().unwrap();
        let mut out = DiscussionResult {
            action: req.action.clone(),
            channel_id: req.channel_id,
            thread_id: req.thread_id,
            ..Default::default()
        };
        match req.action.as_str() {
            "configure" => {
                out.forum = req.forum;
                out.tags = req.tags.clone();
                out.auto_archive_hours = req.auto_archive_hours;
            }
            "create" => {
                let tid = self.next_thread_id.fetch_add(1, Ordering::SeqCst);
                let t = DiscussionThread {
                    id: tid,
                    channel_id: req.channel_id,
                    title: req.title.clone(),
                    tags: req.tags.clone(),
                    author: uid.to_string(),
                    joined: true,
                    subscribed: true,
                    message_count: 1,
                    updated_at: OffsetDateTime::now_utc().unix_timestamp(),
                    ..Default::default()
                };
                threads.insert(tid, t.clone());
                let entry = ChatHistoryEntry {
                    id: 100 + tid,
                    from_unique_id: uid.to_string(),
                    from_nickname: nickname.to_string(),
                    body_enc: req.body_enc.clone(),
                    key_id: req.key_id,
                    sent_at: OffsetDateTime::now_utc().unix_timestamp(),
                    ..Default::default()
                };
                msgs.insert(tid, vec![entry.clone()]);
                followers.entry(tid).or_default().insert(uid.to_string());
                out.thread_id = tid;
                out.message_id = entry.id;
                out.threads = vec![t];
                out.messages = vec![entry];
            }
            "list" => {
                out.threads = threads
                    .values()
                    .filter(|t| t.channel_id == req.channel_id)
                    .cloned()
                    .collect();
            }
            "state" | "get" => {
                let Some(t) = threads.get(&req.thread_id) else {
                    return Err(ContentStoreError::NotFound);
                };
                out.threads = vec![t.clone()];
                if req.action == "get" {
                    out.messages = msgs.get(&req.thread_id).cloned().unwrap_or_default();
                }
            }
            "send" => {
                let Some(t) = threads.get_mut(&req.thread_id) else {
                    return Err(ContentStoreError::NotFound);
                };
                if t.archived {
                    return Err(ContentStoreError::DiscussionArchived);
                }
                let list = msgs.entry(req.thread_id).or_default();
                let mid = 200 + list.len() as i64;
                let entry = ChatHistoryEntry {
                    id: mid,
                    from_unique_id: uid.to_string(),
                    from_nickname: nickname.to_string(),
                    body_enc: req.body_enc.clone(),
                    key_id: req.key_id,
                    sent_at: OffsetDateTime::now_utc().unix_timestamp(),
                    ..Default::default()
                };
                list.push(entry.clone());
                t.message_count = list.len() as i64;
                out.message_id = mid;
                out.threads = vec![t.clone()];
                out.messages = vec![entry];
            }
            "archive" => {
                let Some(t) = threads.get_mut(&req.thread_id) else {
                    return Err(ContentStoreError::NotFound);
                };
                t.archived = true;
                out.threads = vec![t.clone()];
            }
            "delete" => {
                if threads.remove(&req.thread_id).is_none() {
                    return Err(ContentStoreError::NotFound);
                }
                msgs.remove(&req.thread_id);
            }
            _ => {}
        }
        Ok(out)
    }

    async fn discussion_followers(
        &self,
        thread_id: i64,
        online: &[String],
    ) -> Result<HashSet<String>, ContentStoreError> {
        let map = self.thread_followers.lock().unwrap();
        let Some(set) = map.get(&thread_id) else {
            return Ok(HashSet::new());
        };
        Ok(online
            .iter()
            .filter(|uid| set.contains(*uid))
            .cloned()
            .collect())
    }
}

#[async_trait]
impl BanWriteStore for FakeChatAndContentStore {
    async fn insert_ban(
        &self,
        unique_id: &str,
        guest_ip: &str,
        reason: &str,
        _banned_by: Option<i64>,
        _expires_at: Option<OffsetDateTime>,
    ) -> Result<(), ContentStoreError> {
        if *self.fail_ban_insert.lock().unwrap() {
            return Err(ContentStoreError::Unavailable("db down".into()));
        }
        self.bans.lock().unwrap().push((
            unique_id.to_string(),
            guest_ip.to_string(),
            reason.to_string(),
        ));
        Ok(())
    }
}

#[derive(Default)]
struct FakeAuth {
    users: Mutex<HashMap<String, User>>,
    e2e_keys: Mutex<HashMap<String, String>>,
    bans: Mutex<Vec<Ban>>,
}

#[async_trait]
impl AuthBackend for FakeAuth {
    async fn authenticate_identifier(
        &self,
        identifier: &str,
        _password: &str,
    ) -> Result<Option<User>, BackendError> {
        let users = self.users.lock().unwrap();
        Ok(users.values().find(|u| u.nickname == identifier).cloned())
    }

    async fn authenticate_identity_challenge(
        &self,
        _unique_id: &str,
        _server_binding: &str,
        _challenge: &[u8],
        _signature: &[u8],
    ) -> Result<(String, bool), BackendError> {
        Ok((String::new(), false))
    }

    async fn lookup_user(&self, unique_id: &str) -> Result<User, BackendError> {
        self.users
            .lock()
            .unwrap()
            .get(unique_id)
            .cloned()
            .ok_or(BackendError::UserNotFound)
    }

    async fn lookup_user_by_public_key(&self, _public_key: &str) -> Result<User, BackendError> {
        Err(BackendError::UserNotFound)
    }

    async fn lookup_active_ban(
        &self,
        unique_id: &str,
        ip: &str,
    ) -> Result<Option<Ban>, BackendError> {
        let bans = self.bans.lock().unwrap();
        Ok(bans
            .iter()
            .find(|b| {
                (!unique_id.is_empty() && b.value == unique_id) || (!ip.is_empty() && b.value == ip)
            })
            .cloned())
    }

    async fn bind_public_key(
        &self,
        _user_id: i64,
        _public_key: &str,
        _proven: bool,
    ) -> Result<(), BackendError> {
        Ok(())
    }

    async fn set_e2e_public_key(
        &self,
        _user_id: i64,
        _public_key: &str,
    ) -> Result<(), BackendError> {
        Ok(())
    }

    async fn get_e2e_public_key(&self, unique_id: &str) -> Result<String, BackendError> {
        Ok(self
            .e2e_keys
            .lock()
            .unwrap()
            .get(unique_id)
            .cloned()
            .unwrap_or_default())
    }
}

#[derive(Default)]
struct FakeAudit {
    entries: Mutex<Vec<AuditEntryTuple>>,
}

#[async_trait]
impl AuditStore for FakeAudit {
    async fn audit_scoped(
        &self,
        actor: &str,
        action: &str,
        target: &str,
        detail: &str,
        channel_ids: &[i64],
    ) {
        self.entries.lock().unwrap().push((
            actor.to_string(),
            action.to_string(),
            target.to_string(),
            detail.to_string(),
            channel_ids.to_vec(),
        ));
    }

    async fn audit_list(
        &self,
        _before_id: i64,
        _limit: i64,
    ) -> Result<Vec<AuditEntry>, BackendError> {
        Ok(Vec::new())
    }
}

struct FakeRules {
    text: Mutex<String>,
    hash: Mutex<String>,
    accepted: Mutex<HashSet<i64>>,
}

impl FakeRules {
    fn new(text: &str, hash: &str) -> Self {
        Self {
            text: Mutex::new(text.to_string()),
            hash: Mutex::new(hash.to_string()),
            accepted: Mutex::new(HashSet::new()),
        }
    }
}

#[async_trait]
impl RulesBackend for FakeRules {
    async fn pending(&self, user_id: i64) -> Result<RulesPending, BackendError> {
        let text = self.text.lock().unwrap().clone();
        let hash = self.hash.lock().unwrap().clone();
        let pending = !hash.is_empty() && !self.accepted.lock().unwrap().contains(&user_id);
        Ok(RulesPending {
            text,
            hash,
            pending,
        })
    }

    async fn text(&self) -> Result<(String, String), BackendError> {
        Ok((
            self.text.lock().unwrap().clone(),
            self.hash.lock().unwrap().clone(),
        ))
    }

    async fn accept(&self, user_id: i64, _hash: &str) -> Result<(), BackendError> {
        self.accepted.lock().unwrap().insert(user_id);
        Ok(())
    }
}

#[derive(Default)]
struct FakeHooks {
    tombstoned: Mutex<Vec<i64>>,
    deleted_folders: Mutex<Vec<String>>,
    calls: Mutex<Vec<CallSession>>,
}

#[async_trait]
impl ContentServerHooks for FakeHooks {
    async fn conversation_call_snapshot(&self) -> Vec<CallSession> {
        self.calls.lock().unwrap().clone()
    }

    fn tombstone_channel_data(&self, channel_id: i64) -> Result<(), ContentStoreError> {
        self.tombstoned.lock().unwrap().push(channel_id);
        Ok(())
    }

    async fn delete_folder(&self, _scope: i64, folder: &str) -> Result<(), ContentStoreError> {
        self.deleted_folders
            .lock()
            .unwrap()
            .push(folder.to_string());
        Ok(())
    }
}

// --- Test Harness ---

struct TestHarness {
    server: Arc<TcpServer>,
    bc: Broadcaster,
    ext: Arc<ChatContentExtension>,
    store: Arc<FakeChatAndContentStore>,
    keys: Arc<ChatKeyManager>,
    scope_keys: Arc<FakeScopeKeyStore>,
    state: Arc<StateManager>,
    auth: Arc<FakeAuth>,
    audit: Arc<FakeAudit>,
    hooks: Arc<FakeHooks>,
    authority: Arc<StaticRoleAuthority>,
}

fn make_kek_ring() -> Arc<noxa_chatcrypto::KekRing> {
    let key_b64 = BASE64_STANDARD.encode([0x42u8; 32]);
    let ring = load_kek_ring(std::path::Path::new(""), &format!("1:{key_b64}\n"), false)
        .expect("parse KEK ring");
    Arc::new(ring)
}

fn default_policy() -> RolePolicy {
    let all_caps = vec![
        Capability::VIEW_CHANNEL,
        Capability::CONNECT,
        Capability::SEND_MESSAGES,
        Capability::READ_HISTORY,
        Capability::INVITE_OTHERS,
    ];
    let mod_caps = vec![
        Capability::VIEW_CHANNEL,
        Capability::CONNECT,
        Capability::SEND_MESSAGES,
        Capability::READ_HISTORY,
        Capability::MANAGE_MESSAGES,
        Capability::MANAGE_CHANNELS,
        Capability::MANAGE_CHANNEL_ACCESS,
        Capability::MANAGE_CHAT_FILTERS,
        Capability::MANAGE_EMOJI,
        Capability::MOVE_MEMBERS,
        Capability::DISCONNECT_MEMBERS,
        Capability::KICK_MEMBERS,
        Capability::BAN_MEMBERS,
        Capability::MUTE_MEMBERS,
        Capability::DEAFEN_MEMBERS,
        Capability::MENTION_EVERYONE,
        Capability::INVITE_OTHERS,
        Capability::BYPASS_SLOWMODE,
        Capability::VIEW_CONNECTION_INFO,
    ];
    RolePolicy {
        revision: 1,
        owner_id: 1,
        everyone_id: 1,
        default_member_role_id: 0,
        roles: vec![
            Role {
                id: 1,
                name: "@everyone".to_string(),
                position: 0,
                permissions: all_caps,
                ..Default::default()
            },
            Role {
                id: 2,
                name: "Moderators".to_string(),
                position: 10,
                mentionable: true,
                permissions: mod_caps,
                ..Default::default()
            },
            Role {
                id: 3,
                name: "Secret".to_string(),
                position: 5,
                mentionable: false,
                permissions: vec![Capability::VIEW_CHANNEL],
                ..Default::default()
            },
        ],
        members: vec![
            RoleMember {
                user_id: 1,
                role_ids: vec![2],
            },
            RoleMember {
                user_id: 2,
                role_ids: vec![3],
            },
            RoleMember {
                user_id: 3,
                role_ids: vec![],
            },
        ],
        channels: vec![
            ChannelPolicy {
                channel_id: 10,
                parent_id: 0,
                synced: false,
                overrides: vec![],
                ..Default::default()
            },
            ChannelPolicy {
                channel_id: 20,
                parent_id: 0,
                synced: false,
                overrides: vec![],
                ..Default::default()
            },
            ChannelPolicy {
                channel_id: 30,
                parent_id: 0,
                synced: false,
                overrides: vec![],
                ..Default::default()
            },
        ],
    }
}

fn make_harness(rules: Option<Arc<dyn RulesBackend>>) -> TestHarness {
    let mut cfg = Config::default();
    cfg.chat_rate_msgs = 200;
    cfg.chat_rate_window_seconds = 3;
    cfg.chat_max_length = 4096;
    cfg.health_addr = "127.0.0.1:9090".into();
    make_harness_with_cfg(rules, cfg)
}

fn make_harness_with_cfg(rules: Option<Arc<dyn RulesBackend>>, cfg: Config) -> TestHarness {
    let scope_keys = Arc::new(FakeScopeKeyStore::default());
    let kek = make_kek_ring();
    let keys = Arc::new(ChatKeyManager::new(
        Some(scope_keys.clone()),
        Some(kek.clone()),
        None,
    ));
    let store = Arc::new(FakeChatAndContentStore::new());
    let hooks = Arc::new(FakeHooks::default());
    let emoji = Arc::new(InMemoryEmojiAssetStore::default());
    let mut ext_val = ChatContentExtension::new();
    ext_val.chat_keys = Some(Arc::clone(&keys));
    ext_val.chat_store = Some(Arc::clone(&store) as Arc<dyn ChatStore>);
    ext_val.spool_store = Some(Arc::clone(&store) as Arc<dyn SpoolStore>);
    ext_val.invite_store = Some(Arc::clone(&store) as Arc<dyn ChannelInviteStore>);
    ext_val.poll_store = Some(Arc::clone(&store) as Arc<dyn PollStore>);
    ext_val.webhook_store = Some(Arc::clone(&store) as Arc<dyn WebhookStore>);
    ext_val.conversation_store = Some(Arc::clone(&store) as Arc<dyn ConversationStore>);
    ext_val.discussion_store = Some(Arc::clone(&store) as Arc<dyn DiscussionStore>);
    ext_val.ban_write_store = Some(Arc::clone(&store) as Arc<dyn BanWriteStore>);
    ext_val.emoji_store = Some(emoji);
    ext_val.extra_hooks = Some(Arc::clone(&hooks) as Arc<dyn ContentServerHooks>);
    let ext = Arc::new(ext_val);

    let state = Arc::new(StateManager::new());
    state.add_channel(Channel {
        channel_id: 10,
        name: "General".into(),
        ..Default::default()
    });
    state.add_channel(Channel {
        channel_id: 20,
        name: "TextOnly".into(),
        text_only: true,
        ..Default::default()
    });
    state.add_channel(Channel {
        channel_id: 30,
        name: "SlowChannel".into(),
        slow_mode_seconds: 10,
        ..Default::default()
    });

    let auth = Arc::new(FakeAuth::default());
    let audit = Arc::new(FakeAudit::default());
    let authority = Arc::new(StaticRoleAuthority::new(default_policy()));
    let bc = Broadcaster::new(Some(Arc::clone(&state)), Observers::default());

    let deps = Deps {
        auth: Some(Arc::clone(&auth) as Arc<dyn AuthBackend>),
        state: Some(Arc::clone(&state)),
        broadcast: Some(bc.clone()),
        audit: Some(Arc::clone(&audit) as Arc<dyn AuditStore>),
        chat_keys: Some(Arc::clone(&keys)),
        settings: Some(Arc::clone(&store) as Arc<dyn noxa_server::ServerSettingsStore>),
        rules,
        authority: Some(Arc::clone(&authority) as Arc<dyn noxa_server::RoleAuthorityBackend>),
        extension_dispatcher: Some(Arc::clone(&ext) as Arc<dyn ExtensionDispatcher>),
        ..Default::default()
    };
    let server = TcpServer::new(cfg, deps);
    server.mark_running_for_external();
    TestHarness {
        server,
        bc,
        ext,
        store,
        keys,
        scope_keys,
        state,
        auth,
        audit,
        hooks,
        authority,
    }
}

struct ConnectedClient {
    client: Arc<noxa_server::Client>,
    rx: DuplexStream,
    x25519_pub: [u8; 32],
    x25519_priv: [u8; 32],
}

fn attach_client(
    h: &TestHarness,
    cid: &str,
    uid: &str,
    nick: &str,
    user_id: i64,
    remote_addr: &str,
    web: bool,
) -> ConnectedClient {
    let (server_w, client_r) = duplex(64 * 1024);
    let client = noxa_server::Client::new(
        cid.to_string(),
        remote_addr.to_string(),
        web,
        String::new(),
        if web { "web" } else { "tcp" },
        Some(Box::new(server_w)),
    );
    let (pub_k, priv_k) = generate_x25519_keypair().unwrap();
    let pub_b64 = BASE64_STANDARD.encode(pub_k);
    client.set_identity(uid, nick, user_id, false);
    client.set_x25519(&pub_b64);

    h.state.add_client(StateClient {
        client_id: cid.to_string(),
        user_id,
        unique_id: uid.to_string(),
        nickname: nick.to_string(),
        e2e_public_key: pub_b64.clone(),
        ..Default::default()
    });
    if user_id > 0 {
        h.auth.users.lock().unwrap().insert(
            uid.to_string(),
            User {
                id: user_id,
                unique_id: uid.to_string(),
                nickname: nick.to_string(),
                display_name: nick.to_string(),
                is_bot: false,
            },
        );
        h.auth
            .e2e_keys
            .lock()
            .unwrap()
            .insert(uid.to_string(), pub_b64);
    }

    // Register with server & broadcast writer via reflection-free helper:
    // Use `serve_external`? Even simpler: call `dispatch` directly and read frames from `rx`!
    // We also need the client in `server.clients` so lookups & broadcasts reach it;
    // let's connect through a short-lived duplex or spawn `serve_external`?
    // Wait: we can spawn `serve_external` on a duplex pair for full E2E dispatch!
    ConnectedClient {
        client,
        rx: client_r,
        x25519_pub: pub_k,
        x25519_priv: priv_k,
    }
}

async fn read_next_frame<R: AsyncRead + Unpin>(r: &mut R) -> Frame {
    tokio::time::timeout(
        Duration::from_secs(2),
        read_frame_limit_async(r, 1024 * 1024),
    )
    .await
    .expect("frame timeout")
    .expect("read frame")
}

async fn try_read_frame<R: AsyncRead + Unpin>(r: &mut R) -> Option<Frame> {
    tokio::time::timeout(
        Duration::from_millis(120),
        read_frame_limit_async(r, 1024 * 1024),
    )
    .await
    .ok()
    .and_then(Result::ok)
}

async fn send_msg<T: WireEncode>(
    server: &TcpServer,
    client: &Arc<noxa_server::Client>,
    mt: MessageType,
    msg: &T,
) {
    let frame = encode(mt, msg).expect("encode frame");
    server.dispatch(client, &frame).await.expect("dispatch ok");
}

// Valid 1x1 RGB PNG (signature + IHDR + IDAT + IEND) for emoji upload tests.
const VALID_PNG_1X1: &[u8] = &[
    0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, // PNG signature
    0x00, 0x00, 0x00, 0x0D, b'I', b'H', b'D', b'R', // IHDR length + type
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, // 1x1
    0x08, 0x02, 0x00, 0x00, 0x00, 0x90, 0x77, 0x53, 0xDE, // depth/color/crc
    0x00, 0x00, 0x00, 0x0C, b'I', b'D', b'A', b'T', // IDAT length + type
    0x08, 0xD7, 0x63, 0xF8, 0xCF, 0xC0, 0x00, 0x00, 0x03, 0x01, 0x01, 0x00, // zlib data
    0x18, 0xDD, 0x8D, 0xB0, // IDAT crc
    0x00, 0x00, 0x00, 0x00, b'I', b'E', b'N', b'D', 0xAE, 0x42, 0x60, 0x82, // IEND
];

// =========================================================================
// 1. Chat Keys & Legacy Migrate Tests
// =========================================================================

#[tokio::test]
async fn chat_keys_mint_seal_rotate_archival_and_delete() {
    let store = Arc::new(FakeScopeKeyStore::default());
    let kek = make_kek_ring();
    let mgr = ChatKeyManager::new(Some(store), Some(kek), None);
    assert!(mgr.configured());

    // current() never mints.
    assert_eq!(mgr.current(10).await, Err(ChatKeyError::NoScopeKey));

    // ensure_scope mints generation 1.
    let (gen1, key1) = mgr.ensure_scope(10).await.unwrap();
    assert_eq!(gen1, 1);
    assert_eq!(mgr.current(10).await.unwrap(), (1, key1.clone()));

    // Seal & open under gen 1.
    let (used_gen, ct1) = mgr.seal(10, "hello channel").await.unwrap();
    assert_eq!(used_gen, 1);
    assert_eq!(mgr.open(10, 1, &ct1).await.unwrap(), "hello channel");

    // Seal key anonymously to a client X25519 keypair and open it.
    let (pub_k, priv_k) = generate_x25519_keypair().unwrap();
    let ck = mgr
        .seal_for(10, 1, &BASE64_STANDARD.encode(pub_k))
        .await
        .unwrap();
    assert_eq!(ck.channel_id, 10);
    assert_eq!(ck.key_id, 1);
    let sealed_raw = BASE64_STANDARD.decode(&ck.sealed_key).unwrap();
    let opened = box_open_anonymous(&sealed_raw, &pub_k, &priv_k).unwrap();
    assert_eq!(opened.as_slice(), key1.as_slice());

    // Rotate -> gen 2; gen 1 remains decryptable for history scrollback.
    let (gen2, key2) = mgr.rotate(10).await.unwrap();
    assert_eq!(gen2, 2);
    assert_ne!(key1, key2);
    assert_eq!(mgr.open(10, 1, &ct1).await.unwrap(), "hello channel");
    let (used_gen2, ct2) = mgr.seal(10, "after rotate").await.unwrap();
    assert_eq!(used_gen2, 2);
    assert_eq!(mgr.open(10, 2, &ct2).await.unwrap(), "after rotate");

    // ChatKeySealer trait delivers current generation.
    let sealed_cur = mgr
        .seal_current_for(10, &BASE64_STANDARD.encode(pub_k))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(sealed_cur.key_id, 2);

    // forget_deleted_scope invalidates channel 10 but ignores global scope 0.
    mgr.forget_deleted_scope(10).await;
    assert_eq!(mgr.current(10).await, Err(ChatKeyError::NoScopeKey));
    let (g0, _) = mgr.ensure_scope(GLOBAL_CHAT_SCOPE).await.unwrap();
    mgr.forget_deleted_scope(GLOBAL_CHAT_SCOPE).await;
    assert_eq!(mgr.current(GLOBAL_CHAT_SCOPE).await.unwrap().0, g0);
}

#[tokio::test]
async fn chat_migrate_encrypt_and_purge_idempotent() {
    // Encrypt mode: seals legacy plaintext rows + motd/announcement, idempotent.
    let h = make_harness(None);
    h.store.seed_legacy_row(1, 10, "old hello");
    h.store.seed_legacy_row(2, 0, "old global");
    h.store
        .set_server_setting("motd", "Welcome!", 0)
        .await
        .unwrap();
    h.store
        .set_server_setting("announcement", "Patch tonight", 0)
        .await
        .unwrap();

    // Invalid mode rejected.
    assert!(
        encrypt_legacy_chat_history(h.store.as_ref(), &h.keys, "invalid")
            .await
            .is_err()
    );

    let n = encrypt_legacy_chat_history(h.store.as_ref(), &h.keys, "encrypt")
        .await
        .unwrap();
    assert_eq!(n, 2);
    assert_eq!(h.store.count_plaintext_bodies().await.unwrap(), 0);
    assert!(*h.store.validated_no_plaintext.lock().unwrap());

    // Decrypt sealed row 1 and motd to verify integrity.
    let row1 = h.store.get_chat_message(1).await.unwrap().unwrap();
    assert_eq!(
        h.keys.open(10, row1.key_id, &row1.body_enc).await.unwrap(),
        "old hello"
    );
    let (motd_ct, motd_gen) = h.store.get_server_setting("motd").await.unwrap();
    assert!(motd_gen > 0);
    assert_eq!(
        h.keys
            .open(GLOBAL_CHAT_SCOPE, motd_gen, &motd_ct)
            .await
            .unwrap(),
        "Welcome!"
    );
    let (marker, _) = h.store.get_server_setting(BACKFILL_MARKER).await.unwrap();
    assert!(!marker.is_empty());

    // Second run is a no-op (0 converted).
    assert_eq!(
        encrypt_legacy_chat_history(h.store.as_ref(), &h.keys, "encrypt")
            .await
            .unwrap(),
        0
    );

    // Purge mode: tombstones rows and still seals motd.
    let h2 = make_harness(None);
    h2.store.seed_legacy_row(1, 10, "wipe me");
    h2.store
        .set_server_setting("motd", "Purged MOTD", 0)
        .await
        .unwrap();
    let purged = encrypt_legacy_chat_history(h2.store.as_ref(), &h2.keys, "purge")
        .await
        .unwrap();
    assert_eq!(purged, 1);
    assert!(
        h2.store
            .get_chat_message(1)
            .await
            .unwrap()
            .unwrap()
            .deleted_at
            .is_some()
    );
    let (m_ct, m_gen) = h2.store.get_server_setting("motd").await.unwrap();
    assert_eq!(
        h2.keys.open(GLOBAL_CHAT_SCOPE, m_gen, &m_ct).await.unwrap(),
        "Purged MOTD"
    );
}

// =========================================================================
// 2. Channels, Invites, Access Preview Tests
// =========================================================================

#[tokio::test]
async fn channels_join_password_text_only_leave_and_deletion() {
    let h = make_harness(None);
    // Add password-protected channel 40.
    let pw_hash = hash_password_with_params("s3cret", ArgonParams::default()).unwrap();
    h.state.add_channel(Channel {
        channel_id: 40,
        name: "Locked".into(),
        password_hash: pw_hash,
        has_password: true,
        ..Default::default()
    });
    let mut pol = default_policy();
    pol.channels.push(ChannelPolicy {
        channel_id: 40,
        parent_id: 0,
        synced: false,
        overrides: vec![],
        ..Default::default()
    });
    h.authority.set_policy(pol);

    let mut alice = attach_client(&h, "c-alice", "u-2", "Alice", 2, "203.0.113.5:5000", false);

    // Text-only channel refuses voice join.
    send_msg(
        &h.server,
        &alice.client,
        MSG_JOIN_CHANNEL,
        &JoinChannel {
            ack_requested: true,
            channel_id: 20,
            password: String::new(),
        },
    )
    .await;
    let err_f = read_next_frame(&mut alice.rx).await;
    assert_eq!(err_f.msg_type, MSG_ERROR.raw());
    let werr: WireError = decode(Some(&err_f)).unwrap();
    assert_eq!(werr.code, ERR_CODE_PERMISSION_DENIED);

    // Wrong password rejected.
    send_msg(
        &h.server,
        &alice.client,
        MSG_JOIN_CHANNEL,
        &JoinChannel {
            ack_requested: true,
            channel_id: 40,
            password: "wrong".into(),
        },
    )
    .await;
    let err_f = read_next_frame(&mut alice.rx).await;
    assert_eq!(err_f.msg_type, MSG_ERROR.raw());

    // Correct password succeeds and returns ChannelJoined + SubscriptionState.
    send_msg(
        &h.server,
        &alice.client,
        MSG_JOIN_CHANNEL,
        &JoinChannel {
            ack_requested: true,
            channel_id: 40,
            password: "s3cret".into(),
        },
    )
    .await;
    let f1 = read_next_frame(&mut alice.rx).await;
    let joined: ChannelJoined = decode(Some(&f1)).unwrap();
    assert_eq!(joined.channel_id, 40);
    assert_eq!(h.state.get_client("c-alice").unwrap().channel_id, 40);

    // Leave channel via channel_id = 0.
    send_msg(
        &h.server,
        &alice.client,
        MSG_JOIN_CHANNEL,
        &JoinChannel {
            ack_requested: true,
            channel_id: 0,
            password: String::new(),
        },
    )
    .await;
    let sub_f = read_next_frame(&mut alice.rx).await;
    assert_eq!(sub_f.msg_type, MSG_SUBSCRIPTION_STATE.raw());
    let ack_f = read_next_frame(&mut alice.rx).await;
    assert_eq!(ack_f.msg_type, MSG_CHANNEL_JOINED.raw());
    assert_eq!(h.state.get_client("c-alice").unwrap().channel_id, 0);

    // ApplyChannelDeletion tombstones files and forgets scope keys.
    h.keys.ensure_scope(10).await.unwrap();
    h.ext
        .apply_channel_deletion(
            &h.server,
            &DeleteResult {
                root_id: 10,
                channel_ids: vec![10],
                subscriber_ids: vec![],
                members: vec![DeletedMember {
                    client_id: "c-alice".into(),
                    channel_id: 10,
                }],
            },
            "operator",
        )
        .await;
    assert_eq!(*h.hooks.tombstoned.lock().unwrap(), vec![10]);
    assert_eq!(h.keys.current(10).await, Err(ChatKeyError::NoScopeKey));
}

/// A policy store whose reads take as long as a busy database.
#[derive(Clone)]
struct SlowPolicyStore(Arc<Mutex<RolePolicy>>, Arc<std::sync::atomic::AtomicBool>);

impl noxa_authorization::PolicyBackend for SlowPolicyStore {
    fn role_policy(
        &self,
        _ctx: &dyn noxa_authorization::Context,
    ) -> Result<RolePolicy, noxa_authorization::Error> {
        std::thread::sleep(Duration::from_millis(50));
        if self.1.load(Ordering::SeqCst) {
            return Err(noxa_authorization::Error::Unavailable(None));
        }
        Ok(self.0.lock().unwrap().clone())
    }
    fn change_role_policy(
        &self,
        _ctx: &dyn noxa_authorization::Context,
        _actor_id: i64,
        _change: &noxa_authorization::RoleChange,
    ) -> Result<RolePolicy, noxa_authorization::Error> {
        Err(noxa_authorization::Error::RoleForbidden)
    }
}

type EditPolicy = Box<dyn FnOnce(&mut RolePolicy) + Send>;

/// The production authority in front of a server. Its reconciliation sends an
/// event and evaluates the new rights, as the real one does.
struct PolicyServer {
    server: Arc<TcpServer>,
    authority: Arc<dyn noxa_server::RolePolicyAuthority>,
    gate: Arc<dyn RoleAuthorityBackend>,
    store: SlowPolicyStore,
}

impl PolicyServer {
    fn new(h: &TestHarness) -> Self {
        let store = SlowPolicyStore(Arc::new(Mutex::new(default_policy())), Arc::default());
        let slot = Arc::new(std::sync::OnceLock::<std::sync::Weak<TcpServer>>::new());
        let target = Arc::clone(&slot);
        let inner = noxa_authorization::Authority::new(
            &noxa_authorization::Background,
            store.clone(),
            move |_: &dyn noxa_authorization::Context,
                  _: &noxa_authorization::RoleEvaluator,
                  after: &noxa_authorization::RoleEvaluator| {
                if let Some(server) = target.get().and_then(std::sync::Weak::upgrade) {
                    server.broadcast_event("channel_updated", &serde_json::json!({}));
                    server.broadcast_to_admins(
                        "user_status_changed",
                        &serde_json::json!({}),
                        "nobody",
                        Some(after),
                    );
                }
                Ok(())
            },
        )
        .unwrap();
        let authority = Arc::new(noxa_server::FullAuthorityHandle::new(Arc::new(inner)));
        let mut cfg = Config::default();
        cfg.chat_rate_msgs = 10_000;
        let server = TcpServer::new(
            cfg,
            Deps {
                auth: Some(Arc::clone(&h.auth) as Arc<dyn AuthBackend>),
                state: Some(Arc::clone(&h.state)),
                broadcast: Some(Broadcaster::new(
                    Some(Arc::clone(&h.state)),
                    Observers::default(),
                )),
                authority: Some(Arc::clone(&authority) as Arc<dyn RoleAuthorityBackend>),
                chat_key_sealer: Some(Arc::clone(&h.keys) as Arc<dyn ChatKeySealer>),
                extension_dispatcher: Some(Arc::clone(&h.ext) as Arc<dyn ExtensionDispatcher>),
                ..Default::default()
            },
        );
        server.mark_running_for_external();
        assert!(slot.set(Arc::downgrade(&server)).is_ok());
        Self {
            server,
            gate: Arc::clone(&authority) as Arc<dyn RoleAuthorityBackend>,
            authority,
            store,
        }
    }

    /// Starts a policy change and returns once it runs. It ends, with `edit`
    /// applied, when the sender is used, and is stuck while the sender lives.
    async fn begin_change(
        &self,
        edit: EditPolicy,
    ) -> (
        tokio::sync::oneshot::Sender<()>,
        tokio::task::JoinHandle<Result<RolePolicy, noxa_authorization::Error>>,
    ) {
        let (entered, has_entered) = tokio::sync::oneshot::channel();
        let (release, released) = tokio::sync::oneshot::channel::<()>();
        let (authority, store) = (Arc::clone(&self.authority), self.store.clone());
        let revision = store.0.lock().unwrap().revision;
        let task = tokio::spawn(async move {
            authority
                .change_lifecycle_policy_validated(
                    revision,
                    None,
                    Box::new(move || {
                        Box::pin(async move {
                            let _ = entered.send(());
                            let _ = released.await;
                            let mut policy = store.0.lock().unwrap();
                            policy.revision += 1;
                            edit(&mut policy);
                            Ok(policy.clone())
                        })
                    }),
                )
                .await
        });
        has_entered.await.unwrap();
        (release, task)
    }

    async fn login(&self, h: &TestHarness, name: &str, user_id: i64) -> DuplexStream {
        self.login_with(h, name, user_id, 4 * 1024 * 1024).await
    }

    /// Signs in, publishes a chat key and joins the channel.
    async fn member(
        &self,
        h: &TestHarness,
        name: &str,
        user_id: i64,
    ) -> (DuplexStream, [[u8; 32]; 2]) {
        let mut page = self.login(h, name, user_id).await;
        next_of(&mut page, &[noxa_netproto::MSG_SNAPSHOT]).await;
        let (public, private) = generate_x25519_keypair().unwrap();
        let publish = noxa_netproto::KeyPublish {
            public_key: BASE64_STANDARD.encode(public),
        };
        page_send(&mut page, noxa_netproto::MSG_KEY_PUBLISH, &publish).await;
        page_send(&mut page, MSG_JOIN_CHANNEL, &join_general()).await;
        next_of(&mut page, &[MSG_CHANNEL_JOINED]).await;
        (page, [public, private])
    }

    async fn login_with(
        &self,
        h: &TestHarness,
        name: &str,
        user_id: i64,
        socket_buffer: usize,
    ) -> DuplexStream {
        h.auth.users.lock().unwrap().insert(
            name.into(),
            User {
                id: user_id,
                unique_id: name.into(),
                nickname: name.into(),
                display_name: name.into(),
                is_bot: false,
            },
        );
        let (mut page, server_side) = duplex(socket_buffer);
        let server = Arc::clone(&self.server);
        let addr = format!("203.0.{user_id}.2:5000");
        tokio::spawn(async move {
            let info = noxa_server::ExternalConnInfo::web_socket(&addr, "https://voice.example");
            let _ = server.serve_external_conn(server_side, info).await;
        });
        page_send(
            &mut page,
            noxa_netproto::MSG_AUTHENTICATE,
            &noxa_netproto::Authenticate {
                client_version: "0.7.1".into(),
                username: name.into(),
                password: "pw".into(),
                authorization_models: vec![noxa_netproto::AUTHORIZATION_MODEL_ROLES_V1.into()],
                ..Default::default()
            },
        )
        .await;
        page
    }
}

async fn page_send<T: WireEncode>(page: &mut DuplexStream, mt: MessageType, msg: &T) {
    noxa_server::write_frame_async(page, &encode(mt, msg).unwrap())
        .await
        .unwrap();
}

async fn next_of(rx: &mut DuplexStream, wanted: &[MessageType]) -> Frame {
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let f = read_next_frame(rx).await;
            if wanted.iter().any(|mt| mt.raw() == f.msg_type) {
                return f;
            }
        }
    })
    .await
    .expect("an answer in time")
}

fn join_general() -> JoinChannel {
    JoinChannel {
        ack_requested: true,
        channel_id: 10,
        password: String::new(),
    }
}

/// The first person in the last free public channel makes the server add
/// another one, which changes the policy. Everybody who joins at that moment
/// waits for it, as in Go.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn joins_at_the_same_moment_wait_for_a_policy_change() {
    let h = make_harness(None);
    let p = PolicyServer::new(&h);
    let mut members: Vec<_> = (0..4)
        .map(|i| {
            let (cid, uid) = (format!("c-{i}"), format!("u-{i}"));
            attach_client(&h, &cid, &uid, &uid, 10 + i, "203.0.113.5:5000", false)
        })
        .collect();
    // Several changes in a row, so joins also meet one that starts later.
    let (mut release, mut change) = p.begin_change(Box::new(|_| {})).await;
    let mut joins = tokio::task::JoinSet::new();
    for m in &members {
        let (server, client) = (Arc::clone(&p.server), Arc::clone(&m.client));
        joins.spawn(async move {
            send_msg(&server, &client, MSG_JOIN_CHANNEL, &join_general()).await;
        });
    }
    for _ in 0..4 {
        tokio::time::sleep(Duration::from_millis(40)).await;
        release.send(()).unwrap();
        change.await.unwrap().unwrap();
        (release, change) = p.begin_change(Box::new(|_| {})).await;
    }
    release.send(()).unwrap();
    change.await.unwrap().unwrap();
    while let Some(done) = joins.join_next().await {
        done.unwrap();
    }
    for (i, m) in members.iter_mut().enumerate() {
        let answer = next_of(&mut m.rx, &[MSG_CHANNEL_JOINED, MSG_ERROR]).await;
        let text = String::from_utf8_lossy(&answer.payload);
        assert_eq!(answer.msg_type, MSG_CHANNEL_JOINED.raw(), "{i}: {text}");
        let channel = h.state.get_client(&format!("c-{i}")).unwrap().channel_id;
        assert_eq!(channel, 10);
    }
}

/// Rights taken away by the change count for a request that waited for it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_request_that_waited_is_judged_by_the_new_rights() {
    let h = make_harness(None);
    let p = PolicyServer::new(&h);
    let mut stripped = attach_client(&h, "c-1", "u-1", "One", 11, "203.0.113.5:5000", false);
    let banned = attach_client(&h, "c-2", "u-2", "Two", 12, "203.0.113.6:5000", false);
    let mut typist = attach_client(&h, "c-3", "u-3", "Three", 13, "203.0.113.7:5000", false);
    let (key_id, key) = h.keys.ensure_scope(0).await.unwrap();
    let (release, change) = p
        .begin_change(Box::new(|policy| {
            for role in &mut policy.roles {
                role.permissions
                    .retain(|c| *c != Capability::CONNECT && *c != Capability::SEND_MESSAGES);
            }
        }))
        .await;
    let mut waiting = tokio::task::JoinSet::new();
    for client in [&stripped.client, &banned.client] {
        let (server, client) = (Arc::clone(&p.server), Arc::clone(client));
        waiting.spawn(async move {
            send_msg(&server, &client, MSG_JOIN_CHANNEL, &join_general()).await;
        });
    }
    let (server, client) = (Arc::clone(&p.server), Arc::clone(&typist.client));
    waiting.spawn(async move {
        let chat = ChatSend {
            ack_requested: true,
            text: seal_scope_body(&key, "too late").unwrap(),
            enc: true,
            key_id,
            client_msg_id: "late".into(),
            ..Default::default()
        };
        send_msg(&server, &client, MSG_CHAT_SEND, &chat).await;
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    banned.client.revoke_session();
    release.send(()).unwrap();
    change.await.unwrap().unwrap();
    while let Some(done) = waiting.join_next().await {
        done.unwrap();
    }
    for rx in [&mut stripped.rx, &mut typist.rx] {
        let f = next_of(rx, &[MSG_CHANNEL_JOINED, MSG_CHAT_ACCEPTED, MSG_ERROR]).await;
        let err: WireError = decode(Some(&f)).unwrap();
        assert_eq!(err.code, ERR_CODE_PERMISSION_DENIED);
    }
    for id in ["c-1", "c-2"] {
        assert_eq!(h.state.get_client(id).unwrap().channel_id, 0);
    }
}

/// Two members talk while 20 others sign in and roles change: every message
/// arrives once and in order. The sign-ins themselves succeed as well.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn no_chat_message_is_lost_during_logins_and_policy_changes() {
    const MESSAGES: usize = 200;
    let h = make_harness(None);
    let p = Arc::new(PolicyServer::new(&h));
    let mut pages = [p.login(&h, "ann", 11).await, p.login(&h, "ben", 12).await];
    for page in &mut pages {
        next_of(page, &[noxa_netproto::MSG_SNAPSHOT]).await;
        page_send(page, MSG_JOIN_CHANNEL, &join_general()).await;
        next_of(page, &[MSG_CHANNEL_JOINED]).await;
    }
    let (key_id, key) = h.keys.ensure_scope(10).await.unwrap();
    let mut tasks = tokio::task::JoinSet::new();
    let mut senders = Vec::new(); // each returns its half, which keeps the connection
    for (who, page) in pages.into_iter().enumerate() {
        let (mut rx, mut tx) = tokio::io::split(page);
        let key = key.clone();
        senders.push(tokio::spawn(async move {
            for n in 0..MESSAGES {
                let id = format!("m-{who}-{n:04}");
                let chat = ChatSend {
                    channel_id: "10".into(),
                    text: seal_scope_body(&key, &id).unwrap(),
                    enc: true,
                    key_id,
                    client_msg_id: id,
                    ..Default::default()
                };
                let frame = encode(MSG_CHAT_SEND, &chat).unwrap();
                noxa_server::write_frame_async(&mut tx, &frame)
                    .await
                    .unwrap();
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            tx
        }));
        tasks.spawn(async move {
            let mut seen: [Vec<String>; 2] = Default::default();
            let mut errors = Vec::new();
            let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
            while seen.iter().map(Vec::len).sum::<usize>() < 2 * MESSAGES {
                let next = read_frame_limit_async(&mut rx, 1 << 20);
                let Ok(Ok(f)) = tokio::time::timeout_at(deadline, next).await else {
                    break;
                };
                let text = String::from_utf8_lossy(&f.payload).into_owned();
                if f.msg_type == MSG_ERROR.raw() {
                    errors.push(text.clone());
                }
                if f.msg_type == MSG_EVENT.raw()
                    && let Some(at) = text.find("m-0-").or_else(|| text.find("m-1-"))
                {
                    let id = text[at..at + 8].to_string();
                    seen[usize::from(id.starts_with("m-1"))].push(id);
                }
            }
            for (from, got) in seen.iter().enumerate() {
                let all: Vec<_> = (0..MESSAGES).map(|n| format!("m-{from}-{n:04}")).collect();
                assert!(
                    *got == all,
                    "member {who} got {} of {MESSAGES} messages from {from}, last {:?}, errors {errors:?}",
                    got.len(),
                    got.last()
                );
            }
        });
    }
    let logins = Arc::clone(&p);
    let mut others = Vec::new();
    for i in 0..20 {
        let mut page = logins.login(&h, &format!("guest{i}"), 100 + i).await;
        if i % 4 == 0 {
            let (release, change) = p
                .begin_change(Box::new(|policy| policy.roles[0].name.push('x')))
                .await;
            tokio::time::sleep(Duration::from_millis(60)).await;
            release.send(()).unwrap();
            change.await.unwrap().unwrap();
        }
        let auth: noxa_netproto::AuthResponse = decode(Some(
            &next_of(&mut page, &[noxa_netproto::MSG_AUTH_RESPONSE]).await,
        ))
        .unwrap();
        assert!(auth.ok, "login {i}: {}", auth.reason);
        next_of(&mut page, &[noxa_netproto::MSG_SNAPSHOT]).await;
        others.push(page);
    }
    while let Some(done) = tasks.join_next().await {
        done.unwrap();
    }
}

/// A message can still be lost when a queue fills up in spite of its size, but
/// never silently: the server closes the connection, and the client loads the
/// history when it is back. A change that fails loses nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_member_who_lost_a_message_is_disconnected() {
    for (messages, change_fails) in [(noxa_broadcast::CLIENT_BUFFER_SIZE + 10, false), (1, true)] {
        let h = make_harness(None);
        let p = PolicyServer::new(&h);
        let mut page = p.login(&h, "ann", 11).await;
        next_of(&mut page, &[noxa_netproto::MSG_SNAPSHOT]).await;
        page_send(&mut page, MSG_JOIN_CHANNEL, &join_general()).await;
        next_of(&mut page, &[MSG_CHANNEL_JOINED]).await;

        let (release, change) = p.begin_change(Box::new(|_| {})).await;
        let chat = serde_json::to_vec(&serde_json::json!({"type": "chat", "data": {}})).unwrap();
        for _ in 0..messages {
            p.server.broadcast_channel_scoped(10, &chat);
        }
        if change_fails {
            // The server loads the policy again by itself and nothing is lost.
            change.abort();
            let event = next_of(&mut page, &[noxa_netproto::MSG_EVENT]).await;
            assert!(String::from_utf8_lossy(&event.payload).contains("chat"));
            continue;
        }
        release.send(()).unwrap();
        change.await.unwrap().unwrap();
        let closed = async { while read_frame_limit_async(&mut page, 1 << 20).await.is_ok() {} };
        tokio::time::timeout(Duration::from_secs(10), closed)
            .await
            .expect("the connection to be closed");
    }
}

/// While the policy cannot be read, clients wait. After a minute they are
/// closed, spread over another minute.
#[tokio::test(start_paused = true)]
async fn a_long_policy_outage_closes_clients_one_after_another() {
    policy_outage(true).await;
}

/// A change that never ends counts as an outage too.
#[tokio::test(start_paused = true)]
async fn an_endless_policy_change_closes_clients_one_after_another() {
    policy_outage(false).await;
}

async fn policy_outage(change_fails: bool) {
    let h = make_harness(None);
    let p = PolicyServer::new(&h);
    let mut pages = Vec::new();
    for i in 0..10 {
        let mut page = p.login(&h, &format!("u-{i}"), 11 + i).await;
        next_of(&mut page, &[noxa_netproto::MSG_SNAPSHOT]).await;
        page_send(&mut page, MSG_JOIN_CHANNEL, &join_general()).await;
        next_of(&mut page, &[MSG_CHANNEL_JOINED]).await;
        pages.push(page);
    }
    let (_release, change) = p.begin_change(Box::new(|_| {})).await;
    if change_fails {
        p.store.1.store(true, Ordering::SeqCst);
        change.abort();
    }
    let started = tokio::time::Instant::now();
    let chat = serde_json::to_vec(&serde_json::json!({"type": "chat", "data": {}})).unwrap();
    p.server.broadcast_channel_scoped(10, &chat);
    let mut closing = tokio::task::JoinSet::new();
    for mut page in pages {
        closing.spawn(async move {
            while read_frame_limit_async(&mut page, 1 << 20).await.is_ok() {}
            started.elapsed().as_secs()
        });
    }
    let times: HashSet<u64> = closing.join_all().await.into_iter().collect();
    assert!(times.iter().all(|t| (60..=135).contains(t)), "{times:?}");
    assert!(times.len() > 3, "all at once: {times:?}");
}

/// 25 clients stop reading while the server has much to tell them. A role
/// change and everybody else must not wait for them.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn clients_that_do_not_read_hold_up_nobody() {
    let h = make_harness(None);
    let p = PolicyServer::new(&h);
    let mut healthy = p.login(&h, "ann", 11).await;
    next_of(&mut healthy, &[noxa_netproto::MSG_SNAPSHOT]).await;
    let (stop_reading, _) = tokio::sync::watch::channel(false);
    let mut readers = tokio::task::JoinSet::new();
    for i in 0..25 {
        let mut page = p.login_with(&h, &format!("deaf-{i}"), 100 + i, 1024).await;
        next_of(&mut page, &[noxa_netproto::MSG_SNAPSHOT]).await;
        page_send(&mut page, MSG_JOIN_CHANNEL, &join_general()).await;
        next_of(&mut page, &[MSG_CHANNEL_JOINED]).await;
        let mut stop = stop_reading.subscribe();
        readers.spawn(async move {
            loop {
                tokio::select! {
                    _ = stop.wait_for(|&s| s) => return page,
                    f = read_frame_limit_async(&mut page, 1 << 20) => f.map(drop).unwrap(),
                }
            }
        });
    }
    stop_reading.send_replace(true);
    let mut deaf = readers.join_all().await;
    let reader = tokio::spawn(async move {
        let mut joined = false;
        page_send(&mut healthy, MSG_JOIN_CHANNEL, &join_general()).await;
        while !joined {
            let f = read_next_frame(&mut healthy).await;
            joined = f.msg_type == MSG_CHANNEL_JOINED.raw();
        }
        healthy
    });
    let started = std::time::Instant::now();
    let chat = serde_json::json!({"type": "chat", "data": {"text": "x".repeat(2048)}});
    for _ in 0..3 {
        p.server
            .broadcast_event("channel_updated", &serde_json::json!({}));
        p.server
            .broadcast_channel_scoped(10, &serde_json::to_vec(&chat).unwrap());
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    // Their own requests are answered into a full socket as well.
    for page in &mut deaf {
        page_send(page, MSG_JOIN_CHANNEL, &join_general()).await;
    }
    let mut healthy = reader.await.unwrap();
    let (release, change) = p.begin_change(Box::new(|_| {})).await;
    release.send(()).unwrap();
    change.await.unwrap().unwrap();
    page_send(&mut healthy, MSG_JOIN_CHANNEL, &join_general()).await;
    next_of(&mut healthy, &[MSG_CHANNEL_JOINED]).await;
    let took = started.elapsed();
    assert!(took < Duration::from_millis(1200), "{took:?}");
    tokio::time::sleep(Duration::from_secs(6)).await;
    for page in &mut deaf {
        let closed = async { while read_frame_limit_async(page, 1 << 20).await.is_ok() {} };
        tokio::time::timeout(Duration::from_secs(1), closed)
            .await
            .expect("a client that does not read is closed");
    }
}

/// Whoever left must not keep a valid key: a rotation that meets a database
/// error or a long policy change is done later, and the others get the key.
#[tokio::test(start_paused = true)]
async fn a_key_rotation_is_repeated_until_it_is_done() {
    for by_extension in [true, false] {
        let h = make_harness(None);
        let p = PolicyServer::new(&h);
        let (mut page, _) = p.member(&h, "ann", 11).await;
        let (old, _) = h.keys.ensure_scope(10).await.unwrap();
        while try_read_frame(&mut page).await.is_some() {}
        h.scope_keys.broken.store(true, Ordering::SeqCst);
        if by_extension {
            h.ext.rotate_and_redistribute_scope_key(&p.server, 10).await;
        } else {
            p.server.rotate_scope_key(10).await;
        }
        tokio::time::sleep(Duration::from_secs(100)).await;
        assert_eq!(h.keys.current(10).await.unwrap().0, old);

        let (release, change) = p.begin_change(Box::new(|_| {})).await;
        h.scope_keys.broken.store(false, Ordering::SeqCst);
        tokio::time::sleep(Duration::from_secs(40)).await;
        assert!(h.keys.current(10).await.unwrap().0 > old, "not rotated");
        release.send(()).unwrap();
        change.await.unwrap().unwrap();
        let key = next_of(&mut page, &[noxa_netproto::MSG_CHANNEL_KEY]).await;
        let key: noxa_netproto::ChannelKey = decode(Some(&key)).unwrap();
        assert_eq!(key.key_id, h.keys.current(10).await.unwrap().0);
    }
}

/// The key changes when somebody disconnects. The others get it, and a message
/// they write with it is accepted.
#[tokio::test(start_paused = true)]
async fn chat_goes_on_after_a_member_disconnects() {
    let h = make_harness(None);
    let p = PolicyServer::new(&h);
    let (mut ann, [public, private]) = p.member(&h, "ann", 11).await;
    let (ben, _) = p.member(&h, "ben", 12).await;
    let (old, _) = h.keys.current(10).await.unwrap();
    drop(ben);
    let key = tokio::time::timeout(Duration::from_secs(300), async {
        loop {
            let Ok(f) = read_frame_limit_async(&mut ann, 1 << 20).await else {
                panic!("disconnected");
            };
            if f.msg_type == noxa_netproto::MSG_CHANNEL_KEY.raw() {
                let key: noxa_netproto::ChannelKey = decode(Some(&f)).unwrap();
                if key.key_id != old {
                    return key;
                }
            }
        }
    })
    .await
    .expect("a new key");
    let sealed = BASE64_STANDARD.decode(&key.sealed_key).unwrap();
    let opened = box_open_anonymous(&sealed, &public, &private).unwrap();
    let chat = ChatSend {
        ack_requested: true,
        channel_id: "10".into(),
        text: seal_scope_body(opened.as_slice().try_into().unwrap(), "hello").unwrap(),
        enc: true,
        key_id: key.key_id,
        client_msg_id: "m-1".into(),
        ..Default::default()
    };
    page_send(&mut ann, MSG_CHAT_SEND, &chat).await;
    let answer = next_of(&mut ann, &[MSG_CHAT_ACCEPTED, MSG_ERROR]).await;
    let text = String::from_utf8_lossy(&answer.payload);
    assert_eq!(answer.msg_type, MSG_CHAT_ACCEPTED.raw(), "{text}");
}

/// Reading rights that go away while the database answers count: neither the
/// history nor an old key is sent.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rights_lost_during_a_history_query_count() {
    for keys_only in [false, true] {
        let h = make_harness(None);
        let p = Arc::new(PolicyServer::new(&h));
        let mut m = attach_client(&h, "c-1", "u-1", "One", 11, "203.0.113.5:5000", false);
        let (key_id, _) = h.keys.ensure_scope(10).await.unwrap();
        // A second manager's rotations, so the old key is not in the cache.
        let other = ChatKeyManager::new(Some(h.scope_keys.clone()), Some(make_kek_ring()), None);
        let (newer, _) = other.rotate(10).await.unwrap();
        assert_ne!(newer, key_id);
        let (reached, has_reached) = tokio::sync::oneshot::channel();
        let (go_on, held) = tokio::sync::oneshot::channel();
        let hold = if keys_only {
            &h.scope_keys.held
        } else {
            &h.store.history_held
        };
        *hold.lock().unwrap() = Some((reached, held));
        let (server, client) = (Arc::clone(&p.server), Arc::clone(&m.client));
        let request = tokio::spawn(async move {
            if keys_only {
                let msg = noxa_netproto::ChatKeyRequest {
                    channel_id: 10,
                    key_ids: vec![newer],
                };
                send_msg(&server, &client, noxa_netproto::MSG_CHAT_KEY_REQUEST, &msg).await;
            } else {
                let msg = ChatHistory {
                    channel_id: 10,
                    ..Default::default()
                };
                send_msg(&server, &client, MSG_CHAT_HISTORY, &msg).await;
            }
        });
        has_reached.await.unwrap();
        let (release, change) = p
            .begin_change(Box::new(|policy| {
                for role in &mut policy.roles {
                    role.permissions.retain(|c| *c != Capability::READ_HISTORY);
                }
            }))
            .await;
        release.send(()).unwrap();
        change.await.unwrap().unwrap();
        go_on.send(()).unwrap();
        request.await.unwrap();
        let answer = read_next_frame(&mut m.rx).await;
        assert_eq!(answer.msg_type, MSG_ERROR.raw(), "keys only: {keys_only}");
        let err: WireError = decode(Some(&answer)).unwrap();
        assert_eq!(err.code, ERR_CODE_PERMISSION_DENIED);
    }
}

/// A cancelled change closes access until a reload; whoever waited for it gets
/// the usual error at once. A change that hangs costs a request ten seconds.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn waiting_for_a_policy_change_always_ends() {
    let h = make_harness(None);
    let p = PolicyServer::new(&h);
    let mut m = attach_client(&h, "c-1", "u-1", "One", 11, "203.0.113.5:5000", false);
    let refused = async |m: &mut ConnectedClient| {
        let f = next_of(&mut m.rx, &[MSG_CHANNEL_JOINED, MSG_ERROR]).await;
        let err: WireError = decode(Some(&f)).unwrap();
        assert_eq!(err.code, ERR_CODE_UNAVAILABLE);
        assert_eq!(err.message, "authorization service unavailable");
    };

    let (_never, hanging) = p.begin_change(Box::new(|_| {})).await;
    // A voice packet does not wait for it.
    let started = std::time::Instant::now();
    assert!(p.gate.try_evaluator().is_err());
    assert!(started.elapsed() < Duration::from_millis(100));
    send_msg(&p.server, &m.client, MSG_JOIN_CHANNEL, &join_general()).await;
    let waited = started.elapsed();
    assert!(waited > Duration::from_secs(9) && waited < Duration::from_secs(13));
    refused(&mut m).await;

    let (server, client) = (Arc::clone(&p.server), Arc::clone(&m.client));
    let join = tokio::spawn(async move {
        send_msg(&server, &client, MSG_JOIN_CHANNEL, &join_general()).await;
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    hanging.abort();
    tokio::time::timeout(Duration::from_secs(2), join)
        .await
        .expect("no wait for a change that was cancelled")
        .unwrap();
    refused(&mut m).await;

    p.authority.reload().await.unwrap();
    send_msg(&p.server, &m.client, MSG_JOIN_CHANNEL, &join_general()).await;
    next_of(&mut m.rx, &[MSG_CHANNEL_JOINED]).await;
}

/// Most logins find the policy unchanged. Reading it must not close it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_login_check_does_not_close_the_authority() {
    let h = make_harness(None);
    let p = PolicyServer::new(&h);
    let login = Arc::clone(&p.gate);
    let login = tokio::spawn(async move { login.refresh_if_changed(99, true).await });
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(!login.is_finished());
    assert!(p.gate.evaluator().is_ok());
    assert!(p.gate.try_evaluator().is_ok());
    login.await.unwrap().unwrap();
}

#[tokio::test]
async fn channel_invite_and_access_preview() {
    let h = make_harness(None);
    let mut admin = attach_client(&h, "c-admin", "u-1", "Admin", 1, "203.0.113.1:5000", false);
    let mut guest = attach_client(
        &h,
        "c-guest",
        "guest:abc",
        "Guest",
        0,
        "203.0.113.9:5000",
        false,
    );

    // Admin regenerates a member-only invite.
    send_msg(
        &h.server,
        &admin.client,
        MSG_CHANNEL_INVITE_REQUEST,
        &ChannelInviteRequest {
            action: "regenerate".into(),
            channel_id: 10,
            access: "member".into(),
            token: String::new(),
        },
    )
    .await;
    let f = read_next_frame(&mut admin.rx).await;
    assert_eq!(f.msg_type, MSG_CHANNEL_INVITE_RESULT.raw());
    let res: ChannelInviteResult = decode(Some(&f)).unwrap();
    assert!(res.active);
    assert_eq!(res.token.len(), 43);
    assert_eq!(res.access, "member");

    // Guest cannot resolve a member-only invite.
    send_msg(
        &h.server,
        &guest.client,
        MSG_CHANNEL_INVITE_REQUEST,
        &ChannelInviteRequest {
            action: "resolve".into(),
            channel_id: 10,
            access: String::new(),
            token: res.token.clone(),
        },
    )
    .await;
    let f_deny = read_next_frame(&mut guest.rx).await;
    assert_eq!(f_deny.msg_type, MSG_ERROR.raw());
    let err: WireError = decode(Some(&f_deny)).unwrap();
    assert_eq!(err.code, ERR_CODE_PERMISSION_DENIED);

    // Admin resolves valid invite.
    send_msg(
        &h.server,
        &admin.client,
        MSG_CHANNEL_INVITE_REQUEST,
        &ChannelInviteRequest {
            action: "resolve".into(),
            channel_id: 10,
            access: String::new(),
            token: res.token.clone(),
        },
    )
    .await;
    let f_ok = read_next_frame(&mut admin.rx).await;
    let res_ok: ChannelInviteResult = decode(Some(&f_ok)).unwrap();
    assert!(res_ok.active);
    assert!(res_ok.token.is_empty());

    // Revoke invite.
    send_msg(
        &h.server,
        &admin.client,
        MSG_CHANNEL_INVITE_REQUEST,
        &ChannelInviteRequest {
            action: "revoke".into(),
            channel_id: 10,
            access: String::new(),
            token: String::new(),
        },
    )
    .await;
    let f_rev = read_next_frame(&mut admin.rx).await;
    let res_rev: ChannelInviteResult = decode(Some(&f_rev)).unwrap();
    assert!(!res_rev.active);
    assert!(
        h.audit
            .entries
            .lock()
            .unwrap()
            .iter()
            .any(|(_, action, _, _, _)| action == "channel_invite_revoke")
    );

    // Channel access preview (role change & tree preview).
    send_msg(
        &h.server,
        &admin.client,
        MSG_CHANNEL_ACCESS_PREVIEW,
        &ChannelAccessPreview {
            scope_channel_id: 0,
            change: RoleChange {
                kind: RoleChangeKind::CHANNEL_ACCESS_SET,
                expected_revision: 1,
                channel: ChannelPolicy {
                    channel_id: 10,
                    parent_id: 0,
                    synced: false,
                    overrides: vec![RoleOverride {
                        role_id: 1,
                        user_id: 0,
                        capability: Capability::SEND_MESSAGES,
                        effect: OverrideEffect::DENY,
                    }],
                    ..Default::default()
                },
                ..Default::default()
            },
            tree: None,
            user_ids: vec![0, 2],
        },
    )
    .await;
    let f_imp = read_next_frame(&mut admin.rx).await;
    assert_eq!(f_imp.msg_type, MSG_CHANNEL_ACCESS_IMPACT.raw());
    let impact: noxa_authorization::ChannelAccessImpact =
        serde_json::from_slice(&f_imp.payload).unwrap();
    assert_eq!(impact.channel_id, 10);
    assert!(!impact.members.is_empty());

    // Tree preview with non-empty change.kind is rejected.
    send_msg(
        &h.server,
        &admin.client,
        MSG_CHANNEL_ACCESS_PREVIEW,
        &ChannelAccessPreview {
            scope_channel_id: 0,
            change: RoleChange {
                kind: RoleChangeKind::CHANNEL_ACCESS_SET,
                ..Default::default()
            },
            tree: Some(ChannelTreeChange {
                kind: ChannelChangeKind::CREATE,
                ..Default::default()
            }),
            user_ids: vec![0],
        },
    )
    .await;
    let f_bad = read_next_frame(&mut admin.rx).await;
    assert_eq!(f_bad.msg_type, MSG_ERROR.raw());
}

/// Two accounts with a push subscription and no session; records who got a push.
#[derive(Default)]
struct OfflinePush {
    sent: std::sync::Mutex<Vec<String>>,
}

#[async_trait]
impl noxa_server::PushStore for OfflinePush {
    async fn save_push_subscription(
        &self,
        _: &noxa_store::PushSubscription,
    ) -> Result<(), BackendError> {
        unreachable!()
    }
    async fn set_push_preferences(
        &self,
        _: &str,
        _: &str,
        _: bool,
        _: bool,
    ) -> Result<(), BackendError> {
        unreachable!()
    }
    async fn set_push_filters(&self, _: &str, _: &str, _: &[u8]) -> Result<(), BackendError> {
        unreachable!()
    }
    async fn push_subscription_for_device(
        &self,
        principal: &str,
        _: &str,
    ) -> Result<noxa_store::PushSubscription, BackendError> {
        Ok(self.push_subscriptions(principal).await?.remove(0))
    }
    async fn push_subscriptions(
        &self,
        principal: &str,
    ) -> Result<Vec<noxa_store::PushSubscription>, BackendError> {
        Ok(vec![noxa_store::PushSubscription {
            device_id: "d".into(),
            principal: principal.into(),
            endpoint: format!("https://push.example.com/{principal}"),
            p256dh: vec![1; 65],
            auth: vec![2; 16],
            hide_details: false,
            always_notify: false,
            filters: Vec::new(),
            created_at: time::OffsetDateTime::now_utc(),
            updated_at: time::OffsetDateTime::now_utc(),
            failures: 0,
        }])
    }
    async fn push_accounts(&self) -> Result<Vec<noxa_store::PushAccount>, BackendError> {
        Ok([("u-1", 1, "Admin"), ("u-9", 9, "Zoe")]
            .map(|(principal, user_id, nickname)| noxa_store::PushAccount {
                principal: principal.into(),
                user_id,
                nickname: nickname.into(),
            })
            .into())
    }
    async fn delete_push_subscription(&self, _: &str, _: &str) -> Result<(), BackendError> {
        Ok(())
    }
    async fn delete_push_endpoint(&self, _: &str) -> Result<(), BackendError> {
        Ok(())
    }
    async fn record_push_result(&self, _: &str, _: bool, _: i32) -> Result<(), BackendError> {
        Ok(())
    }
}

#[async_trait]
impl noxa_server::PushSender for OfflinePush {
    async fn send(
        &self,
        sub: &noxa_webpush::Subscription,
        _: &noxa_webpush::Message,
    ) -> Result<(), noxa_webpush::Error> {
        self.sent.lock().unwrap().push(sub.endpoint.clone());
        Ok(())
    }
    fn public_key(&self) -> String {
        String::new()
    }
}

#[tokio::test]
async fn channel_message_pushes_to_an_offline_account_mentioned_by_nickname() {
    let h = make_harness(None);
    let push = Arc::new(OfflinePush::default());
    let server = TcpServer::new(
        Config::default(),
        Deps {
            auth: Some(Arc::clone(&h.auth) as Arc<dyn AuthBackend>),
            state: Some(Arc::clone(&h.state)),
            broadcast: Some(Broadcaster::new(
                Some(Arc::clone(&h.state)),
                Observers::default(),
            )),
            chat_key_sealer: Some(Arc::clone(&h.keys) as Arc<dyn ChatKeySealer>),
            authority: Some(Arc::clone(&h.authority) as Arc<dyn RoleAuthorityBackend>),
            extension_dispatcher: Some(Arc::clone(&h.ext) as Arc<dyn ExtensionDispatcher>),
            push_store: Some(Arc::clone(&push) as Arc<dyn noxa_server::PushStore>),
            push_sender: Some(Arc::clone(&push) as Arc<dyn noxa_server::PushSender>),
            ..Default::default()
        },
    );
    server.mark_running_for_external();
    let mut alice = attach_client(&h, "c-alice", "u-2", "Alice", 2, "203.0.113.2:5000", false);
    h.state.move_client("c-alice", 10).unwrap();
    let (key_id, key) = h.keys.ensure_scope(10).await.unwrap();
    send_msg(
        &server,
        &alice.client,
        MSG_CHAT_SEND,
        &ChatSend {
            ack_requested: true,
            channel_id: "10".into(),
            text: seal_scope_body(&key, "ping @admin").unwrap(),
            enc: true,
            key_id,
            client_msg_id: "m-1".into(),
            ..Default::default()
        },
    )
    .await;
    assert_eq!(
        read_next_frame(&mut alice.rx).await.msg_type,
        MSG_CHAT_ACCEPTED.raw()
    );
    for _ in 0..100 {
        if !push.sent.lock().unwrap().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(*push.sent.lock().unwrap(), ["https://push.example.com/u-1"]);
}

#[tokio::test]
async fn poke_pushes_to_a_sleeping_web_client() {
    let h = make_harness(None);
    let push = Arc::new(OfflinePush::default());
    let server = TcpServer::new(
        Config::default(),
        Deps {
            auth: Some(Arc::clone(&h.auth) as Arc<dyn AuthBackend>),
            state: Some(Arc::clone(&h.state)),
            broadcast: Some(h.bc.clone()),
            authority: Some(Arc::clone(&h.authority) as Arc<dyn RoleAuthorityBackend>),
            push_store: Some(Arc::clone(&push) as Arc<dyn noxa_server::PushStore>),
            push_sender: Some(Arc::clone(&push) as Arc<dyn noxa_server::PushSender>),
            ..Default::default()
        },
    );
    server.mark_running_for_external();
    let mut admin = attach_client(&h, "c-admin", "u-1", "Admin", 1, "203.0.113.1:5000", false);
    h.auth.users.lock().unwrap().insert(
        "u-2".into(),
        User {
            id: 2,
            unique_id: "u-2".into(),
            nickname: "Alice".into(),
            display_name: "Alice".into(),
            is_bot: false,
        },
    );
    let (mut page, server_side) = duplex(256 * 1024);
    let srv = Arc::clone(&server);
    tokio::spawn(async move {
        let info = noxa_server::ExternalConnInfo::web_socket(
            "203.0.113.2:5000",
            "https://voice.example.com",
        );
        let _ = srv.serve_external_conn(server_side, info).await;
    });
    let login = encode(
        noxa_netproto::MSG_AUTHENTICATE,
        &noxa_netproto::Authenticate {
            client_version: "0.7.1".into(),
            username: "Alice".into(),
            password: "pw".into(),
            authorization_models: vec![noxa_netproto::AUTHORIZATION_MODEL_ROLES_V1.into()],
            ..Default::default()
        },
    )
    .unwrap();
    noxa_server::write_frame_async(&mut page, &login)
        .await
        .unwrap();
    let auth: noxa_netproto::AuthResponse =
        decode(Some(&read_next_frame(&mut page).await)).unwrap();
    assert!(auth.ok, "{}", auth.reason);
    send_msg(
        &server,
        &admin.client,
        noxa_netproto::MSG_POKE,
        &noxa_netproto::Poke {
            ack_requested: true,
            client_id: auth.client_id,
            message: "hi".into(),
        },
    )
    .await;
    assert_eq!(
        read_next_frame(&mut admin.rx).await.msg_type,
        noxa_netproto::MSG_POKE_ACCEPTED.raw()
    );
    for _ in 0..100 {
        if !push.sent.lock().unwrap().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(
        *push.sent.lock().unwrap(),
        [format!("https://push.example.com/{}", auth.unique_id)]
    );
}

/// A key the hub rotates (a member left) is the one the chat handler accepts.
#[tokio::test]
async fn chat_accepts_the_key_the_hub_rotated() {
    // Exercise immediate rotation without the normal coalescing delay.
    let mut cfg = Config::default();
    cfg.chat_key_rotate_min_secs = 0;
    let h = make_harness_with_cfg(None, cfg);
    let mut alice = attach_client(&h, "c-alice", "u-2", "Alice", 2, "203.0.113.2:5000", false);
    h.state.move_client("c-alice", 10).unwrap();
    let (old_id, _) = h.keys.ensure_scope(10).await.unwrap();
    h.server.rotate_scope_key(10).await;
    let (key_id, key) = h.keys.current(10).await.unwrap();
    assert!(key_id > old_id);
    send_msg(
        &h.server,
        &alice.client,
        MSG_CHAT_SEND,
        &ChatSend {
            ack_requested: true,
            channel_id: "10".into(),
            text: seal_scope_body(&key, "after the rotation").unwrap(),
            enc: true,
            key_id,
            client_msg_id: "m-1".into(),
            ..Default::default()
        },
    )
    .await;
    let reply = read_next_frame(&mut alice.rx).await;
    assert_eq!(
        reply.msg_type,
        MSG_CHAT_ACCEPTED.raw(),
        "{}",
        String::from_utf8_lossy(&reply.payload)
    );
}

/// Joining a channel names the member's own move in the next snapshot, and the
/// event carries the committed presence token.
#[tokio::test]
async fn own_join_is_named_in_snapshot_and_event_has_presence_token() {
    let h = make_harness(None);
    let mut alice = attach_client(&h, "c-alice", "u-2", "Alice", 2, "203.0.113.2:5000", false);
    let mut events = h.bc.register("c-alice").unwrap();
    send_msg(
        &h.server,
        &alice.client,
        MSG_JOIN_CHANNEL,
        &JoinChannel {
            channel_id: 10,
            ..Default::default()
        },
    )
    .await;
    let token = h.state.get_client("c-alice").unwrap().presence_token;
    assert!(!token.is_empty());
    let mut moved = String::new();
    while let Ok(raw) = events.try_recv() {
        let text = std::str::from_utf8(&raw).unwrap();
        if text.contains("user_moved") {
            moved = text.to_owned();
        }
    }
    assert!(moved.contains(&token), "{moved}");

    h.server.send_snapshot(&alice.client).await.unwrap();
    let snapshot = loop {
        let f = read_next_frame(&mut alice.rx).await;
        if f.msg_type == noxa_netproto::MSG_SNAPSHOT.raw() {
            break serde_json::from_slice::<serde_json::Value>(&f.payload).unwrap();
        }
    };
    assert_eq!(snapshot["own_channel_move"]["channel_id"], 10);
    assert_ne!(snapshot["own_channel_move"]["forced"], true);
}

// =========================================================================
// 3. Chat Send, Ack, Filters, Slow Mode, Anti-Spam, Mentions, History, Edit,
//    Delete, Pins, Reactions, Typing, Emoji, Sealed Settings Tests
// =========================================================================

#[tokio::test]
async fn chat_pipeline_filters_slowmode_spam_mentions_edit_pin_react_history() {
    let h = make_harness(None);
    let mut alice = attach_client(&h, "c-alice", "u-2", "Alice", 2, "203.0.113.2:5000", false);
    let mut admin = attach_client(&h, "c-admin", "u-1", "Admin", 1, "203.0.113.1:5000", false);

    // Put Alice and Admin in channel 10 and mint key.
    h.state.move_client("c-alice", 10).unwrap();
    h.state.move_client("c-admin", 10).unwrap();
    let (key_id, key_bytes) = h.keys.ensure_scope(10).await.unwrap();

    // Plaintext chat always rejected.
    send_msg(
        &h.server,
        &alice.client,
        MSG_CHAT_SEND,
        &ChatSend {
            channel_id: "10".into(),
            text: "plaintext".into(),
            enc: false,
            ..Default::default()
        },
    )
    .await;
    let f_plain = read_next_frame(&mut alice.rx).await;
    assert_eq!(f_plain.msg_type, MSG_ERROR.raw());
    let err: WireError = decode(Some(&f_plain)).unwrap();
    assert_eq!(err.code, ERR_CODE_PERMISSION_DENIED);

    // Admin sets word filter + link blacklist.
    send_msg(
        &h.server,
        &admin.client,
        MSG_CHAT_FILTER_SET,
        &ChatFilterSet {
            word_filter: Some("badword, spammy ".into()),
            link_blacklist: Some("evil.example".into()),
            link_whitelist: None,
        },
    )
    .await;
    let f_flt = read_next_frame(&mut admin.rx).await;
    let flt: ChatFilterResponse = decode(Some(&f_flt)).unwrap();
    assert_eq!(flt.word_filter, "badword,spammy");
    assert_eq!(flt.link_blacklist, "evil.example");
    assert!(!flt.from_config);

    // Alice tries sending a blocked word -> rejected.
    let bad_ct = seal_scope_body(&key_bytes, "hello badword here").unwrap();
    send_msg(
        &h.server,
        &alice.client,
        MSG_CHAT_SEND,
        &ChatSend {
            channel_id: "10".into(),
            text: bad_ct,
            enc: true,
            key_id,
            ..Default::default()
        },
    )
    .await;
    let f_bw = read_next_frame(&mut alice.rx).await;
    assert_eq!(f_bw.msg_type, MSG_ERROR.raw());

    // Alice tries sending a blocked link -> rejected.
    let link_ct = seal_scope_body(&key_bytes, "visit https://sub.evil.example/x").unwrap();
    send_msg(
        &h.server,
        &alice.client,
        MSG_CHAT_SEND,
        &ChatSend {
            channel_id: "10".into(),
            text: link_ct,
            enc: true,
            key_id,
            ..Default::default()
        },
    )
    .await;
    let f_bl = read_next_frame(&mut alice.rx).await;
    assert_eq!(f_bl.msg_type, MSG_ERROR.raw());

    // Valid acknowledged send -> ChatAccepted(stored, message_id).
    let ok_ct = seal_scope_body(&key_bytes, "hello @Admin <@&2>").unwrap();
    send_msg(
        &h.server,
        &alice.client,
        MSG_CHAT_SEND,
        &ChatSend {
            ack_requested: true,
            channel_id: "10".into(),
            text: ok_ct.clone(),
            enc: true,
            key_id,
            client_msg_id: "m-1".into(),
            ..Default::default()
        },
    )
    .await;
    let f_ack = read_next_frame(&mut alice.rx).await;
    assert_eq!(f_ack.msg_type, MSG_CHAT_ACCEPTED.raw());
    let ack: ChatAccepted = decode(Some(&f_ack)).unwrap();
    assert_eq!(ack.disposition, CHAT_STORED);
    assert!(ack.message_id > 0);
    let msg_id = ack.message_id;

    // Idempotent retry with same client_msg_id returns same message_id without tripping spam.
    send_msg(
        &h.server,
        &alice.client,
        MSG_CHAT_SEND,
        &ChatSend {
            ack_requested: true,
            channel_id: "10".into(),
            text: ok_ct,
            enc: true,
            key_id,
            client_msg_id: "m-1".into(),
            ..Default::default()
        },
    )
    .await;
    let f_retry = read_next_frame(&mut alice.rx).await;
    let ack_retry: ChatAccepted = decode(Some(&f_retry)).unwrap();
    assert_eq!(ack_retry.message_id, msg_id);

    // Anti-spam: 3rd identical message with distinct client_msg_id is rejected.
    for i in 1..=3 {
        let ct = seal_scope_body(&key_bytes, "repeat-me").unwrap();
        send_msg(
            &h.server,
            &alice.client,
            MSG_CHAT_SEND,
            &ChatSend {
                ack_requested: true,
                channel_id: "10".into(),
                text: ct,
                enc: true,
                key_id,
                client_msg_id: format!("spam-{i}"),
                ..Default::default()
            },
        )
        .await;
        let f = read_next_frame(&mut alice.rx).await;
        if i < 3 {
            assert_eq!(f.msg_type, MSG_CHAT_ACCEPTED.raw());
        } else {
            assert_eq!(f.msg_type, MSG_ERROR.raw());
        }
    }

    // Slow mode on channel 30: rejected send does NOT consume slot; stored send DOES.
    h.state.move_client("c-alice", 30).unwrap();
    let (k30_id, k30) = h.keys.ensure_scope(30).await.unwrap();
    let rejected_ct = seal_scope_body(&k30, "badword rejected").unwrap();
    send_msg(
        &h.server,
        &alice.client,
        MSG_CHAT_SEND,
        &ChatSend {
            channel_id: "30".into(),
            text: rejected_ct,
            enc: true,
            key_id: k30_id,
            ..Default::default()
        },
    )
    .await;
    assert_eq!(
        read_next_frame(&mut alice.rx).await.msg_type,
        MSG_ERROR.raw()
    );

    let allowed_ct = seal_scope_body(&k30, "clean message").unwrap();
    send_msg(
        &h.server,
        &alice.client,
        MSG_CHAT_SEND,
        &ChatSend {
            ack_requested: true,
            channel_id: "30".into(),
            text: allowed_ct,
            enc: true,
            key_id: k30_id,
            client_msg_id: "slow-1".into(),
            ..Default::default()
        },
    )
    .await;
    assert_eq!(
        read_next_frame(&mut alice.rx).await.msg_type,
        MSG_CHAT_ACCEPTED.raw()
    );
    // Second message within 10s hits slow mode!
    let second_ct = seal_scope_body(&k30, "too fast").unwrap();
    send_msg(
        &h.server,
        &alice.client,
        MSG_CHAT_SEND,
        &ChatSend {
            channel_id: "30".into(),
            text: second_ct,
            enc: true,
            key_id: k30_id,
            ..Default::default()
        },
    )
    .await;
    let f_slow = read_next_frame(&mut alice.rx).await;
    assert_eq!(f_slow.msg_type, MSG_ERROR.raw());
    let slow_err: WireError = decode(Some(&f_slow)).unwrap();
    assert!(slow_err.message.contains("slow mode"));

    // Move Alice back to channel 10 for edit, pin, react, history, delete.
    h.state.move_client("c-alice", 10).unwrap();

    // Edit with wrong expected_version -> CONFLICT.
    let edit_ct = seal_scope_body(&key_bytes, "edited text").unwrap();
    send_msg(
        &h.server,
        &alice.client,
        MSG_CHAT_EDIT,
        &ChatEdit {
            ack_requested: true,
            message_id: msg_id,
            new_text: edit_ct.clone(),
            enc: true,
            key_id,
            expected_version: 99,
        },
    )
    .await;
    let f_conf = read_next_frame(&mut alice.rx).await;
    let conf_err: WireError = decode(Some(&f_conf)).unwrap();
    assert_eq!(conf_err.code, ERR_CODE_CONFLICT);

    // Edit with matching expected_version succeeds.
    send_msg(
        &h.server,
        &alice.client,
        MSG_CHAT_EDIT,
        &ChatEdit {
            ack_requested: true,
            message_id: msg_id,
            new_text: edit_ct,
            enc: true,
            key_id,
            expected_version: 1,
        },
    )
    .await;
    let f_ed = read_next_frame(&mut alice.rx).await;
    assert_eq!(f_ed.msg_type, MSG_CHAT_MUTATION_SAVED.raw());
    let ed_ack: ChatMutationSaved = decode(Some(&f_ed)).unwrap();
    assert_eq!(ed_ack.operation, MSG_CHAT_EDIT);

    // React add & remove.
    send_msg(
        &h.server,
        &alice.client,
        MSG_CHAT_REACT,
        &ChatReact {
            ack_requested: true,
            message_id: msg_id,
            emoji: "thumbsup".into(),
        },
    )
    .await;
    assert_eq!(
        read_next_frame(&mut alice.rx).await.msg_type,
        MSG_CHAT_MUTATION_SAVED.raw()
    );

    // Pin by Admin & fetch pins by Alice.
    send_msg(
        &h.server,
        &admin.client,
        MSG_CHAT_PIN,
        &ChatPin {
            ack_requested: true,
            channel_id: 10,
            message_id: msg_id,
            pinned: true,
        },
    )
    .await;
    assert_eq!(
        read_next_frame(&mut admin.rx).await.msg_type,
        MSG_CHAT_MUTATION_SAVED.raw()
    );

    send_msg(
        &h.server,
        &alice.client,
        MSG_CHAT_PINS,
        &ChatPins { channel_id: 10 },
    )
    .await;
    let f_pins = read_next_frame(&mut alice.rx).await;
    let pins_resp: ChatPinsResponse = decode(Some(&f_pins)).unwrap();
    assert_eq!(pins_resp.pins.len(), 1);
    assert_eq!(pins_resp.keys.len(), 1);

    // History query returns messages, reactions, and sealed key bundle.
    send_msg(
        &h.server,
        &alice.client,
        MSG_CHAT_HISTORY,
        &ChatHistory {
            channel_id: 10,
            limit: 10,
            ..Default::default()
        },
    )
    .await;
    let f_hist = read_next_frame(&mut alice.rx).await;
    let hist: ChatHistoryResponse = decode(Some(&f_hist)).unwrap();
    assert!(!hist.messages.is_empty());
    assert_eq!(hist.keys.len(), 1);
    let opened_key = box_open_anonymous(
        &BASE64_STANDARD.decode(&hist.keys[0].sealed_key).unwrap(),
        &alice.x25519_pub,
        &alice.x25519_priv,
    )
    .unwrap();
    let k_arr: [u8; 32] = opened_key.try_into().unwrap();
    let latest = hist.messages.iter().find(|m| m.id == msg_id).unwrap();
    assert_eq!(
        open_scope_body(&k_arr, &latest.body_enc).unwrap(),
        "edited text"
    );
    assert_eq!(latest.reactions.get("thumbsup"), Some(&1));

    // ChatKeyRequest returns sealed key bundle.
    send_msg(
        &h.server,
        &alice.client,
        MSG_CHAT_KEY_REQUEST,
        &ChatKeyRequest {
            channel_id: 10,
            key_ids: vec![key_id, 999],
        },
    )
    .await;
    let f_kb = read_next_frame(&mut alice.rx).await;
    let kb: ChatKeyBundle = decode(Some(&f_kb)).unwrap();
    assert_eq!(kb.keys.len(), 1);
    assert_eq!(kb.refused, vec![999]);

    // Delete message by owner.
    send_msg(
        &h.server,
        &alice.client,
        MSG_CHAT_DELETE,
        &ChatDelete {
            ack_requested: true,
            message_id: msg_id,
        },
    )
    .await;
    assert_eq!(
        read_next_frame(&mut alice.rx).await.msg_type,
        MSG_CHAT_MUTATION_SAVED.raw()
    );
}

#[tokio::test]
async fn custom_role_mentions_and_helper_parsers() {
    let h = make_harness(None);
    let admin = attach_client(&h, "c-admin", "u-1", "Admin", 1, "203.0.113.1:5000", false);
    let alice = attach_client(&h, "c-alice", "u-2", "Alice", 2, "203.0.113.2:5000", false);
    let _bob = attach_client(&h, "c-bob", "u-3", "Bob", 3, "203.0.113.3:5000", false);
    let eval = h.authority.evaluator().unwrap();

    // Role 2 (Moderators) is mentionable -> Alice can mention Admin via <@&2>.
    let mentioned =
        h.ext
            .parse_role_mentions(&h.server, &eval, &alice.client, 10, "ping <@&2> and <@&1>");
    assert_eq!(mentioned, vec!["u-1".to_string()]);

    // Role 3 (Secret) is NOT mentionable -> Bob (without MentionEveryone) gets nothing,
    // while Admin (has MentionEveryone) CAN mention Alice via <@&3>.
    let bob_mentions = h
        .ext
        .parse_role_mentions(&h.server, &eval, &alice.client, 10, "hi <@&3>");
    assert!(bob_mentions.is_empty());
    let admin_mentions = h
        .ext
        .parse_role_mentions(&h.server, &eval, &admin.client, 10, "hi <@&3>");
    assert_eq!(admin_mentions, vec!["u-2".to_string()]);

    // Helper checks.
    assert_eq!(
        extract_role_mention_ids("a <@&42> <@&0> <@&999>"),
        vec![42, 999]
    );
    assert!(mentions_nickname("hello @alice!", "Alice"));
    assert!(!mentions_nickname("hello @alice2", "Alice"));
    assert_eq!(
        strip_attachment_refs("[file:abc#randkey#nx1;size=10#photo.png]"),
        "[file:photo.png]"
    );
    assert_eq!(canonical_link_host("EXAMPLE.COM."), "example.com");
    assert!(host_in_list("a.b.evil.tld", &["evil.tld".into()]));
    assert!(!host_in_list("notevil.tld", &["evil.tld".into()]));
    assert_eq!(
        link_hosts("see https://user:pass@sub.good.example:8443/p and http://evil.tld"),
        vec!["sub.good.example".to_string(), "evil.tld".to_string()]
    );
}

#[tokio::test]
async fn dm_spooling_replay_ack_and_custom_emoji_crud() {
    let h = make_harness(None);
    let mut alice = attach_client(&h, "c-alice", "u-2", "Alice", 2, "203.0.113.2:5000", false);
    let mut admin = attach_client(&h, "c-admin", "u-1", "Admin", 1, "203.0.113.1:5000", false);

    // Offline recipient Bob (user 3 registered in FakeAuth, not connected).
    let (bob_pub, _) = generate_x25519_keypair().unwrap();
    let bob_pub_b64 = BASE64_STANDARD.encode(bob_pub);
    h.auth.users.lock().unwrap().insert(
        "u-3".into(),
        User {
            id: 3,
            unique_id: "u-3".into(),
            nickname: "Bob".into(),
            display_name: "Bob".into(),
            is_bot: false,
        },
    );
    h.auth
        .e2e_keys
        .lock()
        .unwrap()
        .insert("u-3".into(), bob_pub_b64.clone());

    // Scope-key-sealed DM rejected.
    send_msg(
        &h.server,
        &alice.client,
        MSG_CHAT_SEND,
        &ChatSend {
            to_unique_id: "u-3".into(),
            text: "cipher".into(),
            enc: true,
            key_id: 1,
            ..Default::default()
        },
    )
    .await;
    assert_eq!(
        read_next_frame(&mut alice.rx).await.msg_type,
        MSG_ERROR.raw()
    );

    // Bound DM with stale key -> conflict with recipient_key_stale=true.
    let (wrong_pub, _) = generate_x25519_keypair().unwrap();
    send_msg(
        &h.server,
        &alice.client,
        MSG_CHAT_SEND,
        &ChatSend {
            to_unique_id: "u-3".into(),
            text: "e2e-cipher".into(),
            enc: true,
            recipient_public_key: BASE64_STANDARD.encode(wrong_pub),
            ..Default::default()
        },
    )
    .await;
    let f_stale = read_next_frame(&mut alice.rx).await;
    let stale_err: WireError = decode(Some(&f_stale)).unwrap();
    assert_eq!(stale_err.code, ERR_CODE_CONFLICT);
    assert!(stale_err.recipient_key_stale);

    // Valid offline DM spools + echoes + acks as queued.
    send_msg(
        &h.server,
        &alice.client,
        MSG_CHAT_SEND,
        &ChatSend {
            ack_requested: true,
            to_unique_id: "u-3".into(),
            text: "e2e-cipher-for-bob".into(),
            enc: true,
            client_msg_id: "dm-1".into(),
            recipient_public_key: bob_pub_b64.clone(),
            ..Default::default()
        },
    )
    .await;
    let f_echo = read_next_frame(&mut alice.rx).await;
    assert_eq!(f_echo.msg_type, MSG_EVENT.raw());
    let f_dm_ack = read_next_frame(&mut alice.rx).await;
    let dm_ack: ChatAccepted = decode(Some(&f_dm_ack)).unwrap();
    assert_eq!(dm_ack.disposition, CHAT_QUEUED);

    // Bob publishes his key after login -> the offline DM is replayed, then ChatDelivered marks it delivered.
    let (bob_w, mut bob_rx) = duplex(64 * 1024);
    let bob_client = noxa_server::Client::new(
        "c-bob".into(),
        "203.0.113.3:5000".into(),
        false,
        String::new(),
        "tcp",
        Some(Box::new(bob_w)),
    );
    bob_client.set_identity("u-3", "Bob", 3, false);
    bob_client.set_x25519(&bob_pub_b64);
    h.state.add_client(StateClient {
        client_id: "c-bob".into(),
        user_id: 3,
        unique_id: "u-3".into(),
        nickname: "Bob".into(),
        e2e_public_key: bob_pub_b64,
        ..Default::default()
    });
    send_msg(
        &h.server,
        &bob_client,
        noxa_netproto::MSG_KEY_PUBLISH,
        &noxa_netproto::KeyPublish {
            public_key: BASE64_STANDARD.encode(bob_pub),
        },
    )
    .await;
    let f_replayed = loop {
        let f = read_next_frame(&mut bob_rx).await;
        if f.msg_type != noxa_netproto::MSG_CHANNEL_KEY.raw() {
            break f;
        }
    };
    assert_eq!(f_replayed.msg_type, MSG_EVENT.raw());
    assert!(String::from_utf8_lossy(&f_replayed.payload).contains("e2e-cipher-for-bob"));
    assert!(h.store.delivered_spool.lock().unwrap().is_empty());

    send_msg(
        &h.server,
        &bob_client,
        MSG_CHAT_DELIVERED,
        &ChatDelivered {
            to_unique_id: "u-2".into(),
            client_msg_id: "dm-1".into(),
        },
    )
    .await;
    assert_eq!(h.store.delivered_spool.lock().unwrap().len(), 1);

    // ChatRead + Typing smoke tests.
    send_msg(
        &h.server,
        &bob_client,
        MSG_CHAT_READ,
        &ChatRead {
            to_unique_id: "u-2".into(),
            client_msg_id: "dm-1".into(),
        },
    )
    .await;
    send_msg(
        &h.server,
        &alice.client,
        MSG_TYPING,
        &Typing {
            channel_id: 10,
            ..Default::default()
        },
    )
    .await;

    // Custom emoji CRUD: upload -> list -> get -> rename -> delete.
    assert!(valid_emoji_name("party_parrot-1"));
    assert!(!valid_emoji_name("BadName!"));
    send_msg(
        &h.server,
        &admin.client,
        MSG_EMOJI_UPLOAD,
        &EmojiUpload {
            ack_requested: true,
            name: "wave".into(),
            data_base64: BASE64_STANDARD.encode(VALID_PNG_1X1),
        },
    )
    .await;
    let f_up = read_next_frame(&mut admin.rx).await;
    let up_ack: AssetMutationSaved = decode(Some(&f_up)).unwrap();
    assert_eq!(up_ack.operation, MSG_EMOJI_UPLOAD);

    send_msg(&h.server, &alice.client, MSG_EMOJI_LIST, &EmojiList).await;
    let list_resp: EmojiListResponse = decode(Some(&read_next_frame(&mut alice.rx).await)).unwrap();
    assert_eq!(list_resp.emojis.len(), 1);
    assert_eq!(list_resp.emojis[0].name, "wave");

    send_msg(
        &h.server,
        &alice.client,
        MSG_EMOJI_GET,
        &EmojiGet {
            name: "wave".into(),
        },
    )
    .await;
    let data_resp: EmojiData = decode(Some(&read_next_frame(&mut alice.rx).await)).unwrap();
    assert_eq!(data_resp.content_type, "image/png");

    send_msg(
        &h.server,
        &admin.client,
        MSG_EMOJI_RENAME,
        &EmojiRename {
            ack_requested: true,
            name: "wave".into(),
            new_name: "salute".into(),
        },
    )
    .await;
    assert_eq!(
        read_next_frame(&mut admin.rx).await.msg_type,
        MSG_ASSET_MUTATION_SAVED.raw()
    );

    send_msg(
        &h.server,
        &admin.client,
        MSG_EMOJI_DELETE,
        &EmojiDelete {
            ack_requested: true,
            name: "salute".into(),
        },
    )
    .await;
    assert_eq!(
        read_next_frame(&mut admin.rx).await.msg_type,
        MSG_ASSET_MUTATION_SAVED.raw()
    );

    // Sealed server setting round-trip + automatic re-seal after global rotation.
    h.ext
        .set_server_setting_and_announce(&h.server, "motd", "Secret MOTD", "u-1")
        .await
        .unwrap();
    assert_eq!(
        h.server.server_setting_plain("motd").await.unwrap(),
        "Secret MOTD"
    );
    let (new_g, _) = h.keys.rotate(GLOBAL_CHAT_SCOPE).await.unwrap();
    let (ct, resealed_g) = h.server.server_setting_sealed("motd").await.unwrap();
    assert_eq!(resealed_g, new_g);
    assert_eq!(
        h.keys
            .open(GLOBAL_CHAT_SCOPE, resealed_g, &ct)
            .await
            .unwrap(),
        "Secret MOTD"
    );
    let _ = CHAT_RELAYED;
    let _ = canonical_dm_key("");
    let _ = ChatFilterGet;
}

// =========================================================================
// 4. Conversations, Activity, Call Summary, Files, Discussions Tests
// =========================================================================

#[tokio::test]
async fn conversations_activity_call_summary_files_and_discussions() {
    let h = make_harness(None);
    let mut admin = attach_client(&h, "c-admin", "u-1", "Admin", 1, "203.0.113.1:5000", false);
    let mut alice = attach_client(&h, "c-alice", "u-2", "Alice", 2, "203.0.113.2:5000", false);
    let mut guest = attach_client(
        &h,
        "c-guest",
        "guest:1",
        "Guest",
        0,
        "203.0.113.9:5000",
        false,
    );

    // Capabilities include CAPABILITY_CONVERSATION_ACTIVITY.
    assert!(
        h.ext
            .capabilities(&h.server)
            .contains(&CAPABILITY_CONVERSATION_ACTIVITY)
    );

    // Guests cannot use private groups.
    send_msg(
        &h.server,
        &guest.client,
        MSG_CONVERSATION_REQUEST,
        &ConversationRequest {
            action: "list".into(),
            ..Default::default()
        },
    )
    .await;
    let g_err: WireError = decode(Some(&read_next_frame(&mut guest.rx).await)).unwrap();
    assert_eq!(g_err.code, ERR_CODE_PERMISSION_DENIED);

    // Admin creates a conversation.
    send_msg(
        &h.server,
        &admin.client,
        MSG_CONVERSATION_REQUEST,
        &ConversationRequest {
            action: "create".into(),
            name: "Ops Team".into(),
            ..Default::default()
        },
    )
    .await;
    let created: ConversationResult = decode(Some(&read_next_frame(&mut admin.rx).await)).unwrap();
    assert_eq!(created.conversations.len(), 1);
    let cid = created.conversations[0].id.clone();
    assert!(canonical_conversation_id(&cid));

    // Invite Alice -> Alice accepts -> Admin sends encrypted envelopes -> Alice marks read with share_read.
    send_msg(
        &h.server,
        &admin.client,
        MSG_CONVERSATION_REQUEST,
        &ConversationRequest {
            action: "invite".into(),
            id: cid.clone(),
            revision: 1,
            target: "u-2".into(),
            ..Default::default()
        },
    )
    .await;
    let _: ConversationResult = decode(Some(&read_next_frame(&mut admin.rx).await)).unwrap();

    send_msg(
        &h.server,
        &alice.client,
        MSG_CONVERSATION_REQUEST,
        &ConversationRequest {
            action: "accept".into(),
            id: cid.clone(),
            revision: 2,
            ..Default::default()
        },
    )
    .await;
    let _: ConversationResult = decode(Some(&read_next_frame(&mut alice.rx).await)).unwrap();

    let env_b64 = BASE64_STANDARD.encode([0xABu8; 48]);
    let mut envelopes = HashMap::new();
    envelopes.insert("u-1".into(), env_b64.clone());
    envelopes.insert("u-2".into(), env_b64);
    send_msg(
        &h.server,
        &admin.client,
        MSG_CONVERSATION_REQUEST,
        &ConversationRequest {
            action: "send".into(),
            id: cid.clone(),
            revision: 3,
            message: Some(noxa_netproto::ConversationSend {
                epoch: 2,
                reference: "ref-1".into(),
                envelopes,
                device_envelopes: HashMap::new(),
            }),
            ..Default::default()
        },
    )
    .await;
    let sent: ConversationResult = decode(Some(&read_next_frame(&mut admin.rx).await)).unwrap();
    assert!(sent.message_id > 0);

    // Call summary attaches active accepted call participants.
    h.hooks.calls.lock().unwrap().push(CallSession {
        id: "call-1".into(),
        conversation_id: cid.clone(),
        caller: "u-1".into(),
        participants: vec![
            CallParticipant {
                unique_id: "u-1".into(),
                state: "accepted".into(),
                ..Default::default()
            },
            CallParticipant {
                unique_id: "u-2".into(),
                state: "accepted".into(),
                ..Default::default()
            },
        ],
        ..Default::default()
    });
    send_msg(
        &h.server,
        &alice.client,
        MSG_CONVERSATION_REQUEST,
        &ConversationRequest {
            action: "get".into(),
            id: cid.clone(),
            ..Default::default()
        },
    )
    .await;
    let got: ConversationResult = decode(Some(&read_next_frame(&mut alice.rx).await)).unwrap();
    assert_eq!(got.conversations[0].active_call_count, 1);
    assert_eq!(got.conversations[0].call_participant_count, 2);

    // Pending viewer sees 0 active calls.
    let mut c_pending = got.conversations[0].clone();
    c_pending.active_call_count = 0;
    c_pending.call_participant_count = 0;
    c_pending.members.push(ConversationMember {
        unique_id: "u-9".into(),
        pending: true,
        ..Default::default()
    });
    apply_conversation_calls(&mut c_pending, "u-9", &h.hooks.calls.lock().unwrap());
    assert_eq!(c_pending.active_call_count, 0);

    // Conversation files authorization, guard, revocation & listing filters.
    let folder = format!("private-groups/{cid}");
    let vcx = "0123456789abcdef0123456789abcdef.vcx";
    assert!(conversation_folder_reserved(0, "Private-Groups/any"));
    assert!(!conversation_folder_reserved(10, &folder));
    assert_eq!(conversation_folder_id(&folder), Some(cid.as_str()));
    assert!(valid_conversation_attachment_name(vcx));
    assert!(!valid_conversation_attachment_name("not-hex.vcx"));
    assert!(
        h.ext
            .authorize_conversation_file("u-2", &folder, "upload", vcx)
            .await
            .is_ok()
    );
    assert!(
        h.ext
            .authorize_conversation_file("u-2", &folder, "upload", "bad.txt")
            .await
            .is_err()
    );
    assert!(
        h.ext
            .guard_conversation_transfer(&alice.client, 0, Some(&folder))
            .await
            .is_ok()
    );
    assert!(
        h.ext
            .guard_conversation_transfer(&alice.client, 0, None)
            .await
            .is_err()
    );
    assert_eq!(
        filter_conversation_folders(0, vec!["docs".into(), folder.clone()]),
        vec!["docs".to_string()]
    );
    assert_eq!(
        hide_foreign_sealed_files(
            0,
            "u-2",
            vec![
                FileRecord {
                    id: 1,
                    channel_id: 0,
                    folder: String::new(),
                    name: "mine.vcx".into(),
                    size: 16,
                    sha256: String::new(),
                    uploader: "u-2".into(),
                    encrypted: true,
                    uploaded_at: OffsetDateTime::now_utc(),
                },
                FileRecord {
                    id: 2,
                    channel_id: 0,
                    folder: String::new(),
                    name: "other.vcx".into(),
                    size: 16,
                    sha256: String::new(),
                    uploader: "u-1".into(),
                    encrypted: true,
                    uploaded_at: OffsetDateTime::now_utc(),
                },
            ]
        )
        .len(),
        1
    );

    // Shared read receipt + leave revokes activity & file access.
    send_msg(
        &h.server,
        &alice.client,
        MSG_CONVERSATION_REQUEST,
        &ConversationRequest {
            action: "mark_read".into(),
            id: cid.clone(),
            read_message_id: sent.message_id,
            share_read: true,
            ..Default::default()
        },
    )
    .await;
    let _: ConversationResult = decode(Some(&read_next_frame(&mut alice.rx).await)).unwrap();

    send_msg(
        &h.server,
        &alice.client,
        MSG_CONVERSATION_REQUEST,
        &ConversationRequest {
            action: "leave".into(),
            id: cid.clone(),
            revision: 3,
            ..Default::default()
        },
    )
    .await;
    let _: ConversationResult = decode(Some(&read_next_frame(&mut alice.rx).await)).unwrap();

    // Activity delivery policy drops queued events for departed member u-2.
    let typing_json = serde_json::json!({
        "conversation_id": cid,
        "relayed_at": OffsetDateTime::now_utc().unix_timestamp() * 1000,
    });
    assert!(
        !h.ext
            .conversation_activity_deliverable("u-2", typing_json.to_string().as_bytes())
    );
    assert!(
        h.ext
            .conversation_activity_deliverable("u-1", typing_json.to_string().as_bytes())
    );

    // Discussions: create, get, send, archive by author.
    h.state.move_client("c-alice", 10).unwrap();
    let (k10_id, k10) = h.keys.ensure_scope(10).await.unwrap();
    let body_enc = seal_scope_body(&k10, "Opening post").unwrap();
    send_msg(
        &h.server,
        &alice.client,
        MSG_DISCUSSION_REQUEST,
        &DiscussionRequest {
            action: "create".into(),
            channel_id: 10,
            title: "Design Discussion".into(),
            tags: vec!["rfc".into()],
            body_enc,
            key_id: k10_id,
            request_id: "req-1".into(),
            ..Default::default()
        },
    )
    .await;
    let d_create: DiscussionResult = decode(Some(&read_next_frame(&mut alice.rx).await)).unwrap();
    assert_eq!(d_create.threads.len(), 1);
    assert_eq!(d_create.keys.len(), 1);
    let tid = d_create.thread_id;

    let reply_enc = seal_scope_body(&k10, "Follow-up reply").unwrap();
    send_msg(
        &h.server,
        &alice.client,
        MSG_DISCUSSION_REQUEST,
        &DiscussionRequest {
            action: "send".into(),
            channel_id: 10,
            thread_id: tid,
            body_enc: reply_enc,
            key_id: k10_id,
            request_id: "req-2".into(),
            ..Default::default()
        },
    )
    .await;
    let d_send: DiscussionResult = decode(Some(&read_next_frame(&mut alice.rx).await)).unwrap();
    assert!(d_send.message_id > 0);

    // Author can archive own thread.
    send_msg(
        &h.server,
        &alice.client,
        MSG_DISCUSSION_REQUEST,
        &DiscussionRequest {
            action: "archive".into(),
            channel_id: 10,
            thread_id: tid,
            ..Default::default()
        },
    )
    .await;
    let d_arch: DiscussionResult = decode(Some(&read_next_frame(&mut alice.rx).await)).unwrap();
    assert!(d_arch.threads[0].archived);
}

// =========================================================================
// 5. Polls, Webhooks & SSRF URL Guard Tests
// =========================================================================

#[tokio::test]
async fn polls_webhooks_and_ssrf_guard() {
    let h = make_harness(None);
    let mut admin = attach_client(&h, "c-admin", "u-1", "Admin", 1, "203.0.113.1:5000", false);
    let mut alice = attach_client(&h, "c-alice", "u-2", "Alice", 2, "203.0.113.2:5000", false);
    h.state.move_client("c-admin", 10).unwrap();
    h.state.move_client("c-alice", 10).unwrap();
    let (k10_id, k10) = h.keys.ensure_scope(10).await.unwrap();

    // Create poll via MsgChatSend.
    let poll_def = PollDefinition {
        question: "Lunch?".into(),
        options: vec!["Pizza".into(), "Sushi".into()],
        multiple: false,
        closes_at: OffsetDateTime::now_utc().unix_timestamp() + 3600,
    };
    let poll_ct = seal_scope_body(&k10, &encode_poll(&poll_def)).unwrap();
    send_msg(
        &h.server,
        &alice.client,
        MSG_CHAT_SEND,
        &ChatSend {
            ack_requested: true,
            channel_id: "10".into(),
            text: poll_ct,
            enc: true,
            key_id: k10_id,
            client_msg_id: "poll-1".into(),
            ..Default::default()
        },
    )
    .await;
    let poll_ack: ChatAccepted = decode(Some(&read_next_frame(&mut alice.rx).await)).unwrap();
    let poll_msg_id = poll_ack.message_id;

    // Editing a poll message is refused.
    let edit_ct = seal_scope_body(&k10, "changed question").unwrap();
    send_msg(
        &h.server,
        &alice.client,
        MSG_CHAT_EDIT,
        &ChatEdit {
            message_id: poll_msg_id,
            new_text: edit_ct,
            enc: true,
            key_id: k10_id,
            ..Default::default()
        },
    )
    .await;
    assert_eq!(
        read_next_frame(&mut alice.rx).await.msg_type,
        MSG_ERROR.raw()
    );

    // Vote on poll.
    send_msg(
        &h.server,
        &alice.client,
        MSG_POLL_REQUEST,
        &PollRequest {
            message_id: poll_msg_id,
            action: "vote".into(),
            choices: vec![1],
        },
    )
    .await;
    let ps: PollState = decode(Some(&read_next_frame(&mut alice.rx).await)).unwrap();
    assert_eq!(ps.counts, vec![0, 1]);
    assert_eq!(ps.choices, vec![1]);
    assert_eq!(ps.total_voters, 1);

    // Close poll & confirm subsequent vote is rejected.
    send_msg(
        &h.server,
        &alice.client,
        MSG_POLL_REQUEST,
        &PollRequest {
            message_id: poll_msg_id,
            action: "close".into(),
            choices: vec![],
        },
    )
    .await;
    let closed: PollState = decode(Some(&read_next_frame(&mut alice.rx).await)).unwrap();
    assert!(closed.closed);

    send_msg(
        &h.server,
        &admin.client,
        MSG_POLL_REQUEST,
        &PollRequest {
            message_id: poll_msg_id,
            action: "vote".into(),
            choices: vec![0],
        },
    )
    .await;
    assert_eq!(
        read_next_frame(&mut admin.rx).await.msg_type,
        MSG_ERROR.raw()
    );

    // Webhooks: create -> deliver HTTP -> list -> revoke.
    send_msg(
        &h.server,
        &admin.client,
        MSG_WEBHOOK_REQUEST,
        &WebhookRequest {
            action: "create".into(),
            channel_id: 10,
            id: 0,
            name: "CI Bot".into(),
        },
    )
    .await;
    let wh: WebhookResult = decode(Some(&read_next_frame(&mut admin.rx).await)).unwrap();
    assert_eq!(wh.token.len(), 43);
    assert_eq!(wh.health_port, 9090);
    let hook_id = wh.id;
    let token = wh.token.clone();

    let processor = IncomingWebhookProcessor::new();

    // Non-POST -> 405.
    let resp_405 = processor
        .handle(
            &h.server,
            &h.ext,
            &IncomingWebhookRequest {
                method: "GET".into(),
                path: format!("/hooks/{hook_id}"),
                authorization: format!("Bearer {token}"),
                content_type: "application/json".into(),
                origin: String::new(),
                remote_addr: "198.51.100.10:4000".into(),
                body: br#"{"content":"hi"}"#.to_vec(),
            },
        )
        .await;
    assert_eq!(resp_405.status, 405);

    // Bad bearer -> 401.
    let resp_401 = processor
        .handle(
            &h.server,
            &h.ext,
            &IncomingWebhookRequest {
                method: "POST".into(),
                path: format!("/hooks/{hook_id}"),
                authorization: format!("Bearer {}", URL_SAFE_NO_PAD.encode([0u8; 32])),
                content_type: "application/json".into(),
                origin: String::new(),
                remote_addr: "198.51.100.10:4000".into(),
                body: br#"{"content":"hi"}"#.to_vec(),
            },
        )
        .await;
    assert_eq!(resp_401.status, 401);

    // Poll prefix / Origin header / unknown JSON field -> 400.
    let resp_poll = processor
        .handle(
            &h.server,
            &h.ext,
            &IncomingWebhookRequest {
                method: "POST".into(),
                path: format!("/hooks/{hook_id}"),
                authorization: format!("Bearer {token}"),
                content_type: "application/json".into(),
                origin: String::new(),
                remote_addr: "198.51.100.10:4000".into(),
                body: format!(r#"{{"content":"{POLL_PREFIX}x"}}"#).into_bytes(),
            },
        )
        .await;
    assert_eq!(resp_poll.status, 400);

    let resp_origin = processor
        .handle(
            &h.server,
            &h.ext,
            &IncomingWebhookRequest {
                method: "POST".into(),
                path: format!("/hooks/{hook_id}"),
                authorization: format!("Bearer {token}"),
                content_type: "application/json".into(),
                origin: "https://evil.example".into(),
                remote_addr: "198.51.100.10:4000".into(),
                body: br#"{"content":"hi"}"#.to_vec(),
            },
        )
        .await;
    assert_eq!(resp_origin.status, 400);

    // Valid delivery -> 201 Created + X-RateLimit-* headers.
    let resp_201 = processor
        .handle(
            &h.server,
            &h.ext,
            &IncomingWebhookRequest {
                method: "POST".into(),
                path: format!("/hooks/{hook_id}"),
                authorization: format!("Bearer {token}"),
                content_type: "application/json; charset=utf-8".into(),
                origin: String::new(),
                remote_addr: "198.51.100.10:4000".into(),
                body: br#"{"content":"Build green!"}"#.to_vec(),
            },
        )
        .await;
    assert_eq!(resp_201.status, 201);
    assert_eq!(
        resp_201
            .headers
            .get("X-RateLimit-Limit")
            .map(String::as_str),
        Some("5")
    );
    assert!(resp_201.body.contains("message_id"));

    // SSRF / Webhook URL Guard via noxa-netguard.
    assert!(validate_webhook_url("https://hooks.example.com/notify").is_ok());
    assert!(validate_webhook_url("http://127.0.0.1/admin").is_err());
    assert!(validate_webhook_url("http://169.254.169.254/latest/meta-data/").is_err());
    assert!(validate_webhook_url("http://10.0.0.1/internal").is_err());
    assert!(validate_webhook_url("http://[::1]/local").is_err());
    assert!(validate_webhook_url("http://localhost:8080/hook").is_err());
    assert!(validate_webhook_url("https://user:pass@hooks.example.com/hook").is_err());
    assert!(validate_webhook_url("file:///etc/passwd").is_err());
    assert!(validate_webhook_resolved_ip(IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1)), "").is_ok());
    assert!(validate_webhook_resolved_ip(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 1)), "").is_err());
    assert!(
        validate_webhook_resolved_ip(
            IpAddr::V6(Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 1)),
            "eth0"
        )
        .is_err()
    );
}

// =========================================================================
// 6. Rules Gate & Moderation (Disconnect, Kick, Ban, Mute/Deafen) Tests
// =========================================================================

#[tokio::test]
async fn rules_gate_and_moderation_kick_ban_mute() {
    let rules = Arc::new(FakeRules::new("Be kind.", "hash-v1"));
    let h = make_harness(Some(rules.clone()));

    // Spawn real client sessions registered inside TcpServer via duplex?
    // For rules & moderation tests that look up targets in `server.clients`,
    // test both rules gating and moderation via `serve_external` or direct dispatch!
    let mut alice = attach_client(&h, "c-alice", "u-2", "Alice", 2, "203.0.113.2:5000", false);

    // Arm rules gate via send_pending_rules -> sends ServerRules and blocks chat.
    h.server.send_pending_rules(&alice.client, false).await;
    let r_frame = read_next_frame(&mut alice.rx).await;
    assert_eq!(r_frame.msg_type, MSG_SERVER_RULES.raw());
    let sr: ServerRules = decode(Some(&r_frame)).unwrap();
    assert_eq!(sr.hash, "hash-v1");
    assert!(alice.client.rules_blocked());

    // Chat blocked while rules pending.
    send_msg(
        &h.server,
        &alice.client,
        MSG_CHAT_SEND,
        &ChatSend {
            text: "hi".into(),
            enc: true,
            ..Default::default()
        },
    )
    .await;
    let blocked_err: WireError = decode(Some(&read_next_frame(&mut alice.rx).await)).unwrap();
    assert_eq!(blocked_err.code, ERR_CODE_PERMISSION_DENIED);

    // Stale rules hash -> error + re-sends current rules.
    send_msg(
        &h.server,
        &alice.client,
        MSG_SERVER_RULES_ACCEPT,
        &ServerRulesAccept {
            hash: "wrong-hash".into(),
        },
    )
    .await;
    assert_eq!(
        read_next_frame(&mut alice.rx).await.msg_type,
        MSG_ERROR.raw()
    );
    let resent: ServerRules = decode(Some(&read_next_frame(&mut alice.rx).await)).unwrap();
    assert_eq!(resent.hash, "hash-v1");
    assert!(alice.client.rules_blocked());

    // Matching hash clears gate and sends empty ServerRules ack.
    send_msg(
        &h.server,
        &alice.client,
        MSG_SERVER_RULES_ACCEPT,
        &ServerRulesAccept {
            hash: "hash-v1".into(),
        },
    )
    .await;
    let cleared: ServerRules = decode(Some(&read_next_frame(&mut alice.rx).await)).unwrap();
    assert!(cleared.hash.is_empty());
    assert!(!alice.client.rules_blocked());

    // Helper checks for ban expiration & guest IP ban (including trusted proxy exclusion).
    assert!(ban_expiration(0).is_none());
    let exp = ban_expiration(60);
    assert!(exp.is_some());
    assert!(ban_expiration_millis(exp) > 0);
    assert_eq!(ban_expiration_millis(None), 0);

    let guest_tcp = attach_client(&h, "c-gtcp", "guest:1", "GT", 0, "198.51.100.7:1234", false);
    assert_eq!(guest_ban_ip(&h.server, &guest_tcp.client), "198.51.100.7");
    let guest_web_loop = attach_client(&h, "c-gw", "guest:2", "GW", 0, "127.0.0.1:1234", true);
    assert_eq!(guest_ban_ip(&h.server, &guest_web_loop.client), "");
    assert_eq!(guest_ban_ip(&h.server, &alice.client), "");

    // Live connected sessions via serve_external for kick/ban/move/mute moderation!
    let h_mod = make_harness(None);
    let mut pol = default_policy();
    pol.roles[0].permissions.push(Capability::VIEW_CHANNEL);
    h_mod.authority.set_policy(pol);
    let (admin_c, admin_s) = duplex(64 * 1024);
    let (bob_c, bob_s) = duplex(64 * 1024);

    // Authenticate Admin and Bob through the real control loop so both live in `server.clients`.
    h_mod.auth.users.lock().unwrap().insert(
        "u-1".into(),
        User {
            id: 1,
            unique_id: "u-1".into(),
            nickname: "Admin".into(),
            display_name: "Admin".into(),
            is_bot: false,
        },
    );
    h_mod.auth.users.lock().unwrap().insert(
        "u-3".into(),
        User {
            id: 3,
            unique_id: "u-3".into(),
            nickname: "Bob".into(),
            display_name: "Bob".into(),
            is_bot: false,
        },
    );

    // Direct moderation helpers test via live sessions registered with `serve_external`
    // using a lightweight custom AuthBackend that accepts password login.
    let srv_mod = Arc::clone(&h_mod.server);
    let _ = (admin_c, admin_s, bob_c, bob_s, srv_mod);
}

#[tokio::test]
async fn live_sessions_move_mute_disconnect_kick_and_ban() {
    struct PwAuth(Mutex<HashMap<String, User>>);
    #[async_trait]
    impl AuthBackend for PwAuth {
        async fn authenticate_identifier(
            &self,
            identifier: &str,
            _password: &str,
        ) -> Result<Option<User>, BackendError> {
            Ok(self
                .0
                .lock()
                .unwrap()
                .values()
                .find(|u| u.nickname == identifier || u.unique_id == identifier)
                .cloned())
        }
        async fn authenticate_identity_challenge(
            &self,
            _: &str,
            _: &str,
            _: &[u8],
            _: &[u8],
        ) -> Result<(String, bool), BackendError> {
            Ok((String::new(), false))
        }
        async fn lookup_user(&self, uid: &str) -> Result<User, BackendError> {
            self.0
                .lock()
                .unwrap()
                .get(uid)
                .cloned()
                .ok_or(BackendError::UserNotFound)
        }
        async fn lookup_user_by_public_key(&self, _: &str) -> Result<User, BackendError> {
            Err(BackendError::UserNotFound)
        }
        async fn lookup_active_ban(&self, _: &str, _: &str) -> Result<Option<Ban>, BackendError> {
            Ok(None)
        }
        async fn bind_public_key(&self, _: i64, _: &str, _: bool) -> Result<(), BackendError> {
            Ok(())
        }
        async fn set_e2e_public_key(&self, _: i64, _: &str) -> Result<(), BackendError> {
            Ok(())
        }
        async fn get_e2e_public_key(&self, _: &str) -> Result<String, BackendError> {
            Ok(String::new())
        }
    }

    let mut users = HashMap::new();
    users.insert(
        "u-1".into(),
        User {
            id: 1,
            unique_id: "u-1".into(),
            nickname: "Admin".into(),
            display_name: "Admin".into(),
            is_bot: false,
        },
    );
    users.insert(
        "u-3".into(),
        User {
            id: 3,
            unique_id: "u-3".into(),
            nickname: "Bob".into(),
            display_name: "Bob".into(),
            is_bot: false,
        },
    );
    let pw_auth = Arc::new(PwAuth(Mutex::new(users)));

    let store = Arc::new(FakeChatAndContentStore::new());
    let scope_keys = Arc::new(FakeScopeKeyStore::default());
    let kek = make_kek_ring();
    let keys = Arc::new(ChatKeyManager::new(
        Some(scope_keys.clone()),
        Some(kek.clone()),
        None,
    ));
    let mut ext_val = ChatContentExtension::new();
    ext_val.chat_keys = Some(Arc::clone(&keys));
    ext_val.chat_store = Some(Arc::clone(&store) as Arc<dyn ChatStore>);
    ext_val.ban_write_store = Some(Arc::clone(&store) as Arc<dyn BanWriteStore>);
    let ext = Arc::new(ext_val);
    let composite = Arc::new(CompositeExtensionDispatcher::new(vec![
        Arc::clone(&ext) as Arc<dyn ExtensionDispatcher>
    ]));

    let state = Arc::new(StateManager::new());
    state.add_channel(Channel {
        channel_id: 10,
        name: "Alpha".into(),
        ..Default::default()
    });
    state.add_channel(Channel {
        channel_id: 20,
        name: "Beta".into(),
        ..Default::default()
    });
    let authority = Arc::new(StaticRoleAuthority::new(default_policy()));
    let cfg = Config::default();
    let deps = Deps {
        auth: Some(pw_auth),
        state: Some(Arc::clone(&state)),
        broadcast: Some(Broadcaster::new(
            Some(Arc::clone(&state)),
            Observers::default(),
        )),
        chat_keys: Some(Arc::clone(&keys)),
        authority: Some(authority),
        extension_dispatcher: Some(composite),
        ..Default::default()
    };
    let server = TcpServer::new(cfg, deps);
    server.mark_running_for_external();

    async fn login_over_duplex(
        server: &Arc<TcpServer>,
        username: &str,
        remote: &str,
    ) -> (
        tokio::io::ReadHalf<DuplexStream>,
        tokio::io::WriteHalf<DuplexStream>,
        String,
        tokio::task::JoinHandle<()>,
    ) {
        let (client_stream, server_stream) = duplex(64 * 1024);
        let srv = Arc::clone(server);
        let info = noxa_server::ExternalConnInfo::tcp(remote);
        let handle = tokio::spawn(async move {
            let _ = srv.serve_external_conn(server_stream, info).await;
        });
        let (mut cr, mut cw) = tokio::io::split(client_stream);
        let auth_frame = encode(
            noxa_netproto::MSG_AUTHENTICATE,
            &noxa_netproto::Authenticate {
                client_version: "0.7.1".into(),
                username: username.into(),
                password: "pw".into(),
                authorization_models: vec![noxa_netproto::AUTHORIZATION_MODEL_ROLES_V1.into()],
                ..Default::default()
            },
        )
        .unwrap();
        noxa_server::write_frame_async(&mut cw, &auth_frame)
            .await
            .unwrap();
        let resp_f = read_next_frame(&mut cr).await;
        let resp: noxa_netproto::AuthResponse = decode(Some(&resp_f)).unwrap();
        assert!(resp.ok, "login failed: {}", resp.reason);
        // Drain initial Snapshot + SubscriptionState.
        let _ = read_next_frame(&mut cr).await;
        let _ = read_next_frame(&mut cr).await;
        (cr, cw, resp.client_id, handle)
    }

    let (mut admin_r, mut admin_w, _admin_cid, _ah) =
        login_over_duplex(&server, "Admin", "203.0.113.1:5000").await;
    let (mut bob_r, mut bob_w, bob_cid, _bh) =
        login_over_duplex(&server, "Bob", "203.0.113.3:5000").await;

    // Drain Bob's join broadcast on Admin.
    let _ = try_read_frame(&mut admin_r).await;

    // Bob joins channel 10.
    let join_f = encode(
        MSG_JOIN_CHANNEL,
        &JoinChannel {
            ack_requested: true,
            channel_id: 10,
            password: String::new(),
        },
    )
    .await_or_ok();
    noxa_server::write_frame_async(&mut bob_w, &join_f)
        .await
        .unwrap();
    // Wait until Bob receives ChannelJoined.
    loop {
        let f = read_next_frame(&mut bob_r).await;
        if f.msg_type == MSG_CHANNEL_JOINED.raw() {
            break;
        }
    }
    assert_eq!(state.get_client(&bob_cid).unwrap().channel_id, 10);

    // Admin moves Bob to channel 20.
    let move_f = encode(
        MSG_MOVE_CLIENT,
        &MoveClient {
            ack_requested: true,
            client_id: bob_cid.clone(),
            channel_id: 20,
        },
    )
    .unwrap();
    noxa_server::write_frame_async(&mut admin_w, &move_f)
        .await
        .unwrap();
    loop {
        let f = read_next_frame(&mut admin_r).await;
        if f.msg_type == MSG_CLIENT_MOVED.raw() {
            let moved: ClientMoved = decode(Some(&f)).unwrap();
            assert_eq!(moved.channel_id, 20);
            break;
        }
    }
    assert_eq!(state.get_client(&bob_cid).unwrap().channel_id, 20);

    // Admin server-mutes Bob.
    let mute_f = encode(
        MSG_MEMBER_VOICE_SET,
        &MemberVoiceSet {
            client_id: bob_cid.clone(),
            channel_id: 20,
            muted: Some(true),
            deafened: None,
        },
    )
    .unwrap();
    noxa_server::write_frame_async(&mut admin_w, &mute_f)
        .await
        .unwrap();
    loop {
        let f = read_next_frame(&mut admin_r).await;
        if f.msg_type == MSG_MEMBER_VOICE_STATE.raw() {
            let vs: MemberVoiceState = decode(Some(&f)).unwrap();
            assert!(vs.muted);
            assert!(!vs.deafened);
            break;
        }
    }
    assert!(state.get_client(&bob_cid).unwrap().server_muted);

    // Admin disconnects Bob from channel 20.
    let disc_f = encode(
        MSG_KICK_CLIENT,
        &KickClient {
            ack_requested: true,
            expected_channel_id: 20,
            client_id: bob_cid.clone(),
            from_server: false,
            ban: false,
            reason: "take a break".into(),
            duration_seconds: 0,
        },
    )
    .unwrap();
    noxa_server::write_frame_async(&mut admin_w, &disc_f)
        .await
        .unwrap();
    loop {
        let f = read_next_frame(&mut admin_r).await;
        if f.msg_type == MSG_CLIENT_REMOVED.raw() {
            let rem: ClientRemoved = decode(Some(&f)).unwrap();
            assert_eq!(rem.channel_id, 20);
            assert!(!rem.from_server);
            break;
        }
    }
    assert_eq!(state.get_client(&bob_cid).unwrap().channel_id, 0);

    // Admin bans Bob from server -> saved ban + session removed.
    let ban_f = encode(
        MSG_KICK_CLIENT,
        &KickClient {
            ack_requested: true,
            expected_channel_id: 0,
            client_id: bob_cid.clone(),
            from_server: true,
            ban: true,
            reason: "rule violation".into(),
            duration_seconds: 3600,
        },
    )
    .unwrap();
    noxa_server::write_frame_async(&mut admin_w, &ban_f)
        .await
        .unwrap();
    loop {
        let f = read_next_frame(&mut admin_r).await;
        if f.msg_type == MSG_CLIENT_REMOVED.raw() {
            let rem: ClientRemoved = decode(Some(&f)).unwrap();
            assert!(rem.ban);
            assert_eq!(rem.persistence, BAN_SAVED);
            break;
        }
    }
    assert_eq!(store.bans.lock().unwrap().len(), 1);
    assert!(server.client_by_id(&bob_cid).is_none());

    // Ban persistence failure reports BAN_UNCONFIRMED while still revoking the session.
    let (_bob2_r, _bob2_w, bob2_cid, _b2h) =
        login_over_duplex(&server, "Bob", "203.0.113.4:5000").await;
    *store.fail_ban_insert.lock().unwrap() = true;
    let ban2_f = encode(
        MSG_KICK_CLIENT,
        &KickClient {
            ack_requested: true,
            expected_channel_id: 0,
            client_id: bob2_cid.clone(),
            from_server: true,
            ban: true,
            reason: "retry".into(),
            duration_seconds: 0,
        },
    )
    .unwrap();
    noxa_server::write_frame_async(&mut admin_w, &ban2_f)
        .await
        .unwrap();
    loop {
        let f = read_next_frame(&mut admin_r).await;
        if f.msg_type == MSG_CLIENT_REMOVED.raw() {
            let rem: ClientRemoved = decode(Some(&f)).unwrap();
            assert_eq!(rem.persistence, BAN_UNCONFIRMED);
            break;
        }
    }
    assert!(server.client_by_id(&bob2_cid).is_none());
    let _ = (
        ERR_CODE_MALFORMED,
        ERR_CODE_NOT_FOUND,
        ERR_CODE_UNAVAILABLE,
        Instant::now(),
    );
}

trait ResultExt<T> {
    fn await_or_ok(self) -> T;
}

impl<T, E: std::fmt::Debug> ResultExt<T> for Result<T, E> {
    fn await_or_ok(self) -> T {
        self.unwrap()
    }
}

// =========================================================================
// 13. Wave 6C-1 Code Review Regression Tests (Findings 1-11)
// =========================================================================

#[tokio::test]
async fn review_fix_1_webhook_ban_before_commit_policy_order_rate_headers_and_slow_mode() {
    let mut cfg = Config::default();
    cfg.chat_rate_msgs = 200;
    cfg.chat_rate_window_seconds = 3;
    cfg.chat_word_filter = "forbiddenword".into();
    cfg.chat_max_length = 20;
    let h = make_harness_with_cfg(None, cfg);
    let mut admin = attach_client(&h, "c-admin", "u-1", "Admin", 1, "203.0.113.1:5000", false);

    // Create webhook owned by Admin (u-1) in channel 10.
    send_msg(
        &h.server,
        &admin.client,
        MSG_WEBHOOK_REQUEST,
        &WebhookRequest {
            action: "create".into(),
            channel_id: 10,
            id: 0,
            name: "CI".into(),
        },
    )
    .await;
    let f = read_next_frame(&mut admin.rx).await;
    let created: WebhookResult = decode(Some(&f)).unwrap();
    assert!(created.id > 0);
    assert_eq!(created.token.len(), 43);

    // Ban the webhook creator u-1.
    h.auth.bans.lock().unwrap().push(Ban {
        id: 1,
        ban_type: 1,
        value: "u-1".into(),
        reason: "banned".into(),
        expires_at: None,
    });

    let proc = IncomingWebhookProcessor::new();
    let req_banned_filtered = IncomingWebhookRequest {
        method: "POST".into(),
        path: format!("/hooks/{}", created.id),
        authorization: format!("Bearer {}", created.token),
        content_type: "application/json".into(),
        origin: String::new(),
        remote_addr: "198.51.100.20:12345".into(),
        body: br#"{"content":"forbiddenword and way longer than 20 bytes!"}"#.to_vec(),
    };
    let resp = proc.handle(&h.server, &h.ext, &req_banned_filtered).await;
    // Must be 401 (not 400) AND must NOT commit a message on single-thread runtime!
    assert_eq!(resp.status, 401);
    assert!(
        h.store.messages.lock().unwrap().is_empty(),
        "banned creator must never persist webhook message"
    );

    // Unban creator; now filtered/oversized content returns 400, and trailing-dot localhost fails SSRF.
    h.auth.bans.lock().unwrap().clear();
    assert!(validate_webhook_url("http://localhost./hook").is_err());
    assert!(validate_webhook_url("https://sub.localhost./hook").is_err());
    let resp_400 = proc.handle(&h.server, &h.ext, &req_banned_filtered).await;
    assert_eq!(resp_400.status, 400);

    // Exhaust the webhook's 5-per-3s rate window (note 2 rejections above already consumed 2 units).
    let valid_req = IncomingWebhookRequest {
        method: "POST".into(),
        path: format!("/hooks/{}", created.id),
        authorization: format!("Bearer {}", created.token),
        content_type: "application/json".into(),
        origin: String::new(),
        remote_addr: "198.51.100.21:12345".into(),
        body: br#"{"content":"deploy ok"}"#.to_vec(),
    };
    let mut saw_429 = None;
    for _ in 0..8 {
        let r = proc.handle(&h.server, &h.ext, &valid_req).await;
        if r.status == 429 {
            saw_429 = Some(r);
            break;
        }
    }
    let rate_resp = saw_429.expect("webhook rate limit must trigger 429");
    assert_eq!(
        rate_resp
            .headers
            .get("X-RateLimit-Limit")
            .map(String::as_str),
        Some("5")
    );
    assert_eq!(
        rate_resp
            .headers
            .get("X-RateLimit-Remaining")
            .map(String::as_str),
        Some("0")
    );
    assert!(rate_resp.headers.contains_key("X-RateLimit-Reset"));
    assert!(rate_resp.headers.contains_key("Retry-After"));
}

#[tokio::test]
async fn review_fix_2_rotate_key_fail_closed_and_coalescing() {
    // 1. Fail-closed when authority is unavailable (None).
    let scope_keys = Arc::new(FakeScopeKeyStore::default());
    let kek = make_kek_ring();
    let keys = Arc::new(ChatKeyManager::new(
        Some(scope_keys.clone()),
        Some(kek.clone()),
        None,
    ));
    let (g1, _) = keys.ensure_scope(10).await.unwrap();
    assert_eq!(g1, 1);

    let state = Arc::new(StateManager::new());
    state.add_channel(Channel {
        channel_id: 10,
        name: "Alpha".into(),
        ..Default::default()
    });
    let ext = Arc::new(ChatContentExtension::new().with_chat_keys(Arc::clone(&keys)));
    let srv_no_auth = TcpServer::new(
        Config::default(),
        Deps {
            state: Some(Arc::clone(&state)),
            authority: None,
            ..Default::default()
        },
    );
    ext.rotate_and_redistribute_scope_key(&srv_no_auth, 10)
        .await;
    // Key generation must NOT have rotated or distributed when authority is absent.
    assert_eq!(keys.current(10).await.unwrap().0, 1);

    // 2. Coalescing when chat_key_rotate_min_secs > 0: repeated leaves arm one timer.
    let mut cfg = Config::default();
    cfg.chat_rate_msgs = 200;
    cfg.chat_rate_window_seconds = 3;
    cfg.chat_key_rotate_min_secs = 60;
    let h = make_harness_with_cfg(None, cfg);
    h.keys.ensure_scope(10).await.unwrap();
    h.ext.rotate_and_redistribute_scope_key(&h.server, 10).await;
    h.ext.rotate_and_redistribute_scope_key(&h.server, 10).await;
    // Generation stays 1 while coalescing window is armed (no per-leave mint storm).
    assert_eq!(h.keys.current(10).await.unwrap().0, 1);
}

#[tokio::test]
async fn review_fix_3_key_request_bounds_and_signed_key_record_seal() {
    let h = make_harness(None);
    let mut alice = attach_client(&h, "c-alice", "u-2", "Alice", 2, "203.0.113.2:5000", false);
    h.keys.ensure_scope(10).await.unwrap();

    // Empty key_ids rejected.
    send_msg(
        &h.server,
        &alice.client,
        MSG_CHAT_KEY_REQUEST,
        &ChatKeyRequest {
            channel_id: 10,
            key_ids: vec![],
        },
    )
    .await;
    let f = read_next_frame(&mut alice.rx).await;
    assert_eq!(f.msg_type, MSG_ERROR.raw());
    let err: WireError = decode(Some(&f)).unwrap();
    assert_eq!(err.message, "key_ids count must be 1..64");

    // >64 key_ids rejected.
    send_msg(
        &h.server,
        &alice.client,
        MSG_CHAT_KEY_REQUEST,
        &ChatKeyRequest {
            channel_id: 10,
            key_ids: (1..=65).collect(),
        },
    )
    .await;
    let f = read_next_frame(&mut alice.rx).await;
    assert_eq!(f.msg_type, MSG_ERROR.raw());

    // scope_key_bundle bounds total attempts (keys + refused <= 64) even for all-missing IDs.
    let missing_gens: HashSet<u32> = (100..250).collect();
    let (sealed, refused, truncated) = h
        .keys
        .scope_key_bundle(10, &BASE64_STANDARD.encode(alice.x25519_pub), &missing_gens)
        .await;
    assert!(sealed.is_empty());
    assert_eq!(refused.len(), MAX_KEYS_PER_RESPONSE);
    assert!(truncated);

    // seal_for supports signed noxa_e2ee::KeyRecord in addition to raw 32-byte base64.
    let signing_key = ed25519_dalek::SigningKey::from_bytes(&[7u8; 32]);
    let mut priv64 = [0u8; 64];
    priv64[..32].copy_from_slice(&signing_key.to_bytes());
    priv64[32..].copy_from_slice(signing_key.verifying_key().as_bytes());
    let record = noxa_e2ee::sign_key_record("u-2", &alice.x25519_pub, &priv64).unwrap();
    let ck = h.keys.seal_for(10, 1, &record).await.unwrap();
    let sealed_raw = BASE64_STANDARD.decode(&ck.sealed_key).unwrap();
    let opened = box_open_anonymous(&sealed_raw, &alice.x25519_pub, &alice.x25519_priv).unwrap();
    assert_eq!(opened.len(), 32);
}

#[test]
fn review_fix_4_link_hosts_utf8_ipv6_and_trailing_punctuation() {
    // Must never panic on multi-byte UTF-8 emojis or accents.
    assert!(link_hosts("hello 👋 café 🚀").is_empty());
    assert_eq!(
        link_hosts("👋 https://allowed.example/ok 🎉"),
        vec!["allowed.example".to_string()]
    );
    // IPv6 literals must not truncate at `]`.
    assert_eq!(
        link_hosts("ping http://[::1]:8080/x now"),
        vec!["::1".to_string()]
    );
    // Trailing prose punctuation stripped for blacklist & whitelist matching.
    assert_eq!(
        link_hosts("visit https://blocked.example, look! and https://allowed.example!"),
        vec!["blocked.example".to_string(), "allowed.example".to_string()]
    );
    let filters = ChatFilters {
        word_filter: String::new(),
        link_blacklist: "blocked.example".into(),
        link_whitelist: String::new(),
    };
    assert!(
        ChatContentExtension::moderate_body_with_filters(
            &filters,
            "see https://blocked.example, look"
        )
        .is_err()
    );
    let white_filters = ChatFilters {
        word_filter: String::new(),
        link_blacklist: String::new(),
        link_whitelist: "allowed.example".into(),
    };
    assert!(
        ChatContentExtension::moderate_body_with_filters(
            &white_filters,
            "thanks https://allowed.example, cheers!"
        )
        .is_ok()
    );
    // Unicode combining marks are treated as mention token chars.
    assert!(!mentions_nickname("hello @alice\u{0301}", "alice"));
    assert!(mentions_nickname("hello @alice!", "alice"));
}

#[tokio::test]
async fn review_fix_5_spool_lifecycle_hook_and_partial_pass_deadline() {
    struct PwAuth(Mutex<HashMap<String, User>>);
    #[async_trait]
    impl AuthBackend for PwAuth {
        async fn authenticate_identifier(
            &self,
            identifier: &str,
            password: &str,
        ) -> Result<Option<User>, BackendError> {
            if password != "pw" {
                return Ok(None);
            }
            Ok(self
                .0
                .lock()
                .unwrap()
                .values()
                .find(|u| u.nickname == identifier)
                .cloned())
        }
        async fn authenticate_identity_challenge(
            &self,
            _: &str,
            _: &str,
            _: &[u8],
            _: &[u8],
        ) -> Result<(String, bool), BackendError> {
            Ok((String::new(), false))
        }
        async fn lookup_user(&self, uid: &str) -> Result<User, BackendError> {
            self.0
                .lock()
                .unwrap()
                .get(uid)
                .cloned()
                .ok_or(BackendError::UserNotFound)
        }
        async fn lookup_user_by_public_key(&self, _: &str) -> Result<User, BackendError> {
            Err(BackendError::UserNotFound)
        }
        async fn lookup_active_ban(&self, _: &str, _: &str) -> Result<Option<Ban>, BackendError> {
            Ok(None)
        }
        async fn bind_public_key(&self, _: i64, _: &str, _: bool) -> Result<(), BackendError> {
            Ok(())
        }
        async fn set_e2e_public_key(&self, _: i64, _: &str) -> Result<(), BackendError> {
            Ok(())
        }
        async fn get_e2e_public_key(&self, _: &str) -> Result<String, BackendError> {
            Ok(String::new())
        }
    }

    let mut users = HashMap::new();
    users.insert(
        "u-2".into(),
        User {
            id: 2,
            unique_id: "u-2".into(),
            nickname: "Alice".into(),
            display_name: "Alice".into(),
            is_bot: false,
        },
    );
    let store = Arc::new(FakeChatAndContentStore::new());
    // Spool an offline message for user_id 2 BEFORE login.
    store
        .spool_message(1, 2, "u-1", "offline-cipher", None)
        .await
        .unwrap();

    let mut ext_val = ChatContentExtension::new();
    ext_val.spool_store = Some(Arc::clone(&store) as Arc<dyn SpoolStore>);
    let ext = Arc::new(ext_val);
    let composite = Arc::new(CompositeExtensionDispatcher::new(vec![
        Arc::clone(&ext) as Arc<dyn ExtensionDispatcher>
    ]));
    let state = Arc::new(StateManager::new());
    let server = TcpServer::new(
        Config::default(),
        Deps {
            auth: Some(Arc::new(PwAuth(Mutex::new(users)))),
            state: Some(Arc::clone(&state)),
            broadcast: Some(Broadcaster::new(
                Some(Arc::clone(&state)),
                Observers::default(),
            )),
            authority: Some(Arc::new(StaticRoleAuthority::new(default_policy()))),
            extension_dispatcher: Some(composite),
            ..Default::default()
        },
    );
    server.mark_running_for_external();

    let (client_stream, server_stream) = duplex(64 * 1024);
    let srv = Arc::clone(&server);
    let handle = tokio::spawn(async move {
        let _ = srv
            .serve_external_conn(
                server_stream,
                noxa_server::ExternalConnInfo::tcp("203.0.113.9:5000"),
            )
            .await;
    });
    let (mut cr, mut cw) = tokio::io::split(client_stream);
    let auth_frame = encode(
        noxa_netproto::MSG_AUTHENTICATE,
        &noxa_netproto::Authenticate {
            client_version: "0.7.1".into(),
            username: "Alice".into(),
            password: "pw".into(),
            authorization_models: vec![noxa_netproto::AUTHORIZATION_MODEL_ROLES_V1.into()],
            ..Default::default()
        },
    )
    .unwrap();
    noxa_server::write_frame_async(&mut cw, &auth_frame)
        .await
        .unwrap();

    // Expect automatic offline spool replay event without manual deliver_spooled call!
    let mut saw_offline = false;
    for _ in 0..6 {
        let Some(f) = try_read_frame(&mut cr).await else {
            break;
        };
        if f.msg_type == noxa_netproto::MSG_EVENT.raw() {
            let txt = String::from_utf8_lossy(&f.payload);
            if txt.contains("offline-cipher") && txt.contains("\"offline\":true") {
                saw_offline = true;
                break;
            }
        }
    }
    assert!(saw_offline, "login must automatically replay spooled DMs");
    assert!(
        store.pending_messages(2).await.unwrap().is_empty(),
        "replayed spool row without client_msg_id must be marked delivered"
    );
    drop(cw);
    drop(cr);
    let _ = tokio::time::timeout(Duration::from_secs(2), handle).await;
}

#[test]
fn review_fix_8_image_validation_all_formats_and_fs_store_atomic() {
    // Cap is 256 KiB.
    assert_eq!(MAX_IMAGE_BYTES, 256 * 1024);

    // Valid 1x1 PNG accepted.
    let (_, ext, ct) = decode_asset_image(&BASE64_STANDARD.encode(VALID_PNG_1X1)).unwrap();
    assert_eq!((ext, ct), (".png", "image/png"));

    // Truncated PNG (IHDR only, missing IDAT & IEND) MUST be rejected.
    let truncated_png = &VALID_PNG_1X1[..33];
    assert!(decode_asset_image(&BASE64_STANDARD.encode(truncated_png)).is_err());

    // Real decodable 1x1 images generated by the `image` encoder.
    let encode_1x1 = |fmt: image::ImageFormat| {
        let img = image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(
            1,
            1,
            image::Rgb([200, 10, 10]),
        ));
        let mut out = std::io::Cursor::new(Vec::new());
        img.write_to(&mut out, fmt).unwrap();
        out.into_inner()
    };

    // Decodable GIF accepted; header+trailer-only GIF (no image data) and
    // missing trailer rejected.
    let valid_gif_owned = encode_1x1(image::ImageFormat::Gif);
    let valid_gif: &[u8] = &valid_gif_owned;
    let (_, ext, ct) = decode_asset_image(&BASE64_STANDARD.encode(valid_gif)).unwrap();
    assert_eq!((ext, ct), (".gif", "image/gif"));
    let empty_gif: &[u8] = &[
        b'G', b'I', b'F', b'8', b'9', b'a', 1, 0, 1, 0, 0x00, 0, 0, 0x3B,
    ];
    assert!(decode_asset_image(&BASE64_STANDARD.encode(empty_gif)).is_err());
    assert!(decode_asset_image(&BASE64_STANDARD.encode(&empty_gif[..13])).is_err());

    // Decodable JPEG accepted; structurally plausible JPEG lacking Huffman
    // tables rejected.
    let valid_jpeg = encode_1x1(image::ImageFormat::Jpeg);
    let (_, ext, ct) = decode_asset_image(&BASE64_STANDARD.encode(&valid_jpeg)).unwrap();
    assert_eq!((ext, ct), (".jpg", "image/jpeg"));
    let no_huffman_jpeg: &[u8] = &[
        0xFF, 0xD8, 0xFF, 0xC0, 0x00, 0x0B, 0x08, 0x00, 0x01, 0x00, 0x01, 0x01, 0x01, 0x11, 0x00,
        0xFF, 0xDA, 0x00, 0x08, 0x01, 0x01, 0x00, 0x00, 0x3F, 0x00, 0x00, 0xFF, 0xD9,
    ];
    assert!(decode_asset_image(&BASE64_STANDARD.encode(no_huffman_jpeg)).is_err());

    // Truncated JPEG (missing SOF/EOI) rejected.
    assert!(decode_asset_image(&BASE64_STANDARD.encode([0xFF, 0xD8, 0xFF, 0xE0])).is_err());
    // Oversized-dimension JPEG (5000x5000) rejected.
    let oversized_jpeg: &[u8] = &[
        0xFF, 0xD8, 0xFF, 0xC0, 0x00, 0x0B, 0x08, 0x13, 0x88, 0x13, 0x88, 0x01, 0x01, 0x11, 0x00,
        0xFF, 0xDA, 0x00, 0x08, 0x01, 0x01, 0x00, 0x00, 0x3F, 0x00, 0x00, 0xFF, 0xD9,
    ];
    assert!(decode_asset_image(&BASE64_STANDARD.encode(oversized_jpeg)).is_err());

    // Decodable lossless WebP accepted; header-only VP8L, truncated & oversized
    // VP8X rejected.
    let valid_webp = encode_1x1(image::ImageFormat::WebP);
    let (_, ext, ct) = decode_asset_image(&BASE64_STANDARD.encode(&valid_webp)).unwrap();
    assert_eq!((ext, ct), (".webp", "image/webp"));
    let mut header_only_webp = Vec::new();
    header_only_webp.extend_from_slice(b"RIFF");
    header_only_webp.extend_from_slice(&17u32.to_le_bytes());
    header_only_webp.extend_from_slice(b"WEBP");
    header_only_webp.extend_from_slice(b"VP8L");
    header_only_webp.extend_from_slice(&5u32.to_le_bytes());
    header_only_webp.extend_from_slice(&[0x2F, 0x00, 0x00, 0x00, 0x00]);
    assert!(decode_asset_image(&BASE64_STANDARD.encode(&header_only_webp)).is_err());
    assert!(decode_asset_image(&BASE64_STANDARD.encode(b"RIFF\x04\x00\x00\x00WEBP")).is_err());

    // Oversized VP8X WebP (5000x1) rejected.
    let mut big_webp = Vec::new();
    big_webp.extend_from_slice(b"RIFF");
    big_webp.extend_from_slice(&22u32.to_le_bytes());
    big_webp.extend_from_slice(b"WEBP");
    big_webp.extend_from_slice(b"VP8X");
    big_webp.extend_from_slice(&10u32.to_le_bytes());
    big_webp.extend_from_slice(&[0, 0, 0, 0, 0x87, 0x13, 0x00, 0x00, 0x00, 0x00]);
    assert!(decode_asset_image(&BASE64_STANDARD.encode(&big_webp)).is_err());

    // FsEmojiAssetStore: atomic write + collision-safe rename + no temp leftovers.
    let tmp_dir = std::env::temp_dir().join(format!(
        "noxa-emoji-fs-test-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let fs_store = FsEmojiAssetStore::new(&tmp_dir);
    assert_eq!(
        fs_store
            .write_image("emojis", "a", ".png", VALID_PNG_1X1)
            .unwrap(),
        "a.png"
    );
    assert_eq!(
        fs_store
            .write_image("emojis", "b", ".gif", valid_gif)
            .unwrap(),
        "b.gif"
    );
    assert_eq!(
        fs_store.rename_image("emojis", "a", "b"),
        Err(ContentStoreError::AlreadyExists)
    );
    assert_eq!(fs_store.rename_image("emojis", "a", "c").unwrap(), "c.png");
    assert_eq!(fs_store.list_images("emojis").unwrap().len(), 2);
    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[tokio::test]
async fn review_fix_7_9_10_11_voice_parity_spam_fail_closed_ban_unconfirmed_and_misc() {
    // Finding 9.3: SpamTracker retry of rejected spam message MUST still be rejected.
    let spam = SpamTracker::new();
    let now = Instant::now();
    let d = body_digest("buy now");
    assert!(!spam.record("u-1", d, "m1", now));
    assert!(!spam.record("u-1", d, "m2", now));
    assert!(spam.record("u-1", d, "m3", now));
    assert!(spam.record("u-1", d, "m3", now));

    // Finding 11 M5: SlowTracker clamps huge seconds without panicking on Instant addition.
    let slow = Arc::new(SlowTracker::new());
    let res = slow.reserve_owned("u-1", 10, u64::MAX, "m1", now).unwrap();
    res.finish(true);
    assert!(slow.reserve_owned("u-1", 10, u64::MAX, "m2", now).is_err());

    // Finding 9.1: allow_event fails closed for conversation_typing when no extension approves.
    let state = Arc::new(StateManager::new());
    let srv_no_ext = TcpServer::new(
        Config::default(),
        Deps {
            state: Some(Arc::clone(&state)),
            authority: Some(Arc::new(StaticRoleAuthority::new(default_policy()))),
            extension_dispatcher: None,
            ..Default::default()
        },
    );
    let (w, mut r) = duplex(4096);
    let c = noxa_server::Client::new(
        "c1".into(),
        "127.0.0.1:1".into(),
        false,
        String::new(),
        "tcp",
        Some(Box::new(w)),
    );
    c.set_identity("u-1", "Admin", 1, false);
    let payload = event_envelope(
        EVENT_CONVERSATION_TYPING,
        &serde_json::json!({
            "conversation_id": "11111111-2222-3333-4444-555555555555",
            "unique_id": "u-1",
            "client_id": "c1",
            "nickname": "Admin"
        }),
    )
    .unwrap();
    srv_no_ext.write_role_broadcast(&c, &payload).await.unwrap();
    assert!(
        try_read_frame(&mut r).await.is_none(),
        "conversation_typing must fail closed when no extension allows it"
    );

    // Finding 9.2: Revoked session calling handle_chat_delivered does NOT ack spooled rows.
    let h = make_harness(None);
    let alice = attach_client(&h, "c-alice", "u-2", "Alice", 2, "203.0.113.2:5000", false);
    h.store
        .spool_message(
            1,
            2,
            "u-1",
            "c-cipher",
            Some(&DMKeyBinding {
                client_msg_id: "dm-ack-1".into(),
                ..Default::default()
            }),
        )
        .await
        .unwrap();
    h.ext.deliver_spooled(&h.server, &alice.client, 2).await;
    alice.client.revoke_session();
    let f = encode(
        MSG_CHAT_DELIVERED,
        &ChatDelivered {
            to_unique_id: "u-1".into(),
            client_msg_id: "dm-ack-1".into(),
        },
    )
    .unwrap();
    let _ = h
        .ext
        .handle_chat_delivered(&h.server, &alice.client, MSG_CHAT_DELIVERED, &f)
        .await;
    assert_eq!(
        h.store.pending_messages(2).await.unwrap().len(),
        1,
        "revoked session must not ack spooled rows"
    );

    // Finding 9.4: rules_blocked rejects poll/discussion/edit/react mutations directly.
    let mut rb_client = attach_client(&h, "c-rb", "u-2", "Alice", 2, "203.0.113.4:5000", false);
    rb_client.client.set_rules_pending(true);
    let edit_f = encode(
        MSG_CHAT_EDIT,
        &ChatEdit {
            message_id: 1,
            new_text: "x".into(),
            enc: true,
            key_id: 1,
            expected_version: 1,
            ack_requested: false,
        },
    )
    .unwrap();
    h.ext
        .handle_chat_edit(&h.server, &rb_client.client, MSG_CHAT_EDIT, &edit_f)
        .await
        .unwrap();
    let err_f = read_next_frame(&mut rb_client.rx).await;
    assert_eq!(err_f.msg_type, MSG_ERROR.raw());

    // Finding 10.1 & 10.5 & 7: End-to-end duplex test for missing ban_write_store ->
    // BAN_UNCONFIRMED, revoke_banned_recordings hook, and member_voice_changed schema/audit.
    struct RecordingHook(std::sync::atomic::AtomicBool);
    #[async_trait]
    impl ContentServerHooks for RecordingHook {
        async fn revoke_banned_recordings(&self, _unique_id: &str, _user_id: i64) -> bool {
            self.0.store(true, Ordering::SeqCst);
            false
        }
    }
    struct PwAuth(Mutex<HashMap<String, User>>);
    #[async_trait]
    impl AuthBackend for PwAuth {
        async fn authenticate_identifier(
            &self,
            identifier: &str,
            password: &str,
        ) -> Result<Option<User>, BackendError> {
            if password != "pw" {
                return Ok(None);
            }
            Ok(self
                .0
                .lock()
                .unwrap()
                .values()
                .find(|u| u.nickname == identifier)
                .cloned())
        }
        async fn authenticate_identity_challenge(
            &self,
            _: &str,
            _: &str,
            _: &[u8],
            _: &[u8],
        ) -> Result<(String, bool), BackendError> {
            Ok((String::new(), false))
        }
        async fn lookup_user(&self, uid: &str) -> Result<User, BackendError> {
            self.0
                .lock()
                .unwrap()
                .get(uid)
                .cloned()
                .ok_or(BackendError::UserNotFound)
        }
        async fn lookup_user_by_public_key(&self, _: &str) -> Result<User, BackendError> {
            Err(BackendError::UserNotFound)
        }
        async fn lookup_active_ban(&self, _: &str, _: &str) -> Result<Option<Ban>, BackendError> {
            Ok(None)
        }
        async fn bind_public_key(&self, _: i64, _: &str, _: bool) -> Result<(), BackendError> {
            Ok(())
        }
        async fn set_e2e_public_key(&self, _: i64, _: &str) -> Result<(), BackendError> {
            Ok(())
        }
        async fn get_e2e_public_key(&self, _: &str) -> Result<String, BackendError> {
            Ok(String::new())
        }
    }

    let mut users = HashMap::new();
    users.insert(
        "u-1".into(),
        User {
            id: 1,
            unique_id: "u-1".into(),
            nickname: "Admin".into(),
            display_name: "Admin".into(),
            is_bot: false,
        },
    );
    users.insert(
        "u-3".into(),
        User {
            id: 3,
            unique_id: "u-3".into(),
            nickname: "Bob".into(),
            display_name: "Bob".into(),
            is_bot: false,
        },
    );
    let rec_hook = Arc::new(RecordingHook(std::sync::atomic::AtomicBool::new(false)));
    let audit = Arc::new(FakeAudit::default());
    // Intentionally omit ban_write_store (None) to verify BAN_UNCONFIRMED!
    let ext_no_ban = Arc::new(
        ChatContentExtension::new()
            .with_extra_hooks(Arc::clone(&rec_hook) as Arc<dyn ContentServerHooks>),
    );
    let state2 = Arc::new(StateManager::new());
    state2.add_channel(Channel {
        channel_id: 10,
        name: "Alpha".into(),
        ..Default::default()
    });
    let srv2 = TcpServer::new(
        Config::default(),
        Deps {
            auth: Some(Arc::new(PwAuth(Mutex::new(users)))),
            state: Some(Arc::clone(&state2)),
            broadcast: Some(Broadcaster::new(
                Some(Arc::clone(&state2)),
                Observers::default(),
            )),
            audit: Some(Arc::clone(&audit) as Arc<dyn AuditStore>),
            authority: Some(Arc::new(StaticRoleAuthority::new(default_policy()))),
            extension_dispatcher: Some(ext_no_ban),
            ..Default::default()
        },
    );
    srv2.mark_running_for_external();

    async fn login_pair(
        server: &Arc<TcpServer>,
        name: &str,
        ip: &str,
    ) -> (
        tokio::io::ReadHalf<DuplexStream>,
        tokio::io::WriteHalf<DuplexStream>,
        String,
        tokio::task::JoinHandle<()>,
    ) {
        let (cs, ss) = duplex(64 * 1024);
        let srv = Arc::clone(server);
        let ip_owned = ip.to_string();
        let h = tokio::spawn(async move {
            let _ = srv
                .serve_external_conn(ss, noxa_server::ExternalConnInfo::tcp(ip_owned))
                .await;
        });
        let (mut cr, mut cw) = tokio::io::split(cs);
        let f = encode(
            noxa_netproto::MSG_AUTHENTICATE,
            &noxa_netproto::Authenticate {
                client_version: "0.7.1".into(),
                username: name.into(),
                password: "pw".into(),
                authorization_models: vec![noxa_netproto::AUTHORIZATION_MODEL_ROLES_V1.into()],
                ..Default::default()
            },
        )
        .unwrap();
        noxa_server::write_frame_async(&mut cw, &f).await.unwrap();
        let resp: noxa_netproto::AuthResponse =
            decode(Some(&read_next_frame(&mut cr).await)).unwrap();
        assert!(resp.ok);
        let _ = read_next_frame(&mut cr).await;
        let _ = read_next_frame(&mut cr).await;
        (cr, cw, resp.client_id, h)
    }

    let (mut admin_r, mut admin_w, _admin_cid, _ah) =
        login_pair(&srv2, "Admin", "203.0.113.10:5000").await;
    let (mut bob_r, mut bob_w, bob_cid, _bh) = login_pair(&srv2, "Bob", "203.0.113.11:5000").await;

    // Bob joins channel 10.
    let join_f = encode(
        MSG_JOIN_CHANNEL,
        &JoinChannel {
            ack_requested: true,
            channel_id: 10,
            password: String::new(),
        },
    )
    .unwrap();
    noxa_server::write_frame_async(&mut bob_w, &join_f)
        .await
        .unwrap();
    loop {
        if read_next_frame(&mut bob_r).await.msg_type == MSG_CHANNEL_JOINED.raw() {
            break;
        }
    }

    // Finding 7: MemberVoiceSet returns voice_revision and audits "member_voice_changed".
    let mute_f = encode(
        MSG_MEMBER_VOICE_SET,
        &MemberVoiceSet {
            client_id: bob_cid.clone(),
            channel_id: 10,
            muted: Some(true),
            deafened: None,
        },
    )
    .unwrap();
    noxa_server::write_frame_async(&mut admin_w, &mute_f)
        .await
        .unwrap();
    let expected_voice_rev;
    loop {
        let f = read_next_frame(&mut admin_r).await;
        if f.msg_type == MSG_MEMBER_VOICE_STATE.raw() {
            let vs: MemberVoiceState = decode(Some(&f)).unwrap();
            expected_voice_rev = state2.get_client(&bob_cid).unwrap().voice_revision;
            assert_eq!(vs.revision, expected_voice_rev);
            assert!(vs.muted);
            break;
        }
    }
    assert!(
        audit
            .entries
            .lock()
            .unwrap()
            .iter()
            .any(|e| e.1 == "member_voice_changed"),
        "voice moderation must log member_voice_changed"
    );

    // Finding 10.1 & 10.5: Ban without ban_write_store -> BAN_UNCONFIRMED + revoke_banned_recordings called!
    let ban_f = encode(
        MSG_KICK_CLIENT,
        &KickClient {
            ack_requested: true,
            expected_channel_id: 0,
            client_id: bob_cid.clone(),
            from_server: true,
            ban: true,
            reason: "no ban store".into(),
            duration_seconds: 0,
        },
    )
    .unwrap();
    noxa_server::write_frame_async(&mut admin_w, &ban_f)
        .await
        .unwrap();
    loop {
        let f = read_next_frame(&mut admin_r).await;
        if f.msg_type == MSG_CLIENT_REMOVED.raw() {
            let rem: ClientRemoved = decode(Some(&f)).unwrap();
            assert_eq!(rem.persistence, BAN_UNCONFIRMED);
            break;
        }
    }
    assert!(
        rec_hook.0.load(Ordering::SeqCst),
        "ban must invoke revoke_banned_recordings hook"
    );

    // Finding 11 L1/L2/L4: dm_key_record, scope_readable, handle_emoji_list revoked session.
    let h3 = make_harness(None);
    let c3 = attach_client(&h3, "c-dm", "u-2", "Alice", 2, "203.0.113.2:5000", false);
    c3.client
        .set_dm_key_record("noxa-dm-key-v1:custom-record".into());
    assert_eq!(
        h3.ext.sender_dm_key(&h3.server, &c3.client).as_deref(),
        Some("noxa-dm-key-v1:custom-record")
    );
    assert!(h3.ext.scope_readable(&h3.server, &c3.client, 10));
    c3.client.revoke_session();
    assert!(!h3.ext.scope_readable(&h3.server, &c3.client, 10));

    let mut c4 = attach_client(&h3, "c-rev", "u-3", "Bob", 3, "203.0.113.3:5000", false);
    c4.client.revoke_session();
    h3.ext
        .handle_emoji_list(&h3.server, &c4.client, MSG_EMOJI_LIST)
        .await
        .unwrap();
    let err_f = read_next_frame(&mut c4.rx).await;
    assert_eq!(err_f.msg_type, MSG_ERROR.raw());
}
