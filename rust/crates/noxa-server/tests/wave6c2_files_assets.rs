//! Comprehensive integration & security tests for Phase 6 Wave 6C-2
//! (Files, File Acks, Role File Guards, Confined Asset Storage, Static &
//! Animated Avatar Validation, Avatar Caching/Pruning, Asset Chunks/Acks,
//! Channel Icons, Server Banner/Icon, and Link Preview Dispatch).

use std::collections::{HashMap, HashSet};
use std::fs;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use image::codecs::gif::GifEncoder;
use image::codecs::jpeg::JpegEncoder;
use image::codecs::png::PngEncoder;
use image::{ExtendedColorType, Frame as ImgFrame, ImageEncoder, Rgba, RgbaImage};
use noxa_auth::{Ban, User};
use noxa_authorization::{
    Capability, ChannelPolicy, OverrideEffect, Role, RoleOverride, RolePolicy,
};
use noxa_broadcast::{Broadcaster, Observers};
use noxa_channels::ChannelManager;
use noxa_config::Config;
use noxa_filetransfer::{
    Config as FtConfig, DigestMsg, Error as FtError, FRAME_CHUNK, FRAME_DIGEST, FRAME_INIT,
    FRAME_STATUS, FileStore, InitMsg, Principal, RequestContext, Server as FtServer, StatusMsg,
    decode_json as ft_decode_json, read_frame_async as ft_read_frame, sha256_hex,
    write_frame_async as ft_write_frame, write_json_async as ft_write_json,
};
use noxa_linkpreview::{
    HttpRequest, HttpResponse, Service as LinkPreviewService, Transport, TransportFuture,
};
use noxa_netproto::{
    ASSET_CHUNK_SIZE, AUTHORIZATION_MODEL_ROLES_V1, AssetChunk, AssetChunkRequest,
    AssetMutationSaved, AuthResponse, Authenticate, AvatarData, AvatarGet, AvatarSet,
    CAPABILITY_CONVERSATION_ACTIVITY, CAPABILITY_LINK_PREVIEW, ChannelIconData, ChannelIconGet,
    ChannelIconSet, Conversation, ConversationMember, ConversationRequest, ConversationResult,
    Error as WireError, FileDelete, FileLink, FileLinkResponse, FileList, FileListResponse,
    FileMutationSaved, FileRename, FileTransferInit, FileTransferInitResponse, FileVersions,
    FileVersionsResponse, Frame, LinkPreviewRequest, LinkPreviewResult, MSG_AUTHENTICATE,
    MSG_AVATAR_GET, MSG_AVATAR_SET, MSG_CHANNEL_ICON_GET, MSG_CHANNEL_ICON_SET,
    MSG_CONVERSATION_REQUEST, MSG_CONVERSATION_RESULT, MSG_ERROR, MSG_FILE_DELETE, MSG_FILE_LINK,
    MSG_FILE_LINK_RESPONSE, MSG_FILE_LIST, MSG_FILE_LIST_RESPONSE, MSG_FILE_MUTATION_SAVED,
    MSG_FILE_RENAME, MSG_FILE_TRANSFER_INIT, MSG_FILE_TRANSFER_INIT_RESPONSE, MSG_FILE_VERSIONS,
    MSG_FILE_VERSIONS_RESPONSE, MSG_LINK_PREVIEW_REQUEST, MSG_LINK_PREVIEW_RESULT, MSG_PING,
    MSG_ROLE_CHANNEL_ICON_SAVED, MSG_ROLE_CHANNEL_ICON_SET, MSG_SERVER_BANNER_GET,
    MSG_SERVER_BANNER_SET, MSG_SERVER_ICON_GET, MSG_SERVER_ICON_SET, MessageType,
    RoleChannelIconSaved, ServerBannerData, ServerBannerGet, ServerBannerSet, ServerIconData,
    ServerIconGet, ServerIconSet, WireEncode, decode, encode,
};
use noxa_server::{
    AVATAR_CHUNK_CACHE_SIZE, AVATAR_CHUNK_CACHE_TTL, AVATAR_PREVIOUS_DIR, AVATAR_PREVIOUS_TTL,
    AssetError, AssetStorage, AuditStore, AuthBackend, AvatarChunkCache, AvatarChunkEntry,
    BackendError, ChannelBackend, ChannelManagerBackend, ChatContentExtension, Client,
    CompositeExtensionDispatcher, ContentStoreError, ConversationStore, DecodeSlots, Deps,
    ERR_CODE_MALFORMED, ERR_CODE_NOT_FOUND, ERR_CODE_PERMISSION_DENIED, ERR_CODE_UNAVAILABLE,
    ExtensionDispatcher, ExternalConnInfo, FileTransferServerAdapter, FileTransferService,
    FileTransferServiceError, FilesAssetsExtension, MAX_AVATAR_FRAMES,
    MAX_CONCURRENT_IMAGE_DECODES, RoleFileAccessGuard, SessionRequestBudget, StaticRoleAuthority,
    TcpServer, TransferKeepPredicate, asset_modes_enforce_access, asset_reply,
    asset_storage_security_warnings, avatar_asset_base, avatar_sum, decode_avatar_image,
    decode_static_asset_image, discover_channel_icon_ids, inspect_asset_image,
    inspect_asset_image_with_slots, inspect_avatar_image, parse_file_listen_port,
    preflight_avatar_gif, preflight_avatar_webp, read_frame_limit_async, system_time_to_go,
    validate_asset_image, validate_image_for_directory, validate_static_image_container,
    webp_chunk, write_frame_async,
};
use noxa_state::{Channel, Client as StateClient, Manager as StateManager};
use noxa_store::{AuditEntry, FileRecord};
use time::OffsetDateTime;
use tokio::io::{DuplexStream, duplex};

// =========================================================================
// Test Helpers & Fixtures
// =========================================================================

fn temp_dir(label: &str) -> PathBuf {
    let mut rnd = [0u8; 8];
    getrandom::fill(&mut rnd).expect("random");
    let dir = std::env::temp_dir().join(format!("noxa-w6c2-{label}-{}", hex::encode(rnd)));
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(label: &str) -> Self {
        Self(temp_dir(label))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn tiny_png() -> Vec<u8> {
    let mut buf = Vec::new();
    let enc = PngEncoder::new(&mut buf);
    enc.write_image(&[255, 0, 0, 255], 1, 1, ExtendedColorType::Rgba8)
        .expect("encode png");
    buf
}

fn tiny_jpeg() -> Vec<u8> {
    let mut buf = Vec::new();
    let enc = JpegEncoder::new(&mut buf);
    enc.write_image(&[0x7f, 0x40, 0x20], 1, 1, ExtendedColorType::Rgb8)
        .expect("encode jpeg");
    buf
}

fn tiny_gif() -> Vec<u8> {
    let mut buf = Vec::new();
    {
        let mut enc = GifEncoder::new(&mut buf);
        let img = RgbaImage::from_pixel(1, 1, Rgba([0, 255, 0, 255]));
        enc.encode_frame(ImgFrame::new(img)).expect("encode gif");
    }
    buf
}

fn animated_gif() -> Vec<u8> {
    let mut buf = Vec::new();
    {
        let mut enc = GifEncoder::new(&mut buf);
        let f1 = RgbaImage::from_pixel(2, 2, Rgba([255, 0, 0, 255]));
        let f2 = RgbaImage::from_pixel(2, 2, Rgba([0, 0, 255, 255]));
        enc.encode_frame(ImgFrame::new(f1)).expect("frame 1");
        enc.encode_frame(ImgFrame::new(f2)).expect("frame 2");
    }
    buf
}

fn png_with_chunk(chunk_type: &[u8; 4], data: &[u8]) -> Vec<u8> {
    let base = tiny_png();
    let iend_pos = base.windows(4).rposition(|w| w == b"IEND").expect("IEND") - 4;
    let mut chunk = Vec::with_capacity(12 + data.len());
    chunk.extend_from_slice(&(data.len() as u32).to_be_bytes());
    chunk.extend_from_slice(chunk_type);
    chunk.extend_from_slice(data);
    // Compute IEEE CRC32 for valid chunk framing.
    let crc = crc32_ieee(&chunk[4..]);
    chunk.extend_from_slice(&crc.to_be_bytes());

    let mut out = Vec::with_capacity(base.len() + chunk.len());
    out.extend_from_slice(&base[..iend_pos]);
    out.extend_from_slice(&chunk);
    out.extend_from_slice(&base[iend_pos..]);
    out
}

fn crc32_ieee(bytes: &[u8]) -> u32 {
    let mut crc: u32 = 0xffff_ffff;
    for &b in bytes {
        crc ^= u32::from(b);
        for _ in 0..8 {
            if (crc & 1) != 0 {
                crc = (crc >> 1) ^ 0xedb8_8320;
            } else {
                crc >>= 1;
            }
        }
    }
    !crc
}

fn go_testdata_path(file: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../../internal/server/testdata")
        .join(file)
}

fn b64(data: &[u8]) -> String {
    BASE64_STANDARD.encode(data)
}

fn make_frame<T: WireEncode>(mt: MessageType, msg: &T) -> Frame {
    encode(mt, msg).expect("encode frame")
}

async fn read_one_frame(rx: &mut DuplexStream) -> Frame {
    tokio::time::timeout(Duration::from_secs(5), read_frame_limit_async(rx, 4 << 20))
        .await
        .expect("frame timeout")
        .expect("read frame")
}

fn make_client(
    server: &TcpServer,
    id: &str,
    uid: &str,
    user_id: i64,
) -> (Arc<Client>, DuplexStream) {
    let (server_w, client_r) = duplex(1024 * 1024);
    let client = Client::new(
        id.to_string(),
        "127.0.0.1:45000".to_string(),
        false,
        String::new(),
        "tcp",
        Some(Box::new(server_w)),
    );
    client.set_identity(uid, uid, user_id, false);
    if let Some(state) = server.deps().state.as_ref() {
        state.add_client(StateClient {
            client_id: id.to_string(),
            unique_id: uid.to_string(),
            user_id,
            nickname: uid.to_string(),
            ..Default::default()
        });
    }
    (client, client_r)
}

// =========================================================================
// Fakes for Wave 6C-2 Integration Tests
// =========================================================================

type AuditLogRow = (String, String, String, String, Vec<i64>);

#[derive(Default)]
struct FakeAudit {
    entries: Mutex<Vec<AuditLogRow>>,
}

#[async_trait]
impl AuditStore for FakeAudit {
    async fn audit_scoped(
        &self,
        actor: &str,
        action: &str,
        target: &str,
        detail: &str,
        channel_ids: &[i64],
    ) {
        self.entries.lock().unwrap().push((
            actor.to_string(),
            action.to_string(),
            target.to_string(),
            detail.to_string(),
            channel_ids.to_vec(),
        ));
    }

    async fn audit_list(
        &self,
        _before_id: i64,
        _limit: i64,
    ) -> Result<Vec<AuditEntry>, BackendError> {
        Ok(Vec::new())
    }
}

#[derive(Debug, Clone)]
struct RecordedUpload {
    channel_id: i64,
    folder: String,
    name: String,
    size: i64,
    uploader: String,
    quota_mb: i64,
    sha256: Option<String>,
}

#[derive(Debug, Clone)]
struct RecordedMove {
    from_channel: i64,
    from_folder: String,
    from_name: String,
    to_channel: i64,
    to_folder: String,
    to_name: String,
}

#[derive(Default)]
struct FakeFileTransfer {
    files: Mutex<Vec<FileRecord>>,
    uploads: Mutex<Vec<RecordedUpload>>,
    downloads: Mutex<Vec<(i64, String, String)>>,
    deleted: Mutex<Vec<(i64, String, String)>>,
    moved: Mutex<Vec<RecordedMove>>,
    revoked_checks: Mutex<Vec<bool>>,
    last_revoke_predicate: Mutex<Option<TransferKeepPredicate>>,
    fingerprint: Mutex<String>,
    fail_delete: Mutex<bool>,
    fail_move: Mutex<bool>,
}

#[async_trait]
impl FileTransferService for FakeFileTransfer {
    async fn init_upload(
        &self,
        _ctx: &RequestContext,
        channel_id: i64,
        folder: &str,
        name: &str,
        size: i64,
        uploader: &str,
        uploader_quota_mb: i64,
    ) -> Result<(String, String), FileTransferServiceError> {
        self.uploads.lock().unwrap().push(RecordedUpload {
            channel_id,
            folder: folder.to_string(),
            name: name.to_string(),
            size,
            uploader: uploader.to_string(),
            quota_mb: uploader_quota_mb,
            sha256: None,
        });
        Ok(("tid-1".to_string(), "tok-1".to_string()))
    }

    fn supports_resumable_upload(&self) -> bool {
        true
    }

    async fn init_resumable_upload(
        &self,
        _ctx: &RequestContext,
        channel_id: i64,
        folder: &str,
        name: &str,
        size: i64,
        uploader: &str,
        uploader_quota_mb: i64,
        sha256: &str,
    ) -> Result<(String, String, i64, bool), FileTransferServiceError> {
        self.uploads.lock().unwrap().push(RecordedUpload {
            channel_id,
            folder: folder.to_string(),
            name: name.to_string(),
            size,
            uploader: uploader.to_string(),
            quota_mb: uploader_quota_mb,
            sha256: Some(sha256.to_string()),
        });
        Ok(("tid-3".to_string(), "tok-3".to_string(), 7, true))
    }

    async fn init_download(
        &self,
        _ctx: &RequestContext,
        channel_id: i64,
        folder: &str,
        name: &str,
    ) -> Result<(String, String), FileTransferServiceError> {
        self.downloads
            .lock()
            .unwrap()
            .push((channel_id, folder.to_string(), name.to_string()));
        Ok(("tid-2".to_string(), "tok-2".to_string()))
    }

    async fn list_files(
        &self,
        channel_id: i64,
        folder: &str,
    ) -> Result<Vec<FileRecord>, FileTransferServiceError> {
        Ok(self
            .files
            .lock()
            .unwrap()
            .iter()
            .filter(|f| f.channel_id == channel_id && f.folder == folder)
            .cloned()
            .collect())
    }

    async fn list_file_folders(
        &self,
        channel_id: i64,
    ) -> Result<Vec<String>, FileTransferServiceError> {
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for f in self.files.lock().unwrap().iter() {
            if f.channel_id == channel_id && !f.folder.is_empty() && seen.insert(f.folder.clone()) {
                out.push(f.folder.clone());
            }
        }
        Ok(out)
    }

    async fn list_file_versions(
        &self,
        channel_id: i64,
        folder: &str,
        name: &str,
    ) -> Result<Vec<FileRecord>, FileTransferServiceError> {
        let prefix = format!("{name}.v");
        Ok(self
            .files
            .lock()
            .unwrap()
            .iter()
            .filter(|f| {
                f.channel_id == channel_id && f.folder == folder && f.name.starts_with(&prefix)
            })
            .cloned()
            .collect())
    }

    async fn get_file(
        &self,
        channel_id: i64,
        folder: &str,
        name: &str,
    ) -> Result<Option<FileRecord>, FileTransferServiceError> {
        Ok(self
            .files
            .lock()
            .unwrap()
            .iter()
            .find(|f| f.channel_id == channel_id && f.folder == folder && f.name == name)
            .cloned())
    }

    async fn delete_file(
        &self,
        _ctx: &RequestContext,
        channel_id: i64,
        folder: &str,
        name: &str,
    ) -> Result<(), FileTransferServiceError> {
        if *self.fail_delete.lock().unwrap() {
            return Err(FileTransferServiceError::Other(
                "delete backend failed".into(),
            ));
        }
        self.deleted
            .lock()
            .unwrap()
            .push((channel_id, folder.to_string(), name.to_string()));
        self.files
            .lock()
            .unwrap()
            .retain(|f| !(f.channel_id == channel_id && f.folder == folder && f.name == name));
        Ok(())
    }

    async fn delete_folder(
        &self,
        channel_id: i64,
        folder: &str,
    ) -> Result<(), FileTransferServiceError> {
        self.files
            .lock()
            .unwrap()
            .retain(|f| !(f.channel_id == channel_id && f.folder == folder));
        Ok(())
    }

    async fn move_file(
        &self,
        _ctx: &RequestContext,
        channel_id: i64,
        folder: &str,
        name: &str,
        new_channel_id: i64,
        new_folder: &str,
        new_name: &str,
    ) -> Result<(), FileTransferServiceError> {
        if *self.fail_move.lock().unwrap() {
            return Err(FileTransferServiceError::Other(
                "move backend failed".into(),
            ));
        }
        self.moved.lock().unwrap().push(RecordedMove {
            from_channel: channel_id,
            from_folder: folder.to_string(),
            from_name: name.to_string(),
            to_channel: new_channel_id,
            to_folder: new_folder.to_string(),
            to_name: new_name.to_string(),
        });
        for rec in self.files.lock().unwrap().iter_mut() {
            if rec.channel_id == channel_id && rec.folder == folder && rec.name == name {
                rec.channel_id = new_channel_id;
                rec.folder = new_folder.to_string();
                rec.name = new_name.to_string();
            }
        }
        Ok(())
    }

    async fn channel_quota(&self, channel_id: i64) -> Result<(i64, i64), FileTransferServiceError> {
        let used: i64 = self
            .files
            .lock()
            .unwrap()
            .iter()
            .filter(|f| f.channel_id == channel_id)
            .map(|f| f.size)
            .sum();
        Ok((used, 10 << 20))
    }

    async fn create_link(
        &self,
        _ctx: &RequestContext,
        _channel_id: i64,
        _folder: &str,
        _name: &str,
    ) -> Result<(String, SystemTime), FileTransferServiceError> {
        Ok((
            "deadbeef".to_string(),
            SystemTime::now() + Duration::from_secs(900),
        ))
    }

    async fn revoke_transfers(&self, allowed: TransferKeepPredicate) {
        self.revoked_checks.lock().unwrap().push(true);
        *self.last_revoke_predicate.lock().unwrap() = Some(allowed);
    }

    fn port(&self) -> u16 {
        12336
    }

    fn fingerprint(&self) -> String {
        self.fingerprint.lock().unwrap().clone()
    }
}

#[derive(Default)]
struct FakeConversationStore {
    /// group_id -> list of (uid, pending)
    members: Mutex<HashMap<String, Vec<(String, bool)>>>,
}

#[async_trait]
impl ConversationStore for FakeConversationStore {
    async fn create_conversation(
        &self,
        _uid: &str,
        _name: &str,
    ) -> Result<Conversation, ContentStoreError> {
        Err(ContentStoreError::Unavailable("not implemented".into()))
    }

    async fn change_conversation(
        &self,
        uid: &str,
        req: &ConversationRequest,
    ) -> Result<(Vec<String>, bool), ContentStoreError> {
        let mut map = self.members.lock().unwrap();
        let Some(entries) = map.get_mut(&req.id) else {
            return Err(ContentStoreError::ConversationDenied);
        };
        match req.action.as_str() {
            "remove" => {
                entries.retain(|(u, _)| u != &req.target);
                let recips: Vec<String> = entries.iter().map(|(u, _)| u.clone()).collect();
                Ok((recips, false))
            }
            "leave" => {
                entries.retain(|(u, _)| u != uid);
                let recips: Vec<String> = entries.iter().map(|(u, _)| u.clone()).collect();
                Ok((recips, false))
            }
            _ => Err(ContentStoreError::Unavailable("not implemented".into())),
        }
    }

    async fn send_conversation(
        &self,
        _uid: &str,
        _req: &ConversationRequest,
    ) -> Result<(i64, Vec<String>), ContentStoreError> {
        Err(ContentStoreError::Unavailable("not implemented".into()))
    }

    async fn mark_conversation_read(
        &self,
        _uid: &str,
        _id: &str,
        _message_id: i64,
    ) -> Result<(), ContentStoreError> {
        Ok(())
    }

    async fn read_conversations(
        &self,
        uid: &str,
        req: &ConversationRequest,
    ) -> Result<ConversationResult, ContentStoreError> {
        let map = self.members.lock().unwrap();
        let Some(entries) = map.get(&req.id) else {
            return Err(ContentStoreError::ConversationDenied);
        };
        if !entries.iter().any(|(u, _)| u == uid) {
            return Err(ContentStoreError::ConversationDenied);
        }
        let conv = Conversation {
            id: req.id.clone(),
            members: entries
                .iter()
                .map(|(u, pending)| ConversationMember {
                    unique_id: u.clone(),
                    pending: *pending,
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        };
        Ok(ConversationResult {
            conversations: vec![conv],
            ..Default::default()
        })
    }
}

#[derive(Default)]
struct InMemoryFtStore {
    files: Mutex<Vec<FileRecord>>,
}

impl FileStore for InMemoryFtStore {
    fn add_file<'a>(
        &'a self,
        rec: FileRecord,
    ) -> Pin<Box<dyn Future<Output = Result<(), FtError>> + Send + 'a>> {
        Box::pin(async move {
            let mut files = self.files.lock().unwrap();
            files.retain(|f| {
                !(f.channel_id == rec.channel_id && f.folder == rec.folder && f.name == rec.name)
            });
            files.push(rec);
            Ok(())
        })
    }

    fn channel_file_usage<'a>(
        &'a self,
        channel_id: i64,
    ) -> Pin<Box<dyn Future<Output = Result<i64, FtError>> + Send + 'a>> {
        Box::pin(async move {
            Ok(self
                .files
                .lock()
                .unwrap()
                .iter()
                .filter(|f| f.channel_id == channel_id)
                .map(|f| f.size)
                .sum())
        })
    }

    fn uploader_file_usage<'a>(
        &'a self,
        uploader: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<i64, FtError>> + Send + 'a>> {
        Box::pin(async move {
            Ok(self
                .files
                .lock()
                .unwrap()
                .iter()
                .filter(|f| f.uploader == uploader)
                .map(|f| f.size)
                .sum())
        })
    }

    fn get_file<'a>(
        &'a self,
        channel_id: i64,
        folder: &'a str,
        name: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<FileRecord, FtError>> + Send + 'a>> {
        Box::pin(async move {
            self.files
                .lock()
                .unwrap()
                .iter()
                .find(|f| f.channel_id == channel_id && f.folder == folder && f.name == name)
                .cloned()
                .ok_or(FtError::FileNotFound)
        })
    }

    fn list_files<'a>(
        &'a self,
        channel_id: i64,
        folder: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<FileRecord>, FtError>> + Send + 'a>> {
        Box::pin(async move {
            Ok(self
                .files
                .lock()
                .unwrap()
                .iter()
                .filter(|f| f.channel_id == channel_id && f.folder == folder)
                .cloned()
                .collect())
        })
    }

    fn list_file_folders<'a>(
        &'a self,
        channel_id: i64,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<String>, FtError>> + Send + 'a>> {
        Box::pin(async move {
            let mut seen = HashSet::new();
            let mut out = Vec::new();
            for f in self.files.lock().unwrap().iter() {
                if f.channel_id == channel_id
                    && !f.folder.is_empty()
                    && seen.insert(f.folder.clone())
                {
                    out.push(f.folder.clone());
                }
            }
            Ok(out)
        })
    }

    fn list_file_versions<'a>(
        &'a self,
        channel_id: i64,
        folder: &'a str,
        name: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<FileRecord>, FtError>> + Send + 'a>> {
        Box::pin(async move {
            let prefix = format!("{name}.v");
            Ok(self
                .files
                .lock()
                .unwrap()
                .iter()
                .filter(|f| {
                    f.channel_id == channel_id && f.folder == folder && f.name.starts_with(&prefix)
                })
                .cloned()
                .collect())
        })
    }

    fn find_file_by_sha<'a>(
        &'a self,
        channel_id: i64,
        sha256: &'a str,
        excl_folder: &'a str,
        excl_name: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<Option<FileRecord>, FtError>> + Send + 'a>> {
        Box::pin(async move {
            Ok(self
                .files
                .lock()
                .unwrap()
                .iter()
                .find(|f| {
                    f.channel_id == channel_id
                        && f.sha256 == sha256
                        && !(f.folder == excl_folder && f.name == excl_name)
                })
                .cloned())
        })
    }

    fn rename_file<'a>(
        &'a self,
        channel_id: i64,
        folder: &'a str,
        name: &'a str,
        new_folder: &'a str,
        new_name: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<(), FtError>> + Send + 'a>> {
        self.move_file(channel_id, folder, name, channel_id, new_folder, new_name)
    }

    fn delete_file<'a>(
        &'a self,
        channel_id: i64,
        folder: &'a str,
        name: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<(), FtError>> + Send + 'a>> {
        Box::pin(async move {
            self.files
                .lock()
                .unwrap()
                .retain(|f| !(f.channel_id == channel_id && f.folder == folder && f.name == name));
            Ok(())
        })
    }

    fn move_file<'a>(
        &'a self,
        channel_id: i64,
        folder: &'a str,
        name: &'a str,
        new_channel_id: i64,
        new_folder: &'a str,
        new_name: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<(), FtError>> + Send + 'a>> {
        Box::pin(async move {
            for f in self.files.lock().unwrap().iter_mut() {
                if f.channel_id == channel_id && f.folder == folder && f.name == name {
                    f.channel_id = new_channel_id;
                    f.folder = new_folder.to_string();
                    f.name = new_name.to_string();
                }
            }
            Ok(())
        })
    }

    fn file_content_usage<'a>(
        &'a self,
        channel_id: i64,
        sha256: &'a str,
        uploader: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<(i64, i64), FtError>> + Send + 'a>> {
        Box::pin(async move {
            let files = self.files.lock().unwrap();
            let ch_count = files
                .iter()
                .filter(|f| f.channel_id == channel_id && f.sha256 == sha256)
                .count() as i64;
            let up_count = files
                .iter()
                .filter(|f| {
                    f.channel_id == channel_id && f.sha256 == sha256 && f.uploader == uploader
                })
                .count() as i64;
            Ok((ch_count, up_count))
        })
    }

    fn uploader_content_usage_except<'a>(
        &'a self,
        channel_id: i64,
        sha256: &'a str,
        uploader: &'a str,
        folder: &'a str,
        name: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<i64, FtError>> + Send + 'a>> {
        Box::pin(async move {
            let count = self
                .files
                .lock()
                .unwrap()
                .iter()
                .filter(|f| {
                    f.channel_id == channel_id
                        && f.sha256 == sha256
                        && f.uploader == uploader
                        && !(f.folder == folder && f.name == name)
                })
                .count() as i64;
            Ok(count)
        })
    }
}

struct MockPreviewTransport {
    html: Vec<u8>,
}

impl Transport for MockPreviewTransport {
    fn round_trip<'a>(&'a self, req: HttpRequest) -> TransportFuture<'a> {
        let html = self.html.clone();
        Box::pin(async move {
            Ok(HttpResponse {
                status: 200,
                content_type: Some("text/html; charset=utf-8".to_string()),
                location: None,
                body: html,
                final_url: req.url,
            })
        })
    }
}

fn test_role_authority(owner_id: i64, caps: &[Capability]) -> Arc<StaticRoleAuthority> {
    Arc::new(StaticRoleAuthority::new(RolePolicy {
        revision: 1,
        owner_id,
        everyone_id: 1,
        roles: vec![Role {
            id: 1,
            name: "@everyone".into(),
            permissions: caps.to_vec(),
            ..Default::default()
        }],
        channels: vec![
            ChannelPolicy {
                channel_id: 1,
                ..Default::default()
            },
            ChannelPolicy {
                channel_id: 2,
                ..Default::default()
            },
        ],
        ..Default::default()
    }))
}

fn build_test_server(
    root: &Path,
    authority: Arc<StaticRoleAuthority>,
    ext: Arc<FilesAssetsExtension>,
    configure: impl FnOnce(&mut Config),
) -> (Arc<TcpServer>, Arc<StateManager>, Arc<FakeAudit>) {
    let state = Arc::new(StateManager::new());
    state.add_channel(Channel {
        channel_id: 1,
        name: "general".to_string(),
        ..Default::default()
    });
    state.add_channel(Channel {
        channel_id: 2,
        name: "target".to_string(),
        ..Default::default()
    });
    let audit = Arc::new(FakeAudit::default());
    let mut cfg = Config::default();
    cfg.file_root = root.to_string_lossy().into_owned();
    cfg.health_addr = "127.0.0.1:12337".to_string();
    configure(&mut cfg);
    let cm = ChannelManager::new(None, Arc::clone(&state));
    let deps = Deps {
        state: Some(Arc::clone(&state)),
        channels: Some(Arc::new(ChannelManagerBackend::new(cm))),
        broadcast: Some(Broadcaster::new(
            Some(Arc::clone(&state)),
            Observers::default(),
        )),
        authority: Some(authority),
        audit: Some(Arc::clone(&audit) as Arc<dyn AuditStore>),
        extension_dispatcher: Some(ext),
        ..Default::default()
    };
    (TcpServer::new(cfg, deps), state, audit)
}

// =========================================================================
// 1. File Transfer Handlers, Acks & Role Guards (files.go / file_ack.go / role_files.go)
// =========================================================================

#[tokio::test]
async fn test_file_transfer_init_upload_resumable_guest_and_download() {
    let dir = TempDirGuard::new("ft-init");
    let ft = Arc::new(FakeFileTransfer::default());
    *ft.fingerprint.lock().unwrap() = "sha256:abc".to_string();
    let ext = Arc::new(FilesAssetsExtension::new().with_file_transfer(Arc::clone(&ft) as _));
    let auth = test_role_authority(
        99,
        &[
            Capability::VIEW_CHANNEL,
            Capability::UPLOAD_FILES,
            Capability::DOWNLOAD_FILES,
        ],
    );
    let (server, _, _) = build_test_server(dir.path(), auth, ext, |c| {
        c.file_user_quota_mb = 25;
    });

    // Regular member: plain upload, resumable upload with SHA-256, download.
    let (user, mut user_rx) = make_client(&server, "c-user", "user-uid", 2);
    server
        .dispatch(
            &user,
            &make_frame(
                MSG_FILE_TRANSFER_INIT,
                &FileTransferInit {
                    channel_id: 1,
                    direction: "upload".into(),
                    name: "a.txt".into(),
                    size: 42,
                    ..Default::default()
                },
            ),
        )
        .await
        .unwrap();
    let f = read_one_frame(&mut user_rx).await;
    assert_eq!(MessageType(f.msg_type), MSG_FILE_TRANSFER_INIT_RESPONSE);
    let resp: FileTransferInitResponse = decode(Some(&f)).unwrap();
    assert_eq!(resp.transfer_id, "tid-1");
    assert_eq!(resp.token, "tok-1");
    assert_eq!(resp.port, 12336);
    assert!(resp.tls);
    assert_eq!(resp.tls_fingerprint, "sha256:abc");
    assert!(!resp.resumable);

    let sum = "ab".repeat(32);
    server
        .dispatch(
            &user,
            &make_frame(
                MSG_FILE_TRANSFER_INIT,
                &FileTransferInit {
                    channel_id: 1,
                    direction: "upload".into(),
                    name: "big.bin".into(),
                    size: 100,
                    sha256: sum.clone(),
                    ..Default::default()
                },
            ),
        )
        .await
        .unwrap();
    let f = read_one_frame(&mut user_rx).await;
    let resp: FileTransferInitResponse = decode(Some(&f)).unwrap();
    assert!(resp.resumable);
    assert_eq!(resp.resume_offset, 7);
    assert_eq!(resp.token, "tok-3");

    // Ephemeral guest: NEVER resumable even when SHA-256 is provided.
    let (guest, mut guest_rx) = make_client(&server, "c-guest", "guest:abc", 0);
    server
        .dispatch(
            &guest,
            &make_frame(
                MSG_FILE_TRANSFER_INIT,
                &FileTransferInit {
                    channel_id: 1,
                    direction: "upload".into(),
                    name: "guest.bin".into(),
                    size: 42,
                    sha256: sum,
                    ..Default::default()
                },
            ),
        )
        .await
        .unwrap();
    let f = read_one_frame(&mut guest_rx).await;
    let resp: FileTransferInitResponse = decode(Some(&f)).unwrap();
    assert!(!resp.resumable);
    assert_eq!(resp.token, "tok-1");

    // Owner also receives the configured uploader quota ceiling (25 MiB).
    let (owner, mut owner_rx) = make_client(&server, "c-owner", "owner-uid", 99);
    server
        .dispatch(
            &owner,
            &make_frame(
                MSG_FILE_TRANSFER_INIT,
                &FileTransferInit {
                    channel_id: 1,
                    direction: "upload".into(),
                    name: "owner.bin".into(),
                    size: 1,
                    ..Default::default()
                },
            ),
        )
        .await
        .unwrap();
    let _ = read_one_frame(&mut owner_rx).await;
    {
        let uploads = ft.uploads.lock().unwrap();
        assert_eq!(uploads.len(), 4);
        assert!(uploads.iter().all(|u| u.quota_mb == 25));
        assert_eq!(uploads[0].channel_id, 1);
        assert_eq!(uploads[0].folder, "");
        assert_eq!(uploads[0].name, "a.txt");
        assert_eq!(uploads[0].size, 42);
        assert_eq!(uploads[0].uploader, "user-uid");
        assert_eq!(uploads[0].sha256, None);
        assert_eq!(uploads[1].sha256.as_deref(), Some("ab".repeat(32).as_str()));
    }

    // Download token.
    server
        .dispatch(
            &user,
            &make_frame(
                MSG_FILE_TRANSFER_INIT,
                &FileTransferInit {
                    channel_id: 1,
                    direction: "download".into(),
                    name: "a.txt".into(),
                    ..Default::default()
                },
            ),
        )
        .await
        .unwrap();
    let f = read_one_frame(&mut user_rx).await;
    let resp: FileTransferInitResponse = decode(Some(&f)).unwrap();
    assert_eq!(resp.transfer_id, "tid-2");
    assert_eq!(resp.token, "tok-2");

    // Invalid direction rejected.
    server
        .dispatch(
            &user,
            &make_frame(
                MSG_FILE_TRANSFER_INIT,
                &FileTransferInit {
                    channel_id: 1,
                    direction: "sideways".into(),
                    name: "a.txt".into(),
                    ..Default::default()
                },
            ),
        )
        .await
        .unwrap();
    let f = read_one_frame(&mut user_rx).await;
    assert_eq!(MessageType(f.msg_type), MSG_ERROR);
    let err: WireError = decode(Some(&f)).unwrap();
    assert_eq!(err.code, ERR_CODE_MALFORMED);
}

#[tokio::test]
async fn test_file_list_quota_conversation_folder_hiding_and_sealed_filter() {
    let dir = TempDirGuard::new("ft-list");
    let ft = Arc::new(FakeFileTransfer::default());
    let now = OffsetDateTime::now_utc();
    *ft.files.lock().unwrap() = vec![
        FileRecord {
            channel_id: 0,
            folder: String::new(),
            name: "public.txt".into(),
            size: 10,
            sha256: "aaa".into(),
            uploader: "other-uid".into(),
            encrypted: false,
            uploaded_at: now,
            id: 1,
        },
        FileRecord {
            channel_id: 0,
            folder: String::new(),
            name: "foreign.vcx".into(),
            size: 20,
            sha256: "bbb".into(),
            uploader: "other-uid".into(),
            encrypted: true,
            uploaded_at: now,
            id: 2,
        },
        FileRecord {
            channel_id: 0,
            folder: String::new(),
            name: "own.vcx".into(),
            size: 30,
            sha256: "ccc".into(),
            uploader: "user-uid".into(),
            encrypted: true,
            uploaded_at: now,
            id: 3,
        },
        FileRecord {
            channel_id: 0,
            folder: "private-groups/11111111-1111-4111-8111-111111111111".into(),
            name: "secret.vcx".into(),
            size: 40,
            sha256: "ddd".into(),
            uploader: "other-uid".into(),
            encrypted: true,
            uploaded_at: now,
            id: 4,
        },
        FileRecord {
            channel_id: 0,
            folder: "docs".into(),
            name: "readme.md".into(),
            size: 5,
            sha256: "eee".into(),
            uploader: "other-uid".into(),
            encrypted: false,
            uploaded_at: now,
            id: 5,
        },
    ];
    let ext = Arc::new(FilesAssetsExtension::new().with_file_transfer(Arc::clone(&ft) as _));
    let auth = Arc::new(StaticRoleAuthority::with_everyone_caps(
        99,
        &[Capability::VIEW_CHANNEL, Capability::DOWNLOAD_FILES],
    ));
    let (server, _, _) = build_test_server(dir.path(), auth, ext, |_| {});
    let (user, mut rx) = make_client(&server, "c-1", "user-uid", 2);

    // Listing scope 0 hides foreign sealed files and hides private-groups folders.
    server
        .dispatch(
            &user,
            &make_frame(
                MSG_FILE_LIST,
                &FileList {
                    channel_id: 0,
                    ..Default::default()
                },
            ),
        )
        .await
        .unwrap();
    let f = read_one_frame(&mut rx).await;
    assert_eq!(MessageType(f.msg_type), MSG_FILE_LIST_RESPONSE);
    let resp: FileListResponse = decode(Some(&f)).unwrap();
    let names: Vec<&str> = resp.entries.iter().map(|e| e.name.as_str()).collect();
    assert_eq!(names, vec!["public.txt", "own.vcx"]);
    assert_eq!(resp.folders, vec!["docs"]);
    assert_eq!(resp.used_bytes, 105);
    assert_eq!(resp.quota_bytes, 10 << 20);

    // Direct listing of a reserved private-groups folder is denied.
    server
        .dispatch(
            &user,
            &make_frame(
                MSG_FILE_LIST,
                &FileList {
                    channel_id: 0,
                    folder: "Private-Groups/11111111-1111-4111-8111-111111111111".into(),
                    ..Default::default()
                },
            ),
        )
        .await
        .unwrap();
    let f = read_one_frame(&mut rx).await;
    let err: WireError = decode(Some(&f)).unwrap();
    assert_eq!(err.code, ERR_CODE_PERMISSION_DENIED);

    // Legacy non-root path rejected.
    server
        .dispatch(
            &user,
            &make_frame(
                MSG_FILE_LIST,
                &FileList {
                    channel_id: 0,
                    path: "/sub".into(),
                    ..Default::default()
                },
            ),
        )
        .await
        .unwrap();
    let f = read_one_frame(&mut rx).await;
    let err: WireError = decode(Some(&f)).unwrap();
    assert_eq!(err.code, ERR_CODE_MALFORMED);
}

#[tokio::test]
async fn test_file_delete_rename_cross_channel_versions_and_acks() {
    let dir = TempDirGuard::new("ft-mut");
    let ft = Arc::new(FakeFileTransfer::default());
    let now = OffsetDateTime::now_utc();
    *ft.files.lock().unwrap() = vec![
        FileRecord {
            id: 1,
            channel_id: 1,
            folder: String::new(),
            name: "owned.txt".into(),
            size: 10,
            sha256: String::new(),
            uploader: "user-uid".into(),
            encrypted: false,
            uploaded_at: now,
        },
        FileRecord {
            id: 2,
            channel_id: 1,
            folder: String::new(),
            name: "owned.txt.v1".into(),
            size: 8,
            sha256: String::new(),
            uploader: "user-uid".into(),
            encrypted: false,
            uploaded_at: now,
        },
        FileRecord {
            id: 3,
            channel_id: 1,
            folder: String::new(),
            name: "foreign.txt".into(),
            size: 12,
            sha256: String::new(),
            uploader: "victim-uid".into(),
            encrypted: false,
            uploaded_at: now,
        },
    ];
    let ext = Arc::new(FilesAssetsExtension::new().with_file_transfer(Arc::clone(&ft) as _));
    // Give @everyone ViewChannel + ManageFiles + UploadFiles (NO DownloadFiles).
    let auth = test_role_authority(
        99,
        &[
            Capability::VIEW_CHANNEL,
            Capability::MANAGE_FILES,
            Capability::UPLOAD_FILES,
        ],
    );
    let (server, _, audit) = build_test_server(dir.path(), Arc::clone(&auth), ext, |_| {});
    let (user, mut rx) = make_client(&server, "c-user", "user-uid", 2);

    // Cross-channel move of foreign.txt WITHOUT DownloadFiles on source must be denied!
    server
        .dispatch(
            &user,
            &make_frame(
                MSG_FILE_RENAME,
                &FileRename {
                    ack_requested: true,
                    channel_id: 1,
                    name: "foreign.txt".into(),
                    new_channel_id: 2,
                    new_name: "stolen.txt".into(),
                    ..Default::default()
                },
            ),
        )
        .await
        .unwrap();
    let f = read_one_frame(&mut rx).await;
    let err: WireError = decode(Some(&f)).unwrap();
    assert_eq!(err.code, ERR_CODE_PERMISSION_DENIED);
    assert!(ft.moved.lock().unwrap().is_empty());

    // Grant DownloadFiles -> cross-channel move succeeds with FileMutationSaved ack!
    auth.set_policy(RolePolicy {
        revision: 2,
        owner_id: 99,
        everyone_id: 1,
        roles: vec![Role {
            id: 1,
            name: "@everyone".into(),
            permissions: vec![
                Capability::VIEW_CHANNEL,
                Capability::MANAGE_FILES,
                Capability::UPLOAD_FILES,
                Capability::DOWNLOAD_FILES,
            ],
            ..Default::default()
        }],
        channels: vec![
            ChannelPolicy {
                channel_id: 1,
                ..Default::default()
            },
            ChannelPolicy {
                channel_id: 2,
                ..Default::default()
            },
        ],
        ..Default::default()
    });
    server
        .dispatch(
            &user,
            &make_frame(
                MSG_FILE_RENAME,
                &FileRename {
                    ack_requested: true,
                    channel_id: 1,
                    name: "foreign.txt".into(),
                    new_channel_id: 2,
                    new_folder: "archive".into(),
                    new_name: "moved.txt".into(),
                    ..Default::default()
                },
            ),
        )
        .await
        .unwrap();
    let f = read_one_frame(&mut rx).await;
    assert_eq!(MessageType(f.msg_type), MSG_FILE_MUTATION_SAVED);
    let saved: FileMutationSaved = decode(Some(&f)).unwrap();
    assert_eq!(saved.operation, MSG_FILE_RENAME);
    assert_eq!(saved.client_id, "c-user");
    assert_eq!(saved.new_channel_id, 2);
    assert_eq!(saved.new_name, "moved.txt");
    {
        let moved = ft.moved.lock().unwrap();
        assert_eq!(moved.len(), 1);
        assert_eq!(moved[0].from_channel, 1);
        assert_eq!(moved[0].from_folder, "");
        assert_eq!(moved[0].from_name, "foreign.txt");
        assert_eq!(moved[0].to_channel, 2);
        assert_eq!(moved[0].to_folder, "archive");
        assert_eq!(moved[0].to_name, "moved.txt");
    }

    // Versions listing returns owned.txt.v1.
    server
        .dispatch(
            &user,
            &make_frame(
                MSG_FILE_VERSIONS,
                &FileVersions {
                    channel_id: 1,
                    name: "owned.txt".into(),
                    ..Default::default()
                },
            ),
        )
        .await
        .unwrap();
    let f = read_one_frame(&mut rx).await;
    assert_eq!(MessageType(f.msg_type), MSG_FILE_VERSIONS_RESPONSE);
    let vers: FileVersionsResponse = decode(Some(&f)).unwrap();
    assert_eq!(vers.entries.len(), 1);
    assert_eq!(vers.entries[0].name, "owned.txt.v1");

    // Delete with ack_requested=true emits FileMutationSaved and audits file_delete.
    server
        .dispatch(
            &user,
            &make_frame(
                MSG_FILE_DELETE,
                &FileDelete {
                    ack_requested: true,
                    channel_id: 1,
                    name: "owned.txt".into(),
                    ..Default::default()
                },
            ),
        )
        .await
        .unwrap();
    let f = read_one_frame(&mut rx).await;
    assert_eq!(MessageType(f.msg_type), MSG_FILE_MUTATION_SAVED);
    let saved: FileMutationSaved = decode(Some(&f)).unwrap();
    assert_eq!(saved.operation, MSG_FILE_DELETE);
    assert_eq!(saved.name, "owned.txt");
    let audits = audit.entries.lock().unwrap();
    assert!(audits.iter().any(|(_, act, _, _, _)| act == "file_rename"));
    assert!(audits.iter().any(|(_, act, _, _, _)| act == "file_delete"));
}

#[tokio::test]
async fn test_file_link_https_enforcement_and_uploader_gate() {
    let dir = TempDirGuard::new("ft-link");
    let ft = Arc::new(FakeFileTransfer::default());
    ft.files.lock().unwrap().push(FileRecord {
        id: 1,
        channel_id: 1,
        folder: String::new(),
        name: "a.txt".into(),
        size: 10,
        sha256: String::new(),
        uploader: "user-uid".into(),
        encrypted: false,
        uploaded_at: OffsetDateTime::now_utc(),
    });
    let ext = Arc::new(FilesAssetsExtension::new().with_file_transfer(Arc::clone(&ft) as _));
    let auth = test_role_authority(99, &[Capability::VIEW_CHANNEL, Capability::DOWNLOAD_FILES]);

    // Plaintext health without download_public_origin must be refused.
    let (srv_plain, _, _) =
        build_test_server(dir.path(), Arc::clone(&auth), Arc::clone(&ext), |c| {
            c.health_tls_enabled = false;
            c.download_public_origin.clear();
        });
    let (user, mut rx) = make_client(&srv_plain, "c-u", "user-uid", 2);
    srv_plain
        .dispatch(
            &user,
            &make_frame(
                MSG_FILE_LINK,
                &FileLink {
                    channel_id: 1,
                    name: "a.txt".into(),
                    ..Default::default()
                },
            ),
        )
        .await
        .unwrap();
    let err: WireError = decode(Some(&read_one_frame(&mut rx).await)).unwrap();
    assert_eq!(err.code, ERR_CODE_UNAVAILABLE);

    // Configured HTTPS origin succeeds for uploader and denies other non-manager users.
    let (srv_https, _, _) = build_test_server(dir.path(), Arc::clone(&auth), ext, |c| {
        c.health_tls_enabled = false;
        c.download_public_origin = "https://files.example:8443".into();
        c.health_addr = "[::1]:12337".into();
    });
    let (other, mut other_rx) = make_client(&srv_https, "c-o", "other-uid", 3);
    srv_https
        .dispatch(
            &other,
            &make_frame(
                MSG_FILE_LINK,
                &FileLink {
                    channel_id: 1,
                    name: "a.txt".into(),
                    ..Default::default()
                },
            ),
        )
        .await
        .unwrap();
    let err: WireError = decode(Some(&read_one_frame(&mut other_rx).await)).unwrap();
    assert_eq!(err.code, ERR_CODE_PERMISSION_DENIED);

    let (uploader, mut up_rx) = make_client(&srv_https, "c-u2", "user-uid", 2);
    srv_https
        .dispatch(
            &uploader,
            &make_frame(
                MSG_FILE_LINK,
                &FileLink {
                    channel_id: 1,
                    name: "a.txt".into(),
                    ..Default::default()
                },
            ),
        )
        .await
        .unwrap();
    let f = read_one_frame(&mut up_rx).await;
    assert_eq!(MessageType(f.msg_type), MSG_FILE_LINK_RESPONSE);
    let resp: FileLinkResponse = decode(Some(&f)).unwrap();
    assert_eq!(resp.path, "/dl/deadbeef");
    assert_eq!(resp.scheme, "https");
    assert_eq!(resp.public_origin, "https://files.example:8443");
    assert_eq!(resp.health_port, 12337);
    assert!(resp.session_bound);
    assert!(resp.expires_at > 0);

    // Port parsing helper checks.
    assert_eq!(parse_file_listen_port("[::1]:12337").unwrap(), 12337);
    assert!(parse_file_listen_port("not-a-listen-address").is_err());
    assert!(parse_file_listen_port(":0").is_err());
}

#[tokio::test]
async fn test_role_file_guard_conversation_access_and_disconnect_revocation() {
    let dir = TempDirGuard::new("ft-guard");
    let group_id = "11111111-1111-4111-8111-111111111111";
    let group_folder = format!("private-groups/{group_id}");
    let vcx_name = format!("{}.vcx", "a".repeat(32));

    let ft = Arc::new(FakeFileTransfer::default());
    let conv_store = Arc::new(FakeConversationStore::default());
    conv_store.members.lock().unwrap().insert(
        group_id.to_string(),
        vec![
            ("member-uid".to_string(), false),
            ("pending-uid".to_string(), true),
        ],
    );
    let ext = Arc::new(
        FilesAssetsExtension::new()
            .with_file_transfer(Arc::clone(&ft) as _)
            .with_conversation_store(conv_store),
    );
    let auth = Arc::new(StaticRoleAuthority::with_everyone_caps(
        99,
        &[
            Capability::VIEW_CHANNEL,
            Capability::UPLOAD_FILES,
            Capability::DOWNLOAD_FILES,
        ],
    ));
    let (server, _, _) = build_test_server(dir.path(), auth, Arc::clone(&ext), |_| {});

    let (member, mut member_rx) = make_client(&server, "c-mem", "member-uid", 2);
    let (pending, mut pending_rx) = make_client(&server, "c-pend", "pending-uid", 3);

    // Accepted member can upload valid .vcx attachment to private-groups/<uuid>.
    server
        .dispatch(
            &member,
            &make_frame(
                MSG_FILE_TRANSFER_INIT,
                &FileTransferInit {
                    channel_id: 0,
                    direction: "upload".into(),
                    folder: group_folder.clone(),
                    name: vcx_name.clone(),
                    size: 64,
                    ..Default::default()
                },
            ),
        )
        .await
        .unwrap();
    let f = read_one_frame(&mut member_rx).await;
    assert_eq!(MessageType(f.msg_type), MSG_FILE_TRANSFER_INIT_RESPONSE);

    // Non-.vcx filename rejected for private-groups upload.
    server
        .dispatch(
            &member,
            &make_frame(
                MSG_FILE_TRANSFER_INIT,
                &FileTransferInit {
                    channel_id: 0,
                    direction: "upload".into(),
                    folder: group_folder.clone(),
                    name: "plain.txt".into(),
                    size: 64,
                    ..Default::default()
                },
            ),
        )
        .await
        .unwrap();
    let err: WireError = decode(Some(&read_one_frame(&mut member_rx).await)).unwrap();
    assert_eq!(err.code, ERR_CODE_PERMISSION_DENIED);

    // Pending (not yet accepted) user denied.
    server
        .dispatch(
            &pending,
            &make_frame(
                MSG_FILE_TRANSFER_INIT,
                &FileTransferInit {
                    channel_id: 0,
                    direction: "download".into(),
                    folder: group_folder.clone(),
                    name: vcx_name,
                    ..Default::default()
                },
            ),
        )
        .await
        .unwrap();
    let err: WireError = decode(Some(&read_one_frame(&mut pending_rx).await)).unwrap();
    assert_eq!(err.code, ERR_CODE_PERMISSION_DENIED);

    // Disconnect revokes ONLY the disconnected session's transfers.
    ext.on_disconnect(&server, &member).await;
    let pred = ft
        .last_revoke_predicate
        .lock()
        .unwrap()
        .take()
        .expect("revoke predicate recorded");
    assert!(!pred(
        &Principal {
            user_id: 2,
            session_id: "c-mem".into()
        },
        1,
        "upload"
    ));
    assert!(pred(
        &Principal {
            user_id: 2,
            session_id: "c-other".into()
        },
        1,
        "download"
    ));

    // RoleFileAccessGuard rejects forged/unregistered principals.
    let guard = RoleFileAccessGuard::new(Arc::clone(&server), Arc::clone(&ext));
    let forged = Principal {
        user_id: 999,
        session_id: "c-mem".into(),
    };
    let res = noxa_filetransfer::AccessGuard::authorize(
        &guard,
        RequestContext::new().with_transfer_folder(""),
        forged,
        1,
        "download",
        Box::new(|_| Box::pin(async { Ok(()) })),
    )
    .await;
    assert!(matches!(res, Err(FtError::AccessRevoked)));
}

#[tokio::test]
async fn test_real_noxa_filetransfer_server_adapter_roundtrip() {
    let dir = TempDirGuard::new("ft-real-adapter");
    let store = Arc::new(InMemoryFtStore::default());
    let ft_srv = FtServer::new(
        FtConfig {
            addr: "127.0.0.1:12336".into(),
            root_dir: dir.path().to_path_buf(),
            max_size_mb: 10,
            channel_quota_mb: 50,
            ..Default::default()
        },
        store,
    );
    let adapter = Arc::new(FileTransferServerAdapter::new(Arc::clone(&ft_srv)));
    assert!(!adapter.has_access_guard());
    let ext = Arc::new(FilesAssetsExtension::new().with_file_transfer(Arc::clone(&adapter) as _));
    let auth = test_role_authority(
        99,
        &[
            Capability::VIEW_CHANNEL,
            Capability::UPLOAD_FILES,
            Capability::DOWNLOAD_FILES,
        ],
    );
    let (server, _, _) = build_test_server(dir.path(), auth, Arc::clone(&ext), |_| {});
    let (user, mut rx) = make_client(&server, "c-real", "user-uid", 2);

    // Without an installed AccessGuard, FileTransferServerAdapter fails closed.
    server
        .dispatch(
            &user,
            &make_frame(
                MSG_FILE_TRANSFER_INIT,
                &FileTransferInit {
                    channel_id: 1,
                    direction: "upload".into(),
                    name: "blocked.txt".into(),
                    size: 16,
                    ..Default::default()
                },
            ),
        )
        .await
        .unwrap();
    let f = read_one_frame(&mut rx).await;
    assert_eq!(MessageType(f.msg_type), MSG_ERROR);

    // Installing RoleFileAccessGuard enables guarded transfer initiation.
    let guard = Arc::new(RoleFileAccessGuard::new(
        Arc::clone(&server),
        Arc::clone(&ext),
    ));
    adapter.set_access_guard(guard);
    assert!(adapter.has_access_guard());

    server
        .dispatch(
            &user,
            &make_frame(
                MSG_FILE_TRANSFER_INIT,
                &FileTransferInit {
                    channel_id: 1,
                    direction: "upload".into(),
                    name: "hello.txt".into(),
                    size: 16,
                    ..Default::default()
                },
            ),
        )
        .await
        .unwrap();
    let f = read_one_frame(&mut rx).await;
    assert_eq!(MessageType(f.msg_type), MSG_FILE_TRANSFER_INIT_RESPONSE);
    let resp: FileTransferInitResponse = decode(Some(&f)).unwrap();
    assert!(!resp.transfer_id.is_empty());
    assert!(!resp.token.is_empty());
    assert_eq!(resp.port, 12336);
}

// =========================================================================
// 2. Confined Asset Storage, Static Validation, Symlinks & Decode Bounds (assets.go)
// =========================================================================

#[test]
fn test_avatar_asset_base_is_deterministic_and_local() {
    let ids = [
        "",
        "ordinary-user",
        "teamspeak/id+with=base64",
        "../unix/traversal",
        r"..\windows\traversal",
        r"C:\Windows\system32\image",
        "/etc/secret",
    ];
    let mut seen = HashSet::new();
    for id in ids {
        let got = avatar_asset_base(id);
        assert_eq!(got, avatar_asset_base(id));
        assert_eq!(got.len(), 64);
        assert!(got.bytes().all(|b| b.is_ascii_hexdigit()));
        assert!(!got.contains('/') && !got.contains('\\'));
        assert!(seen.insert(got));
    }
    if cfg!(windows) {
        assert!(!asset_modes_enforce_access());
        assert!(asset_storage_security_warnings().len() >= 2);
    } else {
        assert!(asset_modes_enforce_access());
        assert!(asset_storage_security_warnings().is_empty());
    }
}

#[test]
fn test_static_image_validation_rejects_animation_and_bounds_decodes() {
    let png = tiny_png();
    let jpg = tiny_jpeg();
    let gif = tiny_gif();
    assert!(validate_asset_image(&png, ".png").is_ok());
    assert!(validate_asset_image(&jpg, ".jpg").is_ok());
    assert!(validate_asset_image(&gif, ".gif").is_ok());
    assert!(validate_asset_image(&png, ".jpg").is_err());

    for tag in [b"acTL", b"fcTL", b"fdAT"] {
        let apng = png_with_chunk(tag, &[]);
        let err = validate_asset_image(&apng, ".png").unwrap_err();
        assert!(err.to_string().contains("animated PNG"), "err={err}");
    }

    let mut bad_png = png.clone();
    bad_png[8..12].copy_from_slice(&u32::MAX.to_be_bytes());
    let err = validate_static_image_container(&bad_png).unwrap_err();
    assert!(err.to_string().contains("malformed PNG"));

    let anim_gif = animated_gif();
    let err = validate_asset_image(&anim_gif, ".gif").unwrap_err();
    assert!(err.to_string().contains("animated GIF"));

    let mut anim_webp = vec![0u8; 30];
    anim_webp[0..4].copy_from_slice(b"RIFF");
    anim_webp[4..8].copy_from_slice(&(22u32).to_le_bytes());
    anim_webp[8..12].copy_from_slice(b"WEBP");
    anim_webp[12..16].copy_from_slice(b"VP8X");
    anim_webp[16..20].copy_from_slice(&(10u32).to_le_bytes());
    anim_webp[20] = 0x02;
    let err = validate_static_image_container(&anim_webp).unwrap_err();
    assert!(err.to_string().contains("animated WebP"));

    // Verify bounded decode slots enforce strict concurrency ceiling.
    assert_eq!(MAX_CONCURRENT_IMAGE_DECODES, 4);
    let slots = Arc::new(DecodeSlots::new(1));
    let entered = Arc::new(AtomicUsize::new(0));
    let (tx, rx) = std::sync::mpsc::channel::<()>();
    let slots1 = Arc::clone(&slots);
    let entered1 = Arc::clone(&entered);
    let t1 = std::thread::spawn(move || {
        slots1.run(|| {
            entered1.fetch_add(1, Ordering::SeqCst);
            let _ = rx.recv();
        });
    });
    while entered.load(Ordering::SeqCst) == 0 {
        std::thread::yield_now();
    }
    let slots2 = Arc::clone(&slots);
    let png2 = png.clone();
    let second_done = Arc::new(AtomicUsize::new(0));
    let second_done_clone = Arc::clone(&second_done);
    let t2 = std::thread::spawn(move || {
        inspect_asset_image_with_slots(&png2, &slots2).unwrap();
        second_done_clone.store(1, Ordering::SeqCst);
    });
    std::thread::sleep(Duration::from_millis(40));
    assert_eq!(second_done.load(Ordering::SeqCst), 0);
    let _ = tx.send(());
    t1.join().unwrap();
    t2.join().unwrap();
    assert_eq!(second_done.load(Ordering::SeqCst), 1);
}

#[test]
fn test_asset_storage_atomic_replace_migration_rename_list_and_discover_icons() {
    let dir = TempDirGuard::new("asset-storage");
    let storage = AssetStorage::new(dir.path());
    let png = tiny_png();
    let gif = tiny_gif();

    // Atomic write + format replacement cleans up superseded extension & leaves no .tmp files.
    assert_eq!(
        storage
            .write_image("emojis", "party", ".png", &png)
            .unwrap(),
        "party.png"
    );
    assert_eq!(
        storage
            .write_image("emojis", "party", ".gif", &gif)
            .unwrap(),
        "party.gif"
    );
    assert!(!dir.path().join("emojis/party.png").exists());
    let (raw, meta) = storage.read_image("emojis", "party").unwrap();
    assert_eq!(raw, gif);
    assert_eq!(meta.file_name, "party.gif");
    for entry in fs::read_dir(dir.path().join("emojis")).unwrap() {
        let name = entry.unwrap().file_name().to_string_lossy().into_owned();
        assert!(!name.ends_with(".tmp"), "leftover tmp file: {name}");
    }

    // Rename + collision detection + list + remove.
    assert_eq!(
        storage
            .rename_image("emojis", "party", "celebrate")
            .unwrap(),
        "celebrate.gif"
    );
    storage
        .write_image("emojis", "other", ".png", &png)
        .unwrap();
    assert!(matches!(
        storage.rename_image("emojis", "celebrate", "other"),
        Err(AssetError::AlreadyExists)
    ));
    let listed = storage.list_images("emojis").unwrap();
    assert_eq!(listed.len(), 2);
    assert_eq!(listed[0].base, "celebrate");
    assert_eq!(listed[1].base, "other");
    storage.remove_image("emojis", "celebrate").unwrap();
    assert!(matches!(
        storage.read_image("emojis", "celebrate"),
        Err(AssetError::NotFound)
    ));

    // Legacy avatar migration & unsafe legacy rejection.
    let avatars_dir = dir.path().join("avatars");
    fs::create_dir_all(&avatars_dir).unwrap();
    fs::write(avatars_dir.join("user-uid.png"), &png).unwrap();
    fs::write(avatars_dir.join("user-uid.jpg"), b"corrupt").unwrap();
    let (migrated_raw, migrated_meta) = storage.read_avatar("user-uid").unwrap();
    assert_eq!(migrated_raw, png);
    assert_eq!(
        migrated_meta.file_name,
        format!("{}.png", avatar_asset_base("user-uid"))
    );
    assert!(!avatars_dir.join("user-uid.png").exists());
    assert!(!avatars_dir.join("user-uid.jpg").exists());

    fs::write(dir.path().join("escape.png"), &png).unwrap();
    assert!(matches!(
        storage.read_avatar("../escape"),
        Err(AssetError::NotFound)
    ));

    // DiscoverChannelIconIDs accepts only canonical positive integers backed by valid images.
    storage.write_image("icons", "5", ".png", &png).unwrap();
    storage.write_image("icons", "2", ".gif", &gif).unwrap();
    fs::write(dir.path().join("icons/01.png"), &png).unwrap();
    fs::write(dir.path().join("icons/99.png"), b"not-an-image").unwrap();
    fs::write(dir.path().join("icons/-3.png"), &png).unwrap();
    let ids = discover_channel_icon_ids(dir.path()).unwrap();
    assert_eq!(ids, vec![2, 5]);

    #[cfg(unix)]
    {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let mode = fs::metadata(dir.path().join("icons/5.png"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
        let dir_mode = fs::metadata(dir.path().join("icons"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dir_mode, 0o700);

        // Symlink inside icons must be rejected/ignored.
        let outside = TempDirGuard::new("outside");
        let outside_file = outside.path().join("secret.png");
        fs::write(&outside_file, &png).unwrap();
        symlink(&outside_file, dir.path().join("icons/77.png")).unwrap();
        assert!(matches!(
            storage.read_image("icons", "77"),
            Err(AssetError::Unsafe(_))
        ));
        let ids_after = discover_channel_icon_ids(dir.path()).unwrap();
        assert_eq!(ids_after, vec![2, 5]);
    }
}

// =========================================================================
// 3. Avatar Animation, Previous Cache, Pruning & Chunk Cache (avatar_*.go / asset_chunks.go)
// =========================================================================

#[test]
fn test_avatar_animation_roundtrip_malformed_and_bounds() {
    let dir = TempDirGuard::new("avatar-anim");
    let storage = AssetStorage::new(dir.path());

    for ext in ["gif", "webp"] {
        let raw = fs::read(go_testdata_path(&format!("avatar-animated.{ext}"))).expect("fixture");
        let (decoded, suffix) = decode_avatar_image(&b64(&raw)).expect("decode animated avatar");
        assert_eq!(suffix, format!(".{ext}"));
        assert_eq!(decoded, raw);

        storage.write_avatar("user/id", suffix, &decoded).unwrap();
        let (got, meta) = storage.read_avatar("user/id").unwrap();
        assert_eq!(got, raw);
        assert_eq!(meta.content_type, format!("image/{ext}"));

        // Static contract (icons/emoji/banners) MUST still reject animated images.
        assert!(decode_static_asset_image(&b64(&raw)).is_err());
        assert!(noxa_server::asset_handlers::decode_image(&b64(&raw)).is_err());
        assert!(validate_image_for_directory(&raw, ".png", "avatars").is_err());

        // Malformed mutations must all fail.
        let truncated = &raw[..raw.len() - 1];
        assert!(inspect_avatar_image(truncated).is_err());
        let mut trailing = raw.clone();
        trailing.push(0);
        assert!(inspect_avatar_image(&trailing).is_err());
    }

    // Alpha lossy (ALPH+VP8) and lossless (VP8L) animated WebP fixtures.
    for kind in ["lossy", "lossless"] {
        let raw = fs::read(go_testdata_path(&format!("avatar-alpha-{kind}.webp"))).unwrap();
        let frames = preflight_avatar_webp(&raw).expect("preflight webp alpha");
        assert_eq!(frames.len(), 2);
        if kind == "lossy" {
            assert!(frames[0].alpha);
        }
        assert!(inspect_avatar_image(&raw).is_ok());
    }

    // Reject SVG and APNG.
    assert!(inspect_avatar_image(br#"<svg xmlns="http://www.w3.org/2000/svg"/>"#).is_err());
    assert!(inspect_avatar_image(&png_with_chunk(b"acTL", &[])).is_err());

    // Exact GIF frame & work limits: 300 ok, 301 rejected; 256x256x256 ok, 257 rejected.
    let gif_raw = fs::read(go_testdata_path("avatar-animated.gif")).unwrap();
    let first = gif_raw.iter().position(|&b| b == 0x2c).unwrap();
    let second = gif_raw[first + 1..]
        .iter()
        .position(|&b| b == 0x2c)
        .unwrap()
        + first
        + 1;
    let frame = &gif_raw[first..second - 8];
    let build_gif = |count: usize, w: u16, h: u16| {
        let mut out = gif_raw[..first].to_vec();
        out[6..8].copy_from_slice(&w.to_le_bytes());
        out[8..10].copy_from_slice(&h.to_le_bytes());
        for _ in 0..count {
            out.extend_from_slice(frame);
        }
        out.push(0x3b);
        out
    };
    assert!(preflight_avatar_gif(&build_gif(MAX_AVATAR_FRAMES, 1, 1)).is_ok());
    assert!(preflight_avatar_gif(&build_gif(MAX_AVATAR_FRAMES + 1, 1, 1)).is_err());
    assert!(preflight_avatar_gif(&build_gif(256, 256, 256)).is_ok());
    assert!(preflight_avatar_gif(&build_gif(257, 256, 256)).is_err());

    // Reserved GCE disposal rejected.
    let mut bad_gce = gif_raw.clone();
    let gce_pos = bad_gce.windows(2).position(|w| w == [0x21, 0xf9]).unwrap();
    bad_gce[gce_pos + 3] = 4 << 2;
    assert!(preflight_avatar_gif(&bad_gce).is_err());

    // WebP container ambiguity & work cap checks.
    let webp_raw = fs::read(go_testdata_path("avatar-animated.webp")).unwrap();
    let frame_at = webp_raw.windows(4).position(|w| w == b"ANMF").unwrap();
    let (_, _, end) = webp_chunk(&webp_raw, frame_at).unwrap();
    // Reserved ANMF byte bits.
    let mut bad_res = webp_raw.clone();
    bad_res[frame_at + 8 + 15] = 4;
    assert!(inspect_avatar_image(&bad_res).is_err());
    // Duplicate VP8X header.
    let mut dup_vp8x = webp_raw.clone();
    dup_vp8x.extend_from_slice(&webp_raw[12..30]);
    let new_sz = (dup_vp8x.len() - 8) as u32;
    dup_vp8x[4..8].copy_from_slice(&new_sz.to_le_bytes());
    assert!(inspect_avatar_image(&dup_vp8x).is_err());
    // Excessive WebP frame count.
    let mut many = webp_raw[..frame_at].to_vec();
    for _ in 0..(MAX_AVATAR_FRAMES + 1) {
        many.extend_from_slice(&webp_raw[frame_at..end]);
    }
    let many_sz = (many.len() - 8) as u32;
    many[4..8].copy_from_slice(&many_sz.to_le_bytes());
    assert!(preflight_avatar_webp(&many).is_err());
}

#[test]
fn test_avatar_cache_previous_retention_chunk_cache_and_asset_reply() {
    let dir = TempDirGuard::new("avatar-cache");
    let storage = AssetStorage::new(dir.path());
    let chunk_cache = AvatarChunkCache::new();
    let png = tiny_png();
    let gif = tiny_gif();

    // First store -> changed=true; identical store -> changed=false; new store -> keeps previous.
    assert!(
        storage
            .store_avatar("uid", ".png", &png, Some(&chunk_cache))
            .unwrap()
    );
    assert!(
        !storage
            .store_avatar("uid", ".png", &png, Some(&chunk_cache))
            .unwrap()
    );
    let key = format!("{}\0uid", storage.root_dir_key());
    chunk_cache.put(
        key.clone(),
        AvatarChunkEntry {
            raw: b"stale".to_vec(),
            content_type: "image/png".into(),
            at: Instant::now(),
        },
    );
    assert!(
        storage
            .store_avatar("uid", ".gif", &gif, Some(&chunk_cache))
            .unwrap()
    );
    // Storing a new avatar invalidates the chunk cache!
    assert!(chunk_cache.get(&key, Instant::now()).is_none());

    // Both current (gif) and previous (png) match by SHA-256; other hashes/users do not.
    assert_eq!(
        storage.cached_avatar("uid", &avatar_sum(&gif)).unwrap().0,
        gif
    );
    assert_eq!(
        storage.cached_avatar("uid", &avatar_sum(&png)).unwrap().0,
        png
    );
    assert!(matches!(
        storage.cached_avatar("uid", &avatar_sum(b"other")),
        Err(AssetError::NotFound)
    ));
    assert!(matches!(
        storage.cached_avatar("other-uid", &avatar_sum(&png)),
        Err(AssetError::NotFound)
    ));

    // Pruning with future timestamp removes expired previous avatar.
    assert_eq!(
        storage
            .prune_avatar_previous(
                SystemTime::now() + AVATAR_PREVIOUS_TTL + Duration::from_secs(60)
            )
            .unwrap(),
        1
    );
    assert!(
        !dir.path()
            .join(AVATAR_PREVIOUS_DIR)
            .join(format!("{}.png", avatar_asset_base("uid")))
            .exists()
    );

    // Chunk cache TTL & size cap.
    let now = Instant::now();
    chunk_cache.put(
        "k1".into(),
        AvatarChunkEntry {
            raw: vec![1, 2, 3],
            content_type: "image/png".into(),
            at: now,
        },
    );
    assert!(
        chunk_cache
            .get("k1", now + Duration::from_secs(5))
            .is_some()
    );
    assert!(
        chunk_cache
            .get("k1", now + AVATAR_CHUNK_CACHE_TTL + Duration::from_secs(1))
            .is_none()
    );
    for i in 0..(AVATAR_CHUNK_CACHE_SIZE * 2) {
        chunk_cache.put(
            format!("entry-{i}"),
            AvatarChunkEntry {
                raw: vec![i as u8],
                content_type: "image/png".into(),
                at: now + Duration::from_millis(i as u64),
            },
        );
    }
    assert!(chunk_cache.len() <= AVATAR_CHUNK_CACHE_SIZE);

    // asset_reply chunked & unchunked parity.
    let big: Vec<u8> = (0..(ASSET_CHUNK_SIZE * 2 + 5))
        .map(|i| (i & 0xff) as u8)
        .collect();
    let (whole, chunk) = asset_reply(&big, AssetChunkRequest::default()).unwrap();
    assert_eq!(chunk, AssetChunk::default());
    assert_eq!(whole, b64(&big));

    let mut reassembled = Vec::new();
    let mut offset = 0i64;
    while (offset as usize) < big.len() {
        let (piece_b64, c) = asset_reply(
            &big,
            AssetChunkRequest {
                chunked: true,
                offset,
            },
        )
        .unwrap();
        let piece = BASE64_STANDARD.decode(piece_b64).unwrap();
        assert_eq!(c.offset, offset);
        assert_eq!(c.total, big.len() as i64);
        assert_eq!(c.sha256, avatar_sum(&big));
        assert!(!piece.is_empty() && piece.len() <= ASSET_CHUNK_SIZE);
        reassembled.extend_from_slice(&piece);
        offset += piece.len() as i64;
    }
    assert_eq!(reassembled, big);
    assert!(
        asset_reply(
            &big,
            AssetChunkRequest {
                chunked: true,
                offset: -1
            }
        )
        .is_none()
    );
    assert!(
        asset_reply(
            &big,
            AssetChunkRequest {
                chunked: true,
                offset: big.len() as i64
            }
        )
        .is_none()
    );
}

// =========================================================================
// 4. Avatar, Channel Icon & Server Branding Control Handlers
// =========================================================================

#[tokio::test]
async fn test_avatar_channel_icon_and_branding_handlers_end_to_end() {
    let dir = TempDirGuard::new("asset-handlers");
    let ext = Arc::new(FilesAssetsExtension::new());
    let policy = RolePolicy {
        revision: 1,
        owner_id: 99,
        everyone_id: 10,
        roles: vec![Role {
            id: 10,
            name: "@everyone".into(),
            permissions: vec![Capability::VIEW_CHANNEL],
            ..Default::default()
        }],
        channels: vec![
            ChannelPolicy {
                channel_id: 1,
                ..Default::default()
            },
            ChannelPolicy {
                channel_id: 2,
                overrides: vec![RoleOverride {
                    role_id: 10,
                    user_id: 0,
                    capability: Capability::VIEW_CHANNEL,
                    effect: OverrideEffect::DENY,
                }],
                ..Default::default()
            },
        ],
        ..Default::default()
    };
    let auth = Arc::new(StaticRoleAuthority::new(policy));
    let (server, state, _) = build_test_server(dir.path(), Arc::clone(&auth), ext, |_| {});
    let (owner, mut owner_rx) = make_client(&server, "c-owner", "owner-uid", 99);
    let (member, mut member_rx) = make_client(&server, "c-member", "member-uid", 2);
    let (guest, mut guest_rx) = make_client(&server, "c-guest", "guest:1", 0);
    // Register owner and member in server client registry so live visibility sees them.
    let _ = state.move_client("c-owner", 1);
    let _ = state.move_client("c-member", 1);

    let png = tiny_png();
    let gif = tiny_gif();

    // Member without UploadAvatar is denied; guest even if granted is denied.
    server
        .dispatch(
            &member,
            &make_frame(
                MSG_AVATAR_SET,
                &AvatarSet {
                    ack_requested: true,
                    data_base64: b64(&png),
                    ..Default::default()
                },
            ),
        )
        .await
        .unwrap();
    let err: WireError = decode(Some(&read_one_frame(&mut member_rx).await)).unwrap();
    assert_eq!(err.code, ERR_CODE_PERMISSION_DENIED);

    // Owner uploads avatar with ack_requested=true -> AssetMutationSaved!
    server
        .dispatch(
            &owner,
            &make_frame(
                MSG_AVATAR_SET,
                &AvatarSet {
                    ack_requested: true,
                    data_base64: b64(&png),
                    ..Default::default()
                },
            ),
        )
        .await
        .unwrap();
    let saved: AssetMutationSaved = decode(Some(&read_one_frame(&mut owner_rx).await)).unwrap();
    assert_eq!(saved.operation, MSG_AVATAR_SET);
    assert_eq!(saved.client_id, "c-owner");

    // Owner replaces avatar with gif, then reverts to png by SHA-256 cache hit!
    server
        .dispatch(
            &owner,
            &make_frame(
                MSG_AVATAR_SET,
                &AvatarSet {
                    ack_requested: true,
                    data_base64: b64(&gif),
                    ..Default::default()
                },
            ),
        )
        .await
        .unwrap();
    let _ = read_one_frame(&mut owner_rx).await;

    server
        .dispatch(
            &owner,
            &make_frame(
                MSG_AVATAR_SET,
                &AvatarSet {
                    ack_requested: true,
                    sha256: avatar_sum(&png),
                    ..Default::default()
                },
            ),
        )
        .await
        .unwrap();
    let saved: AssetMutationSaved = decode(Some(&read_one_frame(&mut owner_rx).await)).unwrap();
    assert_eq!(saved.operation, MSG_AVATAR_SET);

    // Self avatar lookup returns the reverted PNG.
    server
        .dispatch(
            &owner,
            &make_frame(
                MSG_AVATAR_GET,
                &AvatarGet {
                    unique_id: "owner-uid".into(),
                    ..Default::default()
                },
            ),
        )
        .await
        .unwrap();
    let data: AvatarData = decode(Some(&read_one_frame(&mut owner_rx).await)).unwrap();
    assert_eq!(data.data_base64, b64(&png));
    assert_eq!(data.content_type, "image/png");

    // Self lookup for member with no uploaded avatar returns default WebP portrait!
    server
        .dispatch(
            &member,
            &make_frame(
                MSG_AVATAR_GET,
                &AvatarGet {
                    unique_id: "member-uid".into(),
                    ..Default::default()
                },
            ),
        )
        .await
        .unwrap();
    let default_av: AvatarData = decode(Some(&read_one_frame(&mut member_rx).await)).unwrap();
    assert_eq!(default_av.content_type, "image/webp");
    assert!(!default_av.data_base64.is_empty());

    // Offline/unknown user avatar lookup returns NotFound (live visibility enforced).
    server
        .dispatch(
            &member,
            &make_frame(
                MSG_AVATAR_GET,
                &AvatarGet {
                    unique_id: "offline-uid".into(),
                    ..Default::default()
                },
            ),
        )
        .await
        .unwrap();
    let err: WireError = decode(Some(&read_one_frame(&mut member_rx).await)).unwrap();
    assert_eq!(err.code, ERR_CODE_NOT_FOUND);

    // Channel icon set (RoleChannelIconSet -> RoleChannelIconSaved) on hidden channel 2.
    server
        .dispatch(
            &owner,
            &make_frame(
                MSG_ROLE_CHANNEL_ICON_SET,
                &ChannelIconSet {
                    channel_id: 2,
                    data_base64: b64(&png),
                    ..Default::default()
                },
            ),
        )
        .await
        .unwrap();
    let f = read_one_frame(&mut owner_rx).await;
    assert_eq!(MessageType(f.msg_type), MSG_ROLE_CHANNEL_ICON_SAVED);
    let saved: RoleChannelIconSaved = decode(Some(&f)).unwrap();
    assert_eq!(saved.channel_id, 2);

    // Member cannot read channel 2's icon (ViewChannel denied).
    server
        .dispatch(
            &member,
            &make_frame(MSG_CHANNEL_ICON_GET, &ChannelIconGet { channel_id: 2 }),
        )
        .await
        .unwrap();
    let err: WireError = decode(Some(&read_one_frame(&mut member_rx).await)).unwrap();
    assert_eq!(err.code, ERR_CODE_PERMISSION_DENIED);

    // Owner copies icon from channel 2 to channel 1; member can now read channel 1's icon.
    server
        .dispatch(
            &owner,
            &make_frame(
                MSG_CHANNEL_ICON_SET,
                &ChannelIconSet {
                    channel_id: 1,
                    copy_from_channel_id: 2,
                    ..Default::default()
                },
            ),
        )
        .await
        .unwrap();
    server
        .dispatch(
            &member,
            &make_frame(MSG_CHANNEL_ICON_GET, &ChannelIconGet { channel_id: 1 }),
        )
        .await
        .unwrap();
    let icon: ChannelIconData = decode(Some(&read_one_frame(&mut member_rx).await)).unwrap();
    assert_eq!(icon.channel_id, 1);
    assert_eq!(icon.data_base64, b64(&png));

    // Server banner & server icon: non-manager denied, owner succeeds with ack + chunked get.
    server
        .dispatch(
            &member,
            &make_frame(
                MSG_SERVER_BANNER_SET,
                &ServerBannerSet {
                    ack_requested: true,
                    data_base64: b64(&png),
                },
            ),
        )
        .await
        .unwrap();
    let err: WireError = decode(Some(&read_one_frame(&mut member_rx).await)).unwrap();
    assert_eq!(err.code, ERR_CODE_PERMISSION_DENIED);

    server
        .dispatch(
            &owner,
            &make_frame(
                MSG_SERVER_BANNER_SET,
                &ServerBannerSet {
                    ack_requested: true,
                    data_base64: b64(&png),
                },
            ),
        )
        .await
        .unwrap();
    let saved: AssetMutationSaved = decode(Some(&read_one_frame(&mut owner_rx).await)).unwrap();
    assert_eq!(saved.operation, MSG_SERVER_BANNER_SET);

    server
        .dispatch(
            &member,
            &make_frame(MSG_SERVER_BANNER_GET, &ServerBannerGet),
        )
        .await
        .unwrap();
    let banner: ServerBannerData = decode(Some(&read_one_frame(&mut member_rx).await)).unwrap();
    assert_eq!(banner.data_base64, b64(&png));
    assert_eq!(banner.content_type, "image/png");

    server
        .dispatch(
            &owner,
            &make_frame(
                MSG_SERVER_ICON_SET,
                &ServerIconSet {
                    ack_requested: true,
                    data_base64: b64(&gif),
                },
            ),
        )
        .await
        .unwrap();
    let saved: AssetMutationSaved = decode(Some(&read_one_frame(&mut owner_rx).await)).unwrap();
    assert_eq!(saved.operation, MSG_SERVER_ICON_SET);

    server
        .dispatch(
            &member,
            &make_frame(
                MSG_SERVER_ICON_GET,
                &ServerIconGet {
                    chunk: AssetChunkRequest {
                        chunked: true,
                        offset: 0,
                    },
                },
            ),
        )
        .await
        .unwrap();
    let sicon: ServerIconData = decode(Some(&read_one_frame(&mut member_rx).await)).unwrap();
    assert_eq!(sicon.data_base64, b64(&gif));
    assert_eq!(sicon.content_type, "image/gif");
    assert_eq!(sicon.chunk.total, gif.len() as i64);

    // Grant UploadAvatar to @everyone -> guest still blocked from avatar upload.
    auth.set_policy(RolePolicy {
        revision: 2,
        owner_id: 99,
        everyone_id: 10,
        roles: vec![Role {
            id: 10,
            name: "@everyone".into(),
            permissions: vec![Capability::VIEW_CHANNEL, Capability::UPLOAD_AVATAR],
            ..Default::default()
        }],
        ..Default::default()
    });
    server
        .dispatch(
            &guest,
            &make_frame(
                MSG_AVATAR_SET,
                &AvatarSet {
                    data_base64: b64(&png),
                    ..Default::default()
                },
            ),
        )
        .await
        .unwrap();
    let err: WireError = decode(Some(&read_one_frame(&mut guest_rx).await)).unwrap();
    assert_eq!(err.code, ERR_CODE_PERMISSION_DENIED);
}

// =========================================================================
// 5. Link Preview Handler, Per-User In-Flight Guard & Composition (link_preview.go)
// =========================================================================

#[tokio::test]
async fn test_link_preview_handler_busy_ssrf_and_composition() {
    let dir = TempDirGuard::new("link-preview");
    let html = b"<html><head><title>Hello Rust</title><meta property=\"og:description\" content=\"Wave 6C-2\"></head></html>".to_vec();
    let svc = LinkPreviewService::with_transport(Arc::new(MockPreviewTransport { html }));
    let ext = Arc::new(FilesAssetsExtension::new().with_link_preview_service(svc));
    let auth = Arc::new(StaticRoleAuthority::with_everyone_caps(99, &[]));
    let (server, _, _) = build_test_server(dir.path(), auth, Arc::clone(&ext), |_| {});

    assert_eq!(ext.capabilities(&server), vec![CAPABILITY_LINK_PREVIEW]);

    // Compose with ChatContentExtension and verify capability union.
    let chat_ext = Arc::new(ChatContentExtension::new());
    let composite = CompositeExtensionDispatcher::new(vec![
        Arc::clone(&chat_ext) as Arc<dyn ExtensionDispatcher>,
        Arc::clone(&ext) as Arc<dyn ExtensionDispatcher>,
    ]);
    assert!(
        composite
            .capabilities(&server)
            .contains(&CAPABILITY_LINK_PREVIEW)
    );
    assert!(
        !composite
            .capabilities(&server)
            .contains(&CAPABILITY_CONVERSATION_ACTIVITY)
    );

    let (user, mut user_rx) = make_client(&server, "c-lp1", "user-uid", 2);
    let (other, mut other_rx) = make_client(&server, "c-lp2", "other-uid", 3);

    // Oversized resource rejected as malformed.
    server
        .dispatch(
            &user,
            &make_frame(
                MSG_LINK_PREVIEW_REQUEST,
                &LinkPreviewRequest {
                    provider: "web".into(),
                    resource: "x".repeat(2049),
                },
            ),
        )
        .await
        .unwrap();
    let err: WireError = decode(Some(&read_one_frame(&mut user_rx).await)).unwrap();
    assert_eq!(err.code, ERR_CODE_MALFORMED);

    // Local/SSRF target rejected with ERR_CODE_UNAVAILABLE.
    server
        .dispatch(
            &user,
            &make_frame(
                MSG_LINK_PREVIEW_REQUEST,
                &LinkPreviewRequest {
                    provider: "web".into(),
                    resource: "https://127.0.0.1/".into(),
                },
            ),
        )
        .await
        .unwrap();
    let err: WireError = decode(Some(&read_one_frame(&mut user_rx).await)).unwrap();
    assert_eq!(err.code, ERR_CODE_UNAVAILABLE);
    assert_eq!(err.origin_type, MSG_LINK_PREVIEW_REQUEST.raw());

    // Per-user single-in-flight check: marking user-uid busy rejects user-uid
    // while allowing other-uid to succeed via the mock transport!
    ext.preview_in_flight().mark_busy("user-uid");
    server
        .dispatch(
            &user,
            &make_frame(
                MSG_LINK_PREVIEW_REQUEST,
                &LinkPreviewRequest {
                    provider: "web".into(),
                    resource: "https://example.com/page".into(),
                },
            ),
        )
        .await
        .unwrap();
    let err: WireError = decode(Some(&read_one_frame(&mut user_rx).await)).unwrap();
    assert_eq!(err.code, ERR_CODE_UNAVAILABLE);
    assert_eq!(err.message, "link preview busy");

    server
        .dispatch(
            &other,
            &make_frame(
                MSG_LINK_PREVIEW_REQUEST,
                &LinkPreviewRequest {
                    provider: "web".into(),
                    resource: "https://example.com/page".into(),
                },
            ),
        )
        .await
        .unwrap();
    let f = read_one_frame(&mut other_rx).await;
    assert_eq!(MessageType(f.msg_type), MSG_LINK_PREVIEW_RESULT);
    let res: LinkPreviewResult = decode(Some(&f)).unwrap();
    assert_eq!(res.title, "Hello Rust");
    assert_eq!(res.description, "Wave 6C-2");

    // Releasing user-uid lets their next request succeed too.
    ext.preview_in_flight().release("user-uid");
    server
        .dispatch(
            &user,
            &make_frame(
                MSG_LINK_PREVIEW_REQUEST,
                &LinkPreviewRequest {
                    provider: "web".into(),
                    resource: "https://example.com/page".into(),
                },
            ),
        )
        .await
        .unwrap();
    let f = read_one_frame(&mut user_rx).await;
    assert_eq!(MessageType(f.msg_type), MSG_LINK_PREVIEW_RESULT);
    assert_eq!(ext.preview_in_flight().active_count(), 0);

    // Independent per-session link preview rate budget (12 burst, does not exhaust Ping).
    let budget = SessionRequestBudget::new();
    let now = system_time_to_go(SystemTime::now());
    for _ in 0..12 {
        assert!(budget.allow(MSG_LINK_PREVIEW_REQUEST, now));
    }
    assert!(!budget.allow(MSG_LINK_PREVIEW_REQUEST, now));
    assert!(budget.allow(MSG_PING, now));
}

// =========================================================================
// 6. Targeted Pre-Merge Review Regression Tests
// =========================================================================

struct FakeAuth {
    user: User,
}

#[async_trait]
impl AuthBackend for FakeAuth {
    async fn authenticate_identifier(
        &self,
        identifier: &str,
        _password: &str,
    ) -> Result<Option<User>, BackendError> {
        if identifier == self.user.unique_id || identifier == self.user.nickname {
            Ok(Some(self.user.clone()))
        } else {
            Ok(None)
        }
    }

    async fn authenticate_identity_challenge(
        &self,
        _unique_id: &str,
        _server_binding: &str,
        _challenge: &[u8],
        _signature: &[u8],
    ) -> Result<(String, bool), BackendError> {
        Err(BackendError::Unavailable("not used".into()))
    }

    async fn lookup_user(&self, unique_id: &str) -> Result<User, BackendError> {
        if unique_id == self.user.unique_id {
            Ok(self.user.clone())
        } else {
            Err(BackendError::UserNotFound)
        }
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

fn build_riff_webp(chunks: &[(&[u8; 4], &[u8])]) -> Vec<u8> {
    let mut body = Vec::new();
    body.extend_from_slice(b"WEBP");
    for (fourcc, data) in chunks {
        body.extend_from_slice(*fourcc);
        body.extend_from_slice(&(data.len() as u32).to_le_bytes());
        body.extend_from_slice(data);
        if data.len() % 2 == 1 {
            body.push(0);
        }
    }
    let mut out = Vec::with_capacity(8 + body.len());
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(body.len() as u32).to_le_bytes());
    out.extend_from_slice(&body);
    out
}

fn vp8x_payload(flags: u8, w: u32, h: u32) -> [u8; 10] {
    let mut p = [0u8; 10];
    p[0] = flags;
    let wm1 = w - 1;
    let hm1 = h - 1;
    p[4] = (wm1 & 0xff) as u8;
    p[5] = ((wm1 >> 8) & 0xff) as u8;
    p[6] = ((wm1 >> 16) & 0xff) as u8;
    p[7] = (hm1 & 0xff) as u8;
    p[8] = ((hm1 >> 8) & 0xff) as u8;
    p[9] = ((hm1 >> 16) & 0xff) as u8;
    p
}

fn vp8_keyframe_header(w: u16, h: u16) -> [u8; 10] {
    let mut d = [0u8; 10];
    // Bit 0 == 0 marks a VP8 keyframe; bytes 3..6 are the 0x9d 0x01 0x2a start code.
    d[3] = 0x9d;
    d[4] = 0x01;
    d[5] = 0x2a;
    d[6..8].copy_from_slice(&(w & 0x3fff).to_le_bytes());
    d[8..10].copy_from_slice(&(h & 0x3fff).to_le_bytes());
    d
}

fn vp8l_header(w: u32, h: u32) -> [u8; 5] {
    let mut d = [0u8; 5];
    d[0] = 0x2f;
    let bits = ((w - 1) & 0x3fff) | (((h - 1) & 0x3fff) << 14);
    d[1..5].copy_from_slice(&bits.to_le_bytes());
    d
}

#[tokio::test]
async fn test_dispatch_routes_all_nine_asset_messages_to_extension_and_falls_back() {
    let cfg_dir = TempDirGuard::new("dispatch-cfg-root");
    let ext_dir = TempDirGuard::new("dispatch-ext-root");
    let ext = Arc::new(FilesAssetsExtension::new().with_asset_root(ext_dir.path()));
    let auth = test_role_authority(99, &[Capability::VIEW_CHANNEL]);
    let (server, _, _) = build_test_server(cfg_dir.path(), Arc::clone(&auth), ext, |_| {});
    let (owner, mut rx) = make_client(&server, "c-owner", "owner-uid", 99);
    let png = tiny_png();
    let gif = tiny_gif();

    // 1. MSG_AVATAR_SET -> writes to ext_dir (NOT cfg_dir)
    server
        .dispatch(
            &owner,
            &make_frame(
                MSG_AVATAR_SET,
                &AvatarSet {
                    ack_requested: true,
                    data_base64: b64(&png),
                    ..Default::default()
                },
            ),
        )
        .await
        .unwrap();
    let saved: AssetMutationSaved = decode(Some(&read_one_frame(&mut rx).await)).unwrap();
    assert_eq!(saved.operation, MSG_AVATAR_SET);
    assert!(
        ext_dir
            .path()
            .join("avatars")
            .join(format!("{}.png", avatar_asset_base("owner-uid")))
            .exists(),
        "MSG_AVATAR_SET must route to FilesAssetsExtension"
    );
    assert!(!cfg_dir.path().join("avatars").exists());

    // 2. MSG_AVATAR_GET -> reads from ext_dir
    server
        .dispatch(
            &owner,
            &make_frame(
                MSG_AVATAR_GET,
                &AvatarGet {
                    unique_id: "owner-uid".into(),
                    ..Default::default()
                },
            ),
        )
        .await
        .unwrap();
    let av: AvatarData = decode(Some(&read_one_frame(&mut rx).await)).unwrap();
    assert_eq!(av.data_base64, b64(&png));

    // 3. MSG_ROLE_CHANNEL_ICON_SET -> writes to ext_dir/icons/2.png
    server
        .dispatch(
            &owner,
            &make_frame(
                MSG_ROLE_CHANNEL_ICON_SET,
                &ChannelIconSet {
                    channel_id: 2,
                    data_base64: b64(&png),
                    ..Default::default()
                },
            ),
        )
        .await
        .unwrap();
    let rsaved: RoleChannelIconSaved = decode(Some(&read_one_frame(&mut rx).await)).unwrap();
    assert_eq!(rsaved.channel_id, 2);
    assert!(ext_dir.path().join("icons/2.png").exists());
    assert!(!cfg_dir.path().join("icons").exists());

    // 4. MSG_CHANNEL_ICON_SET -> writes to ext_dir/icons/1.gif
    server
        .dispatch(
            &owner,
            &make_frame(
                MSG_CHANNEL_ICON_SET,
                &ChannelIconSet {
                    channel_id: 1,
                    data_base64: b64(&gif),
                    ..Default::default()
                },
            ),
        )
        .await
        .unwrap();
    assert!(ext_dir.path().join("icons/1.gif").exists());

    // 5. MSG_CHANNEL_ICON_GET -> reads from ext_dir
    server
        .dispatch(
            &owner,
            &make_frame(MSG_CHANNEL_ICON_GET, &ChannelIconGet { channel_id: 1 }),
        )
        .await
        .unwrap();
    let cicon: ChannelIconData = decode(Some(&read_one_frame(&mut rx).await)).unwrap();
    assert_eq!(cicon.data_base64, b64(&gif));

    // 6. MSG_SERVER_BANNER_SET & 7. MSG_SERVER_BANNER_GET -> ext_dir
    server
        .dispatch(
            &owner,
            &make_frame(
                MSG_SERVER_BANNER_SET,
                &ServerBannerSet {
                    ack_requested: true,
                    data_base64: b64(&png),
                },
            ),
        )
        .await
        .unwrap();
    let _: AssetMutationSaved = decode(Some(&read_one_frame(&mut rx).await)).unwrap();
    assert!(ext_dir.path().join("server_banner.png").exists());
    assert!(!cfg_dir.path().join("server_banner.png").exists());

    server
        .dispatch(&owner, &make_frame(MSG_SERVER_BANNER_GET, &ServerBannerGet))
        .await
        .unwrap();
    let banner: ServerBannerData = decode(Some(&read_one_frame(&mut rx).await)).unwrap();
    assert_eq!(banner.data_base64, b64(&png));

    // 8. MSG_SERVER_ICON_SET & 9. MSG_SERVER_ICON_GET -> ext_dir
    server
        .dispatch(
            &owner,
            &make_frame(
                MSG_SERVER_ICON_SET,
                &ServerIconSet {
                    ack_requested: true,
                    data_base64: b64(&gif),
                },
            ),
        )
        .await
        .unwrap();
    let _: AssetMutationSaved = decode(Some(&read_one_frame(&mut rx).await)).unwrap();
    assert!(ext_dir.path().join("server_icon.gif").exists());
    assert!(!cfg_dir.path().join("server_icon.gif").exists());

    server
        .dispatch(
            &owner,
            &make_frame(MSG_SERVER_ICON_GET, &ServerIconGet::default()),
        )
        .await
        .unwrap();
    let sicon: ServerIconData = decode(Some(&read_one_frame(&mut rx).await)).unwrap();
    assert_eq!(sicon.data_base64, b64(&gif));

    // Fallback: without extension_dispatcher, TcpServer handles assets directly in cfg_dir.
    let fb_dir = TempDirGuard::new("dispatch-fallback");
    let state_fb = Arc::new(StateManager::new());
    let mut cfg_fb = Config::default();
    cfg_fb.file_root = fb_dir.path().to_string_lossy().into_owned();
    let srv_fb = TcpServer::new(
        cfg_fb,
        Deps {
            state: Some(state_fb),
            authority: Some(auth),
            ..Default::default()
        },
    );
    let (owner_fb, mut rx_fb) = make_client(&srv_fb, "c-fb", "owner-uid", 99);
    srv_fb
        .dispatch(
            &owner_fb,
            &make_frame(
                MSG_SERVER_BANNER_SET,
                &ServerBannerSet {
                    ack_requested: true,
                    data_base64: b64(&png),
                },
            ),
        )
        .await
        .unwrap();
    let saved_fb: AssetMutationSaved = decode(Some(&read_one_frame(&mut rx_fb).await)).unwrap();
    assert_eq!(saved_fb.operation, MSG_SERVER_BANNER_SET);
    assert!(fb_dir.path().join("server_banner.png").exists());
}

#[test]
fn test_webp_vp8x_bitstream_dimension_mismatch_bomb_rejected() {
    // Static WebP: VP8X claims 1x1 while VP8 keyframe claims 4097x4097 (bomb).
    let vp8x_1x1 = vp8x_payload(0, 1, 1);
    let vp8_bomb = vp8_keyframe_header(4097, 4097);
    let static_vp8_bomb = build_riff_webp(&[(b"VP8X", &vp8x_1x1), (b"VP8 ", &vp8_bomb)]);
    assert!(validate_static_image_container(&static_vp8_bomb).is_err());
    assert!(inspect_asset_image(&static_vp8_bomb).is_err());

    // Static WebP: VP8X claims 1x1 while VP8 keyframe claims 2x2 (mismatch).
    let vp8_2x2 = vp8_keyframe_header(2, 2);
    let static_vp8_mismatch = build_riff_webp(&[(b"VP8X", &vp8x_1x1), (b"VP8 ", &vp8_2x2)]);
    assert!(validate_static_image_container(&static_vp8_mismatch).is_err());

    // Static WebP: VP8X claims 1x1 while VP8L claims 4097x4097 (bomb) or 2x2 (mismatch).
    let vp8l_bomb = vp8l_header(4097, 4097);
    let static_vp8l_bomb = build_riff_webp(&[(b"VP8X", &vp8x_1x1), (b"VP8L", &vp8l_bomb)]);
    assert!(validate_static_image_container(&static_vp8l_bomb).is_err());
    let vp8l_2x2 = vp8l_header(2, 2);
    let static_vp8l_mismatch = build_riff_webp(&[(b"VP8X", &vp8x_1x1), (b"VP8L", &vp8l_2x2)]);
    assert!(validate_static_image_container(&static_vp8l_mismatch).is_err());

    // Animated WebP: VP8X + ANMF claim 1x1 while inner VP8 / VP8L claims 4097x4097 or 2x2.
    let vp8x_anim_1x1 = vp8x_payload(0x02, 1, 1);
    let anim = [0u8; 6];
    let make_anmf = |sub_fourcc: &[u8; 4], sub_payload: &[u8]| -> Vec<u8> {
        let mut anmf = vec![0u8; 16]; // x=0, y=0, w-1=0 (1), h-1=0 (1), dur=0, flags=0
        anmf.extend_from_slice(sub_fourcc);
        anmf.extend_from_slice(&(sub_payload.len() as u32).to_le_bytes());
        anmf.extend_from_slice(sub_payload);
        if sub_payload.len() % 2 == 1 {
            anmf.push(0);
        }
        anmf
    };
    let anim_vp8_bomb = build_riff_webp(&[
        (b"VP8X", &vp8x_anim_1x1),
        (b"ANIM", &anim),
        (b"ANMF", &make_anmf(b"VP8 ", &vp8_bomb)),
    ]);
    assert!(preflight_avatar_webp(&anim_vp8_bomb).is_err());
    assert!(inspect_avatar_image(&anim_vp8_bomb).is_err());

    let anim_vp8l_mismatch = build_riff_webp(&[
        (b"VP8X", &vp8x_anim_1x1),
        (b"ANIM", &anim),
        (b"ANMF", &make_anmf(b"VP8L", &vp8l_2x2)),
    ]);
    assert!(preflight_avatar_webp(&anim_vp8l_mismatch).is_err());
    assert!(inspect_avatar_image(&anim_vp8l_mismatch).is_err());
}

#[test]
fn test_truncated_anmf_subchunk_rejected_without_panic() {
    // Directly test webp_chunk on every truncated length 0..=7 (previously panicked!).
    for len in 0..=7usize {
        let buf = vec![0u8; len];
        assert!(webp_chunk(&buf, 0).is_err(), "len={len} must return Err");
    }

    // Animated WebP with a 1..=7 byte ANMF subchunk payload must return Err without panic.
    let vp8x_anim = vp8x_payload(0x02, 1, 1);
    let anim = [0u8; 6];
    for sub_len in 1..=7usize {
        let mut anmf = vec![0u8; 16 + sub_len];
        anmf[16..].fill(b'V');
        let raw = build_riff_webp(&[(b"VP8X", &vp8x_anim), (b"ANIM", &anim), (b"ANMF", &anmf)]);
        assert!(
            preflight_avatar_webp(&raw).is_err(),
            "sub_len={sub_len} must be rejected without panic"
        );
    }
}

#[tokio::test]
async fn test_shared_conversation_file_access_revocation_between_extensions() {
    let group_id = "22222222-2222-4222-8222-222222222222";
    let group_folder = format!("private-groups/{group_id}");
    let vcx_name = format!("{}.vcx", "b".repeat(32));

    let conv_store = Arc::new(FakeConversationStore::default());
    conv_store
        .members
        .lock()
        .unwrap()
        .insert(group_id.to_string(), vec![("alice".to_string(), false)]);

    let chat_ext = Arc::new(ChatContentExtension::new());
    let shared_access = chat_ext.conversation_file_access();
    let files_ext = Arc::new(
        FilesAssetsExtension::new()
            .with_conversation_store(Arc::clone(&conv_store) as _)
            .with_conversation_file_access(shared_access),
    );
    assert!(Arc::ptr_eq(
        &chat_ext.conversation_file_access(),
        files_ext.conversation_file_access(),
    ));

    // Authorize populates the shared cache.
    files_ext
        .authorize_conversation_file("alice", &group_folder, "upload", &vcx_name)
        .await
        .expect("alice authorized");
    assert!(
        files_ext
            .conversation_file_access()
            .cached("alice", group_id, Instant::now())
    );

    // Removing alice from the group & revoking via ChatContentExtension immediately
    // invalidates FilesAssetsExtension's cache!
    conv_store.members.lock().unwrap().clear();
    chat_ext
        .conversation_file_access()
        .revoke("alice", group_id);
    assert!(
        !files_ext
            .conversation_file_access()
            .cached("alice", group_id, Instant::now())
    );

    let (server_w, _rx) = duplex(1024);
    let client = Client::new(
        "c-alice".into(),
        "127.0.0.1:45000".into(),
        false,
        String::new(),
        "tcp",
        Some(Box::new(server_w)),
    );
    client.set_identity("alice", "alice", 2, false);
    let ctx = RequestContext::new().with_transfer_folder(group_folder);
    let res = files_ext
        .guard_conversation_transfer(&ctx, &client, 0)
        .await;
    assert!(matches!(res, Err(FtError::AccessRevoked)));
}

#[test]
fn test_cached_avatar_preserves_future_mtime_and_legacy_backup_and_symlink_prune_guard() {
    let dir = TempDirGuard::new("avatar-future-legacy");
    let storage = AssetStorage::new(dir.path());
    let png = tiny_png();
    let gif = tiny_gif();

    // 1. Legacy current avatar preserved into avatars-previous before first replacement.
    let avatars_dir = dir.path().join("avatars");
    fs::create_dir_all(&avatars_dir).unwrap();
    fs::write(avatars_dir.join("legacy-uid.png"), &png).unwrap();
    assert!(
        storage
            .store_avatar("legacy-uid", ".gif", &gif, None)
            .unwrap()
    );
    assert!(!avatars_dir.join("legacy-uid.png").exists());
    let (prev_raw, prev_ext) = storage
        .cached_avatar("legacy-uid", &avatar_sum(&png))
        .expect("legacy avatar must be preserved in avatars-previous");
    assert_eq!(prev_raw, png);
    assert_eq!(prev_ext, ".png");

    // 2. Future-dated mtime on avatars-previous must NOT be treated as expired or deleted.
    let prev_path = dir
        .path()
        .join(AVATAR_PREVIOUS_DIR)
        .join(format!("{}.png", avatar_asset_base("legacy-uid")));
    let future = SystemTime::now() + Duration::from_secs(3600);
    fs::OpenOptions::new()
        .write(true)
        .open(&prev_path)
        .unwrap()
        .set_modified(future)
        .unwrap();
    let (got, ext) = storage
        .cached_avatar("legacy-uid", &avatar_sum(&png))
        .expect("future-mtime previous avatar must be preserved");
    assert_eq!(got, png);
    assert_eq!(ext, ".png");
    assert!(prev_path.exists());

    // 3. Symlink at avatars-previous must be rejected by prune_avatar_previous without touching live avatars.
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        let sym_dir = TempDirGuard::new("prune-symlink");
        let sym_storage = AssetStorage::new(sym_dir.path());
        sym_storage.write_avatar("victim", ".png", &png).unwrap();
        symlink(
            sym_dir.path().join("avatars"),
            sym_dir.path().join(AVATAR_PREVIOUS_DIR),
        )
        .unwrap();
        let err = sym_storage
            .prune_avatar_previous(
                SystemTime::now() + AVATAR_PREVIOUS_TTL + Duration::from_secs(60),
            )
            .unwrap_err();
        assert!(matches!(err, AssetError::Unsafe(_)), "err={err:?}");
        assert!(sym_storage.read_avatar("victim").is_ok());
    }
}

#[test]
fn avatar_cleanup_deletes_only_expired_previous_avatars() {
    let dir = TempDirGuard::new("prune-only-previous");
    let storage = AssetStorage::new(dir.path());
    let png = tiny_png();
    let gif = tiny_gif();
    for uid in ["old", "fresh"] {
        storage.store_avatar(uid, ".png", &png, None).unwrap();
        storage.store_avatar(uid, ".gif", &gif, None).unwrap();
    }
    let previous = dir.path().join(AVATAR_PREVIOUS_DIR);
    fs::create_dir(previous.join("folder")).unwrap();
    let age = |path: std::path::PathBuf, age: Duration| {
        fs::OpenOptions::new()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(SystemTime::now() - age)
            .unwrap();
    };
    let day = Duration::from_secs(24 * 60 * 60);
    let name = |uid: &str, ext: &str| format!("{}{ext}", avatar_asset_base(uid));
    // Current avatars are far older than any limit.
    for uid in ["old", "fresh"] {
        let current = dir.path().join("avatars").join(name(uid, ".gif"));
        age(current, AVATAR_PREVIOUS_TTL * 10);
    }
    age(
        previous.join(name("old", ".png")),
        AVATAR_PREVIOUS_TTL + day,
    );
    age(
        previous.join(name("fresh", ".png")),
        AVATAR_PREVIOUS_TTL - day,
    );

    assert_eq!(storage.prune_avatar_previous(SystemTime::now()).unwrap(), 1);
    assert!(!previous.join(name("old", ".png")).exists());
    assert!(previous.join(name("fresh", ".png")).exists());
    assert!(previous.join("folder").is_dir());
    for uid in ["old", "fresh"] {
        assert_eq!(storage.read_avatar(uid).unwrap().0, gif);
    }
}

#[test]
fn avatar_cleanup_handles_missing_and_unusual_roots() {
    let dir = TempDirGuard::new("prune-roots");
    let now = SystemTime::now() + AVATAR_PREVIOUS_TTL * 2;
    let missing = AssetStorage::new(dir.path().join("not").join("there"));
    assert_eq!(missing.prune_avatar_previous(now).unwrap(), 0);
    assert!(AssetStorage::new("").prune_avatar_previous(now).is_err());
    let file = dir.path().join("file");
    fs::write(&file, b"keep").unwrap();
    assert!(AssetStorage::new(&file).prune_avatar_previous(now).is_err());
    assert_eq!(fs::read(&file).unwrap(), b"keep");
    #[cfg(unix)]
    {
        let real = dir.path().join("real");
        fs::create_dir_all(real.join(AVATAR_PREVIOUS_DIR)).unwrap();
        let old = real.join(AVATAR_PREVIOUS_DIR).join("a.png");
        fs::write(&old, b"x").unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert!(AssetStorage::new(&link).prune_avatar_previous(now).is_err());
        assert!(old.exists());
    }
}

#[test]
fn test_root_lock_namespace_equivalence_and_lexical_identity() {
    let dir = TempDirGuard::new("lock-equiv");
    let uncreated = dir.path().join("nested").join("new-root");
    let storage_before = AssetStorage::new(&uncreated);

    // "" and "." must map to the exact same namespace lock.
    {
        let _ns = storage_before.lock_namespace("");
        assert_eq!(storage_before.namespace_ref_count(""), 1);
        assert_eq!(storage_before.namespace_ref_count("."), 1);
    }
    assert_eq!(storage_before.namespace_ref_count(""), 0);

    // Lexical lock key must stay identical before and after root creation.
    let _hold_before = storage_before.lock_namespace("icons");
    fs::create_dir_all(&uncreated).unwrap();
    let storage_after = AssetStorage::new(uncreated.join("."));
    assert_eq!(storage_after.namespace_ref_count("icons"), 1);
    assert_eq!(storage_before.root_dir_key(), storage_after.root_dir_key());
    drop(_hold_before);
    assert_eq!(storage_after.namespace_ref_count("icons"), 0);

    // Base write lock under "." blocks concurrent lock under "".
    let storage_dot = AssetStorage::new(&uncreated);
    let _base_guard = storage_dot.lock_assets(".", true, &["server_icon"]);
    assert_eq!(storage_after.namespace_ref_count(""), 1);
}

#[test]
fn test_avatar_chunk_cache_generation_rejects_stale_insert() {
    let cache = AvatarChunkCache::new();
    let key = "root\0alice";
    let gen0 = cache.generation(key);
    // Simulate concurrent store_avatar invalidating the key while a reader was reading disk.
    cache.delete(key);
    let inserted = cache.put_if_current(
        key.to_string(),
        AvatarChunkEntry {
            raw: b"stale-avatar".to_vec(),
            content_type: "image/png".into(),
            at: Instant::now(),
        },
        gen0,
    );
    assert!(!inserted, "stale generation insert must be rejected");
    assert!(cache.get(key, Instant::now()).is_none());

    // Subsequent reader capturing the post-invalidation generation succeeds.
    let gen1 = cache.generation(key);
    assert!(gen1 > gen0);
    assert!(cache.put_if_current(
        key.to_string(),
        AvatarChunkEntry {
            raw: b"fresh-avatar".to_vec(),
            content_type: "image/gif".into(),
            at: Instant::now(),
        },
        gen1,
    ));
    let got = cache.get(key, Instant::now()).expect("fresh entry cached");
    assert_eq!(got.raw, b"fresh-avatar");
}

#[tokio::test]
async fn test_role_file_access_guard_weak_drop_and_scope0_end_to_end_transfer() {
    let dir = TempDirGuard::new("guard-scope0-e2e");
    let group_id = "33333333-3333-4333-8333-333333333333";
    let group_folder = format!("private-groups/{group_id}");
    let payload = b"scope0-hello-world-payload".to_vec();
    let digest = sha256_hex(&payload);
    let vcx_name = format!("{}.vcx", &digest[..32]);

    // 1. Weak-ref drop: RoleFileAccessGuard does NOT extend TcpServer / FilesAssetsExtension lifetime.
    let ft_store = Arc::new(InMemoryFtStore::default());
    let ft_srv = FtServer::new(
        FtConfig {
            addr: "127.0.0.1:12336".into(),
            root_dir: dir.path().to_path_buf(),
            max_size_mb: 10,
            channel_quota_mb: 50,
            ..Default::default()
        },
        Arc::clone(&ft_store),
    );
    let conv_store = Arc::new(FakeConversationStore::default());
    conv_store.members.lock().unwrap().insert(
        group_id.to_string(),
        vec![("member-uid".to_string(), false)],
    );
    let adapter = Arc::new(FileTransferServerAdapter::new(Arc::clone(&ft_srv)));
    let ext = Arc::new(
        FilesAssetsExtension::new()
            .with_file_transfer(Arc::clone(&adapter) as _)
            .with_conversation_store(Arc::clone(&conv_store) as _),
    );
    let state = Arc::new(StateManager::new());
    state.add_channel(Channel {
        channel_id: 1,
        name: "general".into(),
        ..Default::default()
    });
    let auth_backend = Arc::new(FakeAuth {
        user: User {
            id: 2,
            unique_id: "member-uid".into(),
            nickname: "member".into(),
            display_name: "member".into(),
            is_bot: false,
        },
    });
    let role_auth = Arc::new(StaticRoleAuthority::with_everyone_caps(
        99,
        &[
            Capability::CONNECT,
            Capability::VIEW_CHANNEL,
            Capability::UPLOAD_FILES,
            Capability::DOWNLOAD_FILES,
        ],
    ));
    let mut cfg = Config::default();
    cfg.file_root = dir.path().to_string_lossy().into_owned();
    let server = TcpServer::new(
        cfg,
        Deps {
            auth: Some(auth_backend),
            state: Some(Arc::clone(&state)),
            channels: Some(Arc::new(ChannelManagerBackend::new(ChannelManager::new(
                None,
                Arc::clone(&state),
            )))),
            broadcast: Some(Broadcaster::new(
                Some(Arc::clone(&state)),
                Observers::default(),
            )),
            authority: Some(role_auth),
            extension_dispatcher: Some(Arc::clone(&ext) as Arc<dyn ExtensionDispatcher>),
            ..Default::default()
        },
    );
    server.mark_running_for_external();

    let strong_srv_before = Arc::strong_count(&server);
    let guard = Arc::new(RoleFileAccessGuard::new(
        Arc::clone(&server),
        Arc::clone(&ext),
    ));
    assert_eq!(
        Arc::strong_count(&server),
        strong_srv_before,
        "RoleFileAccessGuard must hold only Weak refs"
    );
    adapter.set_access_guard(Arc::clone(&guard) as _);

    // Attach a real authenticated control session via serve_external_conn.
    let (mut cli, srv_conn) = duplex(128 * 1024);
    let srv_bg = Arc::clone(&server);
    let conn_task = tokio::spawn(async move {
        let _ = srv_bg
            .serve_external_conn(srv_conn, ExternalConnInfo::tcp("127.0.0.1:41234"))
            .await;
    });
    let auth_frame = make_frame(
        MSG_AUTHENTICATE,
        &Authenticate {
            client_version: "0.7.1".into(),
            authorization_models: vec![AUTHORIZATION_MODEL_ROLES_V1.into()],
            username: "member-uid".into(),
            password: "pw".into(),
            ..Default::default()
        },
    );
    write_frame_async(&mut cli, &auth_frame).await.unwrap();
    let auth_resp: AuthResponse = decode(Some(&read_one_frame(&mut cli).await)).unwrap();
    assert!(auth_resp.ok, "auth failed: {}", auth_resp.reason);
    // Wait for `MSG_FILE_TRANSFER_INIT_RESPONSE` (skipping any post-auth sync events).
    async fn read_until(rx: &mut DuplexStream, want: MessageType) -> Frame {
        for _ in 0..16 {
            let f = read_one_frame(rx).await;
            let mt = MessageType(f.msg_type);
            if mt == want {
                return f;
            }
            if mt == MSG_ERROR {
                let err: WireError = decode(Some(&f)).unwrap();
                panic!("unexpected wire error while waiting for {want:?}: {err:?}");
            }
        }
        panic!("did not receive expected message type {want:?}");
    }

    // 2. End-to-end scope-0 non-reserved upload + download with RoleFileAccessGuard installed.
    write_frame_async(
        &mut cli,
        &make_frame(
            MSG_FILE_TRANSFER_INIT,
            &FileTransferInit {
                channel_id: 0,
                direction: "upload".into(),
                folder: String::new(),
                name: "note.txt".into(),
                size: payload.len() as i64,
                ..Default::default()
            },
        ),
    )
    .await
    .unwrap();
    let up_init: FileTransferInitResponse = decode(Some(
        &read_until(&mut cli, MSG_FILE_TRANSFER_INIT_RESPONSE).await,
    ))
    .unwrap();
    assert!(!up_init.token.is_empty());

    let (mut ft_cli, ft_srv_stream) = duplex(64 * 1024);
    let ft_bg = Arc::clone(&ft_srv);
    let ft_task = tokio::spawn(async move {
        let _ = ft_bg
            .serve_external_conn(ft_srv_stream, "127.0.0.1:50001")
            .await;
    });
    ft_write_json(
        &mut ft_cli,
        FRAME_INIT,
        &InitMsg {
            token: up_init.token,
            transfer_id: up_init.transfer_id,
            offset: 0,
        },
    )
    .await
    .unwrap();
    ft_write_frame(&mut ft_cli, FRAME_CHUNK, &payload)
        .await
        .unwrap();
    ft_write_json(
        &mut ft_cli,
        FRAME_DIGEST,
        &DigestMsg {
            sha256: digest.clone(),
        },
    )
    .await
    .unwrap();
    let status_frame = ft_read_frame(&mut ft_cli).await.unwrap();
    assert_eq!(status_frame.msg_type, FRAME_STATUS);
    let status: StatusMsg = ft_decode_json(&status_frame).unwrap();
    assert!(status.ok, "scope-0 upload failed: {}", status.error);
    drop(ft_cli);
    ft_task.await.unwrap();

    // Download back over scope-0 with RoleFileAccessGuard active.
    write_frame_async(
        &mut cli,
        &make_frame(
            MSG_FILE_TRANSFER_INIT,
            &FileTransferInit {
                channel_id: 0,
                direction: "download".into(),
                folder: String::new(),
                name: "note.txt".into(),
                ..Default::default()
            },
        ),
    )
    .await
    .unwrap();
    let dl_init: FileTransferInitResponse = decode(Some(
        &read_until(&mut cli, MSG_FILE_TRANSFER_INIT_RESPONSE).await,
    ))
    .unwrap();
    let (mut ft_dl_cli, ft_dl_stream) = duplex(64 * 1024);
    let ft_bg2 = Arc::clone(&ft_srv);
    let ft_dl_task = tokio::spawn(async move {
        let _ = ft_bg2
            .serve_external_conn(ft_dl_stream, "127.0.0.1:50002")
            .await;
    });
    ft_write_json(
        &mut ft_dl_cli,
        FRAME_INIT,
        &InitMsg {
            token: dl_init.token,
            transfer_id: dl_init.transfer_id,
            offset: 0,
        },
    )
    .await
    .unwrap();
    let mut got_bytes = Vec::new();
    let mut got_digest = String::new();
    loop {
        let f = ft_read_frame(&mut ft_dl_cli).await.unwrap();
        match f.msg_type {
            FRAME_CHUNK => got_bytes.extend_from_slice(&f.payload),
            FRAME_DIGEST => {
                let d: DigestMsg = ft_decode_json(&f).unwrap();
                got_digest = d.sha256;
            }
            FRAME_STATUS => {
                let st: StatusMsg = ft_decode_json(&f).unwrap();
                assert!(st.ok, "scope-0 download failed: {}", st.error);
                break;
            }
            other => panic!("unexpected ft frame {other}"),
        }
    }
    assert_eq!(got_bytes, payload);
    assert_eq!(got_digest, digest);
    drop(ft_dl_cli);
    ft_dl_task.await.unwrap();

    // 3. Scope-0 reserved private-groups upload succeeds for active member.
    write_frame_async(
        &mut cli,
        &make_frame(
            MSG_FILE_TRANSFER_INIT,
            &FileTransferInit {
                channel_id: 0,
                direction: "upload".into(),
                folder: group_folder.clone(),
                name: vcx_name.clone(),
                size: payload.len() as i64,
                ..Default::default()
            },
        ),
    )
    .await
    .unwrap();
    let grp_init: FileTransferInitResponse = decode(Some(
        &read_until(&mut cli, MSG_FILE_TRANSFER_INIT_RESPONSE).await,
    ))
    .unwrap();
    let (mut ft_grp_cli, ft_grp_stream) = duplex(64 * 1024);
    let ft_bg3 = Arc::clone(&ft_srv);
    let ft_grp_task = tokio::spawn(async move {
        let _ = ft_bg3
            .serve_external_conn(ft_grp_stream, "127.0.0.1:50003")
            .await;
    });
    ft_write_json(
        &mut ft_grp_cli,
        FRAME_INIT,
        &InitMsg {
            token: grp_init.token,
            transfer_id: grp_init.transfer_id,
            offset: 0,
        },
    )
    .await
    .unwrap();
    ft_write_frame(&mut ft_grp_cli, FRAME_CHUNK, &payload)
        .await
        .unwrap();
    ft_write_json(
        &mut ft_grp_cli,
        FRAME_DIGEST,
        &DigestMsg {
            sha256: digest.clone(),
        },
    )
    .await
    .unwrap();
    let grp_st_frame = ft_read_frame(&mut ft_grp_cli).await.unwrap();
    let grp_st: StatusMsg = ft_decode_json(&grp_st_frame).unwrap();
    assert!(grp_st.ok, "group scope-0 upload failed: {}", grp_st.error);
    drop(ft_grp_cli);
    ft_grp_task.await.unwrap();

    // 4. Tear down server & extension -> guard fails closed with AccessRevoked and no cycle leaks!
    drop(cli);
    conn_task.await.unwrap();
    adapter.clear_access_guard();
    ft_srv.close().await;
    let weak_srv = Arc::downgrade(&server);
    let weak_ext = Arc::downgrade(&ext);
    drop(server);
    drop(ext);
    assert!(weak_srv.upgrade().is_none(), "TcpServer must not leak");
    assert!(
        weak_ext.upgrade().is_none(),
        "FilesAssetsExtension must not leak"
    );
    let dropped_res = noxa_filetransfer::AccessGuard::authorize(
        guard.as_ref(),
        RequestContext::new().with_transfer_folder(""),
        Principal {
            user_id: 2,
            session_id: auth_resp.client_id,
        },
        0,
        "download",
        Box::new(|_| Box::pin(async { Ok(()) })),
    )
    .await;
    assert!(matches!(dropped_res, Err(FtError::AccessRevoked)));
}

#[tokio::test]
async fn test_channel_icon_manager_fallback_and_unavailable() {
    let dir = TempDirGuard::new("ch-icon-mgr");
    let ext = Arc::new(FilesAssetsExtension::new());
    let state = Arc::new(StateManager::new());
    state.add_channel(Channel {
        channel_id: 1,
        name: "general".into(),
        ..Default::default()
    });
    let auth = test_role_authority(99, &[Capability::VIEW_CHANNEL]);
    let mut cfg = Config::default();
    cfg.file_root = dir.path().to_string_lossy().into_owned();

    // Neither ext.channel_manager nor server.deps.channels configured -> ERR_CODE_UNAVAILABLE.
    let srv_no_cm = TcpServer::new(
        cfg,
        Deps {
            state: Some(Arc::clone(&state)),
            authority: Some(auth),
            extension_dispatcher: Some(ext),
            ..Default::default()
        },
    );
    let (owner, mut rx) = make_client(&srv_no_cm, "c-owner", "owner-uid", 99);
    srv_no_cm
        .dispatch(
            &owner,
            &make_frame(
                MSG_CHANNEL_ICON_SET,
                &ChannelIconSet {
                    channel_id: 1,
                    data_base64: b64(&tiny_png()),
                    ..Default::default()
                },
            ),
        )
        .await
        .unwrap();
    let err: WireError = decode(Some(&read_one_frame(&mut rx).await)).unwrap();
    assert_eq!(err.code, ERR_CODE_UNAVAILABLE);

    srv_no_cm
        .dispatch(
            &owner,
            &make_frame(MSG_CHANNEL_ICON_GET, &ChannelIconGet { channel_id: 1 }),
        )
        .await
        .unwrap();
    let err: WireError = decode(Some(&read_one_frame(&mut rx).await)).unwrap();
    assert_eq!(err.code, ERR_CODE_UNAVAILABLE);
}

// =========================================================================
// 7. CodeRabbit Inline Review Regression Tests
// =========================================================================

#[tokio::test]
async fn test_legacy_asset_handlers_work_without_role_authority() {
    let dir = TempDirGuard::new("legacy-no-auth");
    let state = Arc::new(StateManager::new());
    state.add_channel(Channel {
        channel_id: 1,
        name: "general".into(),
        ..Default::default()
    });
    state.add_channel(Channel {
        channel_id: 2,
        name: "copy-target".into(),
        ..Default::default()
    });
    let cm = ChannelManager::new(None, Arc::clone(&state));
    let ext = Arc::new(FilesAssetsExtension::new().with_channel_manager(Arc::clone(&cm)));
    let mut cfg = Config::default();
    cfg.file_root = dir.path().to_string_lossy().into_owned();
    let server = TcpServer::new(
        cfg,
        Deps {
            state: Some(Arc::clone(&state)),
            channels: Some(Arc::new(ChannelManagerBackend::new(cm))),
            broadcast: Some(Broadcaster::new(
                Some(Arc::clone(&state)),
                Observers::default(),
            )),
            authority: None,
            extension_dispatcher: Some(ext),
            ..Default::default()
        },
    );
    let (user, mut user_rx) = make_client(&server, "c-legacy-u", "legacy-uid", 2);
    let (guest, mut guest_rx) = make_client(&server, "c-legacy-g", "guest:1", 0);
    let png = tiny_png();
    let gif = tiny_gif();

    // Regular user avatar set & get succeed without role authority.
    server
        .dispatch(
            &user,
            &make_frame(
                MSG_AVATAR_SET,
                &AvatarSet {
                    ack_requested: true,
                    data_base64: b64(&png),
                    ..Default::default()
                },
            ),
        )
        .await
        .unwrap();
    let saved: AssetMutationSaved = decode(Some(&read_one_frame(&mut user_rx).await)).unwrap();
    assert_eq!(saved.operation, MSG_AVATAR_SET);

    server
        .dispatch(
            &guest,
            &make_frame(
                MSG_AVATAR_GET,
                &AvatarGet {
                    unique_id: "legacy-uid".into(),
                    ..Default::default()
                },
            ),
        )
        .await
        .unwrap();
    let av: AvatarData = decode(Some(&read_one_frame(&mut guest_rx).await)).unwrap();
    assert_eq!(av.data_base64, b64(&png));

    // Guests remain forbidden from uploading avatars in legacy mode.
    server
        .dispatch(
            &guest,
            &make_frame(
                MSG_AVATAR_SET,
                &AvatarSet {
                    data_base64: b64(&png),
                    ..Default::default()
                },
            ),
        )
        .await
        .unwrap();
    let err: WireError = decode(Some(&read_one_frame(&mut guest_rx).await)).unwrap();
    assert_eq!(err.code, ERR_CODE_PERMISSION_DENIED);

    // Channel icon set, copy, and get work without role authority.
    server
        .dispatch(
            &user,
            &make_frame(
                MSG_CHANNEL_ICON_SET,
                &ChannelIconSet {
                    channel_id: 1,
                    data_base64: b64(&png),
                    ..Default::default()
                },
            ),
        )
        .await
        .unwrap();
    server
        .dispatch(
            &user,
            &make_frame(
                MSG_CHANNEL_ICON_SET,
                &ChannelIconSet {
                    channel_id: 2,
                    copy_from_channel_id: 1,
                    ..Default::default()
                },
            ),
        )
        .await
        .unwrap();
    server
        .dispatch(
            &guest,
            &make_frame(MSG_CHANNEL_ICON_GET, &ChannelIconGet { channel_id: 2 }),
        )
        .await
        .unwrap();
    let icon: ChannelIconData = decode(Some(&read_one_frame(&mut guest_rx).await)).unwrap();
    assert_eq!(icon.data_base64, b64(&png));

    // Strictly role-only MSG_ROLE_CHANNEL_ICON_SET still fails with RolesNotConfigured.
    server
        .dispatch(
            &user,
            &make_frame(
                MSG_ROLE_CHANNEL_ICON_SET,
                &ChannelIconSet {
                    channel_id: 1,
                    data_base64: b64(&gif),
                    ..Default::default()
                },
            ),
        )
        .await
        .unwrap();
    let err: WireError = decode(Some(&read_one_frame(&mut user_rx).await)).unwrap();
    assert_eq!(err.code, ERR_CODE_UNAVAILABLE);

    // Server banner & icon set/get work without role authority.
    server
        .dispatch(
            &user,
            &make_frame(
                MSG_SERVER_BANNER_SET,
                &ServerBannerSet {
                    ack_requested: true,
                    data_base64: b64(&png),
                },
            ),
        )
        .await
        .unwrap();
    let saved: AssetMutationSaved = decode(Some(&read_one_frame(&mut user_rx).await)).unwrap();
    assert_eq!(saved.operation, MSG_SERVER_BANNER_SET);

    server
        .dispatch(
            &user,
            &make_frame(
                MSG_SERVER_ICON_SET,
                &ServerIconSet {
                    ack_requested: true,
                    data_base64: b64(&gif),
                },
            ),
        )
        .await
        .unwrap();
    let saved: AssetMutationSaved = decode(Some(&read_one_frame(&mut user_rx).await)).unwrap();
    assert_eq!(saved.operation, MSG_SERVER_ICON_SET);
}

struct ThreadRecordingChannelBackend {
    inner: ChannelManagerBackend,
    recorded_threads: Mutex<Vec<std::thread::ThreadId>>,
}

#[async_trait]
impl ChannelBackend for ThreadRecordingChannelBackend {
    async fn leave_client(&self, client_id: &str) -> Result<i64, BackendError> {
        self.inner.leave_client(client_id).await
    }

    async fn remove_client(&self, client_id: &str) -> Result<Option<StateClient>, BackendError> {
        self.inner.remove_client(client_id).await
    }

    async fn move_client_within_capacity(
        &self,
        client_id: &str,
        channel_id: i64,
    ) -> Result<i64, BackendError> {
        self.inner
            .move_client_within_capacity(client_id, channel_id)
            .await
    }

    async fn with_channel_lifecycle(
        &self,
        channel_id: i64,
        operation: Box<dyn FnOnce() -> Result<(), BackendError> + Send>,
    ) -> Result<(), BackendError> {
        self.recorded_threads
            .lock()
            .unwrap()
            .push(std::thread::current().id());
        self.inner
            .with_channel_lifecycle(channel_id, operation)
            .await
    }
}

#[tokio::test]
async fn test_channel_icon_lifecycle_offloaded_from_tokio_worker() {
    let dir = TempDirGuard::new("ch-icon-offload");
    let state = Arc::new(StateManager::new());
    state.add_channel(Channel {
        channel_id: 1,
        name: "general".into(),
        ..Default::default()
    });
    let cm = ChannelManager::new(None, Arc::clone(&state));
    let recording_channels = Arc::new(ThreadRecordingChannelBackend {
        inner: ChannelManagerBackend::new(Arc::clone(&cm)),
        recorded_threads: Mutex::new(Vec::new()),
    });
    let ext = Arc::new(FilesAssetsExtension::new());
    let auth = test_role_authority(99, &[Capability::VIEW_CHANNEL]);
    let mut cfg = Config::default();
    cfg.file_root = dir.path().to_string_lossy().into_owned();
    let server = TcpServer::new(
        cfg,
        Deps {
            state: Some(Arc::clone(&state)),
            channels: Some(Arc::clone(&recording_channels) as Arc<dyn ChannelBackend>),
            broadcast: Some(Broadcaster::new(
                Some(Arc::clone(&state)),
                Observers::default(),
            )),
            authority: Some(auth),
            extension_dispatcher: Some(ext),
            ..Default::default()
        },
    );
    let (owner, mut rx) = make_client(&server, "c-owner", "owner-uid", 99);
    let worker_thread = std::thread::current().id();
    let png = tiny_png();

    // On #[tokio::test] (current_thread runtime), the test task runs on `worker_thread`.
    // Both set and get must execute `with_channel_lifecycle` on a spawn_blocking thread.
    server
        .dispatch(
            &owner,
            &make_frame(
                MSG_CHANNEL_ICON_SET,
                &ChannelIconSet {
                    channel_id: 1,
                    data_base64: b64(&png),
                    ..Default::default()
                },
            ),
        )
        .await
        .unwrap();
    server
        .dispatch(
            &owner,
            &make_frame(MSG_CHANNEL_ICON_GET, &ChannelIconGet { channel_id: 1 }),
        )
        .await
        .unwrap();
    let icon: ChannelIconData = decode(Some(&read_one_frame(&mut rx).await)).unwrap();
    assert_eq!(icon.data_base64, b64(&png));

    let threads = recording_channels.recorded_threads.lock().unwrap();
    assert_eq!(threads.len(), 2);
    assert!(
        threads.iter().all(|&tid| tid != worker_thread),
        "with_channel_lifecycle must run on spawn_blocking thread, not Tokio worker"
    );
}

#[tokio::test]
async fn test_file_transfer_server_adapter_blocks_removed_member_with_prior_token() {
    let dir = TempDirGuard::new("ft-removed-member-token");
    let group_id = "44444444-4444-4444-8444-444444444444";
    let group_folder = format!("private-groups/{group_id}");
    let payload = b"secret-group-attachment".to_vec();
    let digest = sha256_hex(&payload);
    let vcx_name = format!("{}.vcx", &digest[..32]);

    let ft_store = Arc::new(InMemoryFtStore::default());
    let ft_srv = FtServer::new(
        FtConfig {
            addr: "127.0.0.1:12336".into(),
            root_dir: dir.path().to_path_buf(),
            max_size_mb: 10,
            channel_quota_mb: 50,
            ..Default::default()
        },
        Arc::clone(&ft_store),
    );
    let conv_store = Arc::new(FakeConversationStore::default());
    conv_store.members.lock().unwrap().insert(
        group_id.to_string(),
        vec![("member-uid".to_string(), false)],
    );
    let adapter = Arc::new(FileTransferServerAdapter::new(Arc::clone(&ft_srv)));
    let ext = Arc::new(
        FilesAssetsExtension::new()
            .with_file_transfer(Arc::clone(&adapter) as _)
            .with_conversation_store(Arc::clone(&conv_store) as _),
    );
    let state = Arc::new(StateManager::new());
    state.add_channel(Channel {
        channel_id: 1,
        name: "general".into(),
        ..Default::default()
    });
    let auth_backend = Arc::new(FakeAuth {
        user: User {
            id: 2,
            unique_id: "member-uid".into(),
            nickname: "member".into(),
            display_name: "member".into(),
            is_bot: false,
        },
    });
    let role_auth = Arc::new(StaticRoleAuthority::with_everyone_caps(
        99,
        &[
            Capability::CONNECT,
            Capability::VIEW_CHANNEL,
            Capability::UPLOAD_FILES,
            Capability::DOWNLOAD_FILES,
        ],
    ));
    let mut cfg = Config::default();
    cfg.file_root = dir.path().to_string_lossy().into_owned();
    let server = TcpServer::new(
        cfg,
        Deps {
            auth: Some(auth_backend),
            state: Some(Arc::clone(&state)),
            channels: Some(Arc::new(ChannelManagerBackend::new(ChannelManager::new(
                None,
                Arc::clone(&state),
            )))),
            broadcast: Some(Broadcaster::new(
                Some(Arc::clone(&state)),
                Observers::default(),
            )),
            authority: Some(role_auth),
            extension_dispatcher: Some(Arc::clone(&ext) as Arc<dyn ExtensionDispatcher>),
            ..Default::default()
        },
    );
    server.mark_running_for_external();

    let guard = Arc::new(RoleFileAccessGuard::new(
        Arc::clone(&server),
        Arc::clone(&ext),
    ));
    adapter.set_access_guard(guard);

    let (mut cli, srv_conn) = duplex(128 * 1024);
    let srv_bg = Arc::clone(&server);
    let conn_task = tokio::spawn(async move {
        let _ = srv_bg
            .serve_external_conn(srv_conn, ExternalConnInfo::tcp("127.0.0.1:41235"))
            .await;
    });
    write_frame_async(
        &mut cli,
        &make_frame(
            MSG_AUTHENTICATE,
            &Authenticate {
                client_version: "0.7.1".into(),
                authorization_models: vec![AUTHORIZATION_MODEL_ROLES_V1.into()],
                username: "member-uid".into(),
                password: "pw".into(),
                ..Default::default()
            },
        ),
    )
    .await
    .unwrap();
    let auth_resp: AuthResponse = decode(Some(&read_one_frame(&mut cli).await)).unwrap();
    assert!(auth_resp.ok);

    // 1. Member obtains a valid upload token while still a member.
    write_frame_async(
        &mut cli,
        &make_frame(
            MSG_FILE_TRANSFER_INIT,
            &FileTransferInit {
                channel_id: 0,
                direction: "upload".into(),
                folder: group_folder.clone(),
                name: vcx_name.clone(),
                size: payload.len() as i64,
                ..Default::default()
            },
        ),
    )
    .await
    .unwrap();
    let mut init_resp = None;
    for _ in 0..16 {
        let f = read_one_frame(&mut cli).await;
        if MessageType(f.msg_type) == MSG_FILE_TRANSFER_INIT_RESPONSE {
            init_resp = Some(decode::<FileTransferInitResponse>(Some(&f)).unwrap());
            break;
        }
    }
    let init = init_resp.expect("file transfer init response");
    assert!(!init.token.is_empty());

    // 2. Member is removed from the conversation before using the token.
    conv_store.members.lock().unwrap().clear();
    ext.on_conversation_member_removed(&server, group_id, "member-uid")
        .await;

    // 3. Attempting to use the previously issued token on the data port fails closed.
    let (mut ft_cli, ft_srv_stream) = duplex(64 * 1024);
    let ft_bg = Arc::clone(&ft_srv);
    let ft_task = tokio::spawn(async move {
        let _ = ft_bg
            .serve_external_conn(ft_srv_stream, "127.0.0.1:50010")
            .await;
    });
    ft_write_json(
        &mut ft_cli,
        FRAME_INIT,
        &InitMsg {
            token: init.token,
            transfer_id: init.transfer_id,
            offset: 0,
        },
    )
    .await
    .unwrap();
    let _ = ft_write_frame(&mut ft_cli, FRAME_CHUNK, &payload).await;
    let _ = ft_write_json(
        &mut ft_cli,
        FRAME_DIGEST,
        &DigestMsg {
            sha256: digest.clone(),
        },
    )
    .await;
    let status_frame = ft_read_frame(&mut ft_cli).await.unwrap();
    assert_eq!(status_frame.msg_type, FRAME_STATUS);
    let status: StatusMsg = ft_decode_json(&status_frame).unwrap();
    assert!(
        !status.ok,
        "removed member must not complete upload with prior token"
    );
    assert!(
        ft_store.files.lock().unwrap().is_empty(),
        "no file may be stored for a removed member"
    );

    drop(ft_cli);
    ft_task.await.unwrap();
    drop(cli);
    conn_task.await.unwrap();
    adapter.clear_access_guard();
    ft_srv.close().await;
}

#[tokio::test]
async fn test_default_constructed_chat_and_files_extensions_revoke_immediately() {
    let dir = TempDirGuard::new("default-ext-revoke");
    let group_id = "55555555-5555-4555-8555-555555555555";
    let group_folder = format!("private-groups/{group_id}");
    let vcx_name = format!("{}.vcx", "c".repeat(32));

    let conv_store = Arc::new(FakeConversationStore::default());
    conv_store.members.lock().unwrap().insert(
        group_id.to_string(),
        vec![
            ("admin-uid".to_string(), false),
            ("victim-uid".to_string(), false),
        ],
    );

    // Construct BOTH extensions with their default constructors (do NOT call
    // `with_conversation_file_access`) and compose them in CompositeExtensionDispatcher.
    let mut chat_ext_inner = ChatContentExtension::new();
    chat_ext_inner.conversation_store = Some(Arc::clone(&conv_store) as _);
    let chat_ext = Arc::new(chat_ext_inner);
    let files_ext =
        Arc::new(FilesAssetsExtension::new().with_conversation_store(Arc::clone(&conv_store) as _));
    assert!(
        !Arc::ptr_eq(
            &chat_ext.conversation_file_access(),
            files_ext.conversation_file_access(),
        ),
        "default constructors own distinct ConversationFileAccess instances"
    );

    let composite = Arc::new(CompositeExtensionDispatcher::new(vec![
        Arc::clone(&chat_ext) as Arc<dyn ExtensionDispatcher>,
        Arc::clone(&files_ext) as Arc<dyn ExtensionDispatcher>,
    ]));

    let state = Arc::new(StateManager::new());
    let auth = test_role_authority(
        99,
        &[
            Capability::VIEW_CHANNEL,
            Capability::UPLOAD_FILES,
            Capability::DOWNLOAD_FILES,
        ],
    );
    let mut cfg = Config::default();
    cfg.file_root = dir.path().to_string_lossy().into_owned();
    let server = TcpServer::new(
        cfg,
        Deps {
            state: Some(Arc::clone(&state)),
            broadcast: Some(Broadcaster::new(
                Some(Arc::clone(&state)),
                Observers::default(),
            )),
            authority: Some(auth),
            extension_dispatcher: Some(composite as Arc<dyn ExtensionDispatcher>),
            ..Default::default()
        },
    );

    let (admin, mut admin_rx) = make_client(&server, "c-admin", "admin-uid", 99);
    let (victim, _victim_rx) = make_client(&server, "c-victim", "victim-uid", 2);

    // Authorize victim -> populates FilesAssetsExtension's 5-second positive cache.
    files_ext
        .authorize_conversation_file("victim-uid", &group_folder, "upload", &vcx_name)
        .await
        .expect("victim authorized while member");
    assert!(
        files_ext
            .conversation_file_access()
            .cached("victim-uid", group_id, Instant::now())
    );

    // Remove victim via ChatContentExtension -> CompositeExtensionDispatcher notifies
    // FilesAssetsExtension::on_conversation_member_removed immediately!
    server
        .dispatch(
            &admin,
            &make_frame(
                MSG_CONVERSATION_REQUEST,
                &ConversationRequest {
                    action: "remove".into(),
                    id: group_id.into(),
                    target: "victim-uid".into(),
                    ..Default::default()
                },
            ),
        )
        .await
        .unwrap();
    let resp_frame = read_one_frame(&mut admin_rx).await;
    assert_eq!(MessageType(resp_frame.msg_type), MSG_CONVERSATION_RESULT);
    let _: ConversationResult = decode(Some(&resp_frame)).unwrap();

    // Immediately (0ms, no 5-second TTL wait) the cache is cleared and transfer guard denies.
    assert!(
        !files_ext
            .conversation_file_access()
            .cached("victim-uid", group_id, Instant::now()),
        "cached positive grant must be revoked immediately on member removal"
    );
    let ctx = RequestContext::new().with_transfer_folder(group_folder);
    let guard_res = files_ext
        .guard_conversation_transfer(&ctx, &victim, 0)
        .await;
    assert!(matches!(guard_res, Err(FtError::AccessRevoked)));
}
