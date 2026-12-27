//! Ban administration queries and keyset pagination (port of
//! `internal/store/bans.go` and `internal/store/ban_page.go`).

use time::OffsetDateTime;

use crate::error::Error;
use crate::store::Store;

/// One row of the `bans` table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BanRecord {
    pub id: i64,
    /// `0` = IP, `1` = unique_id, `2` = nickname.
    pub ban_type: i32,
    pub value: String,
    pub reason: String,
    /// Unique ID of the issuer (`""` when unknown).
    pub banned_by: String,
    pub created_at: OffsetDateTime,
    /// `None` = permanent ban.
    pub expires_at: Option<OffsetDateTime>,
}

fn scan_ban(row: tokio_postgres::Row) -> BanRecord {
    let ban_type: i16 = row.get(1);
    BanRecord {
        id: row.get(0),
        ban_type: i32::from(ban_type),
        value: row.get(2),
        reason: row.get(3),
        banned_by: row.get(4),
        created_at: row.get(5),
        expires_at: row.get(6),
    }
}

impl Store {
    /// Returns the most recent 500 bans, newest first.
    pub async fn list_bans(&self) -> Result<Vec<BanRecord>, Error> {
        let client = self.get_client("listing bans").await?;
        let rows = client
            .query(
                "SELECT b.id, b.ban_type, b.value, COALESCE(b.reason, ''), \
                        COALESCE(u.unique_id, ''), b.banned_at, b.expires_at \
                 FROM bans b LEFT JOIN users u ON u.id = b.banned_by \
                 ORDER BY b.id DESC \
                 LIMIT 500",
                &[],
            )
            .await
            .map_err(|e| Error::database("listing bans", e))?;
        Ok(rows.into_iter().map(scan_ban).collect())
    }

    /// Lifts one ban by ID. Lifting a unique-ID ban (`ban_type = 1`) also
    /// lifts the companion IP bans inserted in the same statement.
    pub async fn delete_ban(&self, id: i64) -> Result<(), Error> {
        let client = self.get_client("deleting ban").await?;
        client
            .execute(
                "WITH lifted AS (DELETE FROM bans WHERE id = $1 \
                     RETURNING ban_type, banned_at, banned_by, channel_id, reason, expires_at) \
                 DELETE FROM bans b USING lifted l \
                 WHERE l.ban_type = 1 AND b.ban_type = 0 AND b.banned_at = l.banned_at \
                   AND b.banned_by IS NOT DISTINCT FROM l.banned_by \
                   AND b.channel_id IS NOT DISTINCT FROM l.channel_id \
                   AND b.reason IS NOT DISTINCT FROM l.reason \
                   AND b.expires_at IS NOT DISTINCT FROM l.expires_at",
                &[&id],
            )
            .await
            .map_err(|e| Error::database("deleting ban", e))?;
        Ok(())
    }

    /// Returns the durable issuer account ID for ban `id`.
    /// `None` means the ban does not exist; `Some(0)` denotes an unknown
    /// legacy issuer.
    pub async fn ban_issuer(&self, id: i64) -> Result<Option<i64>, Error> {
        let client = self.get_client("reading ban issuer").await?;
        let row = client
            .query_opt(
                "SELECT COALESCE(banned_by, 0) FROM bans WHERE id = $1",
                &[&id],
            )
            .await
            .map_err(|e| Error::database("reading ban issuer", e))?;
        Ok(row.map(|r| r.get(0)))
    }

    /// Returns at most `limit + 1` bans, newest first, with `id < before_id`
    /// (or latest when `before_id == 0`). `limit` must be in `1..=100`.
    pub async fn list_ban_page(&self, before_id: i64, limit: i64) -> Result<Vec<BanRecord>, Error> {
        if before_id < 0 || !(1..=100).contains(&limit) {
            return Err(Error::message("invalid ban page"));
        }
        let fetch_limit = limit + 1;
        let client = self.get_client("listing ban page").await?;
        let rows = client
            .query(
                "SELECT b.id, b.ban_type, b.value, COALESCE(b.reason, ''), \
                        COALESCE(u.unique_id, ''), b.banned_at, b.expires_at \
                 FROM bans b LEFT JOIN users u ON u.id = b.banned_by \
                 WHERE ($1::bigint = 0 OR b.id < $1) \
                 ORDER BY b.id DESC LIMIT $2",
                &[&before_id, &fetch_limit],
            )
            .await
            .map_err(|e| Error::database("listing ban page", e))?;
        Ok(rows.into_iter().map(scan_ban).collect())
    }
}
