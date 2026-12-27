//! Complaints queries and keyset pagination (port of
//! `internal/store/complaints.go` and `internal/store/complaint_page.go`).

use time::OffsetDateTime;

use crate::error::Error;
use crate::store::Store;

/// Maximum number of open complaints per reporter.
pub const MAX_OPEN_COMPLAINTS: i64 = 5;

/// Bounds [`Store::list_complaints`] so the list always fits one wire frame.
pub const MAX_LISTED_COMPLAINTS: i64 = 25;

/// One row of the `complaints` table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Complaint {
    pub id: i64,
    pub reporter: String,
    pub target: String,
    pub reason: String,
    pub created_at: OffsetDateTime,
}

fn scan_complaint(row: tokio_postgres::Row) -> Complaint {
    Complaint {
        id: row.get(0),
        reporter: row.get(1),
        target: row.get(2),
        reason: row.get(3),
        created_at: row.get(4),
    }
}

impl Store {
    /// Records a complaint, enforcing [`MAX_OPEN_COMPLAINTS`] per reporter
    /// under a transaction-scoped advisory lock. Returns
    /// [`Error::ComplaintLimit`] when the reporter is already at the cap.
    pub async fn add_complaint(
        &self,
        reporter: &str,
        target: &str,
        reason: &str,
    ) -> Result<(), Error> {
        let mut client = self.get_client("starting complaint transaction").await?;
        let tx = client
            .transaction()
            .await
            .map_err(|e| Error::database("starting complaint transaction", e))?;

        let body_res: Result<(), Error> = async {
            tx.execute(
                "SELECT pg_advisory_xact_lock(hashtextextended('complaints:' || $1, 0))",
                &[&reporter],
            )
            .await
            .map_err(|e| Error::database("locking complaint reporter", e))?;

            let row = tx
                .query_one(
                    "SELECT COUNT(*) FROM complaints WHERE reporter = $1",
                    &[&reporter],
                )
                .await
                .map_err(|e| Error::database("counting open complaints", e))?;
            let open: i64 = row.get(0);
            if open >= MAX_OPEN_COMPLAINTS {
                return Err(Error::ComplaintLimit);
            }

            tx.execute(
                "INSERT INTO complaints (reporter, target, reason) VALUES ($1, $2, $3)",
                &[&reporter, &target, &reason],
            )
            .await
            .map_err(|e| Error::database("inserting complaint", e))?;
            Ok(())
        }
        .await;

        if let Err(err) = body_res {
            let _ = tx.rollback().await;
            return Err(err);
        }
        tx.commit()
            .await
            .map_err(|e| Error::database("committing complaint", e))?;
        Ok(())
    }

    /// Returns the newest [`MAX_LISTED_COMPLAINTS`] complaints, oldest first.
    pub async fn list_complaints(&self) -> Result<Vec<Complaint>, Error> {
        let client = self.get_client("querying complaints").await?;
        let rows = client
            .query(
                "SELECT id, reporter, target, reason, created_at FROM ( \
                    SELECT id, reporter, target, reason, created_at \
                    FROM complaints ORDER BY id DESC LIMIT $1 \
                 ) newest ORDER BY id",
                &[&MAX_LISTED_COMPLAINTS],
            )
            .await
            .map_err(|e| Error::database("querying complaints", e))?;
        Ok(rows.into_iter().map(scan_complaint).collect())
    }

    /// Removes complaints filed against `target`. An empty `reporter` clears
    /// every complaint against `target`; otherwise only those filed by
    /// `reporter`. Returns the number of rows removed.
    pub async fn delete_complaints_against(
        &self,
        target: &str,
        reporter: &str,
    ) -> Result<i64, Error> {
        let client = self.get_client("deleting complaints").await?;
        let deleted = if reporter.is_empty() {
            client
                .execute("DELETE FROM complaints WHERE target = $1", &[&target])
                .await
        } else {
            client
                .execute(
                    "DELETE FROM complaints WHERE target = $1 AND reporter = $2",
                    &[&target, &reporter],
                )
                .await
        }
        .map_err(|e| Error::database("deleting complaints", e))?;
        Ok(i64::try_from(deleted).unwrap_or(i64::MAX))
    }

    /// Returns up to `limit + 1` rows in native oldest-first order with
    /// `id > after_id`. `limit` must be in `1..=100`.
    pub async fn list_complaint_page(
        &self,
        after_id: i64,
        limit: i64,
    ) -> Result<Vec<Complaint>, Error> {
        if after_id < 0 || !(1..=100).contains(&limit) {
            return Err(Error::message("invalid complaint page"));
        }
        let fetch_limit = limit + 1;
        let client = self.get_client("listing complaint page").await?;
        let rows = client
            .query(
                "SELECT id, reporter, target, reason, created_at \
                 FROM complaints WHERE id > $1 ORDER BY id LIMIT $2",
                &[&after_id, &fetch_limit],
            )
            .await
            .map_err(|e| Error::database("listing complaint page", e))?;
        Ok(rows.into_iter().map(scan_complaint).collect())
    }
}
