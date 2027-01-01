//! Durable Olm receive path, delivery paging & quarantine, archive history
//! replay, trust reset & device revocation, and retired-control cleanup (port
//! of `client/ratchet_receive.go`).

use std::collections::HashMap;
use std::sync::PoisonError;
use std::time::{Duration, Instant};

use noxa_admission::{
    Copy as AdmissionCopy, Manifest, Target, check_envelope, control_archive_body,
    expected_binding, open_payload,
};
use noxa_e2ee_durable::{
    ACCOUNT, AccountAuthority, INBOX, LOGICAL, MAX_NAMESPACE_BYTES, MAX_RECORDS, OBLIGATION,
    OTKObligation, OUTBOX, OutboundRecord, ReceiveCandidate, Ref, SESSION, TRUST, session_ref,
};
use noxa_e2ee_ratchet::{Envelope, OP_DECRYPT, OP_INBOUND, Request};
use noxa_netproto::OlmAdmissionRequest;
use noxa_olmdir::{Bundle, valid_text};
use serde::Deserialize;
use serde_json::value::RawValue;
use sha2::{Digest as _, Sha256};
use tracing::{info, warn};
use zeroize::{Zeroize as _, Zeroizing};

use super::consumer::{
    ConsumerState, MAX_QUARANTINE_ENTRIES, MAX_RECEIVE_LOGGED, RATCHET_PROTOCOL,
    RATCHET_RETIRE_WIN, RatchetConsumer, RatchetError, RatchetLogical, RatchetQuarantine,
    RatchetRecord, RatchetTransport, RatchetTrustValue, SessionContextKey, bounded_set_insert,
    ratchet_body_sent_at, ratchet_deterministic, ratchet_initial_one_time_key, ratchet_json,
    ratchet_latest_attempts, ratchet_receive_disposition, ratchet_round_start,
    ratchet_semantic_key, ratchet_valid_delivery_id, rfail,
};
use super::control::ratchet_control_disposition;
use super::send::{ratchet_attempt_seq, ratchet_resolve_order};
use super::trust::{ratchet_trust_id, read_session, read_trust};
use super::wire::{
    OlmTrustExpectation, WireCopy, WireManifest, bytes_b64, log_code, verify_olm_bundle_evidence,
};

#[derive(Default, Deserialize)]
struct RatchetDeliveryWire {
    #[serde(default)]
    source_bundle: Option<Bundle>,
    #[serde(default)]
    target_bundle: Option<Bundle>,
    #[serde(default)]
    id: String,
    #[serde(default)]
    digest: String,
    #[serde(default)]
    manifest: Option<WireManifest>,
    #[serde(default)]
    copy: Option<WireCopy>,
}

struct RatchetDelivery {
    source_bundle: Option<Bundle>,
    target_bundle: Option<Bundle>,
    id: String,
    digest: String,
    manifest: Option<Manifest>,
    copy: Option<AdmissionCopy>,
}

/// How often everything that waits is asked for, see [`RatchetConsumer::poll`].
const FULL_ROUND: Duration = Duration::from_secs(600);

impl From<RatchetDeliveryWire> for RatchetDelivery {
    fn from(w: RatchetDeliveryWire) -> Self {
        Self {
            source_bundle: w.source_bundle,
            target_bundle: w.target_bundle,
            id: w.id,
            digest: w.digest,
            manifest: w.manifest.map(Into::into),
            copy: w.copy.map(Into::into),
        }
    }
}

/// Computes lowercase hex SHA-256 of compact envelope bytes.
#[must_use]
pub fn ratchet_envelope_digest(envelope: &[u8]) -> String {
    hex::encode(Sha256::digest(envelope))
}

/// Compacts JSON bytes (falling back to the original bytes on invalid JSON).
#[must_use]
pub fn compact_json(raw: &[u8]) -> Vec<u8> {
    noxa_gocompat_json::compact(raw, 1, false).unwrap_or_else(|_| raw.to_vec())
}

impl RatchetConsumer {
    /// Replays every authoritative archive entry (inbox receipts and the latest
    /// attempt per own logical ID, excluding controls) ordered by `sent_at`.
    /// Requires no network readiness.
    pub fn history(&self) -> Result<Vec<RatchetRecord>, RatchetError> {
        let _st = self.serial.lock().unwrap_or_else(PoisonError::into_inner);
        self.check()?;
        let mut out: Vec<RatchetRecord> = Vec::new();
        let inbox_refs = self.refs(INBOX)?;
        let inbox = self.read_many(&inbox_refs)?;
        for r in inbox.values() {
            #[derive(Deserialize)]
            struct SavedInbox {
                #[serde(default, with = "bytes_b64")]
                archive: Vec<u8>,
            }
            if let Ok(saved) = serde_json::from_slice::<SavedInbox>(&r.data)
                && let Ok(rec) = serde_json::from_slice::<RatchetRecord>(&saved.archive)
                && rec.purpose != "control"
            {
                out.push(rec);
            }
        }
        let outbox_refs = self.refs(OUTBOX)?;
        let outbox = self.read_many(&outbox_refs)?;
        let mut records: HashMap<String, RatchetRecord> = HashMap::new();
        let mut ids: Vec<String> = Vec::new();
        for (rref, r) in outbox {
            let Ok(op) = serde_json::from_slice::<OutboundRecord>(&r.data) else {
                continue;
            };
            if op.attempt.is_none() {
                continue;
            }
            let Ok(mut rec) = serde_json::from_slice::<RatchetRecord>(&op.archive) else {
                continue;
            };
            if rec.purpose == "control" {
                continue;
            }
            rec.transport = RatchetTransport {
                attempt: rref.id.clone(),
                ..Default::default()
            };
            rec.status = "pending".to_owned();
            if let Some(rcpt) = op.receipt {
                rec.transport.message = rcpt.message_id;
                rec.status = rcpt.state;
                rec.reason = rcpt.reason;
            }
            ids.push(rref.id.clone());
            records.insert(rref.id, rec);
        }
        let latest_ids = ratchet_latest_attempts(&ids, |id| {
            records
                .get(id)
                .map(|r| r.logical_id.clone())
                .unwrap_or_default()
        });
        for id in latest_ids {
            if let Some(rec) = records.remove(&id) {
                out.push(rec);
            }
        }
        out.sort_by(|a, b| a.sent_at.total_cmp(&b.sent_at));
        Ok(out)
    }

    /// Fetches the pending deliveries, then resolves recent committed attempts:
    /// the voice keys of others do not wait for our own unfinished sends.
    /// Unreadable copies are quarantined (never ACKed); returns the current
    /// placeholder list.
    pub fn drain(&self) -> Result<Vec<RatchetQuarantine>, RatchetError> {
        self.round(|st, a| {
            st.round_start.clear();
            self.fetch(st, a).map(drop)
        })
    }

    /// Like [`Self::drain`], but mostly asks only for what is new: copies that
    /// cannot be read wait on the server for weeks. `rung` says that the server
    /// announced something. If nothing new is found then, or after ten minutes,
    /// everything is asked for, so that no order of the IDs can hide a message.
    pub fn poll(&self, rung: bool) -> Result<Vec<RatchetQuarantine>, RatchetError> {
        self.round(|st, a| {
            if st.full_round_at.is_none_or(|at| at.elapsed() >= FULL_ROUND) {
                st.round_start.clear();
            }
            let partial = !st.round_start.is_empty();
            let found = self.fetch(st, a)?;
            if rung && partial && !found {
                st.round_start.clear();
                self.fetch(st, a)?;
            }
            Ok(())
        })
    }

    fn round(
        &self,
        fetch: impl FnOnce(&mut ConsumerState, &AccountAuthority) -> Result<(), RatchetError>,
    ) -> Result<Vec<RatchetQuarantine>, RatchetError> {
        let _turn = self.turns.fetch();
        let mut st = self.serial.lock().unwrap_or_else(PoisonError::into_inner);
        self.check()?;
        self.ensure_ready(&mut st)?;
        let a = self.authority()?;
        let fetched = fetch(&mut st, &a);
        if let Err(err) = &fetched
            && err.code() == "fenced"
        {
            return fetched.map(|()| Vec::new());
        }
        self.settle_unfinished(&mut st, &a)?;
        fetched.map(|()| Self::quarantine_list(&st))
    }

    fn settle_unfinished(
        &self,
        st: &mut ConsumerState,
        a: &AccountAuthority,
    ) -> Result<(), RatchetError> {
        let outbox_refs = self.refs(OUTBOX)?;
        let prefix = format!("{}:", a.epoch);
        let mut unretired: Vec<String> = Vec::new();
        for r in outbox_refs {
            if r.id.starts_with(&prefix)
                && !a.retired.has(ratchet_attempt_seq(&r.id))
                && !st.retired.contains(&r.id)
            {
                unretired.push(r.id);
            }
        }
        for id in ratchet_resolve_order(&unretired, RATCHET_RETIRE_WIN) {
            if let Err(err) = self.resolve(st, &id, a, true) {
                if err.code() == "fenced" {
                    return Err(err);
                }
                if err.committed.is_none() {
                    warn!(attempt = %id, error = %err, "ratchet: attempt not resolved");
                }
            }
        }
        Ok(())
    }

    /// Pages pending deliveries: durable receive commit, projection, exact
    /// `receive_ack`. Starts at `round_start` and moves it on, but never past a
    /// delivery that must be tried again. Returns whether anything
    /// new was settled.
    fn fetch(&self, st: &mut ConsumerState, a: &AccountAuthority) -> Result<bool, RatchetError> {
        // Until this round ends well, the next one asks for everything.
        let mut after = std::mem::take(&mut st.round_start);
        let started = after.clone();
        let mut next_start = after.clone();
        let (mut found, mut all_settled) = (false, true);
        for _ in 0..4096 {
            #[derive(Deserialize)]
            struct DeliveryPage {
                #[serde(default)]
                deliveries: Option<Vec<Box<RawValue>>>,
                #[serde(default)]
                after: String,
                #[serde(default)]
                has_more: bool,
            }
            let page: DeliveryPage = self.handoff_json(
                a,
                OlmAdmissionRequest {
                    action: "deliveries".to_owned(),
                    after: after.clone(),
                    ..Default::default()
                },
            )?;
            let Some(deliveries) = page.deliveries else {
                return Err(rfail("invalid"));
            };
            for (i, raw) in deliveries.into_iter().enumerate() {
                let d: RatchetDelivery = serde_json::from_str::<RatchetDeliveryWire>(raw.get())
                    .map(Into::into)
                    .unwrap_or_else(|_| RatchetDelivery {
                        source_bundle: None,
                        target_bundle: None,
                        id: String::new(),
                        digest: String::new(),
                        manifest: None,
                        copy: None,
                    });
                let qid = if ratchet_valid_delivery_id(&d.id) {
                    d.id.clone()
                } else if !started.is_empty() {
                    // Its local name depends on where the round started.
                    all_settled = false;
                    continue;
                } else {
                    format!("malformed:{after}:{i}")
                };
                let start = ratchet_round_start(&qid);
                if st.quarantined.contains_key(&qid) || st.quarantined_controls.contains_key(&qid) {
                    if all_settled {
                        next_start = start.unwrap_or(next_start);
                    }
                    continue;
                }
                match self.receive(st, &d, a) {
                    Ok(()) => {
                        Self::unquarantine(st, &qid);
                    }
                    Err(err) => {
                        self.note_store_full(st, &err);
                        if err.code() == "fenced" || err.after_commit {
                            return Err(err);
                        }
                        let code = err.code().to_owned();
                        let mut committed_elsewhere = false;
                        if qid == d.id && (code == "lost_key" || code == "unauthenticated") {
                            let iref = Ref::new(INBOX, &qid);
                            if let Ok(s) = self.d.store.read(std::slice::from_ref(&iref)) {
                                committed_elsewhere =
                                    s.records.get(&iref).is_some_and(|r| r.revision > 0);
                            }
                        }
                        let disposition = ratchet_receive_disposition(&code, committed_elsewhere);
                        let log_key = format!("{disposition}:{code}");
                        if disposition != "skip" && !st.receive_logged.contains(&log_key) {
                            bounded_set_insert(&mut st.receive_logged, log_key, MAX_RECEIVE_LOGGED);
                            let purpose =
                                if d.manifest.as_ref().is_some_and(|m| m.purpose == "control") {
                                    "key control"
                                } else {
                                    "message"
                                };
                            warn!(
                                purpose,
                                code = log_code(&code),
                                disposition,
                                "ratchet: copy was not received"
                            );
                        }
                        if disposition != "quarantine" {
                            all_settled = false;
                            continue;
                        }
                        let mut q = RatchetQuarantine {
                            id: qid.clone(),
                            sender: String::new(),
                            code,
                            scope: String::new(),
                            peer: String::new(),
                            conversation: String::new(),
                            seen_at: self.now_unix_secs_f64(),
                        };
                        if let Some(ref m) = d.manifest {
                            // About when it was sent, so that its line stays in
                            // place: a client gives an attempt this long.
                            let sent_at = m.deadline.saturating_sub(self.d.attempt_ttl) as f64;
                            if sent_at > 0.0 {
                                q.seen_at = q.seen_at.min(sent_at);
                            }
                            q.sender = m.sender.clone();
                            q.scope = m.scope.clone();
                            match m.scope.as_str() {
                                "direct" => {
                                    q.peer = if m.sender == self.d.namespace.principal {
                                        m.peer.clone()
                                    } else {
                                        m.sender.clone()
                                    };
                                }
                                "group" => {
                                    q.conversation = m.conversation.clone();
                                }
                                _ => {}
                            }
                        }
                        if d.manifest.as_ref().is_some_and(|m| m.purpose == "control") {
                            if !st.quarantined_controls.contains_key(&qid) {
                                while st.quarantined_controls.len() >= MAX_QUARANTINE_ENTRIES {
                                    let Some(oldest) = st.qcontrol_order.pop_front() else {
                                        break;
                                    };
                                    st.quarantined_controls.remove(&oldest);
                                }
                                st.quarantined_controls.insert(qid.clone(), q.sender);
                                st.qcontrol_order.push_back(qid);
                            }
                        } else if !st.quarantined.contains_key(&qid) {
                            while st.quarantined.len() >= MAX_QUARANTINE_ENTRIES {
                                let Some(oldest) = st.qorder.pop_front() else {
                                    break;
                                };
                                st.quarantined.remove(&oldest);
                            }
                            st.quarantined.insert(qid.clone(), q);
                            st.qorder.push_back(qid);
                        }
                    }
                }
                found = true;
                if all_settled {
                    next_start = start.unwrap_or(next_start);
                }
            }
            if !page.has_more {
                if started.is_empty() {
                    st.full_round_at = Some(Instant::now());
                }
                st.round_start = next_start;
                return Ok(found);
            }
            if page.after.is_empty() || page.after == after {
                return Err(rfail("invalid"));
            }
            after = page.after;
        }
        Err(rfail("exhausted"))
    }

    fn unquarantine(st: &mut ConsumerState, id: &str) {
        if st.quarantined.remove(id).is_some()
            && let Some(pos) = st.qorder.iter().position(|q| q == id)
        {
            st.qorder.remove(pos);
        }
        if st.quarantined_controls.remove(id).is_some()
            && let Some(pos) = st.qcontrol_order.iter().position(|q| q == id)
        {
            st.qcontrol_order.remove(pos);
        }
    }

    fn quarantine_list(st: &ConsumerState) -> Vec<RatchetQuarantine> {
        st.qorder
            .iter()
            .filter_map(|id| st.quarantined.get(id).cloned())
            .collect()
    }

    /// Drops `principal`'s noXa/Olm pins after the user explicitly confirmed a
    /// changed contact identity (`resetTrust`).
    pub fn reset_trust(&self, principal: &str) -> Result<(), RatchetError> {
        let mut st = self.serial.lock().unwrap_or_else(PoisonError::into_inner);
        self.check()?;
        self.reset_trust_records(&mut st, principal)
    }

    /// Durably records that `principal`'s `device` is revoked. A revoked trust
    /// record can never be re-pinned or un-revoked by `reset_trust`.
    pub fn revoke_device(&self, principal: &str, device: &str) -> Result<(), RatchetError> {
        if principal.is_empty() || device.is_empty() {
            return Err(rfail("invalid"));
        }
        let id = ratchet_trust_id(principal, device);
        let rref = Ref::new(TRUST, &id);
        self.cas_retry(|| {
            let s = self.read(std::slice::from_ref(&rref))?;
            let saved = match read_trust(&s, &id) {
                Ok((_, true, _)) => return Ok(()),
                Ok((rev, false, v)) if rev > 0 => v,
                _ => RatchetTrustValue {
                    principal: principal.to_owned(),
                    device: device.to_owned(),
                    noxa: None,
                    pin: None,
                    history: Vec::new(),
                },
            };
            let val = ratchet_json(&saved);
            self.d.store.set_trust(&s, &id, &val, true)?;
            Ok(())
        })
    }

    pub(crate) fn reset_trust_records(
        &self,
        st: &mut ConsumerState,
        principal: &str,
    ) -> Result<(), RatchetError> {
        let refs = self.refs(TRUST)?;
        for rref in refs {
            let Ok(parsed) = serde_json::from_str::<Vec<String>>(&rref.id) else {
                continue;
            };
            if parsed.len() != 2 || parsed[0] != principal {
                continue;
            }
            let s = self.read(std::slice::from_ref(&rref))?;
            let Ok((_, revoked, mut saved)) = read_trust(&s, &rref.id) else {
                continue;
            };
            if revoked {
                continue;
            }
            saved.noxa = None;
            saved.pin = None;
            let val = ratchet_json(&saved);
            self.d.store.set_trust(&s, &rref.id, &val, false)?;
        }
        let to_unquarantine: Vec<String> = st
            .quarantined
            .iter()
            .filter(|(_, q)| q.sender == principal)
            .map(|(id, _)| id.clone())
            .chain(
                st.quarantined_controls
                    .iter()
                    .filter(|(_, sender)| sender.as_str() == principal)
                    .map(|(id, _)| id.clone()),
            )
            .collect();
        // They are tried again, wherever they stand in the queue.
        st.round_start.clear();
        for id in to_unquarantine {
            Self::unquarantine(st, &id);
        }
        Ok(())
    }

    fn receive(
        &self,
        st: &mut ConsumerState,
        d: &RatchetDelivery,
        a: &AccountAuthority,
    ) -> Result<(), RatchetError> {
        let (Some(m), Some(cp), Some(source_bundle), Some(target_bundle)) = (
            d.manifest.as_ref(),
            d.copy.as_ref(),
            d.source_bundle.as_ref(),
            d.target_bundle.as_ref(),
        ) else {
            return Err(rfail("invalid"));
        };
        if m.validate().is_err() || !ratchet_valid_delivery_id(&d.id) {
            return Err(rfail("invalid"));
        }
        let ns = &self.d.namespace;
        if m.server != ns.server
            || cp.principal != ns.principal
            || cp.device != ns.device
            || cp.account_epoch != a.epoch
        {
            return Err(rfail("fenced_copy"));
        }
        if check_envelope(m, cp).is_err() {
            return Err(rfail("invalid"));
        }
        let envelope = compact_json(cp.envelope.as_deref().unwrap_or_default());
        let iref = Ref::new(INBOX, &d.id);
        let s = self.read(std::slice::from_ref(&iref))?;
        let record: RatchetRecord;
        let is_new: bool;
        if let Some(saved) = s.records.get(&iref)
            && saved.revision > 0
        {
            #[derive(Deserialize)]
            struct PriorInbox {
                #[serde(default)]
                digest: String,
                #[serde(default, with = "bytes_b64")]
                archive: Vec<u8>,
            }
            let prior: PriorInbox =
                serde_json::from_slice(&saved.data).map_err(|_| rfail("corrupt"))?;
            record = serde_json::from_slice(&prior.archive).map_err(|_| rfail("corrupt"))?;
            if prior.digest != ratchet_envelope_digest(&envelope) {
                return Err(rfail("digest_mismatch"));
            }
            is_new = false;
        } else {
            let own = m
                .targets
                .iter()
                .find(|t| t.device == cp.device && t.principal == cp.principal);
            let source = m
                .targets
                .iter()
                .find(|t| t.device == m.device && t.principal == m.sender && t.local);
            let Some(own) = own else {
                return Err(rfail("fenced_copy"));
            };
            if own.local
                || own.identity != st.identity
                || own.account_epoch != a.epoch
                || target_bundle.identity != st.identity
                || target_bundle.account_epoch != a.epoch
            {
                return Err(rfail("fenced_copy"));
            }
            let Some(source) = source else {
                return Err(rfail("invalid"));
            };
            if source.account_epoch != m.account_epoch {
                return Err(rfail("invalid"));
            }
            let mut trusted = self.trust(st, &m.sender, &m.device)?;
            trusted = self.promote(
                a,
                trusted,
                &m.sender,
                &m.device,
                m.account_epoch,
                &source_bundle.identity,
                true,
            )?;
            let expected = trusted
                .pin
                .as_ref()
                .map_or(source_bundle.identity.as_str(), |p| p.identity.as_str());
            verify_olm_bundle_evidence(
                source_bundle,
                &OlmTrustExpectation {
                    signing_key: trusted.key.to_vec(),
                    server: m.server.clone(),
                    principal: m.sender.clone(),
                    device: m.device.clone(),
                    account_epoch: m.account_epoch,
                    identity: expected.to_owned(),
                },
            )
            .map_err(|e| RatchetError::wrapped("invalid_evidence", e.to_string()))?;
            if source_bundle.identity != source.identity {
                return Err(rfail("invalid"));
            }
            trusted = self.adopt(trusted, source_bundle)?;
            let pinned_id = trusted
                .pin
                .as_ref()
                .ok_or_else(|| rfail("invalid"))?
                .identity
                .clone();
            let peer = Target {
                principal: m.sender.clone(),
                device: m.device.clone(),
                account_epoch: m.account_epoch,
                identity: pinned_id,
                local: false,
            };
            let mine = Target {
                principal: cp.principal.clone(),
                device: cp.device.clone(),
                account_epoch: cp.account_epoch,
                identity: String::new(),
                local: false,
            };
            let binding = expected_binding(m, &mine);
            let context = self.session_context(a, &peer);
            let sid = session_ref(&cp.session_id);
            let sref = Ref::new(SESSION, &sid);
            let account_ref = Ref::new(ACCOUNT, &a.account_id);
            let mut refs = vec![
                Ref::new(TRUST, &trusted.id),
                sref.clone(),
                iref.clone(),
                account_ref.clone(),
            ];
            let mut consumed = String::new();
            let probe = self.read(std::slice::from_ref(&sref))?;
            let env: Envelope = serde_json::from_slice(&envelope).map_err(|_| rfail("invalid"))?;
            let probe_rev = probe.records.get(&sref).map_or(0, |r| r.revision);
            if probe_rev == 0 {
                #[derive(Deserialize)]
                struct OlmMsgHead {
                    #[serde(default, rename = "type")]
                    msg_type: i32,
                    #[serde(default)]
                    body: String,
                }
                let msg_bytes = env.message.as_deref().unwrap_or_default();
                let msg: OlmMsgHead =
                    serde_json::from_slice(msg_bytes).map_err(|_| rfail("lost_key"))?;
                if msg.msg_type != 0 {
                    return Err(rfail("lost_key"));
                }
                let otk = ratchet_initial_one_time_key(&msg.body)?;
                let ob_refs = self.refs(OBLIGATION)?;
                let obligations = self.read_many(&ob_refs)?;
                for ob_ref in &ob_refs {
                    if let Some(rec) = obligations.get(ob_ref)
                        && let Ok(o) = serde_json::from_slice::<OTKObligation>(&rec.data)
                        && o.account_id == a.account_id
                        && o.public_key == otk
                        && !o.closed
                        && !o.consumed
                    {
                        consumed = ob_ref.id.clone();
                        break;
                    }
                }
                if consumed.is_empty() {
                    return Err(rfail("lost_key"));
                }
                refs.push(Ref::new(OBLIGATION, &consumed));
            }
            let s = self.read(&refs)?;
            let (sess_st, exists) = read_session(&s, &sid)?;
            let result = if exists {
                if !consumed.is_empty() {
                    return Err(rfail("conflict"));
                }
                if sess_st.context.scope != noxa_e2ee_durable::DEVICE_PAIR_SCOPE {
                    return Err(rfail("legacy_session"));
                }
                if sess_st.context != context {
                    return Err(rfail("session_mismatch"));
                }
                let snap_str = String::from_utf8(sess_st.snapshot).map_err(|_| rfail("corrupt"))?;
                ratchet_deterministic("unauthenticated", || {
                    let mut req = Request::new(OP_DECRYPT, Vec::new());
                    req.session = snap_str;
                    req.binding = Some(binding.clone());
                    req.envelope = Some(env.clone());
                    self.core_apply(req)
                })?
            } else {
                if consumed.is_empty() {
                    return Err(rfail("conflict"));
                }
                let acct_str = std::str::from_utf8(
                    s.records
                        .get(&account_ref)
                        .map(|r| r.data.as_slice())
                        .unwrap_or_default(),
                )
                .map_err(|_| rfail("corrupt"))?
                .to_owned();
                let res = ratchet_deterministic("unauthenticated", || {
                    let mut req = Request::new(OP_INBOUND, Vec::new());
                    req.account = acct_str;
                    req.peer_identity = peer.identity.clone();
                    req.binding = Some(binding.clone());
                    req.envelope = Some(env.clone());
                    self.core_apply(req)
                })?;
                if session_ref(&res.session_id) != sid {
                    return Err(rfail("invalid"));
                }
                res
            };
            let body = Zeroizing::new(ratchet_deterministic("invalid", || {
                open_payload(m, &mine, result.plaintext.as_bytes())
                    .map_err(|e| RatchetError::uncoded(e.to_string()))
            })?);
            let is_self = m.sender == ns.principal;
            let mut rec = RatchetRecord {
                protocol: RATCHET_PROTOCOL.to_owned(),
                provenance: "authenticated".to_owned(),
                sender: m.sender.clone(),
                sender_device: m.device.clone(),
                logical_id: m.logical_id.clone(),
                key: ratchet_semantic_key(&m.sender, &m.logical_id),
                scope: m.scope.clone(),
                peer: if m.scope == "direct" {
                    if is_self {
                        m.peer.clone()
                    } else {
                        m.sender.clone()
                    }
                } else {
                    String::new()
                },
                conversation: if m.scope == "group" {
                    m.conversation.clone()
                } else {
                    String::new()
                },
                purpose: m.purpose.clone(),
                device: String::new(),
                reference: m.reference.clone(),
                reference_key: if !m.reference.is_empty() {
                    ratchet_semantic_key(&m.sender, &m.reference)
                } else {
                    String::new()
                },
                body: body.to_vec(),
                sent_at: ratchet_body_sent_at(&body, self.now_unix_secs_f64()),
                stored_at: self.now_unix_secs_f64(),
                is_self,
                copied: is_self,
                transport: RatchetTransport {
                    delivery: d.id.clone(),
                    ..Default::default()
                },
                status: String::new(),
                reason: String::new(),
            };
            if m.purpose == "control" {
                rec.device = cp.device.clone();
                rec.status = ratchet_control_disposition(&body, self.now_unix()).to_owned();
                rec.sent_at = self.now_unix_secs_f64();
                if rec.status != "delivered" {
                    rec.body.zeroize();
                }
            }
            let mut archived = rec.clone();
            if m.purpose == "control" {
                archived.body = control_archive_body(&rec.body).unwrap_or_default();
            }
            let mut candidate = ReceiveCandidate {
                account_id: a.account_id.clone(),
                session_id: sid.clone(),
                trust_id: trusted.id.clone(),
                session: result.session.as_bytes().to_vec(),
                account: Vec::new(),
                archive: ratchet_json(&archived),
                envelope,
                consumed_otk: String::new(),
                context: context.clone(),
            };
            if !consumed.is_empty() {
                candidate.account = result.account.as_bytes().to_vec();
                candidate.consumed_otk = consumed;
            }
            self.d.store.commit_receive(&s, &d.id, &candidate)?;
            self.check()?;
            if let Some(ref mut idx) = st.sessions {
                idx.insert(SessionContextKey::from(&context), sid);
            }
            record = rec;
            is_new = true;
        }

        self.emit(st, record.clone(), is_new)?;
        if let Err(mut err) = self.handoff_void(
            a,
            OlmAdmissionRequest {
                action: "receive_ack".to_owned(),
                delivery_id: d.id.clone(),
                digest: d.digest.clone(),
                ..Default::default()
            },
        ) {
            err.after_commit = true;
            return Err(err);
        }
        if record.purpose == "control" {
            let forget_err = self
                .read(&[])
                .and_then(|s| self.d.store.forget_received(&s, &d.id).map_err(Into::into));
            if let Err(err) = forget_err {
                let code = err.code().to_owned();
                let key = format!("forget:{code}");
                if !st.receive_logged.contains(&key) {
                    bounded_set_insert(&mut st.receive_logged, key, MAX_RECEIVE_LOGGED);
                    warn!(
                        code = log_code(&code),
                        "ratchet: received key record was not freed"
                    );
                }
            }
        }
        Ok(())
    }

    /// Frees retired control attempts and logs current store usage.
    pub fn forget_retired_controls(&self) {
        let _st = self.serial.lock().unwrap_or_else(PoisonError::into_inner);
        let mut freed = 0usize;
        let mut after = String::new();
        loop {
            let s = match self.read(&[]) {
                Ok(s) => s,
                Err(err) => {
                    warn!(
                        code = log_code(err.code()),
                        "ratchet: secure store not readable"
                    );
                    return;
                }
            };
            match self.d.store.forget_retired_controls(s.fence, &after, 256) {
                Ok((n, next)) => {
                    freed = freed.saturating_add(n);
                    if next.is_empty() {
                        break;
                    }
                    after = next;
                }
                Err(err) => {
                    let re: RatchetError = err.into();
                    warn!(
                        code = log_code(re.code()),
                        "ratchet: finished key records not freed"
                    );
                    break;
                }
            }
        }
        if let Ok((count, size)) = self.d.store.usage() {
            info!(
                count,
                max_records = MAX_RECORDS,
                mib = size >> 20,
                max_mib = MAX_NAMESPACE_BYTES >> 20,
                freed,
                "ratchet: secure store usage"
            );
        }
    }

    /// Returns the committed state of `logical_id` (`""` when never committed):
    /// `pending`, `accepted`, `rejected`, or `aborted`.
    pub fn logical_state(&self, logical_id: &str) -> Result<String, RatchetError> {
        let _st = self.serial.lock().unwrap_or_else(PoisonError::into_inner);
        if !valid_text(logical_id) {
            return Err(rfail("invalid"));
        }
        let rref = Ref::new(LOGICAL, logical_id);
        let s = self.read(std::slice::from_ref(&rref))?;
        let Some(r) = s.records.get(&rref) else {
            return Ok(String::new());
        };
        if r.revision == 0 {
            return Ok(String::new());
        }
        let l: RatchetLogical = serde_json::from_slice(&r.data).map_err(|_| rfail("corrupt"))?;
        Ok(l.state)
    }

    /// Test helper: exposes `reset_trust_records` directly.
    #[doc(hidden)]
    pub fn reset_trust_records_for_test(&self, principal: &str) -> Result<(), RatchetError> {
        let mut st = self.serial.lock().unwrap_or_else(PoisonError::into_inner);
        self.reset_trust_records(&mut st, principal)
    }
}
