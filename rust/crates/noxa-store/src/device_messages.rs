//! Device endorsement and sealed history-transfer chunk storage (port of
//! `internal/store/device_messages.go`).

use time::OffsetDateTime;

use crate::devices::{DEVICE_COLUMNS, Device, scan_device};
use crate::error::Error;
use crate::olm_rosters::{bump_olm_roster, lock_olm_rosters};
use crate::store::Store;

/// One sealed chunk of a history copy destined for a newly linked device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryChunk {
    pub device_id: String,
    pub seq: i32,
    pub total: i32,
    pub from_device_id: String,
    pub data: Vec<u8>,
    pub created_at: OffsetDateTime,
}

impl Store {
    /// Records a trusted device's approval signature for a device that has
    /// none yet (such as one linked via a passkey).
    pub async fn endorse_device(
        &self,
        principal: &str,
        device_id: &str,
        approver_id: &str,
        signature: &[u8],
    ) -> Result<Device, Error> {
        let mut client = self.get_client("endorsing device").await?;
        let tx = client
            .transaction()
            .await
            .map_err(|e| Error::database("endorsing device", e))?;

        let body_res: Result<Device, Error> = async {
            let _ = lock_olm_rosters(&tx, &[principal.to_owned()]).await?;
            let q = format!(
                "UPDATE user_devices SET approved_by = $3, approval_signature = $4 \
                 WHERE principal = $1 AND device_id = $2 AND revoked_at IS NULL AND NOT first_device \
                   AND (approval_signature IS NULL OR length(approval_signature) = 0) \
                   AND EXISTS (SELECT 1 FROM user_devices a WHERE a.principal = $1 AND a.device_id = $3 AND a.revoked_at IS NULL) \
                 RETURNING {DEVICE_COLUMNS}"
            );
            let row = tx
                .query_opt(&q, &[&principal, &device_id, &approver_id, &signature])
                .await
                .map_err(|e| Error::database("endorsing device", e))?;
            let Some(row) = row else {
                return Err(Error::DeviceNotFound);
            };
            let d = scan_device(&row);
            bump_olm_roster(&tx, principal).await?;
            Ok(d)
        }
        .await;

        let d = match body_res {
            Ok(dev) => dev,
            Err(err) => {
                let _ = tx.rollback().await;
                return Err(err);
            }
        };
        tx.commit()
            .await
            .map_err(|e| Error::database("endorsing device", e))?;
        Ok(d)
    }

    /// Stores a history chunk for an active device of `principal`. Chunk `0`
    /// replaces any previous transfer copy. `max_bytes` bounds total stored size.
    pub async fn put_history_chunk(
        &self,
        principal: &str,
        c: &HistoryChunk,
        max_bytes: i64,
    ) -> Result<(), Error> {
        let mut client = self.get_client("storing history chunk").await?;
        let tx = client
            .transaction()
            .await
            .map_err(|e| Error::database("storing history chunk", e))?;

        let body_res: Result<(), Error> = async {
            tx.execute(
                "SELECT pg_advisory_xact_lock(hashtextextended('device-history:' || $1, 0))",
                &[&c.device_id],
            )
            .await
            .map_err(|e| Error::database("storing history chunk", e))?;

            let active: bool = tx
                .query_one(
                    "SELECT EXISTS (SELECT 1 FROM user_devices \
                     WHERE device_id = $1 AND principal = $2 AND revoked_at IS NULL FOR SHARE)",
                    &[&c.device_id, &principal],
                )
                .await
                .map_err(|e| Error::database("storing history chunk", e))?
                .get(0);
            if !active {
                return Err(Error::DeviceNotFound);
            }

            if c.seq == 0 {
                tx.execute(
                    "DELETE FROM device_history_chunks WHERE device_id = $1",
                    &[&c.device_id],
                )
                .await
                .map_err(|e| Error::database("storing history chunk", e))?;
            }

            let stored: i64 = tx
                .query_one(
                    "SELECT COALESCE(sum(length(data)), 0) FROM device_history_chunks \
                     WHERE device_id = $1 AND seq <> $2",
                    &[&c.device_id, &c.seq],
                )
                .await
                .map_err(|e| Error::database("storing history chunk", e))?
                .get(0);
            if stored + c.data.len() as i64 > max_bytes {
                return Err(Error::HistoryLimit);
            }

            let data = c.data.as_slice();
            tx.execute(
                "INSERT INTO device_history_chunks (device_id, seq, from_device_id, total, data) \
                 VALUES ($1, $2, $3, $4, $5) \
                 ON CONFLICT (device_id, seq) DO UPDATE \
                 SET from_device_id = EXCLUDED.from_device_id, total = EXCLUDED.total, \
                     data = EXCLUDED.data, created_at = now()",
                &[&c.device_id, &c.seq, &c.from_device_id, &c.total, &data],
            )
            .await
            .map_err(|e| Error::database("storing history chunk", e))?;
            Ok(())
        }
        .await;

        if let Err(err) = body_res {
            let _ = tx.rollback().await;
            return Err(err);
        }
        tx.commit()
            .await
            .map_err(|e| Error::database("storing history chunk", e))?;
        Ok(())
    }

    /// Returns up to `limit` chunks for an active device starting from `from`.
    pub async fn history_chunks(
        &self,
        principal: &str,
        device_id: &str,
        from: i32,
        limit: i64,
    ) -> Result<Vec<HistoryChunk>, Error> {
        let client = self.get_client("loading history chunks").await?;
        let rows = client
            .query(
                "SELECT c.device_id, c.seq, c.total, c.from_device_id, c.data, c.created_at \
                 FROM device_history_chunks c JOIN user_devices d ON d.device_id = c.device_id \
                 WHERE c.device_id = $1 AND d.principal = $2 AND d.revoked_at IS NULL AND c.seq >= $3 \
                 ORDER BY c.seq LIMIT $4",
                &[&device_id, &principal, &from, &limit],
            )
            .await
            .map_err(|e| Error::database("loading history chunks", e))?;
        Ok(rows
            .into_iter()
            .map(|r| HistoryChunk {
                device_id: r.get(0),
                seq: r.get(1),
                total: r.get(2),
                from_device_id: r.get(3),
                data: r.get(4),
                created_at: r.get(5),
            })
            .collect())
    }

    /// Deletes chunks up to and including `through` for `device_id`.
    pub async fn ack_history_chunks(
        &self,
        principal: &str,
        device_id: &str,
        through: i32,
    ) -> Result<(), Error> {
        let client = self.get_client("acknowledging history chunks").await?;
        client
            .execute(
                "DELETE FROM device_history_chunks c USING user_devices d \
                 WHERE d.device_id = c.device_id AND c.device_id = $1 \
                   AND d.principal = $2 AND c.seq <= $3",
                &[&device_id, &principal, &through],
            )
            .await
            .map_err(|e| Error::database("acknowledging history chunks", e))?;
        Ok(())
    }

    /// Deletes chunks older than `before` in bounded batches of 500 (at most
    /// 20 passes per call).
    pub async fn expire_history_chunks(&self, before: OffsetDateTime) -> Result<i64, Error> {
        let client = self.get_client("expiring history chunks").await?;
        let mut total: i64 = 0;
        for _ in 0..20 {
            let n = client
                .execute(
                    "WITH gone AS (\
                        SELECT device_id, seq FROM device_history_chunks WHERE created_at < $1 \
                        ORDER BY created_at, device_id, seq LIMIT 500 FOR UPDATE SKIP LOCKED\
                     ) DELETE FROM device_history_chunks c USING gone g \
                     WHERE c.device_id = g.device_id AND c.seq = g.seq",
                    &[&before],
                )
                .await
                .map_err(|e| Error::database("expiring history chunks", e))?
                as i64;
            total += n;
            if n < 500 {
                break;
            }
        }
        Ok(total)
    }
}
