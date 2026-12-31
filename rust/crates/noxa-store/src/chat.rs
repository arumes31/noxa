//! Server-side encrypted channel/global chat history, pins, reactions, bulk
//! deletion, server settings, and legacy plaintext backfill (port of
//! `internal/store/chat.go`).

use std::collections::HashMap;

use deadpool_postgres::GenericClient;
use noxa_safecast::i64_to_u32;
use time::OffsetDateTime;
use tokio_postgres::types::ToSql;

use crate::error::Error;
use crate::store::Store;

/// Bounds a channel's pins: every pins request returns all of them with their
/// message bodies.
pub const MAX_PINS_PER_CHANNEL: i64 = 100;

/// Maximum distinct reactions one user may place on a single message.
pub const MAX_REACTIONS_PER_USER: i64 = 20;

/// Maximum distinct reaction labels on a single message.
pub const MAX_REACTION_LABELS_PER_MESSAGE: i64 = 64;

const CHAT_HISTORY_COLUMNS: &str = "id, from_unique_id, from_nickname, reply_to_id, version, \
    COALESCE(client_msg_id, ''), body_enc, key_id, sent_at, edited_at, deleted_at";

/// One stored channel/global chat message. `body_enc` holds the scope-key
/// ciphertext and is empty (with `key_id == 0`) for tombstoned messages.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatMessage {
    pub id: i64,
    pub channel_id: i64,
    pub from_unique_id: String,
    pub from_nickname: String,
    pub reply_to_id: i64,
    pub version: u64,
    pub client_msg_id: String,
    pub body_enc: String,
    pub key_id: u32,
    pub sent_at: OffsetDateTime,
    pub edited_at: Option<OffsetDateTime>,
    pub deleted_at: Option<OffsetDateTime>,
}

/// One pre-012 plaintext row read by the one-shot backfill.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LegacyChatRow {
    pub id: i64,
    pub channel_id: i64,
    pub body: String,
}

/// One pinned message along with its (possibly tombstoned) content.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PinnedMessage {
    pub message_id: i64,
    pub pinned_by: String,
    pub pinned_at: OffsetDateTime,
    pub message: Option<ChatMessage>,
}

fn scan_chat_history_row(row: &tokio_postgres::Row, channel_id: i64) -> Result<ChatMessage, Error> {
    let id: i64 = row.get(0);
    let reply_to_id: Option<i64> = row.get(3);
    let version_raw: i64 = row.get(4);
    let version = u64::try_from(version_raw).map_err(|_| {
        Error::message(format!(
            "scanning chat message {id} has negative version {version_raw}"
        ))
    })?;
    let key_id_raw: i64 = row.get(7);
    let key_id = i64_to_u32(key_id_raw).map_err(|err| {
        Error::message(format!(
            "scanning chat message {id} has invalid key id {key_id_raw}: {err}"
        ))
    })?;
    Ok(ChatMessage {
        id,
        channel_id,
        from_unique_id: row.get(1),
        from_nickname: row.get(2),
        reply_to_id: reply_to_id.unwrap_or(0),
        version,
        client_msg_id: row.get(5),
        body_enc: row.get(6),
        key_id,
        sent_at: row.get(8),
        edited_at: row.get(9),
        deleted_at: row.get(10),
    })
}

async fn query_reactions<C: GenericClient>(
    client: &C,
    message_id: i64,
) -> Result<HashMap<String, i64>, Error> {
    let rows = client
        .query(
            "SELECT emoji, COUNT(*) FROM chat_reactions WHERE message_id = $1 GROUP BY emoji",
            &[&message_id],
        )
        .await
        .map_err(|e| Error::database("querying reactions", e))?;
    let mut out = HashMap::with_capacity(rows.len());
    for row in rows {
        let emoji: String = row.get(0);
        let count: i64 = row.get(1);
        out.insert(emoji, count);
    }
    Ok(out)
}

impl Store {
    /// Inserts a channel/global message and returns `(id, inserted)`.
    /// `channel_id == 0` is the global scope. Retrying with the same
    /// `client_msg_id` returns `(existing_id, false)`.
    #[allow(clippy::too_many_arguments)]
    pub async fn store_chat_message(
        &self,
        channel_id: i64,
        from_unique_id: &str,
        from_nickname: &str,
        body_enc: &str,
        key_id: u32,
        reply_to_id: i64,
        client_msg_id: &str,
    ) -> Result<(i64, bool), Error> {
        let scope: i16 = if channel_id == 0 { 0 } else { 1 };
        let key_id_i64 = i64::from(key_id);
        let client = self.get_client("storing chat message").await?;
        let row = client
            .query_opt(
                "INSERT INTO chat_messages \
                 (scope, channel_id, from_unique_id, from_nickname, body_enc, key_id, reply_to_id, client_msg_id) \
                 VALUES ($1, $2, $3, $4, $5, $6, NULLIF($7::bigint, 0), NULLIF($8, '')) \
                 ON CONFLICT (channel_id, from_unique_id, client_msg_id) \
                 WHERE client_msg_id IS NOT NULL AND client_msg_id <> '' \
                 DO NOTHING RETURNING id",
                &[
                    &scope,
                    &channel_id,
                    &from_unique_id,
                    &from_nickname,
                    &body_enc,
                    &key_id_i64,
                    &reply_to_id,
                    &client_msg_id,
                ],
            )
            .await
            .map_err(|e| Error::database("storing chat message", e))?;
        if let Some(row) = row {
            return Ok((row.get(0), true));
        }
        let existing = client
            .query_one(
                "SELECT id FROM chat_messages \
                 WHERE channel_id = $1 AND from_unique_id = $2 AND client_msg_id = $3",
                &[&channel_id, &from_unique_id, &client_msg_id],
            )
            .await
            .map_err(|e| Error::database("loading idempotent chat message", e))?;
        Ok((existing.get(0), false))
    }

    /// Returns up to `limit` messages of a scope, newest first, with `id < before_id`
    /// (`before_id == 0` selects the latest page).
    pub async fn chat_history(
        &self,
        channel_id: i64,
        before_id: i64,
        limit: i64,
    ) -> Result<Vec<ChatMessage>, Error> {
        let limit = if limit <= 0 || limit > 200 { 50 } else { limit };
        if before_id > 0 {
            let q = format!(
                "SELECT {CHAT_HISTORY_COLUMNS} FROM chat_messages \
                 WHERE channel_id = $1 AND id < $2 ORDER BY id DESC LIMIT $3"
            );
            self.query_chat_history(channel_id, &q, &[&channel_id, &before_id, &limit])
                .await
        } else {
            let q = format!(
                "SELECT {CHAT_HISTORY_COLUMNS} FROM chat_messages \
                 WHERE channel_id = $1 ORDER BY id DESC LIMIT $2"
            );
            self.query_chat_history(channel_id, &q, &[&channel_id, &limit])
                .await
        }
    }

    /// Returns a window of up to `limit` messages centred on `around_id`, newest first.
    pub async fn chat_history_around(
        &self,
        channel_id: i64,
        around_id: i64,
        limit: i64,
    ) -> Result<Vec<ChatMessage>, Error> {
        let limit = if limit <= 0 || limit > 200 { 50 } else { limit };
        let older = limit / 2 + 1;
        let newer = limit - older;
        let q = format!(
            "SELECT {CHAT_HISTORY_COLUMNS} FROM (\
                (SELECT * FROM chat_messages WHERE channel_id = $1 AND id <= $2 ORDER BY id DESC LIMIT $3) \
                UNION ALL \
                (SELECT * FROM chat_messages WHERE channel_id = $1 AND id > $2 ORDER BY id ASC LIMIT $4)\
             ) AS around_window ORDER BY id DESC"
        );
        self.query_chat_history(channel_id, &q, &[&channel_id, &around_id, &older, &newer])
            .await
    }

    /// Returns up to `limit` messages with `id > after_id`, newest first.
    pub async fn chat_history_after(
        &self,
        channel_id: i64,
        after_id: i64,
        limit: i64,
    ) -> Result<Vec<ChatMessage>, Error> {
        let limit = if limit <= 0 || limit > 200 { 50 } else { limit };
        let q = format!(
            "SELECT {CHAT_HISTORY_COLUMNS} FROM (\
                SELECT * FROM chat_messages WHERE channel_id = $1 AND id > $2 ORDER BY id ASC LIMIT $3\
             ) AS page ORDER BY id DESC"
        );
        self.query_chat_history(channel_id, &q, &[&channel_id, &after_id, &limit])
            .await
    }

    async fn query_chat_history(
        &self,
        channel_id: i64,
        q: &str,
        params: &[&(dyn ToSql + Sync)],
    ) -> Result<Vec<ChatMessage>, Error> {
        let client = self.get_client("querying chat history").await?;
        let rows = client
            .query(q, params)
            .await
            .map_err(|e| Error::database("querying chat history", e))?;
        let mut out = Vec::with_capacity(rows.len());
        for row in &rows {
            out.push(scan_chat_history_row(row, channel_id)?);
        }
        Ok(out)
    }

    /// Returns one message by ID, or `Ok(None)` if not found.
    pub async fn get_chat_message(&self, id: i64) -> Result<Option<ChatMessage>, Error> {
        let client = self.get_client("querying chat message").await?;
        let row = client
            .query_opt(
                "SELECT channel_id, from_unique_id, from_nickname, reply_to_id, version, \
                        COALESCE(client_msg_id, ''), body_enc, key_id, sent_at, edited_at, deleted_at \
                 FROM chat_messages WHERE id = $1",
                &[&id],
            )
            .await
            .map_err(|e| Error::database("querying chat message", e))?;
        let Some(row) = row else {
            return Ok(None);
        };
        let channel_id: i64 = row.get(0);
        let reply_to_id: Option<i64> = row.get(3);
        let version_raw: i64 = row.get(4);
        let version = u64::try_from(version_raw).map_err(|_| {
            Error::message(format!(
                "querying chat message {id} returned negative version {version_raw}"
            ))
        })?;
        let key_id_raw: i64 = row.get(7);
        let key_id = i64_to_u32(key_id_raw).map_err(|err| {
            Error::message(format!(
                "querying chat message {id} returned invalid key id {key_id_raw}: {err}"
            ))
        })?;
        Ok(Some(ChatMessage {
            id,
            channel_id,
            from_unique_id: row.get(1),
            from_nickname: row.get(2),
            reply_to_id: reply_to_id.unwrap_or(0),
            version,
            client_msg_id: row.get(5),
            body_enc: row.get(6),
            key_id,
            sent_at: row.get(8),
            edited_at: row.get(9),
            deleted_at: row.get(10),
        }))
    }

    /// Replaces ciphertext and stamps `edited_at`, returning the new version.
    /// Returns [`Error::ChatEditConflict`] if deleted or `expected_version`
    /// does not match.
    pub async fn edit_chat_message(
        &self,
        id: i64,
        body_enc: &str,
        key_id: u32,
        expected_version: u64,
    ) -> Result<u64, Error> {
        let Ok(expected_i64) = i64::try_from(expected_version) else {
            return Err(Error::ChatEditConflict);
        };
        let key_id_i64 = i64::from(key_id);
        let client = self.get_client("editing chat message").await?;
        let row = client
            .query_opt(
                "UPDATE chat_messages \
                 SET body_enc = $1, key_id = $2, body = '', edited_at = NOW(), version = version + 1 \
                 WHERE id = $3 AND deleted_at IS NULL AND ($4::bigint = 0 OR version = $4) \
                 RETURNING version",
                &[&body_enc, &key_id_i64, &id, &expected_i64],
            )
            .await
            .map_err(|e| Error::database("editing chat message", e))?;
        let Some(row) = row else {
            return Err(Error::ChatEditConflict);
        };
        let version: i64 = row.get(0);
        u64::try_from(version).map_err(|_| {
            Error::message(format!(
                "editing chat message returned negative version {version}"
            ))
        })
    }

    /// Tombstones a message and removes any pin on it in one statement.
    pub async fn delete_chat_message(&self, id: i64) -> Result<(), Error> {
        let client = self.get_client("deleting chat message").await?;
        let row = client
            .query_opt(
                "WITH gone AS (\
                    UPDATE chat_messages SET body = '', body_enc = '', key_id = 0, deleted_at = NOW() \
                    WHERE id = $1 AND deleted_at IS NULL RETURNING id\
                 ), unpinned AS (DELETE FROM pinned_messages WHERE message_id IN (SELECT id FROM gone)) \
                 SELECT id FROM gone",
                &[&id],
            )
            .await
            .map_err(|e| Error::database("deleting chat message", e))?;
        if row.is_none() {
            return Err(Error::message("chat message not found or already deleted"));
        }
        Ok(())
    }

    /// Pins a live message in a channel (idempotent), bounded to
    /// [`MAX_PINS_PER_CHANNEL`].
    pub async fn pin_chat_message(
        &self,
        channel_id: i64,
        message_id: i64,
        pinned_by: &str,
    ) -> Result<(), Error> {
        let mut client = self.get_client("pinning message").await?;
        let tx = client
            .transaction()
            .await
            .map_err(|e| Error::database("pinning message", e))?;

        let body_res: Result<bool, Error> = async {
            let lock_key = format!("pins:{channel_id}");
            tx.execute(
                "SELECT pg_advisory_xact_lock(hashtextextended($1, 0))",
                &[&lock_key],
            )
            .await
            .map_err(|e| Error::database("locking pins", e))?;

            let live: bool = tx
                .query_one(
                    "SELECT EXISTS (SELECT 1 FROM chat_messages \
                     WHERE id = $1 AND channel_id = $2 AND deleted_at IS NULL FOR SHARE)",
                    &[&message_id, &channel_id],
                )
                .await
                .map_err(|e| Error::database("checking message before pin", e))?
                .get(0);
            if !live {
                return Err(Error::NotFound);
            }

            let row = tx
                .query_one(
                    "SELECT COUNT(*), COALESCE(bool_or(message_id = $2), false) \
                     FROM pinned_messages WHERE channel_id = $1",
                    &[&channel_id, &message_id],
                )
                .await
                .map_err(|e| Error::database("counting pins", e))?;
            let count: i64 = row.get(0);
            let already: bool = row.get(1);
            if already {
                return Ok(false);
            }
            if count >= MAX_PINS_PER_CHANNEL {
                return Err(Error::PinLimit);
            }

            tx.execute(
                "INSERT INTO pinned_messages (channel_id, message_id, pinned_by) \
                 VALUES ($1, $2, $3) ON CONFLICT DO NOTHING",
                &[&channel_id, &message_id, &pinned_by],
            )
            .await
            .map_err(|e| Error::database("pinning message", e))?;
            Ok(true)
        }
        .await;

        match body_res {
            Ok(true) => {
                tx.commit()
                    .await
                    .map_err(|e| Error::database("pinning message", e))?;
                Ok(())
            }
            Ok(false) => {
                let _ = tx.rollback().await;
                Ok(())
            }
            Err(err) => {
                let _ = tx.rollback().await;
                Err(err)
            }
        }
    }

    /// Removes a pin from a channel.
    pub async fn unpin_chat_message(&self, channel_id: i64, message_id: i64) -> Result<(), Error> {
        let client = self.get_client("unpinning message").await?;
        client
            .execute(
                "DELETE FROM pinned_messages WHERE channel_id = $1 AND message_id = $2",
                &[&channel_id, &message_id],
            )
            .await
            .map_err(|e| Error::database("unpinning message", e))?;
        Ok(())
    }

    /// Lists a channel's pins, oldest first, with their joined messages.
    pub async fn chat_pins(&self, channel_id: i64) -> Result<Vec<PinnedMessage>, Error> {
        let client = self.get_client("querying pins").await?;
        let rows = client
            .query(
                "SELECT message_id, pinned_by, pinned_at FROM pinned_messages \
                 WHERE channel_id = $1 ORDER BY pinned_at LIMIT $2",
                &[&channel_id, &MAX_PINS_PER_CHANNEL],
            )
            .await
            .map_err(|e| Error::database("querying pins", e))?;

        let mut out: Vec<PinnedMessage> = rows
            .into_iter()
            .map(|r| PinnedMessage {
                message_id: r.get(0),
                pinned_by: r.get(1),
                pinned_at: r.get(2),
                message: None,
            })
            .collect();
        if out.is_empty() {
            return Ok(out);
        }

        let ids: Vec<i64> = out.iter().map(|p| p.message_id).collect();
        let msg_rows = client
            .query(
                "SELECT id, channel_id, from_unique_id, from_nickname, reply_to_id, version, \
                        COALESCE(client_msg_id, ''), body_enc, key_id, sent_at, edited_at, deleted_at \
                 FROM chat_messages WHERE id = ANY($1)",
                &[&ids],
            )
            .await
            .map_err(|e| Error::database("querying pinned messages", e))?;

        let mut by_id = HashMap::with_capacity(msg_rows.len());
        for row in msg_rows {
            let id: i64 = row.get(0);
            let ch_id: i64 = row.get(1);
            let reply_to_id: Option<i64> = row.get(4);
            let version_raw: i64 = row.get(5);
            let version = u64::try_from(version_raw).map_err(|_| {
                Error::message(format!(
                    "querying chat message {id} returned negative version {version_raw}"
                ))
            })?;
            let key_id_raw: i64 = row.get(8);
            let key_id = i64_to_u32(key_id_raw).map_err(|err| {
                Error::message(format!(
                    "querying chat message {id} returned invalid key id {key_id_raw}: {err}"
                ))
            })?;
            by_id.insert(
                id,
                ChatMessage {
                    id,
                    channel_id: ch_id,
                    from_unique_id: row.get(2),
                    from_nickname: row.get(3),
                    reply_to_id: reply_to_id.unwrap_or(0),
                    version,
                    client_msg_id: row.get(6),
                    body_enc: row.get(7),
                    key_id,
                    sent_at: row.get(9),
                    edited_at: row.get(10),
                    deleted_at: row.get(11),
                },
            );
        }
        for pin in &mut out {
            pin.message = by_id.get(&pin.message_id).cloned();
        }
        Ok(out)
    }

    /// Toggles `(message_id, unique_id, emoji)` and returns `(counts, added)`.
    pub async fn toggle_reaction(
        &self,
        message_id: i64,
        unique_id: &str,
        emoji: &str,
    ) -> Result<(HashMap<String, i64>, bool), Error> {
        let mut client = self.get_client("beginning reaction toggle").await?;
        let tx = client
            .transaction()
            .await
            .map_err(|e| Error::database("beginning reaction toggle", e))?;

        let body_res: Result<(HashMap<String, i64>, bool), Error> = async {
            let lock_key = format!("reactions:{message_id}");
            tx.execute(
                "SELECT pg_advisory_xact_lock(hashtextextended($1, 0))",
                &[&lock_key],
            )
            .await
            .map_err(|e| Error::database("locking reaction", e))?;

            let removed = tx
                .execute(
                    "DELETE FROM chat_reactions WHERE message_id = $1 AND unique_id = $2 AND emoji = $3",
                    &[&message_id, &unique_id, &emoji],
                )
                .await
                .map_err(|e| Error::database("removing reaction", e))?;

            let added = if removed == 0 {
                let row = tx
                    .query_one(
                        "SELECT COUNT(DISTINCT emoji), COUNT(*) FILTER (WHERE unique_id = $2) \
                         FROM chat_reactions WHERE message_id = $1",
                        &[&message_id, &unique_id],
                    )
                    .await
                    .map_err(|e| Error::database("counting reactions", e))?;
                let labels: i64 = row.get(0);
                let mine: i64 = row.get(1);
                if mine >= MAX_REACTIONS_PER_USER {
                    return Err(Error::ReactionLimit);
                }
                if labels >= MAX_REACTION_LABELS_PER_MESSAGE {
                    let exists: bool = tx
                        .query_one(
                            "SELECT EXISTS(SELECT 1 FROM chat_reactions WHERE message_id = $1 AND emoji = $2)",
                            &[&message_id, &emoji],
                        )
                        .await
                        .map_err(|e| Error::database("counting reactions", e))?
                        .get(0);
                    if !exists {
                        return Err(Error::ReactionLimit);
                    }
                }
                tx.execute(
                    "INSERT INTO chat_reactions (message_id, unique_id, emoji) VALUES ($1, $2, $3)",
                    &[&message_id, &unique_id, &emoji],
                )
                .await
                .map_err(|e| Error::database("adding reaction", e))?;
                true
            } else {
                false
            };

            let counts = query_reactions(&*tx, message_id).await?;
            Ok((counts, added))
        }
        .await;

        let result = match body_res {
            Ok(v) => v,
            Err(err) => {
                let _ = tx.rollback().await;
                return Err(err);
            }
        };
        tx.commit()
            .await
            .map_err(|e| Error::database("committing reaction toggle", e))?;
        Ok(result)
    }

    /// Returns reaction counts for several messages at once.
    pub async fn reactions_for(
        &self,
        ids: &[i64],
    ) -> Result<HashMap<i64, HashMap<String, i64>>, Error> {
        let mut out: HashMap<i64, HashMap<String, i64>> = HashMap::with_capacity(ids.len());
        for &id in ids {
            out.insert(id, HashMap::new());
        }
        if ids.is_empty() {
            return Ok(out);
        }
        let client = self.get_client("querying reactions page").await?;
        let rows = client
            .query(
                "SELECT message_id, emoji, COUNT(*) FROM chat_reactions \
                 WHERE message_id = ANY($1) GROUP BY message_id, emoji",
                &[&ids],
            )
            .await
            .map_err(|e| Error::database("querying reactions page", e))?;
        for row in rows {
            let id: i64 = row.get(0);
            let emoji: String = row.get(1);
            let count: i64 = row.get(2);
            if let Some(entry) = out.get_mut(&id) {
                entry.insert(emoji, count);
            }
        }
        Ok(out)
    }

    /// Upserts a server setting (motd, announcement, server_name, ...).
    pub async fn set_server_setting(
        &self,
        key: &str,
        value: &str,
        key_id: u32,
    ) -> Result<(), Error> {
        let key_id_i64 = i64::from(key_id);
        let client = self.get_client("setting server setting").await?;
        client
            .execute(
                "INSERT INTO server_settings (key, value, key_id) VALUES ($1, $2, $3) \
                 ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value, key_id = EXCLUDED.key_id",
                &[&key, &value, &key_id_i64],
            )
            .await
            .map_err(|e| Error::database("setting server setting", e))?;
        Ok(())
    }

    /// Persists a related set of server settings in one transaction (sorted by key).
    pub async fn set_server_settings(
        &self,
        values: &HashMap<String, String>,
        key_id: u32,
    ) -> Result<(), Error> {
        let key_id_i64 = i64::from(key_id);
        let mut client = self.get_client("beginning server settings update").await?;
        let tx = client
            .transaction()
            .await
            .map_err(|e| Error::database("beginning server settings update", e))?;

        let mut keys: Vec<&str> = values.keys().map(String::as_str).collect();
        keys.sort_unstable();

        let body_res: Result<(), Error> = async {
            for key in keys {
                let value = &values[key];
                tx.execute(
                    "INSERT INTO server_settings (key, value, key_id) VALUES ($1, $2, $3) \
                     ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value, key_id = EXCLUDED.key_id",
                    &[&key, &value, &key_id_i64],
                )
                .await
                .map_err(|e| Error::database(format!("setting server setting {key}"), e))?;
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
            .map_err(|e| Error::database("committing server settings update", e))?;
        Ok(())
    }

    /// Reads unsealed (`key_id == 0`) server settings from one database snapshot.
    pub async fn get_plain_server_settings(
        &self,
        keys: &[String],
    ) -> Result<HashMap<String, String>, Error> {
        let client = self.get_client("loading plain server settings").await?;
        let rows = client
            .query(
                "SELECT key, value, key_id FROM server_settings WHERE key = ANY($1)",
                &[&keys],
            )
            .await
            .map_err(|e| Error::database("loading plain server settings", e))?;
        let mut values = HashMap::with_capacity(keys.len());
        for row in rows {
            let key: String = row.get(0);
            let value: String = row.get(1);
            let key_id: i64 = row.get(2);
            if key_id != 0 {
                return Err(Error::message(format!(
                    "server setting {key} is unexpectedly sealed"
                )));
            }
            values.insert(key, value);
        }
        Ok(values)
    }

    /// Returns `(value, key_id)` for a server setting, or `("", 0)` when unset.
    pub async fn get_server_setting(&self, key: &str) -> Result<(String, u32), Error> {
        let client = self.get_client("loading server setting").await?;
        let row = client
            .query_opt(
                "SELECT value, key_id FROM server_settings WHERE key = $1",
                &[&key],
            )
            .await
            .map_err(|e| Error::database("loading server setting", e))?;
        let Some(row) = row else {
            return Ok((String::new(), 0));
        };
        let value: String = row.get(0);
        let key_id_raw: i64 = row.get(1);
        let key_id = i64_to_u32(key_id_raw).map_err(|err| {
            Error::message(format!(
                "loading server setting {key:?} returned invalid key id {key_id_raw}: {err}"
            ))
        })?;
        Ok((value, key_id))
    }

    /// Returns up to `limit` pre-012 plaintext rows that still need sealing,
    /// ordered by `id`.
    pub async fn legacy_plaintext_page(
        &self,
        after_id: i64,
        limit: i64,
    ) -> Result<Vec<LegacyChatRow>, Error> {
        let limit = if limit <= 0 || limit > 5000 {
            500
        } else {
            limit
        };
        let client = self.get_client("querying legacy chat rows").await?;
        let rows = client
            .query(
                "SELECT id, channel_id, body FROM chat_messages \
                 WHERE body_enc = '' AND deleted_at IS NULL AND id > $1 \
                 ORDER BY id LIMIT $2",
                &[&after_id, &limit],
            )
            .await
            .map_err(|e| Error::database("querying legacy chat rows", e))?;
        Ok(rows
            .into_iter()
            .map(|r| LegacyChatRow {
                id: r.get(0),
                channel_id: r.get(1),
                body: r.get(2),
            })
            .collect())
    }

    /// Installs the sealed body and blanks the legacy `body` column.
    pub async fn set_chat_ciphertext(
        &self,
        id: i64,
        body_enc: &str,
        key_id: u32,
    ) -> Result<(), Error> {
        let key_id_i64 = i64::from(key_id);
        let client = self
            .get_client(&format!("sealing legacy chat row {id}"))
            .await?;
        client
            .execute(
                "UPDATE chat_messages SET body_enc = $1, key_id = $2, body = '' WHERE id = $3",
                &[&body_enc, &key_id_i64, &id],
            )
            .await
            .map_err(|e| Error::database(format!("sealing legacy chat row {id}"), e))?;
        Ok(())
    }

    /// Destroys all chat history instead of sealing it (`chat_legacy_history=purge`),
    /// returning the affected row count.
    pub async fn purge_legacy_plaintext(&self) -> Result<i64, Error> {
        let client = self.get_client("purging legacy chat plaintext").await?;
        let n = client
            .execute(
                "UPDATE chat_messages \
                 SET body = '', body_enc = '', key_id = 0, deleted_at = COALESCE(deleted_at, NOW())",
                &[],
            )
            .await
            .map_err(|e| Error::database("purging legacy chat plaintext", e))?;
        Ok(n as i64)
    }

    /// Counts rows with non-empty legacy plaintext `body`.
    pub async fn count_plaintext_bodies(&self) -> Result<i64, Error> {
        let client = self.get_client("counting plaintext chat bodies").await?;
        let row = client
            .query_one("SELECT count(*) FROM chat_messages WHERE body <> ''", &[])
            .await
            .map_err(|e| Error::database("counting plaintext chat bodies", e))?;
        Ok(row.get(0))
    }

    /// Promotes `chat_messages_no_plaintext` and `chat_messages_sealed` from
    /// `NOT VALID` to validated once backfill completes.
    pub async fn validate_chat_no_plaintext(&self) -> Result<(), Error> {
        let client = self.get_client("validating chat constraints").await?;
        let ready: bool = client
            .query_one(
                "SELECT count(*) = 2 AND COALESCE(bool_and(convalidated), false) \
                 FROM pg_catalog.pg_constraint WHERE conrelid = 'public.chat_messages'::regclass \
                 AND conname IN ('chat_messages_no_plaintext', 'chat_messages_sealed')",
                &[],
            )
            .await
            .map_err(|e| Error::database("checking chat constraints", e))?
            .get(0);
        if ready {
            return Ok(());
        }
        for name in ["chat_messages_no_plaintext", "chat_messages_sealed"] {
            client
                .execute(
                    &format!("ALTER TABLE chat_messages VALIDATE CONSTRAINT {name}"),
                    &[],
                )
                .await
                .map_err(|e| Error::database(format!("validating {name}"), e))?;
        }
        Ok(())
    }

    /// Tombstones live messages among `ids` belonging to `channel_id` in one
    /// transaction. `authorize` receives `{message_id -> from_unique_id}` while
    /// the rows are locked; returning `Err` rolls everything back. Returns the
    /// deleted IDs in ascending order.
    pub async fn bulk_delete_chat_messages<F>(
        &self,
        channel_id: i64,
        ids: &[i64],
        authorize: Option<F>,
    ) -> Result<Vec<i64>, Error>
    where
        F: FnOnce(&HashMap<i64, String>) -> Result<(), Error>,
    {
        let mut client = self.get_client("bulk deleting chat messages").await?;
        let tx = client
            .transaction()
            .await
            .map_err(|e| Error::database("bulk deleting chat messages", e))?;

        let body_res: Result<Vec<i64>, Error> = async {
            let rows = tx
                .query(
                    "SELECT id, from_unique_id FROM chat_messages \
                     WHERE channel_id = $1 AND id = ANY($2) AND deleted_at IS NULL \
                     ORDER BY id FOR UPDATE",
                    &[&channel_id, &ids],
                )
                .await
                .map_err(|e| Error::database("locking chat messages", e))?;
            let mut authors = HashMap::with_capacity(rows.len());
            let mut live = Vec::with_capacity(rows.len());
            for row in rows {
                let id: i64 = row.get(0);
                let author: String = row.get(1);
                authors.insert(id, author);
                live.push(id);
            }
            if live.is_empty() {
                return Ok(Vec::new());
            }
            if let Some(auth) = authorize {
                auth(&authors)?;
            }
            tx.execute(
                "UPDATE chat_messages \
                 SET body = '', body_enc = '', key_id = 0, deleted_at = NOW() \
                 WHERE id = ANY($1)",
                &[&live],
            )
            .await
            .map_err(|e| Error::database("bulk deleting chat messages", e))?;
            tx.execute(
                "DELETE FROM pinned_messages WHERE message_id = ANY($1)",
                &[&live],
            )
            .await
            .map_err(|e| Error::database("unpinning deleted chat messages", e))?;
            Ok(live)
        }
        .await;

        let live = match body_res {
            Ok(v) if v.is_empty() => {
                let _ = tx.rollback().await;
                return Ok(Vec::new());
            }
            Ok(v) => v,
            Err(err) => {
                let _ = tx.rollback().await;
                return Err(err);
            }
        };
        tx.commit()
            .await
            .map_err(|e| Error::database("bulk deleting chat messages", e))?;
        Ok(live)
    }
}
