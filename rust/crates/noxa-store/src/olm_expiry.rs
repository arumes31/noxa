//! Deadline-based expiry of unsubmitted Olm staging attempts (port of
//! `internal/store/olm_expiry.go`).

use noxa_admission::Receipt;
use noxa_gocompat_json::Decode as _;
use tokio_postgres::Transaction;

use crate::error::Error;
use crate::olm_admission::{OlmSource, save_receipt};
use crate::store::Store;

/// These are attempts of others, against the usual order of locks: what somebody
/// is working on is skipped, never waited for.
pub(crate) async fn expire_olm_attempts_tx(
    tx: &Transaction<'_>,
    limit: i64,
    device: &str,
) -> Result<usize, Error> {
    let rows = tx
        .query(
            "SELECT server, sender, device_id, account_epoch, receipt \
             FROM olm_attempts \
             WHERE state = 'staging' AND ($2 = '' OR device_id = $2) \
               AND deadline <= EXTRACT(EPOCH FROM now())::bigint \
             ORDER BY deadline, device_id LIMIT $1 FOR UPDATE SKIP LOCKED",
            &[&limit, &device],
        )
        .await
        .map_err(|e| Error::database("selecting expired olm attempts", e))?;

    let mut items = Vec::with_capacity(rows.len());
    for row in rows {
        let source = OlmSource {
            server: row.get(0),
            principal: row.get(1),
            device: row.get(2),
            account_epoch: row.get(3),
            signing: String::new(),
            allow_groups: false,
        };
        let raw: Vec<u8> = row.get(4);
        let mut r = Receipt::default();
        r.decode(&raw)
            .map_err(|e| Error::message(format!("decoding olm receipt: {e:?}")))?;
        items.push((source, r));
    }

    let count = items.len();
    for (source, mut r) in items {
        r.state = "rejected".to_owned();
        r.reason = "deadline".to_owned();
        save_receipt(tx, &source, &r).await?;
    }
    Ok(count)
}

impl Store {
    /// Terminally rejects up to 200 staging Olm attempts whose immutable
    /// deadline has elapsed, deleting their staged parts.
    pub async fn expire_olm_attempts(&self) -> Result<usize, Error> {
        let mut client = self.get_client("expiring olm attempts").await?;
        let tx = client
            .transaction()
            .await
            .map_err(|e| Error::database("expiring olm attempts", e))?;

        let body_res: Result<usize, Error> =
            async { expire_olm_attempts_tx(&tx, 200, "").await }.await;

        let n = match body_res {
            Ok(v) => v,
            Err(err) => {
                let _ = tx.rollback().await;
                return Err(err);
            }
        };
        tx.commit()
            .await
            .map_err(|e| Error::database("committing olm attempt expiry", e))?;
        Ok(n)
    }
}
