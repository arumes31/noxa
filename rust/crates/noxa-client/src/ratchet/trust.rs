//! Peer trust pinning, signed reset-chain promotion, Olm bundle adoption, and
//! device-pair session indexing (port of `client/ratchet_trust.go`).

use std::collections::HashMap;
use std::sync::PoisonError;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STD;
use noxa_admission::Target;
use noxa_e2ee_durable::{
    AccountAuthority, DEVICE_PAIR_SCOPE, Ref, SESSION, SessionContext, SessionState, Snapshot,
    TRUST,
};
use noxa_netproto::OlmAdmissionRequest;
use noxa_olmdir::{Bundle, ChainError, Reset, ResetPin, verify_reset_chain};
use serde::Deserialize;

use super::consumer::{
    ConsumerState, RATCHET_HISTORICAL_RECEIVE_WINDOW, RATCHET_LOCAL_RETRY, RATCHET_PROTOCOL,
    RatchetConsumer, RatchetError, RatchetHistoryPin, RatchetPin, RatchetTrustValue,
    RatchetTrusted, SessionContextKey, ratchet_json, rfail,
};
use super::wire::bytes_b64;

/// Computes the canonical trust record ID for `(principal, device)`.
#[must_use]
pub fn ratchet_trust_id(principal: &str, device: &str) -> String {
    String::from_utf8(ratchet_json(&[principal, device])).expect("JSON of UTF-8 strings is UTF-8")
}

pub(crate) fn read_trust(
    s: &Snapshot,
    id: &str,
) -> Result<(u64, bool, RatchetTrustValue), RatchetError> {
    let Some(r) = s.records.get(&Ref::new(TRUST, id)) else {
        return Ok((0, false, RatchetTrustValue::default()));
    };
    if r.revision == 0 {
        return Ok((0, false, RatchetTrustValue::default()));
    }
    #[derive(Deserialize)]
    struct TrustRecordWire {
        #[serde(default)]
        revoked: bool,
        #[serde(default, with = "bytes_b64")]
        value: Vec<u8>,
    }
    let tr: TrustRecordWire = serde_json::from_slice(&r.data).map_err(|_| rfail("corrupt"))?;
    let val: RatchetTrustValue = serde_json::from_slice(&tr.value).map_err(|_| rfail("corrupt"))?;
    Ok((r.revision, tr.revoked, val))
}

pub(crate) fn read_session(s: &Snapshot, id: &str) -> Result<(SessionState, bool), RatchetError> {
    let Some(r) = s.records.get(&Ref::new(SESSION, id)) else {
        return Ok((SessionState::default(), false));
    };
    if r.revision == 0 {
        return Ok((SessionState::default(), false));
    }
    let st: SessionState = serde_json::from_slice(&r.data).map_err(|_| rfail("corrupt"))?;
    Ok((st, true))
}

impl RatchetConsumer {
    pub(crate) fn cas_retry<F>(&self, mut f: F) -> Result<(), RatchetError>
    where
        F: FnMut() -> Result<(), RatchetError>,
    {
        for i in 0.. {
            match f() {
                Ok(()) => return Ok(()),
                Err(err) => {
                    if err.code() != "conflict" || i >= RATCHET_LOCAL_RETRY {
                        return Err(err);
                    }
                    self.check()?;
                }
            }
        }
        unreachable!()
    }

    /// Returns the noXa key from the pinned root chain and any adopted Olm
    /// pin. A changed noXa key blocks with `account_changed`.
    pub(crate) fn trust(
        &self,
        st: &mut ConsumerState,
        principal: &str,
        device: &str,
    ) -> Result<RatchetTrusted, RatchetError> {
        let mut out = None;
        self.cas_retry(|| {
            out = Some(self.trust_once(st, principal, device)?);
            Ok(())
        })?;
        Ok(out.expect("cas_retry succeeded"))
    }

    fn trust_once(
        &self,
        st: &mut ConsumerState,
        principal: &str,
        device: &str,
    ) -> Result<RatchetTrusted, RatchetError> {
        let mut token = String::new();
        let mut fresh = false;
        if let Some(ref tr) = self.d.trust_reset
            && let Some(t) = tr.trust_reset(principal)?
            && !t.is_empty()
        {
            self.reset_trust_records(st, principal)?;
            token = t;
            fresh = true;
        }
        let key = self.d.device_keys.device_key(principal, device, fresh)?;
        self.check()?;
        let id = ratchet_trust_id(principal, device);
        let rref = Ref::new(TRUST, &id);
        let s = self.read(std::slice::from_ref(&rref))?;
        let (rev, revoked, saved) = read_trust(&s, &id)?;
        let encoded = BASE64_STD.encode(key);
        if rev == 0 || (!revoked && saved.noxa.is_none()) {
            let val = ratchet_json(&RatchetTrustValue {
                principal: principal.to_owned(),
                device: device.to_owned(),
                noxa: Some(encoded),
                pin: None,
                history: Vec::new(),
            });
            self.d.store.set_trust(&s, &id, &val, false)?;
            if !token.is_empty()
                && let Some(ref tr) = self.d.trust_reset
            {
                tr.trust_reset_done(principal, &token)?;
            }
            self.check()?;
            return Ok(RatchetTrusted {
                id,
                key,
                pin: None,
                history: Vec::new(),
            });
        }
        if revoked {
            return Err(rfail("revoked"));
        }
        if saved.noxa.as_deref() != Some(encoded.as_str()) {
            return Err(rfail("account_changed"));
        }
        Ok(RatchetTrusted {
            id,
            key,
            pin: saved.pin,
            history: saved.history,
        })
    }

    /// Advances a cached Olm pin to a peer's `(epoch, identity)` ONLY through a
    /// verified `noxa-olm-reset-v1` chain under the independently trusted noXa
    /// key (`verify_reset_chain`). An older epoch matches only a retained
    /// historical pin within [`RATCHET_HISTORICAL_RECEIVE_WINDOW`], and only
    /// when `receive_only` is `true`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn promote(
        &self,
        a: &AccountAuthority,
        mut t: RatchetTrusted,
        principal: &str,
        device: &str,
        epoch: i64,
        identity: &str,
        receive_only: bool,
    ) -> Result<RatchetTrusted, RatchetError> {
        let Some(ref pin) = t.pin else {
            return Ok(t);
        };
        if pin.epoch == epoch && pin.identity == identity {
            return Ok(t);
        }
        if epoch < pin.epoch {
            let now = self.now_unix();
            for h in &t.history {
                let fresh = h.retired_at > 0
                    && now.saturating_sub(h.retired_at) <= RATCHET_HISTORICAL_RECEIVE_WINDOW;
                if receive_only && fresh && h.pin.epoch == epoch && h.pin.identity == identity {
                    t.pin = Some(h.pin.clone());
                    return Ok(t);
                }
            }
            return Err(rfail("account_changed"));
        }
        if epoch == pin.epoch {
            return Err(rfail("account_changed"));
        }
        let mut out = t.clone();
        self.cas_retry(|| {
            out = self.promote_once(a, t.clone(), principal, device, epoch, identity)?;
            Ok(())
        })?;
        Ok(out)
    }

    fn promote_once(
        &self,
        a: &AccountAuthority,
        mut t: RatchetTrusted,
        principal: &str,
        device: &str,
        epoch: i64,
        identity: &str,
    ) -> Result<RatchetTrusted, RatchetError> {
        let rref = Ref::new(TRUST, &t.id);
        let encoded = BASE64_STD.encode(t.key);
        let s0 = self.read(std::slice::from_ref(&rref))?;
        let (_, revoked, saved0) = read_trust(&s0, &t.id)?;
        if revoked {
            return Err(rfail("revoked"));
        }
        if saved0.noxa.as_deref() != Some(encoded.as_str()) {
            return Err(rfail("account_changed"));
        }
        let Some(from) = saved0.pin else {
            return Err(rfail("account_changed"));
        };
        if from.epoch == epoch && from.identity == identity {
            t.pin = Some(from);
            t.history = saved0.history;
            return Ok(t);
        }
        let mut fetch_err: Option<RatchetError> = None;
        let from_olmdir = ResetPin {
            epoch: from.epoch,
            identity: from.identity.clone(),
            signing: from.signing.clone(),
        };
        let to_olmdir = ResetPin {
            epoch,
            identity: identity.to_owned(),
            signing: String::new(),
        };
        let chain_res = verify_reset_chain(
            &from_olmdir,
            &to_olmdir,
            &t.key,
            &self.d.namespace.server,
            principal,
            device,
            |after| {
                let page: Vec<Reset> = match self.handoff_json(
                    a,
                    OlmAdmissionRequest {
                        action: "reset_chain".to_owned(),
                        target_device: device.to_owned(),
                        after_epoch: after,
                        ..Default::default()
                    },
                ) {
                    Ok(p) => p,
                    Err(err) => {
                        fetch_err = Some(err.clone());
                        return Err(err);
                    }
                };
                if let Err(err) = self.check() {
                    fetch_err = Some(err.clone());
                    return Err(err);
                }
                Ok(page)
            },
        );
        if let Some(err) = fetch_err {
            return Err(err);
        }
        let (pin, passed) = match chain_res {
            Ok(v) => v,
            Err(ChainError::Fetch(err)) => {
                if !err.code().is_empty() {
                    return Err(err);
                }
                return Err(rfail("account_changed"));
            }
            Err(ChainError::Invalid) => return Err(rfail("account_changed")),
        };
        // Commit against the exact pin the chain started from.
        let s = self.read(std::slice::from_ref(&rref))?;
        let (_, revoked, mut saved) = read_trust(&s, &t.id)?;
        if revoked {
            return Err(rfail("revoked"));
        }
        if saved.noxa.as_deref() != Some(encoded.as_str()) || saved.pin.as_ref() != Some(&from) {
            return Err(rfail("conflict"));
        }
        let now = self.now_unix();
        for p in passed {
            saved.history.push(RatchetHistoryPin {
                pin: RatchetPin {
                    epoch: p.epoch,
                    identity: p.identity,
                    signing: p.signing,
                },
                retired_at: now,
            });
        }
        if saved.history.len() > 32 {
            let drain = saved.history.len() - 32;
            saved.history.drain(..drain);
        }
        let next = RatchetPin {
            epoch: pin.epoch,
            identity: pin.identity,
            signing: pin.signing,
        };
        saved.pin = Some(next.clone());
        let val = ratchet_json(&saved);
        self.d.store.set_trust(&s, &t.id, &val, false)?;
        t.pin = Some(next);
        t.history = saved.history;
        self.check()?;
        Ok(t)
    }

    /// Pins an Olm account only from a bundle the caller already verified under
    /// the trusted noXa key.
    pub(crate) fn adopt(
        &self,
        t: RatchetTrusted,
        b: &Bundle,
    ) -> Result<RatchetTrusted, RatchetError> {
        let mut out = t.clone();
        self.cas_retry(|| {
            out = self.adopt_once(t.clone(), b)?;
            Ok(())
        })?;
        Ok(out)
    }

    fn adopt_once(
        &self,
        mut t: RatchetTrusted,
        b: &Bundle,
    ) -> Result<RatchetTrusted, RatchetError> {
        if let Some(ref pin) = t.pin {
            if pin.epoch != b.account_epoch
                || pin.identity != b.identity
                || (!pin.signing.is_empty() && pin.signing != b.signing)
            {
                return Err(rfail("account_changed"));
            }
            return Ok(t);
        }
        let rref = Ref::new(TRUST, &t.id);
        let s = self.read(std::slice::from_ref(&rref))?;
        let (_, revoked, mut saved) = read_trust(&s, &t.id)?;
        if revoked {
            return Err(rfail("revoked"));
        }
        let encoded = BASE64_STD.encode(t.key);
        if saved.noxa.as_deref() != Some(encoded.as_str()) {
            return Err(rfail("account_changed"));
        }
        if let Some(p) = saved.pin {
            if p.epoch != b.account_epoch
                || p.identity != b.identity
                || (!p.signing.is_empty() && p.signing != b.signing)
            {
                return Err(rfail("account_changed"));
            }
            t.pin = Some(p);
            return Ok(t);
        }
        let pin = RatchetPin {
            epoch: b.account_epoch,
            identity: b.identity.clone(),
            signing: b.signing.clone(),
        };
        saved.pin = Some(pin.clone());
        let val = ratchet_json(&saved);
        self.d.store.set_trust(&s, &t.id, &val, false)?;
        t.pin = Some(pin);
        self.check()?;
        Ok(t)
    }

    /// Returns the immutable device-pair session context (never scoped to a
    /// conversation; conversation is bound per message).
    pub(crate) fn session_context(&self, a: &AccountAuthority, t: &Target) -> SessionContext {
        SessionContext {
            local_account_id: a.account_id.clone(),
            local_epoch: a.epoch,
            peer_epoch: t.account_epoch,
            peer_principal: t.principal.clone(),
            peer_device: t.device.clone(),
            peer_identity: t.identity.clone(),
            scope: DEVICE_PAIR_SCOPE.to_owned(),
            protocol: RATCHET_PROTOCOL.to_owned(),
        }
    }

    /// Populates and returns the in-memory device-pair session index.
    pub(crate) fn ensure_session_index(&self, st: &mut ConsumerState) -> Result<(), RatchetError> {
        if st.sessions.is_some() {
            return Ok(());
        }
        let refs = self.refs(SESSION)?;
        let records = self.read_many(&refs)?;
        let mut index = HashMap::new();
        for (rref, r) in records {
            if let Ok(state) = serde_json::from_slice::<SessionState>(&r.data)
                && !state.retired
                && state.context.scope == DEVICE_PAIR_SCOPE
            {
                index.insert(SessionContextKey::from(&state.context), rref.id);
            }
        }
        st.sessions = Some(index);
        Ok(())
    }

    /// Test helper: exposes `trust` directly under `serial`.
    #[doc(hidden)]
    #[allow(clippy::type_complexity)]
    pub fn trust_for_test(
        &self,
        principal: &str,
        device: &str,
    ) -> Result<(String, [u8; 32], Option<(i64, String, String)>, usize), RatchetError> {
        let mut st = self.serial.lock().unwrap_or_else(PoisonError::into_inner);
        let t = self.trust(&mut st, principal, device)?;
        Ok((
            t.id,
            t.key,
            t.pin.map(|p| (p.epoch, p.identity, p.signing)),
            t.history.len(),
        ))
    }

    /// Test helper: adopts a bundle for `(principal, device)` and returns pin info.
    #[doc(hidden)]
    pub fn adopt_for_test(
        &self,
        principal: &str,
        device: &str,
        b: &Bundle,
    ) -> Result<(i64, String, String), RatchetError> {
        let mut st = self.serial.lock().unwrap_or_else(PoisonError::into_inner);
        let t = self.trust(&mut st, principal, device)?;
        let adopted = self.adopt(t, b)?;
        let p = adopted.pin.expect("adopted pin present");
        Ok((p.epoch, p.identity, p.signing))
    }

    /// Test helper: runs `promote` for `(principal, device)` to `(epoch, identity)`.
    #[doc(hidden)]
    pub fn promote_for_test(
        &self,
        a: &AccountAuthority,
        principal: &str,
        device: &str,
        epoch: i64,
        identity: &str,
        receive_only: bool,
    ) -> Result<(i64, String, String, usize), RatchetError> {
        let mut st = self.serial.lock().unwrap_or_else(PoisonError::into_inner);
        let t = self.trust(&mut st, principal, device)?;
        let promoted = self.promote(a, t, principal, device, epoch, identity, receive_only)?;
        let p = promoted.pin.expect("promoted pin present");
        Ok((p.epoch, p.identity, p.signing, promoted.history.len()))
    }
}
