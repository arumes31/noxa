//! Store error types and sentinel texts matching `internal/store`.

use std::fmt;
use std::io;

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

/// Error returned by `noxa-store` operations.
#[derive(Debug)]
pub enum Error {
    FreshDatabaseRequired,
    RoleProcessBusy,
    RoleProcessLeaseLost,
    NoPii,
    SpoolFull,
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
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::FreshDatabaseRequired => f.write_str(ERR_FRESH_DATABASE_REQUIRED),
            Self::RoleProcessBusy => f.write_str(ERR_ROLE_PROCESS_BUSY),
            Self::RoleProcessLeaseLost => f.write_str(ERR_ROLE_PROCESS_LEASE_LOST),
            Self::NoPii => f.write_str(ERR_NO_PII),
            Self::SpoolFull => f.write_str(ERR_SPOOL_FULL),
            Self::InvalidConfig(msg) | Self::Tls(msg) | Self::Message(msg) => f.write_str(msg),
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
            Self::Database { source, .. } => Some(source),
            Self::Pool { source, .. } => Some(source),
            Self::Io { source, .. } => Some(source),
            _ => None,
        }
    }
}
