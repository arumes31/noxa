//! Error types for the portable client auto-updater engine.

use std::fmt;
use std::io;

/// Sentinel error message returned when a failed replacement was cleanly rolled back.
pub const UPDATE_RESTORED_MESSAGE: &str =
    "the previous version was restored; check for updates to try again";

/// Errors produced by the client updater engine and its subsystems.
#[derive(Debug)]
pub enum Error {
    /// Update operation was cancelled during a cancellable stage.
    Cancelled,
    /// A failed replacement was automatically rolled back to the previous executable.
    Restored { cause: String },
    /// An update operation is already running or waiting to restart.
    OperationBusy(String),
    /// Release metadata, manifest, signature, or checksum verification failed.
    Manifest(noxa_update::manifest::Error),
    /// Binary delta patch creation or application failed.
    Patch(noxa_updatepatch::Error),
    /// Downloaded or installed executable failed platform validation.
    InvalidExecutable(String),
    /// Download or URL policy violation.
    UrlPolicy(String),
    /// HTTP/TLS transport or download error.
    Http(String),
    /// Filesystem or OS process error.
    Io(io::Error),
    /// Commit error with optional rollback failure detail.
    Commit {
        message: String,
        rollback_error: Option<String>,
        previous_path: Option<String>,
    },
    /// Generic updater failure with a Go-compatible diagnostic message.
    Message(String),
}

impl Error {
    /// Constructs a plain message error.
    pub fn msg(message: impl Into<String>) -> Self {
        Self::Message(message.into())
    }

    /// Returns `true` if this error represents an automatic rollback restoration.
    #[must_use]
    pub fn is_restored(&self) -> bool {
        matches!(self, Self::Restored { .. })
    }

    /// Returns `true` if this error represents user/context cancellation.
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        matches!(self, Self::Cancelled)
    }

    /// Returns the rollback failure message if a staged binary commit failed to roll back.
    #[must_use]
    pub fn rollback_error(&self) -> Option<&str> {
        match self {
            Self::Commit { rollback_error, .. } => rollback_error.as_deref(),
            _ => None,
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Cancelled => f.write_str("update cancelled"),
            Self::Restored { cause } => write!(f, "{cause}; {UPDATE_RESTORED_MESSAGE}"),
            Self::OperationBusy(msg)
            | Self::InvalidExecutable(msg)
            | Self::UrlPolicy(msg)
            | Self::Http(msg)
            | Self::Message(msg) => f.write_str(msg),
            Self::Manifest(err) => err.fmt(f),
            Self::Patch(err) => err.fmt(f),
            Self::Io(err) => err.fmt(f),
            Self::Commit {
                message,
                rollback_error: Some(rb),
                previous_path: Some(prev),
            } => write!(
                f,
                "install failed: {message}; restore failed: {rb}; previous executable retained at {prev}"
            ),
            Self::Commit {
                message,
                rollback_error: Some(rb),
                previous_path: None,
            } => write!(f, "install failed: {message}; restore failed: {rb}"),
            Self::Commit { message, .. } => f.write_str(message),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Manifest(err) => Some(err),
            Self::Patch(err) => Some(err),
            Self::Io(err) => Some(err),
            _ => None,
        }
    }
}

impl From<io::Error> for Error {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

impl From<noxa_update::manifest::Error> for Error {
    fn from(err: noxa_update::manifest::Error) -> Self {
        Self::Manifest(err)
    }
}

impl From<noxa_updatepatch::Error> for Error {
    fn from(err: noxa_updatepatch::Error) -> Self {
        Self::Patch(err)
    }
}
