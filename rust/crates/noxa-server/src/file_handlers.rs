//! File-transfer control handlers, acknowledgements, role-scoped access
//! guards, and concrete `noxa-filetransfer` backend adapters (port of
//! `internal/server/files.go`, `internal/server/file_ack.go`, and
//! `internal/server/role_files.go`).

use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use noxa_authorization::{Capability, Error as AuthzError, RoleEvaluator};
use noxa_config::validate_https_origin;
use noxa_filetransfer::{
    AccessGuard, BoxFuture, Error as FtError, FileStore, GuardEffect, Principal, RequestContext,
    Server as FileTransferServer, parse_listen_port,
};
use noxa_gocompat_time::Time;
use noxa_netproto::{
    ConversationRequest, FileDelete, FileEntry, FileLink, FileLinkResponse, FileList,
    FileListResponse, FileMutationSaved, FileRename, FileTransferInit, FileTransferInitResponse,
    FileVersions, FileVersionsResponse, Frame, MSG_FILE_DELETE, MSG_FILE_LINK_RESPONSE,
    MSG_FILE_LIST_RESPONSE, MSG_FILE_MUTATION_SAVED, MSG_FILE_RENAME,
    MSG_FILE_TRANSFER_INIT_RESPONSE, MSG_FILE_VERSIONS_RESPONSE, MessageType, decode,
};
use noxa_store::FileRecord;

use crate::conversations::{
    ERR_CONVERSATION_FILE_DENIED, conversation_folder_id, conversation_folder_reserved,
    filter_conversation_folders, hide_foreign_sealed_files, valid_conversation_attachment_name,
};
use crate::deps::FileTransferBackend;
use crate::files_assets_ext::FilesAssetsExtension;
use crate::hub::{
    Client, DispatchError, ERR_CODE_MALFORMED, ERR_CODE_NOT_FOUND, ERR_CODE_PERMISSION_DENIED,
    ERR_CODE_UNAVAILABLE, TcpServer,
};
use crate::shield::audit_with_detail;

/// Error returned by [`FileTransferService`] implementations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileTransferServiceError {
    NotFound(String),
    PermissionDenied(String),
    Unavailable(String),
    Other(String),
}

impl fmt::Display for FileTransferServiceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFound(m)
            | Self::PermissionDenied(m)
            | Self::Unavailable(m)
            | Self::Other(m) => f.write_str(m),
        }
    }
}

impl std::error::Error for FileTransferServiceError {}

impl From<FtError> for FileTransferServiceError {
    fn from(err: FtError) -> Self {
        if err.is_file_not_found() {
            Self::NotFound(err.to_string())
        } else {
            Self::Other(err.to_string())
        }
    }
}

/// Predicate deciding whether an active or pending file transfer may continue.
pub type TransferKeepPredicate = Box<dyn Fn(&Principal, i64, &str) -> bool + Send + Sync>;

/// Full async file-transfer control surface consumed by [`FilesAssetsExtension`]
/// (matches `FileTransferBackend` + `ResumableUploadBackend` in Go).
#[async_trait]
pub trait FileTransferService: Send + Sync {
    #[allow(clippy::too_many_arguments)]
    async fn init_upload(
        &self,
        ctx: &RequestContext,
        channel_id: i64,
        folder: &str,
        name: &str,
        size: i64,
        uploader: &str,
        uploader_quota_mb: i64,
    ) -> Result<(String, String), FileTransferServiceError>;

    /// Reports whether this backend supports resumable uploads with SHA-256
    /// matching (`ResumableUploadBackend` in `role_files.go`).
    fn supports_resumable_upload(&self) -> bool {
        false
    }

    #[allow(clippy::too_many_arguments)]
    async fn init_resumable_upload(
        &self,
        ctx: &RequestContext,
        channel_id: i64,
        folder: &str,
        name: &str,
        size: i64,
        uploader: &str,
        uploader_quota_mb: i64,
        sha256: &str,
    ) -> Result<(String, String, i64, bool), FileTransferServiceError> {
        let _ = sha256;
        let (id, token) = self
            .init_upload(
                ctx,
                channel_id,
                folder,
                name,
                size,
                uploader,
                uploader_quota_mb,
            )
            .await?;
        Ok((id, token, 0, false))
    }

    async fn init_download(
        &self,
        ctx: &RequestContext,
        channel_id: i64,
        folder: &str,
        name: &str,
    ) -> Result<(String, String), FileTransferServiceError>;

    async fn list_files(
        &self,
        channel_id: i64,
        folder: &str,
    ) -> Result<Vec<FileRecord>, FileTransferServiceError>;

    async fn list_file_folders(
        &self,
        channel_id: i64,
    ) -> Result<Vec<String>, FileTransferServiceError>;

    async fn list_file_versions(
        &self,
        channel_id: i64,
        folder: &str,
        name: &str,
    ) -> Result<Vec<FileRecord>, FileTransferServiceError>;

    /// Returns `Ok(Some(rec))` if present, `Ok(None)` if not found.
    async fn get_file(
        &self,
        channel_id: i64,
        folder: &str,
        name: &str,
    ) -> Result<Option<FileRecord>, FileTransferServiceError>;

    async fn delete_file(
        &self,
        ctx: &RequestContext,
        channel_id: i64,
        folder: &str,
        name: &str,
    ) -> Result<(), FileTransferServiceError>;

    async fn delete_folder(
        &self,
        channel_id: i64,
        folder: &str,
    ) -> Result<(), FileTransferServiceError>;

    #[allow(clippy::too_many_arguments)]
    async fn move_file(
        &self,
        ctx: &RequestContext,
        channel_id: i64,
        folder: &str,
        name: &str,
        new_channel_id: i64,
        new_folder: &str,
        new_name: &str,
    ) -> Result<(), FileTransferServiceError>;

    async fn channel_quota(&self, channel_id: i64) -> Result<(i64, i64), FileTransferServiceError>;

    async fn create_link(
        &self,
        ctx: &RequestContext,
        channel_id: i64,
        folder: &str,
        name: &str,
    ) -> Result<(String, SystemTime), FileTransferServiceError>;

    async fn revoke_transfers(&self, allowed: TransferKeepPredicate);

    fn port(&self) -> u16;

    fn fingerprint(&self) -> String;
}

/// Fail-closed default [`AccessGuard`] installed on `noxa_filetransfer::Server`
/// by [`FileTransferServerAdapter::new`] until a real authorization guard
/// (typically [`RoleFileAccessGuard`]) is wired via
/// [`FileTransferServerAdapter::set_access_guard`].
struct FailClosedAccessGuard;

impl AccessGuard for FailClosedAccessGuard {
    fn authorize<'a>(
        &'a self,
        _ctx: RequestContext,
        _principal: Principal,
        _scope: i64,
        _direction: &'a str,
        _effect: GuardEffect<'a>,
    ) -> BoxFuture<'a, Result<(), FtError>> {
        Box::pin(async { Err(FtError::AccessRevoked) })
    }
}

/// Production adapter wiring `Arc<noxa_filetransfer::Server<S>>` to both
/// [`FileTransferService`] and Wave 6A's [`FileTransferBackend`].
///
/// Fails closed on both control-plane transfer initiation/mutation and
/// data-port/download-link execution until an [`AccessGuard`] (typically
/// [`RoleFileAccessGuard`]) is installed via [`Self::with_access_guard`] or
/// [`Self::set_access_guard`].
pub struct FileTransferServerAdapter<S: FileStore> {
    inner: Arc<FileTransferServer<S>>,
    guard_installed: AtomicBool,
}

impl<S: FileStore> FileTransferServerAdapter<S> {
    /// Creates an adapter in fail-closed mode (installing a deny-all guard on
    /// `inner`) until [`Self::set_access_guard`] installs the live guard.
    #[must_use]
    pub fn new(inner: Arc<FileTransferServer<S>>) -> Self {
        inner.set_access_guard(Some(Arc::new(FailClosedAccessGuard)));
        Self {
            inner,
            guard_installed: AtomicBool::new(false),
        }
    }

    /// Creates an adapter with `guard` immediately installed on `inner`.
    #[must_use]
    pub fn with_access_guard(
        inner: Arc<FileTransferServer<S>>,
        guard: Arc<dyn AccessGuard>,
    ) -> Self {
        inner.set_access_guard(Some(guard));
        Self {
            inner,
            guard_installed: AtomicBool::new(true),
        }
    }

    /// Installs the live [`AccessGuard`] on the underlying transfer server and
    /// enables transfer issuance and mutations through this adapter.
    pub fn set_access_guard(&self, guard: Arc<dyn AccessGuard>) {
        self.inner.set_access_guard(Some(guard));
        self.guard_installed.store(true, Ordering::Release);
    }

    /// Replaces the installed guard with a fail-closed deny-all guard (used
    /// during teardown to release references while remaining fail-closed).
    pub fn clear_access_guard(&self) {
        self.guard_installed.store(false, Ordering::Release);
        self.inner
            .set_access_guard(Some(Arc::new(FailClosedAccessGuard)));
    }

    /// Reports whether a live [`AccessGuard`] is currently installed.
    #[must_use]
    pub fn has_access_guard(&self) -> bool {
        self.guard_installed.load(Ordering::Acquire)
    }

    fn require_guard(&self) -> Result<(), FileTransferServiceError> {
        if self.guard_installed.load(Ordering::Acquire) {
            Ok(())
        } else {
            Err(FileTransferServiceError::PermissionDenied(
                "file transfer access guard not installed".to_string(),
            ))
        }
    }

    #[must_use]
    pub fn inner(&self) -> &Arc<FileTransferServer<S>> {
        &self.inner
    }
}

impl<S: FileStore> FileTransferBackend for FileTransferServerAdapter<S> {
    fn revoke_session_transfers(&self, session_id: &str) {
        let sid = session_id.to_string();
        let inner = Arc::clone(&self.inner);
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                inner
                    .revoke_transfers(move |p, _scope, _dir| p.session_id != sid)
                    .await;
            });
        }
    }

    fn port(&self) -> u16 {
        self.inner.port()
    }

    fn fingerprint(&self) -> String {
        self.inner.fingerprint().to_string()
    }
}

#[async_trait]
impl<S: FileStore> FileTransferService for FileTransferServerAdapter<S> {
    async fn init_upload(
        &self,
        ctx: &RequestContext,
        channel_id: i64,
        folder: &str,
        name: &str,
        size: i64,
        uploader: &str,
        uploader_quota_mb: i64,
    ) -> Result<(String, String), FileTransferServiceError> {
        self.require_guard()?;
        self.inner
            .init_upload(
                ctx,
                channel_id,
                folder,
                name,
                size,
                uploader,
                uploader_quota_mb,
            )
            .await
            .map_err(FileTransferServiceError::from)
    }

    fn supports_resumable_upload(&self) -> bool {
        true
    }

    async fn init_resumable_upload(
        &self,
        ctx: &RequestContext,
        channel_id: i64,
        folder: &str,
        name: &str,
        size: i64,
        uploader: &str,
        uploader_quota_mb: i64,
        sha256: &str,
    ) -> Result<(String, String, i64, bool), FileTransferServiceError> {
        self.require_guard()?;
        self.inner
            .init_resumable_upload(
                ctx,
                channel_id,
                folder,
                name,
                size,
                uploader,
                uploader_quota_mb,
                sha256,
            )
            .await
            .map_err(FileTransferServiceError::from)
    }

    async fn init_download(
        &self,
        ctx: &RequestContext,
        channel_id: i64,
        folder: &str,
        name: &str,
    ) -> Result<(String, String), FileTransferServiceError> {
        self.require_guard()?;
        self.inner
            .init_download(ctx, channel_id, folder, name)
            .await
            .map_err(FileTransferServiceError::from)
    }

    async fn list_files(
        &self,
        channel_id: i64,
        folder: &str,
    ) -> Result<Vec<FileRecord>, FileTransferServiceError> {
        self.inner
            .list_files(channel_id, folder)
            .await
            .map_err(FileTransferServiceError::from)
    }

    async fn list_file_folders(
        &self,
        channel_id: i64,
    ) -> Result<Vec<String>, FileTransferServiceError> {
        self.inner
            .list_file_folders(channel_id)
            .await
            .map_err(FileTransferServiceError::from)
    }

    async fn list_file_versions(
        &self,
        channel_id: i64,
        folder: &str,
        name: &str,
    ) -> Result<Vec<FileRecord>, FileTransferServiceError> {
        self.inner
            .list_file_versions(channel_id, folder, name)
            .await
            .map_err(FileTransferServiceError::from)
    }

    async fn get_file(
        &self,
        channel_id: i64,
        folder: &str,
        name: &str,
    ) -> Result<Option<FileRecord>, FileTransferServiceError> {
        match self.inner.get_file(channel_id, folder, name).await {
            Ok(rec) => Ok(Some(rec)),
            Err(err) if err.is_file_not_found() => Ok(None),
            Err(err) => Err(FileTransferServiceError::from(err)),
        }
    }

    async fn delete_file(
        &self,
        ctx: &RequestContext,
        channel_id: i64,
        folder: &str,
        name: &str,
    ) -> Result<(), FileTransferServiceError> {
        self.require_guard()?;
        self.inner
            .delete_file(ctx, channel_id, folder, name)
            .await
            .map_err(FileTransferServiceError::from)
    }

    async fn delete_folder(
        &self,
        channel_id: i64,
        folder: &str,
    ) -> Result<(), FileTransferServiceError> {
        self.require_guard()?;
        self.inner
            .delete_folder(channel_id, folder)
            .await
            .map_err(FileTransferServiceError::from)
    }

    async fn move_file(
        &self,
        ctx: &RequestContext,
        channel_id: i64,
        folder: &str,
        name: &str,
        new_channel_id: i64,
        new_folder: &str,
        new_name: &str,
    ) -> Result<(), FileTransferServiceError> {
        self.require_guard()?;
        self.inner
            .move_file(
                ctx,
                channel_id,
                folder,
                name,
                new_channel_id,
                new_folder,
                new_name,
            )
            .await
            .map_err(FileTransferServiceError::from)
    }

    async fn channel_quota(&self, channel_id: i64) -> Result<(i64, i64), FileTransferServiceError> {
        self.inner
            .channel_quota(channel_id)
            .await
            .map_err(FileTransferServiceError::from)
    }

    async fn create_link(
        &self,
        ctx: &RequestContext,
        channel_id: i64,
        folder: &str,
        name: &str,
    ) -> Result<(String, SystemTime), FileTransferServiceError> {
        self.require_guard()?;
        self.inner
            .create_link(ctx, channel_id, folder, name)
            .await
            .map_err(FileTransferServiceError::from)
    }

    async fn revoke_transfers(&self, allowed: TransferKeepPredicate) {
        self.inner
            .revoke_transfers(move |p, scope, dir| allowed(p, scope, dir))
            .await;
    }

    fn port(&self) -> u16 {
        self.inner.port()
    }

    fn fingerprint(&self) -> String {
        self.inner.fingerprint().to_string()
    }
}

/// Parses a `host:port` listen address and rejects port `0` (`portFromAddress`
/// in `files.go`).
pub fn parse_file_listen_port(address: &str) -> Result<u16, String> {
    let port = parse_listen_port(address)?;
    if port == 0 {
        return Err(format!("listen address {address:?} has no fixed port"));
    }
    Ok(port)
}

/// Maps a transfer direction (`"upload"` / `"download"`) to its required role
/// capability (`fileCapability` in `role_files.go`).
#[must_use]
pub fn file_capability(direction: &str) -> Option<Capability> {
    match direction {
        "upload" => Some(Capability::UPLOAD_FILES),
        "download" => Some(Capability::DOWNLOAD_FILES),
        _ => None,
    }
}

/// Converts store [`FileRecord`]s to wire [`FileEntry`] values (`fileEntries`
/// in `files.go`).
#[must_use]
pub fn file_entries(files: Vec<FileRecord>) -> Vec<FileEntry> {
    files
        .into_iter()
        .map(|rec| FileEntry {
            name: rec.name,
            folder: rec.folder,
            size: rec.size,
            sha256: rec.sha256,
            uploader: rec.uploader,
            uploaded_at: Time::from_unix(
                rec.uploaded_at.unix_timestamp(),
                i64::from(rec.uploaded_at.nanosecond()),
            ),
            encrypted: rec.encrypted,
        })
        .collect()
}

/// Builds a [`RequestContext`] carrying the authenticated session principal and
/// evaluated `ManageFiles` right for `scope` (`roleFileContext` in `role_files.go`).
#[must_use]
pub fn role_file_context(evaluator: &RoleEvaluator, client: &Client, scope: i64) -> RequestContext {
    let manage_others = evaluator
        .evaluate(client.user_id(), scope, &Capability::MANAGE_FILES)
        .allowed;
    RequestContext::new()
        .with_principal(Principal {
            user_id: client.user_id(),
            session_id: client.id(),
        })
        .with_mutation_rights(scope, client.unique_id(), manage_others)
}

/// Sends `MsgFileMutationSaved` when `requested` is true (`acknowledgeFile` in
/// `file_ack.go`).
pub async fn acknowledge_file(
    server: &TcpServer,
    client: &Client,
    requested: bool,
    mut result: FileMutationSaved,
) -> Result<(), DispatchError> {
    if !requested {
        return Ok(());
    }
    result.client_id = client.id();
    server
        .write_committed_reply(client, MSG_FILE_MUTATION_SAVED, &result)
        .await
}

/// Looks up the live, authenticated, non-rules-blocked client matching
/// `principal` (`roleTransferClient` in `role_files.go`).
#[must_use]
pub fn role_transfer_client(server: &TcpServer, principal: &Principal) -> Option<Arc<Client>> {
    let client = server.client_by_id(&principal.session_id)?;
    if !client.is_authed() || client.user_id() != principal.user_id || client.rules_blocked() {
        return None;
    }
    Some(client)
}

/// [`AccessGuard`] implementation bridging [`TcpServer`] + [`FilesAssetsExtension`]
/// into `noxa_filetransfer::Server::set_access_guard`.
///
/// Stores [`Weak`] references to break the `TcpServer -> FilesAssetsExtension ->
/// FileTransferServer -> RoleFileAccessGuard -> TcpServer` ownership cycle.
pub struct RoleFileAccessGuard {
    server: Weak<TcpServer>,
    extension: Weak<FilesAssetsExtension>,
}

impl RoleFileAccessGuard {
    #[must_use]
    pub fn new(server: Arc<TcpServer>, extension: Arc<FilesAssetsExtension>) -> Self {
        Self {
            server: Arc::downgrade(&server),
            extension: Arc::downgrade(&extension),
        }
    }
}

impl AccessGuard for RoleFileAccessGuard {
    fn authorize<'a>(
        &'a self,
        ctx: RequestContext,
        principal: Principal,
        scope: i64,
        direction: &'a str,
        effect: GuardEffect<'a>,
    ) -> BoxFuture<'a, Result<(), FtError>> {
        Box::pin(async move {
            let (Some(server), Some(extension)) = (self.server.upgrade(), self.extension.upgrade())
            else {
                return Err(FtError::AccessRevoked);
            };
            extension
                .guard_role_file_transfer(&server, ctx, &principal, scope, direction, effect)
                .await
        })
    }
}

impl FilesAssetsExtension {
    async fn audit_in_channels(
        server: &TcpServer,
        actor: &str,
        action: &str,
        target: &str,
        detail: &str,
        channel_ids: &[i64],
    ) {
        if let Some(store) = server.deps.audit.as_ref() {
            audit_with_detail(store, actor, action, target, detail, channel_ids).await;
        }
    }

    async fn conversation_member(&self, uid: &str, group: &str) -> bool {
        let Some(store) = self.conversation_store.as_ref() else {
            return false;
        };
        let req = ConversationRequest {
            action: "get".to_string(),
            id: group.to_string(),
            ..Default::default()
        };
        let Ok(res) = store.read_conversations(uid, &req).await else {
            return false;
        };
        let Some(conv) = res.conversations.into_iter().find(|c| c.id == group) else {
            return false;
        };
        conv.member(uid).is_some_and(|m| !m.pending)
    }

    /// Authorizes an upload, download, or delete targeting a reserved
    /// `private-groups/<uuid>` folder (`authorizeConversationFile`).
    pub async fn authorize_conversation_file(
        &self,
        uid: &str,
        folder: &str,
        direction: &str,
        name: &str,
    ) -> Result<(), &'static str> {
        let Some(group) = conversation_folder_id(folder) else {
            return Err(ERR_CONVERSATION_FILE_DENIED);
        };
        if direction == "upload" && !valid_conversation_attachment_name(name) {
            return Err(ERR_CONVERSATION_FILE_DENIED);
        }
        let epoch = self.conversation_files.epoch();
        if !self.conversation_member(uid, group).await {
            self.conversation_files.forget(uid, group);
            return Err(ERR_CONVERSATION_FILE_DENIED);
        }
        self.conversation_files
            .grant(uid, group, Instant::now(), epoch);
        Ok(())
    }

    /// Re-validates private-group membership while bytes move on the
    /// file-transfer data port (`guardConversationTransfer`).
    pub async fn guard_conversation_transfer(
        &self,
        ctx: &RequestContext,
        client: &Client,
        scope: i64,
    ) -> Result<(), FtError> {
        if scope != 0 {
            return Ok(());
        }
        let Some(folder) = ctx.transfer_folder() else {
            return Err(FtError::AccessRevoked);
        };
        if !conversation_folder_reserved(scope, folder) {
            return Ok(());
        }
        let Some(group) = conversation_folder_id(folder) else {
            return Err(FtError::AccessRevoked);
        };
        let uid = client.unique_id();
        let now = Instant::now();
        if self.conversation_files.cached(&uid, group, now) {
            return Ok(());
        }
        let epoch = self.conversation_files.epoch();
        if !self.conversation_member(&uid, group).await {
            return Err(FtError::AccessRevoked);
        }
        self.conversation_files.grant(&uid, group, now, epoch);
        Ok(())
    }

    async fn conversation_file_delete_allowed(
        &self,
        evaluator: &RoleEvaluator,
        client: &Client,
        scope: i64,
        folder: &str,
        name: &str,
    ) -> Result<(), &'static str> {
        if conversation_folder_id(folder).is_none() {
            return Err(ERR_CONVERSATION_FILE_DENIED);
        }
        if evaluator
            .evaluate(client.user_id(), scope, &Capability::MANAGE_FILES)
            .allowed
        {
            return Ok(());
        }
        self.authorize_conversation_file(&client.unique_id(), folder, "delete", name)
            .await
    }

    /// Gates delete/rename/link: holders of `ManageFiles` or the file's
    /// original uploader may proceed (`fileManageAllowed` in `files.go`).
    async fn file_manage_allowed(
        ft: &Arc<dyn FileTransferService>,
        evaluator: &RoleEvaluator,
        client: &Client,
        channel_id: i64,
        folder: &str,
        name: &str,
    ) -> Result<(), String> {
        if evaluator
            .evaluate(client.user_id(), channel_id, &Capability::MANAGE_FILES)
            .allowed
        {
            return Ok(());
        }
        let rec = ft
            .get_file(channel_id, folder, name)
            .await
            .map_err(|_| "checking file owner failed".to_string())?;
        let Some(rec) = rec else {
            return Err("file not found".to_string());
        };
        if rec.uploader == client.unique_id() {
            return Ok(());
        }
        Err("permission denied".to_string())
    }

    /// Authorizes one bounded data-port file transfer effect under the client's
    /// role-action lock (`guardRoleFileTransfer` in `role_files.go`).
    pub async fn guard_role_file_transfer<'a>(
        &self,
        server: &TcpServer,
        ctx: RequestContext,
        principal: &Principal,
        scope: i64,
        direction: &str,
        effect: GuardEffect<'a>,
    ) -> Result<(), FtError> {
        if server.deps.authority.is_none() {
            return Err(FtError::AccessRevoked);
        }
        let Some(cap) = file_capability(direction) else {
            return Err(FtError::AccessRevoked);
        };
        let Some(client) = role_transfer_client(server, principal) else {
            return Err(FtError::AccessRevoked);
        };
        let _role_guard = client.lock_role_request().await;
        let evaluator = server
            .require_role_access(&client, scope, &cap)
            .map_err(|_| FtError::AccessRevoked)?;
        let Some(current) = role_transfer_client(server, principal) else {
            return Err(FtError::AccessRevoked);
        };
        if !Arc::ptr_eq(&current, &client) {
            return Err(FtError::AccessRevoked);
        }
        let Some(state) = server.deps.state.as_ref() else {
            return Err(FtError::AccessRevoked);
        };
        if scope < 0 {
            return Err(FtError::AccessRevoked);
        }
        if scope > 0 && state.get_channel(scope).is_none() {
            return Err(FtError::AccessRevoked);
        }
        self.guard_conversation_transfer(&ctx, &client, scope)
            .await?;
        let mut next_ctx = role_file_context(&evaluator, &client, scope);
        next_ctx.transfer_folder = ctx.transfer_folder;
        effect(next_ctx).await
    }

    /// Revokes transfers that no longer satisfy the updated role policy
    /// (`reconcileRoleFiles` in `role_files.go`).
    pub async fn reconcile_role_files(&self, server: &Arc<TcpServer>, after: Arc<RoleEvaluator>) {
        let Some(ft) = self.file_transfer.as_ref() else {
            return;
        };
        let srv = Arc::clone(server);
        ft.revoke_transfers(Box::new(move |p, scope, direction| {
            let Some(cap) = file_capability(direction) else {
                return false;
            };
            role_transfer_client(&srv, p).is_some()
                && after.evaluate(p.user_id, scope, &cap).allowed
        }))
        .await;
    }

    /// Revokes transfers belonging to a disconnecting session.
    pub async fn revoke_disconnected_session(&self, session_id: String) {
        let Some(ft) = self.file_transfer.as_ref() else {
            return;
        };
        ft.revoke_transfers(Box::new(move |p, _scope, _direction| {
            p.session_id != session_id
        }))
        .await;
    }

    /// Handles `MsgFileTransferInit` (`handleFileTransferInit` + `roleFileTransferInit`).
    pub async fn handle_file_transfer_init(
        &self,
        server: &TcpServer,
        client: &Client,
        origin: MessageType,
        frame: &Frame,
    ) -> Result<(), DispatchError> {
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
        let Some(ft) = self.file_transfer.as_ref() else {
            return server
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_UNAVAILABLE,
                    "file transfer backend unavailable",
                )
                .await;
        };
        let Some(capability) = file_capability(&msg.direction) else {
            return server
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_MALFORMED,
                    "direction must be upload or download",
                )
                .await;
        };

        let _role_guard = client.lock_role_request().await;
        let evaluator = match server.require_role_access(client, msg.channel_id, &capability) {
            Ok(e) => e,
            Err(err) => return server.send_role_error(client, origin, err).await,
        };
        if client.rules_blocked() || msg.channel_id < 0 {
            return server
                .send_role_error(client, origin, AuthzError::RoleForbidden)
                .await;
        }
        let Some(state) = server.deps.state.as_ref() else {
            return server
                .send_role_error(client, origin, AuthzError::RoleForbidden)
                .await;
        };
        if msg.channel_id > 0 && state.get_channel(msg.channel_id).is_none() {
            return server
                .send_role_error(client, origin, AuthzError::RoleForbidden)
                .await;
        }
        if conversation_folder_reserved(msg.channel_id, &msg.folder)
            && let Err(reason) = self
                .authorize_conversation_file(
                    &client.unique_id(),
                    &msg.folder,
                    &msg.direction,
                    &msg.name,
                )
                .await
        {
            return server
                .send_error_for(client, origin, ERR_CODE_PERMISSION_DENIED, reason)
                .await;
        }

        let req_ctx = role_file_context(&evaluator, client, msg.channel_id)
            .with_transfer_folder(msg.folder.clone());
        let uploader_quota_mb = server
            .cfg
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .file_user_quota_mb;
        let uid = client.unique_id();

        let (transfer_id, token, resume_offset, resumable) = if msg.direction == "upload" {
            // An ephemeral guest's unique ID is new on every login, so a
            // partial it left could never be resumed.
            let res = if ft.supports_resumable_upload()
                && !msg.sha256.is_empty()
                && !uid.starts_with("guest:")
            {
                ft.init_resumable_upload(
                    &req_ctx,
                    msg.channel_id,
                    &msg.folder,
                    &msg.name,
                    msg.size,
                    &uid,
                    uploader_quota_mb,
                    &msg.sha256,
                )
                .await
            } else {
                ft.init_upload(
                    &req_ctx,
                    msg.channel_id,
                    &msg.folder,
                    &msg.name,
                    msg.size,
                    &uid,
                    uploader_quota_mb,
                )
                .await
                .map(|(id, tok)| (id, tok, 0, false))
            };
            match res {
                Ok(v) => v,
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
            }
        } else {
            match ft
                .init_download(&req_ctx, msg.channel_id, &msg.folder, &msg.name)
                .await
            {
                Ok((id, tok)) => (id, tok, 0, false),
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
            }
        };

        let fingerprint = ft.fingerprint();
        server
            .write_message(
                client,
                MSG_FILE_TRANSFER_INIT_RESPONSE,
                &FileTransferInitResponse {
                    transfer_id,
                    token,
                    port: i64::from(ft.port()),
                    tls: !fingerprint.is_empty(),
                    tls_fingerprint: fingerprint,
                    resumable,
                    resume_offset,
                },
            )
            .await
    }

    /// Handles `MsgFileList` (`handleFileList` in `files.go`).
    pub async fn handle_file_list(
        &self,
        server: &TcpServer,
        client: &Client,
        origin: MessageType,
        frame: &Frame,
    ) -> Result<(), DispatchError> {
        let msg = match decode::<FileList>(Some(frame)) {
            Ok(m) => m,
            Err(err) => {
                return server
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_MALFORMED,
                        &format!("malformed file_list: {err}"),
                    )
                    .await;
            }
        };
        let Some(ft) = self.file_transfer.as_ref() else {
            return server
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_UNAVAILABLE,
                    "file transfer backend unavailable",
                )
                .await;
        };
        if msg.folder.is_empty() && !msg.path.is_empty() && msg.path != "/" {
            return server
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_MALFORMED,
                    "legacy path field supports only empty or /",
                )
                .await;
        }

        let _role_guard = client.lock_role_request().await;
        if let Err(err) =
            server.require_role_access(client, msg.channel_id, &Capability::DOWNLOAD_FILES)
        {
            return server.send_role_error(client, origin, err).await;
        }
        if conversation_folder_reserved(msg.channel_id, &msg.folder) {
            return server
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_PERMISSION_DENIED,
                    ERR_CONVERSATION_FILE_DENIED,
                )
                .await;
        }
        let Ok(files) = ft.list_files(msg.channel_id, &msg.folder).await else {
            return server
                .send_error_for(client, origin, ERR_CODE_UNAVAILABLE, "listing files failed")
                .await;
        };
        let Ok(folders) = ft.list_file_folders(msg.channel_id).await else {
            return server
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_UNAVAILABLE,
                    "listing folders failed",
                )
                .await;
        };
        let folders = filter_conversation_folders(msg.channel_id, folders);
        let Ok((used_bytes, quota_bytes)) = ft.channel_quota(msg.channel_id).await else {
            return server
                .send_error_for(client, origin, ERR_CODE_UNAVAILABLE, "reading quota failed")
                .await;
        };
        let visible = hide_foreign_sealed_files(msg.channel_id, &client.unique_id(), files);
        server
            .write_message(
                client,
                MSG_FILE_LIST_RESPONSE,
                &FileListResponse {
                    entries: file_entries(visible),
                    folders,
                    used_bytes,
                    quota_bytes,
                },
            )
            .await
    }

    /// Handles `MsgFileDelete` (`handleFileDelete` in `files.go`).
    pub async fn handle_file_delete(
        &self,
        server: &TcpServer,
        client: &Client,
        origin: MessageType,
        frame: &Frame,
    ) -> Result<(), DispatchError> {
        let msg = match decode::<FileDelete>(Some(frame)) {
            Ok(m) => m,
            Err(err) => {
                return server
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_MALFORMED,
                        &format!("malformed file_delete: {err}"),
                    )
                    .await;
            }
        };
        if msg.ack_requested && (msg.channel_id < 0 || msg.name.is_empty()) {
            return server
                .send_error_for(client, origin, ERR_CODE_MALFORMED, "invalid file mutation")
                .await;
        }
        let Some(ft) = self.file_transfer.as_ref() else {
            return server
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_UNAVAILABLE,
                    "file transfer backend unavailable",
                )
                .await;
        };

        let _role_guard = client.lock_role_request().await;
        let evaluator =
            match server.require_role_access(client, msg.channel_id, &Capability::VIEW_CHANNEL) {
                Ok(e) => e,
                Err(err) => return server.send_role_error(client, origin, err).await,
            };
        if conversation_folder_reserved(msg.channel_id, &msg.folder)
            && self
                .conversation_file_delete_allowed(
                    &evaluator,
                    client,
                    msg.channel_id,
                    &msg.folder,
                    &msg.name,
                )
                .await
                .is_err()
        {
            return server
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_PERMISSION_DENIED,
                    ERR_CONVERSATION_FILE_DENIED,
                )
                .await;
        }
        if let Err(err) = Self::file_manage_allowed(
            ft,
            &evaluator,
            client,
            msg.channel_id,
            &msg.folder,
            &msg.name,
        )
        .await
        {
            return server
                .send_error_for(client, origin, ERR_CODE_PERMISSION_DENIED, &err)
                .await;
        }

        let req_ctx = role_file_context(&evaluator, client, msg.channel_id)
            .with_transfer_folder(msg.folder.clone());
        if let Err(err) = ft
            .delete_file(&req_ctx, msg.channel_id, &msg.folder, &msg.name)
            .await
        {
            return server
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_NOT_FOUND,
                    &format!("delete failed: {err}"),
                )
                .await;
        }
        let target = format!("{}:{}/{}", msg.channel_id, msg.folder, msg.name);
        Self::audit_in_channels(
            server,
            &client.unique_id(),
            "file_delete",
            &target,
            "",
            &[msg.channel_id],
        )
        .await;
        acknowledge_file(
            server,
            client,
            msg.ack_requested,
            FileMutationSaved {
                operation: MSG_FILE_DELETE,
                channel_id: msg.channel_id,
                folder: msg.folder,
                name: msg.name,
                ..Default::default()
            },
        )
        .await
    }

    /// Handles `MsgFileRename` (`handleFileRename` in `files.go`).
    pub async fn handle_file_rename(
        &self,
        server: &TcpServer,
        client: &Client,
        origin: MessageType,
        frame: &Frame,
    ) -> Result<(), DispatchError> {
        let msg = match decode::<FileRename>(Some(frame)) {
            Ok(m) => m,
            Err(err) => {
                return server
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_MALFORMED,
                        &format!("malformed file_rename: {err}"),
                    )
                    .await;
            }
        };
        if msg.ack_requested
            && (msg.channel_id < 0 || msg.new_channel_id < 0 || msg.name.is_empty())
        {
            return server
                .send_error_for(client, origin, ERR_CODE_MALFORMED, "invalid file mutation")
                .await;
        }
        let Some(ft) = self.file_transfer.as_ref() else {
            return server
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_UNAVAILABLE,
                    "file transfer backend unavailable",
                )
                .await;
        };
        if msg.new_name.is_empty() {
            return server
                .send_error_for(client, origin, ERR_CODE_MALFORMED, "new_name is required")
                .await;
        }

        let _role_guard = client.lock_role_request().await;
        let evaluator =
            match server.require_role_access(client, msg.channel_id, &Capability::VIEW_CHANNEL) {
                Ok(e) => e,
                Err(err) => return server.send_role_error(client, origin, err).await,
            };
        let target = if msg.new_channel_id == 0 {
            msg.channel_id
        } else {
            msg.new_channel_id
        };
        // Group files may neither be moved out of nor planted into a group folder.
        if conversation_folder_reserved(msg.channel_id, &msg.folder)
            || conversation_folder_reserved(target, &msg.new_folder)
        {
            return server
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_PERMISSION_DENIED,
                    ERR_CONVERSATION_FILE_DENIED,
                )
                .await;
        }
        if let Err(err) = Self::file_manage_allowed(
            ft,
            &evaluator,
            client,
            msg.channel_id,
            &msg.folder,
            &msg.name,
        )
        .await
        {
            return server
                .send_error_for(client, origin, ERR_CODE_PERMISSION_DENIED, &err)
                .await;
        }
        if target != msg.channel_id {
            if !evaluator
                .evaluate(
                    client.user_id(),
                    msg.channel_id,
                    &Capability::DOWNLOAD_FILES,
                )
                .allowed
            {
                return server
                    .send_role_error(client, origin, AuthzError::RoleForbidden)
                    .await;
            }
            if !evaluator
                .evaluate(client.user_id(), target, &Capability::UPLOAD_FILES)
                .allowed
            {
                return server
                    .send_role_error(client, origin, AuthzError::RoleForbidden)
                    .await;
            }
            let Some(state) = server.deps.state.as_ref() else {
                return server
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_UNAVAILABLE,
                        "state backend unavailable",
                    )
                    .await;
            };
            if state.get_channel(target).is_none() {
                return server
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_NOT_FOUND,
                        "target channel not found",
                    )
                    .await;
            }
        }

        let req_ctx = role_file_context(&evaluator, client, msg.channel_id)
            .with_transfer_folder(msg.folder.clone());
        if let Err(err) = ft
            .move_file(
                &req_ctx,
                msg.channel_id,
                &msg.folder,
                &msg.name,
                target,
                &msg.new_folder,
                &msg.new_name,
            )
            .await
        {
            return server
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_NOT_FOUND,
                    &format!("rename failed: {err}"),
                )
                .await;
        }
        let src_label = format!("{}:{}/{}", msg.channel_id, msg.folder, msg.name);
        let dst_label = format!("to {}:{}/{}", target, msg.new_folder, msg.new_name);
        Self::audit_in_channels(
            server,
            &client.unique_id(),
            "file_rename",
            &src_label,
            &dst_label,
            &[msg.channel_id, target],
        )
        .await;
        acknowledge_file(
            server,
            client,
            msg.ack_requested,
            FileMutationSaved {
                operation: MSG_FILE_RENAME,
                channel_id: msg.channel_id,
                folder: msg.folder,
                name: msg.name,
                new_channel_id: msg.new_channel_id,
                new_folder: msg.new_folder,
                new_name: msg.new_name,
                ..Default::default()
            },
        )
        .await
    }

    /// Handles `MsgFileVersions` (`handleFileVersions` in `files.go`).
    pub async fn handle_file_versions(
        &self,
        server: &TcpServer,
        client: &Client,
        origin: MessageType,
        frame: &Frame,
    ) -> Result<(), DispatchError> {
        let msg = match decode::<FileVersions>(Some(frame)) {
            Ok(m) => m,
            Err(err) => {
                return server
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_MALFORMED,
                        &format!("malformed file_versions: {err}"),
                    )
                    .await;
            }
        };
        let Some(ft) = self.file_transfer.as_ref() else {
            return server
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_UNAVAILABLE,
                    "file transfer backend unavailable",
                )
                .await;
        };

        let _role_guard = client.lock_role_request().await;
        if let Err(err) =
            server.require_role_access(client, msg.channel_id, &Capability::DOWNLOAD_FILES)
        {
            return server.send_role_error(client, origin, err).await;
        }
        if conversation_folder_reserved(msg.channel_id, &msg.folder) {
            return server
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_PERMISSION_DENIED,
                    ERR_CONVERSATION_FILE_DENIED,
                )
                .await;
        }
        let Ok(files) = ft
            .list_file_versions(msg.channel_id, &msg.folder, &msg.name)
            .await
        else {
            return server
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_UNAVAILABLE,
                    "listing versions failed",
                )
                .await;
        };
        let visible = hide_foreign_sealed_files(msg.channel_id, &client.unique_id(), files);
        server
            .write_message(
                client,
                MSG_FILE_VERSIONS_RESPONSE,
                &FileVersionsResponse {
                    entries: file_entries(visible),
                },
            )
            .await
    }

    /// Handles `MsgFileLink` (`handleFileLink` + `roleFileLink` + `fileLinkAllowed`).
    pub async fn handle_file_link(
        &self,
        server: &TcpServer,
        client: &Client,
        origin: MessageType,
        frame: &Frame,
    ) -> Result<(), DispatchError> {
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
        let Some(ft) = self.file_transfer.as_ref() else {
            return server
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_UNAVAILABLE,
                    "file transfer backend unavailable",
                )
                .await;
        };

        let _role_guard = client.lock_role_request().await;
        let evaluator =
            match server.require_role_access(client, msg.channel_id, &Capability::DOWNLOAD_FILES) {
                Ok(e) => e,
                Err(err) => return server.send_role_error(client, origin, err).await,
            };
        // Bearer links bypass session authorization on the HTTP path, so a
        // private-group file can never be published through one.
        if client.rules_blocked() || conversation_folder_reserved(msg.channel_id, &msg.folder) {
            return server
                .send_role_error(client, origin, AuthzError::RoleForbidden)
                .await;
        }
        if Self::file_manage_allowed(
            ft,
            &evaluator,
            client,
            msg.channel_id,
            &msg.folder,
            &msg.name,
        )
        .await
        .is_err()
        {
            return server
                .send_role_error(client, origin, AuthzError::RoleForbidden)
                .await;
        }

        let (download_public_origin, health_tls_enabled, health_addr) = {
            let cfg = server.cfg.read().unwrap_or_else(|e| e.into_inner());
            (
                cfg.download_public_origin.clone(),
                cfg.health_tls_enabled,
                cfg.health_addr.clone(),
            )
        };
        let public_origin = if !download_public_origin.is_empty() {
            match validate_https_origin(&download_public_origin) {
                Ok(valid) => valid,
                Err(_) => {
                    return server
                        .send_error_for(
                            client,
                            origin,
                            ERR_CODE_UNAVAILABLE,
                            "download links require a valid HTTPS origin",
                        )
                        .await;
                }
            }
        } else if !health_tls_enabled {
            return server
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_UNAVAILABLE,
                    "download links require HTTPS; use the secure client download or ask the administrator to configure HTTPS",
                )
                .await;
        } else {
            String::new()
        };

        let port = match parse_file_listen_port(&health_addr) {
            Ok(p) => p,
            Err(err) => {
                tracing::warn!(addr = %health_addr, error = %err, "invalid health address for download link");
                return server
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_UNAVAILABLE,
                        "download links are unavailable",
                    )
                    .await;
            }
        };

        let req_ctx = role_file_context(&evaluator, client, msg.channel_id)
            .with_transfer_folder(msg.folder.clone());
        let (token, expires) = match ft
            .create_link(&req_ctx, msg.channel_id, &msg.folder, &msg.name)
            .await
        {
            Ok(v) => v,
            Err(err) => {
                return server
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_NOT_FOUND,
                        &format!("link failed: {err}"),
                    )
                    .await;
            }
        };
        let target = format!("{}:{}/{}", msg.channel_id, msg.folder, msg.name);
        Self::audit_in_channels(
            server,
            &client.unique_id(),
            "file_link",
            &target,
            "",
            &[msg.channel_id],
        )
        .await;
        let expires_at = expires
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        server
            .write_message(
                client,
                MSG_FILE_LINK_RESPONSE,
                &FileLinkResponse {
                    path: format!("/dl/{token}"),
                    scheme: "https".to_string(),
                    public_origin,
                    health_port: i64::from(port),
                    expires_at,
                    session_bound: true,
                },
            )
            .await
    }
}
