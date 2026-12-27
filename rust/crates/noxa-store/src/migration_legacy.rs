//! Legacy `016_chat_consistency.sql` migration compatibility guard (port of
//! `internal/store/migration_legacy.go`).

use std::collections::HashMap;

use tokio_postgres::Client;

use crate::error::Error;
use crate::migration_index::apply_non_transactional_migration;
use crate::migration_sql::canonical_migration_sql;
use crate::store::EmbeddedMigration;

pub const LEGACY_CHAT_CONSISTENCY_FILENAME: &str = "016_chat_consistency.sql";
pub const LEGACY_CHAT_CONSISTENCY_CHECKSUM: &str =
    "52cc829a0ed3713a2d1faac18111a242374b6ef065f9a2dc98f6f8cfc272bf75";
pub const CHAT_REPLY_INDEX_FILENAME: &str = "016z_chat_reply_index.sql";

/// Exact canonical 016 content shipped before marked migrations were
/// restricted to one concurrent index.
pub const LEGACY_CHAT_CONSISTENCY_SQL: &str = "-- voicx:no-transaction
-- 016_chat_consistency.sql — replies, idempotent sends, and optimistic edits.
-- The concurrent indexes are applied as separate autocommit statements by the
-- migration runner so production writes are not blocked while they build.

ALTER TABLE chat_messages
    ADD COLUMN IF NOT EXISTS version BIGINT NOT NULL DEFAULT 1;

ALTER TABLE chat_messages
    ADD COLUMN IF NOT EXISTS client_msg_id TEXT;

CREATE UNIQUE INDEX CONCURRENTLY IF NOT EXISTS idx_chat_messages_client_msg_id
    ON chat_messages (channel_id, from_unique_id, client_msg_id)
    WHERE client_msg_id IS NOT NULL AND client_msg_id <> '';

CREATE INDEX CONCURRENTLY IF NOT EXISTS idx_chat_messages_reply_to
    ON chat_messages (reply_to_id)
    WHERE reply_to_id IS NOT NULL;
";

/// Verifies that the pinned legacy 016 descriptor hashes to the expected
/// SHA-256 digest.
pub fn verify_legacy_chat_consistency_descriptor() -> Result<(), Error> {
    let canonical = canonical_migration_sql(LEGACY_CHAT_CONSISTENCY_SQL.as_bytes());
    let checksum = crate::store::sha256_hex(&canonical);
    if checksum != LEGACY_CHAT_CONSISTENCY_CHECKSUM {
        return Err(Error::message(format!(
            "legacy migration {LEGACY_CHAT_CONSISTENCY_FILENAME} descriptor checksum = {checksum}, want pinned {LEGACY_CHAT_CONSISTENCY_CHECKSUM}"
        )));
    }
    Ok(())
}

pub(crate) async fn repair_legacy_chat_consistency(
    client: &Client,
    embedded_by_name: &HashMap<&str, &EmbeddedMigration>,
) -> Result<(), Error> {
    verify_legacy_chat_consistency_descriptor()?;

    client
        .batch_execute(
            "ALTER TABLE public.chat_messages \
             ADD COLUMN IF NOT EXISTS version BIGINT NOT NULL DEFAULT 1",
        )
        .await
        .map_err(|e| Error::database("repairing legacy chat version column", e))?;

    client
        .batch_execute(
            "ALTER TABLE public.chat_messages \
             ADD COLUMN IF NOT EXISTS client_msg_id TEXT",
        )
        .await
        .map_err(|e| Error::database("repairing legacy client-message column", e))?;

    for filename in [LEGACY_CHAT_CONSISTENCY_FILENAME, CHAT_REPLY_INDEX_FILENAME] {
        let Some(migration) = embedded_by_name.get(filename) else {
            return Err(Error::message(format!(
                "legacy compatibility requires embedded migration {filename}"
            )));
        };
        let sql = std::str::from_utf8(&migration.content).map_err(|e| {
            Error::message(format!("embedded migration {filename} is not UTF-8: {e}"))
        })?;
        apply_non_transactional_migration(client, sql)
            .await
            .map_err(|e| Error::message(format!("verifying legacy index via {filename}: {e}")))?;
    }

    Ok(())
}
