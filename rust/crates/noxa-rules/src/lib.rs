//! The operator-defined server rules and who has accepted them, so the
//! client dialog is shown once per user and again whenever the wording
//! changes.
//!
//! The rules text lives in the server settings under "server_rules", in the
//! clear: it is operator content published to everyone who joins. Acceptance
//! is keyed by the SHA-256 of the text, so an edit re-asks everyone rather
//! than inheriting consent to different wording.
//!
//! Go reads and writes the acceptance table with SQL here. The port takes
//! that table as an async trait, [`Acceptance`], for the store to implement.
//! Dropping a returned future cancels the operation where Go cancels a
//! `context.Context`.

use std::fmt;
use std::future::Future;

use noxa_gocompat_strings::trim_space;
use sha2::{Digest, Sha256};

/// The settings row holding the rules text.
pub const SETTING_KEY: &str = "server_rules";

/// What a store answers when it fails.
pub type StoreError = Box<dyn std::error::Error + Send + Sync>;

/// The subset of the store the service needs for the text.
/// Dropping a returned future cancels the operation.
pub trait Settings: Send + Sync {
    /// The value and the id of the key it is sealed under.
    fn get_server_setting(
        &self,
        key: &str,
    ) -> impl Future<Output = Result<(String, u32), StoreError>> + Send;

    fn set_server_setting(
        &self,
        key: &str,
        value: &str,
        key_id: u32,
    ) -> impl Future<Output = Result<(), StoreError>> + Send;
}

/// The table server_rules_acceptance: one hash per user.
/// Dropping a returned future cancels the operation.
pub trait Acceptance: Send + Sync {
    /// The hash the user accepted, if any.
    fn accepted(
        &self,
        user_id: i64,
    ) -> impl Future<Output = Result<Option<String>, StoreError>> + Send;

    /// Records the hash for the user, replacing an older one.
    fn accept(
        &self,
        user_id: i64,
        hash: &str,
    ) -> impl Future<Output = Result<(), StoreError>> + Send;

    /// How many users accepted this hash.
    fn count(&self, hash: &str) -> impl Future<Output = Result<usize, StoreError>> + Send;
}

/// Why a call failed. The texts are Go's.
#[derive(Debug)]
pub enum Error {
    /// The settings failed; the text is theirs.
    Settings(StoreError),
    NoRules,
    Changed,
    Reading(StoreError),
    Recording(StoreError),
    Counting(StoreError),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Settings(error) => error.fmt(f),
            Self::NoRules => f.write_str("no server rules are configured"),
            Self::Changed => f.write_str("rules changed since they were shown"),
            Self::Reading(error) => write!(f, "reading rules acceptance: {error}"),
            Self::Recording(error) => write!(f, "recording rules acceptance: {error}"),
            Self::Counting(error) => write!(f, "counting rules acceptance: {error}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Settings(error)
            | Self::Reading(error)
            | Self::Recording(error)
            | Self::Counting(error) => Some(error.as_ref()),
            Self::NoRules | Self::Changed => None,
        }
    }
}

/// The acceptance key for a rules text. Empty text has no hash: rules that
/// are not configured are never asked about.
pub fn hash(text: impl AsRef<[u8]>) -> String {
    let text = text.as_ref();
    if trim_space(text).is_empty() {
        return String::new();
    }
    Sha256::digest(text)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// The rules a user still has to accept.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Pending {
    pub text: String,
    pub hash: String,
    /// False when no rules are configured or the user already accepted this
    /// exact wording, which is what makes the dialog a once-per-user prompt.
    pub pending: bool,
}

/// Reads and writes the rules and their per-user acceptance.
#[derive(Debug, Clone)]
pub struct Service<S, A> {
    settings: S,
    acceptance: A,
}

impl<S: Settings, A: Acceptance> Service<S, A> {
    pub fn new(settings: S, acceptance: A) -> Self {
        Self {
            settings,
            acceptance,
        }
    }

    /// The configured rules and their hash; both are empty when no rules
    /// are configured.
    pub async fn text(&self) -> Result<(String, String), Error> {
        let (value, _) = self
            .settings
            .get_server_setting(SETTING_KEY)
            .await
            .map_err(Error::Settings)?;
        let hash = hash(&value);
        Ok((value, hash))
    }

    /// Stores the rules text. Storing an empty text clears the rules, which
    /// stops the dialog from being asked at all.
    pub async fn set(&self, text: &str) -> Result<(), Error> {
        self.settings
            .set_server_setting(SETTING_KEY, text, 0)
            .await
            .map_err(Error::Settings)
    }

    pub async fn pending(&self, user_id: i64) -> Result<Pending, Error> {
        let (text, hash) = self.text().await?;
        if hash.is_empty() {
            return Ok(Pending::default());
        }
        let accepted = self
            .acceptance
            .accepted(user_id)
            .await
            .map_err(Error::Reading)?;
        let pending = accepted.as_deref() != Some(&hash);
        Ok(Pending {
            text,
            hash,
            pending,
        })
    }

    /// Records that a user accepted a specific wording. A stale hash (the
    /// rules changed while the dialog was open) is refused, so the user is
    /// asked again for the wording actually in force.
    pub async fn accept(&self, user_id: i64, hash: &str) -> Result<(), Error> {
        let (_, current) = self.text().await?;
        if current.is_empty() {
            return Err(Error::NoRules);
        }
        if hash != current {
            return Err(Error::Changed);
        }
        self.acceptance
            .accept(user_id, &current)
            .await
            .map_err(Error::Recording)
    }

    /// How many users accepted the wording in force.
    pub async fn accepted_count(&self) -> Result<usize, Error> {
        Ok(self.inspect().await?.2)
    }

    /// The text, its hash and how many users accepted it. The count is for
    /// the returned hash even if the configured text changes during the read.
    pub async fn inspect(&self) -> Result<(String, String, usize), Error> {
        let (text, hash) = self.text().await?;
        if hash.is_empty() {
            return Ok((text, hash, 0));
        }
        let accepted = self
            .acceptance
            .count(&hash)
            .await
            .map_err(Error::Counting)?;
        Ok((text, hash, accepted))
    }
}
