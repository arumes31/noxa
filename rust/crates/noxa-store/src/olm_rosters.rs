//! Olm principal roster locking, version bumping, and device roster snapshots
//! (port of `internal/store/olm_rosters.go`).

use std::collections::HashMap;

use noxa_admission::{MAX_TARGETS, Roster, Target};
use noxa_olmdir::valid_text;
use tokio_postgres::Transaction;
use tokio_postgres::types::ToSql;

use crate::device_trust::dm_trusted;
use crate::devices::Device;
use crate::error::Error;
use crate::olm_admission::OlmSource;

const OLM_UNPUBLISHED_IDLE: &str = "7 days";

/// Locked snapshot of roster versions and target devices for an Olm admission
/// attempt.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OlmRosterSnapshot {
    pub revision: i64,
    pub epoch: i64,
    pub rosters: Vec<Roster>,
    pub targets: Vec<Target>,
}

/// Locks `olm_rosters` rows in sorted principal order and returns each
/// principal's current version.
pub(crate) async fn lock_olm_rosters(
    tx: &Transaction<'_>,
    principals: &[String],
) -> Result<HashMap<String, i64>, Error> {
    let mut ps: Vec<&str> = principals.iter().map(String::as_str).collect();
    ps.sort_unstable();
    ps.dedup();
    let mut versions = HashMap::with_capacity(ps.len());
    for p in ps {
        tx.execute(
            "INSERT INTO olm_rosters(principal) VALUES($1) ON CONFLICT DO NOTHING",
            &[&p],
        )
        .await
        .map_err(|e| Error::database("ensuring olm roster", e))?;
        let v: i64 = tx
            .query_one(
                "SELECT version FROM olm_rosters WHERE principal = $1 FOR UPDATE",
                &[&p],
            )
            .await
            .map_err(|e| Error::database("locking olm roster", e))?
            .get(0);
        versions.insert(p.to_owned(), v);
    }
    Ok(versions)
}

/// Increments a principal's roster version.
pub(crate) async fn bump_olm_roster(tx: &Transaction<'_>, principal: &str) -> Result<(), Error> {
    tx.execute(
        "UPDATE olm_rosters SET version = version + 1 WHERE principal = $1",
        &[&principal],
    )
    .await
    .map_err(|e| Error::database("bumping olm roster", e))?;
    Ok(())
}

/// Locks the rosters of principals matching `predicate` on `user_devices`,
/// bounded to `limit` principals in sorted order (`0` = all).
pub(crate) async fn lock_mutation_principals_limited(
    tx: &Transaction<'_>,
    predicate: &str,
    args: &[&(dyn ToSql + Sync)],
    limit: i64,
) -> Result<Vec<String>, Error> {
    let mut query = format!("SELECT DISTINCT principal FROM user_devices WHERE {predicate}");
    if limit > 0 {
        query.push_str(&format!(" ORDER BY principal LIMIT {limit}"));
    }
    let rows = tx
        .query(&query, args)
        .await
        .map_err(|e| Error::database("selecting mutation principals", e))?;
    let ps: Vec<String> = rows.into_iter().map(|r| r.get(0)).collect();
    let _ = lock_olm_rosters(tx, &ps).await?;
    Ok(ps)
}

/// Increments the roster versions of all principals owning any device in `ids`.
pub(crate) async fn bump_mutation_principals(
    tx: &Transaction<'_>,
    ids: &[String],
) -> Result<(), Error> {
    tx.execute(
        "UPDATE olm_rosters SET version = version + 1 \
         WHERE principal IN (SELECT principal FROM user_devices WHERE device_id = ANY($1))",
        &[&ids],
    )
    .await
    .map_err(|e| Error::database("bumping mutation principals", e))?;
    Ok(())
}

pub(crate) async fn read_olm_roster(
    tx: &Transaction<'_>,
    ps: &[String],
    a: &OlmSource,
) -> Result<OlmRosterSnapshot, Error> {
    read_olm_roster_devices(tx, ps, a, &[]).await
}

/// Reads the minimal control roster containing only `a.device` and `target`.
pub(crate) async fn read_olm_control_roster(
    tx: &Transaction<'_>,
    a: &OlmSource,
    peer: &str,
    target: &str,
) -> Result<OlmRosterSnapshot, Error> {
    if !valid_text(peer) || !valid_text(target) || target == a.device {
        return Err(noxa_admission::Error::Invalid.into());
    }
    let mut ps = vec![a.principal.clone()];
    if peer != a.principal {
        ps.push(peer.to_owned());
    }
    let devices = [a.device.clone(), target.to_owned()];
    let out = read_olm_roster_devices(tx, &ps, a, &devices).await?;
    if out.targets.len() != 2 {
        return Err(Error::OlmAuthority);
    }
    for t in &out.targets {
        if (t.local && t.principal != a.principal)
            || (!t.local && (t.device != target || t.principal != peer))
        {
            return Err(Error::OlmAuthority);
        }
    }
    Ok(out)
}

async fn read_olm_roster_devices(
    tx: &Transaction<'_>,
    ps: &[String],
    a: &OlmSource,
    devices: &[String],
) -> Result<OlmRosterSnapshot, Error> {
    let mut out = OlmRosterSnapshot::default();
    let versions = lock_olm_rosters(tx, ps).await?;
    let mut sorted_ps = ps.to_vec();
    sorted_ps.sort();
    for p in &sorted_ps {
        out.rosters.push(Roster {
            principal: p.clone(),
            version: versions[p],
        });
    }

    struct RowEntry {
        d: Device,
        t: Target,
        published: bool,
        recent: bool,
    }

    let rows = tx
        .query(
            "SELECT d.principal, d.device_id, d.kind, d.ed25519_public, d.x25519_public, \
                    d.first_device, d.approved_by, d.approval_signature, \
                    COALESCE(a.account_epoch, 0), COALESCE(a.identity, ''), \
                    a.device_id IS NOT NULL AND EXISTS(\
                        SELECT 1 FROM olm_directory_publications p \
                        WHERE p.device_id = d.device_id AND p.server = $2 AND p.expires_at > now()\
                    ), \
                    d.last_seen_at > now() - $3::text::interval \
             FROM user_devices d LEFT JOIN olm_directory_state a USING(device_id) \
             WHERE d.principal = ANY($1) AND d.revoked_at IS NULL \
             ORDER BY d.device_id COLLATE \"C\" FOR UPDATE OF d",
            &[&sorted_ps, &a.server, &OLM_UNPUBLISHED_IDLE],
        )
        .await
        .map_err(|e| Error::database("reading olm roster devices", e))?;

    let mut by_principal: HashMap<String, Vec<RowEntry>> = HashMap::new();
    let mut order = Vec::with_capacity(rows.len());
    for row in rows {
        let principal: String = row.get(0);
        let device_id: String = row.get(1);
        let approval_signature: Option<Vec<u8>> = row.get(7);
        let d = Device {
            device_id: device_id.clone(),
            principal: principal.clone(),
            user_id: 0,
            kind: row.get(2),
            name: String::new(),
            ed25519_public: row.get(3),
            x25519_public: row.get(4),
            first_device: row.get(5),
            approved_by: row.get(6),
            approval_signature: approval_signature.unwrap_or_default(),
            passkey_proof: Vec::new(),
            created_at: time::OffsetDateTime::UNIX_EPOCH,
            last_seen_at: time::OffsetDateTime::UNIX_EPOCH,
            expiry_warned_at: None,
            revoked_at: None,
            revoked_reason: String::new(),
            key_unproven: false,
            key_claim: Vec::new(),
        };
        let t = Target {
            principal: principal.clone(),
            device: device_id.clone(),
            account_epoch: row.get(8),
            identity: row.get(9),
            local: false,
        };
        let published: bool = row.get(10);
        let recent: bool = row.get(11);
        order.push(device_id);
        by_principal.entry(principal).or_default().push(RowEntry {
            d,
            t,
            published,
            recent,
        });
    }

    let mut selected: HashMap<String, Target> = HashMap::new();
    for (p, entries) in &by_principal {
        let list: Vec<Device> = entries.iter().map(|e| e.d.clone()).collect();
        let trusted: HashMap<String, bool> = dm_trusted(p, &list)
            .into_iter()
            .map(|d| (d.device_id, true))
            .collect();
        for entry in entries {
            if trusted.contains_key(&entry.d.device_id)
                && (entry.published || entry.recent)
                && (devices.is_empty() || devices.iter().any(|id| id == &entry.d.device_id))
            {
                selected.insert(entry.d.device_id.clone(), entry.t.clone());
            }
        }
    }

    let mut counts: HashMap<String, usize> = HashMap::new();
    for id in order {
        let Some(mut t) = selected.remove(&id) else {
            continue;
        };
        if t.account_epoch == 0 {
            return Err(Error::OlmExhausted);
        }
        let c = counts.entry(t.principal.clone()).or_insert(0);
        *c += 1;
        if *c > 64 || out.targets.len() >= MAX_TARGETS {
            return Err(Error::OlmLimit);
        }
        t.local = t.device == a.device;
        out.targets.push(t);
    }
    for p in &sorted_ps {
        if counts.get(p).copied().unwrap_or(0) == 0 {
            return Err(Error::OlmAuthority);
        }
    }
    Ok(out)
}
