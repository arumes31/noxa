//! File-transfer metadata and physical quota queries (port of
//! `internal/store/files.go`).

use time::OffsetDateTime;

use crate::error::Error;
use crate::store::Store;

/// One uploaded file row in the `files` table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileRecord {
    pub id: i64,
    pub channel_id: i64,
    /// Virtual folder (`""` = channel root).
    pub folder: String,
    pub name: String,
    pub size: i64,
    pub sha256: String,
    pub uploader: String,
    /// Client-encrypted chat attachment (refused by plain file browser/links).
    pub encrypted: bool,
    pub uploaded_at: OffsetDateTime,
}

const FILE_COLS: &str =
    "id, channel_id, folder, name, size, sha256, COALESCE(uploader, ''), encrypted, uploaded_at";

fn scan_file(row: tokio_postgres::Row) -> FileRecord {
    FileRecord {
        id: row.get(0),
        channel_id: row.get(1),
        folder: row.get(2),
        name: row.get(3),
        size: row.get(4),
        sha256: row.get(5),
        uploader: row.get(6),
        encrypted: row.get(7),
        uploaded_at: row.get(8),
    }
}

/// Escapes SQL `LIKE` metacharacters (`\`, `%`, `_`) for use with `ESCAPE '\'`.
pub(crate) fn like_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        if matches!(ch, '\\' | '%' | '_') {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

impl Store {
    /// Inserts or replaces a file record keyed by `(channel_id, folder, name)`.
    pub async fn add_file(&self, rec: &FileRecord) -> Result<(), Error> {
        let client = self.get_client("upserting file").await?;
        client
            .execute(
                "INSERT INTO files (channel_id, folder, name, size, sha256, uploader, encrypted) \
                 VALUES ($1, $2, $3, $4, $5, $6, $7) \
                 ON CONFLICT (channel_id, folder, name) DO UPDATE \
                 SET size = EXCLUDED.size, sha256 = EXCLUDED.sha256, \
                     uploader = EXCLUDED.uploader, encrypted = EXCLUDED.encrypted, \
                     uploaded_at = NOW()",
                &[
                    &rec.channel_id,
                    &rec.folder,
                    &rec.name,
                    &rec.size,
                    &rec.sha256,
                    &rec.uploader,
                    &rec.encrypted,
                ],
            )
            .await
            .map_err(|e| Error::database("upserting file", e))?;
        Ok(())
    }

    /// Returns the file record for `(channel_id, folder, name)`, or
    /// [`Error::FileNotFound`].
    pub async fn get_file(
        &self,
        channel_id: i64,
        folder: &str,
        name: &str,
    ) -> Result<FileRecord, Error> {
        let client = self.get_client("querying file").await?;
        let query = format!(
            "SELECT {FILE_COLS} FROM files WHERE channel_id = $1 AND folder = $2 AND name = $3"
        );
        let row = client
            .query_opt(&query, &[&channel_id, &folder, &name])
            .await
            .map_err(|e| Error::database("querying file", e))?;
        row.map(scan_file).ok_or(Error::FileNotFound)
    }

    /// Lists files in one folder of a channel, ordered by name.
    pub async fn list_files(
        &self,
        channel_id: i64,
        folder: &str,
    ) -> Result<Vec<FileRecord>, Error> {
        let client = self.get_client("querying files").await?;
        let query = format!(
            "SELECT {FILE_COLS} FROM files WHERE channel_id = $1 AND folder = $2 ORDER BY name"
        );
        let rows = client
            .query(&query, &[&channel_id, &folder])
            .await
            .map_err(|e| Error::database("querying files", e))?;
        Ok(rows.into_iter().map(scan_file).collect())
    }

    /// Lists distinct non-empty virtual folders in a channel, ordered by name.
    pub async fn list_file_folders(&self, channel_id: i64) -> Result<Vec<String>, Error> {
        let client = self.get_client("querying file folders").await?;
        let rows = client
            .query(
                "SELECT DISTINCT folder FROM files \
                 WHERE channel_id = $1 AND folder <> '' ORDER BY folder",
                &[&channel_id],
            )
            .await
            .map_err(|e| Error::database("querying file folders", e))?;
        Ok(rows.into_iter().map(|r| r.get(0)).collect())
    }

    /// Lists rotated old versions (`<base_name>.v1`..`v9`) in a folder.
    pub async fn list_file_versions(
        &self,
        channel_id: i64,
        folder: &str,
        base_name: &str,
    ) -> Result<Vec<FileRecord>, Error> {
        let client = self.get_client("querying file versions").await?;
        let query = format!(
            "SELECT {FILE_COLS} FROM files \
             WHERE channel_id = $1 AND folder = $2 AND name LIKE $3 ESCAPE '\\' ORDER BY name"
        );
        let pattern = format!("{}.v%", like_escape(base_name));
        let rows = client
            .query(&query, &[&channel_id, &folder, &pattern])
            .await
            .map_err(|e| Error::database("querying file versions", e))?;

        let prefix = format!("{base_name}.v");
        let mut out = Vec::new();
        for row in rows {
            let rec = scan_file(row);
            let Some(rest) = rec.name.strip_prefix(&prefix) else {
                continue;
            };
            if rest.len() != 1 || !matches!(rest.as_bytes()[0], b'1'..=b'9') {
                continue;
            }
            out.push(rec);
        }
        Ok(out)
    }

    /// Moves/renames a file within its channel.
    pub async fn rename_file(
        &self,
        channel_id: i64,
        folder: &str,
        name: &str,
        new_folder: &str,
        new_name: &str,
    ) -> Result<(), Error> {
        self.move_file(channel_id, folder, name, channel_id, new_folder, new_name)
            .await
    }

    /// Relocates a file record, possibly into another channel. Returns
    /// [`Error::FileExists`] on destination collision or
    /// [`Error::FileNotFound`] if the source row does not exist.
    pub async fn move_file(
        &self,
        channel_id: i64,
        folder: &str,
        name: &str,
        new_channel_id: i64,
        new_folder: &str,
        new_name: &str,
    ) -> Result<(), Error> {
        let client = self.get_client("moving file").await?;
        let res = client
            .execute(
                "UPDATE files SET channel_id = $4, folder = $5, name = $6 \
                 WHERE channel_id = $1 AND folder = $2 AND name = $3",
                &[
                    &channel_id,
                    &folder,
                    &name,
                    &new_channel_id,
                    &new_folder,
                    &new_name,
                ],
            )
            .await;
        match res {
            Ok(0) => Err(Error::FileNotFound),
            Ok(_) => Ok(()),
            Err(err) => {
                if err
                    .as_db_error()
                    .is_some_and(|db| db.code().code() == "23505")
                {
                    return Err(Error::FileExists(new_name.to_owned()));
                }
                Err(Error::database("moving file", err))
            }
        }
    }

    /// Deletes a file record, returning [`Error::FileNotFound`] if absent.
    pub async fn delete_file(
        &self,
        channel_id: i64,
        folder: &str,
        name: &str,
    ) -> Result<(), Error> {
        let client = self.get_client("deleting file").await?;
        let deleted = client
            .execute(
                "DELETE FROM files WHERE channel_id = $1 AND folder = $2 AND name = $3",
                &[&channel_id, &folder, &name],
            )
            .await
            .map_err(|e| Error::database("deleting file", e))?;
        if deleted == 0 {
            return Err(Error::FileNotFound);
        }
        Ok(())
    }

    /// Finds another file in `channel_id` with the same `sha256`, excluding
    /// `(excl_folder, excl_name)`.
    pub async fn find_file_by_sha(
        &self,
        channel_id: i64,
        sha256: &str,
        excl_folder: &str,
        excl_name: &str,
    ) -> Result<Option<FileRecord>, Error> {
        let client = self.get_client("querying file by sha256").await?;
        let query = format!(
            "SELECT {FILE_COLS} FROM files \
             WHERE channel_id = $1 AND sha256 = $2 AND NOT (folder = $3 AND name = $4) \
             ORDER BY uploaded_at DESC LIMIT 1"
        );
        let row = client
            .query_opt(&query, &[&channel_id, &sha256, &excl_folder, &excl_name])
            .await
            .map_err(|e| Error::database("querying file by sha256", e))?;
        Ok(row.map(scan_file))
    }

    /// Returns `(channel_bytes, uploader_bytes)` already charged for `sha256`
    /// in `channel_id`.
    pub async fn file_content_usage(
        &self,
        channel_id: i64,
        sha256: &str,
        uploader: &str,
    ) -> Result<(i64, i64), Error> {
        let client = self.get_client("querying content quota usage").await?;
        let row = client
            .query_one(
                "SELECT COALESCE(MAX(size), 0), \
                        COALESCE(MAX(size) FILTER (WHERE uploader = $3), 0) \
                 FROM files WHERE channel_id = $1 AND sha256 = $2",
                &[&channel_id, &sha256, &uploader],
            )
            .await
            .map_err(|e| Error::database("querying content quota usage", e))?;
        Ok((row.get(0), row.get(1)))
    }

    /// Returns the uploader's remaining charge for `sha256` in `channel_id`
    /// excluding `(folder, name)`.
    pub async fn uploader_content_usage_except(
        &self,
        channel_id: i64,
        sha256: &str,
        uploader: &str,
        folder: &str,
        name: &str,
    ) -> Result<i64, Error> {
        let client = self
            .get_client("querying remaining uploader content")
            .await?;
        let row = client
            .query_one(
                "SELECT COALESCE(MAX(size), 0) FROM files \
                 WHERE channel_id = $1 AND sha256 = $2 AND uploader = $3 \
                   AND NOT (folder = $4 AND name = $5)",
                &[&channel_id, &sha256, &uploader, &folder, &name],
            )
            .await
            .map_err(|e| Error::database("querying remaining uploader content", e))?;
        Ok(row.get(0))
    }

    /// Returns the physical bytes occupied by a channel's files (deduplicating
    /// identical `sha256` blobs within the channel).
    pub async fn channel_file_usage(&self, channel_id: i64) -> Result<i64, Error> {
        let client = self.get_client("querying channel file usage").await?;
        let row = client
            .query_one(
                "SELECT COALESCE(SUM(sz), 0)::bigint FROM \
                 (SELECT MAX(size) AS sz FROM files WHERE channel_id = $1 GROUP BY sha256) t",
                &[&channel_id],
            )
            .await
            .map_err(|e| Error::database("querying channel file usage", e))?;
        Ok(row.get(0))
    }

    /// Returns the physical bytes occupied by `uploader` across all channels.
    pub async fn uploader_file_usage(&self, uploader: &str) -> Result<i64, Error> {
        if uploader.is_empty() {
            return Ok(0);
        }
        let client = self.get_client("querying uploader file usage").await?;
        let row = client
            .query_one(
                "SELECT COALESCE(SUM(sz), 0)::bigint FROM \
                 (SELECT MAX(size) AS sz FROM files WHERE uploader = $1 GROUP BY channel_id, sha256) t",
                &[&uploader],
            )
            .await
            .map_err(|e| Error::database("querying uploader file usage", e))?;
        Ok(row.get(0))
    }
}
