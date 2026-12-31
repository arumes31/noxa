//! Encrypted chat attachments, metadata token grammar, stage-attributed upload
//! errors, bounded inline previews, progress uploads, and atomic no-overwrite
//! local saves (port of `client/chat_attachment_meta.go`,
//! `client/chat_attachments.go`, `client/chat_attachments_link_other.go`,
//! `client/chat_attachments_link_windows.go`, `client/chat_upload_progress.go`,
//! and `client/chat_upload_stage.go`).

use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STD;
use noxa_netproto::valid_file_leaf;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

use crate::e2ee::{
    ATTACHMENT_GCM_HEADER, open_file_limited, seal_file, sealed_attachment_size_for_plaintext,
};
use crate::runtime::ConnManager;

use super::App;
use super::files::{
    ERR_TRANSFER_CANCELED, FtProgress, UntrackGuard, UploadRequest, ft_emit,
    ft_get_bytes_in_folder_with_limit, ft_put_bytes_in_folder, mark_downloaded, upload_with_resume,
};

// --- Attachment Metadata Segment (`client/chat_attachment_meta.go`) ----------

/// Metadata segment version prefix (`attachmentMetaVersion`).
pub const ATTACHMENT_META_VERSION: &str = "nx1";

/// Maximum metadata segment byte length (`maxAttachmentMetaSegment`).
pub const MAX_ATTACHMENT_META_SEGMENT: usize = 256;

/// Maximum plaintext attachment size carried in metadata (1 TiB).
pub const MAX_ATTACHMENT_META_SIZE: i64 = 1_i64 << 40;

/// Maximum voice-note duration carried in metadata (6 hours in ms).
pub const MAX_ATTACHMENT_META_DURATION: i64 = 6 * 60 * 60 * 1000;

/// Parsed attachment metadata segment (`attachmentMeta`). Zero/empty means unknown.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttachmentMeta {
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub size: i64,
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub duration_ms: i64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub peaks: String,
}

fn is_zero_i64(v: &i64) -> bool {
    *v == 0
}

fn valid_attachment_peaks(peaks: &str) -> bool {
    (1..=64).contains(&peaks.len())
        && peaks
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

impl AttachmentMeta {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.size == 0 && self.duration_ms == 0 && self.peaks.is_empty()
    }

    /// Encodes the metadata segment, or `""` when nothing valid is set (`encode`).
    #[must_use]
    pub fn encode(&self) -> String {
        let mut fields = String::new();
        if self.size > 0 && self.size <= MAX_ATTACHMENT_META_SIZE {
            fields.push_str(&format!(";s={}", self.size));
        }
        if self.duration_ms > 0 && self.duration_ms <= MAX_ATTACHMENT_META_DURATION {
            fields.push_str(&format!(";d={}", self.duration_ms));
        }
        if valid_attachment_peaks(&self.peaks) {
            fields.push_str(&format!(";w={}", self.peaks));
        }
        if fields.is_empty() {
            return String::new();
        }
        format!("{ATTACHMENT_META_VERSION}{fields}")
    }
}

/// Parses an `nx1` attachment metadata segment (`parseAttachmentMeta`).
#[must_use]
pub fn parse_attachment_meta(segment: &str) -> Option<AttachmentMeta> {
    if segment.len() > MAX_ATTACHMENT_META_SEGMENT {
        return None;
    }
    let rest = if segment == ATTACHMENT_META_VERSION {
        ""
    } else {
        segment.strip_prefix("nx1;")?
    };
    let mut meta = AttachmentMeta::default();
    if rest.is_empty() {
        return Some(meta);
    }
    for field in rest.split(';') {
        let (key, value) = field.split_once('=')?;
        if !(1..=8).contains(&key.len()) || !key.bytes().all(|b| b.is_ascii_lowercase()) {
            return None;
        }
        if value.is_empty()
            || !value
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
        {
            return None;
        }
        match key {
            "s" => {
                if let Ok(n) = value.parse::<i64>()
                    && n > 0
                    && n <= MAX_ATTACHMENT_META_SIZE
                {
                    meta.size = n;
                }
            }
            "d" => {
                if let Ok(n) = value.parse::<i64>()
                    && n > 0
                    && n <= MAX_ATTACHMENT_META_DURATION
                {
                    meta.duration_ms = n;
                }
            }
            "w" if valid_attachment_peaks(value) => {
                meta.peaks = value.to_owned();
            }
            _ => {}
        }
    }
    Some(meta)
}

/// Strips the two characters that break the `[file:...]` token grammar
/// (`safeDisplayName`).
#[must_use]
pub fn safe_display_name(name: &str) -> String {
    name.replace([']', '#'], "_")
}

/// Formats a `[file:...]` chat body token (`formatFileRef`).
#[must_use]
pub fn format_file_ref(storage: &str, key_b64: &str, meta: &AttachmentMeta, name: &str) -> String {
    let name = safe_display_name(name);
    let segment = meta.encode();
    if !segment.is_empty() {
        format!("[file:{storage}#{key_b64}#{segment}#{name}]")
    } else {
        format!("[file:{storage}#{key_b64}#{name}]")
    }
}

/// Splits the legacy three-field capture `<storage>#<keyB64>#<name>`
/// (`parseFileRefParts`).
#[must_use]
pub fn parse_file_ref_parts(capture: &str) -> (&str, &str, &str) {
    let Some(i) = capture.find('#') else {
        return (capture, "", capture);
    };
    let rest = &capture[i + 1..];
    let Some(rel_j) = rest.find('#') else {
        return (capture, "", capture);
    };
    (&capture[..i], &rest[..rel_j], &rest[rel_j + 1..])
}

/// Splits a `[file:<capture>]` capture including any optional `nx1` metadata
/// segment (`splitFileRef`).
#[must_use]
pub fn split_file_ref(capture: &str) -> (&str, &str, &str, AttachmentMeta) {
    let (storage, key_b64, name) = parse_file_ref_parts(capture);
    if key_b64.is_empty() {
        return (storage, key_b64, name, AttachmentMeta::default());
    }
    if let Some((segment, rest)) = name.split_once('#')
        && let Some(meta) = parse_attachment_meta(segment)
    {
        return (storage, key_b64, rest, meta);
    }
    (storage, key_b64, name, AttachmentMeta::default())
}

/// Splits a `[file:<capture>]` capture dropping the metadata segment
/// (`parseFileRef`).
#[must_use]
pub fn parse_file_ref(capture: &str) -> (&str, &str, &str) {
    let (storage, key_b64, name, _) = split_file_ref(capture);
    (storage, key_b64, name)
}

// --- Upload Stage Attribution (`client/chat_upload_stage.go`) ----------------

/// Pipeline stage for attributing attachment upload failures (`uploadStage`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UploadStage {
    Read,
    Encrypt,
    Transfer,
    Publish,
}

impl UploadStage {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Encrypt => "encrypt",
            Self::Transfer => "transfer",
            Self::Publish => "publish",
        }
    }
}

/// Wire prefix parsed by the frontend (`uploadStagePrefix`).
pub const UPLOAD_STAGE_PREFIX: &str = "[upload:";

/// Attaches `stage` to `err` unless it is cancellation or already carries a
/// `[upload:<stage>] ` prefix (`stageUploadError`).
#[must_use]
pub fn stage_upload_error(stage: UploadStage, err: &str) -> String {
    if err.is_empty() || err == ERR_TRANSFER_CANCELED || upload_error_stage(err).is_some() {
        return err.to_owned();
    }
    format!("{UPLOAD_STAGE_PREFIX}{}] {err}", stage.as_str())
}

/// Extracts the [`UploadStage`] from a staged error message (`uploadErrorStage`).
#[must_use]
pub fn upload_error_stage(err: &str) -> Option<UploadStage> {
    let rest = err.strip_prefix(UPLOAD_STAGE_PREFIX)?;
    let (stage, _) = rest.split_once("] ")?;
    match stage {
        "read" => Some(UploadStage::Read),
        "encrypt" => Some(UploadStage::Encrypt),
        "transfer" => Some(UploadStage::Transfer),
        "publish" => Some(UploadStage::Publish),
        _ => None,
    }
}

// --- Sealed Attachments, Previews & Atomic No-Overwrite Saves ----------------

/// Plaintext attachment size cap (25 MiB) (`maxChatAttachmentBytes`).
pub const MAX_CHAT_ATTACHMENT_BYTES: usize = 25 << 20;

/// Maximum inline preview base64 length (8 MiB) (`maxInlineAttachmentBase64Bytes`).
pub const MAX_INLINE_ATTACHMENT_BASE64_BYTES: usize = 8 << 20;

/// Error when an attachment's ciphertext does not hash to its content-derived
/// storage name (`errAttachmentContentMismatch`).
pub const ERR_ATTACHMENT_CONTENT_MISMATCH: &str = "attachment content does not match its reference";

/// Error when an inline preview exceeds [`MAX_INLINE_ATTACHMENT_BASE64_BYTES`]
/// (`errChatAttachmentPreviewTooLarge`).
pub const ERR_CHAT_ATTACHMENT_PREVIEW_TOO_LARGE: &str = "attachment is too large to preview";

/// Error when a save destination already exists (`errChatAttachmentDestinationExists`).
pub const ERR_CHAT_ATTACHMENT_DESTINATION_EXISTS: &str = "the selected file already exists";

/// Maximum wire size for a chunked AES-256-GCM sealed attachment representing
/// at most [`MAX_CHAT_ATTACHMENT_BYTES`] of plaintext.
#[must_use]
pub fn max_sealed_chat_attachment_bytes() -> usize {
    sealed_attachment_size_for_plaintext(MAX_CHAT_ATTACHMENT_BYTES)
}

/// Derives the content-addressed storage name `<32hex>.vcx` from ciphertext
/// (`attachmentStorageName`).
#[must_use]
pub fn attachment_storage_name(blob: &[u8]) -> String {
    let sum = Sha256::digest(blob);
    format!("{}.vcx", hex::encode(&sum[..16]))
}

/// Reports whether `storage` has the content-derived `<32hex>.vcx` form
/// (`isContentDerivedStorageName`).
#[must_use]
pub fn is_content_derived_storage_name(storage: &str) -> bool {
    let bytes = storage.as_bytes();
    bytes.len() == 36
        && bytes[..32].iter().all(u8::is_ascii_hexdigit)
        && bytes[32..].eq_ignore_ascii_case(b".vcx")
}

/// Verifies downloaded ciphertext against its content-derived storage name to
/// prevent trailing chunk truncation (`verifyAttachmentStorageName`).
pub fn verify_attachment_storage_name(storage: &str, blob: &[u8]) -> Result<(), String> {
    if !is_content_derived_storage_name(storage) {
        return Ok(());
    }
    if attachment_storage_name(blob) != storage.to_ascii_lowercase() {
        return Err(ERR_ATTACHMENT_CONTENT_MISMATCH.to_owned());
    }
    Ok(())
}

/// Cleans a default attachment filename for save dialogs (`safeAttachmentFilename`).
#[must_use]
pub fn safe_attachment_filename(default_name: &str) -> String {
    let trimmed = default_name.trim();
    let leaf = match trimmed.rfind(['/', '\\']) {
        Some(idx) => &trimmed[idx + 1..],
        None => trimmed,
    };
    let cleaned: String = leaf
        .chars()
        .filter(|&c| (c as u32) >= 0x20 && (c as u32) != 0x7f)
        .collect();
    if !valid_file_leaf(&cleaned) {
        return "attachment".to_owned();
    }
    cleaned
}

/// Validates a new save destination path without allowing overwrites
/// (`chatAttachmentDestination`).
pub fn chat_attachment_destination(dest: &Path) -> Result<PathBuf, String> {
    let cleaned = crate::fs_util::clean_path(dest);
    let base = cleaned
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| "invalid attachment destination".to_owned())?;
    if cleaned == Path::new(".") || !valid_file_leaf(base) {
        return Err("invalid attachment destination".to_owned());
    }
    let parent = cleaned
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let meta = fs::metadata(parent)
        .map_err(|e| format!("opening attachment destination directory: {e}"))?;
    if !meta.is_dir() {
        return Err("attachment destination parent is not a directory".to_owned());
    }
    match fs::symlink_metadata(&cleaned) {
        Ok(_) => Err(ERR_CHAT_ATTACHMENT_DESTINATION_EXISTS.to_owned()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(cleaned),
        Err(err) => Err(format!("checking attachment destination: {err}")),
    }
}

/// Reports whether a `hard_link` OS error means the filesystem does not support
/// hard links (`chatAttachmentLinkUnsupported` in
/// `chat_attachments_link_other.go` and `chat_attachments_link_windows.go`).
#[must_use]
pub fn chat_attachment_link_unsupported(err: &io::Error) -> bool {
    if err.kind() == io::ErrorKind::Unsupported {
        return true;
    }
    #[cfg(windows)]
    {
        // ERROR_INVALID_FUNCTION (1), ERROR_NOT_SAME_DEVICE (17), ERROR_NOT_SUPPORTED (50).
        matches!(err.raw_os_error(), Some(1 | 17 | 50))
    }
    #[cfg(unix)]
    {
        // EXDEV (18), ENOTSUP/EOPNOTSUPP (95 on Linux, 45 on macOS/BSD).
        matches!(err.raw_os_error(), Some(18 | 45 | 95))
    }
    #[cfg(not(any(windows, unix)))]
    {
        let _ = err;
        false
    }
}

/// Atomically writes `data` to a new file at `dest` (mode `0600`) without
/// overwriting any existing file, using temp-file + `hard_link` with an
/// `O_EXCL` fallback on non-hardlink filesystems (`writeChatAttachmentAtomically`).
pub fn write_chat_attachment_atomically(dest: &Path, data: &[u8]) -> Result<(), String> {
    let dest = chat_attachment_destination(dest)?;
    let parent = dest
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let _base = dest
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| "invalid attachment destination".to_owned())?;

    let mut nonce = [0u8; 12];
    getrandom::fill(&mut nonce).map_err(|e| e.to_string())?;
    let temp = parent.join(format!(".noxa-att-tmp-{}", hex::encode(nonce)));

    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = opts.open(&temp).map_err(|e| e.to_string())?;
    let write_res = f.write_all(data).and_then(|()| f.sync_all());
    drop(f);
    if let Err(err) = write_res {
        let _ = fs::remove_file(&temp);
        return Err(err.to_string());
    }

    let link_res = fs::hard_link(&temp, &dest);
    let _ = fs::remove_file(&temp);
    match link_res {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
            Err(ERR_CHAT_ATTACHMENT_DESTINATION_EXISTS.to_owned())
        }
        Err(err) if chat_attachment_link_unsupported(&err) => {
            write_chat_attachment_exclusive(&dest, data)
        }
        Err(err) => Err(format!("publishing attachment: {err}")),
    }
}

/// Exclusive no-overwrite fallback for filesystems without hardlink support
/// (`writeChatAttachmentExclusive`).
pub fn write_chat_attachment_exclusive(dest: &Path, data: &[u8]) -> Result<(), String> {
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut out = match opts.open(dest) {
        Ok(f) => f,
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
            return Err(ERR_CHAT_ATTACHMENT_DESTINATION_EXISTS.to_owned());
        }
        Err(err) => return Err(format!("publishing attachment: {err}")),
    };
    if let Err(err) = out.write_all(data).and_then(|()| out.sync_all()) {
        drop(out);
        let _ = fs::remove_file(dest);
        return Err(format!("publishing attachment: {err}"));
    }
    Ok(())
}

/// Storage scope for chat attachments (`attachmentLocation`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AttachmentLocation {
    pub channel_id: i64,
    pub folder: String,
}

impl fmt::Display for AttachmentLocation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "channel={}/folder={}", self.channel_id, self.folder)
    }
}

/// Encodes plaintext bytes as bounded inline preview base64 (`inlineChatAttachment`).
pub fn inline_chat_attachment(plain: Vec<u8>) -> Result<String, String> {
    let encoded_len = plain.len().div_ceil(3).saturating_mul(4);
    if encoded_len > MAX_INLINE_ATTACHMENT_BASE64_BYTES {
        return Err(ERR_CHAT_ATTACHMENT_PREVIEW_TOO_LARGE.to_owned());
    }
    Ok(BASE64_STD.encode(&plain))
}

/// Decodes base64 input (capped at 25 MiB), seals with a fresh random 32-byte
/// key, uploads via `put`, and returns the `[file:...]` body token
/// (`uploadChatAttachmentUsing`).
pub async fn upload_chat_attachment_using<F, Fut>(
    name: &str,
    data_base64: &str,
    put: F,
) -> Result<String, String>
where
    F: FnOnce(String, Vec<u8>) -> Fut,
    Fut: std::future::Future<Output = Result<(), String>>,
{
    let max_b64 = MAX_CHAT_ATTACHMENT_BYTES.div_ceil(3).saturating_mul(4);
    if data_base64.len() > max_b64 {
        return Err(stage_upload_error(
            UploadStage::Read,
            "attachment exceeds 25 MiB limit",
        ));
    }
    let data = BASE64_STD
        .decode(data_base64.as_bytes())
        .map_err(|_| stage_upload_error(UploadStage::Read, "invalid file data"))?;
    if data.len() > MAX_CHAT_ATTACHMENT_BYTES {
        return Err(stage_upload_error(
            UploadStage::Read,
            "attachment exceeds 25 MiB limit",
        ));
    }
    let mut key = Zeroizing::new([0u8; 32]);
    getrandom::fill(&mut *key)
        .map_err(|e| stage_upload_error(UploadStage::Encrypt, &e.to_string()))?;
    let blob = seal_file(&data, &key).map_err(|e| stage_upload_error(UploadStage::Encrypt, &e))?;
    let storage = attachment_storage_name(&blob);
    put(storage.clone(), blob)
        .await
        .map_err(|e| stage_upload_error(UploadStage::Transfer, &e))?;
    let meta = AttachmentMeta {
        size: data.len() as i64,
        ..Default::default()
    };
    let key_b64 = Zeroizing::new(BASE64_STD.encode(*key));
    Ok(format_file_ref(&storage, &key_b64, &meta, name))
}

impl App {
    /// Seals and uploads a chat attachment on the active tab (`UploadChatAttachment`).
    pub async fn upload_chat_attachment(
        &self,
        channel_id: i64,
        name: &str,
        data_base64: &str,
    ) -> Result<String, String> {
        let cm = self.require_cm()?;
        self.upload_chat_attachment_to(
            &cm,
            AttachmentLocation {
                channel_id,
                folder: String::new(),
            },
            name,
            data_base64,
        )
        .await
    }

    /// Seals and uploads a chat attachment on `tab_id` (`UploadChatAttachmentForTab`).
    pub async fn upload_chat_attachment_for_tab(
        &self,
        tab_id: &str,
        channel_id: i64,
        name: &str,
        data_base64: &str,
    ) -> Result<String, String> {
        let cm = self.require_tab_cm(tab_id)?;
        self.upload_chat_attachment_to(
            &cm,
            AttachmentLocation {
                channel_id,
                folder: String::new(),
            },
            name,
            data_base64,
        )
        .await
    }

    pub(crate) async fn upload_chat_attachment_to(
        &self,
        cm: &Arc<ConnManager>,
        location: AttachmentLocation,
        name: &str,
        data_base64: &str,
    ) -> Result<String, String> {
        let dialer = self.ft_dialer();
        let retry_delay = self.upload_retry_delay_fn();
        upload_chat_attachment_using(name, data_base64, |storage, blob| async move {
            ft_put_bytes_in_folder(
                cm,
                dialer,
                location.channel_id,
                &location.folder,
                &storage,
                blob,
                retry_delay,
            )
            .await
        })
        .await
    }

    /// Seals and uploads a chat attachment on `tab_id` while emitting
    /// `"ft_progress"` updates and tracking cancellation under `id`
    /// (`UploadChatAttachmentProgressForTab` in `client/chat_upload_progress.go`).
    pub async fn upload_chat_attachment_progress_for_tab(
        &self,
        tab_id: &str,
        id: &str,
        channel_id: i64,
        name: &str,
        data_base64: &str,
    ) -> Result<String, String> {
        let cm = self.require_tab_cm(tab_id)?;
        let location = AttachmentLocation {
            channel_id,
            folder: String::new(),
        };
        self.upload_chat_attachment_progress_to(&cm, id, location, name, data_base64)
            .await
    }

    pub(crate) async fn upload_chat_attachment_progress_to(
        &self,
        cm: &Arc<ConnManager>,
        id: &str,
        location: AttachmentLocation,
        name: &str,
        data_base64: &str,
    ) -> Result<String, String> {
        if id.is_empty() || id.len() > 128 {
            return Err("invalid upload identifier".to_owned());
        }
        let epoch = cm.transfer_epoch();
        let Some((cancel_rx, token)) = cm.track_transfer_at(id, epoch) else {
            return Err(ERR_TRANSFER_CANCELED.to_owned());
        };
        let _untrack = UntrackGuard::new(cm, token);
        let dialer = self.ft_dialer();
        let retry_delay = self.upload_retry_delay_fn();
        upload_chat_attachment_using(name, data_base64, |storage, blob| {
            let cm = Arc::clone(cm);
            let id = id.to_owned();
            let name = name.to_owned();
            let cancel_rx = cancel_rx.clone();
            async move {
                let mut p = FtProgress {
                    id: id.clone(),
                    direction: "upload".to_owned(),
                    name: name.clone(),
                    total: blob.len() as i64,
                    status: "active".to_owned(),
                    ..Default::default()
                };
                ft_emit(&cm, &p);
                let sum = hex::encode(Sha256::digest(&blob));
                let req = UploadRequest {
                    channel_id: location.channel_id,
                    folder: location.folder,
                    name: storage,
                    size: blob.len() as i64,
                    sum,
                };
                let start = Instant::now();
                let upload_res = upload_with_resume(
                    &cm,
                    dialer,
                    &id,
                    &req,
                    &blob,
                    None,
                    |sent| {
                        p.transferred = sent;
                        let elapsed = start.elapsed().as_secs_f64();
                        if elapsed > 0.0 {
                            p.bytes_per_sec = (sent as f64 / elapsed) as i64;
                        }
                        ft_emit(&cm, &p);
                    },
                    Some(cancel_rx),
                    retry_delay,
                )
                .await;
                match upload_res {
                    Ok(()) => {
                        p.status = "done".to_owned();
                        p.transferred = p.total;
                        ft_emit(&cm, &p);
                        Ok(())
                    }
                    Err(err) => {
                        p.status = if err.is_canceled() {
                            "canceled".to_owned()
                        } else {
                            "error".to_owned()
                        };
                        p.error = err.to_string();
                        ft_emit(&cm, &p);
                        Err(p.error)
                    }
                }
            }
        })
        .await
    }

    pub(crate) async fn chat_attachment_bytes_at(
        &self,
        cm: &Arc<ConnManager>,
        location: AttachmentLocation,
        storage: &str,
        key_b64: &str,
        on_progress: &(dyn Fn(i64) + Send + Sync),
    ) -> Result<Vec<u8>, String> {
        let (storage, key_b64) = if key_b64.is_empty() && storage.contains('#') {
            let (s, k, _) = parse_file_ref(storage);
            (s.to_owned(), k.to_owned())
        } else {
            (storage.to_owned(), key_b64.to_owned())
        };
        if storage.is_empty() {
            return Err("invalid attachment storage".to_owned());
        }
        let mut key = Zeroizing::new([0u8; 32]);
        if !key_b64.is_empty() {
            let raw = Zeroizing::new(
                BASE64_STD
                    .decode(key_b64.as_bytes())
                    .map_err(|_| "invalid attachment key".to_owned())?,
            );
            if raw.len() != 32 {
                return Err("invalid attachment key".to_owned());
            }
            key.copy_from_slice(&raw);
        }
        if !location.folder.is_empty() && key_b64.is_empty() {
            return Err("invalid attachment key".to_owned());
        }
        let _permit = cm
            .attachment_slots()
            .acquire()
            .await
            .map_err(|_| "attachment download slot unavailable".to_owned())?;
        let max_wire_bytes = if key_b64.is_empty() {
            MAX_CHAT_ATTACHMENT_BYTES
        } else {
            max_sealed_chat_attachment_bytes()
        };
        let blob = if let Some(fetch) = self.chat_attachment_fetch() {
            fetch(cm, location.channel_id, &location.folder, &storage).await?
        } else {
            ft_get_bytes_in_folder_with_limit(
                cm,
                self.ft_dialer(),
                location.channel_id,
                &location.folder,
                &storage,
                max_wire_bytes,
                on_progress,
            )
            .await?
        };
        drop(_permit);
        if key_b64.is_empty() {
            if blob.len() > MAX_CHAT_ATTACHMENT_BYTES {
                return Err("attachment exceeds 25 MiB limit".to_owned());
            }
            return Ok(blob);
        }
        verify_attachment_storage_name(&storage, &blob)?;
        if blob.starts_with(ATTACHMENT_GCM_HEADER) {
            if blob.len() > max_sealed_chat_attachment_bytes() {
                return Err("attachment exceeds 25 MiB limit".to_owned());
            }
        } else if blob.len() > MAX_CHAT_ATTACHMENT_BYTES {
            return Err("attachment exceeds 25 MiB limit".to_owned());
        }
        let plain = open_file_limited(&blob, &key, MAX_CHAT_ATTACHMENT_BYTES)?;
        Ok(plain.to_vec())
    }

    /// Downloads and unseals a chat or private-group attachment on `tab_id`.
    /// [`App::cancel_transfer_for_tab`] with `id` stops it.
    pub async fn fetch_attachment_for_tab(
        &self,
        tab_id: &str,
        id: &str,
        location: AttachmentLocation,
        storage: &str,
        key_b64: &str,
        on_progress: &(dyn Fn(i64) + Send + Sync),
    ) -> Result<Vec<u8>, String> {
        let cm = self.require_tab_cm(tab_id)?;
        let Some((mut cancel, token)) = cm.track_transfer_at(id, cm.transfer_epoch()) else {
            return Err(ERR_TRANSFER_CANCELED.to_owned());
        };
        let _untrack = UntrackGuard::new(&cm, token);
        tokio::select! {
            biased;
            _ = cancel.changed() => Err(ERR_TRANSFER_CANCELED.to_owned()),
            data = self.chat_attachment_bytes_at(&cm, location, storage, key_b64, on_progress) => data,
        }
    }

    /// Downloads and unseals a chat attachment for bounded inline preview on
    /// the active tab (`DownloadChatAttachment`).
    pub async fn download_chat_attachment(
        &self,
        channel_id: i64,
        storage: &str,
        key_b64: &str,
    ) -> Result<String, String> {
        let cm = self.require_cm()?;
        let plain = self
            .chat_attachment_bytes_at(
                &cm,
                AttachmentLocation {
                    channel_id,
                    folder: String::new(),
                },
                storage,
                key_b64,
                &|_| {},
            )
            .await?;
        inline_chat_attachment(plain)
    }

    /// Downloads and unseals a chat attachment for bounded inline preview on
    /// `tab_id` (`DownloadChatAttachmentForTab`).
    pub async fn download_chat_attachment_for_tab(
        &self,
        tab_id: &str,
        channel_id: i64,
        storage: &str,
        key_b64: &str,
    ) -> Result<String, String> {
        let cm = self.require_tab_cm(tab_id)?;
        let plain = self
            .chat_attachment_bytes_at(
                &cm,
                AttachmentLocation {
                    channel_id,
                    folder: String::new(),
                },
                storage,
                key_b64,
                &|_| {},
            )
            .await?;
        inline_chat_attachment(plain)
    }

    /// Saves a decrypted chat attachment atomically to `dest` (no overwrite) on
    /// the active tab (`SaveChatAttachment`).
    pub async fn save_chat_attachment(
        &self,
        channel_id: i64,
        storage: &str,
        key_b64: &str,
        dest: &Path,
    ) -> Result<PathBuf, String> {
        let cm = self.cm_load();
        self.save_chat_attachment_at(
            cm,
            AttachmentLocation {
                channel_id,
                folder: String::new(),
            },
            storage,
            key_b64,
            dest,
        )
        .await
    }

    /// Saves a decrypted chat attachment atomically to `dest` on `tab_id`
    /// (`SaveChatAttachmentForTab`).
    pub async fn save_chat_attachment_for_tab(
        &self,
        tab_id: &str,
        channel_id: i64,
        storage: &str,
        key_b64: &str,
        dest: &Path,
    ) -> Result<PathBuf, String> {
        let cm = self.require_tab_cm(tab_id)?;
        self.save_chat_attachment_at(
            Some(cm),
            AttachmentLocation {
                channel_id,
                folder: String::new(),
            },
            storage,
            key_b64,
            dest,
        )
        .await
    }

    pub(crate) async fn save_chat_attachment_at(
        &self,
        cm: Option<Arc<ConnManager>>,
        location: AttachmentLocation,
        storage: &str,
        key_b64: &str,
        dest: &Path,
    ) -> Result<PathBuf, String> {
        let dest = chat_attachment_destination(dest)?;
        let cm = cm.ok_or_else(|| "not connected".to_owned())?;
        let plain = self
            .chat_attachment_bytes_at(&cm, location, storage, key_b64, &|_| {})
            .await?;
        write_chat_attachment_atomically(&dest, &plain)?;
        mark_downloaded(&dest);
        Ok(dest)
    }
}
