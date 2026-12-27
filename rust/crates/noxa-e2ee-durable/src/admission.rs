//! Durable Olm admission attempts, receipt enforcement, receipt retirement,
//! and control cleanup (port of `internal/e2ee/durable/admission.go`).

use std::collections::{BTreeMap, BTreeSet};

use noxa_admission::{
    Manifest, Receipt, attempt_sequence, check_envelope, digest as admission_digest,
    open as admission_open,
};
use redb::ReadableTable;
use serde::{Deserialize, Serialize};

use crate::account::RetiredMark;
use crate::json_wire::{
    decode_namespace, decode_ref, encode_ref, serde_manifest, serde_opt_receipt, vec_bytes_b64,
};
use crate::store::{
    Control, DATA_TABLE, OutboundRecord, SendCandidate, SendResult, SessionState, Store,
    encode_json, map_storage_err,
};
use crate::{
    DEVICE_PAIR_SCOPE, Error, INBOX, LOGICAL, OUTBOX, Ref, SESSION, Snapshot, session_ref, valid_id,
};

/// Committed wire manifest and frozen copy parts for one admission attempt.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttemptDescriptor {
    #[serde(with = "serde_manifest")]
    pub manifest: Manifest,
    #[serde(with = "vec_bytes_b64")]
    pub parts: Vec<Vec<u8>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct LogicalRecord {
    #[serde(rename = "AttemptID")]
    attempt_id: String,
    #[serde(rename = "State")]
    state: String,
}

/// Metadata-only view of an attempt for status resolution without exposing
/// local archives or ciphertext parts.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttemptMetadata {
    #[serde(with = "serde_manifest")]
    pub manifest: Manifest,
    pub digest: String,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "serde_opt_receipt"
    )]
    pub receipt: Option<Receipt>,
}

/// Receipt acknowledgment payload for retiring a terminal attempt receipt on
/// the server.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReceiptAcknowledgment {
    pub attempt_id: String,
    pub account_epoch: i64,
    pub digest: String,
}

/// Returns the outbox record ID for `m`: `"<account_epoch>:<attempt_id>"`.
#[must_use]
pub fn attempt_id(m: &Manifest) -> String {
    format!("{}:{}", m.account_epoch, m.attempt_id)
}

pub(crate) fn check_send_authority(
    c: &Control,
    packets: &[SendCandidate],
    attempt: Option<&AttemptDescriptor>,
) -> Result<(), Error> {
    if c.sending_blocked || c.account_epoch < 1 || c.account_id.is_empty() {
        return Err(Error::Fenced);
    }
    if let Some(desc) = attempt
        && desc.manifest.account_epoch != c.account_epoch
    {
        return Err(Error::Fenced);
    }
    for p in packets {
        if p.context.local_account_id != c.account_id || p.context.local_epoch != c.account_epoch {
            return Err(Error::Fenced);
        }
    }
    Ok(())
}

pub(crate) fn prepare_attempt<T: ReadableTable<&'static [u8], &'static [u8]>>(
    store: &Store,
    table: &T,
    c: &mut Control,
    snap: &Snapshot,
    d: &AttemptDescriptor,
    changes: &mut BTreeMap<Ref, Vec<u8>>,
) -> Result<(), Error> {
    let m = &d.manifest;
    let seq = attempt_sequence(&m.attempt_id).map_err(|_| Error::Invalid)?;
    if seq != c.next_attempt + 1 {
        return Err(Error::Conflict);
    }
    let logical_ref = Ref::new(LOGICAL, &m.logical_id);
    if !snap.records.contains_key(&logical_ref) {
        return Err(Error::Invalid);
    }
    let r = store.get(table, &logical_ref)?;
    if r.revision > 0 {
        let old: LogicalRecord = serde_json::from_slice(&r.data).map_err(|_| Error::Corrupt)?;
        if old.state != "rejected" && old.state != "aborted" {
            return Err(Error::Conflict);
        }
    }
    changes.insert(
        logical_ref,
        encode_json(&LogicalRecord {
            attempt_id: attempt_id(m),
            state: "pending".to_owned(),
        }),
    );
    c.next_attempt = seq;
    Ok(())
}

impl Store {
    /// Verifies the admission manifest, frozen parts, envelope bindings,
    /// device-pair session refs, and claim bindings, then commits all session
    /// updates and the attempt atomically.
    pub fn commit_attempt(
        &self,
        snap: &Snapshot,
        m: Manifest,
        parts: Vec<Vec<u8>>,
        packets: &[SendCandidate],
        archive: &[u8],
    ) -> Result<SendResult, Error> {
        let copies = admission_open(&m, &parts).map_err(|_| Error::Invalid)?;
        let ns = decode_namespace(&self.ns).ok_or(Error::Invalid)?;
        if ns.server != m.server
            || ns.principal != m.sender
            || ns.device != m.device
            || copies.len() != packets.len()
        {
            return Err(Error::Invalid);
        }
        let mut seen = BTreeSet::new();
        for p in packets {
            let Some(copy) = copies.iter().find(|c| c.device == p.context.peer_device) else {
                return Err(Error::Invalid);
            };
            let copy_env = copy.envelope.as_deref().unwrap_or_default();
            if seen.contains(copy.device.as_str())
                || copy.principal != p.context.peer_principal
                || copy.account_epoch != p.context.peer_epoch
                || copy_env != p.envelope.as_slice()
            {
                return Err(Error::Invalid);
            }
            if check_envelope(&m, copy).is_err() {
                return Err(Error::Invalid);
            }
            let claim_id = p.claim.as_ref().map_or("", |c| c.claim_id.as_str());
            let mut matched = false;
            for target in &m.targets {
                if target.device == copy.device {
                    matched = p.context.peer_identity == target.identity
                        && p.context.scope == DEVICE_PAIR_SCOPE
                        && p.session_id == session_ref(&copy.session_id)
                        && copy.claim_id == claim_id;
                }
            }
            if !matched {
                return Err(Error::Invalid);
            }
            seen.insert(copy.device.as_str());
        }
        let id = attempt_id(&m);
        self.commit_send_inner(
            snap,
            &id,
            packets,
            archive,
            Some(AttemptDescriptor { manifest: m, parts }),
        )
    }

    /// Returns metadata-only resolution info (manifest, manifest digest, and
    /// receipt if any), never exposing local archives or ciphertext parts.
    pub fn attempt_status_request(&self, fence: u64, id: &str) -> Result<AttemptMetadata, Error> {
        self.view(|tx| {
            let table = tx
                .open_table(DATA_TABLE)
                .map_err(|e| Error::Backend(e.to_string()))?;
            self.fence_by_id(&table, fence)?;
            let r = self.get(&table, &Ref::new(OUTBOX, id))?;
            if r.revision == 0 {
                return Err(Error::Invalid);
            }
            let b: OutboundRecord = serde_json::from_slice(&r.data).map_err(|_| Error::Invalid)?;
            let Some(attempt) = b.attempt else {
                return Err(Error::Invalid);
            };
            let mb = attempt.manifest.bytes().unwrap_or_default();
            Ok(AttemptMetadata {
                manifest: attempt.manifest,
                digest: admission_digest(&mb),
                receipt: b.receipt,
            })
        })
    }

    /// Applies an authenticated terminal receipt (`accepted`, `rejected`, or
    /// `aborted`). Acceptance clears `pending` claims on every session in the
    /// attempt in the same transaction.
    pub fn apply_attempt_result(
        &self,
        snap: &Snapshot,
        id: &str,
        result: &Receipt,
    ) -> Result<(), Error> {
        if !matches!(result.state.as_str(), "accepted" | "rejected" | "aborted") {
            return Err(Error::Invalid);
        }
        self.update(|tx| {
            let mut table = tx
                .open_table(DATA_TABLE)
                .map_err(|e| Error::Backend(e.to_string()))?;
            let c = self.fence(&table, snap)?;
            self.cas(&table, snap)?;
            let out_ref = Ref::new(OUTBOX, id);
            let r = self.get(&table, &out_ref)?;
            if r.revision == 0 {
                return Err(Error::Invalid);
            }
            let mut b: OutboundRecord =
                serde_json::from_slice(&r.data).map_err(|_| Error::Invalid)?;
            let Some(ref attempt) = b.attempt else {
                return Err(Error::Invalid);
            };
            let m = &attempt.manifest;
            let mb = m.bytes().unwrap_or_default();
            if result.server != m.server
                || result.account_epoch != m.account_epoch
                || result.attempt_id != m.attempt_id
                || result.logical_id != m.logical_id
                || result.digest != admission_digest(&mb)
                || (result.state == "accepted" && result.message_id.is_empty())
            {
                return Err(Error::Conflict);
            }
            if let Some(ref existing) = b.receipt {
                if existing != result {
                    return Err(Error::Conflict);
                }
                return Ok(());
            }
            let lr = Ref::new(LOGICAL, &m.logical_id);
            let old = self.get(&table, &lr)?;
            if old.revision == 0 {
                return Err(Error::Conflict);
            }
            let mut logical: LogicalRecord =
                serde_json::from_slice(&old.data).map_err(|_| Error::Conflict)?;
            if logical.attempt_id != id {
                return Err(Error::Conflict);
            }
            b.receipt = Some(result.clone());
            b.status = result.state.clone();
            logical.state = result.state.clone();
            let mut changes = BTreeMap::new();
            changes.insert(out_ref, encode_json(&b));
            changes.insert(lr, encode_json(&logical));
            let mut updated_snap = snap.clone();
            if result.state == "accepted" {
                for p in &b.packets {
                    let sr = Ref::new(SESSION, &p.session_id);
                    let cur = self.get(&table, &sr)?;
                    if cur.revision == 0 {
                        return Err(Error::Corrupt);
                    }
                    let mut st: SessionState =
                        serde_json::from_slice(&cur.data).map_err(|_| Error::Corrupt)?;
                    if st.pending.is_none() {
                        continue;
                    }
                    st.pending = None;
                    updated_snap.records.insert(sr.clone(), cur);
                    changes.insert(sr, encode_json(&st));
                }
            }
            self.changes(&mut table, c, &updated_snap, changes)
        })
    }

    /// Returns the receipt acknowledgment needed to retire a terminal receipt.
    pub fn attempt_retirement_request(
        &self,
        fence: u64,
        id: &str,
    ) -> Result<ReceiptAcknowledgment, Error> {
        let m = self.attempt_status_request(fence, id)?;
        let Some(receipt) = m.receipt else {
            return Err(Error::Invalid);
        };
        Ok(ReceiptAcknowledgment {
            attempt_id: m.manifest.attempt_id,
            account_epoch: m.manifest.account_epoch,
            digest: receipt.digest,
        })
    }

    /// Returns only committed wire parts for a pending attempt, never the
    /// local readable archive.
    pub fn attempt_wire(&self, fence: u64, id: &str) -> Result<AttemptDescriptor, Error> {
        let r = self.retry_send(fence, id)?;
        let b = r.operation()?;
        match b.attempt {
            Some(attempt) if b.status == "pending" => Ok(attempt),
            _ => Err(Error::Invalid),
        }
    }

    /// Records that the server retired this attempt's terminal receipt. Drops
    /// retired `"control"` attempts and their logical records to reclaim
    /// namespace budget.
    pub fn note_retired(&self, snap: &Snapshot, id: &str) -> Result<(), Error> {
        self.update(|tx| {
            let mut table = tx
                .open_table(DATA_TABLE)
                .map_err(|e| Error::Backend(e.to_string()))?;
            let mut c = self.fence(&table, snap)?;
            let out_ref = Ref::new(OUTBOX, id);
            if !snap.records.contains_key(&out_ref) {
                return Err(Error::Invalid);
            }
            self.cas(&table, snap)?;
            let r = self.get(&table, &out_ref)?;
            if r.revision == 0 {
                return Err(Error::Invalid);
            }
            let b: OutboundRecord = serde_json::from_slice(&r.data).map_err(|_| Error::Invalid)?;
            let Some(ref attempt) = b.attempt else {
                return Err(Error::Invalid);
            };
            if b.receipt.is_none() || attempt.manifest.account_epoch != c.account_epoch {
                return Err(Error::Invalid);
            }
            let seq = attempt_sequence(&attempt.manifest.attempt_id).map_err(|_| Error::Invalid)?;
            if attempt_id(&attempt.manifest) != id {
                return Err(Error::Invalid);
            }
            let mut mark = match &c.retired {
                Some(r) if r.epoch == c.account_epoch => r.clone(),
                _ => RetiredMark {
                    epoch: c.account_epoch,
                    through: 0,
                    above: Vec::new(),
                },
            };
            if !mark.has(seq) {
                mark.above.push(seq);
                mark.above.sort_unstable();
                while mark.above.first().copied() == Some(mark.through + 1) {
                    mark.through += 1;
                    mark.above.remove(0);
                }
                if mark.above.len() > 1024 {
                    return Err(Error::Exhausted);
                }
                c.retired = Some(mark);
            }
            if attempt.manifest.purpose == "control" {
                self.drop_control(&mut table, &mut c, id, &b)?;
            }
            self.changes(&mut table, c, snap, BTreeMap::new())
        })
    }

    fn drop_control(
        &self,
        table: &mut redb::Table<'_, &'static [u8], &'static [u8]>,
        c: &mut Control,
        id: &str,
        b: &OutboundRecord,
    ) -> Result<(), Error> {
        let Some(ref attempt) = b.attempt else {
            return Ok(());
        };
        let lr = Ref::new(LOGICAL, &attempt.manifest.logical_id);
        let v = self.get(table, &lr)?;
        if v.revision > 0
            && let Ok(l) = serde_json::from_slice::<LogicalRecord>(&v.data)
            && l.attempt_id == id
        {
            self.drop_record(table, c, &lr)?;
        }
        self.drop_record(table, c, &Ref::new(OUTBOX, id))
    }

    /// Delete-only sweep that removes up to `limit` (1..=1000) retired control
    /// attempts of the current account epoch, returning `(deleted, next_after)`.
    pub fn forget_retired_controls(
        &self,
        fence: u64,
        after: &str,
        limit: usize,
    ) -> Result<(usize, String), Error> {
        if !(1..=1000).contains(&limit) {
            return Err(Error::Invalid);
        }
        self.update(|tx| {
            let mut table = tx
                .open_table(DATA_TABLE)
                .map_err(|e| Error::Backend(e.to_string()))?;
            let mut c = self.fence_by_id(&table, fence)?;
            let Some(retired) = c.retired.clone().filter(|r| r.epoch == c.account_epoch) else {
                return Ok((0, String::new()));
            };
            let prefix = format!("{{\"Kind\":\"{OUTBOX}\",\"ID\":").into_bytes();
            let start = if after.is_empty() {
                prefix.clone()
            } else {
                encode_ref(&Ref::new(OUTBOX, after))
            };
            let mut list: Vec<(String, OutboundRecord)> = Vec::new();
            let mut next = String::new();
            {
                let iter = table.range(start.as_slice()..).map_err(map_storage_err)?;
                for item in iter {
                    let (k, _) = item.map_err(map_storage_err)?;
                    let kb = k.value();
                    if !kb.starts_with(&prefix) {
                        break;
                    }
                    if !after.is_empty() && kb == start.as_slice() {
                        continue;
                    }
                    if list.len() == limit {
                        next = list[limit - 1].0.clone();
                        break;
                    }
                    let r = decode_ref(kb).ok_or(Error::Corrupt)?;
                    let v = self.get(&table, &r)?;
                    let Ok(b) = serde_json::from_slice::<OutboundRecord>(&v.data) else {
                        continue;
                    };
                    let (Some(attempt), Some(_)) = (&b.attempt, &b.receipt) else {
                        continue;
                    };
                    let m = &attempt.manifest;
                    let Ok(seq) = attempt_sequence(&m.attempt_id) else {
                        continue;
                    };
                    if m.purpose != "control"
                        || m.account_epoch != c.account_epoch
                        || attempt_id(m) != r.id
                        || !retired.has(seq)
                    {
                        continue;
                    }
                    list.push((r.id, b));
                }
            }
            for (id, b) in &list {
                self.drop_control(&mut table, &mut c, id, b)?;
            }
            let n = list.len();
            if n == 0 {
                return Ok((0, next));
            }
            self.put_control(&mut table, &c)?;
            Ok((n, next))
        })
    }

    /// Deletes the inbox record of an acknowledged received control message.
    pub fn forget_received(&self, snap: &Snapshot, id: &str) -> Result<(), Error> {
        if !valid_id(id) {
            return Err(Error::Invalid);
        }
        self.update(|tx| {
            let mut table = tx
                .open_table(DATA_TABLE)
                .map_err(|e| Error::Backend(e.to_string()))?;
            let mut c = self.fence(&table, snap)?;
            self.cas(&table, snap)?;
            self.drop_record(&mut table, &mut c, &Ref::new(INBOX, id))?;
            self.put_control(&mut table, &c)
        })
    }
}
