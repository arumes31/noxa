use std::fmt;

use noxa_authorization::Error as AuthError;
use noxa_state::Error as StateError;
use noxa_store::Error as StoreError;

/// Errors returned by `noxa-channels` operations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// Referenced channel does not exist (`ErrChannelNotFound`).
    ChannelNotFound,
    /// Invalid channel specification (`ErrInvalidSpec`).
    InvalidSpec(Option<String>),
    /// Invalid channel type integer value.
    InvalidChannelType(i64),
    /// Error propagated from `noxa-state`.
    State(StateError),
    /// Error propagated from `noxa-authorization`.
    Authorization(AuthError),
    /// Error propagated from `noxa-store` or SQL queries.
    Store(String),
    /// Error returned by a caller-supplied callback (e.g. `before_remove`).
    Callback(String),
}

impl Error {
    pub(crate) fn invalid_spec(detail: impl Into<String>) -> Self {
        Self::InvalidSpec(Some(detail.into()))
    }

    pub(crate) fn store(msg: impl Into<String>) -> Self {
        Self::Store(msg.into())
    }
}

impl From<StateError> for Error {
    fn from(value: StateError) -> Self {
        Self::State(value)
    }
}

impl From<AuthError> for Error {
    fn from(value: AuthError) -> Self {
        Self::Authorization(value)
    }
}

impl From<StoreError> for Error {
    fn from(value: StoreError) -> Self {
        if let Some(auth_err) = value.as_authorization() {
            return Self::Authorization(auth_err.clone());
        }
        Self::Store(value.to_string())
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ChannelNotFound => f.write_str("channel not found"),
            Self::InvalidSpec(None) => f.write_str("invalid channel spec"),
            Self::InvalidSpec(Some(detail)) => write!(f, "invalid channel spec: {detail}"),
            Self::InvalidChannelType(v) => write!(f, "invalid channel type {v}"),
            Self::State(e) => write!(f, "{e}"),
            Self::Authorization(e) => write!(f, "{e}"),
            Self::Store(msg) | Self::Callback(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for Error {}
