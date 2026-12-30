use std::collections::HashMap;
use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;

use async_trait::async_trait;
use ipnet::IpNet;
use noxa_auth::{
    INTEGRATION_SCOPES, IntegrationPrincipal, SCOPE_SERVER_READ, account_password_scope,
    login_failure_scope,
};
use noxa_authorization::{
    Capability, ChannelChangeKind, MemberIdentity, MemberPage, MemberQuery, Reason, Role,
    RoleChange, RoleChangeKind, RoleDecision, RolePolicy,
};
use noxa_broadcast::{ChannelNode, ClientInfo, TreeSnapshot};
use noxa_gocompat_time::Time;
use noxa_metrics::Metrics;
use noxa_netproto::{
    AccessCheck, AccessCheckResult, AuditEntry, AuditLog, AuditLogResponse, BAN_SAVED, BanEntry,
    BanPage, BanQuery, ChatFilterResponse, ChatFilterSet, ClientInfoResponse, ComplaintClear,
    ComplaintClearResult, ComplaintEntry, ComplaintPage, ComplaintPageEntry, ComplaintQuery,
    CustomMetadataChange, CustomMetadataEntry, CustomMetadataPage, CustomMetadataQuery,
    CustomMetadataResult, DeviceInfo, IngressShieldSet, IngressShieldStatus,
    IntegrationDeviceRequest, IntegrationDeviceResult, IntegrationScopes, IntegrationScopesQuery,
    IntegrationScopesSet, MAX_CHAT_FILTER_LIST_BYTES, MAX_SERVER_BROADCAST_BYTES,
    MEDIA_E2EE_REASON_CHANNEL_FULL, MediaLimits, MediaLimitsChanged, MediaLimitsSaved, MemberBan,
    MemberBanResult, MemberDisconnect, MemberDisconnectResult, MemberKick, MemberKickResult,
    MemberVoiceSet, MemberVoiceState, MessageBulkDelete, MessageBulkDeleteResult, MoveClient,
    RoleChangeResult, RoleChannelChange, RoleChannelQuery, RoleChannelResult, RoleChannelSettings,
    RoleChannelState, RoleState, RulesInspection, ServerBroadcast, ServerBroadcastResult,
    ServerConfig, ServerInfoResponse, ServerTextResult, ServerTextSet,
};
use noxa_query::{
    BackendError, COMMAND_SCOPES, DeliverFn, ERR_INVALID_PARAMETER, ERR_TOO_MANY_CONNECTIONS,
    HostKey, MAX_INTEGRATION_RESPONSE_BYTES, MAX_SSH_CHANNELS_PER_CONN,
    MAX_SSH_HANDSHAKES_PER_SOURCE, QueryBackend, ROLE_HELP_TEXT, RoleAuditBackend,
    RoleBanInspectionBackend, RoleBotBackend, RoleBroadcastBackend, RoleChannelBackend,
    RoleComplaintBackend, RoleConfigBackend, RoleCustomMetadataBackend, RoleDeviceBackend,
    RoleFilterBackend, RoleIngressShieldBackend, RoleInspectionBackend, RoleIntegrationBackend,
    RoleManagementBackend, RoleMediaLimitsBackend, RoleMemberDisconnectBackend,
    RoleMemberMoveBackend, RoleMemberRemovalBackend, RoleMetadataBackend, RoleRulesBackend,
    RoleTextBackend, RoleVoiceModerationBackend, Server, ServerConfigOptions, Session,
    SshQuotaTracker, SshServer, apply_ssh_env, command_allowed_by_scope, command_scope, error_line,
    escape, load_or_create_host_key, parse_command, unescape,
};
use noxa_state::Channel;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};

fn wire_encode_str<T: noxa_netproto::WireEncode>(v: &T) -> String {
    let mut out = Vec::new();
    v.wire_encode(&mut out).unwrap();
    String::from_utf8(out).unwrap()
}

fn wire_decode_str<T: noxa_netproto::WireDecode + Default>(s: &str) -> T {
    let mut v = T::default();
    v.wire_decode(s.as_bytes()).unwrap();
    v
}

#[derive(Default)]
struct FullMockBackend {
    mu: Mutex<MockState>,
    auth_calls: AtomicUsize,
    read_calls: AtomicUsize,
}

struct MockState {
    enabled: bool,
    users: HashMap<String, (String, bool, Option<Vec<String>>)>,
    hidden: bool,
    denied: bool,
    oversized: bool,
    err: Option<BackendError>,
    role_channel_id: i64,
    last_role_change: Option<RoleChange>,
    role_changes: usize,
    last_channel_change: Option<RoleChannelChange>,
    channel_changes: usize,
    last_voice: Option<MemberVoiceSet>,
    last_move: Option<MoveClient>,
    last_disconnect: Option<MemberDisconnect>,
    last_kick: Option<MemberKick>,
    last_ban: Option<MemberBan>,
    ban_persistence: String,
    last_ban_query: Option<BanQuery>,
    last_audit: Option<AuditLog>,
    last_complaint_query: Option<ComplaintQuery>,
    last_complaint_clear: Option<ComplaintClear>,
    complaint_clears: usize,
    last_config: Option<ServerConfig>,
    media_limits: MediaLimitsChanged,
    broadcasts: Vec<String>,
    shield_override: String,
    custom_calls: usize,
    filter_calls: usize,
    text_calls: usize,
    bulk_delete_calls: usize,
}

impl Default for MockState {
    fn default() -> Self {
        let mut users = HashMap::new();
        users.insert("integration".into(), ("pw".into(), true, None));
        users.insert("admin-uid".into(), ("pw".into(), true, None));
        users.insert("user-uid".into(), ("pw".into(), false, None));
        users.insert(
            "scoped-uid".into(),
            ("pw".into(), true, Some(vec![SCOPE_SERVER_READ.into()])),
        );
        Self {
            enabled: true,
            users,
            hidden: false,
            denied: false,
            oversized: false,
            err: None,
            role_channel_id: 0,
            last_role_change: None,
            role_changes: 0,
            last_channel_change: None,
            channel_changes: 0,
            last_voice: None,
            last_move: None,
            last_disconnect: None,
            last_kick: None,
            last_ban: None,
            ban_persistence: BAN_SAVED.into(),
            last_ban_query: None,
            last_audit: None,
            last_complaint_query: None,
            last_complaint_clear: None,
            complaint_clears: 0,
            last_config: None,
            media_limits: MediaLimitsChanged {
                revision: 3,
                limits: MediaLimits {
                    video_max_bitrate: 800_000,
                    video_max_width: 1280,
                    video_max_height: 720,
                },
            },
            broadcasts: Vec::new(),
            shield_override: "auto".into(),
            custom_calls: 0,
            filter_calls: 0,
            text_calls: 0,
            bulk_delete_calls: 0,
        }
    }
}

#[async_trait]
impl RoleIntegrationBackend for FullMockBackend {
    fn role_integrations_enabled(&self) -> bool {
        self.mu.lock().unwrap().enabled
    }

    async fn authenticate_integration(
        &self,
        identifier: &str,
        password: &str,
        _remote_ip: &str,
    ) -> Result<IntegrationPrincipal, BackendError> {
        self.auth_calls.fetch_add(1, Ordering::SeqCst);
        let st = self.mu.lock().unwrap();
        let Some((pw, enabled, _scopes)) = st.users.get(identifier) else {
            return Err(BackendError::IntegrationDenied);
        };
        if !enabled || pw != password {
            return Err(BackendError::IntegrationDenied);
        }
        Ok(IntegrationPrincipal::default())
    }

    async fn with_integration_snapshot<'a>(
        &'a self,
        _principal: &'a IntegrationPrincipal,
        deliver: DeliverFn<'a, TreeSnapshot>,
    ) -> Result<(), BackendError> {
        self.read_calls.fetch_add(1, Ordering::SeqCst);
        let snapshot = {
            let st = self.mu.lock().unwrap();
            if st.denied {
                return Err(BackendError::IntegrationDenied);
            }
            let mut snap = TreeSnapshot::default();
            if !st.hidden {
                let mut name = "visible child".to_string();
                if st.oversized {
                    const ROW_WITHOUT_NAME: &str =
                        "cid=2 pid=0 channel_name= channel_type=0 total_clients=1\n";
                    name = "x".repeat(MAX_INTEGRATION_RESPONSE_BYTES - ROW_WITHOUT_NAME.len());
                }
                snap.root_channels.push(ChannelNode {
                    channel: Channel {
                        channel_id: 2,
                        parent_id: 0,
                        name,
                        topic: "safe topic".into(),
                        client_count: 1,
                        ..Default::default()
                    },
                    children: Vec::new(),
                    clients: vec![ClientInfo {
                        client_id: "c-visible".into(),
                        nickname: "member".into(),
                        channel_id: 2,
                        ..Default::default()
                    }],
                    access: None,
                });
            }
            snap
        };
        deliver(snapshot).await
    }
}

#[async_trait]
impl RoleManagementBackend for FullMockBackend {
    async fn with_integration_role_state<'a>(
        &'a self,
        _principal: &'a IntegrationPrincipal,
        channel_id: i64,
        deliver: DeliverFn<'a, RoleState>,
    ) -> Result<(), BackendError> {
        self.mu.lock().unwrap().role_channel_id = channel_id;
        let state = RoleState {
            policy: RolePolicy {
                revision: 7,
                roles: vec![Role {
                    id: 10,
                    name: "@everyone".into(),
                    ..Default::default()
                }],
                ..Default::default()
            },
            ..Default::default()
        };
        deliver(state).await
    }

    async fn change_integration_roles(
        &self,
        _principal: &IntegrationPrincipal,
        change: RoleChange,
    ) -> Result<RoleChangeResult, BackendError> {
        let mut st = self.mu.lock().unwrap();
        st.last_role_change = Some(change);
        st.role_changes += 1;
        if let Some(err) = st.err.clone() {
            return Err(err);
        }
        Ok(RoleChangeResult {
            revision: 8,
            created_role_id: 50,
            enforcement_pending: true,
        })
    }
}

#[async_trait]
impl RoleInspectionBackend for FullMockBackend {
    async fn with_integration_role_members<'a>(
        &'a self,
        _principal: &'a IntegrationPrincipal,
        _query: MemberQuery,
        deliver: DeliverFn<'a, MemberPage>,
    ) -> Result<(), BackendError> {
        if let Some(err) = self.mu.lock().unwrap().err.clone() {
            return Err(err);
        }
        deliver(MemberPage {
            revision: 7,
            entries: vec![MemberIdentity {
                user_id: 99,
                nickname: "Protected owner".into(),
                manageable: false,
                ..Default::default()
            }],
            more: true,
        })
        .await
    }

    async fn with_integration_access_check<'a>(
        &'a self,
        _principal: &'a IntegrationPrincipal,
        _check: AccessCheck,
        deliver: DeliverFn<'a, AccessCheckResult>,
    ) -> Result<(), BackendError> {
        if let Some(err) = self.mu.lock().unwrap().err.clone() {
            return Err(err);
        }
        deliver(AccessCheckResult {
            decision: RoleDecision {
                allowed: true,
                reason: Reason::Owner,
                role_ids: Vec::new(),
                channel_id: 0,
                requirement: None,
                revision: 7,
            },
            can_manage_member: false,
        })
        .await
    }
}

#[async_trait]
impl RoleChannelBackend for FullMockBackend {
    async fn with_integration_channel_state<'a>(
        &'a self,
        _principal: &'a IntegrationPrincipal,
        query: RoleChannelQuery,
        deliver: DeliverFn<'a, RoleChannelState>,
    ) -> Result<(), BackendError> {
        deliver(RoleChannelState {
            revision: 7,
            channel_id: query.channel_id,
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
        st.channel_changes += 1;
        if let Some(err) = st.err.clone() {
            return Err(err);
        }
        Ok(RoleChannelResult {
            revision: 8,
            channel_id: 12,
            enforcement_pending: true,
        })
    }
}

#[async_trait]
impl RoleVoiceModerationBackend for FullMockBackend {
    async fn set_integration_member_voice(
        &self,
        _principal: &IntegrationPrincipal,
        request: MemberVoiceSet,
    ) -> Result<MemberVoiceState, BackendError> {
        let mut st = self.mu.lock().unwrap();
        st.last_voice = Some(request.clone());
        Ok(MemberVoiceState {
            revision: 12,
            client_id: request.client_id,
            channel_id: request.channel_id,
            muted: request.muted.unwrap_or(false),
            deafened: request.deafened.unwrap_or(false),
        })
    }
}

#[async_trait]
impl RoleMemberMoveBackend for FullMockBackend {
    async fn move_integration_member(
        &self,
        _principal: &IntegrationPrincipal,
        request: MoveClient,
    ) -> Result<(), BackendError> {
        let mut st = self.mu.lock().unwrap();
        st.last_move = Some(request);
        if let Some(err) = st.err.clone() {
            return Err(err);
        }
        Ok(())
    }
}

#[async_trait]
impl RoleMemberDisconnectBackend for FullMockBackend {
    async fn disconnect_integration_member(
        &self,
        _principal: &IntegrationPrincipal,
        request: MemberDisconnect,
    ) -> Result<MemberDisconnectResult, BackendError> {
        let mut st = self.mu.lock().unwrap();
        st.last_disconnect = Some(request.clone());
        if let Some(err) = st.err.clone() {
            return Err(err);
        }
        Ok(MemberDisconnectResult {
            client_id: request.client_id,
            channel_id: request.channel_id,
        })
    }
}

#[async_trait]
impl RoleMemberRemovalBackend for FullMockBackend {
    async fn kick_integration_member(
        &self,
        _principal: &IntegrationPrincipal,
        request: MemberKick,
    ) -> Result<MemberKickResult, BackendError> {
        let mut st = self.mu.lock().unwrap();
        if let Some(err) = st.err.clone() {
            return Err(err);
        }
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
        if let Some(err) = st.err.clone() {
            return Err(err);
        }
        st.last_ban = Some(request);
        Ok(MemberBanResult {
            unique_id: "canonical-member".into(),
            persistence: st.ban_persistence.clone(),
            expires_at: 0,
            cleanup_pending: true,
        })
    }
}

#[async_trait]
impl RoleBanInspectionBackend for FullMockBackend {
    async fn with_integration_bans<'a>(
        &'a self,
        _principal: &'a IntegrationPrincipal,
        query: BanQuery,
        deliver: DeliverFn<'a, BanPage>,
    ) -> Result<(), BackendError> {
        {
            let mut st = self.mu.lock().unwrap();
            if let Some(err) = st.err.clone() {
                return Err(err);
            }
            st.last_ban_query = Some(query);
        }
        deliver(BanPage {
            bans: vec![BanEntry {
                id: 9,
                value: "canonical-uid".into(),
                reason: "Reason | with \\ and spaces".into(),
                created_at: 100,
                expires_at: 200,
                ..Default::default()
            }],
            next_before_id: 9,
        })
        .await
    }
}

#[async_trait]
impl RoleDeviceBackend for FullMockBackend {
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
                device_id: "dev-1".into(),
                kind: "desktop".into(),
                name: "Workstation".into(),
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
impl RoleAuditBackend for FullMockBackend {
    async fn with_integration_audit<'a>(
        &'a self,
        _principal: &'a IntegrationPrincipal,
        query: AuditLog,
        deliver: DeliverFn<'a, AuditLogResponse>,
    ) -> Result<(), BackendError> {
        {
            let mut st = self.mu.lock().unwrap();
            st.last_audit = Some(query);
            if let Some(err) = st.err.clone() {
                return Err(err);
            }
        }
        deliver(AuditLogResponse {
            entries: vec![
                AuditEntry {
                    id: 19,
                    actor: "canonical".into(),
                    action: "role_update".into(),
                    target: "role:10".into(),
                    detail: "Detail | with\nnewlines".into(),
                    created_at: 100,
                    restricted: false,
                    structured: true,
                },
                AuditEntry {
                    id: 18,
                    created_at: 99,
                    restricted: true,
                    ..Default::default()
                },
            ],
            capabilities: Vec::new(),
        })
        .await
    }
}

#[async_trait]
impl RoleComplaintBackend for FullMockBackend {
    async fn with_integration_complaints<'a>(
        &'a self,
        _principal: &'a IntegrationPrincipal,
        query: ComplaintQuery,
        deliver: DeliverFn<'a, ComplaintPage>,
    ) -> Result<(), BackendError> {
        {
            let mut st = self.mu.lock().unwrap();
            st.last_complaint_query = Some(query);
            if let Some(err) = st.err.clone() {
                return Err(err);
            }
        }
        deliver(ComplaintPage {
            entries: vec![ComplaintPageEntry {
                id: 11,
                entry: ComplaintEntry {
                    target_unique_id: "target".into(),
                    target_nickname: "Target".into(),
                    from_unique_id: "reporter".into(),
                    from_nickname: "Reporter".into(),
                    reason: "Reason | with\nnewlines".into(),
                    created_at: 100,
                },
            }],
            next_after_id: 11,
        })
        .await
    }

    async fn clear_integration_complaints(
        &self,
        _principal: &IntegrationPrincipal,
        request: ComplaintClear,
    ) -> Result<ComplaintClearResult, BackendError> {
        let mut st = self.mu.lock().unwrap();
        st.complaint_clears += 1;
        st.last_complaint_clear = Some(request);
        if let Some(err) = st.err.clone() {
            return Err(err);
        }
        let deleted = if st.complaint_clears == 1 { 2 } else { 0 };
        Ok(ComplaintClearResult { deleted })
    }
}

#[async_trait]
impl RoleMetadataBackend for FullMockBackend {
    async fn with_integration_server_info<'a>(
        &'a self,
        _principal: &'a IntegrationPrincipal,
        deliver: DeliverFn<'a, ServerInfoResponse>,
    ) -> Result<(), BackendError> {
        if let Some(err) = self.mu.lock().unwrap().err.clone() {
            return Err(err);
        }
        deliver(ServerInfoResponse {
            name: "Server | with spaces".into(),
            clients_online: 2,
            channels_online: 1,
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
        if let Some(err) = self.mu.lock().unwrap().err.clone() {
            return Err(err);
        }
        deliver(ClientInfoResponse {
            client_id: client_id.to_string(),
            nickname: "Member | name".into(),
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
        if let Some(err) = self.mu.lock().unwrap().err.clone() {
            return Err(err);
        }
        deliver(ServerConfig {
            max_clients: 25,
            ..Default::default()
        })
        .await
    }
}

#[async_trait]
impl RoleRulesBackend for FullMockBackend {
    async fn with_integration_rules<'a>(
        &'a self,
        _principal: &'a IntegrationPrincipal,
        deliver: DeliverFn<'a, RulesInspection>,
    ) -> Result<(), BackendError> {
        if let Some(err) = self.mu.lock().unwrap().err.clone() {
            return Err(err);
        }
        deliver(RulesInspection {
            text: "Rules | with\nnewlines".into(),
            hash: "wording-hash".into(),
            accepted_clients: 17,
        })
        .await
    }
}

#[async_trait]
impl RoleConfigBackend for FullMockBackend {
    async fn set_integration_server_config(
        &self,
        _principal: &IntegrationPrincipal,
        config: ServerConfig,
    ) -> Result<ServerConfig, BackendError> {
        let mut st = self.mu.lock().unwrap();
        if let Some(err) = st.err.clone() {
            return Err(err);
        }
        st.last_config = Some(config);
        Ok(config)
    }
}

#[async_trait]
impl RoleFilterBackend for FullMockBackend {
    async fn with_integration_chat_filters<'a>(
        &'a self,
        _principal: &'a IntegrationPrincipal,
        deliver: DeliverFn<'a, ChatFilterResponse>,
    ) -> Result<(), BackendError> {
        {
            let mut st = self.mu.lock().unwrap();
            st.filter_calls += 1;
            if let Some(err) = st.err.clone() {
                return Err(err);
            }
        }
        deliver(ChatFilterResponse {
            word_filter: "Words | with\nnewlines".into(),
            link_blacklist: "blocked.example".into(),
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
        let mut st = self.mu.lock().unwrap();
        st.filter_calls += 1;
        if let Some(err) = st.err.clone() {
            return Err(err);
        }
        if patch.word_filter.as_deref() != Some("")
            || patch.link_blacklist.is_some()
            || patch.link_whitelist.is_some()
        {
            return Err(BackendError::RoleInvalid);
        }
        Ok(ChatFilterResponse {
            word_filter: String::new(),
            link_blacklist: "blocked.example".into(),
            link_whitelist: String::new(),
            from_config: false,
        })
    }
}

#[async_trait]
impl RoleTextBackend for FullMockBackend {
    async fn set_integration_server_text(
        &self,
        _principal: &IntegrationPrincipal,
        request: ServerTextSet,
    ) -> Result<ServerTextResult, BackendError> {
        let mut st = self.mu.lock().unwrap();
        st.text_calls += 1;
        if let Some(err) = st.err.clone() {
            return Err(err);
        }
        let val = request.value.unwrap_or_default();
        let hash = hex_encode(&Sha256::digest(val.as_bytes()));
        Ok(ServerTextResult {
            key: request.key,
            content_hash: hash,
        })
    }
}

#[async_trait]
impl RoleBroadcastBackend for FullMockBackend {
    async fn broadcast_integration_alert(
        &self,
        _principal: &IntegrationPrincipal,
        request: ServerBroadcast,
    ) -> Result<ServerBroadcastResult, BackendError> {
        let mut st = self.mu.lock().unwrap();
        if let Some(err) = st.err.clone() {
            return Err(err);
        }
        let hash = hex_encode(&Sha256::digest(request.text.as_bytes()));
        st.broadcasts.push(request.text);
        Ok(ServerBroadcastResult { content_hash: hash })
    }
}

#[async_trait]
impl RoleIngressShieldBackend for FullMockBackend {
    async fn integration_ingress_shield(
        &self,
        _principal: &IntegrationPrincipal,
    ) -> Result<IngressShieldStatus, BackendError> {
        let st = self.mu.lock().unwrap();
        Ok(IngressShieldStatus {
            override_mode: st.shield_override.clone(),
            ..Default::default()
        })
    }

    async fn set_integration_ingress_shield(
        &self,
        _principal: &IntegrationPrincipal,
        request: IngressShieldSet,
    ) -> Result<IngressShieldStatus, BackendError> {
        let mut st = self.mu.lock().unwrap();
        st.shield_override = request.override_mode.clone();
        Ok(IngressShieldStatus {
            override_mode: request.override_mode,
            ..Default::default()
        })
    }
}

#[async_trait]
impl RoleMediaLimitsBackend for FullMockBackend {
    async fn with_integration_media_limits<'a>(
        &'a self,
        _principal: &'a IntegrationPrincipal,
        deliver: DeliverFn<'a, MediaLimitsChanged>,
    ) -> Result<(), BackendError> {
        let limits = {
            let st = self.mu.lock().unwrap();
            if let Some(err) = st.err.clone() {
                return Err(err);
            }
            st.media_limits
        };
        deliver(limits).await
    }

    async fn set_integration_media_limits(
        &self,
        _principal: &IntegrationPrincipal,
        limits: MediaLimits,
    ) -> Result<MediaLimitsSaved, BackendError> {
        let mut st = self.mu.lock().unwrap();
        if let Some(err) = st.err.clone() {
            return Err(err);
        }
        st.media_limits.revision += 1;
        st.media_limits.limits = limits;
        Ok(MediaLimitsSaved {
            revision: st.media_limits.revision,
            limits,
        })
    }
}

#[async_trait]
impl RoleCustomMetadataBackend for FullMockBackend {
    async fn with_integration_custom_metadata<'a>(
        &'a self,
        _principal: &'a IntegrationPrincipal,
        query: CustomMetadataQuery,
        deliver: DeliverFn<'a, CustomMetadataPage>,
    ) -> Result<(), BackendError> {
        {
            let mut st = self.mu.lock().unwrap();
            st.custom_calls += 1;
            if let Some(err) = st.err.clone() {
                return Err(err);
            }
        }
        deliver(CustomMetadataPage {
            unique_id: query.unique_id,
            entries: vec![CustomMetadataEntry {
                key: "key|ü".into(),
                value: "value | with\nlines".into(),
            }],
            next_after_key: "key|ü".into(),
        })
        .await
    }

    async fn change_integration_custom_metadata(
        &self,
        _principal: &IntegrationPrincipal,
        change: CustomMetadataChange,
    ) -> Result<CustomMetadataResult, BackendError> {
        let mut st = self.mu.lock().unwrap();
        st.custom_calls += 1;
        if let Some(err) = st.err.clone() {
            return Err(err);
        }
        Ok(CustomMetadataResult {
            unique_id: change.unique_id,
            key: change.key,
            deleted: change.delete,
        })
    }
}

#[async_trait]
impl RoleBotBackend for FullMockBackend {
    async fn bulk_delete_integration_messages(
        &self,
        _principal: &IntegrationPrincipal,
        request: MessageBulkDelete,
    ) -> Result<MessageBulkDeleteResult, BackendError> {
        let mut st = self.mu.lock().unwrap();
        st.bulk_delete_calls += 1;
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

impl QueryBackend for FullMockBackend {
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
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        use std::fmt::Write as _;
        let _ = write!(out, "{b:02x}");
    }
    out
}

async fn start_server(
    backend: Arc<FullMockBackend>,
    cfg: ServerConfigOptions,
) -> (SocketAddr, Arc<Server>, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = Server::with_options(cfg, Some(backend));
    let srv_bg = Arc::clone(&srv);
    let handle = tokio::spawn(async move {
        let _ = srv_bg.serve_listener(listener).await;
    });
    (addr, srv, handle)
}

async fn dial_query(
    addr: SocketAddr,
) -> (
    BufReader<tokio::net::tcp::OwnedReadHalf>,
    tokio::net::tcp::OwnedWriteHalf,
) {
    let stream = TcpStream::connect(addr).await.unwrap();
    let (r, w) = stream.into_split();
    let mut reader = BufReader::new(r);
    let mut b1 = String::new();
    reader.read_line(&mut b1).await.unwrap();
    assert!(b1.starts_with("NOXA ServerQuery"), "banner1={b1:?}");
    let mut b2 = String::new();
    reader.read_line(&mut b2).await.unwrap();
    assert!(b2.contains("help"), "banner2={b2:?}");
    (reader, w)
}

async fn send_cmd(
    reader: &mut BufReader<tokio::net::tcp::OwnedReadHalf>,
    writer: &mut tokio::net::tcp::OwnedWriteHalf,
    cmd: &str,
) -> Vec<String> {
    writer
        .write_all(format!("{cmd}\n").as_bytes())
        .await
        .unwrap();
    let mut lines = Vec::new();
    loop {
        let mut line = String::new();
        let n = reader.read_line(&mut line).await.unwrap();
        assert!(n > 0, "unexpected EOF waiting for response to {cmd}");
        let trimmed = line.trim_end_matches(['\r', '\n']).to_string();
        let done = trimmed.starts_with("error id=");
        lines.push(trimmed);
        if done {
            return lines;
        }
    }
}

#[test]
fn escape_unescape_and_parse_command() {
    for input in [
        "",
        "plain",
        "with space",
        "pipe|char",
        "slash/char",
        "back\\slash",
        "new\nline\rcarriage\ttab",
        "all of\\them|mixed /up\n",
    ] {
        assert_eq!(unescape(&escape(input)), input);
    }
    assert_eq!(escape("a b"), r"a\sb");
    assert_eq!(escape("a|b"), r"a\pb");
    assert_eq!(escape("a/b"), r"a\/b");
    assert_eq!(escape("a\\b"), r"a\\b");
    assert_eq!(escape("a\x1b]0;pwned\x07b"), "a]0;pwnedb");
    assert_eq!(escape("a\x7fb\u{009b}c"), "abc");
    assert_eq!(unescape(r"a\zb"), "azb");
    assert_eq!(unescape(r"trailing\"), r"trailing\");
    assert_eq!(unescape(r"\\s"), r"\s");
    assert_eq!(error_line(0, "ok"), "error id=0 msg=ok\n");
    assert_eq!(
        error_line(2568, "not logged in"),
        "error id=2568 msg=not\\slogged\\sin\n"
    );

    // Base64 login UID ending in '=' stays positional.
    let uid = "cHZVQTN4VW91Y0k9LzgrST0=";
    let cmd = parse_command(&format!("LOGIN {uid} secret\\spw"));
    assert_eq!(cmd.name, "login");
    assert_eq!(cmd.positional, vec![uid, "secret pw"]);

    // Non-ASCII Unicode spaces stay inside values.
    let name = "Lobby\u{00a0}EU\u{3000}x";
    let cmd = parse_command(&format!(
        "channeledit cid=5 channel_name={}\t",
        escape(name)
    ));
    assert_eq!(cmd.args.get("channel_name").map(String::as_str), Some(name));
    assert!(cmd.positional.is_empty());
}

#[test]
fn every_protected_command_has_valid_scope_and_help_entry() {
    let unprotected = [
        "login", "logout", "help", "version", "quit", "SSH:", "Other",
    ];
    for line in ROLE_HELP_TEXT.lines() {
        let Some(first) = line.split_whitespace().next() else {
            continue;
        };
        if first.contains('=') || unprotected.contains(&first) {
            continue;
        }
        let scope =
            command_scope(first).unwrap_or_else(|| panic!("command {first:?} has no scope"));
        assert!(
            INTEGRATION_SCOPES.contains(&scope),
            "command {first:?} maps to unknown scope {scope:?}"
        );
    }
    for &(name, scope) in COMMAND_SCOPES {
        assert!(INTEGRATION_SCOPES.contains(&scope));
        assert!(
            ROLE_HELP_TEXT.contains(&format!("\n{name}")) || ROLE_HELP_TEXT.starts_with(name),
            "scoped command {name:?} missing from help"
        );
        assert!(command_allowed_by_scope(
            &IntegrationPrincipal::default(),
            name
        ));
    }
    // Retired channeledit tree params must not appear in help.
    for retired in [
        "channel_needed_join_power",
        "channel_order",
        "cpid",
        "channel_inherit_permissions",
    ] {
        assert!(!ROLE_HELP_TEXT.contains(retired));
    }
}

#[test]
fn allowlist_matches_prefixes_and_unmaps_ipv4_mapped_ipv6() {
    let backend = Arc::new(FullMockBackend::default());
    let srv_all = Server::new("", Some(Arc::clone(&backend) as Arc<dyn QueryBackend>));
    assert!(srv_all.source_allowed("203.0.113.9:4000".parse().unwrap()));

    let cfg = ServerConfigOptions {
        allowed_prefixes: vec![
            "10.0.0.0/8".parse::<IpNet>().unwrap(),
            "2001:db8::/32".parse::<IpNet>().unwrap(),
        ],
        ..ServerConfigOptions::default()
    };
    let srv = Server::with_options(cfg, Some(backend));
    for (addr, want) in [
        ("10.1.2.3:4000", true),
        ("[::ffff:10.1.2.3]:4000", true),
        ("[2001:db8::7]:4000", true),
        ("192.168.1.1:4000", false),
        ("127.0.0.1:4000", false),
        ("[2001:db9::1]:4000", false),
        ("[::ffff:192.0.2.1]:4000", false),
    ] {
        assert_eq!(
            srv.source_allowed(addr.parse().unwrap()),
            want,
            "addr={addr}"
        );
    }
}

#[tokio::test]
async fn tcp_protocol_auth_lockout_metrics_allowlist_and_conn_cap() {
    // 1. Allowlist silent refusal (zero bytes, zero slots consumed).
    let backend = Arc::new(FullMockBackend::default());
    let cfg = ServerConfigOptions {
        allowed_prefixes: vec!["192.0.2.0/24".parse().unwrap()],
        max_conns: 1,
        ..ServerConfigOptions::default()
    };
    let (addr, srv, handle) = start_server(Arc::clone(&backend), cfg).await;
    for _ in 0..3 {
        let mut s = TcpStream::connect(addr).await.unwrap();
        let mut buf = Vec::new();
        let _ = s.read_to_end(&mut buf).await;
        assert!(buf.is_empty(), "refused source received {buf:?}");
    }
    assert_eq!(srv.active_connections(), 0);
    srv.close().await;
    let _ = handle.await;

    // 2. Connection cap & slot recovery + lockout + metrics.
    let cfg = ServerConfigOptions {
        max_conns: 2,
        max_login_failures: 3,
        ..ServerConfigOptions::default()
    };
    let (addr, srv, handle) = start_server(Arc::clone(&backend), cfg).await;
    let metrics = Arc::new(Metrics::new());
    srv.set_metrics(Arc::clone(&metrics) as Arc<dyn noxa_metrics::Sink>);

    let (mut r1, mut w1) = dial_query(addr).await;
    let (_r2, _w2) = dial_query(addr).await;

    // Third connection gets too many connections and closes.
    let mut s3 = TcpStream::connect(addr).await.unwrap();
    let mut line = String::new();
    let mut r3 = BufReader::new(&mut s3);
    r3.read_line(&mut line).await.unwrap();
    assert_eq!(
        line,
        error_line(ERR_TOO_MANY_CONNECTIONS, "too many connections")
    );
    let mut rest = Vec::new();
    r3.read_to_end(&mut rest).await.unwrap();
    assert!(rest.is_empty());

    // Pre-auth gating, help, version, login failures & metrics.
    let unauthed = send_cmd(&mut r1, &mut w1, "clientlist").await;
    assert_eq!(
        unauthed.last().unwrap(),
        r"error id=2568 msg=not\slogged\sin"
    );
    let help = send_cmd(&mut r1, &mut w1, "help").await;
    assert!(
        help.iter()
            .any(|l| l.contains("authorization_model=roles-v1"))
    );
    let ver = send_cmd(&mut r1, &mut w1, "version").await;
    assert!(ver[0].starts_with("version="));

    let wrong_known = send_cmd(
        &mut r1,
        &mut w1,
        "login admin-uid wrong authorization_model=roles-v1",
    )
    .await;
    let wrong_unknown = send_cmd(
        &mut r1,
        &mut w1,
        "login ghost-uid wrong authorization_model=roles-v1",
    )
    .await;
    assert_eq!(wrong_known.last(), wrong_unknown.last());
    assert!(wrong_known.last().unwrap().starts_with("error id=520 "));
    let non_integration = send_cmd(
        &mut r1,
        &mut w1,
        "login user-uid pw authorization_model=roles-v1",
    )
    .await;
    assert!(non_integration.last().unwrap().starts_with("error id=520 "));

    // After 3 failures from source, locked out even with valid credentials.
    let locked = send_cmd(
        &mut r1,
        &mut w1,
        "login admin-uid pw authorization_model=roles-v1",
    )
    .await;
    assert!(
        locked
            .last()
            .unwrap()
            .contains(r"too\smany\sfailed\slogins")
    );
    let scrape = metrics.handle_scrape(Some("text/plain"));
    assert!(scrape.body.contains("noxa_auth_failures_total"));

    // Quit frees slot.
    let q = send_cmd(&mut r1, &mut w1, "quit").await;
    assert_eq!(q.last().unwrap(), "error id=0 msg=ok");
    let mut eof = Vec::new();
    r1.read_to_end(&mut eof).await.unwrap();
    assert!(eof.is_empty());

    srv.close().await;
    let _ = handle.await;
}

#[tokio::test]
async fn tcp_all_roles_v1_commands_and_strict_validation() {
    let backend = Arc::new(FullMockBackend::default());
    let (addr, srv, handle) =
        start_server(Arc::clone(&backend), ServerConfigOptions::default()).await;
    let (mut r, mut w) = dial_query(addr).await;

    // Authorization model required before auth; incompatible retry clears session.
    let ok_login = send_cmd(
        &mut r,
        &mut w,
        "login integration pw authorization_model=roles-v1",
    )
    .await;
    assert_eq!(ok_login[0], "authorization_model=roles-v1");
    assert_eq!(ok_login[1], "error id=0 msg=ok");
    let before_auth = backend.auth_calls.load(Ordering::SeqCst);
    let bad_login = send_cmd(&mut r, &mut w, "login integration pw").await;
    assert!(bad_login.last().unwrap().contains("roles-v1"));
    assert_eq!(backend.auth_calls.load(Ordering::SeqCst), before_auth);
    let after_bad = send_cmd(&mut r, &mut w, "channellist").await;
    assert!(after_bad.last().unwrap().contains(r"not\slogged\sin"));

    // Re-login cleanly.
    let ok = send_cmd(
        &mut r,
        &mut w,
        "login integration pw authorization_model=roles-v1",
    )
    .await;
    assert_eq!(ok.last().unwrap(), "error id=0 msg=ok");

    // Snapshot reads + exact golden format.
    let cl = send_cmd(&mut r, &mut w, "clientlist").await;
    assert_eq!(
        cl,
        vec![
            "clid=c-visible client_unique_identifier= client_nickname=member cid=2",
            "error id=0 msg=ok",
        ]
    );
    let chl = send_cmd(&mut r, &mut w, "channellist").await;
    assert_eq!(
        chl,
        vec![
            r"cid=2 pid=0 channel_name=visible\schild channel_type=0 total_clients=1",
            "error id=0 msg=ok",
        ]
    );
    let chi = send_cmd(&mut r, &mut w, "channelinfo cid=2").await;
    assert!(chi[0].contains(r"channel_topic=safe\stopic"));
    let missing_ch = send_cmd(&mut r, &mut w, "channelinfo cid=99").await;
    assert!(missing_ch.last().unwrap().contains(r"channel\snot\sfound"));

    // Legacy commands are always blocked.
    for legacy in [
        "clientmove cid=1 clid=target",
        "servergroupadd name=admin",
        "tokenadd type=0",
        "serverstop",
    ] {
        let rows = send_cmd(&mut r, &mut w, legacy).await;
        assert_eq!(
            rows.last().unwrap(),
            r"error id=2568 msg=command\sunavailable\swith\sroles-v1\sauthorization"
        );
    }

    // rolelist + rolechange + strict unknown field / trailing token rejection.
    let rl = send_cmd(&mut r, &mut w, "rolelist cid=2").await;
    let state: RoleState = wire_decode_str(&unescape(rl[0].strip_prefix("data=").unwrap()));
    assert_eq!(state.policy.revision, 7);
    assert_eq!(backend.mu.lock().unwrap().role_channel_id, 2);

    let rc_req = RoleChange {
        kind: RoleChangeKind::ROLE_CREATE,
        expected_revision: 7,
        role: Role {
            name: "Name with spaces".into(),
            ..Default::default()
        },
        ..Default::default()
    };
    let rc_cmd = format!("rolechange data={}", escape(&wire_encode_str(&rc_req)));
    let rc_rows = send_cmd(&mut r, &mut w, &rc_cmd).await;
    let rc_res: RoleChangeResult =
        wire_decode_str(&unescape(rc_rows[0].strip_prefix("data=").unwrap()));
    assert_eq!(rc_res.revision, 8);
    assert_eq!(rc_res.created_role_id, 50);
    assert!(rc_res.enforcement_pending);

    for bad_rc in [
        r#"rolechange data={"kind":"role_create","expected_revision":7,"actor_id":1}"#,
        r#"rolechange data={"kind":"role_create"}"#,
        &format!(
            "rolechange data={}",
            escape(r#"{"kind":"role_create","expected_revision":7} {}"#)
        ),
    ] {
        let rows = send_cmd(&mut r, &mut w, bad_rc).await;
        assert!(
            rows.last().unwrap().starts_with("error id=512 "),
            "{rows:?}"
        );
    }

    // rolemembers + accesscheck.
    let rm_rows = send_cmd(
        &mut r,
        &mut w,
        &format!(
            "rolemembers data={}",
            escape(
                r#"{"channel_id":2,"expected_revision":7,"search":"Name with spaces","after_id":8}"#
            )
        ),
    )
    .await;
    let page: MemberPage =
        serde_json::from_str(&unescape(rm_rows[0].strip_prefix("data=").unwrap())).unwrap();
    assert_eq!(page.revision, 7);
    assert!(page.more);

    let ac_req = AccessCheck {
        channel_id: 2,
        user_id: 99,
        expected_revision: 7,
        capability: Capability::SPEAK,
    };
    let ac_rows = send_cmd(
        &mut r,
        &mut w,
        &format!("accesscheck data={}", escape(&wire_encode_str(&ac_req))),
    )
    .await;
    let ac_res: AccessCheckResult =
        wire_decode_str(&unescape(ac_rows[0].strip_prefix("data=").unwrap()));
    assert!(ac_res.decision.allowed);

    // channelquery + channelchange.
    let cq_req = RoleChannelQuery {
        kind: ChannelChangeKind::CREATE,
        channel_id: 2,
    };
    let cq_rows = send_cmd(
        &mut r,
        &mut w,
        &format!("channelquery data={}", escape(&wire_encode_str(&cq_req))),
    )
    .await;
    let cq_res: RoleChannelState =
        wire_decode_str(&unescape(cq_rows[0].strip_prefix("data=").unwrap()));
    assert!(cq_res.can_create_temporary);

    let cc_req = RoleChannelChange {
        kind: ChannelChangeKind::CREATE,
        expected_revision: 7,
        parent_id: 2,
        channel_type: 2,
        settings: Some(RoleChannelSettings {
            name: "Channel with spaces".into(),
            opus_bitrate: 64000,
            ..Default::default()
        }),
        ..Default::default()
    };
    let cc_rows = send_cmd(
        &mut r,
        &mut w,
        &format!("channelchange data={}", escape(&wire_encode_str(&cc_req))),
    )
    .await;
    let cc_res: RoleChannelResult =
        wire_decode_str(&unescape(cc_rows[0].strip_prefix("data=").unwrap()));
    assert_eq!(cc_res.channel_id, 12);

    // membervoice, membermove (including MediaE2EEChannelFull -> error id=777), memberdisconnect.
    let mv_req = MemberVoiceSet {
        client_id: "target".into(),
        channel_id: 2,
        muted: Some(true),
        deafened: Some(false),
    };
    let mv_rows = send_cmd(
        &mut r,
        &mut w,
        &format!("membervoice data={}", escape(&wire_encode_str(&mv_req))),
    )
    .await;
    let mv_res: MemberVoiceState =
        wire_decode_str(&unescape(mv_rows[0].strip_prefix("data=").unwrap()));
    assert_eq!(mv_res.revision, 12);

    let move_req = MoveClient {
        ack_requested: false,
        client_id: "target".into(),
        channel_id: 2,
    };
    let move_cmd = format!("membermove data={}", escape(&wire_encode_str(&move_req)));
    let move_rows = send_cmd(&mut r, &mut w, &move_cmd).await;
    assert_eq!(move_rows.last().unwrap(), "error id=0 msg=ok");
    backend.mu.lock().unwrap().err = Some(BackendError::MediaE2eeChannelFull);
    let full_rows = send_cmd(&mut r, &mut w, &move_cmd).await;
    assert!(full_rows.last().unwrap().starts_with("error id=777 "));
    assert!(
        full_rows
            .last()
            .unwrap()
            .contains(MEDIA_E2EE_REASON_CHANNEL_FULL)
    );
    backend.mu.lock().unwrap().err = None;

    let disc_req = MemberDisconnect {
        client_id: "target".into(),
        channel_id: 2,
        reason: "A reason".into(),
    };
    let disc_rows = send_cmd(
        &mut r,
        &mut w,
        &format!(
            "memberdisconnect data={}",
            escape(&wire_encode_str(&disc_req))
        ),
    )
    .await;
    assert_eq!(disc_rows.last().unwrap(), "error id=0 msg=ok");

    // memberkick, memberban, banquery.
    let kick_req = MemberKick {
        client_id: "target".into(),
        reason: "bye".into(),
    };
    let kick_rows = send_cmd(
        &mut r,
        &mut w,
        &format!("memberkick data={}", escape(&wire_encode_str(&kick_req))),
    )
    .await;
    let kick_res: MemberKickResult =
        wire_decode_str(&unescape(kick_rows[0].strip_prefix("data=").unwrap()));
    assert!(kick_res.cleanup_pending);

    let ban_req = MemberBan {
        client_id: "target".into(),
        reason: "rule".into(),
        duration_seconds: 60,
    };
    let ban_rows = send_cmd(
        &mut r,
        &mut w,
        &format!("memberban data={}", escape(&wire_encode_str(&ban_req))),
    )
    .await;
    let ban_res: MemberBanResult =
        wire_decode_str(&unescape(ban_rows[0].strip_prefix("data=").unwrap()));
    assert_eq!(ban_res.persistence, BAN_SAVED);

    let bq_rows = send_cmd(&mut r, &mut w, "banquery data={}").await;
    let bp: BanPage = wire_decode_str(&unescape(bq_rows[0].strip_prefix("data=").unwrap()));
    assert_eq!(bp.next_before_id, 9);

    // devicelist / devicerevoke / devicereset.
    let dl_rows = send_cmd(&mut r, &mut w, "devicelist uid=u1").await;
    let dl_res: IntegrationDeviceResult =
        wire_decode_str(&unescape(dl_rows[0].strip_prefix("data=").unwrap()));
    assert_eq!(dl_res.devices.len(), 1);
    let bad_dev = send_cmd(&mut r, &mut w, "devicerevoke uid=u1").await;
    assert!(bad_dev.last().unwrap().starts_with("error id=512 "));

    // auditquery, complaintquery, complaintclear.
    let aq_rows = send_cmd(&mut r, &mut w, "auditquery data={}").await;
    let aq_res: AuditLogResponse =
        wire_decode_str(&unescape(aq_rows[0].strip_prefix("data=").unwrap()));
    assert_eq!(aq_res.entries.len(), 2);

    let cq2 = send_cmd(&mut r, &mut w, "complaintquery data={}").await;
    let cp: ComplaintPage = wire_decode_str(&unescape(cq2[0].strip_prefix("data=").unwrap()));
    assert_eq!(cp.next_after_id, 11);

    let cc2 = send_cmd(
        &mut r,
        &mut w,
        &format!(
            "complaintclear data={}",
            escape(r#"{"target_unique_id":"target"}"#)
        ),
    )
    .await;
    let ccr: ComplaintClearResult =
        wire_decode_str(&unescape(cc2[0].strip_prefix("data=").unwrap()));
    assert_eq!(ccr.deleted, 2);

    // serverinfo, clientinfo, serverconfig, serverconfigset, medialimits, medialimitsset, rulesquery.
    assert_eq!(
        send_cmd(&mut r, &mut w, "serverinfo").await.last().unwrap(),
        "error id=0 msg=ok"
    );
    assert_eq!(
        send_cmd(
            &mut r,
            &mut w,
            &format!("clientinfo clid={}", escape("target|id"))
        )
        .await
        .last()
        .unwrap(),
        "error id=0 msg=ok"
    );
    assert_eq!(
        send_cmd(&mut r, &mut w, "serverconfig")
            .await
            .last()
            .unwrap(),
        "error id=0 msg=ok"
    );
    let sc_req = ServerConfig {
        max_clients: 100,
        client_timeout_seconds: 120,
        opus_bitrate: 64000,
        opus_fec: true,
        opus_dtx: true,
        opus_stereo: true,
        media_limits_management: false,
    };
    assert_eq!(
        send_cmd(
            &mut r,
            &mut w,
            &format!("serverconfigset data={}", escape(&wire_encode_str(&sc_req)))
        )
        .await
        .last()
        .unwrap(),
        "error id=0 msg=ok"
    );
    assert_eq!(
        send_cmd(&mut r, &mut w, "medialimits")
            .await
            .last()
            .unwrap(),
        "error id=0 msg=ok"
    );
    let ml_rows = send_cmd(
        &mut r,
        &mut w,
        &format!(
            "medialimitsset data={}",
            escape(r#"{"video_max_bitrate":400000,"video_max_width":640,"video_max_height":360}"#)
        ),
    )
    .await;
    let ml_saved: MediaLimitsSaved =
        wire_decode_str(&unescape(ml_rows[0].strip_prefix("data=").unwrap()));
    assert_eq!(ml_saved.revision, 4);
    assert_eq!(
        send_cmd(&mut r, &mut w, "rulesquery").await.last().unwrap(),
        "error id=0 msg=ok"
    );

    // chatfilterquery, chatfilterset (plus oversized filter rejected before backend).
    assert_eq!(
        send_cmd(&mut r, &mut w, "chatfilterquery")
            .await
            .last()
            .unwrap(),
        "error id=0 msg=ok"
    );
    let oversized_filter = format!(
        "chatfilterset data={}",
        escape(&format!(
            r#"{{"word_filter":"{}"}}"#,
            "x".repeat(MAX_CHAT_FILTER_LIST_BYTES + 1)
        ))
    );
    assert!(
        send_cmd(&mut r, &mut w, &oversized_filter)
            .await
            .last()
            .unwrap()
            .starts_with("error id=512 ")
    );
    assert_eq!(
        send_cmd(
            &mut r,
            &mut w,
            &format!("chatfilterset data={}", escape(r#"{"word_filter":""}"#))
        )
        .await
        .last()
        .unwrap(),
        "error id=0 msg=ok"
    );

    // servertextset, broadcast, ingressshield, ingressshieldset, customquery, customchange.
    assert_eq!(
        send_cmd(
            &mut r,
            &mut w,
            &format!(
                "servertextset data={}",
                escape(r#"{"key":"motd","value":"Hello world"}"#)
            )
        )
        .await
        .last()
        .unwrap(),
        "error id=0 msg=ok"
    );
    assert_eq!(
        send_cmd(
            &mut r,
            &mut w,
            &format!(
                "broadcast data={}",
                escape(r#"{"text":"Restart in 5 min"}"#)
            )
        )
        .await
        .last()
        .unwrap(),
        "error id=0 msg=ok"
    );
    let big_bc = format!(
        "broadcast data={}",
        escape(&format!(
            r#"{{"text":"{}"}}"#,
            "x".repeat(MAX_SERVER_BROADCAST_BYTES + 1)
        ))
    );
    assert!(
        send_cmd(&mut r, &mut w, &big_bc)
            .await
            .last()
            .unwrap()
            .starts_with("error id=512 ")
    );
    assert_eq!(
        send_cmd(&mut r, &mut w, "ingressshield")
            .await
            .last()
            .unwrap(),
        "error id=0 msg=ok"
    );
    assert_eq!(
        send_cmd(
            &mut r,
            &mut w,
            &format!("ingressshieldset data={}", escape(r#"{"override":"on"}"#))
        )
        .await
        .last()
        .unwrap(),
        "error id=0 msg=ok"
    );
    assert_eq!(
        send_cmd(
            &mut r,
            &mut w,
            &format!(
                "customquery data={}",
                escape(r#"{"unique_id":"target|uid","after_key":"before","limit":1}"#)
            )
        )
        .await
        .last()
        .unwrap(),
        "error id=0 msg=ok"
    );
    assert_eq!(
        send_cmd(
            &mut r,
            &mut w,
            &format!(
                "customchange data={}",
                escape(r#"{"unique_id":"target|uid","key":"k1","value":"v1"}"#)
            )
        )
        .await
        .last()
        .unwrap(),
        "error id=0 msg=ok"
    );

    // messagebulkdelete, integrationscopes, integrationscopesset.
    assert_eq!(
        send_cmd(
            &mut r,
            &mut w,
            &format!(
                "messagebulkdelete data={}",
                escape(r#"{"channel_id":0,"message_ids":[1,2,3]}"#)
            )
        )
        .await
        .last()
        .unwrap(),
        "error id=0 msg=ok"
    );
    assert_eq!(
        send_cmd(
            &mut r,
            &mut w,
            &format!(
                "integrationscopes data={}",
                escape(r#"{"unique_id":"bot-1"}"#)
            )
        )
        .await
        .last()
        .unwrap(),
        "error id=0 msg=ok"
    );
    assert_eq!(
        send_cmd(
            &mut r,
            &mut w,
            &format!(
                "integrationscopesset data={}",
                escape(r#"{"unique_id":"bot-1","scopes":["server:read"]}"#)
            )
        )
        .await
        .last()
        .unwrap(),
        "error id=0 msg=ok"
    );

    // Oversized response is rejected before partial delivery.
    backend.mu.lock().unwrap().oversized = true;
    let ov = send_cmd(&mut r, &mut w, "channellist").await;
    assert_eq!(ov.len(), 1);
    assert!(ov[0].contains(r"integration\sauthorization\sunavailable"));

    srv.close().await;
    let _ = handle.await;
}

#[tokio::test]
async fn bounded_line_idle_timeout_and_write_timeout() {
    // 1. Bounded line limit rejects immediately without draining.
    let backend = Arc::new(FullMockBackend::default());
    let cfg = ServerConfigOptions {
        max_line_length: 32,
        ..ServerConfigOptions::default()
    };
    let (addr, srv, handle) = start_server(Arc::clone(&backend), cfg).await;
    let (mut r, mut w) = dial_query(addr).await;
    let rows = send_cmd(&mut r, &mut w, &"a".repeat(100)).await;
    assert_eq!(
        rows.last().unwrap(),
        error_line(ERR_INVALID_PARAMETER, "line too long").trim_end()
    );
    let mut rest = Vec::new();
    r.read_to_end(&mut rest).await.unwrap();
    assert!(rest.is_empty());
    srv.close().await;
    let _ = handle.await;

    // 2. Idle timeout closes silent connections.
    let cfg = ServerConfigOptions {
        idle_timeout: Duration::from_millis(80),
        ..ServerConfigOptions::default()
    };
    let (addr, srv, handle) = start_server(Arc::clone(&backend), cfg).await;
    let (mut r, _w) = dial_query(addr).await;
    let mut buf = [0u8; 1];
    let n = tokio::time::timeout(Duration::from_secs(2), r.read(&mut buf))
        .await
        .expect("idle timeout did not close connection")
        .unwrap();
    assert_eq!(n, 0);
    srv.close().await;
    let _ = handle.await;

    // 3. Write timeout abandons a non-reading peer.
    struct PendingWriter;
    impl AsyncWrite for PendingWriter {
        fn poll_write(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            _buf: &[u8],
        ) -> Poll<io::Result<usize>> {
            Poll::Pending
        }
        fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Pending
        }
        fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Pending
        }
    }
    let cfg = ServerConfigOptions {
        response_write_timeout: Duration::from_millis(50),
        ..ServerConfigOptions::default()
    };
    let srv = Server::with_options(cfg, Some(backend));
    let mut sess = Session::new("127.0.0.1");
    let mut pw = PendingWriter;
    let ok = tokio::time::timeout(
        Duration::from_secs(2),
        srv.execute(&mut sess, &mut pw, "help"),
    )
    .await
    .expect("blocked write did not time out");
    assert!(!ok);
}

#[tokio::test]
async fn tls_loopback_query_integration() {
    let dir = std::env::temp_dir().join(format!(
        "noxa-query-tls-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::create_dir_all(&dir);
    let cert_path = dir.join("cert.pem");
    let key_path = dir.join("key.pem");
    let (cert, _fp) =
        noxa_tlscert::ensure(&dir, Some(&cert_path), Some(&key_path), &["127.0.0.1"]).unwrap();
    let tls_cfg = rustls::ServerConfig::builder_with_provider(Arc::new(noxa_tlscert::provider()))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(cert.chain, cert.key)
        .unwrap();
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(tls_cfg));

    let backend = Arc::new(FullMockBackend::default());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = Server::new("", Some(backend));
    let srv_bg = Arc::clone(&srv);
    let handle = tokio::spawn(async move {
        let _ = srv_bg.serve_tls_listener(listener, acceptor).await;
    });

    // Build rustls client trusting our generated cert.
    let cert_pem = std::fs::read(&cert_path).unwrap();
    let mut certs = rustls_pki_types::CertificateDer::pem_slice_iter(&cert_pem);
    let mut roots = rustls::RootCertStore::empty();
    for c in certs.by_ref() {
        roots.add(c.unwrap()).unwrap();
    }
    use rustls_pki_types::pem::PemObject as _;
    let client_cfg =
        rustls::ClientConfig::builder_with_provider(Arc::new(noxa_tlscert::provider()))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
    let connector = tokio_rustls::TlsConnector::from(Arc::new(client_cfg));
    let tcp = TcpStream::connect(addr).await.unwrap();
    let tls = connector
        .connect(
            rustls_pki_types::ServerName::from(std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)),
            tcp,
        )
        .await
        .unwrap();
    let (r, mut w) = tokio::io::split(tls);
    let mut reader = BufReader::new(r);
    let mut b1 = String::new();
    reader.read_line(&mut b1).await.unwrap();
    assert!(b1.starts_with("NOXA ServerQuery"));
    let mut b2 = String::new();
    reader.read_line(&mut b2).await.unwrap();

    w.write_all(b"login integration pw authorization_model=roles-v1\n")
        .await
        .unwrap();
    let mut l1 = String::new();
    let mut l2 = String::new();
    reader.read_line(&mut l1).await.unwrap();
    reader.read_line(&mut l2).await.unwrap();
    assert_eq!(l1.trim(), "authorization_model=roles-v1");
    assert_eq!(l2.trim(), "error id=0 msg=ok");

    w.write_all(b"quit\n").await.unwrap();
    let mut l3 = String::new();
    reader.read_line(&mut l3).await.unwrap();
    assert_eq!(l3.trim(), "error id=0 msg=ok");

    srv.close().await;
    let _ = handle.await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn ssh_helpers_host_key_quotas_env_and_namespace() {
    // 2. Host key stability, PKCS#8 round-trip, and POSIX 0600 enforcement.
    let dir = std::env::temp_dir().join(format!(
        "noxa-query-ssh-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let key_path = dir.join("nested").join("host.key");
    let first = load_or_create_host_key(&key_path).unwrap();
    let second = load_or_create_host_key(&key_path).unwrap();
    assert_eq!(first.fingerprint_sha256(), second.fingerprint_sha256());
    let parsed = HostKey::from_pkcs8_pem(first.to_pkcs8_pem().as_bytes()).unwrap();
    assert_eq!(parsed.public_key_bytes(), first.public_key_bytes());

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::metadata(&key_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode & 0o077, 0);
        std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(load_or_create_host_key(&key_path).is_err());
    }
    let _ = std::fs::remove_dir_all(&dir);

    // 3. Handshake and session-channel quota bounds.
    let quotas = SshQuotaTracker::new();
    for i in 0..MAX_SSH_HANDSHAKES_PER_SOURCE {
        assert!(quotas.begin_handshake(i as u64, "192.0.2.1:5000"));
    }
    assert!(!quotas.begin_handshake(99, "192.0.2.1:5000"));
    quotas.end_handshake(0);
    quotas.end_handshake(0); // idempotent
    assert!(quotas.begin_handshake(99, "192.0.2.1:5000"));

    let per_conn = AtomicI64::new(0);
    for _ in 0..MAX_SSH_CHANNELS_PER_CONN {
        assert!(quotas.reserve_channel(&per_conn));
    }
    assert!(!quotas.reserve_channel(&per_conn));
    quotas.release_channel(&per_conn);
    assert!(quotas.reserve_channel(&per_conn));
    assert_eq!(quotas.active_channels(), MAX_SSH_CHANNELS_PER_CONN);

    // 4. SSH env negotiation + SSH limiter namespace isolation & AccountPasswordScope.
    let backend = Arc::new(FullMockBackend::default());
    let cfg = ServerConfigOptions {
        max_login_failures: 1,
        ..ServerConfigOptions::default()
    };
    let srv_raw = Server::with_options(
        cfg.clone(),
        Some(Arc::clone(&backend) as Arc<dyn QueryBackend>),
    );
    let mut raw = Session::new("192.0.2.6");
    let mut out = Vec::new();
    srv_raw
        .execute(
            &mut raw,
            &mut out,
            "login integration wrong authorization_model=roles-v1",
        )
        .await;
    assert!(
        srv_raw.login_allowed(&account_password_scope("integration")),
        "raw query failure must not spend shared account budget"
    );

    let srv = Server::with_options(cfg, Some(backend));
    let mut ssh_sess = Session::new("192.0.2.5");
    ssh_sess.ssh_model_required = true;
    // Before NOXA_AUTHORIZATION_MODEL=roles-v1, login is rejected without hitting backend.
    out.clear();
    srv.execute(
        &mut ssh_sess,
        &mut out,
        "login integration pw authorization_model=roles-v1",
    )
    .await;
    assert!(String::from_utf8_lossy(&out).contains("NOXA_AUTHORIZATION_MODEL=roles-v1"));

    assert!(!apply_ssh_env(
        &mut ssh_sess,
        "NOXA_AUTHORIZATION_MODEL",
        "roles-v2"
    ));
    assert!(apply_ssh_env(
        &mut ssh_sess,
        "NOXA_AUTHORIZATION_MODEL",
        "roles-v1"
    ));
    out.clear();
    srv.execute(
        &mut ssh_sess,
        &mut out,
        "login integration wrong authorization_model=roles-v1",
    )
    .await;
    assert!(!srv.login_allowed(&login_failure_scope("ssh", "integration")));
    assert!(srv.login_allowed(&login_failure_scope("query", "integration")));
    assert!(!srv.login_allowed(&account_password_scope("integration")));
}

#[test]
fn login_failure_state_expires_resets_and_evicts() {
    let clock = Arc::new(Mutex::new(Time::from_unix(1_787_313_600, 0)));
    let clock_cb = Arc::clone(&clock);
    let backend = Arc::new(FullMockBackend::default());
    let cfg = ServerConfigOptions {
        max_login_failures: 2,
        lockout_duration: Duration::from_secs(60),
        login_failure_ttl: Duration::from_secs(30),
        max_login_failure_entries: 2,
        login_now: Some(Arc::new(move || *clock_cb.lock().unwrap())),
        ..ServerConfigOptions::default()
    };

    let srv = Server::with_options(cfg, Some(backend));
    let expiring = login_failure_scope("192.0.2.1", "expiring");
    srv.record_login_failure(&expiring);
    *clock.lock().unwrap() = Time::from_unix(1_787_313_631, 0);
    srv.record_login_failure(&expiring);
    assert!(srv.login_allowed(&expiring));

    let locked = login_failure_scope("192.0.2.1", "locked");
    srv.record_login_failure(&locked);
    srv.record_login_failure(&locked);
    assert!(!srv.login_allowed(&locked));
    srv.clear_login_failures(&locked);
    assert!(srv.login_allowed(&locked));
}

#[test]
fn with_options_normalizes_zero_max_conns_to_ten() {
    let cfg = ServerConfigOptions {
        max_conns: 0,
        ..ServerConfigOptions::default()
    };
    let srv = Server::with_options(cfg, None);
    assert_eq!(srv.max_conns(), 10);
}

#[tokio::test]
async fn protected_reads_deliver_transport_write_before_deliver_callback_returns() {
    struct LeaseCheckBackend {
        lease_held: Arc<std::sync::atomic::AtomicBool>,
        deliver_returned: Arc<std::sync::atomic::AtomicBool>,
    }

    #[async_trait]
    impl RoleIntegrationBackend for LeaseCheckBackend {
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
            self.lease_held.store(true, Ordering::SeqCst);
            let snap = TreeSnapshot {
                root_channels: vec![ChannelNode {
                    channel: Channel {
                        channel_id: 7,
                        name: "Vault".into(),
                        ..Default::default()
                    },
                    ..Default::default()
                }],
                ..Default::default()
            };
            let res = deliver(snap).await;
            self.lease_held.store(false, Ordering::SeqCst);
            self.deliver_returned.store(true, Ordering::SeqCst);
            res
        }
    }

    impl QueryBackend for LeaseCheckBackend {}

    struct ObservingWriter {
        buf: Vec<u8>,
        lease_held: Arc<std::sync::atomic::AtomicBool>,
        wrote_inside_lease: Arc<std::sync::atomic::AtomicBool>,
        fail_after_first: bool,
        writes: usize,
    }

    impl AsyncWrite for ObservingWriter {
        fn poll_write(
            mut self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            data: &[u8],
        ) -> Poll<io::Result<usize>> {
            if self.lease_held.load(Ordering::SeqCst) {
                self.wrote_inside_lease.store(true, Ordering::SeqCst);
            }
            self.writes += 1;
            if self.fail_after_first && self.writes > 1 {
                return Poll::Ready(Err(io::Error::new(io::ErrorKind::BrokenPipe, "broken")));
            }
            let take = if self.fail_after_first {
                data.len().min(4)
            } else {
                data.len()
            };
            self.buf.extend_from_slice(&data[..take]);
            Poll::Ready(Ok(take))
        }

        fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }

        fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    let lease_held = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let wrote_inside_lease = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let deliver_returned = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let backend = Arc::new(LeaseCheckBackend {
        lease_held: Arc::clone(&lease_held),
        deliver_returned: Arc::clone(&deliver_returned),
    });
    let srv = Server::new("127.0.0.1:0", Some(backend));
    let mut sess = Session::new("127.0.0.1");
    sess.authed = true;
    sess.authorization_model = "roles-v1".into();

    // 1. Successful read writes to transport BEFORE deliver returns.
    let mut writer = ObservingWriter {
        buf: Vec::new(),
        lease_held: Arc::clone(&lease_held),
        wrote_inside_lease: Arc::clone(&wrote_inside_lease),
        fail_after_first: false,
        writes: 0,
    };
    assert!(srv.execute(&mut sess, &mut writer, "channellist").await);
    assert!(
        wrote_inside_lease.load(Ordering::SeqCst),
        "transport write must happen inside deliver callback while lease is held"
    );
    assert!(deliver_returned.load(Ordering::SeqCst));
    assert!(String::from_utf8_lossy(&writer.buf).contains("channel_name=Vault"));

    // 2. Partial write failure inside deliver closes connection cleanly with NO duplicate error line.
    let mut failing_writer = ObservingWriter {
        buf: Vec::new(),
        lease_held: Arc::clone(&lease_held),
        wrote_inside_lease: Arc::clone(&wrote_inside_lease),
        fail_after_first: true,
        writes: 0,
    };
    assert!(
        !srv.execute(&mut sess, &mut failing_writer, "channellist")
            .await
    );
    assert!(
        !String::from_utf8_lossy(&failing_writer.buf).contains("error id="),
        "partial write failure must not append a duplicate error line"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_close_cancels_inflight_command_and_drains_without_hanging() {
    struct HangingReadBackend {
        entered: Arc<tokio::sync::Notify>,
    }

    #[async_trait]
    impl RoleIntegrationBackend for HangingReadBackend {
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
            _deliver: DeliverFn<'a, TreeSnapshot>,
        ) -> Result<(), BackendError> {
            self.entered.notify_waiters();
            std::future::pending::<()>().await;
            Ok(())
        }
    }

    impl QueryBackend for HangingReadBackend {}

    let entered = Arc::new(tokio::sync::Notify::new());
    let backend = Arc::new(HangingReadBackend {
        entered: Arc::clone(&entered),
    });
    let srv = Server::new("127.0.0.1:0", Some(backend));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let srv_serve = Arc::clone(&srv);
    let serve_task = tokio::spawn(async move { srv_serve.serve_listener(listener).await });

    let mut client = TcpStream::connect(addr).await.unwrap();
    let mut reader = BufReader::new(&mut client);
    let mut line = String::new();
    // Consume greeting (2 lines).
    reader.read_line(&mut line).await.unwrap();
    line.clear();
    reader.read_line(&mut line).await.unwrap();
    line.clear();
    reader
        .get_mut()
        .write_all(b"login integration pw authorization_model=roles-v1\n")
        .await
        .unwrap();
    // Read authorization_model + error id=0.
    reader.read_line(&mut line).await.unwrap();
    line.clear();
    reader.read_line(&mut line).await.unwrap();

    // Trigger hanging backend command.
    let wait_entered = entered.notified();
    tokio::pin!(wait_entered);
    wait_entered.as_mut().enable();
    reader.get_mut().write_all(b"channellist\n").await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), wait_entered)
        .await
        .expect("backend entered");

    // Fire 4 concurrent close() callers — all must return promptly without hanging.
    let mut close_tasks = Vec::new();
    for _ in 0..4 {
        let s = Arc::clone(&srv);
        close_tasks.push(tokio::spawn(async move {
            s.close().await;
        }));
    }
    for task in close_tasks {
        tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .expect("close must not hang")
            .unwrap();
    }
    assert_eq!(srv.active_connections(), 0);
    tokio::time::timeout(Duration::from_secs(2), serve_task)
        .await
        .expect("serve_listener exited")
        .unwrap()
        .unwrap();
}

/// Trusts any host key: these tests talk to a loopback listener they started.
struct TestSshClient;

impl russh::client::Handler for TestSshClient {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        _key: &russh::keys::PublicKeyOrCertificate,
    ) -> Result<bool, russh::Error> {
        Ok(true)
    }
}

type TestSshHandle = russh::client::Handle<TestSshClient>;

async fn start_ssh(
    cfg: ServerConfigOptions,
    setup_timeout: Duration,
) -> (
    SocketAddr,
    Arc<Server>,
    tokio::task::JoinHandle<io::Result<()>>,
) {
    let mut seed = [0u8; 32];
    seed[0] = 7;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base = Server::with_options(cfg, Some(Arc::new(FullMockBackend::default())));
    let ssh = Arc::new(
        SshServer::new(Arc::clone(&base), HostKey::from_seed(seed))
            .with_setup_timeout(setup_timeout),
    );
    let handle = tokio::spawn(async move { ssh.serve_listener(listener).await });
    (addr, base, handle)
}

async fn dial_ssh(addr: SocketAddr) -> TestSshHandle {
    russh::client::connect(
        Arc::new(russh::client::Config::default()),
        addr,
        TestSshClient,
    )
    .await
    .unwrap()
}

async fn login_ssh(addr: SocketAddr) -> TestSshHandle {
    let mut client = dial_ssh(addr).await;
    let auth = client.authenticate_password("integration", "pw").await;
    assert!(auth.unwrap().success());
    client
}

/// Collects channel output until the server closes the channel.
async fn ssh_output(channel: &mut russh::Channel<russh::client::Msg>) -> (String, Option<u32>) {
    let mut out = Vec::new();
    let mut status = None;
    tokio::time::timeout(Duration::from_secs(10), async {
        while let Some(msg) = channel.wait().await {
            match msg {
                russh::ChannelMsg::Data { data } => out.extend_from_slice(&data),
                russh::ChannelMsg::ExitStatus { exit_status } => status = Some(exit_status),
                russh::ChannelMsg::Close => break,
                _ => {}
            }
        }
    })
    .await
    .expect("ssh channel was not closed");
    (String::from_utf8(out).unwrap(), status)
}

#[tokio::test]
async fn ssh_exec_and_shell_run_commands_and_shutdown_ends_active_sessions() {
    let (addr, base, handle) = start_ssh(
        ServerConfigOptions::default(),
        noxa_query::CHANNEL_SETUP_TIMEOUT,
    )
    .await;
    let client = login_ssh(addr).await;

    // Without the roles-v1 declaration the command is refused.
    let mut channel = client.channel_open_session().await.unwrap();
    channel.exec(true, "clientlist").await.unwrap();
    let (out, status) = ssh_output(&mut channel).await;
    assert!(out.contains("roles-v1"), "out={out:?}");
    assert!(!out.contains("error id=0"), "out={out:?}");
    assert_eq!(status, Some(0));

    let mut channel = client.channel_open_session().await.unwrap();
    channel
        .set_env(true, "NOXA_AUTHORIZATION_MODEL", "roles-v1")
        .await
        .unwrap();
    channel.exec(true, "clientlist").await.unwrap();
    let (out, status) = ssh_output(&mut channel).await;
    assert!(out.contains("error id=0"), "out={out:?}");
    assert_eq!(status, Some(0));

    // Window changes sent during a shell must not stall it.
    let mut channel = client.channel_open_session().await.unwrap();
    channel.request_shell(true).await.unwrap();
    for i in 0..40 {
        channel.window_change(80, 24 + i, 0, 0).await.unwrap();
    }
    channel.data(&b"version\nquit\n"[..]).await.unwrap();
    let (out, _) = ssh_output(&mut channel).await;
    assert!(out.starts_with("NOXA ServerQuery"), "out={out:?}");
    assert!(out.contains("error id=0"), "out={out:?}");

    // Closing the server does not wait for an idle shell.
    let channel = client.channel_open_session().await.unwrap();
    channel.request_shell(true).await.unwrap();
    assert_eq!(base.active_connections(), 1);
    tokio::time::timeout(Duration::from_secs(5), async {
        base.close().await;
        handle.await.unwrap().unwrap();
    })
    .await
    .expect("close blocked on an idle ssh session");
    assert_eq!(base.active_connections(), 0);
}

#[tokio::test]
async fn ssh_password_failures_lock_out_and_end_the_connection() {
    let (addr, base, _handle) = start_ssh(
        ServerConfigOptions {
            max_login_failures: 2,
            ..ServerConfigOptions::default()
        },
        noxa_query::CHANNEL_SETUP_TIMEOUT,
    )
    .await;
    let mut client = dial_ssh(addr).await;
    for _ in 0..2 {
        let res = client.authenticate_password("integration", "wrong").await;
        assert!(!res.is_ok_and(|r| r.success()));
    }
    // The connection is spent, even with the right password.
    let res = client.authenticate_password("integration", "pw").await;
    assert!(!res.is_ok_and(|r| r.success()));
    // The lockout covers new connections and the shared account budget, but
    // not the raw query namespace.
    let mut client = dial_ssh(addr).await;
    let res = client.authenticate_password("integration", "pw").await;
    assert!(!res.is_ok_and(|r| r.success()));
    assert!(!base.login_allowed(&login_failure_scope("ssh", "integration")));
    assert!(!base.login_allowed(&account_password_scope("integration")));
    assert!(base.login_allowed(&login_failure_scope("query", "integration")));
    assert_eq!(base.active_connections(), 0);
}

#[tokio::test]
async fn ssh_limits_channels_handshakes_and_idle_connections() {
    let (addr, _base, _handle) = start_ssh(
        ServerConfigOptions::default(),
        noxa_query::CHANNEL_SETUP_TIMEOUT,
    )
    .await;
    let client = login_ssh(addr).await;
    let mut held = Vec::new();
    for _ in 0..MAX_SSH_CHANNELS_PER_CONN {
        held.push(client.channel_open_session().await.unwrap());
    }
    assert!(matches!(
        client.channel_open_session().await,
        Err(russh::Error::ChannelOpenFailure(
            russh::ChannelOpenFailure::ResourceShortage
        ))
    ));

    // Silent sockets fill the per-source handshake budget; the next is dropped.
    let mut silent = Vec::new();
    for _ in 0..MAX_SSH_HANDSHAKES_PER_SOURCE {
        silent.push(TcpStream::connect(addr).await.unwrap());
    }
    for s in &mut silent {
        let mut id = [0u8; 4];
        s.read_exact(&mut id).await.unwrap();
        assert_eq!(&id, b"SSH-");
    }
    let mut refused = TcpStream::connect(addr).await.unwrap();
    let mut buf = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(5), refused.read_to_end(&mut buf))
        .await
        .expect("excess handshake was not dropped");
    assert!(buf.is_empty());

    // A channel without a shell or command is closed after the setup time.
    let (addr, _base2, _handle2) =
        start_ssh(ServerConfigOptions::default(), Duration::from_millis(100)).await;
    let client = login_ssh(addr).await;
    let mut channel = client.channel_open_session().await.unwrap();
    assert_eq!(ssh_output(&mut channel).await, (String::new(), None));

    // A login that never opens a channel is closed by the idle timeout.
    let (addr, base, _handle3) = start_ssh(
        ServerConfigOptions {
            idle_timeout: Duration::from_millis(150),
            ..ServerConfigOptions::default()
        },
        noxa_query::CHANNEL_SETUP_TIMEOUT,
    )
    .await;
    let client = login_ssh(addr).await;
    let _ = tokio::time::timeout(Duration::from_secs(5), client)
        .await
        .expect("idle ssh login was not closed");
    tokio::time::timeout(Duration::from_secs(5), async {
        while base.active_connections() != 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("idle login kept its query slot");
}

#[tokio::test]
async fn ssh_peer_that_never_confirms_a_close_loses_its_connection() {
    let (addr, base, _handle) =
        start_ssh(ServerConfigOptions::default(), Duration::from_millis(500)).await;
    let (near, far) = tokio::io::duplex(1 << 16);
    let (mut from_client, mut to_client) = tokio::io::split(far);
    let (mut from_server, mut to_server) = TcpStream::connect(addr).await.unwrap().into_split();
    let (mute_tx, mute) = tokio::sync::watch::channel(false);
    tokio::spawn(async move {
        let _ = tokio::io::copy(&mut from_server, &mut to_client).await;
    });
    // Swallows what the client sends once muted, its close confirmations too.
    tokio::spawn(async move {
        let mut buf = vec![0u8; 4096];
        while let Ok(n @ 1..) = from_client.read(&mut buf).await {
            if !*mute.borrow() {
                to_server.write_all(&buf[..n]).await.unwrap();
            }
        }
    });
    let mut client = russh::client::connect_stream(
        Arc::new(russh::client::Config::default()),
        near,
        TestSshClient,
    )
    .await
    .unwrap();
    let auth = client.authenticate_password("integration", "pw").await;
    assert!(auth.unwrap().success());
    let _channel = client.channel_open_session().await.unwrap();
    assert_eq!(base.active_connections(), 1);
    mute_tx.send(true).unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        while base.active_connections() != 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("an unconfirmed channel close was held forever");
}

#[test]
fn host_key_accepts_the_openssh_format() {
    use russh::keys::ssh_key::{LineEnding, private::Ed25519Keypair};
    let key = russh::keys::PrivateKey::from(Ed25519Keypair::from_seed(&[9u8; 32]));
    let pem = key.to_openssh(LineEnding::LF).unwrap();
    let parsed = HostKey::parse(pem.as_bytes()).unwrap();
    assert_eq!(
        parsed.fingerprint_sha256(),
        key.fingerprint(russh::keys::HashAlg::Sha256).to_string()
    );
}
