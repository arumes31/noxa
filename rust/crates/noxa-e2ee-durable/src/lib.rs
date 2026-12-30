//! Local transaction boundary for candidate Olm state (port of
//! `internal/e2ee/durable`).
//!
//! Deliberately accepts no transport callbacks: only successfully committed
//! return values may be published. Uses `redb` (pure-Rust ACID B-tree) in
//! place of Go's `bbolt` for local storage while keeping wire envelopes,
//! signed directory bundles, reset transitions, and admission manifests
//! byte-for-byte interoperable with Go. Opening a store of the Go client
//! imports it once (`go_import`).

mod account;
mod admission;
mod backend;
mod bbolt;
mod go_import;
#[cfg(test)]
mod go_import_tests;
mod json_wire;
mod lock;
mod shared;
mod store;
#[cfg(test)]
mod whitebox_tests;

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;

use aes_gcm::{Aes256Gcm, KeyInit, Nonce, aead::Aead, aead::Payload};
use sha2::{Digest as _, Sha256};

pub use account::{AccountAuthority, AccountTransition, KeyClosure, RetiredMark};
pub use admission::{AttemptDescriptor, AttemptMetadata, ReceiptAcknowledgment, attempt_id};
pub use lock::{DestroyLock, lock_for_destroy};
pub use shared::{Handle, open_shared, probe_unlocked};
pub use store::{
    OTKObligation, OutboundRecord, PublicationRecord, ReceiveCandidate, SendCandidate, SendResult,
    SessionClaim, SessionContext, SessionState, Store,
};

pub const ACCOUNT: &str = "account";
pub const SESSION: &str = "session";
pub const TRUST: &str = "trust";
pub const OUTBOX: &str = "outbox";
pub const INBOX: &str = "inbox";
pub const PUBLICATION: &str = "publication";
pub const CLAIM: &str = "claim";
pub const OBLIGATION: &str = "obligation";
pub const LOGICAL: &str = "logical";
pub const TRANSITION: &str = "transition";

/// The only session scope: one Olm session per local account/device pair,
/// reused by every direct and group conversation.
pub const DEVICE_PAIR_SCOPE: &str = "device-pair";

/// Default 16 members x 10 devices, including local copies.
pub const MAX_FANOUT: usize = 160;
pub const MAX_READS: usize = 512;
pub const MAX_RECORD_BYTES: usize = 2 << 20;
pub const MAX_BATCH_BYTES: usize = 32 << 20;
pub const MAX_NAMESPACE_BYTES: usize = 128 << 20;
pub const MAX_RECORDS: usize = 100_000;

pub(crate) const MAX_OUTBOX_BYTES: usize = 24 << 20;
pub(crate) const MAX_REVISION: u64 = 9_007_199_254_740_991;
pub(crate) const MAX_OUTSTANDING_OTKS: usize = 100;
pub(crate) const PROTOCOL: &str = "noxa-olm-v1";

/// Returns the session record ID of an attempt packet: `"olm:"` + the core
/// session ID carried by its wire copy.
#[must_use]
pub fn session_ref(core_session_id: &str) -> String {
    format!("olm:{core_session_id}")
}

/// Errors returned by durable store operations. Messages never include
/// plaintext, snapshots, private keys, or ciphertext bodies.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    Conflict,
    Fenced,
    Revoked,
    Corrupt,
    Exhausted,
    Invalid,
    InUse,
    Unavailable,
    Backend(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Conflict => f.write_str("ratchet store: stale revision"),
            Self::Fenced => f.write_str("ratchet store: identity inactive or replaced"),
            Self::Revoked => f.write_str("ratchet store: peer revoked"),
            Self::Corrupt => f.write_str("ratchet store: unreadable protected state"),
            Self::Exhausted => f.write_str("ratchet store: capacity exhausted"),
            Self::Invalid => f.write_str("ratchet store: invalid operation"),
            Self::InUse => f.write_str("ratchet store: in use by another process"),
            Self::Unavailable => f.write_str("ratchet store: local key protection unavailable"),
            Self::Backend(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for Error {}

impl From<std::io::Error> for Error {
    fn from(err: std::io::Error) -> Self {
        Self::Backend(err.to_string())
    }
}

/// Authenticated namespace isolating one server, principal, and device.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct Namespace {
    pub server: String,
    pub principal: String,
    pub device: String,
}

impl Namespace {
    #[must_use]
    pub fn new(
        server: impl Into<String>,
        principal: impl Into<String>,
        device: impl Into<String>,
    ) -> Self {
        Self {
            server: server.into(),
            principal: principal.into(),
            device: device.into(),
        }
    }
}

/// Record reference within a namespace.
#[derive(Debug, Clone, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Ref {
    pub kind: String,
    pub id: String,
}

impl Ref {
    #[must_use]
    pub fn new(kind: impl Into<String>, id: impl Into<String>) -> Self {
        Self {
            kind: kind.into(),
            id: id.into(),
        }
    }
}

/// One revisioned record returned in a [`Snapshot`]. Missing records have
/// `revision == 0` and empty `data`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Record {
    pub revision: u64,
    pub data: Vec<u8>,
}

/// Point-in-time read snapshot used for optimistic CAS and fencing.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Snapshot {
    pub namespace: String,
    pub fence: u64,
    pub records: BTreeMap<Ref, Record>,
}

type KeyTransformFn = Arc<dyn Fn(&[u8]) -> Result<Vec<u8>, Error> + Send + Sync>;

/// Local master-key wrapping boundary (OS vault or [`identity_protection`]).
#[derive(Clone, Default)]
pub struct Protection {
    seal: Option<KeyTransformFn>,
    open: Option<KeyTransformFn>,
}

impl fmt::Debug for Protection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Protection")
            .field("seal", &self.seal.is_some())
            .field("open", &self.open.is_some())
            .finish()
    }
}

impl Protection {
    /// Creates a [`Protection`] from caller-supplied seal and open closures.
    #[must_use]
    pub fn new<S, O>(seal: S, open: O) -> Self
    where
        S: Fn(&[u8]) -> Result<Vec<u8>, Error> + Send + Sync + 'static,
        O: Fn(&[u8]) -> Result<Vec<u8>, Error> + Send + Sync + 'static,
    {
        Self {
            seal: Some(Arc::new(seal)),
            open: Some(Arc::new(open)),
        }
    }

    /// Returns an unavailable protection (equivalent to Go's zero `Protection{}`).
    #[must_use]
    pub fn unavailable() -> Self {
        Self::default()
    }

    /// Returns a copy with `seal` replaced (useful for testing fault injection).
    #[must_use]
    pub fn with_seal<S>(mut self, seal: S) -> Self
    where
        S: Fn(&[u8]) -> Result<Vec<u8>, Error> + Send + Sync + 'static,
    {
        self.seal = Some(Arc::new(seal));
        self
    }

    /// Returns a copy with `open` replaced.
    #[must_use]
    pub fn with_open<O>(mut self, open: O) -> Self
    where
        O: Fn(&[u8]) -> Result<Vec<u8>, Error> + Send + Sync + 'static,
    {
        self.open = Some(Arc::new(open));
        self
    }

    pub(crate) fn is_available(&self) -> bool {
        self.seal.is_some() && self.open.is_some()
    }

    pub(crate) fn has_open(&self) -> bool {
        self.open.is_some()
    }

    pub(crate) fn seal(&self, plaintext: &[u8]) -> Result<Vec<u8>, Error> {
        let f = self.seal.as_ref().ok_or(Error::Unavailable)?;
        f(plaintext)
    }

    pub(crate) fn open(&self, ciphertext: &[u8]) -> Result<Vec<u8>, Error> {
        let f = self.open.as_ref().ok_or(Error::Unavailable)?;
        f(ciphertext)
    }
}

/// Explicit fallback wrapping material derived from the caller's existing
/// identity secret (`>= 32` bytes). Not an OS vault. Returns an unavailable
/// [`Protection`] if `identity_secret` has fewer than 32 bytes.
#[must_use]
pub fn identity_protection(identity_secret: &[u8]) -> Protection {
    if identity_secret.len() < 32 {
        return Protection::unavailable();
    }
    let mut h = Sha256::new();
    h.update(b"noxa-local-ratchet-master-wrap-v1\0");
    h.update(identity_secret);
    let mut derived = zeroize::Zeroizing::new([0u8; 32]);
    h.finalize_into((&mut *derived).into());
    let cipher = Arc::new(
        Aes256Gcm::new_from_slice(&derived[..]).expect("SHA-256 output is always 32 bytes"),
    );
    const AAD: &[u8] = b"noxa-local-ratchet-master-v1";
    let seal_cipher = Arc::clone(&cipher);
    let open_cipher = cipher;
    Protection::new(
        move |plain| {
            let mut nonce_bytes = [0u8; 12];
            getrandom::fill(&mut nonce_bytes)
                .map_err(|e| Error::Backend(format!("random nonce: {e}")))?;
            let nonce = Nonce::from(nonce_bytes);
            let sealed = seal_cipher
                .encrypt(
                    &nonce,
                    Payload {
                        msg: plain,
                        aad: AAD,
                    },
                )
                .map_err(|_| Error::Corrupt)?;
            let mut out = Vec::with_capacity(12 + sealed.len());
            out.extend_from_slice(&nonce_bytes);
            out.extend_from_slice(&sealed);
            Ok(out)
        },
        move |ct| {
            if ct.len() < 12 {
                return Err(Error::Corrupt);
            }
            let nonce_bytes: [u8; 12] = ct[..12].try_into().map_err(|_| Error::Corrupt)?;
            let nonce = Nonce::from(nonce_bytes);
            open_cipher
                .decrypt(
                    &nonce,
                    Payload {
                        msg: &ct[12..],
                        aad: AAD,
                    },
                )
                .map_err(|_| Error::Corrupt)
        },
    )
}

pub(crate) fn valid_id(s: &str) -> bool {
    !s.is_empty() && s.len() <= 512 && !s.chars().any(char::is_control)
}

pub(crate) fn valid_ref(r: &Ref) -> bool {
    matches!(
        r.kind.as_str(),
        ACCOUNT
            | SESSION
            | TRUST
            | OUTBOX
            | INBOX
            | PUBLICATION
            | CLAIM
            | OBLIGATION
            | TRANSITION
            | LOGICAL
    ) && valid_id(&r.id)
}

pub(crate) fn control_ref() -> Ref {
    Ref::new("control", "identity")
}

/// Encodes an [`olmdir::Reset`](noxa_olmdir::Reset) in Go's exact `json.Marshal`
/// format so callers can compute `noxa_admission::digest(&encode_reset(&r))`.
#[must_use]
pub fn encode_reset(r: &noxa_olmdir::Reset) -> Vec<u8> {
    json_wire::encode_reset(r)
}

/// Encodes a [`KeyClosure`] in Go's exact `json.Marshal` format so callers can
/// compute `noxa_admission::digest(&encode_key_closure(&p))`.
#[must_use]
pub fn encode_key_closure(p: &KeyClosure) -> Vec<u8> {
    json_wire::encode_key_closure(p)
}
