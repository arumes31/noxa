//! Forum/thread discussion persistence (port of `internal/store/discussion.go`).

use std::collections::HashSet;

use noxa_netproto::{DiscussionError, DiscussionRequest};
use noxa_safecast::i64_to_u32;

use crate::error::Error;
use crate::store::Store;

/// One chat/discussion history entry (mirrors Go's `netproto.ChatHistoryEntry`
/// fields populated by `Store::discussion`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChatHistoryEntry {
    pub id: i64,
    pub from_unique_id: String,
    pub from_nickname: String,
    pub body_enc: String,
    pub key_id: u32,
    pub sent_at: i64,
    pub deleted: bool,
}

/// Summary of one discussion thread (mirrors Go's `netproto.DiscussionThread`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DiscussionThread {
    pub id: i64,
    pub channel_id: i64,
    pub root_message_id: i64,
    pub title: String,
    pub tags: Vec<String>,
    pub author: String,
    pub archived: bool,
    pub pinned: bool,
    pub resolved: bool,
    pub joined: bool,
    pub subscribed: bool,
    pub unread: bool,
    pub message_count: i64,
    pub updated_at: i64,
}

/// Result returned by [`Store::discussion`] (mirrors Go's
/// `netproto.DiscussionResult`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DiscussionResult {
    pub action: String,
    pub channel_id: i64,
    pub thread_id: i64,
    pub message_id: i64,
    pub forum: bool,
    pub auto_archive_hours: i64,
    pub tags: Vec<String>,
    pub threads: Vec<DiscussionThread>,
    pub messages: Vec<ChatHistoryEntry>,
    pub has_more: bool,
}

impl Store {
    /// Resolves online identities subscribed to `thread_id`.
    pub async fn discussion_followers(
        &self,
        thread_id: i64,
        online: &[String],
    ) -> Result<HashSet<String>, Error> {
        let client = self.get_client("loading discussion followers").await?;
        let rows = client
            .query(
                "SELECT unique_id FROM discussion_members \
                 WHERE thread_id = $1 AND subscribed AND unique_id = ANY($2::text[])",
                &[&thread_id, &online],
            )
            .await
            .map_err(|e| Error::database("loading discussion followers", e))?;
        Ok(rows.into_iter().map(|r| r.get(0)).collect())
    }

    /// Executes a channel-scoped discussion operation (`list`, `configure`,
    /// `create`, `get`, `history`, `state`, `send`, `edit`, `delete`,
    /// `delete_message`, `pin`, `resolve`, `join`, `leave`, `subscribe`,
    /// `archive`, `reopen`).
    pub async fn discussion(
        &self,
        req: &DiscussionRequest,
        uid: &str,
        nickname: &str,
    ) -> Result<DiscussionResult, Error> {
        req.validate()?;
        let mut r = req.clone();
        let mut out = DiscussionResult {
            action: r.action.clone(),
            channel_id: r.channel_id,
            thread_id: r.thread_id,
            ..DiscussionResult::default()
        };

        let read_only = matches!(r.action.as_str(), "list" | "history" | "state");
        let mut client = self.get_client("executing discussion operation").await?;
        let tx = client
            .build_transaction()
            .read_only(read_only)
            .start()
            .await
            .map_err(|e| Error::database("starting discussion transaction", e))?;

        let body_res: Result<DiscussionResult, Error> = async {
            if let Some(row) = tx
                .query_opt(
                    "SELECT forum, tags, auto_archive_hours FROM discussion_channels WHERE channel_id = $1",
                    &[&r.channel_id],
                )
                .await
                .map_err(|e| Error::database("loading discussion channel config", e))?
            {
                out.forum = row.get(0);
                out.tags = row.get(1);
                let hours: i32 = row.get(2);
                out.auto_archive_hours = i64::from(hours);
            }

            if r.action == "configure" {
                let hours_i32 = r.auto_archive_hours as i32;
                tx.execute(
                    "INSERT INTO discussion_channels(channel_id, forum, tags, auto_archive_hours) \
                     VALUES($1, $2, $3, $4) \
                     ON CONFLICT(channel_id) DO UPDATE \
                     SET forum = excluded.forum, tags = excluded.tags, \
                         auto_archive_hours = excluded.auto_archive_hours",
                    &[&r.channel_id, &r.forum, &r.tags, &hours_i32],
                )
                .await
                .map_err(|e| Error::database("configuring discussion channel", e))?;
                out.forum = r.forum;
                out.tags = r.tags.clone();
                out.auto_archive_hours = r.auto_archive_hours;
            }

            let auto_archive_i32 = out.auto_archive_hours as i32;
            if !read_only && auto_archive_i32 > 0 {
                tx.execute(
                    "UPDATE discussion_threads SET archived = TRUE \
                     WHERE channel_id = $1 AND deleted_at IS NULL AND NOT archived \
                       AND last_activity_at <= NOW() - ($2::integer * INTERVAL '1 hour')",
                    &[&r.channel_id, &auto_archive_i32],
                )
                .await
                .map_err(|e| Error::database("auto-archiving discussion threads", e))?;
            }

            if r.action == "create" {
                for tag in &r.tags {
                    if !out.tags.contains(tag) {
                        return Err(DiscussionError::Invalid.into());
                    }
                }
                if r.root_message_id > 0 {
                    let exists: bool = tx
                        .query_one(
                            "SELECT EXISTS(SELECT 1 FROM chat_messages \
                             WHERE id = $1 AND channel_id = $2 AND deleted_at IS NULL)",
                            &[&r.root_message_id, &r.channel_id],
                        )
                        .await
                        .map_err(|e| Error::database("checking discussion root message", e))?
                        .get(0);
                    if !exists {
                        return Err(Error::NotFound);
                    }
                }
                out.thread_id = tx
                    .query_one(
                        "INSERT INTO discussion_threads(channel_id, root_message_id, title, tags, author, request_id) \
                         VALUES($1, NULLIF($2::bigint, 0), $3, $4, $5, $6) \
                         ON CONFLICT(channel_id, author, request_id) DO UPDATE SET request_id = excluded.request_id \
                         RETURNING id",
                        &[
                            &r.channel_id,
                            &r.root_message_id,
                            &r.title,
                            &r.tags,
                            &uid,
                            &r.request_id,
                        ],
                    )
                    .await
                    .map_err(|e| Error::database("creating discussion thread", e))?
                    .get(0);
                r.thread_id = out.thread_id;
                tx.execute(
                    "INSERT INTO discussion_members(thread_id, unique_id) VALUES($1, $2) ON CONFLICT DO NOTHING",
                    &[&r.thread_id, &uid],
                )
                .await
                .map_err(|e| Error::database("joining created discussion thread", e))?;
            }

            if r.thread_id > 0 {
                let lock_clause = if read_only { "" } else { " FOR UPDATE" };
                let archived_q = format!(
                    "SELECT archived OR ($3 > 0 AND last_activity_at <= NOW() - ($3::integer * INTERVAL '1 hour')) \
                     FROM discussion_threads WHERE id = $1 AND channel_id = $2 AND deleted_at IS NULL{lock_clause}"
                );
                let row = tx
                    .query_opt(&archived_q, &[&r.thread_id, &r.channel_id, &auto_archive_i32])
                    .await
                    .map_err(|e| Error::database("locking discussion thread", e))?;
                let Some(row) = row else {
                    return Err(Error::NotFound);
                };
                let archived: bool = row.get(0);

                match r.action.as_str() {
                    "delete" => {
                        tx.execute(
                            "UPDATE discussion_threads \
                             SET deleted_at = NOW(), title = '', tags = '{}', root_message_id = NULL, \
                                 pinned = FALSE, resolved = FALSE, archived = TRUE \
                             WHERE id = $1",
                            &[&r.thread_id],
                        )
                        .await
                        .map_err(|e| Error::database("deleting discussion thread", e))?;
                        tx.execute(
                            "UPDATE discussion_messages SET body_enc = '', deleted_at = COALESCE(deleted_at, NOW()) \
                             WHERE thread_id = $1",
                            &[&r.thread_id],
                        )
                        .await
                        .map_err(|e| Error::database("deleting discussion messages", e))?;
                        tx.execute(
                            "DELETE FROM discussion_members WHERE thread_id = $1",
                            &[&r.thread_id],
                        )
                        .await
                        .map_err(|e| Error::database("deleting discussion members", e))?;
                        return Ok(out);
                    }
                    "delete_message" => {
                        let count = tx
                            .execute(
                                "UPDATE discussion_messages SET body_enc = '', deleted_at = COALESCE(deleted_at, NOW()) \
                                 WHERE id = $1 AND thread_id = $2",
                                &[&r.message_id, &r.thread_id],
                            )
                            .await
                            .map_err(|e| Error::database("deleting discussion message", e))?;
                        if count == 0 {
                            return Err(Error::NotFound);
                        }
                    }
                    "edit" => {
                        for tag in &r.tags {
                            if !out.tags.contains(tag) {
                                return Err(DiscussionError::Invalid.into());
                            }
                        }
                        tx.execute(
                            "UPDATE discussion_threads SET title = $2, tags = $3, updated_at = NOW() WHERE id = $1",
                            &[&r.thread_id, &r.title, &r.tags],
                        )
                        .await
                        .map_err(|e| Error::database("editing discussion thread", e))?;
                    }
                    "pin" => {
                        tx.execute(
                            "UPDATE discussion_threads SET pinned = $2 WHERE id = $1",
                            &[&r.thread_id, &r.pinned],
                        )
                        .await
                        .map_err(|e| Error::database("pinning discussion thread", e))?;
                    }
                    "resolve" => {
                        tx.execute(
                            "UPDATE discussion_threads SET resolved = $2 WHERE id = $1",
                            &[&r.thread_id, &r.resolved],
                        )
                        .await
                        .map_err(|e| Error::database("resolving discussion thread", e))?;
                    }
                    "join" => {
                        tx.execute(
                            "INSERT INTO discussion_members(thread_id, unique_id) VALUES($1, $2) ON CONFLICT DO NOTHING",
                            &[&r.thread_id, &uid],
                        )
                        .await
                        .map_err(|e| Error::database("joining discussion thread", e))?;
                    }
                    "leave" => {
                        tx.execute(
                            "DELETE FROM discussion_members WHERE thread_id = $1 AND unique_id = $2",
                            &[&r.thread_id, &uid],
                        )
                        .await
                        .map_err(|e| Error::database("leaving discussion thread", e))?;
                    }
                    "subscribe" => {
                        let n = tx
                            .execute(
                                "UPDATE discussion_members SET subscribed = $3 WHERE thread_id = $1 AND unique_id = $2",
                                &[&r.thread_id, &uid, &r.subscribed],
                            )
                            .await
                            .map_err(|e| Error::database("updating discussion subscription", e))?;
                        if n == 0 {
                            return Err(DiscussionError::Membership.into());
                        }
                    }
                    "archive" | "reopen" => {
                        let is_archive = r.action == "archive";
                        tx.execute(
                            "UPDATE discussion_threads \
                             SET archived = $2, updated_at = NOW(), \
                                 last_activity_at = CASE WHEN $2 THEN last_activity_at ELSE NOW() END \
                             WHERE id = $1",
                            &[&r.thread_id, &is_archive],
                        )
                        .await
                        .map_err(|e| Error::database("archiving discussion thread", e))?;
                    }
                    "send" | "create" => {
                        if archived {
                            return Err(DiscussionError::Archived.into());
                        }
                        let joined: bool = tx
                            .query_one(
                                "SELECT EXISTS(SELECT 1 FROM discussion_members WHERE thread_id = $1 AND unique_id = $2)",
                                &[&r.thread_id, &uid],
                            )
                            .await
                            .map_err(|e| Error::database("checking discussion membership", e))?
                            .get(0);
                        if !joined {
                            return Err(DiscussionError::Membership.into());
                        }
                        if r.body_enc.is_empty() || r.key_id == 0 {
                            return Err(DiscussionError::Invalid.into());
                        }
                        let key_id_i64 = i64::from(r.key_id);
                        tx.execute(
                            "INSERT INTO discussion_messages(thread_id, from_unique_id, from_nickname, body_enc, key_id, request_id) \
                             VALUES($1, $2, $3, $4, $5, $6) \
                             ON CONFLICT(thread_id, from_unique_id, request_id) DO NOTHING",
                            &[
                                &r.thread_id,
                                &uid,
                                &nickname,
                                &r.body_enc,
                                &key_id_i64,
                                &r.request_id,
                            ],
                        )
                        .await
                        .map_err(|e| Error::database("inserting discussion message", e))?;

                        out.message_id = tx
                            .query_one(
                                "SELECT id FROM discussion_messages \
                                 WHERE thread_id = $1 AND from_unique_id = $2 AND request_id = $3",
                                &[&r.thread_id, &uid, &r.request_id],
                            )
                            .await
                            .map_err(|e| Error::database("loading discussion message id", e))?
                            .get(0);

                        tx.execute(
                            "UPDATE discussion_threads SET updated_at = NOW(), last_activity_at = NOW() WHERE id = $1",
                            &[&r.thread_id],
                        )
                        .await
                        .map_err(|e| Error::database("updating discussion activity", e))?;
                    }
                    _ => {}
                }

                if r.action != "state" {
                    let rows = tx
                        .query(
                            "SELECT id, from_unique_id, from_nickname, body_enc, key_id, \
                                    extract(epoch FROM sent_at)::bigint, deleted_at IS NOT NULL \
                             FROM discussion_messages \
                             WHERE thread_id = $1 AND ($2::bigint = 0 OR id < $2) \
                             ORDER BY id DESC LIMIT 51",
                            &[&r.thread_id, &r.before_id],
                        )
                        .await
                        .map_err(|e| Error::database("loading discussion messages", e))?;
                    for row in rows {
                        let id: i64 = row.get(0);
                        let key_id_raw: i64 = row.get(4);
                        let key_id = i64_to_u32(key_id_raw).map_err(|err| {
                            Error::message(format!(
                                "discussion message {id} has invalid key id {key_id_raw}: {err}"
                            ))
                        })?;
                        out.messages.push(ChatHistoryEntry {
                            id,
                            from_unique_id: row.get(1),
                            from_nickname: row.get(2),
                            body_enc: row.get(3),
                            key_id,
                            sent_at: row.get(5),
                            deleted: row.get(6),
                        });
                    }
                    if out.messages.len() > 50 {
                        out.has_more = true;
                        out.messages.truncate(50);
                    }
                    if let Some(first) = out.messages.first()
                        && r.before_id == 0
                        && r.action != "history"
                    {
                        tx.execute(
                            "UPDATE discussion_members SET last_read_id = GREATEST(last_read_id, $3) \
                             WHERE thread_id = $1 AND unique_id = $2",
                            &[&r.thread_id, &uid, &first.id],
                        )
                        .await
                        .map_err(|e| Error::database("updating discussion read cursor", e))?;
                    }
                }
            }

            if r.action == "configure" {
                r.tags.clear();
            }
            let page_before = if r.thread_id > 0 { 0 } else { r.before_id };
            let subscribed_only = r.action == "list" && r.subscribed;
            let rows = tx
                .query(
                    "SELECT t.id, t.channel_id, COALESCE(t.root_message_id, 0), t.title, t.tags, t.author, \
                            (t.archived OR ($9 > 0 AND t.last_activity_at <= NOW() - ($9::integer * INTERVAL '1 hour'))), \
                            m.unique_id IS NOT NULL, COALESCE(m.subscribed, FALSE), \
                            COALESCE(m.subscribed, FALSE) AND COALESCE(m.last_read_id, 0) < COALESCE(stats.latest_id, 0), \
                            COALESCE(stats.msg_count, 0), extract(epoch FROM t.updated_at)::bigint, t.pinned, t.resolved \
                     FROM discussion_threads t \
                     LEFT JOIN discussion_members m ON m.thread_id = t.id AND m.unique_id = $2 \
                     LEFT JOIN LATERAL (\
                         SELECT max(id) AS latest_id, count(*) AS msg_count \
                         FROM discussion_messages WHERE thread_id = t.id AND deleted_at IS NULL\
                     ) stats ON TRUE \
                     WHERE t.channel_id = $1 AND t.deleted_at IS NULL \
                       AND ($3::bigint = 0 OR t.id = $3) \
                       AND ($3::bigint > 0 OR (\
                           (t.archived OR ($9 > 0 AND t.last_activity_at <= NOW() - ($9::integer * INTERVAL '1 hour'))) = $4 \
                           AND ($5::bigint = 0 OR t.pinned < $7 OR (t.pinned = $7 AND t.id < $5))\
                       )) \
                       AND ($3::bigint > 0 OR t.tags @> $6::text[]) \
                       AND (NOT $8 OR COALESCE(m.subscribed, FALSE)) \
                     ORDER BY t.pinned DESC, t.id DESC LIMIT 51",
                    &[
                        &r.channel_id,
                        &uid,
                        &r.thread_id,
                        &r.archived,
                        &page_before,
                        &r.tags,
                        &r.before_pinned,
                        &subscribed_only,
                        &auto_archive_i32,
                    ],
                )
                .await
                .map_err(|e| Error::database("listing discussion threads", e))?;

            for row in rows {
                out.threads.push(DiscussionThread {
                    id: row.get(0),
                    channel_id: row.get(1),
                    root_message_id: row.get(2),
                    title: row.get(3),
                    tags: row.get(4),
                    author: row.get(5),
                    archived: row.get(6),
                    joined: row.get(7),
                    subscribed: row.get(8),
                    unread: row.get(9),
                    message_count: row.get(10),
                    updated_at: row.get(11),
                    pinned: row.get(12),
                    resolved: row.get(13),
                });
            }
            if out.threads.len() > 50 {
                out.has_more = true;
                out.threads.truncate(50);
            }
            Ok(out)
        }
        .await;

        let out = match body_res {
            Ok(v) => v,
            Err(err) => {
                let _ = tx.rollback().await;
                return Err(err);
            }
        };
        tx.commit()
            .await
            .map_err(|e| Error::database("committing discussion transaction", e))?;
        Ok(out)
    }
}
