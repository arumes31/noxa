//! Private conversation read cursors and shared read receipts (port of
//! `internal/store/conversation_read.go`).

use noxa_netproto::{Conversation, ConversationError};
use tokio_postgres::Transaction;

use crate::conversation::lock_conversation;
use crate::error::Error;
use crate::store::Store;

/// Populates requester-only read metadata under the transaction's membership lock.
pub(crate) async fn conversation_read_state(
    tx: &Transaction<'_>,
    c: &mut Conversation,
    uid: &str,
    joined_epoch: i64,
) -> Result<(), Error> {
    c.read_message_id = tx
        .query_one(
            "SELECT read_message_id FROM private_conversation_members \
             WHERE conversation_id = $1::text::uuid AND unique_id = $2",
            &[&c.id, &uid],
        )
        .await
        .map_err(|e| Error::database("reading conversation cursor", e))?
        .get(0);

    c.latest_message_id = tx
        .query_one(
            "SELECT COALESCE((\
                SELECT m.id FROM private_conversation_messages m \
                JOIN private_conversation_envelopes e ON e.message_id = m.id AND e.recipient_uid = $2 \
                WHERE m.conversation_id = $1::text::uuid AND m.epoch >= $3 \
                ORDER BY m.id DESC LIMIT 1\
             ), 0)",
            &[&c.id, &uid, &joined_epoch],
        )
        .await
        .map_err(|e| Error::database("reading latest conversation message", e))?
        .get(0);

    c.unread_count = tx
        .query_one(
            "SELECT count(*) FROM private_conversation_messages m \
             JOIN private_conversation_envelopes e ON e.message_id = m.id AND e.recipient_uid = $2 \
             WHERE m.conversation_id = $1::text::uuid AND m.epoch >= $3 \
               AND m.id > $4 AND m.from_uid <> $2",
            &[&c.id, &uid, &joined_epoch, &c.read_message_id],
        )
        .await
        .map_err(|e| Error::database("counting unread conversation messages", e))?
        .get(0);
    Ok(())
}

impl Store {
    /// Advances only the authenticated member's private durable read cursor.
    pub async fn mark_conversation_read(
        &self,
        uid: &str,
        id: &str,
        message_id: i64,
    ) -> Result<(), Error> {
        let _ = self
            .mark_conversation_read_inner(uid, id, message_id, false)
            .await?;
        Ok(())
    }

    /// Advances both the private read cursor and the shared read receipt in one
    /// transaction. Returns `(audience, seen_position, advanced)`.
    pub async fn share_conversation_read(
        &self,
        uid: &str,
        id: &str,
        message_id: i64,
    ) -> Result<(Vec<String>, i64, bool), Error> {
        self.mark_conversation_read_inner(uid, id, message_id, true)
            .await
    }

    async fn mark_conversation_read_inner(
        &self,
        uid: &str,
        id: &str,
        message_id: i64,
        share: bool,
    ) -> Result<(Vec<String>, i64, bool), Error> {
        if message_id <= 0 {
            return Err(ConversationError::Invalid.into());
        }
        let mut client = self.get_client("marking conversation read").await?;
        let tx = client
            .transaction()
            .await
            .map_err(|e| Error::database("marking conversation read", e))?;

        let body_res: Result<(Vec<String>, i64, bool), Error> = async {
            let c = lock_conversation(&tx, id, true).await?;
            let Some(member) = c.member(uid) else {
                return Err(ConversationError::Denied.into());
            };
            if member.pending {
                return Err(ConversationError::Denied.into());
            }
            let prev_seen = member.seen_message_id;
            let joined_epoch = member.joined_epoch;

            let accessible: bool = tx
                .query_one(
                    "SELECT EXISTS(SELECT 1 FROM private_conversation_messages m \
                     JOIN private_conversation_envelopes e ON e.message_id = m.id AND e.recipient_uid = $2 \
                     WHERE m.conversation_id = $1::text::uuid AND m.id = $3 AND m.epoch >= $4)",
                    &[&id, &uid, &message_id, &joined_epoch],
                )
                .await
                .map_err(|e| Error::database("checking conversation message access", e))?
                .get(0);
            if !accessible {
                return Err(ConversationError::Invalid.into());
            }

            if !share {
                tx.execute(
                    "UPDATE private_conversation_members \
                     SET read_message_id = GREATEST(read_message_id, $3) \
                     WHERE conversation_id = $1::text::uuid AND unique_id = $2",
                    &[&id, &uid, &message_id],
                )
                .await
                .map_err(|e| Error::database("updating conversation read cursor", e))?;
                return Ok((Vec::new(), 0, false));
            }

            let seen: i64 = tx
                .query_one(
                    "UPDATE private_conversation_members \
                     SET read_message_id = GREATEST(read_message_id, $3), \
                         seen_message_id = GREATEST(seen_message_id, $3) \
                     WHERE conversation_id = $1::text::uuid AND unique_id = $2 \
                     RETURNING seen_message_id",
                    &[&id, &uid, &message_id],
                )
                .await
                .map_err(|e| Error::database("updating shared conversation read cursor", e))?
                .get(0);

            let mut audience = Vec::with_capacity(c.members.len());
            for other in &c.members {
                if other.unique_id != uid && !other.pending {
                    audience.push(other.unique_id.clone());
                }
            }
            Ok((audience, seen, seen > prev_seen))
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
            .map_err(|e| Error::database("committing conversation read", e))?;
        Ok(out)
    }
}
