//! Wave 6C-1 [`ExtensionDispatcher`] implementation (`ChatContentExtension`)
//! and composable multi-extension router (`CompositeExtensionDispatcher`).

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use async_trait::async_trait;
use noxa_auth::{LoginFailureLimiter, LoginFailureLimiterConfig};
use noxa_authorization::RoleEvaluator;
use noxa_netproto::{
    AuthResponse, CAPABILITY_CONVERSATION_ACTIVITY, Frame, MSG_CHANNEL_ACCESS_PREVIEW,
    MSG_CHANNEL_INVITE_REQUEST, MSG_CHAT_DELETE, MSG_CHAT_DELIVERED, MSG_CHAT_EDIT,
    MSG_CHAT_FILTER_GET, MSG_CHAT_FILTER_SET, MSG_CHAT_HISTORY, MSG_CHAT_KEY_REQUEST, MSG_CHAT_PIN,
    MSG_CHAT_PINS, MSG_CHAT_REACT, MSG_CHAT_READ, MSG_CHAT_SEND, MSG_CONVERSATION_REQUEST,
    MSG_DISCUSSION_REQUEST, MSG_EMOJI_DELETE, MSG_EMOJI_GET, MSG_EMOJI_LIST, MSG_EMOJI_RENAME,
    MSG_EMOJI_UPLOAD, MSG_JOIN_CHANNEL, MSG_KICK_CLIENT, MSG_MEMBER_VOICE_SET, MSG_MOVE_CLIENT,
    MSG_POLL_REQUEST, MSG_TYPING, MSG_WEBHOOK_REQUEST, MessageType,
};
use tokio::sync::Mutex as AsyncMutex;

use crate::chat_handlers::SpoolWait;
use crate::chat_keys::ChatKeyManager;
use crate::chatx_handlers::{ChatFilterCache, SlowTracker, SpamTracker, TypingTracker};
use crate::content_store::{
    BanWriteStore, ChannelInviteStore, ChatStore, ContentServerHooks, ConversationStore,
    DiscussionStore, EmojiAssetStore, PgContentStore, PollStore, SpoolStore, WebhookStore,
};
use crate::conversations::{
    ConversationActivityRevocations, ConversationFileAccess, EVENT_CONVERSATION_READ,
    EVENT_CONVERSATION_TYPING,
};
use crate::deps::ExtensionDispatcher;
use crate::hub::{Client, DispatchError, TcpServer};
use crate::sync_utils::{ContextMutex, SlidingRateLimiter};

/// Bundles all Wave 6C-1 stores, managers, and runtime trackers and implements
/// [`ExtensionDispatcher`] for `TcpServer`.
pub struct ChatContentExtension {
    pub chat_keys: Option<Arc<ChatKeyManager>>,
    pub chat_store: Option<Arc<dyn ChatStore>>,
    pub spool_store: Option<Arc<dyn SpoolStore>>,
    pub invite_store: Option<Arc<dyn ChannelInviteStore>>,
    pub poll_store: Option<Arc<dyn PollStore>>,
    pub webhook_store: Option<Arc<dyn WebhookStore>>,
    pub conversation_store: Option<Arc<dyn ConversationStore>>,
    pub discussion_store: Option<Arc<dyn DiscussionStore>>,
    pub ban_write_store: Option<Arc<dyn BanWriteStore>>,
    pub emoji_store: Option<Arc<dyn EmojiAssetStore>>,
    pub extra_hooks: Option<Arc<dyn ContentServerHooks>>,

    pub(crate) chat_spam: SpamTracker,
    pub(crate) chat_slow: Arc<SlowTracker>,
    pub(crate) typing_rate: TypingTracker,
    pub(crate) chat_filters: ChatFilterCache,
    pub(crate) server_text_mu: ContextMutex,
    pub(crate) channel_password_limiter: Arc<LoginFailureLimiter>,
    pub(crate) conversation_read_rate: SlidingRateLimiter,
    pub(crate) conversation_signal_rate: SlidingRateLimiter,
    pub(crate) conversation_activity: ConversationActivityRevocations,
    pub(crate) conversation_files: Arc<ConversationFileAccess>,
    pub(crate) spool_await: StdMutex<HashMap<i64, SpoolWait>>,
    pub(crate) spool_delivery: [AsyncMutex<()>; 64],
    pub(crate) exclusive_mod_mu: AsyncMutex<()>,
    pub(crate) rot_pending: Arc<StdMutex<HashSet<i64>>>,
}

impl Default for ChatContentExtension {
    fn default() -> Self {
        Self::new()
    }
}

impl ChatContentExtension {
    /// Creates an empty extension with initialized runtime trackers; attach
    /// backends via the builder methods (`with_pg_store`, `with_chat_keys`, etc.).
    #[must_use]
    pub fn new() -> Self {
        Self {
            chat_keys: None,
            chat_store: None,
            spool_store: None,
            invite_store: None,
            poll_store: None,
            webhook_store: None,
            conversation_store: None,
            discussion_store: None,
            ban_write_store: None,
            emoji_store: None,
            extra_hooks: None,
            chat_spam: SpamTracker::new(),
            chat_slow: Arc::new(SlowTracker::new()),
            typing_rate: TypingTracker::new(),
            chat_filters: ChatFilterCache::default(),
            server_text_mu: ContextMutex::new(),
            channel_password_limiter: LoginFailureLimiter::new(LoginFailureLimiterConfig::default()),
            conversation_read_rate: SlidingRateLimiter::new(30, Duration::from_secs(3)),
            conversation_signal_rate: SlidingRateLimiter::new(30, Duration::from_secs(3)),
            conversation_activity: ConversationActivityRevocations::new(),
            conversation_files: Arc::new(ConversationFileAccess::new()),
            spool_await: StdMutex::new(HashMap::new()),
            spool_delivery: std::array::from_fn(|_| AsyncMutex::new(())),
            exclusive_mod_mu: AsyncMutex::new(()),
            rot_pending: Arc::new(StdMutex::new(HashSet::new())),
        }
    }

    /// Wires all content persistence traits to one production [`PgContentStore`].
    #[must_use]
    pub fn with_pg_store(mut self, pg: Arc<PgContentStore>) -> Self {
        self.chat_store = Some(Arc::clone(&pg) as Arc<dyn ChatStore>);
        self.spool_store = Some(Arc::clone(&pg) as Arc<dyn SpoolStore>);
        self.invite_store = Some(Arc::clone(&pg) as Arc<dyn ChannelInviteStore>);
        self.poll_store = Some(Arc::clone(&pg) as Arc<dyn PollStore>);
        self.webhook_store = Some(Arc::clone(&pg) as Arc<dyn WebhookStore>);
        self.conversation_store = Some(Arc::clone(&pg) as Arc<dyn ConversationStore>);
        self.discussion_store = Some(Arc::clone(&pg) as Arc<dyn DiscussionStore>);
        self.ban_write_store = Some(pg as Arc<dyn BanWriteStore>);
        self
    }

    #[must_use]
    pub fn with_chat_keys(mut self, keys: Arc<ChatKeyManager>) -> Self {
        self.chat_keys = Some(keys);
        self
    }

    #[must_use]
    pub fn with_emoji_store(mut self, store: Arc<dyn EmojiAssetStore>) -> Self {
        self.emoji_store = Some(store);
        self
    }

    #[must_use]
    pub fn with_extra_hooks(mut self, hooks: Arc<dyn ContentServerHooks>) -> Self {
        self.extra_hooks = Some(hooks);
        self
    }

    #[must_use]
    pub fn with_conversation_file_access(mut self, access: Arc<ConversationFileAccess>) -> Self {
        self.conversation_files = access;
        self
    }

    /// Returns the shared private-group file authorization table so sibling
    /// extensions (such as [`crate::FilesAssetsExtension`]) observe revocations.
    #[must_use]
    pub fn conversation_file_access(&self) -> Arc<ConversationFileAccess> {
        Arc::clone(&self.conversation_files)
    }
}

#[async_trait]
impl ExtensionDispatcher for ChatContentExtension {
    async fn dispatch(
        &self,
        server: &TcpServer,
        client: &Arc<Client>,
        msg_type: MessageType,
        frame: &Frame,
    ) -> Result<bool, DispatchError> {
        match msg_type {
            // Channels, Invites, Access Preview
            MSG_JOIN_CHANNEL => {
                self.handle_join_channel(server, client, msg_type, frame)
                    .await?;
                Ok(true)
            }
            MSG_MOVE_CLIENT => {
                self.handle_move_client(server, client, msg_type, frame)
                    .await?;
                Ok(true)
            }
            MSG_CHANNEL_INVITE_REQUEST => {
                self.handle_channel_invite(server, client, msg_type, frame)
                    .await?;
                Ok(true)
            }
            MSG_CHANNEL_ACCESS_PREVIEW => {
                self.handle_channel_access_preview(server, client, msg_type, frame)
                    .await?;
                Ok(true)
            }
            // Chat, ChatX, Filters, Keys, Emojis
            MSG_CHAT_SEND => {
                self.handle_chat_send(server, client, msg_type, frame)
                    .await?;
                Ok(true)
            }
            MSG_CHAT_HISTORY => {
                self.handle_chat_history(server, client, msg_type, frame)
                    .await?;
                Ok(true)
            }
            MSG_CHAT_KEY_REQUEST => {
                self.handle_chat_key_request(server, client, msg_type, frame)
                    .await?;
                Ok(true)
            }
            MSG_CHAT_EDIT => {
                self.handle_chat_edit(server, client, msg_type, frame)
                    .await?;
                Ok(true)
            }
            MSG_CHAT_DELETE => {
                self.handle_chat_delete(server, client, msg_type, frame)
                    .await?;
                Ok(true)
            }
            MSG_CHAT_PIN => {
                self.handle_chat_pin(server, client, msg_type, frame)
                    .await?;
                Ok(true)
            }
            MSG_CHAT_PINS => {
                self.handle_chat_pins(server, client, msg_type, frame)
                    .await?;
                Ok(true)
            }
            MSG_CHAT_REACT => {
                self.handle_chat_react(server, client, msg_type, frame)
                    .await?;
                Ok(true)
            }
            MSG_TYPING => {
                self.handle_typing(server, client, msg_type, frame).await?;
                Ok(true)
            }
            MSG_CHAT_DELIVERED => {
                self.handle_chat_delivered(server, client, msg_type, frame)
                    .await?;
                Ok(true)
            }
            MSG_CHAT_READ => {
                self.handle_chat_read(server, client, msg_type, frame)
                    .await?;
                Ok(true)
            }
            MSG_CHAT_FILTER_GET => {
                self.handle_chat_filter_get(server, client, msg_type)
                    .await?;
                Ok(true)
            }
            MSG_CHAT_FILTER_SET => {
                self.handle_chat_filter_set(server, client, msg_type, frame)
                    .await?;
                Ok(true)
            }
            MSG_EMOJI_UPLOAD => {
                self.handle_emoji_upload(server, client, msg_type, frame)
                    .await?;
                Ok(true)
            }
            MSG_EMOJI_DELETE => {
                self.handle_emoji_delete(server, client, msg_type, frame)
                    .await?;
                Ok(true)
            }
            MSG_EMOJI_RENAME => {
                self.handle_emoji_rename(server, client, msg_type, frame)
                    .await?;
                Ok(true)
            }
            MSG_EMOJI_LIST => {
                self.handle_emoji_list(server, client, msg_type).await?;
                Ok(true)
            }
            MSG_EMOJI_GET => {
                self.handle_emoji_get(server, client, msg_type, frame)
                    .await?;
                Ok(true)
            }
            // Conversations & Discussions
            MSG_CONVERSATION_REQUEST => {
                self.handle_conversation(server, client, msg_type, frame)
                    .await?;
                Ok(true)
            }
            MSG_DISCUSSION_REQUEST => {
                self.handle_discussion(server, client, msg_type, frame)
                    .await?;
                Ok(true)
            }
            // Polls & Webhooks
            MSG_POLL_REQUEST => {
                self.handle_poll(server, client, msg_type, frame).await?;
                Ok(true)
            }
            MSG_WEBHOOK_REQUEST => {
                self.handle_webhook(server, client, msg_type, frame).await?;
                Ok(true)
            }
            // Moderation
            MSG_KICK_CLIENT => {
                self.handle_kick_client(server, client, msg_type, frame)
                    .await?;
                Ok(true)
            }
            MSG_MEMBER_VOICE_SET => {
                self.handle_member_voice_set(server, client, msg_type, frame)
                    .await?;
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    fn capabilities(&self, _server: &TcpServer) -> Vec<&'static str> {
        let mut caps = Vec::new();
        if self.conversation_store.is_some() {
            caps.push(CAPABILITY_CONVERSATION_ACTIVITY);
        }
        caps
    }

    fn allow_event(&self, client: &Client, kind: &str, data: &[u8]) -> Option<bool> {
        if kind == EVENT_CONVERSATION_TYPING || kind == EVENT_CONVERSATION_READ {
            return Some(self.conversation_activity_deliverable(&client.unique_id(), data));
        }
        None
    }

    async fn on_authenticated(&self, server: &TcpServer, client: &Arc<Client>, user_id: i64) {
        self.deliver_spooled(server, client, user_id).await;
    }

    async fn on_disconnect(&self, _server: &Arc<TcpServer>, client: &Arc<Client>) {
        self.forget_spool_waits(client);
    }
}

/// Composes multiple [`ExtensionDispatcher`]s (e.g., Wave 6B devices + Wave 6C
/// chat/content + Wave 6D voice + Wave 6E roles) in registration order.
#[derive(Default)]
pub struct CompositeExtensionDispatcher {
    extensions: Vec<Arc<dyn ExtensionDispatcher>>,
}

impl CompositeExtensionDispatcher {
    #[must_use]
    pub fn new(extensions: Vec<Arc<dyn ExtensionDispatcher>>) -> Self {
        Self { extensions }
    }

    pub fn push(&mut self, ext: Arc<dyn ExtensionDispatcher>) {
        self.extensions.push(ext);
    }
}

#[async_trait]
impl ExtensionDispatcher for CompositeExtensionDispatcher {
    async fn dispatch(
        &self,
        server: &TcpServer,
        client: &Arc<Client>,
        msg_type: MessageType,
        frame: &Frame,
    ) -> Result<bool, DispatchError> {
        for ext in &self.extensions {
            if ext.dispatch(server, client, msg_type, frame).await? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn capabilities(&self, server: &TcpServer) -> Vec<&'static str> {
        let mut out = Vec::new();
        for ext in &self.extensions {
            for cap in ext.capabilities(server) {
                if !out.contains(&cap) {
                    out.push(cap);
                }
            }
        }
        out
    }

    fn allow_event(&self, client: &Client, kind: &str, data: &[u8]) -> Option<bool> {
        for ext in &self.extensions {
            if let Some(decision) = ext.allow_event(client, kind, data) {
                return Some(decision);
            }
        }
        None
    }

    async fn intercept_broadcast(
        &self,
        server: &TcpServer,
        client: &Arc<Client>,
        payload: &[u8],
    ) -> Result<bool, DispatchError> {
        for ext in &self.extensions {
            if ext.intercept_broadcast(server, client, payload).await? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    async fn write_auth_response(
        &self,
        server: &TcpServer,
        client: &Arc<Client>,
        resp: &mut AuthResponse,
    ) -> Result<bool, DispatchError> {
        for ext in &self.extensions {
            if ext.write_auth_response(server, client, resp).await? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    async fn filter_role_event(
        &self,
        server: &TcpServer,
        client: &Client,
        kind: &str,
        data: &[u8],
        evaluator: &RoleEvaluator,
    ) -> Option<bool> {
        for ext in &self.extensions {
            if let Some(decision) = ext
                .filter_role_event(server, client, kind, data, evaluator)
                .await
            {
                return Some(decision);
            }
        }
        None
    }

    async fn on_authenticated(&self, server: &TcpServer, client: &Arc<Client>, user_id: i64) {
        for ext in &self.extensions {
            ext.on_authenticated(server, client, user_id).await;
        }
    }

    async fn on_disconnect(&self, server: &Arc<TcpServer>, client: &Arc<Client>) {
        for ext in &self.extensions {
            ext.on_disconnect(server, client).await;
        }
    }

    fn carry_media_seat(
        &self,
        server: &TcpServer,
        client_id: &str,
        channel_id: i64,
    ) -> Option<Result<crate::media_e2ee::SeatUndo, noxa_netproto::MediaE2eeChannelFull>> {
        for ext in &self.extensions {
            if let Some(res) = ext.carry_media_seat(server, client_id, channel_id) {
                return Some(res);
            }
        }
        None
    }

    fn park_media_seat(&self, client_id: &str) {
        for ext in &self.extensions {
            ext.park_media_seat(client_id);
        }
    }

    fn park_media_seat_from(&self, client_id: &str, channel_id: i64) {
        for ext in &self.extensions {
            ext.park_media_seat_from(client_id, channel_id);
        }
    }

    fn release_media_seat(&self, client_id: &str) {
        for ext in &self.extensions {
            ext.release_media_seat(client_id);
        }
    }

    async fn on_conversation_member_removed(
        &self,
        server: &Arc<TcpServer>,
        conversation_id: &str,
        unique_id: &str,
    ) {
        for ext in &self.extensions {
            ext.on_conversation_member_removed(server, conversation_id, unique_id)
                .await;
        }
    }

    fn on_shutdown(&self) {
        for ext in &self.extensions {
            ext.on_shutdown();
        }
    }

    async fn on_shutdown_drain(&self, budget: std::time::Duration) {
        let deadline = std::time::Instant::now() + budget;
        for ext in &self.extensions {
            let rem = deadline.saturating_duration_since(std::time::Instant::now());
            ext.on_shutdown_drain(rem).await;
        }
    }

    fn decorate_snapshot(&self, snapshot: &mut noxa_broadcast::TreeSnapshot) {
        for ext in &self.extensions {
            ext.decorate_snapshot(snapshot);
        }
    }

    fn on_presence_changed(&self, server: &TcpServer, client_id: &str) {
        for ext in &self.extensions {
            ext.on_presence_changed(server, client_id);
        }
    }

    fn on_channel_joined(&self, server: &Arc<TcpServer>, client_id: &str) {
        for ext in &self.extensions {
            ext.on_channel_joined(server, client_id);
        }
    }

    async fn on_policy_reconcile(&self, server: &TcpServer, evaluator: &RoleEvaluator) {
        for ext in &self.extensions {
            ext.on_policy_reconcile(server, evaluator).await;
        }
    }
}
