//! Role channel management API, role-authorized file transfer guards, and
//! reusable role moderation/removal primitives (ports `role_channel_api.go`,
//! `role_files.go`, `role_member_move.go`, `role_member_disconnect.go`,
//! `role_voice_moderation.go`, `role_ban.go`, and `role_session_removal.go`).

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use noxa_auth::hash_password;
use noxa_authorization::{
    Background, Capability, ChannelChangeKind, ChannelPolicy, ChannelTreeChange, CommitError,
    Error as AuthzError, RoleEvaluator, RolePolicy, apply_channel_tree_change,
    capabilities as authz_capabilities,
};
use noxa_channels::ChannelManager;
use noxa_filetransfer::{
    Error as FtError, MutationRights, Principal as FtPrincipal, RequestContext as FtRequestContext,
};
use noxa_netproto::{
    CONTROL_CLOSE_KICKED, FileLink, FileTransferInit, FileTransferInitResponse, Frame,
    MAX_BAN_DURATION_SECONDS, MSG_CHANNEL_KEY, MSG_FILE_TRANSFER_INIT_RESPONSE,
    MSG_ROLE_CHANNEL_RESULT, MSG_ROLE_CHANNEL_STATE, MSG_SUBSCRIPTION_STATE,
    MemberDisconnectResult, MemberVoiceSet, MemberVoiceState, MessageType, MoveClient,
    RoleChannelChange, RoleChannelOption, RoleChannelQuery, RoleChannelResult, RoleChannelSettings,
    RoleChannelState, SubscriptionState, decode,
};
use noxa_state::Channel as StateChannel;
use noxa_store::{RoleChannelCreate, RoleChannelSettings as StoreRoleChannelSettings};
use noxa_webrtc::{SLOT_CAM, SLOT_SCREEN};
use serde::Serialize;
use time::OffsetDateTime;

use crate::chat_keys::ChatKeyError;
use crate::conversations::conversation_folder_reserved;
use crate::deps::BackendError;
use crate::hub::{
    Client, DispatchError, ERR_CODE_MALFORMED, ERR_CODE_PERMISSION_DENIED, EVENT_KICKED,
    EVENT_USER_MOVED, METADATA_WRITE_CEILING, TcpServer, UserEvent,
};
use crate::role_admin_ext::RolesAdminExtension;
use crate::role_management::{PolicyCommitFn, PolicyValidateFn, send_role_mgmt_error};
use crate::role_reconcile::RECONCILE_FANOUT_WORKERS;
use crate::rules_moderation::{
    EVENT_MEMBER_VOICE_CHANGED, KickEvent, ban_expiration, ban_expiration_millis, guest_ban_ip,
};
use crate::shield::audit_with_detail;

/// Timeout for exclusive moderation teardown (`role_session_removal.go`).
const SESSION_REMOVAL_TIMEOUT: Duration = Duration::from_secs(10);

/// Channel persistence writer used by `change_role_channel`
/// (`roleChannelWriter` in `role_channel_api.go`).
#[async_trait]
pub trait RoleChannelWriter: Send + Sync {
    async fn change_role_channel(
        &self,
        actor_id: i64,
        change: ChannelTreeChange,
        create: Option<&RoleChannelCreate>,
    ) -> Result<(RolePolicy, i64), AuthzError>;

    async fn edit_role_channel(
        &self,
        actor_id: i64,
        channel_id: i64,
        expected_revision: i64,
        settings: &StoreRoleChannelSettings,
    ) -> Result<RolePolicy, AuthzError>;
}

/// Production [`RoleChannelWriter`] wrapping `Arc<noxa_channels::ChannelManager>`.
pub struct ChannelManagerRoleWriter {
    inner: Arc<ChannelManager>,
}

impl ChannelManagerRoleWriter {
    #[must_use]
    pub fn new(inner: Arc<ChannelManager>) -> Self {
        Self { inner }
    }
}

fn map_channel_error(err: noxa_channels::Error) -> AuthzError {
    match err {
        noxa_channels::Error::Authorization(auth) => auth,
        other => AuthzError::Unavailable(Some(other.to_string())),
    }
}

#[async_trait]
impl RoleChannelWriter for ChannelManagerRoleWriter {
    async fn change_role_channel(
        &self,
        actor_id: i64,
        change: ChannelTreeChange,
        create: Option<&RoleChannelCreate>,
    ) -> Result<(RolePolicy, i64), AuthzError> {
        self.inner
            .change_role_channel(actor_id, change, create)
            .await
            .map_err(map_channel_error)
    }

    async fn edit_role_channel(
        &self,
        actor_id: i64,
        channel_id: i64,
        expected_revision: i64,
        settings: &StoreRoleChannelSettings,
    ) -> Result<RolePolicy, AuthzError> {
        self.inner
            .edit_role_channel(actor_id, channel_id, expected_revision, settings)
            .await
            .map_err(map_channel_error)
    }
}

/// Converts a state channel into its editable [`RoleChannelSettings`].
#[must_use]
pub fn role_channel_settings(ch: &StateChannel) -> RoleChannelSettings {
    RoleChannelSettings {
        name: ch.name.clone(),
        topic: ch.topic.clone(),
        description: ch.description.clone(),
        order_index: ch.order_index,
        max_clients: ch.max_clients,
        slow_mode_seconds: ch.slow_mode_seconds,
        opus_bitrate: ch.opus_bitrate,
        opus_fec: ch.opus_fec,
        opus_dtx: ch.opus_dtx,
        opus_stereo: ch.opus_stereo,
    }
}

/// Builds a `RoleChannelState` view (`buildRoleChannelState` in `role_channel_api.go`).
pub fn build_role_channel_state(
    server: &TcpServer,
    policy: &RolePolicy,
    evaluator: &RoleEvaluator,
    actor: i64,
    query: &RoleChannelQuery,
) -> Result<RoleChannelState, AuthzError> {
    if query.channel_id < 0 {
        return Err(AuthzError::RoleInvalid(None));
    }
    // Visibility is mandatory before reading any resource metadata, even when
    // the caller holds a management grant or supplies a guessed ID.
    if actor < 1
        || !evaluator
            .evaluate(actor, query.channel_id, &Capability::VIEW_CHANNEL)
            .allowed
    {
        return Err(AuthzError::RoleForbidden);
    }
    let Some(sm) = server.deps.state.as_ref() else {
        return Err(AuthzError::Unavailable(None));
    };

    let can_create_permanent = evaluator
        .evaluate(actor, query.channel_id, &Capability::MANAGE_CHANNELS)
        .allowed;
    let can_create_temporary = can_create_permanent
        || evaluator
            .evaluate(
                actor,
                query.channel_id,
                &Capability::CREATE_TEMPORARY_CHANNELS,
            )
            .allowed;
    let can_manage_access = evaluator
        .evaluate(actor, query.channel_id, &Capability::MANAGE_CHANNEL_ACCESS)
        .allowed;

    let mut response = RoleChannelState {
        supports_text_channels: true,
        revision: policy.revision,
        channel_id: query.channel_id,
        capabilities: authz_capabilities()
            .iter()
            .map(noxa_netproto::CapabilityInfo::from)
            .collect(),
        roles: Vec::new(),
        destinations: Vec::new(),
        grantable_capabilities: Vec::new(),
        can_create_permanent,
        can_create_temporary,
        can_manage_access,
        ..Default::default()
    };

    if query.kind == ChannelChangeKind::CREATE {
        if !can_create_temporary {
            return Err(AuthzError::RoleForbidden);
        }
        let cfg = server.cfg.read().unwrap_or_else(|e| e.into_inner());
        response.settings = RoleChannelSettings {
            opus_bitrate: cfg.default_opus_bitrate,
            opus_fec: cfg.default_opus_fec,
            opus_dtx: cfg.default_opus_dtx,
            opus_stereo: cfg.default_opus_stereo,
            ..Default::default()
        };
    } else if query.kind == ChannelChangeKind::MOVE || query.kind == ChannelChangeKind::DELETE {
        // Check every descendant before revealing the subtree count.
        let deleted = apply_channel_tree_change(
            policy,
            actor,
            &ChannelTreeChange {
                kind: ChannelChangeKind::DELETE,
                channel_id: query.channel_id,
                expected_revision: policy.revision,
                ..Default::default()
            },
        )
        .map_err(|_| AuthzError::RoleForbidden)?;
        response.affected_channels = (policy.channels.len() - deleted.channels.len()) as i64;
    } else if query.kind == ChannelChangeKind::EDIT {
        if query.channel_id == 0 || !can_create_permanent {
            return Err(AuthzError::RoleForbidden);
        }
    } else {
        return Err(AuthzError::RoleInvalid(None));
    }

    if query.channel_id > 0 {
        let Some(ch) = sm.get_channel(query.channel_id) else {
            return Err(AuthzError::Unavailable(None));
        };
        response.name.clone_from(&ch.name);
        if query.kind != ChannelChangeKind::CREATE {
            response.settings = role_channel_settings(&ch);
        }
    }

    if query.kind == ChannelChangeKind::CREATE && can_manage_access {
        response.everyone_id = policy.everyone_id;
        for role in &policy.roles {
            if role.id != policy.everyone_id
                && evaluator.can_manage_channel_role(actor, query.channel_id, role.id)
            {
                response.roles.push(RoleChannelOption {
                    id: role.id,
                    name: role.name.clone(),
                    can_sync: false,
                });
            }
        }
        for cap in authz_capabilities() {
            if cap.channel
                && evaluator
                    .evaluate(actor, query.channel_id, &cap.key)
                    .allowed
            {
                response.grantable_capabilities.push(cap.key.clone());
            }
        }
    }

    if query.kind == ChannelChangeKind::MOVE {
        if can_manage_access {
            response.impact_channel_ids =
                evaluator.impact_descendants(&Background, actor, query.channel_id)?;
        }
        let can_sync = evaluator
            .evaluate(actor, query.channel_id, &Capability::MANAGE_CHANNEL_ACCESS)
            .allowed;
        let mut candidates = Vec::with_capacity(sm.channel_count() + 1);
        candidates.push(StateChannel {
            channel_id: 0,
            ..Default::default()
        });
        candidates.extend(sm.list_channels());
        for candidate in candidates {
            if !evaluator
                .evaluate(actor, candidate.channel_id, &Capability::VIEW_CHANNEL)
                .allowed
                || !evaluator
                    .evaluate(actor, candidate.channel_id, &Capability::MANAGE_CHANNELS)
                    .allowed
            {
                continue;
            }
            let mut change = ChannelTreeChange {
                kind: ChannelChangeKind::MOVE,
                channel_id: query.channel_id,
                parent_id: candidate.channel_id,
                expected_revision: policy.revision,
                ..Default::default()
            };
            if apply_channel_tree_change(policy, actor, &change).is_err() {
                continue;
            }
            let sync_ok = if can_sync {
                change.sync_to_parent = true;
                apply_channel_tree_change(policy, actor, &change).is_ok()
            } else {
                false
            };
            response.destinations.push(RoleChannelOption {
                id: candidate.channel_id,
                name: candidate.name,
                can_sync: sync_ok,
            });
        }
        response.destinations.sort_by_key(|d| d.id);
    }

    Ok(response)
}

fn to_store_settings(r: &RoleChannelSettings) -> Result<StoreRoleChannelSettings, AuthzError> {
    let settings = StoreRoleChannelSettings {
        password_hash: None,
        name: r.name.clone(),
        topic: r.topic.clone(),
        description: r.description.clone(),
        order_index: i32::try_from(r.order_index).map_err(|_| AuthzError::RoleInvalid(None))?,
        max_clients: i32::try_from(r.max_clients).map_err(|_| AuthzError::RoleInvalid(None))?,
        slow_mode_seconds: i32::try_from(r.slow_mode_seconds)
            .map_err(|_| AuthzError::RoleInvalid(None))?,
        opus_bitrate: i32::try_from(r.opus_bitrate).map_err(|_| AuthzError::RoleInvalid(None))?,
        opus_fec: r.opus_fec,
        opus_dtx: r.opus_dtx,
        opus_stereo: r.opus_stereo,
    };
    if !settings.valid() {
        return Err(AuthzError::RoleInvalid(None));
    }
    Ok(settings)
}

// --- File Transfer Authorization (`role_files.go`) ---

/// Maps a file-transfer direction string to its required role capability
/// (`fileCapability` in `role_files.go`).
#[must_use]
pub fn file_capability(direction: &str) -> Option<Capability> {
    match direction {
        "upload" => Some(Capability::UPLOAD_FILES),
        "download" => Some(Capability::DOWNLOAD_FILES),
        _ => None,
    }
}

/// Transfer initialization result returned by [`RoleFileTransferOps`].
#[derive(Debug, Clone, Default)]
pub struct FileTransferTicket {
    pub transfer_id: String,
    pub token: String,
    pub resumable: bool,
    pub resume_offset: i64,
}

/// Extended file-transfer backend hook bridging Wave 5C (`noxa-filetransfer`)
/// and Wave 6C/6E (`role_files.go`).
#[allow(clippy::too_many_arguments)]
#[async_trait]
pub trait RoleFileTransferOps: Send + Sync {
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
    ) -> Result<FileTransferTicket, String>;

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
        let _ = sha256;
        self.init_upload(
            principal, rights, channel_id, folder, name, size, uploader, quota_mb,
        )
        .await
    }

    async fn init_download(
        &self,
        principal: FtPrincipal,
        rights: MutationRights,
        channel_id: i64,
        folder: &str,
        name: &str,
    ) -> Result<FileTransferTicket, String>;

    fn port(&self) -> u16;
    fn fingerprint(&self) -> String;

    /// Revokes active transfers for which `keep(principal, scope, direction)` returns `false`.
    fn revoke_transfers(&self, keep: &(dyn Fn(FtPrincipal, i64, &str) -> bool + Send + Sync));

    /// Tombstones channel blobs when a channel is deleted under `roles-v1`.
    fn tombstone_channel_data(&self, channel_id: i64) -> Result<(), String> {
        let _ = channel_id;
        Ok(())
    }

    /// Checks whether a client may create a bearer link for `(channel_id, folder, name)`.
    /// Fails closed by default so unwired implementations cannot bypass ownership checks.
    async fn file_manage_allowed(
        &self,
        _client: &Client,
        _channel_id: i64,
        _folder: &str,
        _name: &str,
        _manage_others: bool,
    ) -> Result<(), BackendError> {
        Err(BackendError::Unavailable(
            "file management authorization unavailable".to_string(),
        ))
    }

    /// Creates and sends the `MsgFileLinkResponse` once role checks succeed.
    async fn file_link_allowed(
        &self,
        server: &TcpServer,
        client: &Client,
        origin: MessageType,
        msg: FileLink,
        principal: FtPrincipal,
        rights: MutationRights,
    ) -> Result<(), DispatchError>;

    /// Checks conversation-folder transfer admission when `folder` is reserved.
    /// Fails closed by default so unwired implementations cannot bypass conversation guards.
    async fn guard_conversation_transfer(
        &self,
        _ctx: &FtRequestContext,
        _client: &Client,
        _scope: i64,
    ) -> Result<(), FtError> {
        Err(FtError::AccessRevoked)
    }

    /// Authorizes access to a reserved private conversation folder.
    async fn authorize_conversation_file(
        &self,
        _unique_id: &str,
        _folder: &str,
        _direction: &str,
        _name: &str,
    ) -> Result<(), String> {
        Err("private conversation files are unavailable".to_string())
    }
}

/// Resolves a live authenticated, non-rules-blocked client matching a file
/// transfer principal (`roleTransferClient` in `role_files.go`).
#[must_use]
pub fn role_transfer_client(server: &TcpServer, principal: &FtPrincipal) -> Option<Arc<Client>> {
    let client = server.client_by_id(&principal.session_id)?;
    if !client.is_authed()
        || client.session_revoked()
        || client.user_id() != principal.user_id
        || client.rules_blocked()
    {
        return None;
    }
    Some(client)
}

/// Result of banning a member (`roleBanResult` in `role_ban.go`).
#[derive(Debug, Clone)]
pub struct RoleBanOutcome {
    pub saved: bool,
    pub pending: bool,
    pub unique_id: String,
    pub expires_at: Option<OffsetDateTime>,
    pub rotated_scopes: Vec<i64>,
}

#[derive(Debug, Clone, Serialize)]
struct MemberVoiceStateEvent<'a> {
    revision: i64,
    client_id: &'a str,
    channel_id: i64,
    muted: bool,
    deafened: bool,
}

impl RolesAdminExtension {
    /// Handles `MsgRoleChannelQuery` (`handleRoleChannelQuery` in `role_channel_api.go`).
    pub async fn handle_role_channel_query(
        &self,
        server: &TcpServer,
        client: &Client,
        origin: MessageType,
        frame: &Frame,
    ) -> Result<(), DispatchError> {
        let Ok(query) = decode::<RoleChannelQuery>(Some(frame)) else {
            return send_role_mgmt_error(server, client, origin, AuthzError::RoleInvalid(None))
                .await;
        };
        if query.channel_id < 0 {
            return send_role_mgmt_error(server, client, origin, AuthzError::RoleInvalid(None))
                .await;
        }
        if (self.authority.is_none() && server.deps.authority.is_none())
            || server.deps.state.is_none()
        {
            return send_role_mgmt_error(server, client, origin, AuthzError::RolesNotConfigured)
                .await;
        }
        let evaluator = match self.require_session_policy(server, client).await {
            Ok(e) => e,
            Err(err) => return send_role_mgmt_error(server, client, origin, err).await,
        };
        let policy = evaluator.policy().clone();
        let resp =
            match build_role_channel_state(server, &policy, &evaluator, client.user_id(), &query) {
                Ok(r) => r,
                Err(err) => {
                    drop(evaluator);
                    return send_role_mgmt_error(server, client, origin, err).await;
                }
            };
        drop(evaluator);
        server
            .write_message(client, MSG_ROLE_CHANNEL_STATE, &resp)
            .await
    }

    /// Handles `MsgRoleChannelChange` (`handleRoleChannelChange` in `role_channel_api.go`).
    pub async fn handle_role_channel_change(
        &self,
        server: &TcpServer,
        client: &Arc<Client>,
        origin: MessageType,
        frame: &Frame,
    ) -> Result<(), DispatchError> {
        let Ok(request) = decode::<RoleChannelChange>(Some(frame)) else {
            return send_role_mgmt_error(server, client, origin, AuthzError::RoleInvalid(None))
                .await;
        };
        if client.session_revoked() || client.rules_blocked() {
            return send_role_mgmt_error(server, client, origin, AuthzError::RoleForbidden).await;
        }
        let client_validate = Arc::clone(client);
        let validate: PolicyValidateFn<'_> = Box::new(move || {
            let c = Arc::clone(&client_validate);
            Box::pin(async move {
                if c.session_revoked() || c.rules_blocked() {
                    return Err(AuthzError::RoleForbidden);
                }
                Ok(())
            })
        });
        let result = match self
            .change_role_channel(server, client.user_id(), request, Some(validate))
            .await
        {
            Ok(r) => r,
            Err(err) => return send_role_mgmt_error(server, client, origin, err).await,
        };
        server
            .write_message(client, MSG_ROLE_CHANNEL_RESULT, &result)
            .await
    }

    /// Validates, preflights before Argon2id hashing, and commits a channel
    /// tree/settings mutation under the exclusive policy gate
    /// (`changeRoleChannel` in `role_channel_api.go`).
    pub async fn change_role_channel<'a>(
        &'a self,
        server: &'a TcpServer,
        actor: i64,
        request: RoleChannelChange,
        validate: Option<PolicyValidateFn<'a>>,
    ) -> Result<RoleChannelResult, AuthzError> {
        let Some(authority) = self.authority.as_ref() else {
            return Err(AuthzError::RolesNotConfigured);
        };
        let Some(writer) = self.channel_writer.as_ref() else {
            return Err(AuthzError::Unavailable(None));
        };
        if request.order_index.is_some() && request.kind != ChannelChangeKind::MOVE {
            return Err(AuthzError::RoleInvalid(None));
        }
        let mut change = ChannelTreeChange {
            kind: request.kind.clone(),
            expected_revision: request.expected_revision,
            channel_id: request.channel_id,
            parent_id: request.parent_id,
            sync_to_parent: request.sync_to_parent,
            order_index: request.order_index,
            temporary: false,
            access: ChannelPolicy::default(),
        };
        let mut settings = if let Some(s) = request.settings.as_ref() {
            Some(to_store_settings(s)?)
        } else {
            None
        };
        if request.set_password && request.kind != ChannelChangeKind::EDIT {
            return Err(AuthzError::RoleInvalid(None));
        }

        let mut create_record: Option<RoleChannelCreate> = None;

        if request.kind == ChannelChangeKind::CREATE {
            if request.settings.is_none()
                || request.channel_id != 0
                || request.sync_to_parent
                || !(0..=2).contains(&request.channel_type)
                || request.password.len() > 4096
                || (request.text_only
                    && (request.channel_type == 0 || !request.password.is_empty()))
            {
                return Err(AuthzError::RoleInvalid(None));
            }
            change.temporary = request.channel_type == 0;
            change.access = ChannelPolicy {
                channel_id: 0,
                parent_id: request.parent_id,
                system_kind: String::new(),
                synced: true,
                overrides: Vec::new(),
            };
            if let Some(acc) = request.access.as_ref() {
                change.access.synced = acc.synced;
                change.access.overrides = acc.overrides.clone();
            }

            // Preflight under shared policy lease (including repeatable validate)
            // before expensive Argon2id hashing.
            {
                let lease = authority.acquire_shared_policy().await?;
                if let Some(validate_fn) = validate.as_ref() {
                    validate_fn().await?;
                }
                let policy = lease.policy();
                let mut preview = change.clone();
                preview.channel_id = policy
                    .channels
                    .iter()
                    .map(|c| c.channel_id)
                    .max()
                    .unwrap_or(0)
                    .checked_add(1)
                    .ok_or(AuthzError::RoleInvalid(None))?;
                preview.access.channel_id = preview.channel_id;
                apply_channel_tree_change(policy, actor, &preview)?;
            }

            let password_hash = if !request.password.is_empty() {
                let pw = request.password.clone();
                tokio::task::spawn_blocking(move || hash_password(&pw))
                    .await
                    .map_err(|e| AuthzError::Unavailable(Some(e.to_string())))?
                    .map_err(|e| AuthzError::Unavailable(Some(e.to_string())))?
            } else {
                String::new()
            };

            let st = settings.as_ref().expect("checked settings.is_some()");
            create_record = Some(RoleChannelCreate {
                name: st.name.clone(),
                topic: st.topic.clone(),
                description: st.description.clone(),
                order_index: st.order_index,
                channel_type: request.channel_type as i32,
                max_clients: st.max_clients,
                slow_mode_seconds: st.slow_mode_seconds,
                password_hash,
                opus_bitrate: st.opus_bitrate,
                opus_fec: st.opus_fec,
                opus_dtx: st.opus_dtx,
                opus_stereo: st.opus_stereo,
                text_only: request.text_only,
            });
        } else if request.kind == ChannelChangeKind::EDIT
            || request.kind == ChannelChangeKind::MOVE
            || request.kind == ChannelChangeKind::DELETE
        {
            if request.channel_id < 1
                || request.text_only
                || request.access.is_some()
                || (!request.password.is_empty() && !request.set_password)
                || request.password.len() > 4096
                || request.channel_type != 0
                || (request.kind == ChannelChangeKind::EDIT) != request.settings.is_some()
                || (request.kind != ChannelChangeKind::MOVE
                    && (request.parent_id != 0 || request.sync_to_parent))
            {
                return Err(AuthzError::RoleInvalid(None));
            }
            if request.set_password
                && !request.password.is_empty()
                && let Some(sm) = server.deps.state.as_ref()
                && sm
                    .get_channel(request.channel_id)
                    .is_some_and(|ch| ch.text_only)
            {
                return Err(AuthzError::RoleInvalid(None));
            }
            // Preflight under shared policy lease (including repeatable validate)
            // before hashing or queueing on the exclusive gate.
            {
                let lease = authority.acquire_shared_policy().await?;
                if let Some(validate_fn) = validate.as_ref() {
                    validate_fn().await?;
                }
                apply_channel_tree_change(lease.policy(), actor, &change)?;
            }

            if request.set_password {
                let hash = if !request.password.is_empty() {
                    let pw = request.password.clone();
                    tokio::task::spawn_blocking(move || hash_password(&pw))
                        .await
                        .map_err(|e| AuthzError::Unavailable(Some(e.to_string())))?
                        .map_err(|e| AuthzError::Unavailable(Some(e.to_string())))?
                } else {
                    String::new()
                };
                if let Some(st) = settings.as_mut() {
                    st.password_hash = Some(hash);
                }
            }
        } else {
            return Err(AuthzError::RoleInvalid(None));
        }

        let created_id = Arc::new(std::sync::atomic::AtomicI64::new(request.channel_id));
        let created_id_commit = Arc::clone(&created_id);
        let writer = Arc::clone(writer);
        let expected_rev = request.expected_revision;
        let is_edit = request.kind == ChannelChangeKind::EDIT;
        let req_channel_id = request.channel_id;

        let commit: PolicyCommitFn<'a> = Box::new(move || {
            Box::pin(async move {
                if is_edit {
                    let st = settings
                        .as_ref()
                        .ok_or_else(|| CommitError::from(AuthzError::RoleInvalid(None)))?;
                    writer
                        .edit_role_channel(actor, req_channel_id, expected_rev, st)
                        .await
                        .map_err(CommitError::from)
                } else {
                    let (policy, id) = writer
                        .change_role_channel(actor, change, create_record.as_ref())
                        .await
                        .map_err(CommitError::from)?;
                    created_id_commit.store(id, std::sync::atomic::Ordering::SeqCst);
                    Ok(policy)
                }
            })
        });

        let outcome = authority
            .change_lifecycle_policy_validated(expected_rev, validate, commit)
            .await;
        let (policy, enforcement_pending) = match outcome {
            Ok(p) => (p, false),
            Err(AuthzError::EnforcementPending { committed, .. }) => (*committed, true),
            Err(err) => return Err(err),
        };
        Ok(RoleChannelResult {
            revision: policy.revision,
            channel_id: created_id.load(std::sync::atomic::Ordering::SeqCst),
            enforcement_pending,
        })
    }

    // --- File transfer guards (`role_files.go`) ---

    /// Authorizes one chunk/finalization/token activation step on the file
    /// transfer transport (`guardRoleFileTransfer` in `role_files.go`).
    /// Retains both the shared policy lease and a shared session read guard
    /// (`role_action_mu`) through `guard_conversation_transfer` and `effect`.
    pub async fn guard_role_file_transfer<F, Fut>(
        &self,
        server: &TcpServer,
        principal: FtPrincipal,
        scope: i64,
        direction: &str,
        effect: F,
    ) -> Result<(), FtError>
    where
        F: FnOnce(FtPrincipal, MutationRights) -> Fut,
        Fut: std::future::Future<Output = Result<(), FtError>>,
    {
        let ctx = FtRequestContext::new();
        self.guard_role_file_transfer_with_ctx(server, &ctx, principal, scope, direction, effect)
            .await
    }

    /// Context-aware variant of [`Self::guard_role_file_transfer`] carrying the
    /// real transfer folder in `ctx` for `scope == 0` conversation-folder checks.
    pub async fn guard_role_file_transfer_with_ctx<F, Fut>(
        &self,
        server: &TcpServer,
        ctx: &FtRequestContext,
        principal: FtPrincipal,
        scope: i64,
        direction: &str,
        effect: F,
    ) -> Result<(), FtError>
    where
        F: FnOnce(FtPrincipal, MutationRights) -> Fut,
        Fut: std::future::Future<Output = Result<(), FtError>>,
    {
        let Some(cap) = file_capability(direction) else {
            return Err(FtError::AccessRevoked);
        };
        if scope < 0 {
            return Err(FtError::AccessRevoked);
        }
        let Ok(policy) = self.acquire_shared_policy(server).await else {
            return Err(FtError::AccessRevoked);
        };
        let Some(client) = role_transfer_client(server, &principal) else {
            return Err(FtError::AccessRevoked);
        };
        let _action = client.read_role_action().await;
        if !client.is_authed()
            || client.session_revoked()
            || client.user_id() != principal.user_id
            || client.rules_blocked()
        {
            return Err(FtError::AccessRevoked);
        }
        if !policy.evaluate(client.user_id(), scope, &cap).allowed {
            return Err(FtError::AccessRevoked);
        }
        let Some(sm) = server.deps.state.as_ref() else {
            return Err(FtError::AccessRevoked);
        };
        if scope > 0 && sm.get_channel(scope).is_none() {
            return Err(FtError::AccessRevoked);
        }
        if let Some(ops) = self.file_ops.as_ref() {
            ops.guard_conversation_transfer(ctx, &client, scope).await?;
        }
        let rights = MutationRights {
            scope,
            uploader: client.unique_id(),
            manage_others: policy
                .evaluate(client.user_id(), scope, &Capability::MANAGE_FILES)
                .allowed,
        };
        effect(principal, rights).await
    }

    /// Handles `MsgFileLink` (`roleFileLink` in `role_files.go`).
    pub async fn handle_role_file_link(
        &self,
        server: &TcpServer,
        client: &Client,
        origin: MessageType,
        frame: &Frame,
    ) -> Result<(), DispatchError> {
        let Some(ops) = self.file_ops.as_ref() else {
            return server
                .send_error_for(
                    client,
                    origin,
                    crate::hub::ERR_CODE_UNAVAILABLE,
                    "file transfer unavailable",
                )
                .await;
        };
        let msg = match decode::<FileLink>(Some(frame)) {
            Ok(m) => m,
            Err(err) => {
                return server
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_MALFORMED,
                        &format!("malformed file_link: {err}"),
                    )
                    .await;
            }
        };
        let evaluator = match self.require_session_policy(server, client).await {
            Ok(e) => e,
            Err(err) => return send_role_mgmt_error(server, client, origin, err).await,
        };
        // Bearer links bypass session authorization on HTTP, so private
        // conversation files may never be published through one.
        if client.rules_blocked()
            || conversation_folder_reserved(msg.channel_id, &msg.folder)
            || !evaluator
                .evaluate(
                    client.user_id(),
                    msg.channel_id,
                    &Capability::DOWNLOAD_FILES,
                )
                .allowed
        {
            drop(evaluator);
            return send_role_mgmt_error(server, client, origin, AuthzError::RoleForbidden).await;
        }
        let manage_others = evaluator
            .evaluate(client.user_id(), msg.channel_id, &Capability::MANAGE_FILES)
            .allowed;
        // Collapse file_manage_allowed failures to RoleForbidden (role_files.go:63-65).
        if ops
            .file_manage_allowed(
                client,
                msg.channel_id,
                &msg.folder,
                &msg.name,
                manage_others,
            )
            .await
            .is_err()
        {
            drop(evaluator);
            return send_role_mgmt_error(server, client, origin, AuthzError::RoleForbidden).await;
        }
        let principal = FtPrincipal {
            user_id: client.user_id(),
            session_id: client.id(),
        };
        let rights = MutationRights {
            scope: msg.channel_id,
            uploader: client.unique_id(),
            manage_others,
        };
        ops.file_link_allowed(server, client, origin, msg, principal, rights)
            .await
    }

    /// Handles `MsgFileTransferInit` (`roleFileTransferInit` in `role_files.go`).
    pub async fn handle_role_file_transfer_init(
        &self,
        server: &TcpServer,
        client: &Client,
        origin: MessageType,
        frame: &Frame,
    ) -> Result<(), DispatchError> {
        let Some(ops) = self.file_ops.as_ref() else {
            return server
                .send_error_for(
                    client,
                    origin,
                    crate::hub::ERR_CODE_UNAVAILABLE,
                    "file transfer unavailable",
                )
                .await;
        };
        let msg = match decode::<FileTransferInit>(Some(frame)) {
            Ok(m) => m,
            Err(err) => {
                return server
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_MALFORMED,
                        &format!("malformed file_transfer_init: {err}"),
                    )
                    .await;
            }
        };
        let Some(cap) = file_capability(&msg.direction) else {
            return server
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_MALFORMED,
                    "direction must be upload or download",
                )
                .await;
        };
        let evaluator = match self.require_session_policy(server, client).await {
            Ok(e) => e,
            Err(err) => return send_role_mgmt_error(server, client, origin, err).await,
        };
        if client.rules_blocked()
            || !evaluator
                .evaluate(client.user_id(), msg.channel_id, &cap)
                .allowed
        {
            drop(evaluator);
            return send_role_mgmt_error(server, client, origin, AuthzError::RoleForbidden).await;
        }
        let Some(sm) = server.deps.state.as_ref() else {
            drop(evaluator);
            return send_role_mgmt_error(server, client, origin, AuthzError::RoleForbidden).await;
        };
        if msg.channel_id < 0 || (msg.channel_id > 0 && sm.get_channel(msg.channel_id).is_none()) {
            drop(evaluator);
            return send_role_mgmt_error(server, client, origin, AuthzError::RoleForbidden).await;
        }
        if conversation_folder_reserved(msg.channel_id, &msg.folder)
            && let Err(reason) = ops
                .authorize_conversation_file(
                    &client.unique_id(),
                    &msg.folder,
                    &msg.direction,
                    &msg.name,
                )
                .await
        {
            drop(evaluator);
            return server
                .send_error_for(client, origin, ERR_CODE_PERMISSION_DENIED, &reason)
                .await;
        }

        let principal = FtPrincipal {
            user_id: client.user_id(),
            session_id: client.id(),
        };
        let rights = MutationRights {
            scope: msg.channel_id,
            uploader: client.unique_id(),
            manage_others: evaluator
                .evaluate(client.user_id(), msg.channel_id, &Capability::MANAGE_FILES)
                .allowed,
        };
        let quota_mb = server
            .cfg
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .file_user_quota_mb;
        let ticket_res = if msg.direction == "upload" {
            if !msg.sha256.is_empty() && !client.unique_id().starts_with("guest:") {
                ops.init_resumable_upload(
                    principal,
                    rights,
                    msg.channel_id,
                    &msg.folder,
                    &msg.name,
                    msg.size,
                    &client.unique_id(),
                    quota_mb,
                    &msg.sha256,
                )
                .await
            } else {
                ops.init_upload(
                    principal,
                    rights,
                    msg.channel_id,
                    &msg.folder,
                    &msg.name,
                    msg.size,
                    &client.unique_id(),
                    quota_mb,
                )
                .await
            }
        } else {
            ops.init_download(principal, rights, msg.channel_id, &msg.folder, &msg.name)
                .await
        };
        let ticket = match ticket_res {
            Ok(t) => t,
            Err(_) => {
                return server
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_MALFORMED,
                        "file transfer unavailable",
                    )
                    .await;
            }
        };
        let fingerprint = ops.fingerprint();
        let resp = FileTransferInitResponse {
            transfer_id: ticket.transfer_id,
            token: ticket.token,
            port: i64::from(ops.port()),
            tls: !fingerprint.is_empty(),
            tls_fingerprint: fingerprint,
            resumable: ticket.resumable,
            resume_offset: ticket.resume_offset,
        };
        server
            .write_message(client, MSG_FILE_TRANSFER_INIT_RESPONSE, &resp)
            .await
    }

    // --- Reusable moderation & removal core (for integrations & native callers) ---

    /// Moves a target member between voice channels under the caller's policy
    /// and metadata barrier (`moveRoleMember` in `role_member_move.go`).
    pub async fn move_role_member(
        &self,
        server: &TcpServer,
        evaluator: &RoleEvaluator,
        actor_id: i64,
        actor_uid: &str,
        actor_client_id: &str,
        msg: &MoveClient,
    ) -> Result<(), AuthzError> {
        if msg.client_id.is_empty() || msg.channel_id <= 0 {
            return Err(AuthzError::RoleInvalid(None));
        }
        let Some(sm) = server.deps.state.as_ref() else {
            return Err(AuthzError::Unavailable(None));
        };
        let destination = sm.get_channel(msg.channel_id);
        let is_home = destination
            .as_ref()
            .is_some_and(|ch| ch.system_kind == "home");
        if !evaluator
            .evaluate(actor_id, msg.channel_id, &Capability::MOVE_MEMBERS)
            .allowed
        {
            return Err(AuthzError::RoleForbidden);
        }
        let Some(target) = server.client_by_id(&msg.client_id) else {
            return Err(AuthzError::RoleForbidden);
        };
        if !target.is_authed() {
            return Err(AuthzError::RoleForbidden);
        }
        let _action = target.lock_role_action().await;
        let Some(before) = sm.get_client(&target.id()) else {
            return Err(AuthzError::RoleForbidden);
        };
        if before.channel_id == 0
            || target.rules_blocked()
            || !evaluator.can_move_member(actor_id, target.user_id())
            || !evaluator
                .evaluate(actor_id, before.channel_id, &Capability::MOVE_MEMBERS)
                .allowed
            || (!is_home
                && !evaluator
                    .evaluate(target.user_id(), msg.channel_id, &Capability::CONNECT)
                    .allowed)
            || (before.status == "invisible"
                && !evaluator
                    .evaluate(actor_id, 0, &Capability::VIEW_CONNECTION_INFO)
                    .allowed)
        {
            return Err(AuthzError::RoleForbidden);
        }
        // Lobby admission is voluntary, including when a home channel has an ID.
        if sm
            .get_channel(before.channel_id)
            .is_some_and(|src| src.system_kind == "home")
        {
            return Err(AuthzError::RoleForbidden);
        }
        // Forced moves deliver the destination's media & chat keys and must not
        // bypass a channel password without BypassChannelPassword.
        if !is_home
            && destination
                .as_ref()
                .is_some_and(|ch| !ch.password_hash.is_empty())
            && !evaluator
                .evaluate(
                    actor_id,
                    msg.channel_id,
                    &Capability::BYPASS_CHANNEL_PASSWORD,
                )
                .allowed
            && !evaluator
                .evaluate(
                    target.user_id(),
                    msg.channel_id,
                    &Capability::BYPASS_CHANNEL_PASSWORD,
                )
                .allowed
        {
            return Err(AuthzError::RoleForbidden);
        }

        let target_id = target.id();
        let hidden = sm.presence_hidden(&before);
        if is_home {
            self.leave_member_channel_locked(
                server,
                evaluator,
                &target,
                before.channel_id,
                hidden,
                actor_client_id,
            )
            .await?;
            if let Some(audit) = server.deps.audit.as_ref() {
                audit_with_detail(
                    audit,
                    actor_uid,
                    "member_moved",
                    &target.unique_id(),
                    &format!("channel={}->home", before.channel_id),
                    &[before.channel_id, msg.channel_id],
                )
                .await;
            }
            return Ok(());
        }

        let prev_channel = if let Some(ch_backend) = server.deps.channels.as_ref() {
            match ch_backend
                .move_client_within_capacity(&target_id, msg.channel_id)
                .await
            {
                Ok(prev) => prev,
                Err(err) if err.to_string().contains("full") => {
                    return Err(AuthzError::RoleConflict);
                }
                Err(err) => return Err(AuthzError::Unavailable(Some(err.to_string()))),
            }
        } else {
            match sm.move_client_within_capacity(&target_id, msg.channel_id) {
                Ok(()) => before.channel_id,
                Err(noxa_state::Error::ChannelFull) => return Err(AuthzError::RoleConflict),
                Err(err) => return Err(AuthzError::Unavailable(Some(err.to_string()))),
            }
        };

        if prev_channel != msg.channel_id {
            server.own_moves.remember_own_channel_move(
                &target_id,
                prev_channel,
                msg.channel_id,
                actor_client_id != target_id,
            );
            // Moving invalidates active screen sharing even if the destination allows it.
            sm.set_sharing(&target_id, false);
        }
        if !evaluator
            .evaluate(
                target.user_id(),
                msg.channel_id,
                &Capability::PRIORITY_SPEAKER,
            )
            .allowed
        {
            sm.set_priority_speaker(&target_id, false);
        }
        if !evaluator
            .evaluate(target.user_id(), msg.channel_id, &Capability::SHARE_SCREEN)
            .allowed
        {
            sm.set_sharing(&target_id, false);
            if let Some(hooks) = self.media_hooks.as_ref() {
                hooks.revoke_video(&target_id, SLOT_SCREEN);
            }
        }
        if !evaluator
            .evaluate(target.user_id(), msg.channel_id, &Capability::SHARE_CAMERA)
            .allowed
            && let Some(hooks) = self.media_hooks.as_ref()
        {
            hooks.revoke_video(&target_id, SLOT_CAM);
        }
        if let Some(hooks) = self.media_hooks.as_ref() {
            hooks.refresh_publishers(evaluator);
        }
        if let Some(voice) = server.deps.voice.as_ref() {
            if prev_channel > 0 && prev_channel != msg.channel_id {
                voice.leave_channel(&target_id, prev_channel);
            }
            voice.join_channel(&target_id, msg.channel_id);
        }
        if prev_channel > 0 && prev_channel != msg.channel_id {
            self.rotate_existing_scope_key_and_fanout(server, evaluator, prev_channel)
                .await;
        }
        self.deliver_destination_key_and_subscriptions(server, evaluator, &target, msg.channel_id)
            .await;

        let ev = UserEvent {
            client_id: target_id.clone(),
            unique_id: target.unique_id(),
            nickname: target.nickname(),
            channel_id: msg.channel_id,
            from_channel_id: prev_channel,
            by_client_id: actor_client_id.to_string(),
            ..Default::default()
        };
        if hidden {
            server.broadcast_to_admins(EVENT_USER_MOVED, &ev, &target.unique_id(), Some(evaluator));
        } else {
            server.broadcast_event(EVENT_USER_MOVED, &ev);
        }
        if let Some(audit) = server.deps.audit.as_ref() {
            audit_with_detail(
                audit,
                actor_uid,
                "member_moved",
                &target.unique_id(),
                &format!("channel={}->{}", before.channel_id, msg.channel_id),
                &[before.channel_id, msg.channel_id],
            )
            .await;
        }
        Ok(())
    }

    /// Rotates `scope`'s chat key ONLY if a key generation already exists
    /// (never minting keys for unused scopes) and fans out `MSG_CHANNEL_KEY`
    /// to authorized remaining channel members and subscribers.
    pub(crate) async fn rotate_existing_scope_key_and_fanout(
        &self,
        server: &TcpServer,
        evaluator: &RoleEvaluator,
        scope: i64,
    ) {
        if scope <= 0 {
            return;
        }
        let Some(chat_keys) = self.chat_keys.as_ref().filter(|k| k.configured()) else {
            return;
        };
        match chat_keys.current(scope).await {
            Err(ChatKeyError::NoScopeKey) => return,
            Err(err) => {
                tracing::warn!(scope, error = %err, "checking scope key before rotation failed");
                return;
            }
            Ok(_) => {}
        }
        let new_gen = match chat_keys.rotate(scope).await {
            Ok((generation, _)) => generation,
            Err(err) => {
                tracing::warn!(scope, error = %err, "rotating departed scope key failed");
                return;
            }
        };
        let Some(sm) = server.deps.state.as_ref() else {
            return;
        };
        let mut recipients = Vec::new();
        for member in sm.list_clients() {
            if member.channel_id != scope && !sm.is_subscribed(&member.client_id, scope) {
                continue;
            }
            if let Some(client) = server.client_by_id(&member.client_id)
                && !client.session_revoked()
                && !client.is_closed()
                && evaluator
                    .evaluate(client.user_id(), scope, &Capability::VIEW_CHANNEL)
                    .allowed
            {
                let pub_key = if !member.e2e_public_key.is_empty() {
                    member.e2e_public_key
                } else {
                    client.x25519()
                };
                if !pub_key.is_empty() {
                    recipients.push((client, pub_key));
                }
            }
        }
        let sem = Arc::new(tokio::sync::Semaphore::new(RECONCILE_FANOUT_WORKERS));
        let mut handles = Vec::with_capacity(recipients.len());
        for (client, pub_key) in recipients {
            let Ok(permit) = Arc::clone(&sem).acquire_owned().await else {
                break;
            };
            let keys = Arc::clone(chat_keys);
            handles.push(tokio::spawn(async move {
                let _permit = permit;
                let Ok(sealed) = keys.seal_for(scope, new_gen, &pub_key).await else {
                    return;
                };
                let Ok(frame) = noxa_netproto::encode(MSG_CHANNEL_KEY, &sealed) else {
                    return;
                };
                let Some(_wguard) = client.wmu.lock_timeout(METADATA_WRITE_CEILING).await else {
                    return;
                };
                let _ = client
                    .write_frame_with_timeout(&frame, METADATA_WRITE_CEILING)
                    .await;
            }));
        }
        for h in handles {
            let _ = h.await;
        }
    }

    async fn deliver_destination_key_and_subscriptions(
        &self,
        server: &TcpServer,
        evaluator: &RoleEvaluator,
        target: &Client,
        dest_channel: i64,
    ) {
        if dest_channel > 0
            && !target.session_revoked()
            && evaluator
                .evaluate(target.user_id(), dest_channel, &Capability::VIEW_CHANNEL)
                .allowed
            && let Some(chat_keys) = self.chat_keys.as_ref().filter(|k| k.configured())
        {
            let pub_key = server
                .deps
                .state
                .as_ref()
                .and_then(|sm| sm.get_client(&target.id()))
                .map(|m| m.e2e_public_key)
                .filter(|k| !k.is_empty())
                .unwrap_or_else(|| target.x25519());
            if !pub_key.is_empty() {
                match chat_keys.ensure_scope(dest_channel).await {
                    Ok((generation, _)) => {
                        if let Ok(sealed) =
                            chat_keys.seal_for(dest_channel, generation, &pub_key).await
                        {
                            let _ = server
                                .write_metadata_reply(target, MSG_CHANNEL_KEY, &sealed)
                                .await;
                        }
                    }
                    Err(err) => {
                        tracing::warn!(
                            client_id = %target.id(),
                            channel_id = dest_channel,
                            error = %err,
                            "delivering destination channel key after move failed"
                        );
                    }
                }
            }
        }
        self.send_filtered_subscription_state(server, evaluator, target)
            .await;
    }

    async fn send_filtered_subscription_state(
        &self,
        server: &TcpServer,
        evaluator: &RoleEvaluator,
        target: &Client,
    ) {
        let ids: Vec<i64> = server
            .subscription_set(target)
            .into_iter()
            .filter(|&id| {
                evaluator
                    .evaluate(target.user_id(), id, &Capability::VIEW_CHANNEL)
                    .allowed
            })
            .collect();
        let _ = server
            .write_metadata_reply(
                target,
                MSG_SUBSCRIPTION_STATE,
                &SubscriptionState { channel_ids: ids },
            )
            .await;
    }

    async fn leave_member_channel_locked(
        &self,
        server: &TcpServer,
        evaluator: &RoleEvaluator,
        target: &Client,
        from_channel: i64,
        hidden: bool,
        actor_client_id: &str,
    ) -> Result<(), AuthzError> {
        let target_id = target.id();
        let Some(sm) = server.deps.state.as_ref() else {
            return Err(AuthzError::Unavailable(None));
        };
        if let Some(ch_backend) = server.deps.channels.as_ref() {
            ch_backend
                .leave_client(&target_id)
                .await
                .map_err(|e| AuthzError::Unavailable(Some(e.to_string())))?;
        } else if let Err(err) = sm.leave_channel(&target_id)
            && !matches!(
                err,
                noxa_state::Error::NotInChannel | noxa_state::Error::ClientNotFound
            )
        {
            return Err(AuthzError::Unavailable(Some(err.to_string())));
        }
        if let Some(hooks) = self.media_hooks.as_ref() {
            hooks.forget_voice_connecting(&target_id);
            hooks.park_media_seat(&target_id);
        }
        sm.set_speaking(&target_id, false);
        sm.set_priority_speaker(&target_id, false);
        sm.set_sharing(&target_id, false);
        server.own_moves.remember_own_channel_move(
            &target_id,
            from_channel,
            0,
            actor_client_id != target_id,
        );
        if let Some(hooks) = self.media_hooks.as_ref() {
            hooks.refresh_publishers(evaluator);
        }
        if from_channel > 0 {
            if let Some(voice) = server.deps.voice.as_ref() {
                voice.leave_channel(&target_id, from_channel);
            }
            self.rotate_existing_scope_key_and_fanout(server, evaluator, from_channel)
                .await;
        }
        self.send_filtered_subscription_state(server, evaluator, target)
            .await;
        let ev = UserEvent {
            client_id: target_id.clone(),
            unique_id: target.unique_id(),
            nickname: target.nickname(),
            channel_id: 0,
            from_channel_id: from_channel,
            by_client_id: actor_client_id.to_string(),
            ..Default::default()
        };
        if hidden {
            server.broadcast_to_admins(EVENT_USER_MOVED, &ev, &target.unique_id(), Some(evaluator));
        } else {
            server.broadcast_event(EVENT_USER_MOVED, &ev);
        }
        Ok(())
    }

    /// Disconnects a member from their current voice channel
    /// (`disconnectRoleMember` in `role_member_disconnect.go`).
    #[allow(clippy::too_many_arguments)]
    pub async fn disconnect_role_member(
        &self,
        server: &TcpServer,
        evaluator: &RoleEvaluator,
        actor_id: i64,
        actor_uid: &str,
        actor_client_id: &str,
        target_id: &str,
        expected_channel: i64,
        reason: &str,
    ) -> Result<MemberDisconnectResult, AuthzError> {
        if target_id.is_empty() || expected_channel < 0 || reason.len() > 4096 {
            return Err(AuthzError::RoleInvalid(None));
        }
        let Some(sm) = server.deps.state.as_ref() else {
            return Err(AuthzError::Unavailable(None));
        };
        let Some(target) = server.client_by_id(target_id) else {
            return Err(AuthzError::RoleForbidden);
        };
        if !target.is_authed() {
            return Err(AuthzError::RoleForbidden);
        }
        let _action = target.lock_role_action().await;
        let Some(before) = sm.get_client(target_id) else {
            return Err(AuthzError::RoleForbidden);
        };
        if before.channel_id <= 0
            || (expected_channel != 0 && before.channel_id != expected_channel)
            || !evaluator.can_manage_member(actor_id, target.user_id())
            || !evaluator
                .evaluate(actor_id, before.channel_id, &Capability::DISCONNECT_MEMBERS)
                .allowed
            || (before.status == "invisible"
                && !evaluator
                    .evaluate(actor_id, 0, &Capability::VIEW_CONNECTION_INFO)
                    .allowed)
        {
            return Err(AuthzError::RoleForbidden);
        }
        let hidden = sm.presence_hidden(&before);
        self.leave_member_channel_locked(
            server,
            evaluator,
            &target,
            before.channel_id,
            hidden,
            target_id,
        )
        .await?;
        let kick_ev = KickEvent {
            client_id: target_id.to_string(),
            channel_id: before.channel_id,
            by_client_id: actor_client_id.to_string(),
            reason: reason.to_string(),
            from_server: false,
            ban: false,
            expires_at: 0,
        };
        if hidden {
            server.broadcast_to_admins(
                EVENT_KICKED,
                &kick_ev,
                &target.unique_id(),
                Some(evaluator),
            );
        } else {
            server.broadcast_event(EVENT_KICKED, &kick_ev);
        }
        if let Some(audit) = server.deps.audit.as_ref() {
            audit_with_detail(
                audit,
                actor_uid,
                "kick",
                &target.unique_id(),
                &format!("from_server=false duration_seconds=0 reason={reason}"),
                &[before.channel_id],
            )
            .await;
        }
        Ok(MemberDisconnectResult {
            client_id: target_id.to_string(),
            channel_id: before.channel_id,
        })
    }

    /// Sets server-enforced mute/deafen flags on a target member
    /// (`setRoleMemberVoice` in `role_voice_moderation.go`). Both capabilities
    /// are verified before either flag mutates.
    pub async fn set_role_member_voice(
        &self,
        server: &TcpServer,
        evaluator: &RoleEvaluator,
        actor_id: i64,
        actor_uid: &str,
        msg: &MemberVoiceSet,
    ) -> Result<MemberVoiceState, AuthzError> {
        if (msg.muted.is_none() && msg.deafened.is_none())
            || msg.channel_id <= 0
            || msg.client_id.is_empty()
        {
            return Err(AuthzError::RoleInvalid(None));
        }
        let Some(sm) = server.deps.state.as_ref() else {
            return Err(AuthzError::Unavailable(None));
        };
        if !evaluator
            .evaluate(actor_id, msg.channel_id, &Capability::VIEW_CHANNEL)
            .allowed
        {
            return Err(AuthzError::RoleForbidden);
        }
        let Some(target) = server.client_by_id(&msg.client_id) else {
            return Err(AuthzError::RoleForbidden);
        };
        if !target.is_authed() {
            return Err(AuthzError::RoleForbidden);
        }
        let _action = target.lock_role_action().await;
        let Some(before) = sm.get_client(&target.id()) else {
            return Err(AuthzError::RoleForbidden);
        };
        if before.channel_id != msg.channel_id
            || !evaluator.can_manage_member(actor_id, target.user_id())
        {
            return Err(AuthzError::RoleForbidden);
        }
        if before.status == "invisible"
            && !evaluator
                .evaluate(actor_id, 0, &Capability::VIEW_CONNECTION_INFO)
                .allowed
        {
            return Err(AuthzError::RoleForbidden);
        }
        if msg.muted.is_some()
            && !evaluator
                .evaluate(actor_id, before.channel_id, &Capability::MUTE_MEMBERS)
                .allowed
        {
            return Err(AuthzError::RoleForbidden);
        }
        if msg.deafened.is_some()
            && !evaluator
                .evaluate(actor_id, before.channel_id, &Capability::DEAFEN_MEMBERS)
                .allowed
        {
            return Err(AuthzError::RoleForbidden);
        }
        let after = sm
            .set_server_voice_state(&target.id(), msg.muted, msg.deafened)
            .map_err(|e| AuthzError::Unavailable(Some(e.to_string())))?;
        let result = MemberVoiceState {
            revision: after.voice_revision,
            client_id: target.id(),
            channel_id: after.channel_id,
            muted: after.server_muted,
            deafened: after.server_deafened,
        };
        if let Some(audit) = server.deps.audit.as_ref() {
            audit_with_detail(
                audit,
                actor_uid,
                "member_voice_changed",
                &target.unique_id(),
                &format!(
                    "channel={} muted={}->{} deafened={}->{}",
                    after.channel_id,
                    before.server_muted,
                    after.server_muted,
                    before.server_deafened,
                    after.server_deafened
                ),
                &[after.channel_id],
            )
            .await;
        }
        let voice_ev = MemberVoiceStateEvent {
            revision: result.revision,
            client_id: &result.client_id,
            channel_id: result.channel_id,
            muted: result.muted,
            deafened: result.deafened,
        };
        if sm.presence_hidden(&before) {
            server.broadcast_to_admins(
                EVENT_MEMBER_VOICE_CHANGED,
                &voice_ev,
                &target.unique_id(),
                Some(evaluator),
            );
        } else {
            server.broadcast_event(EVENT_MEMBER_VOICE_CHANGED, &voice_ev);
        }
        Ok(result)
    }

    /// Kicks a member from the server under an exclusive policy lease and
    /// `role_metadata_mu` (`kickRoleMember` in `role_session_removal.go`).
    #[allow(clippy::too_many_arguments)]
    pub async fn kick_role_member(
        &self,
        server: &TcpServer,
        evaluator: &RoleEvaluator,
        actor_id: i64,
        actor_uid: &str,
        actor_client_id: &str,
        target_id: &str,
        reason: &str,
    ) -> Result<bool, AuthzError> {
        if target_id.is_empty() || reason.len() > 4096 {
            return Err(AuthzError::RoleInvalid(None));
        }
        let Some(sm) = server.deps.state.as_ref() else {
            return Err(AuthzError::Unavailable(None));
        };
        if !evaluator
            .evaluate(actor_id, 0, &Capability::KICK_MEMBERS)
            .allowed
        {
            return Err(AuthzError::RoleForbidden);
        }
        let Some(target) = server.client_by_id(target_id) else {
            return Err(AuthzError::RoleForbidden);
        };
        if !target.is_authed() {
            return Err(AuthzError::RoleForbidden);
        }
        let _action = target.lock_role_action().await;
        let Some(before) = sm.get_client(target_id) else {
            return Err(AuthzError::RoleForbidden);
        };
        if !evaluator.can_manage_member(actor_id, target.user_id())
            || !evaluator
                .evaluate(actor_id, before.channel_id, &Capability::VIEW_CHANNEL)
                .allowed
            || (before.status == "invisible"
                && !evaluator
                    .evaluate(actor_id, 0, &Capability::VIEW_CONNECTION_INFO)
                    .allowed)
        {
            return Err(AuthzError::RoleForbidden);
        }
        let event = KickEvent {
            client_id: target.id(),
            channel_id: before.channel_id,
            by_client_id: actor_client_id.to_string(),
            reason: reason.to_string(),
            from_server: true,
            ban: false,
            expires_at: 0,
        };
        let (pending, rotated) = self
            .remove_role_session(server, &target, &event, evaluator)
            .await;
        if let Some(scope) = rotated {
            self.rotate_existing_scope_key_and_fanout(server, evaluator, scope)
                .await;
        }
        if let Some(audit) = server.deps.audit.as_ref() {
            audit_with_detail(
                audit,
                actor_uid,
                "kick",
                &target.unique_id(),
                &format!("from_server=true duration_seconds=0 reason={reason}"),
                &[],
            )
            .await;
        }
        Ok(pending)
    }

    /// Persists a ban and revokes all live sessions, parked resumes, and active
    /// recordings of the target account under an exclusive policy lease and
    /// `role_metadata_mu` (`banRoleMember` in `role_ban.go`).
    #[allow(clippy::too_many_arguments)]
    pub async fn ban_role_member(
        &self,
        server: &TcpServer,
        evaluator: &RoleEvaluator,
        actor_id: i64,
        actor_uid: &str,
        actor_client_id: &str,
        target_id: &str,
        reason: &str,
        seconds: i64,
    ) -> (RoleBanOutcome, Result<(), AuthzError>) {
        let mut out = RoleBanOutcome {
            saved: false,
            pending: false,
            unique_id: String::new(),
            expires_at: None,
            rotated_scopes: Vec::new(),
        };
        if target_id.is_empty()
            || reason.len() > 4096
            || !(0..=MAX_BAN_DURATION_SECONDS).contains(&seconds)
        {
            return (out, Err(AuthzError::RoleInvalid(None)));
        }
        let Some(sm) = server.deps.state.as_ref() else {
            return (out, Err(AuthzError::Unavailable(None)));
        };
        if !evaluator
            .evaluate(actor_id, 0, &Capability::BAN_MEMBERS)
            .allowed
        {
            return (out, Err(AuthzError::RoleForbidden));
        }
        let Some(target) = server.client_by_id(target_id) else {
            return (out, Err(AuthzError::RoleForbidden));
        };
        if !target.is_authed() {
            return (out, Err(AuthzError::RoleForbidden));
        }
        let Some(before) = sm.get_client(target_id) else {
            return (out, Err(AuthzError::RoleForbidden));
        };
        if !evaluator.can_manage_member(actor_id, target.user_id())
            || !evaluator
                .evaluate(actor_id, before.channel_id, &Capability::VIEW_CHANNEL)
                .allowed
            || (before.status == "invisible"
                && !evaluator
                    .evaluate(actor_id, 0, &Capability::VIEW_CONNECTION_INFO)
                    .allowed)
        {
            return (out, Err(AuthzError::RoleForbidden));
        }

        out.unique_id = target.unique_id();
        out.expires_at = ban_expiration(seconds);
        let banned_by = (actor_id > 0).then_some(actor_id);
        let ip = guest_ban_ip(server, &target);

        let insert_res = match self.ban_insert_store.as_ref() {
            Some(store) => store
                .insert_ban(&out.unique_id, &ip, reason, banned_by, out.expires_at)
                .await
                .map_err(|e| AuthzError::Unavailable(Some(e.to_string()))),
            None => Err(AuthzError::Unavailable(Some(
                "ban store unavailable".to_string(),
            ))),
        };
        out.saved = insert_res.is_ok();

        // First close admission for every matching live session, parked resume,
        // and active recording owned by the banned user.
        let sessions: Vec<Arc<Client>> = server
            .all_clients()
            .into_iter()
            .filter(|c| c.is_authed() && c.unique_id() == out.unique_id)
            .collect();
        for c in &sessions {
            c.revoke_session();
        }
        server.resume.revoke_account(&out.unique_id);
        let recordings = if target.user_id() > 0 {
            self.recordings.revoke_for_owner(target.user_id())
        } else {
            Vec::new()
        };

        for c in &sessions {
            let _action = c.lock_role_action().await;
            let channel_id = sm.client_channel_state(&c.id()).map_or(0, |(ch, _)| ch);
            let event = KickEvent {
                client_id: c.id(),
                channel_id,
                by_client_id: actor_client_id.to_string(),
                reason: reason.to_string(),
                from_server: true,
                ban: out.saved,
                expires_at: ban_expiration_millis(out.expires_at),
            };
            let (pending, rotated) = self.remove_role_session(server, c, &event, evaluator).await;
            out.pending = out.pending || pending;
            if let Some(scope) = rotated {
                out.rotated_scopes.push(scope);
            }
        }

        for channel_id in recordings {
            let stop_res = self
                .media_hooks
                .as_ref()
                .and_then(|hooks| hooks.stop_recording(channel_id))
                .unwrap_or_else(|| match server.deps.recorder.as_ref() {
                    Some(rec) => rec.stop(channel_id).map_err(|e| e.to_string()),
                    None => Err("recorder unavailable".to_string()),
                });
            match stop_res {
                Ok(()) => self.recordings.clear_channel(channel_id),
                Err(msg)
                    if {
                        let lower = msg.to_ascii_lowercase();
                        lower.contains("not recording")
                            || lower.contains("not being recorded")
                            || lower.contains("not found")
                    } =>
                {
                    self.recordings.clear_channel(channel_id);
                }
                Err(err) => {
                    out.pending = true;
                    tracing::warn!(channel_id, error = %err, "banned account recording cleanup pending");
                }
            }
        }

        for &scope in &out.rotated_scopes {
            self.rotate_existing_scope_key_and_fanout(server, evaluator, scope)
                .await;
        }

        let action = if out.saved { "ban" } else { "ban_unconfirmed" };
        if let Some(audit) = server.deps.audit.as_ref() {
            audit_with_detail(
                audit,
                actor_uid,
                action,
                &out.unique_id,
                &format!(
                    "duration_seconds={seconds} cleanup_pending={} reason={reason}",
                    out.pending
                ),
                &[],
            )
            .await;
        }
        (out, insert_res)
    }

    /// Performs bounded teardown of an already-authorized session removal
    /// (`removeRoleSession` in `role_session_removal.go`).
    pub async fn remove_role_session(
        &self,
        server: &TcpServer,
        target: &Arc<Client>,
        event: &KickEvent,
        evaluator: &RoleEvaluator,
    ) -> (bool, Option<i64>) {
        let target_id = target.id();
        target.mark_close_cause(CONTROL_CLOSE_KICKED);
        target.revoke_session();
        if let Some(relay) = server.deps.relay.as_ref() {
            relay.revoke(&target_id);
        }
        server.unregister_client(target);
        if let Some(hooks) = self.media_hooks.as_ref() {
            hooks.forget_voice_connecting(&target_id);
            hooks.disconnect_private_call(&target_id);
        }
        if let Some(ft) = server.deps.file_transfer.as_ref() {
            ft.revoke_session_transfers(&target_id);
        }
        if let Some(ops) = self.file_ops.as_ref() {
            let sid = target_id.clone();
            ops.revoke_transfers(&move |p, _, _| p.session_id != sid);
        }

        let hidden = server
            .deps
            .state
            .as_ref()
            .and_then(|sm| sm.get_client(&target_id).map(|m| sm.presence_hidden(&m)))
            .unwrap_or(false);

        let removal_failed = if let Some(ch_backend) = server.deps.channels.as_ref() {
            match tokio::time::timeout(
                SESSION_REMOVAL_TIMEOUT,
                ch_backend.remove_client(&target_id),
            )
            .await
            {
                Ok(Ok(_)) | Ok(Err(BackendError::NotFound)) => false,
                Ok(Err(_)) | Err(_) => true,
            }
        } else if let Some(sm) = server.deps.state.as_ref() {
            let _ = sm.remove_client(&target_id);
            false
        } else {
            false
        };

        if let Some(hooks) = self.media_hooks.as_ref() {
            hooks.release_media_seat(&target_id);
        }
        let voice_failed = server
            .deps
            .voice
            .as_ref()
            .is_some_and(|v| v.close_peer(&target_id).is_err());

        let pending = removal_failed || voice_failed;
        if !pending {
            target.mark_disconnect_cleaned();
        }
        if let Some(bc) = server.deps.broadcast.as_ref() {
            bc.unregister(&target_id);
        }
        server
            .send_terminal_event(target, EVENT_KICKED, event)
            .await;
        target.close_connection();

        if hidden {
            server.broadcast_to_admins(EVENT_KICKED, event, &target.unique_id(), Some(evaluator));
        } else {
            server.broadcast_event(EVENT_KICKED, event);
        }
        let rotated = if !removal_failed && event.channel_id > 0 {
            Some(event.channel_id)
        } else {
            None
        };
        if pending {
            tracing::warn!(client_id = %target_id, "kicked session cleanup pending");
        }
        (pending, rotated)
    }
}
