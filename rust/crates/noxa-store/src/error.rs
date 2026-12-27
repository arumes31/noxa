//! Store error types and sentinel texts matching `internal/store`.

use std::fmt;
use std::io;

use noxa_admission::Error as AdmissionError;
use noxa_authorization::Error as AuthError;
use noxa_netproto::{ConversationError, DiscussionError, PollError};
use noxa_olmdir::Error as OlmDirError;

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

/// Exact text of Go's `store.ErrChatEditConflict`.
pub const ERR_CHAT_EDIT_CONFLICT: &str = "chat message version conflict";

/// Exact text of Go's `store.ErrPinLimit`.
pub const ERR_PIN_LIMIT: &str = "this channel has the maximum number of pinned messages";

/// Exact text of Go's `store.ErrReactionLimit`.
pub const ERR_REACTION_LIMIT: &str = "too many reactions on this message";

/// Exact text of Go's `store.ErrDeviceNotFound`.
pub const ERR_DEVICE_NOT_FOUND: &str = "device not found";

/// Exact text of Go's `store.ErrDeviceLimit`.
pub const ERR_DEVICE_LIMIT: &str = "device limit reached";

/// Exact text of Go's `store.ErrDeviceKeyInUse`.
pub const ERR_DEVICE_KEY_IN_USE: &str = "device key already registered";

/// Exact text of Go's `store.ErrHistoryLimit`.
pub const ERR_HISTORY_LIMIT: &str = "history copy is too large";

/// Exact text of Go's `store.ErrNoPreKeyBundle`.
pub const ERR_NO_PREKEY_BUNDLE: &str = "no prekey bundle available";

/// Exact text of Go's `store.ErrPasskeyNotFound`.
pub const ERR_PASSKEY_NOT_FOUND: &str = "passkey not found";

/// Exact text of Go's `store.ErrPasskeyHandleConflict`.
pub const ERR_PASSKEY_HANDLE_CONFLICT: &str = "passkey user handle changed; retry the registration";

/// Exact text of Go's `store.ErrWebhookDenied`.
pub const ERR_WEBHOOK_DENIED: &str = "webhook unavailable";

/// Exact text of Go's `store.ErrWebhookRate`.
pub const ERR_WEBHOOK_RATE: &str = "webhook rate limit exceeded";

/// Exact text of Go's `store.ErrOlmAuthority`.
pub const ERR_OLM_AUTHORITY: &str = "Olm device authority required";

/// Exact text of Go's `store.ErrOlmConflict`.
pub const ERR_OLM_CONFLICT: &str = "Olm publication conflict";

/// Exact text of Go's `store.ErrOlmAccountChanged`.
pub const ERR_OLM_ACCOUNT_CHANGED: &str = "Olm account-change-required";

/// Exact text of Go's `store.ErrOlmExhausted`.
pub const ERR_OLM_EXHAUSTED: &str = "Olm keys exhausted";

/// Exact text of Go's `store.ErrOlmLimit`.
pub const ERR_OLM_LIMIT: &str = "Olm directory limit reached";

/// Exact text of Go's `store.ErrOlmRetired`.
pub const ERR_OLM_RETIRED: &str = "Olm attempt retired";

/// Exact text of Go's `store.ErrOlmIncomplete`.
pub const ERR_OLM_INCOMPLETE: &str = "Olm attempt incomplete";

/// Exact text of Go's `sql.ErrNoRows`.
pub const ERR_NOT_FOUND: &str = "sql: no rows in result set";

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
    ChatEditConflict,
    PinLimit,
    ReactionLimit,
    DeviceNotFound,
    DeviceLimit,
    DeviceKeyInUse,
    HistoryLimit,
    NoPreKeyBundle,
    PasskeyNotFound,
    PasskeyHandleConflict,
    WebhookDenied,
    WebhookRate,
    OlmAuthority,
    OlmConflict,
    OlmAccountChanged,
    OlmExhausted,
    OlmLimit,
    OlmRetired,
    OlmIncomplete,
    NotFound,
    Authorization(AuthError),
    Conversation(ConversationError),
    Discussion(DiscussionError),
    Poll(PollError),
    OlmDir(OlmDirError),
    Admission(AdmissionError),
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
    Context {
        context: String,
        source: Box<Error>,
    },
    Joined(Vec<Error>),
}

impl From<AuthError> for Error {
    fn from(err: AuthError) -> Self {
        Self::Authorization(err)
    }
}

impl From<ConversationError> for Error {
    fn from(err: ConversationError) -> Self {
        Self::Conversation(err)
    }
}

impl From<DiscussionError> for Error {
    fn from(err: DiscussionError) -> Self {
        Self::Discussion(err)
    }
}

impl From<PollError> for Error {
    fn from(err: PollError) -> Self {
        Self::Poll(err)
    }
}

impl From<OlmDirError> for Error {
    fn from(err: OlmDirError) -> Self {
        Self::OlmDir(err)
    }
}

impl From<AdmissionError> for Error {
    fn from(err: AdmissionError) -> Self {
        Self::Admission(err)
    }
}

macro_rules! sentinel_predicates {
    ($( $fn_name:ident => $pat:pat ),+ $(,)?) => {
        $(
            #[must_use]
            pub fn $fn_name(&self) -> bool {
                match self {
                    $pat => true,
                    Self::Context { source, .. } => source.$fn_name(),
                    Self::Joined(errs) => errs.iter().any(Self::$fn_name),
                    _ => false,
                }
            }
        )+
    };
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

    pub(crate) fn with_context(context: impl Into<String>, source: Error) -> Self {
        Self::Context {
            context: context.into(),
            source: Box::new(source),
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

    sentinel_predicates! {
        is_fresh_database_required => Self::FreshDatabaseRequired,
        is_role_process_busy => Self::RoleProcessBusy,
        is_role_process_lease_lost => Self::RoleProcessLeaseLost,
        is_no_pii => Self::NoPii,
        is_spool_full => Self::SpoolFull,
        is_role_setup_owner_not_found => Self::RoleSetupOwnerNotFound,
        is_role_setup_schema_unavailable => Self::RoleSetupSchemaUnavailable,
        is_role_setup_already_active => Self::RoleSetupAlreadyActive,
        is_role_setup_not_ready => Self::RoleSetupNotReady,
        is_stored_role_policy_invalid => Self::StoredRolePolicyInvalid(_),
        is_channel_invite_unavailable => Self::ChannelInviteUnavailable,
        is_complaint_limit => Self::ComplaintLimit,
        is_file_not_found => Self::FileNotFound,
        is_file_exists => Self::FileExists(_),
        is_chat_edit_conflict => Self::ChatEditConflict,
        is_pin_limit => Self::PinLimit,
        is_reaction_limit => Self::ReactionLimit,
        is_device_not_found => Self::DeviceNotFound,
        is_device_limit => Self::DeviceLimit,
        is_device_key_in_use => Self::DeviceKeyInUse,
        is_history_limit => Self::HistoryLimit,
        is_no_prekey_bundle => Self::NoPreKeyBundle,
        is_passkey_not_found => Self::PasskeyNotFound,
        is_passkey_handle_conflict => Self::PasskeyHandleConflict,
        is_webhook_denied => Self::WebhookDenied,
        is_webhook_rate => Self::WebhookRate,
        is_olm_authority => Self::OlmAuthority,
        is_olm_conflict => Self::OlmConflict,
        is_olm_account_changed => Self::OlmAccountChanged,
        is_olm_exhausted => Self::OlmExhausted,
        is_olm_limit => Self::OlmLimit,
        is_olm_retired => Self::OlmRetired,
        is_olm_incomplete => Self::OlmIncomplete,
        is_not_found => Self::NotFound,
    }

    #[must_use]
    pub fn is_deadline_exceeded(&self) -> bool {
        match self {
            Self::DeadlineExceeded(_) => true,
            Self::Pool {
                source: deadpool_postgres::PoolError::Timeout(_),
                ..
            } => true,
            Self::Context { source, .. } => source.is_deadline_exceeded(),
            Self::Joined(errs) => errs.iter().any(Self::is_deadline_exceeded),
            _ => false,
        }
    }

    #[must_use]
    pub fn as_authorization(&self) -> Option<&AuthError> {
        match self {
            Self::Authorization(err) | Self::StoredRolePolicyInvalid(err) => Some(err),
            Self::Context { source, .. } => source.as_authorization(),
            Self::Joined(errs) => errs.iter().find_map(Self::as_authorization),
            _ => None,
        }
    }

    #[must_use]
    pub fn as_conversation(&self) -> Option<ConversationError> {
        match self {
            Self::Conversation(err) => Some(*err),
            Self::Context { source, .. } => source.as_conversation(),
            Self::Joined(errs) => errs.iter().find_map(Self::as_conversation),
            _ => None,
        }
    }

    #[must_use]
    pub fn as_discussion(&self) -> Option<DiscussionError> {
        match self {
            Self::Discussion(err) => Some(*err),
            Self::Context { source, .. } => source.as_discussion(),
            Self::Joined(errs) => errs.iter().find_map(Self::as_discussion),
            _ => None,
        }
    }

    #[must_use]
    pub fn as_poll(&self) -> Option<PollError> {
        match self {
            Self::Poll(err) => Some(*err),
            Self::Context { source, .. } => source.as_poll(),
            Self::Joined(errs) => errs.iter().find_map(Self::as_poll),
            _ => None,
        }
    }

    #[must_use]
    pub fn as_olmdir(&self) -> Option<OlmDirError> {
        match self {
            Self::OlmDir(err) => Some(*err),
            Self::Context { source, .. } => source.as_olmdir(),
            Self::Joined(errs) => errs.iter().find_map(Self::as_olmdir),
            _ => None,
        }
    }

    #[must_use]
    pub fn as_admission(&self) -> Option<&AdmissionError> {
        match self {
            Self::Admission(err) => Some(err),
            Self::Context { source, .. } => source.as_admission(),
            Self::Joined(errs) => errs.iter().find_map(Self::as_admission),
            _ => None,
        }
    }

    /// Returns the PostgreSQL SQLSTATE code if this error originated from a
    /// PostgreSQL server error response.
    #[must_use]
    pub fn sql_state(&self) -> Option<&str> {
        match self {
            Self::Database { source, .. } => source.as_db_error().map(|db| db.code().code()),
            Self::Context { source, .. } => source.sql_state(),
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
            Self::Context { source, .. } => source.unique_violation_constraint(),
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
            Self::ChatEditConflict => f.write_str(ERR_CHAT_EDIT_CONFLICT),
            Self::PinLimit => f.write_str(ERR_PIN_LIMIT),
            Self::ReactionLimit => f.write_str(ERR_REACTION_LIMIT),
            Self::DeviceNotFound => f.write_str(ERR_DEVICE_NOT_FOUND),
            Self::DeviceLimit => f.write_str(ERR_DEVICE_LIMIT),
            Self::DeviceKeyInUse => f.write_str(ERR_DEVICE_KEY_IN_USE),
            Self::HistoryLimit => f.write_str(ERR_HISTORY_LIMIT),
            Self::NoPreKeyBundle => f.write_str(ERR_NO_PREKEY_BUNDLE),
            Self::PasskeyNotFound => f.write_str(ERR_PASSKEY_NOT_FOUND),
            Self::PasskeyHandleConflict => f.write_str(ERR_PASSKEY_HANDLE_CONFLICT),
            Self::WebhookDenied => f.write_str(ERR_WEBHOOK_DENIED),
            Self::WebhookRate => f.write_str(ERR_WEBHOOK_RATE),
            Self::OlmAuthority => f.write_str(ERR_OLM_AUTHORITY),
            Self::OlmConflict => f.write_str(ERR_OLM_CONFLICT),
            Self::OlmAccountChanged => f.write_str(ERR_OLM_ACCOUNT_CHANGED),
            Self::OlmExhausted => f.write_str(ERR_OLM_EXHAUSTED),
            Self::OlmLimit => f.write_str(ERR_OLM_LIMIT),
            Self::OlmRetired => f.write_str(ERR_OLM_RETIRED),
            Self::OlmIncomplete => f.write_str(ERR_OLM_INCOMPLETE),
            Self::NotFound => f.write_str(ERR_NOT_FOUND),
            Self::Authorization(err) => err.fmt(f),
            Self::Conversation(err) => err.fmt(f),
            Self::Discussion(err) => err.fmt(f),
            Self::Poll(err) => err.fmt(f),
            Self::OlmDir(err) => err.fmt(f),
            Self::Admission(err) => err.fmt(f),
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
            Self::Context { context, source } => {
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
            Self::Conversation(source) => Some(source),
            Self::Discussion(source) => Some(source),
            Self::Poll(source) => Some(source),
            Self::OlmDir(source) => Some(source),
            Self::Admission(source) => Some(source),
            Self::Database { source, .. } => Some(source),
            Self::Pool { source, .. } => Some(source),
            Self::Io { source, .. } => Some(source),
            Self::Context { source, .. } => Some(&**source),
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

    #[test]
    fn context_error_delegates_predicates_sql_state_and_source() {
        let timeout = Error::pool(
            "updating locked devices",
            deadpool_postgres::PoolError::Timeout(deadpool_postgres::TimeoutType::Wait),
        );
        let wrapped = Error::with_context("resetting devices", timeout);
        assert!(wrapped.is_deadline_exceeded());
        assert_eq!(wrapped.sql_state(), None);
        assert!(!wrapped.is_unique_violation());
        assert!(wrapped.to_string().starts_with("resetting devices: "));
        let src = wrapped.source().expect("context source");
        assert!(src.to_string().contains("updating locked devices"));

        let sentinel = Error::with_context("outer", Error::OlmConflict);
        assert!(sentinel.is_olm_conflict());
        assert!(sentinel.source().is_some());
        assert_eq!(sentinel.to_string(), format!("outer: {ERR_OLM_CONFLICT}"));

        let domain = Error::with_context("sending", Error::from(ConversationError::Denied));
        assert_eq!(domain.as_conversation(), Some(ConversationError::Denied));
        assert!(domain.source().is_some());

        let nested = Error::with_context(
            "outer",
            Error::with_context(
                "inner",
                Error::DeadlineExceeded("context deadline exceeded".into()),
            ),
        );
        assert!(nested.is_deadline_exceeded());
        assert_eq!(
            nested.to_string(),
            "outer: inner: context deadline exceeded"
        );
    }
}
