//! Role-scoped integration backend bridging `noxa-server`'s
//! [`RoleIntegrationBridge`] to `noxa-query`, `noxa-grpcserver`, and
//! `noxa-eventbus` (port of `cmd/server/query_roles.go`).
//!
//! Exposes ONLY `roles-v1` integration traits — zero legacy admin methods.

use std::sync::Arc;

use async_trait::async_trait;
use noxa_auth::IntegrationPrincipal;
use noxa_authorization::{MemberPage, MemberQuery, RoleChange};
use noxa_broadcast::{IntegrationEvent, TreeSnapshot};
use noxa_eventbus::{
    BoxFuture as EventBusFuture, Event, RoleBackend as EventBusRoleBackend, RoleBackendError,
};
use noxa_netproto::{
    AccessCheck, AccessCheckResult, AuditLog, AuditLogResponse, BanPage, BanQuery,
    ChatFilterResponse, ChatFilterSet, ClientInfoResponse, ComplaintClear, ComplaintClearResult,
    ComplaintPage, ComplaintQuery, CustomMetadataChange, CustomMetadataPage, CustomMetadataQuery,
    CustomMetadataResult, IngressShieldSet, IngressShieldStatus, IntegrationDeviceRequest,
    IntegrationDeviceResult, IntegrationScopes, IntegrationScopesQuery, IntegrationScopesSet,
    MediaLimits, MediaLimitsChanged, MediaLimitsSaved, MemberBan, MemberBanResult,
    MemberDisconnect, MemberDisconnectResult, MemberKick, MemberKickResult, MemberVoiceSet,
    MemberVoiceState, MessageBulkDelete, MessageBulkDeleteResult, MoveClient, RoleChangeResult,
    RoleChannelChange, RoleChannelQuery, RoleChannelResult, RoleChannelState, RoleState,
    RulesInspection, ServerBroadcast, ServerBroadcastResult, ServerConfig, ServerInfoResponse,
    ServerTextResult, ServerTextSet,
};
use noxa_query::{
    BackendError, DeliverFn, QueryBackend as QueryBackendTrait, RoleAuditBackend,
    RoleBanInspectionBackend, RoleBotBackend, RoleBroadcastBackend, RoleChannelBackend,
    RoleComplaintBackend, RoleConfigBackend, RoleCustomMetadataBackend, RoleDeviceBackend,
    RoleEventBackend, RoleFilterBackend, RoleIngressShieldBackend, RoleInspectionBackend,
    RoleIntegrationBackend, RoleManagementBackend, RoleMediaLimitsBackend,
    RoleMemberDisconnectBackend, RoleMemberMoveBackend, RoleMemberRemovalBackend,
    RoleMetadataBackend, RoleRulesBackend, RoleTextBackend, RoleVoiceModerationBackend,
};
use noxa_server::RoleIntegrationBridge;

/// Server-level integration backend delegating every `roles-v1` operation to
/// `noxa-server`'s [`RoleIntegrationBridge`].
#[derive(Clone)]
pub struct QueryBackend {
    bridge: Arc<RoleIntegrationBridge>,
}

impl QueryBackend {
    #[must_use]
    pub fn new(bridge: Arc<RoleIntegrationBridge>) -> Self {
        Self { bridge }
    }

    #[must_use]
    pub fn bridge(&self) -> &Arc<RoleIntegrationBridge> {
        &self.bridge
    }
}

/// Runs a write in its own task. The Query and gRPC servers drop the call on a
/// timeout or a forced stop; a write dropped between its commit and its effect
/// on the live server would leave access closed or a banned member connected.
async fn run_to_end<T: Send + 'static>(
    write: impl Future<Output = Result<T, BackendError>> + Send + 'static,
) -> Result<T, BackendError> {
    tokio::spawn(write)
        .await
        .unwrap_or_else(|err| Err(BackendError::Other(err.to_string())))
}

#[async_trait]
impl RoleIntegrationBackend for QueryBackend {
    fn role_integrations_enabled(&self) -> bool {
        RoleIntegrationBackend::role_integrations_enabled(self.bridge.as_ref())
    }

    async fn authenticate_integration(
        &self,
        identifier: &str,
        password: &str,
        remote_ip: &str,
    ) -> Result<IntegrationPrincipal, BackendError> {
        RoleIntegrationBackend::authenticate_integration(
            self.bridge.as_ref(),
            identifier,
            password,
            remote_ip,
        )
        .await
    }

    async fn with_integration_snapshot<'a>(
        &'a self,
        principal: &'a IntegrationPrincipal,
        deliver: DeliverFn<'a, TreeSnapshot>,
    ) -> Result<(), BackendError> {
        RoleIntegrationBackend::with_integration_snapshot(self.bridge.as_ref(), principal, deliver)
            .await
    }
}

#[async_trait]
impl RoleManagementBackend for QueryBackend {
    async fn with_integration_role_state<'a>(
        &'a self,
        principal: &'a IntegrationPrincipal,
        channel_id: i64,
        deliver: DeliverFn<'a, RoleState>,
    ) -> Result<(), BackendError> {
        RoleManagementBackend::with_integration_role_state(
            self.bridge.as_ref(),
            principal,
            channel_id,
            deliver,
        )
        .await
    }

    async fn change_integration_roles(
        &self,
        principal: &IntegrationPrincipal,
        change: RoleChange,
    ) -> Result<RoleChangeResult, BackendError> {
        let (bridge, principal) = (Arc::clone(&self.bridge), principal.clone());
        run_to_end(async move {
            RoleManagementBackend::change_integration_roles(bridge.as_ref(), &principal, change)
                .await
        })
        .await
    }
}

#[async_trait]
impl RoleInspectionBackend for QueryBackend {
    async fn with_integration_role_members<'a>(
        &'a self,
        principal: &'a IntegrationPrincipal,
        query: MemberQuery,
        deliver: DeliverFn<'a, MemberPage>,
    ) -> Result<(), BackendError> {
        RoleInspectionBackend::with_integration_role_members(
            self.bridge.as_ref(),
            principal,
            query,
            deliver,
        )
        .await
    }

    async fn with_integration_access_check<'a>(
        &'a self,
        principal: &'a IntegrationPrincipal,
        check: AccessCheck,
        deliver: DeliverFn<'a, AccessCheckResult>,
    ) -> Result<(), BackendError> {
        RoleInspectionBackend::with_integration_access_check(
            self.bridge.as_ref(),
            principal,
            check,
            deliver,
        )
        .await
    }
}

#[async_trait]
impl RoleChannelBackend for QueryBackend {
    async fn with_integration_channel_state<'a>(
        &'a self,
        principal: &'a IntegrationPrincipal,
        query: RoleChannelQuery,
        deliver: DeliverFn<'a, RoleChannelState>,
    ) -> Result<(), BackendError> {
        RoleChannelBackend::with_integration_channel_state(
            self.bridge.as_ref(),
            principal,
            query,
            deliver,
        )
        .await
    }

    async fn change_integration_channel(
        &self,
        principal: &IntegrationPrincipal,
        change: RoleChannelChange,
    ) -> Result<RoleChannelResult, BackendError> {
        let (bridge, principal) = (Arc::clone(&self.bridge), principal.clone());
        run_to_end(async move {
            RoleChannelBackend::change_integration_channel(bridge.as_ref(), &principal, change)
                .await
        })
        .await
    }
}

#[async_trait]
impl RoleVoiceModerationBackend for QueryBackend {
    async fn set_integration_member_voice(
        &self,
        principal: &IntegrationPrincipal,
        request: MemberVoiceSet,
    ) -> Result<MemberVoiceState, BackendError> {
        let (bridge, principal) = (Arc::clone(&self.bridge), principal.clone());
        run_to_end(async move {
            RoleVoiceModerationBackend::set_integration_member_voice(
                bridge.as_ref(),
                &principal,
                request,
            )
            .await
        })
        .await
    }
}

#[async_trait]
impl RoleMemberMoveBackend for QueryBackend {
    async fn move_integration_member(
        &self,
        principal: &IntegrationPrincipal,
        request: MoveClient,
    ) -> Result<(), BackendError> {
        let (bridge, principal) = (Arc::clone(&self.bridge), principal.clone());
        run_to_end(async move {
            RoleMemberMoveBackend::move_integration_member(bridge.as_ref(), &principal, request)
                .await
        })
        .await
    }
}

#[async_trait]
impl RoleMemberDisconnectBackend for QueryBackend {
    async fn disconnect_integration_member(
        &self,
        principal: &IntegrationPrincipal,
        request: MemberDisconnect,
    ) -> Result<MemberDisconnectResult, BackendError> {
        let (bridge, principal) = (Arc::clone(&self.bridge), principal.clone());
        run_to_end(async move {
            RoleMemberDisconnectBackend::disconnect_integration_member(
                bridge.as_ref(),
                &principal,
                request,
            )
            .await
        })
        .await
    }
}

#[async_trait]
impl RoleMemberRemovalBackend for QueryBackend {
    async fn kick_integration_member(
        &self,
        principal: &IntegrationPrincipal,
        request: MemberKick,
    ) -> Result<MemberKickResult, BackendError> {
        let (bridge, principal) = (Arc::clone(&self.bridge), principal.clone());
        run_to_end(async move {
            RoleMemberRemovalBackend::kick_integration_member(bridge.as_ref(), &principal, request)
                .await
        })
        .await
    }

    async fn ban_integration_member(
        &self,
        principal: &IntegrationPrincipal,
        request: MemberBan,
    ) -> Result<MemberBanResult, BackendError> {
        let (bridge, principal) = (Arc::clone(&self.bridge), principal.clone());
        run_to_end(async move {
            RoleMemberRemovalBackend::ban_integration_member(bridge.as_ref(), &principal, request)
                .await
        })
        .await
    }
}

#[async_trait]
impl RoleBanInspectionBackend for QueryBackend {
    async fn with_integration_bans<'a>(
        &'a self,
        principal: &'a IntegrationPrincipal,
        query: BanQuery,
        deliver: DeliverFn<'a, BanPage>,
    ) -> Result<(), BackendError> {
        RoleBanInspectionBackend::with_integration_bans(
            self.bridge.as_ref(),
            principal,
            query,
            deliver,
        )
        .await
    }
}

#[async_trait]
impl RoleDeviceBackend for QueryBackend {
    async fn with_integration_devices<'a>(
        &'a self,
        principal: &'a IntegrationPrincipal,
        request: IntegrationDeviceRequest,
        deliver: DeliverFn<'a, IntegrationDeviceResult>,
    ) -> Result<(), BackendError> {
        RoleDeviceBackend::with_integration_devices(
            self.bridge.as_ref(),
            principal,
            request,
            deliver,
        )
        .await
    }
}

#[async_trait]
impl RoleAuditBackend for QueryBackend {
    async fn with_integration_audit<'a>(
        &'a self,
        principal: &'a IntegrationPrincipal,
        query: AuditLog,
        deliver: DeliverFn<'a, AuditLogResponse>,
    ) -> Result<(), BackendError> {
        RoleAuditBackend::with_integration_audit(self.bridge.as_ref(), principal, query, deliver)
            .await
    }
}

#[async_trait]
impl RoleComplaintBackend for QueryBackend {
    async fn with_integration_complaints<'a>(
        &'a self,
        principal: &'a IntegrationPrincipal,
        query: ComplaintQuery,
        deliver: DeliverFn<'a, ComplaintPage>,
    ) -> Result<(), BackendError> {
        RoleComplaintBackend::with_integration_complaints(
            self.bridge.as_ref(),
            principal,
            query,
            deliver,
        )
        .await
    }

    async fn clear_integration_complaints(
        &self,
        principal: &IntegrationPrincipal,
        request: ComplaintClear,
    ) -> Result<ComplaintClearResult, BackendError> {
        let (bridge, principal) = (Arc::clone(&self.bridge), principal.clone());
        run_to_end(async move {
            RoleComplaintBackend::clear_integration_complaints(bridge.as_ref(), &principal, request)
                .await
        })
        .await
    }
}

#[async_trait]
impl RoleMetadataBackend for QueryBackend {
    async fn with_integration_server_info<'a>(
        &'a self,
        principal: &'a IntegrationPrincipal,
        deliver: DeliverFn<'a, ServerInfoResponse>,
    ) -> Result<(), BackendError> {
        RoleMetadataBackend::with_integration_server_info(self.bridge.as_ref(), principal, deliver)
            .await
    }

    async fn with_integration_client_info<'a>(
        &'a self,
        principal: &'a IntegrationPrincipal,
        client_id: &'a str,
        deliver: DeliverFn<'a, ClientInfoResponse>,
    ) -> Result<(), BackendError> {
        RoleMetadataBackend::with_integration_client_info(
            self.bridge.as_ref(),
            principal,
            client_id,
            deliver,
        )
        .await
    }

    async fn with_integration_server_config<'a>(
        &'a self,
        principal: &'a IntegrationPrincipal,
        deliver: DeliverFn<'a, ServerConfig>,
    ) -> Result<(), BackendError> {
        RoleMetadataBackend::with_integration_server_config(
            self.bridge.as_ref(),
            principal,
            deliver,
        )
        .await
    }
}

#[async_trait]
impl RoleRulesBackend for QueryBackend {
    async fn with_integration_rules<'a>(
        &'a self,
        principal: &'a IntegrationPrincipal,
        deliver: DeliverFn<'a, RulesInspection>,
    ) -> Result<(), BackendError> {
        RoleRulesBackend::with_integration_rules(self.bridge.as_ref(), principal, deliver).await
    }
}

#[async_trait]
impl RoleConfigBackend for QueryBackend {
    async fn set_integration_server_config(
        &self,
        principal: &IntegrationPrincipal,
        config: ServerConfig,
    ) -> Result<ServerConfig, BackendError> {
        let (bridge, principal) = (Arc::clone(&self.bridge), principal.clone());
        run_to_end(async move {
            RoleConfigBackend::set_integration_server_config(bridge.as_ref(), &principal, config)
                .await
        })
        .await
    }
}

#[async_trait]
impl RoleFilterBackend for QueryBackend {
    async fn with_integration_chat_filters<'a>(
        &'a self,
        principal: &'a IntegrationPrincipal,
        deliver: DeliverFn<'a, ChatFilterResponse>,
    ) -> Result<(), BackendError> {
        RoleFilterBackend::with_integration_chat_filters(self.bridge.as_ref(), principal, deliver)
            .await
    }

    async fn set_integration_chat_filters(
        &self,
        principal: &IntegrationPrincipal,
        patch: ChatFilterSet,
    ) -> Result<ChatFilterResponse, BackendError> {
        let (bridge, principal) = (Arc::clone(&self.bridge), principal.clone());
        run_to_end(async move {
            RoleFilterBackend::set_integration_chat_filters(bridge.as_ref(), &principal, patch)
                .await
        })
        .await
    }
}

#[async_trait]
impl RoleTextBackend for QueryBackend {
    async fn set_integration_server_text(
        &self,
        principal: &IntegrationPrincipal,
        request: ServerTextSet,
    ) -> Result<ServerTextResult, BackendError> {
        let (bridge, principal) = (Arc::clone(&self.bridge), principal.clone());
        run_to_end(async move {
            RoleTextBackend::set_integration_server_text(bridge.as_ref(), &principal, request).await
        })
        .await
    }
}

#[async_trait]
impl RoleBroadcastBackend for QueryBackend {
    async fn broadcast_integration_alert(
        &self,
        principal: &IntegrationPrincipal,
        request: ServerBroadcast,
    ) -> Result<ServerBroadcastResult, BackendError> {
        let (bridge, principal) = (Arc::clone(&self.bridge), principal.clone());
        run_to_end(async move {
            RoleBroadcastBackend::broadcast_integration_alert(bridge.as_ref(), &principal, request)
                .await
        })
        .await
    }
}

#[async_trait]
impl RoleIngressShieldBackend for QueryBackend {
    async fn integration_ingress_shield(
        &self,
        principal: &IntegrationPrincipal,
    ) -> Result<IngressShieldStatus, BackendError> {
        RoleIngressShieldBackend::integration_ingress_shield(self.bridge.as_ref(), principal).await
    }

    async fn set_integration_ingress_shield(
        &self,
        principal: &IntegrationPrincipal,
        request: IngressShieldSet,
    ) -> Result<IngressShieldStatus, BackendError> {
        let (bridge, principal) = (Arc::clone(&self.bridge), principal.clone());
        run_to_end(async move {
            RoleIngressShieldBackend::set_integration_ingress_shield(
                bridge.as_ref(),
                &principal,
                request,
            )
            .await
        })
        .await
    }
}

#[async_trait]
impl RoleMediaLimitsBackend for QueryBackend {
    async fn with_integration_media_limits<'a>(
        &'a self,
        principal: &'a IntegrationPrincipal,
        deliver: DeliverFn<'a, MediaLimitsChanged>,
    ) -> Result<(), BackendError> {
        RoleMediaLimitsBackend::with_integration_media_limits(
            self.bridge.as_ref(),
            principal,
            deliver,
        )
        .await
    }

    async fn set_integration_media_limits(
        &self,
        principal: &IntegrationPrincipal,
        limits: MediaLimits,
    ) -> Result<MediaLimitsSaved, BackendError> {
        let (bridge, principal) = (Arc::clone(&self.bridge), principal.clone());
        run_to_end(async move {
            RoleMediaLimitsBackend::set_integration_media_limits(
                bridge.as_ref(),
                &principal,
                limits,
            )
            .await
        })
        .await
    }
}

#[async_trait]
impl RoleCustomMetadataBackend for QueryBackend {
    async fn with_integration_custom_metadata<'a>(
        &'a self,
        principal: &'a IntegrationPrincipal,
        query: CustomMetadataQuery,
        deliver: DeliverFn<'a, CustomMetadataPage>,
    ) -> Result<(), BackendError> {
        RoleCustomMetadataBackend::with_integration_custom_metadata(
            self.bridge.as_ref(),
            principal,
            query,
            deliver,
        )
        .await
    }

    async fn change_integration_custom_metadata(
        &self,
        principal: &IntegrationPrincipal,
        change: CustomMetadataChange,
    ) -> Result<CustomMetadataResult, BackendError> {
        let (bridge, principal) = (Arc::clone(&self.bridge), principal.clone());
        run_to_end(async move {
            RoleCustomMetadataBackend::change_integration_custom_metadata(
                bridge.as_ref(),
                &principal,
                change,
            )
            .await
        })
        .await
    }
}

#[async_trait]
impl RoleBotBackend for QueryBackend {
    async fn bulk_delete_integration_messages(
        &self,
        principal: &IntegrationPrincipal,
        request: MessageBulkDelete,
    ) -> Result<MessageBulkDeleteResult, BackendError> {
        let (bridge, principal) = (Arc::clone(&self.bridge), principal.clone());
        run_to_end(async move {
            RoleBotBackend::bulk_delete_integration_messages(bridge.as_ref(), &principal, request)
                .await
        })
        .await
    }

    async fn get_integration_scopes(
        &self,
        principal: &IntegrationPrincipal,
        query: IntegrationScopesQuery,
    ) -> Result<IntegrationScopes, BackendError> {
        RoleBotBackend::get_integration_scopes(self.bridge.as_ref(), principal, query).await
    }

    async fn set_integration_scopes(
        &self,
        principal: &IntegrationPrincipal,
        request: IntegrationScopesSet,
    ) -> Result<IntegrationScopes, BackendError> {
        let (bridge, principal) = (Arc::clone(&self.bridge), principal.clone());
        run_to_end(async move {
            RoleBotBackend::set_integration_scopes(bridge.as_ref(), &principal, request).await
        })
        .await
    }
}

#[async_trait]
impl RoleEventBackend for QueryBackend {
    async fn with_integration_event<'a>(
        &'a self,
        principal: &'a IntegrationPrincipal,
        event: Event,
        deliver: DeliverFn<'a, IntegrationEvent>,
    ) -> Result<(), BackendError> {
        RoleEventBackend::with_integration_event(self.bridge.as_ref(), principal, event, deliver)
            .await
    }
}

impl QueryBackendTrait for QueryBackend {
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

impl EventBusRoleBackend for QueryBackend {
    fn role_integrations_enabled(&self) -> bool {
        EventBusRoleBackend::role_integrations_enabled(self.bridge.as_ref())
    }

    fn authenticate_integration<'a>(
        &'a self,
        unique_id: &'a str,
        password: &'a str,
        remote_ip: &'a str,
    ) -> EventBusFuture<'a, Result<IntegrationPrincipal, RoleBackendError>> {
        EventBusRoleBackend::authenticate_integration(
            self.bridge.as_ref(),
            unique_id,
            password,
            remote_ip,
        )
    }

    fn with_integration_snapshot<'a>(
        &'a self,
        principal: &'a IntegrationPrincipal,
        deliver: noxa_eventbus::role_ws::SnapshotDeliver<'a>,
    ) -> EventBusFuture<'a, Result<(), RoleBackendError>> {
        EventBusRoleBackend::with_integration_snapshot(self.bridge.as_ref(), principal, deliver)
    }

    fn with_integration_event<'a>(
        &'a self,
        principal: &'a IntegrationPrincipal,
        event: &'a Event,
        deliver: noxa_eventbus::role_ws::EventDeliver<'a>,
    ) -> EventBusFuture<'a, Result<(), RoleBackendError>> {
        EventBusRoleBackend::with_integration_event(self.bridge.as_ref(), principal, event, deliver)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test]
    async fn a_dropped_call_does_not_stop_its_write() {
        let (done, finished) = tokio::sync::oneshot::channel();
        let write = run_to_end(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            let _ = done.send(());
            Ok(())
        });
        assert!(
            tokio::time::timeout(Duration::from_millis(10), write)
                .await
                .is_err()
        );
        tokio::time::timeout(Duration::from_secs(5), finished)
            .await
            .expect("the write must go on")
            .expect("the write must finish");
    }
}
