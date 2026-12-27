//! TS3-style ServerQuery TCP/TLS line protocol server, roles-v1 command
//! dispatch, and SSH session helpers (port of `internal/query`).

pub mod backend;
pub mod json_codec;
pub mod protocol;
pub mod scopes;
pub mod server;
pub mod ssh;

pub use backend::{
    BackendError, BoxFuture, ChannelInfo, DeliverFn, QueryBackend, RoleAuditBackend,
    RoleBanInspectionBackend, RoleBotBackend, RoleBroadcastBackend, RoleChannelBackend,
    RoleComplaintBackend, RoleConfigBackend, RoleCustomMetadataBackend, RoleDeviceBackend,
    RoleEventBackend, RoleFilterBackend, RoleIngressShieldBackend, RoleInspectionBackend,
    RoleIntegrationBackend, RoleManagementBackend, RoleMediaLimitsBackend,
    RoleMemberDisconnectBackend, RoleMemberMoveBackend, RoleMemberRemovalBackend,
    RoleMetadataBackend, RoleRulesBackend, RoleTextBackend, RoleVoiceModerationBackend,
};
pub use protocol::{
    Command, DEFAULT_MAX_LINE_LENGTH, ERR_CHANNEL_FULL, ERR_INSUFFICIENT_PERMISSIONS,
    ERR_INVALID_PARAMETER, ERR_LOGIN_FAILED, ERR_OK, ERR_ROLE_CONFLICT, ERR_SERVER_ERROR,
    ERR_TOO_MANY_CONNECTIONS, ERR_UNKNOWN_COMMAND, LineReadError, error_line, escape,
    parse_command, read_query_line, unescape,
};
pub use scopes::{COMMAND_SCOPES, ROLE_HELP_TEXT, command_allowed_by_scope, command_scope};
pub use server::{
    AUTHORIZATION_MODEL_UPGRADE, DEFAULT_RESPONSE_WRITE_TIMEOUT, MAX_INTEGRATION_RESPONSE_BYTES,
    MAX_QUERY_CONNS_PER_SOURCE, PRE_AUTH_TIMEOUT, SSH_AUTHORIZATION_MODEL_UPGRADE, Server,
    ServerConfigOptions, Session,
};
pub use ssh::{
    CHANNEL_SETUP_TIMEOUT, HANDSHAKE_TIMEOUT, HostKey, MAX_SSH_CHANNELS, MAX_SSH_CHANNELS_PER_CONN,
    MAX_SSH_HANDSHAKES, MAX_SSH_HANDSHAKES_PER_SOURCE, SshQuotaTracker, apply_ssh_env,
    exec_command, load_or_create_host_key, read_private_key_file,
};
