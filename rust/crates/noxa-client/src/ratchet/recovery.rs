//! Explicit, user-initiated recovery of a restored or lost secure-message
//! account (port of `client/ratchet_recovery.go`).

use std::collections::BTreeMap;
use std::sync::PoisonError;

use noxa_admission::digest as admission_digest;
use noxa_e2ee_durable::{AccountTransition, OTKObligation, Ref, TRANSITION, encode_reset};
use noxa_e2ee_ratchet::{OP_NEW_ACCOUNT, Request};
use noxa_netproto::{OlmAdmissionRequest, OlmDirectoryRequest};
use noxa_olmdir::{
    Bundle, Key as DirKey, PROTOCOL as OLMDIR_PROTOCOL, RESET_VERSION, Reset, ResetReceipt,
    VERSION as OLMDIR_VERSION, publication_digest,
};

use super::consumer::{ConsumerState, RATCHET_PRE_KEYS, RatchetConsumer, RatchetError, rfail};
use super::wire::new_client_msg_id;

/// Maximum JavaScript-safe integer matching Go's epoch upper bound.
const MAX_SAFE_EPOCH: i64 = 9_007_199_254_740_991;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RecoveryState {
    Unknown,
    Applied,
    NotApplied,
}

/// Marks a failure that leaves the recovery intent pending (sending stays
/// paused until it completes or is cancelled).
fn recovery_pending(err: RatchetError) -> RatchetError {
    RatchetError::wrapped("recovery_pending", err.to_string())
}

/// Derives the deterministic server receipt for `r` (used when `own_state`
/// proves the server already applied `r` after a lost response).
#[must_use]
pub fn recovery_receipt(r: &Reset) -> ResetReceipt {
    let encoded = encode_reset(r);
    ResetReceipt {
        server: r.server.clone(),
        device: r.device.clone(),
        transition_id: r.transition_id.clone(),
        account_epoch: r.new_epoch,
        digest: admission_digest(&encoded),
        publication_digest: r.publication_digest.clone(),
    }
}

/// Maps recovery failures to user-facing reasons (`recoveryFailureText`).
#[must_use]
pub fn recovery_failure_text(err: &RatchetError) -> String {
    match err.code() {
        "not_needed" => "secure messaging on this device does not need recovery".to_owned(),
        "invalid_evidence" => {
            "the server's record of this device could not be verified; recovery was refused"
                .to_owned()
        }
        "authority-required" | "account-change-required" | "conflict" => {
            "the server refused the recovery; try again later or link this device again".to_owned()
        }
        "fenced" => {
            "another window is changing secure messaging on this device; try again".to_owned()
        }
        "recovery_pending" => {
            "the recovery is waiting for the server, so sending secure messages stays paused; try again later, or cancel the recovery"
                .to_owned()
        }
        "recovery_unknown" => {
            "the server's record does not show whether the recovery was applied, so it cannot be cancelled safely yet; try again later"
                .to_owned()
        }
        _ => format!("secure messaging recovery failed: {err}"),
    }
}

impl RatchetConsumer {
    /// Runs explicit account recovery (`reason` must be `"restored"` or
    /// `"lost"`).
    pub fn recover_account(&self, reason: &str) -> Result<(), RatchetError> {
        let mut st = self.serial.lock().unwrap_or_else(PoisonError::into_inner);
        if reason != "restored" && reason != "lost" {
            return Err(rfail("invalid"));
        }
        let Some(own_key) = self.d.signer.own_key() else {
            return Err(rfail("unavailable"));
        };
        self.check()?;
        let ns = &self.d.namespace;
        let s = self.read(&[])?;
        let local = self.d.store.account_authority(s.fence)?;
        if let Some((t, id)) = self.pending_recovery(s.fence) {
            return self.finish_recovery(&mut st, &t, &id);
        }
        if local.blocked {
            return Err(rfail("fenced"));
        }
        let own = match self.directory(OlmDirectoryRequest {
            action: "own_state".to_owned(),
            request_id: new_client_msg_id(),
            ..Default::default()
        }) {
            Ok(o) => o,
            Err(err) => {
                if err.code() == "absent" {
                    return Err(rfail("not_needed"));
                }
                return Err(err);
            }
        };
        if !own.error.is_empty() || own.bundle.is_none() {
            if own.error == "absent" {
                return Err(rfail("not_needed"));
            }
            return Err(rfail("unavailable"));
        }
        let cur = own.bundle.expect("checked is_some");
        // Verify own_state under our own independently held noXa key; its
        // historical server binding may precede an accepted TLS change.
        if cur
            .verify_evidence(&own_key, &cur.server, &ns.principal, &ns.device)
            .is_err()
            || cur.account_epoch < 1
            || cur.generation < 1
            || cur.account_epoch < local.epoch
            || cur.account_epoch >= MAX_SAFE_EPOCH
        {
            return Err(rfail("invalid_evidence"));
        }
        if let Ok(Some(latest)) = self.latest_publication(&local)
            && latest.account_epoch == cur.account_epoch
            && latest.identity == cur.identity
        {
            return Err(rfail("not_needed"));
        }
        let mut create_req = Request::new(OP_NEW_ACCOUNT, Vec::new());
        create_req.count = RATCHET_PRE_KEYS;
        let created = self.core_apply(create_req)?;
        let Some(ref created_bundle) = created.bundle else {
            return Err(rfail("core_unavailable"));
        };
        if created.account.is_empty() {
            return Err(rfail("core_unavailable"));
        }
        let epoch = cur
            .account_epoch
            .checked_add(1)
            .ok_or_else(|| rfail("invalid_evidence"))?;
        let generation = cur
            .generation
            .checked_add(1)
            .ok_or_else(|| rfail("invalid_evidence"))?;
        let account_id = format!("epoch-{epoch}-{}", new_client_msg_id());
        let transition = format!("pub:{account_id}:{generation:010}");
        let issued = self.now_unix();
        let expires_at = issued
            .checked_add(6 * 86400)
            .ok_or_else(|| rfail("invalid"))?;
        let unsigned_bundle = Bundle {
            version: OLMDIR_VERSION.to_owned(),
            protocol: OLMDIR_PROTOCOL.to_owned(),
            server: ns.server.clone(),
            principal: ns.principal.clone(),
            device_id: ns.device.clone(),
            account_epoch: epoch,
            generation,
            issued_at: issued,
            expires_at,
            identity: created_bundle.identity.clone(),
            signing: created_bundle.signing.clone(),
            one_time_keys: created_bundle
                .one_time_keys
                .iter()
                .map(|k| DirKey {
                    id: k.id.clone(),
                    key: k.key.clone(),
                })
                .collect(),
            signature: Vec::new(),
        };
        let b = self.d.signer.sign_bundle(unsigned_bundle)?;
        let digest = publication_digest(&b).map_err(|_| rfail("invalid"))?;
        let unsigned_reset = Reset {
            version: RESET_VERSION.to_owned(),
            server: ns.server.clone(),
            principal: ns.principal.clone(),
            device: ns.device.clone(),
            transition_id: transition.clone(),
            old_epoch: cur.account_epoch,
            old_identity: cur.identity,
            old_signing: cur.signing,
            new_epoch: epoch,
            new_identity: b.identity.clone(),
            new_signing: b.signing.clone(),
            generation,
            publication_digest: digest,
            reason: reason.to_owned(),
            signature: Vec::new(),
        };
        let r = self.d.signer.sign_reset(unsigned_reset)?;
        let mut otks = BTreeMap::new();
        for k in &b.one_time_keys {
            otks.insert(
                format!("{account_id}:{}", k.id),
                OTKObligation {
                    account_id: account_id.clone(),
                    publication_id: transition.clone(),
                    expires_at: b.expires_at,
                    consumed: false,
                    closed: false,
                    closure_proof: String::new(),
                    account_epoch: epoch,
                    key_id: k.id.clone(),
                    public_key: k.key.clone(),
                },
            );
        }
        self.check()?;
        self.d.store.prepare_recovery_transition(
            &s,
            &account_id,
            created.account.as_bytes(),
            &r,
            &b,
            &otks,
        )?;
        let tr = AccountTransition {
            account_id,
            reset: r,
            bundle: b,
            receipt: None,
            recovery: true,
            from_epoch: local.epoch,
            abandoned: false,
        };
        self.finish_recovery(&mut st, &tr, &transition)
    }

    pub(crate) fn pending_recovery(&self, fence: u64) -> Option<(AccountTransition, String)> {
        let refs = self.refs(TRANSITION).ok()?;
        for rref in refs {
            if let Ok(t) = self.d.store.account_transition_request(fence, &rref.id)
                && t.recovery
                && t.receipt.is_none()
                && !t.abandoned
            {
                return Some((t, rref.id));
            }
        }
        None
    }

    fn finish_recovery(
        &self,
        st: &mut ConsumerState,
        t: &AccountTransition,
        id: &str,
    ) -> Result<(), RatchetError> {
        let r = &t.reset;
        let b = &t.bundle;
        let call_res: Result<ResetReceipt, RatchetError> = self.call_json(OlmAdmissionRequest {
            action: "reset".to_owned(),
            account_epoch: r.old_epoch,
            reset: Some(r.clone()),
            bundle: Some(b.clone()),
            ..Default::default()
        });
        let receipt = match call_res {
            Ok(rcpt) => rcpt,
            Err(err) => {
                match self.recovery_evidence(r) {
                    RecoveryState::Applied => {
                        let rcpt = recovery_receipt(r);
                        return self.promote_recovery(st, id, &rcpt);
                    }
                    RecoveryState::NotApplied => {
                        if matches!(
                            err.code(),
                            "authority-required"
                                | "account-change-required"
                                | "conflict"
                                | "invalid"
                                | "limit"
                        ) {
                            self.abandon_recovery(id)?;
                            return Err(err);
                        }
                    }
                    RecoveryState::Unknown => {}
                }
                return Err(recovery_pending(err));
            }
        };
        let encoded = encode_reset(r);
        let Ok(digest) = publication_digest(b) else {
            return Err(recovery_pending(rfail("invalid")));
        };
        if receipt.server != r.server
            || receipt.device != r.device
            || receipt.transition_id != r.transition_id
            || receipt.account_epoch != r.new_epoch
            || receipt.publication_digest != digest
            || receipt.digest != admission_digest(&encoded)
        {
            return Err(recovery_pending(rfail("invalid")));
        }
        self.promote_recovery(st, id, &receipt)
    }

    fn promote_recovery(
        &self,
        st: &mut ConsumerState,
        id: &str,
        receipt: &ResetReceipt,
    ) -> Result<(), RatchetError> {
        let s = self.read(&[Ref::new(TRANSITION, id)])?;
        self.d.store.promote_account(&s, id, receipt)?;
        self.set_sticky(st, None);
        self.check()
    }

    fn abandon_recovery(&self, id: &str) -> Result<(), RatchetError> {
        let s = self.read(&[Ref::new(TRANSITION, id)])?;
        self.d.store.abandon_recovery_transition(&s, id)?;
        Ok(())
    }

    fn recovery_evidence(&self, r: &Reset) -> RecoveryState {
        let Some(own_key) = self.d.signer.own_key() else {
            return RecoveryState::Unknown;
        };
        let Ok(own) = self.directory(OlmDirectoryRequest {
            action: "own_state".to_owned(),
            request_id: new_client_msg_id(),
            ..Default::default()
        }) else {
            return RecoveryState::Unknown;
        };
        if !own.error.is_empty() {
            return RecoveryState::Unknown;
        }
        let Some(b) = own.bundle else {
            return RecoveryState::Unknown;
        };
        let ns = &self.d.namespace;
        if b.verify_evidence(&own_key, &b.server, &ns.principal, &ns.device)
            .is_err()
        {
            return RecoveryState::Unknown;
        }
        let Ok(digest) = publication_digest(&b) else {
            return RecoveryState::Unknown;
        };
        if b.server == ns.server && b.account_epoch == r.new_epoch && digest == r.publication_digest
        {
            return RecoveryState::Applied;
        }
        if b.account_epoch == r.old_epoch && digest != r.publication_digest {
            return RecoveryState::NotApplied;
        }
        RecoveryState::Unknown
    }

    /// Explicit user exit from a pending recovery intent. Returns
    /// `"completed"` if the server had already applied it, or `"cancelled"` if
    /// positive evidence shows it was not applied.
    pub fn cancel_recovery(&self) -> Result<String, RatchetError> {
        let mut st = self.serial.lock().unwrap_or_else(PoisonError::into_inner);
        self.check()?;
        let s = self.read(&[])?;
        let Some((t, id)) = self.pending_recovery(s.fence) else {
            return Err(rfail("not_needed"));
        };
        match self.recovery_evidence(&t.reset) {
            RecoveryState::Applied => {
                let rcpt = recovery_receipt(&t.reset);
                self.promote_recovery(&mut st, &id, &rcpt)?;
                Ok("completed".to_owned())
            }
            RecoveryState::NotApplied => {
                self.abandon_recovery(&id)?;
                Ok("cancelled".to_owned())
            }
            RecoveryState::Unknown => Err(rfail("recovery_unknown")),
        }
    }

    /// Test helper: returns pending recovery transition if any.
    #[doc(hidden)]
    pub fn pending_recovery_for_test(&self, fence: u64) -> Option<(AccountTransition, String)> {
        self.pending_recovery(fence)
    }
}
