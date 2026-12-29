//! Concrete production adapters connecting `noxa-server` extensions,
//! `noxa-store`, `noxa-authorization`, `noxa-rules`, `noxa-eventbus`,
//! `noxa-filetransfer`, `noxa-health`, `noxa-metrics`, `noxa-web`,
//! `noxa-deviceproof`, `noxa-recorder`, `noxa-channels`, and `noxa-webrtc`
//! cleanly with zero stubs.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::{Arc, OnceLock, Weak};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use bytes::Bytes;
use http::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, ORIGIN};
use http::{HeaderMap, HeaderName, HeaderValue, Request, Response, StatusCode};
use http_body_util::BodyExt as _;
use hyper::body::Incoming;
use ipnet::IpNet;
use noxa_authorization::{
    CommitError, Context as AuthContext, Error as AuthzError, PolicyBackend, RoleChange,
    RoleEvaluator, RolePolicy,
};
use noxa_channels::ChannelManager;
use noxa_eventbus::{AuthFailureRecorder, Bus, EventStreamHandler};
use noxa_filetransfer::{
    Error as FtError, FileStore, LinkRegistry, MutationRights, Principal as FtPrincipal,
    RequestContext as FtRequestContext, Server as FileTransferServer,
};
use noxa_health::{
    BoxError, BoxedBody, Handler, PeerInfo, RawHandler, boxed_bytes_response,
    check_secure_credentials, direct_loopback, handler_fn, peer_info,
};
use noxa_metrics::{METRICS_HANDLER_TIMEOUT, Metrics, Sink as MetricsSink};
use noxa_netproto::{
    AvatarGet, ChannelKey, ConversationMember, ConversationRequest, FileLink, MSG_AVATAR_GET,
    MSG_CHAT_SEND, MSG_CONVERSATION_REQUEST, MSG_FILE_LINK, MediaLimits, MediaLimitsChanged,
    MessageType, PasskeyCertificate, ReadMarker, VoiceDiagnostics, encode,
};
use noxa_recorder::{CancelToken, ChannelRecorder, TapRouter};
use noxa_rules::{Acceptance, Pending as RulesPending, Service as RulesService, Settings};
use noxa_server::{
    AssetStorage, AvatarReadHook, BackendError, CallPushNotice, ChannelLifecycleBackend,
    ChannelLifecycleStartFn, ChatContentExtension, ChatKeyManager, ChatKeySealer, Client,
    ContentServerHooks, ContentStoreError, ConversationMembersBackend, DeviceProofHook,
    DiagnosticHttpResponse, DispatchError, EventBusHook, FileTransferServerAdapter,
    FileTransferService, FileTransferTicket, FilesAssetsExtension, IncomingWebhookProcessor,
    IncomingWebhookRequest, MediaExtension, MediaLimitsBackend, MediaLimitsCommitter,
    MediaRecorderBackend, PgContentStore, PrivateCallStore, PushNotice, PushNotifyHook,
    ReconcileMediaHooks, RecordingBackend, RoleFileTransferOps, RolePolicyAuthority, RulesBackend,
    RulesInspectBackend, StartedRecording, TcpServer, VoiceDiagnosticsHook,
    WebRtcMediaLimitsCommitter, handle_stream_operator_diagnostics_http,
    handle_stream_route_diagnostics_http, handle_stream_timing_diagnostics_http,
    handle_voice_diagnostics_http, refresh_role_publishers,
};
use noxa_store::Store;
use noxa_web::{ControlServer, WsConn};
use noxa_webrtc::Voice as WebRtcVoice;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::runtime::Handle;
use tokio::sync::{oneshot, watch};

/// Executes `fut` synchronously on `handle` from any thread (plain OS thread,
/// Tokio async worker thread, Tokio `spawn_blocking` thread, or a
/// `current_thread` runtime) without panicking in `Handle::block_on` or
/// `tokio::task::block_in_place`.
pub(crate) fn block_on_runtime<F, T>(handle: &Handle, fut: F) -> T
where
    F: std::future::Future<Output = T> + Send,
    T: Send,
{
    if Handle::try_current().is_err() {
        return handle.block_on(fut);
    }
    std::thread::scope(|s| {
        s.spawn(|| handle.block_on(fut))
            .join()
            .unwrap_or_else(|payload| std::panic::resume_unwind(payload))
    })
}

// --- Active Role Policy Backend (prevents prepared/inactive setup from serving) ---

/// Implements [`noxa_authorization::PolicyBackend`] reading ONLY activated
/// `roles-v1` policies via [`Store::active_role_policy`] and committing
/// changes via [`Store::change_role_policy`].
pub struct ActiveRolePolicyBackend {
    store: Arc<Store>,
    handle: Handle,
}

impl ActiveRolePolicyBackend {
    #[must_use]
    pub fn new(store: Arc<Store>, handle: Handle) -> Self {
        Self { store, handle }
    }
}

impl PolicyBackend for ActiveRolePolicyBackend {
    fn role_policy(&self, ctx: &dyn AuthContext) -> Result<RolePolicy, AuthzError> {
        ctx.check()?;
        let store = Arc::clone(&self.store);
        block_on_runtime(
            &self.handle,
            async move { store.active_role_policy().await },
        )
        .map_err(map_store_to_authz)
    }

    fn change_role_policy(
        &self,
        ctx: &dyn AuthContext,
        actor_id: i64,
        change: &RoleChange,
    ) -> Result<RolePolicy, AuthzError> {
        ctx.check()?;
        let store = Arc::clone(&self.store);
        let change = change.clone();
        block_on_runtime(&self.handle, async move {
            store.change_role_policy(actor_id, change).await
        })
        .map_err(map_store_to_authz)
    }
}

/// Bridges a [`RolePolicyAuthority`] (in production, `FullAuthorityHandle`)
/// into [`noxa_channels::RoleAuthority`] so `ChannelManager` temporary-channel
/// pruning and public-pool maintenance serialize through `FullAuthorityHandle`'s
/// unified `policy_gate` and `closed` state instead of bypassing them.
pub struct FullAuthorityChannelsAdapter {
    authority: Arc<dyn RolePolicyAuthority>,
    handle: Handle,
}

impl FullAuthorityChannelsAdapter {
    #[must_use]
    pub fn new(authority: Arc<dyn RolePolicyAuthority>, handle: Handle) -> Arc<Self> {
        Arc::new(Self { authority, handle })
    }
}

impl noxa_channels::RoleAuthority for FullAuthorityChannelsAdapter {
    fn role_policy(&self) -> Result<RolePolicy, AuthzError> {
        let auth = Arc::clone(&self.authority);
        block_on_runtime(&self.handle, async move {
            let guard = auth.acquire_shared_policy().await?;
            Ok(guard.policy().clone())
        })
    }

    fn reload(&self) -> Result<(), AuthzError> {
        let auth = Arc::clone(&self.authority);
        block_on_runtime(&self.handle, async move { auth.reload().await })
    }

    fn change_lifecycle_policy(
        &self,
        expected_revision: i64,
        commit: Box<dyn FnOnce() -> Result<RolePolicy, CommitError> + Send>,
    ) -> Result<RolePolicy, AuthzError> {
        let auth = Arc::clone(&self.authority);
        block_on_runtime(&self.handle, async move {
            auth.change_lifecycle_policy_validated(
                expected_revision,
                None,
                Box::new(move || {
                    Box::pin(async move {
                        tokio::task::spawn_blocking(commit).await.map_err(|e| {
                            CommitError::from(AuthzError::Unavailable(Some(e.to_string())))
                        })?
                    })
                }),
            )
            .await
        })
    }
}

fn map_store_to_authz(err: noxa_store::Error) -> AuthzError {
    match err {
        noxa_store::Error::Authorization(a) => a,
        other => AuthzError::Unavailable(Some(other.to_string())),
    }
}

// --- PostgreSQL Rules Storage + Service Adapter ---

/// PostgreSQL-backed [`noxa_rules::Settings`] and [`noxa_rules::Acceptance`]
/// over `Arc<noxa_store::Store>`.
#[derive(Clone)]
pub struct PgRulesStore {
    store: Arc<Store>,
}

impl PgRulesStore {
    #[must_use]
    pub fn new(store: Arc<Store>) -> Self {
        Self { store }
    }
}

impl Settings for PgRulesStore {
    async fn get_server_setting(&self, key: &str) -> Result<(String, u32), noxa_rules::StoreError> {
        let client = self
            .store
            .pool()
            .get()
            .await
            .map_err(|e| -> noxa_rules::StoreError { Box::new(e) })?;
        let row = client
            .query_opt(
                "SELECT value, key_id FROM server_settings WHERE key = $1",
                &[&key],
            )
            .await
            .map_err(|e| -> noxa_rules::StoreError { Box::new(e) })?;
        match row {
            None => Ok((String::new(), 0)),
            Some(r) => {
                let value: String = r.get(0);
                let key_id_i64: i64 = r.get(1);
                let key_id = u32::try_from(key_id_i64.max(0)).unwrap_or(0);
                Ok((value, key_id))
            }
        }
    }

    async fn set_server_setting(
        &self,
        key: &str,
        value: &str,
        key_id: u32,
    ) -> Result<(), noxa_rules::StoreError> {
        let client = self
            .store
            .pool()
            .get()
            .await
            .map_err(|e| -> noxa_rules::StoreError { Box::new(e) })?;
        let key_id_i64 = i64::from(key_id);
        client
            .execute(
                "INSERT INTO server_settings (key, value, key_id) VALUES ($1, $2, $3) \
                 ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value, key_id = EXCLUDED.key_id",
                &[&key, &value, &key_id_i64],
            )
            .await
            .map_err(|e| -> noxa_rules::StoreError { Box::new(e) })?;
        Ok(())
    }
}

impl Acceptance for PgRulesStore {
    async fn accepted(&self, user_id: i64) -> Result<Option<String>, noxa_rules::StoreError> {
        let client = self
            .store
            .pool()
            .get()
            .await
            .map_err(|e| -> noxa_rules::StoreError { Box::new(e) })?;
        let row = client
            .query_opt(
                "SELECT rules_hash FROM server_rules_acceptance WHERE user_id = $1",
                &[&user_id],
            )
            .await
            .map_err(|e| -> noxa_rules::StoreError { Box::new(e) })?;
        Ok(row.map(|r| r.get::<_, String>(0)))
    }

    async fn accept(&self, user_id: i64, hash: &str) -> Result<(), noxa_rules::StoreError> {
        let client = self
            .store
            .pool()
            .get()
            .await
            .map_err(|e| -> noxa_rules::StoreError { Box::new(e) })?;
        client
            .execute(
                "INSERT INTO server_rules_acceptance (user_id, rules_hash, accepted_at) \
                 VALUES ($1, $2, NOW()) \
                 ON CONFLICT (user_id) DO UPDATE SET rules_hash = EXCLUDED.rules_hash, accepted_at = NOW()",
                &[&user_id, &hash],
            )
            .await
            .map_err(|e| -> noxa_rules::StoreError { Box::new(e) })?;
        Ok(())
    }

    async fn count(&self, hash: &str) -> Result<usize, noxa_rules::StoreError> {
        let client = self
            .store
            .pool()
            .get()
            .await
            .map_err(|e| -> noxa_rules::StoreError { Box::new(e) })?;
        let n: i64 = client
            .query_one(
                "SELECT COUNT(*) FROM server_rules_acceptance WHERE rules_hash = $1",
                &[&hash],
            )
            .await
            .map_err(|e| -> noxa_rules::StoreError { Box::new(e) })?
            .get(0);
        Ok(usize::try_from(n.max(0)).unwrap_or(0))
    }
}

/// Shared rules adapter serving both `TcpServer` ([`RulesBackend`]) and
/// `RolesAdminExtension` ([`RulesInspectBackend`]).
pub struct RulesServiceAdapter {
    service: RulesService<PgRulesStore, PgRulesStore>,
}

impl RulesServiceAdapter {
    #[must_use]
    pub fn new(store: Arc<Store>) -> Self {
        let pg = PgRulesStore::new(store);
        Self {
            service: RulesService::new(pg.clone(), pg),
        }
    }
}

#[async_trait]
impl RulesBackend for RulesServiceAdapter {
    async fn pending(&self, user_id: i64) -> Result<RulesPending, BackendError> {
        self.service
            .pending(user_id)
            .await
            .map_err(|e| BackendError::Internal(e.to_string()))
    }

    async fn text(&self) -> Result<(String, String), BackendError> {
        self.service
            .text()
            .await
            .map_err(|e| BackendError::Internal(e.to_string()))
    }

    async fn accept(&self, user_id: i64, hash: &str) -> Result<(), BackendError> {
        self.service
            .accept(user_id, hash)
            .await
            .map_err(|e| BackendError::Internal(e.to_string()))
    }
}

#[async_trait]
impl RulesInspectBackend for RulesServiceAdapter {
    async fn inspect(&self) -> Result<(String, String, i64), AuthzError> {
        let (text, hash, count) = self
            .service
            .inspect()
            .await
            .map_err(|e| AuthzError::Unavailable(Some(e.to_string())))?;
        Ok((text, hash, i64::try_from(count).unwrap_or(i64::MAX)))
    }
}

// --- EventBus & Metrics Adapters ---

/// Publishes integration events from `TcpServer` onto `noxa_eventbus::Bus`.
pub struct BusEventHook {
    bus: Bus,
}

impl BusEventHook {
    #[must_use]
    pub fn new(bus: Bus) -> Self {
        Self { bus }
    }
}

impl EventBusHook for BusEventHook {
    fn publish_integration_event(&self, event_type: &str, data: &[u8]) {
        self.bus.publish(event_type, data);
    }
}

/// Bridges `noxa_eventbus::AuthFailureRecorder` to `noxa_metrics::Metrics`.
pub struct MetricsAuthFailureRecorder {
    metrics: Arc<Metrics>,
}

impl MetricsAuthFailureRecorder {
    #[must_use]
    pub fn new(metrics: Arc<Metrics>) -> Self {
        Self { metrics }
    }
}

impl AuthFailureRecorder for MetricsAuthFailureRecorder {
    fn inc_auth_failure(&self, transport: &str, reason: &str) {
        self.metrics.inc_auth_failure(transport, reason);
    }
}

// --- ChatKeySealer & ConversationMembersBackend Adapters ---

/// Bridges Wave 6C-1's [`ChatKeyManager`] into Wave 6A's [`ChatKeySealer`].
pub struct ChatKeySealerAdapter {
    manager: Arc<ChatKeyManager>,
}

impl ChatKeySealerAdapter {
    #[must_use]
    pub fn new(manager: Arc<ChatKeyManager>) -> Self {
        Self { manager }
    }
}

#[async_trait]
impl ChatKeySealer for ChatKeySealerAdapter {
    fn configured(&self) -> bool {
        self.manager.configured()
    }

    async fn seal_current_for(
        &self,
        scope: i64,
        x25519_public_key: &str,
    ) -> Result<Option<ChannelKey>, BackendError> {
        let (key_id, _key) = self
            .manager
            .current(scope)
            .await
            .map_err(|e| BackendError::Internal(e.to_string()))?;
        let sealed = self
            .manager
            .seal_for(scope, key_id, x25519_public_key)
            .await
            .map_err(|e| BackendError::Internal(e.to_string()))?;
        Ok(Some(sealed))
    }

    async fn rotate_scope_key(&self, scope: i64) {
        if let Err(err) = self.manager.rotate(scope).await {
            tracing::warn!(scope, error = %err, "rotating scope key failed");
        }
    }
}

/// Bridges `Arc<PgContentStore>` to Wave 6B's [`ConversationMembersBackend`].
pub struct PgConversationMembersAdapter {
    store: Arc<PgContentStore>,
}

impl PgConversationMembersAdapter {
    #[must_use]
    pub fn new(store: Arc<PgContentStore>) -> Self {
        Self { store }
    }
}

#[async_trait]
impl ConversationMembersBackend for PgConversationMembersAdapter {
    async fn conversation_members(
        &self,
        unique_id: &str,
        conversation_id: &str,
    ) -> Result<Vec<ConversationMember>, BackendError> {
        let out = Arc::new(tokio::sync::Mutex::new(Vec::new()));
        let out_clone = Arc::clone(&out);
        let target_id = conversation_id.to_owned();
        let req = ConversationRequest {
            action: "list".to_owned(),
            ..ConversationRequest::default()
        };
        self.store
            .store()
            .with_conversations(unique_id, &req, move |res| {
                let out_inner = Arc::clone(&out_clone);
                async move {
                    if let Some(conv) = res.conversations.into_iter().find(|c| c.id == target_id) {
                        *out_inner.lock().await = conv.members;
                    }
                    Ok(())
                }
            })
            .await
            .map_err(BackendError::from)?;
        let members = std::mem::take(&mut *out.lock().await);
        Ok(members)
    }
}

// --- DeviceProofHook Adapter ---

/// Production [`DeviceProofHook`] backed by `noxa-deviceproof` and the live
/// `TcpServer` (bound via `OnceLock` after `TcpServer::new`).
pub struct ServerDeviceProofHook {
    server: OnceLock<Weak<TcpServer>>,
    olm_available: bool,
}

impl ServerDeviceProofHook {
    #[must_use]
    pub fn new(olm_available: bool) -> Arc<Self> {
        Arc::new(Self {
            server: OnceLock::new(),
            olm_available,
        })
    }

    pub fn bind_server(&self, server: &Arc<TcpServer>) {
        let _ = self.server.set(Arc::downgrade(server));
    }

    fn server(&self) -> Option<Arc<TcpServer>> {
        self.server.get().and_then(Weak::upgrade)
    }
}

#[async_trait]
impl DeviceProofHook for ServerDeviceProofHook {
    async fn device_login_principal(
        &self,
        public_key: &str,
    ) -> Result<Option<(String, i64)>, BackendError> {
        let Some(srv) = self.server() else {
            return Ok(None);
        };
        srv.device_login_principal_from_store(public_key).await
    }

    async fn session_device_rejection(
        &self,
        unique_id: &str,
        signing_key: &str,
        key_proven: bool,
        is_web_transport: bool,
    ) -> Result<Option<String>, BackendError> {
        let Some(srv) = self.server() else {
            return Ok(None);
        };
        let probe = Client::new(
            String::new(),
            String::new(),
            is_web_transport,
            String::new(),
            if is_web_transport { "ws" } else { "tcp" },
            None,
        );
        probe.set_auth_signing_key(signing_key.to_owned(), key_proven);
        srv.session_device_rejection_from_store(&probe, unique_id)
            .await
    }

    async fn attach_session_device(
        &self,
        client_id: &str,
        unique_id: &str,
        _signing_key: &str,
        _key_proven: bool,
    ) -> String {
        let Some(srv) = self.server() else {
            return String::new();
        };
        let Some(client) = srv.client_by_id(client_id) else {
            return String::new();
        };
        srv.attach_session_device_from_store(&client, unique_id)
            .await
    }

    fn olm_directory_available(&self) -> bool {
        self.olm_available
    }

    fn verify_passkey_certificate(
        &self,
        cert: &PasskeyCertificate,
        principal: &str,
        pinned_root_ed25519: &[u8; 32],
    ) -> Result<Option<[u8; 32]>, BackendError> {
        noxa_deviceproof::certificate_issuer(cert, principal, pinned_root_ed25519, None)
            .map(Some)
            .map_err(|e| BackendError::Internal(e.to_string()))
    }
}

// --- Cross-Extension Hooks (Content <-> Media <-> Files <-> Roles) ---

/// Connects [`ChatContentExtension`] to [`MediaExtension`] private calls,
/// [`noxa_filetransfer::Server`] channel/folder cleanup, and `TcpServer`
/// linked-device DM helpers.
pub struct ServerContentHooks {
    media: Arc<MediaExtension>,
    call_store: Option<Arc<dyn PrivateCallStore>>,
    push_hook: Option<Arc<dyn PushNotifyHook>>,
    ft: Arc<FileTransferServer<Store>>,
    handle: Handle,
    server: OnceLock<Weak<TcpServer>>,
}

impl ServerContentHooks {
    #[must_use]
    pub fn new(
        media: Arc<MediaExtension>,
        call_store: Option<Arc<dyn PrivateCallStore>>,
        push_hook: Option<Arc<dyn PushNotifyHook>>,
        ft: Arc<FileTransferServer<Store>>,
        handle: Handle,
    ) -> Arc<Self> {
        Arc::new(Self {
            media,
            call_store,
            push_hook,
            ft,
            handle,
            server: OnceLock::new(),
        })
    }

    pub fn bind_server(&self, server: &Arc<TcpServer>) {
        let _ = self.server.set(Arc::downgrade(server));
    }
}

#[async_trait]
impl ContentServerHooks for ServerContentHooks {
    fn remove_conversation_caller(&self, conversation_id: &str, unique_id: &str) {
        if let Some(srv) = self.server.get().and_then(Weak::upgrade) {
            let media = Arc::clone(&self.media);
            let store = self.call_store.clone();
            let push = self.push_hook.clone();
            let conv_id = conversation_id.to_owned();
            let uid = unique_id.to_owned();
            tokio::spawn(async move {
                media
                    .private_calls()
                    .remove_conversation_caller(&srv, store.as_ref(), push.as_ref(), &conv_id, &uid)
                    .await;
            });
        }
    }

    fn disconnect_private_call(&self, client_id: &str) {
        if let Some(srv) = self.server.get().and_then(Weak::upgrade) {
            let media = Arc::clone(&self.media);
            let store = self.call_store.clone();
            let push = self.push_hook.clone();
            let cid = client_id.to_owned();
            tokio::spawn(async move {
                media
                    .private_calls()
                    .disconnect_client(&srv, store.as_ref(), push.as_ref(), &cid)
                    .await;
            });
        }
    }

    fn tombstone_channel_data(&self, channel_id: i64) -> Result<(), ContentStoreError> {
        let ft = Arc::clone(&self.ft);
        block_on_runtime(&self.handle, async move {
            ft.tombstone_channel_data(channel_id).await
        })
        .map_err(|e| ContentStoreError::Unavailable(e.to_string()))
    }

    async fn delete_channel_data(&self, channel_id: i64) -> Result<(), ContentStoreError> {
        self.ft
            .delete_channel_data(channel_id, Some(Duration::from_secs(30)))
            .await
            .map_err(|e| ContentStoreError::Unavailable(e.to_string()))
    }

    async fn delete_folder(&self, scope: i64, folder: &str) -> Result<(), ContentStoreError> {
        self.ft
            .delete_folder(scope, folder)
            .await
            .map_err(|e| ContentStoreError::Unavailable(e.to_string()))
    }

    async fn requires_device_copies(&self, to_unique_id: &str) -> Result<bool, ContentStoreError> {
        let Some(srv) = self.server.get().and_then(Weak::upgrade) else {
            return Ok(false);
        };
        srv.requires_device_copies(to_unique_id)
            .await
            .map_err(|e| ContentStoreError::Unavailable(e.to_string()))
    }

    async fn send_direct_copies(
        &self,
        server: &TcpServer,
        client: &Client,
        msg: &noxa_netproto::ChatSend,
    ) -> Result<bool, DispatchError> {
        server
            .send_direct_copies(client, MSG_CHAT_SEND, msg)
            .await?;
        Ok(true)
    }

    async fn check_conversation_devices(
        &self,
        server: &TcpServer,
        client: &Client,
        req: &ConversationRequest,
    ) -> Result<bool, DispatchError> {
        server
            .check_conversation_devices(client, MSG_CONVERSATION_REQUEST, req)
            .await
    }

    fn sync_read(&self, client: &Client, marker: ReadMarker) {
        if let Some(srv) = self.server.get().and_then(Weak::upgrade) {
            let tag = noxa_server::read_tag(&marker);
            if !tag.is_empty() {
                srv.push_clear(&client.unique_id(), &tag, &client.current_device_id());
            }
        }
    }

    fn push_notify(&self, unique_id: &str, kind: &str, tag: &str, from: &str) {
        if let Some(srv) = self.server.get().and_then(Weak::upgrade) {
            srv.push_notify(
                unique_id.to_owned(),
                PushNotice {
                    kind: kind.to_owned(),
                    tag: tag.to_owned(),
                    from: from.to_owned(),
                    place: String::new(),
                    video: false,
                },
            );
        }
    }
}

/// Connects [`RolesAdminExtension`] reconciliation to [`MediaExtension`],
/// [`WebRtcVoice`], [`ChannelRecorder`], and [`AssetStorage`].
pub struct ServerReconcileMediaHooks {
    media: Arc<MediaExtension>,
    voice: Arc<WebRtcVoice>,
    recorder: Arc<ChannelRecorder>,
    call_store: Option<Arc<dyn PrivateCallStore>>,
    push_hook: Option<Arc<dyn PushNotifyHook>>,
    file_root: PathBuf,
    server: OnceLock<Weak<TcpServer>>,
}

impl ServerReconcileMediaHooks {
    #[must_use]
    pub fn new(
        media: Arc<MediaExtension>,
        voice: Arc<WebRtcVoice>,
        recorder: Arc<ChannelRecorder>,
        call_store: Option<Arc<dyn PrivateCallStore>>,
        push_hook: Option<Arc<dyn PushNotifyHook>>,
        file_root: PathBuf,
    ) -> Arc<Self> {
        Arc::new(Self {
            media,
            voice,
            recorder,
            call_store,
            push_hook,
            file_root,
            server: OnceLock::new(),
        })
    }

    pub fn bind_server(&self, server: &Arc<TcpServer>) {
        let _ = self.server.set(Arc::downgrade(server));
    }
}

impl ReconcileMediaHooks for ServerReconcileMediaHooks {
    fn set_whisper(&self, client_id: &str, clients: &[&str], channels: &[i64], active: bool) {
        self.voice.set_whisper(client_id, clients, channels, active);
    }

    fn revoke_video(&self, client_id: &str, slot: &str) {
        self.voice.revoke_video(client_id, slot);
    }

    fn refresh_subscriber(&self, client_id: &str) {
        self.voice.refresh_subscriber(client_id);
    }

    fn refresh_publishers(&self, after: &RoleEvaluator) {
        if let (Some(srv), Some(voice)) = (
            self.server.get().and_then(Weak::upgrade),
            self.media.voice(),
        ) {
            refresh_role_publishers(
                &srv,
                voice.as_ref(),
                &self.media.voice_state().publisher_guard_mu,
                after,
            );
        }
    }

    fn park_media_seat(&self, client_id: &str) {
        self.media.seats().park(client_id);
    }

    fn park_media_seat_from(&self, client_id: &str, channel_id: i64) {
        self.media.seats().park_from(client_id, channel_id);
    }

    fn release_media_seat(&self, client_id: &str) {
        self.media.seats().release(client_id);
    }

    fn forget_voice_connecting(&self, client_id: &str) {
        self.media.voice_state().connecting.forget(client_id);
    }

    fn disconnect_private_call(&self, client_id: &str) {
        if let Some(srv) = self.server.get().and_then(Weak::upgrade) {
            let media = Arc::clone(&self.media);
            let store = self.call_store.clone();
            let push = self.push_hook.clone();
            let cid = client_id.to_owned();
            if let Ok(handle) = Handle::try_current() {
                handle.spawn(async move {
                    media
                        .private_calls()
                        .disconnect_client(&srv, store.as_ref(), push.as_ref(), &cid)
                        .await;
                });
            }
        }
    }

    fn remove_channel_icon(&self, channel_id: i64) -> Result<(), String> {
        let storage = AssetStorage::new(&self.file_root);
        storage
            .remove_image("icons", &channel_id.to_string())
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    fn stop_recording(&self, channel_id: i64) -> Option<Result<(), String>> {
        Some(self.recorder.stop(channel_id).map_err(|e| e.to_string()))
    }
}

/// Connects [`RolesAdminExtension`] integration media-limits RPCs to
/// [`MediaExtension::media_limits`].
pub struct ServerMediaLimitsBackend {
    media: Arc<MediaExtension>,
    committer: Arc<dyn MediaLimitsCommitter>,
    server: OnceLock<Weak<TcpServer>>,
}

impl ServerMediaLimitsBackend {
    #[must_use]
    pub fn new(
        media: Arc<MediaExtension>,
        committer: Arc<WebRtcMediaLimitsCommitter>,
    ) -> Arc<Self> {
        Arc::new(Self {
            media,
            committer: committer as Arc<dyn MediaLimitsCommitter>,
            server: OnceLock::new(),
        })
    }

    pub fn bind_server(&self, server: &Arc<TcpServer>) {
        let _ = self.server.set(Arc::downgrade(server));
    }
}

#[async_trait]
impl MediaLimitsBackend for ServerMediaLimitsBackend {
    fn snapshot(&self) -> MediaLimitsChanged {
        match self.server.get().and_then(Weak::upgrade) {
            Some(srv) => self.media.media_limits().snapshot(&srv),
            None => MediaLimitsChanged::default(),
        }
    }

    async fn save(
        &self,
        actor_uid: &str,
        limits: &MediaLimits,
    ) -> Result<MediaLimitsChanged, AuthzError> {
        let Some(srv) = self.server.get().and_then(Weak::upgrade) else {
            return Err(AuthzError::Unavailable(Some(
                "control server unavailable".to_owned(),
            )));
        };
        self.media
            .media_limits()
            .save_media_limits(&srv, Some(&self.committer), actor_uid, *limits)
            .await
            .map_err(|e| match e {
                noxa_server::MediaLimitsError::Invalid => AuthzError::RoleInvalid(None),
                other => AuthzError::Unavailable(Some(other.to_string())),
            })
    }
}

/// Connects [`RolesAdminExtension`] role-scoped file transfer commands to
/// [`FileTransferServerAdapter`] and [`FilesAssetsExtension`].
pub struct ServerRoleFileTransferOps<S: FileStore = Store> {
    ft_adapter: Arc<FileTransferServerAdapter<S>>,
    files_ext: Arc<FilesAssetsExtension>,
    handle: Handle,
}

impl<S: FileStore> ServerRoleFileTransferOps<S> {
    #[must_use]
    pub fn new(
        ft_adapter: Arc<FileTransferServerAdapter<S>>,
        files_ext: Arc<FilesAssetsExtension>,
        handle: Handle,
    ) -> Arc<Self> {
        Arc::new(Self {
            ft_adapter,
            files_ext,
            handle,
        })
    }
}

fn ft_request_context(principal: FtPrincipal, rights: MutationRights) -> FtRequestContext {
    FtRequestContext::new()
        .with_principal(principal)
        .with_mutation_rights(rights.scope, rights.uploader, rights.manage_others)
}

#[async_trait]
impl<S: FileStore> RoleFileTransferOps for ServerRoleFileTransferOps<S> {
    async fn init_upload(
        &self,
        principal: FtPrincipal,
        rights: MutationRights,
        channel_id: i64,
        folder: &str,
        name: &str,
        size: i64,
        uploader: &str,
        quota_mb: i64,
    ) -> Result<FileTransferTicket, String> {
        let ctx = ft_request_context(principal, rights);
        let (transfer_id, token) = self
            .ft_adapter
            .init_upload(&ctx, channel_id, folder, name, size, uploader, quota_mb)
            .await
            .map_err(|e| e.to_string())?;
        Ok(FileTransferTicket {
            transfer_id,
            token,
            resumable: false,
            resume_offset: 0,
        })
    }

    async fn init_resumable_upload(
        &self,
        principal: FtPrincipal,
        rights: MutationRights,
        channel_id: i64,
        folder: &str,
        name: &str,
        size: i64,
        uploader: &str,
        quota_mb: i64,
        sha256: &str,
    ) -> Result<FileTransferTicket, String> {
        let ctx = ft_request_context(principal, rights);
        let (transfer_id, token, resume_offset, resumable) = self
            .ft_adapter
            .init_resumable_upload(
                &ctx, channel_id, folder, name, size, uploader, quota_mb, sha256,
            )
            .await
            .map_err(|e| e.to_string())?;
        Ok(FileTransferTicket {
            transfer_id,
            token,
            resumable,
            resume_offset,
        })
    }

    async fn init_download(
        &self,
        principal: FtPrincipal,
        rights: MutationRights,
        channel_id: i64,
        folder: &str,
        name: &str,
    ) -> Result<FileTransferTicket, String> {
        let ctx = ft_request_context(principal, rights);
        let (transfer_id, token) = self
            .ft_adapter
            .init_download(&ctx, channel_id, folder, name)
            .await
            .map_err(|e| e.to_string())?;
        Ok(FileTransferTicket {
            transfer_id,
            token,
            resumable: false,
            resume_offset: 0,
        })
    }

    fn port(&self) -> u16 {
        FileTransferService::port(self.ft_adapter.as_ref())
    }

    fn fingerprint(&self) -> String {
        FileTransferService::fingerprint(self.ft_adapter.as_ref())
    }

    fn revoke_transfers(&self, keep: &(dyn Fn(FtPrincipal, i64, &str) -> bool + Send + Sync)) {
        let ft = Arc::clone(self.ft_adapter.inner());
        block_on_runtime(&self.handle, async {
            ft.revoke_transfers(|p: &FtPrincipal, scope: i64, dir: &str| {
                keep(p.clone(), scope, dir)
            })
            .await;
        });
    }

    fn tombstone_channel_data(&self, channel_id: i64) -> Result<(), String> {
        let ft = Arc::clone(self.ft_adapter.inner());
        block_on_runtime(&self.handle, async move {
            ft.tombstone_channel_data(channel_id).await
        })
        .map_err(|e| e.to_string())
    }

    async fn file_manage_allowed(
        &self,
        client: &Client,
        channel_id: i64,
        folder: &str,
        name: &str,
        manage_others: bool,
    ) -> Result<(), BackendError> {
        if manage_others {
            return Ok(());
        }
        let rec = self
            .ft_adapter
            .get_file(channel_id, folder, name)
            .await
            .map_err(|e| BackendError::Internal(e.to_string()))?;
        match rec {
            Some(file) if file.uploader == client.unique_id() => Ok(()),
            Some(_) => Err(BackendError::Unavailable(
                "file is owned by another user".to_owned(),
            )),
            None => Err(BackendError::NotFound),
        }
    }

    async fn file_link_allowed(
        &self,
        server: &TcpServer,
        client: &Client,
        origin: MessageType,
        msg: FileLink,
        _principal: FtPrincipal,
        _rights: MutationRights,
    ) -> Result<(), DispatchError> {
        let frame = encode(MSG_FILE_LINK, &msg)
            .map_err(|e| DispatchError::Protocol(format!("encoding file link: {e}")))?;
        self.files_ext
            .handle_file_link(server, client, origin, &frame)
            .await
    }

    async fn guard_conversation_transfer(
        &self,
        ctx: &FtRequestContext,
        client: &Client,
        scope: i64,
    ) -> Result<(), FtError> {
        self.files_ext
            .guard_conversation_transfer(ctx, client, scope)
            .await
    }

    async fn authorize_conversation_file(
        &self,
        unique_id: &str,
        folder: &str,
        direction: &str,
        name: &str,
    ) -> Result<(), String> {
        self.files_ext
            .authorize_conversation_file(unique_id, folder, direction, name)
            .await
            .map_err(str::to_owned)
    }
}

/// Connects [`RolesAdminExtension`] avatar reads to [`FilesAssetsExtension`].
pub struct ServerAvatarReadHook {
    files_ext: Arc<FilesAssetsExtension>,
}

impl ServerAvatarReadHook {
    #[must_use]
    pub fn new(files_ext: Arc<FilesAssetsExtension>) -> Arc<Self> {
        Arc::new(Self { files_ext })
    }
}

#[async_trait]
impl AvatarReadHook for ServerAvatarReadHook {
    async fn read_avatar(
        &self,
        server: &TcpServer,
        client: &Client,
        origin: MessageType,
        msg: AvatarGet,
    ) -> Result<(), DispatchError> {
        let frame = encode(MSG_AVATAR_GET, &msg)
            .map_err(|e| DispatchError::Protocol(format!("encoding avatar_get: {e}")))?;
        self.files_ext
            .handle_avatar_get(server, client, origin, &frame)
            .await
    }
}

/// Connects [`RolesAdminExtension`] client-info voice diagnostics to
/// [`MediaExtension`].
pub struct ServerVoiceDiagnosticsHook {
    media: Arc<MediaExtension>,
    server: OnceLock<Weak<TcpServer>>,
}

impl ServerVoiceDiagnosticsHook {
    #[must_use]
    pub fn new(media: Arc<MediaExtension>) -> Arc<Self> {
        Arc::new(Self {
            media,
            server: OnceLock::new(),
        })
    }

    pub fn bind_server(&self, server: &Arc<TcpServer>) {
        let _ = self.server.set(Arc::downgrade(server));
    }
}

impl VoiceDiagnosticsHook for ServerVoiceDiagnosticsHook {
    fn voice_diagnostics(&self, target: &Client) -> Option<VoiceDiagnostics> {
        let srv = self.server.get().and_then(Weak::upgrade)?;
        self.media.voice_state().voice_diagnostics(
            &srv,
            self.media.voice().map(Arc::as_ref),
            target,
        )
    }
}

// --- MediaExtension Backend Adapters ---

/// Bridges `Arc<ChannelManager>` into Wave 6D's [`ChannelLifecycleBackend`].
pub struct ChannelManagerLifecycleBackend {
    channels: Arc<ChannelManager>,
    state: Arc<noxa_state::Manager>,
    recorder: Arc<ChannelRecorder>,
}

impl ChannelManagerLifecycleBackend {
    #[must_use]
    pub fn new(
        channels: Arc<ChannelManager>,
        state: Arc<noxa_state::Manager>,
        recorder: Arc<ChannelRecorder>,
    ) -> Arc<Self> {
        Arc::new(Self {
            channels,
            state,
            recorder,
        })
    }
}

#[async_trait]
impl ChannelLifecycleBackend for ChannelManagerLifecycleBackend {
    async fn channel_exists(&self, channel_id: i64) -> bool {
        self.state.get_channel(channel_id).is_some()
    }

    async fn with_channel_lifecycle(
        &self,
        channel_id: i64,
        op: ChannelLifecycleStartFn,
    ) -> Result<StartedRecording, BackendError> {
        let state = Arc::clone(&self.state);
        let recorder = Arc::clone(&self.recorder);
        match self
            .channels
            .with_channel_lifecycle_async(channel_id, || async move {
                let started = op().await?;
                if state.get_channel(channel_id).is_none() {
                    let _ = recorder.stop(channel_id);
                    return Err(BackendError::NotFound);
                }
                Ok(started)
            })
            .await
        {
            Ok(res) => res,
            Err(noxa_channels::Error::ChannelNotFound) => Err(BackendError::NotFound),
            Err(err) => Err(BackendError::Internal(err.to_string())),
        }
    }
}

/// Bridges `Arc<noxa_recorder::ChannelRecorder>` into Wave 6A's
/// [`RecordingBackend`] and Wave 6D's [`MediaRecorderBackend`].
pub struct ChannelRecorderBackend {
    recorder: Arc<ChannelRecorder>,
    voice: Arc<WebRtcVoice>,
}

impl ChannelRecorderBackend {
    #[must_use]
    pub fn new(recorder: Arc<ChannelRecorder>, voice: Arc<WebRtcVoice>) -> Arc<Self> {
        Arc::new(Self { recorder, voice })
    }
}

impl RecordingBackend for ChannelRecorderBackend {
    fn stop(&self, channel_id: i64) -> Result<(), BackendError> {
        self.recorder
            .stop(channel_id)
            .map_err(|e| BackendError::Internal(e.to_string()))
    }

    fn close(&self) -> Result<(), BackendError> {
        self.recorder
            .close()
            .map_err(|e| BackendError::Internal(e.to_string()))
    }
}

#[async_trait]
impl MediaRecorderBackend for ChannelRecorderBackend {
    async fn start(&self, channel_id: i64) -> Result<StartedRecording, BackendError> {
        let recorder = Arc::clone(&self.recorder);
        let voice = Arc::clone(&self.voice);
        let session = tokio::task::spawn_blocking(move || {
            let cancel = CancelToken::new();
            let tap_router: Arc<dyn TapRouter> = Arc::new(VoiceTapRouter(voice));
            recorder.start(&cancel, channel_id, tap_router)
        })
        .await
        .map_err(|e| BackendError::Internal(format!("recording start task failed: {e}")))?
        .map_err(|e| BackendError::Internal(e.to_string()))?;

        let (done_tx, done_rx) = oneshot::channel();
        let done_signal = session.done().clone();
        tokio::task::spawn_blocking(move || {
            done_signal.wait();
            let _ = done_tx.send(());
        });

        Ok(StartedRecording {
            file_path: session.file_path.to_string_lossy().into_owned(),
            done: Some(done_rx),
        })
    }

    fn stop(&self, channel_id: i64) -> Result<(), BackendError> {
        self.recorder
            .stop(channel_id)
            .map_err(|e| BackendError::Internal(e.to_string()))
    }
}

struct VoiceTapRouter(Arc<WebRtcVoice>);

impl TapRouter for VoiceTapRouter {
    fn add_tap(
        &self,
        channel_id: i64,
        tap_id: &str,
        audio: Option<Arc<dyn noxa_webrtc::TrackWriter>>,
        video: Option<Arc<dyn noxa_webrtc::TrackWriter>>,
    ) {
        self.0.add_tap(channel_id, tap_id, audio, video);
    }

    fn remove_tap(&self, tap_id: &str) {
        self.0.remove_tap(tap_id);
    }

    fn request_source_keyframe(&self, publisher: &str, slot: &str, ssrc: u32) {
        self.0.request_source_keyframe(publisher, slot, ssrc);
    }
}

/// Bridges Wave 6D private-call push notifications into `TcpServer`.
pub struct ServerPushNotifyHook {
    server: OnceLock<Weak<TcpServer>>,
}

impl ServerPushNotifyHook {
    #[must_use]
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            server: OnceLock::new(),
        })
    }

    pub fn bind_server(&self, server: &Arc<TcpServer>) {
        let _ = self.server.set(Arc::downgrade(server));
    }
}

#[async_trait]
impl PushNotifyHook for ServerPushNotifyHook {
    async fn push_reachable(&self, uid: &str) -> bool {
        let Some(srv) = self.server.get().and_then(Weak::upgrade) else {
            return false;
        };
        let Some(store) = srv.deps().push_store.as_ref() else {
            return false;
        };
        if srv.deps().push_sender.is_none() {
            return false;
        }
        store
            .push_subscriptions(uid)
            .await
            .is_ok_and(|subs| !subs.is_empty())
    }

    fn push_notify(&self, uid: &str, notice: CallPushNotice) {
        if let Some(srv) = self.server.get().and_then(Weak::upgrade) {
            srv.push_notify(
                uid.to_owned(),
                PushNotice {
                    kind: notice.kind.to_owned(),
                    tag: notice.tag,
                    from: notice.from,
                    place: String::new(),
                    video: false,
                },
            );
        }
    }

    fn push_clear(&self, uid: &str, tag: &str) {
        if let Some(srv) = self.server.get().and_then(Weak::upgrade) {
            srv.push_clear(uid, tag, "");
        }
    }
}

// --- WebSocket Control & File-Transfer Adapters for `noxa-web` ---

/// Bridges a [`WsConn`] binary WebSocket stream onto an in-memory
/// `tokio::io::DuplexStream` (`AsyncRead + AsyncWrite + Unpin + Send + 'static`)
/// using two independent directional tasks so inbound RFC 6455 frame decoding
/// is never cancelled by outbound writes and full-duplex traffic larger than
/// the pipe buffer cannot deadlock.
pub fn bridge_ws_conn(ws: WsConn, shutdown: watch::Receiver<bool>) -> tokio::io::DuplexStream {
    let (client_end, bridge_end) = tokio::io::duplex(64 * 1024);
    let (mut pipe_read, mut pipe_write) = tokio::io::split(bridge_end);
    let (mut ws_read, ws_write) = ws.split();
    let ws_write_close = ws_write.clone();
    let (out_done_tx, mut out_done_rx) = watch::channel(false);

    let mut shutdown_in = shutdown.clone();
    let mut inbound = tokio::spawn(async move {
        let mut ws_buf = vec![0u8; 16 * 1024];
        loop {
            let n = tokio::select! {
                biased;
                _ = wait_watch_true(&mut shutdown_in) => break,
                res = ws_read.read_bytes(&mut ws_buf) => match res {
                    Ok(0) | Err(_) => break,
                    Ok(n) => n,
                }
            };
            tokio::select! {
                biased;
                _ = wait_watch_true(&mut shutdown_in) => break,
                res = pipe_write.write_all(&ws_buf[..n]) => {
                    if res.is_err() {
                        break;
                    }
                }
            }
        }
        let _ = pipe_write.shutdown().await;
    });

    let mut shutdown_out = shutdown.clone();
    let outbound = tokio::spawn(async move {
        let mut pipe_buf = vec![0u8; 16 * 1024];
        loop {
            let n = tokio::select! {
                biased;
                _ = wait_watch_true(&mut shutdown_out) => break,
                res = pipe_read.read(&mut pipe_buf) => match res {
                    Ok(0) | Err(_) => break,
                    Ok(n) => n,
                }
            };
            tokio::select! {
                biased;
                _ = wait_watch_true(&mut shutdown_out) => break,
                res = ws_write.write_bytes(&pipe_buf[..n]) => {
                    if res.is_err() {
                        break;
                    }
                }
            }
        }
        let _ = ws_write.close().await;
        let _ = out_done_tx.send(true);
    });

    let mut shutdown_coord = shutdown;
    tokio::spawn(async move {
        tokio::select! {
            biased;
            _ = wait_watch_true(&mut shutdown_coord) => {
                inbound.abort();
                outbound.abort();
                let _ = ws_write_close.close().await;
            }
            _ = wait_watch_true(&mut out_done_rx) => {
                // Outbound ended (server closed pipe or WS write failed); give
                // inbound a brief window to observe EOF/Close before aborting.
                if tokio::time::timeout(Duration::from_secs(2), &mut inbound)
                    .await
                    .is_err()
                {
                    inbound.abort();
                }
                let _ = outbound.await;
            }
        }
    });
    client_end
}

async fn wait_watch_true(rx: &mut watch::Receiver<bool>) {
    if *rx.borrow() {
        return;
    }
    if rx.wait_for(|&v| v).await.is_err() {
        std::future::pending::<()>().await;
    }
}

/// Bridges `Arc<TcpServer>` to `noxa_web::ControlServer` for `/ws`.
pub struct WebControlAdapter {
    server: Arc<TcpServer>,
    allow_anonymous: bool,
}

impl WebControlAdapter {
    #[must_use]
    pub fn new(server: Arc<TcpServer>, allow_anonymous: bool) -> Arc<Self> {
        Arc::new(Self {
            server,
            allow_anonymous,
        })
    }
}

impl ControlServer for WebControlAdapter {
    fn serve_external_conn(
        &self,
        conn: WsConn,
        shutdown: watch::Receiver<bool>,
    ) -> noxa_web::BoxFuture<'static, Result<(), String>> {
        let server = Arc::clone(&self.server);
        Box::pin(async move {
            let info = noxa_server::ExternalConnInfo {
                remote_addr: conn.remote_addr().to_string(),
                web_transport: true,
                web_origin: conn.web_origin().to_owned(),
                transport_label: "ws",
            };
            let stream = bridge_ws_conn(conn, shutdown);
            server
                .serve_external_conn(stream, info)
                .await
                .map_err(|e| e.to_string())
        })
    }

    fn web_guest_login_policy(&self) -> (bool, bool) {
        (
            self.allow_anonymous,
            !self.server.deps().server_password_hash.is_empty(),
        )
    }
}

/// Bridges `Arc<noxa_filetransfer::Server<Store>>` to `noxa_web::ControlServer`
/// for `/ft`.
pub struct WebFileTransferAdapter {
    ft: Arc<FileTransferServer<Store>>,
}

impl WebFileTransferAdapter {
    #[must_use]
    pub fn new(ft: Arc<FileTransferServer<Store>>) -> Arc<Self> {
        Arc::new(Self { ft })
    }
}

impl ControlServer for WebFileTransferAdapter {
    fn serve_external_conn(
        &self,
        conn: WsConn,
        shutdown: watch::Receiver<bool>,
    ) -> noxa_web::BoxFuture<'static, Result<(), String>> {
        let ft = Arc::clone(&self.ft);
        Box::pin(async move {
            let remote = conn.remote_addr().to_string();
            let stream = bridge_ws_conn(conn, shutdown);
            ft.serve_external_conn(stream, &remote)
                .await
                .map_err(|e| e.to_string())
        })
    }
}

// --- HTTP Route Adapters for `noxa-health` ---

/// Converts a `noxa-server` [`DiagnosticHttpResponse`] into an HTTP response.
#[must_use]
pub fn diagnostic_to_http_response(diag: DiagnosticHttpResponse) -> Response<Bytes> {
    let status = StatusCode::from_u16(diag.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let mut res = Response::new(Bytes::from(diag.body));
    *res.status_mut() = status;
    if let Ok(ct) = HeaderValue::from_str(diag.content_type) {
        res.headers_mut().insert(CONTENT_TYPE, ct);
    }
    if let Ok(cc) = HeaderValue::from_str(diag.cache_control) {
        res.headers_mut().insert(http::header::CACHE_CONTROL, cc);
    }
    res
}

fn diagnostic_error_response(status: StatusCode, msg: &str) -> Response<Bytes> {
    let mut res = Response::new(Bytes::from(format!("{msg}\n")));
    *res.status_mut() = status;
    res.headers_mut().insert(
        CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    res.headers_mut().insert(
        http::header::CACHE_CONTROL,
        HeaderValue::from_static("no-store"),
    );
    res
}

/// Flattens an HTTP [`HeaderMap`] into a string map while preserving non-UTF-8
/// header values via lossy decoding and refusing to let an empty duplicate
/// overwrite a non-empty entry.
#[must_use]
pub fn header_map_to_string_map(headers: &HeaderMap) -> HashMap<String, String> {
    let mut out: HashMap<String, String> = HashMap::with_capacity(headers.len());
    for (name, value) in headers {
        let key = name.as_str().to_owned();
        let val = String::from_utf8_lossy(value.as_bytes()).into_owned();
        match out.get(&key) {
            Some(existing) if !existing.is_empty() && val.is_empty() => {}
            _ => {
                out.insert(key, val);
            }
        }
    }
    out
}

fn peer_ip_from_request(req: &Request<Bytes>) -> IpAddr {
    let peer = peer_info(req);
    parse_ip_from_remote(&peer.remote_addr)
}

fn parse_ip_from_remote(remote: &str) -> IpAddr {
    if let Ok(sa) = remote.parse::<SocketAddr>() {
        return sa.ip();
    }
    if let Ok(ip) = remote.parse::<IpAddr>() {
        return ip;
    }
    IpAddr::V4(Ipv4Addr::UNSPECIFIED)
}

/// Builds the `/metrics` HTTP handler serving Prometheus / OpenMetrics scrapes
/// bounded by [`METRICS_HANDLER_TIMEOUT`].
#[must_use]
pub fn metrics_http_handler(metrics: Arc<Metrics>) -> Handler {
    handler_fn(move |req| {
        let metrics = Arc::clone(&metrics);
        async move {
            let accept = req
                .headers()
                .get(ACCEPT)
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned);
            let scrape = match tokio::time::timeout(
                METRICS_HANDLER_TIMEOUT,
                tokio::task::spawn_blocking(move || metrics.handle_scrape(accept.as_deref())),
            )
            .await
            {
                Ok(Ok(s)) => s,
                _ => {
                    let mut res = Response::new(Bytes::from_static(b"metrics scrape timed out\n"));
                    *res.status_mut() = StatusCode::SERVICE_UNAVAILABLE;
                    res.headers_mut().insert(
                        CONTENT_TYPE,
                        HeaderValue::from_static("text/plain; charset=utf-8"),
                    );
                    return res;
                }
            };
            let status =
                StatusCode::from_u16(scrape.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
            let mut res = Response::new(Bytes::from(scrape.body));
            *res.status_mut() = status;
            if let Ok(ct) = HeaderValue::from_str(scrape.content_type) {
                res.headers_mut().insert(CONTENT_TYPE, ct);
            }
            res
        }
    })
}

/// Builds the `/hooks/` incoming webhook HTTP handler backed by
/// [`IncomingWebhookProcessor`] and [`ChatContentExtension`].
#[must_use]
pub fn incoming_webhook_http_handler(
    server: Arc<TcpServer>,
    content_ext: Arc<ChatContentExtension>,
    processor: Arc<IncomingWebhookProcessor>,
) -> Handler {
    handler_fn(move |req| {
        let server = Arc::clone(&server);
        let content_ext = Arc::clone(&content_ext);
        let processor = Arc::clone(&processor);
        async move {
            let peer = peer_info(&req);
            let header_str = |name: &HeaderName| {
                req.headers()
                    .get(name)
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
                    .to_owned()
            };
            let origin = {
                let mut iter = req.headers().get_all(&ORIGIN).iter();
                if let Some(first) = iter.next() {
                    let mut chosen = String::from_utf8_lossy(first.as_bytes()).into_owned();
                    if chosen.is_empty() {
                        for next in iter {
                            let v = String::from_utf8_lossy(next.as_bytes());
                            if !v.is_empty() {
                                chosen = v.into_owned();
                                break;
                            }
                        }
                    }
                    if chosen.is_empty() {
                        " ".to_owned()
                    } else {
                        chosen
                    }
                } else {
                    String::new()
                }
            };
            let webhook_req = IncomingWebhookRequest {
                method: req.method().as_str().to_owned(),
                path: req.uri().path().to_owned(),
                authorization: header_str(&AUTHORIZATION),
                content_type: header_str(&CONTENT_TYPE),
                origin,
                remote_addr: peer.remote_addr,
                body: req.into_body().to_vec(),
            };
            let resp = processor.handle(&server, &content_ext, &webhook_req).await;
            let status =
                StatusCode::from_u16(resp.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
            let mut http_res = Response::new(Bytes::from(resp.body));
            *http_res.status_mut() = status;
            for (k, v) in resp.headers {
                if let (Ok(hn), Ok(hv)) = (
                    HeaderName::from_bytes(k.as_bytes()),
                    HeaderValue::from_str(&v),
                ) {
                    http_res.headers_mut().insert(hn, hv);
                }
            }
            http_res
        }
    })
}

/// Registers the four operator stream/voice diagnostic HTTP endpoints on
/// `health_server` matching `cmd/server/main.go`.
pub fn register_diagnostic_endpoints(
    health_server: &noxa_health::Server,
    server: Arc<TcpServer>,
    media: Arc<MediaExtension>,
) {
    {
        let server = Arc::clone(&server);
        let media = Arc::clone(&media);
        health_server.handle_local_get(
            "/debug/voice",
            handler_fn(move |req| {
                let server = Arc::clone(&server);
                let media = Arc::clone(&media);
                async move {
                    let remote_ip = peer_ip_from_request(&req);
                    let headers = header_map_to_string_map(req.headers());
                    let query = req.uri().query().unwrap_or("");
                    let (client_id, unique_id) = parse_voice_diag_query(query);
                    let diag = handle_voice_diagnostics_http(
                        &server,
                        media.voice_state(),
                        media.voice().map(Arc::as_ref),
                        remote_ip,
                        req.method().as_str(),
                        &client_id,
                        &unique_id,
                        &headers,
                    );
                    diagnostic_to_http_response(diag)
                }
            }),
        );
    }
    {
        let server = Arc::clone(&server);
        let media = Arc::clone(&media);
        health_server.handle_local_get(
            "/debug/streams",
            handler_fn(move |req| {
                let server = Arc::clone(&server);
                let media = Arc::clone(&media);
                async move {
                    let remote_ip = peer_ip_from_request(&req);
                    let headers = header_map_to_string_map(req.headers());
                    let query = req.uri().query().unwrap_or("");
                    let diag = handle_stream_operator_diagnostics_http(
                        &server,
                        media.voice().map(Arc::as_ref),
                        remote_ip,
                        req.method().as_str(),
                        query,
                        &headers,
                    );
                    diagnostic_to_http_response(diag)
                }
            }),
        );
    }
    {
        let server = Arc::clone(&server);
        let media = Arc::clone(&media);
        health_server.handle_local_get(
            "/debug/stream-route",
            handler_fn(move |req| {
                let server = Arc::clone(&server);
                let media = Arc::clone(&media);
                async move {
                    let remote_ip = peer_ip_from_request(&req);
                    let headers = header_map_to_string_map(req.headers());
                    let query = req.uri().query().unwrap_or("");
                    let diag = handle_stream_route_diagnostics_http(
                        &server,
                        media.voice().map(Arc::as_ref),
                        remote_ip,
                        req.method().as_str(),
                        query,
                        &headers,
                    );
                    diagnostic_to_http_response(diag)
                }
            }),
        );
    }
    {
        let server = Arc::clone(&server);
        let media = Arc::clone(&media);
        health_server.handle(
            "/debug/stream-timing",
            handler_fn(move |req| {
                let server = Arc::clone(&server);
                let media = Arc::clone(&media);
                async move {
                    if !direct_loopback(&req) {
                        return diagnostic_error_response(
                            StatusCode::FORBIDDEN,
                            "local operator only",
                        );
                    }
                    if req.headers().get_all(&ORIGIN).iter().next().is_some() {
                        return diagnostic_error_response(
                            StatusCode::BAD_REQUEST,
                            "explicit local operation required",
                        );
                    }
                    let remote_ip = peer_ip_from_request(&req);
                    let headers = header_map_to_string_map(req.headers());
                    let query = req.uri().query().unwrap_or("");
                    let body_len = u64::try_from(req.body().len()).unwrap_or(u64::MAX);
                    let diag = handle_stream_timing_diagnostics_http(
                        &server,
                        media.voice().map(Arc::as_ref),
                        remote_ip,
                        req.method().as_str(),
                        query,
                        &headers,
                        body_len,
                    );
                    diagnostic_to_http_response(diag)
                }
            }),
        );
    }
}

fn decode_query_component(raw: &str) -> Option<String> {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' => {
                if i + 2 >= bytes.len() {
                    return None;
                }
                let hi = hex_nibble(bytes[i + 1])?;
                let lo = hex_nibble(bytes[i + 2])?;
                out.push((hi << 4) | lo);
                i += 3;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    Some(String::from_utf8_lossy(&out).into_owned())
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Parses `client_id` and `unique_id` from a URL query string using
/// `application/x-www-form-urlencoded` decoding (matching Go `r.URL.Query().Get`).
#[must_use]
pub fn parse_voice_diag_query(raw: &str) -> (String, String) {
    let mut client_id: Option<String> = None;
    let mut unique_id: Option<String> = None;
    for pair in raw.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (raw_k, raw_v) = pair.split_once('=').unwrap_or((pair, ""));
        let (Some(k), Some(v)) = (decode_query_component(raw_k), decode_query_component(raw_v))
        else {
            continue;
        };
        match k.as_str() {
            "client_id" if client_id.is_none() => client_id = Some(v),
            "unique_id" if unique_id.is_none() => unique_id = Some(v),
            _ => {}
        }
    }
    (client_id.unwrap_or_default(), unique_id.unwrap_or_default())
}

/// Builds the streaming `/dl/` raw HTTP handler enforcing secure credentials
/// (TLS, direct loopback, or trusted-proxy `X-Forwarded-Proto: https`).
#[must_use]
pub fn download_links_raw_handler(
    links: Arc<LinkRegistry>,
    trusted_proxies: Vec<IpNet>,
) -> RawHandler {
    let trusted = Arc::new(trusted_proxies);
    Arc::new(
        move |req: Request<Incoming>, peer: PeerInfo, _shutdown: watch::Receiver<bool>| {
            let links = Arc::clone(&links);
            let trusted = Arc::clone(&trusted);
            Box::pin(async move {
                if let Err(res) = check_secure_credentials(req.headers(), &peer, &trusted) {
                    return boxed_bytes_response(res);
                }
                let resp = links.serve_http_request(&req).await;
                let (parts, body) = resp.into_parts();
                let boxed: BoxedBody = body.map_err(|e| -> BoxError { Box::new(e) }).boxed();
                Response::from_parts(parts, boxed)
            })
        },
    )
}

/// Builds the `/events` WebSocket upgrade raw HTTP handler, optionally
/// enforcing secure credentials when `require_secure` is true (`!cfg.dev_mode`).
#[must_use]
pub fn eventbus_raw_handler(
    handler: Arc<EventStreamHandler>,
    require_secure: bool,
    trusted_proxies: Vec<IpNet>,
) -> RawHandler {
    let trusted = Arc::new(trusted_proxies);
    Arc::new(
        move |req: Request<Incoming>, peer: PeerInfo, shutdown: watch::Receiver<bool>| {
            let handler = Arc::clone(&handler);
            let trusted = Arc::clone(&trusted);
            Box::pin(async move {
                let effective_peer = if require_secure {
                    match check_secure_credentials(req.headers(), &peer, &trusted) {
                        Ok(p) => p,
                        Err(res) => return boxed_bytes_response(res),
                    }
                } else {
                    check_secure_credentials(req.headers(), &peer, &trusted).unwrap_or(peer)
                };
                let remote_sock = effective_peer
                    .remote_addr
                    .parse::<SocketAddr>()
                    .unwrap_or_else(|_| {
                        SocketAddr::new(parse_ip_from_remote(&effective_peer.remote_addr), 0)
                    });
                let resp = handler
                    .handle_hyper_request(req, remote_sock, effective_peer.is_tls, shutdown)
                    .await;
                let (parts, full_body) = resp.into_parts();
                let boxed: BoxedBody = full_body
                    .map_err(|never| -> BoxError { match never {} })
                    .boxed();
                Response::from_parts(parts, boxed)
            })
        },
    )
}

/// Converts a `SystemTime` to `time::OffsetDateTime` (UTC).
#[must_use]
pub fn system_time_to_offset(t: SystemTime) -> time::OffsetDateTime {
    let secs = t
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64);
    time::OffsetDateTime::from_unix_timestamp(secs).unwrap_or(time::OffsetDateTime::UNIX_EPOCH)
}
