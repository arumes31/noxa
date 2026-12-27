//! Transfer and download-link authorization primitives (port of
//! `internal/filetransfer/authorization.go`).

use std::future::Future;
use std::pin::Pin;

use crate::error::Error;

/// Boxed `Send` future.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Authenticated caller identity supplied by the control channel, never the
/// file-transfer data port.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct Principal {
    pub user_id: i64,
    pub session_id: String,
}

impl Principal {
    /// Keys accounts by `user_id` when non-zero, and guests (`user_id == 0`) by
    /// `session_id` (mirrors `principalKeyOf`).
    #[must_use]
    pub fn key(&self) -> Self {
        if self.user_id != 0 {
            Self {
                user_id: self.user_id,
                session_id: String::new(),
            }
        } else {
            Self {
                user_id: 0,
                session_id: self.session_id.clone(),
            }
        }
    }
}

/// Current ownership rights for synchronous file mutations, derived under the
/// policy lease rather than cached on a transfer token.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MutationRights {
    pub scope: i64,
    pub uploader: String,
    pub manage_others: bool,
}

/// Per-request context carrying principal, mutation rights, and virtual
/// transfer folder (Rust equivalent of Go's `context.WithValue` keys).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RequestContext {
    pub principal: Option<Principal>,
    pub mutation_rights: Option<MutationRights>,
    pub transfer_folder: Option<String>,
}

impl RequestContext {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn with_principal(mut self, principal: Principal) -> Self {
        self.principal = Some(principal);
        self
    }

    #[must_use]
    pub fn with_mutation_rights(
        mut self,
        scope: i64,
        uploader: impl Into<String>,
        manage_others: bool,
    ) -> Self {
        self.mutation_rights = Some(MutationRights {
            scope,
            uploader: uploader.into(),
            manage_others,
        });
        self
    }

    #[must_use]
    pub fn with_transfer_folder(mut self, folder: impl Into<String>) -> Self {
        self.transfer_folder = Some(folder.into());
        self
    }

    #[must_use]
    pub fn transfer_folder(&self) -> Option<&str> {
        self.transfer_folder.as_deref()
    }
}

/// Bounded effect executed while [`AccessGuard::authorize`] holds a current
/// policy lease.
pub type GuardEffect<'a> =
    Box<dyn FnOnce(RequestContext) -> BoxFuture<'a, Result<(), Error>> + Send + 'a>;

/// Holds current authorization through one bounded effect. Must return an error
/// when denied and never retain the callback.
pub trait AccessGuard: Send + Sync + 'static {
    fn authorize<'a>(
        &'a self,
        ctx: RequestContext,
        principal: Principal,
        scope: i64,
        direction: &'a str,
        effect: GuardEffect<'a>,
    ) -> BoxFuture<'a, Result<(), Error>>;
}
