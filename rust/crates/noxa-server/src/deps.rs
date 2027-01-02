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
use noxa_admission::{Manifest as OlmManifest, Receipt as OlmReceipt};
use noxa_auth::{AuthService, Ban, LoginFailureLimiter, User};
use noxa_authorization::{
    Authority, Background, Capability, Context as AuthContext, Error as AuthzError, PolicyBackend,
    RoleEvaluator, RolePolicy,
};
use noxa_broadcast::Broadcaster;
use noxa_channels::ChannelManager;
use noxa_metrics::Sink as MetricsSink;
use noxa_netproto::{AuthResponse, ChannelKey, ConversationMember, Frame, IceServer, MessageType};
use noxa_olmdir::{Bundle as OlmBundle, Reset as OlmReset};
use noxa_recorder::Recorder as ChannelMediaRecorder;
use noxa_rules::Pending as RulesPending;
use noxa_speechnames::{Error as SpeechError, Service as SpeechService, Synthesizer};
use noxa_state::{Client as StateClient, Manager as StateManager};
use noxa_store::{
    AuditEntry, BanRecord, Complaint, DMKeyBinding, Device,
    DeviceRevocation as StoreDeviceRevocation, HistoryChunk as StoreHistoryChunk, NewDevice,
    OlmClaim, OlmDeliveredDevice, OlmDeliveryPage, OlmKeyLifecycle, OlmResetReceipt,
    OlmRosterSnapshot, OlmSource, Passkey, PreKey, PreKeyBundle as StorePreKeyBundle, PushAccount,
    PushSubscription, ScopeKey, SignedRevocation, Store,
};
use noxa_traffic::{
    Counter as TrafficCounter, Recorder as TrafficRecorder, Store as TrafficStore,
    Summary as TrafficSummary,
};
use noxa_turn::Manager as TurnManager;
use noxa_webpush::{
    Error as WebPushError, Message as WebPushMessage, Sender as WebPushClient,
    Subscription as WebPushSubscription,
};
use noxa_webrtc::Voice as WebRtcVoice;
use time::OffsetDateTime;

use crate::chat_keys::ChatKeyManager;
use crate::hub::{Client, TcpServer};

/// Backend error type used across server dependency traits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BackendError {
    UserNotFound,
    NotFound,
    DeviceNotFound,
    DeviceLimit,
    DeviceKeyInUse,
    DeviceRevoked,
    HistoryLimit,
    NoPreKeyBundle,
    PasskeyNotFound,
    PasskeyHandleConflict,
    ComplaintLimit,
    SpoolFull,
    OlmAuthority,
    OlmConflict,
    OlmAccountChanged,
    OlmExhausted,
    OlmLimit,
    OlmRetired,
    OlmIncomplete,
    OlmInvalid,
    AdmissionInvalid,
    Unavailable(String),
    Internal(String),
}

impl fmt::Display for BackendError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UserNotFound => f.write_str("user not found"),
            Self::NotFound => f.write_str("not found"),
            Self::DeviceNotFound => f.write_str("device not found"),
            Self::DeviceLimit => f.write_str("device limit reached"),
            Self::DeviceKeyInUse => f.write_str("device key already registered"),
            Self::DeviceRevoked => f.write_str("device revoked"),
            Self::HistoryLimit => f.write_str("history copy is too large"),
            Self::NoPreKeyBundle => f.write_str("no prekey bundle available"),
            Self::PasskeyNotFound => f.write_str("passkey not found"),
            Self::PasskeyHandleConflict => {
                f.write_str("passkey user handle changed; retry the registration")
            }
            Self::ComplaintLimit => f.write_str("complaint limit reached"),
            Self::SpoolFull => f.write_str("recipient mailbox is full"),
            Self::OlmAuthority => f.write_str("Olm device authority required"),
            Self::OlmConflict => f.write_str("Olm publication conflict"),
            Self::OlmAccountChanged => f.write_str("Olm account-change-required"),
            Self::OlmExhausted => f.write_str("Olm keys exhausted"),
            Self::OlmLimit => f.write_str("Olm directory limit reached"),
            Self::OlmRetired => f.write_str("Olm attempt retired"),
            Self::OlmIncomplete => f.write_str("Olm attempt incomplete"),
            Self::OlmInvalid => f.write_str("invalid Olm directory bundle"),
            Self::AdmissionInvalid => f.write_str("invalid Olm admission"),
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
        if err.is_device_not_found() {
            Self::DeviceNotFound
        } else if err.is_device_limit() {
            Self::DeviceLimit
        } else if err.is_device_key_in_use() {
            Self::DeviceKeyInUse
        } else if err.is_history_limit() {
            Self::HistoryLimit
        } else if err.is_no_prekey_bundle() {
            Self::NoPreKeyBundle
        } else if err.is_passkey_not_found() {
            Self::PasskeyNotFound
        } else if err.is_passkey_handle_conflict() {
            Self::PasskeyHandleConflict
        } else if err.is_complaint_limit() {
            Self::ComplaintLimit
        } else if err.is_spool_full() {
            Self::SpoolFull
        } else if err.is_olm_authority() {
            Self::OlmAuthority
        } else if err.is_olm_conflict() {
            Self::OlmConflict
        } else if err.is_olm_account_changed() {
            Self::OlmAccountChanged
        } else if err.is_olm_exhausted() {
            Self::OlmExhausted
        } else if err.is_olm_limit() {
            Self::OlmLimit
        } else if err.is_olm_retired() {
            Self::OlmRetired
        } else if err.is_olm_incomplete() {
            Self::OlmIncomplete
        } else if err.as_olmdir().is_some() {
            Self::OlmInvalid
        } else if err.as_admission().is_some() {
            Self::AdmissionInvalid
        } else if err.is_not_found() {
            Self::NotFound
        } else {
            Self::Internal(err.to_string())
        }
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

    /// Runs a bounded channel-specific operation while deletion and
    /// same-channel lifecycle mutation are excluded.
    async fn with_channel_lifecycle(
        &self,
        _channel_id: i64,
        operation: Box<dyn FnOnce() -> Result<(), BackendError> + Send>,
    ) -> Result<(), BackendError> {
        operation()
    }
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

    async fn with_channel_lifecycle(
        &self,
        channel_id: i64,
        operation: Box<dyn FnOnce() -> Result<(), BackendError> + Send>,
    ) -> Result<(), BackendError> {
        let mut op_err: Option<BackendError> = None;
        let res = self
            .inner
            .with_channel_lifecycle(channel_id, || {
                if let Err(err) = operation() {
                    op_err = Some(err);
                }
                Ok(())
            })
            .await;
        if let Some(err) = op_err {
            return Err(err);
        }
        match res {
            Ok(()) => Ok(()),
            Err(noxa_channels::Error::ChannelNotFound) => Err(BackendError::NotFound),
            Err(err) => Err(BackendError::Internal(err.to_string())),
        }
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

#[async_trait]
impl DeviceStore for PgStoreBackend {
    async fn add_device(&self, d: NewDevice, limit: i64) -> Result<Device, BackendError> {
        self.inner
            .add_device(d, limit)
            .await
            .map_err(BackendError::from)
    }

    async fn device_by_key(&self, ed25519_public: &str) -> Result<Device, BackendError> {
        self.inner
            .device_by_key(ed25519_public)
            .await
            .map_err(BackendError::from)
    }

    async fn device_by_id(&self, principal: &str, device_id: &str) -> Result<Device, BackendError> {
        self.inner
            .device_by_id(principal, device_id)
            .await
            .map_err(BackendError::from)
    }

    async fn list_devices(
        &self,
        principal: &str,
        include_revoked: bool,
    ) -> Result<Vec<Device>, BackendError> {
        self.inner
            .list_devices(principal, include_revoked)
            .await
            .map_err(BackendError::from)
    }

    async fn touch_device(&self, device_id: &str, at: OffsetDateTime) -> Result<(), BackendError> {
        self.inner
            .touch_device(device_id, at)
            .await
            .map_err(BackendError::from)
    }

    async fn mark_device_key_proven(&self, device_id: &str) -> Result<(), BackendError> {
        self.inner
            .mark_device_key_proven(device_id)
            .await
            .map_err(BackendError::from)
    }

    async fn set_device_key_claim(
        &self,
        principal: &str,
        device_id: &str,
        claim: &[u8],
    ) -> Result<Device, BackendError> {
        self.inner
            .set_device_key_claim(principal, device_id, claim)
            .await
            .map_err(BackendError::from)
    }

    async fn rename_device(
        &self,
        principal: &str,
        device_id: &str,
        name: &str,
    ) -> Result<Device, BackendError> {
        self.inner
            .rename_device(principal, device_id, name)
            .await
            .map_err(BackendError::from)
    }

    async fn revoke_device(
        &self,
        principal: &str,
        device_id: &str,
        reason: &str,
    ) -> Result<Device, BackendError> {
        self.inner
            .revoke_device(principal, device_id, reason)
            .await
            .map_err(BackendError::from)
    }

    async fn sign_out_device(
        &self,
        principal: &str,
        device_id: &str,
    ) -> Result<Device, BackendError> {
        self.inner
            .sign_out_device(principal, device_id)
            .await
            .map_err(BackendError::from)
    }

    async fn reset_devices(
        &self,
        principal: &str,
        keep: &str,
        reason: &str,
    ) -> Result<Vec<Device>, BackendError> {
        self.inner
            .reset_devices(principal, keep, reason)
            .await
            .map_err(BackendError::from)
    }

    fn supports_signed_revocations(&self) -> bool {
        true
    }

    async fn revoke_device_signed(
        &self,
        principal: &str,
        device_id: &str,
        sig: &SignedRevocation,
    ) -> Result<Device, BackendError> {
        self.inner
            .revoke_device_signed(principal, device_id, sig)
            .await
            .map_err(BackendError::from)
    }

    async fn list_device_revocations(
        &self,
        principal: &str,
        limit: i64,
    ) -> Result<Vec<StoreDeviceRevocation>, BackendError> {
        self.inner
            .list_device_revocations(principal, limit)
            .await
            .map_err(BackendError::from)
    }

    async fn expire_idle_devices(
        &self,
        warn_before: OffsetDateTime,
        revoke_before: OffsetDateTime,
    ) -> Result<(Vec<Device>, Vec<Device>), BackendError> {
        self.inner
            .expire_idle_devices(warn_before, revoke_before)
            .await
            .map_err(BackendError::from)
    }
}

#[async_trait]
impl DeviceMessageStore for PgStoreBackend {
    async fn endorse_device(
        &self,
        principal: &str,
        device_id: &str,
        approver_id: &str,
        signature: &[u8],
    ) -> Result<Device, BackendError> {
        self.inner
            .endorse_device(principal, device_id, approver_id, signature)
            .await
            .map_err(BackendError::from)
    }

    async fn put_history_chunk(
        &self,
        principal: &str,
        chunk: StoreHistoryChunk,
        max_bytes: i64,
    ) -> Result<(), BackendError> {
        self.inner
            .put_history_chunk(principal, &chunk, max_bytes)
            .await
            .map_err(BackendError::from)
    }

    async fn history_chunks(
        &self,
        principal: &str,
        device_id: &str,
        from: i32,
        limit: i64,
    ) -> Result<Vec<StoreHistoryChunk>, BackendError> {
        self.inner
            .history_chunks(principal, device_id, from, limit)
            .await
            .map_err(BackendError::from)
    }

    async fn ack_history_chunks(
        &self,
        principal: &str,
        device_id: &str,
        through: i32,
    ) -> Result<(), BackendError> {
        self.inner
            .ack_history_chunks(principal, device_id, through)
            .await
            .map_err(BackendError::from)
    }

    async fn expire_history_chunks(&self, before: OffsetDateTime) -> Result<i64, BackendError> {
        self.inner
            .expire_history_chunks(before)
            .await
            .map_err(BackendError::from)
    }
}

#[async_trait]
impl PasskeyStore for PgStoreBackend {
    async fn passkey_user_handle(&self, principal: &str) -> Result<Vec<u8>, BackendError> {
        self.inner
            .passkey_user_handle(principal)
            .await
            .map_err(BackendError::from)
    }

    async fn add_passkey(&self, p: &Passkey) -> Result<(), BackendError> {
        self.inner.add_passkey(p).await.map_err(BackendError::from)
    }

    async fn passkeys(&self, principal: &str) -> Result<Vec<Passkey>, BackendError> {
        self.inner
            .passkeys(principal)
            .await
            .map_err(BackendError::from)
    }

    async fn passkeys_by_handle(&self, handle: &[u8]) -> Result<Vec<Passkey>, BackendError> {
        self.inner
            .passkeys_by_handle(handle)
            .await
            .map_err(BackendError::from)
    }

    async fn record_passkey_use(
        &self,
        credential_id: &[u8],
        credential: &[u8],
    ) -> Result<(), BackendError> {
        self.inner
            .record_passkey_use(credential_id, credential)
            .await
            .map_err(BackendError::from)
    }

    async fn delete_passkey(
        &self,
        principal: &str,
        credential_id: &[u8],
    ) -> Result<(), BackendError> {
        self.inner
            .delete_passkey(principal, credential_id)
            .await
            .map_err(BackendError::from)
    }
}

#[async_trait]
impl PreKeyStore for PgStoreBackend {
    async fn publish_prekey_bundle(
        &self,
        user_id: i64,
        bundle: &StorePreKeyBundle,
        one_time: &[PreKey],
    ) -> Result<(), BackendError> {
        self.inner
            .publish_prekey_bundle(user_id, bundle, one_time)
            .await
            .map_err(BackendError::from)
    }

    async fn prekey_identity(&self, user_id: i64) -> Result<Vec<u8>, BackendError> {
        self.inner
            .prekey_identity(user_id)
            .await
            .map_err(BackendError::from)
    }

    async fn consume_prekey_bundle(&self, user_id: i64) -> Result<StorePreKeyBundle, BackendError> {
        self.inner
            .consume_prekey_bundle(user_id)
            .await
            .map_err(BackendError::from)
    }
}

#[async_trait]
impl OlmDirectoryStore for PgStoreBackend {
    async fn publish_olm_bundle(
        &self,
        principal: &str,
        device_id: &str,
        server_binding: &str,
        bundle: &OlmBundle,
    ) -> Result<(), BackendError> {
        self.inner
            .publish_olm_bundle(principal, device_id, server_binding, bundle)
            .await
            .map_err(BackendError::from)
    }

    async fn claim_olm_key(
        &self,
        principal: &str,
        device_id: &str,
        target: &str,
        target_device: &str,
        request_id: &str,
        claim_until: i64,
        server_binding: &str,
        expected_epoch: Option<i64>,
    ) -> Result<OlmClaim, BackendError> {
        self.inner
            .claim_olm_key(
                principal,
                device_id,
                target,
                target_device,
                request_id,
                claim_until,
                server_binding,
                expected_epoch,
            )
            .await
            .map_err(BackendError::from)
    }

    async fn expire_olm_directory(&self) -> Result<i64, BackendError> {
        self.inner
            .expire_olm_directory()
            .await
            .map_err(BackendError::from)
    }

    async fn own_olm_bundle(
        &self,
        principal: &str,
        device_id: &str,
    ) -> Result<OlmBundle, BackendError> {
        self.inner
            .own_olm_bundle(principal, device_id)
            .await
            .map_err(BackendError::from)
    }
}

#[async_trait]
impl OlmAdmissionStore for PgStoreBackend {
    async fn olm_snapshot(
        &self,
        source: &OlmSource,
        scope: &str,
        peer: &str,
        conversation: &str,
    ) -> Result<OlmRosterSnapshot, BackendError> {
        self.inner
            .olm_snapshot(source, scope, peer, conversation)
            .await
            .map_err(BackendError::from)
    }

    async fn olm_control_snapshot(
        &self,
        source: &OlmSource,
        peer: &str,
        target_device: &str,
    ) -> Result<OlmRosterSnapshot, BackendError> {
        self.inner
            .olm_control_snapshot(source, peer, target_device)
            .await
            .map_err(BackendError::from)
    }

    async fn begin_olm_attempt(
        &self,
        source: &OlmSource,
        manifest: &OlmManifest,
    ) -> Result<OlmReceipt, BackendError> {
        self.inner
            .begin_olm_attempt(source, manifest)
            .await
            .map_err(BackendError::from)
    }

    async fn put_olm_part(
        &self,
        source: &OlmSource,
        attempt_id: &str,
        part: usize,
        data: &[u8],
    ) -> Result<(), BackendError> {
        self.inner
            .put_olm_part(source, attempt_id, part, data)
            .await
            .map_err(BackendError::from)
    }

    async fn finalize_olm_attempt_delivered(
        &self,
        source: &OlmSource,
        attempt_id: &str,
    ) -> Result<(OlmReceipt, Vec<OlmDeliveredDevice>), BackendError> {
        self.inner
            .finalize_olm_attempt_delivered(source, attempt_id)
            .await
            .map_err(BackendError::from)
    }

    async fn olm_attempt_status(
        &self,
        source: &OlmSource,
        attempt_id: &str,
    ) -> Result<OlmReceipt, BackendError> {
        self.inner
            .olm_attempt_status(source, attempt_id)
            .await
            .map_err(BackendError::from)
    }

    async fn abort_olm_attempt(
        &self,
        source: &OlmSource,
        manifest: &OlmManifest,
    ) -> Result<OlmReceipt, BackendError> {
        self.inner
            .abort_olm_attempt(source, manifest)
            .await
            .map_err(BackendError::from)
    }

    async fn retire_olm_receipt(
        &self,
        source: &OlmSource,
        attempt_id: &str,
        digest: &str,
    ) -> Result<i64, BackendError> {
        self.inner
            .retire_olm_receipt(source, attempt_id, digest)
            .await
            .map_err(BackendError::from)
    }

    async fn ack_olm_delivery(
        &self,
        source: &OlmSource,
        delivery_id: &str,
        digest: &str,
    ) -> Result<(), BackendError> {
        self.inner
            .ack_olm_delivery(source, delivery_id, digest)
            .await
            .map_err(BackendError::from)
    }

    async fn close_olm_keys(
        &self,
        source: &OlmSource,
        keys: &[String],
    ) -> Result<Vec<OlmKeyLifecycle>, BackendError> {
        self.inner
            .close_olm_keys(source, keys)
            .await
            .map_err(BackendError::from)
    }

    async fn reset_olm_account(
        &self,
        source: &OlmSource,
        reset: &OlmReset,
        bundle: &OlmBundle,
    ) -> Result<OlmResetReceipt, BackendError> {
        self.inner
            .reset_olm_account(source, reset, bundle)
            .await
            .map_err(BackendError::from)
    }

    async fn olm_reset_chain(
        &self,
        source: &OlmSource,
        target_device: &str,
        after_epoch: i64,
    ) -> Result<Vec<OlmReset>, BackendError> {
        self.inner
            .olm_reset_chain(source, target_device, after_epoch)
            .await
            .map_err(BackendError::from)
    }

    // `noxa_store::Store::with_olm_deliveries` executes a read-only transaction,
    // commits and drops its DB connection before invoking the delivery callback,
    // and never marks deliveries as received (reception is acknowledged
    // separately by `ack_olm_delivery`), so capturing the page and returning
    // `Ok(())` preserves the exact store semantics without holding locks.
    async fn olm_deliveries_page(
        &self,
        source: &OlmSource,
        after: &str,
    ) -> Result<OlmDeliveryPage, BackendError> {
        let out = Arc::new(tokio::sync::Mutex::new(None));
        let out_clone = Arc::clone(&out);
        self.inner
            .with_olm_deliveries(source, after, move |page| {
                let out_inner = Arc::clone(&out_clone);
                async move {
                    *out_inner.lock().await = Some(page);
                    Ok(())
                }
            })
            .await
            .map_err(BackendError::from)?;
        Ok(out.lock().await.take().unwrap_or_default())
    }

    async fn expire_olm_attempts(&self) -> Result<usize, BackendError> {
        self.inner
            .expire_olm_attempts()
            .await
            .map_err(BackendError::from)
    }

    async fn expire_received_olm(&self) -> Result<i64, BackendError> {
        self.inner
            .expire_received_olm()
            .await
            .map_err(BackendError::from)
    }

    async fn expire_pending_olm_controls(&self) -> Result<i64, BackendError> {
        self.inner
            .expire_pending_olm_controls()
            .await
            .map_err(BackendError::from)
    }

    async fn expire_abandoned_olm_deliveries(&self) -> Result<i64, BackendError> {
        self.inner
            .expire_abandoned_olm_deliveries()
            .await
            .map_err(BackendError::from)
    }

    async fn olm_pending_usage(&self) -> Result<(i64, i64), BackendError> {
        self.inner
            .olm_pending_usage()
            .await
            .map_err(BackendError::from)
    }
}

#[async_trait]
impl PushStore for PgStoreBackend {
    async fn save_push_subscription(&self, sub: &PushSubscription) -> Result<(), BackendError> {
        self.inner
            .save_push_subscription(sub)
            .await
            .map_err(BackendError::from)
    }

    async fn set_push_preferences(
        &self,
        principal: &str,
        device_id: &str,
        hide_details: bool,
        always_notify: bool,
    ) -> Result<(), BackendError> {
        self.inner
            .set_push_preferences(principal, device_id, hide_details, always_notify)
            .await
            .map_err(BackendError::from)
    }

    async fn set_push_filters(
        &self,
        principal: &str,
        device_id: &str,
        filters: &[u8],
    ) -> Result<(), BackendError> {
        self.inner
            .set_push_filters(principal, device_id, filters)
            .await
            .map_err(BackendError::from)
    }

    async fn push_subscription_for_device(
        &self,
        principal: &str,
        device_id: &str,
    ) -> Result<PushSubscription, BackendError> {
        self.inner
            .push_subscription_for_device(principal, device_id)
            .await
            .map_err(BackendError::from)
    }

    async fn push_subscriptions(
        &self,
        principal: &str,
    ) -> Result<Vec<PushSubscription>, BackendError> {
        self.inner
            .push_subscriptions(principal)
            .await
            .map_err(BackendError::from)
    }

    async fn push_accounts(&self) -> Result<Vec<PushAccount>, BackendError> {
        self.inner.push_accounts().await.map_err(BackendError::from)
    }

    async fn delete_push_subscription(
        &self,
        principal: &str,
        device_id: &str,
    ) -> Result<(), BackendError> {
        self.inner
            .delete_push_subscription(principal, device_id)
            .await
            .map_err(BackendError::from)
    }

    async fn delete_push_endpoint(&self, endpoint: &str) -> Result<(), BackendError> {
        self.inner
            .delete_push_endpoint(endpoint)
            .await
            .map_err(BackendError::from)
    }

    async fn record_push_result(
        &self,
        endpoint: &str,
        ok: bool,
        max_failures: i32,
    ) -> Result<(), BackendError> {
        self.inner
            .record_push_result(endpoint, ok, max_failures)
            .await
            .map_err(BackendError::from)
    }
}

#[async_trait]
impl ComplaintStore for PgStoreBackend {
    async fn add_complaint(
        &self,
        reporter_unique_id: &str,
        target_unique_id: &str,
        reason: &str,
    ) -> Result<(), BackendError> {
        self.inner
            .add_complaint(reporter_unique_id, target_unique_id, reason)
            .await
            .map_err(BackendError::from)
    }

    async fn list_complaints(&self) -> Result<Vec<Complaint>, BackendError> {
        self.inner
            .list_complaints()
            .await
            .map_err(BackendError::from)
    }

    async fn delete_complaints_against(
        &self,
        target_unique_id: &str,
        from_unique_id: &str,
    ) -> Result<i64, BackendError> {
        self.inner
            .delete_complaints_against(target_unique_id, from_unique_id)
            .await
            .map_err(BackendError::from)
    }

    async fn list_complaint_page(
        &self,
        after_id: i64,
        limit: i64,
    ) -> Result<Vec<Complaint>, BackendError> {
        self.inner
            .list_complaint_page(after_id, limit)
            .await
            .map_err(BackendError::from)
    }
}

#[async_trait]
impl SpoolBackend for PgStoreBackend {
    async fn spool_message(
        &self,
        from_user_id: i64,
        to_user_id: i64,
        from_unique_id: &str,
        message: &str,
        binding: &DMKeyBinding,
    ) -> Result<(), BackendError> {
        self.inner
            .spool_message(
                from_user_id,
                to_user_id,
                from_unique_id,
                message,
                Some(binding),
            )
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
        self.inner.stop(channel_id).map_err(|e| {
            if e.is(noxa_recorder::ErrorKind::NotRecording) {
                BackendError::NotFound
            } else {
                BackendError::Internal(e.to_string())
            }
        })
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

    /// Optional hook to verify a passkey delegation certificate issuer (`deviceproof.CertificateIssuer`).
    /// Returns `Ok(Some(issuer_ed25519_raw))` when verified by an external hook,
    /// `Ok(None)` to use the server's built-in chain verifier, or `Err(...)` on rejection.
    fn verify_passkey_certificate(
        &self,
        _cert: &noxa_netproto::PasskeyCertificate,
        _principal: &str,
        _pinned_root_ed25519: &[u8; 32],
    ) -> Result<Option<[u8; 32]>, BackendError> {
        Ok(None)
    }
}

/// Device persistence backend (`DeviceStore` + `deviceExpiryStore` +
/// `deviceRevocationStore` in Go).
#[async_trait]
pub trait DeviceStore: Send + Sync {
    async fn add_device(&self, d: NewDevice, limit: i64) -> Result<Device, BackendError>;
    async fn device_by_key(&self, ed25519_public: &str) -> Result<Device, BackendError>;
    async fn device_by_id(&self, principal: &str, device_id: &str) -> Result<Device, BackendError>;
    async fn list_devices(
        &self,
        principal: &str,
        include_revoked: bool,
    ) -> Result<Vec<Device>, BackendError>;
    async fn touch_device(&self, device_id: &str, at: OffsetDateTime) -> Result<(), BackendError>;
    async fn mark_device_key_proven(&self, device_id: &str) -> Result<(), BackendError>;
    async fn set_device_key_claim(
        &self,
        principal: &str,
        device_id: &str,
        claim: &[u8],
    ) -> Result<Device, BackendError>;
    async fn rename_device(
        &self,
        principal: &str,
        device_id: &str,
        name: &str,
    ) -> Result<Device, BackendError>;
    async fn revoke_device(
        &self,
        principal: &str,
        device_id: &str,
        reason: &str,
    ) -> Result<Device, BackendError>;
    async fn sign_out_device(
        &self,
        principal: &str,
        device_id: &str,
    ) -> Result<Device, BackendError>;
    async fn reset_devices(
        &self,
        principal: &str,
        keep: &str,
        reason: &str,
    ) -> Result<Vec<Device>, BackendError>;

    /// Reports whether this backend supports signed device revocations.
    fn supports_signed_revocations(&self) -> bool {
        false
    }

    async fn revoke_device_signed(
        &self,
        principal: &str,
        device_id: &str,
        _sig: &SignedRevocation,
    ) -> Result<Device, BackendError> {
        self.revoke_device(principal, device_id, noxa_store::DEVICE_REVOKED_BY_USER)
            .await
    }

    async fn list_device_revocations(
        &self,
        _principal: &str,
        _limit: i64,
    ) -> Result<Vec<StoreDeviceRevocation>, BackendError> {
        Ok(Vec::new())
    }

    async fn expire_idle_devices(
        &self,
        _warn_before: OffsetDateTime,
        _revoke_before: OffsetDateTime,
    ) -> Result<(Vec<Device>, Vec<Device>), BackendError> {
        Ok((Vec::new(), Vec::new()))
    }
}

/// Device endorsement and sealed history-copy backend (`DeviceMessageStore` in `dm_devices.go`).
#[async_trait]
pub trait DeviceMessageStore: Send + Sync {
    async fn endorse_device(
        &self,
        principal: &str,
        device_id: &str,
        approver_id: &str,
        signature: &[u8],
    ) -> Result<Device, BackendError>;
    async fn put_history_chunk(
        &self,
        principal: &str,
        chunk: StoreHistoryChunk,
        max_bytes: i64,
    ) -> Result<(), BackendError>;
    async fn history_chunks(
        &self,
        principal: &str,
        device_id: &str,
        from: i32,
        limit: i64,
    ) -> Result<Vec<StoreHistoryChunk>, BackendError>;
    async fn ack_history_chunks(
        &self,
        principal: &str,
        device_id: &str,
        through: i32,
    ) -> Result<(), BackendError>;
    async fn expire_history_chunks(&self, before: OffsetDateTime) -> Result<i64, BackendError>;
}

/// WebAuthn passkey credential store (`PasskeyStore` in `passkeys.go`).
#[async_trait]
pub trait PasskeyStore: Send + Sync {
    async fn passkey_user_handle(&self, principal: &str) -> Result<Vec<u8>, BackendError>;
    async fn add_passkey(&self, p: &Passkey) -> Result<(), BackendError>;
    async fn passkeys(&self, principal: &str) -> Result<Vec<Passkey>, BackendError>;
    async fn passkeys_by_handle(&self, handle: &[u8]) -> Result<Vec<Passkey>, BackendError>;
    async fn record_passkey_use(
        &self,
        credential_id: &[u8],
        credential: &[u8],
    ) -> Result<(), BackendError>;
    async fn delete_passkey(
        &self,
        principal: &str,
        credential_id: &[u8],
    ) -> Result<(), BackendError>;
}

/// Asynchronous X3DH prekey bundle store (`PreKeyStore` in `prekeys.go`).
#[async_trait]
pub trait PreKeyStore: Send + Sync {
    async fn publish_prekey_bundle(
        &self,
        user_id: i64,
        bundle: &StorePreKeyBundle,
        one_time: &[PreKey],
    ) -> Result<(), BackendError>;
    async fn prekey_identity(&self, user_id: i64) -> Result<Vec<u8>, BackendError>;
    async fn consume_prekey_bundle(&self, user_id: i64) -> Result<StorePreKeyBundle, BackendError>;
}

/// Authenticated Olm device directory store (`olmDirectoryStore` in `olm_directory.go`).
#[async_trait]
pub trait OlmDirectoryStore: Send + Sync {
    async fn publish_olm_bundle(
        &self,
        principal: &str,
        device_id: &str,
        server_binding: &str,
        bundle: &OlmBundle,
    ) -> Result<(), BackendError>;
    #[allow(clippy::too_many_arguments)]
    async fn claim_olm_key(
        &self,
        principal: &str,
        device_id: &str,
        target: &str,
        target_device: &str,
        request_id: &str,
        claim_until: i64,
        server_binding: &str,
        expected_epoch: Option<i64>,
    ) -> Result<OlmClaim, BackendError>;
    async fn expire_olm_directory(&self) -> Result<i64, BackendError>;
    async fn own_olm_bundle(
        &self,
        principal: &str,
        device_id: &str,
    ) -> Result<OlmBundle, BackendError>;
}

/// Olm message admission, delivery paging, reset, and retention store
/// (`olm_admission.go` and `device_expiry.go`).
#[async_trait]
pub trait OlmAdmissionStore: Send + Sync {
    async fn olm_snapshot(
        &self,
        source: &OlmSource,
        scope: &str,
        peer: &str,
        conversation: &str,
    ) -> Result<OlmRosterSnapshot, BackendError>;
    async fn olm_control_snapshot(
        &self,
        source: &OlmSource,
        peer: &str,
        target_device: &str,
    ) -> Result<OlmRosterSnapshot, BackendError>;
    async fn begin_olm_attempt(
        &self,
        source: &OlmSource,
        manifest: &OlmManifest,
    ) -> Result<OlmReceipt, BackendError>;
    async fn put_olm_part(
        &self,
        source: &OlmSource,
        attempt_id: &str,
        part: usize,
        data: &[u8],
    ) -> Result<(), BackendError>;
    async fn finalize_olm_attempt_delivered(
        &self,
        source: &OlmSource,
        attempt_id: &str,
    ) -> Result<(OlmReceipt, Vec<OlmDeliveredDevice>), BackendError>;
    async fn olm_attempt_status(
        &self,
        source: &OlmSource,
        attempt_id: &str,
    ) -> Result<OlmReceipt, BackendError>;
    async fn abort_olm_attempt(
        &self,
        source: &OlmSource,
        manifest: &OlmManifest,
    ) -> Result<OlmReceipt, BackendError>;
    async fn retire_olm_receipt(
        &self,
        source: &OlmSource,
        attempt_id: &str,
        digest: &str,
    ) -> Result<i64, BackendError>;
    async fn ack_olm_delivery(
        &self,
        source: &OlmSource,
        delivery_id: &str,
        digest: &str,
    ) -> Result<(), BackendError>;
    async fn close_olm_keys(
        &self,
        source: &OlmSource,
        keys: &[String],
    ) -> Result<Vec<OlmKeyLifecycle>, BackendError>;
    async fn reset_olm_account(
        &self,
        source: &OlmSource,
        reset: &OlmReset,
        bundle: &OlmBundle,
    ) -> Result<OlmResetReceipt, BackendError>;
    async fn olm_reset_chain(
        &self,
        source: &OlmSource,
        target_device: &str,
        after_epoch: i64,
    ) -> Result<Vec<OlmReset>, BackendError>;
    async fn olm_deliveries_page(
        &self,
        source: &OlmSource,
        after: &str,
    ) -> Result<OlmDeliveryPage, BackendError>;
    async fn expire_olm_attempts(&self) -> Result<usize, BackendError> {
        Ok(0)
    }
    async fn expire_received_olm(&self) -> Result<i64, BackendError> {
        Ok(0)
    }
    async fn expire_pending_olm_controls(&self) -> Result<i64, BackendError> {
        Ok(0)
    }
    async fn expire_abandoned_olm_deliveries(&self) -> Result<i64, BackendError> {
        Ok(0)
    }
    async fn olm_pending_usage(&self) -> Result<(i64, i64), BackendError> {
        Ok((0, 0))
    }
}

/// Web Push subscription store (`PushStore` in `push.go`).
#[async_trait]
pub trait PushStore: Send + Sync {
    async fn save_push_subscription(&self, sub: &PushSubscription) -> Result<(), BackendError>;
    async fn set_push_preferences(
        &self,
        principal: &str,
        device_id: &str,
        hide_details: bool,
        always_notify: bool,
    ) -> Result<(), BackendError>;
    async fn set_push_filters(
        &self,
        principal: &str,
        device_id: &str,
        filters: &[u8],
    ) -> Result<(), BackendError>;
    async fn push_subscription_for_device(
        &self,
        principal: &str,
        device_id: &str,
    ) -> Result<PushSubscription, BackendError>;
    async fn push_subscriptions(
        &self,
        principal: &str,
    ) -> Result<Vec<PushSubscription>, BackendError>;
    async fn push_accounts(&self) -> Result<Vec<PushAccount>, BackendError>;
    async fn delete_push_subscription(
        &self,
        principal: &str,
        device_id: &str,
    ) -> Result<(), BackendError>;
    async fn delete_push_endpoint(&self, endpoint: &str) -> Result<(), BackendError>;
    async fn record_push_result(
        &self,
        endpoint: &str,
        ok: bool,
        max_failures: i32,
    ) -> Result<(), BackendError>;
}

/// Web Push delivery sender (`PushSender` in `push.go`).
#[async_trait]
pub trait PushSender: Send + Sync {
    async fn send(
        &self,
        sub: &WebPushSubscription,
        msg: &WebPushMessage,
    ) -> Result<(), WebPushError>;
    fn public_key(&self) -> String;
}

/// Production [`PushSender`] wrapping `Arc<noxa_webpush::Sender>`.
pub struct WebPushSender {
    inner: Arc<WebPushClient>,
}

impl WebPushSender {
    #[must_use]
    pub fn new(inner: Arc<WebPushClient>) -> Self {
        Self { inner }
    }
}

#[async_trait]
impl PushSender for WebPushSender {
    async fn send(
        &self,
        sub: &WebPushSubscription,
        msg: &WebPushMessage,
    ) -> Result<(), WebPushError> {
        self.inner.send(sub, msg).await
    }

    fn public_key(&self) -> String {
        self.inner.public_key()
    }
}

/// Complaint persistence backend (`ComplaintStore` in `extras.go`).
#[async_trait]
pub trait ComplaintStore: Send + Sync {
    async fn add_complaint(
        &self,
        reporter_unique_id: &str,
        target_unique_id: &str,
        reason: &str,
    ) -> Result<(), BackendError>;
    async fn list_complaints(&self) -> Result<Vec<Complaint>, BackendError>;
    async fn delete_complaints_against(
        &self,
        target_unique_id: &str,
        from_unique_id: &str,
    ) -> Result<i64, BackendError>;
    async fn list_complaint_page(
        &self,
        after_id: i64,
        limit: i64,
    ) -> Result<Vec<Complaint>, BackendError>;
}

/// Offline direct-message spool backend (`SpoolStore` in `dm_devices.go`).
#[async_trait]
pub trait SpoolBackend: Send + Sync {
    async fn spool_message(
        &self,
        from_user_id: i64,
        to_user_id: i64,
        from_unique_id: &str,
        message: &str,
        binding: &DMKeyBinding,
    ) -> Result<(), BackendError>;
}

/// Conversation membership lookup hook (`conversationMembersStore` in `dm_devices.go`).
#[async_trait]
pub trait ConversationMembersBackend: Send + Sync {
    async fn conversation_members(
        &self,
        unique_id: &str,
        conversation_id: &str,
    ) -> Result<Vec<ConversationMember>, BackendError>;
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

    /// Rotates the scope key when a member leaves a channel. Returns `false` when
    /// that failed and must be tried again.
    async fn rotate_scope_key(&self, scope: i64) -> bool;
}

/// Shared policy lease returned by [`RoleAuthorityBackend::acquire_shared_policy_lease`].
/// Keeps any backing shared policy gate permit alive until dropped so concurrent
/// exclusive policy mutations wait while admission evaluates and publishes the session.
pub struct RolePolicyLease {
    pub evaluator: RoleEvaluator,
    _permit: Option<tokio::sync::OwnedRwLockReadGuard<()>>,
}

impl RolePolicyLease {
    #[must_use]
    pub fn new(
        evaluator: RoleEvaluator,
        permit: Option<tokio::sync::OwnedRwLockReadGuard<()>>,
    ) -> Self {
        Self {
            evaluator,
            _permit: permit,
        }
    }
}

/// Object-safe handle to `noxa_authorization::Authority` that never holds a
/// synchronous `RwLock` across `.await` points.
#[async_trait]
pub trait RoleAuthorityBackend: Send + Sync {
    /// Returns an immutable snapshot of the current [`RoleEvaluator`].
    fn evaluator(&self) -> Result<RoleEvaluator, AuthzError>;

    /// Non-blocking snapshot for per-packet media gates; returns
    /// `Err(AuthzError::Busy)` when a policy reload currently holds the lock.
    fn try_evaluator(&self) -> Result<RoleEvaluator, AuthzError> {
        self.evaluator()
    }

    /// Acquires a shared policy lease guarding policy evaluation and session
    /// admission against concurrent exclusive policy mutations/reloads.
    ///
    /// Gate-backed authorities override this to hold their shared policy gate
    /// permit until the returned [`RolePolicyLease`] is dropped.
    async fn acquire_shared_policy_lease(&self) -> Result<RolePolicyLease, AuthzError> {
        Ok(RolePolicyLease::new(self.evaluator()?, None))
    }

    /// Waits until no policy change is running or queued. While one runs,
    /// [`Self::evaluator`] refuses; callers wait here first, holding no lock.
    /// Fails when the change takes too long.
    async fn wait_for_policy_change(&self) -> Result<(), AuthzError> {
        Ok(())
    }

    /// Refreshes policy if `user_id` changed externally and has no live sessions.
    async fn refresh_if_changed(
        &self,
        user_id: i64,
        no_live_session: bool,
    ) -> Result<(), AuthzError>;

    /// Refreshes policy while evaluating `no_live_session` inside the
    /// authority's exclusive gate so concurrent logins cannot race with the check.
    async fn refresh_if_changed_checked(
        &self,
        user_id: i64,
        no_live_session: Arc<dyn Fn(i64) -> bool + Send + Sync>,
    ) -> Result<(), AuthzError> {
        self.refresh_if_changed(user_id, no_live_session(user_id))
            .await
    }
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
        self.inner.with_policy(&Background, |e| Ok(e.clone()))
    }

    fn try_evaluator(&self) -> Result<RoleEvaluator, AuthzError> {
        self.inner.try_with_policy(|e| Ok(e.clone()))
    }

    async fn refresh_if_changed(
        &self,
        user_id: i64,
        no_live_session: bool,
    ) -> Result<(), AuthzError> {
        self.refresh_if_changed_checked(user_id, Arc::new(move |_| no_live_session))
            .await
    }

    async fn refresh_if_changed_checked(
        &self,
        user_id: i64,
        no_live_session: Arc<dyn Fn(i64) -> bool + Send + Sync>,
    ) -> Result<(), AuthzError> {
        let inner = Arc::clone(&self.inner);
        tokio::task::spawn_blocking(move || {
            let check = move |uid: i64| no_live_session(uid);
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

    fn try_evaluator(&self) -> Result<RoleEvaluator, AuthzError> {
        let guard = match self.policy.try_read() {
            Ok(g) => g,
            Err(std::sync::TryLockError::WouldBlock) => return Err(AuthzError::Busy),
            Err(std::sync::TryLockError::Poisoned(e)) => e.into_inner(),
        };
        RoleEvaluator::new(guard.clone()).map_err(AuthzError::from)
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

    /// Intercepts an internal queued broadcast marker before legacy or
    /// role-mode framing (e.g. `MEDIA_LIMITS_NOTIFICATION`). Returns `Ok(true)`
    /// if handled, `Ok(false)` to continue normal delivery, or `Err(...)` to
    /// close the client connection.
    async fn intercept_broadcast(
        &self,
        _server: &TcpServer,
        _client: &Arc<Client>,
        _payload: &[u8],
    ) -> Result<bool, crate::hub::DispatchError> {
        Ok(false)
    }

    /// Writes `AuthResponse` when the extension needs to stamp extension-owned
    /// fields (e.g. `media_limits` / `media_limits_revision`) and arm post-auth
    /// delivery tracking. Returns `Ok(true)` if written, or `Ok(false)` to fall
    /// back to `TcpServer::write_message`.
    async fn write_auth_response(
        &self,
        _server: &TcpServer,
        _client: &Arc<Client>,
        _resp: &mut AuthResponse,
    ) -> Result<bool, crate::hub::DispatchError> {
        Ok(false)
    }

    /// Evaluates whether an extension-owned role-mode broadcast event may be
    /// delivered to `client` under `evaluator`. Returns `Some(true)` to allow,
    /// `Some(false)` to drop, or `None` if this extension does not own `kind`.
    async fn filter_role_event(
        &self,
        _server: &TcpServer,
        _client: &Client,
        _kind: &str,
        _data: &[u8],
        _evaluator: &RoleEvaluator,
    ) -> Option<bool> {
        None
    }

    /// Invoked after a non-guest session finishes authentication (or session
    /// resume) outside any policy lease, allowing extensions to replay offline
    /// spooled messages.
    async fn on_authenticated(&self, _server: &TcpServer, _client: &Arc<Client>, _user_id: i64) {}

    /// Cleans up extension-owned per-client state on disconnect (e.g. awaited
    /// offline spool receipts, media seats, voice/relay/private-call state).
    async fn on_disconnect(&self, _server: &Arc<TcpServer>, _client: &Arc<Client>) {}

    /// Moves a seated encrypted-voice session with a channel move. Returns
    /// `Some(Ok(SeatUndo))` to commit (or roll back on move failure),
    /// `Some(Err(MediaE2eeChannelFull))` if the destination channel is at the
    /// 64-seat encrypted-voice cap, or `None` if this extension does not own
    /// media seats.
    fn carry_media_seat(
        &self,
        _server: &TcpServer,
        _client_id: &str,
        _channel_id: i64,
    ) -> Option<Result<crate::media_e2ee::SeatUndo, noxa_netproto::MediaE2eeChannelFull>> {
        None
    }

    /// Parks a session's encrypted-voice seat when leaving to lobby.
    fn park_media_seat(&self, _client_id: &str) {}

    /// Parks a session's encrypted-voice seat only while still seated in
    /// `channel_id` (used when deleting a channel subtree).
    fn park_media_seat_from(&self, _client_id: &str, _channel_id: i64) {}

    /// Releases a session's encrypted-voice seat (used on disconnect or
    /// moderation removal).
    fn release_media_seat(&self, _client_id: &str) {}

    /// Removes `unique_id` from any active group call bound to `conversation_id`
    /// after a successful conversation leave, remove, or delete.
    async fn on_conversation_member_removed(
        &self,
        _server: &Arc<TcpServer>,
        _conversation_id: &str,
        _unique_id: &str,
    ) {
    }

    /// Signals extensions that the server is shutting down so background
    /// watchers (such as recording capture watchers) can exit promptly.
    fn on_shutdown(&self) {}

    /// Drains any background extension tasks (e.g. recording completion
    /// watchers) within `budget` during server shutdown.
    async fn on_shutdown_drain(&self, _budget: Duration) {}

    /// Decorates a built role snapshot before encoding (e.g. setting
    /// `connecting = true` on members whose voice peers are still connecting).
    fn decorate_snapshot(&self, _snapshot: &mut noxa_broadcast::TreeSnapshot) {}

    /// Notifies extensions that a client's status/visibility changed so
    /// publisher guards and active forwarding pairs can be re-evaluated.
    fn on_presence_changed(&self, _server: &TcpServer, _client_id: &str) {}

    /// Notifies extensions that a client joined a voice channel (e.g. to mark
    /// the voice connecting indicator).
    fn on_channel_joined(&self, _server: &Arc<TcpServer>, _client_id: &str) {}

    /// Reconciles extension-owned active media/recording state after a policy
    /// or authority update (e.g. stopping active channel recordings whose
    /// owner lost `RECORD_CHANNEL`).
    async fn on_policy_reconcile(&self, _server: &TcpServer, _evaluator: &RoleEvaluator) {}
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
    /// The one chat key manager. It caches the current generation of every
    /// scope, so the content extension must be given this same instance.
    pub chat_keys: Option<Arc<ChatKeyManager>>,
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
    pub devices: Option<Arc<dyn DeviceStore>>,
    pub device_messages: Option<Arc<dyn DeviceMessageStore>>,
    pub passkeys: Option<Arc<dyn PasskeyStore>>,
    pub prekeys: Option<Arc<dyn PreKeyStore>>,
    pub olm_directory: Option<Arc<dyn OlmDirectoryStore>>,
    pub olm_admission: Option<Arc<dyn OlmAdmissionStore>>,
    pub push_store: Option<Arc<dyn PushStore>>,
    pub push_sender: Option<Arc<dyn PushSender>>,
    pub complaints: Option<Arc<dyn ComplaintStore>>,
    pub spool: Option<Arc<dyn SpoolBackend>>,
    pub conversation_members: Option<Arc<dyn ConversationMembersBackend>>,
    pub extension_dispatcher: Option<Arc<dyn ExtensionDispatcher>>,
    /// Enables `MsgOlmAdmissionRequest` handling (matches `TCPServer.olmAdmissionEnabled`).
    pub olm_admission_enabled: bool,
    /// Requires channel media E2EE (matches `TCPServer.mediaE2EE`).
    pub media_e2ee: bool,
    /// Reports whether media limits management is enabled (set by Wave 6D).
    pub media_limits_management: bool,
}
