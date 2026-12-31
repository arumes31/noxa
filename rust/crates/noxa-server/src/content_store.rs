//! Backend store traits, error mapping, emoji asset storage, and concrete
//! PostgreSQL adapters (`PgContentStore`) for Phase 6 Wave 6C-1
//! (channels, chat, chat keys/migrate, chatx, conversations, discussions,
//! polls, webhooks, moderation).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};

use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use noxa_netproto::{
    CallSession, ChannelInviteRequest, ChannelInviteResult, ChatHistoryEntry, ChatSend,
    Conversation, ConversationError, ConversationRequest, ConversationResult, DiscussionError,
    DiscussionRequest, DiscussionResult, DiscussionThread, PollDefinition, PollError, PollState,
    ReadMarker, WebhookRequest, WebhookResult,
};
use noxa_store::{
    ChatMessage, DMKeyBinding, Error as StoreError, LegacyChatRow, PendingFilter, PinnedMessage,
    ScopeKey, SpooledMessage, Store, WebhookIdentity,
};
use time::OffsetDateTime;

use crate::deps::{BackendError, PgStoreBackend, ScopeKeyStore};
use crate::hub::{Client, DispatchError, TcpServer};

/// Structured error returned by Wave 6C-1 content store traits so handlers can
/// map PostgreSQL and in-memory errors identically to Go.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContentStoreError {
    NotFound,
    ChatEditConflict,
    PinLimit,
    ReactionLimit,
    SpoolFull,
    PollInvalid,
    PollClosed,
    WebhookDenied,
    WebhookRate,
    ChannelInviteUnavailable,
    ConversationInvalid,
    ConversationDenied,
    ConversationConflict,
    DiscussionInvalid,
    DiscussionArchived,
    DiscussionMembership,
    AlreadyExists,
    Invalid(String),
    Unavailable(String),
}

impl fmt::Display for ContentStoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFound => f.write_str("not found"),
            Self::ChatEditConflict => f.write_str(noxa_store::ERR_CHAT_EDIT_CONFLICT),
            Self::PinLimit => f.write_str(noxa_store::ERR_PIN_LIMIT),
            Self::ReactionLimit => f.write_str(noxa_store::ERR_REACTION_LIMIT),
            Self::SpoolFull => f.write_str(noxa_store::ERR_SPOOL_FULL),
            Self::PollInvalid => f.write_str("invalid poll"),
            Self::PollClosed => f.write_str("poll is closed"),
            Self::WebhookDenied => f.write_str(noxa_store::ERR_WEBHOOK_DENIED),
            Self::WebhookRate => f.write_str(noxa_store::ERR_WEBHOOK_RATE),
            Self::ChannelInviteUnavailable => {
                f.write_str(noxa_store::ERR_CHANNEL_INVITE_UNAVAILABLE)
            }
            Self::ConversationInvalid => f.write_str("invalid conversation request"),
            Self::ConversationDenied => f.write_str("conversation access denied"),
            Self::ConversationConflict => {
                f.write_str("conversation changed; refresh and try again")
            }
            Self::DiscussionInvalid => f.write_str("invalid discussion request"),
            Self::DiscussionArchived => f.write_str("thread is archived"),
            Self::DiscussionMembership => f.write_str("join the thread before replying"),
            Self::AlreadyExists => f.write_str("already exists"),
            Self::Invalid(msg) => f.write_str(msg),
            Self::Unavailable(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for ContentStoreError {}

impl From<StoreError> for ContentStoreError {
    fn from(err: StoreError) -> Self {
        match err {
            StoreError::NotFound => Self::NotFound,
            StoreError::ChatEditConflict => Self::ChatEditConflict,
            StoreError::PinLimit => Self::PinLimit,
            StoreError::ReactionLimit => Self::ReactionLimit,
            StoreError::SpoolFull => Self::SpoolFull,
            StoreError::Poll(PollError::Invalid) => Self::PollInvalid,
            StoreError::Poll(PollError::Closed) => Self::PollClosed,
            StoreError::WebhookDenied => Self::WebhookDenied,
            StoreError::WebhookRate => Self::WebhookRate,
            StoreError::ChannelInviteUnavailable => Self::ChannelInviteUnavailable,
            StoreError::Conversation(ConversationError::Invalid) => Self::ConversationInvalid,
            StoreError::Conversation(ConversationError::Denied) => Self::ConversationDenied,
            StoreError::Conversation(ConversationError::Conflict) => Self::ConversationConflict,
            StoreError::Discussion(DiscussionError::Invalid) => Self::DiscussionInvalid,
            StoreError::Discussion(DiscussionError::Archived) => Self::DiscussionArchived,
            StoreError::Discussion(DiscussionError::Membership) => Self::DiscussionMembership,
            other => Self::Unavailable(other.to_string()),
        }
    }
}

/// Wire [`PgStoreBackend`] to [`ScopeKeyStore`] using `noxa_store::Store`.
#[async_trait]
impl ScopeKeyStore for PgStoreBackend {
    async fn count_scope_keys(&self) -> Result<i64, BackendError> {
        self.store()
            .count_scope_keys()
            .await
            .map_err(BackendError::from)
    }

    async fn alloc_scope_key_id(&self, scope: i64) -> Result<u32, BackendError> {
        self.store()
            .alloc_scope_key_id(scope)
            .await
            .map_err(BackendError::from)
    }

    async fn current_scope_key(&self, scope: i64) -> Result<Option<ScopeKey>, BackendError> {
        self.store()
            .current_scope_key(scope)
            .await
            .map_err(BackendError::from)
    }

    async fn get_scope_key(
        &self,
        scope: i64,
        key_id: u32,
    ) -> Result<Option<ScopeKey>, BackendError> {
        self.store()
            .get_scope_key(scope, key_id)
            .await
            .map_err(BackendError::from)
    }

    async fn insert_scope_key(
        &self,
        scope: i64,
        key_id: u32,
        wrapped: &[u8],
        kek_id: u16,
    ) -> Result<(), BackendError> {
        self.store()
            .insert_scope_key(scope, key_id, wrapped, kek_id)
            .await
            .map_err(BackendError::from)
    }

    async fn rotate_scope_key(
        &self,
        scope: i64,
        new_key_id: u32,
        wrapped: &[u8],
        kek_id: u16,
    ) -> Result<(), BackendError> {
        self.store()
            .rotate_scope_key(scope, new_key_id, wrapped, kek_id)
            .await
            .map_err(BackendError::from)
    }
}

/// Server-side encrypted channel/global chat persistence and settings surface.
#[async_trait]
pub trait ChatStore: Send + Sync {
    #[allow(clippy::too_many_arguments)]
    async fn store_chat_message(
        &self,
        channel_id: i64,
        from_unique_id: &str,
        from_nickname: &str,
        body_enc: &str,
        key_id: u32,
        reply_to_id: i64,
        client_msg_id: &str,
    ) -> Result<(i64, bool), ContentStoreError>;

    async fn chat_history(
        &self,
        channel_id: i64,
        before_id: i64,
        limit: i64,
    ) -> Result<Vec<ChatMessage>, ContentStoreError>;

    async fn chat_history_around(
        &self,
        channel_id: i64,
        around_id: i64,
        limit: i64,
    ) -> Result<Vec<ChatMessage>, ContentStoreError> {
        let _ = around_id;
        self.chat_history(channel_id, 0, limit).await
    }

    async fn chat_history_after(
        &self,
        channel_id: i64,
        after_id: i64,
        limit: i64,
    ) -> Result<Vec<ChatMessage>, ContentStoreError> {
        let _ = after_id;
        self.chat_history(channel_id, 0, limit).await
    }

    fn supports_history_windows(&self) -> bool {
        true
    }

    async fn get_chat_message(&self, id: i64) -> Result<Option<ChatMessage>, ContentStoreError>;

    async fn edit_chat_message(
        &self,
        id: i64,
        body_enc: &str,
        key_id: u32,
        expected_version: u64,
    ) -> Result<u64, ContentStoreError>;

    async fn delete_chat_message(&self, id: i64) -> Result<(), ContentStoreError>;

    async fn pin_chat_message(
        &self,
        channel_id: i64,
        message_id: i64,
        pinned_by: &str,
    ) -> Result<(), ContentStoreError>;

    async fn unpin_chat_message(
        &self,
        channel_id: i64,
        message_id: i64,
    ) -> Result<(), ContentStoreError>;

    async fn chat_pins(&self, channel_id: i64) -> Result<Vec<PinnedMessage>, ContentStoreError>;

    async fn toggle_reaction(
        &self,
        message_id: i64,
        unique_id: &str,
        emoji: &str,
    ) -> Result<(HashMap<String, i64>, bool), ContentStoreError>;

    async fn reactions_for(
        &self,
        ids: &[i64],
    ) -> Result<HashMap<i64, HashMap<String, i64>>, ContentStoreError>;

    async fn get_server_setting(&self, key: &str) -> Result<(String, u32), ContentStoreError>;

    async fn set_server_setting(
        &self,
        key: &str,
        value: &str,
        key_id: u32,
    ) -> Result<(), ContentStoreError>;

    async fn legacy_plaintext_page(
        &self,
        after_id: i64,
        limit: i64,
    ) -> Result<Vec<LegacyChatRow>, ContentStoreError>;

    async fn set_chat_ciphertext(
        &self,
        id: i64,
        body_enc: &str,
        key_id: u32,
    ) -> Result<(), ContentStoreError>;

    async fn purge_legacy_plaintext(&self) -> Result<i64, ContentStoreError>;

    async fn count_plaintext_bodies(&self) -> Result<i64, ContentStoreError>;

    async fn validate_chat_no_plaintext(&self) -> Result<(), ContentStoreError>;
}

/// Offline direct-message spool persistence surface (`Spool` in `deps.go`).
#[async_trait]
pub trait SpoolStore: Send + Sync {
    async fn spool_message(
        &self,
        from_user_id: i64,
        to_user_id: i64,
        from_unique_id: &str,
        message: &str,
        binding: Option<&DMKeyBinding>,
    ) -> Result<(), ContentStoreError>;

    async fn pending_messages(
        &self,
        to_user_id: i64,
    ) -> Result<Vec<SpooledMessage>, ContentStoreError>;

    async fn pending_messages_for(
        &self,
        to_user_id: i64,
        filter: &PendingFilter,
    ) -> Result<Vec<SpooledMessage>, ContentStoreError> {
        let mut all = self.pending_messages(to_user_id).await?;
        all.retain(|m| m.id > filter.after_id);
        Ok(all)
    }

    async fn mark_messages_delivered(&self, ids: &[i64]) -> Result<(), ContentStoreError>;
}

/// Channel invitation persistence surface (`channelInviteStore` in `channel_invite.go`).
#[async_trait]
pub trait ChannelInviteStore: Send + Sync {
    async fn channel_invite(
        &self,
        req: &ChannelInviteRequest,
        hash: &[u8],
    ) -> Result<ChannelInviteResult, ContentStoreError>;
}

/// Poll persistence surface (`pollStore` in `poll.go`).
#[async_trait]
pub trait PollStore: Send + Sync {
    #[allow(clippy::too_many_arguments)]
    async fn store_chat_poll(
        &self,
        channel_id: i64,
        from_uid: &str,
        from_nickname: &str,
        body_enc: &str,
        key_id: u32,
        client_msg_id: &str,
        poll: &PollDefinition,
    ) -> Result<(i64, bool), ContentStoreError>;

    async fn read_poll(
        &self,
        message_id: i64,
        unique_id: &str,
    ) -> Result<PollState, ContentStoreError>;

    async fn change_poll(
        &self,
        message_id: i64,
        unique_id: &str,
        choices: &[i64],
        close_poll: bool,
    ) -> Result<PollState, ContentStoreError>;
}

/// Callback used inside [`WebhookStore::deliver_webhook`] once the webhook row
/// is locked and rate-checked.
pub type WebhookAuthorizeFn =
    Box<dyn FnOnce(&WebhookIdentity) -> Result<(String, u32), ContentStoreError> + Send>;

/// Boxed delivery error carrying optional [`WebhookIdentity`] rate-limit state.
pub type WebhookDeliveryError = Box<(ContentStoreError, Option<WebhookIdentity>)>;

/// Incoming webhook persistence surface (`webhookStore` in `webhook.go`).
#[async_trait]
pub trait WebhookStore: Send + Sync {
    async fn authenticate_webhook(&self, id: i64, hash: &[u8]) -> Result<bool, ContentStoreError>;

    /// Constant-time checks a webhook token hash without taking a row lock and
    /// returns its current identity/rate metadata when valid.
    async fn lookup_webhook(
        &self,
        id: i64,
        hash: &[u8],
    ) -> Result<Option<WebhookIdentity>, ContentStoreError>;

    async fn manage_webhook(
        &self,
        req: &WebhookRequest,
        creator_id: i64,
        hash: &[u8],
    ) -> Result<WebhookResult, ContentStoreError>;

    async fn deliver_webhook(
        &self,
        id: i64,
        hash: &[u8],
        authorize: WebhookAuthorizeFn,
    ) -> Result<(WebhookIdentity, i64, String, u32), WebhookDeliveryError>;
}

/// Private E2EE group conversation persistence surface (`conversationStore` &
/// `conversationReceiptStore`).
#[async_trait]
pub trait ConversationStore: Send + Sync {
    async fn create_conversation(
        &self,
        uid: &str,
        name: &str,
    ) -> Result<Conversation, ContentStoreError>;

    /// Returns `(recipients, deleted)`.
    async fn change_conversation(
        &self,
        uid: &str,
        req: &ConversationRequest,
    ) -> Result<(Vec<String>, bool), ContentStoreError>;

    /// Returns `(message_id, recipients)`.
    async fn send_conversation(
        &self,
        uid: &str,
        req: &ConversationRequest,
    ) -> Result<(i64, Vec<String>), ContentStoreError>;

    async fn mark_conversation_read(
        &self,
        uid: &str,
        id: &str,
        message_id: i64,
    ) -> Result<(), ContentStoreError>;

    /// Returns `Some((audience, seen, advanced))` when shared read receipts are
    /// supported, or `None` to fall back to private `mark_conversation_read`.
    async fn share_conversation_read(
        &self,
        uid: &str,
        id: &str,
        message_id: i64,
    ) -> Result<Option<(Vec<String>, i64, bool)>, ContentStoreError> {
        let _ = (uid, id, message_id);
        Ok(None)
    }

    async fn read_conversations(
        &self,
        uid: &str,
        req: &ConversationRequest,
    ) -> Result<ConversationResult, ContentStoreError>;

    /// Reads conversations and runs `deliver` while the store still holds the
    /// membership read locks, so a concurrent removal cannot complete before
    /// the reply reaches the reader. The default reads then delivers.
    async fn read_conversations_deliver<'a>(
        &'a self,
        uid: &'a str,
        req: &'a ConversationRequest,
        deliver: ConversationDeliverFn<'a>,
    ) -> Result<(), ContentStoreError> {
        let res = self.read_conversations(uid, req).await?;
        deliver(res).await
    }
}

/// Reply-delivery callback for [`ConversationStore::read_conversations_deliver`].
pub type ConversationDeliverFn<'a> = Box<
    dyn FnOnce(
            ConversationResult,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<(), ContentStoreError>> + Send + 'a>,
        > + Send
        + 'a,
>;

/// Forum/thread discussion persistence surface (`discussionStore` in `discussion.go`).
#[async_trait]
pub trait DiscussionStore: Send + Sync {
    async fn discussion(
        &self,
        req: &DiscussionRequest,
        uid: &str,
        nickname: &str,
    ) -> Result<DiscussionResult, ContentStoreError>;

    async fn discussion_followers(
        &self,
        thread_id: i64,
        online: &[String],
    ) -> Result<HashSet<String>, ContentStoreError>;
}

/// Ban insertion surface (`insertBan` in `handlers_moderation.go`).
#[async_trait]
pub trait BanWriteStore: Send + Sync {
    async fn insert_ban(
        &self,
        unique_id: &str,
        guest_ip: &str,
        reason: &str,
        banned_by: Option<i64>,
        expires_at: Option<OffsetDateTime>,
    ) -> Result<(), ContentStoreError>;
}

/// Metadata for a stored emoji image (`assetImage` in `assets.go`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmojiAssetInfo {
    pub base: String,
    pub file_name: String,
    pub content_type: String,
    pub extension: String,
}

/// Emoji & channel icon storage abstraction matching `assetStorage` in `assets.go`.
pub trait EmojiAssetStore: Send + Sync {
    fn write_image(
        &self,
        dir: &str,
        base: &str,
        extension: &str,
        data: &[u8],
    ) -> Result<String, ContentStoreError>;

    fn remove_image(&self, dir: &str, base: &str) -> Result<bool, ContentStoreError>;

    fn rename_image(
        &self,
        dir: &str,
        base: &str,
        new_base: &str,
    ) -> Result<String, ContentStoreError>;

    fn list_images(&self, dir: &str) -> Result<Vec<EmojiAssetInfo>, ContentStoreError>;

    fn read_image(
        &self,
        dir: &str,
        base: &str,
    ) -> Result<(Vec<u8>, EmojiAssetInfo), ContentStoreError>;
}

/// Optional cross-subsystem hooks consumed by Wave 6C-1 handlers when other
/// waves (devices, push, private calls, file transfers, media seats) are wired.
#[async_trait]
pub trait ContentServerHooks: Send + Sync {
    /// Snapshot of currently active private calls for conversation summaries.
    async fn conversation_call_snapshot(&self) -> Vec<CallSession> {
        Vec::new()
    }

    /// Removes a user from any active call bound to `conversation_id`.
    fn remove_conversation_caller(&self, _conversation_id: &str, _unique_id: &str) {}

    /// Disconnects a kicked/banned client from any active private call.
    fn disconnect_private_call(&self, _client_id: &str) {}

    /// Tombstones files belonging to a deleted channel before broadcast.
    fn tombstone_channel_data(&self, _channel_id: i64) -> Result<(), ContentStoreError> {
        Ok(())
    }

    /// Removes files belonging to a deleted channel after broadcast.
    async fn delete_channel_data(&self, _channel_id: i64) -> Result<(), ContentStoreError> {
        Ok(())
    }

    /// Deletes a private-group attachment folder (`scope = 0`).
    async fn delete_folder(&self, _scope: i64, _folder: &str) -> Result<(), ContentStoreError> {
        Ok(())
    }

    /// Reports whether `to_unique_id` requires per-device DM copies.
    async fn requires_device_copies(&self, _to_unique_id: &str) -> Result<bool, ContentStoreError> {
        Ok(false)
    }

    /// Handles a per-device direct-message send (`msg.copies` non-empty).
    /// Returns `Ok(true)` if handled by the hook, `Ok(false)` if unsupported.
    async fn send_direct_copies(
        &self,
        _server: &TcpServer,
        _client: &Client,
        _msg: &ChatSend,
    ) -> Result<bool, DispatchError> {
        Ok(false)
    }

    /// Validates device envelopes before storing a conversation send.
    async fn check_conversation_devices(
        &self,
        _server: &TcpServer,
        _client: &Client,
        _req: &ConversationRequest,
    ) -> Result<bool, DispatchError> {
        Ok(true)
    }

    /// Synchronizes a read marker across the caller's linked devices.
    fn sync_read(&self, _client: &Client, _marker: ReadMarker) {}

    /// Dispatches a mobile push notification (best-effort).
    fn push_notify(&self, _unique_id: &str, _kind: &str, _tag: &str, _from: &str) {}

    /// Revokes and stops any channel recordings owned by a banned account.
    /// Returns `true` if any recording cleanup remains pending.
    async fn revoke_banned_recordings(&self, _unique_id: &str, _user_id: i64) -> bool {
        false
    }
}

// --- Production PostgreSQL Adapter (PgContentStore) ---

/// Production adapter wiring all Wave 6C-1 content traits to `Arc<noxa_store::Store>`.
pub struct PgContentStore {
    store: Arc<Store>,
}

impl PgContentStore {
    #[must_use]
    pub fn new(store: Arc<Store>) -> Self {
        Self { store }
    }

    #[must_use]
    pub fn store(&self) -> &Arc<Store> {
        &self.store
    }
}

#[async_trait]
impl ChatStore for PgContentStore {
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
        self.store
            .store_chat_message(
                channel_id,
                from_unique_id,
                from_nickname,
                body_enc,
                key_id,
                reply_to_id,
                client_msg_id,
            )
            .await
            .map_err(ContentStoreError::from)
    }

    async fn chat_history(
        &self,
        channel_id: i64,
        before_id: i64,
        limit: i64,
    ) -> Result<Vec<ChatMessage>, ContentStoreError> {
        self.store
            .chat_history(channel_id, before_id, limit)
            .await
            .map_err(ContentStoreError::from)
    }

    async fn chat_history_around(
        &self,
        channel_id: i64,
        around_id: i64,
        limit: i64,
    ) -> Result<Vec<ChatMessage>, ContentStoreError> {
        self.store
            .chat_history_around(channel_id, around_id, limit)
            .await
            .map_err(ContentStoreError::from)
    }

    async fn chat_history_after(
        &self,
        channel_id: i64,
        after_id: i64,
        limit: i64,
    ) -> Result<Vec<ChatMessage>, ContentStoreError> {
        self.store
            .chat_history_after(channel_id, after_id, limit)
            .await
            .map_err(ContentStoreError::from)
    }

    async fn get_chat_message(&self, id: i64) -> Result<Option<ChatMessage>, ContentStoreError> {
        self.store
            .get_chat_message(id)
            .await
            .map_err(ContentStoreError::from)
    }

    async fn edit_chat_message(
        &self,
        id: i64,
        body_enc: &str,
        key_id: u32,
        expected_version: u64,
    ) -> Result<u64, ContentStoreError> {
        self.store
            .edit_chat_message(id, body_enc, key_id, expected_version)
            .await
            .map_err(ContentStoreError::from)
    }

    async fn delete_chat_message(&self, id: i64) -> Result<(), ContentStoreError> {
        self.store
            .delete_chat_message(id)
            .await
            .map_err(ContentStoreError::from)
    }

    async fn pin_chat_message(
        &self,
        channel_id: i64,
        message_id: i64,
        pinned_by: &str,
    ) -> Result<(), ContentStoreError> {
        self.store
            .pin_chat_message(channel_id, message_id, pinned_by)
            .await
            .map_err(ContentStoreError::from)
    }

    async fn unpin_chat_message(
        &self,
        channel_id: i64,
        message_id: i64,
    ) -> Result<(), ContentStoreError> {
        self.store
            .unpin_chat_message(channel_id, message_id)
            .await
            .map_err(ContentStoreError::from)
    }

    async fn chat_pins(&self, channel_id: i64) -> Result<Vec<PinnedMessage>, ContentStoreError> {
        self.store
            .chat_pins(channel_id)
            .await
            .map_err(ContentStoreError::from)
    }

    async fn toggle_reaction(
        &self,
        message_id: i64,
        unique_id: &str,
        emoji: &str,
    ) -> Result<(HashMap<String, i64>, bool), ContentStoreError> {
        self.store
            .toggle_reaction(message_id, unique_id, emoji)
            .await
            .map_err(ContentStoreError::from)
    }

    async fn reactions_for(
        &self,
        ids: &[i64],
    ) -> Result<HashMap<i64, HashMap<String, i64>>, ContentStoreError> {
        self.store
            .reactions_for(ids)
            .await
            .map_err(ContentStoreError::from)
    }

    async fn get_server_setting(&self, key: &str) -> Result<(String, u32), ContentStoreError> {
        self.store
            .get_server_setting(key)
            .await
            .map_err(ContentStoreError::from)
    }

    async fn set_server_setting(
        &self,
        key: &str,
        value: &str,
        key_id: u32,
    ) -> Result<(), ContentStoreError> {
        self.store
            .set_server_setting(key, value, key_id)
            .await
            .map_err(ContentStoreError::from)
    }

    async fn legacy_plaintext_page(
        &self,
        after_id: i64,
        limit: i64,
    ) -> Result<Vec<LegacyChatRow>, ContentStoreError> {
        self.store
            .legacy_plaintext_page(after_id, limit)
            .await
            .map_err(ContentStoreError::from)
    }

    async fn set_chat_ciphertext(
        &self,
        id: i64,
        body_enc: &str,
        key_id: u32,
    ) -> Result<(), ContentStoreError> {
        self.store
            .set_chat_ciphertext(id, body_enc, key_id)
            .await
            .map_err(ContentStoreError::from)
    }

    async fn purge_legacy_plaintext(&self) -> Result<i64, ContentStoreError> {
        self.store
            .purge_legacy_plaintext()
            .await
            .map_err(ContentStoreError::from)
    }

    async fn count_plaintext_bodies(&self) -> Result<i64, ContentStoreError> {
        self.store
            .count_plaintext_bodies()
            .await
            .map_err(ContentStoreError::from)
    }

    async fn validate_chat_no_plaintext(&self) -> Result<(), ContentStoreError> {
        self.store
            .validate_chat_no_plaintext()
            .await
            .map_err(ContentStoreError::from)
    }
}

#[async_trait]
impl SpoolStore for PgContentStore {
    async fn spool_message(
        &self,
        from_user_id: i64,
        to_user_id: i64,
        from_unique_id: &str,
        message: &str,
        binding: Option<&DMKeyBinding>,
    ) -> Result<(), ContentStoreError> {
        self.store
            .spool_message(from_user_id, to_user_id, from_unique_id, message, binding)
            .await
            .map_err(ContentStoreError::from)
    }

    async fn pending_messages(
        &self,
        to_user_id: i64,
    ) -> Result<Vec<SpooledMessage>, ContentStoreError> {
        self.store
            .pending_messages(to_user_id)
            .await
            .map_err(ContentStoreError::from)
    }

    async fn pending_messages_for(
        &self,
        to_user_id: i64,
        filter: &PendingFilter,
    ) -> Result<Vec<SpooledMessage>, ContentStoreError> {
        self.store
            .pending_messages_for(to_user_id, filter)
            .await
            .map_err(ContentStoreError::from)
    }

    async fn mark_messages_delivered(&self, ids: &[i64]) -> Result<(), ContentStoreError> {
        self.store
            .mark_messages_delivered(ids)
            .await
            .map_err(ContentStoreError::from)
    }
}

#[async_trait]
impl ChannelInviteStore for PgContentStore {
    async fn channel_invite(
        &self,
        req: &ChannelInviteRequest,
        hash: &[u8],
    ) -> Result<ChannelInviteResult, ContentStoreError> {
        self.store
            .channel_invite(req, hash)
            .await
            .map_err(ContentStoreError::from)
    }
}

#[async_trait]
impl PollStore for PgContentStore {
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
        self.store
            .store_chat_poll(
                channel_id,
                from_uid,
                from_nickname,
                body_enc,
                key_id,
                client_msg_id,
                poll,
            )
            .await
            .map_err(ContentStoreError::from)
    }

    async fn read_poll(
        &self,
        message_id: i64,
        unique_id: &str,
    ) -> Result<PollState, ContentStoreError> {
        self.store
            .read_poll(message_id, unique_id)
            .await
            .map_err(ContentStoreError::from)
    }

    async fn change_poll(
        &self,
        message_id: i64,
        unique_id: &str,
        choices: &[i64],
        close_poll: bool,
    ) -> Result<PollState, ContentStoreError> {
        self.store
            .change_poll(message_id, unique_id, choices, close_poll)
            .await
            .map_err(ContentStoreError::from)
    }
}

#[async_trait]
impl WebhookStore for PgContentStore {
    async fn authenticate_webhook(&self, id: i64, hash: &[u8]) -> Result<bool, ContentStoreError> {
        self.store
            .authenticate_webhook(id, hash)
            .await
            .map_err(ContentStoreError::from)
    }

    async fn lookup_webhook(
        &self,
        id: i64,
        hash: &[u8],
    ) -> Result<Option<WebhookIdentity>, ContentStoreError> {
        self.store
            .lookup_webhook(id, hash)
            .await
            .map_err(ContentStoreError::from)
    }

    async fn manage_webhook(
        &self,
        req: &WebhookRequest,
        creator_id: i64,
        hash: &[u8],
    ) -> Result<WebhookResult, ContentStoreError> {
        self.store
            .manage_webhook(req, creator_id, hash)
            .await
            .map_err(ContentStoreError::from)
    }

    async fn deliver_webhook(
        &self,
        id: i64,
        hash: &[u8],
        authorize: WebhookAuthorizeFn,
    ) -> Result<(WebhookIdentity, i64, String, u32), WebhookDeliveryError> {
        let mut custom_err: Option<ContentStoreError> = None;
        let res = self
            .store
            .deliver_webhook_with_rate(id, hash, |hook| {
                authorize(hook).map_err(|err| match err {
                    ContentStoreError::WebhookDenied => StoreError::WebhookDenied,
                    ContentStoreError::WebhookRate => StoreError::WebhookRate,
                    other => {
                        let msg = other.to_string();
                        custom_err = Some(other);
                        StoreError::Message(msg)
                    }
                })
            })
            .await;
        match res {
            Ok(v) => Ok(v),
            Err(boxed) => {
                let (err, rate) = *boxed;
                let mapped = if let Some(ce) = custom_err {
                    ce
                } else {
                    ContentStoreError::from(err)
                };
                Err(Box::new((mapped, rate)))
            }
        }
    }
}

#[async_trait]
impl ConversationStore for PgContentStore {
    async fn create_conversation(
        &self,
        uid: &str,
        name: &str,
    ) -> Result<Conversation, ContentStoreError> {
        self.store
            .create_conversation(uid, name)
            .await
            .map_err(ContentStoreError::from)
    }

    async fn change_conversation(
        &self,
        uid: &str,
        req: &ConversationRequest,
    ) -> Result<(Vec<String>, bool), ContentStoreError> {
        self.store
            .change_conversation(uid, req)
            .await
            .map_err(ContentStoreError::from)
    }

    async fn send_conversation(
        &self,
        uid: &str,
        req: &ConversationRequest,
    ) -> Result<(i64, Vec<String>), ContentStoreError> {
        self.store
            .send_conversation(uid, req)
            .await
            .map_err(ContentStoreError::from)
    }

    async fn mark_conversation_read(
        &self,
        uid: &str,
        id: &str,
        message_id: i64,
    ) -> Result<(), ContentStoreError> {
        self.store
            .mark_conversation_read(uid, id, message_id)
            .await
            .map_err(ContentStoreError::from)
    }

    async fn share_conversation_read(
        &self,
        uid: &str,
        id: &str,
        message_id: i64,
    ) -> Result<Option<(Vec<String>, i64, bool)>, ContentStoreError> {
        self.store
            .share_conversation_read(uid, id, message_id)
            .await
            .map(Some)
            .map_err(ContentStoreError::from)
    }

    async fn read_conversations(
        &self,
        uid: &str,
        req: &ConversationRequest,
    ) -> Result<ConversationResult, ContentStoreError> {
        let mut captured = ConversationResult::default();
        self.store
            .with_conversations(uid, req, |res| {
                captured = ConversationResult {
                    action: res.action,
                    conversations: res.conversations,
                    messages: res.messages,
                    message_id: 0,
                };
                async { Ok(()) }
            })
            .await
            .map_err(ContentStoreError::from)?;
        Ok(captured)
    }

    async fn read_conversations_deliver<'a>(
        &'a self,
        uid: &'a str,
        req: &'a ConversationRequest,
        deliver: ConversationDeliverFn<'a>,
    ) -> Result<(), ContentStoreError> {
        let slot: Arc<Mutex<Option<ContentStoreError>>> = Arc::new(Mutex::new(None));
        let slot_cb = Arc::clone(&slot);
        self.store
            .with_conversations(uid, req, move |res| {
                let fut = deliver(ConversationResult {
                    action: res.action,
                    conversations: res.conversations,
                    messages: res.messages,
                    message_id: 0,
                });
                async move {
                    if let Err(err) = fut.await {
                        *slot_cb.lock().unwrap_or_else(|e| e.into_inner()) = Some(err);
                    }
                    Ok(())
                }
            })
            .await
            .map_err(ContentStoreError::from)?;
        let delivered = slot.lock().unwrap_or_else(|e| e.into_inner()).take();
        delivered.map_or(Ok(()), Err)
    }
}

#[async_trait]
impl DiscussionStore for PgContentStore {
    async fn discussion(
        &self,
        req: &DiscussionRequest,
        uid: &str,
        nickname: &str,
    ) -> Result<DiscussionResult, ContentStoreError> {
        let raw = self
            .store
            .discussion(req, uid, nickname)
            .await
            .map_err(ContentStoreError::from)?;
        Ok(DiscussionResult {
            action: raw.action,
            channel_id: raw.channel_id,
            thread_id: raw.thread_id,
            message_id: raw.message_id,
            forum: raw.forum,
            auto_archive_hours: raw.auto_archive_hours,
            tags: raw.tags,
            threads: raw
                .threads
                .into_iter()
                .map(|t| DiscussionThread {
                    id: t.id,
                    channel_id: t.channel_id,
                    root_message_id: t.root_message_id,
                    title: t.title,
                    tags: t.tags,
                    author: t.author,
                    archived: t.archived,
                    pinned: t.pinned,
                    resolved: t.resolved,
                    joined: t.joined,
                    subscribed: t.subscribed,
                    unread: t.unread,
                    message_count: t.message_count,
                    updated_at: t.updated_at,
                })
                .collect(),
            messages: raw
                .messages
                .into_iter()
                .map(|m| ChatHistoryEntry {
                    id: m.id,
                    from_unique_id: m.from_unique_id,
                    from_nickname: m.from_nickname,
                    body_enc: m.body_enc,
                    key_id: m.key_id,
                    sent_at: m.sent_at,
                    deleted: m.deleted,
                    ..Default::default()
                })
                .collect(),
            keys: Vec::new(),
            refused: Vec::new(),
            has_more: raw.has_more,
            can_manage: false,
            can_moderate: false,
        })
    }

    async fn discussion_followers(
        &self,
        thread_id: i64,
        online: &[String],
    ) -> Result<HashSet<String>, ContentStoreError> {
        self.store
            .discussion_followers(thread_id, online)
            .await
            .map_err(ContentStoreError::from)
    }
}

#[async_trait]
impl BanWriteStore for PgContentStore {
    async fn insert_ban(
        &self,
        unique_id: &str,
        guest_ip: &str,
        reason: &str,
        banned_by: Option<i64>,
        expires_at: Option<OffsetDateTime>,
    ) -> Result<(), ContentStoreError> {
        let client = self
            .store
            .pool()
            .get()
            .await
            .map_err(|e| ContentStoreError::Unavailable(e.to_string()))?;
        if guest_ip.is_empty() {
            client
                .execute(
                    "INSERT INTO bans (ban_type, value, reason, banned_by, expires_at) \
                     VALUES (1, $1, $2, $3, $4)",
                    &[&unique_id, &reason, &banned_by, &expires_at],
                )
                .await
                .map_err(|e| ContentStoreError::Unavailable(e.to_string()))?;
        } else {
            client
                .execute(
                    "INSERT INTO bans (ban_type, value, reason, banned_by, expires_at) \
                     VALUES (1, $1, $2, $3, $4), (0, $5, $2, $3, $4)",
                    &[&unique_id, &reason, &banned_by, &expires_at, &guest_ip],
                )
                .await
                .map_err(|e| ContentStoreError::Unavailable(e.to_string()))?;
        }
        Ok(())
    }
}

// --- Image decoding & Emoji Asset Storage (assets.go subset for emojis/icons) ---

/// Maximum decoded emoji/avatar image size in bytes (256 KiB, matching `extras.go`).
pub const MAX_IMAGE_BYTES: usize = 256 * 1024;
/// Maximum width or height for validated asset images.
pub const MAX_IMAGE_DIMENSION: u32 = 4096;
/// Maximum total pixels for validated asset images.
pub const MAX_IMAGE_PIXELS: u64 = 4 * 1024 * 1024;
/// Bounds concurrent image decodes (`maxConcurrentImageDecodes = 4` in `assets.go`).
const MAX_CONCURRENT_IMAGE_DECODES: usize = 4;

static IMAGE_DECODE_SEMAPHORE: tokio::sync::Semaphore =
    tokio::sync::Semaphore::const_new(MAX_CONCURRENT_IMAGE_DECODES);

/// Bounded async wrapper around [`decode_asset_image`] limiting concurrent
/// decodes to 4 and running validation on a blocking thread.
pub async fn decode_asset_image_bounded(
    data_b64: String,
) -> Result<(Vec<u8>, &'static str, &'static str), ContentStoreError> {
    let _permit = IMAGE_DECODE_SEMAPHORE
        .acquire()
        .await
        .map_err(|_| ContentStoreError::Unavailable("image decoder unavailable".into()))?;
    tokio::task::spawn_blocking(move || decode_asset_image(&data_b64))
        .await
        .map_err(|e| ContentStoreError::Unavailable(e.to_string()))?
}

/// Decodes and validates a base64 PNG/JPEG/GIF/WebP image, enforcing size,
/// container structure, and dimension/pixel caps, returning
/// `(raw_bytes, extension, content_type)`.
pub fn decode_asset_image(
    data_b64: &str,
) -> Result<(Vec<u8>, &'static str, &'static str), ContentStoreError> {
    if data_b64.is_empty() {
        return Err(ContentStoreError::Invalid("image data is empty".into()));
    }
    let max_b64_len = MAX_IMAGE_BYTES.div_ceil(3) * 4;
    if data_b64.trim().len() > max_b64_len {
        return Err(ContentStoreError::Invalid(format!(
            "image too large (max {MAX_IMAGE_BYTES} bytes)"
        )));
    }
    let raw = BASE64_STANDARD
        .decode(data_b64.trim())
        .map_err(|_| ContentStoreError::Invalid("invalid base64 image data".into()))?;
    if raw.is_empty() || raw.len() > MAX_IMAGE_BYTES {
        return Err(ContentStoreError::Invalid(format!(
            "image too large (max {MAX_IMAGE_BYTES} bytes)"
        )));
    }
    let (ext, content_type, (w, h)) = validate_image_format(&raw)?;
    if w == 0
        || h == 0
        || w > MAX_IMAGE_DIMENSION
        || h > MAX_IMAGE_DIMENSION
        || u64::from(w) * u64::from(h) > MAX_IMAGE_PIXELS
    {
        return Err(ContentStoreError::Invalid(
            "image dimensions exceed allowed limits".into(),
        ));
    }
    // Structural checks above bound dimensions before allocation; a full
    // decode then rejects images whose pixel data is missing or corrupt
    // (Go `image.Decode` parity).
    let format = match ext {
        ".png" => image::ImageFormat::Png,
        ".gif" => image::ImageFormat::Gif,
        ".webp" => image::ImageFormat::WebP,
        _ => image::ImageFormat::Jpeg,
    };
    image::load_from_memory_with_format(&raw, format)
        .map_err(|_| ContentStoreError::Invalid("image data could not be decoded".into()))?;
    Ok((raw, ext, content_type))
}

fn validate_image_format(
    raw: &[u8],
) -> Result<(&'static str, &'static str, (u32, u32)), ContentStoreError> {
    if raw.starts_with(b"\x89PNG\r\n\x1a\n") {
        let dims = validate_png(raw)?;
        return Ok((".png", "image/png", dims));
    }
    if raw.starts_with(b"GIF87a") || raw.starts_with(b"GIF89a") {
        let dims = validate_gif(raw)?;
        return Ok((".gif", "image/gif", dims));
    }
    if raw.len() >= 12 && &raw[0..4] == b"RIFF" && &raw[8..12] == b"WEBP" {
        let dims = validate_webp(raw)?;
        return Ok((".webp", "image/webp", dims));
    }
    if raw.len() >= 2 && raw[0] == 0xFF && raw[1] == 0xD8 {
        let dims = validate_jpeg(raw)?;
        return Ok((".jpg", "image/jpeg", dims));
    }
    Err(ContentStoreError::Invalid(
        "unsupported image format (want PNG, JPEG, GIF, or WebP)".into(),
    ))
}

fn validate_png(raw: &[u8]) -> Result<(u32, u32), ContentStoreError> {
    // 8-byte signature + 25-byte IHDR chunk minimum.
    if raw.len() < 33 || &raw[12..16] != b"IHDR" {
        return Err(ContentStoreError::Invalid("invalid PNG header".into()));
    }
    let ihdr_len = u32::from_be_bytes([raw[8], raw[9], raw[10], raw[11]]);
    if ihdr_len != 13 {
        return Err(ContentStoreError::Invalid("invalid PNG IHDR length".into()));
    }
    let w = u32::from_be_bytes([raw[16], raw[17], raw[18], raw[19]]);
    let h = u32::from_be_bytes([raw[20], raw[21], raw[22], raw[23]]);
    let bit_depth = raw[24];
    let color_type = raw[25];
    let compression = raw[26];
    let filter = raw[27];
    let interlace = raw[28];
    let valid_depth = match color_type {
        0 => matches!(bit_depth, 1 | 2 | 4 | 8 | 16),
        2 | 4 | 6 => matches!(bit_depth, 8 | 16),
        3 => matches!(bit_depth, 1 | 2 | 4 | 8),
        _ => false,
    };
    if !valid_depth || compression != 0 || filter != 0 || interlace > 1 {
        return Err(ContentStoreError::Invalid("invalid PNG IHDR fields".into()));
    }

    let mut pos = 8usize;
    let mut saw_idat = false;
    let mut saw_iend = false;
    while pos < raw.len() {
        if pos + 12 > raw.len() {
            return Err(ContentStoreError::Invalid("truncated PNG chunk".into()));
        }
        let len = u32::from_be_bytes([raw[pos], raw[pos + 1], raw[pos + 2], raw[pos + 3]]) as usize;
        let ctype = &raw[pos + 4..pos + 8];
        let next = pos
            .checked_add(12)
            .and_then(|v| v.checked_add(len))
            .ok_or_else(|| ContentStoreError::Invalid("PNG chunk overflow".into()))?;
        if next > raw.len() {
            return Err(ContentStoreError::Invalid("truncated PNG chunk".into()));
        }
        if ctype == b"IDAT" && len > 0 {
            saw_idat = true;
        } else if ctype == b"IEND" {
            if len != 0 {
                return Err(ContentStoreError::Invalid("invalid PNG IEND chunk".into()));
            }
            saw_iend = true;
            pos = next;
            break;
        }
        pos = next;
    }
    if !saw_idat || !saw_iend || pos != raw.len() {
        return Err(ContentStoreError::Invalid(
            "incomplete or trailing PNG data".into(),
        ));
    }
    Ok((w, h))
}

fn validate_gif(raw: &[u8]) -> Result<(u32, u32), ContentStoreError> {
    if raw.len() < 14 {
        return Err(ContentStoreError::Invalid("truncated GIF image".into()));
    }
    let w = u32::from(u16::from_le_bytes([raw[6], raw[7]]));
    let h = u32::from(u16::from_le_bytes([raw[8], raw[9]]));
    let packed = raw[10];
    let mut pos = 13usize;
    if (packed & 0x80) != 0 {
        let gct_entries = 1usize << ((packed & 0x07) + 1);
        pos = pos
            .checked_add(gct_entries * 3)
            .ok_or_else(|| ContentStoreError::Invalid("invalid GIF color table".into()))?;
        if pos >= raw.len() {
            return Err(ContentStoreError::Invalid(
                "truncated GIF color table".into(),
            ));
        }
    }
    if *raw.last().unwrap_or(&0) != 0x3B {
        return Err(ContentStoreError::Invalid("truncated GIF trailer".into()));
    }
    Ok((w, h))
}

fn validate_jpeg(raw: &[u8]) -> Result<(u32, u32), ContentStoreError> {
    if raw.len() < 4 || raw[0] != 0xFF || raw[1] != 0xD8 {
        return Err(ContentStoreError::Invalid("invalid JPEG header".into()));
    }
    let mut pos = 2usize;
    let mut dims: Option<(u32, u32)> = None;
    let mut saw_sos = false;
    let mut saw_eoi = false;

    while pos < raw.len() {
        if raw[pos] != 0xFF {
            return Err(ContentStoreError::Invalid("malformed JPEG marker".into()));
        }
        while pos < raw.len() && raw[pos] == 0xFF {
            pos += 1;
        }
        if pos >= raw.len() {
            break;
        }
        let marker = raw[pos];
        pos += 1;

        match marker {
            // Standalone markers with no payload.
            0x01 | 0xD0..=0xD7 | 0xD8 => continue,
            0xD9 => {
                saw_eoi = true;
                break;
            }
            // Start Of Frame markers (baseline, progressive, etc., excluding DHT/DAC/JPG).
            0xC0..=0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF => {
                if pos + 2 > raw.len() {
                    return Err(ContentStoreError::Invalid("truncated JPEG SOF".into()));
                }
                let seg_len = u16::from_be_bytes([raw[pos], raw[pos + 1]]) as usize;
                if seg_len < 8 || pos + seg_len > raw.len() {
                    return Err(ContentStoreError::Invalid("invalid JPEG SOF length".into()));
                }
                let h = u32::from(u16::from_be_bytes([raw[pos + 3], raw[pos + 4]]));
                let w = u32::from(u16::from_be_bytes([raw[pos + 5], raw[pos + 6]]));
                let components = raw[pos + 7];
                if components == 0 {
                    return Err(ContentStoreError::Invalid(
                        "invalid JPEG SOF components".into(),
                    ));
                }
                dims = Some((w, h));
                pos += seg_len;
            }
            // Start Of Scan: skip header then scan entropy-coded data until next marker.
            0xDA => {
                if pos + 2 > raw.len() {
                    return Err(ContentStoreError::Invalid("truncated JPEG SOS".into()));
                }
                let seg_len = u16::from_be_bytes([raw[pos], raw[pos + 1]]) as usize;
                if seg_len < 2 || pos + seg_len > raw.len() {
                    return Err(ContentStoreError::Invalid("invalid JPEG SOS length".into()));
                }
                saw_sos = true;
                pos += seg_len;
                while pos < raw.len() {
                    if raw[pos] == 0xFF {
                        if pos + 1 >= raw.len() {
                            return Err(ContentStoreError::Invalid("truncated JPEG scan".into()));
                        }
                        let next = raw[pos + 1];
                        if next == 0x00 || (0xD0..=0xD7).contains(&next) {
                            pos += 2;
                            continue;
                        }
                        if next == 0xFF {
                            pos += 1;
                            continue;
                        }
                        // Real marker encountered; let outer loop handle it.
                        break;
                    }
                    pos += 1;
                }
            }
            _ => {
                if pos + 2 > raw.len() {
                    return Err(ContentStoreError::Invalid("truncated JPEG segment".into()));
                }
                let seg_len = u16::from_be_bytes([raw[pos], raw[pos + 1]]) as usize;
                if seg_len < 2 || pos + seg_len > raw.len() {
                    return Err(ContentStoreError::Invalid(
                        "invalid JPEG segment length".into(),
                    ));
                }
                pos += seg_len;
            }
        }
    }

    if !saw_sos || !saw_eoi {
        return Err(ContentStoreError::Invalid("incomplete JPEG image".into()));
    }
    dims.ok_or_else(|| ContentStoreError::Invalid("JPEG missing frame dimensions".into()))
}

fn validate_webp(raw: &[u8]) -> Result<(u32, u32), ContentStoreError> {
    if raw.len() < 20 || &raw[0..4] != b"RIFF" || &raw[8..12] != b"WEBP" {
        return Err(ContentStoreError::Invalid("invalid WebP header".into()));
    }
    let riff_size = u32::from_le_bytes([raw[4], raw[5], raw[6], raw[7]]) as usize;
    let expected_end = riff_size
        .checked_add(8)
        .ok_or_else(|| ContentStoreError::Invalid("invalid WebP RIFF size".into()))?;
    if riff_size < 12 || expected_end > raw.len() {
        return Err(ContentStoreError::Invalid(
            "truncated WebP RIFF container".into(),
        ));
    }
    let chunk_fourcc = &raw[12..16];
    let chunk_size = u32::from_le_bytes([raw[16], raw[17], raw[18], raw[19]]) as usize;
    let payload_end = 20usize
        .checked_add(chunk_size)
        .ok_or_else(|| ContentStoreError::Invalid("invalid WebP chunk size".into()))?;
    if payload_end > expected_end {
        return Err(ContentStoreError::Invalid("truncated WebP chunk".into()));
    }
    let payload = &raw[20..payload_end];
    match chunk_fourcc {
        b"VP8 " => {
            if payload.len() < 10 {
                return Err(ContentStoreError::Invalid(
                    "truncated VP8 WebP chunk".into(),
                ));
            }
            // Bit 0 of frame tag must be 0 (keyframe) and sync code 9d 01 2a must match.
            if (payload[0] & 0x01) != 0 || payload[3..6] != [0x9D, 0x01, 0x2A] {
                return Err(ContentStoreError::Invalid(
                    "invalid VP8 WebP bitstream".into(),
                ));
            }
            let w = u32::from(u16::from_le_bytes([payload[6], payload[7]]) & 0x3FFF);
            let h = u32::from(u16::from_le_bytes([payload[8], payload[9]]) & 0x3FFF);
            Ok((w, h))
        }
        b"VP8L" => {
            if payload.len() < 5 || payload[0] != 0x2F {
                return Err(ContentStoreError::Invalid(
                    "invalid VP8L WebP bitstream".into(),
                ));
            }
            let bits = u32::from_le_bytes([payload[1], payload[2], payload[3], payload[4]]);
            let w = (bits & 0x3FFF) + 1;
            let h = ((bits >> 14) & 0x3FFF) + 1;
            Ok((w, h))
        }
        b"VP8X" => {
            if payload.len() < 10 {
                return Err(ContentStoreError::Invalid(
                    "truncated VP8X WebP chunk".into(),
                ));
            }
            let w = (u32::from(payload[4])
                | (u32::from(payload[5]) << 8)
                | (u32::from(payload[6]) << 16))
                + 1;
            let h = (u32::from(payload[7])
                | (u32::from(payload[8]) << 8)
                | (u32::from(payload[9]) << 16))
                + 1;
            Ok((w, h))
        }
        _ => Err(ContentStoreError::Invalid("unsupported WebP chunk".into())),
    }
}

fn content_type_for_ext(ext: &str) -> Option<&'static str> {
    match ext {
        ".png" => Some("image/png"),
        ".jpg" => Some("image/jpeg"),
        ".gif" => Some("image/gif"),
        ".webp" => Some("image/webp"),
        _ => None,
    }
}

fn valid_asset_segment(seg: &str) -> bool {
    !seg.is_empty()
        && seg != "."
        && seg != ".."
        && seg
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Filesystem-backed emoji/icon storage confined to `root_dir`.
pub struct FsEmojiAssetStore {
    root_dir: PathBuf,
    io_mu: Mutex<()>,
}

impl FsEmojiAssetStore {
    #[must_use]
    pub fn new(root_dir: impl AsRef<Path>) -> Self {
        Self {
            root_dir: root_dir.as_ref().to_path_buf(),
            io_mu: Mutex::new(()),
        }
    }

    fn reject_symlink(path: &Path) -> Result<(), ContentStoreError> {
        match fs::symlink_metadata(path) {
            Ok(meta) if meta.file_type().is_symlink() => {
                Err(ContentStoreError::Invalid("unsafe asset symlink".into()))
            }
            Ok(_) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(ContentStoreError::Unavailable(err.to_string())),
        }
    }

    fn safe_dir(&self, dir: &str) -> Result<PathBuf, ContentStoreError> {
        if self.root_dir.as_os_str().is_empty() || !valid_asset_segment(dir) {
            return Err(ContentStoreError::Invalid("unsafe asset path".into()));
        }
        Self::reject_symlink(&self.root_dir)?;
        let dir_path = self.root_dir.join(dir);
        Self::reject_symlink(&dir_path)?;
        Ok(dir_path)
    }

    fn find_existing(
        &self,
        dir_path: &Path,
        base: &str,
    ) -> Result<Option<(PathBuf, EmojiAssetInfo)>, ContentStoreError> {
        for ext in [".png", ".jpg", ".gif", ".webp"] {
            let file_name = format!("{base}{ext}");
            let candidate = dir_path.join(&file_name);
            let meta = match fs::symlink_metadata(&candidate) {
                Ok(m) => m,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
                Err(err) => return Err(ContentStoreError::Unavailable(err.to_string())),
            };
            if meta.file_type().is_symlink() {
                return Err(ContentStoreError::Invalid("unsafe asset symlink".into()));
            }
            if meta.is_file()
                && let Some(ct) = content_type_for_ext(ext)
            {
                return Ok(Some((
                    candidate,
                    EmojiAssetInfo {
                        base: base.to_string(),
                        file_name,
                        content_type: ct.to_string(),
                        extension: ext.to_string(),
                    },
                )));
            }
        }
        Ok(None)
    }

    fn create_temp_file(
        dir_path: &Path,
        base: &str,
    ) -> Result<(PathBuf, fs::File), ContentStoreError> {
        for _ in 0..8 {
            let mut rnd = [0u8; 8];
            getrandom::fill(&mut rnd).map_err(|e| ContentStoreError::Unavailable(e.to_string()))?;
            let tmp_name = format!(".{base}.{}.tmp", hex::encode(rnd));
            let tmp_path = dir_path.join(tmp_name);
            match fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&tmp_path)
            {
                Ok(file) => return Ok((tmp_path, file)),
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(err) => return Err(ContentStoreError::Unavailable(err.to_string())),
            }
        }
        Err(ContentStoreError::Unavailable(
            "failed to allocate temporary asset file".into(),
        ))
    }
}

impl EmojiAssetStore for FsEmojiAssetStore {
    fn write_image(
        &self,
        dir: &str,
        base: &str,
        extension: &str,
        data: &[u8],
    ) -> Result<String, ContentStoreError> {
        if !valid_asset_segment(base) || content_type_for_ext(extension).is_none() {
            return Err(ContentStoreError::Invalid("unsafe asset path".into()));
        }
        let _guard = self.io_mu.lock().unwrap_or_else(|e| e.into_inner());
        let dir_path = self.safe_dir(dir)?;
        fs::create_dir_all(&dir_path).map_err(|e| ContentStoreError::Unavailable(e.to_string()))?;
        Self::reject_symlink(&dir_path)?;

        let file_name = format!("{base}{extension}");
        let target_path = dir_path.join(&file_name);
        Self::reject_symlink(&target_path)?;

        // Write to a unique temp file, sync, and atomically rename BEFORE
        // removing prior extension variants so a failure never destroys the
        // existing asset or leaves a truncated file.
        let (tmp_path, mut tmp_file) = Self::create_temp_file(&dir_path, base)?;
        if let Err(err) = tmp_file.write_all(data).and_then(|()| tmp_file.sync_all()) {
            drop(tmp_file);
            let _ = fs::remove_file(&tmp_path);
            return Err(ContentStoreError::Unavailable(err.to_string()));
        }
        drop(tmp_file);
        if let Err(err) = fs::rename(&tmp_path, &target_path) {
            let _ = fs::remove_file(&tmp_path);
            return Err(ContentStoreError::Unavailable(err.to_string()));
        }
        for ext in [".png", ".jpg", ".gif", ".webp"] {
            if ext != extension {
                let old_path = dir_path.join(format!("{base}{ext}"));
                if Self::reject_symlink(&old_path).is_ok() {
                    let _ = fs::remove_file(old_path);
                }
            }
        }
        Ok(file_name)
    }

    fn remove_image(&self, dir: &str, base: &str) -> Result<bool, ContentStoreError> {
        if !valid_asset_segment(base) {
            return Err(ContentStoreError::Invalid("unsafe asset path".into()));
        }
        let _guard = self.io_mu.lock().unwrap_or_else(|e| e.into_inner());
        let dir_path = self.safe_dir(dir)?;
        let Some((path, _)) = self.find_existing(&dir_path, base)? else {
            return Err(ContentStoreError::NotFound);
        };
        fs::remove_file(path).map_err(|e| ContentStoreError::Unavailable(e.to_string()))?;
        Ok(true)
    }

    fn rename_image(
        &self,
        dir: &str,
        base: &str,
        new_base: &str,
    ) -> Result<String, ContentStoreError> {
        if !valid_asset_segment(base) || !valid_asset_segment(new_base) {
            return Err(ContentStoreError::Invalid("unsafe asset path".into()));
        }
        let _guard = self.io_mu.lock().unwrap_or_else(|e| e.into_inner());
        let dir_path = self.safe_dir(dir)?;
        let Some((src_path, info)) = self.find_existing(&dir_path, base)? else {
            return Err(ContentStoreError::NotFound);
        };
        if self.find_existing(&dir_path, new_base)?.is_some() {
            return Err(ContentStoreError::AlreadyExists);
        }
        let file_name = format!("{new_base}{}", info.extension);
        let dst_path = dir_path.join(&file_name);
        Self::reject_symlink(&dst_path)?;
        // Collision-safe non-overwriting rename via hard_link + remove_file.
        match fs::hard_link(&src_path, &dst_path) {
            Ok(()) => {
                if let Err(err) = fs::remove_file(&src_path) {
                    let _ = fs::remove_file(&dst_path);
                    return Err(ContentStoreError::Unavailable(err.to_string()));
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                return Err(ContentStoreError::AlreadyExists);
            }
            Err(_) => {
                // Fallback when filesystem does not support hard links: still
                // serialized under io_mu with an explicit non-existence check.
                match fs::symlink_metadata(&dst_path) {
                    Ok(_) => return Err(ContentStoreError::AlreadyExists),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => return Err(ContentStoreError::Unavailable(e.to_string())),
                }
                fs::rename(&src_path, &dst_path)
                    .map_err(|e| ContentStoreError::Unavailable(e.to_string()))?;
            }
        }
        Ok(file_name)
    }

    fn list_images(&self, dir: &str) -> Result<Vec<EmojiAssetInfo>, ContentStoreError> {
        let dir_path = self.safe_dir(dir)?;
        let entries = match fs::read_dir(&dir_path) {
            Ok(rd) => rd,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(err) => return Err(ContentStoreError::Unavailable(err.to_string())),
        };
        let mut by_base = BTreeMap::new();
        for entry in entries.flatten() {
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_symlink() || !ft.is_file() {
                continue;
            }
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            for ext in [".png", ".jpg", ".gif", ".webp"] {
                if let Some(base) = name.strip_suffix(ext)
                    && valid_asset_segment(base)
                    && let Some(ct) = content_type_for_ext(ext)
                {
                    by_base.insert(
                        base.to_string(),
                        EmojiAssetInfo {
                            base: base.to_string(),
                            file_name: name.clone(),
                            content_type: ct.to_string(),
                            extension: ext.to_string(),
                        },
                    );
                    break;
                }
            }
        }
        Ok(by_base.into_values().collect())
    }

    fn read_image(
        &self,
        dir: &str,
        base: &str,
    ) -> Result<(Vec<u8>, EmojiAssetInfo), ContentStoreError> {
        if !valid_asset_segment(base) {
            return Err(ContentStoreError::Invalid("unsafe asset path".into()));
        }
        let dir_path = self.safe_dir(dir)?;
        let Some((path, info)) = self.find_existing(&dir_path, base)? else {
            return Err(ContentStoreError::NotFound);
        };
        let raw = fs::read(path).map_err(|e| ContentStoreError::Unavailable(e.to_string()))?;
        Ok((raw, info))
    }
}

type EmojiAssetMap = BTreeMap<(String, String), (EmojiAssetInfo, Vec<u8>)>;

/// Thread-safe in-memory [`EmojiAssetStore`] for tests and embedded deployments.
#[derive(Default)]
pub struct InMemoryEmojiAssetStore {
    files: RwLock<EmojiAssetMap>,
}

impl EmojiAssetStore for InMemoryEmojiAssetStore {
    fn write_image(
        &self,
        dir: &str,
        base: &str,
        extension: &str,
        data: &[u8],
    ) -> Result<String, ContentStoreError> {
        let Some(ct) = content_type_for_ext(extension) else {
            return Err(ContentStoreError::Invalid(
                "unsupported image extension".into(),
            ));
        };
        if !valid_asset_segment(dir) || !valid_asset_segment(base) {
            return Err(ContentStoreError::Invalid("unsafe asset path".into()));
        }
        let file_name = format!("{base}{extension}");
        let info = EmojiAssetInfo {
            base: base.to_string(),
            file_name: file_name.clone(),
            content_type: ct.to_string(),
            extension: extension.to_string(),
        };
        self.files
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert((dir.to_string(), base.to_string()), (info, data.to_vec()));
        Ok(file_name)
    }

    fn remove_image(&self, dir: &str, base: &str) -> Result<bool, ContentStoreError> {
        let removed = self
            .files
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&(dir.to_string(), base.to_string()))
            .is_some();
        if removed {
            Ok(true)
        } else {
            Err(ContentStoreError::NotFound)
        }
    }

    fn rename_image(
        &self,
        dir: &str,
        base: &str,
        new_base: &str,
    ) -> Result<String, ContentStoreError> {
        if !valid_asset_segment(dir) || !valid_asset_segment(base) || !valid_asset_segment(new_base)
        {
            return Err(ContentStoreError::Invalid("unsafe asset path".into()));
        }
        let mut map = self.files.write().unwrap_or_else(|e| e.into_inner());
        let src_key = (dir.to_string(), base.to_string());
        let dst_key = (dir.to_string(), new_base.to_string());
        if !map.contains_key(&src_key) {
            return Err(ContentStoreError::NotFound);
        }
        if map.contains_key(&dst_key) {
            return Err(ContentStoreError::AlreadyExists);
        }
        let (mut info, data) = map.remove(&src_key).expect("checked present");
        let file_name = format!("{new_base}{}", info.extension);
        info.base = new_base.to_string();
        info.file_name = file_name.clone();
        map.insert(dst_key, (info, data));
        Ok(file_name)
    }

    fn list_images(&self, dir: &str) -> Result<Vec<EmojiAssetInfo>, ContentStoreError> {
        let map = self.files.read().unwrap_or_else(|e| e.into_inner());
        Ok(map
            .iter()
            .filter(|((d, _), _)| d == dir)
            .map(|(_, (info, _))| info.clone())
            .collect())
    }

    fn read_image(
        &self,
        dir: &str,
        base: &str,
    ) -> Result<(Vec<u8>, EmojiAssetInfo), ContentStoreError> {
        let map = self.files.read().unwrap_or_else(|e| e.into_inner());
        map.get(&(dir.to_string(), base.to_string()))
            .map(|(info, data)| (data.clone(), info.clone()))
            .ok_or(ContentStoreError::NotFound)
    }
}
