//! Olm message admission transactions (snapshot, begin, put_part, status, abort,
//! finalize) and Go-compatible wire JSON helpers (port of
//! `internal/store/olm_admission.go`).

use std::collections::HashMap;

use noxa_admission::{
    Copy as AdmissionCopy, Error as AdmissionError, MAX_CONTROL_TTL, MAX_PART_BYTES, MAX_PARTS,
    MAX_PENDING_CONTROLS, Manifest, Receipt, attempt_sequence, check_envelope, control_target,
    digest, open,
};
use noxa_gocompat_json::{self as go_json, Decode as _};
use noxa_olmdir::valid_text;
use time::OffsetDateTime;
use tokio_postgres::Transaction;

use crate::conversation::lock_conversation;
use crate::error::Error;
use crate::olm_delivery::{delivery_id, next_delivery_place};
use crate::olm_directory::lock_olm_device;
use crate::olm_expiry::expire_olm_attempts_tx;
use crate::olm_pending::{OLM_PENDING_DEVICE_CONTROL_COPIES, pending_limit};
use crate::olm_rosters::{
    OlmRosterSnapshot, lock_olm_rosters, read_olm_control_roster, read_olm_roster,
};
use crate::store::{Store, new_uuid_v4};

/// Authenticated sender device identity derived from the live session.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OlmSource {
    pub server: String,
    pub principal: String,
    pub device: String,
    pub signing: String,
    pub account_epoch: i64,
    pub allow_groups: bool,
}

impl OlmSource {
    fn matches(&self, m: &Manifest) -> bool {
        self.server == m.server
            && self.principal == m.sender
            && self.device == m.device
            && self.account_epoch == m.account_epoch
    }
}

/// One device that received a copy during [`Store::finalize_olm_attempt_delivered`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OlmDeliveredDevice {
    pub principal: String,
    pub device: String,
}

pub(crate) enum LoadedAttempt {
    Found(Box<Manifest>, Receipt),
    Absent,
    Retired(Receipt),
}

/// Encodes `Receipt` identically to Go's `json.Marshal(admission.Receipt)`.
pub(crate) fn encode_receipt(r: &Receipt) -> Vec<u8> {
    let mut out = Vec::with_capacity(256);
    out.extend_from_slice(br#"{"state":"#);
    go_json::write_string(&mut out, &r.state);
    out.extend_from_slice(br#","attempt_id":"#);
    go_json::write_string(&mut out, &r.attempt_id);
    out.extend_from_slice(br#","digest":"#);
    go_json::write_string(&mut out, &r.digest);
    out.extend_from_slice(br#","server":"#);
    go_json::write_string(&mut out, &r.server);
    out.extend_from_slice(format!(r#","account_epoch":{}"#, r.account_epoch).as_bytes());
    out.extend_from_slice(br#","logical_id":"#);
    go_json::write_string(&mut out, &r.logical_id);
    if !r.message_id.is_empty() {
        out.extend_from_slice(br#","message_id":"#);
        go_json::write_string(&mut out, &r.message_id);
    }
    if !r.reason.is_empty() {
        out.extend_from_slice(br#","reason":"#);
        go_json::write_string(&mut out, &r.reason);
    }
    out.push(b'}');
    out
}

/// Encodes `Copy` identically to Go's `json.Marshal(admission.Copy)`.
pub(crate) fn encode_copy(c: &AdmissionCopy) -> Result<Vec<u8>, Error> {
    let mut out = Vec::with_capacity(256 + c.envelope.as_ref().map_or(0, Vec::len));
    out.extend_from_slice(br#"{"principal":"#);
    go_json::write_string(&mut out, &c.principal);
    out.extend_from_slice(br#","device":"#);
    go_json::write_string(&mut out, &c.device);
    out.extend_from_slice(format!(r#","account_epoch":{}"#, c.account_epoch).as_bytes());
    out.extend_from_slice(br#","session_id":"#);
    go_json::write_string(&mut out, &c.session_id);
    if !c.claim_id.is_empty() {
        out.extend_from_slice(br#","claim_id":"#);
        go_json::write_string(&mut out, &c.claim_id);
    }
    out.extend_from_slice(br#","envelope":"#);
    go_json::marshal_raw(&mut out, c.envelope.as_deref(), 2)
        .map_err(|e| Error::message(format!("encoding olm copy: {e}")))?;
    out.push(b'}');
    Ok(out)
}

pub(crate) async fn source_authority(
    tx: &Transaction<'_>,
    a: &OlmSource,
    current: bool,
) -> Result<(), Error> {
    let d = lock_olm_device(tx, &a.principal, &a.device).await?;
    if a.signing.is_empty() || d.ed25519_public != a.signing {
        return Err(Error::OlmAuthority);
    }
    if current {
        let row = tx
            .query_opt(
                "SELECT account_epoch FROM olm_directory_state WHERE device_id = $1",
                &[&a.device],
            )
            .await
            .map_err(|e| Error::database("checking olm account epoch", e))?;
        match row {
            None => return Err(Error::OlmAccountChanged),
            Some(r) if r.get::<_, i64>(0) != a.account_epoch => {
                return Err(Error::OlmAccountChanged);
            }
            Some(_) => {}
        }
    }
    Ok(())
}

/// Every Olm transaction locks in this order: conversation, rosters by name,
/// devices, the attempt, one-time keys, and the budget last. A wait that is too
/// long fails as retryable and leaves no receipt.
pub(crate) async fn admission_timeout(tx: &Transaction<'_>) -> Result<(), Error> {
    tx.execute("SET LOCAL lock_timeout = '1s'", &[])
        .await
        .map_err(|e| Error::database("setting admission lock timeout", e))?;
    Ok(())
}

/// Serializes everybody who raises a server-wide sum, from the check to the
/// commit. Taken last, after the rows are written: whoever holds it waits for
/// nothing any more, so it is short and in no deadlock. The next statement sees
/// what its former holders committed. Who only lowers a sum needs no lock.
async fn admission_budget(tx: &Transaction<'_>) -> Result<(), Error> {
    // PostgreSQL does not notice when a request gives up after 5 seconds: end
    // the wait before that, also after waits for the rows, or it keeps its
    // place, its rows and its connection.
    tx.execute("SET LOCAL lock_timeout = '2s'", &[])
        .await
        .map_err(|e| Error::database("setting olm budget lock timeout", e))?;
    tx.execute(
        "SELECT pg_advisory_xact_lock(hashtextextended('olm-admission-budget', 0))",
        &[],
    )
    .await
    .map_err(|e| Error::database("locking olm admission budget", e))?;
    Ok(())
}

pub(crate) async fn source_lock(
    tx: &Transaction<'_>,
    a: &OlmSource,
    current: bool,
) -> Result<(), Error> {
    let _ = lock_olm_rosters(tx, std::slice::from_ref(&a.principal)).await?;
    source_authority(tx, a, current).await
}

async fn admission_principals(
    tx: &Transaction<'_>,
    a: &OlmSource,
    scope: &str,
    peer: &str,
    conversation: &str,
    revision: i64,
    epoch: i64,
) -> Result<Vec<String>, Error> {
    if scope == "direct" {
        if !valid_text(peer) {
            return Err(AdmissionError::Invalid.into());
        }
        let mut ps = vec![a.principal.clone()];
        if peer != a.principal {
            ps.push(peer.to_owned());
        }
        return Ok(ps);
    }
    if scope != "group" || !a.allow_groups {
        return Err(AdmissionError::Invalid.into());
    }
    let c = lock_conversation(tx, conversation, true).await?;
    let Some(member) = c.member(&a.principal) else {
        return Err(Error::OlmAuthority);
    };
    if member.pending {
        return Err(Error::OlmAuthority);
    }
    if revision != 0 && (c.revision != revision || c.epoch != epoch) {
        return Err(Error::OlmConflict);
    }
    let ps: Vec<String> = c
        .members
        .iter()
        .filter(|m| !m.pending)
        .map(|m| m.unique_id.clone())
        .collect();
    if ps.len() > 16 {
        return Err(Error::OlmLimit);
    }
    Ok(ps)
}

fn make_receipt(m: &Manifest, state: &str, reason: &str) -> Receipt {
    let b = m.bytes().unwrap_or_default();
    Receipt {
        state: state.to_owned(),
        attempt_id: m.attempt_id.clone(),
        digest: digest(&b),
        server: m.server.clone(),
        account_epoch: m.account_epoch,
        logical_id: m.logical_id.clone(),
        message_id: String::new(),
        reason: reason.to_owned(),
    }
}

/// Locks the attempt. The caller already holds its source, see
/// [`admission_timeout`].
pub(crate) async fn load_attempt(
    tx: &Transaction<'_>,
    a: &OlmSource,
    id: &str,
) -> Result<LoadedAttempt, Error> {
    read_attempt(tx, a, id, " FOR UPDATE").await
}

async fn read_attempt(
    tx: &Transaction<'_>,
    a: &OlmSource,
    id: &str,
    lock: &str,
) -> Result<LoadedAttempt, Error> {
    let seq = attempt_sequence(id)?;
    let retired: i64 = tx
        .query_one(
            "SELECT COALESCE((\
                SELECT retired_through FROM olm_attempt_fences \
                WHERE server = $1 AND device_id = $2 AND account_epoch = $3\
             ), 0)",
            &[&a.server, &a.device, &a.account_epoch],
        )
        .await
        .map_err(|e| Error::database("loading olm attempt fence", e))?
        .get(0);
    if seq <= retired {
        return Ok(LoadedAttempt::Retired(Receipt {
            state: "retired".to_owned(),
            attempt_id: id.to_owned(),
            server: a.server.clone(),
            account_epoch: a.account_epoch,
            ..Receipt::default()
        }));
    }

    let row = tx
        .query_opt(
            &format!(
                "SELECT manifest, receipt FROM olm_attempts \
                 WHERE server = $1 AND device_id = $2 AND account_epoch = $3 \
                   AND attempt_id = $4 AND sender = $5{lock}"
            ),
            &[&a.server, &a.device, &a.account_epoch, &id, &a.principal],
        )
        .await
        .map_err(|e| Error::database("loading olm attempt", e))?;
    let Some(row) = row else {
        // Recheck fence under READ COMMITTED in case retirement committed between reads.
        let retired_now: i64 = tx
            .query_one(
                "SELECT COALESCE((\
                    SELECT retired_through FROM olm_attempt_fences \
                    WHERE server = $1 AND device_id = $2 AND account_epoch = $3\
                 ), 0)",
                &[&a.server, &a.device, &a.account_epoch],
            )
            .await
            .map_err(|e| Error::database("rechecking olm attempt fence", e))?
            .get(0);
        if seq <= retired_now {
            return Ok(LoadedAttempt::Retired(Receipt {
                state: "retired".to_owned(),
                attempt_id: id.to_owned(),
                server: a.server.clone(),
                account_epoch: a.account_epoch,
                ..Receipt::default()
            }));
        }
        return Ok(LoadedAttempt::Absent);
    };
    let mb: Vec<u8> = row.get(0);
    let rb: Vec<u8> = row.get(1);
    let mut m = Manifest::default();
    m.decode(&mb)
        .map_err(|e| Error::message(format!("decoding olm manifest: {e:?}")))?;
    let mut r = Receipt::default();
    r.decode(&rb)
        .map_err(|e| Error::message(format!("decoding olm receipt: {e:?}")))?;
    Ok(LoadedAttempt::Found(Box::new(m), r))
}

pub(crate) async fn save_receipt(
    tx: &Transaction<'_>,
    a: &OlmSource,
    r: &Receipt,
) -> Result<(), Error> {
    let b = encode_receipt(r);
    let b_slice = b.as_slice();
    tx.execute(
        "UPDATE olm_attempts SET state = $5, receipt = $6 \
         WHERE server = $1 AND device_id = $2 AND account_epoch = $3 AND attempt_id = $4",
        &[
            &a.server,
            &a.device,
            &a.account_epoch,
            &r.attempt_id,
            &r.state,
            &b_slice,
        ],
    )
    .await
    .map_err(|e| Error::database("saving olm receipt", e))?;
    if r.state != "staging" {
        tx.execute(
            "DELETE FROM olm_parts \
             WHERE server = $1 AND device_id = $2 AND account_epoch = $3 AND attempt_id = $4",
            &[&a.server, &a.device, &a.account_epoch, &r.attempt_id],
        )
        .await
        .map_err(|e| Error::database("deleting olm parts", e))?;
    }
    Ok(())
}

/// Open attempts of the whole server, and the bytes of their manifests.
const MAX_OPEN_ATTEMPTS: i64 = 1024;
const MAX_OPEN_MANIFEST_BYTES: i64 = 128 << 20;

async fn insert_attempt(
    tx: &Transaction<'_>,
    a: &OlmSource,
    m: &Manifest,
    state: &str,
) -> Result<Receipt, Error> {
    let r = make_receipt(m, state, "");
    let seq = attempt_sequence(&m.attempt_id)?;
    let retired: i64 = tx
        .query_one(
            "SELECT COALESCE((\
                SELECT retired_through FROM olm_attempt_fences \
                WHERE server = $1 AND device_id = $2 AND account_epoch = $3\
             ), 0)",
            &[&a.server, &a.device, &a.account_epoch],
        )
        .await
        .map_err(|e| Error::database("checking olm attempt fence", e))?
        .get(0);
    if seq <= retired {
        return Err(Error::OlmRetired);
    }
    if seq > retired.saturating_add(10_000) {
        return Err(Error::OlmLimit);
    }

    let b = m.bytes()?;
    let rb = encode_receipt(&r);

    let _ = expire_olm_attempts_tx(tx, 4, &a.device).await?;
    let _ = expire_olm_attempts_tx(tx, 200, "").await?;

    let dev_row = tx
        .query_one(
            "SELECT count(*), count(*) FILTER(WHERE state = 'staging' \
                 AND deadline > EXTRACT(EPOCH FROM now())::bigint) \
             FROM olm_attempts WHERE device_id = $1",
            &[&a.device],
        )
        .await
        .map_err(|e| Error::database("counting device olm attempts", e))?;
    let retained: i64 = dev_row.get(0);
    let open_cnt: i64 = dev_row.get(1);

    let staging = state == "staging";
    if retained >= 10_000 || (staging && open_cnt >= 4) {
        return Err(Error::OlmLimit);
    }

    let b_slice = b.as_slice();
    let rb_slice = rb.as_slice();
    tx.execute(
        "INSERT INTO olm_attempts\
         (server, sender, device_id, account_epoch, attempt_id, logical_id, manifest, digest, deadline, state, receipt) \
         VALUES($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)",
        &[
            &a.server,
            &a.principal,
            &a.device,
            &a.account_epoch,
            &m.attempt_id,
            &m.logical_id,
            &b_slice,
            &r.digest,
            &m.deadline,
            &state,
            &rb_slice,
        ],
    )
    .await
    .map_err(|e| Error::database("inserting olm attempt", e))?;

    if staging {
        admission_budget(tx).await?;
        // What ran out does not count: somebody else may be removing it.
        let row = tx
            .query_one(
                "SELECT count(*), COALESCE(sum(octet_length(manifest)), 0) \
                 FROM olm_attempts WHERE state = 'staging' \
                   AND deadline > EXTRACT(EPOCH FROM now())::bigint",
                &[],
            )
            .await
            .map_err(|e| Error::database("counting global olm attempts", e))?;
        // Both include this attempt.
        let (total, wire): (i64, i64) = (row.get(0), row.get(1));
        if total > MAX_OPEN_ATTEMPTS || wire - b.len() as i64 >= MAX_OPEN_MANIFEST_BYTES {
            return Err(Error::OlmLimit);
        }
    }
    Ok(r)
}

/// Locks an attempt that was read before: `Err` holds the receipt if it ended
/// meanwhile.
async fn still_open(
    tx: &Transaction<'_>,
    a: &OlmSource,
    id: &str,
) -> Result<Result<Receipt, Receipt>, Error> {
    match load_attempt(tx, a, id).await? {
        LoadedAttempt::Absent => Err(Error::NotFound),
        LoadedAttempt::Found(_, r) if r.state == "staging" => Ok(Ok(r)),
        LoadedAttempt::Found(_, r) | LoadedAttempt::Retired(r) => Ok(Err(r)),
    }
}

fn control_coverage(m: &Manifest, snap: &OlmRosterSnapshot) -> bool {
    let (target, ok) = control_target(m);
    if !ok || m.rosters.len() != snap.rosters.len() {
        return false;
    }
    let rs: HashMap<&str, i64> = m
        .rosters
        .iter()
        .map(|r| (r.principal.as_str(), r.version))
        .collect();
    for r in &snap.rosters {
        if rs.get(r.principal.as_str()).copied() != Some(r.version) {
            return false;
        }
    }
    let mut found = false;
    let mut local = false;
    for t in &snap.targets {
        for mt in &m.targets {
            if mt == t {
                if !t.local && *t == target {
                    found = true;
                }
                if t.local {
                    local = true;
                }
            }
        }
    }
    found && local
}

pub(crate) fn equal_coverage(m: &Manifest, snap: &OlmRosterSnapshot) -> bool {
    if m.purpose == "control" {
        return control_coverage(m, snap);
    }
    if m.targets.len() != snap.targets.len() || m.rosters.len() != snap.rosters.len() {
        return false;
    }
    let rs: HashMap<&str, i64> = m
        .rosters
        .iter()
        .map(|r| (r.principal.as_str(), r.version))
        .collect();
    for r in &snap.rosters {
        if rs.get(r.principal.as_str()).copied() != Some(r.version) {
            return false;
        }
    }
    let ts: HashMap<&str, &noxa_admission::Target> =
        m.targets.iter().map(|t| (t.device.as_str(), t)).collect();
    for t in &snap.targets {
        if ts.get(t.device.as_str()).copied() != Some(t) {
            return false;
        }
    }
    true
}

impl Store {
    /// Reads the current roster versions and target devices for a direct or
    /// group Olm admission attempt.
    pub async fn olm_snapshot(
        &self,
        a: &OlmSource,
        scope: &str,
        peer: &str,
        conversation: &str,
    ) -> Result<OlmRosterSnapshot, Error> {
        self.olm_snapshot_inner(a, scope, peer, conversation, "")
            .await
    }

    /// Reads the minimal control snapshot containing only the local device and
    /// `target`.
    pub async fn olm_control_snapshot(
        &self,
        a: &OlmSource,
        peer: &str,
        target: &str,
    ) -> Result<OlmRosterSnapshot, Error> {
        if !valid_text(target) {
            return Err(AdmissionError::Invalid.into());
        }
        self.olm_snapshot_inner(a, "direct", peer, "", target).await
    }

    async fn olm_snapshot_inner(
        &self,
        a: &OlmSource,
        scope: &str,
        peer: &str,
        conversation: &str,
        target: &str,
    ) -> Result<OlmRosterSnapshot, Error> {
        let mut client = self.get_client("reading olm snapshot").await?;
        let tx = client
            .transaction()
            .await
            .map_err(|e| Error::database("reading olm snapshot", e))?;

        let body_res: Result<OlmRosterSnapshot, Error> = async {
            tx.execute("SET LOCAL lock_timeout = '1s'", &[])
                .await
                .map_err(|e| Error::database("setting snapshot lock timeout", e))?;

            let ps = admission_principals(&tx, a, scope, peer, conversation, 0, 0).await?;
            let mut snap = if !target.is_empty() {
                read_olm_control_roster(&tx, a, peer, target).await?
            } else {
                read_olm_roster(&tx, &ps, a).await?
            };
            source_authority(&tx, a, true).await?;
            if scope == "group" {
                let c = lock_conversation(&tx, conversation, false).await?;
                snap.revision = c.revision;
                snap.epoch = c.epoch;
            }
            Ok(snap)
        }
        .await;

        let snap = match body_res {
            Ok(s) => s,
            Err(err) => {
                let _ = tx.rollback().await;
                return Err(err);
            }
        };
        tx.commit()
            .await
            .map_err(|e| Error::database("committing olm snapshot", e))?;
        Ok(snap)
    }

    /// Begins (or idempotently replays) a staged Olm admission attempt.
    pub async fn begin_olm_attempt(&self, a: &OlmSource, m: &Manifest) -> Result<Receipt, Error> {
        m.validate()?;
        if !a.matches(m) {
            return Err(Error::OlmAuthority);
        }
        let mut client = self.get_client("beginning olm attempt").await?;
        let tx = client
            .transaction()
            .await
            .map_err(|e| Error::database("beginning olm attempt", e))?;

        let body_res: Result<Receipt, Error> = async {
            admission_timeout(&tx).await?;
            source_lock(&tx, a, true).await?;
            match load_attempt(&tx, a, &m.attempt_id).await? {
                LoadedAttempt::Retired(r) => Ok(r),
                LoadedAttempt::Found(old, r) => {
                    let b = m.bytes()?;
                    let ob = old.bytes()?;
                    if b != ob {
                        return Err(Error::OlmConflict);
                    }
                    Ok(r)
                }
                LoadedAttempt::Absent => {
                    let now = OffsetDateTime::now_utc().unix_timestamp();
                    if m.deadline <= now
                        || m.deadline > now.saturating_add(3600)
                        || (m.purpose == "control"
                            && m.deadline > now.saturating_add(MAX_CONTROL_TTL))
                    {
                        return Err(AdmissionError::Invalid.into());
                    }
                    insert_attempt(&tx, a, m, "staging").await
                }
            }
        }
        .await;

        let r = match body_res {
            Ok(v) => v,
            Err(err) => {
                let _ = tx.rollback().await;
                return Err(err);
            }
        };
        tx.commit()
            .await
            .map_err(|e| Error::database("committing olm begin", e))?;
        Ok(r)
    }

    /// Uploads one part of a staged Olm admission attempt, verifying its
    /// manifest length and SHA-256 digest.
    pub async fn put_olm_part(
        &self,
        a: &OlmSource,
        id: &str,
        index: usize,
        data: &[u8],
    ) -> Result<(), Error> {
        if !valid_text(id) || data.len() > MAX_PART_BYTES || index >= MAX_PARTS {
            return Err(AdmissionError::Invalid.into());
        }
        let mut client = self.get_client("storing olm part").await?;
        let tx = client
            .transaction()
            .await
            .map_err(|e| Error::database("storing olm part", e))?;

        enum PartOutcome {
            CommitOk,
            CommitThenConflict,
        }

        let body_res: Result<PartOutcome, Error> = async {
            tx.execute("SET LOCAL lock_timeout = '1s'", &[])
                .await
                .map_err(|e| Error::database("setting olm part lock timeout", e))?;

            source_lock(&tx, a, true).await?;
            let (m, mut r) = match load_attempt(&tx, a, id).await? {
                LoadedAttempt::Retired(_) => return Err(Error::OlmRetired),
                LoadedAttempt::Absent => return Err(Error::NotFound),
                LoadedAttempt::Found(m, r) => (m, r),
            };

            if index >= m.parts.len()
                || m.parts[index].length != data.len() as i64
                || m.parts[index].digest != digest(data)
            {
                return Err(Error::OlmConflict);
            }
            if r.state == "accepted" {
                return Ok(PartOutcome::CommitOk);
            }
            if r.state != "staging" {
                return Err(Error::OlmConflict);
            }
            let now = OffsetDateTime::now_utc().unix_timestamp();
            if m.deadline <= now {
                r.state = "rejected".to_owned();
                r.reason = "deadline".to_owned();
                save_receipt(&tx, a, &r).await?;
                return Ok(PartOutcome::CommitThenConflict);
            }
            let part_num = index as i32;
            tx.execute(
                "INSERT INTO olm_parts(server, device_id, account_epoch, attempt_id, part_number, data) \
                 VALUES($1, $2, $3, $4, $5, $6) ON CONFLICT DO NOTHING",
                &[&a.server, &a.device, &a.account_epoch, &id, &part_num, &data],
            )
            .await
            .map_err(|e| Error::database("inserting olm part", e))?;
            Ok(PartOutcome::CommitOk)
        }
        .await;

        match body_res {
            Ok(PartOutcome::CommitOk) => {
                tx.commit()
                    .await
                    .map_err(|e| Error::database("committing olm part", e))?;
                Ok(())
            }
            Ok(PartOutcome::CommitThenConflict) => {
                tx.commit()
                    .await
                    .map_err(|e| Error::database("committing expired olm part", e))?;
                Err(Error::OlmConflict)
            }
            Err(err) => {
                let _ = tx.rollback().await;
                Err(err)
            }
        }
    }

    /// Returns the durable receipt status of an Olm admission attempt (`absent`,
    /// `staging`, `accepted`, `rejected`, `aborted`, or `retired`).
    pub async fn olm_attempt_status(&self, a: &OlmSource, id: &str) -> Result<Receipt, Error> {
        if !valid_text(id) {
            return Err(AdmissionError::Invalid.into());
        }
        let mut client = self.get_client("loading olm attempt status").await?;
        let tx = client
            .transaction()
            .await
            .map_err(|e| Error::database("loading olm attempt status", e))?;

        let body_res: Result<Receipt, Error> = async {
            source_lock(&tx, a, false).await?;
            match read_attempt(&tx, a, id, "").await? {
                LoadedAttempt::Retired(r) | LoadedAttempt::Found(_, r) => Ok(r),
                LoadedAttempt::Absent => Ok(Receipt {
                    state: "absent".to_owned(),
                    attempt_id: id.to_owned(),
                    server: a.server.clone(),
                    account_epoch: a.account_epoch,
                    ..Receipt::default()
                }),
            }
        }
        .await;

        let r = match body_res {
            Ok(v) => v,
            Err(err) => {
                let _ = tx.rollback().await;
                return Err(err);
            }
        };
        tx.commit()
            .await
            .map_err(|e| Error::database("committing olm attempt status", e))?;
        Ok(r)
    }

    /// Terminally aborts an unsubmitted or staging Olm attempt.
    pub async fn abort_olm_attempt(&self, a: &OlmSource, m: &Manifest) -> Result<Receipt, Error> {
        m.validate()?;
        if !a.matches(m) {
            return Err(Error::OlmAuthority);
        }
        let mut client = self.get_client("aborting olm attempt").await?;
        let tx = client
            .transaction()
            .await
            .map_err(|e| Error::database("aborting olm attempt", e))?;

        let body_res: Result<Receipt, Error> = async {
            admission_timeout(&tx).await?;
            source_lock(&tx, a, false).await?;
            match load_attempt(&tx, a, &m.attempt_id).await? {
                LoadedAttempt::Retired(r) => Ok(r),
                LoadedAttempt::Absent => insert_attempt(&tx, a, m, "aborted").await,
                LoadedAttempt::Found(old, mut r) => {
                    let b = m.bytes()?;
                    let ob = old.bytes()?;
                    if b != ob {
                        return Err(Error::OlmConflict);
                    }
                    if r.state == "staging" {
                        r.state = "aborted".to_owned();
                        save_receipt(&tx, a, &r).await?;
                    }
                    Ok(r)
                }
            }
        }
        .await;

        let r = match body_res {
            Ok(v) => v,
            Err(err) => {
                let _ = tx.rollback().await;
                return Err(err);
            }
        };
        tx.commit()
            .await
            .map_err(|e| Error::database("committing olm abort", e))?;
        Ok(r)
    }

    /// Finalizes a staged Olm attempt and returns its terminal receipt.
    pub async fn finalize_olm_attempt(&self, a: &OlmSource, id: &str) -> Result<Receipt, Error> {
        let (r, _) = self.finalize_olm_attempt_delivered(a, id).await?;
        Ok(r)
    }

    /// Finalizes a staged Olm attempt, returning `(receipt, delivered_devices)`.
    /// `delivered_devices` is non-empty only when THIS call transitioned the
    /// attempt from `staging` to `accepted`.
    pub async fn finalize_olm_attempt_delivered(
        &self,
        a: &OlmSource,
        id: &str,
    ) -> Result<(Receipt, Vec<OlmDeliveredDevice>), Error> {
        let (r, mut delivered) = self.finalize_olm_attempt_inner(a, id).await?;
        if r.state != "accepted" {
            delivered.clear();
        }
        Ok((r, delivered))
    }

    /// Whether `incoming` fits next to the pending bytes of everybody, of which
    /// this transaction already wrote `own`. Exact under [`admission_budget`].
    async fn check_global_bytes(
        &self,
        tx: &Transaction<'_>,
        incoming: i64,
        own: i64,
        control: bool,
    ) -> Result<(), Error> {
        let pending: i64 = tx
            .query_one(
                "SELECT COALESCE(sum(copy_bytes), 0) FROM olm_deliveries WHERE state = 'pending'",
                &[],
            )
            .await
            .map_err(|e| Error::database("checking global pending olm bytes", e))?
            .get(0);
        let global = pending - own;
        self.note_pending_usage(global);
        let limit = self.olm_pending_budgets().global_bytes;
        if global.saturating_add(incoming) > pending_limit(limit, control) {
            self.note_pending_refusal("global", global);
            return Err(Error::OlmLimit);
        }
        Ok(())
    }

    async fn finalize_olm_attempt_inner(
        &self,
        a: &OlmSource,
        id: &str,
    ) -> Result<(Receipt, Vec<OlmDeliveredDevice>), Error> {
        let mut client = self.get_client("finalizing olm attempt").await?;
        let tx = client
            .transaction()
            .await
            .map_err(|e| Error::database("finalizing olm attempt", e))?;

        let budgets = self.olm_pending_budgets();

        let body_res: Result<(Receipt, Vec<OlmDeliveredDevice>), Error> = async {
            admission_timeout(&tx).await?;
            // Only the manifest, which never changes, says what to lock first.
            let (m, mut r) = match read_attempt(&tx, a, id, "").await? {
                LoadedAttempt::Retired(r) => {
                    source_lock(&tx, a, true).await?;
                    return Ok((r, Vec::new()));
                }
                LoadedAttempt::Absent => return Err(Error::NotFound),
                LoadedAttempt::Found(m, r) => (m, r),
            };
            if r.state != "staging" {
                source_lock(&tx, a, true).await?;
                return Ok((r, Vec::new()));
            }

            let ps = match admission_principals(
                &tx,
                a,
                &m.scope,
                &m.peer,
                &m.conversation,
                m.revision,
                m.epoch,
            )
            .await
            {
                Ok(ps) => ps,
                Err(err) => {
                    source_lock(&tx, a, true).await?;
                    if err.is_olm_conflict() || err.is_olm_authority() || err.is_not_found() {
                        r = match still_open(&tx, a, id).await? {
                            Ok(r) => r,
                            Err(done) => return Ok((done, Vec::new())),
                        };
                        r.state = "rejected".to_owned();
                        r.reason = "membership".to_owned();
                        save_receipt(&tx, a, &r).await?;
                        return Ok((r, Vec::new()));
                    }
                    return Err(err);
                }
            };

            let snap = if m.purpose == "control" {
                let (target, ok) = control_target(&m);
                if !ok {
                    return Err(AdmissionError::Invalid.into());
                }
                read_olm_control_roster(&tx, a, &m.peer, &target.device).await?
            } else {
                read_olm_roster(&tx, &ps, a).await?
            };
            source_authority(&tx, a, true).await?;
            r = match still_open(&tx, a, id).await? {
                Ok(r) => r,
                Err(done) => return Ok((done, Vec::new())),
            };

            let now = OffsetDateTime::now_utc().unix_timestamp();
            if m.deadline <= now {
                r.state = "rejected".to_owned();
                r.reason = "deadline".to_owned();
                save_receipt(&tx, a, &r).await?;
                return Ok((r, Vec::new()));
            }
            if !equal_coverage(&m, &snap) {
                r.state = "rejected".to_owned();
                r.reason = "roster".to_owned();
                save_receipt(&tx, a, &r).await?;
                return Ok((r, Vec::new()));
            }

            let mut parts: Vec<Option<Vec<u8>>> = vec![None; m.parts.len()];
            let part_rows = tx
                .query(
                    "SELECT part_number, data FROM olm_parts \
                     WHERE server = $1 AND device_id = $2 AND account_epoch = $3 AND attempt_id = $4 \
                     ORDER BY part_number",
                    &[&a.server, &a.device, &a.account_epoch, &id],
                )
                .await
                .map_err(|e| Error::database("loading olm parts", e))?;
            for row in part_rows {
                let n: i32 = row.get(0);
                let data: Vec<u8> = row.get(1);
                let Ok(idx) = usize::try_from(n) else {
                    return Err(AdmissionError::Invalid.into());
                };
                if idx >= parts.len() {
                    return Err(AdmissionError::Invalid.into());
                }
                parts[idx] = Some(data);
            }
            let mut present_parts = Vec::with_capacity(parts.len());
            for p in parts {
                let Some(bytes) = p else {
                    return Err(Error::OlmIncomplete);
                };
                present_parts.push(bytes);
            }

            let Ok(mut copies) = open(&m, &present_parts) else {
                r.state = "rejected".to_owned();
                r.reason = "invalid".to_owned();
                save_receipt(&tx, a, &r).await?;
                return Ok((r, Vec::new()));
            };
            for c in &copies {
                if check_envelope(&m, c).is_err() {
                    r.state = "rejected".to_owned();
                    r.reason = "binding".to_owned();
                    save_receipt(&tx, a, &r).await?;
                    return Ok((r, Vec::new()));
                }
            }

            let logical_exists: bool = tx
                .query_one(
                    "SELECT EXISTS(SELECT 1 FROM olm_messages WHERE server = $1 AND sender = $2 AND logical_id = $3)",
                    &[&a.server, &a.principal, &m.logical_id],
                )
                .await
                .map_err(|e| Error::database("checking olm logical replay", e))?
                .get(0);
            if logical_exists {
                r.state = "rejected".to_owned();
                r.reason = "logical-accepted".to_owned();
                save_receipt(&tx, a, &r).await?;
                return Ok((r, Vec::new()));
            }

            if m.purpose == "edit" || m.purpose == "delete" {
                let orig_row = tx
                    .query_opt(
                        "SELECT manifest FROM olm_messages WHERE server = $1 AND sender = $2 AND logical_id = $3",
                        &[&a.server, &a.principal, &m.reference],
                    )
                    .await
                    .map_err(|e| Error::database("checking olm reference", e))?;
                let Some(orig_row) = orig_row else {
                    r.state = "rejected".to_owned();
                    r.reason = "reference".to_owned();
                    save_receipt(&tx, a, &r).await?;
                    return Ok((r, Vec::new()));
                };
                let orig_bytes: Vec<u8> = orig_row.get(0);
                let mut old = Manifest::default();
                old.decode(&orig_bytes).map_err(|e| {
                    Error::message(format!("decoding referenced olm manifest: {e:?}"))
                })?;
                if old.purpose != "chat"
                    || old.scope != m.scope
                    || old.peer != m.peer
                    || old.conversation != m.conversation
                {
                    r.state = "rejected".to_owned();
                    r.reason = "reference".to_owned();
                    save_receipt(&tx, a, &r).await?;
                    return Ok((r, Vec::new()));
                }
            }

            let control = m.purpose == "control";
            let mut incoming: i64 = 0;
            let mut per_account: HashMap<String, i64> = HashMap::new();
            for c in &copies {
                let env_len = c.envelope.as_ref().map_or(0, Vec::len) as i64;
                incoming = incoming.saturating_add(env_len);
                let entry = per_account.entry(c.principal.clone()).or_insert(0);
                *entry = entry.saturating_add(env_len);
            }

            // Most refusals come from here, before anything is written.
            self.check_global_bytes(&tx, incoming, 0, control).await?;

            if !control {
                let sent: i64 = tx
                    .query_one(
                        "SELECT COALESCE(sum(copy_bytes), 0) FROM olm_deliveries \
                         WHERE sender = $1 AND state = 'pending' AND NOT control",
                        &[&a.principal],
                    )
                    .await
                    .map_err(|e| Error::database("checking sender pending olm bytes", e))?
                    .get(0);
                if sent.saturating_add(incoming) > budgets.sender_bytes {
                    return Err(Error::OlmLimit);
                }
                let mut principals: Vec<&str> = per_account.keys().map(String::as_str).collect();
                principals.sort_unstable();
                for p in principals {
                    let held: i64 = tx
                        .query_one(
                            "SELECT COALESCE(sum(copy_bytes), 0) FROM olm_deliveries \
                             WHERE principal = $1 AND state = 'pending'",
                            &[&p],
                        )
                        .await
                        .map_err(|e| Error::database("checking account pending olm bytes", e))?
                        .get(0);
                    if held.saturating_add(per_account[p])
                        > pending_limit(budgets.account_bytes, false)
                    {
                        return Err(Error::OlmLimit);
                    }
                }
            } else {
                let sent: i64 = tx
                    .query_one(
                        "SELECT COALESCE(sum(copy_bytes), 0) FROM olm_deliveries \
                         WHERE sender = $1 AND state = 'pending' AND control",
                        &[&a.principal],
                    )
                    .await
                    .map_err(|e| Error::database("checking sender control pending bytes", e))?
                    .get(0);
                if sent.saturating_add(incoming) > budgets.sender_control_bytes {
                    return Err(Error::OlmLimit);
                }
                for (p, &n) in &per_account {
                    let held: i64 = tx
                        .query_one(
                            "SELECT COALESCE(sum(copy_bytes), 0) FROM olm_deliveries \
                             WHERE principal = $1 AND state = 'pending' AND control",
                            &[&p],
                        )
                        .await
                        .map_err(|e| Error::database("checking account control pending bytes", e))?
                        .get(0);
                    if held.saturating_add(n) > budgets.account_control_bytes {
                        return Err(Error::OlmLimit);
                    }
                }
            }

            for c in &copies {
                let env_len = c.envelope.as_ref().map_or(0, Vec::len) as i64;
                let row = tx
                    .query_one(
                        "SELECT count(*), COALESCE(sum(copy_bytes), 0) FROM olm_deliveries \
                         WHERE device_id = $1 AND state = 'pending'",
                        &[&c.device],
                    )
                    .await
                    .map_err(|e| Error::database("checking device pending olm queue", e))?;
                let count: i64 = row.get(0);
                let size: i64 = row.get(1);
                let copy_limit = if control {
                    budgets.device_copies
                } else {
                    budgets
                        .device_copies
                        .saturating_sub(OLM_PENDING_DEVICE_CONTROL_COPIES)
                };
                if count >= copy_limit
                    || size.saturating_add(env_len).saturating_add(1024)
                        > pending_limit(budgets.device_bytes, control)
                {
                    return Err(Error::OlmLimit);
                }
                if control {
                    let controls: i64 = tx
                        .query_one(
                            "SELECT count(*) FROM olm_deliveries d JOIN olm_messages o ON o.id = d.message_id \
                             WHERE d.device_id = $1 AND o.device_id = $2 AND d.state = 'pending' AND d.control",
                            &[&c.device, &a.device],
                        )
                        .await
                        .map_err(|e| Error::database("checking pending olm controls", e))?
                        .get(0);
                    if controls >= MAX_PENDING_CONTROLS as i64 {
                        return Err(Error::OlmLimit);
                    }
                }
            }

            copies.sort_by(|x, y| x.device.cmp(&y.device));
            let message_id = new_uuid_v4()?;
            let manifest_bytes = m.bytes()?;
            let manifest_slice = manifest_bytes.as_slice();
            tx.execute(
                "INSERT INTO olm_messages(id, server, sender, device_id, account_epoch, logical_id, manifest) \
                 VALUES($1, $2, $3, $4, $5, $6, $7)",
                &[
                    &message_id,
                    &a.server,
                    &a.principal,
                    &a.device,
                    &a.account_epoch,
                    &m.logical_id,
                    &manifest_slice,
                ],
            )
            .await
            .map_err(|e| Error::database("inserting olm message", e))?;

            let mut delivered = Vec::with_capacity(copies.len());
            let mut own = 0;
            let place = next_delivery_place(&tx).await?;
            for c in &copies {
                let delivery_id = delivery_id(place)?;
                let data = encode_copy(c)?;
                let sess_row = tx
                    .query_opt(
                        "SELECT claim_id FROM olm_sessions \
                         WHERE server = $1 \
                           AND ((source_device = $2 AND source_epoch = $3 AND target_device = $4 AND target_epoch = $5) \
                             OR (target_device = $2 AND target_epoch = $3 AND source_device = $4 AND source_epoch = $5)) \
                           AND session_id = $6",
                        &[
                            &a.server,
                            &a.device,
                            &a.account_epoch,
                            &c.device,
                            &c.account_epoch,
                            &c.session_id,
                        ],
                    )
                    .await
                    .map_err(|e| Error::database("checking olm session", e))?;

                if let Some(sess_row) = sess_row {
                    let session_claim: String = sess_row.get(0);
                    if !c.claim_id.is_empty() && c.claim_id != session_claim {
                        return Err(Error::OlmConflict);
                    }
                } else {
                    if c.claim_id.is_empty() {
                        return Err(Error::OlmConflict);
                    }
                    let key_row = tx
                        .query_opt(
                            "SELECT lifecycle, claimed_device, claimed_by, claimed_epoch, \
                                    claim_until, server, key_id, bundle \
                             FROM olm_directory_keys \
                             WHERE device_id = $1 AND account_epoch = $2 AND request_id = $3 \
                               AND claimed_by = $4 AND claimed_device = $5 AND claimed_epoch = $6 \
                               AND server = $7 FOR UPDATE",
                            &[
                                &c.device,
                                &c.account_epoch,
                                &c.claim_id,
                                &a.principal,
                                &a.device,
                                &a.account_epoch,
                                &a.server,
                            ],
                        )
                        .await
                        .map_err(|e| Error::database("locking olm claim for session", e))?;
                    let Some(key_row) = key_row else {
                        return Err(Error::OlmConflict);
                    };
                    let state: String = key_row.get(0);
                    let claim_source: Option<String> = key_row.get(1);
                    let claim_principal: Option<String> = key_row.get(2);
                    let source_epoch: Option<i64> = key_row.get(3);
                    let deadline: Option<i64> = key_row.get(4);
                    let server: String = key_row.get(5);
                    let key_id: String = key_row.get(6);
                    let target_bundle: Vec<u8> = key_row.get(7);

                    let now_check = OffsetDateTime::now_utc().unix_timestamp();
                    if state != "reserved"
                        || claim_source.as_deref() != Some(a.device.as_str())
                        || claim_principal.as_deref() != Some(a.principal.as_str())
                        || source_epoch != Some(a.account_epoch)
                        || server != a.server
                        || deadline.is_none_or(|d| d < m.deadline || d <= now_check)
                    {
                        return Err(Error::OlmConflict);
                    }

                    tx.execute(
                        "UPDATE olm_directory_keys SET lifecycle = 'admitted' \
                         WHERE device_id = $1 AND account_epoch = $2 AND key_id = $3",
                        &[&c.device, &c.account_epoch, &key_id],
                    )
                    .await
                    .map_err(|e| Error::database("admitting olm directory key", e))?;

                    let source_bundle: Vec<u8> = tx
                        .query_one(
                            "SELECT last_bundle FROM olm_directory_state WHERE device_id = $1",
                            &[&a.device],
                        )
                        .await
                        .map_err(|e| Error::database("loading source olm bundle", e))?
                        .get(0);

                    let sb_slice = source_bundle.as_slice();
                    let tb_slice = target_bundle.as_slice();
                    tx.execute(
                        "INSERT INTO olm_sessions\
                         (server, source_device, source_epoch, target_device, target_epoch, \
                          session_id, claim_id, initial_delivery, source_bundle, target_bundle) \
                         VALUES($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)",
                        &[
                            &a.server,
                            &a.device,
                            &a.account_epoch,
                            &c.device,
                            &c.account_epoch,
                            &c.session_id,
                            &c.claim_id,
                            &delivery_id,
                            &sb_slice,
                            &tb_slice,
                        ],
                    )
                    .await
                    .map_err(|e| Error::database("inserting olm session", e))?;
                }

                let data_digest = digest(&data);
                let data_slice = data.as_slice();
                own += data.len() as i64;
                tx.execute(
                    "INSERT INTO olm_deliveries\
                     (id, message_id, principal, device_id, account_epoch, copy, digest, sender, control) \
                     VALUES($1, $2, $3, $4, $5, $6, $7, $8, $9)",
                    &[
                        &delivery_id,
                        &message_id,
                        &c.principal,
                        &c.device,
                        &c.account_epoch,
                        &data_slice,
                        &data_digest,
                        &a.principal,
                        &control,
                    ],
                )
                .await
                .map_err(|e| Error::database("inserting olm delivery", e))?;
                delivered.push(OlmDeliveredDevice {
                    principal: c.principal.clone(),
                    device: c.device.clone(),
                });
            }

            r.state = "accepted".to_owned();
            r.message_id = message_id;
            save_receipt(&tx, a, &r).await?;

            // The rosters of all people involved are locked, so the limits per
            // person and device above are exact. This one is about everybody.
            admission_budget(&tx).await?;
            self.check_global_bytes(&tx, incoming, own, control).await?;
            Ok((r, delivered))
        }
        .await;

        let out = match body_res {
            Ok(v) => v,
            Err(err) => {
                let _ = tx.rollback().await;
                return Err(err);
            }
        };
        tx.commit()
            .await
            .map_err(|e| Error::database("committing olm finalize", e))?;
        Ok(out)
    }
}
