//! Custom per-client key/value properties and bounded pagination (port of
//! `internal/store/custom.go` and `internal/store/custom_page.go`).

use crate::error::Error;
use crate::store::Store;

/// One custom per-client property.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CustomEntry {
    pub key: String,
    pub value: String,
}

impl Store {
    /// Upserts a custom property for `unique_id`.
    pub async fn custom_set(&self, unique_id: &str, key: &str, value: &str) -> Result<(), Error> {
        let client = self.get_client("setting custom property").await?;
        client
            .execute(
                "INSERT INTO client_custom (unique_id, key, value) VALUES ($1, $2, $3) \
                 ON CONFLICT (unique_id, key) DO UPDATE \
                 SET value = EXCLUDED.value, updated_at = NOW()",
                &[&unique_id, &key, &value],
            )
            .await
            .map_err(|e| Error::database("setting custom property", e))?;
        Ok(())
    }

    /// Removes a custom property for `unique_id`.
    pub async fn custom_del(&self, unique_id: &str, key: &str) -> Result<(), Error> {
        let client = self.get_client("deleting custom property").await?;
        client
            .execute(
                "DELETE FROM client_custom WHERE unique_id = $1 AND key = $2",
                &[&unique_id, &key],
            )
            .await
            .map_err(|e| Error::database("deleting custom property", e))?;
        Ok(())
    }

    /// Returns all custom properties of `unique_id`, ordered by key.
    pub async fn custom_info(&self, unique_id: &str) -> Result<Vec<CustomEntry>, Error> {
        let client = self.get_client("querying custom properties").await?;
        let rows = client
            .query(
                "SELECT key, value FROM client_custom WHERE unique_id = $1 ORDER BY key",
                &[&unique_id],
            )
            .await
            .map_err(|e| Error::database("querying custom properties", e))?;
        Ok(rows
            .into_iter()
            .map(|r| CustomEntry {
                key: r.get(0),
                value: r.get(1),
            })
            .collect())
    }

    /// Returns at most `limit + 1` annotations in key order after `after_key`.
    /// Fails if any stored key exceeds 128 bytes or value exceeds 4096 bytes.
    pub async fn list_custom_page(
        &self,
        unique_id: &str,
        after_key: &str,
        limit: i64,
    ) -> Result<Vec<CustomEntry>, Error> {
        if unique_id.is_empty()
            || unique_id.len() > 128
            || after_key.len() > 128
            || !(1..=100).contains(&limit)
        {
            return Err(Error::message("invalid custom metadata page"));
        }
        let fetch_limit = limit + 1;
        let client = self.get_client("querying custom metadata page").await?;
        let rows = client
            .query(
                "SELECT \
                    CASE WHEN octet_length(key) <= 128 THEN key ELSE NULL END, \
                    CASE WHEN octet_length(value) <= 4096 THEN value ELSE NULL END \
                 FROM client_custom WHERE unique_id = $1 AND ($2 = '' OR key > $2) \
                 ORDER BY key LIMIT $3",
                &[&unique_id, &after_key, &fetch_limit],
            )
            .await
            .map_err(|e| Error::database("querying custom metadata page", e))?;

        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            let key: Option<String> = row.get(0);
            let value: Option<String> = row.get(1);
            let (Some(key), Some(value)) = (key, value) else {
                return Err(Error::message(
                    "stored custom metadata exceeds supported size",
                ));
            };
            out.push(CustomEntry { key, value });
        }
        Ok(out)
    }
}
