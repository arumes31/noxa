//! Contiguous Olm receipt retirement fence advancement (port of
//! `internal/store/olm_retirement.go`).

use std::collections::HashSet;

use crate::error::Error;
use crate::olm_admission::{
    LoadedAttempt, OlmSource, admission_timeout, load_attempt, source_lock,
};
use crate::store::Store;

impl Store {
    /// Marks terminal attempt `id` as locally acknowledged by its sender and
    /// advances the contiguous `retired_through` fence up to 200 attempts,
    /// deleting retired rows from `olm_attempts`. Returns the new fence value.
    pub async fn retire_olm_receipt(
        &self,
        a: &OlmSource,
        id: &str,
        expected_digest: &str,
    ) -> Result<i64, Error> {
        let mut client = self.get_client("retiring olm receipt").await?;
        let tx = client
            .transaction()
            .await
            .map_err(|e| Error::database("retiring olm receipt", e))?;

        let body_res: Result<i64, Error> = async {
            admission_timeout(&tx).await?;
            source_lock(&tx, a, false).await?;
            let loaded = load_attempt(&tx, a, id).await?;
            if matches!(loaded, LoadedAttempt::Absent) {
                return Err(Error::NotFound);
            }

            if let LoadedAttempt::Found(_, r) = loaded {
                if r.state == "staging" || r.digest != expected_digest {
                    return Err(Error::OlmConflict);
                }
                tx.execute(
                    "UPDATE olm_attempts SET receipt_ack = TRUE \
                     WHERE server = $1 AND device_id = $2 AND account_epoch = $3 AND attempt_id = $4",
                    &[&a.server, &a.device, &a.account_epoch, &id],
                )
                .await
                .map_err(|e| Error::database("acknowledging olm receipt", e))?;
            }

            tx.execute(
                "INSERT INTO olm_attempt_fences(server, device_id, account_epoch) \
                 VALUES($1, $2, $3) ON CONFLICT DO NOTHING",
                &[&a.server, &a.device, &a.account_epoch],
            )
            .await
            .map_err(|e| Error::database("ensuring olm attempt fence", e))?;

            let mut through: i64 = tx
                .query_one(
                    "SELECT retired_through FROM olm_attempt_fences \
                     WHERE server = $1 AND device_id = $2 AND account_epoch = $3 FOR UPDATE",
                    &[&a.server, &a.device, &a.account_epoch],
                )
                .await
                .map_err(|e| Error::database("locking olm attempt fence", e))?
                .get(0);

            let candidates: Vec<String> = (1..=200).map(|n| (through + n).to_string()).collect();
            let rows = tx
                .query(
                    "SELECT attempt_id, receipt_ack, state FROM olm_attempts \
                     WHERE server = $1 AND device_id = $2 AND account_epoch = $3 AND attempt_id = ANY($4)",
                    &[&a.server, &a.device, &a.account_epoch, &candidates],
                )
                .await
                .map_err(|e| Error::database("querying retireable olm attempts", e))?;

            let mut ready = HashSet::with_capacity(rows.len());
            for row in rows {
                let aid: String = row.get(0);
                let ack: bool = row.get(1);
                let state: String = row.get(2);
                if ack && state != "staging" {
                    ready.insert(aid);
                }
            }

            let mut retired = Vec::with_capacity(ready.len());
            for aid in &candidates {
                if !ready.contains(aid) {
                    break;
                }
                retired.push(aid.clone());
                through += 1;
            }

            if !retired.is_empty() {
                tx.execute(
                    "DELETE FROM olm_attempts \
                     WHERE server = $1 AND device_id = $2 AND account_epoch = $3 \
                       AND attempt_id = ANY($4) AND receipt_ack = TRUE",
                    &[&a.server, &a.device, &a.account_epoch, &retired],
                )
                .await
                .map_err(|e| Error::database("deleting retired olm attempts", e))?;
            }

            tx.execute(
                "UPDATE olm_attempt_fences SET retired_through = $4 \
                 WHERE server = $1 AND device_id = $2 AND account_epoch = $3",
                &[&a.server, &a.device, &a.account_epoch, &through],
            )
            .await
            .map_err(|e| Error::database("advancing olm attempt fence", e))?;

            Ok(through)
        }
        .await;

        let through = match body_res {
            Ok(v) => v,
            Err(err) => {
                let _ = tx.rollback().await;
                return Err(err);
            }
        };
        tx.commit()
            .await
            .map_err(|e| Error::database("committing olm receipt retirement", e))?;
        Ok(through)
    }
}
