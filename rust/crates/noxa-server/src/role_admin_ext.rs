//! Wave 6E-1 [`ExtensionDispatcher`] implementation (`RolesAdminExtension`)
//! bundling role management, role channel API, audit/ban/client metadata,
//! reconciliation barriers, and the role integration bridge cleanly decoupled
//! from Wave 6A–6D modules.

use std::sync::Arc;

use async_trait::async_trait;
use noxa_auth::AuthService;
use noxa_channels::ChannelManager;
use noxa_netproto::{
    Frame, MSG_ACCESS_CHECK, MSG_AUDIT_LOG, MSG_AVATAR_GET, MSG_CLIENT_INFO_QUERY, MSG_FILE_LINK,
    MSG_FILE_TRANSFER_INIT, MSG_ROLE_BAN_REMOVE, MSG_ROLE_CHANGE, MSG_ROLE_CHANNEL_CHANGE,
    MSG_ROLE_CHANNEL_QUERY, MSG_ROLE_MEMBER_QUERY, MSG_ROLE_QUERY, MessageType,
};

use crate::chat_keys::ChatKeyManager;
use crate::content_ext::ChatContentExtension;
use crate::deps::ExtensionDispatcher;
use crate::hub::{Client, DispatchError, TcpServer};
use crate::role_channel_api::{ChannelManagerRoleWriter, RoleChannelWriter, RoleFileTransferOps};
use crate::role_integrations::{
    AuthServiceIntegrationAuth, ChatContentFiltersAdapter, IntegrationAuthenticator,
    IntegrationFiltersBackend, IntegrationScopeStore, MediaLimitsBackend, RoleIntegrationBridge,
    RulesInspectBackend,
};
use crate::role_management::{
    AvatarReadHook, BanInsertStore, BanPageStore, BulkChatDeleteStore, ComplaintStore,
    CustomMetadataStore, IntegrationDeviceStore, PgRoleStore, RoleGuestStore, RoleMemberStore,
    RolePolicyAuthority, VoiceDiagnosticsHook,
};
use crate::role_reconcile::{
    ChannelManagerReconciler, MediaFenceRegistry, OwnChannelMoveTracker, ReconcileMediaHooks,
    RecordingOwnershipTracker, RoleChannelReconciler,
};
use crate::sync_utils::ContextMutex;

/// Bundles all Wave 6E-1 role administration, reconciliation, and integration
/// backend hooks and implements [`ExtensionDispatcher`] for `TcpServer`.
pub struct RolesAdminExtension {
    pub authority: Option<Arc<dyn RolePolicyAuthority>>,
    pub member_store: Option<Arc<dyn RoleMemberStore>>,
    pub guest_store: Option<Arc<dyn RoleGuestStore>>,
    pub ban_page_store: Option<Arc<dyn BanPageStore>>,
    pub ban_insert_store: Option<Arc<dyn BanInsertStore>>,
    pub complaint_store: Option<Arc<dyn ComplaintStore>>,
    pub custom_metadata_store: Option<Arc<dyn CustomMetadataStore>>,
    pub device_store: Option<Arc<dyn IntegrationDeviceStore>>,
    pub bulk_chat_store: Option<Arc<dyn BulkChatDeleteStore>>,
    pub channel_writer: Option<Arc<dyn RoleChannelWriter>>,
    pub channel_reconciler: Option<Arc<dyn RoleChannelReconciler>>,
    pub integration_auth: Option<Arc<dyn IntegrationAuthenticator>>,
    pub integration_scopes: Option<Arc<dyn IntegrationScopeStore>>,
    pub chat_keys: Option<Arc<ChatKeyManager>>,
    pub filters_backend: Option<Arc<dyn IntegrationFiltersBackend>>,
    pub media_limits_backend: Option<Arc<dyn MediaLimitsBackend>>,
    pub rules_inspect_backend: Option<Arc<dyn RulesInspectBackend>>,
    pub media_hooks: Option<Arc<dyn ReconcileMediaHooks>>,
    pub file_ops: Option<Arc<dyn RoleFileTransferOps>>,
    pub avatar_hook: Option<Arc<dyn AvatarReadHook>>,
    pub voice_diagnostics: Option<Arc<dyn VoiceDiagnosticsHook>>,

    pub recordings: RecordingOwnershipTracker,
    pub media_fences: MediaFenceRegistry,
    pub own_moves: OwnChannelMoveTracker,
    pub(crate) server_text_mu: ContextMutex,
}

impl Default for RolesAdminExtension {
    fn default() -> Self {
        Self::new()
    }
}

impl RolesAdminExtension {
    /// Creates an empty extension with initialized runtime trackers; attach
    /// backends via the builder methods.
    #[must_use]
    pub fn new() -> Self {
        Self {
            authority: None,
            member_store: None,
            guest_store: None,
            ban_page_store: None,
            ban_insert_store: None,
            complaint_store: None,
            custom_metadata_store: None,
            device_store: None,
            bulk_chat_store: None,
            channel_writer: None,
            channel_reconciler: None,
            integration_auth: None,
            integration_scopes: None,
            chat_keys: None,
            filters_backend: None,
            media_limits_backend: None,
            rules_inspect_backend: None,
            media_hooks: None,
            file_ops: None,
            avatar_hook: None,
            voice_diagnostics: None,
            recordings: RecordingOwnershipTracker::new(),
            media_fences: MediaFenceRegistry::new(),
            own_moves: OwnChannelMoveTracker::new(),
            server_text_mu: ContextMutex::new(),
        }
    }

    #[must_use]
    pub fn with_authority(mut self, authority: Arc<dyn RolePolicyAuthority>) -> Self {
        self.authority = Some(authority);
        self
    }

    /// Wires all role-management and integration persistence traits to one
    /// production [`PgRoleStore`].
    #[must_use]
    pub fn with_pg_store(mut self, pg: Arc<PgRoleStore>) -> Self {
        self.member_store = Some(Arc::clone(&pg) as Arc<dyn RoleMemberStore>);
        self.guest_store = Some(Arc::clone(&pg) as Arc<dyn RoleGuestStore>);
        self.ban_page_store = Some(Arc::clone(&pg) as Arc<dyn BanPageStore>);
        self.ban_insert_store = Some(Arc::clone(&pg) as Arc<dyn BanInsertStore>);
        self.complaint_store = Some(Arc::clone(&pg) as Arc<dyn ComplaintStore>);
        self.custom_metadata_store = Some(Arc::clone(&pg) as Arc<dyn CustomMetadataStore>);
        self.device_store = Some(Arc::clone(&pg) as Arc<dyn IntegrationDeviceStore>);
        self.bulk_chat_store = Some(pg as Arc<dyn BulkChatDeleteStore>);
        self
    }

    /// Wires integration authentication & scope ceilings to `Arc<AuthService>`.
    #[must_use]
    pub fn with_auth_service(mut self, auth: Arc<AuthService>) -> Self {
        let adapter = Arc::new(AuthServiceIntegrationAuth::new(auth));
        self.integration_auth = Some(Arc::clone(&adapter) as Arc<dyn IntegrationAuthenticator>);
        self.integration_scopes = Some(adapter as Arc<dyn IntegrationScopeStore>);
        self
    }

    /// Wires channel tree mutations & reconciliation to `Arc<ChannelManager>`.
    #[must_use]
    pub fn with_channel_manager(mut self, mgr: Arc<ChannelManager>) -> Self {
        self.channel_writer = Some(Arc::new(ChannelManagerRoleWriter::new(Arc::clone(&mgr))));
        self.channel_reconciler = Some(Arc::new(ChannelManagerReconciler::new(mgr)));
        self
    }

    #[must_use]
    pub fn with_chat_keys(mut self, keys: Arc<ChatKeyManager>) -> Self {
        self.chat_keys = Some(keys);
        self
    }

    /// Connects Wave 6C-1's [`ChatContentExtension`] for managed chat filter
    /// reads, writes, and cache invalidation.
    #[must_use]
    pub fn with_chat_content(mut self, ext: Arc<ChatContentExtension>) -> Self {
        self.filters_backend = Some(Arc::new(ChatContentFiltersAdapter::new(ext)));
        self
    }

    #[must_use]
    pub fn with_member_store(mut self, store: Arc<dyn RoleMemberStore>) -> Self {
        self.member_store = Some(store);
        self
    }

    #[must_use]
    pub fn with_guest_store(mut self, store: Arc<dyn RoleGuestStore>) -> Self {
        self.guest_store = Some(store);
        self
    }

    #[must_use]
    pub fn with_ban_page_store(mut self, store: Arc<dyn BanPageStore>) -> Self {
        self.ban_page_store = Some(store);
        self
    }

    #[must_use]
    pub fn with_ban_insert_store(mut self, store: Arc<dyn BanInsertStore>) -> Self {
        self.ban_insert_store = Some(store);
        self
    }

    #[must_use]
    pub fn with_complaint_store(mut self, store: Arc<dyn ComplaintStore>) -> Self {
        self.complaint_store = Some(store);
        self
    }

    #[must_use]
    pub fn with_custom_metadata_store(mut self, store: Arc<dyn CustomMetadataStore>) -> Self {
        self.custom_metadata_store = Some(store);
        self
    }

    #[must_use]
    pub fn with_device_store(mut self, store: Arc<dyn IntegrationDeviceStore>) -> Self {
        self.device_store = Some(store);
        self
    }

    #[must_use]
    pub fn with_bulk_chat_store(mut self, store: Arc<dyn BulkChatDeleteStore>) -> Self {
        self.bulk_chat_store = Some(store);
        self
    }

    #[must_use]
    pub fn with_channel_writer(mut self, writer: Arc<dyn RoleChannelWriter>) -> Self {
        self.channel_writer = Some(writer);
        self
    }

    #[must_use]
    pub fn with_channel_reconciler(mut self, reconciler: Arc<dyn RoleChannelReconciler>) -> Self {
        self.channel_reconciler = Some(reconciler);
        self
    }

    #[must_use]
    pub fn with_integration_auth(mut self, auth: Arc<dyn IntegrationAuthenticator>) -> Self {
        self.integration_auth = Some(auth);
        self
    }

    #[must_use]
    pub fn with_integration_scopes(mut self, scopes: Arc<dyn IntegrationScopeStore>) -> Self {
        self.integration_scopes = Some(scopes);
        self
    }

    #[must_use]
    pub fn with_filters_backend(mut self, backend: Arc<dyn IntegrationFiltersBackend>) -> Self {
        self.filters_backend = Some(backend);
        self
    }

    #[must_use]
    pub fn with_media_limits_backend(mut self, backend: Arc<dyn MediaLimitsBackend>) -> Self {
        self.media_limits_backend = Some(backend);
        self
    }

    #[must_use]
    pub fn with_rules_inspect_backend(mut self, backend: Arc<dyn RulesInspectBackend>) -> Self {
        self.rules_inspect_backend = Some(backend);
        self
    }

    #[must_use]
    pub fn with_media_hooks(mut self, hooks: Arc<dyn ReconcileMediaHooks>) -> Self {
        self.media_hooks = Some(hooks);
        self
    }

    #[must_use]
    pub fn with_file_ops(mut self, ops: Arc<dyn RoleFileTransferOps>) -> Self {
        self.file_ops = Some(ops);
        self
    }

    #[must_use]
    pub fn with_avatar_hook(mut self, hook: Arc<dyn AvatarReadHook>) -> Self {
        self.avatar_hook = Some(hook);
        self
    }

    #[must_use]
    pub fn with_voice_diagnostics(mut self, hook: Arc<dyn VoiceDiagnosticsHook>) -> Self {
        self.voice_diagnostics = Some(hook);
        self
    }

    /// Creates a [`RoleIntegrationBridge`] implementing `noxa_query::QueryBackend`
    /// (all 22 `Role*Backend` traits) and `noxa_eventbus::RoleBackend` for use by
    /// `noxa-query`, `noxa-grpcserver`, and `noxa-eventbus`.
    #[must_use]
    pub fn integration_bridge(
        self: &Arc<Self>,
        server: Arc<TcpServer>,
    ) -> Arc<RoleIntegrationBridge> {
        Arc::new(RoleIntegrationBridge::new(server, Arc::clone(self)))
    }
}

#[async_trait]
impl ExtensionDispatcher for RolesAdminExtension {
    async fn dispatch(
        &self,
        server: &TcpServer,
        client: &Arc<Client>,
        msg_type: MessageType,
        frame: &Frame,
    ) -> Result<bool, DispatchError> {
        match msg_type {
            MSG_ROLE_QUERY => {
                self.handle_role_query(server, client, msg_type, frame)
                    .await?;
                Ok(true)
            }
            MSG_ROLE_MEMBER_QUERY => {
                self.handle_role_members(server, client, msg_type, frame)
                    .await?;
                Ok(true)
            }
            MSG_ROLE_CHANGE => {
                self.handle_role_change(server, client, msg_type, frame)
                    .await?;
                Ok(true)
            }
            MSG_ACCESS_CHECK => {
                self.handle_access_check(server, client, msg_type, frame)
                    .await?;
                Ok(true)
            }
            MSG_ROLE_CHANNEL_QUERY => {
                self.handle_role_channel_query(server, client, msg_type, frame)
                    .await?;
                Ok(true)
            }
            MSG_ROLE_CHANNEL_CHANGE => {
                self.handle_role_channel_change(server, client, msg_type, frame)
                    .await?;
                Ok(true)
            }
            MSG_ROLE_BAN_REMOVE => {
                self.handle_role_ban_remove(server, client, msg_type, frame)
                    .await?;
                Ok(true)
            }
            MSG_AUDIT_LOG => {
                self.handle_audit_log(server, client, msg_type, frame)
                    .await?;
                Ok(true)
            }
            MSG_CLIENT_INFO_QUERY => {
                self.handle_client_info_query(server, client, msg_type, frame)
                    .await?;
                Ok(true)
            }
            MSG_AVATAR_GET if self.avatar_hook.is_some() => {
                self.handle_role_avatar_get(server, client, msg_type, frame)
                    .await?;
                Ok(true)
            }
            MSG_FILE_TRANSFER_INIT if self.file_ops.is_some() => {
                self.handle_role_file_transfer_init(server, client, msg_type, frame)
                    .await?;
                Ok(true)
            }
            MSG_FILE_LINK if self.file_ops.is_some() => {
                self.handle_role_file_link(server, client, msg_type, frame)
                    .await?;
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    async fn on_disconnect(&self, _server: &TcpServer, client: &Arc<Client>) {
        let cid = client.id();
        self.media_fences.remove(&cid);
        self.own_moves.forget(&cid);
    }
}
