//! Comprehensive unit & integration tests for Phase 6 Wave 6E-1
//! (Role Management, Role Channel API, Audit/Ban/Client Metadata, Guest
//! Enrollment, File Transfer Authorization, Policy Reconciliation, Real-time
//! Media Guard, Own-Channel-Move, Relay Reconciliation, and all 16 Role
//! Integration APIs via `noxa_query::QueryBackend` + `noxa_eventbus::RoleBackend`).

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use noxa_auth::{Ban, IntegrationPrincipal, IntegrationScopeState, User};
use noxa_authorization::{
    Authority, Background, Capability, ChannelChangeKind, ChannelPolicy, ChannelTreeChange,
    CommitError, Context as AuthContext, Error as AuthzError, MemberIdentity, MemberPage,
    MemberQuery, OverrideEffect, PolicyBackend, Role, RoleChange, RoleChangeKind, RoleEvaluator,
    RoleMember, RoleOverride, RolePolicy, apply_channel_tree_change, apply_role_change,
};
use noxa_broadcast::{Broadcaster, Observers};
use noxa_chatcrypto::load_kek_ring;
use noxa_config::Config;
use noxa_eventbus::{DEVICE_CHANGED_TYPE, Event as BusEvent, RoleBackend as EventBusRoleBackend};
use noxa_filetransfer::{Error as FtError, MutationRights, Principal as FtPrincipal};
use noxa_netproto::{
    AUTHORIZATION_MODEL_ROLES_V1, AccessCheck, AccessCheckResult, AuditLog, AuditLogResponse,
    AuthResponse, Authenticate, AvatarGet, BAN_SAVED, BAN_UNCONFIRMED, BanQuery, BanRemove,
    CLIENT_FEATURE_BOUND_LOGIN, ChatFilterResponse, ChatFilterSet, ClientInfoQuery,
    ClientInfoResponse, ComplaintClear, ComplaintQuery, CustomMetadataChange, CustomMetadataQuery,
    Error as WireError, FileLink, FileTransferInit, FileTransferInitResponse, Frame,
    IngressShieldSet, IntegrationDeviceRequest, IntegrationScopesQuery, IntegrationScopesSet,
    MSG_ACCESS_CHECK, MSG_ACCESS_CHECK_RESULT, MSG_AUDIT_LOG, MSG_AUDIT_LOG_RESPONSE,
    MSG_AUTHENTICATE, MSG_AVATAR_GET, MSG_CHANNEL_KEY, MSG_CLIENT_INFO_QUERY,
    MSG_CLIENT_INFO_RESPONSE, MSG_ERROR, MSG_EVENT, MSG_FILE_LINK, MSG_FILE_TRANSFER_INIT,
    MSG_FILE_TRANSFER_INIT_RESPONSE, MSG_ROLE_BAN_REMOVE, MSG_ROLE_BAN_REMOVED, MSG_ROLE_CHANGE,
    MSG_ROLE_CHANGE_RESULT, MSG_ROLE_CHANNEL_CHANGE, MSG_ROLE_CHANNEL_QUERY,
    MSG_ROLE_CHANNEL_RESULT, MSG_ROLE_CHANNEL_STATE, MSG_ROLE_MEMBER_QUERY, MSG_ROLE_MEMBERS,
    MSG_ROLE_QUERY, MSG_ROLE_STATE, MSG_SNAPSHOT, MSG_SUBSCRIPTION_STATE, MediaLimits,
    MediaLimitsChanged, MemberBan, MemberDisconnect, MemberKick, MemberVoiceSet, MessageBulkDelete,
    MessageType, MoveClient, RoleBanRemoved, RoleChangeResult, RoleChannelChange, RoleChannelQuery,
    RoleChannelResult, RoleChannelSettings, RoleChannelState, RoleQuery, RoleState,
    ServerBroadcast, ServerConfig, ServerTextSet, VoiceDiagnostics, decode, encode,
};
use noxa_query::{
    BackendError as QueryBackendError, QueryBackend, RoleAuditBackend, RoleBanInspectionBackend,
    RoleBotBackend, RoleBroadcastBackend, RoleComplaintBackend, RoleConfigBackend,
    RoleCustomMetadataBackend, RoleDeviceBackend, RoleFilterBackend, RoleIngressShieldBackend,
    RoleIntegrationBackend, RoleMediaLimitsBackend, RoleMetadataBackend, RoleRulesBackend,
    RoleTextBackend,
};
use noxa_server::{
    AuditStore, AuthBackend, AvatarReadHook, BackendError, BanAdminStore, BanInsertStore,
    BanPageStore, BulkChatDeleteStore, CONVERSATION_FILE_ROOT, ChannelBackend,
    ChatContentExtension, ChatKeyManager, Client, CompositeExtensionDispatcher,
    CustomMetadataStore, Deps, ERR_CODE_CONFLICT, ERR_CODE_MALFORMED, ERR_CODE_NOT_FOUND,
    ERR_CODE_PERMISSION_DENIED, EVENT_USER_JOINED, ExtensionDispatcher, ExternalConnInfo,
    FileTransferTicket, FullAuthorityHandle, InMemoryRoleAuthority, IntegrationAuthenticator,
    IntegrationDeviceStore, IntegrationFiltersBackend, IntegrationScopeStore, MediaLimitsBackend,
    ReconcileMediaHooks, RecordingBackend, RecordingOwnershipTracker, RoleAuthorityBackend,
    RoleChannelWriter, RoleComplaintStore, RoleFileTransferOps, RoleGuestStore, RoleMemberStore,
    RolePolicyAuthority, RolesAdminExtension, RulesInspectBackend, ScopeKeyStore,
    ServerSettingsStore, TcpServer, VoiceDiagnosticsHook, build_access_check,
    build_role_channel_state, build_role_client_info, build_role_state, can_remove_issued_ban,
    check_message_role_access, file_capability, generate_x25519_keypair, integration_snapshot,
    project_audit_entry, project_integration_event, read_frame_limit_async, relay_allowed,
    role_guest, write_frame_async,
};
use noxa_state::{Channel, Manager as StateManager};
use noxa_store::{
    AuditEntry, BanRecord, Complaint, CustomEntry, Device, RoleChannelCreate,
    RoleChannelSettings as StoreRoleChannelSettings, ScopeKey,
};
use noxa_webrtc::{MediaDelivery, SLOT_CAM, SLOT_MIC, SLOT_SCREEN, SLOT_SCREEN_AUDIO};
use time::OffsetDateTime;
use tokio::io::{AsyncRead, DuplexStream, ReadHalf, WriteHalf, duplex};

// =========================================================================
// Shared Fakes & Test Harness
// =========================================================================

#[derive(Default)]
struct FakeAuditStore {
    entries: Mutex<Vec<AuditEntry>>,
    next_id: AtomicI64,
}

impl FakeAuditStore {
    fn push_raw(&self, entry: AuditEntry) {
        self.entries.lock().unwrap().push(entry);
    }

    fn actions(&self) -> Vec<String> {
        self.entries
            .lock()
            .unwrap()
            .iter()
            .map(|e| e.action.clone())
            .collect()
    }
}

#[async_trait]
impl AuditStore for FakeAuditStore {
    async fn audit_scoped(
        &self,
        actor: &str,
        action: &str,
        target: &str,
        detail: &str,
        channel_ids: &[i64],
    ) {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst) + 1;
        self.entries.lock().unwrap().push(AuditEntry {
            id,
            actor: actor.to_string(),
            action: action.to_string(),
            target: target.to_string(),
            detail: detail.to_string(),
            channel_ids: Some(channel_ids.to_vec()),
            created_at: OffsetDateTime::now_utc(),
        });
    }

    async fn audit_list(
        &self,
        before_id: i64,
        limit: i64,
    ) -> Result<Vec<AuditEntry>, BackendError> {
        let entries = self.entries.lock().unwrap();
        let cap = if limit <= 0 { 50 } else { limit as usize };
        let out: Vec<AuditEntry> = entries
            .iter()
            .rev()
            .filter(|e| before_id <= 0 || e.id < before_id)
            .take(cap)
            .cloned()
            .collect();
        Ok(out)
    }
}

#[derive(Default)]
struct FakeSettingsStore {
    values: Mutex<HashMap<String, (String, u32)>>,
}

#[async_trait]
impl ServerSettingsStore for FakeSettingsStore {
    async fn get_plain_server_settings(
        &self,
        keys: &[&str],
    ) -> Result<HashMap<String, String>, BackendError> {
        let map = self.values.lock().unwrap();
        let mut out = HashMap::new();
        for &k in keys {
            if let Some((val, key_id)) = map.get(k)
                && *key_id == 0
            {
                out.insert(k.to_string(), val.clone());
            }
        }
        Ok(out)
    }

    async fn set_server_settings(
        &self,
        values: &HashMap<String, String>,
        key_id: u32,
    ) -> Result<(), BackendError> {
        let mut map = self.values.lock().unwrap();
        for (k, v) in values {
            map.insert(k.clone(), (v.clone(), key_id));
        }
        Ok(())
    }

    async fn get_server_setting(&self, key: &str) -> Result<(String, u32), BackendError> {
        Ok(self
            .values
            .lock()
            .unwrap()
            .get(key)
            .cloned()
            .unwrap_or_default())
    }

    async fn set_server_setting(
        &self,
        key: &str,
        value: &str,
        key_id: u32,
    ) -> Result<(), BackendError> {
        self.values
            .lock()
            .unwrap()
            .insert(key.to_string(), (value.to_string(), key_id));
        Ok(())
    }
}

#[derive(Default)]
struct FakeBanStore {
    bans: Mutex<Vec<BanRecord>>,
    issuers: Mutex<HashMap<i64, i64>>,
    fail_insert: AtomicBool,
    next_id: AtomicI64,
}

impl FakeBanStore {
    fn seed(&self, id: i64, ban_type: i32, value: &str, issuer_id: i64) {
        self.bans.lock().unwrap().push(BanRecord {
            id,
            ban_type,
            value: value.to_string(),
            reason: "seeded".to_string(),
            banned_by: format!("uid-{issuer_id}"),
            created_at: OffsetDateTime::now_utc(),
            expires_at: None,
        });
        self.issuers.lock().unwrap().insert(id, issuer_id);
        let cur = self.next_id.load(Ordering::SeqCst);
        if id >= cur {
            self.next_id.store(id + 1, Ordering::SeqCst);
        }
    }
}

#[async_trait]
impl BanAdminStore for FakeBanStore {
    async fn ban_issuer(&self, id: i64) -> Result<Option<i64>, BackendError> {
        Ok(self.issuers.lock().unwrap().get(&id).copied())
    }

    async fn list_bans(&self) -> Result<Vec<BanRecord>, BackendError> {
        Ok(self.bans.lock().unwrap().clone())
    }

    async fn delete_ban(&self, id: i64) -> Result<(), BackendError> {
        self.bans.lock().unwrap().retain(|b| b.id != id);
        self.issuers.lock().unwrap().remove(&id);
        Ok(())
    }
}

#[async_trait]
impl BanPageStore for FakeBanStore {
    async fn list_ban_page(
        &self,
        before_id: i64,
        limit: i64,
    ) -> Result<Vec<BanRecord>, BackendError> {
        let mut rows: Vec<BanRecord> = self
            .bans
            .lock()
            .unwrap()
            .iter()
            .filter(|b| before_id <= 0 || b.id < before_id)
            .cloned()
            .collect();
        rows.sort_by_key(|a| std::cmp::Reverse(a.id));
        rows.truncate((limit + 1) as usize);
        Ok(rows)
    }
}

#[async_trait]
impl BanInsertStore for FakeBanStore {
    async fn insert_ban(
        &self,
        unique_id: &str,
        ip: &str,
        reason: &str,
        banned_by: Option<i64>,
        expires_at: Option<OffsetDateTime>,
    ) -> Result<(), BackendError> {
        if self.fail_insert.load(Ordering::SeqCst) {
            return Err(BackendError::Unavailable("db write lost".into()));
        }
        let id = self.next_id.fetch_add(1, Ordering::SeqCst) + 1;
        self.bans.lock().unwrap().push(BanRecord {
            id,
            ban_type: 1,
            value: unique_id.to_string(),
            reason: reason.to_string(),
            banned_by: banned_by.map_or_else(String::new, |v| v.to_string()),
            created_at: OffsetDateTime::now_utc(),
            expires_at,
        });
        if let Some(issuer) = banned_by {
            self.issuers.lock().unwrap().insert(id, issuer);
        }
        if !ip.is_empty() {
            let ip_id = self.next_id.fetch_add(1, Ordering::SeqCst) + 1;
            self.bans.lock().unwrap().push(BanRecord {
                id: ip_id,
                ban_type: 0,
                value: ip.to_string(),
                reason: reason.to_string(),
                banned_by: banned_by.map_or_else(String::new, |v| v.to_string()),
                created_at: OffsetDateTime::now_utc(),
                expires_at,
            });
        }
        Ok(())
    }
}

#[derive(Default)]
struct FakeAuthBackend {
    users: Mutex<HashMap<String, User>>,
}

impl FakeAuthBackend {
    fn add_user(&self, id: i64, unique_id: &str, nickname: &str) {
        self.users.lock().unwrap().insert(
            unique_id.to_string(),
            User {
                id,
                unique_id: unique_id.to_string(),
                nickname: nickname.to_string(),
                display_name: nickname.to_string(),
                is_bot: false,
            },
        );
    }
}

#[async_trait]
impl AuthBackend for FakeAuthBackend {
    async fn authenticate_identifier(
        &self,
        identifier: &str,
        _password: &str,
    ) -> Result<Option<User>, BackendError> {
        Ok(self
            .users
            .lock()
            .unwrap()
            .values()
            .find(|u| u.unique_id == identifier || u.nickname == identifier)
            .cloned())
    }

    async fn authenticate_identity_challenge(
        &self,
        _unique_id: &str,
        _server_binding: &str,
        _challenge: &[u8],
        _signature: &[u8],
    ) -> Result<(String, bool), BackendError> {
        Err(BackendError::UserNotFound)
    }

    async fn lookup_user(&self, unique_id: &str) -> Result<User, BackendError> {
        self.users
            .lock()
            .unwrap()
            .get(unique_id)
            .cloned()
            .ok_or(BackendError::UserNotFound)
    }

    async fn lookup_user_by_public_key(&self, _public_key: &str) -> Result<User, BackendError> {
        Err(BackendError::UserNotFound)
    }

    async fn lookup_active_ban(
        &self,
        _unique_id: &str,
        _ip: &str,
    ) -> Result<Option<Ban>, BackendError> {
        Ok(None)
    }

    async fn bind_public_key(
        &self,
        _user_id: i64,
        _public_key: &str,
        _proven: bool,
    ) -> Result<(), BackendError> {
        Ok(())
    }

    async fn set_e2e_public_key(
        &self,
        _user_id: i64,
        _public_key: &str,
    ) -> Result<(), BackendError> {
        Ok(())
    }

    async fn get_e2e_public_key(&self, _unique_id: &str) -> Result<String, BackendError> {
        Ok(String::new())
    }
}

#[derive(Default)]
struct FakeRoleMemberGuestStore {
    members: Mutex<Vec<MemberIdentity>>,
    next_enrolled_id: AtomicI64,
    authority: Option<Arc<InMemoryRoleAuthority>>,
}

#[async_trait]
impl RoleMemberStore for FakeRoleMemberGuestStore {
    async fn role_members(
        &self,
        _actor_id: i64,
        query: &MemberQuery,
    ) -> Result<MemberPage, AuthzError> {
        let rev = self
            .authority
            .as_ref()
            .map_or(query.expected_revision, |a| a.policy().revision);
        if query.expected_revision != 0 && query.expected_revision != rev {
            return Err(AuthzError::RoleConflict);
        }
        let rows: Vec<MemberIdentity> = self
            .members
            .lock()
            .unwrap()
            .iter()
            .filter(|m| m.user_id > query.after_id)
            .filter(|m| {
                query.search.is_empty()
                    || m.unique_id.contains(&query.search)
                    || m.nickname.contains(&query.search)
            })
            .cloned()
            .collect();
        Ok(MemberPage {
            revision: rev,
            entries: rows,
            more: false,
        })
    }
}

#[async_trait]
impl RoleGuestStore for FakeRoleMemberGuestStore {
    async fn assign_guest_roles(
        &self,
        _actor_id: i64,
        unique_id: &str,
        _public_key: &str,
        nickname: &str,
        change: RoleChange,
    ) -> Result<(RolePolicy, i64), AuthzError> {
        let user_id = self.next_enrolled_id.fetch_add(1, Ordering::SeqCst) + 100;
        let auth = self
            .authority
            .as_ref()
            .ok_or(AuthzError::Unavailable(None))?;
        let mut policy = auth.policy();
        policy.revision += 1;
        policy.members.push(RoleMember {
            user_id,
            role_ids: change.role_ids.clone(),
        });
        self.members.lock().unwrap().push(MemberIdentity {
            user_id,
            unique_id: unique_id.to_string(),
            nickname: nickname.to_string(),
            role_ids: change.role_ids,
            manageable: true,
        });
        Ok((policy, user_id))
    }
}

struct FakeChannelWriter {
    authority: Arc<InMemoryRoleAuthority>,
    state: Arc<StateManager>,
    next_id: AtomicI64,
}

#[async_trait]
impl RoleChannelWriter for FakeChannelWriter {
    async fn change_role_channel(
        &self,
        actor_id: i64,
        mut change: ChannelTreeChange,
        create: Option<&RoleChannelCreate>,
    ) -> Result<(RolePolicy, i64), AuthzError> {
        let current = self.authority.policy();
        let id = if change.kind == ChannelChangeKind::CREATE {
            let new_id = self.next_id.fetch_add(1, Ordering::SeqCst) + 100;
            change.channel_id = new_id;
            change.access.channel_id = new_id;
            new_id
        } else {
            change.channel_id
        };
        let next = apply_channel_tree_change(&current, actor_id, &change)?;
        if let Some(c) = create {
            self.state.add_channel(Channel {
                channel_id: id,
                parent_id: change.parent_id,
                name: c.name.clone(),
                topic: c.topic.clone(),
                description: c.description.clone(),
                order_index: i64::from(c.order_index),
                channel_type: i64::from(c.channel_type),
                max_clients: i64::from(c.max_clients),
                password_hash: c.password_hash.clone(),
                opus_bitrate: i64::from(c.opus_bitrate),
                opus_fec: c.opus_fec,
                opus_dtx: c.opus_dtx,
                opus_stereo: c.opus_stereo,
                slow_mode_seconds: i64::from(c.slow_mode_seconds),
                text_only: c.text_only,
                ..Default::default()
            });
        } else if change.kind == ChannelChangeKind::DELETE {
            self.state.remove_channels(&[id]);
        }
        Ok((next, id))
    }

    async fn edit_role_channel(
        &self,
        actor_id: i64,
        channel_id: i64,
        expected_revision: i64,
        settings: &StoreRoleChannelSettings,
    ) -> Result<RolePolicy, AuthzError> {
        let current = self.authority.policy();
        let change = ChannelTreeChange {
            kind: ChannelChangeKind::EDIT,
            expected_revision,
            channel_id,
            ..Default::default()
        };
        let next = apply_channel_tree_change(&current, actor_id, &change)?;
        if let Some(mut ch) = self.state.get_channel(channel_id) {
            ch.name = settings.name.clone();
            ch.topic = settings.topic.clone();
            if let Some(pw) = settings.password_hash.as_ref() {
                ch.password_hash = pw.clone();
            }
            self.state.add_channel(ch);
        }
        Ok(next)
    }
}

#[derive(Default)]
struct FakeScopeKeyStore {
    next_id: Mutex<HashMap<i64, u32>>,
    rows: Mutex<HashMap<(i64, u32), ScopeKey>>,
}

#[async_trait]
impl ScopeKeyStore for FakeScopeKeyStore {
    async fn count_scope_keys(&self) -> Result<i64, BackendError> {
        Ok(self.rows.lock().unwrap().len() as i64)
    }

    async fn alloc_scope_key_id(&self, scope: i64) -> Result<u32, BackendError> {
        let mut map = self.next_id.lock().unwrap();
        let entry = map.entry(scope).or_insert(1);
        let id = *entry;
        *entry += 1;
        Ok(id)
    }

    async fn current_scope_key(&self, scope: i64) -> Result<Option<ScopeKey>, BackendError> {
        let map = self.rows.lock().unwrap();
        Ok(map
            .iter()
            .filter(|((s, _), v)| *s == scope && v.retired_at.is_none())
            .map(|(_, v)| v.clone())
            .next())
    }

    async fn get_scope_key(
        &self,
        scope: i64,
        key_id: u32,
    ) -> Result<Option<ScopeKey>, BackendError> {
        Ok(self.rows.lock().unwrap().get(&(scope, key_id)).cloned())
    }

    async fn insert_scope_key(
        &self,
        scope: i64,
        key_id: u32,
        wrapped: &[u8],
        kek_id: u16,
    ) -> Result<(), BackendError> {
        self.rows.lock().unwrap().insert(
            (scope, key_id),
            ScopeKey {
                key_id,
                wrapped: wrapped.to_vec(),
                kek_id,
                created_at: OffsetDateTime::now_utc(),
                retired_at: None,
            },
        );
        Ok(())
    }

    async fn rotate_scope_key(
        &self,
        scope: i64,
        new_key_id: u32,
        wrapped: &[u8],
        kek_id: u16,
    ) -> Result<(), BackendError> {
        let mut map = self.rows.lock().unwrap();
        for ((s, _), v) in map.iter_mut() {
            if *s == scope && v.retired_at.is_none() {
                v.retired_at = Some(OffsetDateTime::now_utc());
            }
        }
        map.insert(
            (scope, new_key_id),
            ScopeKey {
                key_id: new_key_id,
                wrapped: wrapped.to_vec(),
                kek_id,
                created_at: OffsetDateTime::now_utc(),
                retired_at: None,
            },
        );
        Ok(())
    }
}

#[derive(Default)]
struct FakeMediaHooks {
    revoked_videos: Mutex<Vec<(String, String)>>,
    whispers_cleared: Mutex<Vec<String>>,
    stopped_recordings: Mutex<Vec<i64>>,
    parked_seats: Mutex<Vec<String>>,
    refreshed_subscribers: Mutex<Vec<String>>,
    refreshed_publishers: AtomicUsize,
}

impl ReconcileMediaHooks for FakeMediaHooks {
    fn set_whisper(&self, client_id: &str, _clients: &[&str], _channels: &[i64], active: bool) {
        if !active {
            self.whispers_cleared
                .lock()
                .unwrap()
                .push(client_id.to_string());
        }
    }

    fn revoke_video(&self, client_id: &str, slot: &str) {
        self.revoked_videos
            .lock()
            .unwrap()
            .push((client_id.to_string(), slot.to_string()));
    }

    fn refresh_subscriber(&self, client_id: &str) {
        self.refreshed_subscribers
            .lock()
            .unwrap()
            .push(client_id.to_string());
    }

    fn refresh_publishers(&self, _after: &RoleEvaluator) {
        self.refreshed_publishers.fetch_add(1, Ordering::SeqCst);
    }

    fn park_media_seat(&self, client_id: &str) {
        self.parked_seats
            .lock()
            .unwrap()
            .push(client_id.to_string());
    }

    fn stop_recording(&self, channel_id: i64) -> Option<Result<(), String>> {
        self.stopped_recordings.lock().unwrap().push(channel_id);
        Some(Ok(()))
    }
}

#[derive(Default)]
struct FakeFileOps {
    active: Mutex<Vec<(FtPrincipal, i64, String)>>,
    links_issued: Mutex<Vec<String>>,
}

#[async_trait]
impl RoleFileTransferOps for FakeFileOps {
    async fn init_upload(
        &self,
        principal: FtPrincipal,
        _rights: MutationRights,
        channel_id: i64,
        _folder: &str,
        _name: &str,
        _size: i64,
        _uploader: &str,
        _quota_mb: i64,
    ) -> Result<FileTransferTicket, String> {
        self.active
            .lock()
            .unwrap()
            .push((principal, channel_id, "upload".into()));
        Ok(FileTransferTicket {
            transfer_id: "tx-up".into(),
            token: "tok-up".into(),
            resumable: false,
            resume_offset: 0,
        })
    }

    async fn init_resumable_upload(
        &self,
        principal: FtPrincipal,
        _rights: MutationRights,
        channel_id: i64,
        _folder: &str,
        _name: &str,
        _size: i64,
        _uploader: &str,
        _quota_mb: i64,
        _sha256: &str,
    ) -> Result<FileTransferTicket, String> {
        self.active
            .lock()
            .unwrap()
            .push((principal, channel_id, "upload".into()));
        Ok(FileTransferTicket {
            transfer_id: "tx-resume".into(),
            token: "tok-resume".into(),
            resumable: true,
            resume_offset: 512,
        })
    }

    async fn init_download(
        &self,
        principal: FtPrincipal,
        _rights: MutationRights,
        channel_id: i64,
        _folder: &str,
        _name: &str,
    ) -> Result<FileTransferTicket, String> {
        self.active
            .lock()
            .unwrap()
            .push((principal, channel_id, "download".into()));
        Ok(FileTransferTicket {
            transfer_id: "tx-down".into(),
            token: "tok-down".into(),
            resumable: false,
            resume_offset: 0,
        })
    }

    fn port(&self) -> u16 {
        9988
    }

    fn fingerprint(&self) -> String {
        "fp-test".into()
    }

    fn revoke_transfers(&self, keep: &(dyn Fn(FtPrincipal, i64, &str) -> bool + Send + Sync)) {
        self.active
            .lock()
            .unwrap()
            .retain(|(p, scope, dir)| keep(p.clone(), *scope, dir));
    }

    async fn file_manage_allowed(
        &self,
        _client: &Client,
        _channel_id: i64,
        _folder: &str,
        _name: &str,
        _manage_others: bool,
    ) -> Result<(), BackendError> {
        Ok(())
    }

    async fn guard_conversation_transfer(
        &self,
        _ctx: &noxa_filetransfer::RequestContext,
        _client: &Client,
        _scope: i64,
    ) -> Result<(), FtError> {
        Ok(())
    }

    async fn file_link_allowed(
        &self,
        _server: &TcpServer,
        _client: &Client,
        _origin: MessageType,
        msg: FileLink,
        _principal: FtPrincipal,
        _rights: MutationRights,
    ) -> Result<(), noxa_server::DispatchError> {
        self.links_issued.lock().unwrap().push(msg.name);
        Ok(())
    }
}

#[derive(Default)]
struct FakeAvatarHook {
    served: Mutex<Vec<String>>,
}

#[async_trait]
impl AvatarReadHook for FakeAvatarHook {
    async fn read_avatar(
        &self,
        _server: &TcpServer,
        _client: &Client,
        _origin: MessageType,
        msg: AvatarGet,
    ) -> Result<(), noxa_server::DispatchError> {
        self.served.lock().unwrap().push(msg.unique_id);
        Ok(())
    }
}

struct FakeVoiceDiagHook;

impl VoiceDiagnosticsHook for FakeVoiceDiagHook {
    fn voice_diagnostics(&self, target: &Client) -> Option<VoiceDiagnostics> {
        Some(VoiceDiagnostics {
            client_id: target.id(),
            ..Default::default()
        })
    }
}

#[derive(Default)]
struct FakeIntegrationAuth {
    denied: AtomicBool,
    scopes: Mutex<HashMap<String, IntegrationScopeState>>,
}

#[async_trait]
impl IntegrationAuthenticator for FakeIntegrationAuth {
    async fn authenticate_integration(
        &self,
        _identifier: &str,
        _password: &str,
        _remote_ip: &str,
    ) -> Result<IntegrationPrincipal, noxa_auth::Error> {
        if self.denied.load(Ordering::SeqCst) {
            return Err(noxa_auth::Error::IntegrationDenied);
        }
        Ok(IntegrationPrincipal::default())
    }

    async fn validate_integration(
        &self,
        _principal: &IntegrationPrincipal,
    ) -> Result<(), noxa_auth::Error> {
        if self.denied.load(Ordering::SeqCst) {
            return Err(noxa_auth::Error::IntegrationDenied);
        }
        Ok(())
    }
}

#[async_trait]
impl IntegrationScopeStore for FakeIntegrationAuth {
    async fn get_integration_scopes(
        &self,
        unique_id: &str,
    ) -> Result<IntegrationScopeState, noxa_auth::Error> {
        self.scopes
            .lock()
            .unwrap()
            .get(unique_id)
            .cloned()
            .ok_or(noxa_auth::Error::IntegrationNotFound)
    }

    async fn set_integration_scopes(
        &self,
        unique_id: &str,
        full: bool,
        scopes: &[String],
    ) -> Result<IntegrationScopeState, noxa_auth::Error> {
        let mut map = self.scopes.lock().unwrap();
        let entry = map
            .get_mut(unique_id)
            .ok_or(noxa_auth::Error::IntegrationNotFound)?;
        entry.full = full;
        entry.scopes = if full { Vec::new() } else { scopes.to_vec() };
        Ok(entry.clone())
    }
}

#[derive(Default)]
struct FakeComplaintStore {
    rows: Mutex<Vec<Complaint>>,
}

#[async_trait]
impl RoleComplaintStore for FakeComplaintStore {
    async fn list_complaint_page(
        &self,
        after_id: i64,
        limit: i64,
    ) -> Result<Vec<Complaint>, BackendError> {
        let mut rows: Vec<Complaint> = self
            .rows
            .lock()
            .unwrap()
            .iter()
            .filter(|c| c.id > after_id)
            .cloned()
            .collect();
        rows.sort_by_key(|c| c.id);
        rows.truncate((limit + 1) as usize);
        Ok(rows)
    }

    async fn delete_complaints_against(
        &self,
        target_unique_id: &str,
        from_unique_id: &str,
    ) -> Result<i64, BackendError> {
        let mut rows = self.rows.lock().unwrap();
        let before = rows.len();
        rows.retain(|c| {
            !(c.target == target_unique_id
                && (from_unique_id.is_empty() || c.reporter == from_unique_id))
        });
        Ok((before - rows.len()) as i64)
    }
}

#[derive(Default)]
struct FakeCustomMetadataStore {
    entries: Mutex<HashMap<String, HashMap<String, String>>>,
}

#[async_trait]
impl CustomMetadataStore for FakeCustomMetadataStore {
    async fn list_custom_page(
        &self,
        unique_id: &str,
        after_key: &str,
        limit: i64,
    ) -> Result<Vec<CustomEntry>, BackendError> {
        let map = self.entries.lock().unwrap();
        let Some(inner) = map.get(unique_id) else {
            return Ok(Vec::new());
        };
        let mut rows: Vec<CustomEntry> = inner
            .iter()
            .filter(|(k, _)| after_key.is_empty() || k.as_str() > after_key)
            .map(|(k, v)| CustomEntry {
                key: k.clone(),
                value: v.clone(),
            })
            .collect();
        rows.sort_by(|a, b| a.key.cmp(&b.key));
        rows.truncate((limit + 1) as usize);
        Ok(rows)
    }

    async fn custom_set(
        &self,
        unique_id: &str,
        key: &str,
        value: &str,
    ) -> Result<(), BackendError> {
        self.entries
            .lock()
            .unwrap()
            .entry(unique_id.to_string())
            .or_default()
            .insert(key.to_string(), value.to_string());
        Ok(())
    }

    async fn custom_del(&self, unique_id: &str, key: &str) -> Result<(), BackendError> {
        if let Some(inner) = self.entries.lock().unwrap().get_mut(unique_id) {
            inner.remove(key);
        }
        Ok(())
    }
}

#[derive(Default)]
struct FakeBulkChatStore {
    messages: Mutex<HashMap<(i64, i64), String>>, // (channel_id, msg_id) -> author_uid
}

#[async_trait]
impl BulkChatDeleteStore for FakeBulkChatStore {
    async fn bulk_delete_chat_messages(
        &self,
        channel_id: i64,
        ids: &[i64],
        authorize: Box<dyn FnOnce(&HashMap<i64, String>) -> Result<(), AuthzError> + Send>,
    ) -> Result<Vec<i64>, AuthzError> {
        let mut msgs = self.messages.lock().unwrap();
        let mut authors = HashMap::new();
        let mut live = Vec::new();
        for &id in ids {
            if let Some(author) = msgs.get(&(channel_id, id)) {
                authors.insert(id, author.clone());
                live.push(id);
            }
        }
        if live.is_empty() {
            return Ok(Vec::new());
        }
        authorize(&authors)?;
        for &id in &live {
            msgs.remove(&(channel_id, id));
        }
        Ok(live)
    }
}

#[derive(Default)]
struct FakeDeviceStore {
    devices: Mutex<Vec<Device>>,
}

#[async_trait]
impl IntegrationDeviceStore for FakeDeviceStore {
    async fn revoke_device(
        &self,
        unique_id: &str,
        device_id: &str,
        reason: &str,
    ) -> Result<Device, AuthzError> {
        let mut devs = self.devices.lock().unwrap();
        let Some(d) = devs
            .iter_mut()
            .find(|d| d.principal == unique_id && d.device_id == device_id && d.active())
        else {
            return Err(AuthzError::RoleInvalid(None));
        };
        d.revoked_at = Some(OffsetDateTime::now_utc());
        d.revoked_reason = reason.to_string();
        Ok(d.clone())
    }

    async fn reset_devices(
        &self,
        unique_id: &str,
        keep: &str,
        reason: &str,
    ) -> Result<Vec<Device>, AuthzError> {
        let mut devs = self.devices.lock().unwrap();
        let mut revoked = Vec::new();
        for d in devs.iter_mut() {
            if d.principal == unique_id && d.active() && d.device_id != keep {
                d.revoked_at = Some(OffsetDateTime::now_utc());
                d.revoked_reason = reason.to_string();
                revoked.push(d.clone());
            }
        }
        Ok(revoked)
    }

    async fn list_devices(
        &self,
        unique_id: &str,
        include_revoked: bool,
    ) -> Result<Vec<Device>, AuthzError> {
        Ok(self
            .devices
            .lock()
            .unwrap()
            .iter()
            .filter(|d| d.principal == unique_id && (include_revoked || d.active()))
            .cloned()
            .collect())
    }
}

#[derive(Default)]
struct FakeFiltersBackend {
    resp: Mutex<ChatFilterResponse>,
    invalidations: AtomicUsize,
}

#[async_trait]
impl IntegrationFiltersBackend for FakeFiltersBackend {
    async fn read_managed_chat_filters(
        &self,
        _server: &TcpServer,
    ) -> Result<ChatFilterResponse, AuthzError> {
        Ok(self.resp.lock().unwrap().clone())
    }

    async fn save_chat_filters(
        &self,
        _server: &TcpServer,
        _actor_uid: &str,
        patch: &ChatFilterSet,
    ) -> Result<ChatFilterResponse, AuthzError> {
        let mut cur = self.resp.lock().unwrap();
        if let Some(w) = patch.word_filter.as_ref() {
            cur.word_filter = w.clone();
        }
        if let Some(b) = patch.link_blacklist.as_ref() {
            cur.link_blacklist = b.clone();
        }
        if let Some(w) = patch.link_whitelist.as_ref() {
            cur.link_whitelist = w.clone();
        }
        cur.from_config = false;
        Ok(cur.clone())
    }

    fn invalidate_filters(&self) {
        self.invalidations.fetch_add(1, Ordering::SeqCst);
    }
}

struct FakeMediaLimitsBackend {
    state: Mutex<MediaLimitsChanged>,
}

impl Default for FakeMediaLimitsBackend {
    fn default() -> Self {
        Self {
            state: Mutex::new(MediaLimitsChanged {
                revision: 1,
                limits: MediaLimits {
                    video_max_bitrate: 2_500_000,
                    video_max_width: 1920,
                    video_max_height: 1080,
                },
            }),
        }
    }
}

#[async_trait]
impl MediaLimitsBackend for FakeMediaLimitsBackend {
    fn snapshot(&self) -> MediaLimitsChanged {
        *self.state.lock().unwrap()
    }

    async fn save(
        &self,
        _actor_uid: &str,
        limits: &MediaLimits,
    ) -> Result<MediaLimitsChanged, AuthzError> {
        let mut st = self.state.lock().unwrap();
        st.revision += 1;
        st.limits = *limits;
        Ok(*st)
    }
}

struct FakeRulesInspect {
    text: String,
    hash: String,
    accepted: i64,
}

#[async_trait]
impl RulesInspectBackend for FakeRulesInspect {
    async fn inspect(&self) -> Result<(String, String, i64), AuthzError> {
        Ok((self.text.clone(), self.hash.clone(), self.accepted))
    }
}

// =========================================================================
// Helper Builders
// =========================================================================

fn make_standard_policy() -> RolePolicy {
    RolePolicy {
        revision: 1,
        owner_id: 1,
        everyone_id: 10,
        default_member_role_id: 0,
        roles: vec![
            Role {
                id: 10,
                name: "@everyone".into(),
                position: 0,
                permissions: vec![
                    Capability::VIEW_CHANNEL,
                    Capability::CONNECT,
                    Capability::SPEAK,
                    Capability::SEND_MESSAGES,
                    Capability::UPLOAD_FILES,
                    Capability::DOWNLOAD_FILES,
                ],
                ..Default::default()
            },
            Role {
                id: 20,
                name: "Moderator".into(),
                position: 2,
                permissions: vec![
                    Capability::MANAGE_ROLES,
                    Capability::MANAGE_CHANNEL_ACCESS,
                    Capability::MANAGE_CHANNELS,
                    Capability::BAN_MEMBERS,
                    Capability::KICK_MEMBERS,
                    Capability::MOVE_MEMBERS,
                    Capability::DISCONNECT_MEMBERS,
                    Capability::MUTE_MEMBERS,
                    Capability::DEAFEN_MEMBERS,
                    Capability::VIEW_AUDIT_LOG,
                ],
                ..Default::default()
            },
            Role {
                id: 30,
                name: "Member".into(),
                position: 1,
                permissions: vec![Capability::WHISPER, Capability::SHARE_SCREEN],
                ..Default::default()
            },
        ],
        members: vec![
            RoleMember {
                user_id: 2,
                role_ids: vec![20],
            },
            RoleMember {
                user_id: 3,
                role_ids: vec![30],
            },
        ],
        channels: vec![
            ChannelPolicy {
                channel_id: 1,
                parent_id: 0,
                system_kind: String::new(),
                synced: true,
                overrides: Vec::new(),
            },
            ChannelPolicy {
                channel_id: 2,
                parent_id: 0,
                system_kind: String::new(),
                synced: false,
                overrides: vec![
                    RoleOverride {
                        role_id: 10,
                        user_id: 0,
                        capability: Capability::VIEW_CHANNEL,
                        effect: OverrideEffect::DENY,
                    },
                    RoleOverride {
                        role_id: 20,
                        user_id: 0,
                        capability: Capability::VIEW_CHANNEL,
                        effect: OverrideEffect::DENY,
                    },
                    RoleOverride {
                        role_id: 20,
                        user_id: 0,
                        capability: Capability::MANAGE_CHANNEL_ACCESS,
                        effect: OverrideEffect::DENY,
                    },
                ],
            },
            ChannelPolicy {
                channel_id: 3,
                parent_id: 2,
                system_kind: String::new(),
                synced: false,
                overrides: vec![
                    RoleOverride {
                        role_id: 20,
                        user_id: 0,
                        capability: Capability::VIEW_CHANNEL,
                        effect: OverrideEffect::ALLOW,
                    },
                    RoleOverride {
                        role_id: 20,
                        user_id: 0,
                        capability: Capability::MANAGE_CHANNEL_ACCESS,
                        effect: OverrideEffect::ALLOW,
                    },
                ],
            },
        ],
    }
}

struct LiveSession {
    cid: String,
    rx: ReadHalf<DuplexStream>,
    tx: WriteHalf<DuplexStream>,
    _task: tokio::task::JoinHandle<()>,
}

impl LiveSession {
    async fn send(&mut self, frame: &Frame) {
        write_frame_async(&mut self.tx, frame).await.unwrap();
    }

    async fn next_frame(&mut self) -> Frame {
        read_frame(&mut self.rx).await
    }
}

async fn login_user(server: &Arc<TcpServer>, username: &str, channel_id: i64) -> LiveSession {
    server.mark_running_for_external();
    let (client_stream, server_stream) = duplex(128 * 1024);
    let srv = Arc::clone(server);
    let task = tokio::spawn(async move {
        let _ = srv
            .serve_external_conn(server_stream, ExternalConnInfo::tcp("127.0.0.1:4242"))
            .await;
    });
    let (mut cr, mut cw) = tokio::io::split(client_stream);
    let auth_frame = encode(
        MSG_AUTHENTICATE,
        &Authenticate {
            client_version: "1.0.0".into(),
            username: username.into(),
            password: "pw".into(),
            authorization_models: vec![AUTHORIZATION_MODEL_ROLES_V1.into()],
            ..Default::default()
        },
    )
    .unwrap();
    write_frame_async(&mut cw, &auth_frame).await.unwrap();
    let resp_f = read_frame(&mut cr).await;
    let resp: AuthResponse = decode(Some(&resp_f)).unwrap();
    assert!(resp.ok, "login failed for {username}: {}", resp.reason);
    // Drain initial Snapshot + SubscriptionState.
    let _ = read_frame(&mut cr).await;
    let _ = read_frame(&mut cr).await;
    if channel_id > 0
        && let Some(sm) = server.deps().state.as_ref()
    {
        let _ = sm.move_client_within_capacity(&resp.client_id, channel_id);
    }
    LiveSession {
        cid: resp.client_id,
        rx: cr,
        tx: cw,
        _task: task,
    }
}

async fn login_guest(
    server: &Arc<TcpServer>,
    nickname: &str,
    channel_id: i64,
    verified_key: Option<&str>,
) -> LiveSession {
    server.mark_running_for_external();
    let (client_stream, server_stream) = duplex(128 * 1024);
    let srv = Arc::clone(server);
    let task = tokio::spawn(async move {
        let _ = srv
            .serve_external_conn(server_stream, ExternalConnInfo::tcp("127.0.0.1:4242"))
            .await;
    });
    let (mut cr, mut cw) = tokio::io::split(client_stream);
    let auth_frame = encode(
        MSG_AUTHENTICATE,
        &Authenticate {
            client_version: "1.0.0".into(),
            anonymous: true,
            nickname: nickname.into(),
            authorization_models: vec![AUTHORIZATION_MODEL_ROLES_V1.into()],
            client_features: vec![CLIENT_FEATURE_BOUND_LOGIN.into()],
            ..Default::default()
        },
    )
    .unwrap();
    write_frame_async(&mut cw, &auth_frame).await.unwrap();
    let resp_f = read_frame(&mut cr).await;
    let resp: AuthResponse = decode(Some(&resp_f)).unwrap();
    assert!(resp.ok, "guest login failed: {}", resp.reason);
    // Drain initial Snapshot + SubscriptionState.
    let _ = read_frame(&mut cr).await;
    let _ = read_frame(&mut cr).await;
    if let Some(key) = verified_key
        && let Some(c) = server.client_by_id(&resp.client_id)
    {
        c.set_verified_guest_key(key.to_string());
    }
    if channel_id > 0
        && let Some(sm) = server.deps().state.as_ref()
    {
        let _ = sm.move_client_within_capacity(&resp.client_id, channel_id);
    }
    LiveSession {
        cid: resp.client_id,
        rx: cr,
        tx: cw,
        _task: task,
    }
}

fn default_auth_backend() -> Arc<FakeAuthBackend> {
    let auth = Arc::new(FakeAuthBackend::default());
    auth.add_user(1, "uid-owner", "Owner");
    auth.add_user(2, "uid-mod", "Mod");
    auth.add_user(3, "uid-mem", "Member");
    auth
}

async fn read_frame<R: AsyncRead + Unpin>(reader: &mut R) -> Frame {
    tokio::time::timeout(
        Duration::from_secs(15),
        read_frame_limit_async(reader, 1024 * 1024),
    )
    .await
    .expect("read frame timed out")
    .expect("read frame failed")
}

fn build_test_chat_keys() -> Arc<ChatKeyManager> {
    let dir = std::env::temp_dir().join(format!(
        "noxa-w6e1-kek-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let kek_path = dir.join("chat.kek");
    let ring = Arc::new(load_kek_ring(&kek_path, "", true).unwrap());
    let store = Arc::new(FakeScopeKeyStore::default());
    Arc::new(ChatKeyManager::new(Some(store), Some(ring), None))
}

// =========================================================================
// 1. Role Management, OCC, Hierarchy & Guest Enrollment
// =========================================================================

#[tokio::test]
async fn role_query_filters_hidden_channels_scrubs_hidden_parents_and_gates_admin_cap() {
    let authority = Arc::new(InMemoryRoleAuthority::new(make_standard_policy()));
    let sm = Arc::new(StateManager::new());
    for (id, parent, name) in [(1, 0, "General"), (2, 0, "Secret"), (3, 2, "VisibleChild")] {
        sm.add_channel(Channel {
            channel_id: id,
            parent_id: parent,
            name: name.into(),
            ..Default::default()
        });
    }
    let ext = Arc::new(
        RolesAdminExtension::new()
            .with_authority(Arc::clone(&authority) as Arc<dyn RolePolicyAuthority>),
    );
    let server = TcpServer::new(
        Config::default(),
        Deps {
            auth: Some(default_auth_backend()),
            state: Some(Arc::clone(&sm)),
            authority: Some(Arc::clone(&authority) as Arc<dyn RoleAuthorityBackend>),
            extension_dispatcher: Some(ext),
            ..Default::default()
        },
    );

    let mut owner = login_user(&server, "Owner", 1).await;
    let mut mod_c = login_user(&server, "Mod", 1).await;
    let mut member = login_user(&server, "Member", 1).await;

    // Non-manager gets PERMISSION_DENIED with exact Go roleError text.
    let q0 = encode(MSG_ROLE_QUERY, &RoleQuery { channel_id: 0 }).unwrap();
    member.send(&q0).await;
    let f = member.next_frame().await;
    assert_eq!(MessageType(f.msg_type), MSG_ERROR);
    let err: WireError = decode(Some(&f)).unwrap();
    assert_eq!(err.code, ERR_CODE_PERMISSION_DENIED);
    assert_eq!(err.message, "you cannot manage this role or channel");

    // Moderator sees channels 1 and 3 (NOT hidden channel 2); channel 3's
    // hidden parent_id is scrubbed to 0; ADMINISTRATOR is omitted from grantable.
    mod_c.send(&q0).await;
    let f = mod_c.next_frame().await;
    assert_eq!(MessageType(f.msg_type), MSG_ROLE_STATE);
    let state: RoleState = decode(Some(&f)).unwrap();
    let ch_ids: Vec<i64> = state.policy.channels.iter().map(|c| c.channel_id).collect();
    assert_eq!(ch_ids, vec![1, 3]);
    let ch3 = state
        .policy
        .channels
        .iter()
        .find(|c| c.channel_id == 3)
        .unwrap();
    assert_eq!(ch3.parent_id, 0);
    assert!(
        !state
            .grantable_capabilities
            .contains(&Capability::ADMINISTRATOR)
    );

    // Owner sees all 3 channels and CAN grant ADMINISTRATOR.
    owner.send(&q0).await;
    let f = owner.next_frame().await;
    let owner_state: RoleState = decode(Some(&f)).unwrap();
    assert_eq!(owner_state.policy.channels.len(), 3);
    assert!(
        owner_state
            .grantable_capabilities
            .contains(&Capability::ADMINISTRATOR)
    );

    // Scoped query on channel 3 for owner shows parent_access_available & overrides.
    let q3 = encode(MSG_ROLE_QUERY, &RoleQuery { channel_id: 3 }).unwrap();
    owner.send(&q3).await;
    let f = owner.next_frame().await;
    let ch3_state: RoleState = decode(Some(&f)).unwrap();
    assert!(ch3_state.parent_access_available);
    assert!(!ch3_state.effective_overrides.is_empty());
    assert!(!ch3_state.parent_overrides.is_empty());
}

#[tokio::test]
async fn role_change_crud_occ_conflict_and_enforcement_pending() {
    let authority = Arc::new(InMemoryRoleAuthority::new(make_standard_policy()));
    let sm = Arc::new(StateManager::new());
    let ext = Arc::new(
        RolesAdminExtension::new()
            .with_authority(Arc::clone(&authority) as Arc<dyn RolePolicyAuthority>),
    );
    let server = TcpServer::new(
        Config::default(),
        Deps {
            auth: Some(default_auth_backend()),
            state: Some(sm),
            authority: Some(Arc::clone(&authority) as Arc<dyn RoleAuthorityBackend>),
            extension_dispatcher: Some(ext),
            ..Default::default()
        },
    );
    let mut owner = login_user(&server, "Owner", 0).await;

    // Create role at revision 1 -> succeeds and returns created_role_id (position 1).
    let create = RoleChange {
        kind: RoleChangeKind::ROLE_CREATE,
        expected_revision: 1,
        role: Role {
            name: "Helper".into(),
            permissions: vec![Capability::MUTE_MEMBERS],
            ..Default::default()
        },
        ..Default::default()
    };
    let frame = encode(MSG_ROLE_CHANGE, &create).unwrap();
    owner.send(&frame).await;
    let f = owner.next_frame().await;
    assert_eq!(MessageType(f.msg_type), MSG_ROLE_CHANGE_RESULT);
    let res: RoleChangeResult = decode(Some(&f)).unwrap();
    assert_eq!(res.revision, 2);
    assert!(res.created_role_id > 0);
    assert!(!res.enforcement_pending);

    // Stale expected_revision=1 returns ERR_CODE_CONFLICT.
    owner.send(&frame).await;
    let f = owner.next_frame().await;
    assert_eq!(MessageType(f.msg_type), MSG_ERROR);
    let err: WireError = decode(Some(&f)).unwrap();
    assert_eq!(err.code, ERR_CODE_CONFLICT);
    assert_eq!(err.message, "permissions changed; refresh before saving");

    // Reconciliation failure returns enforcement_pending=true and closes authority fail-closed.
    authority
        .set_reconcile(Some(Arc::new(|_, _| {
            Err(AuthzError::Unavailable(Some("forced failure".into())))
        })))
        .await;
    let create2 = RoleChange {
        kind: RoleChangeKind::ROLE_CREATE,
        expected_revision: 2,
        role: Role {
            name: "PendingRole".into(),
            ..Default::default()
        },
        ..Default::default()
    };
    let f2 = encode(MSG_ROLE_CHANGE, &create2).unwrap();
    owner.send(&f2).await;
    let f = owner.next_frame().await;
    assert_eq!(MessageType(f.msg_type), MSG_ROLE_CHANGE_RESULT);
    let res2: RoleChangeResult = decode(Some(&f)).unwrap();
    assert_eq!(res2.revision, 3);
    assert!(res2.enforcement_pending);

    // Authority is now closed until reload().
    assert!(authority.evaluator().is_err());
    authority.set_reconcile(None).await;
    authority.reload().await.unwrap();
    assert_eq!(authority.evaluator().unwrap().policy().revision, 3);
}

#[tokio::test]
async fn access_check_enforces_occ_and_hierarchy_and_guest_enrollment_works() {
    let authority = Arc::new(InMemoryRoleAuthority::new(make_standard_policy()));
    let sm = Arc::new(StateManager::new());
    let roster = Arc::new(FakeRoleMemberGuestStore {
        members: Mutex::new(vec![MemberIdentity {
            user_id: 3,
            unique_id: "uid-mem".into(),
            nickname: "Member".into(),
            role_ids: vec![30],
            manageable: true,
        }]),
        next_enrolled_id: AtomicI64::new(0),
        authority: Some(Arc::clone(&authority)),
    });
    let ext = Arc::new(
        RolesAdminExtension::new()
            .with_authority(Arc::clone(&authority) as Arc<dyn RolePolicyAuthority>)
            .with_member_store(Arc::clone(&roster) as Arc<dyn RoleMemberStore>)
            .with_guest_store(Arc::clone(&roster) as Arc<dyn RoleGuestStore>),
    );
    let server = TcpServer::new(
        Config::default(),
        Deps {
            auth: Some(default_auth_backend()),
            state: Some(Arc::clone(&sm)),
            authority: Some(Arc::clone(&authority) as Arc<dyn RoleAuthorityBackend>),
            extension_dispatcher: Some(ext),
            ..Default::default()
        },
    );
    let mut mod_c = login_user(&server, "Mod", 0).await;
    let guest_sess = login_guest(&server, "Guest1", 0, Some("ed25519-guest-pub")).await;
    let guest_client = server.client_by_id(&guest_sess.cid).unwrap();
    let guest_uid = guest_client.unique_id();

    // Access check matching revision succeeds and checks hierarchy.
    let ac = encode(
        MSG_ACCESS_CHECK,
        &AccessCheck {
            user_id: 3,
            channel_id: 0,
            capability: Capability::WHISPER,
            expected_revision: 1,
        },
    )
    .unwrap();
    mod_c.send(&ac).await;
    let f = mod_c.next_frame().await;
    assert_eq!(MessageType(f.msg_type), MSG_ACCESS_CHECK_RESULT);
    let res: AccessCheckResult = decode(Some(&f)).unwrap();
    assert!(res.decision.allowed);
    assert!(res.can_manage_member);

    // Mismatched revision returns CONFLICT.
    let stale = encode(
        MSG_ACCESS_CHECK,
        &AccessCheck {
            user_id: 3,
            channel_id: 0,
            capability: Capability::WHISPER,
            expected_revision: 99,
        },
    )
    .unwrap();
    mod_c.send(&stale).await;
    let f = mod_c.next_frame().await;
    let err: WireError = decode(Some(&f)).unwrap();
    assert_eq!(err.code, ERR_CODE_CONFLICT);

    // Exact-identity member lookup finds the online verified guest without enrolling.
    assert!(role_guest(&server, &guest_uid).is_some());
    let q_guest = Frame::new(
        MSG_ROLE_MEMBER_QUERY.raw(),
        format!(r#"{{"channel_id":0,"expected_revision":1,"search":"{guest_uid}","after_id":0}}"#)
            .into_bytes(),
    );
    mod_c.send(&q_guest).await;
    let f = mod_c.next_frame().await;
    assert_eq!(MessageType(f.msg_type), MSG_ROLE_MEMBERS);
    let page: MemberPage = serde_json::from_slice(&f.payload).unwrap();
    assert_eq!(page.entries.len(), 1);
    assert_eq!(page.entries[0].unique_id, guest_uid);
    assert_eq!(page.entries[0].user_id, 0);
    assert!(page.entries[0].manageable);
    assert_eq!(guest_client.user_id(), 0); // Still a guest!

    // Assigning a role to member_unique_id enrolls the live guest session atomically.
    let enroll = RoleChange {
        kind: RoleChangeKind::MEMBER_ROLES_SET,
        expected_revision: 1,
        user_id: 0,
        member_unique_id: guest_uid.clone(),
        role_ids: vec![30],
        ..Default::default()
    };
    let enroll_frame = encode(MSG_ROLE_CHANGE, &enroll).unwrap();
    mod_c.send(&enroll_frame).await;
    let f = mod_c.next_frame().await;
    assert_eq!(MessageType(f.msg_type), MSG_ROLE_CHANGE_RESULT);
    let enrolled_res: RoleChangeResult = decode(Some(&f)).unwrap();
    assert_eq!(enrolled_res.revision, 2);
    assert!(guest_client.user_id() >= 100);
    assert_eq!(
        sm.get_client(&guest_sess.cid).unwrap().user_id,
        guest_client.user_id()
    );
}

// =========================================================================
// 2. Audit Log, Ban Remove, Client Info & Avatar Visibility
// =========================================================================

#[tokio::test]
async fn audit_log_ban_remove_client_info_and_avatar_visibility() {
    let authority = Arc::new(InMemoryRoleAuthority::new(make_standard_policy()));
    let sm = Arc::new(StateManager::new());
    sm.add_channel(Channel {
        channel_id: 1,
        name: "General".into(),
        ..Default::default()
    });
    sm.add_channel(Channel {
        channel_id: 2,
        name: "Secret".into(),
        ..Default::default()
    });
    let audit = Arc::new(FakeAuditStore::default());
    audit.push_raw(AuditEntry {
        id: 1,
        actor: "uid-owner".into(),
        action: "legacy_unscoped".into(),
        target: "x".into(),
        detail: "secret".into(),
        channel_ids: None, // unscoped legacy row
        created_at: OffsetDateTime::now_utc(),
    });
    audit.push_raw(AuditEntry {
        id: 2,
        actor: "uid-owner".into(),
        action: "hidden_ch_op".into(),
        target: "ch2".into(),
        detail: "hidden".into(),
        channel_ids: Some(vec![2]),
        created_at: OffsetDateTime::now_utc(),
    });
    audit.push_raw(AuditEntry {
        id: 3,
        actor: "uid-mod".into(),
        action: "public_op".into(),
        target: "ch1".into(),
        detail: "visible".into(),
        channel_ids: Some(vec![1]),
        created_at: OffsetDateTime::now_utc(),
    });

    let bans = Arc::new(FakeBanStore::default());
    bans.seed(10, 1, "uid-bad1", 1); // issued by owner (id=1)
    bans.seed(11, 1, "uid-bad2", 2); // issued by mod (id=2)

    let avatar_hook = Arc::new(FakeAvatarHook::default());
    let ext = Arc::new(
        RolesAdminExtension::new()
            .with_authority(Arc::clone(&authority) as Arc<dyn RolePolicyAuthority>)
            .with_avatar_hook(Arc::clone(&avatar_hook) as Arc<dyn AvatarReadHook>)
            .with_voice_diagnostics(Arc::new(FakeVoiceDiagHook)),
    );
    let server = TcpServer::new(
        Config::default(),
        Deps {
            auth: Some(default_auth_backend()),
            state: Some(Arc::clone(&sm)),
            audit: Some(Arc::clone(&audit) as Arc<dyn AuditStore>),
            ban_admin: Some(Arc::clone(&bans) as Arc<dyn BanAdminStore>),
            authority: Some(Arc::clone(&authority) as Arc<dyn RoleAuthorityBackend>),
            extension_dispatcher: Some(ext),
            ..Default::default()
        },
    );

    let mut owner = login_user(&server, "Owner", 2).await;
    let mut mod_c = login_user(&server, "Mod", 1).await;
    let mem = login_user(&server, "Member", 1).await;

    // Moderator audit log: row 3 visible, row 2 (hidden ch) and row 1 (unscoped) restricted!
    let aq = encode(
        MSG_AUDIT_LOG,
        &AuditLog {
            before_id: 0,
            limit: 10,
        },
    )
    .unwrap();
    mod_c.send(&aq).await;
    let f = mod_c.next_frame().await;
    assert_eq!(MessageType(f.msg_type), MSG_AUDIT_LOG_RESPONSE);
    let log: AuditLogResponse = decode(Some(&f)).unwrap();
    assert_eq!(log.entries.len(), 3);
    let by_id: HashMap<i64, _> = log.entries.into_iter().map(|e| (e.id, e)).collect();
    assert!(!by_id[&3].restricted && by_id[&3].action == "public_op");
    assert!(by_id[&2].restricted && by_id[&2].actor.is_empty());
    assert!(by_id[&1].restricted && by_id[&1].actor.is_empty());

    // Owner (Administrator) sees all 3 rows unredacted.
    owner.send(&aq).await;
    let f = owner.next_frame().await;
    let owner_log: AuditLogResponse = decode(Some(&f)).unwrap();
    assert!(owner_log.entries.iter().all(|e| !e.restricted));

    // Ban removal hierarchy: mod CANNOT remove owner's ban (10), CAN remove own ban (11).
    let rm10 = encode(MSG_ROLE_BAN_REMOVE, &BanRemove { ban_id: 10 }).unwrap();
    mod_c.send(&rm10).await;
    let f = mod_c.next_frame().await;
    assert_eq!(
        decode::<WireError>(Some(&f)).unwrap().code,
        ERR_CODE_PERMISSION_DENIED
    );

    let rm11 = encode(MSG_ROLE_BAN_REMOVE, &BanRemove { ban_id: 11 }).unwrap();
    mod_c.send(&rm11).await;
    let f = mod_c.next_frame().await;
    assert_eq!(MessageType(f.msg_type), MSG_ROLE_BAN_REMOVED);
    assert_eq!(decode::<RoleBanRemoved>(Some(&f)).unwrap().ban_id, 11);
    // Idempotent second removal still returns RoleBanRemoved.
    mod_c.send(&rm11).await;
    let f = mod_c.next_frame().await;
    assert_eq!(MessageType(f.msg_type), MSG_ROLE_BAN_REMOVED);
    assert!(audit.actions().contains(&"ban_remove".to_string()));

    // ClientInfo: mod querying owner in hidden channel 2 -> NOT_FOUND.
    let ci_owner = encode(
        MSG_CLIENT_INFO_QUERY,
        &ClientInfoQuery {
            client_id: owner.cid.clone(),
        },
    )
    .unwrap();
    mod_c.send(&ci_owner).await;
    let f = mod_c.next_frame().await;
    assert_eq!(
        decode::<WireError>(Some(&f)).unwrap().code,
        ERR_CODE_NOT_FOUND
    );

    // Mod querying member in visible channel 1 -> no IP, no voice_diagnostics.
    let ci_mem = encode(
        MSG_CLIENT_INFO_QUERY,
        &ClientInfoQuery {
            client_id: mem.cid.clone(),
        },
    )
    .unwrap();
    mod_c.send(&ci_mem).await;
    let f = mod_c.next_frame().await;
    assert_eq!(MessageType(f.msg_type), MSG_CLIENT_INFO_RESPONSE);
    let info: ClientInfoResponse = decode(Some(&f)).unwrap();
    assert_eq!(info.client_id, mem.cid);
    assert!(info.ip.is_empty());
    assert!(info.voice_diagnostics.is_none());

    // Owner querying member -> gets IP, stats, and voice_diagnostics.
    owner.send(&ci_mem).await;
    let f = owner.next_frame().await;
    let owner_info: ClientInfoResponse = decode(Some(&f)).unwrap();
    assert_eq!(owner_info.ip, "127.0.0.1");
    assert_eq!(owner_info.port, 4242);
    assert!(owner_info.voice_diagnostics.is_some());

    // Avatar visibility: mod cannot fetch hidden owner's avatar, CAN fetch visible member's.
    let av_owner = encode(
        MSG_AVATAR_GET,
        &AvatarGet {
            unique_id: "uid-owner".into(),
            ..Default::default()
        },
    )
    .unwrap();
    mod_c.send(&av_owner).await;
    let f = mod_c.next_frame().await;
    assert_eq!(
        decode::<WireError>(Some(&f)).unwrap().code,
        ERR_CODE_NOT_FOUND
    );

    let av_mem = encode(
        MSG_AVATAR_GET,
        &AvatarGet {
            unique_id: "uid-mem".into(),
            ..Default::default()
        },
    )
    .unwrap();
    mod_c.send(&av_mem).await;
    // Wait briefly for duplex loop to process the fire-and-forget fake avatar hook.
    for _ in 0..50 {
        if !avatar_hook.served.lock().unwrap().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(avatar_hook.served.lock().unwrap().as_slice(), &["uid-mem"]);
}

// =========================================================================
// 3. Role Channel API & File Transfer Authorization
// =========================================================================

#[tokio::test]
async fn role_channel_api_and_file_transfer_guards() {
    let authority = Arc::new(InMemoryRoleAuthority::new(make_standard_policy()));
    let sm = Arc::new(StateManager::new());
    sm.add_channel(Channel {
        channel_id: 1,
        name: "General".into(),
        ..Default::default()
    });
    let writer = Arc::new(FakeChannelWriter {
        authority: Arc::clone(&authority),
        state: Arc::clone(&sm),
        next_id: AtomicI64::new(0),
    });
    let file_ops = Arc::new(FakeFileOps::default());
    let ext = Arc::new(
        RolesAdminExtension::new()
            .with_authority(Arc::clone(&authority) as Arc<dyn RolePolicyAuthority>)
            .with_channel_writer(writer)
            .with_file_ops(Arc::clone(&file_ops) as Arc<dyn RoleFileTransferOps>),
    );
    let server = TcpServer::new(
        Config::default(),
        Deps {
            auth: Some(default_auth_backend()),
            state: Some(Arc::clone(&sm)),
            authority: Some(Arc::clone(&authority) as Arc<dyn RoleAuthorityBackend>),
            extension_dispatcher: Some(Arc::clone(&ext) as Arc<dyn ExtensionDispatcher>),
            ..Default::default()
        },
    );
    let mut owner = login_user(&server, "Owner", 1).await;
    let mut guest = login_guest(&server, "Guest", 1, None).await;

    // Query channel create state.
    let q = encode(
        MSG_ROLE_CHANNEL_QUERY,
        &RoleChannelQuery {
            kind: ChannelChangeKind::CREATE,
            channel_id: 0,
        },
    )
    .unwrap();
    owner.send(&q).await;
    let f = owner.next_frame().await;
    assert_eq!(MessageType(f.msg_type), MSG_ROLE_CHANNEL_STATE);
    let st: RoleChannelState = decode(Some(&f)).unwrap();
    assert!(st.supports_text_channels);
    assert!(st.can_create_permanent);
    assert_eq!(st.revision, 1);

    // Text-only channel with password is rejected as invalid!
    let bad_text = RoleChannelChange {
        kind: ChannelChangeKind::CREATE,
        expected_revision: 1,
        channel_type: 2,
        text_only: true,
        password: "secret".into(),
        settings: Some(RoleChannelSettings {
            name: "bad-text".into(),
            ..Default::default()
        }),
        ..Default::default()
    };
    owner
        .send(&encode(MSG_ROLE_CHANNEL_CHANGE, &bad_text).unwrap())
        .await;
    let f = owner.next_frame().await;
    assert_eq!(
        decode::<WireError>(Some(&f)).unwrap().code,
        ERR_CODE_MALFORMED
    );

    // Valid voice channel with password succeeds.
    let create_ok = RoleChannelChange {
        kind: ChannelChangeKind::CREATE,
        expected_revision: 1,
        channel_type: 2,
        password: "room-password".into(),
        settings: Some(RoleChannelSettings {
            name: "VoiceRoom".into(),
            opus_bitrate: 64_000,
            ..Default::default()
        }),
        ..Default::default()
    };
    owner
        .send(&encode(MSG_ROLE_CHANNEL_CHANGE, &create_ok).unwrap())
        .await;
    let f = owner.next_frame().await;
    assert_eq!(MessageType(f.msg_type), MSG_ROLE_CHANNEL_RESULT);
    let res: RoleChannelResult = decode(Some(&f)).unwrap();
    assert_eq!(res.revision, 2);
    assert!(res.channel_id >= 100);

    // File transfer init: registered user with sha256 gets resumable upload; guest gets plain upload.
    let ft_init = encode(
        MSG_FILE_TRANSFER_INIT,
        &FileTransferInit {
            channel_id: 1,
            folder: String::new(),
            name: "doc.txt".into(),
            size: 1024,
            direction: "upload".into(),
            sha256: "a".repeat(64),
        },
    )
    .unwrap();
    owner.send(&ft_init).await;
    let f = owner.next_frame().await;
    assert_eq!(MessageType(f.msg_type), MSG_FILE_TRANSFER_INIT_RESPONSE);
    let r1: FileTransferInitResponse = decode(Some(&f)).unwrap();
    assert!(r1.resumable);
    assert_eq!(r1.resume_offset, 512);

    guest.send(&ft_init).await;
    let f = guest.next_frame().await;
    let r2: FileTransferInitResponse = decode(Some(&f)).unwrap();
    assert!(!r2.resumable);

    // Bearer link on reserved conversation folder is forbidden.
    let conv_link = encode(
        MSG_FILE_LINK,
        &FileLink {
            channel_id: 0,
            folder: format!("{CONVERSATION_FILE_ROOT}/conv-1"),
            name: "secret.png".into(),
        },
    )
    .unwrap();
    owner.send(&conv_link).await;
    let f = owner.next_frame().await;
    assert_eq!(
        decode::<WireError>(Some(&f)).unwrap().code,
        ERR_CODE_PERMISSION_DENIED
    );

    // guard_role_file_transfer allows upload and fails closed on unknown direction.
    let p = FtPrincipal {
        user_id: 1,
        session_id: owner.cid.clone(),
    };
    assert!(
        ext.guard_role_file_transfer(&server, p.clone(), 1, "upload", |_, rights| async move {
            assert!(rights.manage_others);
            Ok(())
        })
        .await
        .is_ok()
    );
    assert!(matches!(
        ext.guard_role_file_transfer(&server, p, 1, "invalid", |_, _| async { Ok(()) })
            .await,
        Err(FtError::AccessRevoked)
    ));
    assert_eq!(file_capability("upload"), Some(Capability::UPLOAD_FILES));
    assert_eq!(
        file_capability("download"),
        Some(Capability::DOWNLOAD_FILES)
    );
    assert_eq!(file_capability("other"), None);
}

// =========================================================================
// 4. Reconciliation Barriers, Media Guard & Own-Channel-Move
// =========================================================================

#[tokio::test]
async fn reconcile_role_policy_and_guard_role_media_enforce_all_barriers() {
    let before_policy = make_standard_policy();
    let authority = Arc::new(InMemoryRoleAuthority::new(before_policy.clone()));
    let sm = Arc::new(StateManager::new());
    sm.add_channel(Channel {
        channel_id: 1,
        name: "General".into(),
        ..Default::default()
    });
    sm.add_channel(Channel {
        channel_id: 2,
        name: "Secret".into(),
        ..Default::default()
    });
    sm.add_channel(Channel {
        channel_id: 3,
        name: "Child".into(),
        parent_id: 2,
        ..Default::default()
    });

    let chat_keys = build_test_chat_keys();
    // Seed key for scope 1 only (leave scope 2 unused to verify no minting!).
    chat_keys.ensure_scope(1).await.unwrap();
    let (gen_before, _) = chat_keys.current(1).await.unwrap();

    let media_hooks = Arc::new(FakeMediaHooks::default());
    let file_ops = Arc::new(FakeFileOps::default());
    let ext = Arc::new(
        RolesAdminExtension::new()
            .with_authority(Arc::clone(&authority) as Arc<dyn RolePolicyAuthority>)
            .with_chat_keys(Arc::clone(&chat_keys))
            .with_media_hooks(Arc::clone(&media_hooks) as Arc<dyn ReconcileMediaHooks>)
            .with_file_ops(Arc::clone(&file_ops) as Arc<dyn RoleFileTransferOps>),
    );
    let server = TcpServer::new(
        Config::default(),
        Deps {
            auth: Some(default_auth_backend()),
            state: Some(Arc::clone(&sm)),
            authority: Some(Arc::clone(&authority) as Arc<dyn RoleAuthorityBackend>),
            extension_dispatcher: Some(Arc::clone(&ext) as Arc<dyn ExtensionDispatcher>),
            ..Default::default()
        },
    );

    let mut owner_sess = login_user(&server, "Owner", 1).await;
    let mut mem_sess = login_user(&server, "Member", 1).await;
    let owner = server.client_by_id(&owner_sess.cid).unwrap();
    let mem = server.client_by_id(&mem_sess.cid).unwrap();
    let (_, owner_pub) = generate_x25519_keypair().unwrap();
    owner.set_x25519(&BASE64_STANDARD.encode(owner_pub));
    sm.set_speaking(&mem_sess.cid, true);
    sm.set_sharing(&mem_sess.cid, true);
    sm.set_status(&mem_sess.cid, "invisible", "");
    sm.subscribe(&mem_sess.cid, &[1]);

    // Active recording owned by user 3, active upload by user 3.
    ext.recordings.set_owner(1, 3);
    file_ops.active.lock().unwrap().push((
        FtPrincipal {
            user_id: 3,
            session_id: mem_sess.cid.clone(),
        },
        1,
        "upload".into(),
    ));

    // guard_role_media allows mic before revocation, blocks when muted, checks whisper & tap.
    let mic_delivery = MediaDelivery {
        sender_id: mem_sess.cid.clone(),
        recipient_id: owner_sess.cid.clone(),
        channel_id: 1,
        recipient_channel_id: 1,
        slot: SLOT_MIC.into(),
        ..Default::default()
    };
    let mut delivered = false;
    ext.guard_role_media(&server, &mic_delivery, || {
        delivered = true;
        Ok(())
    })
    .unwrap();
    assert!(delivered);

    // Server mute blocks audio packet delivery.
    sm.set_server_voice_state(&mem_sess.cid, Some(true), None)
        .unwrap();
    let mut delivered_muted = false;
    ext.guard_role_media(&server, &mic_delivery, || {
        delivered_muted = true;
        Ok(())
    })
    .unwrap();
    assert!(!delivered_muted);
    sm.set_server_voice_state(&mem_sess.cid, Some(false), None)
        .unwrap();

    // Tap delivery denied because user 3 lacks RECORD_CHANNEL, allowed once owner (1) owns it.
    let tap_delivery = MediaDelivery {
        sender_id: mem_sess.cid.clone(),
        channel_id: 1,
        slot: SLOT_MIC.into(),
        tap: true,
        ..Default::default()
    };
    let mut tap_ok = false;
    ext.guard_role_media(&server, &tap_delivery, || {
        tap_ok = true;
        Ok(())
    })
    .unwrap();
    assert!(!tap_ok);
    ext.recordings.set_owner(1, 1);
    ext.guard_role_media(&server, &tap_delivery, || {
        tap_ok = true;
        Ok(())
    })
    .unwrap();
    assert!(tap_ok);
    ext.recordings.set_owner(1, 3); // restore to user 3 for reconciliation test

    // Build revoked policy: deny VIEW_CHANNEL, CONNECT, SPEAK, SHARE_SCREEN, SHARE_CAMERA,
    // WHISPER, UPLOAD_FILES for @everyone/Member on channel 1.
    let mut after_policy = before_policy.clone();
    after_policy.revision = 2;
    after_policy.roles[0].permissions.clear();
    after_policy.roles[2].permissions.clear();
    authority.set_policy(after_policy.clone());

    let before_eval = RoleEvaluator::new(before_policy).unwrap();
    let after_eval = RoleEvaluator::new(after_policy).unwrap();

    ext.reconcile_role_policy(&server, &before_eval, &after_eval)
        .await
        .unwrap();

    // Verify every single revocation barrier fired:
    // 1. File transfer revoked.
    assert!(file_ops.active.lock().unwrap().is_empty());
    // 2. Member evicted from channel 1, invisible cleared, speaking/sharing cleared, video & whisper revoked.
    let mem_state = sm.get_client(&mem_sess.cid).unwrap();
    assert_eq!(mem_state.channel_id, 0);
    assert_eq!(mem_state.status, "");
    assert!(!mem_state.is_speaking);
    assert!(!mem_state.sharing);
    assert!(
        media_hooks
            .revoked_videos
            .lock()
            .unwrap()
            .contains(&(mem_sess.cid.clone(), SLOT_SCREEN.into()))
    );
    assert!(
        media_hooks
            .revoked_videos
            .lock()
            .unwrap()
            .contains(&(mem_sess.cid.clone(), SLOT_CAM.into()))
    );
    assert!(
        media_hooks
            .whispers_cleared
            .lock()
            .unwrap()
            .contains(&mem_sess.cid)
    );
    // 3. Recording owned by user 3 stopped.
    assert_eq!(
        media_hooks.stopped_recordings.lock().unwrap().as_slice(),
        &[1]
    );
    // 4. Scope 1 chat key rotated (and scope 2 was NOT minted!).
    let (gen_after, _) = chat_keys.current(1).await.unwrap();
    assert!(gen_after > gen_before);
    assert!(chat_keys.current(2).await.is_err());
    // 5. Member unsubscribed from channel 1; owner received new key + sub state + snapshot.
    assert!(sm.subscriptions(&mem_sess.cid).is_empty());
    let f1 = owner_sess.next_frame().await;
    assert_eq!(MessageType(f1.msg_type), MSG_CHANNEL_KEY);
    let f2 = owner_sess.next_frame().await;
    assert_eq!(MessageType(f2.msg_type), MSG_SUBSCRIPTION_STATE);
    let f3 = owner_sess.next_frame().await;
    assert_eq!(MessageType(f3.msg_type), MSG_SNAPSHOT);
    let mf1 = mem_sess.next_frame().await;
    assert_eq!(MessageType(mf1.msg_type), MSG_SUBSCRIPTION_STATE);
    let mf2 = mem_sess.next_frame().await;
    assert_eq!(MessageType(mf2.msg_type), MSG_SNAPSHOT);

    // Without a channel reconciler, any policy channel tree change fails closed!
    let mut tree_changed = after_eval.policy().clone();
    tree_changed.channels.pop();
    let tree_eval = RoleEvaluator::new(tree_changed).unwrap();
    assert!(
        ext.reconcile_role_channels(&server, &after_eval, &tree_eval)
            .await
            .is_err()
    );

    // Own-channel-move decoration & relay_allowed guest check.
    let guest_sess = login_guest(&server, "G", 0, None).await;
    let guest = server.client_by_id(&guest_sess.cid).unwrap();
    assert!(!relay_allowed(&server, &before_eval, &guest));
    assert!(relay_allowed(&server, &before_eval, &owner));
    assert_eq!(
        check_message_role_access(&after_eval, &mem, Some(1), &Capability::VIEW_CHANNEL),
        Err(ERR_CODE_NOT_FOUND)
    );
    assert!(can_remove_issued_ban(&before_eval, 1, 2));
    assert!(!can_remove_issued_ban(&before_eval, 2, 1));
    let _ = (
        SLOT_SCREEN_AUDIO,
        build_role_state,
        build_access_check,
        build_role_channel_state,
        build_role_client_info,
        project_audit_entry::<fn(i64) -> bool>,
    );
}

// =========================================================================
// 5. All 22 QueryBackend Role*Backend Traits + EventBus RoleBackend
// =========================================================================

#[tokio::test]
async fn integration_bridge_covers_all_22_query_backends_and_eventbus() {
    // Policy where @everyone has integration capabilities so default principal
    // (user_id=0) exercises all read/write/moderation/event surfaces end-to-end.
    let policy = RolePolicy {
        revision: 1,
        owner_id: 1,
        everyone_id: 10,
        default_member_role_id: 0,
        roles: vec![Role {
            id: 10,
            name: "@everyone".into(),
            position: 0,
            permissions: vec![
                Capability::VIEW_CHANNEL,
                Capability::CONNECT,
                Capability::SPEAK,
                Capability::MANAGE_SERVER,
                Capability::MANAGE_CHAT_FILTERS,
                Capability::MANAGE_MESSAGES,
                Capability::VIEW_AUDIT_LOG,
                Capability::BAN_MEMBERS,
                Capability::VIEW_REMOTE_ADDRESSES,
                Capability::VIEW_CONNECTION_INFO,
                Capability::MOVE_MEMBERS,
                Capability::DISCONNECT_MEMBERS,
                Capability::MUTE_MEMBERS,
                Capability::DEAFEN_MEMBERS,
                Capability::KICK_MEMBERS,
            ],
            ..Default::default()
        }],
        members: Vec::new(),
        channels: vec![
            ChannelPolicy {
                channel_id: 1,
                parent_id: 0,
                system_kind: String::new(),
                synced: true,
                overrides: Vec::new(),
            },
            ChannelPolicy {
                channel_id: 2,
                parent_id: 0,
                system_kind: String::new(),
                synced: true,
                overrides: Vec::new(),
            },
        ],
    };

    let authority = Arc::new(InMemoryRoleAuthority::new(policy));
    let sm = Arc::new(StateManager::new());
    sm.add_channel(Channel {
        channel_id: 1,
        name: "Lobby".into(),
        ..Default::default()
    });
    sm.add_channel(Channel {
        channel_id: 2,
        name: "Meeting".into(),
        ..Default::default()
    });

    let audit = Arc::new(FakeAuditStore::default());
    let settings = Arc::new(FakeSettingsStore::default());
    let bans = Arc::new(FakeBanStore::default());
    bans.seed(1, 0, "198.51.100.7", 1);
    bans.seed(2, 1, "uid-banned", 1);

    let auth_backend = Arc::new(FakeAuthBackend::default());
    auth_backend.add_user(1, "uid-owner", "Owner");
    auth_backend.add_user(2, "uid-target", "Target");

    let int_auth = Arc::new(FakeIntegrationAuth::default());
    int_auth.scopes.lock().unwrap().insert(
        "uid-bot".into(),
        IntegrationScopeState {
            unique_id: "uid-bot".into(),
            full: true,
            scopes: Vec::new(),
        },
    );

    let complaints = Arc::new(FakeComplaintStore::default());
    complaints.rows.lock().unwrap().push(Complaint {
        id: 1,
        reporter: "uid-owner".into(),
        target: "uid-target".into(),
        reason: "spam".into(),
        created_at: OffsetDateTime::now_utc(),
    });

    let custom_meta = Arc::new(FakeCustomMetadataStore::default());
    let bulk_chat = Arc::new(FakeBulkChatStore::default());
    bulk_chat
        .messages
        .lock()
        .unwrap()
        .insert((1, 101), "uid-target".into());
    bulk_chat
        .messages
        .lock()
        .unwrap()
        .insert((1, 102), "uid-owner".into());

    let devices = Arc::new(FakeDeviceStore::default());
    devices.devices.lock().unwrap().push(Device {
        device_id: "dev-1".into(),
        principal: "".into(), // self principal for IntegrationPrincipal::default()
        user_id: 0,
        kind: "desktop".into(),
        name: "Laptop".into(),
        ed25519_public: "pub-1".into(),
        x25519_public: "xpub-1".into(),
        first_device: true,
        approved_by: String::new(),
        approval_signature: Vec::new(),
        passkey_proof: Vec::new(),
        created_at: OffsetDateTime::now_utc(),
        last_seen_at: OffsetDateTime::now_utc(),
        expiry_warned_at: None,
        revoked_at: None,
        revoked_reason: String::new(),
        key_unproven: false,
        key_claim: Vec::new(),
    });

    let filters = Arc::new(FakeFiltersBackend::default());
    let media_limits = Arc::new(FakeMediaLimitsBackend::default());
    let rules_inspect = Arc::new(FakeRulesInspect {
        text: "Be kind".into(),
        hash: "h1".into(),
        accepted: 7,
    });
    let chat_keys = build_test_chat_keys();
    let bc = Broadcaster::new(Some(Arc::clone(&sm)), Observers::default());

    let ext = Arc::new(
        RolesAdminExtension::new()
            .with_authority(Arc::clone(&authority) as Arc<dyn RolePolicyAuthority>)
            .with_integration_auth(Arc::clone(&int_auth) as Arc<dyn IntegrationAuthenticator>)
            .with_integration_scopes(Arc::clone(&int_auth) as Arc<dyn IntegrationScopeStore>)
            .with_ban_page_store(Arc::clone(&bans) as Arc<dyn BanPageStore>)
            .with_ban_insert_store(Arc::clone(&bans) as Arc<dyn BanInsertStore>)
            .with_complaint_store(Arc::clone(&complaints) as Arc<dyn RoleComplaintStore>)
            .with_custom_metadata_store(Arc::clone(&custom_meta) as Arc<dyn CustomMetadataStore>)
            .with_bulk_chat_store(Arc::clone(&bulk_chat) as Arc<dyn BulkChatDeleteStore>)
            .with_device_store(Arc::clone(&devices) as Arc<dyn IntegrationDeviceStore>)
            .with_filters_backend(Arc::clone(&filters) as Arc<dyn IntegrationFiltersBackend>)
            .with_media_limits_backend(Arc::clone(&media_limits) as Arc<dyn MediaLimitsBackend>)
            .with_rules_inspect_backend(rules_inspect)
            .with_chat_keys(chat_keys),
    );

    let server = TcpServer::new(
        Config::default(),
        Deps {
            auth: Some(auth_backend),
            state: Some(Arc::clone(&sm)),
            broadcast: Some(bc),
            audit: Some(Arc::clone(&audit) as Arc<dyn AuditStore>),
            ban_admin: Some(Arc::clone(&bans) as Arc<dyn BanAdminStore>),
            settings: Some(settings),
            authority: Some(Arc::clone(&authority) as Arc<dyn RoleAuthorityBackend>),
            extension_dispatcher: Some(Arc::clone(&ext) as Arc<dyn ExtensionDispatcher>),
            ..Default::default()
        },
    );
    let target_sess = login_user(&server, "Target", 1).await;
    let target_cid = target_sess.cid.clone();
    let bridge = ext.integration_bridge(Arc::clone(&server));

    // All 22 sub-backends are wired on QueryBackend.
    assert!(bridge.role_management().is_some());
    assert!(bridge.role_inspection().is_some());
    assert!(bridge.role_channels().is_some());
    assert!(bridge.role_voice().is_some());
    assert!(bridge.role_member_move().is_some());
    assert!(bridge.role_member_disconnect().is_some());
    assert!(bridge.role_member_removal().is_some());
    assert!(bridge.role_bans().is_some());
    assert!(bridge.role_devices().is_some());
    assert!(bridge.role_audit().is_some());
    assert!(bridge.role_complaints().is_some());
    assert!(bridge.role_metadata().is_some());
    assert!(bridge.role_rules().is_some());
    assert!(bridge.role_config().is_some());
    assert!(bridge.role_filters().is_some());
    assert!(bridge.role_text().is_some());
    assert!(bridge.role_broadcast().is_some());
    assert!(bridge.role_ingress_shield().is_some());
    assert!(bridge.role_media_limits().is_some());
    assert!(bridge.role_custom_metadata().is_some());
    assert!(bridge.role_bots().is_some());
    assert!(bridge.role_events().is_some());

    // 1. Authenticate + Snapshot
    let principal =
        RoleIntegrationBackend::authenticate_integration(bridge.as_ref(), "bot", "pw", "127.0.0.1")
            .await
            .unwrap();
    let got_snap = Arc::new(Mutex::new(None));
    let got_snap_cb = Arc::clone(&got_snap);
    RoleIntegrationBackend::with_integration_snapshot(
        bridge.as_ref(),
        &principal,
        Box::new(move |snap| {
            Box::pin(async move {
                *got_snap_cb.lock().unwrap() = Some(snap);
                Ok(())
            })
        }),
    )
    .await
    .unwrap();
    assert_eq!(got_snap.lock().unwrap().as_ref().unwrap().total_channels, 2);

    // 2. Bans inspection (paginated)
    let got_bans = Arc::new(Mutex::new(None));
    let got_bans_cb = Arc::clone(&got_bans);
    bridge
        .with_integration_bans(
            &principal,
            BanQuery {
                before_id: 0,
                limit: 1,
            },
            Box::new(move |page| {
                Box::pin(async move {
                    *got_bans_cb.lock().unwrap() = Some(page);
                    Ok(())
                })
            }),
        )
        .await
        .unwrap();
    let ban_page = got_bans.lock().unwrap().take().unwrap();
    assert_eq!(ban_page.bans.len(), 1);
    assert!(ban_page.next_before_id > 0);

    // 3. Complaints list + clear
    let got_complaints = Arc::new(Mutex::new(None));
    let got_complaints_cb = Arc::clone(&got_complaints);
    bridge
        .with_integration_complaints(
            &principal,
            ComplaintQuery {
                after_id: 0,
                limit: 10,
            },
            Box::new(move |page| {
                Box::pin(async move {
                    *got_complaints_cb.lock().unwrap() = Some(page);
                    Ok(())
                })
            }),
        )
        .await
        .unwrap();
    let cpage = got_complaints.lock().unwrap().take().unwrap();
    assert_eq!(cpage.entries.len(), 1);
    assert_eq!(cpage.entries[0].entry.target_nickname, "Target");
    let cleared = bridge
        .clear_integration_complaints(
            &principal,
            ComplaintClear {
                target_unique_id: "uid-target".into(),
                from_unique_id: String::new(),
            },
        )
        .await
        .unwrap();
    assert_eq!(cleared.deleted, 1);

    // 4. Custom metadata set, list, delete
    let cm_set = bridge
        .change_integration_custom_metadata(
            &principal,
            CustomMetadataChange {
                unique_id: "uid-target".into(),
                key: "tier".into(),
                value: Some("vip".into()),
                delete: false,
            },
        )
        .await
        .unwrap();
    assert!(!cm_set.deleted);
    let got_cm = Arc::new(Mutex::new(None));
    let got_cm_cb = Arc::clone(&got_cm);
    bridge
        .with_integration_custom_metadata(
            &principal,
            CustomMetadataQuery {
                unique_id: "uid-target".into(),
                after_key: String::new(),
                limit: 10,
            },
            Box::new(move |page| {
                Box::pin(async move {
                    *got_cm_cb.lock().unwrap() = Some(page);
                    Ok(())
                })
            }),
        )
        .await
        .unwrap();
    assert_eq!(got_cm.lock().unwrap().as_ref().unwrap().entries.len(), 1);

    // 5. Devices list + revoke (self-principal)
    let got_devs = Arc::new(Mutex::new(None));
    let got_devs_cb = Arc::clone(&got_devs);
    bridge
        .with_integration_devices(
            &principal,
            IntegrationDeviceRequest {
                action: "revoke".into(),
                unique_id: String::new(), // invalid: empty unique_id
                device_id: "dev-1".into(),
                keep: String::new(),
            },
            Box::new(move |res| {
                Box::pin(async move {
                    *got_devs_cb.lock().unwrap() = Some(res);
                    Ok(())
                })
            }),
        )
        .await
        .unwrap_err();

    // 6. Server config, filters, text, broadcast, rules, shield, media limits, metadata
    let saved_cfg = bridge
        .set_integration_server_config(
            &principal,
            ServerConfig {
                max_clients: 128,
                client_timeout_seconds: 30,
                opus_bitrate: 64_000,
                opus_fec: true,
                opus_dtx: false,
                opus_stereo: false,
                media_limits_management: false,
            },
        )
        .await
        .unwrap();
    assert_eq!(saved_cfg.max_clients, 128);

    let saved_filters = bridge
        .set_integration_chat_filters(
            &principal,
            ChatFilterSet {
                word_filter: Some("badword".into()),
                link_blacklist: None,
                link_whitelist: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(saved_filters.word_filter, "badword");

    let text_res = bridge
        .set_integration_server_text(
            &principal,
            ServerTextSet {
                key: "announcement".into(),
                value: Some("Hello world".into()),
            },
        )
        .await
        .unwrap();
    assert_eq!(text_res.key, "announcement");
    assert_eq!(text_res.content_hash.len(), 64);

    let bc_res = bridge
        .broadcast_integration_alert(
            &principal,
            ServerBroadcast {
                text: "Maintenance in 5m".into(),
            },
        )
        .await
        .unwrap();
    assert_eq!(bc_res.content_hash.len(), 64);

    let got_rules = Arc::new(Mutex::new(None));
    let got_rules_cb = Arc::clone(&got_rules);
    bridge
        .with_integration_rules(
            &principal,
            Box::new(move |r| {
                Box::pin(async move {
                    *got_rules_cb.lock().unwrap() = Some(r);
                    Ok(())
                })
            }),
        )
        .await
        .unwrap();
    assert_eq!(
        got_rules.lock().unwrap().as_ref().unwrap().accepted_clients,
        7
    );

    let sh = bridge
        .set_integration_ingress_shield(
            &principal,
            IngressShieldSet {
                override_mode: "on".into(),
            },
        )
        .await
        .unwrap();
    assert!(sh.active);
    assert_eq!(
        bridge
            .integration_ingress_shield(&principal)
            .await
            .unwrap()
            .override_mode,
        "on"
    );

    let saved_ml = bridge
        .set_integration_media_limits(
            &principal,
            MediaLimits {
                video_max_bitrate: 3_000_000,
                video_max_width: 1920,
                video_max_height: 1080,
            },
        )
        .await
        .unwrap();
    assert_eq!(saved_ml.revision, 2);

    // 7. Bot bulk delete + scopes get
    let bulk_res = bridge
        .bulk_delete_integration_messages(
            &principal,
            MessageBulkDelete {
                channel_id: 1,
                message_ids: vec![101, 102, 999],
            },
        )
        .await
        .unwrap();
    assert_eq!(bulk_res.deleted, vec![101, 102]);
    assert_eq!(bulk_res.not_found, vec![999]);

    let scopes = bridge
        .get_integration_scopes(
            &principal,
            IntegrationScopesQuery {
                unique_id: "uid-bot".into(),
            },
        )
        .await
        .unwrap();
    assert!(scopes.full);

    // 8. Audit & ServerInfo & ClientInfo
    let got_audit = Arc::new(Mutex::new(None));
    let got_audit_cb = Arc::clone(&got_audit);
    bridge
        .with_integration_audit(
            &principal,
            AuditLog {
                before_id: 0,
                limit: 50,
            },
            Box::new(move |resp| {
                Box::pin(async move {
                    *got_audit_cb.lock().unwrap() = Some(resp);
                    Ok(())
                })
            }),
        )
        .await
        .unwrap();
    assert!(
        !got_audit
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .entries
            .is_empty()
    );

    let got_sinfo = Arc::new(Mutex::new(None));
    let got_sinfo_cb = Arc::clone(&got_sinfo);
    bridge
        .with_integration_server_info(
            &principal,
            Box::new(move |info| {
                Box::pin(async move {
                    *got_sinfo_cb.lock().unwrap() = Some(info);
                    Ok(())
                })
            }),
        )
        .await
        .unwrap();
    assert_eq!(
        got_sinfo.lock().unwrap().as_ref().unwrap().channels_online,
        2
    );

    let got_cinfo = Arc::new(Mutex::new(None));
    let got_cinfo_cb = Arc::clone(&got_cinfo);
    bridge
        .with_integration_client_info(
            &principal,
            &target_cid,
            Box::new(move |info| {
                Box::pin(async move {
                    *got_cinfo_cb.lock().unwrap() = Some(info);
                    Ok(())
                })
            }),
        )
        .await
        .unwrap();
    assert_eq!(
        got_cinfo.lock().unwrap().as_ref().unwrap().unique_id,
        "uid-target"
    );

    // 9. Integration events (structural -> snapshot, device_changed -> device, unknown -> dropped)
    let eval = authority.evaluator().unwrap();
    let ev_join = BusEvent {
        seq: 1,
        event_type: EVENT_USER_JOINED.into(),
        data: br#"{}"#.to_vec(),
        time: std::time::SystemTime::now(),
    };
    let proj_join = project_integration_event(&server, &eval, 1, "uid-owner", &ev_join).unwrap();
    assert!(proj_join.snapshot.is_some());

    let ev_dev = BusEvent {
        seq: 2,
        event_type: DEVICE_CHANGED_TYPE.into(),
        data: br#"{"action":"revoked","unique_id":"uid-target","reason":"integration","device":{"device_id":"d1","kind":"desktop","name":"PC"}}"#.to_vec(),
        time: std::time::SystemTime::now(),
    };
    let proj_dev = project_integration_event(&server, &eval, 1, "uid-owner", &ev_dev).unwrap();
    assert_eq!(proj_dev.device.unwrap().device_id, "d1");

    let ev_chat = BusEvent {
        seq: 3,
        event_type: "chat".into(),
        data: br#"{"body":"private"}"#.to_vec(),
        time: std::time::SystemTime::now(),
    };
    let proj_chat = project_integration_event(&server, &eval, 1, "uid-owner", &ev_chat).unwrap();
    assert!(
        proj_chat.snapshot.is_none() && proj_chat.speaking.is_none() && proj_chat.device.is_none()
    );

    // EventBusRoleBackend works identically.
    assert!(EventBusRoleBackend::role_integrations_enabled(
        bridge.as_ref()
    ));
    let got_eb_snap = Arc::new(AtomicBool::new(false));
    let got_eb_cb = Arc::clone(&got_eb_snap);
    EventBusRoleBackend::with_integration_snapshot(
        bridge.as_ref(),
        &principal,
        Box::new(move |snap| {
            let total = snap.total_channels;
            Box::pin(async move {
                assert_eq!(total, 2);
                got_eb_cb.store(true, Ordering::SeqCst);
                Ok(())
            })
        }),
    )
    .await
    .unwrap();
    assert!(got_eb_snap.load(Ordering::SeqCst));

    // 10. Moderation direct core parity (owner id=1 acting on target id=2):
    // voice mute, move, disconnect, ban (saved AND unconfirmed!).
    let vs = ext
        .set_role_member_voice(
            &server,
            &eval,
            1,
            "uid-owner",
            &MemberVoiceSet {
                client_id: target_cid.clone(),
                channel_id: 1,
                muted: Some(true),
                deafened: None,
            },
        )
        .await
        .unwrap();
    assert!(vs.muted);

    // Integration snapshot suppresses is_speaking when server_muted!
    sm.set_speaking(&target_cid, true);
    let snap = integration_snapshot(&server, &eval, 1, "uid-owner").unwrap();
    let lobby = snap
        .root_channels
        .iter()
        .find(|n| n.channel.channel_id == 1)
        .unwrap();
    assert!(!lobby.clients[0].is_speaking);

    ext.move_role_member(
        &server,
        &eval,
        1,
        "uid-owner",
        "",
        &MoveClient {
            client_id: target_cid.clone(),
            channel_id: 2,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(sm.get_client(&target_cid).unwrap().channel_id, 2);
    assert_eq!(
        server.own_moves.last_move(&target_cid).unwrap().channel_id,
        2
    );

    let disc = ext
        .disconnect_role_member(&server, &eval, 1, "uid-owner", "", &target_cid, 2, "bye")
        .await
        .unwrap();
    assert_eq!(disc.channel_id, 2);
    assert_eq!(sm.get_client(&target_cid).unwrap().channel_id, 0);

    // Ban with DB insert failure still revokes session and reports saved=false (BAN_UNCONFIRMED).
    bans.fail_insert.store(true, Ordering::SeqCst);
    let (ban_out, ban_err) = ext
        .ban_role_member(&server, &eval, 1, "uid-owner", "", &target_cid, "abuse", 60)
        .await;
    assert!(ban_err.is_err());
    assert!(!ban_out.saved);
    assert_eq!(ban_out.unique_id, "uid-target");
    assert!(server.client_by_id(&target_cid).is_none());

    // Revoked integration principal fails closed with IntegrationDenied.
    int_auth.denied.store(true, Ordering::SeqCst);
    assert_eq!(
        bridge
            .with_integration_server_config(&principal, Box::new(|_| Box::pin(async { Ok(()) })),)
            .await,
        Err(QueryBackendError::IntegrationDenied)
    );
    let _ = (
        BAN_SAVED,
        BAN_UNCONFIRMED,
        MemberBan::default(),
        MemberDisconnect::default(),
        MemberKick::default(),
        IntegrationScopesSet::default(),
    );
}

#[tokio::test]
async fn composite_extension_dispatcher_composes_chat_and_roles_cleanly() {
    let authority = Arc::new(InMemoryRoleAuthority::new(make_standard_policy()));
    let sm = Arc::new(StateManager::new());
    let chat_ext = Arc::new(ChatContentExtension::new());
    let roles_ext = Arc::new(
        RolesAdminExtension::new()
            .with_authority(Arc::clone(&authority) as Arc<dyn RolePolicyAuthority>),
    );
    let composite = Arc::new(CompositeExtensionDispatcher::new(vec![chat_ext, roles_ext]));
    let server = TcpServer::new(
        Config::default(),
        Deps {
            auth: Some(default_auth_backend()),
            state: Some(sm),
            authority: Some(Arc::clone(&authority) as Arc<dyn RoleAuthorityBackend>),
            extension_dispatcher: Some(composite),
            ..Default::default()
        },
    );
    let mut owner = login_user(&server, "Owner", 0).await;
    let q = encode(MSG_ROLE_QUERY, &RoleQuery { channel_id: 0 }).unwrap();
    owner.send(&q).await;
    let f = owner.next_frame().await;
    assert_eq!(MessageType(f.msg_type), MSG_ROLE_STATE);
    let st: RoleState = decode(Some(&f)).unwrap();
    assert_eq!(st.actor_id, 1);
    let _ = HashSet::<i64>::new();
}

#[tokio::test]
async fn role_channel_edit_move_delete_and_move_destinations_with_can_sync() {
    let authority = Arc::new(InMemoryRoleAuthority::new(make_standard_policy()));
    let sm = Arc::new(StateManager::new());
    for (id, parent, name) in [(1, 0, "General"), (2, 0, "Secret"), (3, 2, "Child")] {
        sm.add_channel(Channel {
            channel_id: id,
            parent_id: parent,
            name: name.into(),
            ..Default::default()
        });
    }
    let writer = Arc::new(FakeChannelWriter {
        authority: Arc::clone(&authority),
        state: Arc::clone(&sm),
        next_id: AtomicI64::new(0),
    });
    let ext = Arc::new(
        RolesAdminExtension::new()
            .with_authority(Arc::clone(&authority) as Arc<dyn RolePolicyAuthority>)
            .with_channel_writer(writer),
    );
    let server = TcpServer::new(
        Config::default(),
        Deps {
            auth: Some(default_auth_backend()),
            state: Some(Arc::clone(&sm)),
            authority: Some(Arc::clone(&authority) as Arc<dyn RoleAuthorityBackend>),
            extension_dispatcher: Some(ext),
            ..Default::default()
        },
    );
    let mut owner = login_user(&server, "Owner", 1).await;

    // Query DELETE on channel 2 reports affected_channels == 2 (channel 2 + descendant 3).
    owner
        .send(
            &encode(
                MSG_ROLE_CHANNEL_QUERY,
                &RoleChannelQuery {
                    kind: ChannelChangeKind::DELETE,
                    channel_id: 2,
                },
            )
            .unwrap(),
        )
        .await;
    let f = owner.next_frame().await;
    let del_st: RoleChannelState = decode(Some(&f)).unwrap();
    assert_eq!(del_st.affected_channels, 2);

    // Query MOVE on channel 3 returns sorted destinations including root (0) and channel 1.
    owner
        .send(
            &encode(
                MSG_ROLE_CHANNEL_QUERY,
                &RoleChannelQuery {
                    kind: ChannelChangeKind::MOVE,
                    channel_id: 3,
                },
            )
            .unwrap(),
        )
        .await;
    let f = owner.next_frame().await;
    let mv_st: RoleChannelState = decode(Some(&f)).unwrap();
    let dest_ids: Vec<i64> = mv_st.destinations.iter().map(|d| d.id).collect();
    assert!(dest_ids.windows(2).all(|w| w[0] < w[1]));
    assert!(dest_ids.contains(&0));
    assert!(dest_ids.contains(&1));
    assert!(
        mv_st
            .destinations
            .iter()
            .find(|d| d.id == 1)
            .unwrap()
            .can_sync
    );

    // Edit channel 1 name & topic.
    owner
        .send(
            &encode(
                MSG_ROLE_CHANNEL_CHANGE,
                &RoleChannelChange {
                    kind: ChannelChangeKind::EDIT,
                    expected_revision: 1,
                    channel_id: 1,
                    settings: Some(RoleChannelSettings {
                        name: "Main Hall".into(),
                        topic: "Welcome".into(),
                        opus_bitrate: 64_000,
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            )
            .unwrap(),
        )
        .await;
    let f = owner.next_frame().await;
    let ed_res: RoleChannelResult = decode(Some(&f)).unwrap();
    assert_eq!(ed_res.revision, 2);
    assert_eq!(sm.get_channel(1).unwrap().name, "Main Hall");

    // Move channel 3 under channel 1 with sync_to_parent=true.
    owner
        .send(
            &encode(
                MSG_ROLE_CHANNEL_CHANGE,
                &RoleChannelChange {
                    kind: ChannelChangeKind::MOVE,
                    expected_revision: 2,
                    channel_id: 3,
                    parent_id: 1,
                    sync_to_parent: true,
                    ..Default::default()
                },
            )
            .unwrap(),
        )
        .await;
    let f = owner.next_frame().await;
    let mv_res: RoleChannelResult = decode(Some(&f)).unwrap();
    assert_eq!(mv_res.revision, 3);

    // Delete channel 3.
    owner
        .send(
            &encode(
                MSG_ROLE_CHANNEL_CHANGE,
                &RoleChannelChange {
                    kind: ChannelChangeKind::DELETE,
                    expected_revision: 3,
                    channel_id: 3,
                    ..Default::default()
                },
            )
            .unwrap(),
        )
        .await;
    let f = owner.next_frame().await;
    let del_res: RoleChannelResult = decode(Some(&f)).unwrap();
    assert_eq!(del_res.revision, 4);
    assert!(sm.get_channel(3).is_none());
}

#[tokio::test]
async fn guard_role_media_enforces_whisper_screen_audio_and_hidden_presence() {
    let authority = Arc::new(InMemoryRoleAuthority::new(make_standard_policy()));
    let sm = Arc::new(StateManager::new());
    sm.add_channel(Channel {
        channel_id: 1,
        name: "Ch1".into(),
        ..Default::default()
    });
    sm.add_channel(Channel {
        channel_id: 2,
        name: "Ch2".into(),
        ..Default::default()
    });
    let ext = Arc::new(
        RolesAdminExtension::new()
            .with_authority(Arc::clone(&authority) as Arc<dyn RolePolicyAuthority>),
    );
    let server = TcpServer::new(
        Config::default(),
        Deps {
            auth: Some(default_auth_backend()),
            state: Some(Arc::clone(&sm)),
            authority: Some(Arc::clone(&authority) as Arc<dyn RoleAuthorityBackend>),
            extension_dispatcher: Some(Arc::clone(&ext) as Arc<dyn ExtensionDispatcher>),
            ..Default::default()
        },
    );
    let owner = login_user(&server, "Owner", 2).await;
    let member = login_user(&server, "Member", 1).await;

    // Member has SHARE_SCREEN + SPEAK on ch1 -> SLOT_SCREEN_AUDIO allowed to same-channel peer.
    let mod_c = login_user(&server, "Mod", 1).await;
    let sa = MediaDelivery {
        sender_id: member.cid.clone(),
        recipient_id: mod_c.cid.clone(),
        channel_id: 1,
        recipient_channel_id: 1,
        slot: SLOT_SCREEN_AUDIO.into(),
        ..Default::default()
    };
    let mut sent = false;
    ext.guard_role_media(&server, &sa, || {
        sent = true;
        Ok(())
    })
    .unwrap();
    assert!(sent);

    // Member lacks SHARE_CAMERA -> SLOT_CAM blocked.
    let cam = MediaDelivery {
        sender_id: member.cid.clone(),
        recipient_id: mod_c.cid.clone(),
        channel_id: 1,
        recipient_channel_id: 1,
        slot: SLOT_CAM.into(),
        ..Default::default()
    };
    let mut cam_sent = false;
    ext.guard_role_media(&server, &cam, || {
        cam_sent = true;
        Ok(())
    })
    .unwrap();
    assert!(!cam_sent);

    // Whisper from owner (ch2) to member (ch1): member cannot VIEW_CHANNEL(2) -> blocked!
    let whisper_hidden = MediaDelivery {
        sender_id: owner.cid.clone(),
        recipient_id: member.cid.clone(),
        channel_id: 2,
        recipient_channel_id: 1,
        slot: SLOT_MIC.into(),
        whisper: true,
        ..Default::default()
    };
    let mut wh_sent = false;
    ext.guard_role_media(&server, &whisper_hidden, || {
        wh_sent = true;
        Ok(())
    })
    .unwrap();
    assert!(!wh_sent);

    // Invisible sender cannot transmit media to a viewer lacking VIEW_CONNECTION_INFO.
    sm.set_status(&member.cid, "invisible", "");
    let mut inv_sent = false;
    ext.guard_role_media(&server, &sa, || {
        inv_sent = true;
        Ok(())
    })
    .unwrap();
    assert!(!inv_sent);
}

#[tokio::test]
async fn integration_bans_mask_ip_and_bulk_delete_aborts_on_unowned_messages() {
    let policy = RolePolicy {
        revision: 1,
        owner_id: 1,
        everyone_id: 10,
        default_member_role_id: 0,
        roles: vec![Role {
            id: 10,
            name: "@everyone".into(),
            position: 0,
            // Note: NO VIEW_REMOTE_ADDRESSES and NO MANAGE_MESSAGES!
            permissions: vec![Capability::VIEW_CHANNEL, Capability::BAN_MEMBERS],
            ..Default::default()
        }],
        members: Vec::new(),
        channels: vec![ChannelPolicy {
            channel_id: 1,
            parent_id: 0,
            system_kind: String::new(),
            synced: true,
            overrides: Vec::new(),
        }],
    };
    let authority = Arc::new(InMemoryRoleAuthority::new(policy));
    let sm = Arc::new(StateManager::new());
    sm.add_channel(Channel {
        channel_id: 1,
        name: "General".into(),
        ..Default::default()
    });
    let bans = Arc::new(FakeBanStore::default());
    bans.seed(1, 0, "198.51.100.7", 1); // IP ban -> must be masked as "hidden"
    bans.seed(2, 1, "uid-user", 1); // UniqueID ban -> stays visible
    let bulk_chat = Arc::new(FakeBulkChatStore::default());
    bulk_chat
        .messages
        .lock()
        .unwrap()
        .insert((1, 50), "uid-other".into());
    let int_auth = Arc::new(FakeIntegrationAuth::default());

    let ext = Arc::new(
        RolesAdminExtension::new()
            .with_authority(Arc::clone(&authority) as Arc<dyn RolePolicyAuthority>)
            .with_integration_auth(Arc::clone(&int_auth) as Arc<dyn IntegrationAuthenticator>)
            .with_ban_page_store(Arc::clone(&bans) as Arc<dyn BanPageStore>)
            .with_bulk_chat_store(Arc::clone(&bulk_chat) as Arc<dyn BulkChatDeleteStore>),
    );
    let server = TcpServer::new(
        Config::default(),
        Deps {
            state: Some(sm),
            authority: Some(Arc::clone(&authority) as Arc<dyn RoleAuthorityBackend>),
            extension_dispatcher: Some(Arc::clone(&ext) as Arc<dyn ExtensionDispatcher>),
            ..Default::default()
        },
    );
    let bridge = ext.integration_bridge(Arc::clone(&server));
    let principal = IntegrationPrincipal::default();

    // IP ban value is masked as "hidden" without VIEW_REMOTE_ADDRESSES.
    let got_bans = Arc::new(Mutex::new(None));
    let got_bans_cb = Arc::clone(&got_bans);
    bridge
        .with_integration_bans(
            &principal,
            BanQuery {
                before_id: 0,
                limit: 10,
            },
            Box::new(move |page| {
                Box::pin(async move {
                    *got_bans_cb.lock().unwrap() = Some(page);
                    Ok(())
                })
            }),
        )
        .await
        .unwrap();
    let page = got_bans.lock().unwrap().take().unwrap();
    let ip_ban = page.bans.iter().find(|b| b.ban_type == 0).unwrap();
    let uid_ban = page.bans.iter().find(|b| b.ban_type == 1).unwrap();
    assert_eq!(ip_ban.value, "hidden");
    assert_eq!(uid_ban.value, "uid-user");

    // Bulk deleting another author's message without MANAGE_MESSAGES fails closed
    // and leaves the message untouched!
    assert_eq!(
        bridge
            .bulk_delete_integration_messages(
                &principal,
                MessageBulkDelete {
                    channel_id: 1,
                    message_ids: vec![50],
                },
            )
            .await,
        Err(QueryBackendError::RoleForbidden)
    );
    assert!(bulk_chat.messages.lock().unwrap().contains_key(&(1, 50)));
}

// =========================================================================
// Pre-Merge Review Regression Tests (Lock Order, Authority Atomicity,
// Media Fencing, Dispatch Routing, Recording Fallback, Hidden Broadcasts)
// =========================================================================

struct FakePolicyBackend {
    policy: Mutex<RolePolicy>,
}

impl FakePolicyBackend {
    fn new(policy: RolePolicy) -> Self {
        Self {
            policy: Mutex::new(policy),
        }
    }
}

impl PolicyBackend for FakePolicyBackend {
    fn role_policy(&self, _ctx: &dyn AuthContext) -> Result<RolePolicy, AuthzError> {
        Ok(self.policy.lock().unwrap().clone())
    }

    fn change_role_policy(
        &self,
        _ctx: &dyn AuthContext,
        actor_id: i64,
        change: &RoleChange,
    ) -> Result<RolePolicy, AuthzError> {
        let mut policy = self.policy.lock().unwrap();
        let mut ch = change.clone();
        if ch.kind == RoleChangeKind::ROLE_CREATE && ch.role.id == 0 {
            ch.role.id = policy.roles.iter().map(|r| r.id).max().unwrap_or(0) + 1;
        }
        let next = apply_role_change(&policy, actor_id, ch)?;
        *policy = next.clone();
        Ok(next)
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn full_authority_handle_excludes_try_with_policy_and_avoids_metadata_deadlock() {
    let policy = make_standard_policy();
    let backend = Arc::new(FakePolicyBackend::new(policy));
    let backend_clone = Arc::clone(&backend);

    struct BackendProxy(Arc<FakePolicyBackend>);
    impl PolicyBackend for BackendProxy {
        fn role_policy(&self, ctx: &dyn AuthContext) -> Result<RolePolicy, AuthzError> {
            self.0.role_policy(ctx)
        }
        fn change_role_policy(
            &self,
            ctx: &dyn AuthContext,
            actor_id: i64,
            change: &RoleChange,
        ) -> Result<RolePolicy, AuthzError> {
            self.0.change_role_policy(ctx, actor_id, change)
        }
    }

    let reconcile_entered = Arc::new(tokio::sync::Notify::new());
    let reconcile_release = Arc::new(tokio::sync::Notify::new());
    let entered_cb = Arc::clone(&reconcile_entered);
    let release_cb = Arc::clone(&reconcile_release);
    type ServerExtPair = (Arc<TcpServer>, Arc<RolesAdminExtension>);
    let server_slot: Arc<Mutex<Option<ServerExtPair>>> = Arc::new(Mutex::new(None));
    let server_slot_cb = Arc::clone(&server_slot);
    let rt = tokio::runtime::Handle::current();

    let raw_auth = Arc::new(
        Authority::new(
            &Background,
            BackendProxy(backend_clone),
            move |_, _, after| {
                entered_cb.notify_one();
                rt.block_on(async {
                    release_cb.notified().await;
                    // Reconcile acquires role_metadata_mu while holding exclusive policy gate.
                    let pair = server_slot_cb.lock().unwrap().clone();
                    if let Some((srv, ext)) = pair {
                        let _ = ext.reconcile_role_media(&srv, after).await;
                    }
                });
                Ok(())
            },
        )
        .unwrap(),
    );
    let full_auth = Arc::new(FullAuthorityHandle::new(raw_auth));

    let sm = Arc::new(StateManager::new());
    sm.add_channel(Channel {
        channel_id: 1,
        name: "General".into(),
        ..Default::default()
    });
    let int_auth = Arc::new(FakeIntegrationAuth::default());
    let ext = Arc::new(
        RolesAdminExtension::new()
            .with_authority(Arc::clone(&full_auth) as Arc<dyn RolePolicyAuthority>)
            .with_integration_auth(Arc::clone(&int_auth) as Arc<dyn IntegrationAuthenticator>),
    );
    let server = TcpServer::new(
        Config::default(),
        Deps {
            auth: Some(default_auth_backend()),
            state: Some(Arc::clone(&sm)),
            authority: Some(Arc::clone(&full_auth) as Arc<dyn RoleAuthorityBackend>),
            extension_dispatcher: Some(Arc::clone(&ext) as Arc<dyn ExtensionDispatcher>),
            ..Default::default()
        },
    );
    *server_slot.lock().unwrap() = Some((Arc::clone(&server), Arc::clone(&ext)));
    let bridge = ext.integration_bridge(Arc::clone(&server));

    // 1) While acquire_exclusive_policy is held, try_with_policy returns Busy
    //    and acquire_shared_policy waits until the exclusive guard is dropped.
    let (_eval, excl) = full_auth.acquire_exclusive_policy().await.unwrap();
    assert_eq!(
        full_auth.try_with_policy(Box::new(|_| Ok(()))),
        Err(AuthzError::Busy)
    );
    let auth_for_shared = Arc::clone(&full_auth);
    let shared_task = tokio::spawn(async move {
        let guard = auth_for_shared.acquire_shared_policy().await.unwrap();
        guard.policy().revision
    });
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(!shared_task.is_finished());
    drop(excl);
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), shared_task)
            .await
            .unwrap()
            .unwrap(),
        1
    );

    // 2) Concurrent exclusive mutation (reconcile locking role_metadata_mu) +
    //    concurrent integration snapshot (PolicyGate -> role_metadata_mu) never deadlocks!
    let auth_mut = Arc::clone(&full_auth);
    let mut_task = tokio::spawn(async move {
        auth_mut
            .change_role_policy_validated(
                1,
                RoleChange {
                    kind: RoleChangeKind::ROLE_CREATE,
                    expected_revision: 1,
                    role: Role {
                        name: "Helper".into(),
                        ..Default::default()
                    },
                    ..Default::default()
                },
                None,
            )
            .await
            .unwrap()
    });
    reconcile_entered.notified().await;
    // During exclusive mutation, try_with_policy must return Busy!
    assert_eq!(
        full_auth.try_with_policy(Box::new(|_| Ok(()))),
        Err(AuthzError::Busy)
    );
    // The voice packet gate must not wait for the mutation either.
    let packet_gate = Arc::clone(&full_auth);
    let decision = tokio::time::timeout(
        Duration::from_secs(2),
        tokio::task::spawn_blocking(move || {
            packet_gate.try_evaluator().map(|e| e.policy().revision)
        }),
    )
    .await
    .expect("the packet gate must not block")
    .unwrap();
    assert_eq!(decision, Err(AuthzError::Busy));
    let bridge_clone = Arc::clone(&bridge);
    let snap_task = tokio::spawn(async move {
        let principal = IntegrationPrincipal::default();
        RoleIntegrationBackend::with_integration_snapshot(
            bridge_clone.as_ref(),
            &principal,
            Box::new(|_| Box::pin(async { Ok(()) })),
        )
        .await
    });
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(!snap_task.is_finished());
    reconcile_release.notify_one();

    let updated = tokio::time::timeout(Duration::from_secs(5), mut_task)
        .await
        .expect("no deadlock on mutation")
        .unwrap();
    assert_eq!(updated.revision, 2);
    tokio::time::timeout(Duration::from_secs(5), snap_task)
        .await
        .expect("no deadlock on integration snapshot")
        .unwrap()
        .unwrap();

    // 3) Cancelled lifecycle commit leaves FullAuthorityHandle fail-closed until reload().
    let commit_started = Arc::new(tokio::sync::Notify::new());
    let commit_started_cb = Arc::clone(&commit_started);
    let auth_cancel = Arc::clone(&full_auth);
    let cancel_task = tokio::spawn(async move {
        let _ = auth_cancel
            .change_lifecycle_policy_validated(
                2,
                None,
                Box::new(move || {
                    Box::pin(async move {
                        commit_started_cb.notify_one();
                        tokio::time::sleep(Duration::from_secs(60)).await;
                        Err(CommitError::from(AuthzError::Canceled))
                    })
                }),
            )
            .await;
    });
    commit_started.notified().await;
    cancel_task.abort();
    let _ = cancel_task.await;
    assert!(matches!(
        full_auth.try_with_policy(Box::new(|_| Ok(()))),
        Err(AuthzError::Unavailable(_))
    ));
    assert!(matches!(
        full_auth.acquire_shared_policy().await,
        Err(AuthzError::Unavailable(_))
    ));
    // Releasing reconcile allows reload() to reopen cleanly.
    reconcile_release.notify_one();
    full_auth.reload().await.unwrap();
    assert!(full_auth.try_with_policy(Box::new(|_| Ok(()))).is_ok());
}

#[tokio::test]
async fn in_memory_authority_reload_retries_reconcile_and_stays_closed_until_success() {
    let authority = Arc::new(InMemoryRoleAuthority::new(make_standard_policy()));
    let fail_reconcile = Arc::new(AtomicBool::new(true));
    let calls = Arc::new(AtomicUsize::new(0));
    let fail_cb = Arc::clone(&fail_reconcile);
    let calls_cb = Arc::clone(&calls);

    authority
        .set_reconcile(Some(Arc::new(move |before, after| {
            calls_cb.fetch_add(1, Ordering::SeqCst);
            assert_eq!(before.policy().revision, 1);
            assert_eq!(after.policy().revision, 2);
            if fail_cb.load(Ordering::SeqCst) {
                return Err(AuthzError::Unavailable(Some("still failing".into())));
            }
            Ok(())
        })))
        .await;

    let err = authority
        .change_role_policy_validated(
            1,
            RoleChange {
                kind: RoleChangeKind::ROLE_CREATE,
                expected_revision: 1,
                role: Role {
                    name: "PendingRole".into(),
                    ..Default::default()
                },
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap_err();
    assert!(matches!(err, AuthzError::EnforcementPending { .. }));
    assert!(matches!(
        authority.evaluator(),
        Err(AuthzError::Unavailable(_))
    ));
    assert!(matches!(
        authority.try_with_policy(Box::new(|_| Ok(()))),
        Err(AuthzError::Unavailable(_))
    ));

    // Reload while reconcile still fails -> must stay CLOSED and NOT reopen!
    assert!(authority.reload().await.is_err());
    assert!(matches!(
        authority.evaluator(),
        Err(AuthzError::Unavailable(_))
    ));
    assert_eq!(calls.load(Ordering::SeqCst), 2);

    // Once reconcile succeeds, reload() publishes rev 2 and reopens!
    fail_reconcile.store(false, Ordering::SeqCst);
    authority.reload().await.unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 3);
    assert_eq!(authority.evaluator().unwrap().policy().revision, 2);
}

#[tokio::test]
async fn guard_role_media_fences_lock_role_action_and_rejects_session_revoked() {
    let authority = Arc::new(InMemoryRoleAuthority::new(make_standard_policy()));
    let sm = Arc::new(StateManager::new());
    sm.add_channel(Channel {
        channel_id: 1,
        name: "General".into(),
        ..Default::default()
    });
    let ext = Arc::new(
        RolesAdminExtension::new()
            .with_authority(Arc::clone(&authority) as Arc<dyn RolePolicyAuthority>),
    );
    let server = TcpServer::new(
        Config::default(),
        Deps {
            auth: Some(default_auth_backend()),
            state: Some(Arc::clone(&sm)),
            authority: Some(Arc::clone(&authority) as Arc<dyn RoleAuthorityBackend>),
            extension_dispatcher: Some(Arc::clone(&ext) as Arc<dyn ExtensionDispatcher>),
            ..Default::default()
        },
    );
    let sender = login_user(&server, "Owner", 1).await;
    let receiver = login_user(&server, "Member", 1).await;
    let sender_client = server.client_by_id(&sender.cid).unwrap();
    let receiver_client = server.client_by_id(&receiver.cid).unwrap();
    let delivery = MediaDelivery {
        sender_id: sender.cid.clone(),
        recipient_id: receiver.cid.clone(),
        channel_id: 1,
        recipient_channel_id: 1,
        slot: SLOT_MIC.into(),
        ..Default::default()
    };

    // Baseline: allowed when no role action lock is held.
    let mut delivered = false;
    ext.guard_role_media(&server, &delivery, || {
        delivered = true;
        Ok(())
    })
    .unwrap();
    assert!(delivered);

    // A file, avatar or key request in progress must not drop voice.
    let request = sender_client.lock_role_request().await;
    let mut during_request = false;
    ext.guard_role_media(&server, &delivery, || {
        during_request = true;
        Ok(())
    })
    .unwrap();
    assert!(during_request);
    drop(request);

    // Holding Client::lock_role_action() on sender fences media delivery!
    let action_guard = sender_client.lock_role_action().await;
    let mut fenced_sender = false;
    ext.guard_role_media(&server, &delivery, || {
        fenced_sender = true;
        Ok(())
    })
    .unwrap();
    assert!(!fenced_sender);
    drop(action_guard);

    // Holding Client::lock_role_action() on receiver also fences media delivery!
    let action_guard = receiver_client.lock_role_action().await;
    let mut fenced_receiver = false;
    ext.guard_role_media(&server, &delivery, || {
        fenced_receiver = true;
        Ok(())
    })
    .unwrap();
    assert!(!fenced_receiver);
    drop(action_guard);

    // Revoking receiver session rejects media delivery even before state removal!
    receiver_client.revoke_session();
    let mut revoked_rx = false;
    ext.guard_role_media(&server, &delivery, || {
        revoked_rx = true;
        Ok(())
    })
    .unwrap();
    assert!(!revoked_rx);

    // Revoking sender session rejects tap delivery too!
    ext.recordings.set_owner(1, 1);
    let tap = MediaDelivery {
        sender_id: sender.cid.clone(),
        channel_id: 1,
        slot: SLOT_MIC.into(),
        tap: true,
        ..Default::default()
    };
    sender_client.revoke_session();
    let mut revoked_tx = false;
    ext.guard_role_media(&server, &tap, || {
        revoked_tx = true;
        Ok(())
    })
    .unwrap();
    assert!(!revoked_tx);
}

#[tokio::test]
async fn tcp_server_dispatch_routes_client_info_query_and_avatar_get_to_extension() {
    let authority = Arc::new(InMemoryRoleAuthority::new(make_standard_policy()));
    let sm = Arc::new(StateManager::new());
    sm.add_channel(Channel {
        channel_id: 1,
        name: "General".into(),
        ..Default::default()
    });
    let avatar_hook = Arc::new(FakeAvatarHook::default());
    let diag_hook = Arc::new(FakeVoiceDiagHook);
    let ext = Arc::new(
        RolesAdminExtension::new()
            .with_authority(Arc::clone(&authority) as Arc<dyn RolePolicyAuthority>)
            .with_avatar_hook(Arc::clone(&avatar_hook) as Arc<dyn AvatarReadHook>)
            .with_voice_diagnostics(diag_hook as Arc<dyn VoiceDiagnosticsHook>),
    );
    let server = TcpServer::new(
        Config::default(),
        Deps {
            auth: Some(default_auth_backend()),
            state: Some(Arc::clone(&sm)),
            authority: Some(Arc::clone(&authority) as Arc<dyn RoleAuthorityBackend>),
            extension_dispatcher: Some(Arc::clone(&ext) as Arc<dyn ExtensionDispatcher>),
            ..Default::default()
        },
    );
    let mut owner = login_user(&server, "Owner", 1).await;
    let member = login_user(&server, "Member", 1).await;
    let owner_client = server.client_by_id(&owner.cid).unwrap();
    let member_client = server.client_by_id(&member.cid).unwrap();

    // Dispatch MSG_CLIENT_INFO_QUERY through TcpServer::dispatch -> RolesAdminExtension
    // populates VoiceDiagnostics (only RolesAdminExtension wires voice_diagnostics).
    let info_frame = encode(
        MSG_CLIENT_INFO_QUERY,
        &ClientInfoQuery {
            client_id: member.cid.clone(),
        },
    )
    .unwrap();
    server.dispatch(&owner_client, &info_frame).await.unwrap();
    let reply = read_frame(&mut owner.rx).await;
    assert_eq!(reply.msg_type, MSG_CLIENT_INFO_RESPONSE.raw());
    let resp: ClientInfoResponse = decode(Some(&reply)).unwrap();
    assert_eq!(resp.client_id, member.cid);
    assert!(resp.voice_diagnostics.is_some());

    // Dispatch MSG_AVATAR_GET through TcpServer::dispatch -> RolesAdminExtension avatar_hook.
    let av_frame = encode(
        MSG_AVATAR_GET,
        &AvatarGet {
            unique_id: member_client.unique_id(),
            chunk: Default::default(),
        },
    )
    .unwrap();
    server.dispatch(&owner_client, &av_frame).await.unwrap();
    assert_eq!(
        avatar_hook.served.lock().unwrap().as_slice(),
        &[member_client.unique_id()]
    );
}

#[tokio::test]
async fn default_media_hooks_fall_back_to_server_recorder_and_tracker_is_atomic() {
    struct DefaultStopHooks;
    impl ReconcileMediaHooks for DefaultStopHooks {}

    #[derive(Default)]
    struct FakeRecorder {
        stopped: Mutex<Vec<i64>>,
        fail: AtomicBool,
    }
    impl RecordingBackend for FakeRecorder {
        fn stop(&self, channel_id: i64) -> Result<(), BackendError> {
            if self.fail.load(Ordering::SeqCst) {
                return Err(BackendError::Internal("disk full".into()));
            }
            self.stopped.lock().unwrap().push(channel_id);
            Ok(())
        }
    }

    // Atomic RecordingOwnershipTracker: revoking owner 3 does not revoke channel 2 owned by 1.
    let tracker = RecordingOwnershipTracker::new();
    tracker.set_owner(1, 3);
    tracker.set_owner(2, 1);
    let revoked = tracker.revoke_for_owner(3);
    assert_eq!(revoked, vec![1]);
    assert!(tracker.is_revoked(1));
    assert!(!tracker.is_revoked(2));

    let recorder = Arc::new(FakeRecorder::default());
    let sm = Arc::new(StateManager::new());
    sm.add_channel(Channel {
        channel_id: 1,
        name: "General".into(),
        ..Default::default()
    });
    let ext = Arc::new(
        RolesAdminExtension::new()
            .with_media_hooks(Arc::new(DefaultStopHooks) as Arc<dyn ReconcileMediaHooks>),
    );
    let server = TcpServer::new(
        Config::default(),
        Deps {
            state: Some(Arc::clone(&sm)),
            recorder: Some(Arc::clone(&recorder) as Arc<dyn RecordingBackend>),
            ..Default::default()
        },
    );

    // Owner 3 loses RECORD_CHANNEL in `after` policy.
    let after = RoleEvaluator::new(make_standard_policy()).unwrap();
    ext.recordings.set_owner(1, 3);

    // When recorder fails, ownership must NOT be cleared.
    recorder.fail.store(true, Ordering::SeqCst);
    assert!(ext.reconcile_role_media(&server, &after).await.is_err());
    assert_eq!(ext.recordings.owner(1), Some(3));

    // When recorder succeeds, DefaultStopHooks returns None -> falls back to server.deps.recorder!
    recorder.fail.store(false, Ordering::SeqCst);
    ext.reconcile_role_media(&server, &after).await.unwrap();
    assert_eq!(recorder.stopped.lock().unwrap().as_slice(), &[1]);
    assert_eq!(ext.recordings.owner(1), None);
}

#[tokio::test]
async fn hidden_member_broadcast_routing_and_move_cleanup_with_scope_key_rotation() {
    let mut policy = make_standard_policy();
    policy.channels = vec![
        ChannelPolicy {
            channel_id: 1,
            parent_id: 0,
            system_kind: String::new(),
            synced: true,
            overrides: Vec::new(),
        },
        ChannelPolicy {
            channel_id: 2,
            parent_id: 0,
            system_kind: String::new(),
            synced: true,
            overrides: Vec::new(),
        },
        ChannelPolicy {
            channel_id: 3,
            parent_id: 0,
            system_kind: "home".into(),
            synced: true,
            overrides: Vec::new(),
        },
    ];
    let authority = Arc::new(InMemoryRoleAuthority::new(policy));
    let sm = Arc::new(StateManager::new());
    sm.add_channel(Channel {
        channel_id: 1,
        name: "Ch1".into(),
        ..Default::default()
    });
    sm.add_channel(Channel {
        channel_id: 2,
        name: "Ch2".into(),
        ..Default::default()
    });
    sm.add_channel(Channel {
        channel_id: 3,
        name: "Home".into(),
        system_kind: "home".into(),
        ..Default::default()
    });

    let chat_keys = build_test_chat_keys();
    // Pre-mint key ONLY for ch1 (NOT ch2, so moving out of unused ch2 never mints a key!).
    let (ch1_gen1, _) = chat_keys.ensure_scope(1).await.unwrap();
    assert_eq!(ch1_gen1, 1);

    let media_hooks = Arc::new(FakeMediaHooks::default());
    let broadcaster = Broadcaster::new(Some(Arc::clone(&sm)), Observers::default());
    let ext = Arc::new(
        RolesAdminExtension::new()
            .with_authority(Arc::clone(&authority) as Arc<dyn RolePolicyAuthority>)
            .with_chat_keys(Arc::clone(&chat_keys))
            .with_media_hooks(Arc::clone(&media_hooks) as Arc<dyn ReconcileMediaHooks>),
    );
    let server = TcpServer::new(
        Config::default(),
        Deps {
            auth: Some(default_auth_backend()),
            state: Some(Arc::clone(&sm)),
            broadcast: Some(broadcaster.clone()),
            authority: Some(Arc::clone(&authority) as Arc<dyn RoleAuthorityBackend>),
            extension_dispatcher: Some(Arc::clone(&ext) as Arc<dyn ExtensionDispatcher>),
            ..Default::default()
        },
    );

    let owner = login_user(&server, "Owner", 1).await;
    let mut member = login_user(&server, "Member", 1).await;
    let mut peer = login_user(&server, "Mod", 1).await;
    let owner_client = server.client_by_id(&owner.cid).unwrap();
    let member_client = server.client_by_id(&member.cid).unwrap();
    let peer_client = server.client_by_id(&peer.cid).unwrap();
    let (pub_m, _) = generate_x25519_keypair().unwrap();
    let (pub_p, _) = generate_x25519_keypair().unwrap();
    member_client.set_x25519(&BASE64_STANDARD.encode(pub_m));
    peer_client.set_x25519(&BASE64_STANDARD.encode(pub_p));

    // Rebind broadcast receivers for deterministic inspection of broadcast_event vs broadcast_to_admins.
    broadcaster.unregister(&owner.cid);
    broadcaster.unregister(&member.cid);
    let mut admin_rx = broadcaster.register(&owner.cid).unwrap();
    let mut viewer_rx = broadcaster.register(&member.cid).unwrap();

    // 1) Move `member` from ch1 -> ch2: clears sharing & priority speaker,
    //    refreshes publishers, rotates ch1 key (existing) and fans out MSG_CHANNEL_KEY
    //    to remaining `peer`, and delivers ch2 key + MSG_SUBSCRIPTION_STATE to `member`!
    sm.set_sharing(&member.cid, true);
    sm.set_priority_speaker(&member.cid, true);
    let eval = authority.evaluator().unwrap();
    ext.move_role_member(
        &server,
        &eval,
        1,
        &owner_client.unique_id(),
        &owner.cid,
        &MoveClient {
            client_id: member.cid.clone(),
            channel_id: 2,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let after_move = sm.get_client(&member.cid).unwrap();
    assert!(!after_move.sharing);
    assert!(!after_move.priority_speaker);
    assert!(media_hooks.refreshed_publishers.load(Ordering::SeqCst) >= 1);
    let (ch1_gen2, _) = chat_keys.current(1).await.unwrap();
    assert_eq!(ch1_gen2, 2);
    // Remaining peer in ch1 received rotated MSG_CHANNEL_KEY for ch1
    // (skipping any interleaved MSG_SNAPSHOT frames from the broadcast writer).
    let mut got_peer_key = false;
    for _ in 0..8 {
        let f = tokio::time::timeout(Duration::from_secs(2), read_frame(&mut peer.rx))
            .await
            .expect("peer frame timeout");
        if f.msg_type == MSG_CHANNEL_KEY.raw() {
            got_peer_key = true;
            break;
        }
    }
    assert!(
        got_peer_key,
        "remaining peer must receive rotated MSG_CHANNEL_KEY"
    );
    // Moved member received destination MSG_CHANNEL_KEY + MSG_SUBSCRIPTION_STATE.
    let mut got_member_key = false;
    let mut got_member_subs = false;
    for _ in 0..8 {
        let f = tokio::time::timeout(Duration::from_secs(2), read_frame(&mut member.rx))
            .await
            .expect("member frame timeout");
        if f.msg_type == MSG_CHANNEL_KEY.raw() {
            got_member_key = true;
        }
        if f.msg_type == MSG_SUBSCRIPTION_STATE.raw() {
            got_member_subs = true;
        }
        if got_member_key && got_member_subs {
            break;
        }
    }
    assert!(
        got_member_key,
        "moved member must receive destination MSG_CHANNEL_KEY"
    );
    assert!(
        got_member_subs,
        "moved member must receive updated MSG_SUBSCRIPTION_STATE"
    );

    // Drain broadcast queues from the visible move.
    while admin_rx.try_recv().is_ok() {}
    while viewer_rx.try_recv().is_ok() {}

    // 2) Move to home channel updates own_moves and broadcasts EVENT_USER_MOVED.
    ext.move_role_member(
        &server,
        &eval,
        1,
        &owner_client.unique_id(),
        &owner.cid,
        &MoveClient {
            client_id: member.cid.clone(),
            channel_id: 3,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(
        server.own_moves.last_move(&member.cid).unwrap().channel_id,
        0
    );
    let home_ev = String::from_utf8(admin_rx.try_recv().unwrap().to_vec()).unwrap();
    assert!(home_ev.contains("user_moved"));
    while admin_rx.try_recv().is_ok() {}
    while viewer_rx.try_recv().is_ok() {}

    // 3) Hidden (invisible) member voice moderation & disconnect route ONLY to admins!
    sm.set_status(&peer.cid, "invisible", "");
    ext.set_role_member_voice(
        &server,
        &eval,
        1,
        &owner_client.unique_id(),
        &MemberVoiceSet {
            client_id: peer.cid.clone(),
            channel_id: 1,
            muted: Some(true),
            deafened: None,
        },
    )
    .await
    .unwrap();
    let voice_admin_ev = String::from_utf8(admin_rx.try_recv().unwrap().to_vec()).unwrap();
    assert!(voice_admin_ev.contains("member_voice_changed"));
    assert!(
        viewer_rx.try_recv().is_err(),
        "ordinary viewer must not receive invisible member voice event"
    );

    ext.disconnect_role_member(
        &server,
        &eval,
        1,
        &owner_client.unique_id(),
        &owner.cid,
        &peer.cid,
        1,
        "hidden disconnect",
    )
    .await
    .unwrap();
    let mut admin_events = Vec::new();
    while let Ok(raw) = admin_rx.try_recv() {
        admin_events.push(String::from_utf8(raw.to_vec()).unwrap());
    }
    assert!(admin_events.iter().any(|e| e.contains("kicked")));
    assert!(
        viewer_rx.try_recv().is_err(),
        "ordinary viewer must not receive invisible member disconnect event"
    );
}

#[tokio::test]
async fn file_ops_fail_closed_by_default_and_remove_session_not_found_is_benign() {
    struct MinimalFileOps;
    #[async_trait]
    impl RoleFileTransferOps for MinimalFileOps {
        async fn init_upload(
            &self,
            _: FtPrincipal,
            _: MutationRights,
            _: i64,
            _: &str,
            _: &str,
            _: i64,
            _: &str,
            _: i64,
        ) -> Result<FileTransferTicket, String> {
            Err("unused".into())
        }
        async fn init_download(
            &self,
            _: FtPrincipal,
            _: MutationRights,
            _: i64,
            _: &str,
            _: &str,
        ) -> Result<FileTransferTicket, String> {
            Err("unused".into())
        }
        fn port(&self) -> u16 {
            0
        }
        fn fingerprint(&self) -> String {
            String::new()
        }
        fn revoke_transfers(&self, _: &(dyn Fn(FtPrincipal, i64, &str) -> bool + Send + Sync)) {}
        async fn file_link_allowed(
            &self,
            _: &TcpServer,
            _: &Client,
            _: MessageType,
            _: FileLink,
            _: FtPrincipal,
            _: MutationRights,
        ) -> Result<(), noxa_server::DispatchError> {
            Ok(())
        }
    }

    struct NotFoundChannelBackend;
    #[async_trait]
    impl ChannelBackend for NotFoundChannelBackend {
        async fn leave_client(&self, _: &str) -> Result<i64, BackendError> {
            Err(BackendError::NotFound)
        }
        async fn remove_client(&self, _: &str) -> Result<Option<noxa_state::Client>, BackendError> {
            Err(BackendError::NotFound)
        }
        async fn move_client_within_capacity(&self, _: &str, _: i64) -> Result<i64, BackendError> {
            Err(BackendError::NotFound)
        }
    }

    let authority = Arc::new(InMemoryRoleAuthority::new(make_standard_policy()));
    let sm = Arc::new(StateManager::new());
    sm.add_channel(Channel {
        channel_id: 1,
        name: "General".into(),
        ..Default::default()
    });
    let ext = Arc::new(
        RolesAdminExtension::new()
            .with_authority(Arc::clone(&authority) as Arc<dyn RolePolicyAuthority>)
            .with_file_ops(Arc::new(MinimalFileOps) as Arc<dyn RoleFileTransferOps>),
    );
    let server = TcpServer::new(
        Config::default(),
        Deps {
            auth: Some(default_auth_backend()),
            state: Some(Arc::clone(&sm)),
            channels: Some(Arc::new(NotFoundChannelBackend) as Arc<dyn ChannelBackend>),
            authority: Some(Arc::clone(&authority) as Arc<dyn RoleAuthorityBackend>),
            extension_dispatcher: Some(Arc::clone(&ext) as Arc<dyn ExtensionDispatcher>),
            ..Default::default()
        },
    );
    let mut owner = login_user(&server, "Owner", 1).await;
    let owner_client = server.client_by_id(&owner.cid).unwrap();

    // Default guard_conversation_transfer fails closed with AccessRevoked!
    let guard_res = ext
        .guard_role_file_transfer(
            &server,
            FtPrincipal {
                user_id: 1,
                session_id: owner.cid.clone(),
            },
            1,
            "download",
            |_, _| async { Ok(()) },
        )
        .await;
    assert!(matches!(guard_res, Err(FtError::AccessRevoked)));

    // Default file_manage_allowed fails closed and collapses to ERR_CODE_PERMISSION_DENIED!
    let link_frame = encode(
        MSG_FILE_LINK,
        &FileLink {
            channel_id: 1,
            folder: String::new(),
            name: "doc.pdf".into(),
        },
    )
    .unwrap();
    server.dispatch(&owner_client, &link_frame).await.unwrap();
    let err_frame = read_frame(&mut owner.rx).await;
    assert_eq!(err_frame.msg_type, MSG_ERROR.raw());
    let wire_err: WireError = decode(Some(&err_frame)).unwrap();
    assert_eq!(wire_err.code, ERR_CODE_PERMISSION_DENIED);

    // remove_role_session treats BackendError::NotFound as benign (pending == false)!
    let eval = authority.evaluator().unwrap();
    let (pending, rotated) = ext
        .remove_role_session(
            &server,
            &owner_client,
            &noxa_server::KickEvent {
                client_id: owner.cid.clone(),
                channel_id: 1,
                by_client_id: String::new(),
                reason: "done".into(),
                from_server: true,
                ban: false,
                expires_at: 0,
            },
            &eval,
        )
        .await;
    assert!(!pending);
    assert_eq!(rotated, Some(1));
    // Verify terminal kicked event was written before closing connection.
    let term_frame = read_frame(&mut owner.rx).await;
    assert_eq!(term_frame.msg_type, MSG_EVENT.raw());
}

#[tokio::test]
async fn reconcile_role_policy_notifies_extension_on_policy_reconcile() {
    struct ReconcileSpy {
        calls: AtomicUsize,
        last_can_record: AtomicBool,
    }

    #[async_trait]
    impl ExtensionDispatcher for ReconcileSpy {
        async fn dispatch(
            &self,
            _server: &TcpServer,
            _client: &Arc<noxa_server::Client>,
            _msg_type: MessageType,
            _frame: &Frame,
        ) -> Result<bool, noxa_server::DispatchError> {
            Ok(false)
        }

        async fn on_policy_reconcile(&self, _server: &TcpServer, evaluator: &RoleEvaluator) {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let allowed = evaluator
                .evaluate(2, 1, &Capability::RECORD_CHANNEL)
                .allowed;
            self.last_can_record.store(allowed, Ordering::SeqCst);
        }
    }

    let spy = Arc::new(ReconcileSpy {
        calls: AtomicUsize::new(0),
        last_can_record: AtomicBool::new(true),
    });
    let before = RoleEvaluator::new(make_standard_policy()).unwrap();
    let mut after_policy = make_standard_policy();
    // Revoke RECORD_CHANNEL from regular member (user 2) by removing Member role assignment.
    after_policy.members.retain(|m| m.user_id != 2);
    let after = RoleEvaluator::new(after_policy.clone()).unwrap();

    let authority = Arc::new(InMemoryRoleAuthority::new(after_policy));
    let roles_ext = Arc::new(
        RolesAdminExtension::new()
            .with_authority(Arc::clone(&authority) as Arc<dyn RolePolicyAuthority>)
            .with_chat_keys(build_test_chat_keys()),
    );
    let composite = Arc::new(CompositeExtensionDispatcher::new(vec![
        Arc::clone(&roles_ext) as Arc<dyn ExtensionDispatcher>,
        Arc::clone(&spy) as Arc<dyn ExtensionDispatcher>,
    ]));
    let server = TcpServer::new(
        Config::default(),
        Deps {
            state: Some(Arc::new(StateManager::new())),
            authority: Some(Arc::clone(&authority) as Arc<dyn RoleAuthorityBackend>),
            extension_dispatcher: Some(composite),
            ..Default::default()
        },
    );

    roles_ext
        .reconcile_role_policy(&server, &before, &after)
        .await
        .unwrap();
    assert_eq!(spy.calls.load(Ordering::SeqCst), 1);
    assert!(!spy.last_can_record.load(Ordering::SeqCst));
}
