//! Role-aware integration backend traits shared by `noxa-query` and
//! `noxa-grpcserver` (port of `internal/query/deps.go` and `role_*.go`
//! interfaces).

use std::fmt;
use std::future::Future;
use std::pin::Pin;

use async_trait::async_trait;
use noxa_auth::IntegrationPrincipal;
use noxa_authorization::{MemberPage, MemberQuery, RoleChange};
use noxa_broadcast::{IntegrationEvent, TreeSnapshot};
use noxa_eventbus::Event;
use noxa_netproto::{
    AccessCheck, AccessCheckResult, AuditLog, AuditLogResponse, BanPage, BanQuery,
    ChatFilterResponse, ChatFilterSet, ClientInfoResponse, ComplaintClear, ComplaintClearResult,
    ComplaintPage, ComplaintQuery, CustomMetadataChange, CustomMetadataPage, CustomMetadataQuery,
    CustomMetadataResult, IngressShieldSet, IngressShieldStatus, IntegrationDeviceRequest,
    IntegrationDeviceResult, IntegrationScopes, IntegrationScopesQuery, IntegrationScopesSet,
    MEDIA_E2EE_REASON_CHANNEL_FULL, MediaLimits, MediaLimitsChanged, MediaLimitsSaved, MemberBan,
    MemberBanResult, MemberDisconnect, MemberDisconnectResult, MemberKick, MemberKickResult,
    MemberVoiceSet, MemberVoiceState, MessageBulkDelete, MessageBulkDeleteResult, MoveClient,
    RoleChangeResult, RoleChannelChange, RoleChannelQuery, RoleChannelResult, RoleChannelState,
    RoleState, RulesInspection, ServerBroadcast, ServerBroadcastResult, ServerConfig,
    ServerInfoResponse, ServerTextResult, ServerTextSet,
};

/// Boxed future returned by bounded-delivery callbacks.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Bounded-delivery callback invoked while the backend holds its current
/// admission/policy lease. The caller writes to the transport inside this
/// callback so policy revocations wait for in-flight reads to finish.
pub type DeliverFn<'a, T> =
    Box<dyn FnOnce(T) -> BoxFuture<'a, Result<(), BackendError>> + Send + 'a>;

/// Channel row used by `channellist`, `channelinfo`, and gRPC `ListChannels`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChannelInfo {
    pub channel_id: i64,
    pub parent_id: i64,
    pub name: String,
    pub topic: String,
    pub channel_type: i64, // 0=temporary, 1=semi-permanent, 2=permanent
    pub max_clients: i64,  // 0=unlimited
    pub client_count: i64,
    pub opus_bitrate: i64,
    pub opus_fec: bool,
    pub opus_dtx: bool,
    pub opus_stereo: bool,
    pub slow_mode_seconds: i64,
}

/// Domain error returned by [`QueryBackend`] implementations and mapped to
/// ServerQuery error IDs or gRPC status codes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BackendError {
    /// Credential or integration-access denial (`auth.ErrIntegrationDenied`).
    IntegrationDenied,
    /// Caller lacks required role capability (`authorization.ErrRoleForbidden`).
    RoleForbidden,
    /// Policy revision mismatch (`authorization.ErrRoleConflict`).
    RoleConflict,
    /// Malformed or invalid role/resource operation (`authorization.ErrRoleInvalid`).
    RoleInvalid,
    /// Target encrypted voice channel is full (`netproto.ErrMediaE2EEChannelFull`).
    MediaE2eeChannelFull,
    /// Response exceeds the 8 MiB integration delivery cap.
    ResponseTooLarge,
    /// Caller or transport cancelled the operation.
    Canceled,
    /// Bounded operation or delivery deadline elapsed.
    DeadlineExceeded,
    /// Internal/backend unavailability.
    Unavailable(String),
    /// Any other backend error.
    Other(String),
}

impl fmt::Display for BackendError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::IntegrationDenied => f.write_str("integration access denied"),
            Self::RoleForbidden => f.write_str("role operation forbidden"),
            Self::RoleConflict => f.write_str("role conflict"),
            Self::RoleInvalid => f.write_str("invalid role operation"),
            Self::MediaE2eeChannelFull => f.write_str(MEDIA_E2EE_REASON_CHANNEL_FULL),
            Self::ResponseTooLarge => f.write_str("integration response exceeds limit"),
            Self::Canceled => f.write_str("context canceled"),
            Self::DeadlineExceeded => f.write_str("context deadline exceeded"),
            Self::Unavailable(msg) | Self::Other(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for BackendError {}

impl From<noxa_auth::Error> for BackendError {
    fn from(err: noxa_auth::Error) -> Self {
        match err {
            noxa_auth::Error::IntegrationDenied => Self::IntegrationDenied,
            other => Self::Other(other.to_string()),
        }
    }
}

impl From<noxa_authorization::Error> for BackendError {
    fn from(err: noxa_authorization::Error) -> Self {
        match err {
            noxa_authorization::Error::RoleForbidden => Self::RoleForbidden,
            noxa_authorization::Error::RoleConflict => Self::RoleConflict,
            noxa_authorization::Error::RoleInvalid(_) => Self::RoleInvalid,
            other => Self::Other(other.to_string()),
        }
    }
}

/// Common roles-v1 authentication and protected snapshot contract shared by
/// every integration transport (`query.RoleIntegrationBackend`).
#[async_trait]
pub trait RoleIntegrationBackend: Send + Sync {
    fn role_integrations_enabled(&self) -> bool;

    async fn authenticate_integration(
        &self,
        identifier: &str,
        password: &str,
        remote_ip: &str,
    ) -> Result<IntegrationPrincipal, BackendError>;

    async fn with_integration_snapshot<'a>(
        &'a self,
        principal: &'a IntegrationPrincipal,
        deliver: DeliverFn<'a, TreeSnapshot>,
    ) -> Result<(), BackendError>;
}

#[async_trait]
pub trait RoleManagementBackend: Send + Sync {
    async fn with_integration_role_state<'a>(
        &'a self,
        principal: &'a IntegrationPrincipal,
        channel_id: i64,
        deliver: DeliverFn<'a, RoleState>,
    ) -> Result<(), BackendError>;

    async fn change_integration_roles(
        &self,
        principal: &IntegrationPrincipal,
        change: RoleChange,
    ) -> Result<RoleChangeResult, BackendError>;
}

#[async_trait]
pub trait RoleInspectionBackend: Send + Sync {
    async fn with_integration_role_members<'a>(
        &'a self,
        principal: &'a IntegrationPrincipal,
        query: MemberQuery,
        deliver: DeliverFn<'a, MemberPage>,
    ) -> Result<(), BackendError>;

    async fn with_integration_access_check<'a>(
        &'a self,
        principal: &'a IntegrationPrincipal,
        check: AccessCheck,
        deliver: DeliverFn<'a, AccessCheckResult>,
    ) -> Result<(), BackendError>;
}

#[async_trait]
pub trait RoleChannelBackend: Send + Sync {
    async fn with_integration_channel_state<'a>(
        &'a self,
        principal: &'a IntegrationPrincipal,
        query: RoleChannelQuery,
        deliver: DeliverFn<'a, RoleChannelState>,
    ) -> Result<(), BackendError>;

    async fn change_integration_channel(
        &self,
        principal: &IntegrationPrincipal,
        change: RoleChannelChange,
    ) -> Result<RoleChannelResult, BackendError>;
}

#[async_trait]
pub trait RoleVoiceModerationBackend: Send + Sync {
    async fn set_integration_member_voice(
        &self,
        principal: &IntegrationPrincipal,
        request: MemberVoiceSet,
    ) -> Result<MemberVoiceState, BackendError>;
}

#[async_trait]
pub trait RoleMemberMoveBackend: Send + Sync {
    async fn move_integration_member(
        &self,
        principal: &IntegrationPrincipal,
        request: MoveClient,
    ) -> Result<(), BackendError>;
}

#[async_trait]
pub trait RoleMemberDisconnectBackend: Send + Sync {
    async fn disconnect_integration_member(
        &self,
        principal: &IntegrationPrincipal,
        request: MemberDisconnect,
    ) -> Result<MemberDisconnectResult, BackendError>;
}

#[async_trait]
pub trait RoleMemberRemovalBackend: Send + Sync {
    async fn kick_integration_member(
        &self,
        principal: &IntegrationPrincipal,
        request: MemberKick,
    ) -> Result<MemberKickResult, BackendError>;

    async fn ban_integration_member(
        &self,
        principal: &IntegrationPrincipal,
        request: MemberBan,
    ) -> Result<MemberBanResult, BackendError>;
}

#[async_trait]
pub trait RoleBanInspectionBackend: Send + Sync {
    async fn with_integration_bans<'a>(
        &'a self,
        principal: &'a IntegrationPrincipal,
        query: BanQuery,
        deliver: DeliverFn<'a, BanPage>,
    ) -> Result<(), BackendError>;
}

#[async_trait]
pub trait RoleDeviceBackend: Send + Sync {
    async fn with_integration_devices<'a>(
        &'a self,
        principal: &'a IntegrationPrincipal,
        request: IntegrationDeviceRequest,
        deliver: DeliverFn<'a, IntegrationDeviceResult>,
    ) -> Result<(), BackendError>;
}

#[async_trait]
pub trait RoleAuditBackend: Send + Sync {
    async fn with_integration_audit<'a>(
        &'a self,
        principal: &'a IntegrationPrincipal,
        query: AuditLog,
        deliver: DeliverFn<'a, AuditLogResponse>,
    ) -> Result<(), BackendError>;
}

#[async_trait]
pub trait RoleComplaintBackend: Send + Sync {
    async fn with_integration_complaints<'a>(
        &'a self,
        principal: &'a IntegrationPrincipal,
        query: ComplaintQuery,
        deliver: DeliverFn<'a, ComplaintPage>,
    ) -> Result<(), BackendError>;

    async fn clear_integration_complaints(
        &self,
        principal: &IntegrationPrincipal,
        request: ComplaintClear,
    ) -> Result<ComplaintClearResult, BackendError>;
}

#[async_trait]
pub trait RoleMetadataBackend: Send + Sync {
    async fn with_integration_server_info<'a>(
        &'a self,
        principal: &'a IntegrationPrincipal,
        deliver: DeliverFn<'a, ServerInfoResponse>,
    ) -> Result<(), BackendError>;

    async fn with_integration_client_info<'a>(
        &'a self,
        principal: &'a IntegrationPrincipal,
        client_id: &'a str,
        deliver: DeliverFn<'a, ClientInfoResponse>,
    ) -> Result<(), BackendError>;

    async fn with_integration_server_config<'a>(
        &'a self,
        principal: &'a IntegrationPrincipal,
        deliver: DeliverFn<'a, ServerConfig>,
    ) -> Result<(), BackendError>;
}

#[async_trait]
pub trait RoleRulesBackend: Send + Sync {
    async fn with_integration_rules<'a>(
        &'a self,
        principal: &'a IntegrationPrincipal,
        deliver: DeliverFn<'a, RulesInspection>,
    ) -> Result<(), BackendError>;
}

#[async_trait]
pub trait RoleConfigBackend: Send + Sync {
    async fn set_integration_server_config(
        &self,
        principal: &IntegrationPrincipal,
        config: ServerConfig,
    ) -> Result<ServerConfig, BackendError>;
}

#[async_trait]
pub trait RoleFilterBackend: Send + Sync {
    async fn with_integration_chat_filters<'a>(
        &'a self,
        principal: &'a IntegrationPrincipal,
        deliver: DeliverFn<'a, ChatFilterResponse>,
    ) -> Result<(), BackendError>;

    async fn set_integration_chat_filters(
        &self,
        principal: &IntegrationPrincipal,
        patch: ChatFilterSet,
    ) -> Result<ChatFilterResponse, BackendError>;
}

#[async_trait]
pub trait RoleTextBackend: Send + Sync {
    async fn set_integration_server_text(
        &self,
        principal: &IntegrationPrincipal,
        request: ServerTextSet,
    ) -> Result<ServerTextResult, BackendError>;
}

#[async_trait]
pub trait RoleBroadcastBackend: Send + Sync {
    async fn broadcast_integration_alert(
        &self,
        principal: &IntegrationPrincipal,
        request: ServerBroadcast,
    ) -> Result<ServerBroadcastResult, BackendError>;
}

#[async_trait]
pub trait RoleIngressShieldBackend: Send + Sync {
    async fn integration_ingress_shield(
        &self,
        principal: &IntegrationPrincipal,
    ) -> Result<IngressShieldStatus, BackendError>;

    async fn set_integration_ingress_shield(
        &self,
        principal: &IntegrationPrincipal,
        request: IngressShieldSet,
    ) -> Result<IngressShieldStatus, BackendError>;
}

#[async_trait]
pub trait RoleMediaLimitsBackend: Send + Sync {
    async fn with_integration_media_limits<'a>(
        &'a self,
        principal: &'a IntegrationPrincipal,
        deliver: DeliverFn<'a, MediaLimitsChanged>,
    ) -> Result<(), BackendError>;

    async fn set_integration_media_limits(
        &self,
        principal: &IntegrationPrincipal,
        limits: MediaLimits,
    ) -> Result<MediaLimitsSaved, BackendError>;
}

#[async_trait]
pub trait RoleCustomMetadataBackend: Send + Sync {
    async fn with_integration_custom_metadata<'a>(
        &'a self,
        principal: &'a IntegrationPrincipal,
        query: CustomMetadataQuery,
        deliver: DeliverFn<'a, CustomMetadataPage>,
    ) -> Result<(), BackendError>;

    async fn change_integration_custom_metadata(
        &self,
        principal: &IntegrationPrincipal,
        change: CustomMetadataChange,
    ) -> Result<CustomMetadataResult, BackendError>;
}

#[async_trait]
pub trait RoleBotBackend: Send + Sync {
    async fn bulk_delete_integration_messages(
        &self,
        principal: &IntegrationPrincipal,
        request: MessageBulkDelete,
    ) -> Result<MessageBulkDeleteResult, BackendError>;

    async fn get_integration_scopes(
        &self,
        principal: &IntegrationPrincipal,
        query: IntegrationScopesQuery,
    ) -> Result<IntegrationScopes, BackendError>;

    async fn set_integration_scopes(
        &self,
        principal: &IntegrationPrincipal,
        request: IntegrationScopesSet,
    ) -> Result<IntegrationScopes, BackendError>;
}

#[async_trait]
pub trait RoleEventBackend: Send + Sync {
    async fn with_integration_event<'a>(
        &'a self,
        principal: &'a IntegrationPrincipal,
        event: Event,
        deliver: DeliverFn<'a, IntegrationEvent>,
    ) -> Result<(), BackendError>;
}

/// Root backend trait implemented by the server runtime (and test doubles).
/// Sub-capabilities default to `None`, mirroring Go's optional interface
/// assertions (`backend.(RoleXxxBackend)`).
pub trait QueryBackend: RoleIntegrationBackend {
    fn role_management(&self) -> Option<&dyn RoleManagementBackend> {
        None
    }
    fn role_inspection(&self) -> Option<&dyn RoleInspectionBackend> {
        None
    }
    fn role_channels(&self) -> Option<&dyn RoleChannelBackend> {
        None
    }
    fn role_voice(&self) -> Option<&dyn RoleVoiceModerationBackend> {
        None
    }
    fn role_member_move(&self) -> Option<&dyn RoleMemberMoveBackend> {
        None
    }
    fn role_member_disconnect(&self) -> Option<&dyn RoleMemberDisconnectBackend> {
        None
    }
    fn role_member_removal(&self) -> Option<&dyn RoleMemberRemovalBackend> {
        None
    }
    fn role_bans(&self) -> Option<&dyn RoleBanInspectionBackend> {
        None
    }
    fn role_devices(&self) -> Option<&dyn RoleDeviceBackend> {
        None
    }
    fn role_audit(&self) -> Option<&dyn RoleAuditBackend> {
        None
    }
    fn role_complaints(&self) -> Option<&dyn RoleComplaintBackend> {
        None
    }
    fn role_metadata(&self) -> Option<&dyn RoleMetadataBackend> {
        None
    }
    fn role_rules(&self) -> Option<&dyn RoleRulesBackend> {
        None
    }
    fn role_config(&self) -> Option<&dyn RoleConfigBackend> {
        None
    }
    fn role_filters(&self) -> Option<&dyn RoleFilterBackend> {
        None
    }
    fn role_text(&self) -> Option<&dyn RoleTextBackend> {
        None
    }
    fn role_broadcast(&self) -> Option<&dyn RoleBroadcastBackend> {
        None
    }
    fn role_ingress_shield(&self) -> Option<&dyn RoleIngressShieldBackend> {
        None
    }
    fn role_media_limits(&self) -> Option<&dyn RoleMediaLimitsBackend> {
        None
    }
    fn role_custom_metadata(&self) -> Option<&dyn RoleCustomMetadataBackend> {
        None
    }
    fn role_bots(&self) -> Option<&dyn RoleBotBackend> {
        None
    }
    fn role_events(&self) -> Option<&dyn RoleEventBackend> {
        None
    }
}
