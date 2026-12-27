//! Sentinel errors and structured error type matching `internal/filetransfer`.

use std::fmt;
use std::io;

/// Exact Go sentinel error strings.
pub const ERR_ACCESS_REVOKED_MSG: &str = "file transfer access revoked";
pub const ERR_TOO_MANY_PENDING_TRANSFERS_MSG: &str = "filetransfer: too many pending transfers";
pub const ERR_TOO_MANY_ACTIVE_TRANSFERS_MSG: &str = "filetransfer: too many active transfers";
pub const ERR_QUOTA_EXCEEDED_MSG: &str = "filetransfer: channel quota exceeded";
pub const ERR_UPLOADER_QUOTA_EXCEEDED_MSG: &str = "filetransfer: upload quota exceeded";
pub const ERR_TOO_LARGE_MSG: &str = "filetransfer: file too large";
pub const ERR_INVALID_NAME_MSG: &str = "filetransfer: invalid file name";
pub const ERR_CHANNEL_DELETED_MSG: &str = "filetransfer: channel deleted";
pub const ERR_ENCRYPTED_ATTACHMENT_MSG: &str = "encrypted chat attachment — open it in the client";
pub const ERR_TOO_MANY_LINKS_MSG: &str = "too many active download links";
pub const ERR_UPLOAD_IN_PROGRESS_MSG: &str = "this upload is already in progress";
pub const ERR_NAME_ALIASES_EXISTING_FILE_MSG: &str = "name conflicts with an existing file";
pub const ERR_CONNECTION_REJECTED_MSG: &str = "file transfer connection rejected";

/// Error returned by file-transfer operations.
#[derive(Debug)]
pub enum Error {
    AccessRevoked,
    TooManyPendingTransfers,
    TooManyActiveTransfers,
    QuotaExceeded(Option<String>),
    UploaderQuotaExceeded(Option<String>),
    TooLarge(Option<String>),
    InvalidName(Option<String>),
    ChannelDeleted(Option<String>),
    EncryptedAttachment,
    TooManyLinks,
    UploadInProgress,
    NameAliasesExistingFile,
    ConnectionRejected,
    FileNotFound,
    FileExists(String),
    Store(noxa_store::Error),
    Io(io::Error),
    /// Network/interruption error (retains resumable partial on upload failure).
    Interrupted(String),
    Other(String),
}

impl Error {
    #[must_use]
    pub fn invalid_name(detail: impl Into<String>) -> Self {
        Self::InvalidName(Some(detail.into()))
    }

    #[must_use]
    pub fn too_large(detail: impl Into<String>) -> Self {
        Self::TooLarge(Some(detail.into()))
    }

    #[must_use]
    pub fn quota_exceeded(limit_mb: i64) -> Self {
        Self::QuotaExceeded(Some(format!("{limit_mb} MiB")))
    }

    #[must_use]
    pub fn uploader_quota_exceeded(limit_mb: i64) -> Self {
        Self::UploaderQuotaExceeded(Some(format!("{limit_mb} MiB")))
    }

    #[must_use]
    pub fn channel_deleted(detail: impl Into<String>) -> Self {
        Self::ChannelDeleted(Some(detail.into()))
    }

    #[must_use]
    pub fn other(msg: impl Into<String>) -> Self {
        Self::Other(msg.into())
    }

    #[must_use]
    pub fn is_access_revoked(&self) -> bool {
        matches!(self, Self::AccessRevoked)
    }

    #[must_use]
    pub fn is_channel_deleted(&self) -> bool {
        matches!(self, Self::ChannelDeleted(_))
    }

    #[must_use]
    pub fn is_invalid_name(&self) -> bool {
        matches!(self, Self::InvalidName(_))
    }

    #[must_use]
    pub fn is_quota_exceeded(&self) -> bool {
        matches!(self, Self::QuotaExceeded(_))
    }

    #[must_use]
    pub fn is_uploader_quota_exceeded(&self) -> bool {
        matches!(self, Self::UploaderQuotaExceeded(_))
    }

    #[must_use]
    pub fn is_too_large(&self) -> bool {
        matches!(self, Self::TooLarge(_))
    }

    #[must_use]
    pub fn is_encrypted_attachment(&self) -> bool {
        matches!(self, Self::EncryptedAttachment)
    }

    #[must_use]
    pub fn is_too_many_links(&self) -> bool {
        matches!(self, Self::TooManyLinks)
    }

    #[must_use]
    pub fn is_too_many_active_transfers(&self) -> bool {
        matches!(self, Self::TooManyActiveTransfers)
    }

    #[must_use]
    pub fn is_too_many_pending_transfers(&self) -> bool {
        matches!(self, Self::TooManyPendingTransfers)
    }

    #[must_use]
    pub fn is_name_aliases_existing_file(&self) -> bool {
        matches!(self, Self::NameAliasesExistingFile)
    }

    #[must_use]
    pub fn is_file_not_found(&self) -> bool {
        matches!(
            self,
            Self::FileNotFound | Self::Store(noxa_store::Error::FileNotFound)
        )
    }

    #[must_use]
    pub fn is_file_exists(&self) -> bool {
        matches!(
            self,
            Self::FileExists(_) | Self::Store(noxa_store::Error::FileExists(_))
        )
    }

    #[must_use]
    pub fn is_interrupted(&self) -> bool {
        match self {
            Self::AccessRevoked | Self::ChannelDeleted(_) => false,
            Self::Interrupted(_) => true,
            Self::Io(e) => matches!(
                e.kind(),
                io::ErrorKind::UnexpectedEof
                    | io::ErrorKind::ConnectionReset
                    | io::ErrorKind::ConnectionAborted
                    | io::ErrorKind::BrokenPipe
                    | io::ErrorKind::TimedOut
                    | io::ErrorKind::NotConnected
            ),
            _ => false,
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AccessRevoked => f.write_str(ERR_ACCESS_REVOKED_MSG),
            Self::TooManyPendingTransfers => f.write_str(ERR_TOO_MANY_PENDING_TRANSFERS_MSG),
            Self::TooManyActiveTransfers => f.write_str(ERR_TOO_MANY_ACTIVE_TRANSFERS_MSG),
            Self::QuotaExceeded(None) => f.write_str(ERR_QUOTA_EXCEEDED_MSG),
            Self::QuotaExceeded(Some(d)) => write!(f, "{ERR_QUOTA_EXCEEDED_MSG}: {d}"),
            Self::UploaderQuotaExceeded(None) => f.write_str(ERR_UPLOADER_QUOTA_EXCEEDED_MSG),
            Self::UploaderQuotaExceeded(Some(d)) => {
                write!(f, "{ERR_UPLOADER_QUOTA_EXCEEDED_MSG}: {d}")
            }
            Self::TooLarge(None) => f.write_str(ERR_TOO_LARGE_MSG),
            Self::TooLarge(Some(d)) => write!(f, "{ERR_TOO_LARGE_MSG}: {d}"),
            Self::InvalidName(None) => f.write_str(ERR_INVALID_NAME_MSG),
            Self::InvalidName(Some(d)) => write!(f, "{ERR_INVALID_NAME_MSG}: {d}"),
            Self::ChannelDeleted(None) => f.write_str(ERR_CHANNEL_DELETED_MSG),
            Self::ChannelDeleted(Some(d)) => write!(f, "{ERR_CHANNEL_DELETED_MSG}: {d}"),
            Self::EncryptedAttachment => f.write_str(ERR_ENCRYPTED_ATTACHMENT_MSG),
            Self::TooManyLinks => f.write_str(ERR_TOO_MANY_LINKS_MSG),
            Self::UploadInProgress => f.write_str(ERR_UPLOAD_IN_PROGRESS_MSG),
            Self::NameAliasesExistingFile => f.write_str(ERR_NAME_ALIASES_EXISTING_FILE_MSG),
            Self::ConnectionRejected => f.write_str(ERR_CONNECTION_REJECTED_MSG),
            Self::FileNotFound => f.write_str("file not found"),
            Self::FileExists(name) => write!(f, "{name} already exists in the target folder"),
            Self::Store(err) => err.fmt(f),
            Self::Io(err) => err.fmt(f),
            Self::Interrupted(msg) | Self::Other(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Store(err) => Some(err),
            Self::Io(err) => Some(err),
            _ => None,
        }
    }
}

impl From<noxa_store::Error> for Error {
    fn from(err: noxa_store::Error) -> Self {
        match err {
            noxa_store::Error::FileNotFound => Self::FileNotFound,
            noxa_store::Error::FileExists(name) => Self::FileExists(name),
            other => Self::Store(other),
        }
    }
}

impl From<io::Error> for Error {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}
