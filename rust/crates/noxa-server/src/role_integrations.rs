//! Role-aware integration APIs implementing all 16 `role_integration*.go`
//! files plus `noxa_query::QueryBackend` (all 22 `Role*Backend` traits) and
//! `noxa_eventbus::RoleBackend` for `noxa-query`, `noxa-grpcserver`, and
//! `noxa-eventbus`.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use async_trait::async_trait;
use noxa_auth::{
    AuthService, IntegrationPrincipal, IntegrationScopeState, normalize_integration_scopes,
};
use noxa_authorization::{
    Background, Capability, Error as AuthzError, MemberPage, MemberQuery, RoleChange,
    RoleEvaluator, capabilities as authz_capabilities,
};
use noxa_broadcast::{
    ClientInfo, IntegrationDevice, IntegrationEvent, IntegrationSpeaking, TreeSnapshot,
};
use noxa_eventbus::{
    BoxFuture as EventBusFuture, DEVICE_CHANGED_TYPE, Event as BusEvent,
    RoleBackend as EventBusRoleBackend, RoleBackendError,
};
use noxa_netproto::{
    AccessCheck, AccessCheckResult, AuditEntry as WireAuditEntry, AuditLog, AuditLogResponse,
    BAN_SAVED, BAN_UNCONFIRMED, BanEntry, BanPage, BanQuery, ChatFilterResponse, ChatFilterSet,
    ClientInfoResponse, ComplaintClear, ComplaintClearResult, ComplaintEntry, ComplaintPage,
    ComplaintPageEntry, ComplaintQuery, CustomMetadataChange, CustomMetadataEntry,
    CustomMetadataPage, CustomMetadataQuery, CustomMetadataResult, DeviceInfo, IngressShieldSet,
    IngressShieldStatus, IntegrationDeviceRequest, IntegrationDeviceResult, IntegrationScopes,
    IntegrationScopesQuery, IntegrationScopesSet, MediaLimits, MediaLimitsChanged,
    MediaLimitsSaved, MemberBan, MemberBanResult, MemberDisconnect, MemberDisconnectResult,
    MemberKick, MemberKickResult, MemberVoiceSet, MemberVoiceState, MessageBulkDelete,
    MessageBulkDeleteResult, MoveClient, RoleChangeResult, RoleChannelChange, RoleChannelQuery,
    RoleChannelResult, RoleChannelState, RoleState, RulesInspection, ServerBroadcast,
    ServerBroadcastResult, ServerConfig, ServerTextResult, ServerTextSet, key_fingerprint,
};
use noxa_query::{
    BackendError as QueryBackendError, DeliverFn, QueryBackend, RoleAuditBackend,
    RoleBanInspectionBackend, RoleBotBackend, RoleBroadcastBackend, RoleChannelBackend,
    RoleComplaintBackend, RoleConfigBackend, RoleCustomMetadataBackend, RoleDeviceBackend,
    RoleEventBackend, RoleFilterBackend, RoleIngressShieldBackend, RoleInspectionBackend,
    RoleIntegrationBackend, RoleManagementBackend, RoleMediaLimitsBackend,
    RoleMemberDisconnectBackend, RoleMemberMoveBackend, RoleMemberRemovalBackend,
    RoleMetadataBackend, RoleRulesBackend, RoleTextBackend, RoleVoiceModerationBackend,
};
use noxa_store::{Complaint, DEVICE_REVOKED_BY_ADMIN_RESET, DEVICE_REVOKED_BY_INTEGRATION, Device};
use serde::Deserialize;
use sha2::{Digest, Sha256};

use crate::chatx_handlers::{
    CHAT_FILTERS_KEY, ChatFilters, EVENT_CHAT_DELETED, normalize_list, sealed_setting, split_list,
};
use crate::config_overview::ban_value_for;
use crate::content_ext::ChatContentExtension;
use crate::deps::BackendError;
use crate::hub::{
    EVENT_ANNOUNCEMENT, EVENT_CHANNEL_CREATED, EVENT_CHANNEL_DELETED, EVENT_CHANNEL_UPDATED,
    EVENT_KICKED, EVENT_USER_JOINED, EVENT_USER_LEFT, EVENT_USER_MOVED, GLOBAL_CHAT_SCOPE,
    TcpServer, event_envelope, system_time_to_go,
};
use crate::presence::EVENT_STATUS_CHANGED;
use crate::role_admin_ext::RolesAdminExtension;
use crate::role_channel_api::build_role_channel_state;
use crate::role_management::{
    PolicyLease, PolicyValidateFn, ROLE_POLICY_LEASE_TIMEOUT, build_access_check,
    build_role_client_info, build_role_state, project_audit_entry, role_change_result,
};
use crate::rules_moderation::{EVENT_MEMBER_VOICE_CHANGED, ban_expiration_millis};
use crate::shield::{SHIELD_OVERRIDE_NONE, audit_with_detail};
use crate::sync_utils::ContextMutex;

/// Bound copying/sorting before cancellation-aware role traversal
/// (`maxIntegrationSnapshotItems` in `role_integrations.go`).
pub const MAX_INTEGRATION_SNAPSHOT_ITEMS: usize = 10_000;

/// Maximum incoming bus event payload accepted by `WithIntegrationEvent` (1 MiB).
pub const MAX_INTEGRATION_EVENT_BYTES: usize = 1 << 20;

/// Integration account authenticator (`integrationAuthenticator` in
/// `role_integrations.go`).
#[async_trait]
pub trait IntegrationAuthenticator: Send + Sync {
    async fn authenticate_integration(
        &self,
        identifier: &str,
        password: &str,
        remote_ip: &str,
    ) -> Result<IntegrationPrincipal, noxa_auth::Error>;

    async fn validate_integration(
        &self,
        principal: &IntegrationPrincipal,
    ) -> Result<(), noxa_auth::Error>;
}

/// Integration scope ceiling store (`integrationScopeStore` in
/// `role_integration_bots.go`).
#[async_trait]
pub trait IntegrationScopeStore: Send + Sync {
    async fn get_integration_scopes(
        &self,
        unique_id: &str,
    ) -> Result<IntegrationScopeState, noxa_auth::Error>;

    async fn set_integration_scopes(
        &self,
        unique_id: &str,
        full: bool,
        scopes: &[String],
    ) -> Result<IntegrationScopeState, noxa_auth::Error>;
}

/// Production [`IntegrationAuthenticator`] and [`IntegrationScopeStore`]
/// wrapping `Arc<noxa_auth::AuthService>`.
pub struct AuthServiceIntegrationAuth {
    inner: Arc<AuthService>,
}

impl AuthServiceIntegrationAuth {
    #[must_use]
    pub fn new(inner: Arc<AuthService>) -> Self {
        Self { inner }
    }
}

#[async_trait]
impl IntegrationAuthenticator for AuthServiceIntegrationAuth {
    async fn authenticate_integration(
        &self,
        identifier: &str,
        password: &str,
        remote_ip: &str,
    ) -> Result<IntegrationPrincipal, noxa_auth::Error> {
        self.inner
            .authenticate_integration(identifier, password, remote_ip)
            .await
    }

    async fn validate_integration(
        &self,
        principal: &IntegrationPrincipal,
    ) -> Result<(), noxa_auth::Error> {
        self.inner.validate_integration(principal).await
    }
}

#[async_trait]
impl IntegrationScopeStore for AuthServiceIntegrationAuth {
    async fn get_integration_scopes(
        &self,
        unique_id: &str,
    ) -> Result<IntegrationScopeState, noxa_auth::Error> {
        self.inner.get_integration_scopes(unique_id).await
    }

    async fn set_integration_scopes(
        &self,
        unique_id: &str,
        full: bool,
        scopes: &[String],
    ) -> Result<IntegrationScopeState, noxa_auth::Error> {
        self.inner
            .set_integration_scopes(unique_id, full, Some(scopes))
            .await
    }
}

/// Chat filter read/write backend for `role_integration_filters.go` and
/// `role_integration_text.go` cache invalidation.
#[async_trait]
pub trait IntegrationFiltersBackend: Send + Sync {
    async fn read_managed_chat_filters(
        &self,
        server: &TcpServer,
    ) -> Result<ChatFilterResponse, AuthzError>;

    async fn save_chat_filters(
        &self,
        server: &TcpServer,
        actor_uid: &str,
        patch: &ChatFilterSet,
    ) -> Result<ChatFilterResponse, AuthzError>;

    fn invalidate_filters(&self);

    /// Optional mutex serializing direct `CHAT_FILTERS_KEY` setting writes with
    /// `read_managed_chat_filters` / `save_chat_filters`.
    fn write_mutex(&self) -> Option<&ContextMutex> {
        None
    }
}

/// Adapter connecting Wave 6C-1's [`ChatContentExtension`] to
/// [`IntegrationFiltersBackend`].
pub struct ChatContentFiltersAdapter {
    ext: Arc<ChatContentExtension>,
}

impl ChatContentFiltersAdapter {
    #[must_use]
    pub fn new(ext: Arc<ChatContentExtension>) -> Self {
        Self { ext }
    }

    async fn read_managed_chat_filters_locked(
        &self,
        server: &TcpServer,
    ) -> Result<ChatFilterResponse, AuthzError> {
        let Some(store) = self.ext.chat_store.as_ref() else {
            return Err(AuthzError::Unavailable(Some(
                "chat store unavailable".to_string(),
            )));
        };
        let (raw, _) = store
            .get_server_setting(CHAT_FILTERS_KEY)
            .await
            .map_err(|e| AuthzError::Unavailable(Some(e.to_string())))?;
        if raw.is_empty() {
            // Empty DB row means config defaults; never return stale cache.
            let f = self.ext.config_filters(server);
            return Ok(ChatFilterResponse {
                word_filter: f.word_filter,
                link_blacklist: f.link_blacklist,
                link_whitelist: f.link_whitelist,
                from_config: true,
            });
        }
        let val: serde_json::Value = serde_json::from_str(&raw)
            .map_err(|e| AuthzError::Unavailable(Some(format!("decoding chat filters: {e}"))))?;
        if !val.is_object() {
            return Err(AuthzError::Unavailable(Some(
                "stored chat filters must be an object".to_string(),
            )));
        }
        let filters: ChatFilters = serde_json::from_value(val)
            .map_err(|e| AuthzError::Unavailable(Some(format!("decoding chat filters: {e}"))))?;
        Ok(ChatFilterResponse {
            word_filter: filters.word_filter,
            link_blacklist: filters.link_blacklist,
            link_whitelist: filters.link_whitelist,
            from_config: false,
        })
    }
}

#[async_trait]
impl IntegrationFiltersBackend for ChatContentFiltersAdapter {
    async fn read_managed_chat_filters(
        &self,
        server: &TcpServer,
    ) -> Result<ChatFilterResponse, AuthzError> {
        let Some(_guard) = self
            .ext
            .chat_filters
            .write_mu
            .lock_timeout(Duration::from_secs(5))
            .await
        else {
            return Err(AuthzError::DeadlineExceeded);
        };
        self.read_managed_chat_filters_locked(server).await
    }

    async fn save_chat_filters(
        &self,
        server: &TcpServer,
        actor_uid: &str,
        patch: &ChatFilterSet,
    ) -> Result<ChatFilterResponse, AuthzError> {
        if !patch.valid_lists()
            || (patch.word_filter.is_none()
                && patch.link_blacklist.is_none()
                && patch.link_whitelist.is_none())
        {
            return Err(AuthzError::RoleInvalid(None));
        }
        let Some(_guard) = self
            .ext
            .chat_filters
            .write_mu
            .lock_timeout(Duration::from_secs(5))
            .await
        else {
            return Err(AuthzError::DeadlineExceeded);
        };
        let Some(store) = self.ext.chat_store.as_ref() else {
            return Err(AuthzError::Unavailable(Some(
                "chat store unavailable".to_string(),
            )));
        };
        let current = self.read_managed_chat_filters_locked(server).await?;
        let mut next = ChatFilters {
            word_filter: current.word_filter,
            link_blacklist: current.link_blacklist,
            link_whitelist: current.link_whitelist,
        };
        if let Some(w) = patch.word_filter.as_deref() {
            next.word_filter = normalize_list(w);
        }
        if let Some(b) = patch.link_blacklist.as_deref() {
            next.link_blacklist = normalize_list(b);
        }
        if let Some(w) = patch.link_whitelist.as_deref() {
            next.link_whitelist = normalize_list(w);
        }
        let raw = serde_json::to_string(&next)
            .map_err(|e| AuthzError::Unavailable(Some(e.to_string())))?;
        store
            .set_server_setting(CHAT_FILTERS_KEY, &raw, 0)
            .await
            .map_err(|e| AuthzError::Unavailable(Some(e.to_string())))?;
        self.ext.invalidate_filters();
        if let Some(audit) = server.deps.audit.as_ref() {
            audit_with_detail(
                audit,
                actor_uid,
                "chat_filter_set",
                CHAT_FILTERS_KEY,
                &format!(
                    "words={} blacklist={} whitelist={}",
                    split_list(&next.word_filter).len(),
                    split_list(&next.link_blacklist).len(),
                    split_list(&next.link_whitelist).len()
                ),
                &[],
            )
            .await;
        }
        Ok(ChatFilterResponse {
            word_filter: next.word_filter,
            link_blacklist: next.link_blacklist,
            link_whitelist: next.link_whitelist,
            from_config: false,
        })
    }

    fn invalidate_filters(&self) {
        self.ext.invalidate_filters();
    }

    fn write_mutex(&self) -> Option<&ContextMutex> {
        Some(&self.ext.chat_filters.write_mu)
    }
}

/// Media limits inspection & coordinated save hook (plugged by Wave 6D).
#[async_trait]
pub trait MediaLimitsBackend: Send + Sync {
    fn snapshot(&self) -> MediaLimitsChanged;

    async fn save(
        &self,
        actor_uid: &str,
        limits: &MediaLimits,
    ) -> Result<MediaLimitsChanged, AuthzError>;
}

/// Server rules aggregate inspection hook (`Inspect` in
/// `role_integration_rules.go`).
#[async_trait]
pub trait RulesInspectBackend: Send + Sync {
    async fn inspect(&self) -> Result<(String, String, i64), AuthzError>;
}

// --- Pure helpers ---

/// Maps a [`noxa_store::Device`] to wire [`DeviceInfo`] (`deviceInfo` in
/// `devices.go`).
#[must_use]
pub fn device_info_from_store(d: &Device, current_device_id: &str) -> DeviceInfo {
    DeviceInfo {
        device_id: d.device_id.clone(),
        passkey_proof: (!d.passkey_proof.is_empty()).then(|| d.passkey_proof.clone()),
        kind: d.kind.clone(),
        name: d.name.clone(),
        fingerprint: key_fingerprint(&d.ed25519_public),
        x25519_public: d.x25519_public.clone(),
        key_claim: d.key_claim.clone(),
        first_device: d.first_device,
        ed25519_public: d.ed25519_public.clone(),
        confirmed: d.first_device || !d.approval_signature.is_empty(),
        approved_by: d.approved_by.clone(),
        current: !current_device_id.is_empty() && d.device_id == current_device_id,
        created_at: d.created_at.unix_timestamp(),
        last_seen_at: d.last_seen_at.unix_timestamp(),
        expiry_warned_at: d
            .expiry_warned_at
            .map_or(0, time::OffsetDateTime::unix_timestamp),
        revoked_at: d.revoked_at.map_or(0, time::OffsetDateTime::unix_timestamp),
    }
}

/// Builds a bounded integration snapshot (`integrationSnapshot` in
/// `role_integration_events.go`) filtering `is_speaking` by `!server_muted`
/// and `Speak`.
pub fn integration_snapshot(
    server: &TcpServer,
    evaluator: &RoleEvaluator,
    viewer_id: i64,
    viewer_uid: &str,
) -> Result<TreeSnapshot, AuthzError> {
    let Some(sm) = server.deps.state.as_ref() else {
        return Err(AuthzError::Unavailable(None));
    };
    if sm.channel_count() + sm.client_count() > MAX_INTEGRATION_SNAPSHOT_ITEMS {
        return Err(AuthzError::Unavailable(None));
    }
    let mut snapshot = server.build_role_snapshot(evaluator, viewer_id, viewer_uid);
    let filter_activity = |members: &mut [ClientInfo]| {
        for member in members.iter_mut() {
            member.is_speaking = member.is_speaking
                && member.channel_id > 0
                && !member.server_muted
                && evaluator
                    .evaluate(member.user_id, member.channel_id, &Capability::SPEAK)
                    .allowed;
        }
    };
    filter_activity(&mut snapshot.unassigned_clients);
    let mut stack: Vec<&mut noxa_broadcast::ChannelNode> =
        snapshot.root_channels.iter_mut().collect();
    while let Some(node) = stack.pop() {
        filter_activity(&mut node.clients);
        for child in &mut node.children {
            stack.push(child);
        }
    }
    Ok(snapshot)
}

#[derive(Deserialize)]
struct SpeakingBusEvent {
    #[serde(default)]
    client_id: String,
    #[serde(default)]
    channel_id: Option<i64>,
    #[serde(default)]
    speaking: Option<bool>,
}

#[derive(Deserialize)]
struct DeviceBusEvent {
    #[serde(default)]
    action: String,
    #[serde(default)]
    unique_id: String,
    #[serde(default)]
    reason: String,
    #[serde(default)]
    device: DeviceBusInfo,
}

#[derive(Default, Deserialize)]
struct DeviceBusInfo {
    #[serde(default)]
    device_id: String,
    #[serde(default)]
    kind: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    fingerprint: String,
    #[serde(default)]
    first_device: bool,
    #[serde(default)]
    approved_by: String,
    #[serde(default)]
    created_at: i64,
    #[serde(default)]
    last_seen_at: i64,
    #[serde(default)]
    revoked_at: i64,
}

/// Projects an internal bus event into an integration event using the pinned
/// evaluator (`projectIntegrationEvent` in `role_integration_events.go`).
/// Unknown/private event types return an empty `IntegrationEvent` (dropped).
pub fn project_integration_event(
    server: &TcpServer,
    evaluator: &RoleEvaluator,
    viewer_id: i64,
    viewer_uid: &str,
    event: &BusEvent,
) -> Result<IntegrationEvent, AuthzError> {
    let Some(sm) = server.deps.state.as_ref() else {
        return Err(AuthzError::Unavailable(None));
    };
    match event.event_type.as_str() {
        EVENT_USER_JOINED
        | EVENT_USER_LEFT
        | EVENT_USER_MOVED
        | EVENT_CHANNEL_CREATED
        | EVENT_CHANNEL_DELETED
        | EVENT_CHANNEL_UPDATED
        | EVENT_STATUS_CHANGED
        | crate::config_overview::EVENT_NICKNAME_CHANGED
        | EVENT_MEMBER_VOICE_CHANGED
        | "audio_state_changed"
        | "voice_queue_changed"
        | EVENT_KICKED => {
            let snap = integration_snapshot(server, evaluator, viewer_id, viewer_uid)?;
            Ok(IntegrationEvent {
                snapshot: Some(snap),
                ..Default::default()
            })
        }
        "speaking_changed" => {
            let activity: SpeakingBusEvent =
                serde_json::from_slice(&event.data).map_err(|_| AuthzError::RoleInvalid(None))?;
            let (Some(channel_id), Some(speaking)) = (activity.channel_id, activity.speaking)
            else {
                return Err(AuthzError::RoleInvalid(None));
            };
            if activity.client_id.is_empty() || channel_id <= 0 {
                return Err(AuthzError::RoleInvalid(None));
            }
            let Some(member) = sm.get_client(&activity.client_id) else {
                return Ok(IntegrationEvent::default());
            };
            if member.channel_id != channel_id
                || member.is_speaking != speaking
                || !evaluator
                    .evaluate(viewer_id, member.channel_id, &Capability::VIEW_CHANNEL)
                    .allowed
            {
                return Ok(IntegrationEvent::default());
            }
            if sm.presence_hidden(&member)
                && member.unique_id != viewer_uid
                && !evaluator
                    .evaluate(viewer_id, 0, &Capability::VIEW_CONNECTION_INFO)
                    .allowed
            {
                return Ok(IntegrationEvent::default());
            }
            if speaking
                && (member.server_muted
                    || !evaluator
                        .evaluate(member.user_id, member.channel_id, &Capability::SPEAK)
                        .allowed)
            {
                return Ok(IntegrationEvent::default());
            }
            Ok(IntegrationEvent {
                speaking: Some(IntegrationSpeaking {
                    client_id: member.client_id,
                    channel_id: member.channel_id,
                    speaking: member.is_speaking,
                }),
                ..Default::default()
            })
        }
        DEVICE_CHANGED_TYPE => {
            if !evaluator
                .evaluate(viewer_id, 0, &Capability::ADMINISTRATOR)
                .allowed
            {
                return Ok(IntegrationEvent::default());
            }
            let change: DeviceBusEvent =
                serde_json::from_slice(&event.data).map_err(|_| AuthzError::RoleInvalid(None))?;
            if change.unique_id.is_empty() || change.device.device_id.is_empty() {
                return Err(AuthzError::RoleInvalid(None));
            }
            Ok(IntegrationEvent {
                device: Some(IntegrationDevice {
                    action: change.action,
                    unique_id: change.unique_id,
                    reason: change.reason,
                    device_id: change.device.device_id,
                    kind: change.device.kind,
                    name: change.device.name,
                    fingerprint: change.device.fingerprint,
                    first_device: change.device.first_device,
                    approved_by: change.device.approved_by,
                    created_at: change.device.created_at,
                    last_seen_at: change.device.last_seen_at,
                    revoked_at: change.device.revoked_at,
                }),
                ..Default::default()
            })
        }
        _ => Ok(IntegrationEvent::default()),
    }
}

fn map_authz_to_query(err: AuthzError) -> QueryBackendError {
    match err {
        AuthzError::RoleForbidden => QueryBackendError::RoleForbidden,
        AuthzError::RoleConflict => QueryBackendError::RoleConflict,
        AuthzError::RoleInvalid(_) => QueryBackendError::RoleInvalid,
        AuthzError::Canceled => QueryBackendError::Canceled,
        AuthzError::DeadlineExceeded => QueryBackendError::DeadlineExceeded,
        AuthzError::Unavailable(msg) => QueryBackendError::Unavailable(
            msg.unwrap_or_else(|| "authorization unavailable".into()),
        ),
        other => QueryBackendError::Unavailable(other.to_string()),
    }
}

fn map_auth_to_query(err: noxa_auth::Error) -> QueryBackendError {
    match err {
        noxa_auth::Error::IntegrationDenied => QueryBackendError::IntegrationDenied,
        noxa_auth::Error::IntegrationNotFound | noxa_auth::Error::IntegrationScopeInvalid => {
            QueryBackendError::RoleInvalid
        }
        other => QueryBackendError::Unavailable(other.to_string()),
    }
}

fn validate_scope_ceiling(
    own_scopes: &[String],
    scoped: bool,
    request_full: bool,
    requested: &[String],
) -> Result<(), QueryBackendError> {
    if scoped {
        if request_full {
            return Err(QueryBackendError::RoleForbidden);
        }
        for s in requested {
            if !own_scopes.iter().any(|o| o == s) {
                return Err(QueryBackendError::RoleForbidden);
            }
        }
    }
    Ok(())
}

fn scopes_to_wire(state: IntegrationScopeState) -> IntegrationScopes {
    IntegrationScopes {
        unique_id: state.unique_id,
        full: state.full,
        scopes: state.scopes,
    }
}

/// Bridge connecting `Arc<TcpServer>` + `Arc<RolesAdminExtension>` to
/// `noxa-query`, `noxa-grpcserver`, and `noxa-eventbus`.
pub struct RoleIntegrationBridge {
    server: Arc<TcpServer>,
    ext: Arc<RolesAdminExtension>,
}

impl RoleIntegrationBridge {
    #[must_use]
    pub fn new(server: Arc<TcpServer>, ext: Arc<RolesAdminExtension>) -> Self {
        Self { server, ext }
    }

    #[must_use]
    pub fn server(&self) -> &Arc<TcpServer> {
        &self.server
    }

    #[must_use]
    pub fn extension(&self) -> &Arc<RolesAdminExtension> {
        &self.ext
    }

    fn is_enabled(&self) -> bool {
        self.ext.authority.is_some() || self.server.deps.authority.is_some()
    }

    /// Acquires the shared policy lease FIRST (strictly before
    /// `role_metadata_mu` / `config_save_mu`) and validates integration
    /// admission (`withIntegrationPolicy` in `role_integrations.go`).
    async fn acquire_integration_policy(
        &self,
        principal: &IntegrationPrincipal,
    ) -> Result<PolicyLease, QueryBackendError> {
        if !self.is_enabled() {
            return Err(QueryBackendError::Unavailable(
                "role authorization is not configured".to_string(),
            ));
        }
        let Some(auth) = self.ext.integration_auth.as_ref() else {
            return Err(QueryBackendError::Unavailable(
                "integration authenticator unavailable".to_string(),
            ));
        };
        let policy = self
            .ext
            .acquire_shared_policy(&self.server)
            .await
            .map_err(map_authz_to_query)?;
        auth.validate_integration(principal)
            .await
            .map_err(map_auth_to_query)?;
        Ok(policy)
    }

    async fn deliver_bounded<T>(
        deliver: DeliverFn<'_, T>,
        value: T,
    ) -> Result<(), QueryBackendError> {
        tokio::time::timeout(ROLE_POLICY_LEASE_TIMEOUT, deliver(value))
            .await
            .map_err(|_| QueryBackendError::DeadlineExceeded)?
    }

    /// Resolves a target principal's user ID; linked guests without an account
    /// resolve to `0` (`integrationDeviceTarget` in `role_integration_devices.go`).
    async fn integration_device_target(&self, unique_id: &str) -> Result<i64, QueryBackendError> {
        let Some(auth_backend) = self.server.deps.auth.as_ref() else {
            return Err(QueryBackendError::Unavailable(
                "auth backend unavailable".to_string(),
            ));
        };
        match auth_backend.lookup_user(unique_id).await {
            Ok(user) => Ok(user.id),
            Err(BackendError::UserNotFound) => Ok(0),
            Err(err) => Err(QueryBackendError::Unavailable(err.to_string())),
        }
    }

    /// Resolves nicknames for complaint projection (`complaintRowsResponse` in
    /// `extras.go`).
    async fn project_complaints(&self, rows: &[Complaint]) -> Vec<ComplaintPageEntry> {
        let mut cache: HashMap<String, String> = HashMap::new();
        let mut out = Vec::with_capacity(rows.len());
        for c in rows {
            let target_nick = self.resolve_nickname(&mut cache, &c.target).await;
            let from_nick = self.resolve_nickname(&mut cache, &c.reporter).await;
            out.push(ComplaintPageEntry {
                id: c.id,
                entry: ComplaintEntry {
                    target_unique_id: c.target.clone(),
                    target_nickname: target_nick,
                    from_unique_id: c.reporter.clone(),
                    from_nickname: from_nick,
                    reason: c.reason.clone(),
                    created_at: c.created_at.unix_timestamp(),
                },
            });
        }
        out
    }

    async fn resolve_nickname(
        &self,
        cache: &mut HashMap<String, String>,
        unique_id: &str,
    ) -> String {
        if let Some(cached) = cache.get(unique_id) {
            return cached.clone();
        }
        let mut nick = String::new();
        if let Some(c) = self.server.client_by_unique_id(unique_id) {
            nick = c.nickname();
        } else if let Some(auth) = self.server.deps.auth.as_ref()
            && let Ok(user) = auth.lookup_user(unique_id).await
        {
            nick = if !user.display_name.is_empty() {
                user.display_name
            } else {
                user.nickname
            };
        }
        cache.insert(unique_id.to_string(), nick.clone());
        nick
    }

    /// Seals plaintext under the global chat scope (`sealGlobalText` in `chatx.go`).
    pub async fn seal_global_text(&self, value: &str) -> Result<(String, u32), QueryBackendError> {
        let Some(keys) = self.ext.chat_keys.as_ref() else {
            return Err(QueryBackendError::Unavailable(
                "chat key manager unavailable".to_string(),
            ));
        };
        if !keys.configured() {
            return Err(QueryBackendError::Unavailable(
                "chat key manager unavailable".to_string(),
            ));
        }
        keys.ensure_scope(GLOBAL_CHAT_SCOPE)
            .await
            .map_err(|e| QueryBackendError::Unavailable(e.to_string()))?;
        let (key_id, ct) = keys
            .seal(GLOBAL_CHAT_SCOPE, value)
            .await
            .map_err(|e| QueryBackendError::Unavailable(e.to_string()))?;
        Ok((ct, key_id))
    }

    /// Persists a server text setting, seals it when required, broadcasts an
    /// announcement if applicable, and audits (`setServerSettingAndAnnounce` in
    /// `chatx.go`).
    pub async fn set_server_setting_and_announce(
        &self,
        key: &str,
        value: &str,
        actor: &str,
    ) -> Result<(), QueryBackendError> {
        let Some(settings) = self.server.deps.settings.as_ref() else {
            return Err(QueryBackendError::Unavailable(
                "settings store unavailable".to_string(),
            ));
        };
        let _filter_guard = if key == CHAT_FILTERS_KEY
            && let Some(fb) = self.ext.filters_backend.as_ref()
            && let Some(mu) = fb.write_mutex()
        {
            Some(
                mu.lock_timeout(Duration::from_secs(5))
                    .await
                    .ok_or(QueryBackendError::DeadlineExceeded)?,
            )
        } else {
            None
        };
        let _text_guard = if sealed_setting(key) || key == "server_name" || key == "server_rules" {
            Some(
                self.server
                    .server_text_mu
                    .lock_timeout(Duration::from_secs(10))
                    .await
                    .ok_or(QueryBackendError::DeadlineExceeded)?,
            )
        } else {
            None
        };
        let plain_bytes = value.len();
        let (stored_val, key_id) = if sealed_setting(key) && !value.is_empty() {
            self.seal_global_text(value).await?
        } else {
            (value.to_string(), 0u32)
        };
        settings
            .set_server_setting(key, &stored_val, key_id)
            .await
            .map_err(|e| QueryBackendError::Unavailable(e.to_string()))?;
        if key == CHAT_FILTERS_KEY
            && let Some(fb) = self.ext.filters_backend.as_ref()
        {
            fb.invalidate_filters();
        }
        if key == "announcement" && !stored_val.is_empty() {
            self.server.broadcast_event(
                EVENT_ANNOUNCEMENT,
                &serde_json::json!({
                    "text": stored_val,
                    "enc": key_id > 0,
                    "key_id": key_id,
                }),
            );
        }
        if !actor.is_empty() {
            self.server
                .audit(
                    actor,
                    "server_text_set",
                    key,
                    &format!("bytes={plain_bytes} cleared={}", plain_bytes == 0),
                )
                .await;
        }
        Ok(())
    }
}

// --- noxa_query::Role*Backend implementations (all 22!) ---

#[async_trait]
impl RoleIntegrationBackend for RoleIntegrationBridge {
    fn role_integrations_enabled(&self) -> bool {
        self.is_enabled()
    }

    async fn authenticate_integration(
        &self,
        identifier: &str,
        password: &str,
        remote_ip: &str,
    ) -> Result<IntegrationPrincipal, QueryBackendError> {
        if !self.is_enabled() {
            return Err(QueryBackendError::Unavailable(
                "role authorization is not configured".to_string(),
            ));
        }
        let Some(auth) = self.ext.integration_auth.as_ref() else {
            return Err(QueryBackendError::Unavailable(
                "integration authenticator unavailable".to_string(),
            ));
        };
        let principal = auth
            .authenticate_integration(identifier, password, remote_ip)
            .await
            .map_err(map_auth_to_query)?;
        let server_for_check = Arc::clone(&self.server);
        let no_live_cb: Arc<dyn Fn(i64) -> bool + Send + Sync> =
            Arc::new(move |uid| server_for_check.no_live_member_session(uid));
        if let Some(authority) = self.ext.authority.as_ref() {
            authority
                .refresh_if_changed_checked(principal.user_id(), no_live_cb)
                .await
                .map_err(map_authz_to_query)?;
        } else if let Some(authority) = self.server.deps.authority.as_ref() {
            authority
                .refresh_if_changed_checked(principal.user_id(), no_live_cb)
                .await
                .map_err(map_authz_to_query)?;
        }
        let _policy = self.acquire_integration_policy(&principal).await?;
        let _meta = self.server.role_metadata_mu.lock().await;
        Ok(principal)
    }

    async fn with_integration_snapshot<'a>(
        &'a self,
        principal: &'a IntegrationPrincipal,
        deliver: DeliverFn<'a, TreeSnapshot>,
    ) -> Result<(), QueryBackendError> {
        let policy = self.acquire_integration_policy(principal).await?;
        let snap = {
            let _meta = self.server.role_metadata_mu.lock().await;
            integration_snapshot(
                &self.server,
                &policy,
                principal.user_id(),
                principal.unique_id(),
            )
            .map_err(map_authz_to_query)?
        };
        Self::deliver_bounded(deliver, snap).await
    }
}

#[async_trait]
impl RoleManagementBackend for RoleIntegrationBridge {
    async fn with_integration_role_state<'a>(
        &'a self,
        principal: &'a IntegrationPrincipal,
        channel_id: i64,
        deliver: DeliverFn<'a, RoleState>,
    ) -> Result<(), QueryBackendError> {
        let policy_lease = self.acquire_integration_policy(principal).await?;
        let state = {
            let _meta = self.server.role_metadata_mu.lock().await;
            let policy = policy_lease
                .bounded_policy(&Background, MAX_INTEGRATION_SNAPSHOT_ITEMS as i64)
                .map_err(map_authz_to_query)?;
            build_role_state(policy, &policy_lease, principal.user_id(), channel_id)
                .map_err(map_authz_to_query)?
        };
        Self::deliver_bounded(deliver, state).await
    }

    async fn change_integration_roles(
        &self,
        principal: &IntegrationPrincipal,
        change: RoleChange,
    ) -> Result<RoleChangeResult, QueryBackendError> {
        if !self.is_enabled() {
            return Err(QueryBackendError::Unavailable(
                "role authorization is not configured".to_string(),
            ));
        }
        let Some(authority) = self.ext.authority.as_ref() else {
            return Err(QueryBackendError::Unavailable(
                "role authorization is not configured".to_string(),
            ));
        };
        let Some(auth) = self.ext.integration_auth.as_ref() else {
            return Err(QueryBackendError::Unavailable(
                "integration authenticator unavailable".to_string(),
            ));
        };
        self.ext
            .role_change_preflight_async(&self.server, principal.user_id(), &change, false)
            .await
            .map_err(map_authz_to_query)?;
        let auth = Arc::clone(auth);
        let server = Arc::clone(&self.server);
        let principal_owned = principal.clone();
        let integration_denied = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let denied_flag = Arc::clone(&integration_denied);
        let validate: PolicyValidateFn<'_> = Box::new(move || {
            let auth = Arc::clone(&auth);
            let server = Arc::clone(&server);
            let principal_owned = principal_owned.clone();
            let denied_flag = Arc::clone(&denied_flag);
            Box::pin(async move {
                let _meta = server.role_metadata_mu.lock().await;
                auth.validate_integration(&principal_owned)
                    .await
                    .map_err(|err| match err {
                        noxa_auth::Error::IntegrationDenied => {
                            denied_flag.store(true, std::sync::atomic::Ordering::SeqCst);
                            AuthzError::RoleForbidden
                        }
                        other => AuthzError::Unavailable(Some(other.to_string())),
                    })
            })
        });
        let outcome = authority
            .change_role_policy_validated(principal.user_id(), change.clone(), Some(validate))
            .await;
        if integration_denied.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(QueryBackendError::IntegrationDenied);
        }
        let (policy, pending) = match outcome {
            Ok(p) => (p, false),
            Err(AuthzError::EnforcementPending { committed, .. }) => (*committed, true),
            Err(err) => return Err(map_authz_to_query(err)),
        };
        Ok(role_change_result(&policy, &change, pending))
    }
}

#[async_trait]
impl RoleInspectionBackend for RoleIntegrationBridge {
    async fn with_integration_role_members<'a>(
        &'a self,
        principal: &'a IntegrationPrincipal,
        query: MemberQuery,
        deliver: DeliverFn<'a, MemberPage>,
    ) -> Result<(), QueryBackendError> {
        let policy = self.acquire_integration_policy(principal).await?;
        let page = {
            let _meta = self.server.role_metadata_mu.lock().await;
            build_access_check(
                &policy,
                principal.user_id(),
                &AccessCheck {
                    user_id: 0,
                    channel_id: query.channel_id,
                    expected_revision: query.expected_revision,
                    capability: Capability::VIEW_CHANNEL,
                },
            )
            .map_err(map_authz_to_query)?;
            let Some(roster) = self.ext.member_store.as_ref() else {
                return Err(QueryBackendError::Unavailable(
                    "role member store unavailable".to_string(),
                ));
            };
            let page = roster
                .role_members(principal.user_id(), &query)
                .await
                .map_err(map_authz_to_query)?;
            if page.revision != query.expected_revision {
                return Err(QueryBackendError::RoleConflict);
            }
            page
        };
        Self::deliver_bounded(deliver, page).await
    }

    async fn with_integration_access_check<'a>(
        &'a self,
        principal: &'a IntegrationPrincipal,
        check: AccessCheck,
        deliver: DeliverFn<'a, AccessCheckResult>,
    ) -> Result<(), QueryBackendError> {
        let policy = self.acquire_integration_policy(principal).await?;
        let res = {
            let _meta = self.server.role_metadata_mu.lock().await;
            build_access_check(&policy, principal.user_id(), &check).map_err(map_authz_to_query)?
        };
        Self::deliver_bounded(deliver, res).await
    }
}

#[async_trait]
impl RoleChannelBackend for RoleIntegrationBridge {
    async fn with_integration_channel_state<'a>(
        &'a self,
        principal: &'a IntegrationPrincipal,
        query: RoleChannelQuery,
        deliver: DeliverFn<'a, RoleChannelState>,
    ) -> Result<(), QueryBackendError> {
        let policy_lease = self.acquire_integration_policy(principal).await?;
        let resp = {
            let _meta = self.server.role_metadata_mu.lock().await;
            let Some(sm) = self.server.deps.state.as_ref() else {
                return Err(QueryBackendError::Unavailable(
                    "state backend unavailable".to_string(),
                ));
            };
            if sm.channel_count() > MAX_INTEGRATION_SNAPSHOT_ITEMS {
                return Err(QueryBackendError::Unavailable(
                    "channel count exceeds integration snapshot limit".to_string(),
                ));
            }
            let policy = policy_lease
                .bounded_policy(&Background, MAX_INTEGRATION_SNAPSHOT_ITEMS as i64)
                .map_err(map_authz_to_query)?;
            build_role_channel_state(
                &self.server,
                &policy,
                &policy_lease,
                principal.user_id(),
                &query,
            )
            .map_err(map_authz_to_query)?
        };
        Self::deliver_bounded(deliver, resp).await
    }

    async fn change_integration_channel(
        &self,
        principal: &IntegrationPrincipal,
        change: RoleChannelChange,
    ) -> Result<RoleChannelResult, QueryBackendError> {
        if !self.is_enabled() {
            return Err(QueryBackendError::Unavailable(
                "role authorization is not configured".to_string(),
            ));
        }
        let Some(auth) = self.ext.integration_auth.as_ref() else {
            return Err(QueryBackendError::Unavailable(
                "integration authenticator unavailable".to_string(),
            ));
        };
        // Repeatable validator runs both during preflight (under shared policy
        // lease BEFORE Argon2id password hashing) and again under the exclusive
        // policy gate before commit.
        let auth = Arc::clone(auth);
        let server = Arc::clone(&self.server);
        let principal_owned = principal.clone();
        let integration_denied = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let denied_flag = Arc::clone(&integration_denied);
        let validate: PolicyValidateFn<'_> = Box::new(move || {
            let auth = Arc::clone(&auth);
            let server = Arc::clone(&server);
            let principal_owned = principal_owned.clone();
            let denied_flag = Arc::clone(&denied_flag);
            Box::pin(async move {
                let _meta = server.role_metadata_mu.lock().await;
                auth.validate_integration(&principal_owned)
                    .await
                    .map_err(|err| match err {
                        noxa_auth::Error::IntegrationDenied => {
                            denied_flag.store(true, std::sync::atomic::Ordering::SeqCst);
                            AuthzError::RoleForbidden
                        }
                        other => AuthzError::Unavailable(Some(other.to_string())),
                    })
            })
        });
        let res = self
            .ext
            .change_role_channel(&self.server, principal.user_id(), change, Some(validate))
            .await;
        if integration_denied.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(QueryBackendError::IntegrationDenied);
        }
        res.map_err(map_authz_to_query)
    }
}

#[async_trait]
impl RoleVoiceModerationBackend for RoleIntegrationBridge {
    async fn set_integration_member_voice(
        &self,
        principal: &IntegrationPrincipal,
        request: MemberVoiceSet,
    ) -> Result<MemberVoiceState, QueryBackendError> {
        let policy = self.acquire_integration_policy(principal).await?;
        let _meta = self.server.role_metadata_mu.lock().await;
        self.ext
            .set_role_member_voice(
                &self.server,
                &policy,
                principal.user_id(),
                principal.unique_id(),
                &request,
            )
            .await
            .map_err(map_authz_to_query)
    }
}

#[async_trait]
impl RoleMemberMoveBackend for RoleIntegrationBridge {
    async fn move_integration_member(
        &self,
        principal: &IntegrationPrincipal,
        request: MoveClient,
    ) -> Result<(), QueryBackendError> {
        let policy = self.acquire_integration_policy(principal).await?;
        let _meta = self.server.role_metadata_mu.lock().await;
        self.ext
            .move_role_member(
                &self.server,
                &policy,
                principal.user_id(),
                principal.unique_id(),
                "",
                &request,
            )
            .await
            .map_err(map_authz_to_query)
    }
}

#[async_trait]
impl RoleMemberDisconnectBackend for RoleIntegrationBridge {
    async fn disconnect_integration_member(
        &self,
        principal: &IntegrationPrincipal,
        request: MemberDisconnect,
    ) -> Result<MemberDisconnectResult, QueryBackendError> {
        if request.channel_id <= 0 {
            return Err(QueryBackendError::RoleInvalid);
        }
        let policy = self.acquire_integration_policy(principal).await?;
        let _meta = self.server.role_metadata_mu.lock().await;
        self.ext
            .disconnect_role_member(
                &self.server,
                &policy,
                principal.user_id(),
                principal.unique_id(),
                "",
                &request.client_id,
                request.channel_id,
                &request.reason,
            )
            .await
            .map_err(map_authz_to_query)
    }
}

#[async_trait]
impl RoleMemberRemovalBackend for RoleIntegrationBridge {
    async fn kick_integration_member(
        &self,
        principal: &IntegrationPrincipal,
        request: MemberKick,
    ) -> Result<MemberKickResult, QueryBackendError> {
        let Some(authority) = self.ext.authority.as_ref() else {
            return Err(QueryBackendError::Unavailable(
                "role authorization is not configured".to_string(),
            ));
        };
        let (evaluator, _excl) = authority
            .acquire_exclusive_policy()
            .await
            .map_err(map_authz_to_query)?;
        let _meta = self.server.role_metadata_mu.lock().await;
        let Some(auth) = self.ext.integration_auth.as_ref() else {
            return Err(QueryBackendError::Unavailable(
                "integration authenticator unavailable".to_string(),
            ));
        };
        auth.validate_integration(principal)
            .await
            .map_err(map_auth_to_query)?;
        let pending = self
            .ext
            .kick_role_member(
                &self.server,
                &evaluator,
                principal.user_id(),
                principal.unique_id(),
                "",
                &request.client_id,
                &request.reason,
            )
            .await
            .map_err(map_authz_to_query)?;
        Ok(MemberKickResult {
            client_id: request.client_id,
            cleanup_pending: pending,
        })
    }

    async fn ban_integration_member(
        &self,
        principal: &IntegrationPrincipal,
        request: MemberBan,
    ) -> Result<MemberBanResult, QueryBackendError> {
        let Some(authority) = self.ext.authority.as_ref() else {
            return Err(QueryBackendError::Unavailable(
                "role authorization is not configured".to_string(),
            ));
        };
        let (evaluator, _excl) = authority
            .acquire_exclusive_policy()
            .await
            .map_err(map_authz_to_query)?;
        let _meta = self.server.role_metadata_mu.lock().await;
        let Some(auth) = self.ext.integration_auth.as_ref() else {
            return Err(QueryBackendError::Unavailable(
                "integration authenticator unavailable".to_string(),
            ));
        };
        auth.validate_integration(principal)
            .await
            .map_err(map_auth_to_query)?;
        let (ban, err) = self
            .ext
            .ban_role_member(
                &self.server,
                &evaluator,
                principal.user_id(),
                principal.unique_id(),
                "",
                &request.client_id,
                &request.reason,
                request.duration_seconds,
            )
            .await;
        if ban.unique_id.is_empty() {
            return Err(map_authz_to_query(
                err.err().unwrap_or(AuthzError::RoleForbidden),
            ));
        }
        // Revocation has happened even if INSERT returned an uncertain error.
        let mut result = MemberBanResult {
            unique_id: ban.unique_id,
            persistence: BAN_UNCONFIRMED.to_string(),
            cleanup_pending: ban.pending,
            expires_at: 0,
        };
        if ban.saved {
            result.persistence = BAN_SAVED.to_string();
            result.expires_at = ban_expiration_millis(ban.expires_at);
        }
        Ok(result)
    }
}

#[async_trait]
impl RoleBanInspectionBackend for RoleIntegrationBridge {
    async fn with_integration_bans<'a>(
        &'a self,
        principal: &'a IntegrationPrincipal,
        mut query: BanQuery,
        deliver: DeliverFn<'a, BanPage>,
    ) -> Result<(), QueryBackendError> {
        if query.before_id < 0 || query.limit < 0 || query.limit > 100 {
            return Err(QueryBackendError::RoleInvalid);
        }
        if query.limit == 0 {
            query.limit = 50;
        }
        let policy = self.acquire_integration_policy(principal).await?;
        let page = {
            let _meta = self.server.role_metadata_mu.lock().await;
            if !policy
                .evaluate(principal.user_id(), 0, &Capability::BAN_MEMBERS)
                .allowed
            {
                return Err(QueryBackendError::RoleForbidden);
            }
            let show_addresses = policy
                .evaluate(principal.user_id(), 0, &Capability::VIEW_REMOTE_ADDRESSES)
                .allowed;
            let Some(bans_store) = self.ext.ban_page_store.as_ref() else {
                return Err(QueryBackendError::Unavailable(
                    "ban page store unavailable".to_string(),
                ));
            };
            let mut rows = bans_store
                .list_ban_page(query.before_id, query.limit)
                .await
                .map_err(|e| QueryBackendError::Unavailable(e.to_string()))?;
            let mut page = BanPage {
                bans: Vec::with_capacity(query.limit as usize),
                next_before_id: 0,
            };
            if (rows.len() as i64) > query.limit {
                rows.truncate(query.limit as usize);
                if let Some(last) = rows.last() {
                    page.next_before_id = last.id;
                }
            }
            for b in &rows {
                page.bans.push(BanEntry {
                    id: b.id,
                    ban_type: i64::from(b.ban_type),
                    value: ban_value_for(b, show_addresses),
                    reason: b.reason.clone(),
                    banned_by: b.banned_by.clone(),
                    created_at: b.created_at.unix_timestamp(),
                    expires_at: b.expires_at.map_or(0, time::OffsetDateTime::unix_timestamp),
                });
            }
            page
        };
        Self::deliver_bounded(deliver, page).await
    }
}

#[async_trait]
impl RoleDeviceBackend for RoleIntegrationBridge {
    async fn with_integration_devices<'a>(
        &'a self,
        principal: &'a IntegrationPrincipal,
        request: IntegrationDeviceRequest,
        deliver: DeliverFn<'a, IntegrationDeviceResult>,
    ) -> Result<(), QueryBackendError> {
        if !request.valid() {
            return Err(QueryBackendError::RoleInvalid);
        }
        let Some(device_store) = self.ext.device_store.as_ref() else {
            return Err(QueryBackendError::Unavailable(
                "device store unavailable".to_string(),
            ));
        };
        let policy = self.acquire_integration_policy(principal).await?;
        let out = {
            let _meta = self.server.role_metadata_mu.lock().await;
            if !policy
                .evaluate(principal.user_id(), 0, &Capability::ADMINISTRATOR)
                .allowed
            {
                return Err(QueryBackendError::RoleForbidden);
            }
            // Administrator bypasses capabilities, not member hierarchy.
            if request.unique_id != principal.unique_id() {
                let target_id = self.integration_device_target(&request.unique_id).await?;
                if !policy.can_manage_member(principal.user_id(), target_id) {
                    return Err(QueryBackendError::RoleForbidden);
                }
            }
            let actor = format!("integration:{}", principal.unique_id());
            let mut out = IntegrationDeviceResult {
                action: request.action.clone(),
                unique_id: request.unique_id.clone(),
                devices: Vec::new(),
                revoked: Vec::new(),
            };
            match request.action.as_str() {
                "revoke" => {
                    let d = device_store
                        .revoke_device(
                            &request.unique_id,
                            &request.device_id,
                            DEVICE_REVOKED_BY_INTEGRATION,
                        )
                        .await
                        .map_err(map_authz_to_query)?;
                    device_store
                        .after_devices_revoked(
                            &self.server,
                            &request.unique_id,
                            std::slice::from_ref(&d),
                            DEVICE_REVOKED_BY_INTEGRATION,
                            &actor,
                        )
                        .await;
                    out.revoked.push(device_info_from_store(&d, ""));
                }
                "reset" => {
                    let revoked = device_store
                        .reset_devices(
                            &request.unique_id,
                            &request.keep,
                            DEVICE_REVOKED_BY_ADMIN_RESET,
                        )
                        .await
                        .map_err(map_authz_to_query)?;
                    device_store
                        .after_devices_revoked(
                            &self.server,
                            &request.unique_id,
                            &revoked,
                            DEVICE_REVOKED_BY_ADMIN_RESET,
                            &actor,
                        )
                        .await;
                    for d in &revoked {
                        out.revoked.push(device_info_from_store(d, ""));
                    }
                }
                _ => {}
            }
            let devices = device_store
                .list_devices(&request.unique_id, false)
                .await
                .map_err(map_authz_to_query)?;
            out.devices = devices
                .iter()
                .map(|d| device_info_from_store(d, ""))
                .collect();
            out
        };
        Self::deliver_bounded(deliver, out).await
    }
}

#[async_trait]
impl RoleAuditBackend for RoleIntegrationBridge {
    async fn with_integration_audit<'a>(
        &'a self,
        principal: &'a IntegrationPrincipal,
        mut query: AuditLog,
        deliver: DeliverFn<'a, AuditLogResponse>,
    ) -> Result<(), QueryBackendError> {
        if query.before_id < 0 || query.limit < 0 || query.limit > 200 {
            return Err(QueryBackendError::RoleInvalid);
        }
        if query.limit == 0 {
            query.limit = 50;
        }
        let policy = self.acquire_integration_policy(principal).await?;
        let resp = {
            let _meta = self.server.role_metadata_mu.lock().await;
            if !policy
                .evaluate(principal.user_id(), 0, &Capability::VIEW_AUDIT_LOG)
                .allowed
            {
                return Err(QueryBackendError::RoleForbidden);
            }
            let Some(audit_store) = self.server.deps.audit.as_ref() else {
                return Err(QueryBackendError::Unavailable(
                    "audit store unavailable".to_string(),
                ));
            };
            let entries = audit_store
                .audit_list(query.before_id, query.limit)
                .await
                .map_err(|e| QueryBackendError::Unavailable(e.to_string()))?;
            let administrator = policy
                .evaluate(principal.user_id(), 0, &Capability::ADMINISTRATOR)
                .allowed;
            let uid = principal.user_id();
            let projected: Vec<WireAuditEntry> = entries
                .iter()
                .map(|entry| {
                    project_audit_entry(entry, administrator, |ch| {
                        policy.evaluate(uid, ch, &Capability::VIEW_CHANNEL).allowed
                    })
                })
                .collect();
            AuditLogResponse {
                entries: projected,
                capabilities: authz_capabilities()
                    .iter()
                    .map(noxa_netproto::CapabilityInfo::from)
                    .collect(),
            }
        };
        Self::deliver_bounded(deliver, resp).await
    }
}

#[async_trait]
impl RoleComplaintBackend for RoleIntegrationBridge {
    async fn with_integration_complaints<'a>(
        &'a self,
        principal: &'a IntegrationPrincipal,
        mut query: ComplaintQuery,
        deliver: DeliverFn<'a, ComplaintPage>,
    ) -> Result<(), QueryBackendError> {
        if query.after_id < 0 || query.limit < 0 || query.limit > 100 {
            return Err(QueryBackendError::RoleInvalid);
        }
        if query.limit == 0 {
            query.limit = 50;
        }
        let policy = self.acquire_integration_policy(principal).await?;
        let page = {
            let _meta = self.server.role_metadata_mu.lock().await;
            if !policy
                .evaluate(principal.user_id(), 0, &Capability::BAN_MEMBERS)
                .allowed
            {
                return Err(QueryBackendError::RoleForbidden);
            }
            let Some(store) = self.ext.complaint_store.as_ref() else {
                return Err(QueryBackendError::Unavailable(
                    "complaint store unavailable".to_string(),
                ));
            };
            let mut rows = store
                .list_complaint_page(query.after_id, query.limit)
                .await
                .map_err(|e| QueryBackendError::Unavailable(e.to_string()))?;
            let mut next_after_id = 0;
            if (rows.len() as i64) > query.limit {
                rows.truncate(query.limit as usize);
                if let Some(last) = rows.last() {
                    next_after_id = last.id;
                }
            }
            let entries = self.project_complaints(&rows).await;
            ComplaintPage {
                entries,
                next_after_id,
            }
        };
        Self::deliver_bounded(deliver, page).await
    }

    async fn clear_integration_complaints(
        &self,
        principal: &IntegrationPrincipal,
        request: ComplaintClear,
    ) -> Result<ComplaintClearResult, QueryBackendError> {
        if request.target_unique_id.is_empty() {
            return Err(QueryBackendError::RoleInvalid);
        }
        let policy = self.acquire_integration_policy(principal).await?;
        let _meta = self.server.role_metadata_mu.lock().await;
        if !policy
            .evaluate(principal.user_id(), 0, &Capability::BAN_MEMBERS)
            .allowed
        {
            return Err(QueryBackendError::RoleForbidden);
        }
        let Some(store) = self.ext.complaint_store.as_ref() else {
            return Err(QueryBackendError::Unavailable(
                "complaint store unavailable".to_string(),
            ));
        };
        let deleted = store
            .delete_complaints_against(&request.target_unique_id, &request.from_unique_id)
            .await
            .map_err(|e| QueryBackendError::Unavailable(e.to_string()))?;
        if deleted > 0 {
            let detail = if request.from_unique_id.is_empty() {
                format!("count={deleted}")
            } else {
                format!("from={} count={deleted}", request.from_unique_id)
            };
            self.server
                .audit(
                    principal.unique_id(),
                    "complaint_clear",
                    &request.target_unique_id,
                    &detail,
                )
                .await;
        }
        Ok(ComplaintClearResult { deleted })
    }
}

#[async_trait]
impl RoleMetadataBackend for RoleIntegrationBridge {
    async fn with_integration_server_info<'a>(
        &'a self,
        principal: &'a IntegrationPrincipal,
        deliver: DeliverFn<'a, noxa_netproto::ServerInfoResponse>,
    ) -> Result<(), QueryBackendError> {
        // Retain the shared policy lease across the whole method; fetch
        // settings outside role_metadata_mu, then validate and build `info`
        // under role_metadata_mu with the pinned evaluator immediately before
        // bounded delivery.
        let policy = self.acquire_integration_policy(principal).await?;
        let Some(sm) = self.server.deps.state.as_ref() else {
            return Err(QueryBackendError::Unavailable(
                "state backend unavailable".to_string(),
            ));
        };
        if sm.channel_count() + sm.client_count() > MAX_INTEGRATION_SNAPSHOT_ITEMS {
            return Err(QueryBackendError::Unavailable(
                "snapshot size exceeds limit".to_string(),
            ));
        }
        let settings = self
            .server
            .fetch_server_info_settings(&policy, principal.user_id())
            .await;
        let info = {
            let _meta = self.server.role_metadata_mu.lock().await;
            if let Some(auth) = self.ext.integration_auth.as_ref() {
                auth.validate_integration(principal)
                    .await
                    .map_err(map_auth_to_query)?;
            }
            if sm.channel_count() + sm.client_count() > MAX_INTEGRATION_SNAPSHOT_ITEMS {
                return Err(QueryBackendError::Unavailable(
                    "snapshot size exceeds limit".to_string(),
                ));
            }
            self.server.build_role_server_info_locked(
                &policy,
                principal.user_id(),
                principal.unique_id(),
                settings,
            )
        };
        Self::deliver_bounded(deliver, info).await
    }

    async fn with_integration_client_info<'a>(
        &'a self,
        principal: &'a IntegrationPrincipal,
        client_id: &'a str,
        deliver: DeliverFn<'a, ClientInfoResponse>,
    ) -> Result<(), QueryBackendError> {
        if client_id.is_empty() {
            return Err(QueryBackendError::RoleInvalid);
        }
        let policy = self.acquire_integration_policy(principal).await?;
        let info = {
            let _meta = self.server.role_metadata_mu.lock().await;
            // Empty self_session_id: integrations never receive native self-session exemption.
            build_role_client_info(
                &self.server,
                &policy,
                principal.user_id(),
                principal.unique_id(),
                "",
                client_id,
                self.ext.voice_diagnostics.as_ref(),
            )
            .map_err(map_authz_to_query)?
        };
        Self::deliver_bounded(deliver, info).await
    }

    async fn with_integration_server_config<'a>(
        &'a self,
        principal: &'a IntegrationPrincipal,
        deliver: DeliverFn<'a, ServerConfig>,
    ) -> Result<(), QueryBackendError> {
        let policy = self.acquire_integration_policy(principal).await?;
        let cfg = {
            let _meta = self.server.role_metadata_mu.lock().await;
            if !policy
                .evaluate(principal.user_id(), 0, &Capability::MANAGE_SERVER)
                .allowed
            {
                return Err(QueryBackendError::RoleForbidden);
            }
            self.server.server_config()
        };
        Self::deliver_bounded(deliver, cfg).await
    }
}

#[async_trait]
impl RoleRulesBackend for RoleIntegrationBridge {
    async fn with_integration_rules<'a>(
        &'a self,
        principal: &'a IntegrationPrincipal,
        deliver: DeliverFn<'a, RulesInspection>,
    ) -> Result<(), QueryBackendError> {
        let policy = self.acquire_integration_policy(principal).await?;
        let inspection = {
            let _meta = self.server.role_metadata_mu.lock().await;
            if !policy
                .evaluate(principal.user_id(), 0, &Capability::MANAGE_SERVER)
                .allowed
            {
                return Err(QueryBackendError::RoleForbidden);
            }
            let Some(backend) = self.ext.rules_inspect_backend.as_ref() else {
                return Err(QueryBackendError::Unavailable(
                    "rules inspection backend unavailable".to_string(),
                ));
            };
            let (text, hash, accepted_clients) =
                backend.inspect().await.map_err(map_authz_to_query)?;
            RulesInspection {
                text,
                hash,
                accepted_clients,
            }
        };
        Self::deliver_bounded(deliver, inspection).await
    }
}

#[async_trait]
impl RoleConfigBackend for RoleIntegrationBridge {
    async fn set_integration_server_config(
        &self,
        principal: &IntegrationPrincipal,
        config: ServerConfig,
    ) -> Result<ServerConfig, QueryBackendError> {
        if !config.valid_limits() {
            return Err(QueryBackendError::RoleInvalid);
        }
        let policy = self.acquire_integration_policy(principal).await?;
        let _meta = self.server.role_metadata_mu.lock().await;
        if !policy
            .evaluate(principal.user_id(), 0, &Capability::MANAGE_SERVER)
            .allowed
        {
            return Err(QueryBackendError::RoleForbidden);
        }
        self.server
            .save_server_config(principal.unique_id(), config)
            .await
            .map_err(map_authz_to_query)
    }
}

#[async_trait]
impl RoleFilterBackend for RoleIntegrationBridge {
    async fn with_integration_chat_filters<'a>(
        &'a self,
        principal: &'a IntegrationPrincipal,
        deliver: DeliverFn<'a, ChatFilterResponse>,
    ) -> Result<(), QueryBackendError> {
        let policy = self.acquire_integration_policy(principal).await?;
        let resp = {
            let _meta = self.server.role_metadata_mu.lock().await;
            if !policy
                .evaluate(principal.user_id(), 0, &Capability::MANAGE_CHAT_FILTERS)
                .allowed
            {
                return Err(QueryBackendError::RoleForbidden);
            }
            let Some(fb) = self.ext.filters_backend.as_ref() else {
                return Err(QueryBackendError::Unavailable(
                    "chat filter backend unavailable".to_string(),
                ));
            };
            fb.read_managed_chat_filters(&self.server)
                .await
                .map_err(map_authz_to_query)?
        };
        Self::deliver_bounded(deliver, resp).await
    }

    async fn set_integration_chat_filters(
        &self,
        principal: &IntegrationPrincipal,
        patch: ChatFilterSet,
    ) -> Result<ChatFilterResponse, QueryBackendError> {
        if !patch.valid_lists()
            || (patch.word_filter.is_none()
                && patch.link_blacklist.is_none()
                && patch.link_whitelist.is_none())
        {
            return Err(QueryBackendError::RoleInvalid);
        }
        let policy = self.acquire_integration_policy(principal).await?;
        let _meta = self.server.role_metadata_mu.lock().await;
        if !policy
            .evaluate(principal.user_id(), 0, &Capability::MANAGE_CHAT_FILTERS)
            .allowed
        {
            return Err(QueryBackendError::RoleForbidden);
        }
        let Some(fb) = self.ext.filters_backend.as_ref() else {
            return Err(QueryBackendError::Unavailable(
                "chat filter backend unavailable".to_string(),
            ));
        };
        fb.save_chat_filters(&self.server, principal.unique_id(), &patch)
            .await
            .map_err(map_authz_to_query)
    }
}

#[async_trait]
impl RoleTextBackend for RoleIntegrationBridge {
    async fn set_integration_server_text(
        &self,
        principal: &IntegrationPrincipal,
        request: ServerTextSet,
    ) -> Result<ServerTextResult, QueryBackendError> {
        if !request.valid() {
            return Err(QueryBackendError::RoleInvalid);
        }
        let value = request
            .value
            .as_deref()
            .ok_or(QueryBackendError::RoleInvalid)?;
        let policy = self.acquire_integration_policy(principal).await?;
        let _meta = self.server.role_metadata_mu.lock().await;
        if !policy
            .evaluate(principal.user_id(), 0, &Capability::MANAGE_SERVER)
            .allowed
        {
            return Err(QueryBackendError::RoleForbidden);
        }
        self.set_server_setting_and_announce(&request.key, value, principal.unique_id())
            .await?;
        let digest = Sha256::digest(value.as_bytes());
        Ok(ServerTextResult {
            key: request.key,
            content_hash: hex::encode(digest),
        })
    }
}

#[async_trait]
impl RoleBroadcastBackend for RoleIntegrationBridge {
    async fn broadcast_integration_alert(
        &self,
        principal: &IntegrationPrincipal,
        request: ServerBroadcast,
    ) -> Result<ServerBroadcastResult, QueryBackendError> {
        if !request.valid() {
            return Err(QueryBackendError::RoleInvalid);
        }
        let policy = self.acquire_integration_policy(principal).await?;
        let _meta = self.server.role_metadata_mu.lock().await;
        if !policy
            .evaluate(principal.user_id(), 0, &Capability::MANAGE_SERVER)
            .allowed
        {
            return Err(QueryBackendError::RoleForbidden);
        }
        let (ct, key_id) = self.seal_global_text(&request.text).await?;
        self.server
            .audit(
                principal.unique_id(),
                "server_broadcast",
                "",
                &format!("bytes={}", request.text.len()),
            )
            .await;
        self.server.broadcast_event(
            EVENT_ANNOUNCEMENT,
            &serde_json::json!({
                "text": ct,
                "enc": true,
                "key_id": key_id,
                "transient": true,
            }),
        );
        let digest = Sha256::digest(request.text.as_bytes());
        Ok(ServerBroadcastResult {
            content_hash: hex::encode(digest),
        })
    }
}

#[async_trait]
impl RoleIngressShieldBackend for RoleIntegrationBridge {
    async fn integration_ingress_shield(
        &self,
        principal: &IntegrationPrincipal,
    ) -> Result<IngressShieldStatus, QueryBackendError> {
        let policy = self.acquire_integration_policy(principal).await?;
        let _meta = self.server.role_metadata_mu.lock().await;
        if !policy
            .evaluate(principal.user_id(), 0, &Capability::MANAGE_SERVER)
            .allowed
        {
            return Err(QueryBackendError::RoleForbidden);
        }
        Ok(self
            .server
            .ingress_shield_status(system_time_to_go(SystemTime::now()))
            .to_wire())
    }

    async fn set_integration_ingress_shield(
        &self,
        principal: &IntegrationPrincipal,
        request: IngressShieldSet,
    ) -> Result<IngressShieldStatus, QueryBackendError> {
        if !request.valid() {
            return Err(QueryBackendError::RoleInvalid);
        }
        let policy = self.acquire_integration_policy(principal).await?;
        let _meta = self.server.role_metadata_mu.lock().await;
        if !policy
            .evaluate(principal.user_id(), 0, &Capability::MANAGE_SERVER)
            .allowed
        {
            return Err(QueryBackendError::RoleForbidden);
        }
        let override_mode = if request.override_mode == "auto" {
            SHIELD_OVERRIDE_NONE
        } else {
            request.override_mode.as_str()
        };
        let state = self
            .server
            .set_ingress_shield_override(principal.unique_id(), override_mode)
            .await
            .map_err(|_| QueryBackendError::RoleInvalid)?;
        Ok(state.to_wire())
    }
}

#[async_trait]
impl RoleMediaLimitsBackend for RoleIntegrationBridge {
    async fn with_integration_media_limits<'a>(
        &'a self,
        principal: &'a IntegrationPrincipal,
        deliver: DeliverFn<'a, MediaLimitsChanged>,
    ) -> Result<(), QueryBackendError> {
        let policy = self.acquire_integration_policy(principal).await?;
        let snap = {
            let _meta = self.server.role_metadata_mu.lock().await;
            if !policy
                .evaluate(principal.user_id(), 0, &Capability::MANAGE_SERVER)
                .allowed
            {
                return Err(QueryBackendError::RoleForbidden);
            }
            let Some(backend) = self.ext.media_limits_backend.as_ref() else {
                return Err(QueryBackendError::Unavailable(
                    "media limits backend unavailable".to_string(),
                ));
            };
            backend.snapshot()
        };
        Self::deliver_bounded(deliver, snap).await
    }

    async fn set_integration_media_limits(
        &self,
        principal: &IntegrationPrincipal,
        limits: MediaLimits,
    ) -> Result<MediaLimitsSaved, QueryBackendError> {
        if !limits.valid() {
            return Err(QueryBackendError::RoleInvalid);
        }
        let policy = self.acquire_integration_policy(principal).await?;
        let _meta = self.server.role_metadata_mu.lock().await;
        if !policy
            .evaluate(principal.user_id(), 0, &Capability::MANAGE_SERVER)
            .allowed
        {
            return Err(QueryBackendError::RoleForbidden);
        }
        let Some(backend) = self.ext.media_limits_backend.as_ref() else {
            return Err(QueryBackendError::Unavailable(
                "media limits backend unavailable".to_string(),
            ));
        };
        let saved = backend
            .save(principal.unique_id(), &limits)
            .await
            .map_err(map_authz_to_query)?;
        Ok(MediaLimitsSaved {
            revision: saved.revision,
            limits: saved.limits,
        })
    }
}

#[async_trait]
impl RoleCustomMetadataBackend for RoleIntegrationBridge {
    async fn with_integration_custom_metadata<'a>(
        &'a self,
        principal: &'a IntegrationPrincipal,
        mut query: CustomMetadataQuery,
        deliver: DeliverFn<'a, CustomMetadataPage>,
    ) -> Result<(), QueryBackendError> {
        if !query.valid() {
            return Err(QueryBackendError::RoleInvalid);
        }
        if query.limit == 0 {
            query.limit = 50;
        }
        let policy = self.acquire_integration_policy(principal).await?;
        let page = {
            let _meta = self.server.role_metadata_mu.lock().await;
            if !policy
                .evaluate(principal.user_id(), 0, &Capability::MANAGE_SERVER)
                .allowed
            {
                return Err(QueryBackendError::RoleForbidden);
            }
            let Some(store) = self.ext.custom_metadata_store.as_ref() else {
                return Err(QueryBackendError::Unavailable(
                    "custom metadata store unavailable".to_string(),
                ));
            };
            let mut rows = store
                .list_custom_page(&query.unique_id, &query.after_key, query.limit)
                .await
                .map_err(|e| QueryBackendError::Unavailable(e.to_string()))?;
            let mut page = CustomMetadataPage {
                unique_id: query.unique_id.clone(),
                entries: Vec::new(),
                next_after_key: String::new(),
            };
            if (rows.len() as i64) > query.limit {
                rows.truncate(query.limit as usize);
                if let Some(last) = rows.last() {
                    page.next_after_key = last.key.clone();
                }
            }
            for row in rows {
                let probe = CustomMetadataChange {
                    unique_id: query.unique_id.clone(),
                    key: row.key.clone(),
                    value: Some(row.value.clone()),
                    delete: false,
                };
                if !probe.valid() {
                    return Err(QueryBackendError::Unavailable(
                        "stored custom metadata row invalid".to_string(),
                    ));
                }
                page.entries.push(CustomMetadataEntry {
                    key: row.key,
                    value: row.value,
                });
            }
            page
        };
        Self::deliver_bounded(deliver, page).await
    }

    async fn change_integration_custom_metadata(
        &self,
        principal: &IntegrationPrincipal,
        change: CustomMetadataChange,
    ) -> Result<CustomMetadataResult, QueryBackendError> {
        if !change.valid() {
            return Err(QueryBackendError::RoleInvalid);
        }
        let policy = self.acquire_integration_policy(principal).await?;
        let _meta = self.server.role_metadata_mu.lock().await;
        if !policy
            .evaluate(principal.user_id(), 0, &Capability::MANAGE_SERVER)
            .allowed
        {
            return Err(QueryBackendError::RoleForbidden);
        }
        let Some(store) = self.ext.custom_metadata_store.as_ref() else {
            return Err(QueryBackendError::Unavailable(
                "custom metadata store unavailable".to_string(),
            ));
        };
        let (action, value_bytes) = if change.delete {
            store
                .custom_del(&change.unique_id, &change.key)
                .await
                .map_err(|e| QueryBackendError::Unavailable(e.to_string()))?;
            ("custom_metadata_delete", 0usize)
        } else {
            let val = change
                .value
                .as_deref()
                .ok_or(QueryBackendError::RoleInvalid)?;
            store
                .custom_set(&change.unique_id, &change.key, val)
                .await
                .map_err(|e| QueryBackendError::Unavailable(e.to_string()))?;
            ("custom_metadata_set", val.len())
        };
        let key_hash = hex::encode(Sha256::digest(change.key.as_bytes()));
        self.server
            .audit(
                principal.unique_id(),
                action,
                &change.unique_id,
                &format!("key_sha256={key_hash} value_bytes={value_bytes}"),
            )
            .await;
        Ok(CustomMetadataResult {
            unique_id: change.unique_id,
            key: change.key,
            deleted: change.delete,
        })
    }
}

#[async_trait]
impl RoleBotBackend for RoleIntegrationBridge {
    async fn bulk_delete_integration_messages(
        &self,
        principal: &IntegrationPrincipal,
        request: MessageBulkDelete,
    ) -> Result<MessageBulkDeleteResult, QueryBackendError> {
        if !request.valid() {
            return Err(QueryBackendError::RoleInvalid);
        }
        let policy = self.acquire_integration_policy(principal).await?;
        let _meta = self.server.role_metadata_mu.lock().await;
        if !policy
            .evaluate(
                principal.user_id(),
                request.channel_id,
                &Capability::VIEW_CHANNEL,
            )
            .allowed
        {
            return Err(QueryBackendError::RoleForbidden);
        }
        let Some(chat_store) = self.ext.bulk_chat_store.as_ref() else {
            return Err(QueryBackendError::Unavailable(
                "bulk chat delete store unavailable".to_string(),
            ));
        };
        let others_deleted = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let others_counter = Arc::clone(&others_deleted);
        let principal_uid = principal.unique_id().to_string();
        let can_manage_msgs = policy
            .evaluate(
                principal.user_id(),
                request.channel_id,
                &Capability::MANAGE_MESSAGES,
            )
            .allowed;
        let deleted = chat_store
            .bulk_delete_chat_messages(
                request.channel_id,
                &request.message_ids,
                Box::new(move |authors: &HashMap<i64, String>| {
                    let count = authors
                        .values()
                        .filter(|author| author.as_str() != principal_uid)
                        .count();
                    others_counter.store(count, std::sync::atomic::Ordering::SeqCst);
                    if count > 0 && !can_manage_msgs {
                        return Err(AuthzError::RoleForbidden);
                    }
                    Ok(())
                }),
            )
            .await
            .map_err(map_authz_to_query)?;

        let mut result = MessageBulkDeleteResult {
            deleted: Vec::new(),
            not_found: Vec::new(),
        };
        for &id in &request.message_ids {
            if deleted.contains(&id) {
                result.deleted.push(id);
            } else {
                result.not_found.push(id);
            }
        }
        if others_deleted.load(std::sync::atomic::Ordering::SeqCst) > 0
            && let Some(audit) = self.server.deps.audit.as_ref()
        {
            let ids: Vec<String> = result.deleted.iter().map(i64::to_string).collect();
            audit_with_detail(
                audit,
                principal.unique_id(),
                "message_bulk_delete",
                &request.channel_id.to_string(),
                &format!("count={} ids={}", result.deleted.len(), ids.join(",")),
                &[request.channel_id],
            )
            .await;
        }
        for &id in &result.deleted {
            if let Ok(payload) = event_envelope(
                EVENT_CHAT_DELETED,
                &serde_json::json!({
                    "message_id": id,
                    "channel_id": request.channel_id,
                    "deleted_by": principal.unique_id(),
                }),
            ) {
                self.server
                    .broadcast_channel_scoped(request.channel_id, &payload);
            }
        }
        Ok(result)
    }

    async fn get_integration_scopes(
        &self,
        principal: &IntegrationPrincipal,
        query: IntegrationScopesQuery,
    ) -> Result<IntegrationScopes, QueryBackendError> {
        if !query.valid() {
            return Err(QueryBackendError::RoleInvalid);
        }
        let policy = self.acquire_integration_policy(principal).await?;
        let _meta = self.server.role_metadata_mu.lock().await;
        if !policy
            .evaluate(principal.user_id(), 0, &Capability::MANAGE_SERVER)
            .allowed
        {
            return Err(QueryBackendError::RoleForbidden);
        }
        let Some(store) = self.ext.integration_scopes.as_ref() else {
            return Err(QueryBackendError::Unavailable(
                "integration scope store unavailable".to_string(),
            ));
        };
        let state = store
            .get_integration_scopes(&query.unique_id)
            .await
            .map_err(map_auth_to_query)?;
        Ok(scopes_to_wire(state))
    }

    async fn set_integration_scopes(
        &self,
        principal: &IntegrationPrincipal,
        request: IntegrationScopesSet,
    ) -> Result<IntegrationScopes, QueryBackendError> {
        if !request.valid() {
            return Err(QueryBackendError::RoleInvalid);
        }
        let scopes = if !request.full {
            let raw = request.scopes.as_deref().unwrap_or(&[]);
            normalize_integration_scopes(raw).map_err(|_| QueryBackendError::RoleInvalid)?
        } else {
            Vec::new()
        };
        let (own, scoped) = principal.scopes();
        validate_scope_ceiling(&own, scoped, request.full, &scopes)?;
        let Some(authority) = self.ext.authority.as_ref() else {
            return Err(QueryBackendError::Unavailable(
                "role authorization is not configured".to_string(),
            ));
        };
        let (evaluator, _excl) = authority
            .acquire_exclusive_policy()
            .await
            .map_err(map_authz_to_query)?;
        let _meta = self.server.role_metadata_mu.lock().await;
        let Some(auth) = self.ext.integration_auth.as_ref() else {
            return Err(QueryBackendError::Unavailable(
                "integration authenticator unavailable".to_string(),
            ));
        };
        auth.validate_integration(principal)
            .await
            .map_err(map_auth_to_query)?;
        if !evaluator
            .evaluate(principal.user_id(), 0, &Capability::MANAGE_SERVER)
            .allowed
        {
            return Err(QueryBackendError::RoleForbidden);
        }
        if request.unique_id != principal.unique_id() {
            let target_id = self.integration_device_target(&request.unique_id).await?;
            if !evaluator.can_manage_member(principal.user_id(), target_id) {
                return Err(QueryBackendError::RoleForbidden);
            }
        }
        let Some(store) = self.ext.integration_scopes.as_ref() else {
            return Err(QueryBackendError::Unavailable(
                "integration scope store unavailable".to_string(),
            ));
        };
        let state = store
            .set_integration_scopes(&request.unique_id, request.full, &scopes)
            .await
            .map_err(map_auth_to_query)?;
        let detail = if state.full {
            "full".to_string()
        } else {
            format!("scopes={}", state.scopes.join(","))
        };
        self.server
            .audit(
                principal.unique_id(),
                "integration_scopes",
                &state.unique_id,
                &detail,
            )
            .await;
        if !state.full {
            for c in self.server.all_clients() {
                if c.is_authed() && c.unique_id() == state.unique_id {
                    c.revoke_session();
                    c.close_connection();
                }
            }
        }
        Ok(scopes_to_wire(state))
    }
}

#[async_trait]
impl RoleEventBackend for RoleIntegrationBridge {
    async fn with_integration_event<'a>(
        &'a self,
        principal: &'a IntegrationPrincipal,
        event: BusEvent,
        deliver: DeliverFn<'a, IntegrationEvent>,
    ) -> Result<(), QueryBackendError> {
        if event.data.len() > MAX_INTEGRATION_EVENT_BYTES {
            return Err(QueryBackendError::RoleInvalid);
        }
        let policy = self.acquire_integration_policy(principal).await?;
        let projected = {
            let _meta = self.server.role_metadata_mu.lock().await;
            project_integration_event(
                &self.server,
                &policy,
                principal.user_id(),
                principal.unique_id(),
                &event,
            )
            .map_err(map_authz_to_query)?
        };
        if projected.snapshot.is_none()
            && projected.speaking.is_none()
            && projected.device.is_none()
        {
            return Ok(());
        }
        Self::deliver_bounded(deliver, projected).await
    }
}

impl QueryBackend for RoleIntegrationBridge {
    fn role_management(&self) -> Option<&dyn RoleManagementBackend> {
        Some(self)
    }
    fn role_inspection(&self) -> Option<&dyn RoleInspectionBackend> {
        Some(self)
    }
    fn role_channels(&self) -> Option<&dyn RoleChannelBackend> {
        Some(self)
    }
    fn role_voice(&self) -> Option<&dyn RoleVoiceModerationBackend> {
        Some(self)
    }
    fn role_member_move(&self) -> Option<&dyn RoleMemberMoveBackend> {
        Some(self)
    }
    fn role_member_disconnect(&self) -> Option<&dyn RoleMemberDisconnectBackend> {
        Some(self)
    }
    fn role_member_removal(&self) -> Option<&dyn RoleMemberRemovalBackend> {
        Some(self)
    }
    fn role_bans(&self) -> Option<&dyn RoleBanInspectionBackend> {
        Some(self)
    }
    fn role_devices(&self) -> Option<&dyn RoleDeviceBackend> {
        Some(self)
    }
    fn role_audit(&self) -> Option<&dyn RoleAuditBackend> {
        Some(self)
    }
    fn role_complaints(&self) -> Option<&dyn RoleComplaintBackend> {
        Some(self)
    }
    fn role_metadata(&self) -> Option<&dyn RoleMetadataBackend> {
        Some(self)
    }
    fn role_rules(&self) -> Option<&dyn RoleRulesBackend> {
        Some(self)
    }
    fn role_config(&self) -> Option<&dyn RoleConfigBackend> {
        Some(self)
    }
    fn role_filters(&self) -> Option<&dyn RoleFilterBackend> {
        Some(self)
    }
    fn role_text(&self) -> Option<&dyn RoleTextBackend> {
        Some(self)
    }
    fn role_broadcast(&self) -> Option<&dyn RoleBroadcastBackend> {
        Some(self)
    }
    fn role_ingress_shield(&self) -> Option<&dyn RoleIngressShieldBackend> {
        Some(self)
    }
    fn role_media_limits(&self) -> Option<&dyn RoleMediaLimitsBackend> {
        Some(self)
    }
    fn role_custom_metadata(&self) -> Option<&dyn RoleCustomMetadataBackend> {
        Some(self)
    }
    fn role_bots(&self) -> Option<&dyn RoleBotBackend> {
        Some(self)
    }
    fn role_events(&self) -> Option<&dyn RoleEventBackend> {
        Some(self)
    }
}

fn map_query_to_eventbus_err(err: QueryBackendError) -> RoleBackendError {
    match err {
        QueryBackendError::IntegrationDenied => RoleBackendError::IntegrationDenied,
        QueryBackendError::ResponseTooLarge => RoleBackendError::ResponseTooLarge,
        QueryBackendError::Canceled | QueryBackendError::DeadlineExceeded => {
            RoleBackendError::Cancelled
        }
        other => RoleBackendError::Other(other.to_string()),
    }
}

impl EventBusRoleBackend for RoleIntegrationBridge {
    fn role_integrations_enabled(&self) -> bool {
        RoleIntegrationBackend::role_integrations_enabled(self)
    }

    fn authenticate_integration<'a>(
        &'a self,
        unique_id: &'a str,
        password: &'a str,
        remote_ip: &'a str,
    ) -> EventBusFuture<'a, Result<IntegrationPrincipal, RoleBackendError>> {
        Box::pin(async move {
            RoleIntegrationBackend::authenticate_integration(self, unique_id, password, remote_ip)
                .await
                .map_err(map_query_to_eventbus_err)
        })
    }

    fn with_integration_snapshot<'a>(
        &'a self,
        principal: &'a IntegrationPrincipal,
        deliver: noxa_eventbus::role_ws::SnapshotDeliver<'a>,
    ) -> EventBusFuture<'a, Result<(), RoleBackendError>> {
        Box::pin(async move {
            let policy = self
                .acquire_integration_policy(principal)
                .await
                .map_err(map_query_to_eventbus_err)?;
            let snap = {
                let _meta = self.server.role_metadata_mu.lock().await;
                integration_snapshot(
                    &self.server,
                    &policy,
                    principal.user_id(),
                    principal.unique_id(),
                )
                .map_err(|e| map_query_to_eventbus_err(map_authz_to_query(e)))?
            };
            tokio::time::timeout(ROLE_POLICY_LEASE_TIMEOUT, deliver(&snap))
                .await
                .map_err(|_| RoleBackendError::Cancelled)?
        })
    }

    fn with_integration_event<'a>(
        &'a self,
        principal: &'a IntegrationPrincipal,
        event: &'a BusEvent,
        deliver: noxa_eventbus::role_ws::EventDeliver<'a>,
    ) -> EventBusFuture<'a, Result<(), RoleBackendError>> {
        Box::pin(async move {
            if event.data.len() > MAX_INTEGRATION_EVENT_BYTES {
                return Err(RoleBackendError::Other("invalid event payload".to_string()));
            }
            let policy = self
                .acquire_integration_policy(principal)
                .await
                .map_err(map_query_to_eventbus_err)?;
            let projected = {
                let _meta = self.server.role_metadata_mu.lock().await;
                project_integration_event(
                    &self.server,
                    &policy,
                    principal.user_id(),
                    principal.unique_id(),
                    event,
                )
                .map_err(|e| map_query_to_eventbus_err(map_authz_to_query(e)))?
            };
            if projected.snapshot.is_none()
                && projected.speaking.is_none()
                && projected.device.is_none()
            {
                return Ok(());
            }
            tokio::time::timeout(ROLE_POLICY_LEASE_TIMEOUT, deliver(&projected))
                .await
                .map_err(|_| RoleBackendError::Cancelled)?
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scope_ceiling_prevents_widening_or_clearing() {
        let own = vec!["server:read".to_string(), "audit:read".to_string()];
        // Unscoped caller may set full or any scope.
        assert!(validate_scope_ceiling(&[], false, true, &[]).is_ok());
        assert!(validate_scope_ceiling(&[], false, false, &own).is_ok());
        // Scoped caller may narrow or match own scopes.
        assert!(validate_scope_ceiling(&own, true, false, &["audit:read".to_string()]).is_ok());
        assert!(validate_scope_ceiling(&own, true, false, &[]).is_ok());
        // Scoped caller cannot clear ceiling (full=true) or widen beyond own scopes.
        assert_eq!(
            validate_scope_ceiling(&own, true, true, &[]),
            Err(QueryBackendError::RoleForbidden)
        );
        assert_eq!(
            validate_scope_ceiling(&own, true, false, &["roles:manage".to_string()]),
            Err(QueryBackendError::RoleForbidden)
        );
    }
}
