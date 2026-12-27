//! Audit log persistence and listing (port of `internal/store/audit.go`).

use time::OffsetDateTime;

use crate::error::Error;
use crate::store::Store;

/// One row of the `audit_log` table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditEntry {
    pub id: i64,
    pub actor: String,
    pub action: String,
    pub target: String,
    pub detail: String,
    pub created_at: OffsetDateTime,
    /// `None`: legacy/unclassified history (`NULL`); `Some(vec![])`: explicit
    /// server scope (`'{}'`).
    pub channel_ids: Option<Vec<i64>>,
}

impl Store {
    /// Writes an audit entry with scope channel IDs separated from free-form
    /// detail. Best-effort: failures are logged with `tracing::warn!` rather
    /// than aborting the caller's action.
    pub async fn audit_scoped(
        &self,
        actor: &str,
        action: &str,
        target: &str,
        detail: &str,
        channel_ids: Option<&[i64]>,
    ) {
        let client = match self.get_client("writing audit log").await {
            Ok(c) => c,
            Err(err) => {
                tracing::warn!(action, target, error = %err, "audit write failed");
                return;
            }
        };
        if let Err(err) = client
            .execute(
                "INSERT INTO audit_log (actor_unique_id, action, target, detail, scope_channel_ids) \
                 VALUES ($1, $2, $3, $4, $5)",
                &[&actor, &action, &target, &detail, &channel_ids],
            )
            .await
        {
            tracing::warn!(action, target, error = %err, "audit write failed");
        }
    }

    /// Returns up to `limit` audit entries, newest first, with `id < before_id`
    /// (`before_id <= 0` returns the latest page). Limits outside `1..=200`
    /// default to `50`.
    pub async fn audit_list(&self, before_id: i64, limit: i64) -> Result<Vec<AuditEntry>, Error> {
        let limit = if limit <= 0 || limit > 200 { 50 } else { limit };
        let client = self.get_client("listing audit log").await?;
        let rows = if before_id > 0 {
            client
                .query(
                    "SELECT id, actor_unique_id, action, target, detail, created_at, scope_channel_ids \
                     FROM audit_log WHERE id < $1 ORDER BY id DESC LIMIT $2",
                    &[&before_id, &limit],
                )
                .await
        } else {
            client
                .query(
                    "SELECT id, actor_unique_id, action, target, detail, created_at, scope_channel_ids \
                     FROM audit_log ORDER BY id DESC LIMIT $1",
                    &[&limit],
                )
                .await
        }
        .map_err(|e| Error::database("listing audit log", e))?;

        Ok(rows
            .into_iter()
            .map(|row| AuditEntry {
                id: row.get(0),
                actor: row.get(1),
                action: row.get(2),
                target: row.get(3),
                detail: row.get(4),
                created_at: row.get(5),
                channel_ids: row.get(6),
            })
            .collect())
    }
}
