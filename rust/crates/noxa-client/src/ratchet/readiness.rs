//! Account readiness, prekey publication/refill, and one-time-key closure
//! lifecycle (port of `client/ratchet_readiness.go`).

use std::collections::{BTreeMap, HashMap};
use std::sync::PoisonError;
use std::time::Duration;

use noxa_e2ee_durable::{
    ACCOUNT, AccountAuthority, KeyClosure, OBLIGATION, OTKObligation, PUBLICATION,
    PublicationRecord, Ref, Snapshot,
};
use noxa_e2ee_ratchet::{OP_NEW_ACCOUNT, OP_PRE_KEYS, OP_RETIRE_PRE_KEY, Request, Response};
use noxa_netproto::{OlmAdmissionRequest, OlmDirectoryRequest};
use noxa_olmdir::{Bundle, Key as DirKey, PROTOCOL as OLMDIR_PROTOCOL, VERSION as OLMDIR_VERSION};

use super::consumer::{
    ConsumerState, MAX_UNRETIRABLE_CACHE, RATCHET_PRE_KEYS, RATCHET_REFILL, RatchetConsumer,
    RatchetError, RatchetReadiness, bounded_set_insert, rfail,
};
use super::wire::new_client_msg_id;

impl RatchetConsumer {
    /// Records (or clears, when `None`) the sticky refusal code.
    pub(crate) fn set_sticky(&self, st: &mut ConsumerState, err: Option<RatchetError>) {
        let code = err.as_ref().map_or(String::new(), |e| e.code().to_owned());
        st.sticky = err;
        st.ready = None;
        *self
            .sticky_code
            .write()
            .unwrap_or_else(PoisonError::into_inner) = code;
    }

    /// Publishes the own account if needed. Only `recovery_required` is sticky;
    /// a failed periodic refresh keeps a still-valid readiness and retries
    /// after one minute.
    pub(crate) fn ensure_ready(&self, st: &mut ConsumerState) -> Result<(), RatchetError> {
        if let Some(ref sticky) = st.sticky {
            return Err(sticky.clone());
        }
        let now_t = self.now_time();
        if st.ready.is_some() {
            let elapsed = now_t.duration_since(st.ready_at).unwrap_or(Duration::ZERO);
            if elapsed <= self.d.refresh_every {
                return Ok(());
            }
        }
        match self.ready_once(st) {
            Ok(v) => {
                st.identity = v.identity.clone();
                st.ready = Some(v);
                st.ready_at = self.now_time();
                Ok(())
            }
            Err(err) => {
                let code = err.code();
                if code == "recovery_required" {
                    self.set_sticky(st, Some(err.clone()));
                    Err(err)
                } else if code == "fenced" {
                    Err(err)
                } else if let Some(ref existing) = st.ready
                    && existing.expires_at > self.now_unix().saturating_add(300)
                {
                    let now_t = self.now_time();
                    let minute = Duration::from_secs(60);
                    st.ready_at = if self.d.refresh_every >= minute {
                        now_t
                            .checked_sub(self.d.refresh_every - minute)
                            .unwrap_or(std::time::UNIX_EPOCH)
                    } else {
                        now_t
                            .checked_add(minute - self.d.refresh_every)
                            .unwrap_or(now_t)
                    };
                    Ok(())
                } else {
                    st.ready = None;
                    Err(err)
                }
            }
        }
    }

    fn ready_once(&self, st: &mut ConsumerState) -> Result<RatchetReadiness, RatchetError> {
        let a = self.authority()?;
        let account_ref = Ref::new(ACCOUNT, &a.account_id);
        let s = self.read(std::slice::from_ref(&account_ref))?;
        let rev = s.records.get(&account_ref).map_or(0, |r| r.revision);
        if rev == 0 {
            if a.epoch != 1 {
                return Err(rfail("recovery_required"));
            }
            let mut req = Request::new(OP_NEW_ACCOUNT, Vec::new());
            req.count = RATCHET_PRE_KEYS;
            let created = self.core_apply(req)?;
            self.commit_bundle(&s, &a, &created, 1, None)?;
        }
        let mut latest = self
            .latest_publication(&a)?
            .ok_or_else(|| rfail("recovery_required"))?;

        // Close server-proved unsubmitted keys before refilling.
        if let Err(err) = self.close_keys(st, &a)
            && matches!(err.code(), "fenced" | "recovery_required")
        {
            return Err(err);
        }

        if latest.expires_at.saturating_sub(self.now_unix()) < 86400 {
            let s = self.read(std::slice::from_ref(&account_ref))?;
            let acct_bytes = s
                .records
                .get(&account_ref)
                .map(|r| r.data.as_slice())
                .unwrap_or_default();
            let acct_str = std::str::from_utf8(acct_bytes).map_err(|_| rfail("corrupt"))?;
            let mut req = Request::new(OP_PRE_KEYS, Vec::new());
            req.account = acct_str.to_owned();
            req.count = RATCHET_REFILL;
            let refreshed = self.core_apply(req)?;
            let next_gen = latest
                .generation
                .checked_add(1)
                .ok_or_else(|| rfail("exhausted"))?;
            self.commit_bundle(&s, &a, &refreshed, next_gen, Some(&latest))?;
            latest = self
                .latest_publication(&a)?
                .ok_or_else(|| rfail("recovery_required"))?;
        }

        self.d.store.check_account_authority(&a)?;
        let pub_req = OlmDirectoryRequest {
            action: "publish".to_owned(),
            request_id: new_client_msg_id(),
            bundle: Some(latest.clone()),
            ..Default::default()
        };
        if let Err(err) = self.directory(pub_req) {
            if err.code() == "account-change-required" {
                return Err(RatchetError::wrapped("recovery_required", err.to_string()));
            }
            return Err(err);
        }
        self.check()?;
        Ok(RatchetReadiness {
            identity: latest.identity,
            epoch: a.epoch,
            expires_at: latest.expires_at,
        })
    }

    /// Runs the one-time-key closure lifecycle: queries the server only for
    /// expired, unconsumed, unclosed obligations of the current account,
    /// retires keys the server proves `"closed"` in the ratchet core, and
    /// commits the updated account + closure proofs atomically.
    pub(crate) fn close_keys(
        &self,
        st: &mut ConsumerState,
        a: &AccountAuthority,
    ) -> Result<(), RatchetError> {
        let ob_refs = self.refs(OBLIGATION)?;
        let records = self.read_many(&ob_refs)?;
        let now = self.now_unix();
        let mut pending: Vec<(String, OTKObligation)> = Vec::new();
        for rref in &ob_refs {
            if st.unretirable.contains(&rref.id) {
                continue;
            }
            if let Some(rec) = records.get(rref)
                && let Ok(o) = serde_json::from_slice::<OTKObligation>(&rec.data)
                && o.account_id == a.account_id
                && !o.consumed
                && !o.closed
                && o.expires_at <= now
            {
                pending.push((rref.id.clone(), o));
            }
        }
        for batch in pending.chunks(100) {
            let keys: Vec<String> = batch.iter().map(|(_, o)| o.key_id.clone()).collect();
            let lifecycle: Vec<KeyClosure> = self.handoff_json(
                a,
                OlmAdmissionRequest {
                    action: "close_keys".to_owned(),
                    keys,
                    ..Default::default()
                },
            )?;
            let mut closed: HashMap<String, KeyClosure> = HashMap::new();
            for item in lifecycle {
                if item.state == "closed" {
                    closed.insert(item.key_id.clone(), item);
                }
            }
            let closing: Vec<&(String, OTKObligation)> = batch
                .iter()
                .filter(|(_, o)| closed.contains_key(&o.key_id))
                .collect();
            if closing.is_empty() {
                continue;
            }
            let account_ref = Ref::new(ACCOUNT, &a.account_id);
            self.cas_retry(|| {
                let mut refs = Vec::with_capacity(1 + closing.len());
                refs.push(account_ref.clone());
                for (id, _) in &closing {
                    refs.push(Ref::new(OBLIGATION, id));
                }
                let s = self.read(&refs)?;
                let mut account = std::str::from_utf8(
                    s.records
                        .get(&account_ref)
                        .map(|r| r.data.as_slice())
                        .unwrap_or_default(),
                )
                .map_err(|_| rfail("corrupt"))?
                .to_owned();
                let mut proofs: BTreeMap<String, KeyClosure> = BTreeMap::new();
                for (id, o) in &closing {
                    let ob_ref = Ref::new(OBLIGATION, id);
                    let cur = match s.records.get(&ob_ref) {
                        Some(rec) => match serde_json::from_slice::<OTKObligation>(&rec.data) {
                            Ok(cur) if !cur.closed && !cur.consumed => cur,
                            _ => continue,
                        },
                        None => continue,
                    };
                    let _ = cur;
                    let mut req = Request::new(OP_RETIRE_PRE_KEY, Vec::new());
                    req.account = account.clone();
                    req.one_time_key = o.public_key.clone();
                    match self.core_apply(req) {
                        Ok(next) => {
                            account = next.account.clone();
                            if let Some(proof) = closed.get(&o.key_id) {
                                proofs.insert(id.clone(), proof.clone());
                            }
                        }
                        Err(err) => {
                            if !err.code().is_empty() {
                                return Err(err);
                            }
                            bounded_set_insert(
                                &mut st.unretirable,
                                id.clone(),
                                MAX_UNRETIRABLE_CACHE,
                            );
                        }
                    }
                }
                if proofs.is_empty() {
                    return Ok(());
                }
                self.d.store.retire_unsubmitted_keys(
                    &s,
                    &a.account_id,
                    account.as_bytes(),
                    &proofs,
                )?;
                self.check()
            })?;
        }
        Ok(())
    }

    pub(crate) fn commit_bundle(
        &self,
        s: &Snapshot,
        a: &AccountAuthority,
        created: &Response,
        generation: i64,
        previous: Option<&Bundle>,
    ) -> Result<(), RatchetError> {
        let Some(ref bundle) = created.bundle else {
            return Err(rfail("core_unavailable"));
        };
        if created.account.is_empty() {
            return Err(rfail("core_unavailable"));
        }
        let issued = self.now_unix();
        let expires_at = issued
            .checked_add(6 * 86400)
            .ok_or_else(|| rfail("invalid"))?;
        let (identity, signing) = match previous {
            Some(prev) => (prev.identity.clone(), prev.signing.clone()),
            None => (bundle.identity.clone(), bundle.signing.clone()),
        };
        let b = Bundle {
            version: OLMDIR_VERSION.to_owned(),
            protocol: OLMDIR_PROTOCOL.to_owned(),
            server: self.d.namespace.server.clone(),
            principal: self.d.namespace.principal.clone(),
            device_id: self.d.namespace.device.clone(),
            account_epoch: a.epoch,
            generation,
            issued_at: issued,
            expires_at,
            identity,
            signing,
            one_time_keys: bundle
                .one_time_keys
                .iter()
                .map(|k| DirKey {
                    id: k.id.clone(),
                    key: k.key.clone(),
                })
                .collect(),
            signature: Vec::new(),
        };
        let signed = self.d.signer.sign_bundle(b)?;
        self.check()?;
        let id = format!("pub:{}:{generation:010}", a.account_id);
        let mut otks = BTreeMap::new();
        for k in &signed.one_time_keys {
            otks.insert(
                format!("{}:{}", a.account_id, k.id),
                OTKObligation {
                    account_id: a.account_id.clone(),
                    publication_id: id.clone(),
                    expires_at: signed.expires_at,
                    consumed: false,
                    closed: false,
                    closure_proof: String::new(),
                    account_epoch: a.epoch,
                    key_id: k.id.clone(),
                    public_key: k.key.clone(),
                },
            );
        }
        let payload = serde_json::to_vec(&signed).map_err(|_| rfail("invalid"))?;
        self.d.store.commit_publication_for_account(
            s,
            &a.account_id,
            &id,
            created.account.as_bytes(),
            &payload,
            &otks,
        )?;
        self.check()
    }

    pub(crate) fn latest_publication(
        &self,
        a: &AccountAuthority,
    ) -> Result<Option<Bundle>, RatchetError> {
        let refs = self.refs(PUBLICATION)?;
        let prefix = format!("pub:{}:", a.account_id);
        let mut last: Option<&Ref> = None;
        for rref in &refs {
            if rref.id.starts_with(&prefix) && last.is_none_or(|cur| rref.id > cur.id) {
                last = Some(rref);
            }
        }
        let Some(last) = last else {
            return Ok(None);
        };
        let s = self.read(std::slice::from_ref(last))?;
        let data = s
            .records
            .get(last)
            .map(|r| r.data.as_slice())
            .unwrap_or_default();
        let rec: PublicationRecord = serde_json::from_slice(data).map_err(|_| rfail("corrupt"))?;
        let bundle: Bundle = serde_json::from_slice(&rec.payload).map_err(|_| rfail("corrupt"))?;
        Ok(Some(bundle))
    }
}
