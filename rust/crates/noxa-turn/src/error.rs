use std::fmt;
use std::io;

/// Errors returned by `noxa-turn` operations.
#[derive(Debug)]
pub enum Error {
    /// Mirrors Go's `ErrDenied` ("relay access unavailable").
    Denied,
    /// Invalid configuration or protocol input.
    Invalid(String),
    /// Underlying I/O error.
    Io(io::Error),
}

impl Error {
    pub(crate) fn invalid(msg: impl Into<String>) -> Self {
        Self::Invalid(msg.into())
    }

    #[must_use]
    pub const fn is_denied(&self) -> bool {
        matches!(self, Self::Denied)
    }
}

impl From<io::Error> for Error {
    fn from(value: io::Error) -> Self {
        Self::Io(value)
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Denied => f.write_str("relay access unavailable"),
            Self::Invalid(msg) => f.write_str(msg),
            Self::Io(err) => write!(f, "{err}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            Self::Denied | Self::Invalid(_) => None,
        }
    }
}
