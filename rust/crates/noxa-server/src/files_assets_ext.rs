//! Wave 6C-2 [`ExtensionDispatcher`] implementation (`FilesAssetsExtension`)
//! covering file transfers, confined assets/avatars/icons/banners, avatar
//! animation & caching, and server-side link previews.

use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use noxa_channels::ChannelManager;
use noxa_linkpreview::Service as LinkPreviewService;
use noxa_netproto::{
    CAPABILITY_LINK_PREVIEW, Frame, MSG_AVATAR_GET, MSG_AVATAR_SET, MSG_CHANNEL_ICON_GET,
    MSG_CHANNEL_ICON_SET, MSG_FILE_DELETE, MSG_FILE_LINK, MSG_FILE_LIST, MSG_FILE_RENAME,
    MSG_FILE_TRANSFER_INIT, MSG_FILE_VERSIONS, MSG_LINK_PREVIEW_REQUEST, MSG_ROLE_CHANNEL_ICON_SET,
    MSG_SERVER_BANNER_GET, MSG_SERVER_BANNER_SET, MSG_SERVER_ICON_GET, MSG_SERVER_ICON_SET,
    MessageType,
};

use crate::avatar_cache::AvatarChunkCache;
use crate::content_store::ConversationStore;
use crate::conversations::ConversationFileAccess;
use crate::deps::ExtensionDispatcher;
use crate::file_handlers::FileTransferService;
use crate::hub::{Client, DispatchError, TcpServer};
use crate::link_preview_handlers::PreviewInFlightTracker;

/// Decoupled Wave 6C-2 [`ExtensionDispatcher`] owning file-transfer control
/// handlers, confined asset/avatar/icon/banner storage & handlers, avatar
/// chunk caching, and link preview dispatch.
pub struct FilesAssetsExtension {
    pub file_transfer: Option<Arc<dyn FileTransferService>>,
    pub conversation_store: Option<Arc<dyn ConversationStore>>,
    pub channel_manager: Option<Arc<ChannelManager>>,
    pub(crate) asset_root_override: Option<PathBuf>,
    pub(crate) conversation_files: Arc<ConversationFileAccess>,
    pub(crate) avatar_chunks: Arc<AvatarChunkCache>,
    pub(crate) preview_service: LinkPreviewService,
    pub(crate) preview_in_flight: PreviewInFlightTracker,
}

impl Default for FilesAssetsExtension {
    fn default() -> Self {
        Self::new()
    }
}

impl FilesAssetsExtension {
    /// Creates an empty [`FilesAssetsExtension`] with default bounded caches
    /// and a production [`LinkPreviewService`].
    #[must_use]
    pub fn new() -> Self {
        Self {
            file_transfer: None,
            conversation_store: None,
            channel_manager: None,
            asset_root_override: None,
            conversation_files: Arc::new(ConversationFileAccess::new()),
            avatar_chunks: Arc::new(AvatarChunkCache::new()),
            preview_service: LinkPreviewService::new(),
            preview_in_flight: PreviewInFlightTracker::new(),
        }
    }

    #[must_use]
    pub fn with_file_transfer(mut self, ft: Arc<dyn FileTransferService>) -> Self {
        self.file_transfer = Some(ft);
        self
    }

    #[must_use]
    pub fn with_conversation_store(mut self, store: Arc<dyn ConversationStore>) -> Self {
        self.conversation_store = Some(store);
        self
    }

    #[must_use]
    pub fn with_conversation_file_access(mut self, access: Arc<ConversationFileAccess>) -> Self {
        self.conversation_files = access;
        self
    }

    #[must_use]
    pub fn with_channel_manager(mut self, cm: Arc<ChannelManager>) -> Self {
        self.channel_manager = Some(cm);
        self
    }

    #[must_use]
    pub fn with_asset_root(mut self, root: impl Into<PathBuf>) -> Self {
        self.asset_root_override = Some(root.into());
        self
    }

    #[must_use]
    pub fn with_link_preview_service(mut self, service: LinkPreviewService) -> Self {
        self.preview_service = service;
        self
    }

    #[must_use]
    pub fn with_avatar_chunk_cache(mut self, cache: Arc<AvatarChunkCache>) -> Self {
        self.avatar_chunks = cache;
        self
    }

    /// Accesses the shared private-group file authorization cache.
    #[must_use]
    pub fn conversation_file_access(&self) -> &Arc<ConversationFileAccess> {
        &self.conversation_files
    }

    /// Accesses the bounded chunked-avatar download cache.
    #[must_use]
    pub fn avatar_chunk_cache(&self) -> &Arc<AvatarChunkCache> {
        &self.avatar_chunks
    }
}

#[async_trait]
impl ExtensionDispatcher for FilesAssetsExtension {
    async fn dispatch(
        &self,
        server: &TcpServer,
        client: &Arc<Client>,
        msg_type: MessageType,
        frame: &Frame,
    ) -> Result<bool, DispatchError> {
        match msg_type {
            // File transfers & management
            MSG_FILE_TRANSFER_INIT => {
                self.handle_file_transfer_init(server, client, msg_type, frame)
                    .await?;
                Ok(true)
            }
            MSG_FILE_LIST => {
                self.handle_file_list(server, client, msg_type, frame)
                    .await?;
                Ok(true)
            }
            MSG_FILE_DELETE => {
                self.handle_file_delete(server, client, msg_type, frame)
                    .await?;
                Ok(true)
            }
            MSG_FILE_RENAME => {
                self.handle_file_rename(server, client, msg_type, frame)
                    .await?;
                Ok(true)
            }
            MSG_FILE_VERSIONS => {
                self.handle_file_versions(server, client, msg_type, frame)
                    .await?;
                Ok(true)
            }
            MSG_FILE_LINK => {
                self.handle_file_link(server, client, msg_type, frame)
                    .await?;
                Ok(true)
            }
            // Avatars, channel icons, server branding
            MSG_AVATAR_SET => {
                self.handle_avatar_set(server, client, msg_type, frame)
                    .await?;
                Ok(true)
            }
            MSG_AVATAR_GET => {
                self.handle_avatar_get(server, client, msg_type, frame)
                    .await?;
                Ok(true)
            }
            MSG_CHANNEL_ICON_SET => {
                self.handle_channel_icon_set(server, client, msg_type, frame)
                    .await?;
                Ok(true)
            }
            MSG_ROLE_CHANNEL_ICON_SET => {
                self.handle_role_channel_icon_set(server, client, msg_type, frame)
                    .await?;
                Ok(true)
            }
            MSG_CHANNEL_ICON_GET => {
                self.handle_channel_icon_get(server, client, msg_type, frame)
                    .await?;
                Ok(true)
            }
            MSG_SERVER_BANNER_SET => {
                self.handle_server_banner_set(server, client, msg_type, frame)
                    .await?;
                Ok(true)
            }
            MSG_SERVER_BANNER_GET => {
                self.handle_server_banner_get(server, client, msg_type, frame)
                    .await?;
                Ok(true)
            }
            MSG_SERVER_ICON_SET => {
                self.handle_server_icon_set(server, client, msg_type, frame)
                    .await?;
                Ok(true)
            }
            MSG_SERVER_ICON_GET => {
                self.handle_server_icon_get(server, client, msg_type, frame)
                    .await?;
                Ok(true)
            }
            // Server-side link previews
            MSG_LINK_PREVIEW_REQUEST => {
                self.handle_link_preview(server, client, msg_type, frame)
                    .await?;
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    fn capabilities(&self, _server: &TcpServer) -> Vec<&'static str> {
        vec![CAPABILITY_LINK_PREVIEW]
    }

    async fn on_disconnect(&self, _server: &Arc<TcpServer>, client: &Arc<Client>) {
        self.revoke_disconnected_session(client.id()).await;
    }

    async fn on_conversation_member_removed(
        &self,
        _server: &Arc<TcpServer>,
        conversation_id: &str,
        unique_id: &str,
    ) {
        self.conversation_files.revoke(unique_id, conversation_id);
    }
}
