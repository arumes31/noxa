use std::fmt;

/// Errors returned by `noxa-auth` operations, matching Go's `internal/auth`
/// sentinel texts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// Malformed encoded Argon2id hash (mirrors `ErrMalformedHash`).
    MalformedHash(Option<String>),
    /// Password exceeds [`crate::MAX_PASSWORD_BYTES`] (`ErrPasswordTooLong`).
    PasswordTooLong,
    /// Registration password is below 12 bytes (`ErrPasswordTooShort`).
    PasswordTooShort,
    /// Password is empty.
    PasswordEmpty,
    /// Password did not match the stored Argon2id hash.
    PasswordMismatch,
    /// Unsafe login challenge rejected by client (`ErrUnsafeChallenge`).
    UnsafeChallenge,
    /// Missing or invalid TLS/origin server binding (`ErrNoServerBinding`).
    NoServerBinding,
    /// Account with the same unique ID or nickname already exists (`ErrUserExists`).
    UserExists,
    /// No user row exists for the requested identifier (`ErrUserNotFound`).
    UserNotFound,
    /// Public key belongs to another account or device (`ErrPublicKeyInUse`).
    PublicKeyInUse,
    /// Integration authentication or validation denied (`ErrIntegrationDenied`).
    IntegrationDenied,
    /// Unknown or duplicate integration scope (`ErrIntegrationScopeInvalid`).
    IntegrationScopeInvalid,
    /// Target is not an integration-enabled account (`ErrIntegrationNotFound`).
    IntegrationNotFound,
    /// Generic error message preserving Go's error wording.
    Message(String),
}

impl Error {
    pub(crate) fn malformed(detail: impl Into<String>) -> Self {
        Self::MalformedHash(Some(detail.into()))
    }

    pub(crate) fn message(msg: impl Into<String>) -> Self {
        Self::Message(msg.into())
    }

    /// Reports whether this error is a malformed Argon2id hash error.
    #[must_use]
    pub const fn is_malformed_hash(&self) -> bool {
        matches!(self, Self::MalformedHash(_))
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MalformedHash(None) => f.write_str("malformed argon2id hash"),
            Self::MalformedHash(Some(detail)) => write!(f, "malformed argon2id hash: {detail}"),
            Self::PasswordTooLong => f.write_str("password exceeds maximum length"),
            Self::PasswordTooShort => f.write_str("password must be at least 12 bytes"),
            Self::PasswordEmpty => f.write_str("password must not be empty"),
            Self::PasswordMismatch => f.write_str("password does not match hash"),
            Self::UnsafeChallenge => {
                f.write_str("the server sent an invalid login challenge; refusing to sign it")
            }
            Self::NoServerBinding => {
                f.write_str("signing in with an identity key needs a TLS connection to the server")
            }
            Self::UserExists => f.write_str("user already exists"),
            Self::UserNotFound => f.write_str("user not found"),
            Self::PublicKeyInUse => f.write_str("public key belongs to another account"),
            Self::IntegrationDenied => f.write_str("integration authentication denied"),
            Self::IntegrationScopeInvalid => f.write_str("invalid integration scope"),
            Self::IntegrationNotFound => f.write_str("integration account not found"),
            Self::Message(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for Error {}
