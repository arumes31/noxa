use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use bytes::BytesMut;
use noxa_auth::{
    INTEGRATION_SCOPES, IntegrationPrincipal, SCOPE_EVENTS_READ, SCOPE_SERVER_READ,
    account_password_scope, login_failure_scope,
};
use noxa_authorization::{
    Capability, MemberIdentity, MemberPage, MemberQuery, Reason, Role, RoleChange, RoleDecision,
    RolePolicy,
};
use noxa_broadcast::{ChannelNode, ClientInfo, IntegrationEvent, TreeSnapshot};
use noxa_eventbus::Bus;
use noxa_grpcserver::proto::*;
use noxa_grpcserver::{
    Code, GRPC_FRAME_HEADER_LEN, LoginLimiter, MAX_BASIC_AUTHORIZATION_BYTES,
    MAX_RECEIVE_MESSAGE_BYTES, METHOD_SCOPES, MODEL_HEADER, Server, ServerOptions, ShutdownError,
    call_grpc_unary, channel_change_from_proto, channel_list_response, encode_grpc_frame,
    method_allowed_by_scope, method_scope, parse_basic, parse_grpc_timeout,
    parse_status_from_headers, percent_decode_grpc_message, percent_encode_grpc_message,
    role_change_from_proto, role_event_types, role_state_to_proto, role_status, subtree,
    unique_channels, validate_loopback_addr,
};
use noxa_metrics::Metrics;
use noxa_netproto::{
    AccessCheck, AccessCheckResult, AuditEntry, AuditLog, AuditLogResponse, BAN_SAVED,
    BAN_UNCONFIRMED, BanEntry, BanPage, BanQuery, ChatFilterResponse, ChatFilterSet,
    ClientInfoResponse, ComplaintClear, ComplaintClearResult, ComplaintEntry, ComplaintPage,
    ComplaintPageEntry, ComplaintQuery, CustomMetadataChange, CustomMetadataEntry,
    CustomMetadataPage, CustomMetadataQuery, CustomMetadataResult, DeviceInfo,
    IntegrationDeviceRequest, IntegrationDeviceResult, IntegrationScopes, IntegrationScopesQuery,
    IntegrationScopesSet, MEDIA_E2EE_REASON_CHANNEL_FULL, MediaLimits, MediaLimitsChanged,
    MediaLimitsSaved, MemberBan, MemberBanResult, MemberDisconnect, MemberDisconnectResult,
    MemberKick, MemberKickResult, MemberVoiceSet, MemberVoiceState, MessageBulkDelete,
    MessageBulkDeleteResult, MoveClient, RoleChangeResult, RoleChannelChange, RoleChannelQuery,
    RoleChannelResult, RoleChannelSettings as WireRoleChannelSettings, RoleChannelState, RoleState,
    RulesInspection, ServerConfig, ServerInfoResponse, ServerTextResult, ServerTextSet,
};
use noxa_query::{
    BackendError, ChannelInfo, DeliverFn, QueryBackend, RoleAuditBackend, RoleBanInspectionBackend,
    RoleBotBackend, RoleChannelBackend, RoleComplaintBackend, RoleConfigBackend,
    RoleCustomMetadataBackend, RoleDeviceBackend, RoleEventBackend, RoleFilterBackend,
    RoleInspectionBackend, RoleIntegrationBackend, RoleManagementBackend, RoleMediaLimitsBackend,
    RoleMemberDisconnectBackend, RoleMemberMoveBackend, RoleMemberRemovalBackend,
    RoleMetadataBackend, RoleRulesBackend, RoleTextBackend, RoleVoiceModerationBackend,
};
use noxa_state::Channel;
use prost::Message as _;
use tokio::net::{TcpListener, TcpStream};

struct MockBackend {
    enabled: AtomicBool,
    auth_calls: AtomicUsize,
    read_calls: AtomicUsize,
    mu: Mutex<MockData>,
}

struct MockData {
    err: Option<BackendError>,
    block_read: Option<Arc<tokio::sync::Notify>>,
    read_entered: Option<Arc<tokio::sync::Notify>>,
    ban_saved: bool,
    last_role_change: Option<RoleChange>,
    last_channel_change: Option<RoleChannelChange>,
    last_voice: Option<MemberVoiceSet>,
    last_move: Option<MoveClient>,
    last_disconnect: Option<MemberDisconnect>,
    last_kick: Option<MemberKick>,
    last_ban: Option<MemberBan>,
}

impl Default for MockBackend {
    fn default() -> Self {
        Self {
            enabled: AtomicBool::new(true),
            auth_calls: AtomicUsize::new(0),
            read_calls: AtomicUsize::new(0),
            mu: Mutex::new(MockData {
                err: None,
                block_read: None,
                read_entered: None,
                ban_saved: true,
                last_role_change: None,
                last_channel_change: None,
                last_voice: None,
                last_move: None,
                last_disconnect: None,
                last_kick: None,
                last_ban: None,
            }),
        }
    }
}

#[async_trait]
impl RoleIntegrationBackend for MockBackend {
    fn role_integrations_enabled(&self) -> bool {
        self.enabled.load(Ordering::SeqCst)
    }

    async fn authenticate_integration(
        &self,
        identifier: &str,
        password: &str,
        _remote_ip: &str,
    ) -> Result<IntegrationPrincipal, BackendError> {
        self.auth_calls.fetch_add(1, Ordering::SeqCst);
        if identifier == "boom" {
            return Err(BackendError::Unavailable("backend down".into()));
        }
        if (identifier == "admin-uid" || identifier == "integration" || identifier == "other-admin")
            && password == "pw"
        {
            return Ok(IntegrationPrincipal::default());
        }
        Err(BackendError::IntegrationDenied)
    }

    async fn with_integration_snapshot<'a>(
        &'a self,
        _principal: &'a IntegrationPrincipal,
        deliver: DeliverFn<'a, TreeSnapshot>,
    ) -> Result<(), BackendError> {
        self.read_calls.fetch_add(1, Ordering::SeqCst);
        let (entered, blocker, err) = {
            let st = self.mu.lock().unwrap();
            (
                st.read_entered.clone(),
                st.block_read.clone(),
                st.err.clone(),
            )
        };
        if let Some(e) = entered {
            e.notify_waiters();
        }
        if let Some(b) = blocker {
            b.notified().await;
        }
        if let Some(e) = err {
            return Err(e);
        }
        let snap = TreeSnapshot {
            root_channels: vec![ChannelNode {
                channel: Channel {
                    channel_id: 2,
                    parent_id: 0,
                    name: "Lobby".into(),
                    topic: "Welcome".into(),
                    channel_type: 2,
                    max_clients: 10,
                    client_count: 1,
                    opus_bitrate: 64000,
                    opus_fec: true,
                    ..Default::default()
                },
                children: Vec::new(),
                clients: vec![ClientInfo {
                    client_id: "c1".into(),
                    unique_id: "u1".into(),
                    nickname: "Alice".into(),
                    channel_id: 2,
                    ..Default::default()
                }],
                access: None,
            }],
            ..Default::default()
        };
        deliver(snap).await
    }
}

#[async_trait]
impl RoleManagementBackend for MockBackend {
    async fn with_integration_role_state<'a>(
        &'a self,
        _principal: &'a IntegrationPrincipal,
        _channel_id: i64,
        deliver: DeliverFn<'a, RoleState>,
    ) -> Result<(), BackendError> {
        deliver(RoleState {
            actor_id: 1,
            policy: RolePolicy {
                revision: 7,
                owner_id: 1,
                everyone_id: 10,
                roles: vec![Role {
                    id: 10,
                    name: "@everyone".into(),
                    position: 0,
                    ..Default::default()
                }],
                ..Default::default()
            },
            ..Default::default()
        })
        .await
    }

    async fn change_integration_roles(
        &self,
        _principal: &IntegrationPrincipal,
        change: RoleChange,
    ) -> Result<RoleChangeResult, BackendError> {
        let mut st = self.mu.lock().unwrap();
        st.last_role_change = Some(change);
        if let Some(e) = st.err.clone() {
            return Err(e);
        }
        Ok(RoleChangeResult {
            revision: 8,
            created_role_id: 42,
            enforcement_pending: true,
        })
    }
}

#[async_trait]
impl RoleInspectionBackend for MockBackend {
    async fn with_integration_role_members<'a>(
        &'a self,
        _principal: &'a IntegrationPrincipal,
        _query: MemberQuery,
        deliver: DeliverFn<'a, MemberPage>,
    ) -> Result<(), BackendError> {
        deliver(MemberPage {
            revision: 7,
            entries: vec![MemberIdentity {
                user_id: 99,
                unique_id: "owner-uid".into(),
                nickname: "Owner".into(),
                role_ids: vec![10],
                manageable: false,
            }],
            more: false,
        })
        .await
    }

    async fn with_integration_access_check<'a>(
        &'a self,
        _principal: &'a IntegrationPrincipal,
        _check: AccessCheck,
        deliver: DeliverFn<'a, AccessCheckResult>,
    ) -> Result<(), BackendError> {
        deliver(AccessCheckResult {
            decision: RoleDecision {
                allowed: true,
                reason: Reason::Owner,
                role_ids: vec![10],
                channel_id: 2,
                requirement: Some(Capability::SPEAK),
                revision: 7,
            },
            can_manage_member: false,
        })
        .await
    }
}

#[async_trait]
impl RoleChannelBackend for MockBackend {
    async fn with_integration_channel_state<'a>(
        &'a self,
        _principal: &'a IntegrationPrincipal,
        query: RoleChannelQuery,
        deliver: DeliverFn<'a, RoleChannelState>,
    ) -> Result<(), BackendError> {
        deliver(RoleChannelState {
            revision: 7,
            channel_id: query.channel_id,
            name: "Lobby".into(),
            settings: WireRoleChannelSettings {
                name: "Lobby".into(),
                opus_bitrate: 64000,
                ..Default::default()
            },
            can_create_permanent: true,
            can_create_temporary: true,
            ..Default::default()
        })
        .await
    }

    async fn change_integration_channel(
        &self,
        _principal: &IntegrationPrincipal,
        change: RoleChannelChange,
    ) -> Result<RoleChannelResult, BackendError> {
        let mut st = self.mu.lock().unwrap();
        st.last_channel_change = Some(change);
        Ok(RoleChannelResult {
            revision: 8,
            channel_id: 12,
            enforcement_pending: false,
        })
    }
}

#[async_trait]
impl RoleVoiceModerationBackend for MockBackend {
    async fn set_integration_member_voice(
        &self,
        _principal: &IntegrationPrincipal,
        request: MemberVoiceSet,
    ) -> Result<MemberVoiceState, BackendError> {
        let mut st = self.mu.lock().unwrap();
        st.last_voice = Some(request.clone());
        Ok(MemberVoiceState {
            revision: 5,
            client_id: request.client_id,
            channel_id: request.channel_id,
            muted: request.muted.unwrap_or(false),
            deafened: request.deafened.unwrap_or(false),
        })
    }
}

#[async_trait]
impl RoleMemberMoveBackend for MockBackend {
    async fn move_integration_member(
        &self,
        _principal: &IntegrationPrincipal,
        request: MoveClient,
    ) -> Result<(), BackendError> {
        let mut st = self.mu.lock().unwrap();
        st.last_move = Some(request);
        if let Some(e) = st.err.clone() {
            return Err(e);
        }
        Ok(())
    }
}

#[async_trait]
impl RoleMemberDisconnectBackend for MockBackend {
    async fn disconnect_integration_member(
        &self,
        _principal: &IntegrationPrincipal,
        request: MemberDisconnect,
    ) -> Result<MemberDisconnectResult, BackendError> {
        let mut st = self.mu.lock().unwrap();
        st.last_disconnect = Some(request.clone());
        Ok(MemberDisconnectResult {
            client_id: request.client_id,
            channel_id: request.channel_id,
        })
    }
}

#[async_trait]
impl RoleMemberRemovalBackend for MockBackend {
    async fn kick_integration_member(
        &self,
        _principal: &IntegrationPrincipal,
        request: MemberKick,
    ) -> Result<MemberKickResult, BackendError> {
        let mut st = self.mu.lock().unwrap();
        st.last_kick = Some(request.clone());
        Ok(MemberKickResult {
            client_id: request.client_id,
            cleanup_pending: true,
        })
    }

    async fn ban_integration_member(
        &self,
        _principal: &IntegrationPrincipal,
        request: MemberBan,
    ) -> Result<MemberBanResult, BackendError> {
        let mut st = self.mu.lock().unwrap();
        st.last_ban = Some(request);
        let persistence = if st.ban_saved {
            BAN_SAVED.into()
        } else {
            BAN_UNCONFIRMED.into()
        };
        Ok(MemberBanResult {
            unique_id: "banned-uid".into(),
            persistence,
            expires_at: 12345,
            cleanup_pending: false,
        })
    }
}

#[async_trait]
impl RoleBanInspectionBackend for MockBackend {
    async fn with_integration_bans<'a>(
        &'a self,
        _principal: &'a IntegrationPrincipal,
        _query: BanQuery,
        deliver: DeliverFn<'a, BanPage>,
    ) -> Result<(), BackendError> {
        deliver(BanPage {
            bans: vec![BanEntry {
                id: 9,
                ban_type: 1,
                value: "u1".into(),
                reason: "spam".into(),
                banned_by: "admin".into(),
                created_at: 100,
                expires_at: 200,
            }],
            next_before_id: 9,
        })
        .await
    }
}

#[async_trait]
impl RoleDeviceBackend for MockBackend {
    async fn with_integration_devices<'a>(
        &'a self,
        _principal: &'a IntegrationPrincipal,
        request: IntegrationDeviceRequest,
        deliver: DeliverFn<'a, IntegrationDeviceResult>,
    ) -> Result<(), BackendError> {
        deliver(IntegrationDeviceResult {
            action: request.action,
            unique_id: request.unique_id,
            devices: vec![DeviceInfo {
                device_id: "d1".into(),
                kind: "desktop".into(),
                name: "PC".into(),
                fingerprint: "0123-4567-89ab-cdef".into(),
                first_device: true,
                ..Default::default()
            }],
            revoked: Vec::new(),
        })
        .await
    }
}

#[async_trait]
impl RoleAuditBackend for MockBackend {
    async fn with_integration_audit<'a>(
        &'a self,
        _principal: &'a IntegrationPrincipal,
        _query: AuditLog,
        deliver: DeliverFn<'a, AuditLogResponse>,
    ) -> Result<(), BackendError> {
        deliver(AuditLogResponse {
            entries: vec![AuditEntry {
                id: 1,
                actor: "admin".into(),
                action: "role_update".into(),
                target: "role:10".into(),
                detail: "updated".into(),
                created_at: 100,
                restricted: false,
                structured: true,
            }],
            capabilities: Vec::new(),
        })
        .await
    }
}

#[async_trait]
impl RoleComplaintBackend for MockBackend {
    async fn with_integration_complaints<'a>(
        &'a self,
        _principal: &'a IntegrationPrincipal,
        _query: ComplaintQuery,
        deliver: DeliverFn<'a, ComplaintPage>,
    ) -> Result<(), BackendError> {
        deliver(ComplaintPage {
            entries: vec![ComplaintPageEntry {
                id: 5,
                entry: ComplaintEntry {
                    target_unique_id: "t".into(),
                    target_nickname: "T".into(),
                    from_unique_id: "r".into(),
                    from_nickname: "R".into(),
                    reason: "rude".into(),
                    created_at: 100,
                },
            }],
            next_after_id: 5,
        })
        .await
    }

    async fn clear_integration_complaints(
        &self,
        _principal: &IntegrationPrincipal,
        _request: ComplaintClear,
    ) -> Result<ComplaintClearResult, BackendError> {
        Ok(ComplaintClearResult { deleted: 2 })
    }
}

#[async_trait]
impl RoleMetadataBackend for MockBackend {
    async fn with_integration_server_info<'a>(
        &'a self,
        _principal: &'a IntegrationPrincipal,
        deliver: DeliverFn<'a, ServerInfoResponse>,
    ) -> Result<(), BackendError> {
        deliver(ServerInfoResponse {
            name: "noXa".into(),
            version: "0.7.1".into(),
            platform: "linux".into(),
            uptime_seconds: 120,
            clients_online: 1,
            channels_online: 1,
            max_clients: 100,
            motd: "hello".into(),
            ..Default::default()
        })
        .await
    }

    async fn with_integration_client_info<'a>(
        &'a self,
        _principal: &'a IntegrationPrincipal,
        client_id: &'a str,
        deliver: DeliverFn<'a, ClientInfoResponse>,
    ) -> Result<(), BackendError> {
        deliver(ClientInfoResponse {
            client_id: client_id.into(),
            unique_id: "u1".into(),
            nickname: "Alice".into(),
            channel_id: 2,
            ping_ms: -1,
            ..Default::default()
        })
        .await
    }

    async fn with_integration_server_config<'a>(
        &'a self,
        _principal: &'a IntegrationPrincipal,
        deliver: DeliverFn<'a, ServerConfig>,
    ) -> Result<(), BackendError> {
        deliver(ServerConfig {
            max_clients: 50,
            client_timeout_seconds: 60,
            opus_bitrate: 64000,
            opus_fec: true,
            opus_dtx: false,
            opus_stereo: true,
            media_limits_management: false,
        })
        .await
    }
}

#[async_trait]
impl RoleRulesBackend for MockBackend {
    async fn with_integration_rules<'a>(
        &'a self,
        _principal: &'a IntegrationPrincipal,
        deliver: DeliverFn<'a, RulesInspection>,
    ) -> Result<(), BackendError> {
        deliver(RulesInspection {
            text: "Be kind".into(),
            hash: "abc".into(),
            accepted_clients: 4,
        })
        .await
    }
}

#[async_trait]
impl RoleConfigBackend for MockBackend {
    async fn set_integration_server_config(
        &self,
        _principal: &IntegrationPrincipal,
        config: ServerConfig,
    ) -> Result<ServerConfig, BackendError> {
        Ok(config)
    }
}

#[async_trait]
impl RoleFilterBackend for MockBackend {
    async fn with_integration_chat_filters<'a>(
        &'a self,
        _principal: &'a IntegrationPrincipal,
        deliver: DeliverFn<'a, ChatFilterResponse>,
    ) -> Result<(), BackendError> {
        deliver(ChatFilterResponse {
            word_filter: "bad".into(),
            link_blacklist: "evil.test".into(),
            link_whitelist: String::new(),
            from_config: true,
        })
        .await
    }

    async fn set_integration_chat_filters(
        &self,
        _principal: &IntegrationPrincipal,
        patch: ChatFilterSet,
    ) -> Result<ChatFilterResponse, BackendError> {
        Ok(ChatFilterResponse {
            word_filter: patch.word_filter.unwrap_or_default(),
            link_blacklist: patch.link_blacklist.unwrap_or_default(),
            link_whitelist: patch.link_whitelist.unwrap_or_default(),
            from_config: false,
        })
    }
}

#[async_trait]
impl RoleTextBackend for MockBackend {
    async fn set_integration_server_text(
        &self,
        _principal: &IntegrationPrincipal,
        request: ServerTextSet,
    ) -> Result<ServerTextResult, BackendError> {
        Ok(ServerTextResult {
            key: request.key,
            content_hash: "deadbeef".into(),
        })
    }
}

#[async_trait]
impl RoleMediaLimitsBackend for MockBackend {
    async fn with_integration_media_limits<'a>(
        &'a self,
        _principal: &'a IntegrationPrincipal,
        deliver: DeliverFn<'a, MediaLimitsChanged>,
    ) -> Result<(), BackendError> {
        deliver(MediaLimitsChanged {
            revision: 3,
            limits: MediaLimits {
                video_max_bitrate: 800_000,
                video_max_width: 1280,
                video_max_height: 720,
            },
        })
        .await
    }

    async fn set_integration_media_limits(
        &self,
        _principal: &IntegrationPrincipal,
        limits: MediaLimits,
    ) -> Result<MediaLimitsSaved, BackendError> {
        Ok(MediaLimitsSaved {
            revision: 4,
            limits,
        })
    }
}

#[async_trait]
impl RoleCustomMetadataBackend for MockBackend {
    async fn with_integration_custom_metadata<'a>(
        &'a self,
        _principal: &'a IntegrationPrincipal,
        query: CustomMetadataQuery,
        deliver: DeliverFn<'a, CustomMetadataPage>,
    ) -> Result<(), BackendError> {
        deliver(CustomMetadataPage {
            unique_id: query.unique_id,
            entries: vec![CustomMetadataEntry {
                key: "k1".into(),
                value: "v1".into(),
            }],
            next_after_key: "k1".into(),
        })
        .await
    }

    async fn change_integration_custom_metadata(
        &self,
        _principal: &IntegrationPrincipal,
        change: CustomMetadataChange,
    ) -> Result<CustomMetadataResult, BackendError> {
        Ok(CustomMetadataResult {
            unique_id: change.unique_id,
            key: change.key,
            deleted: change.delete,
        })
    }
}

#[async_trait]
impl RoleBotBackend for MockBackend {
    async fn bulk_delete_integration_messages(
        &self,
        _principal: &IntegrationPrincipal,
        request: MessageBulkDelete,
    ) -> Result<MessageBulkDeleteResult, BackendError> {
        Ok(MessageBulkDeleteResult {
            deleted: request.message_ids,
            not_found: Vec::new(),
        })
    }

    async fn get_integration_scopes(
        &self,
        _principal: &IntegrationPrincipal,
        query: IntegrationScopesQuery,
    ) -> Result<IntegrationScopes, BackendError> {
        Ok(IntegrationScopes {
            unique_id: query.unique_id,
            full: false,
            scopes: vec![SCOPE_SERVER_READ.into()],
        })
    }

    async fn set_integration_scopes(
        &self,
        _principal: &IntegrationPrincipal,
        request: IntegrationScopesSet,
    ) -> Result<IntegrationScopes, BackendError> {
        Ok(IntegrationScopes {
            unique_id: request.unique_id,
            full: request.full,
            scopes: request.scopes.unwrap_or_default(),
        })
    }
}

#[async_trait]
impl RoleEventBackend for MockBackend {
    async fn with_integration_event<'a>(
        &'a self,
        _principal: &'a IntegrationPrincipal,
        _event: noxa_eventbus::Event,
        deliver: DeliverFn<'a, IntegrationEvent>,
    ) -> Result<(), BackendError> {
        deliver(IntegrationEvent {
            snapshot: Some(TreeSnapshot {
                root_channels: vec![ChannelNode {
                    channel: Channel {
                        channel_id: 2,
                        name: "Updated".into(),
                        ..Default::default()
                    },
                    ..Default::default()
                }],
                ..Default::default()
            }),
            ..Default::default()
        })
        .await
    }
}

impl QueryBackend for MockBackend {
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

fn basic_header(user: &str, pass: &str) -> String {
    format!("Basic {}", BASE64_STANDARD.encode(format!("{user}:{pass}")))
}

async fn start_grpc<B: QueryBackend + 'static>(
    backend: Arc<B>,
    opts: ServerOptions,
) -> (
    SocketAddr,
    Arc<Server>,
    Arc<Bus>,
    Arc<noxa_query::Server>,
    tokio::task::JoinHandle<()>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let bus = Arc::new(Bus::new());
    let limiter = noxa_query::Server::new(
        "127.0.0.1:0",
        Some(Arc::clone(&backend) as Arc<dyn QueryBackend>),
    );
    let srv = Server::with_options(
        opts,
        Some(Arc::clone(&backend) as Arc<dyn QueryBackend>),
        Some(Arc::clone(&bus)),
        Some(Arc::clone(&limiter) as Arc<dyn LoginLimiter>),
    );
    let srv_bg = Arc::clone(&srv);
    let handle = tokio::spawn(async move {
        let _ = srv_bg.serve_listener(listener).await;
    });
    (addr, srv, bus, limiter, handle)
}

async fn dial_h2(addr: SocketAddr) -> h2::client::SendRequest<bytes::Bytes> {
    let tcp = TcpStream::connect(addr).await.unwrap();
    let (client, conn) = h2::client::handshake(tcp).await.unwrap();
    tokio::spawn(async move {
        let _ = conn.await;
    });
    client
}

#[test]
fn unit_loopback_parse_basic_scopes_subtree_proto_and_status() {
    // 1. Loopback address validation.
    for addr in ["127.0.0.1:12338", "localhost:12338", "[::1]:12338"] {
        assert!(validate_loopback_addr(addr).is_ok(), "addr={addr}");
    }
    for addr in [":12338", "0.0.0.0:12338", "192.0.2.1:12338"] {
        assert!(validate_loopback_addr(addr).is_err(), "addr={addr}");
    }

    // 2. Basic auth parsing & oversized rejection.
    assert_eq!(
        parse_basic(&basic_header("alice", "s:e:c")).unwrap(),
        ("alice".into(), "s:e:c".into())
    );
    let huge = format!("Basic {}", "A".repeat(MAX_BASIC_AUTHORIZATION_BYTES));
    assert!(parse_basic(&huge).unwrap_err().contains("too long"));
    assert!(parse_basic("Bearer tok").is_err());

    // 3. Every integration RPC has a valid scope and unscoped allows all.
    assert_eq!(method_scope(EVENTS_SUBSCRIBE), Some(SCOPE_EVENTS_READ));
    for &(method, scope) in METHOD_SCOPES {
        assert!(INTEGRATION_SCOPES.contains(&scope));
        assert!(method_allowed_by_scope(
            &IntegrationPrincipal::default(),
            method
        ));
    }

    // 4. Subtree traversal, duplicate policy, canonical order, invalid count skip.
    let all = vec![
        ChannelInfo {
            channel_id: 4,
            parent_id: 3,
            name: "grandchild".into(),
            ..Default::default()
        },
        ChannelInfo {
            channel_id: 2,
            parent_id: 1,
            name: "child".into(),
            ..Default::default()
        },
        ChannelInfo {
            channel_id: 1,
            parent_id: 2,
            name: "root-in-cycle".into(),
            ..Default::default()
        },
        ChannelInfo {
            channel_id: 3,
            parent_id: 2,
            name: "child-before-parent".into(),
            ..Default::default()
        },
        ChannelInfo {
            channel_id: 2,
            parent_id: 99,
            name: "duplicate-ignored".into(),
            ..Default::default()
        },
        ChannelInfo {
            channel_id: 9,
            name: "unrelated".into(),
            ..Default::default()
        },
    ];
    assert_eq!(unique_channels(&all).len(), 5);
    assert_eq!(unique_channels(&all)[1].name, "child");
    assert_eq!(subtree(&all, 0).len(), 5);
    let sub1 = subtree(&all, 1);
    for id in [1, 2, 3, 4] {
        assert!(sub1.contains(&id));
    }
    assert!(!sub1.contains(&9));
    assert!(subtree(&all, 99).is_empty());

    let resp = channel_list_response(&all, 1);
    let ids: Vec<&str> = resp.channels.iter().map(|c| c.id.as_str()).collect();
    assert_eq!(ids, vec!["4", "2", "1", "3"]);

    let bad = channel_list_response(
        &[
            ChannelInfo {
                channel_id: 1,
                max_clients: -1,
                ..Default::default()
            },
            ChannelInfo {
                channel_id: 2,
                client_count: i64::from(i32::MAX) + 1,
                ..Default::default()
            },
        ],
        0,
    );
    assert!(bad.channels.is_empty());

    // 5. Historical wire tag compatibility for AuthenticateResponse.user_id (field 3).
    let wire = [0x1au8, 0x03, b'u', b'i', b'd'];
    let decoded = AuthenticateResponse::decode(&wire[..]).unwrap();
    assert_eq!(decoded.user_id, "uid");
    assert_eq!(
        AuthenticateResponse {
            user_id: "uid".into(),
            ..Default::default()
        }
        .encode_to_vec(),
        wire
    );

    // 6. Role position bounds check in role_state_to_proto.
    let bad_state = RoleState {
        policy: RolePolicy {
            roles: vec![Role {
                id: 1,
                name: "too high".into(),
                position: i64::from(i32::MAX) + 1,
                ..Default::default()
            }],
            ..Default::default()
        },
        ..Default::default()
    };
    assert_eq!(
        role_state_to_proto(&bad_state).unwrap_err().code,
        Code::Internal
    );

    // 7. Conversion helpers & role_event_types & percent-encoding & timeout parsing.
    let rc = role_change_from_proto(&ChangeRolesRequest {
        kind: "role_create".into(),
        expected_revision: 3,
        ..Default::default()
    });
    assert!(rc.keep_deletion_protection);
    assert_eq!(rc.expected_revision, 3);

    let cc = channel_change_from_proto(&ChangeChannelRequest {
        kind: "channel_move".into(),
        expected_revision: 3,
        order_index: Some(0),
        ..Default::default()
    });
    assert_eq!(cc.order_index, Some(0));

    assert_eq!(
        role_event_types(&SubscribeEventsRequest::default()).unwrap(),
        (true, true, false)
    );
    assert_eq!(
        role_event_types(&SubscribeEventsRequest {
            event_types: vec![EventType::UserMoved as i32]
        })
        .unwrap_err()
        .code,
        Code::InvalidArgument
    );
    assert_eq!(
        role_event_types(&SubscribeEventsRequest {
            event_types: vec![EventType::UserSpeaking as i32]
        })
        .unwrap_err()
        .code,
        Code::InvalidArgument
    );

    assert_eq!(
        percent_decode_grpc_message(&percent_encode_grpc_message("hello % 100%\nline")),
        "hello % 100%\nline"
    );
    assert_eq!(parse_grpc_timeout("5S"), Some(Duration::from_secs(5)));
    assert_eq!(parse_grpc_timeout("250m"), Some(Duration::from_millis(250)));
    assert_eq!(parse_grpc_timeout("bad"), None);
    assert_eq!(
        role_status(BackendError::MediaE2eeChannelFull).message,
        MEDIA_E2EE_REASON_CHANNEL_FULL
    );
}

#[tokio::test]
async fn live_http2_grpc_control_auth_all_rpcs_and_errors() {
    let backend = Arc::new(MockBackend::default());
    let (addr, srv, bus, limiter, handle) =
        start_grpc(Arc::clone(&backend), ServerOptions::default()).await;
    let metrics = Arc::new(Metrics::new());
    limiter.set_metrics(Arc::clone(&metrics) as Arc<dyn noxa_metrics::Sink>);

    let mut client = dial_h2(addr).await;
    let auth = basic_header("admin-uid", "pw");
    let model = (MODEL_HEADER, "roles-v1");
    let hdrs = [model, ("authorization", auth.as_str())];

    // 1. Missing model header rejected before authentication, echoing roles-v1.
    let before = backend.auth_calls.load(Ordering::SeqCst);
    let (rh, _, st) = call_grpc_unary(
        &mut client,
        CONTROL_AUTHENTICATE,
        &[],
        &AuthenticateRequest {
            username: "admin-uid".into(),
            password: "pw".into(),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(st.code, Code::FailedPrecondition);
    assert!(st.message.contains("upgrade"));
    assert_eq!(
        rh.get(MODEL_HEADER).and_then(|v| v.to_str().ok()),
        Some("roles-v1")
    );
    assert_eq!(backend.auth_calls.load(Ordering::SeqCst), before);

    // 2. Authenticate with model header succeeds.
    let (_, body, st) = call_grpc_unary(
        &mut client,
        CONTROL_AUTHENTICATE,
        &[model],
        &AuthenticateRequest {
            username: "admin-uid".into(),
            password: "pw".into(),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(st.code, Code::Ok);
    let auth_resp = AuthenticateResponse::decode(&body[..]).unwrap();
    assert!(auth_resp.success);

    // 3. Unauthenticated / wrong password / backend error / closed legacy RPC.
    let (_, _, st) = call_grpc_unary(
        &mut client,
        CONTROL_LIST_CHANNELS,
        &[model],
        &ListChannelsRequest::default(),
    )
    .await
    .unwrap();
    assert_eq!(st.code, Code::Unauthenticated);

    let bad_pw = basic_header("admin-uid", "wrong");
    let (_, _, st) = call_grpc_unary(
        &mut client,
        CONTROL_LIST_CHANNELS,
        &[model, ("authorization", bad_pw.as_str())],
        &ListChannelsRequest::default(),
    )
    .await
    .unwrap();
    assert_eq!(st.code, Code::Unauthenticated);

    let boom = basic_header("boom", "pw");
    let (_, _, st) = call_grpc_unary(
        &mut client,
        CONTROL_LIST_CHANNELS,
        &[model, ("authorization", boom.as_str())],
        &ListChannelsRequest::default(),
    )
    .await
    .unwrap();
    assert_eq!(st.code, Code::Unavailable);

    // Retired/file-transfer RPCs stay closed.
    for closed in [
        CONTROL_CREATE_CHANNEL,
        CONTROL_DELETE_CHANNEL,
        CONTROL_QUERY_PERMISSIONS,
        CONTROL_START_FILE_TRANSFER,
    ] {
        let (_, _, st) =
            call_grpc_unary(&mut client, closed, &hdrs, &ListChannelsRequest::default())
                .await
                .unwrap();
        assert_eq!(st.code, Code::FailedPrecondition, "closed={closed}");
    }

    // 4. Exercise live Control RPCs over HTTP/2!
    let (_, body, st) = call_grpc_unary(
        &mut client,
        CONTROL_LIST_CHANNELS,
        &hdrs,
        &ListChannelsRequest::default(),
    )
    .await
    .unwrap();
    assert_eq!(st.code, Code::Ok);
    let chs = ListChannelsResponse::decode(&body[..]).unwrap();
    assert_eq!(chs.channels.len(), 1);
    assert_eq!(chs.channels[0].name, "Lobby");

    let (_, body, st) = call_grpc_unary(
        &mut client,
        CONTROL_LIST_CLIENTS,
        &hdrs,
        &ListClientsRequest::default(),
    )
    .await
    .unwrap();
    assert_eq!(st.code, Code::Ok);
    assert_eq!(
        ListClientsResponse::decode(&body[..])
            .unwrap()
            .clients
            .len(),
        1
    );

    let (_, body, st) = call_grpc_unary(
        &mut client,
        CONTROL_GET_CHANNEL_INFO,
        &hdrs,
        &GetChannelInfoRequest { channel_id: 2 },
    )
    .await
    .unwrap();
    assert_eq!(st.code, Code::Ok);
    assert_eq!(
        GetChannelInfoResponse::decode(&body[..]).unwrap().topic,
        "Welcome"
    );

    let (_, body, st) = call_grpc_unary(
        &mut client,
        CONTROL_GET_ROLE_STATE,
        &hdrs,
        &GetRoleStateRequest { channel_id: 0 },
    )
    .await
    .unwrap();
    assert_eq!(st.code, Code::Ok);
    assert_eq!(
        GetRoleStateResponse::decode(&body[..])
            .unwrap()
            .policy
            .unwrap()
            .revision,
        7
    );

    let (_, body, st) = call_grpc_unary(
        &mut client,
        CONTROL_CHANGE_ROLES,
        &hdrs,
        &ChangeRolesRequest {
            kind: "role_create".into(),
            expected_revision: 7,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(st.code, Code::Ok);
    assert_eq!(
        ChangeRolesResponse::decode(&body[..])
            .unwrap()
            .created_role_id,
        42
    );

    let (_, body, st) = call_grpc_unary(
        &mut client,
        CONTROL_LIST_ROLE_MEMBERS,
        &hdrs,
        &ListRoleMembersRequest {
            expected_revision: 7,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(st.code, Code::Ok);
    assert_eq!(
        ListRoleMembersResponse::decode(&body[..])
            .unwrap()
            .entries
            .len(),
        1
    );

    let (_, body, st) = call_grpc_unary(
        &mut client,
        CONTROL_CHECK_ACCESS,
        &hdrs,
        &CheckAccessRequest {
            user_id: 1,
            channel_id: 2,
            capability: "speak".into(),
            expected_revision: 7,
        },
    )
    .await
    .unwrap();
    assert_eq!(st.code, Code::Ok);
    assert!(
        CheckAccessResponse::decode(&body[..])
            .unwrap()
            .decision
            .unwrap()
            .allowed
    );

    let (_, body, st) = call_grpc_unary(
        &mut client,
        CONTROL_GET_CHANNEL_OPTIONS,
        &hdrs,
        &GetChannelOptionsRequest {
            kind: "channel_create".into(),
            channel_id: 0,
        },
    )
    .await
    .unwrap();
    assert_eq!(st.code, Code::Ok);
    assert!(
        GetChannelOptionsResponse::decode(&body[..])
            .unwrap()
            .can_create_permanent
    );

    let (_, body, st) = call_grpc_unary(
        &mut client,
        CONTROL_CHANGE_CHANNEL,
        &hdrs,
        &ChangeChannelRequest {
            kind: "channel_move".into(),
            expected_revision: 7,
            channel_id: 12,
            parent_id: 0,
            order_index: Some(0),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(st.code, Code::Ok);
    assert_eq!(
        ChangeChannelResponse::decode(&body[..]).unwrap().channel_id,
        12
    );

    let (_, body, st) = call_grpc_unary(
        &mut client,
        CONTROL_SET_MEMBER_VOICE,
        &hdrs,
        &SetMemberVoiceRequest {
            client_id: "c1".into(),
            channel_id: 2,
            muted: Some(true),
            deafened: None,
        },
    )
    .await
    .unwrap();
    assert_eq!(st.code, Code::Ok);
    assert!(SetMemberVoiceResponse::decode(&body[..]).unwrap().muted);

    let (_, _, st) = call_grpc_unary(
        &mut client,
        CONTROL_MOVE_MEMBER,
        &hdrs,
        &MoveMemberRequest {
            client_id: "c1".into(),
            channel_id: 2,
        },
    )
    .await
    .unwrap();
    assert_eq!(st.code, Code::Ok);

    let (_, _, st) = call_grpc_unary(
        &mut client,
        CONTROL_DISCONNECT_MEMBER,
        &hdrs,
        &DisconnectMemberRequest {
            client_id: "c1".into(),
            channel_id: 2,
            reason: "break".into(),
        },
    )
    .await
    .unwrap();
    assert_eq!(st.code, Code::Ok);

    let (_, body, st) = call_grpc_unary(
        &mut client,
        CONTROL_KICK_MEMBER,
        &hdrs,
        &KickMemberRequest {
            client_id: "c1".into(),
            reason: "bye".into(),
        },
    )
    .await
    .unwrap();
    assert_eq!(st.code, Code::Ok);
    assert!(
        KickMemberResponse::decode(&body[..])
            .unwrap()
            .cleanup_pending
    );

    let (_, body, st) = call_grpc_unary(
        &mut client,
        CONTROL_BAN_MEMBER,
        &hdrs,
        &BanMemberRequest {
            client_id: "c1".into(),
            reason: "spam".into(),
            duration_seconds: 60,
        },
    )
    .await
    .unwrap();
    assert_eq!(st.code, Code::Ok);
    assert_eq!(
        BanMemberResponse::decode(&body[..]).unwrap().persistence,
        BanPersistenceProto::Saved as i32
    );

    let (_, _, st) = call_grpc_unary(
        &mut client,
        CONTROL_LIST_BANS,
        &hdrs,
        &ListBansRequest::default(),
    )
    .await
    .unwrap();
    assert_eq!(st.code, Code::Ok);

    let (_, body, st) = call_grpc_unary(
        &mut client,
        CONTROL_LIST_DEVICES,
        &hdrs,
        &ListDevicesRequest {
            unique_id: "u1".into(),
        },
    )
    .await
    .unwrap();
    assert_eq!(st.code, Code::Ok);
    assert_eq!(
        ListDevicesResponse::decode(&body[..])
            .unwrap()
            .devices
            .len(),
        1
    );

    let (_, _, st) = call_grpc_unary(
        &mut client,
        CONTROL_REVOKE_DEVICE,
        &hdrs,
        &RevokeDeviceRequest {
            unique_id: "u1".into(),
            device_id: "d1".into(),
        },
    )
    .await
    .unwrap();
    assert_eq!(st.code, Code::Ok);

    let (_, _, st) = call_grpc_unary(
        &mut client,
        CONTROL_RESET_DEVICES,
        &hdrs,
        &ResetDevicesRequest {
            unique_id: "u1".into(),
            keep_device_id: String::new(),
        },
    )
    .await
    .unwrap();
    assert_eq!(st.code, Code::Ok);

    let (_, _, st) = call_grpc_unary(
        &mut client,
        CONTROL_GET_SERVER_INFO,
        &hdrs,
        &GetServerInfoRequest::default(),
    )
    .await
    .unwrap();
    assert_eq!(st.code, Code::Ok);

    let (_, _, st) = call_grpc_unary(
        &mut client,
        CONTROL_GET_CLIENT_INFO,
        &hdrs,
        &GetClientInfoRequest {
            client_id: "c1".into(),
        },
    )
    .await
    .unwrap();
    assert_eq!(st.code, Code::Ok);

    let (_, _, st) = call_grpc_unary(
        &mut client,
        CONTROL_GET_SERVER_CONFIG,
        &hdrs,
        &GetServerConfigRequest::default(),
    )
    .await
    .unwrap();
    assert_eq!(st.code, Code::Ok);

    let (_, _, st) = call_grpc_unary(
        &mut client,
        CONTROL_SET_SERVER_CONFIG,
        &hdrs,
        &SetServerConfigRequest {
            max_clients: 100,
            client_timeout_seconds: 120,
            opus_bitrate: 64000,
            opus_fec: true,
            opus_dtx: true,
            opus_stereo: false,
        },
    )
    .await
    .unwrap();
    assert_eq!(st.code, Code::Ok);

    let (_, body, st) = call_grpc_unary(
        &mut client,
        CONTROL_GET_MEDIA_LIMITS,
        &hdrs,
        &GetMediaLimitsRequest::default(),
    )
    .await
    .unwrap();
    assert_eq!(st.code, Code::Ok);
    assert_eq!(
        GetMediaLimitsResponse::decode(&body[..]).unwrap().revision,
        "3"
    );

    let (_, body, st) = call_grpc_unary(
        &mut client,
        CONTROL_SET_MEDIA_LIMITS,
        &hdrs,
        &SetMediaLimitsRequest {
            video_max_bitrate: 400_000,
            video_max_width: 640,
            video_max_height: 360,
        },
    )
    .await
    .unwrap();
    assert_eq!(st.code, Code::Ok);
    assert_eq!(
        SetMediaLimitsResponse::decode(&body[..]).unwrap().revision,
        "4"
    );

    let (_, _, st) = call_grpc_unary(
        &mut client,
        CONTROL_GET_CHAT_FILTERS,
        &hdrs,
        &GetChatFiltersRequest::default(),
    )
    .await
    .unwrap();
    assert_eq!(st.code, Code::Ok);

    let (_, _, st) = call_grpc_unary(
        &mut client,
        CONTROL_SET_CHAT_FILTERS,
        &hdrs,
        &SetChatFiltersRequest {
            word_filter: Some(String::new()),
            link_blacklist: None,
            link_whitelist: None,
        },
    )
    .await
    .unwrap();
    assert_eq!(st.code, Code::Ok);

    let (_, _, st) = call_grpc_unary(
        &mut client,
        CONTROL_SET_SERVER_TEXT,
        &hdrs,
        &SetServerTextRequest {
            key: "motd".into(),
            value: Some("hi".into()),
        },
    )
    .await
    .unwrap();
    assert_eq!(st.code, Code::Ok);

    let (_, _, st) = call_grpc_unary(
        &mut client,
        CONTROL_LIST_CUSTOM_METADATA,
        &hdrs,
        &ListCustomMetadataRequest {
            unique_id: "u1".into(),
            after_key: String::new(),
            limit: 10,
        },
    )
    .await
    .unwrap();
    assert_eq!(st.code, Code::Ok);

    let (_, _, st) = call_grpc_unary(
        &mut client,
        CONTROL_CHANGE_CUSTOM_METADATA,
        &hdrs,
        &ChangeCustomMetadataRequest {
            unique_id: "u1".into(),
            key: "k1".into(),
            value: Some("v1".into()),
            delete: false,
        },
    )
    .await
    .unwrap();
    assert_eq!(st.code, Code::Ok);

    let (_, _, st) = call_grpc_unary(
        &mut client,
        CONTROL_LIST_AUDIT_LOG,
        &hdrs,
        &ListAuditLogRequest::default(),
    )
    .await
    .unwrap();
    assert_eq!(st.code, Code::Ok);

    let (_, _, st) = call_grpc_unary(
        &mut client,
        CONTROL_LIST_COMPLAINTS,
        &hdrs,
        &ListComplaintsRequest::default(),
    )
    .await
    .unwrap();
    assert_eq!(st.code, Code::Ok);

    let (_, body, st) = call_grpc_unary(
        &mut client,
        CONTROL_CLEAR_COMPLAINTS,
        &hdrs,
        &ClearComplaintsRequest {
            target_unique_id: "t".into(),
            from_unique_id: String::new(),
        },
    )
    .await
    .unwrap();
    assert_eq!(st.code, Code::Ok);
    assert_eq!(
        ClearComplaintsResponse::decode(&body[..]).unwrap().deleted,
        2
    );

    let (_, _, st) = call_grpc_unary(
        &mut client,
        CONTROL_GET_SERVER_RULES,
        &hdrs,
        &GetServerRulesRequest::default(),
    )
    .await
    .unwrap();
    assert_eq!(st.code, Code::Ok);

    let (_, body, st) = call_grpc_unary(
        &mut client,
        CONTROL_BULK_DELETE_MESSAGES,
        &hdrs,
        &BulkDeleteMessagesRequest {
            channel_id: 0,
            message_ids: vec![1, 2],
        },
    )
    .await
    .unwrap();
    assert_eq!(st.code, Code::Ok);
    assert_eq!(
        BulkDeleteMessagesResponse::decode(&body[..])
            .unwrap()
            .deleted_ids,
        vec![1, 2]
    );

    let (_, _, st) = call_grpc_unary(
        &mut client,
        CONTROL_GET_INTEGRATION_SCOPES,
        &hdrs,
        &GetIntegrationScopesRequest {
            unique_id: "bot".into(),
        },
    )
    .await
    .unwrap();
    assert_eq!(st.code, Code::Ok);

    let (_, _, st) = call_grpc_unary(
        &mut client,
        CONTROL_SET_INTEGRATION_SCOPES,
        &hdrs,
        &SetIntegrationScopesRequest {
            unique_id: "bot".into(),
            full: false,
            scopes: vec![SCOPE_SERVER_READ.into()],
        },
    )
    .await
    .unwrap();
    assert_eq!(st.code, Code::Ok);

    // 5. Oversized request rejected with ResourceExhausted.
    let big_req = AuthenticateRequest {
        username: "x".repeat(MAX_RECEIVE_MESSAGE_BYTES),
        ..Default::default()
    };
    let big_bytes = big_req.encode_to_vec();
    let mut big_frame = BytesMut::with_capacity(GRPC_FRAME_HEADER_LEN + big_bytes.len());
    big_frame.extend_from_slice(&[0u8]);
    big_frame.extend_from_slice(&(big_bytes.len() as u32).to_be_bytes());
    big_frame.extend_from_slice(&big_bytes);
    let request = http::Request::builder()
        .method("POST")
        .uri(format!("http://127.0.0.1{CONTROL_AUTHENTICATE}"))
        .header("content-type", "application/grpc")
        .header("te", "trailers")
        .header(MODEL_HEADER, "roles-v1")
        .body(())
        .unwrap();
    let (resp_fut, mut send_s) = client.send_request(request, false).unwrap();
    let mut data = big_frame.freeze();
    while !data.is_empty() {
        send_s.reserve_capacity(data.len());
        let cap = std::future::poll_fn(|cx| send_s.poll_capacity(cx))
            .await
            .unwrap()
            .unwrap();
        let chunk = data.split_to(cap.min(data.len()));
        send_s.send_data(chunk, data.is_empty()).unwrap();
    }
    let resp = resp_fut.await.unwrap();
    let rh = resp.headers().clone();
    let mut rb = resp.into_body();
    while rb.data().await.is_some() {}
    let tr = rb.trailers().await.unwrap();
    assert_eq!(
        parse_status_from_headers(&rh, tr.as_ref()).code,
        Code::ResourceExhausted
    );

    bus.close();
    srv.shutdown(Duration::from_secs(2)).await.unwrap();
    let _ = handle.await;
}

#[tokio::test]
async fn live_http2_events_stream_capacity_lifetime_and_forced_shutdown() {
    let backend = Arc::new(MockBackend::default());
    let opts = ServerOptions {
        max_role_streams: 1,
        stream_lifetime: Duration::from_millis(350),
        ..ServerOptions::default()
    };
    let (addr, srv, bus, _limiter, handle) = start_grpc(Arc::clone(&backend), opts).await;

    let mut client = dial_h2(addr).await;
    let auth = basic_header("admin-uid", "pw");

    let open_stream = |c: &mut h2::client::SendRequest<bytes::Bytes>,
                       req: &SubscribeEventsRequest| {
        let frame = encode_grpc_frame(req, MAX_RECEIVE_MESSAGE_BYTES).unwrap();
        let request = http::Request::builder()
            .method("POST")
            .uri(format!("http://127.0.0.1{EVENTS_SUBSCRIBE}"))
            .header("content-type", "application/grpc")
            .header("te", "trailers")
            .header(MODEL_HEADER, "roles-v1")
            .header("authorization", auth.as_str())
            .body(())
            .unwrap();
        let (resp_fut, mut send_s) = c.send_request(request, false).unwrap();
        send_s.send_data(frame, true).unwrap();
        resp_fut
    };

    // 1. Open first stream -> receives initial ROLE_SNAPSHOT event.
    let resp1 = open_stream(&mut client, &SubscribeEventsRequest::default())
        .await
        .unwrap();
    let mut body1 = resp1.into_body();
    let first_chunk = body1.data().await.unwrap().unwrap();
    let _ = body1.flow_control().release_capacity(first_chunk.len());
    assert!(first_chunk.len() >= GRPC_FRAME_HEADER_LEN);
    let len = u32::from_be_bytes([
        first_chunk[1],
        first_chunk[2],
        first_chunk[3],
        first_chunk[4],
    ]) as usize;
    let ev1 =
        Event::decode(&first_chunk[GRPC_FRAME_HEADER_LEN..GRPC_FRAME_HEADER_LEN + len]).unwrap();
    assert_eq!(ev1.r#type, EventType::RoleSnapshot as i32);

    // 2. Second stream hits 1-slot capacity -> ResourceExhausted.
    let resp2 = open_stream(&mut client, &SubscribeEventsRequest::default())
        .await
        .unwrap();
    let rh2 = resp2.headers().clone();
    let mut body2 = resp2.into_body();
    while body2.data().await.is_some() {}
    let tr2 = body2.trailers().await.unwrap();
    assert_eq!(
        parse_status_from_headers(&rh2, tr2.as_ref()).code,
        Code::ResourceExhausted
    );

    // 3. First stream expires after StreamLifetime -> DeadlineExceeded and frees slot.
    while body1.data().await.is_some() {}
    let tr1 = body1.trailers().await.unwrap();
    assert_eq!(
        parse_status_from_headers(&http::HeaderMap::new(), tr1.as_ref()).code,
        Code::DeadlineExceeded
    );

    // 4. Third stream succeeds because slot was released, then forced shutdown returns DeadlineExceeded.
    let resp3 = open_stream(&mut client, &SubscribeEventsRequest::default())
        .await
        .unwrap();
    let mut body3 = resp3.into_body();
    let chunk3 = body3.data().await.unwrap().unwrap();
    assert!(chunk3.len() >= GRPC_FRAME_HEADER_LEN);

    let shut_err = srv.shutdown(Duration::from_millis(50)).await;
    assert_eq!(shut_err, Err(ShutdownError::DeadlineExceeded));
    // Subsequent shutdown returns the same persisted terminal error.
    assert_eq!(
        srv.shutdown(Duration::from_secs(1)).await,
        Err(ShutdownError::DeadlineExceeded)
    );
    bus.close();
    let _ = handle.await;
}

#[tokio::test]
async fn login_limiter_principal_isolation_and_shared_account_budget() {
    let backend = Arc::new(MockBackend::default());
    let q_cfg = noxa_query::ServerConfigOptions {
        max_login_failures: 2,
        ..noxa_query::ServerConfigOptions::default()
    };
    let limiter = noxa_query::Server::with_options(
        q_cfg,
        Some(Arc::clone(&backend) as Arc<dyn QueryBackend>),
    );
    let srv = Server::new(
        "127.0.0.1:12338",
        Some(Arc::clone(&backend) as Arc<dyn QueryBackend>),
        None,
        Some(Arc::clone(&limiter) as Arc<dyn LoginLimiter>),
    );
    let qb = Arc::clone(&backend) as Arc<dyn QueryBackend>;

    // Two failures for admin-uid lock admin-uid, not other-admin.
    for _ in 0..2 {
        let st = srv
            .authenticate_role_integration(&qb, "admin-uid", "wrong", "127.0.0.1")
            .await
            .unwrap_err();
        assert_eq!(st.code, Code::Unauthenticated);
    }
    assert!(
        srv.authenticate_role_integration(&qb, "other-admin", "pw", "127.0.0.1")
            .await
            .is_ok()
    );
    assert_eq!(
        srv.authenticate_role_integration(&qb, "admin-uid", "pw", "127.0.0.1")
            .await
            .unwrap_err()
            .code,
        Code::ResourceExhausted
    );

    // Shared AccountPasswordScope across transports (SSH + gRPC).
    assert_eq!(
        srv.authenticate_role_integration(&qb, "integration", "wrong", "127.0.0.1")
            .await
            .unwrap_err()
            .code,
        Code::Unauthenticated
    );
    let ssh_scope = login_failure_scope("ssh", "integration");
    let acct_scope = account_password_scope("integration");
    let attempt = limiter
        .reserve_login_attempt(&[&ssh_scope, &acct_scope])
        .unwrap();
    attempt.fail();
    assert_eq!(
        srv.authenticate_role_integration(&qb, "integration", "pw", "127.0.0.1")
            .await
            .unwrap_err()
            .code,
        Code::ResourceExhausted
    );
}

#[test]
fn validate_loopback_addr_port_bounds_and_ipv4_mapped_loopback() {
    assert!(validate_loopback_addr("127.0.0.1:70000").is_err());
    assert!(validate_loopback_addr("localhost:65536").is_err());
    assert!(validate_loopback_addr("127.0.0.1:65535").is_ok());
    assert!(validate_loopback_addr("[::ffff:127.0.0.1]:12338").is_ok());
    assert!(validate_loopback_addr("[::ffff:192.0.2.1]:12338").is_err());
}

#[tokio::test]
async fn idle_subscription_client_rst_stream_immediately_frees_stream_quota() {
    let backend = Arc::new(MockBackend::default());
    let opts = ServerOptions {
        max_role_streams: 1,
        max_role_streams_per_account: 1,
        stream_lifetime: Duration::from_secs(3600),
        ..ServerOptions::default()
    };
    let (addr, srv, bus, _limiter, handle) = start_grpc(Arc::clone(&backend), opts).await;
    let mut client = dial_h2(addr).await;
    let auth = basic_header("admin-uid", "pw");

    let open_stream = |c: &mut h2::client::SendRequest<bytes::Bytes>| {
        let frame = encode_grpc_frame(
            &SubscribeEventsRequest::default(),
            MAX_RECEIVE_MESSAGE_BYTES,
        )
        .unwrap();
        let request = http::Request::builder()
            .method("POST")
            .uri(format!("http://127.0.0.1{EVENTS_SUBSCRIBE}"))
            .header("content-type", "application/grpc")
            .header("te", "trailers")
            .header(MODEL_HEADER, "roles-v1")
            .header("authorization", auth.as_str())
            .body(())
            .unwrap();
        let (resp_fut, mut send_s) = c.send_request(request, false).unwrap();
        send_s.send_data(frame, true).unwrap();
        resp_fut
    };

    // Open stream 1 and read initial snapshot so the stream is idle.
    let resp1 = open_stream(&mut client).await.unwrap();
    let mut body1 = resp1.into_body();
    let first_chunk = body1.data().await.unwrap().unwrap();
    let _ = body1.flow_control().release_capacity(first_chunk.len());

    // Dropping the RecvStream sends RST_STREAM(CANCEL) to the server.
    drop(body1);

    // Retry briefly until RST_STREAM is processed on the server; must succeed
    // well under 1s (not wait 1 hour for stream_lifetime).
    let mut reopened = false;
    for _ in 0..40 {
        let resp2 = open_stream(&mut client).await.unwrap();
        let rh2 = resp2.headers().clone();
        let mut body2 = resp2.into_body();
        if let Some(Ok(chunk)) = body2.data().await {
            let _ = body2.flow_control().release_capacity(chunk.len());
            drop(body2);
            reopened = true;
            break;
        }
        let tr2 = body2.trailers().await.unwrap();
        assert_eq!(
            parse_status_from_headers(&rh2, tr2.as_ref()).code,
            Code::ResourceExhausted
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(
        reopened,
        "client RST_STREAM must promptly free global and per-account stream quota"
    );

    tokio::time::timeout(Duration::from_secs(2), srv.shutdown(Duration::from_secs(1)))
        .await
        .expect("shutdown should drain cleanly after RST_STREAM")
        .unwrap();
    bus.close();
    let _ = handle.await;
}

#[tokio::test]
async fn panicking_backend_returns_grpc_internal_status_13() {
    struct PanickingBackend {
        panic_on_auth: AtomicBool,
        panic_on_read: AtomicBool,
    }

    #[async_trait]
    impl RoleIntegrationBackend for PanickingBackend {
        fn role_integrations_enabled(&self) -> bool {
            true
        }

        async fn authenticate_integration(
            &self,
            _identifier: &str,
            _password: &str,
            _remote_ip: &str,
        ) -> Result<IntegrationPrincipal, BackendError> {
            if self.panic_on_auth.load(Ordering::SeqCst) {
                panic!("secret-auth-panic-value");
            }
            Ok(IntegrationPrincipal::default())
        }

        async fn with_integration_snapshot<'a>(
            &'a self,
            _principal: &'a IntegrationPrincipal,
            deliver: DeliverFn<'a, TreeSnapshot>,
        ) -> Result<(), BackendError> {
            if self.panic_on_read.load(Ordering::SeqCst) {
                panic!("secret-read-panic-value");
            }
            deliver(TreeSnapshot::default()).await
        }
    }

    impl QueryBackend for PanickingBackend {}

    let backend = Arc::new(PanickingBackend {
        panic_on_auth: AtomicBool::new(true),
        panic_on_read: AtomicBool::new(false),
    });
    let (addr, srv, bus, _limiter, handle) =
        start_grpc(Arc::clone(&backend), ServerOptions::default()).await;
    let mut client = dial_h2(addr).await;
    let auth = basic_header("admin-uid", "pw");

    // 1. Panic during authentication -> gRPC status 13 (Internal) / "internal error".
    let (_, _, st_auth) = call_grpc_unary(
        &mut client,
        CONTROL_LIST_CHANNELS,
        &[(MODEL_HEADER, "roles-v1"), ("authorization", auth.as_str())],
        &ListChannelsRequest::default(),
    )
    .await
    .expect("panic must return gRPC response instead of RST_STREAM");
    assert_eq!(st_auth.code, Code::Internal);
    assert_eq!(st_auth.message, "internal error");

    // 2. Panic during unary handler -> gRPC status 13 (Internal) / "internal error".
    backend.panic_on_auth.store(false, Ordering::SeqCst);
    backend.panic_on_read.store(true, Ordering::SeqCst);
    let (_, _, st_read) = call_grpc_unary(
        &mut client,
        CONTROL_LIST_CHANNELS,
        &[(MODEL_HEADER, "roles-v1"), ("authorization", auth.as_str())],
        &ListChannelsRequest::default(),
    )
    .await
    .expect("handler panic must return gRPC response instead of RST_STREAM");
    assert_eq!(st_read.code, Code::Internal);
    assert_eq!(st_read.message, "internal error");

    // 3. Server remains healthy after panics.
    backend.panic_on_read.store(false, Ordering::SeqCst);
    let (_, _, st_ok) = call_grpc_unary(
        &mut client,
        CONTROL_LIST_CHANNELS,
        &[(MODEL_HEADER, "roles-v1"), ("authorization", auth.as_str())],
        &ListChannelsRequest::default(),
    )
    .await
    .unwrap();
    assert_eq!(st_ok.code, Code::Ok);

    srv.shutdown(Duration::from_secs(1)).await.unwrap();
    bus.close();
    let _ = handle.await;
}

#[tokio::test]
async fn slowloris_body_timeout_and_grpc_timeout_propagation() {
    struct SlowAuthBackend {
        auth_delay: Mutex<Duration>,
        read_calls: AtomicUsize,
    }

    #[async_trait]
    impl RoleIntegrationBackend for SlowAuthBackend {
        fn role_integrations_enabled(&self) -> bool {
            true
        }

        async fn authenticate_integration(
            &self,
            _identifier: &str,
            _password: &str,
            _remote_ip: &str,
        ) -> Result<IntegrationPrincipal, BackendError> {
            let d = *self.auth_delay.lock().unwrap();
            if !d.is_zero() {
                tokio::time::sleep(d).await;
            }
            Ok(IntegrationPrincipal::default())
        }

        async fn with_integration_snapshot<'a>(
            &'a self,
            _principal: &'a IntegrationPrincipal,
            deliver: DeliverFn<'a, TreeSnapshot>,
        ) -> Result<(), BackendError> {
            self.read_calls.fetch_add(1, Ordering::SeqCst);
            deliver(TreeSnapshot::default()).await
        }
    }

    #[async_trait]
    impl RoleEventBackend for SlowAuthBackend {
        async fn with_integration_event<'a>(
            &'a self,
            _principal: &'a IntegrationPrincipal,
            _event: noxa_eventbus::Event,
            deliver: DeliverFn<'a, IntegrationEvent>,
        ) -> Result<(), BackendError> {
            deliver(IntegrationEvent::default()).await
        }
    }

    impl QueryBackend for SlowAuthBackend {
        fn role_events(&self) -> Option<&dyn RoleEventBackend> {
            Some(self)
        }
    }

    let backend = Arc::new(SlowAuthBackend {
        auth_delay: Mutex::new(Duration::ZERO),
        read_calls: AtomicUsize::new(0),
    });
    let opts = ServerOptions {
        body_read_timeout: Duration::from_millis(150),
        stream_lifetime: Duration::from_secs(3600),
        ..ServerOptions::default()
    };
    let (addr, srv, bus, _limiter, handle) = start_grpc(Arc::clone(&backend), opts).await;
    let mut client = dial_h2(addr).await;
    let auth = basic_header("admin-uid", "pw");

    // 1. Slowloris body without grpc-timeout: send headers with end_of_stream=false and stall.
    let slow_req = http::Request::builder()
        .method("POST")
        .uri(format!("http://127.0.0.1{CONTROL_LIST_CHANNELS}"))
        .header("content-type", "application/grpc")
        .header("te", "trailers")
        .header(MODEL_HEADER, "roles-v1")
        .header("authorization", auth.as_str())
        .body(())
        .unwrap();
    let (slow_resp_fut, _stalled_send) = client.send_request(slow_req, false).unwrap();
    let slow_resp = tokio::time::timeout(Duration::from_secs(2), slow_resp_fut)
        .await
        .expect("Slowloris request must time out")
        .unwrap();
    let slow_headers = slow_resp.headers().clone();
    let mut slow_body = slow_resp.into_body();
    while slow_body.data().await.is_some() {}
    let slow_trailers = slow_body.trailers().await.unwrap();
    assert_eq!(
        parse_status_from_headers(&slow_headers, slow_trailers.as_ref()).code,
        Code::DeadlineExceeded
    );

    // 2. Slow auth + tight grpc-timeout expires before handler starts.
    *backend.auth_delay.lock().unwrap() = Duration::from_millis(300);
    let (_, _, st_auth_timeout) = call_grpc_unary(
        &mut client,
        CONTROL_LIST_CHANNELS,
        &[
            (MODEL_HEADER, "roles-v1"),
            ("authorization", auth.as_str()),
            ("grpc-timeout", "100m"),
        ],
        &ListChannelsRequest::default(),
    )
    .await
    .unwrap();
    assert_eq!(st_auth_timeout.code, Code::DeadlineExceeded);
    assert_eq!(
        backend.read_calls.load(Ordering::SeqCst),
        0,
        "expired grpc-timeout during auth must not invoke handler"
    );

    // 3. Events/Subscribe honors grpc-timeout < stream_lifetime (1 hour).
    *backend.auth_delay.lock().unwrap() = Duration::ZERO;
    let frame = encode_grpc_frame(
        &SubscribeEventsRequest::default(),
        MAX_RECEIVE_MESSAGE_BYTES,
    )
    .unwrap();
    let sub_req = http::Request::builder()
        .method("POST")
        .uri(format!("http://127.0.0.1{EVENTS_SUBSCRIBE}"))
        .header("content-type", "application/grpc")
        .header("te", "trailers")
        .header(MODEL_HEADER, "roles-v1")
        .header("authorization", auth.as_str())
        .header("grpc-timeout", "200m")
        .body(())
        .unwrap();
    let (sub_resp_fut, mut sub_send) = client.send_request(sub_req, false).unwrap();
    sub_send.send_data(frame, true).unwrap();
    let sub_resp = sub_resp_fut.await.unwrap();
    let mut sub_body = sub_resp.into_body();
    let ended_status = tokio::time::timeout(Duration::from_secs(2), async {
        while let Some(Ok(chunk)) = sub_body.data().await {
            let _ = sub_body.flow_control().release_capacity(chunk.len());
        }
        let tr = sub_body.trailers().await.unwrap();
        parse_status_from_headers(&http::HeaderMap::new(), tr.as_ref())
    })
    .await
    .expect("Events/Subscribe must respect grpc-timeout");
    assert_eq!(ended_status.code, Code::DeadlineExceeded);

    srv.shutdown(Duration::from_secs(1)).await.unwrap();
    bus.close();
    let _ = handle.await;
}

#[tokio::test]
async fn protected_unary_read_holds_lease_through_http2_delivery() {
    struct LargeSnapshotBackend {
        lease_released: Arc<AtomicBool>,
    }

    #[async_trait]
    impl RoleIntegrationBackend for LargeSnapshotBackend {
        fn role_integrations_enabled(&self) -> bool {
            true
        }

        async fn authenticate_integration(
            &self,
            _identifier: &str,
            _password: &str,
            _remote_ip: &str,
        ) -> Result<IntegrationPrincipal, BackendError> {
            Ok(IntegrationPrincipal::default())
        }

        async fn with_integration_snapshot<'a>(
            &'a self,
            _principal: &'a IntegrationPrincipal,
            deliver: DeliverFn<'a, TreeSnapshot>,
        ) -> Result<(), BackendError> {
            // Produce >100 KiB response so HTTP/2's 65535-byte default initial
            // stream flow-control window pauses send_data until the client reads
            // and sends WINDOW_UPDATE.
            let name = "x".repeat(1024);
            let channels = (1..=120)
                .map(|id| ChannelNode {
                    channel: Channel {
                        channel_id: id,
                        name: format!("{name}-{id}"),
                        ..Default::default()
                    },
                    ..Default::default()
                })
                .collect();
            let res = deliver(TreeSnapshot {
                root_channels: channels,
                ..Default::default()
            })
            .await;
            self.lease_released.store(true, Ordering::SeqCst);
            res
        }
    }

    impl QueryBackend for LargeSnapshotBackend {}

    let lease_released = Arc::new(AtomicBool::new(false));
    let backend = Arc::new(LargeSnapshotBackend {
        lease_released: Arc::clone(&lease_released),
    });
    let (addr, srv, bus, _limiter, handle) =
        start_grpc(Arc::clone(&backend), ServerOptions::default()).await;
    let mut client = dial_h2(addr).await;
    let auth = basic_header("admin-uid", "pw");

    let frame =
        encode_grpc_frame(&ListChannelsRequest::default(), MAX_RECEIVE_MESSAGE_BYTES).unwrap();
    let req = http::Request::builder()
        .method("POST")
        .uri(format!("http://127.0.0.1{CONTROL_LIST_CHANNELS}"))
        .header("content-type", "application/grpc")
        .header("te", "trailers")
        .header(MODEL_HEADER, "roles-v1")
        .header("authorization", auth.as_str())
        .body(())
        .unwrap();
    let (resp_fut, mut send_s) = client.send_request(req, false).unwrap();
    send_s.send_data(frame, true).unwrap();

    let resp = resp_fut.await.unwrap();
    let mut body = resp.into_body();
    let first = body.data().await.unwrap().unwrap();
    assert!(!first.is_empty());
    // Before we release HTTP/2 flow-control window for the >100 KiB payload,
    // the server's deliver callback MUST still be holding the policy lease!
    assert!(
        !lease_released.load(Ordering::SeqCst),
        "backend policy lease must stay held while HTTP/2 response delivery is in progress"
    );

    let mut total_bytes = first.len();
    body.flow_control().release_capacity(first.len()).unwrap();
    while let Some(chunk) = body.data().await {
        let c = chunk.unwrap();
        total_bytes += c.len();
        body.flow_control().release_capacity(c.len()).unwrap();
    }
    let tr = body.trailers().await.unwrap();
    assert_eq!(
        parse_status_from_headers(&http::HeaderMap::new(), tr.as_ref()).code,
        Code::Ok
    );
    assert!(total_bytes > 100_000);
    // Give the server task a moment to finish after trailers flush.
    for _ in 0..40 {
        if lease_released.load(Ordering::SeqCst) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(lease_released.load(Ordering::SeqCst));

    srv.shutdown(Duration::from_secs(1)).await.unwrap();
    bus.close();
    let _ = handle.await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_shutdown_callers_drain_cleanly_without_hanging() {
    let backend = Arc::new(MockBackend::default());
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    {
        let mut st = backend.mu.lock().unwrap();
        st.read_entered = Some(Arc::clone(&entered));
        st.block_read = Some(Arc::clone(&release));
    }
    let (addr, srv, bus, _limiter, handle) =
        start_grpc(Arc::clone(&backend), ServerOptions::default()).await;
    let mut client = dial_h2(addr).await;
    let auth = basic_header("admin-uid", "pw");

    let wait_entered = entered.notified();
    tokio::pin!(wait_entered);
    wait_entered.as_mut().enable();
    let call_task = tokio::spawn(async move {
        call_grpc_unary(
            &mut client,
            CONTROL_LIST_CHANNELS,
            &[(MODEL_HEADER, "roles-v1"), ("authorization", auth.as_str())],
            &ListChannelsRequest::default(),
        )
        .await
    });
    tokio::time::timeout(Duration::from_secs(2), wait_entered)
        .await
        .expect("backend entered");

    // Launch 6 concurrent shutdown() callers, then release the active RPC so
    // graceful drain succeeds cleanly for every caller.
    let mut shut_tasks = Vec::new();
    for _ in 0..6 {
        let s = Arc::clone(&srv);
        shut_tasks.push(tokio::spawn(async move {
            s.shutdown(Duration::from_secs(2)).await
        }));
    }
    tokio::time::sleep(Duration::from_millis(30)).await;
    release.notify_waiters();

    for t in shut_tasks {
        let res = tokio::time::timeout(Duration::from_secs(2), t)
            .await
            .expect("concurrent shutdown must not hang")
            .unwrap();
        assert_eq!(res, Ok(()));
    }
    let (_, _, st) = call_task.await.unwrap().unwrap();
    assert_eq!(st.code, Code::Ok);

    bus.close();
    let _ = handle.await;
}
