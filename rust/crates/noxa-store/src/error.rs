//! Store error types and sentinel texts matching `internal/store`.

use std::fmt;
use std::io;

use noxa_authorization::Error as AuthError;

/// Exact text of Go's `store.ErrFreshDatabaseRequired`.
pub const ERR_FRESH_DATABASE_REQUIRED: &str = "roles-v1 requires a fresh PostgreSQL database";

/// Exact text of Go's `store.ErrRoleProcessBusy`.
pub const ERR_ROLE_PROCESS_BUSY: &str =
    "roles-v1 database is already in use by a server or operator command";

/// Exact text of Go's `store.errRoleProcessLeaseLost`.
pub const ERR_ROLE_PROCESS_LEASE_LOST: &str = "roles-v1 database process lease was lost";

/// Exact text of Go's `store.ErrNoPII`.
pub const ERR_NO_PII: &str = "no PII record";

/// Exact text of Go's `store.ErrSpoolFull`.
pub const ERR_SPOOL_FULL: &str = "recipient mailbox is full";

/// Exact text of Go's `store.ErrRoleSetupOwnerNotFound`.
pub const ERR_ROLE_SETUP_OWNER_NOT_FOUND: &str = "selected owner unique ID does not exist";

/// Exact text of Go's `store.ErrRoleSetupSchemaUnavailable`.
pub const ERR_ROLE_SETUP_SCHEMA_UNAVAILABLE: &str =
    "role setup inspection requires an existing compatible schema";

/// Exact text of Go's `store.ErrRoleSetupAlreadyActive`.
pub const ERR_ROLE_SETUP_ALREADY_ACTIVE: &str = "role authorization is already active";

/// Exact text of Go's `store.ErrRoleSetupNotReady`.
pub const ERR_ROLE_SETUP_NOT_READY: &str = "role authorization is not ready for activation";

/// Exact text of Go's `store.errStoredRolePolicyInvalid`.
pub const ERR_STORED_ROLE_POLICY_INVALID: &str = "stored role policy is invalid";

/// Exact text of Go's `store.ErrChannelInviteUnavailable`.
pub const ERR_CHANNEL_INVITE_UNAVAILABLE: &str = "channel invitation unavailable";

/// Exact text of Go's `store.ErrComplaintLimit`.
pub const ERR_COMPLAINT_LIMIT: &str = "complaint limit reached";

/// Exact text of Go's `store.ErrFileNotFound`.
pub const ERR_FILE_NOT_FOUND: &str = "file not found";

/// Exact text of Go's `store.ErrFileExists`.
pub const ERR_FILE_EXISTS: &str = "file already exists";

/// Error returned by `noxa-store` operations.
#[derive(Debug)]
pub enum Error {
    FreshDatabaseRequired,
    RoleProcessBusy,
    RoleProcessLeaseLost,
    NoPii,
    SpoolFull,
    RoleSetupOwnerNotFound,
    RoleSetupSchemaUnavailable,
    RoleSetupAlreadyActive,
    RoleSetupNotReady,
    StoredRolePolicyInvalid(AuthError),
    ChannelInviteUnavailable,
    ComplaintLimit,
    FileNotFound,
    FileExists(String),
    Authorization(AuthError),
    DeadlineExceeded(String),
    InvalidConfig(String),
    Tls(String),
    Message(String),
    Database {
        context: String,
        source: tokio_postgres::Error,
    },
    Pool {
        context: String,
        source: deadpool_postgres::PoolError,
    },
    Io {
        context: String,
        source: io::Error,
    },
    Joined(Vec<Error>),
}

impl From<AuthError> for Error {
    fn from(err: AuthError) -> Self {
        Self::Authorization(err)
    }
}

impl Error {
    pub(crate) fn message(msg: impl Into<String>) -> Self {
        Self::Message(msg.into())
    }

    pub(crate) fn database(context: impl Into<String>, source: tokio_postgres::Error) -> Self {
        Self::Database {
            context: context.into(),
            source,
        }
    }

    pub(crate) fn pool(context: impl Into<String>, source: deadpool_postgres::PoolError) -> Self {
        Self::Pool {
            context: context.into(),
            source,
        }
    }

    pub(crate) fn io(context: impl Into<String>, source: io::Error) -> Self {
        Self::Io {
            context: context.into(),
            source,
        }
    }

    pub(crate) fn join(first: Option<Error>, second: Option<Error>) -> Option<Error> {
        match (first, second) {
            (None, None) => None,
            (Some(a), None) | (None, Some(a)) => Some(a),
            (Some(Error::Joined(mut xs)), Some(Error::Joined(ys))) => {
                xs.extend(ys);
                Some(Error::Joined(xs))
            }
            (Some(Error::Joined(mut xs)), Some(b)) => {
                xs.push(b);
                Some(Error::Joined(xs))
            }
            (Some(a), Some(Error::Joined(mut ys))) => {
                ys.insert(0, a);
                Some(Error::Joined(ys))
            }
            (Some(a), Some(b)) => Some(Error::Joined(vec![a, b])),
        }
    }

    #[must_use]
    pub fn is_fresh_database_required(&self) -> bool {
        match self {
            Self::FreshDatabaseRequired => true,
            Self::Joined(errs) => errs.iter().any(Self::is_fresh_database_required),
            _ => false,
        }
    }

    #[must_use]
    pub fn is_role_process_busy(&self) -> bool {
        match self {
            Self::RoleProcessBusy => true,
            Self::Joined(errs) => errs.iter().any(Self::is_role_process_busy),
            _ => false,
        }
    }

    #[must_use]
    pub fn is_role_process_lease_lost(&self) -> bool {
        match self {
            Self::RoleProcessLeaseLost => true,
            Self::Joined(errs) => errs.iter().any(Self::is_role_process_lease_lost),
            _ => false,
        }
    }

    #[must_use]
    pub fn is_no_pii(&self) -> bool {
        match self {
            Self::NoPii => true,
            Self::Joined(errs) => errs.iter().any(Self::is_no_pii),
            _ => false,
        }
    }

    #[must_use]
    pub fn is_spool_full(&self) -> bool {
        match self {
            Self::SpoolFull => true,
            Self::Joined(errs) => errs.iter().any(Self::is_spool_full),
            _ => false,
        }
    }

    #[must_use]
    pub fn is_role_setup_owner_not_found(&self) -> bool {
        match self {
            Self::RoleSetupOwnerNotFound => true,
            Self::Joined(errs) => errs.iter().any(Self::is_role_setup_owner_not_found),
            _ => false,
        }
    }

    #[must_use]
    pub fn is_role_setup_schema_unavailable(&self) -> bool {
        match self {
            Self::RoleSetupSchemaUnavailable => true,
            Self::Joined(errs) => errs.iter().any(Self::is_role_setup_schema_unavailable),
            _ => false,
        }
    }

    #[must_use]
    pub fn is_role_setup_already_active(&self) -> bool {
        match self {
            Self::RoleSetupAlreadyActive => true,
            Self::Joined(errs) => errs.iter().any(Self::is_role_setup_already_active),
            _ => false,
        }
    }

    #[must_use]
    pub fn is_role_setup_not_ready(&self) -> bool {
        match self {
            Self::RoleSetupNotReady => true,
            Self::Joined(errs) => errs.iter().any(Self::is_role_setup_not_ready),
            _ => false,
        }
    }

    #[must_use]
    pub fn is_stored_role_policy_invalid(&self) -> bool {
        match self {
            Self::StoredRolePolicyInvalid(_) => true,
            Self::Joined(errs) => errs.iter().any(Self::is_stored_role_policy_invalid),
            _ => false,
        }
    }

    #[must_use]
    pub fn is_channel_invite_unavailable(&self) -> bool {
        match self {
            Self::ChannelInviteUnavailable => true,
            Self::Joined(errs) => errs.iter().any(Self::is_channel_invite_unavailable),
            _ => false,
        }
    }

    #[must_use]
    pub fn is_complaint_limit(&self) -> bool {
        match self {
            Self::ComplaintLimit => true,
            Self::Joined(errs) => errs.iter().any(Self::is_complaint_limit),
            _ => false,
        }
    }

    #[must_use]
    pub fn is_file_not_found(&self) -> bool {
        match self {
            Self::FileNotFound => true,
            Self::Joined(errs) => errs.iter().any(Self::is_file_not_found),
            _ => false,
        }
    }

    #[must_use]
    pub fn is_file_exists(&self) -> bool {
        match self {
            Self::FileExists(_) => true,
            Self::Joined(errs) => errs.iter().any(Self::is_file_exists),
            _ => false,
        }
    }

    #[must_use]
    pub fn is_deadline_exceeded(&self) -> bool {
        match self {
            Self::DeadlineExceeded(_) => true,
            Self::Pool {
                source: deadpool_postgres::PoolError::Timeout(_),
                ..
            } => true,
            Self::Joined(errs) => errs.iter().any(Self::is_deadline_exceeded),
            _ => false,
        }
    }

    #[must_use]
    pub fn as_authorization(&self) -> Option<&AuthError> {
        match self {
            Self::Authorization(err) | Self::StoredRolePolicyInvalid(err) => Some(err),
            Self::Joined(errs) => errs.iter().find_map(Self::as_authorization),
            _ => None,
        }
    }

    /// Returns the PostgreSQL SQLSTATE code if this error originated from a
    /// PostgreSQL server error response.
    #[must_use]
    pub fn sql_state(&self) -> Option<&str> {
        match self {
            Self::Database { source, .. } => source.as_db_error().map(|db| db.code().code()),
            Self::Joined(errs) => errs.iter().find_map(Self::sql_state),
            _ => None,
        }
    }

    /// Reports whether this error wraps a PostgreSQL unique-constraint
    /// violation (`SQLSTATE 23505`).
    #[must_use]
    pub fn is_unique_violation(&self) -> bool {
        self.sql_state() == Some("23505")
    }

    /// Returns the violated constraint name if this error is a PostgreSQL
    /// unique-constraint violation (`23505`).
    #[must_use]
    pub fn unique_violation_constraint(&self) -> Option<&str> {
        match self {
            Self::Database { source, .. } => source.as_db_error().and_then(|db| {
                if db.code().code() == "23505" {
                    db.constraint()
                } else {
                    None
                }
            }),
            Self::Joined(errs) => errs.iter().find_map(Self::unique_violation_constraint),
            _ => None,
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::FreshDatabaseRequired => f.write_str(ERR_FRESH_DATABASE_REQUIRED),
            Self::RoleProcessBusy => f.write_str(ERR_ROLE_PROCESS_BUSY),
            Self::RoleProcessLeaseLost => f.write_str(ERR_ROLE_PROCESS_LEASE_LOST),
            Self::NoPii => f.write_str(ERR_NO_PII),
            Self::SpoolFull => f.write_str(ERR_SPOOL_FULL),
            Self::RoleSetupOwnerNotFound => f.write_str(ERR_ROLE_SETUP_OWNER_NOT_FOUND),
            Self::RoleSetupSchemaUnavailable => f.write_str(ERR_ROLE_SETUP_SCHEMA_UNAVAILABLE),
            Self::RoleSetupAlreadyActive => f.write_str(ERR_ROLE_SETUP_ALREADY_ACTIVE),
            Self::RoleSetupNotReady => f.write_str(ERR_ROLE_SETUP_NOT_READY),
            Self::StoredRolePolicyInvalid(source) => write!(
                f,
                "reading authorization policy: {ERR_STORED_ROLE_POLICY_INVALID}: {source}"
            ),
            Self::ChannelInviteUnavailable => f.write_str(ERR_CHANNEL_INVITE_UNAVAILABLE),
            Self::ComplaintLimit => f.write_str(ERR_COMPLAINT_LIMIT),
            Self::FileNotFound => f.write_str(ERR_FILE_NOT_FOUND),
            Self::FileExists(name) => {
                if name.is_empty() {
                    f.write_str(ERR_FILE_EXISTS)
                } else {
                    write!(f, "{ERR_FILE_EXISTS}: {name}")
                }
            }
            Self::Authorization(err) => err.fmt(f),
            Self::DeadlineExceeded(msg)
            | Self::InvalidConfig(msg)
            | Self::Tls(msg)
            | Self::Message(msg) => f.write_str(msg),
            Self::Database { context, source } => {
                if context.is_empty() {
                    write!(f, "{source}")
                } else {
                    write!(f, "{context}: {source}")
                }
            }
            Self::Pool { context, source } => {
                if context.is_empty() {
                    write!(f, "{source}")
                } else {
                    write!(f, "{context}: {source}")
                }
            }
            Self::Io { context, source } => {
                if context.is_empty() {
                    write!(f, "{source}")
                } else {
                    write!(f, "{context}: {source}")
                }
            }
            Self::Joined(errs) => {
                for (i, err) in errs.iter().enumerate() {
                    if i > 0 {
                        f.write_str("\n")?;
                    }
                    write!(f, "{err}")?;
                }
                Ok(())
            }
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Authorization(source) | Self::StoredRolePolicyInvalid(source) => Some(source),
            Self::Database { source, .. } => Some(source),
            Self::Pool { source, .. } => Some(source),
            Self::Io { source, .. } => Some(source),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::error::Error as StdError;

    use super::*;

    #[test]
    fn stored_role_policy_invalid_surfaces_auth_error_and_source() {
        let err = Error::StoredRolePolicyInvalid(AuthError::RoleInvalid(None));
        assert!(err.is_stored_role_policy_invalid());
        assert_eq!(err.as_authorization(), Some(&AuthError::RoleInvalid(None)));
        assert!(err.source().is_some());
        assert!(err.to_string().contains(ERR_STORED_ROLE_POLICY_INVALID));
    }

    #[test]
    fn deadline_exceeded_detection_covers_variant_pool_timeout_and_joined() {
        let direct = Error::DeadlineExceeded("pinging database: context deadline exceeded".into());
        assert!(direct.is_deadline_exceeded());
        assert_eq!(
            direct.to_string(),
            "pinging database: context deadline exceeded"
        );

        let pool_timeout = Error::pool(
            "pinging database",
            deadpool_postgres::PoolError::Timeout(deadpool_postgres::TimeoutType::Create),
        );
        assert!(pool_timeout.is_deadline_exceeded());

        let joined = Error::join(Some(Error::message("other")), Some(direct)).unwrap();
        assert!(joined.is_deadline_exceeded());
    }
}
