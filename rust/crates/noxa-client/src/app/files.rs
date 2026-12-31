//! File browser, role-mode file mutation ACKs, native picker file grants,
//! TLS-pinned file transfer transport, resumable uploads & downloads, and
//! progress tracking (port of `client/files.go`, `client/file_ack.go`,
//! `client/file_grants.go`, `client/file_transfer_control.go`,
//! `client/file_transfer_resume.go`, and `client/file_transfer_transport.go`).

use std::collections::HashMap;
use std::fmt;
use std::fs::{self, File};
use std::io::{self, Read as _, Seek as _, SeekFrom, Write as _};
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STD;
use cap_std::ambient_authority;
use cap_std::fs::{Dir, DirBuilder, OpenOptions as CapOpenOptions};
use noxa_netproto::{
    FileDelete, FileLink, FileLinkResponse, FileList, FileListResponse, FileMutationSaved,
    FileRename, FileTransferInit, FileTransferInitResponse, FileVersions, FileVersionsResponse,
    Frame, MSG_FILE_DELETE, MSG_FILE_LINK, MSG_FILE_LINK_RESPONSE, MSG_FILE_LIST,
    MSG_FILE_LIST_RESPONSE, MSG_FILE_MUTATION_SAVED, MSG_FILE_RENAME, MSG_FILE_TRANSFER_INIT,
    MSG_FILE_TRANSFER_INIT_RESPONSE, MSG_FILE_VERSIONS, MSG_FILE_VERSIONS_RESPONSE, decode,
    valid_file_leaf,
};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{WebPkiSupportedAlgorithms, verify_tls12_signature, verify_tls13_signature};
use rustls::pki_types::{CertificateDer, IpAddr as PkiIpAddr, ServerName, UnixTime};
use rustls::{ClientConfig, DigitallySignedStruct, Error as TlsError};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::net::TcpStream;
use tokio::sync::watch;
use tokio_rustls::TlsConnector;

use crate::runtime::{
    AsyncStream, BoxFuture, ConnManager, FrameReadErr, TransferTargetSnapshot, read_frame_async,
    write_frame_async,
};
use crate::security::download::{
    partial_download_dir_name, partial_download_filename, reserve_download_destination,
};
use crate::tofu::{join_host_port, secure_equal_fold, split_host_port};

use super::App;

// --- Constants ---------------------------------------------------------------

/// File-transfer port frame types (`internal/filetransfer`).
pub const FT_INIT: u16 = 1;
pub const FT_CHUNK: u16 = 2;
pub const FT_DIGEST: u16 = 3;
pub const FT_STATUS: u16 = 4;

/// Maximum in-memory transfer size for non-streaming legacy downloads (25 MiB).
pub const MAX_LEGACY_TRANSFER_BYTES: usize = 25 << 20;

/// Rolling per-frame idle timeout on the file-transfer data port (30 s).
pub const FILE_TRANSFER_IDLE_TIMEOUT: Duration = Duration::from_secs(30);

/// Dial timeout for the file-transfer data port (15 s).
pub const FILE_TRANSFER_DIAL_TIMEOUT: Duration = Duration::from_secs(15);

/// Maximum automatic retries after transient upload transport failures.
pub const UPLOAD_RESUME_RETRIES: usize = 3;

/// Lifetime of upload/folder picker grants (`fileGrantLifetime`).
pub const FILE_GRANT_LIFETIME: Duration = Duration::from_secs(30 * 60);

/// Maximum retained native file/folder picker grants (`maxFileGrants`).
pub const MAX_FILE_GRANTS: usize = 256;

/// Error message when a path was not granted via the native picker
/// (`errNativeFileSelection`).
pub const ERR_NATIVE_FILE_SELECTION: &str = "select this file or folder in the native picker first";

/// Sentinel error text for user- or disconnect-aborted transfers
/// (`errTransferCanceled`).
pub const ERR_TRANSFER_CANCELED: &str = "transfer canceled";

/// Sentinel error text for SHA-256 digest mismatch on download
/// (`errFileDigestMismatch`).
pub const ERR_FILE_DIGEST_MISMATCH: &str = "file digest mismatch";

/// Sentinel error prefix when the server explicitly rejects a transfer
/// (`errFileTransferRejected`).
pub const ERR_FILE_TRANSFER_REJECTED: &str = "transfer rejected";

/// Payload of the `"ft_progress"` event (`ftProgress` in `client/files.go`).
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FtProgress {
    pub id: String,
    pub direction: String,
    pub name: String,
    pub transferred: i64,
    pub total: i64,
    pub bytes_per_sec: i64,
    pub status: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub error: String,
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub resumed: i64,
}

fn is_zero_i64(v: &i64) -> bool {
    *v == 0
}

/// Structured error returned by file-transfer streaming helpers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileTransferError {
    Canceled,
    DigestMismatch,
    Rejected(String),
    ServerFailed(String),
    LocalRead(String),
    RetryableIo(String),
    Other(String),
}

impl FileTransferError {
    /// Reports whether this failure is a transient transport error eligible for
    /// resumable upload retry (`retryableUpload` in `client/file_transfer_resume.go`).
    #[must_use]
    pub fn is_retryable_upload(&self) -> bool {
        matches!(self, Self::RetryableIo(_))
    }

    #[must_use]
    pub fn is_canceled(&self) -> bool {
        matches!(self, Self::Canceled)
    }

    #[must_use]
    pub fn is_digest_mismatch(&self) -> bool {
        matches!(self, Self::DigestMismatch)
    }

    #[must_use]
    pub fn is_rejected(&self) -> bool {
        matches!(self, Self::Rejected(_))
    }
}

impl fmt::Display for FileTransferError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Canceled => f.write_str(ERR_TRANSFER_CANCELED),
            Self::DigestMismatch => f.write_str(ERR_FILE_DIGEST_MISMATCH),
            Self::Rejected(msg) => write!(f, "{ERR_FILE_TRANSFER_REJECTED}: {msg}"),
            Self::ServerFailed(msg) => write!(f, "transfer failed: {msg}"),
            Self::LocalRead(msg) | Self::RetryableIo(msg) | Self::Other(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for FileTransferError {}

// --- Cancellation-Safe Transfer Tracking Guard -------------------------------

/// RAII guard that removes a transfer registration from [`ConnManager`] on
/// every exit path, including future cancellation/drop.
pub(crate) struct UntrackGuard<'a> {
    cm: &'a ConnManager,
    token: u64,
}

impl<'a> UntrackGuard<'a> {
    pub(crate) fn new(cm: &'a ConnManager, token: u64) -> Self {
        Self { cm, token }
    }
}

impl Drop for UntrackGuard<'_> {
    fn drop(&mut self) {
        self.cm.untrack_transfer(self.token);
    }
}

/// Tags a saved download with the Windows Mark-of-the-Web
/// (`[ZoneTransfer]\r\nZoneId=3\r\n` on `<path>:Zone.Identifier`).
/// Best effort: non-NTFS volumes without alternate data streams ignore it
/// (`markDownloaded` in `client/motw_windows.go`).
pub fn mark_downloaded(path: &Path) {
    #[cfg(windows)]
    {
        let mut ads = path.as_os_str().to_os_string();
        ads.push(":Zone.Identifier");
        let _ = fs::write(ads, b"[ZoneTransfer]\r\nZoneId=3\r\n");
    }
    #[cfg(not(windows))]
    {
        let _ = path;
    }
}

// --- Native Picker File Grants (`client/file_grants.go`) ---------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileIdentity {
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
    #[cfg(windows)]
    volume: u64,
    #[cfg(windows)]
    index: u64,
    #[cfg(not(any(unix, windows)))]
    is_dir: bool,
    #[cfg(not(any(unix, windows)))]
    is_file: bool,
    #[cfg(not(any(unix, windows)))]
    len: u64,
}

impl FileIdentity {
    fn from_path(path: &Path) -> io::Result<Self> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let meta = fs::symlink_metadata(path)?;
            Ok(Self {
                dev: meta.dev(),
                ino: meta.ino(),
            })
        }
        #[cfg(windows)]
        {
            let handle = winapi_util::Handle::from_path_any(path)?;
            let info = winapi_util::file::information(&handle)?;
            Ok(Self {
                volume: info.volume_serial_number(),
                index: info.file_index(),
            })
        }
        #[cfg(not(any(unix, windows)))]
        {
            let meta = fs::symlink_metadata(path)?;
            Ok(Self {
                is_dir: meta.is_dir(),
                is_file: meta.is_file(),
                len: meta.len(),
            })
        }
    }

    fn from_std_file(file: &File) -> io::Result<Self> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let meta = file.metadata()?;
            Ok(Self {
                dev: meta.dev(),
                ino: meta.ino(),
            })
        }
        #[cfg(windows)]
        {
            let info = winapi_util::file::information(file)?;
            Ok(Self {
                volume: info.volume_serial_number(),
                index: info.file_index(),
            })
        }
        #[cfg(not(any(unix, windows)))]
        {
            let meta = file.metadata()?;
            Ok(Self {
                is_dir: meta.is_dir(),
                is_file: meta.is_file(),
                len: meta.len(),
            })
        }
    }

    fn from_cap_dir(dir: &Dir) -> io::Result<Self> {
        #[cfg(unix)]
        {
            use cap_std::fs::MetadataExt;
            let meta = dir.dir_metadata()?;
            Ok(Self {
                dev: meta.dev(),
                ino: meta.ino(),
            })
        }
        #[cfg(windows)]
        {
            let std_file = dir.try_clone()?.into_std_file();
            Self::from_std_file(&std_file)
        }
        #[cfg(not(any(unix, windows)))]
        {
            let meta = dir.dir_metadata()?;
            Ok(Self {
                is_dir: meta.is_dir(),
                is_file: meta.is_file(),
                len: meta.len(),
            })
        }
    }

    fn from_cap_regular_file(dir: &Dir, leaf: &str) -> io::Result<Self> {
        #[cfg(unix)]
        {
            use cap_std::fs::MetadataExt;
            let meta = dir.symlink_metadata(leaf)?;
            Ok(Self {
                dev: meta.dev(),
                ino: meta.ino(),
            })
        }
        #[cfg(windows)]
        {
            let std_file = dir.open(leaf)?.into_std();
            Self::from_std_file(&std_file)
        }
        #[cfg(not(any(unix, windows)))]
        {
            let meta = dir.symlink_metadata(leaf)?;
            Ok(Self {
                is_dir: meta.is_dir(),
                is_file: meta.is_file(),
                len: meta.len(),
            })
        }
    }
}

/// Recorded capability grant for one native picker selection (`fileGrant`).
#[derive(Debug, Clone)]
pub struct FileGrant {
    pub path: PathBuf,
    parent: FileIdentity,
    file: Option<FileIdentity>,
    expires: Option<Instant>,
    selected: u64,
}

/// Stores capability grants issued by native file/folder pickers
/// (`fileGrantStore` in `client/file_grants.go`).
#[derive(Default)]
pub struct FileGrantStore {
    inner: Mutex<FileGrantStoreInner>,
}

#[derive(Default)]
struct FileGrantStoreInner {
    entries: HashMap<String, FileGrant>,
    sequence: u64,
}

fn file_grant_key(kind: &str, path: &Path) -> String {
    let mut s = path.to_string_lossy().into_owned();
    if cfg!(target_os = "windows") {
        s = s.to_lowercase();
    }
    format!("{kind}:{s}")
}

/// Resolves a file path by canonicalizing its parent directory and validating
/// the leaf filename (`canonicalFilePath`).
pub fn canonical_file_path(path: &Path) -> Result<PathBuf, String> {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|e| e.to_string())?
            .join(path)
    };
    let leaf = abs
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| "invalid filename".to_owned())?;
    if !valid_file_leaf(leaf) {
        return Err("invalid filename".to_owned());
    }
    let parent = abs.parent().ok_or_else(|| "invalid filename".to_owned())?;
    let resolved_parent = crate::fs_util::canonicalize(parent).map_err(|e| e.to_string())?;
    Ok(resolved_parent.join(leaf))
}

impl FileGrantStore {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Validates and records a native picker grant for `kind` (`"upload"`,
    /// `"download"`, or `"folder"`) (`grantNativePath`).
    pub fn grant_native_path(&self, kind: &str, path: &Path) -> Result<PathBuf, String> {
        let canonical = if kind == "folder" {
            crate::fs_util::canonicalize(path).map_err(|e| e.to_string())?
        } else {
            canonical_file_path(path)?
        };
        let file_meta = match fs::symlink_metadata(&canonical) {
            Ok(meta) => Some(meta),
            Err(err) if err.kind() == io::ErrorKind::NotFound => None,
            Err(err) => return Err(err.to_string()),
        };
        if let Some(ref meta) = file_meta {
            let is_symlink = meta.file_type().is_symlink();
            if is_symlink
                || (kind != "folder" && !meta.is_file())
                || (kind == "folder" && !meta.is_dir())
            {
                return Err(ERR_NATIVE_FILE_SELECTION.to_owned());
            }
        }
        if (kind == "upload" || kind == "folder") && file_meta.is_none() {
            return Err(ERR_NATIVE_FILE_SELECTION.to_owned());
        }

        let file_id = if file_meta.is_some() {
            Some(
                FileIdentity::from_path(&canonical)
                    .map_err(|_| ERR_NATIVE_FILE_SELECTION.to_owned())?,
            )
        } else {
            None
        };
        let parent_id = match canonical.parent() {
            Some(parent_dir) => {
                let parent_meta =
                    fs::metadata(parent_dir).map_err(|_| ERR_NATIVE_FILE_SELECTION.to_owned())?;
                if !parent_meta.is_dir() {
                    return Err(ERR_NATIVE_FILE_SELECTION.to_owned());
                }
                FileIdentity::from_path(parent_dir)
                    .map_err(|_| ERR_NATIVE_FILE_SELECTION.to_owned())?
            }
            None if kind == "folder" => {
                file_id.ok_or_else(|| ERR_NATIVE_FILE_SELECTION.to_owned())?
            }
            None => return Err(ERR_NATIVE_FILE_SELECTION.to_owned()),
        };

        let now = Instant::now();
        let mut st = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        st.entries
            .retain(|_, g| g.expires.is_none_or(|exp| now < exp));
        let key = file_grant_key(kind, &canonical);
        if !st.entries.contains_key(&key)
            && st.entries.len() >= MAX_FILE_GRANTS
            && let Some(oldest_key) = st
                .entries
                .iter()
                .min_by_key(|(_, g)| g.selected)
                .map(|(k, _)| k.clone())
        {
            st.entries.remove(&oldest_key);
        }
        let expires = if kind == "download" {
            None
        } else {
            Some(now + FILE_GRANT_LIFETIME)
        };
        st.sequence = st.sequence.wrapping_add(1);
        let selected = st.sequence;
        st.entries.insert(
            key,
            FileGrant {
                path: canonical.clone(),
                parent: parent_id,
                file: file_id,
                expires,
                selected,
            },
        );
        Ok(canonical)
    }

    /// Looks up a valid, non-expired grant for `(kind, path)` (`nativeGrant`).
    #[must_use]
    pub fn native_grant(&self, kind: &str, path: &Path) -> Option<FileGrant> {
        let st = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        let key = file_grant_key(kind, path);
        let grant = st.entries.get(&key)?;
        if grant.expires.is_some_and(|exp| Instant::now() >= exp) {
            return None;
        }
        Some(grant.clone())
    }

    /// Opens a previously granted upload file after re-verifying parent & file
    /// identity inside a confined `cap-std::fs::Dir` (`openUploadSelection`).
    pub fn open_upload_selection(&self, path: &Path) -> Result<(File, PathBuf), String> {
        let canonical =
            canonical_file_path(path).map_err(|_| ERR_NATIVE_FILE_SELECTION.to_owned())?;
        let grant = self
            .native_grant("upload", &canonical)
            .ok_or_else(|| ERR_NATIVE_FILE_SELECTION.to_owned())?;
        let expected_file = grant
            .file
            .as_ref()
            .ok_or_else(|| ERR_NATIVE_FILE_SELECTION.to_owned())?;
        let root = open_grant_parent(&grant)?;
        let leaf = canonical
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| ERR_NATIVE_FILE_SELECTION.to_owned())?;
        let before = root
            .symlink_metadata(leaf)
            .map_err(|_| ERR_NATIVE_FILE_SELECTION.to_owned())?;
        if before.is_symlink() || !before.is_file() {
            return Err(ERR_NATIVE_FILE_SELECTION.to_owned());
        }
        if FileIdentity::from_cap_regular_file(&root, leaf)
            .map_err(|_| ERR_NATIVE_FILE_SELECTION.to_owned())?
            != *expected_file
        {
            return Err(ERR_NATIVE_FILE_SELECTION.to_owned());
        }
        let std_file = root.open(leaf).map_err(|e| e.to_string())?.into_std();
        let opened_id = FileIdentity::from_std_file(&std_file)
            .map_err(|_| ERR_NATIVE_FILE_SELECTION.to_owned())?;
        if opened_id != *expected_file {
            return Err(ERR_NATIVE_FILE_SELECTION.to_owned());
        }
        Ok((std_file, canonical))
    }

    /// Validates a newly selected download folder against native folder grants
    /// (`validateDownloadFolder`).
    pub fn validate_download_folder(&self, current: &str, incoming: &str) -> Result<(), String> {
        if incoming.is_empty() || incoming == current {
            return Ok(());
        }
        let canonical = crate::fs_util::canonicalize(Path::new(incoming))
            .map_err(|_| ERR_NATIVE_FILE_SELECTION.to_owned())?;
        let grant = self
            .native_grant("folder", &canonical)
            .ok_or_else(|| ERR_NATIVE_FILE_SELECTION.to_owned())?;
        let expected = grant
            .file
            .as_ref()
            .ok_or_else(|| ERR_NATIVE_FILE_SELECTION.to_owned())?;
        let root =
            Dir::open_ambient_dir(&canonical, ambient_authority()).map_err(|e| e.to_string())?;
        let info = root
            .dir_metadata()
            .map_err(|_| ERR_NATIVE_FILE_SELECTION.to_owned())?;
        let dir_id =
            FileIdentity::from_cap_dir(&root).map_err(|_| ERR_NATIVE_FILE_SELECTION.to_owned())?;
        if !info.is_dir() || dir_id != *expected {
            return Err(ERR_NATIVE_FILE_SELECTION.to_owned());
        }
        Ok(())
    }

    /// Opens and validates a download destination either from an explicit
    /// native save-dialog grant or within the user's configured download folder
    /// (`openDownloadSelection`).
    pub fn open_download_selection(
        &self,
        path: &Path,
        configured_download_folder: &str,
    ) -> Result<DownloadDestination, String> {
        let canonical =
            canonical_file_path(path).map_err(|_| ERR_NATIVE_FILE_SELECTION.to_owned())?;
        let grant = match self.native_grant("download", &canonical) {
            Some(g) => g,
            None => {
                if configured_download_folder.is_empty() {
                    return Err(ERR_NATIVE_FILE_SELECTION.to_owned());
                }
                let dir = crate::fs_util::canonicalize(Path::new(configured_download_folder))
                    .map_err(|_| ERR_NATIVE_FILE_SELECTION.to_owned())?;
                let canon_parent = canonical
                    .parent()
                    .ok_or_else(|| ERR_NATIVE_FILE_SELECTION.to_owned())?;
                if file_grant_key("", &dir) != file_grant_key("", canon_parent) {
                    return Err(ERR_NATIVE_FILE_SELECTION.to_owned());
                }
                let parent_meta =
                    fs::metadata(&dir).map_err(|_| ERR_NATIVE_FILE_SELECTION.to_owned())?;
                if !parent_meta.is_dir() {
                    return Err(ERR_NATIVE_FILE_SELECTION.to_owned());
                }
                let parent_id = FileIdentity::from_path(&dir)
                    .map_err(|_| ERR_NATIVE_FILE_SELECTION.to_owned())?;
                FileGrant {
                    path: canonical.clone(),
                    parent: parent_id,
                    file: None,
                    expires: None,
                    selected: 0,
                }
            }
        };
        let root = open_grant_parent(&grant)?;
        let parent_dir = canonical
            .parent()
            .ok_or_else(|| ERR_NATIVE_FILE_SELECTION.to_owned())?
            .to_path_buf();
        let leaf = canonical
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| ERR_NATIVE_FILE_SELECTION.to_owned())?
            .to_owned();
        let dest = DownloadDestination {
            root,
            parent_dir,
            leaf,
            existing: grant.file,
        };
        dest.check_destination()?;
        Ok(dest)
    }
}

fn open_grant_parent(grant: &FileGrant) -> Result<Dir, String> {
    let parent = grant
        .path
        .parent()
        .ok_or_else(|| ERR_NATIVE_FILE_SELECTION.to_owned())?;
    let root = Dir::open_ambient_dir(parent, ambient_authority()).map_err(|e| e.to_string())?;
    let dir_id =
        FileIdentity::from_cap_dir(&root).map_err(|_| ERR_NATIVE_FILE_SELECTION.to_owned())?;
    if dir_id != grant.parent {
        return Err(ERR_NATIVE_FILE_SELECTION.to_owned());
    }
    Ok(root)
}

/// Confined directory handle for a verified download destination
/// (`downloadDestination` in `client/file_grants.go`).
pub struct DownloadDestination {
    root: Dir,
    parent_dir: PathBuf,
    leaf: String,
    existing: Option<FileIdentity>,
}

impl DownloadDestination {
    /// Returns the leaf filename inside the confined parent directory.
    #[must_use]
    pub fn leaf(&self) -> &str {
        &self.leaf
    }

    /// Returns the full destination path.
    #[must_use]
    pub fn full_path(&self) -> PathBuf {
        self.parent_dir.join(&self.leaf)
    }

    /// Returns the bounded-length partial filename stored inside the dedicated
    /// partial-file subdirectory.
    #[must_use]
    pub fn part_name(&self) -> String {
        partial_download_filename(&self.leaf)
    }

    /// Returns the subdirectory name inside `parent_dir` holding partial state.
    #[must_use]
    pub fn part_dir_name(&self) -> &'static str {
        partial_download_dir_name(&self.leaf)
    }

    /// Returns the full path of the resumable partial file.
    #[must_use]
    pub fn part_path(&self) -> PathBuf {
        self.parent_dir
            .join(self.part_dir_name())
            .join(self.part_name())
    }

    fn open_or_create_part_dir(&self) -> Result<Dir, String> {
        let dir_name = self.part_dir_name();
        match self.root.symlink_metadata(dir_name) {
            Ok(meta) => {
                if meta.is_symlink() || !meta.is_dir() {
                    return Err("invalid partial download directory".to_owned());
                }
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                #[cfg_attr(not(unix), allow(unused_mut))]
                let mut builder = DirBuilder::new();
                #[cfg(unix)]
                {
                    use cap_std::fs::DirBuilderExt;
                    builder.mode(0o700);
                }
                if let Err(err) = self.root.create_dir_with(dir_name, &builder)
                    && err.kind() != io::ErrorKind::AlreadyExists
                {
                    return Err(err.to_string());
                }
                let meta = self
                    .root
                    .symlink_metadata(dir_name)
                    .map_err(|_| "invalid partial download directory".to_owned())?;
                if meta.is_symlink() || !meta.is_dir() {
                    return Err("invalid partial download directory".to_owned());
                }
            }
            Err(err) => return Err(err.to_string()),
        }
        self.root.open_dir(dir_name).map_err(|e| e.to_string())
    }

    fn open_existing_part_dir(&self) -> Result<Dir, String> {
        let dir_name = self.part_dir_name();
        let meta = self
            .root
            .symlink_metadata(dir_name)
            .map_err(|e| e.to_string())?;
        if meta.is_symlink() || !meta.is_dir() {
            return Err("invalid partial download directory".to_owned());
        }
        self.root.open_dir(dir_name).map_err(|e| e.to_string())
    }

    fn cleanup_empty_part_dir(&self) {
        let _ = self.root.remove_dir(self.part_dir_name());
    }

    /// Re-verifies that the destination has not changed since the picker grant
    /// (`checkDestination`).
    pub fn check_destination(&self) -> Result<(), String> {
        match self.root.symlink_metadata(&self.leaf) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                if self.existing.is_none() {
                    Ok(())
                } else {
                    Err("selected destination changed; select it again".to_owned())
                }
            }
            Err(err) => Err(err.to_string()),
            Ok(info) => {
                let matches = !info.is_symlink()
                    && info.is_file()
                    && self.existing.as_ref().is_some_and(|ex| {
                        FileIdentity::from_cap_regular_file(&self.root, &self.leaf)
                            .is_ok_and(|cur| cur == *ex)
                    });
                if !matches {
                    return Err(
                        "destination already exists or changed; choose another filename".to_owned(),
                    );
                }
                Ok(())
            }
        }
    }

    /// Opens or creates the bounded partial file inside the confined
    /// partial-file subdirectory, verifies it is a regular non-symlink file,
    /// and returns `(file, have, sha256)` (`resumeInRoot` in `client/files.go`).
    pub fn open_partial_for_resume(&self) -> Result<(File, i64, Sha256), String> {
        let part_dir = self.open_or_create_part_dir()?;
        let part = self.part_name();
        let before = match part_dir.symlink_metadata(&part) {
            Ok(meta) => {
                if meta.is_symlink() || !meta.is_file() {
                    return Err("invalid partial download".to_owned());
                }
                let id = FileIdentity::from_cap_regular_file(&part_dir, &part)
                    .map_err(|_| "invalid partial download".to_owned())?;
                Some(id)
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => None,
            Err(err) => return Err(err.to_string()),
        };
        let mut opts = CapOpenOptions::new();
        opts.read(true).write(true);
        if before.is_none() {
            opts.create_new(true);
        }
        #[cfg(unix)]
        {
            use cap_std::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let cap_file = part_dir
            .open_with(&part, &opts)
            .map_err(|e| e.to_string())?;
        let opened = cap_file
            .metadata()
            .map_err(|_| "partial download changed".to_owned())?;
        let mut std_file = cap_file.into_std();
        let opened_id = FileIdentity::from_std_file(&std_file)
            .map_err(|_| "partial download changed".to_owned())?;
        if !opened.is_file() || before.as_ref().is_some_and(|b| opened_id != *b) {
            return Err("partial download changed".to_owned());
        }
        let mut hasher = Sha256::new();
        let mut buf = [0u8; 32 * 1024];
        let mut have: i64 = 0;
        loop {
            let n = std_file.read(&mut buf).map_err(|e| e.to_string())?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
            have = have.saturating_add(n as i64);
        }
        std_file.seek(SeekFrom::End(0)).map_err(|e| e.to_string())?;
        Ok((std_file, have, hasher))
    }

    /// Removes the partial file (and its subdirectory if empty; best effort).
    pub fn remove_partial(&self) {
        if let Ok(part_dir) = self.open_existing_part_dir() {
            let _ = part_dir.remove_file(self.part_name());
        }
        self.cleanup_empty_part_dir();
    }

    /// Atomically publishes the partial file to `<leaf>`, tags it with
    /// Mark-of-the-Web on Windows, and removes the partial file (`finalize` /
    /// `publish` in `client/file_grants.go`).
    pub fn finalize(&self) -> Result<(), String> {
        self.publish()?;
        // Mark before the partial cleanup so a cleanup failure never leaves an
        // unmarked download.
        mark_downloaded(&self.full_path());
        if self.existing.is_some() {
            self.cleanup_empty_part_dir();
            return Ok(());
        }
        let part_dir = self.open_existing_part_dir()?;
        part_dir
            .remove_file(self.part_name())
            .map_err(|e| e.to_string())?;
        self.cleanup_empty_part_dir();
        Ok(())
    }

    fn publish(&self) -> Result<(), String> {
        self.check_destination()?;
        let part_dir = self.open_existing_part_dir()?;
        let part = self.part_name();
        if self.existing.is_some() {
            return part_dir
                .rename(&part, &self.root, &self.leaf)
                .map_err(|e| e.to_string());
        }
        if part_dir.hard_link(&part, &self.root, &self.leaf).is_err() {
            // Fallback for filesystems without hardlink support (FAT/exFAT):
            // exclusive create prevents overwriting a racing destination.
            let mut src = part_dir.open(&part).map_err(|e| e.to_string())?;
            let mut opts = CapOpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use cap_std::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            let mut out = self
                .root
                .open_with(&self.leaf, &opts)
                .map_err(|e| e.to_string())?
                .into_std();
            let copy_res = io::copy(&mut src, &mut out).and_then(|_| out.sync_all());
            let info = FileIdentity::from_std_file(&out).ok();
            drop(out);
            if let Err(err) = copy_res {
                if let (Some(expected), Ok(cur)) = (
                    info,
                    FileIdentity::from_cap_regular_file(&self.root, &self.leaf),
                ) && cur == expected
                {
                    let _ = self.root.remove_file(&self.leaf);
                }
                return Err(err.to_string());
            }
        }
        Ok(())
    }
}

// --- File-transfer Target Resolution & Pinned TLS Transport ------------------

/// Resolved data-port endpoint (`ftEndpoint` in `client/file_transfer_control.go`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FtEndpoint {
    pub addr: String,
    pub fingerprint: String,
    pub cert_der: Vec<u8>,
    pub tls: bool,
    pub epoch: u64,
}

/// Resolves the file-transfer data-port target from an atomic `ConnManager`
/// snapshot, refusing invalid ports, TLS-to-plaintext downgrades, and
/// mismatched pins (`ftTarget` in `client/file_transfer_control.go`).
pub fn resolve_ft_target(
    cm: &ConnManager,
    init: &FileTransferInitResponse,
) -> Result<FtEndpoint, String> {
    let snap = cm
        .transfer_target_snapshot()
        .ok_or_else(|| "not connected".to_owned())?;
    resolve_ft_target_from_snapshot(&snap, init)
}

fn resolve_ft_target_from_snapshot(
    snap: &TransferTargetSnapshot,
    init: &FileTransferInitResponse,
) -> Result<FtEndpoint, String> {
    if !(1..=65535).contains(&init.port) {
        return Err("invalid file transfer port".to_owned());
    }
    let (host, _) = split_host_port(&snap.remote_addr)?;
    let addr = join_host_port(host, &init.port.to_string());
    if !init.tls {
        if snap.tls_used || !snap.fingerprint.is_empty() {
            return Err(
                "server offered a plaintext file transfer port — refusing the transfer".to_owned(),
            );
        }
        return Ok(FtEndpoint {
            addr,
            fingerprint: String::new(),
            cert_der: Vec::new(),
            tls: false,
            epoch: snap.transfer_epoch,
        });
    }
    let fingerprint = if init.tls_fingerprint.is_empty() {
        snap.fingerprint.clone()
    } else {
        init.tls_fingerprint.clone()
    };
    if fingerprint.is_empty() {
        return Err("file transfer TLS fingerprint is missing — refusing the transfer".to_owned());
    }
    if !snap.fingerprint.is_empty() && !secure_equal_fold(&fingerprint, &snap.fingerprint) {
        return Err(
            "file transfer certificate does not match the server — refusing the transfer"
                .to_owned(),
        );
    }
    if snap.peer_certificate_der.is_empty() {
        return Err(
            "file transfer TLS certificate is unavailable — refusing the transfer".to_owned(),
        );
    }
    Ok(FtEndpoint {
        addr,
        fingerprint,
        cert_der: snap.peer_certificate_der.clone(),
        tls: true,
        epoch: snap.transfer_epoch,
    })
}

/// Sends an epoch-pinned `MSG_FILE_TRANSFER_INIT` request and resolves the
/// resulting data-port endpoint against the exact same control snapshot.
async fn init_file_transfer_on(
    cm: &ConnManager,
    req: &FileTransferInit,
) -> Result<(FileTransferInitResponse, FtEndpoint), String> {
    let snap = transfer_target(cm)?;
    let wanted = Arc::new(());
    init_file_transfer_while(cm, &snap, req, &Arc::downgrade(&wanted)).await
}

fn transfer_target(cm: &ConnManager) -> Result<TransferTargetSnapshot, String> {
    cm.transfer_target_snapshot()
        .ok_or_else(|| "not connected".to_owned())
}

/// Asks only the login of `snap`, and nothing when `wanted` ended before it was this
/// request's turn.
async fn init_file_transfer_while(
    cm: &ConnManager,
    snap: &TransferTargetSnapshot,
    req: &FileTransferInit,
    wanted: &Weak<()>,
) -> Result<(FileTransferInitResponse, FtEndpoint), String> {
    let frame = cm
        .request_on_while(
            wanted,
            snap.control_epoch,
            MSG_FILE_TRANSFER_INIT,
            MSG_FILE_TRANSFER_INIT_RESPONSE,
            req,
            Duration::from_secs(10),
        )
        .await
        .map_err(|e| e.to_string())?;
    if !cm.is_epoch_active(snap.control_epoch) {
        return Err("not connected".to_owned());
    }
    let init = decode::<FileTransferInitResponse>(Some(&frame)).map_err(|e| e.to_string())?;
    let ep = resolve_ft_target_from_snapshot(snap, &init)?;
    Ok((init, ep))
}

/// Verifier that pins the data port to the exact DER leaf certificate and
/// SHA-256 fingerprint authenticated on the control channel (`pinnedTLSConfig`).
#[derive(Debug)]
struct PinnedFtCertVerifier {
    expected_der: Vec<u8>,
    expected_fingerprint: String,
    supported_algs: WebPkiSupportedAlgorithms,
}

impl ServerCertVerifier for PinnedFtCertVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, TlsError> {
        let got = noxa_tlscert::fingerprint_der(end_entity.as_ref());
        if !secure_equal_fold(&got, &self.expected_fingerprint)
            || end_entity.as_ref() != self.expected_der.as_slice()
        {
            return Err(TlsError::General(format!(
                "file transfer certificate mismatch ({got}, expected {})",
                self.expected_fingerprint
            )));
        }
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        verify_tls12_signature(message, cert, dss, &self.supported_algs)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        verify_tls13_signature(message, cert, dss, &self.supported_algs)
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.supported_algs.supported_schemes()
    }
}

/// Builds a TLS 1.3 client configuration pinned to `cert_der` and `fingerprint`
/// using `noxa_tlscert::provider()` (`aws-lc-rs`, zero `ring`) (`pinnedTLSConfig`).
pub fn pinned_ft_tls_config(cert_der: &[u8], fingerprint: &str) -> Result<ClientConfig, String> {
    if fingerprint.is_empty() {
        return Err("file transfer TLS fingerprint is missing".to_owned());
    }
    if cert_der.is_empty() {
        return Err("file transfer TLS certificate is missing".to_owned());
    }
    let got = noxa_tlscert::fingerprint_der(cert_der);
    if !secure_equal_fold(&got, fingerprint) {
        return Err(format!(
            "file transfer certificate mismatch ({got}, expected {fingerprint})"
        ));
    }
    let provider = noxa_tlscert::provider();
    let verifier = Arc::new(PinnedFtCertVerifier {
        expected_der: cert_der.to_vec(),
        expected_fingerprint: fingerprint.to_owned(),
        supported_algs: provider.signature_verification_algorithms,
    });
    let config = ClientConfig::builder_with_provider(Arc::new(provider))
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|e| format!("configure file transfer TLS 1.3: {e}"))?
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_no_client_auth();
    Ok(config)
}

/// Injectable dialer for file-transfer data-port connections (`transferDial`).
pub trait FtDialer: Send + Sync {
    fn dial<'a>(
        &'a self,
        ep: &'a FtEndpoint,
    ) -> BoxFuture<'a, Result<Box<dyn AsyncStream>, FileTransferError>>;
}

/// Production TCP / pinned TLS 1.3 file-transfer dialer (`ftDial`).
#[derive(Debug, Default, Clone, Copy)]
pub struct DefaultFtDialer;

impl FtDialer for DefaultFtDialer {
    fn dial<'a>(
        &'a self,
        ep: &'a FtEndpoint,
    ) -> BoxFuture<'a, Result<Box<dyn AsyncStream>, FileTransferError>> {
        Box::pin(async move {
            let tcp =
                tokio::time::timeout(FILE_TRANSFER_DIAL_TIMEOUT, TcpStream::connect(&ep.addr))
                    .await
                    .map_err(|_| {
                        FileTransferError::RetryableIo("file transfer dial timed out".to_owned())
                    })?
                    .map_err(|e| FileTransferError::RetryableIo(e.to_string()))?;
            if !ep.tls {
                return Ok(Box::new(tcp) as Box<dyn AsyncStream>);
            }
            let tls_cfg = pinned_ft_tls_config(&ep.cert_der, &ep.fingerprint)
                .map_err(FileTransferError::Other)?;
            let (host, _) = split_host_port(&ep.addr).map_err(FileTransferError::Other)?;
            let server_name: ServerName<'static> = if let Ok(ip) = host.parse::<IpAddr>() {
                ServerName::IpAddress(PkiIpAddr::from(ip))
            } else {
                ServerName::try_from(host.to_owned())
                    .unwrap_or_else(|_| ServerName::try_from("localhost").expect("valid DNS name"))
            };
            let connector = TlsConnector::from(Arc::new(tls_cfg));
            let tls_stream = tokio::time::timeout(
                FILE_TRANSFER_DIAL_TIMEOUT,
                connector.connect(server_name, tcp),
            )
            .await
            .map_err(|_| {
                FileTransferError::RetryableIo("file transfer TLS handshake timed out".to_owned())
            })?
            .map_err(|e| FileTransferError::Other(e.to_string()))?;
            Ok(Box::new(tls_stream) as Box<dyn AsyncStream>)
        })
    }
}

fn is_any_canceled(
    cancel_rx: &watch::Receiver<bool>,
    external_cancel: Option<&watch::Receiver<bool>>,
) -> bool {
    *cancel_rx.borrow() || external_cancel.is_some_and(|r| *r.borrow())
}

async fn wait_any_cancel(
    cancel_rx: &mut watch::Receiver<bool>,
    external_cancel: Option<&mut watch::Receiver<bool>>,
) {
    if is_any_canceled(cancel_rx, external_cancel.as_deref()) {
        return;
    }
    if let Some(ext) = external_cancel {
        tokio::select! {
            biased;
            _ = cancel_rx.changed() => {}
            _ = ext.changed() => {}
        }
    } else {
        let _ = cancel_rx.changed().await;
    }
}

async fn ft_dial_cancellable(
    dialer: &dyn FtDialer,
    ep: &FtEndpoint,
    cancel_rx: &mut watch::Receiver<bool>,
    external_cancel: Option<&mut watch::Receiver<bool>>,
) -> Result<Box<dyn AsyncStream>, FileTransferError> {
    if is_any_canceled(cancel_rx, external_cancel.as_deref()) {
        return Err(FileTransferError::Canceled);
    }
    tokio::select! {
        biased;
        () = wait_any_cancel(cancel_rx, external_cancel) => {
            Err(FileTransferError::Canceled)
        }
        res = dialer.dial(ep) => res,
    }
}

async fn ft_write_frame_ext(
    stream: &mut dyn AsyncStream,
    frame: &Frame,
    cancel_rx: &mut watch::Receiver<bool>,
    external_cancel: Option<&mut watch::Receiver<bool>>,
) -> Result<(), FileTransferError> {
    if is_any_canceled(cancel_rx, external_cancel.as_deref()) {
        return Err(FileTransferError::Canceled);
    }
    tokio::select! {
        biased;
        () = wait_any_cancel(cancel_rx, external_cancel) => {
            Err(FileTransferError::Canceled)
        }
        res = tokio::time::timeout(FILE_TRANSFER_IDLE_TIMEOUT, write_frame_async(stream, frame)) => {
            match res {
                Err(_) => Err(FileTransferError::RetryableIo("file transfer write timed out".to_owned())),
                Ok(Ok(())) => Ok(()),
                Ok(Err(e)) => Err(FileTransferError::RetryableIo(e.to_string())),
            }
        }
    }
}

async fn ft_write_json<T: Serialize>(
    stream: &mut dyn AsyncStream,
    frame_type: u16,
    value: &T,
    cancel_rx: &mut watch::Receiver<bool>,
) -> Result<(), FileTransferError> {
    ft_write_json_ext(stream, frame_type, value, cancel_rx, None).await
}

async fn ft_write_json_ext<T: Serialize>(
    stream: &mut dyn AsyncStream,
    frame_type: u16,
    value: &T,
    cancel_rx: &mut watch::Receiver<bool>,
    external_cancel: Option<&mut watch::Receiver<bool>>,
) -> Result<(), FileTransferError> {
    let payload = serde_json::to_vec(value).map_err(|e| FileTransferError::Other(e.to_string()))?;
    let frame = Frame::new(frame_type, payload);
    ft_write_frame_ext(stream, &frame, cancel_rx, external_cancel).await
}

async fn ft_read_frame(
    stream: &mut dyn AsyncStream,
    cancel_rx: &mut watch::Receiver<bool>,
) -> Result<Frame, FileTransferError> {
    ft_read_frame_ext(stream, cancel_rx, None).await
}

async fn ft_read_frame_ext(
    stream: &mut dyn AsyncStream,
    cancel_rx: &mut watch::Receiver<bool>,
    external_cancel: Option<&mut watch::Receiver<bool>>,
) -> Result<Frame, FileTransferError> {
    if is_any_canceled(cancel_rx, external_cancel.as_deref()) {
        return Err(FileTransferError::Canceled);
    }
    tokio::select! {
        biased;
        () = wait_any_cancel(cancel_rx, external_cancel) => {
            Err(FileTransferError::Canceled)
        }
        res = tokio::time::timeout(FILE_TRANSFER_IDLE_TIMEOUT, read_frame_async(stream)) => {
            match res {
                Err(_) => Err(FileTransferError::RetryableIo("file transfer read timed out".to_owned())),
                Ok(Ok(frame)) => Ok(frame),
                Ok(Err(err @ (FrameReadErr::TooLarge | FrameReadErr::InvalidLength(_)))) => {
                    Err(FileTransferError::Other(err.to_string()))
                }
                Ok(Err(err)) => Err(FileTransferError::RetryableIo(err.to_string())),
            }
        }
    }
}

async fn ft_read_status_ext(
    stream: &mut dyn AsyncStream,
    cancel_rx: &mut watch::Receiver<bool>,
    external_cancel: Option<&mut watch::Receiver<bool>>,
) -> Result<(), FileTransferError> {
    let frame = ft_read_frame_ext(stream, cancel_rx, external_cancel).await?;
    if frame.msg_type != FT_STATUS {
        return Err(FileTransferError::Other(format!(
            "expected status frame, got {}",
            frame.msg_type
        )));
    }
    #[derive(Deserialize)]
    struct StatusPayload {
        #[serde(default)]
        ok: bool,
        #[serde(default)]
        error: String,
    }
    let st: StatusPayload = serde_json::from_slice(&frame.payload)
        .map_err(|e| FileTransferError::Other(e.to_string()))?;
    if !st.ok {
        return Err(FileTransferError::ServerFailed(st.error));
    }
    Ok(())
}

/// Core streaming download protocol (`ftDownloadStream` in
/// `client/file_transfer_transport.go`).
#[allow(clippy::too_many_arguments)]
pub async fn ft_download_stream<W, F>(
    stream: &mut dyn AsyncStream,
    init_payload: &serde_json::Value,
    out: &mut W,
    max_bytes: usize,
    mut total: i64,
    hasher: &mut Sha256,
    cancel_rx: &mut watch::Receiver<bool>,
    mut on_chunk: F,
) -> Result<i64, FileTransferError>
where
    W: io::Write,
    F: FnMut(i64) -> Result<(), FileTransferError>,
{
    ft_write_json(stream, FT_INIT, init_payload, cancel_rx).await?;
    loop {
        let frame = ft_read_frame(stream, cancel_rx).await?;
        match frame.msg_type {
            FT_CHUNK => {
                let next_total = total.saturating_add(frame.payload.len() as i64);
                if max_bytes > 0 && next_total > max_bytes as i64 {
                    return Err(FileTransferError::Other(format!(
                        "file exceeds {max_bytes} byte in-memory transfer limit; use streaming download"
                    )));
                }
                out.write_all(&frame.payload)
                    .map_err(|e| FileTransferError::Other(e.to_string()))?;
                total = next_total;
                hasher.update(&frame.payload);
                on_chunk(total)?;
            }
            FT_STATUS => {
                #[derive(Deserialize)]
                struct StatusPayload {
                    #[serde(default)]
                    ok: bool,
                    #[serde(default)]
                    error: String,
                }
                let st: StatusPayload = serde_json::from_slice(&frame.payload)
                    .map_err(|e| FileTransferError::Other(e.to_string()))?;
                if st.ok {
                    return Err(FileTransferError::Other(
                        "download completed without a digest".to_owned(),
                    ));
                }
                return Err(FileTransferError::Rejected(st.error));
            }
            FT_DIGEST => {
                #[derive(Deserialize)]
                struct DigestPayload {
                    #[serde(default)]
                    sha256: String,
                }
                let d: DigestPayload = serde_json::from_slice(&frame.payload)
                    .map_err(|e| FileTransferError::Other(e.to_string()))?;
                let computed = hex::encode(hasher.clone().finalize());
                if d.sha256 != computed {
                    return Err(FileTransferError::DigestMismatch);
                }
                ft_read_status_ext(stream, cancel_rx, None).await?;
                return Ok(total);
            }
            other => {
                return Err(FileTransferError::Other(format!(
                    "unexpected frame type {other}"
                )));
            }
        }
    }
}

// --- Resumable Upload Core (`client/file_transfer_resume.go`) ----------------

/// Describes one upload independent of its data source (`uploadRequest`).
#[derive(Debug, Clone)]
pub struct UploadRequest {
    pub channel_id: i64,
    pub folder: String,
    pub name: String,
    pub size: i64,
    pub sum: String,
}

/// Source abstraction for random-access upload reads (mirrors Go's `io.ReaderAt`).
pub trait UploadSource: Send + Sync {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize>;
}

impl UploadSource for Vec<u8> {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        let off = usize::try_from(offset).unwrap_or(self.len());
        if off >= self.len() {
            return Ok(0);
        }
        let n = (self.len() - off).min(buf.len());
        buf[..n].copy_from_slice(&self[off..off + n]);
        Ok(n)
    }
}

/// File-backed `UploadSource` serialized by a mutex for portable zero-`unsafe`
/// positioned reads across Unix and Windows.
pub struct FileUploadSource {
    file: Mutex<File>,
}

impl FileUploadSource {
    #[must_use]
    pub fn new(file: File) -> Self {
        Self {
            file: Mutex::new(file),
        }
    }
}

impl UploadSource for FileUploadSource {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        let mut f = self.file.lock().unwrap_or_else(PoisonError::into_inner);
        f.seek(SeekFrom::Start(offset))?;
        f.read(buf)
    }
}

/// Computes lowercase hex SHA-256 of `size` bytes from `src` without loading
/// the whole file into memory (`sha256Of`).
pub fn sha256_of_source(src: &dyn UploadSource, size: i64) -> Result<String, String> {
    if size < 0 {
        return Err("invalid negative size".to_owned());
    }
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 32 * 1024];
    let mut offset = 0_u64;
    let total = size as u64;
    while offset < total {
        let want = ((total - offset) as usize).min(buf.len());
        let n = src
            .read_at(offset, &mut buf[..want])
            .map_err(|e| e.to_string())?;
        if n == 0 {
            return Err(io::Error::from(io::ErrorKind::UnexpectedEof).to_string());
        }
        hasher.update(&buf[..n]);
        offset += n as u64;
    }
    Ok(hex::encode(hasher.finalize()))
}

/// Computes the backoff wait before upload retry `attempt` (1-based): 1s, 2s, 4s.
#[must_use]
pub const fn default_upload_retry_delay(attempt: usize) -> Duration {
    let raw = attempt.saturating_sub(1);
    let shift = if raw > 10 { 10 } else { raw } as u32;
    Duration::from_secs(1_u64 << shift)
}

/// Requests an epoch-pinned upload transfer token on the control channel
/// and returns both the init response and its epoch-bound endpoint (`initUpload`).
pub async fn init_upload_on(
    cm: &ConnManager,
    req: &UploadRequest,
) -> Result<(FileTransferInitResponse, FtEndpoint), String> {
    init_upload_with_target_on(cm, req).await
}

async fn init_upload_with_target_on(
    cm: &ConnManager,
    req: &UploadRequest,
) -> Result<(FileTransferInitResponse, FtEndpoint), String> {
    init_file_transfer_on(
        cm,
        &FileTransferInit {
            channel_id: req.channel_id,
            folder: req.folder.clone(),
            direction: "upload".to_owned(),
            name: req.name.clone(),
            size: req.size,
            sha256: req.sum.clone(),
        },
    )
    .await
}

/// Streams `src` to the data port with automatic resume and exponential
/// backoff on transient transport errors (`uploadWithResume`).
#[allow(clippy::too_many_arguments)]
pub async fn upload_with_resume<P>(
    cm: &ConnManager,
    dialer: &dyn FtDialer,
    track_id: &str,
    req: &UploadRequest,
    src: &dyn UploadSource,
    mut first: Option<(FileTransferInitResponse, FtEndpoint)>,
    mut progress: P,
    mut external_cancel: Option<watch::Receiver<bool>>,
    retry_delay: fn(usize) -> Duration,
) -> Result<(), FileTransferError>
where
    P: FnMut(i64),
{
    let is_ext_canceled =
        |rx: &Option<watch::Receiver<bool>>| rx.as_ref().is_some_and(|r| *r.borrow());
    // When a pre-initialized response is supplied, verify its issuance epoch
    // still matches the currently installed transport before registering or
    // dialing so reconnecting ConnManager cannot rebind an abandoned init.
    if let Some((_, ref ep)) = first
        && cm
            .transfer_target_snapshot()
            .is_none_or(|snap| snap.transfer_epoch != ep.epoch)
    {
        return Err(FileTransferError::Other("not connected".to_owned()));
    }
    // When the caller supplies a stable transfer ID, register cancellation once
    // up front and keep it registered across init, dial, streaming, and retries
    // so cancel_transfer_for_tab never misses a window between attempts.
    let mut persistent_track = if !track_id.is_empty() {
        let track_epoch = first
            .as_ref()
            .map_or_else(|| cm.transfer_epoch(), |(_, ep)| ep.epoch);
        let Some((rx, tok)) = cm.track_transfer_at(track_id, track_epoch) else {
            return Err(FileTransferError::Canceled);
        };
        Some((rx, UntrackGuard::new(cm, tok)))
    } else {
        None
    };

    let mut last_err: Option<FileTransferError> = None;
    for attempt in 0..=UPLOAD_RESUME_RETRIES {
        if is_ext_canceled(&external_cancel)
            || persistent_track
                .as_ref()
                .is_some_and(|(rx, _)| *rx.borrow())
        {
            return Err(FileTransferError::Canceled);
        }
        let (init, ep) = match first.take() {
            Some((i, ep)) => {
                if cm
                    .transfer_target_snapshot()
                    .is_none_or(|snap| snap.transfer_epoch != ep.epoch)
                {
                    return Err(FileTransferError::Other("not connected".to_owned()));
                }
                (i, ep)
            }
            None => {
                let init_fut = init_upload_with_target_on(cm, req);
                let init_res = if let Some((ref mut rx, _)) = persistent_track {
                    tokio::select! {
                        biased;
                        () = wait_any_cancel(rx, external_cancel.as_mut()) => {
                            return Err(FileTransferError::Canceled);
                        }
                        res = init_fut => res,
                    }
                } else if let Some(ref mut ext) = external_cancel {
                    tokio::select! {
                        biased;
                        _ = ext.changed() => {
                            return Err(FileTransferError::Canceled);
                        }
                        res = init_fut => res,
                    }
                } else {
                    init_fut.await
                };
                match init_res {
                    Ok(pair) => pair,
                    Err(err) => {
                        if let Some(prev) = last_err {
                            return Err(prev);
                        }
                        return Err(FileTransferError::Other(err));
                    }
                }
            }
        };
        let mut attempt_track = if persistent_track.is_none() {
            let Some((rx, tok)) = cm.track_transfer_at(&init.transfer_id, ep.epoch) else {
                return Err(FileTransferError::Canceled);
            };
            Some((rx, UntrackGuard::new(cm, tok)))
        } else {
            None
        };
        let cancel_rx = if let Some((ref mut rx, _)) = persistent_track {
            rx
        } else {
            &mut attempt_track.as_mut().expect("tracked").0
        };
        if is_any_canceled(cancel_rx, external_cancel.as_ref()) {
            return Err(FileTransferError::Canceled);
        }
        let offset = if init.resumable && init.resume_offset > 0 && init.resume_offset <= req.size {
            init.resume_offset
        } else {
            0
        };
        match send_upload_range(
            dialer,
            &ep,
            &init,
            offset,
            src,
            req,
            &mut progress,
            cancel_rx,
            external_cancel.as_mut(),
        )
        .await
        {
            Ok(()) => return Ok(()),
            Err(err) => {
                if is_any_canceled(cancel_rx, external_cancel.as_ref()) {
                    return Err(FileTransferError::Canceled);
                }
                if attempt >= UPLOAD_RESUME_RETRIES || !err.is_retryable_upload() {
                    return Err(err);
                }
                last_err = Some(err);
                let delay = retry_delay(attempt + 1);
                if !wait_before_retry(delay, cancel_rx, external_cancel.as_mut()).await {
                    return Err(FileTransferError::Canceled);
                }
            }
        }
    }
    Err(last_err.unwrap_or(FileTransferError::Canceled))
}

#[allow(clippy::too_many_arguments)]
async fn send_upload_range<P>(
    dialer: &dyn FtDialer,
    ep: &FtEndpoint,
    init: &FileTransferInitResponse,
    offset: i64,
    src: &dyn UploadSource,
    req: &UploadRequest,
    progress: &mut P,
    cancel_rx: &mut watch::Receiver<bool>,
    mut external_cancel: Option<&mut watch::Receiver<bool>>,
) -> Result<(), FileTransferError>
where
    P: FnMut(i64),
{
    let mut stream =
        ft_dial_cancellable(dialer, ep, cancel_rx, external_cancel.as_deref_mut()).await?;

    let mut init_frame = serde_json::json!({
        "token": init.token,
        "transfer_id": init.transfer_id,
    });
    if init.resumable && offset > 0 {
        init_frame["offset"] = serde_json::json!(offset);
    }
    ft_write_json_ext(
        stream.as_mut(),
        FT_INIT,
        &init_frame,
        cancel_rx,
        external_cancel.as_deref_mut(),
    )
    .await?;

    let mut buf = vec![0u8; 32 * 1024];
    let mut sent = offset;
    progress(sent);
    while sent < req.size {
        if is_any_canceled(cancel_rx, external_cancel.as_deref()) {
            return Err(FileTransferError::Canceled);
        }
        let want = ((req.size - sent) as usize).min(buf.len());
        let n = src
            .read_at(sent as u64, &mut buf[..want])
            .map_err(|e| FileTransferError::LocalRead(format!("reading {}: {e}", req.name)))?;
        if n == 0 {
            return Err(FileTransferError::LocalRead(format!(
                "reading {}: unexpected EOF",
                req.name
            )));
        }
        let chunk = Frame::new(FT_CHUNK, buf[..n].to_vec());
        ft_write_frame_ext(
            stream.as_mut(),
            &chunk,
            cancel_rx,
            external_cancel.as_deref_mut(),
        )
        .await?;
        sent += n as i64;
        progress(sent);
    }
    let digest = serde_json::json!({ "sha256": req.sum });
    ft_write_json_ext(
        stream.as_mut(),
        FT_DIGEST,
        &digest,
        cancel_rx,
        external_cancel.as_deref_mut(),
    )
    .await?;
    ft_read_status_ext(stream.as_mut(), cancel_rx, external_cancel).await
}

async fn wait_before_retry(
    delay: Duration,
    cancel_rx: &mut watch::Receiver<bool>,
    external_cancel: Option<&mut watch::Receiver<bool>>,
) -> bool {
    if is_any_canceled(cancel_rx, external_cancel.as_deref()) {
        return false;
    }
    tokio::select! {
        biased;
        () = wait_any_cancel(cancel_rx, external_cancel) => false,
        () = tokio::time::sleep(delay) => true,
    }
}

/// Emits a throttled `"ft_progress"` event on `cm` (`ftEmit`).
pub fn ft_emit(cm: &ConnManager, progress: &FtProgress) {
    let terminal = progress.status != "active";
    if !cm.should_emit_transfer_progress(
        &progress.id,
        &progress.direction,
        &progress.name,
        progress.transferred,
        progress.total,
        terminal,
        Instant::now(),
    ) {
        return;
    }
    if let Ok(val) = serde_json::to_value(progress) {
        cm.emit("ft_progress", val);
    }
}

// --- Role-mode File Mutation Acknowledgements (`client/file_ack.go`) ---------

/// Sends a file delete or rename mutation on `cm`, validating the complete
/// non-null echoed tuple in role mode (`mutateFile`).
pub async fn mutate_file_on(cm: &ConnManager, mut want: FileMutationSaved) -> Result<(), String> {
    let ack = cm.uses_role_authorization();
    if want.operation == MSG_FILE_DELETE {
        let msg = FileDelete {
            ack_requested: ack,
            channel_id: want.channel_id,
            folder: want.folder.clone(),
            name: want.name.clone(),
        };
        if !ack {
            return cm
                .write(want.operation, &msg)
                .await
                .map_err(|e| e.to_string());
        }
        want.client_id = cm.client_id_snapshot();
        if want.client_id.is_empty()
            || want.channel_id < 0
            || want.name.is_empty()
            || want.new_channel_id < 0
        {
            return Err("invalid file request; refresh the file browser".to_owned());
        }
        let frame = cm
            .request(
                want.operation,
                MSG_FILE_MUTATION_SAVED,
                &msg,
                Duration::from_secs(20),
            )
            .await
            .map_err(|e| e.to_string())?;
        verify_file_mutation_saved(&frame, &want)
    } else if want.operation == MSG_FILE_RENAME {
        let msg = FileRename {
            ack_requested: ack,
            channel_id: want.channel_id,
            folder: want.folder.clone(),
            name: want.name.clone(),
            new_channel_id: want.new_channel_id,
            new_folder: want.new_folder.clone(),
            new_name: want.new_name.clone(),
        };
        if !ack {
            return cm
                .write(want.operation, &msg)
                .await
                .map_err(|e| e.to_string());
        }
        want.client_id = cm.client_id_snapshot();
        if want.client_id.is_empty()
            || want.channel_id < 0
            || want.name.is_empty()
            || want.new_channel_id < 0
        {
            return Err("invalid file request; refresh the file browser".to_owned());
        }
        let frame = cm
            .request(
                want.operation,
                MSG_FILE_MUTATION_SAVED,
                &msg,
                Duration::from_secs(20),
            )
            .await
            .map_err(|e| e.to_string())?;
        verify_file_mutation_saved(&frame, &want)
    } else {
        Err("unsupported file mutation".to_owned())
    }
}

fn verify_file_mutation_saved(frame: &Frame, want: &FileMutationSaved) -> Result<(), String> {
    let raw: serde_json::Value =
        serde_json::from_slice(&frame.payload).map_err(|e| e.to_string())?;
    let obj = raw
        .as_object()
        .ok_or_else(|| "incomplete file acknowledgement; refresh before retrying".to_owned())?;
    for key in [
        "operation",
        "client_id",
        "channel_id",
        "folder",
        "name",
        "new_channel_id",
        "new_folder",
        "new_name",
    ] {
        if obj.get(key).is_none_or(serde_json::Value::is_null) {
            return Err("incomplete file acknowledgement; refresh before retrying".to_owned());
        }
    }
    let saved = decode::<FileMutationSaved>(Some(frame)).map_err(|e| e.to_string())?;
    if saved != *want {
        return Err(
            "file acknowledgement does not match the request; refresh before retrying".to_owned(),
        );
    }
    Ok(())
}

// --- High-level Control + Data Helpers ---------------------------------------

/// Downloads a file in memory on `cm` up to `max_bytes` (`ftGetBytesInFolderWithLimit`).
/// `on_progress` gets the number of bytes received so far.
pub async fn ft_get_bytes_in_folder_with_limit(
    cm: &Arc<ConnManager>,
    dialer: &dyn FtDialer,
    channel_id: i64,
    folder: &str,
    name: &str,
    max_bytes: usize,
    on_progress: &(dyn Fn(i64) + Send + Sync),
) -> Result<Vec<u8>, String> {
    let request = FileTransferInit {
        channel_id,
        folder: folder.to_owned(),
        direction: "download".to_owned(),
        name: name.to_owned(),
        size: 0,
        sha256: String::new(),
    };
    // Canceling drops this function. A request dropped before its answer closes the
    // connection, so it runs in its own task. The server forgets an unused answer itself.
    let snap = transfer_target(cm)?;
    let wanted = Arc::new(());
    let (asking, still_wanted) = (Arc::clone(cm), Arc::downgrade(&wanted));
    let asked = tokio::spawn(async move {
        init_file_transfer_while(&asking, &snap, &request, &still_wanted).await
    });
    let (init, ep) = asked.await.map_err(|e| e.to_string())??;
    let Some((mut cancel_rx, token)) = cm.track_transfer_at(&init.transfer_id, ep.epoch) else {
        return Err(ERR_TRANSFER_CANCELED.to_owned());
    };
    let _untrack = UntrackGuard::new(cm, token);
    let mut stream = ft_dial_cancellable(dialer, &ep, &mut cancel_rx, None)
        .await
        .map_err(|e| e.to_string())?;
    let init_payload = serde_json::json!({
        "token": init.token,
        "transfer_id": init.transfer_id,
    });
    let mut out = Vec::new();
    let mut hasher = Sha256::new();
    ft_download_stream(
        stream.as_mut(),
        &init_payload,
        &mut out,
        max_bytes,
        0,
        &mut hasher,
        &mut cancel_rx,
        |received| {
            on_progress(received);
            Ok(())
        },
    )
    .await
    .map_err(|e| e.to_string())?;
    Ok(out)
}

/// Uploads bytes into `(channel_id, folder, name)` with resume (`ftPutBytesInFolder`).
pub async fn ft_put_bytes_in_folder(
    cm: &ConnManager,
    dialer: &dyn FtDialer,
    channel_id: i64,
    folder: &str,
    name: &str,
    data: Vec<u8>,
    retry_delay: fn(usize) -> Duration,
) -> Result<(), String> {
    let sum = hex::encode(Sha256::digest(&data));
    let req = UploadRequest {
        channel_id,
        folder: folder.to_owned(),
        name: name.to_owned(),
        size: data.len() as i64,
        sum,
    };
    upload_with_resume(cm, dialer, "", &req, &data, None, |_| {}, None, retry_delay)
        .await
        .map_err(|e| e.to_string())
}

/// Streams a download into `dest` with resume, progress reporting, destination
/// reservation, and poisoned-partial cleanup (`ftDownloadApproved`).
#[allow(clippy::too_many_arguments)]
pub async fn ft_download_approved(
    cm: &ConnManager,
    dialer: &dyn FtDialer,
    id: &str,
    ep: &FtEndpoint,
    token: &str,
    transfer_id: &str,
    dest: &DownloadDestination,
    progress: &mut FtProgress,
) -> Result<(), FileTransferError> {
    let dest_path = dest.full_path();
    let _reservation =
        reserve_download_destination(&dest_path).map_err(FileTransferError::Other)?;
    let (mut out, have, mut hasher) = dest
        .open_partial_for_resume()
        .map_err(FileTransferError::Other)?;
    progress.transferred = have;
    progress.resumed = have;

    let Some((mut cancel_rx, track_tok)) = cm.track_transfer_at(id, ep.epoch) else {
        return Err(FileTransferError::Canceled);
    };
    let _untrack = UntrackGuard::new(cm, track_tok);
    let mut stream = ft_dial_cancellable(dialer, ep, &mut cancel_rx, None).await?;
    let start = Instant::now();
    let init_payload = serde_json::json!({
        "token": token,
        "transfer_id": transfer_id,
        "offset": have,
    });
    let res = ft_download_stream(
        stream.as_mut(),
        &init_payload,
        &mut out,
        0,
        have,
        &mut hasher,
        &mut cancel_rx,
        |transferred| {
            progress.transferred = transferred;
            if progress.total == 0 {
                progress.total = -1;
            }
            let elapsed = start.elapsed().as_secs_f64();
            if elapsed > 0.0 {
                progress.bytes_per_sec = ((transferred - have) as f64 / elapsed) as i64;
            }
            ft_emit(cm, progress);
            Ok(())
        },
    )
    .await;
    drop(_untrack);
    let sync_res = out.flush().and_then(|()| out.sync_all());
    drop(out);

    let verified_total = match res {
        Ok(total_bytes) => total_bytes,
        Err(err) => {
            if err.is_digest_mismatch()
                || (have > 0 && progress.transferred == have && err.is_rejected())
            {
                dest.remove_partial();
            }
            return Err(err);
        }
    };
    if let Err(err) = sync_res {
        return Err(FileTransferError::Other(err.to_string()));
    }
    dest.finalize().map_err(FileTransferError::Other)?;
    progress.transferred = verified_total;
    progress.total = verified_total;
    Ok(())
}

async fn file_list_on(
    cm: &ConnManager,
    channel_id: i64,
    folder: &str,
) -> Result<FileListResponse, String> {
    let frame = cm
        .request(
            MSG_FILE_LIST,
            MSG_FILE_LIST_RESPONSE,
            &FileList {
                channel_id,
                folder: folder.to_owned(),
                path: String::new(),
            },
            Duration::from_secs(5),
        )
        .await
        .map_err(|e| e.to_string())?;
    decode::<FileListResponse>(Some(&frame)).map_err(|e| e.to_string())
}

async fn file_versions_on(
    cm: &ConnManager,
    channel_id: i64,
    folder: &str,
    name: &str,
) -> Result<FileVersionsResponse, String> {
    let frame = cm
        .request(
            MSG_FILE_VERSIONS,
            MSG_FILE_VERSIONS_RESPONSE,
            &FileVersions {
                channel_id,
                folder: folder.to_owned(),
                name: name.to_owned(),
            },
            Duration::from_secs(5),
        )
        .await
        .map_err(|e| e.to_string())?;
    decode::<FileVersionsResponse>(Some(&frame)).map_err(|e| e.to_string())
}

async fn file_link_on(
    cm: &ConnManager,
    channel_id: i64,
    folder: &str,
    name: &str,
) -> Result<FileLinkResponse, String> {
    let frame = cm
        .request(
            MSG_FILE_LINK,
            MSG_FILE_LINK_RESPONSE,
            &FileLink {
                channel_id,
                folder: folder.to_owned(),
                name: name.to_owned(),
            },
            Duration::from_secs(5),
        )
        .await
        .map_err(|e| e.to_string())?;
    decode::<FileLinkResponse>(Some(&frame)).map_err(|e| e.to_string())
}

impl App {
    /// Lists channel files in `folder` on the active tab (`FileList`).
    pub async fn file_list(
        &self,
        channel_id: i64,
        folder: &str,
    ) -> Result<FileListResponse, String> {
        let cm = self.require_cm()?;
        file_list_on(&cm, channel_id, folder).await
    }

    /// Lists channel files in `folder` on `tab_id` (`FileListForTab`).
    pub async fn file_list_for_tab(
        &self,
        tab_id: &str,
        channel_id: i64,
        folder: &str,
    ) -> Result<FileListResponse, String> {
        let cm = self.require_tab_cm(tab_id)?;
        file_list_on(&cm, channel_id, folder).await
    }

    /// Deletes a channel file on the active tab (`FileDelete`).
    pub async fn file_delete(
        &self,
        channel_id: i64,
        folder: &str,
        name: &str,
    ) -> Result<(), String> {
        let cm = self.require_cm()?;
        mutate_file_on(
            &cm,
            FileMutationSaved {
                operation: MSG_FILE_DELETE,
                channel_id,
                folder: folder.to_owned(),
                name: name.to_owned(),
                ..Default::default()
            },
        )
        .await
    }

    /// Deletes a channel file on `tab_id` (`FileDeleteForTab`).
    pub async fn file_delete_for_tab(
        &self,
        tab_id: &str,
        channel_id: i64,
        folder: &str,
        name: &str,
    ) -> Result<(), String> {
        let cm = self.require_tab_cm(tab_id)?;
        mutate_file_on(
            &cm,
            FileMutationSaved {
                operation: MSG_FILE_DELETE,
                channel_id,
                folder: folder.to_owned(),
                name: name.to_owned(),
                ..Default::default()
            },
        )
        .await
    }

    /// Renames or moves a channel file on the active tab (`FileRename`).
    pub async fn file_rename(
        &self,
        channel_id: i64,
        folder: &str,
        name: &str,
        new_folder: &str,
        new_name: &str,
        new_channel_id: i64,
    ) -> Result<(), String> {
        let cm = self.require_cm()?;
        mutate_file_on(
            &cm,
            FileMutationSaved {
                operation: MSG_FILE_RENAME,
                channel_id,
                folder: folder.to_owned(),
                name: name.to_owned(),
                new_folder: new_folder.to_owned(),
                new_name: new_name.to_owned(),
                new_channel_id,
                ..Default::default()
            },
        )
        .await
    }

    /// Renames or moves a channel file on `tab_id` (`FileRenameForTab`).
    #[allow(clippy::too_many_arguments)]
    pub async fn file_rename_for_tab(
        &self,
        tab_id: &str,
        channel_id: i64,
        folder: &str,
        name: &str,
        new_folder: &str,
        new_name: &str,
        new_channel_id: i64,
    ) -> Result<(), String> {
        let cm = self.require_tab_cm(tab_id)?;
        mutate_file_on(
            &cm,
            FileMutationSaved {
                operation: MSG_FILE_RENAME,
                channel_id,
                folder: folder.to_owned(),
                name: name.to_owned(),
                new_folder: new_folder.to_owned(),
                new_name: new_name.to_owned(),
                new_channel_id,
                ..Default::default()
            },
        )
        .await
    }

    /// Lists rotated versions of a file on the active tab (`FileVersions`).
    pub async fn file_versions(
        &self,
        channel_id: i64,
        folder: &str,
        name: &str,
    ) -> Result<FileVersionsResponse, String> {
        let cm = self.require_cm()?;
        file_versions_on(&cm, channel_id, folder, name).await
    }

    /// Lists rotated versions of a file on `tab_id` (`FileVersionsForTab`).
    pub async fn file_versions_for_tab(
        &self,
        tab_id: &str,
        channel_id: i64,
        folder: &str,
        name: &str,
    ) -> Result<FileVersionsResponse, String> {
        let cm = self.require_tab_cm(tab_id)?;
        file_versions_on(&cm, channel_id, folder, name).await
    }

    /// Creates an expiring download link on the active tab (`FileLink`).
    pub async fn file_link(
        &self,
        channel_id: i64,
        folder: &str,
        name: &str,
    ) -> Result<FileLinkResponse, String> {
        let cm = self.require_cm()?;
        file_link_on(&cm, channel_id, folder, name).await
    }

    /// Creates an expiring download link on `tab_id` (`FileLinkForTab`).
    pub async fn file_link_for_tab(
        &self,
        tab_id: &str,
        channel_id: i64,
        folder: &str,
        name: &str,
    ) -> Result<FileLinkResponse, String> {
        let cm = self.require_tab_cm(tab_id)?;
        file_link_on(&cm, channel_id, folder, name).await
    }

    /// Cancels an active transfer by ID on the active tab (`CancelTransfer`).
    pub fn cancel_transfer(&self, id: &str) {
        if let Ok(cm) = self.require_cm() {
            cm.cancel_transfers(id);
        }
    }

    /// Cancels an active transfer by ID on `tab_id` (`CancelTransferForTab`).
    pub fn cancel_transfer_for_tab(&self, tab_id: &str, id: &str) -> Result<(), String> {
        let cm = self.require_tab_cm(tab_id)?;
        cm.cancel_transfers(id);
        Ok(())
    }

    /// Uploads a plaintext file on the active tab (`UploadFile`).
    pub async fn upload_file(
        &self,
        channel_id: i64,
        name: &str,
        data_base64: &str,
    ) -> Result<(), String> {
        let cm = self.require_cm()?;
        let data = BASE64_STD
            .decode(data_base64.as_bytes())
            .map_err(|_| "invalid file data".to_owned())?;
        ft_put_bytes_in_folder(
            &cm,
            self.ft_dialer(),
            channel_id,
            "",
            name,
            data,
            self.upload_retry_delay_fn(),
        )
        .await
    }

    /// Downloads a channel file in memory, base64-encoded (`DownloadFile`).
    pub async fn download_file(&self, channel_id: i64, name: &str) -> Result<String, String> {
        let cm = self.require_cm()?;
        let data = ft_get_bytes_in_folder_with_limit(
            &cm,
            self.ft_dialer(),
            channel_id,
            "",
            name,
            MAX_LEGACY_TRANSFER_BYTES,
            &|_| {},
        )
        .await?;
        Ok(BASE64_STD.encode(&data))
    }

    /// Uploads base64 bytes with `"ft_progress"` updates on `tab_id`
    /// (`UploadFileProgressForTab`).
    pub async fn upload_file_progress_for_tab(
        &self,
        tab_id: &str,
        id: &str,
        channel_id: i64,
        folder: &str,
        name: &str,
        data_base64: &str,
    ) -> Result<(), String> {
        let cm = self.require_tab_cm(tab_id)?;
        self.upload_file_progress_on(&cm, id, channel_id, folder, name, data_base64)
            .await
    }

    /// Uploads base64 bytes with `"ft_progress"` updates on the active tab
    /// (`UploadFileProgress`).
    pub async fn upload_file_progress(
        &self,
        id: &str,
        channel_id: i64,
        folder: &str,
        name: &str,
        data_base64: &str,
    ) -> Result<(), String> {
        let cm = self.require_cm()?;
        self.upload_file_progress_on(&cm, id, channel_id, folder, name, data_base64)
            .await
    }

    async fn upload_file_progress_on(
        &self,
        cm: &Arc<ConnManager>,
        id: &str,
        channel_id: i64,
        folder: &str,
        name: &str,
        data_base64: &str,
    ) -> Result<(), String> {
        let data = BASE64_STD
            .decode(data_base64.as_bytes())
            .map_err(|_| "invalid file data".to_owned())?;
        let sum = hex::encode(Sha256::digest(&data));
        let req = UploadRequest {
            channel_id,
            folder: folder.to_owned(),
            name: name.to_owned(),
            size: data.len() as i64,
            sum,
        };
        let mut p = FtProgress {
            id: id.to_owned(),
            direction: "upload".to_owned(),
            name: name.to_owned(),
            total: data.len() as i64,
            status: "active".to_owned(),
            ..Default::default()
        };
        let start = Instant::now();
        let res = upload_with_resume(
            cm,
            self.ft_dialer(),
            id,
            &req,
            &data,
            None,
            |sent| {
                p.transferred = sent;
                let elapsed = start.elapsed().as_secs_f64();
                if elapsed > 0.0 {
                    p.bytes_per_sec = (sent as f64 / elapsed) as i64;
                }
                ft_emit(cm, &p);
            },
            None,
            self.upload_retry_delay_fn(),
        )
        .await;
        match res {
            Ok(()) => {
                p.status = "done".to_owned();
                p.transferred = p.total;
                ft_emit(cm, &p);
                Ok(())
            }
            Err(err) => {
                p.status = if err.is_canceled() {
                    "canceled".to_owned()
                } else {
                    "error".to_owned()
                };
                p.error = err.to_string();
                ft_emit(cm, &p);
                Err(p.error)
            }
        }
    }

    /// Streams a native-picker-granted local file to `(channel_id, folder)`
    /// (`UploadPathProgressForTab`).
    pub async fn upload_path_progress_for_tab(
        &self,
        tab_id: &str,
        id: &str,
        channel_id: i64,
        folder: &str,
        path: &Path,
    ) -> Result<(), String> {
        let cm = self.require_tab_cm(tab_id)?;
        let (file, canonical) = self.file_grants.open_upload_selection(path)?;
        self.upload_opened_file_on(&cm, id, channel_id, folder, file, &canonical)
            .await
    }

    /// Streams a native-picker-granted local file on the active tab
    /// (`UploadPathProgress`).
    pub async fn upload_path_progress(
        &self,
        id: &str,
        channel_id: i64,
        folder: &str,
        path: &Path,
    ) -> Result<(), String> {
        let cm = self.require_cm()?;
        let (file, canonical) = self.file_grants.open_upload_selection(path)?;
        self.upload_opened_file_on(&cm, id, channel_id, folder, file, &canonical)
            .await
    }

    async fn upload_opened_file_on(
        &self,
        cm: &Arc<ConnManager>,
        id: &str,
        channel_id: i64,
        folder: &str,
        file: File,
        canonical: &Path,
    ) -> Result<(), String> {
        let name = canonical
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("file")
            .to_owned();
        let meta = file
            .metadata()
            .map_err(|e| format!("cannot read {name}: {e}"))?;
        if meta.is_dir() {
            return Err(format!("{name} is a folder"));
        }
        let size = i64::try_from(meta.len()).map_err(|_| "file too large".to_owned())?;
        let src = FileUploadSource::new(file);
        let sum = sha256_of_source(&src, size).map_err(|e| format!("cannot read {name}: {e}"))?;
        let req = UploadRequest {
            channel_id,
            folder: folder.to_owned(),
            name: name.clone(),
            size,
            sum,
        };
        let mut p = FtProgress {
            id: id.to_owned(),
            direction: "upload".to_owned(),
            name,
            total: size,
            status: "active".to_owned(),
            ..Default::default()
        };
        let start = Instant::now();
        let res = upload_with_resume(
            cm,
            self.ft_dialer(),
            id,
            &req,
            &src,
            None,
            |sent| {
                p.transferred = sent;
                let elapsed = start.elapsed().as_secs_f64();
                if elapsed > 0.0 {
                    p.bytes_per_sec = (sent as f64 / elapsed) as i64;
                }
                ft_emit(cm, &p);
            },
            None,
            self.upload_retry_delay_fn(),
        )
        .await;
        match res {
            Ok(()) => {
                p.status = "done".to_owned();
                p.transferred = p.total;
                ft_emit(cm, &p);
                Ok(())
            }
            Err(err) => {
                p.status = if err.is_canceled() {
                    "canceled".to_owned()
                } else {
                    "error".to_owned()
                };
                p.error = err.to_string();
                ft_emit(cm, &p);
                Err(p.error)
            }
        }
    }

    /// Returns the automatic download destination path inside the configured
    /// download folder if it is set, exists, and does not already contain
    /// `name` (`DownloadPath`).
    #[must_use]
    pub fn download_path(&self, name: &str) -> Option<PathBuf> {
        let dir = self.get_settings().download_folder;
        if dir.is_empty() || !valid_file_leaf(name) {
            return None;
        }
        let dir_path = Path::new(&dir);
        if !fs::metadata(dir_path).is_ok_and(|m| m.is_dir()) {
            return None;
        }
        let candidate = dir_path.join(name);
        match fs::symlink_metadata(&candidate) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => Some(candidate),
            _ => None,
        }
    }

    /// Downloads a channel file to a granted `dest_path` with resume & progress
    /// on `tab_id` (`DownloadFileProgressForTab`).
    #[allow(clippy::too_many_arguments)]
    pub async fn download_file_progress_for_tab(
        &self,
        tab_id: &str,
        id: &str,
        channel_id: i64,
        folder: &str,
        name: &str,
        dest_path: &Path,
        total: i64,
    ) -> Result<(), String> {
        let cm = self.require_tab_cm(tab_id)?;
        let dl_folder = self.get_settings().download_folder;
        let dest = self
            .file_grants
            .open_download_selection(dest_path, &dl_folder)?;
        self.download_file_progress_on(&cm, id, channel_id, folder, name, total, &dest)
            .await
    }

    /// Downloads a channel file to a granted `dest_path` on the active tab
    /// (`DownloadFileProgress`).
    #[allow(clippy::too_many_arguments)]
    pub async fn download_file_progress(
        &self,
        id: &str,
        channel_id: i64,
        folder: &str,
        name: &str,
        dest_path: &Path,
        total: i64,
    ) -> Result<(), String> {
        let cm = self.require_cm()?;
        let dl_folder = self.get_settings().download_folder;
        let dest = self
            .file_grants
            .open_download_selection(dest_path, &dl_folder)?;
        self.download_file_progress_on(&cm, id, channel_id, folder, name, total, &dest)
            .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn download_file_progress_on(
        &self,
        cm: &Arc<ConnManager>,
        id: &str,
        channel_id: i64,
        folder: &str,
        name: &str,
        total: i64,
        dest: &DownloadDestination,
    ) -> Result<(), String> {
        let (init, ep) = init_file_transfer_on(
            cm,
            &FileTransferInit {
                channel_id,
                direction: "download".to_owned(),
                folder: folder.to_owned(),
                name: name.to_owned(),
                size: 0,
                sha256: String::new(),
            },
        )
        .await?;
        let mut p = FtProgress {
            id: id.to_owned(),
            direction: "download".to_owned(),
            name: name.to_owned(),
            total,
            status: "active".to_owned(),
            ..Default::default()
        };
        match ft_download_approved(
            cm,
            self.ft_dialer(),
            id,
            &ep,
            &init.token,
            &init.transfer_id,
            dest,
            &mut p,
        )
        .await
        {
            Ok(()) => {
                cm.downloads().remember(id, &dest.full_path());
                p.status = "done".to_owned();
                if p.total <= 0 {
                    p.total = p.transferred;
                }
                ft_emit(cm, &p);
                Ok(())
            }
            Err(err) => {
                p.status = if err.is_canceled() {
                    "canceled".to_owned()
                } else {
                    "error".to_owned()
                };
                p.error = err.to_string();
                ft_emit(cm, &p);
                Err(p.error)
            }
        }
    }

    /// Re-downloads a file and checks whether its SHA-256 equals `expected_sha`
    /// (`VerifyFile`).
    pub async fn verify_file(
        &self,
        id: &str,
        channel_id: i64,
        folder: &str,
        name: &str,
        expected_sha: &str,
    ) -> Result<bool, String> {
        let cm = self.require_cm()?;
        self.verify_file_on(&cm, id, channel_id, folder, name, expected_sha)
            .await
    }

    /// Re-downloads a file on `tab_id` and checks its SHA-256 (`VerifyFileForTab`).
    pub async fn verify_file_for_tab(
        &self,
        tab_id: &str,
        id: &str,
        channel_id: i64,
        folder: &str,
        name: &str,
        expected_sha: &str,
    ) -> Result<bool, String> {
        let cm = self.require_tab_cm(tab_id)?;
        self.verify_file_on(&cm, id, channel_id, folder, name, expected_sha)
            .await
    }

    async fn verify_file_on(
        &self,
        cm: &Arc<ConnManager>,
        id: &str,
        channel_id: i64,
        folder: &str,
        name: &str,
        expected_sha: &str,
    ) -> Result<bool, String> {
        let (init, ep) = init_file_transfer_on(
            cm,
            &FileTransferInit {
                channel_id,
                direction: "download".to_owned(),
                folder: folder.to_owned(),
                name: name.to_owned(),
                size: 0,
                sha256: String::new(),
            },
        )
        .await?;
        let Some((mut cancel_rx, tok)) = cm.track_transfer_at(id, ep.epoch) else {
            return Err(ERR_TRANSFER_CANCELED.to_owned());
        };
        let _untrack = UntrackGuard::new(cm, tok);
        let mut stream = ft_dial_cancellable(self.ft_dialer(), &ep, &mut cancel_rx, None)
            .await
            .map_err(|e| e.to_string())?;
        let init_payload = serde_json::json!({
            "token": init.token,
            "transfer_id": init.transfer_id,
        });
        let mut sink = io::sink();
        let mut hasher = Sha256::new();
        ft_download_stream(
            stream.as_mut(),
            &init_payload,
            &mut sink,
            0,
            0,
            &mut hasher,
            &mut cancel_rx,
            |_| Ok(()),
        )
        .await
        .map_err(|e| e.to_string())?;
        Ok(hex::encode(hasher.finalize()) == expected_sha)
    }
}
