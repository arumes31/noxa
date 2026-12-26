//! Signed account resets and the chain of them that moves a cached pin
//! forward. Port of `internal/e2ee/olmdir/reset.go`.

use std::collections::HashMap;
use std::fmt;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{
    Bundle, Error, MAX_SAFE_INTEGER, go_json, is_fingerprint, is_server, sign_transcript, signed,
    transcript, valid_curve, valid_signing, valid_text,
};

pub const RESET_VERSION: &str = "noxa-olm-reset-v1";

/// Bounds one promotion (32 transitions per reset_chain page).
pub const MAX_RESET_CHAIN_PAGES: usize = 64;

/// One signed transition from an account epoch to the next.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Reset {
    #[serde(deserialize_with = "go_json::null_is_zero")]
    pub version: String,
    #[serde(deserialize_with = "go_json::null_is_zero")]
    pub server: String,
    #[serde(deserialize_with = "go_json::null_is_zero")]
    pub principal: String,
    #[serde(deserialize_with = "go_json::null_is_zero")]
    pub device: String,
    #[serde(deserialize_with = "go_json::null_is_zero")]
    pub transition_id: String,
    #[serde(deserialize_with = "go_json::null_is_zero")]
    pub old_epoch: i64,
    #[serde(deserialize_with = "go_json::null_is_zero")]
    pub old_identity: String,
    #[serde(deserialize_with = "go_json::null_is_zero")]
    pub old_signing: String,
    #[serde(deserialize_with = "go_json::null_is_zero")]
    pub new_epoch: i64,
    #[serde(deserialize_with = "go_json::null_is_zero")]
    pub new_identity: String,
    #[serde(deserialize_with = "go_json::null_is_zero")]
    pub new_signing: String,
    #[serde(deserialize_with = "go_json::null_is_zero")]
    pub generation: i64,
    #[serde(deserialize_with = "go_json::null_is_zero")]
    pub publication_digest: String,
    #[serde(deserialize_with = "go_json::null_is_zero")]
    pub reason: String,
    #[serde(
        deserialize_with = "go_json::bytes",
        serialize_with = "go_json::write_bytes"
    )]
    pub signature: Vec<u8>,
}

/// SHA-256 over the transcript of a signed bundle and its signature, in hex.
pub fn publication_digest(b: &Bundle) -> Result<String, Error> {
    let t = b.transcript()?;
    if b.signature.len() != 64 {
        return Err(Error::Invalid);
    }
    let sum = Sha256::new()
        .chain_update(t)
        .chain_update(&b.signature)
        .finalize();
    Ok(sum.iter().map(|b| format!("{b:02x}")).collect())
}

impl Reset {
    /// The signed bytes.
    pub fn transcript(&self) -> Result<Vec<u8>, Error> {
        let valid = self.version == RESET_VERSION
            && is_server(&self.server)
            && valid_text(&self.principal)
            && valid_text(&self.device)
            && valid_text(&self.transition_id)
            && self.old_epoch >= 1
            // Go's int64 wraps, so the sum is taken the same way.
            && self.new_epoch == self.old_epoch.wrapping_add(1)
            && self.new_epoch <= MAX_SAFE_INTEGER
            && (2..=MAX_SAFE_INTEGER).contains(&self.generation)
            && valid_curve(&self.old_identity)
            && valid_signing(&self.old_signing)
            && valid_curve(&self.new_identity)
            && valid_signing(&self.new_signing)
            && self.old_identity != self.new_identity
            && is_fingerprint(&self.publication_digest)
            && matches!(&*self.reason, "lost" | "restored");
        if !valid {
            return Err(Error::Invalid);
        }
        let [old, new, generation] =
            [self.old_epoch, self.new_epoch, self.generation].map(|n| n.to_string());
        Ok(transcript(&[
            &self.version,
            &self.server,
            &self.principal,
            &self.device,
            &self.transition_id,
            &old,
            &self.old_identity,
            &self.old_signing,
            &new,
            &self.new_identity,
            &self.new_signing,
            &generation,
            &self.publication_digest,
            &self.reason,
        ]))
    }

    /// Signs the transition with a noXa device private key.
    pub fn sign(mut self, key: &[u8]) -> Result<Reset, Error> {
        self.signature = sign_transcript(key, &self.transcript()?)?;
        Ok(self)
    }

    /// Requires independently trusted current noXa authority and the cached
    /// old epoch and pins. A server assertion cannot promote a peer account.
    #[allow(clippy::too_many_arguments)]
    pub fn verify(
        &self,
        key: &[u8],
        server: &str,
        principal: &str,
        device: &str,
        epoch: i64,
        identity: &str,
        signing: &str,
    ) -> Result<(), Error> {
        let valid = self.transcript().is_ok_and(|t| {
            self.server == server
                && self.principal == principal
                && self.device == device
                && self.old_epoch == epoch
                && self.old_identity == identity
                && self.old_signing == signing
                && signed(key, &t, &self.signature)
        });
        if valid { Ok(()) } else { Err(Error::Invalid) }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ResetReceipt {
    #[serde(deserialize_with = "go_json::null_is_zero")]
    pub server: String,
    #[serde(deserialize_with = "go_json::null_is_zero")]
    pub device: String,
    #[serde(deserialize_with = "go_json::null_is_zero")]
    pub transition_id: String,
    #[serde(deserialize_with = "go_json::null_is_zero")]
    pub account_epoch: i64,
    #[serde(deserialize_with = "go_json::null_is_zero")]
    pub digest: String,
    #[serde(deserialize_with = "go_json::null_is_zero")]
    pub publication_digest: String,
}

/// A cached peer Olm pin: the account epoch, identity and signing key a
/// client adopted from a bundle its independently trusted noXa key signed.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ResetPin {
    #[serde(deserialize_with = "go_json::null_is_zero")]
    pub epoch: i64,
    #[serde(deserialize_with = "go_json::null_is_zero")]
    pub identity: String,
    #[serde(deserialize_with = "go_json::null_is_zero")]
    pub signing: String,
}

/// Why a reset chain did not promote a pin.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChainError<E> {
    Invalid,
    /// The error `fetch` returned.
    Fetch(E),
}

impl<E: fmt::Display> fmt::Display for ChainError<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalid => Error::Invalid.fmt(f),
            Self::Fetch(e) => e.fmt(f),
        }
    }
}

impl<E: fmt::Debug + fmt::Display> std::error::Error for ChainError<E> {}

/// Advances from a cached pin to the target epoch and identity (and signing
/// key, when given) only through noxa-olm-reset-v1 transitions, each
/// verified against the pin reached so far under the trusted noXa key.
/// `fetch` returns transitions with old_epoch >= its argument (one
/// reset_chain page, any order). A gap, a foreign or altered transition, or
/// a chain that ends elsewhere is invalid: a server can never promote a
/// pin. Returns the new pin and the pins passed on the way (oldest first).
pub fn verify_reset_chain<E>(
    from: &ResetPin,
    to: &ResetPin,
    key: &[u8],
    server: &str,
    principal: &str,
    device: &str,
    mut fetch: impl FnMut(i64) -> Result<Vec<Reset>, E>,
) -> Result<(ResetPin, Vec<ResetPin>), ChainError<E>> {
    if to.epoch <= from.epoch {
        return Err(ChainError::Invalid);
    }
    let (mut cur, mut passed) = (from.clone(), Vec::new());
    let mut pages = 0;
    while cur.epoch < to.epoch {
        if pages >= MAX_RESET_CHAIN_PAGES {
            return Err(ChainError::Invalid);
        }
        pages += 1;
        let mut by_old = HashMap::new();
        for r in fetch(cur.epoch).map_err(ChainError::Fetch)? {
            // Two different signed successors of one epoch are a fork (e.g.
            // a recovery signed over stale server state next to the genuine
            // reset): adopt neither; the user confirms explicitly.
            let signature = r.signature.clone();
            if by_old
                .insert(r.old_epoch, r)
                .is_some_and(|prev| prev.signature != signature)
            {
                return Err(ChainError::Invalid);
            }
        }
        let start = cur.epoch;
        while cur.epoch < to.epoch {
            let Some(r) = by_old.get(&cur.epoch) else {
                break;
            };
            if r.verify(
                key,
                server,
                principal,
                device,
                cur.epoch,
                &cur.identity,
                &cur.signing,
            )
            .is_err()
            {
                return Err(ChainError::Invalid);
            }
            let next = ResetPin {
                epoch: r.new_epoch,
                identity: r.new_identity.clone(),
                signing: r.new_signing.clone(),
            };
            passed.push(std::mem::replace(&mut cur, next));
        }
        if cur.epoch == start {
            return Err(ChainError::Invalid); // gap
        }
    }
    if cur.epoch != to.epoch
        || cur.identity != to.identity
        || (!to.signing.is_empty() && cur.signing != to.signing)
    {
        return Err(ChainError::Invalid);
    }
    Ok((cur, passed))
}
