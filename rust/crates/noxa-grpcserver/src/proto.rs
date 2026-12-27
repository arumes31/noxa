//! `voicx.v1` protobuf wire types and gRPC method paths matching
//! `proto/control.proto` and `proto/events.proto` tag-for-tag.

use std::collections::HashMap;

pub use noxa_integrationevents::proto::{
    DeviceChangedEvent, DeviceRecord, Event, EventType, GetChannelInfoResponse, RoleSnapshotEvent,
    UserSpeakingEvent, VisibleClient, event,
};

// --- Full gRPC method paths (exact match to v1/*_grpc.pb.go) ---

pub const CONTROL_QUERY_PERMISSIONS: &str = "/voicx.v1.Control/QueryPermissions";
pub const CONTROL_DELETE_CHANNEL: &str = "/voicx.v1.Control/DeleteChannel";
pub const CONTROL_CREATE_CHANNEL: &str = "/voicx.v1.Control/CreateChannel";
pub const CONTROL_AUTHENTICATE: &str = "/voicx.v1.Control/Authenticate";
pub const CONTROL_LIST_CHANNELS: &str = "/voicx.v1.Control/ListChannels";
pub const CONTROL_CHANGE_ROLES: &str = "/voicx.v1.Control/ChangeRoles";
pub const CONTROL_CHANGE_CHANNEL: &str = "/voicx.v1.Control/ChangeChannel";
pub const CONTROL_SET_MEMBER_VOICE: &str = "/voicx.v1.Control/SetMemberVoice";
pub const CONTROL_MOVE_MEMBER: &str = "/voicx.v1.Control/MoveMember";
pub const CONTROL_DISCONNECT_MEMBER: &str = "/voicx.v1.Control/DisconnectMember";
pub const CONTROL_KICK_MEMBER: &str = "/voicx.v1.Control/KickMember";
pub const CONTROL_BAN_MEMBER: &str = "/voicx.v1.Control/BanMember";
pub const CONTROL_GET_SERVER_INFO: &str = "/voicx.v1.Control/GetServerInfo";
pub const CONTROL_GET_CLIENT_INFO: &str = "/voicx.v1.Control/GetClientInfo";
pub const CONTROL_GET_SERVER_CONFIG: &str = "/voicx.v1.Control/GetServerConfig";
pub const CONTROL_GET_MEDIA_LIMITS: &str = "/voicx.v1.Control/GetMediaLimits";
pub const CONTROL_SET_MEDIA_LIMITS: &str = "/voicx.v1.Control/SetMediaLimits";
pub const CONTROL_SET_SERVER_CONFIG: &str = "/voicx.v1.Control/SetServerConfig";
pub const CONTROL_GET_CHAT_FILTERS: &str = "/voicx.v1.Control/GetChatFilters";
pub const CONTROL_SET_CHAT_FILTERS: &str = "/voicx.v1.Control/SetChatFilters";
pub const CONTROL_SET_SERVER_TEXT: &str = "/voicx.v1.Control/SetServerText";
pub const CONTROL_LIST_CUSTOM_METADATA: &str = "/voicx.v1.Control/ListCustomMetadata";
pub const CONTROL_CHANGE_CUSTOM_METADATA: &str = "/voicx.v1.Control/ChangeCustomMetadata";
pub const CONTROL_LIST_BANS: &str = "/voicx.v1.Control/ListBans";
pub const CONTROL_LIST_DEVICES: &str = "/voicx.v1.Control/ListDevices";
pub const CONTROL_REVOKE_DEVICE: &str = "/voicx.v1.Control/RevokeDevice";
pub const CONTROL_RESET_DEVICES: &str = "/voicx.v1.Control/ResetDevices";
pub const CONTROL_GET_ROLE_STATE: &str = "/voicx.v1.Control/GetRoleState";
pub const CONTROL_LIST_ROLE_MEMBERS: &str = "/voicx.v1.Control/ListRoleMembers";
pub const CONTROL_CHECK_ACCESS: &str = "/voicx.v1.Control/CheckAccess";
pub const CONTROL_GET_CHANNEL_OPTIONS: &str = "/voicx.v1.Control/GetChannelOptions";
pub const CONTROL_LIST_CLIENTS: &str = "/voicx.v1.Control/ListClients";
pub const CONTROL_GET_CHANNEL_INFO: &str = "/voicx.v1.Control/GetChannelInfo";
pub const CONTROL_LIST_AUDIT_LOG: &str = "/voicx.v1.Control/ListAuditLog";
pub const CONTROL_LIST_COMPLAINTS: &str = "/voicx.v1.Control/ListComplaints";
pub const CONTROL_CLEAR_COMPLAINTS: &str = "/voicx.v1.Control/ClearComplaints";
pub const CONTROL_GET_SERVER_RULES: &str = "/voicx.v1.Control/GetServerRules";
pub const CONTROL_BULK_DELETE_MESSAGES: &str = "/voicx.v1.Control/BulkDeleteMessages";
pub const CONTROL_GET_INTEGRATION_SCOPES: &str = "/voicx.v1.Control/GetIntegrationScopes";
pub const CONTROL_SET_INTEGRATION_SCOPES: &str = "/voicx.v1.Control/SetIntegrationScopes";
pub const CONTROL_START_FILE_TRANSFER: &str = "/voicx.v1.Control/StartFileTransfer";
pub const CONTROL_GET_FILE_TRANSFER_STATUS: &str = "/voicx.v1.Control/GetFileTransferStatus";
pub const CONTROL_CANCEL_FILE_TRANSFER: &str = "/voicx.v1.Control/CancelFileTransfer";
pub const EVENTS_SUBSCRIBE: &str = "/voicx.v1.Events/Subscribe";

// --- Authentication ---

#[derive(Clone, PartialEq, prost::Message)]
pub struct AuthenticateRequest {
    #[prost(string, tag = "1")]
    pub username: String,
    #[prost(string, tag = "2")]
    pub password: String,
    #[prost(string, tag = "3")]
    pub token: String,
    #[prost(string, tag = "4")]
    pub client_version: String,
    #[prost(map = "string, string", tag = "5")]
    pub metadata: HashMap<String, String>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct AuthenticateResponse {
    #[prost(bool, tag = "1")]
    pub success: bool,
    #[prost(string, tag = "2")]
    pub session_token: String,
    #[prost(string, tag = "3")]
    pub user_id: String,
    #[prost(string, tag = "4")]
    pub display_name: String,
    #[prost(int64, tag = "5")]
    pub expires_at: i64,
    #[prost(string, tag = "6")]
    pub error: String,
}

// --- Channel management ---

#[derive(Clone, PartialEq, prost::Message)]
pub struct Channel {
    #[prost(string, tag = "1")]
    pub id: String,
    #[prost(string, tag = "2")]
    pub name: String,
    #[prost(string, tag = "3")]
    pub parent_id: String,
    #[prost(int32, tag = "4")]
    pub max_clients: i32,
    #[prost(bool, tag = "5")]
    pub permanent: bool,
    #[prost(int32, tag = "6")]
    pub current_clients: i32,
    #[prost(map = "string, string", tag = "7")]
    pub metadata: HashMap<String, String>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct ListChannelsRequest {
    #[prost(string, tag = "1")]
    pub root_channel_id: String,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct ListChannelsResponse {
    #[prost(message, repeated, tag = "1")]
    pub channels: Vec<Channel>,
}

// --- Server rules & custom metadata ---

#[derive(Clone, PartialEq, prost::Message)]
pub struct GetServerRulesRequest {}

#[derive(Clone, PartialEq, prost::Message)]
pub struct GetServerRulesResponse {
    #[prost(string, tag = "1")]
    pub text: String,
    #[prost(string, tag = "2")]
    pub hash: String,
    #[prost(int64, tag = "3")]
    pub accepted_clients: i64,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct ListCustomMetadataRequest {
    #[prost(string, tag = "1")]
    pub unique_id: String,
    #[prost(string, tag = "2")]
    pub after_key: String,
    #[prost(int32, tag = "3")]
    pub limit: i32,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct CustomMetadataEntry {
    #[prost(string, tag = "1")]
    pub key: String,
    #[prost(string, tag = "2")]
    pub value: String,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct ListCustomMetadataResponse {
    #[prost(string, tag = "1")]
    pub unique_id: String,
    #[prost(message, repeated, tag = "2")]
    pub entries: Vec<CustomMetadataEntry>,
    #[prost(string, tag = "3")]
    pub next_after_key: String,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct ChangeCustomMetadataRequest {
    #[prost(string, tag = "1")]
    pub unique_id: String,
    #[prost(string, tag = "2")]
    pub key: String,
    #[prost(string, optional, tag = "3")]
    pub value: Option<String>,
    #[prost(bool, tag = "4")]
    pub delete: bool,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct ChangeCustomMetadataResponse {
    #[prost(string, tag = "1")]
    pub unique_id: String,
    #[prost(string, tag = "2")]
    pub key: String,
    #[prost(bool, tag = "3")]
    pub deleted: bool,
}

// --- Complaints ---

#[derive(Clone, PartialEq, prost::Message)]
pub struct ListComplaintsRequest {
    #[prost(int64, tag = "1")]
    pub after_id: i64,
    #[prost(int32, tag = "2")]
    pub limit: i32,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct ComplaintRecord {
    #[prost(int64, tag = "1")]
    pub id: i64,
    #[prost(string, tag = "2")]
    pub target_unique_id: String,
    #[prost(string, tag = "3")]
    pub target_nickname: String,
    #[prost(string, tag = "4")]
    pub from_unique_id: String,
    #[prost(string, tag = "5")]
    pub from_nickname: String,
    #[prost(string, tag = "6")]
    pub reason: String,
    #[prost(int64, tag = "7")]
    pub created_at: i64,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct ListComplaintsResponse {
    #[prost(message, repeated, tag = "1")]
    pub entries: Vec<ComplaintRecord>,
    #[prost(int64, tag = "2")]
    pub next_after_id: i64,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct ClearComplaintsRequest {
    #[prost(string, tag = "1")]
    pub target_unique_id: String,
    #[prost(string, tag = "2")]
    pub from_unique_id: String,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct ClearComplaintsResponse {
    #[prost(int64, tag = "1")]
    pub deleted: i64,
}

// --- Audit log ---

#[derive(Clone, PartialEq, prost::Message)]
pub struct ListAuditLogRequest {
    #[prost(int64, tag = "1")]
    pub before_id: i64,
    #[prost(int32, tag = "2")]
    pub limit: i32,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct AuditLogRecord {
    #[prost(int64, tag = "1")]
    pub id: i64,
    #[prost(string, tag = "2")]
    pub actor: String,
    #[prost(string, tag = "3")]
    pub action: String,
    #[prost(string, tag = "4")]
    pub target: String,
    #[prost(string, tag = "5")]
    pub detail: String,
    #[prost(int64, tag = "6")]
    pub created_at: i64,
    #[prost(bool, tag = "7")]
    pub restricted: bool,
    #[prost(bool, tag = "8")]
    pub structured: bool,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct CapabilityDescriptor {
    #[prost(string, tag = "1")]
    pub key: String,
    #[prost(string, tag = "2")]
    pub group: String,
    #[prost(string, tag = "3")]
    pub english: String,
    #[prost(string, tag = "4")]
    pub german: String,
    #[prost(bool, tag = "5")]
    pub channel: bool,
    #[prost(string, repeated, tag = "6")]
    pub requires: Vec<String>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct ListAuditLogResponse {
    #[prost(message, repeated, tag = "1")]
    pub entries: Vec<AuditLogRecord>,
    #[prost(message, repeated, tag = "2")]
    pub capabilities: Vec<CapabilityDescriptor>,
}

// --- Discovery ---

#[derive(Clone, PartialEq, prost::Message)]
pub struct ListClientsRequest {}

#[derive(Clone, PartialEq, prost::Message)]
pub struct ListClientsResponse {
    #[prost(message, repeated, tag = "1")]
    pub clients: Vec<VisibleClient>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct GetChannelInfoRequest {
    #[prost(int64, tag = "1")]
    pub channel_id: i64,
}

// --- Roles & inspection ---

#[derive(Clone, PartialEq, prost::Message)]
pub struct GetRoleStateRequest {
    #[prost(int64, tag = "1")]
    pub channel_id: i64,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct RoleDefinition {
    #[prost(int64, tag = "1")]
    pub id: i64,
    #[prost(string, tag = "2")]
    pub name: String,
    #[prost(int32, tag = "3")]
    pub position: i32,
    #[prost(string, tag = "4")]
    pub color: String,
    #[prost(string, tag = "5")]
    pub icon: String,
    #[prost(bool, tag = "6")]
    pub hoist: bool,
    #[prost(string, repeated, tag = "7")]
    pub permissions: Vec<String>,
    #[prost(bool, tag = "8")]
    pub mentionable: bool,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct RoleAssignment {
    #[prost(int64, tag = "1")]
    pub user_id: i64,
    #[prost(int64, repeated, tag = "2")]
    pub role_ids: Vec<i64>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct ChannelRoleOverride {
    #[prost(int64, tag = "1")]
    pub role_id: i64,
    #[prost(int64, tag = "2")]
    pub user_id: i64,
    #[prost(string, tag = "3")]
    pub capability: String,
    #[prost(string, tag = "4")]
    pub effect: String,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct ChannelRoleAccess {
    #[prost(int64, tag = "1")]
    pub channel_id: i64,
    #[prost(int64, tag = "2")]
    pub parent_id: i64,
    #[prost(bool, tag = "3")]
    pub synced: bool,
    #[prost(message, repeated, tag = "4")]
    pub overrides: Vec<ChannelRoleOverride>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct RolePolicySnapshot {
    #[prost(int64, tag = "1")]
    pub revision: i64,
    #[prost(int64, tag = "2")]
    pub owner_id: i64,
    #[prost(int64, tag = "3")]
    pub everyone_id: i64,
    #[prost(int64, tag = "4")]
    pub default_member_role_id: i64,
    #[prost(message, repeated, tag = "5")]
    pub roles: Vec<RoleDefinition>,
    #[prost(message, repeated, tag = "6")]
    pub members: Vec<RoleAssignment>,
    #[prost(message, repeated, tag = "7")]
    pub channels: Vec<ChannelRoleAccess>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct GetRoleStateResponse {
    #[prost(bool, tag = "1")]
    pub parent_access_available: bool,
    #[prost(message, repeated, tag = "2")]
    pub effective_overrides: Vec<ChannelRoleOverride>,
    #[prost(message, repeated, tag = "3")]
    pub parent_overrides: Vec<ChannelRoleOverride>,
    #[prost(int64, tag = "4")]
    pub actor_id: i64,
    #[prost(message, optional, tag = "5")]
    pub policy: Option<RolePolicySnapshot>,
    #[prost(message, repeated, tag = "6")]
    pub capabilities: Vec<CapabilityDescriptor>,
    #[prost(int64, repeated, tag = "7")]
    pub manageable_role_ids: Vec<i64>,
    #[prost(string, repeated, tag = "8")]
    pub grantable_capabilities: Vec<String>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct ListRoleMembersRequest {
    #[prost(int64, tag = "1")]
    pub channel_id: i64,
    #[prost(int64, tag = "2")]
    pub expected_revision: i64,
    #[prost(string, tag = "3")]
    pub search: String,
    #[prost(int64, tag = "4")]
    pub after_id: i64,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct RoleMemberIdentity {
    #[prost(int64, tag = "1")]
    pub user_id: i64,
    #[prost(string, tag = "2")]
    pub unique_id: String,
    #[prost(string, tag = "3")]
    pub nickname: String,
    #[prost(int64, repeated, tag = "4")]
    pub role_ids: Vec<i64>,
    #[prost(bool, tag = "5")]
    pub manageable: bool,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct ListRoleMembersResponse {
    #[prost(int64, tag = "1")]
    pub revision: i64,
    #[prost(message, repeated, tag = "2")]
    pub entries: Vec<RoleMemberIdentity>,
    #[prost(bool, tag = "3")]
    pub more: bool,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct CheckAccessRequest {
    #[prost(int64, tag = "1")]
    pub user_id: i64,
    #[prost(int64, tag = "2")]
    pub channel_id: i64,
    #[prost(string, tag = "3")]
    pub capability: String,
    #[prost(int64, tag = "4")]
    pub expected_revision: i64,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct RoleAccessDecision {
    #[prost(bool, tag = "1")]
    pub allowed: bool,
    #[prost(string, tag = "2")]
    pub reason: String,
    #[prost(int64, repeated, tag = "3")]
    pub role_ids: Vec<i64>,
    #[prost(int64, tag = "4")]
    pub channel_id: i64,
    #[prost(string, tag = "5")]
    pub requirement: String,
    #[prost(int64, tag = "6")]
    pub revision: i64,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct CheckAccessResponse {
    #[prost(message, optional, tag = "1")]
    pub decision: Option<RoleAccessDecision>,
    #[prost(bool, tag = "2")]
    pub can_manage_member: bool,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct GetChannelOptionsRequest {
    #[prost(string, tag = "1")]
    pub kind: String,
    #[prost(int64, tag = "2")]
    pub channel_id: i64,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct ChannelManagementOption {
    #[prost(int64, tag = "1")]
    pub id: i64,
    #[prost(string, tag = "2")]
    pub name: String,
    #[prost(bool, tag = "3")]
    pub can_sync: bool,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct RoleChannelSettings {
    #[prost(string, tag = "1")]
    pub name: String,
    #[prost(string, tag = "2")]
    pub topic: String,
    #[prost(string, tag = "3")]
    pub description: String,
    #[prost(int32, tag = "4")]
    pub order_index: i32,
    #[prost(int32, tag = "5")]
    pub max_clients: i32,
    #[prost(int32, tag = "6")]
    pub slow_mode_seconds: i32,
    #[prost(int32, tag = "7")]
    pub opus_bitrate: i32,
    #[prost(bool, tag = "8")]
    pub opus_fec: bool,
    #[prost(bool, tag = "9")]
    pub opus_dtx: bool,
    #[prost(bool, tag = "10")]
    pub opus_stereo: bool,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct GetChannelOptionsResponse {
    #[prost(int64, tag = "1")]
    pub revision: i64,
    #[prost(int64, tag = "2")]
    pub channel_id: i64,
    #[prost(string, tag = "3")]
    pub name: String,
    #[prost(message, optional, tag = "4")]
    pub settings: Option<RoleChannelSettings>,
    #[prost(int64, tag = "5")]
    pub affected_channels: i64,
    #[prost(bool, tag = "6")]
    pub can_create_permanent: bool,
    #[prost(bool, tag = "7")]
    pub can_create_temporary: bool,
    #[prost(bool, tag = "8")]
    pub can_manage_access: bool,
    #[prost(int64, tag = "9")]
    pub everyone_id: i64,
    #[prost(message, repeated, tag = "10")]
    pub roles: Vec<ChannelManagementOption>,
    #[prost(string, repeated, tag = "11")]
    pub grantable_capabilities: Vec<String>,
    #[prost(message, repeated, tag = "12")]
    pub destinations: Vec<ChannelManagementOption>,
}

// --- Metadata, config, media limits, chat filters, server text ---

#[derive(Clone, PartialEq, prost::Message)]
pub struct GetServerInfoRequest {}

#[derive(Clone, PartialEq, prost::Message)]
pub struct GetServerInfoResponse {
    #[prost(string, tag = "1")]
    pub name: String,
    #[prost(string, tag = "2")]
    pub version: String,
    #[prost(string, tag = "3")]
    pub platform: String,
    #[prost(int64, tag = "4")]
    pub uptime_seconds: i64,
    #[prost(int64, tag = "5")]
    pub clients_online: i64,
    #[prost(int64, tag = "6")]
    pub channels_online: i64,
    #[prost(int64, tag = "7")]
    pub max_clients: i64,
    #[prost(string, tag = "8")]
    pub motd: String,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct GetClientInfoRequest {
    #[prost(string, tag = "1")]
    pub client_id: String,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct GetClientInfoResponse {
    #[prost(string, tag = "1")]
    pub client_id: String,
    #[prost(string, tag = "2")]
    pub unique_id: String,
    #[prost(string, tag = "3")]
    pub nickname: String,
    #[prost(int64, tag = "4")]
    pub channel_id: i64,
    #[prost(int64, tag = "5")]
    pub connected_at: i64,
    #[prost(int64, tag = "6")]
    pub idle_seconds: i64,
    #[prost(int64, tag = "7")]
    pub ping_ms: i64,
    #[prost(string, tag = "8")]
    pub ip: String,
    #[prost(int64, tag = "9")]
    pub port: i64,
    #[prost(int64, tag = "10")]
    pub bytes_in: i64,
    #[prost(int64, tag = "11")]
    pub bytes_out: i64,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct GetServerConfigRequest {}

#[derive(Clone, PartialEq, prost::Message)]
pub struct GetServerConfigResponse {
    #[prost(int64, tag = "1")]
    pub max_clients: i64,
    #[prost(int64, tag = "2")]
    pub client_timeout_seconds: i64,
    #[prost(int64, tag = "3")]
    pub opus_bitrate: i64,
    #[prost(bool, tag = "4")]
    pub opus_fec: bool,
    #[prost(bool, tag = "5")]
    pub opus_dtx: bool,
    #[prost(bool, tag = "6")]
    pub opus_stereo: bool,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct SetServerConfigRequest {
    #[prost(int32, tag = "1")]
    pub max_clients: i32,
    #[prost(int32, tag = "2")]
    pub client_timeout_seconds: i32,
    #[prost(int32, tag = "3")]
    pub opus_bitrate: i32,
    #[prost(bool, tag = "4")]
    pub opus_fec: bool,
    #[prost(bool, tag = "5")]
    pub opus_dtx: bool,
    #[prost(bool, tag = "6")]
    pub opus_stereo: bool,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct SetServerConfigResponse {
    #[prost(int64, tag = "1")]
    pub max_clients: i64,
    #[prost(int64, tag = "2")]
    pub client_timeout_seconds: i64,
    #[prost(int64, tag = "3")]
    pub opus_bitrate: i64,
    #[prost(bool, tag = "4")]
    pub opus_fec: bool,
    #[prost(bool, tag = "5")]
    pub opus_dtx: bool,
    #[prost(bool, tag = "6")]
    pub opus_stereo: bool,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct GetMediaLimitsRequest {}

#[derive(Clone, PartialEq, prost::Message)]
pub struct GetMediaLimitsResponse {
    #[prost(int64, tag = "1")]
    pub video_max_bitrate: i64,
    #[prost(int64, tag = "2")]
    pub video_max_width: i64,
    #[prost(int64, tag = "3")]
    pub video_max_height: i64,
    #[prost(string, tag = "4")]
    pub revision: String,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct SetMediaLimitsRequest {
    #[prost(int64, tag = "1")]
    pub video_max_bitrate: i64,
    #[prost(int64, tag = "2")]
    pub video_max_width: i64,
    #[prost(int64, tag = "3")]
    pub video_max_height: i64,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct SetMediaLimitsResponse {
    #[prost(int64, tag = "1")]
    pub video_max_bitrate: i64,
    #[prost(int64, tag = "2")]
    pub video_max_width: i64,
    #[prost(int64, tag = "3")]
    pub video_max_height: i64,
    #[prost(string, tag = "4")]
    pub revision: String,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct GetChatFiltersRequest {}

#[derive(Clone, PartialEq, prost::Message)]
pub struct GetChatFiltersResponse {
    #[prost(string, tag = "1")]
    pub word_filter: String,
    #[prost(string, tag = "2")]
    pub link_blacklist: String,
    #[prost(string, tag = "3")]
    pub link_whitelist: String,
    #[prost(bool, tag = "4")]
    pub from_config: bool,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct SetChatFiltersRequest {
    #[prost(string, optional, tag = "1")]
    pub word_filter: Option<String>,
    #[prost(string, optional, tag = "2")]
    pub link_blacklist: Option<String>,
    #[prost(string, optional, tag = "3")]
    pub link_whitelist: Option<String>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct SetChatFiltersResponse {
    #[prost(string, tag = "1")]
    pub word_filter: String,
    #[prost(string, tag = "2")]
    pub link_blacklist: String,
    #[prost(string, tag = "3")]
    pub link_whitelist: String,
    #[prost(bool, tag = "4")]
    pub from_config: bool,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct SetServerTextRequest {
    #[prost(string, tag = "1")]
    pub key: String,
    #[prost(string, optional, tag = "2")]
    pub value: Option<String>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct SetServerTextResponse {
    #[prost(string, tag = "1")]
    pub key: String,
    #[prost(string, tag = "2")]
    pub content_hash: String,
}

// --- Bans ---

#[derive(Clone, PartialEq, prost::Message)]
pub struct ListBansRequest {
    #[prost(int64, tag = "1")]
    pub before_id: i64,
    #[prost(int32, tag = "2")]
    pub limit: i32,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct BanRecord {
    #[prost(int64, tag = "1")]
    pub id: i64,
    #[prost(int64, tag = "2")]
    pub r#type: i64,
    #[prost(string, tag = "3")]
    pub value: String,
    #[prost(string, tag = "4")]
    pub reason: String,
    #[prost(string, tag = "5")]
    pub banned_by: String,
    #[prost(int64, tag = "6")]
    pub created_at: i64,
    #[prost(int64, tag = "7")]
    pub expires_at: i64,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct ListBansResponse {
    #[prost(message, repeated, tag = "1")]
    pub bans: Vec<BanRecord>,
    #[prost(int64, tag = "2")]
    pub next_before_id: i64,
}

// --- Devices ---

#[derive(Clone, PartialEq, prost::Message)]
pub struct ListDevicesRequest {
    #[prost(string, tag = "1")]
    pub unique_id: String,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct RevokeDeviceRequest {
    #[prost(string, tag = "1")]
    pub unique_id: String,
    #[prost(string, tag = "2")]
    pub device_id: String,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct ResetDevicesRequest {
    #[prost(string, tag = "1")]
    pub unique_id: String,
    #[prost(string, tag = "2")]
    pub keep_device_id: String,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct ListDevicesResponse {
    #[prost(string, tag = "1")]
    pub unique_id: String,
    #[prost(message, repeated, tag = "2")]
    pub devices: Vec<DeviceRecord>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct RevokeDeviceResponse {
    #[prost(string, tag = "1")]
    pub unique_id: String,
    #[prost(message, repeated, tag = "2")]
    pub devices: Vec<DeviceRecord>,
    #[prost(message, repeated, tag = "3")]
    pub revoked: Vec<DeviceRecord>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct ResetDevicesResponse {
    #[prost(string, tag = "1")]
    pub unique_id: String,
    #[prost(message, repeated, tag = "2")]
    pub devices: Vec<DeviceRecord>,
    #[prost(message, repeated, tag = "3")]
    pub revoked: Vec<DeviceRecord>,
}

// --- Moderation & removal ---

#[derive(Clone, PartialEq, prost::Message)]
pub struct MoveMemberRequest {
    #[prost(string, tag = "1")]
    pub client_id: String,
    #[prost(int64, tag = "2")]
    pub channel_id: i64,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct MoveMemberResponse {
    #[prost(string, tag = "1")]
    pub client_id: String,
    #[prost(int64, tag = "2")]
    pub channel_id: i64,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct KickMemberRequest {
    #[prost(string, tag = "1")]
    pub client_id: String,
    #[prost(string, tag = "2")]
    pub reason: String,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct KickMemberResponse {
    #[prost(string, tag = "1")]
    pub client_id: String,
    #[prost(bool, tag = "2")]
    pub cleanup_pending: bool,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct BanMemberRequest {
    #[prost(string, tag = "1")]
    pub client_id: String,
    #[prost(string, tag = "2")]
    pub reason: String,
    #[prost(int64, tag = "3")]
    pub duration_seconds: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, prost::Enumeration)]
#[repr(i32)]
pub enum BanPersistenceProto {
    Unspecified = 0,
    Saved = 1,
    Unconfirmed = 2,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct BanMemberResponse {
    #[prost(string, tag = "1")]
    pub unique_id: String,
    #[prost(enumeration = "BanPersistenceProto", tag = "2")]
    pub persistence: i32,
    #[prost(int64, tag = "3")]
    pub expires_at: i64,
    #[prost(bool, tag = "4")]
    pub cleanup_pending: bool,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct DisconnectMemberRequest {
    #[prost(string, tag = "1")]
    pub client_id: String,
    #[prost(int64, tag = "2")]
    pub channel_id: i64,
    #[prost(string, tag = "3")]
    pub reason: String,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct DisconnectMemberResponse {
    #[prost(string, tag = "1")]
    pub client_id: String,
    #[prost(int64, tag = "2")]
    pub channel_id: i64,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct SetMemberVoiceRequest {
    #[prost(string, tag = "1")]
    pub client_id: String,
    #[prost(int64, tag = "2")]
    pub channel_id: i64,
    #[prost(bool, optional, tag = "3")]
    pub muted: Option<bool>,
    #[prost(bool, optional, tag = "4")]
    pub deafened: Option<bool>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct SetMemberVoiceResponse {
    #[prost(int64, tag = "1")]
    pub revision: i64,
    #[prost(string, tag = "2")]
    pub client_id: String,
    #[prost(int64, tag = "3")]
    pub channel_id: i64,
    #[prost(bool, tag = "4")]
    pub muted: bool,
    #[prost(bool, tag = "5")]
    pub deafened: bool,
}

// --- Role & channel mutations ---

#[derive(Clone, PartialEq, prost::Message)]
pub struct ChangeRolesRequest {
    #[prost(string, tag = "1")]
    pub kind: String,
    #[prost(int64, tag = "2")]
    pub expected_revision: i64,
    #[prost(message, optional, tag = "3")]
    pub role: Option<RoleDefinition>,
    #[prost(int64, tag = "4")]
    pub role_id: i64,
    #[prost(int64, repeated, tag = "5")]
    pub role_ids: Vec<i64>,
    #[prost(int64, tag = "6")]
    pub user_id: i64,
    #[prost(message, optional, tag = "7")]
    pub channel: Option<ChannelRoleAccess>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct ChangeRolesResponse {
    #[prost(int64, tag = "1")]
    pub revision: i64,
    #[prost(int64, tag = "2")]
    pub created_role_id: i64,
    #[prost(bool, tag = "3")]
    pub enforcement_pending: bool,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct RoleChannelCreationAccess {
    #[prost(bool, tag = "1")]
    pub synced: bool,
    #[prost(message, repeated, tag = "2")]
    pub overrides: Vec<ChannelRoleOverride>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct ChangeChannelRequest {
    #[prost(string, tag = "1")]
    pub kind: String,
    #[prost(int64, tag = "2")]
    pub expected_revision: i64,
    #[prost(int64, tag = "3")]
    pub channel_id: i64,
    #[prost(int64, tag = "4")]
    pub parent_id: i64,
    #[prost(bool, tag = "5")]
    pub sync_to_parent: bool,
    #[prost(message, optional, tag = "6")]
    pub access: Option<RoleChannelCreationAccess>,
    #[prost(message, optional, tag = "7")]
    pub settings: Option<RoleChannelSettings>,
    #[prost(int32, tag = "8")]
    pub channel_type: i32,
    #[prost(string, tag = "9")]
    pub password: String,
    #[prost(int32, optional, tag = "10")]
    pub order_index: Option<i32>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct ChangeChannelResponse {
    #[prost(int64, tag = "1")]
    pub revision: i64,
    #[prost(int64, tag = "2")]
    pub channel_id: i64,
    #[prost(bool, tag = "3")]
    pub enforcement_pending: bool,
}

// --- Bot integrations ---

#[derive(Clone, PartialEq, prost::Message)]
pub struct BulkDeleteMessagesRequest {
    #[prost(int64, tag = "1")]
    pub channel_id: i64,
    #[prost(int64, repeated, tag = "2")]
    pub message_ids: Vec<i64>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct BulkDeleteMessagesResponse {
    #[prost(int64, repeated, tag = "1")]
    pub deleted_ids: Vec<i64>,
    #[prost(int64, repeated, tag = "2")]
    pub not_found_ids: Vec<i64>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct GetIntegrationScopesRequest {
    #[prost(string, tag = "1")]
    pub unique_id: String,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct GetIntegrationScopesResponse {
    #[prost(string, tag = "1")]
    pub unique_id: String,
    #[prost(bool, tag = "2")]
    pub full: bool,
    #[prost(string, repeated, tag = "3")]
    pub scopes: Vec<String>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct SetIntegrationScopesRequest {
    #[prost(string, tag = "1")]
    pub unique_id: String,
    #[prost(bool, tag = "2")]
    pub full: bool,
    #[prost(string, repeated, tag = "3")]
    pub scopes: Vec<String>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct SetIntegrationScopesResponse {
    #[prost(string, tag = "1")]
    pub unique_id: String,
    #[prost(bool, tag = "2")]
    pub full: bool,
    #[prost(string, repeated, tag = "3")]
    pub scopes: Vec<String>,
}

// --- Events subscription ---

#[derive(Clone, PartialEq, prost::Message)]
pub struct SubscribeEventsRequest {
    #[prost(enumeration = "EventType", repeated, tag = "1")]
    pub event_types: Vec<i32>,
}
