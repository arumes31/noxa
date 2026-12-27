//! Account authority fencing, signed account transitions, recovery
//! transitions, OTK closure, and peer session retirement (port of
//! `internal/e2ee/durable/account.go`).

use std::collections::{BTreeMap, BTreeSet};

use noxa_admission::digest as admission_digest;
use noxa_olmdir::{Bundle, Reset, ResetReceipt, publication_digest};
use redb::ReadableTable;
use serde::{Deserialize, Serialize};

use crate::json_wire::{
    decode_namespace, decode_ref, encode_bundle, encode_key_closure, encode_reset,
};
use crate::store::{
    DATA_TABLE, OTKObligation, PublicationRecord, SessionState, Store, encode_json, map_storage_err,
};
use crate::{
    ACCOUNT, Error, MAX_READS, OBLIGATION, PUBLICATION, Ref, SESSION, Snapshot, TRANSITION,
    valid_id,
};

/// Current account epoch authority and durable receipt-retirement watermark.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountAuthority {
    pub account_id: String,
    pub epoch: i64,
    pub fence: u64,
    pub blocked: bool,
    pub next_attempt: i64,
    pub retired: RetiredMark,
}

/// Durable `retire_receipt` progress for one account epoch: a contiguous
/// watermark (`through`) plus at most 1,024 sparse sequences above it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RetiredMark {
    pub epoch: i64,
    pub through: i64,
    #[serde(default)]
    pub above: Vec<i64>,
}

impl RetiredMark {
    /// Reports whether attempt sequence `seq` is already durably retired.
    #[must_use]
    pub fn has(&self, seq: i64) -> bool {
        if seq <= self.through {
            return true;
        }
        self.above.contains(&seq)
    }
}

/// Persisted signed account transition (ordinary or recovery).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountTransition {
    pub account_id: String,
    pub reset: Reset,
    pub bundle: Bundle,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub receipt: Option<ResetReceipt>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub recovery: bool,
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub from_epoch: i64,
    #[serde(default, skip_serializing_if = "is_false")]
    pub abandoned: bool,
}

fn is_false(b: &bool) -> bool {
    !*b
}

fn is_zero_i64(n: &i64) -> bool {
    *n == 0
}

/// Authenticated closure proof for one unsubmitted one-time prekey.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeyClosure {
    pub server: String,
    pub device: String,
    pub account_epoch: i64,
    pub key_id: String,
    pub state: String,
    pub proof: String,
}

impl Store {
    /// Reads the current account authority under `fence`.
    pub fn account_authority(&self, fence: u64) -> Result<AccountAuthority, Error> {
        self.view(|tx| {
            let table = tx
                .open_table(DATA_TABLE)
                .map_err(|e| Error::Backend(e.to_string()))?;
            let c = self.fence_by_id(&table, fence)?;
            let retired = match &c.retired {
                Some(r) if r.epoch == c.account_epoch => RetiredMark {
                    epoch: r.epoch,
                    through: r.through,
                    above: r.above.clone(),
                },
                _ => RetiredMark {
                    epoch: c.account_epoch,
                    through: 0,
                    above: Vec::new(),
                },
            };
            Ok(AccountAuthority {
                account_id: c.account_id,
                epoch: c.account_epoch,
                fence: c.fence,
                blocked: c.sending_blocked,
                next_attempt: c.next_attempt,
                retired,
            })
        })
    }

    /// Verifies that `token` is still the active, unblocked account authority.
    pub fn check_account_authority(&self, token: &AccountAuthority) -> Result<(), Error> {
        let now = self.account_authority(token.fence)?;
        if now.account_id != token.account_id || now.epoch != token.epoch || now.blocked {
            return Err(Error::Fenced);
        }
        Ok(())
    }

    /// Stores exact signed transition intent and fresh account state,
    /// preserving old archives/accounts and blocking old sending in the same
    /// commit.
    pub fn prepare_account_transition(
        &self,
        snap: &Snapshot,
        account_id: &str,
        account: &[u8],
        r: &Reset,
        b: &Bundle,
        otks: &BTreeMap<String, OTKObligation>,
    ) -> Result<(), Error> {
        self.prepare_transition(snap, account_id, account, r, b, otks, false)
    }

    /// Explicit, user-initiated recovery of a restored or lost local store
    /// (`reason == "lost" || "restored"`): local epoch may sit behind
    /// `r.old_epoch`.
    pub fn prepare_recovery_transition(
        &self,
        snap: &Snapshot,
        account_id: &str,
        account: &[u8],
        r: &Reset,
        b: &Bundle,
        otks: &BTreeMap<String, OTKObligation>,
    ) -> Result<(), Error> {
        if r.reason != "lost" && r.reason != "restored" {
            return Err(Error::Invalid);
        }
        self.prepare_transition(snap, account_id, account, r, b, otks, true)
    }

    #[allow(clippy::too_many_arguments)]
    fn prepare_transition(
        &self,
        snap: &Snapshot,
        account_id: &str,
        account: &[u8],
        r: &Reset,
        b: &Bundle,
        otks: &BTreeMap<String, OTKObligation>,
        recovery: bool,
    ) -> Result<(), Error> {
        if !valid_id(account_id) || account.is_empty() || otks.len() != b.one_time_keys.len() {
            return Err(Error::Invalid);
        }
        let digest = publication_digest(b).map_err(|_| Error::Invalid)?;
        if digest != r.publication_digest
            || r.new_epoch != b.account_epoch
            || r.generation != b.generation
            || r.new_identity != b.identity
            || r.new_signing != b.signing
        {
            return Err(Error::Invalid);
        }
        let ns = decode_namespace(&self.ns).ok_or(Error::Invalid)?;
        if r.server != ns.server || r.principal != ns.principal || r.device != ns.device {
            return Err(Error::Invalid);
        }
        self.update(|tx| {
            let mut table = tx
                .open_table(DATA_TABLE)
                .map_err(|e| Error::Backend(e.to_string()))?;
            let mut c = self.fence(&table, snap)?;
            self.cas(&table, snap)?;
            let tr_ref = Ref::new(TRANSITION, &r.transition_id);
            let old = self.get(&table, &tr_ref)?;
            let mut expected = AccountTransition {
                account_id: account_id.to_owned(),
                reset: r.clone(),
                bundle: b.clone(),
                receipt: None,
                recovery: false,
                from_epoch: 0,
                abandoned: false,
            };
            if recovery {
                expected.recovery = true;
                expected.from_epoch = c.account_epoch;
            }
            if old.revision > 0 {
                let mut prior: AccountTransition =
                    serde_json::from_slice(&old.data).map_err(|_| Error::Corrupt)?;
                prior.receipt = None;
                if prior != expected {
                    return Err(Error::Conflict);
                }
                return Ok(());
            }
            if r.new_epoch != r.old_epoch + 1
                || c.account_id == account_id
                || c.sending_blocked
                || (recovery && c.account_epoch > r.old_epoch)
                || (!recovery && c.account_epoch != r.old_epoch)
            {
                return Err(Error::Fenced);
            }
            let ar = Ref::new(ACCOUNT, account_id);
            let prior = self.get(&table, &ar)?;
            if prior.revision != 0 {
                return Err(Error::Conflict);
            }
            let mut changes = BTreeMap::new();
            changes.insert(tr_ref, encode_json(&expected));
            changes.insert(ar, account.to_vec());
            changes.insert(
                Ref::new(PUBLICATION, &r.transition_id),
                encode_json(&PublicationRecord {
                    account_id: account_id.to_owned(),
                    payload: encode_bundle(b),
                }),
            );
            let mut seen_keys = BTreeSet::new();
            for (id, o) in otks {
                let key = Ref::new(OBLIGATION, id);
                let v = self.get(&table, &key)?;
                if v.revision != 0
                    || o.consumed
                    || o.closed
                    || o.account_id != account_id
                    || o.account_epoch != r.new_epoch
                    || o.publication_id != r.transition_id
                {
                    return Err(Error::Conflict);
                }
                let found = b
                    .one_time_keys
                    .iter()
                    .any(|k| k.id == o.key_id && k.key == o.public_key);
                if !found || !seen_keys.insert(o.key_id.as_str()) {
                    return Err(Error::Invalid);
                }
                changes.insert(key, encode_json(o));
            }
            c.sending_blocked = true;
            self.changes(&mut table, c, snap, changes)
        })
    }

    /// Promotes a previously prepared transition upon verifying the exact
    /// authenticated [`ResetReceipt`].
    pub fn promote_account(
        &self,
        snap: &Snapshot,
        id: &str,
        receipt: &ResetReceipt,
    ) -> Result<(), Error> {
        self.update(|tx| {
            let mut table = tx
                .open_table(DATA_TABLE)
                .map_err(|e| Error::Backend(e.to_string()))?;
            let mut c = self.fence(&table, snap)?;
            self.cas(&table, snap)?;
            let tr_ref = Ref::new(TRANSITION, id);
            let v = self.get(&table, &tr_ref)?;
            if v.revision == 0 {
                return Err(Error::Invalid);
            }
            let mut t: AccountTransition =
                serde_json::from_slice(&v.data).map_err(|_| Error::Invalid)?;
            let r = &t.reset;
            if receipt.server != r.server
                || receipt.device != r.device
                || receipt.transition_id != r.transition_id
                || receipt.account_epoch != r.new_epoch
                || receipt.publication_digest != r.publication_digest
                || receipt.digest != admission_digest(&encode_reset(r))
            {
                return Err(Error::Conflict);
            }
            if let Some(ref existing) = t.receipt {
                if existing != receipt {
                    return Err(Error::Conflict);
                }
                return Ok(());
            }
            if t.abandoned {
                return Err(Error::Fenced);
            }
            let from = if t.recovery {
                t.from_epoch
            } else {
                r.old_epoch
            };
            if c.account_epoch != from || !c.sending_blocked {
                return Err(Error::Fenced);
            }
            t.receipt = Some(receipt.clone());
            c.account_id = t.account_id.clone();
            c.account_epoch = r.new_epoch;
            c.next_attempt = 0;
            c.sending_blocked = false;
            let mut changes = BTreeMap::new();
            changes.insert(tr_ref, encode_json(&t));
            self.changes(&mut table, c, snap, changes)
        })
    }

    /// Abandons a prepared, unpromoted recovery transition and closes its
    /// unpublished candidate OTK obligations in the same commit.
    pub fn abandon_recovery_transition(&self, snap: &Snapshot, id: &str) -> Result<(), Error> {
        self.update(|tx| {
            let mut table = tx
                .open_table(DATA_TABLE)
                .map_err(|e| Error::Backend(e.to_string()))?;
            let mut c = self.fence(&table, snap)?;
            self.cas(&table, snap)?;
            let tr_ref = Ref::new(TRANSITION, id);
            let v = self.get(&table, &tr_ref)?;
            if v.revision == 0 {
                return Err(Error::Invalid);
            }
            let mut t: AccountTransition =
                serde_json::from_slice(&v.data).map_err(|_| Error::Invalid)?;
            if !t.recovery || t.receipt.is_some() {
                return Err(Error::Invalid);
            }
            if t.abandoned {
                return Ok(());
            }
            if c.account_epoch != t.from_epoch || !c.sending_blocked || c.account_id == t.account_id
            {
                return Err(Error::Fenced);
            }
            let mut changes = BTreeMap::new();
            let mut reads = snap.records.clone();
            let mut keys: BTreeMap<String, String> = t
                .bundle
                .one_time_keys
                .iter()
                .map(|k| (k.id.clone(), k.key.clone()))
                .collect();
            let prefix = br#"{"Kind":"obligation","ID":"#;
            let mut matched_refs = Vec::new();
            {
                let iter = table.range(prefix.as_slice()..).map_err(map_storage_err)?;
                for item in iter {
                    let (k, _) = item.map_err(map_storage_err)?;
                    let kb = k.value();
                    if !kb.starts_with(prefix) {
                        break;
                    }
                    let r = decode_ref(kb).ok_or(Error::Corrupt)?;
                    matched_refs.push(r);
                }
            }
            for r in matched_refs {
                let record = self.get(&table, &r)?;
                let mut o: OTKObligation =
                    serde_json::from_slice(&record.data).map_err(|_| Error::Corrupt)?;
                if o.account_id != t.account_id {
                    continue;
                }
                if o.publication_id != id
                    || o.account_epoch != t.reset.new_epoch
                    || keys.get(&o.key_id).map(String::as_str) != Some(o.public_key.as_str())
                    || o.public_key.is_empty()
                    || o.consumed
                {
                    return Err(Error::Conflict);
                }
                keys.remove(&o.key_id);
                if !o.closed {
                    o.closed = true;
                    o.closure_proof = format!("abandoned-recovery:{id}");
                    reads.insert(r.clone(), record);
                    changes.insert(r, encode_json(&o));
                }
            }
            if !keys.is_empty() || reads.len() > MAX_READS {
                return Err(Error::Conflict);
            }
            let updated_snap = Snapshot {
                namespace: snap.namespace.clone(),
                fence: snap.fence,
                records: reads,
            };
            t.abandoned = true;
            c.sending_blocked = false;
            changes.insert(tr_ref, encode_json(&t));
            self.changes(&mut table, c, &updated_snap, changes)
        })
    }

    /// Returns a persisted [`AccountTransition`] by transition ID.
    pub fn account_transition_request(
        &self,
        fence: u64,
        id: &str,
    ) -> Result<AccountTransition, Error> {
        self.view(|tx| {
            let table = tx
                .open_table(DATA_TABLE)
                .map_err(|e| Error::Backend(e.to_string()))?;
            self.fence_by_id(&table, fence)?;
            let v = self.get(&table, &Ref::new(TRANSITION, id))?;
            if v.revision == 0 {
                return Err(Error::Invalid);
            }
            serde_json::from_slice(&v.data).map_err(|_| Error::Invalid)
        })
    }

    /// Atomically commits an updated account snapshot together with verified
    /// closure proofs for unsubmitted one-time prekeys.
    pub fn retire_unsubmitted_keys(
        &self,
        snap: &Snapshot,
        account_id: &str,
        account: &[u8],
        proofs: &BTreeMap<String, KeyClosure>,
    ) -> Result<(), Error> {
        if account.is_empty() || proofs.is_empty() || proofs.len() > 100 {
            return Err(Error::Invalid);
        }
        let ns = decode_namespace(&self.ns).unwrap_or_default();
        self.update(|tx| {
            let mut table = tx
                .open_table(DATA_TABLE)
                .map_err(|e| Error::Backend(e.to_string()))?;
            let c = self.fence(&table, snap)?;
            self.cas(&table, snap)?;
            let ar = Ref::new(ACCOUNT, account_id);
            if !snap.records.contains_key(&ar) {
                return Err(Error::Invalid);
            }
            let mut changes = BTreeMap::new();
            changes.insert(ar, account.to_vec());
            for (id, p) in proofs {
                let r = Ref::new(OBLIGATION, id);
                let v = self.get(&table, &r)?;
                if v.revision == 0 {
                    return Err(Error::Invalid);
                }
                let mut o: OTKObligation =
                    serde_json::from_slice(&v.data).map_err(|_| Error::Invalid)?;
                if p.state != "closed"
                    || p.server != ns.server
                    || p.device != ns.device
                    || p.account_epoch != o.account_epoch
                    || p.key_id != o.key_id
                    || o.account_id != account_id
                    || o.consumed
                    || o.public_key.is_empty()
                    || p.proof.len() != 64
                {
                    return Err(Error::Conflict);
                }
                let mut unsigned = p.clone();
                unsigned.proof.clear();
                if p.proof != admission_digest(&encode_key_closure(&unsigned)) {
                    return Err(Error::Conflict);
                }
                if o.closed {
                    return Err(Error::Conflict);
                }
                o.closed = true;
                o.closure_proof = p.proof.clone();
                changes.insert(r, encode_json(&o));
            }
            self.changes(&mut table, c, snap, changes)
        })
    }

    /// Retires old-epoch outbound sessions for a peer following a verified
    /// peer reset transition while keeping them readable for delayed receives.
    pub fn retire_peer_sessions(
        &self,
        snap: &Snapshot,
        trust_id: &str,
        r: &Reset,
        ids: &[String],
    ) -> Result<(), Error> {
        if ids.is_empty() || ids.len() > 160 {
            return Err(Error::Invalid);
        }
        let ns = decode_namespace(&self.ns).unwrap_or_default();
        if r.server != ns.server {
            return Err(Error::Invalid);
        }
        self.update(|tx| {
            let mut table = tx
                .open_table(DATA_TABLE)
                .map_err(|e| Error::Backend(e.to_string()))?;
            let c = self.fence(&table, snap)?;
            self.cas(&table, snap)?;
            self.check_trust(&table, snap, trust_id)?;
            let mut changes = BTreeMap::new();
            for id in ids {
                let sr = Ref::new(SESSION, id);
                let v = self.get(&table, &sr)?;
                if v.revision == 0 {
                    return Err(Error::Invalid);
                }
                let mut state: SessionState =
                    serde_json::from_slice(&v.data).map_err(|_| Error::Invalid)?;
                if state.context.peer_principal != r.principal
                    || state.context.peer_device != r.device
                    || state.context.peer_epoch != r.old_epoch
                    || state.context.peer_identity != r.old_identity
                {
                    return Err(Error::Conflict);
                }
                state.retired = true;
                changes.insert(sr, encode_json(&state));
            }
            self.changes(&mut table, c, snap, changes)
        })
    }
}
