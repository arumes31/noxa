//! Backend service traits, dependency container (`Deps`), and concrete
//! production adapters wiring `noxa-auth`, `noxa-channels`, `noxa-store`,
//! `noxa-authorization`, `noxa-state`, `noxa-broadcast`, `noxa-metrics`,
//! `noxa-traffic`, `noxa-speechnames`, `noxa-turn`, `noxa-webrtc`,
//! `noxa-recorder`, and clean extension hooks for Waves 5B/5C/6B–6E
//! (port of `internal/server/deps.go`).

use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use async_trait::async_trait;
use noxa_auth::{AuthService, Ban, LoginFailureLimiter, User};
use noxa_authorization::{
    Authority, Background, Capability, Context as AuthContext, Error as AuthzError, PolicyBackend,
    RoleEvaluator, RolePolicy,
};
use noxa_broadcast::Broadcaster;
use noxa_channels::ChannelManager;
use noxa_chatcrypto::KekRing;
use noxa_metrics::Sink as MetricsSink;
use noxa_netproto::{ChannelKey, Frame, IceServer, MessageType};
use noxa_recorder::Recorder as ChannelMediaRecorder;
use noxa_rules::Pending as RulesPending;
use noxa_speechnames::{Error as SpeechError, Service as SpeechService, Synthesizer};
use noxa_state::{Client as StateClient, Manager as StateManager};
use noxa_store::{AuditEntry, BanRecord, ScopeKey, Store};
use noxa_traffic::{
    Counter as TrafficCounter, Recorder as TrafficRecorder, Store as TrafficStore,
    Summary as TrafficSummary,
};
use noxa_turn::Manager as TurnManager;
use noxa_webrtc::Voice as WebRtcVoice;

use crate::hub::{Client, TcpServer};

/// Backend error type used across server dependency traits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BackendError {
    UserNotFound,
    DeviceRevoked,
    Unavailable(String),
    Internal(String),
}

impl fmt::Display for BackendError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UserNotFound => f.write_str("user not found"),
            Self::DeviceRevoked => f.write_str("device revoked"),
            Self::Unavailable(msg) => f.write_str(msg),
            Self::Internal(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for BackendError {}

impl From<noxa_auth::Error> for BackendError {
    fn from(err: noxa_auth::Error) -> Self {
        match err {
            noxa_auth::Error::UserNotFound => Self::UserNotFound,
            other => Self::Internal(other.to_string()),
        }
    }
}

impl From<noxa_store::Error> for BackendError {
    fn from(err: noxa_store::Error) -> Self {
        Self::Internal(err.to_string())
    }
}

/// Subset of `noxa_auth::AuthService` consumed by the control server.
#[async_trait]
pub trait AuthBackend: Send + Sync {
    async fn authenticate_identifier(
        &self,
        identifier: &str,
        password: &str,
    ) -> Result<Option<User>, BackendError>;

    async fn authenticate_identity_challenge(
        &self,
        unique_id: &str,
        server_binding: &str,
        challenge: &[u8],
        signature: &[u8],
    ) -> Result<(String, bool), BackendError>;

    async fn lookup_user(&self, unique_id: &str) -> Result<User, BackendError>;

    async fn lookup_user_by_public_key(&self, public_key: &str) -> Result<User, BackendError>;

    async fn lookup_active_ban(
        &self,
        unique_id: &str,
        ip: &str,
    ) -> Result<Option<Ban>, BackendError>;

    async fn bind_public_key(
        &self,
        user_id: i64,
        public_key: &str,
        proven: bool,
    ) -> Result<(), BackendError>;

    async fn set_e2e_public_key(&self, user_id: i64, public_key: &str) -> Result<(), BackendError>;

    async fn get_e2e_public_key(&self, unique_id: &str) -> Result<String, BackendError>;

    /// Optional hook matching `AuthService::record_last_ip`.
    async fn record_last_ip(&self, _user_id: i64, _ip: &str) -> Result<(), BackendError> {
        Ok(())
    }

    /// Optional check for integration-only accounts (which cannot open TCP control sessions).
    async fn is_integration_only(&self, _unique_id: &str) -> Result<bool, BackendError> {
        Ok(false)
    }
}

/// Production [`AuthBackend`] wrapping `Arc<noxa_auth::AuthService>`.
pub struct AuthServiceBackend {
    inner: Arc<AuthService>,
}

impl AuthServiceBackend {
    #[must_use]
    pub fn new(inner: Arc<AuthService>) -> Self {
        Self { inner }
    }
}

#[async_trait]
impl AuthBackend for AuthServiceBackend {
    async fn authenticate_identifier(
        &self,
        identifier: &str,
        password: &str,
    ) -> Result<Option<User>, BackendError> {
        match self
            .inner
            .authenticate_identifier(identifier, password)
            .await
        {
            Ok(user) => Ok(user),
            Err(noxa_auth::Error::UserNotFound) => Err(BackendError::UserNotFound),
            Err(noxa_auth::Error::PasswordMismatch) => Ok(None),
            Err(err) => Err(BackendError::Internal(err.to_string())),
        }
    }

    async fn authenticate_identity_challenge(
        &self,
        unique_id: &str,
        server_binding: &str,
        challenge: &[u8],
        signature: &[u8],
    ) -> Result<(String, bool), BackendError> {
        self.inner
            .authenticate_identity_challenge(unique_id, server_binding, challenge, signature)
            .await
            .map_err(BackendError::from)
    }

    async fn lookup_user(&self, unique_id: &str) -> Result<User, BackendError> {
        self.inner
            .lookup_user(unique_id)
            .await
            .map_err(BackendError::from)
    }

    async fn lookup_user_by_public_key(&self, public_key: &str) -> Result<User, BackendError> {
        self.inner
            .lookup_user_by_public_key(public_key)
            .await
            .map_err(BackendError::from)
    }

    async fn lookup_active_ban(
        &self,
        unique_id: &str,
        ip: &str,
    ) -> Result<Option<Ban>, BackendError> {
        self.inner
            .lookup_active_ban(unique_id, ip)
            .await
            .map_err(BackendError::from)
    }

    async fn bind_public_key(
        &self,
        user_id: i64,
        public_key: &str,
        proven: bool,
    ) -> Result<(), BackendError> {
        self.inner
            .bind_public_key(user_id, public_key, proven)
            .await
            .map_err(BackendError::from)
    }

    async fn set_e2e_public_key(&self, user_id: i64, public_key: &str) -> Result<(), BackendError> {
        self.inner
            .set_e2e_public_key(user_id, public_key)
            .await
            .map_err(BackendError::from)
    }

    async fn get_e2e_public_key(&self, unique_id: &str) -> Result<String, BackendError> {
        self.inner
            .get_e2e_public_key(unique_id)
            .await
            .map_err(BackendError::from)
    }

    async fn record_last_ip(&self, user_id: i64, ip: &str) -> Result<(), BackendError> {
        self.inner
            .record_last_ip(user_id, ip)
            .await
            .map_err(BackendError::from)
    }

    async fn is_integration_only(&self, unique_id: &str) -> Result<bool, BackendError> {
        match self.inner.get_integration_scopes(unique_id).await {
            Ok(state) => Ok(!state.full),
            Err(noxa_auth::Error::IntegrationNotFound) => Ok(false),
            Err(err) => Err(BackendError::from(err)),
        }
    }
}

/// Subset of `noxa_channels::ChannelManager` consumed by the control server.
#[async_trait]
pub trait ChannelBackend: Send + Sync {
    async fn leave_client(&self, client_id: &str) -> Result<i64, BackendError>;
    async fn remove_client(&self, client_id: &str) -> Result<Option<StateClient>, BackendError>;
    async fn move_client_within_capacity(
        &self,
        client_id: &str,
        channel_id: i64,
    ) -> Result<i64, BackendError>;
}

/// Production [`ChannelBackend`] wrapping `Arc<noxa_channels::ChannelManager>`.
pub struct ChannelManagerBackend {
    inner: Arc<ChannelManager>,
}

impl ChannelManagerBackend {
    #[must_use]
    pub fn new(inner: Arc<ChannelManager>) -> Self {
        Self { inner }
    }
}

#[async_trait]
impl ChannelBackend for ChannelManagerBackend {
    async fn leave_client(&self, client_id: &str) -> Result<i64, BackendError> {
        self.inner
            .leave_client(client_id)
            .await
            .map_err(|e| BackendError::Internal(e.to_string()))
    }

    async fn remove_client(&self, client_id: &str) -> Result<Option<StateClient>, BackendError> {
        match self.inner.remove_client(client_id).await {
            Ok(client) => Ok(Some(client)),
            Err(noxa_channels::Error::State(noxa_state::Error::ClientNotFound)) => Ok(None),
            Err(err) => Err(BackendError::Internal(err.to_string())),
        }
    }

    async fn move_client_within_capacity(
        &self,
        client_id: &str,
        channel_id: i64,
    ) -> Result<i64, BackendError> {
        self.inner
            .move_client_within_capacity(client_id, channel_id, None)
            .await
            .map_err(|e| BackendError::Internal(e.to_string()))
    }
}

/// Role-aware audit sink and scoped audit reader (`AuditStore` in `deps.go`).
#[async_trait]
pub trait AuditStore: Send + Sync {
    async fn audit_scoped(
        &self,
        actor: &str,
        action: &str,
        target: &str,
        detail: &str,
        channel_ids: &[i64],
    );

    async fn audit_list(&self, before_id: i64, limit: i64)
    -> Result<Vec<AuditEntry>, BackendError>;
}

/// Ban administration store (`BanAdminStore` in `deps.go`).
#[async_trait]
pub trait BanAdminStore: Send + Sync {
    async fn ban_issuer(&self, id: i64) -> Result<Option<i64>, BackendError>;
    async fn list_bans(&self) -> Result<Vec<BanRecord>, BackendError>;
    async fn delete_ban(&self, id: i64) -> Result<(), BackendError>;
}

/// Server settings persistence surface used by `serverconfig.go`,
/// `server_overview.go`, `queryadmin.go`, and `handlers_auth_session.go`.
#[async_trait]
pub trait ServerSettingsStore: Send + Sync {
    async fn get_plain_server_settings(
        &self,
        keys: &[&str],
    ) -> Result<HashMap<String, String>, BackendError>;

    async fn set_server_settings(
        &self,
        values: &HashMap<String, String>,
        key_id: u32,
    ) -> Result<(), BackendError>;

    async fn get_server_setting(&self, key: &str) -> Result<(String, u32), BackendError>;

    async fn set_server_setting(
        &self,
        key: &str,
        value: &str,
        key_id: u32,
    ) -> Result<(), BackendError>;
}

/// Per-scope chat key generation persistence (`ScopeKeyStore` in `deps.go`).
#[async_trait]
pub trait ScopeKeyStore: Send + Sync {
    async fn count_scope_keys(&self) -> Result<i64, BackendError>;
    async fn alloc_scope_key_id(&self, scope: i64) -> Result<u32, BackendError>;
    async fn current_scope_key(&self, scope: i64) -> Result<Option<ScopeKey>, BackendError>;
    async fn get_scope_key(
        &self,
        scope: i64,
        key_id: u32,
    ) -> Result<Option<ScopeKey>, BackendError>;
    async fn insert_scope_key(
        &self,
        scope: i64,
        key_id: u32,
        wrapped: &[u8],
        kek_id: u16,
    ) -> Result<(), BackendError>;
    async fn rotate_scope_key(
        &self,
        scope: i64,
        new_key_id: u32,
        wrapped: &[u8],
        kek_id: u16,
    ) -> Result<(), BackendError>;
}

/// Production store adapter implementing [`AuditStore`], [`BanAdminStore`],
/// [`ServerSettingsStore`], and [`ScopeKeyStore`] on `Arc<noxa_store::Store>`.
pub struct PgStoreBackend {
    inner: Arc<Store>,
}

impl PgStoreBackend {
    #[must_use]
    pub fn new(inner: Arc<Store>) -> Self {
        Self { inner }
    }

    #[must_use]
    pub fn store(&self) -> &Arc<Store> {
        &self.inner
    }
}

#[async_trait]
impl AuditStore for PgStoreBackend {
    async fn audit_scoped(
        &self,
        actor: &str,
        action: &str,
        target: &str,
        detail: &str,
        channel_ids: &[i64],
    ) {
        self.inner
            .audit_scoped(actor, action, target, detail, Some(channel_ids))
            .await;
    }

    async fn audit_list(
        &self,
        before_id: i64,
        limit: i64,
    ) -> Result<Vec<AuditEntry>, BackendError> {
        self.inner
            .audit_list(before_id, limit)
            .await
            .map_err(BackendError::from)
    }
}

#[async_trait]
impl BanAdminStore for PgStoreBackend {
    async fn ban_issuer(&self, id: i64) -> Result<Option<i64>, BackendError> {
        self.inner.ban_issuer(id).await.map_err(BackendError::from)
    }

    async fn list_bans(&self) -> Result<Vec<BanRecord>, BackendError> {
        self.inner.list_bans().await.map_err(BackendError::from)
    }

    async fn delete_ban(&self, id: i64) -> Result<(), BackendError> {
        self.inner.delete_ban(id).await.map_err(BackendError::from)
    }
}

#[async_trait]
impl ServerSettingsStore for PgStoreBackend {
    async fn get_plain_server_settings(
        &self,
        keys: &[&str],
    ) -> Result<HashMap<String, String>, BackendError> {
        let owned_keys: Vec<String> = keys.iter().map(|s| (*s).to_string()).collect();
        self.inner
            .get_plain_server_settings(&owned_keys)
            .await
            .map_err(BackendError::from)
    }

    async fn set_server_settings(
        &self,
        values: &HashMap<String, String>,
        key_id: u32,
    ) -> Result<(), BackendError> {
        self.inner
            .set_server_settings(values, key_id)
            .await
            .map_err(BackendError::from)
    }

    async fn get_server_setting(&self, key: &str) -> Result<(String, u32), BackendError> {
        self.inner
            .get_server_setting(key)
            .await
            .map_err(BackendError::from)
    }

    async fn set_server_setting(
        &self,
        key: &str,
        value: &str,
        key_id: u32,
    ) -> Result<(), BackendError> {
        self.inner
            .set_server_setting(key, value, key_id)
            .await
            .map_err(BackendError::from)
    }
}

/// Server rules backend (`RulesBackend` in `deps.go`).
#[async_trait]
pub trait RulesBackend: Send + Sync {
    async fn pending(&self, user_id: i64) -> Result<RulesPending, BackendError>;
    async fn text(&self) -> Result<(String, String), BackendError>;
    async fn accept(&self, user_id: i64, hash: &str) -> Result<(), BackendError>;
}

/// Spoken-name synthesis backend wrapping `noxa_speechnames::Service<S>`.
pub trait SpeechNamesBackend: Send + Sync {
    fn enabled(&self) -> bool;
    fn touch(&self, nickname: &str);
    fn clip(
        &self,
        language: &str,
        nickname: &str,
        allow_synthesis: &dyn Fn() -> bool,
    ) -> (String, Result<Vec<u8>, SpeechError>);
}

/// Concrete [`SpeechNamesBackend`] wrapping `noxa_speechnames::Service<S>`.
pub struct SpeechNamesServiceBackend<S: Synthesizer> {
    service: SpeechService<S>,
}

impl<S: Synthesizer> SpeechNamesServiceBackend<S> {
    #[must_use]
    pub fn new(service: SpeechService<S>) -> Self {
        Self { service }
    }
}

impl<S: Synthesizer> SpeechNamesBackend for SpeechNamesServiceBackend<S> {
    fn enabled(&self) -> bool {
        self.service.enabled()
    }

    fn touch(&self, nickname: &str) {
        self.service.touch(nickname.as_bytes());
    }

    fn clip(
        &self,
        language: &str,
        nickname: &str,
        allow_synthesis: &dyn Fn() -> bool,
    ) -> (String, Result<Vec<u8>, SpeechError>) {
        self.service
            .clip(language, nickname.as_bytes(), Some(allow_synthesis))
    }
}

/// Object-safe traffic history snapshot source wrapping `noxa_traffic::Recorder<S>`.
pub trait TrafficHistoryBackend: Send + Sync {
    fn snapshot(&self) -> TrafficSummary;
}

/// Concrete [`TrafficHistoryBackend`] wrapping `Arc<noxa_traffic::Recorder<S>>`.
pub struct TrafficRecorderBackend<S: TrafficStore> {
    inner: Arc<TrafficRecorder<S>>,
}

impl<S: TrafficStore> TrafficRecorderBackend<S> {
    #[must_use]
    pub fn new(inner: Arc<TrafficRecorder<S>>) -> Self {
        Self { inner }
    }
}

impl<S: TrafficStore> TrafficHistoryBackend for TrafficRecorderBackend<S> {
    fn snapshot(&self) -> TrafficSummary {
        self.inner.snapshot()
    }
}

/// Active `(client_id, slot)` watch lists returned by [`VoiceBackend::video_watch_pairs`].
pub type WatchPairList = Vec<(String, String)>;

/// Minimal voice pipeline hook consumed by Wave 6A lifecycle, reconnect, and
/// session resume paths (`VoiceBackend` in `deps.go`). Full WebRTC signaling
/// handlers land in Wave 6D.
pub trait VoiceBackend: Send + Sync {
    fn close_peer(&self, client_id: &str) -> Result<(), BackendError>;
    fn join_channel(&self, client_id: &str, channel_id: i64);
    fn leave_channel(&self, client_id: &str, channel_id: i64);
    fn peer_count(&self) -> usize {
        0
    }
    fn echo_channel(&self) -> i64 {
        0
    }
    fn is_native_peer_backend(&self) -> bool {
        false
    }
    fn video_watch_pairs(&self, _client_id: &str) -> (WatchPairList, WatchPairList) {
        (Vec::new(), Vec::new())
    }
}

/// Production [`VoiceBackend`] wrapping `Arc<noxa_webrtc::Voice>`.
pub struct WebRtcVoiceBackend {
    inner: Arc<WebRtcVoice>,
}

impl WebRtcVoiceBackend {
    #[must_use]
    pub fn new(inner: Arc<WebRtcVoice>) -> Self {
        Self { inner }
    }
}

impl VoiceBackend for WebRtcVoiceBackend {
    fn close_peer(&self, client_id: &str) -> Result<(), BackendError> {
        self.inner.close_peer(client_id);
        Ok(())
    }

    fn join_channel(&self, client_id: &str, channel_id: i64) {
        self.inner.join_channel(client_id, channel_id);
    }

    fn leave_channel(&self, client_id: &str, channel_id: i64) {
        self.inner.leave_channel(client_id, channel_id);
    }

    fn peer_count(&self) -> usize {
        self.inner.peer_count()
    }

    fn echo_channel(&self) -> i64 {
        self.inner.echo_channel()
    }

    fn video_watch_pairs(&self, client_id: &str) -> (WatchPairList, WatchPairList) {
        self.inner.video_watch_pairs(client_id)
    }
}

/// Recording backend hook (`RecordingBackend` in `deps.go`).
pub trait RecordingBackend: Send + Sync {
    fn stop(&self, channel_id: i64) -> Result<(), BackendError>;
    fn close(&self) -> Result<(), BackendError> {
        Ok(())
    }
}

/// Production [`RecordingBackend`] wrapping `Arc<noxa_recorder::Recorder>`.
pub struct RecorderServiceBackend {
    inner: Arc<ChannelMediaRecorder>,
}

impl RecorderServiceBackend {
    #[must_use]
    pub fn new(inner: Arc<ChannelMediaRecorder>) -> Self {
        Self { inner }
    }
}

impl RecordingBackend for RecorderServiceBackend {
    fn stop(&self, channel_id: i64) -> Result<(), BackendError> {
        self.inner
            .stop(channel_id)
            .map_err(|e| BackendError::Internal(e.to_string()))
    }

    fn close(&self) -> Result<(), BackendError> {
        self.inner
            .close()
            .map_err(|e| BackendError::Internal(e.to_string()))
    }
}

/// File transfer backend hook (clean trait for Wave 5C `internal/filetransfer/`).
pub trait FileTransferBackend: Send + Sync {
    fn revoke_session_transfers(&self, session_id: &str);
    fn port(&self) -> u16 {
        0
    }
    fn fingerprint(&self) -> String {
        String::new()
    }
}

/// Event bus publication hook (clean trait for Wave 5B `internal/eventbus/`).
pub trait EventBusHook: Send + Sync {
    fn publish_integration_event(&self, event_type: &str, data: &[u8]);
}

/// Device trust / proof hook (clean trait for Wave 5B `internal/deviceproof/`
/// and Wave 6B device management).
#[async_trait]
pub trait DeviceProofHook: Send + Sync {
    /// Resolves a linked device signing key to `(principal_unique_id, user_id)`.
    /// Returns `Ok(None)` if not a linked device, `Err(BackendError::DeviceRevoked)` if revoked.
    async fn device_login_principal(
        &self,
        public_key: &str,
    ) -> Result<Option<(String, i64)>, BackendError>;

    /// Checks whether a session's device is allowed (returns `Some(reason)` on rejection).
    async fn session_device_rejection(
        &self,
        unique_id: &str,
        signing_key: &str,
        key_proven: bool,
        is_web_transport: bool,
    ) -> Result<Option<String>, BackendError>;

    /// Attaches or returns the registered device ID for an authenticated session.
    async fn attach_session_device(
        &self,
        client_id: &str,
        unique_id: &str,
        signing_key: &str,
        key_proven: bool,
    ) -> String;

    /// Reports whether Olm directory is available for capability advertisement.
    fn olm_directory_available(&self) -> bool {
        false
    }
}

/// Scope key sealing hook for Waves 6A/6C (subscriptions and auth MOTD/chat key delivery).
#[async_trait]
pub trait ChatKeySealer: Send + Sync {
    fn configured(&self) -> bool;

    /// Ensures and seals the current scope key for `x25519_public_key`.
    async fn seal_current_for(
        &self,
        scope: i64,
        x25519_public_key: &str,
    ) -> Result<Option<ChannelKey>, BackendError>;

    /// Rotates the scope key when a member leaves a channel.
    async fn rotate_scope_key(&self, scope: i64);
}

/// Object-safe handle to `noxa_authorization::Authority` that never holds a
/// synchronous `RwLock` across `.await` points.
#[async_trait]
pub trait RoleAuthorityBackend: Send + Sync {
    /// Returns an immutable snapshot of the current [`RoleEvaluator`].
    fn evaluator(&self) -> Result<RoleEvaluator, AuthzError>;

    /// Refreshes policy if `user_id` changed externally and has no live sessions.
    async fn refresh_if_changed(
        &self,
        user_id: i64,
        no_live_session: bool,
    ) -> Result<(), AuthzError>;
}

/// Concrete [`RoleAuthorityBackend`] wrapping `Arc<Authority<B, R>>`.
pub struct AuthorityHandle<B, R> {
    inner: Arc<Authority<B, R>>,
}

impl<B, R> AuthorityHandle<B, R> {
    #[must_use]
    pub fn new(inner: Arc<Authority<B, R>>) -> Self {
        Self { inner }
    }
}

#[async_trait]
impl<B, R> RoleAuthorityBackend for AuthorityHandle<B, R>
where
    B: PolicyBackend + Send + Sync + 'static,
    R: Fn(&dyn AuthContext, &RoleEvaluator, &RoleEvaluator) -> Result<(), AuthzError>
        + Send
        + Sync
        + 'static,
{
    fn evaluator(&self) -> Result<RoleEvaluator, AuthzError> {
        self.inner.with_policy(&Background, |e| {
            RoleEvaluator::new(e.policy().clone()).map_err(AuthzError::from)
        })
    }

    async fn refresh_if_changed(
        &self,
        user_id: i64,
        no_live_session: bool,
    ) -> Result<(), AuthzError> {
        let inner = Arc::clone(&self.inner);
        tokio::task::spawn_blocking(move || {
            let check = move |_: i64| no_live_session;
            inner.refresh_if_changed(&Background, user_id, Some(&check))
        })
        .await
        .map_err(|e| AuthzError::Unavailable(Some(e.to_string())))?
    }
}

/// Lightweight in-memory [`RoleAuthorityBackend`] for unit tests and embedded setups.
pub struct StaticRoleAuthority {
    policy: RwLock<RolePolicy>,
}

impl StaticRoleAuthority {
    #[must_use]
    pub fn new(policy: RolePolicy) -> Self {
        Self {
            policy: RwLock::new(policy),
        }
    }

    /// Replaces the in-memory role policy (for tests).
    pub fn set_policy(&self, policy: RolePolicy) {
        *self.policy.write().unwrap_or_else(|e| e.into_inner()) = policy;
    }

    /// Builds a default test policy where `@everyone` has `capabilities` and
    /// `owner_id` is the server owner.
    #[must_use]
    pub fn with_everyone_caps(owner_id: i64, capabilities: &[Capability]) -> Self {
        let role = noxa_authorization::Role {
            id: 1,
            name: "@everyone".to_string(),
            permissions: capabilities.to_vec(),
            ..Default::default()
        };
        Self::new(RolePolicy {
            revision: 1,
            owner_id,
            everyone_id: 1,
            roles: vec![role],
            ..Default::default()
        })
    }
}

#[async_trait]
impl RoleAuthorityBackend for StaticRoleAuthority {
    fn evaluator(&self) -> Result<RoleEvaluator, AuthzError> {
        let policy = self
            .policy
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        RoleEvaluator::new(policy).map_err(AuthzError::from)
    }

    async fn refresh_if_changed(
        &self,
        _user_id: i64,
        _no_live_session: bool,
    ) -> Result<(), AuthzError> {
        Ok(())
    }
}

/// Extension dispatcher hook allowing Waves 6B–6E (devices, chat, voice, roles)
/// to handle additional control-channel `MessageType`s without rewriting Wave 6A.
#[async_trait]
pub trait ExtensionDispatcher: Send + Sync {
    /// Returns `Ok(true)` if the extension handled `frame`, `Ok(false)` to fall
    /// back to Wave 6A's unknown-message error response, or `Err(...)` to close
    /// the connection.
    async fn dispatch(
        &self,
        server: &TcpServer,
        client: &Arc<Client>,
        msg_type: MessageType,
        frame: &Frame,
    ) -> Result<bool, crate::hub::DispatchError>;

    /// Additional `AuthResponse.capabilities` tokens backed by this extension.
    fn capabilities(&self, _server: &TcpServer) -> Vec<&'static str> {
        Vec::new()
    }

    /// Optional delivery filter for extension-owned event types (for example
    /// `conversation_typing` and `conversation_read`). Return `Some(true)` to
    /// allow delivery, `Some(false)` to drop, or `None` to fall back to the
    /// core policy.
    fn allow_event(&self, _client: &Client, _kind: &str, _data: &[u8]) -> Option<bool> {
        None
    }

    /// Invoked after a non-guest session finishes authentication (or session
    /// resume) outside any policy lease, allowing extensions to replay offline
    /// spooled messages.
    async fn on_authenticated(&self, _server: &TcpServer, _client: &Arc<Client>, _user_id: i64) {}

    /// Invoked during disconnect cleanup so extensions can detach session-bound
    /// state such as awaited offline spool receipts.
    async fn on_disconnect(&self, _server: &TcpServer, _client: &Arc<Client>) {}
}

/// Server password verifier callback type.
pub type VerifyServerPasswordFn =
    Arc<dyn Fn(&str, &str) -> Result<(), noxa_auth::Error> + Send + Sync>;

/// ICE server provider callback type.
pub type IceServersFn = Arc<dyn Fn(&str) -> Vec<IceServer> + Send + Sync>;

/// Snapshot observation callback type.
pub type ObserveSnapshotFn = Arc<dyn Fn(Duration) + Send + Sync>;

/// Bundles all backend services the control server relies on (`Deps` in `deps.go`).
/// Every field is optional (`None` disables the feature cleanly instead of panicking).
#[derive(Default)]
pub struct Deps {
    pub auth: Option<Arc<dyn AuthBackend>>,
    pub state: Option<Arc<StateManager>>,
    pub channels: Option<Arc<dyn ChannelBackend>>,
    pub broadcast: Option<Broadcaster>,
    pub voice: Option<Arc<dyn VoiceBackend>>,
    pub recorder: Option<Arc<dyn RecordingBackend>>,
    pub file_transfer: Option<Arc<dyn FileTransferBackend>>,
    pub audit: Option<Arc<dyn AuditStore>>,
    pub ban_admin: Option<Arc<dyn BanAdminStore>>,
    pub settings: Option<Arc<dyn ServerSettingsStore>>,
    pub scope_keys: Option<Arc<dyn ScopeKeyStore>>,
    pub chat_kek: Option<Arc<KekRing>>,
    pub chat_key_sealer: Option<Arc<dyn ChatKeySealer>>,
    pub rules: Option<Arc<dyn RulesBackend>>,
    pub authority: Option<Arc<dyn RoleAuthorityBackend>>,
    pub metrics: Option<Arc<dyn MetricsSink>>,
    pub observe_snapshot: Option<ObserveSnapshotFn>,
    pub login_limiter: Option<Arc<LoginFailureLimiter>>,
    pub verify_server_password: Option<VerifyServerPasswordFn>,
    pub server_password_hash: String,
    pub ice_servers: Option<IceServersFn>,
    pub speech_names: Option<Arc<dyn SpeechNamesBackend>>,
    pub relay: Option<Arc<TurnManager>>,
    pub traffic: Option<Arc<TrafficCounter>>,
    pub traffic_history: Option<Arc<dyn TrafficHistoryBackend>>,
    pub event_bus: Option<Arc<dyn EventBusHook>>,
    pub device_proof: Option<Arc<dyn DeviceProofHook>>,
    pub extension_dispatcher: Option<Arc<dyn ExtensionDispatcher>>,
    /// Reports whether media limits management is enabled (set by Wave 6D).
    pub media_limits_management: bool,
}
