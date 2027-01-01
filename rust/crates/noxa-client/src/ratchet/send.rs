//! Durable Olm send orchestration: snapshot, claim reuse/reservation,
//! multi-device fan-out sealing, atomic `CommitAttempt`, status/begin/put_part/
//! finalize/abort settlement, and receipt retirement (port of
//! `client/ratchet_send.go`).

use std::collections::HashSet;
use std::sync::{Arc, PoisonError, Weak};

use noxa_admission::{
    Copy as AdmissionCopy, MAX_CONTROL_TTL, Manifest, Receipt, Roster, Target,
    VERSION as ADMISSION_VERSION, control_archive_body, expected_binding, freeze, seal_payload,
    validate_control_send,
};
use noxa_e2ee_durable::{
    ACCOUNT, AccountAuthority, CLAIM, LOGICAL, OUTBOX, OutboundRecord, Record, Ref, SESSION,
    SendCandidate, SessionClaim, SessionContext, TRUST, attempt_id, session_ref,
};
use noxa_e2ee_ratchet::{Binding, OP_ENCRYPT, OP_OUTBOUND, Request};
use noxa_netproto::{OlmAdmissionRequest, OlmDirectoryRequest};
use noxa_olmdir::valid_text;
use serde::Deserialize;
use sha2::{Digest as _, Sha256};
use tracing::warn;

use super::consumer::{
    ConsumerState, MAX_CLAIMS_CACHE, MAX_RETIRED_CACHE, MAX_SKEWED_CACHE, RATCHET_DEADLINE_MARGIN,
    RATCHET_LOCAL_RETRY, RATCHET_PROTOCOL, RatchetConsumer, RatchetError, RatchetIntent,
    RatchetKeptClaim, RatchetLogical, RatchetOutcome, RatchetRecord, RatchetTransport,
    RatchetTrusted, SessionContextKey, bounded_map_insert, bounded_set_insert,
    ratchet_body_sent_at, ratchet_check_fanout, ratchet_claim_error, ratchet_detail, ratchet_json,
    ratchet_semantic_key, ratchet_short_id, rfail, with_committed,
};
use super::trust::read_session;
use super::wire::{
    OlmTrustExpectation, WireRoster, WireTarget, bytes_b64, decode_directory_request_json,
    decode_receipt_json, encode_directory_request_json, new_client_msg_id, null_as_empty_vec,
    ratchet_body_disappearing, verify_reserved_claim,
};

/// Window (seconds) of one deterministic claim ID (`ratchetClaimBucket`).
pub const RATCHET_CLAIM_BUCKET: i64 = 1800;
/// Number of deterministic claim slots per window (`ratchetClaimSlots`).
pub const RATCHET_CLAIM_SLOTS: usize = 4;

#[derive(Deserialize)]
struct RatchetRosterWire {
    #[serde(default)]
    revision: i64,
    #[serde(default)]
    epoch: i64,
    #[serde(default, deserialize_with = "null_as_empty_vec")]
    rosters: Vec<WireRoster>,
    #[serde(default, deserialize_with = "null_as_empty_vec")]
    targets: Vec<WireTarget>,
}

struct RatchetPlan {
    t: Target,
    trusted: RatchetTrusted,
    binding: Binding,
    context: SessionContext,
    prior: String,
    claim: Option<RatchetKeptClaim>,
    claim_key: String,
    pending_claim: Option<SessionClaim>,
    replaces: String,
}

/// Deterministic claim reservation ID for one `(scope, bucket, slot)`.
#[must_use]
pub fn ratchet_claim_id(scope: &str, bucket: i64, slot: usize) -> String {
    let sum = Sha256::digest(scope.as_bytes());
    format!("claim:{}:{bucket}:{slot}", hex::encode(&sum[..16]))
}

/// Decodes a durable claim reservation made by this account for `t` under
/// `trust_id` (`ratchetSavedClaim`).
pub(crate) fn ratchet_saved_claim(
    r: &Record,
    a: &AccountAuthority,
    trust_id: &str,
    t: &Target,
) -> Option<OlmDirectoryRequest> {
    if r.revision == 0 {
        return None;
    }
    #[derive(Deserialize)]
    struct SavedClaimWire {
        #[serde(default, rename = "AccountID")]
        account_id: String,
        #[serde(default, rename = "AccountEpoch")]
        account_epoch: i64,
        #[serde(default, rename = "TrustID")]
        trust_id: String,
        #[serde(default, rename = "Request", with = "bytes_b64")]
        request: Vec<u8>,
    }
    let saved: SavedClaimWire = serde_json::from_slice(&r.data).ok()?;
    let request = decode_directory_request_json(&saved.request).ok()?;
    let ok = saved.account_id == a.account_id
        && saved.account_epoch == a.epoch
        && saved.trust_id == trust_id
        && request.action == "claim"
        && request.principal == t.principal
        && request.device_id == t.device
        && request.account_epoch == a.epoch;
    ok.then_some(request)
}

/// Reports whether a receipt state is terminal (`accepted`, `rejected`, or
/// `aborted`).
#[must_use]
pub fn ratchet_terminal(state: &str) -> bool {
    matches!(state, "accepted" | "rejected" | "aborted")
}

/// Extracts the numeric sequence part of `"<epoch>:<seq>"`.
#[must_use]
pub fn ratchet_attempt_seq(id: &str) -> i64 {
    id.split_once(':')
        .and_then(|(_, s)| s.parse::<i64>().ok())
        .unwrap_or(0)
}

/// Picks the unretired committed attempts one drain resolves: the oldest
/// `window` first (keeping the retired-through watermark moving) plus the
/// newest `window`, in sequence order without duplicates.
#[must_use]
pub fn ratchet_resolve_order(ids: &[String], window: usize) -> Vec<String> {
    let mut sorted = ids.to_vec();
    sorted.sort_by_key(|id| ratchet_attempt_seq(id));
    let double = window.saturating_mul(2);
    if sorted.len() <= double {
        return sorted;
    }
    let mut out = Vec::with_capacity(double);
    out.extend_from_slice(&sorted[..window]);
    out.extend_from_slice(&sorted[sorted.len() - window..]);
    out
}

impl RatchetConsumer {
    /// Runs one logical send operation. A logical ID that already has a
    /// committed operation ALWAYS yields its original archive.
    pub fn send(&self, intent: RatchetIntent) -> Result<RatchetOutcome, RatchetError> {
        let wanted = Arc::new(());
        self.send_while(intent, &Arc::downgrade(&wanted))
    }

    pub(crate) fn send_while(
        &self,
        intent: RatchetIntent,
        wanted: &Weak<()>,
    ) -> Result<RatchetOutcome, RatchetError> {
        let _turn = self.turns.send();
        if wanted.strong_count() == 0 {
            return Err(rfail("outdated"));
        }
        let mut st = self.serial.lock().unwrap_or_else(PoisonError::into_inner);
        for tries in 0.. {
            self.check()?;
            self.ensure_ready(&mut st)?;
            match self.send_once(&mut st, &intent) {
                Ok(out) => return Ok(out),
                Err(err) => {
                    self.note_store_full(&mut st, &err);
                    if err.code() != "local_conflict" || tries >= RATCHET_LOCAL_RETRY {
                        return Err(err);
                    }
                    st.sessions = None;
                }
            }
        }
        unreachable!()
    }

    fn send_once(
        &self,
        st: &mut ConsumerState,
        intent: &RatchetIntent,
    ) -> Result<RatchetOutcome, RatchetError> {
        let a = self.authority()?;
        let lref = Ref::new(LOGICAL, &intent.logical_id);
        let s = self.read(std::slice::from_ref(&lref))?;
        if let Some(r) = s.records.get(&lref)
            && r.revision > 0
        {
            let logical: RatchetLogical =
                serde_json::from_slice(&r.data).map_err(|_| rfail("corrupt"))?;
            if logical.state != "rejected" && logical.state != "aborted" {
                return self.resolve(st, &logical.attempt_id, &a, true);
            }
            let (_, rec) = self.outcome(&logical.attempt_id)?;
            if rec.purpose == "control" {
                return self.resolve(st, &logical.attempt_id, &a, true);
            }
            let (_, _, expired) = ratchet_body_disappearing(&rec.body);
            if expired {
                return self.resolve(st, &logical.attempt_id, &a, true);
            }
            return self.seal(
                st,
                &a,
                RatchetIntent {
                    logical_id: rec.logical_id,
                    scope: rec.scope,
                    peer: rec.peer,
                    device: String::new(),
                    conversation: rec.conversation,
                    purpose: rec.purpose,
                    reference: rec.reference,
                    body: rec.body,
                },
                true,
            );
        }
        self.seal(st, &a, intent.clone(), false)
    }

    fn claim_from(
        &self,
        m: &Manifest,
        t: &Target,
        trusted: RatchetTrusted,
        request: OlmDirectoryRequest,
    ) -> Result<(RatchetTrusted, RatchetKeptClaim), RatchetError> {
        let result = match self.directory(request.clone()) {
            Ok(r) => r,
            Err(err) => {
                warn!(
                    device = %t.device,
                    principal = %ratchet_short_id(&t.principal),
                    detail = %ratchet_detail(&err),
                    "ratchet: key claim failed"
                );
                return Err(ratchet_claim_error(err));
            }
        };
        let expected = trusted
            .pin
            .as_ref()
            .map_or(t.identity.as_str(), |p| p.identity.as_str());
        let selected = verify_reserved_claim(
            result.bundle.as_ref(),
            &OlmTrustExpectation {
                signing_key: trusted.key.to_vec(),
                server: m.server.clone(),
                principal: t.principal.clone(),
                device: t.device.clone(),
                account_epoch: t.account_epoch,
                identity: expected.to_owned(),
            },
            &result.key_id,
            request.claim_until,
            self.now_unix(),
        )
        .map_err(|e| RatchetError::wrapped("invalid_claim", e.to_string()))?;
        let bundle = result
            .bundle
            .as_ref()
            .expect("verify_reserved_claim checked");
        let adopted = self.adopt(trusted, bundle)?;
        Ok((
            adopted,
            RatchetKeptClaim {
                id: request.request_id,
                key: selected.key,
                until: request.claim_until,
            },
        ))
    }

    pub(crate) fn seal(
        &self,
        st: &mut ConsumerState,
        a: &AccountAuthority,
        mut intent: RatchetIntent,
        reused: bool,
    ) -> Result<RatchetOutcome, RatchetError> {
        if intent.purpose.is_empty() {
            intent.purpose = "chat".to_owned();
        }
        let control = intent.purpose == "control";
        let valid_scope = matches!(intent.scope.as_str(), "direct" | "group");
        let valid_purpose = matches!(
            intent.purpose.as_str(),
            "chat" | "edit" | "delete" | "control"
        );
        let ref_ok = (intent.purpose == "chat" || control) != !intent.reference.is_empty();
        let body_valid = noxa_gocompat_json::valid(&intent.body);
        if !valid_scope
            || !valid_purpose
            || !ref_ok
            || !body_valid
            || !valid_text(&intent.logical_id)
        {
            return Err(rfail("invalid"));
        }
        let now = self.now_unix();
        let mut deadline = now
            .checked_add(self.d.attempt_ttl)
            .ok_or_else(|| rfail("invalid"))?;
        if control {
            let body = validate_control_send(&intent.body, now).map_err(|_| rfail("invalid"))?;
            if intent.scope != "direct"
                || !valid_text(&intent.device)
                || intent.device == self.d.namespace.device
            {
                return Err(rfail("invalid"));
            }
            let max_ctrl_deadline = now.saturating_add(MAX_CONTROL_TTL);
            deadline = deadline.min(body.expires_at).min(max_ctrl_deadline);
            if deadline.saturating_sub(now) < RATCHET_DEADLINE_MARGIN + 5 {
                return Err(rfail("invalid"));
            }
        } else if !intent.device.is_empty() {
            return Err(rfail("invalid"));
        }

        let mut req = OlmAdmissionRequest {
            action: "snapshot".to_owned(),
            scope: intent.scope.clone(),
            ..Default::default()
        };
        if control {
            req.target_device = intent.device.clone();
        }
        if intent.scope == "direct" {
            req.peer = intent.peer.clone();
        } else {
            req.conversation = intent.conversation.clone();
        }
        let roster: RatchetRosterWire = match self.handoff_json(a, req) {
            Ok(r) => r,
            Err(err) => {
                if err.code() == "exhausted" {
                    return Err(RatchetError::wrapped("device_unpublished", err.to_string()));
                }
                return Err(err);
            }
        };

        let ns = &self.d.namespace;
        let next_seq = a
            .next_attempt
            .checked_add(1)
            .ok_or_else(|| rfail("exhausted"))?;
        let rosters: Vec<Roster> = roster.rosters.into_iter().map(Into::into).collect();
        let mut targets: Vec<Target> = roster.targets.into_iter().map(Into::into).collect();
        if control {
            let mut filtered = Vec::new();
            let mut found = false;
            for t in targets {
                if t.local || (t.principal == intent.peer && t.device == intent.device) {
                    if !t.local {
                        found = true;
                    }
                    filtered.push(t);
                }
            }
            if !found {
                return Err(rfail("device_unavailable"));
            }
            targets = filtered;
        }
        ratchet_check_fanout(&intent.scope, &targets)?;

        let mut locals = 0usize;
        for t in &targets {
            if t.local {
                locals += 1;
                if t.principal != ns.principal
                    || t.device != ns.device
                    || t.account_epoch != a.epoch
                    || t.identity != st.identity
                {
                    return Err(rfail("local_identity_mismatch"));
                }
            }
        }
        if locals != 1 {
            return Err(rfail("local_identity_mismatch"));
        }

        let mut m = Manifest {
            version: ADMISSION_VERSION.to_owned(),
            server: ns.server.clone(),
            sender: ns.principal.clone(),
            device: ns.device.clone(),
            account_epoch: a.epoch,
            attempt_id: next_seq.to_string(),
            logical_id: intent.logical_id.clone(),
            purpose: intent.purpose.clone(),
            reference: intent.reference.clone(),
            scope: intent.scope.clone(),
            peer: if intent.scope == "direct" {
                intent.peer.clone()
            } else {
                String::new()
            },
            conversation: if intent.scope == "group" {
                intent.conversation.clone()
            } else {
                String::new()
            },
            revision: if intent.scope == "group" {
                roster.revision
            } else {
                0
            },
            epoch: if intent.scope == "group" {
                roster.epoch
            } else {
                0
            },
            deadline,
            rosters,
            targets,
            parts: Vec::new(),
        };

        self.ensure_session_index(st)?;
        let covers = |until: i64, now_s: i64| -> bool {
            until > now_s.saturating_add(self.d.attempt_ttl).saturating_add(60)
        };

        let mut plans: Vec<RatchetPlan> = Vec::new();
        for t in &m.targets {
            if t.local {
                continue;
            }
            let mut trusted = match self.trust(st, &t.principal, &t.device) {
                Ok(tr) => tr,
                Err(err) => {
                    warn!(
                        device = %t.device,
                        principal = %ratchet_short_id(&t.principal),
                        detail = %ratchet_detail(&err),
                        "ratchet: target device not trusted"
                    );
                    return Err(err);
                }
            };
            trusted = match self.promote(
                a,
                trusted,
                &t.principal,
                &t.device,
                t.account_epoch,
                &t.identity,
                false,
            ) {
                Ok(tr) => tr,
                Err(err) => {
                    warn!(
                        device = %t.device,
                        principal = %ratchet_short_id(&t.principal),
                        detail = %ratchet_detail(&err),
                        "ratchet: target device changed keys"
                    );
                    return Err(err);
                }
            };
            let context = self.session_context(a, t);
            let mut prior = if trusted.pin.is_some() {
                st.sessions
                    .as_ref()
                    .and_then(|idx| idx.get(&SessionContextKey::from(&context)))
                    .cloned()
                    .unwrap_or_default()
            } else {
                String::new()
            };
            let mut pending_claim: Option<SessionClaim> = None;
            let mut replaces = String::new();
            if !prior.is_empty() {
                let ps = self.read(&[Ref::new(SESSION, &prior)])?;
                let (sess_st, ok) = read_session(&ps, &prior)?;
                if !ok {
                    return Err(rfail("local_conflict"));
                }
                if let Some(pend) = sess_st.pending {
                    if covers(pend.claim_until, self.now_unix()) {
                        pending_claim = Some(pend);
                    } else {
                        replaces = std::mem::take(&mut prior);
                    }
                }
            }
            let claim_key = String::from_utf8(ratchet_json(&(
                &a.account_id,
                a.epoch,
                &t.principal,
                &t.device,
                t.account_epoch,
                &t.identity,
            )))
            .expect("JSON is UTF-8");
            let mut claim: Option<RatchetKeptClaim> = None;
            if prior.is_empty() {
                if let Some(kept) = st.claims.get(&claim_key).cloned()
                    && covers(kept.until, self.now_unix())
                    && trusted.pin.is_some()
                {
                    claim = Some(kept);
                } else {
                    let bucket = self.now_unix().div_euclid(RATCHET_CLAIM_BUCKET);
                    let scope = format!("{}\x00{claim_key}", ns.device);
                    let mut refs = Vec::with_capacity(3 * RATCHET_CLAIM_SLOTS);
                    for back in 0..3i64 {
                        for slot in 0..RATCHET_CLAIM_SLOTS {
                            refs.push(Ref::new(
                                CLAIM,
                                ratchet_claim_id(&scope, bucket.saturating_sub(back), slot),
                            ));
                        }
                    }
                    let saved = self.read(&refs)?;
                    for rref in &refs {
                        let Some(rec) = saved.records.get(rref) else {
                            continue;
                        };
                        let Some(request) = ratchet_saved_claim(rec, a, &trusted.id, t) else {
                            continue;
                        };
                        if !covers(request.claim_until, self.now_unix()) {
                            continue;
                        }
                        if let Ok((replayed, c_kept)) =
                            self.claim_from(&m, t, trusted.clone(), request)
                        {
                            trusted = replayed;
                            claim = Some(c_kept);
                            break;
                        }
                    }
                    let mut slot_idx = 0usize;
                    let mut next_id = || -> String {
                        while slot_idx < RATCHET_CLAIM_SLOTS {
                            let idx = slot_idx;
                            slot_idx += 1;
                            let rev = saved.records.get(&refs[idx]).map_or(0, |r| r.revision);
                            if rev == 0 {
                                return refs[idx].id.clone();
                            }
                        }
                        new_client_msg_id()
                    };
                    let mut claim_id = next_id();
                    while claim.is_none() {
                        let until = self.now_unix().saturating_add(3600);
                        let request = OlmDirectoryRequest {
                            request_id: claim_id.clone(),
                            action: "claim".to_owned(),
                            principal: t.principal.clone(),
                            device_id: t.device.clone(),
                            account_epoch: a.epoch,
                            claim_until: until,
                            bundle: None,
                        };
                        let cs =
                            self.read(&[Ref::new(TRUST, &trusted.id), Ref::new(CLAIM, &claim_id)])?;
                        let raw = encode_directory_request_json(&request)
                            .map_err(|_| rfail("invalid"))?;
                        self.d
                            .store
                            .reserve_claim(&cs, &claim_id, &trusted.id, &raw)?;
                        self.d.store.check_account_authority(a)?;
                        match self.claim_from(&m, t, trusted.clone(), request) {
                            Ok((adopted, c_kept)) => {
                                trusted = adopted;
                                claim = Some(c_kept);
                            }
                            Err(err)
                                if err.code() == "conflict" && claim_id.starts_with("claim:") =>
                            {
                                claim_id = next_id();
                            }
                            Err(err) => return Err(err),
                        }
                    }
                    if let Some(ref c_kept) = claim {
                        bounded_map_insert(
                            &mut st.claims,
                            claim_key.clone(),
                            c_kept.clone(),
                            MAX_CLAIMS_CACHE,
                        );
                    }
                }
            }
            plans.push(RatchetPlan {
                t: t.clone(),
                trusted,
                binding: expected_binding(&m, t),
                context,
                prior,
                claim,
                claim_key,
                pending_claim,
                replaces,
            });
        }

        let account_ref = Ref::new(ACCOUNT, &a.account_id);
        let mut refs = vec![Ref::new(LOGICAL, &intent.logical_id), account_ref.clone()];
        let mut seen: HashSet<Ref> = refs.iter().cloned().collect();
        let add_ref = |seen: &mut HashSet<Ref>, refs: &mut Vec<Ref>, r: Ref| {
            if seen.insert(r.clone()) {
                refs.push(r);
            }
        };
        for p in &plans {
            add_ref(&mut seen, &mut refs, Ref::new(TRUST, &p.trusted.id));
            if !p.prior.is_empty() {
                add_ref(&mut seen, &mut refs, Ref::new(SESSION, &p.prior));
            }
            if !p.replaces.is_empty() {
                add_ref(&mut seen, &mut refs, Ref::new(SESSION, &p.replaces));
            }
        }
        let before = self.read(&refs)?;
        let account = std::str::from_utf8(
            before
                .records
                .get(&account_ref)
                .map(|r| r.data.as_slice())
                .unwrap_or_default(),
        )
        .map_err(|_| rfail("corrupt"))?
        .to_owned();
        let sent_at = ratchet_body_sent_at(&intent.body, self.now_unix_secs_f64());
        let record_body = if control {
            control_archive_body(&intent.body).unwrap_or_default()
        } else {
            intent.body.clone()
        };
        let record = RatchetRecord {
            protocol: RATCHET_PROTOCOL.to_owned(),
            provenance: "authenticated".to_owned(),
            sender: m.sender.clone(),
            sender_device: m.device.clone(),
            logical_id: intent.logical_id.clone(),
            key: ratchet_semantic_key(&m.sender, &intent.logical_id),
            scope: intent.scope.clone(),
            peer: if intent.scope == "direct" {
                intent.peer.clone()
            } else {
                String::new()
            },
            conversation: if intent.scope == "group" {
                intent.conversation.clone()
            } else {
                String::new()
            },
            purpose: intent.purpose.clone(),
            device: intent.device.clone(),
            reference: intent.reference.clone(),
            reference_key: if !intent.reference.is_empty() {
                ratchet_semantic_key(&m.sender, &intent.reference)
            } else {
                String::new()
            },
            body: record_body,
            sent_at,
            stored_at: self.now_unix_secs_f64(),
            is_self: true,
            copied: false,
            transport: RatchetTransport::default(),
            status: String::new(),
            reason: String::new(),
        };

        let mut packets: Vec<SendCandidate> = Vec::with_capacity(plans.len());
        let mut copies: Vec<AdmissionCopy> = Vec::with_capacity(plans.len());
        for p in &plans {
            let mut prior_state = None;
            if !p.prior.is_empty() {
                let (sess_st, ok) = read_session(&before, &p.prior)?;
                if !ok || sess_st.retired || sess_st.context != p.context {
                    return Err(rfail("local_conflict"));
                }
                if sess_st.pending != p.pending_claim {
                    return Err(rfail("local_conflict"));
                }
                prior_state = Some(sess_st);
            }
            if !p.replaces.is_empty() {
                let (sess_st, ok) = read_session(&before, &p.replaces)?;
                let still_expired = sess_st
                    .pending
                    .as_ref()
                    .is_some_and(|pend| !covers(pend.claim_until, self.now_unix()));
                if !ok || sess_st.retired || !still_expired {
                    return Err(rfail("local_conflict"));
                }
            }
            let plaintext_bytes =
                seal_payload(&m, &p.t, Some(&intent.body)).map_err(|_| rfail("invalid"))?;
            let plaintext = String::from_utf8(plaintext_bytes).map_err(|_| rfail("invalid"))?;
            let mut r = if let Some(ref prior_st) = prior_state {
                let mut req = Request::new(OP_ENCRYPT, Vec::new());
                req.session =
                    String::from_utf8(prior_st.snapshot.clone()).map_err(|_| rfail("corrupt"))?;
                req
            } else {
                let mut req = Request::new(OP_OUTBOUND, Vec::new());
                req.account = account.clone();
                req.peer_identity = p.t.identity.clone();
                req.one_time_key = p
                    .claim
                    .as_ref()
                    .ok_or_else(|| rfail("invalid"))?
                    .key
                    .clone();
                req
            };
            r.binding = Some(p.binding.clone());
            r.plaintext = plaintext;
            let result = self.core_apply(r)?;
            let Some(ref env) = result.envelope else {
                return Err(rfail("core_unavailable"));
            };
            if result.session_id.is_empty() || result.session.is_empty() {
                return Err(rfail("core_unavailable"));
            }
            let sid = session_ref(&result.session_id);
            if !p.prior.is_empty() && p.prior != sid {
                return Err(rfail("local_conflict"));
            }
            let claim = if let Some(ref c_kept) = p.claim {
                Some(SessionClaim {
                    claim_id: c_kept.id.clone(),
                    claim_until: c_kept.until,
                })
            } else {
                p.pending_claim.clone()
            };
            let envelope = serde_json::to_vec(env).map_err(|_| rfail("invalid"))?;
            let claim_id = claim.as_ref().map_or(String::new(), |c| c.claim_id.clone());
            packets.push(SendCandidate {
                session_id: sid,
                trust_id: p.trusted.id.clone(),
                replaces: p.replaces.clone(),
                state: result.session.as_bytes().to_vec(),
                envelope: envelope.clone(),
                context: p.context.clone(),
                trust_revision: 0,
                claim,
            });
            copies.push(AdmissionCopy {
                principal: p.t.principal.clone(),
                device: p.t.device.clone(),
                account_epoch: p.t.account_epoch,
                session_id: result.session_id.clone(),
                claim_id,
                envelope: Some(envelope),
            });
        }

        let parts = freeze(&mut m, &copies).map_err(|_| rfail("invalid"))?;
        for p in &packets {
            add_ref(&mut seen, &mut refs, Ref::new(SESSION, &p.session_id));
        }
        let commit = self.read(&refs)?;
        for (rref, v) in &before.records {
            let cur_rev = commit.records.get(rref).map_or(0, |r| r.revision);
            if cur_rev != v.revision {
                return Err(rfail("local_conflict"));
            }
        }
        if let Some(ref hook) = self.d.before_commit {
            hook(&self.d.namespace)?;
        }
        let id = attempt_id(&m);
        let archive = ratchet_json(&record);
        let committed = match self
            .d
            .store
            .commit_attempt(&commit, m, parts, &packets, &archive)
        {
            Ok(c) => c,
            Err(err) => {
                let re: RatchetError = err.into();
                if re.code() == "conflict" {
                    return Err(RatchetError::wrapped("local_conflict", re.to_string()));
                }
                return Err(re);
            }
        };
        if committed.reused {
            return Err(rfail("local_conflict"));
        }
        for p in &plans {
            if p.claim.is_some() {
                st.claims.remove(&p.claim_key);
            }
        }
        if let Err(err) = self.check() {
            let mut pending = record;
            pending.transport = RatchetTransport {
                attempt: id,
                ..Default::default()
            };
            pending.status = "pending".to_owned();
            return Err(with_committed(
                err,
                RatchetOutcome {
                    record: pending,
                    receipt: None,
                    reused,
                },
            ));
        }
        if let Some(ref mut idx) = st.sessions {
            for p in &packets {
                idx.insert(SessionContextKey::from(&p.context), p.session_id.clone());
            }
        }
        self.resolve(st, &id, a, reused)
    }

    pub(crate) fn outcome(
        &self,
        id: &str,
    ) -> Result<(OutboundRecord, RatchetRecord), RatchetError> {
        let rref = Ref::new(OUTBOX, id);
        let s = self.read(std::slice::from_ref(&rref))?;
        let r = s.records.get(&rref).ok_or_else(|| rfail("invalid"))?;
        if r.revision == 0 {
            return Err(rfail("invalid"));
        }
        let op: OutboundRecord = serde_json::from_slice(&r.data).map_err(|_| rfail("corrupt"))?;
        let rec: RatchetRecord =
            serde_json::from_slice(&op.archive).map_err(|_| rfail("corrupt"))?;
        Ok((op, rec))
    }

    /// Settles exactly one committed attempt; never seals a new one.
    pub(crate) fn resolve(
        &self,
        st: &mut ConsumerState,
        id: &str,
        a: &AccountAuthority,
        reused: bool,
    ) -> Result<RatchetOutcome, RatchetError> {
        let (mut op, mut record) = self.outcome(id)?;
        if op.receipt.is_none() {
            if let Err(err) = self.settle(st, id, a) {
                let mut pending = record;
                pending.transport = RatchetTransport {
                    attempt: id.to_owned(),
                    ..Default::default()
                };
                pending.status = "pending".to_owned();
                if err.code() != "fenced" {
                    let _ = self.emit(st, pending.clone(), false);
                }
                return Err(with_committed(
                    err,
                    RatchetOutcome {
                        record: pending,
                        receipt: None,
                        reused,
                    },
                ));
            }
            let refreshed = self.outcome(id).map_err(|err| {
                with_committed(
                    err,
                    RatchetOutcome {
                        record: record.clone(),
                        receipt: None,
                        reused,
                    },
                )
            })?;
            op = refreshed.0;
            record = refreshed.1;
        }
        let receipt = op.receipt.ok_or_else(|| rfail("corrupt"))?;
        if let Err(err) = self.retire(st, id)
            && err.code() == "fenced"
        {
            return Err(with_committed(
                err,
                RatchetOutcome {
                    record,
                    receipt: Some(receipt),
                    reused,
                },
            ));
        }
        let mut projected = record;
        projected.transport = RatchetTransport {
            message: receipt.message_id.clone(),
            attempt: id.to_owned(),
            delivery: String::new(),
        };
        projected.status = receipt.state.clone();
        projected.reason = receipt.reason.clone();
        if let Err(err) = self.emit(st, projected.clone(), false)
            && err.code() == "fenced"
        {
            return Err(with_committed(
                err,
                RatchetOutcome {
                    record: projected,
                    receipt: Some(receipt),
                    reused,
                },
            ));
        }
        let out = RatchetOutcome {
            record: projected,
            receipt: Some(receipt.clone()),
            reused,
        };
        if receipt.state != "accepted" {
            let code = if !receipt.reason.is_empty() {
                receipt.reason
            } else {
                receipt.state
            };
            return Err(with_committed(rfail(&code), out));
        }
        Ok(out)
    }

    fn settle(
        &self,
        st: &mut ConsumerState,
        id: &str,
        a: &AccountAuthority,
    ) -> Result<(), RatchetError> {
        let s = self.read(&[])?;
        let meta = self.d.store.attempt_status_request(s.fence, id)?;
        let m = meta.manifest;
        let raw_status = self.call_raw(OlmAdmissionRequest {
            action: "status".to_owned(),
            account_epoch: m.account_epoch,
            attempt_id: m.attempt_id.clone(),
            ..Default::default()
        })?;
        let mut result: Receipt = decode_receipt_json(&raw_status).map_err(|_| rfail("invalid"))?;
        let expired = m.deadline <= self.now_unix().saturating_add(RATCHET_DEADLINE_MARGIN);
        if !expired && st.skewed.contains(id) && !ratchet_terminal(&result.state) {
            return Err(rfail("clock_skew"));
        }
        if !ratchet_terminal(&result.state) {
            let s = self.read(&[])?;
            let wire = match self.d.store.attempt_wire(s.fence, id) {
                Ok(w) => Some(w),
                Err(err) => {
                    let re: RatchetError = err.into();
                    if matches!(re.code(), "fenced" | "revoked" | "conflict") {
                        None
                    } else {
                        return Err(re);
                    }
                }
            };
            self.check()?;
            let abort_call = || -> Result<Receipt, RatchetError> {
                let raw = self.call_raw(OlmAdmissionRequest {
                    action: "abort".to_owned(),
                    account_epoch: m.account_epoch,
                    manifest: Some(m.clone()),
                    ..Default::default()
                })?;
                decode_receipt_json(&raw).map_err(|_| rfail("invalid"))
            };
            if let Some(wire) = wire
                && m.account_epoch == a.epoch
                && (!expired || result.state != "absent")
            {
                let begin_res = self
                    .handoff_raw(
                        a,
                        OlmAdmissionRequest {
                            action: "begin".to_owned(),
                            manifest: Some(wire.manifest),
                            ..Default::default()
                        },
                    )
                    .and_then(|raw| decode_receipt_json(&raw).map_err(|_| rfail("invalid")));
                match begin_res {
                    Ok(r) => result = r,
                    Err(err) if err.code() == "invalid" => {
                        if m.deadline > self.now_unix().saturating_add(RATCHET_DEADLINE_MARGIN) {
                            bounded_set_insert(&mut st.skewed, id.to_owned(), MAX_SKEWED_CACHE);
                            return Err(rfail("clock_skew"));
                        }
                        result = abort_call()?;
                    }
                    Err(err) => return Err(err),
                }
                if !ratchet_terminal(&result.state) {
                    for (part, data) in wire.parts.into_iter().enumerate() {
                        let part_i64 = i64::try_from(part).map_err(|_| rfail("invalid"))?;
                        self.handoff_void(
                            a,
                            OlmAdmissionRequest {
                                action: "put_part".to_owned(),
                                attempt_id: m.attempt_id.clone(),
                                part: part_i64,
                                data,
                                ..Default::default()
                            },
                        )?;
                    }
                    let raw_fin = self.handoff_raw(
                        a,
                        OlmAdmissionRequest {
                            action: "finalize".to_owned(),
                            attempt_id: m.attempt_id.clone(),
                            ..Default::default()
                        },
                    )?;
                    result = decode_receipt_json(&raw_fin).map_err(|_| rfail("invalid"))?;
                }
            } else {
                result = abort_call()?;
            }
        }
        if !ratchet_terminal(&result.state) {
            return Err(rfail("uncertain"));
        }
        self.cas_retry(|| {
            let s = self.read(&[Ref::new(OUTBOX, id), Ref::new(LOGICAL, &m.logical_id)])?;
            self.d.store.apply_attempt_result(&s, id, &result)?;
            self.check()
        })
    }

    pub(crate) fn retire(&self, st: &mut ConsumerState, id: &str) -> Result<(), RatchetError> {
        if st.retired.contains(id) {
            return Ok(());
        }
        let s = self.read(&[])?;
        let a = self.d.store.account_authority(s.fence)?;
        let prefix = format!("{}:", a.epoch);
        let current = id.starts_with(&prefix);
        if !current || !a.retired.has(ratchet_attempt_seq(id)) {
            let r = self.d.store.attempt_retirement_request(s.fence, id)?;
            if let Err(err) = self.call_void(OlmAdmissionRequest {
                action: "retire_receipt".to_owned(),
                attempt_id: r.attempt_id,
                account_epoch: r.account_epoch,
                digest: r.digest,
                ..Default::default()
            }) && err.code() != "retired"
            {
                return Err(err);
            }
            if current {
                let ns = self.read(&[Ref::new(OUTBOX, id)])?;
                if let Err(err) = self.d.store.note_retired(&ns, id) {
                    let re: RatchetError = err.into();
                    if re.code() != "exhausted" {
                        return Err(re);
                    }
                }
            }
        }
        bounded_set_insert(&mut st.retired, id.to_owned(), MAX_RETIRED_CACHE);
        Ok(())
    }
}
