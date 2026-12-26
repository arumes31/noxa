//! What a check or a change of the policy answers when it does not succeed.

use std::fmt;

use crate::roles::{PolicyError, RolePolicy};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Error {
    /// The actor may not make this change.
    RoleForbidden,
    /// The change was made for another revision than the current one.
    RoleConflict,
    /// The change is not valid, or the policy it leads to is not.
    RoleInvalid(Option<PolicyError>),
    RolesNotConfigured,
    RolesInactive,
    /// The policy a change starts from is not valid.
    InvalidCurrentPolicy(PolicyError),
    /// A policy that is not a valid snapshot.
    Policy(PolicyError),
    /// No decision: the policy is missing, failed or being replaced. It is
    /// never to be read as permission.
    Unavailable(Option<String>),
    /// A policy writer holds the packet gate for a moment.
    Busy,
    /// The database committed `committed`, but live revocation did not
    /// finish, because of `cause`. Protected operations stay closed until a
    /// reload. Without a cause it is the error as such.
    EnforcementPending {
        committed: Box<RolePolicy>,
        cause: Option<Box<Error>>,
    },
    /// A maintenance callback checked a timer again and found no work.
    LifecycleUnchanged,
    /// An administration API that cannot carry a role principal.
    IncompatibleAdministration,
    Canceled,
    DeadlineExceeded,
    /// An error of the storage or of a callback.
    Other(String),
}

impl Error {
    /// Whether there is no decision (Go: `errors.Is(err, ErrAuthorizationUnavailable)`).
    pub fn is_unavailable(&self) -> bool {
        matches!(
            self,
            Self::Unavailable(_) | Self::Busy | Self::EnforcementPending { .. }
        )
    }

    pub(crate) fn invalid(error: PolicyError) -> Self {
        Self::RoleInvalid(Some(error))
    }

    pub(crate) fn unavailable(detail: impl fmt::Display) -> Self {
        Self::Unavailable(Some(detail.to_string()))
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::RoleForbidden => f.write_str("role change forbidden"),
            Self::RoleConflict => f.write_str("authorization revision changed"),
            Self::RoleInvalid(None) => f.write_str("invalid role change"),
            Self::RoleInvalid(Some(error)) => write!(f, "invalid role change: {error}"),
            Self::RolesNotConfigured => f.write_str("role authorization is not configured"),
            Self::RolesInactive => f.write_str("role authorization is not active"),
            Self::InvalidCurrentPolicy(error) => write!(f, "invalid current policy: {error}"),
            Self::Policy(error) => error.fmt(f),
            Self::Unavailable(None) => f.write_str("authorization unavailable"),
            Self::Unavailable(Some(detail)) => write!(f, "authorization unavailable: {detail}"),
            Self::Busy => f.write_str("policy gate busy: authorization unavailable"),
            Self::EnforcementPending { cause, .. } => {
                f.write_str("policy saved; enforcement pending: authorization unavailable")?;
                cause.iter().try_for_each(|cause| write!(f, "\n{cause}"))
            }
            Self::LifecycleUnchanged => f.write_str("channel lifecycle unchanged"),
            Self::IncompatibleAdministration => f.write_str(
                "this administration API does not support roles-v1; use a compatible client",
            ),
            Self::Canceled => f.write_str("context canceled"),
            Self::DeadlineExceeded => f.write_str("context deadline exceeded"),
            Self::Other(text) => f.write_str(text),
        }
    }
}

impl std::error::Error for Error {}

impl From<PolicyError> for Error {
    fn from(error: PolicyError) -> Self {
        Self::Policy(error)
    }
}

/// What lets a caller give up on a call: Go's `context.Context`, reduced to
/// whether it is over.
pub trait Context {
    /// `Canceled` or `DeadlineExceeded` once the call should stop.
    fn check(&self) -> Result<(), Error>;
}

/// A context that is never over.
pub struct Background;

impl Context for Background {
    fn check(&self) -> Result<(), Error> {
        Ok(())
    }
}
