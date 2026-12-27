//! Authenticated Olm device directory publication, claiming, expiry, and
//! self-recovery lookup (port of `internal/store/olm_directory.go`).

use noxa_olmdir::{Bundle, Error as OlmDirError, MAX_BYTES, MAX_KEYS, key_number, valid_text};
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use tokio_postgres::Transaction;

use crate::devices::{DEVICE_COLUMNS, Device, pem_decode, scan_device};
use crate::error::Error;
use crate::olm_rosters::{bump_olm_roster, lock_olm_rosters};
use crate::store::Store;

/// Daily claim budget per `(claiming_device, target_device)` pair.
pub const OLM_DEVICE_PAIR_CLAIMS_PER_DAY: i64 = 2;

/// Daily claim budget across all targets for one claiming principal.
pub const OLM_TOTAL_CLAIMS_PER_DAY: i64 = 4096;

/// One claimed one-time key together with the original signed bundle it came
/// from.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OlmClaim {
    pub bundle: Bundle,
    pub key_id: String,
}

/// Locks an active, trusted (first or approved) device row `FOR UPDATE`.
pub(crate) async fn lock_olm_device(
    tx: &Transaction<'_>,
    principal: &str,
    id: &str,
) -> Result<Device, Error> {
    let q = format!(
        "SELECT {DEVICE_COLUMNS} FROM user_devices WHERE principal = $1 AND device_id = $2 FOR UPDATE"
    );
    let row = tx
        .query_opt(&q, &[&principal, &id])
        .await
        .map_err(|e| Error::database("locking olm device", e))?;
    let Some(row) = row else {
        return Err(Error::OlmAuthority);
    };
    let d = scan_device(&row);
    if !d.active() || (!d.first_device && d.approval_signature.is_empty()) {
        return Err(Error::OlmAuthority);
    }
    Ok(d)
}

impl Store {
    /// Verifies and stores a signed Olm directory bundle for an authenticated
    /// active trusted device.
    pub async fn publish_olm_bundle(
        &self,
        principal: &str,
        id: &str,
        server: &str,
        b: &Bundle,
    ) -> Result<(), Error> {
        if b.principal != principal || b.device_id != id || b.server != server {
            return Err(Error::OlmAuthority);
        }
        let mut client = self.get_client("publishing olm bundle").await?;
        let tx = client
            .transaction()
            .await
            .map_err(|e| Error::database("publishing olm bundle", e))?;

        let body_res: Result<(), Error> = async {
            let _ = lock_olm_rosters(&tx, &[principal.to_owned()]).await?;
            let d = lock_olm_device(&tx, principal, id).await?;

            let Some((block_type, _, key_bytes)) = pem_decode(d.ed25519_public.as_bytes()) else {
                return Err(Error::OlmAuthority);
            };
            if block_type != "PUBLIC KEY" || key_bytes.len() != 32 {
                return Err(Error::OlmAuthority);
            }
            let now = OffsetDateTime::now_utc().unix_timestamp();
            if b.verify(&key_bytes, server, principal, id, now).is_err() {
                return Err(Error::OlmAuthority);
            }

            let raw = serde_json::to_vec(b).map_err(|_| Error::from(OlmDirError::Invalid))?;
            let encoded = noxa_gocompat_json::compact(&raw, 1, true)
                .map_err(|_| Error::from(OlmDirError::Invalid))?;
            if encoded.len() > MAX_BYTES {
                return Err(OlmDirError::Invalid.into());
            }

            let state_row = tx
                .query_opt(
                    "SELECT identity, signing, generation, key_highwater, last_bundle, account_epoch \
                     FROM olm_directory_state WHERE device_id = $1",
                    &[&id],
                )
                .await
                .map_err(|e| Error::database("loading olm directory state", e))?;

            let exists = state_row.is_some();
            let high: i64 = if let Some(row) = state_row {
                let identity: String = row.get(0);
                let signing: String = row.get(1);
                let generation: i64 = row.get(2);
                let high: i64 = row.get(3);
                let previous: Vec<u8> = row.get(4);
                let epoch: i64 = row.get(5);

                if epoch != b.account_epoch {
                    return Err(Error::OlmAccountChanged);
                }
                if b.generation <= generation
                    && let Some(pub_row) = tx
                        .query_opt(
                            "SELECT bundle FROM olm_directory_publications WHERE device_id = $1 AND generation = $2",
                            &[&id, &b.generation],
                        )
                        .await
                        .map_err(|e| Error::database("loading retained olm publication", e))?
                {
                    let retained: Vec<u8> = pub_row.get(0);
                    if encoded == retained {
                        return Ok(());
                    }
                }
                if identity != b.identity || signing != b.signing {
                    return Err(Error::OlmAccountChanged);
                }
                if b.generation == generation && encoded == previous {
                    return Ok(());
                }
                if b.generation != generation + 1 {
                    return Err(Error::OlmConflict);
                }
                high
            } else {
                if b.account_epoch != 1 {
                    return Err(Error::OlmAccountChanged);
                }
                if b.generation != 1 {
                    return Err(Error::OlmConflict);
                }
                -1
            };

            let mut max_id = high;
            for k in &b.one_time_keys {
                let n = key_number(&k.id).map_err(|_| Error::OlmConflict)?;
                if n <= high {
                    return Err(Error::OlmConflict);
                }
                if n > max_id {
                    max_id = n;
                }
            }

            tx.execute(
                "DELETE FROM olm_directory_publications WHERE device_id = $1 AND expires_at < now() - interval '24 hours'",
                &[&id],
            )
            .await
            .map_err(|e| Error::database("pruning expired olm publications", e))?;

            let count_row = tx
                .query_one(
                    "SELECT count(*) FILTER(WHERE lifecycle IN ('available','reserved','admitted')), count(*) \
                     FROM olm_directory_keys WHERE device_id = $1",
                    &[&id],
                )
                .await
                .map_err(|e| Error::database("counting olm keys", e))?;
            let count: i64 = count_row.get(0);
            let total_records: i64 = count_row.get(1);
            let adding = b.one_time_keys.len() as i64;
            if count + adding > MAX_KEYS as i64 || total_records + adding > 100_000 {
                return Err(Error::OlmLimit);
            }

            let enc_slice = encoded.as_slice();
            tx.execute(
                "INSERT INTO olm_directory_state(device_id, identity, signing, generation, key_highwater, last_bundle, account_epoch) \
                 VALUES($1, $2, $3, $4, $5, $6, $7) \
                 ON CONFLICT(device_id) DO UPDATE SET \
                     generation = EXCLUDED.generation, \
                     key_highwater = EXCLUDED.key_highwater, \
                     last_bundle = EXCLUDED.last_bundle",
                &[
                    &id,
                    &b.identity,
                    &b.signing,
                    &b.generation,
                    &max_id,
                    &enc_slice,
                    &b.account_epoch,
                ],
            )
            .await
            .map_err(|e| Error::database("upserting olm directory state", e))?;

            let expires_at = OffsetDateTime::from_unix_timestamp(b.expires_at)
                .map_err(|_| Error::from(OlmDirError::Invalid))?;
            tx.execute(
                "INSERT INTO olm_directory_publications(device_id, generation, bundle, expires_at, server) \
                 VALUES($1, $2, $3, $4, $5)",
                &[&id, &b.generation, &enc_slice, &expires_at, &server],
            )
            .await
            .map_err(|e| Error::database("inserting olm publication", e))?;

            for k in &b.one_time_keys {
                tx.execute(
                    "INSERT INTO olm_directory_keys(device_id, generation, key_id, account_epoch, principal, server, bundle) \
                     VALUES($1, $2, $3, $4, $5, $6, $7)",
                    &[
                        &id,
                        &b.generation,
                        &k.id,
                        &b.account_epoch,
                        &principal,
                        &server,
                        &enc_slice,
                    ],
                )
                .await
                .map_err(|e| Error::database("inserting olm directory key", e))?;
            }

            if !exists {
                bump_olm_roster(&tx, principal).await?;
            }
            Ok(())
        }
        .await;

        if let Err(err) = body_res {
            let _ = tx.rollback().await;
            return Err(err);
        }
        tx.commit()
            .await
            .map_err(|e| Error::database("committing olm bundle", e))?;
        Ok(())
    }

    /// Claims one available one-time key for `(target, target_id)` idempotently
    /// under `(principal, request_id)`, enforcing durable per-pair and daily
    /// claim budgets.
    #[allow(clippy::too_many_arguments)]
    pub async fn claim_olm_key(
        &self,
        principal: &str,
        id: &str,
        target: &str,
        target_id: &str,
        request_id: &str,
        claim_until: i64,
        server: &str,
        expected_epoch: Option<i64>,
    ) -> Result<OlmClaim, Error> {
        let now = OffsetDateTime::now_utc().unix_timestamp();
        if claim_until <= now {
            return Err(Error::OlmExhausted);
        }
        if claim_until > now.saturating_add(3600) {
            return Err(OlmDirError::Invalid.into());
        }
        if !valid_text(principal)
            || !valid_text(id)
            || !valid_text(target)
            || !valid_text(target_id)
            || !valid_text(request_id)
        {
            return Err(OlmDirError::Invalid.into());
        }

        let mut client = self.get_client("claiming olm key").await?;
        let tx = client
            .transaction()
            .await
            .map_err(|e| Error::database("claiming olm key", e))?;

        let body_res: Result<OlmClaim, Error> = async {
            tx.execute(
                "SELECT pg_advisory_xact_lock(hashtextextended('olm_claim:' || $1, 0))",
                &[&principal],
            )
            .await
            .map_err(|e| Error::database("locking olm claim budget", e))?;

            let _ = lock_olm_rosters(&tx, &[principal.to_owned(), target.to_owned()]).await?;

            let mut pairs = [(principal, id), (target, target_id)];
            if id > target_id {
                pairs.swap(0, 1);
            }
            for (p, dev) in pairs {
                let _ = lock_olm_device(&tx, p, dev).await?;
            }

            let source_epoch: i64 = tx
                .query_one(
                    "SELECT COALESCE((SELECT account_epoch FROM olm_directory_state WHERE device_id = $1), 1)",
                    &[&id],
                )
                .await
                .map_err(|e| Error::database("loading source account epoch", e))?
                .get(0);
            if let Some(expected) = expected_epoch
                && expected != source_epoch
            {
                return Err(Error::OlmAccountChanged);
            }

            let existing = tx
                .query_opt(
                    "SELECT k.device_id, k.key_id, k.bundle, k.lifecycle, k.claimed_device, \
                            k.claim_until, k.claimed_epoch \
                     FROM olm_directory_keys k WHERE claimed_by = $1 AND request_id = $2",
                    &[&principal, &request_id],
                )
                .await
                .map_err(|e| Error::database("checking existing olm claim", e))?;

            let (key_id, encoded): (String, Vec<u8>) = if let Some(row) = existing {
                let found_device: String = row.get(0);
                let key_id: String = row.get(1);
                let encoded: Vec<u8> = row.get(2);
                let lifecycle: String = row.get(3);
                let claim_device: Option<String> = row.get(4);
                let stored_until: Option<i64> = row.get(5);
                let claimed_epoch: Option<i64> = row.get(6);
                if found_device != target_id
                    || claim_device.as_deref() != Some(id)
                    || stored_until != Some(claim_until)
                    || claimed_epoch != Some(source_epoch)
                {
                    return Err(Error::OlmConflict);
                }
                if lifecycle != "reserved" {
                    return Err(Error::OlmExhausted);
                }
                (key_id, encoded)
            } else {
                let budget_row = tx
                    .query_one(
                        "SELECT count(*), \
                                count(*) FILTER(WHERE d.principal = $2), \
                                count(*) FILTER(WHERE k.claimed_device = $3 AND k.device_id = $4) \
                         FROM olm_directory_keys k JOIN user_devices d ON d.device_id = k.device_id \
                         WHERE k.claimed_by = $1 AND k.claimed_at > now() - interval '24 hours'",
                        &[&principal, &target, &id, &target_id],
                    )
                    .await
                    .map_err(|e| Error::database("counting olm claims", e))?;
                let total: i64 = budget_row.get(0);
                let count: i64 = budget_row.get(1);
                let device_pair_count: i64 = budget_row.get(2);

                let mut pair_capacity = OLM_DEVICE_PAIR_CLAIMS_PER_DAY;
                for owner in [principal, target] {
                    let active: i64 = tx
                        .query_one(
                            "SELECT LEAST(count(*), 100) FROM user_devices \
                             WHERE principal = $1 AND revoked_at IS NULL \
                               AND (first_device OR octet_length(approval_signature) > 0)",
                            &[&owner],
                        )
                        .await
                        .map_err(|e| Error::database("counting active trusted devices", e))?
                        .get(0);
                    pair_capacity *= active;
                }
                if count >= pair_capacity
                    || total >= OLM_TOTAL_CLAIMS_PER_DAY
                    || device_pair_count >= OLM_DEVICE_PAIR_CLAIMS_PER_DAY
                {
                    return Err(Error::OlmLimit);
                }

                let avail_row = tx
                    .query_opt(
                        "SELECT k.key_id, p.bundle \
                         FROM olm_directory_keys k JOIN olm_directory_publications p USING(device_id, generation) \
                         WHERE k.device_id = $1 AND p.server = $2 AND k.lifecycle = 'available' \
                           AND k.account_epoch = (SELECT account_epoch FROM olm_directory_state WHERE device_id = k.device_id) \
                           AND p.expires_at > now() \
                         ORDER BY k.generation, k.key_id LIMIT 1",
                        &[&target_id, &server],
                    )
                    .await
                    .map_err(|e| Error::database("selecting available olm key", e))?;
                let Some(avail_row) = avail_row else {
                    return Err(Error::OlmExhausted);
                };
                let key_id: String = avail_row.get(0);
                let encoded: Vec<u8> = avail_row.get(1);

                tx.execute(
                    "UPDATE olm_directory_keys \
                     SET claimed_by = $3, request_id = $4, claimed_at = now(), \
                         claimed_device = $5, claim_until = $6, claimed_epoch = $7, lifecycle = 'reserved' \
                     WHERE device_id = $1 AND key_id = $2 AND lifecycle = 'available' \
                       AND account_epoch = (SELECT account_epoch FROM olm_directory_state WHERE device_id = $1)",
                    &[
                        &target_id,
                        &key_id,
                        &principal,
                        &request_id,
                        &id,
                        &claim_until,
                        &source_epoch,
                    ],
                )
                .await
                .map_err(|e| Error::database("reserving olm key", e))?;

                (key_id, encoded)
            };

            let bundle: Bundle = serde_json::from_slice(&encoded)
                .map_err(|e| Error::message(format!("decoding olm bundle: {e}")))?;

            let target_epoch: i64 = tx
                .query_one(
                    "SELECT account_epoch FROM olm_directory_state WHERE device_id = $1",
                    &[&target_id],
                )
                .await
                .map_err(|e| Error::database("loading target account epoch", e))?
                .get(0);
            if target_epoch != bundle.account_epoch {
                return Err(Error::OlmAccountChanged);
            }
            if bundle.server != server || bundle.principal != target {
                return Err(Error::OlmAuthority);
            }

            Ok(OlmClaim { bundle, key_id })
        }
        .await;

        let claim = match body_res {
            Ok(c) => c,
            Err(err) => {
                let _ = tx.rollback().await;
                return Err(err);
            }
        };
        tx.commit()
            .await
            .map_err(|e| Error::database("committing olm key claim", e))?;
        Ok(claim)
    }

    /// Sweeps up to 256 expired publications, clears bundle copies on up to
    /// 256 closed/received key rows, and deletes up to 256 key rows belonging
    /// to devices deleted or revoked over 24 hours ago.
    pub async fn expire_olm_directory(&self) -> Result<i64, Error> {
        let client = self.get_client("expiring olm directory").await?;
        let n1 = client
            .execute(
                "DELETE FROM olm_directory_publications \
                 WHERE (device_id, generation) IN (\
                     SELECT device_id, generation FROM olm_directory_publications \
                     WHERE expires_at < now() - interval '24 hours' \
                     ORDER BY expires_at LIMIT 256\
                 )",
                &[],
            )
            .await
            .map_err(|e| Error::database("expiring olm publications", e))? as i64;

        let n2 = client
            .execute(
                "UPDATE olm_directory_keys SET bundle = ''::bytea \
                 WHERE ctid IN (\
                     SELECT ctid FROM olm_directory_keys \
                     WHERE lifecycle IN ('closed','received') AND octet_length(bundle) > 0 \
                     LIMIT 256 FOR UPDATE SKIP LOCKED\
                 )",
                &[],
            )
            .await
            .map_err(|e| Error::database("clearing closed olm key bundles", e))?
            as i64;

        let n3 = client
            .execute(
                "DELETE FROM olm_directory_keys \
                 WHERE ctid IN (\
                     SELECT k.ctid FROM olm_directory_keys k LEFT JOIN user_devices d USING(device_id) \
                     WHERE (d.device_id IS NULL OR d.revoked_at < now() - interval '24 hours') \
                       AND (k.claimed_at IS NULL OR k.claimed_at < now() - interval '24 hours') \
                     LIMIT 256 FOR UPDATE OF k SKIP LOCKED\
                 )",
                &[],
            )
            .await
            .map_err(|e| Error::database("pruning revoked olm directory keys", e))?
            as i64;

        Ok(n1 + n2 + n3)
    }

    /// Returns the requesting device's own latest signed publication (read-only).
    pub async fn own_olm_bundle(&self, principal: &str, id: &str) -> Result<Bundle, Error> {
        let client = self.get_client("loading own olm bundle").await?;
        let row = client
            .query_opt(
                "SELECT st.last_bundle FROM olm_directory_state st \
                 JOIN user_devices d ON d.device_id = st.device_id \
                 WHERE d.principal = $1 AND st.device_id = $2",
                &[&principal, &id],
            )
            .await
            .map_err(|e| Error::database("loading own olm bundle", e))?;
        let Some(row) = row else {
            return Err(Error::NotFound);
        };
        let raw: Vec<u8> = row.get(0);
        let b: Bundle = serde_json::from_slice(&raw).map_err(|_| Error::OlmAuthority)?;
        if b.principal != principal || b.device_id != id {
            return Err(Error::OlmAuthority);
        }
        Ok(b)
    }
}
