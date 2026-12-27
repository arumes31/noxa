//! Private E2EE group conversation persistence (port of
//! `internal/store/conversation.go`).

use std::collections::HashMap;
use std::future::Future;

use noxa_netproto::{
    Conversation, ConversationError, ConversationMember, ConversationMessage, ConversationRequest,
    change_conversation, valid_conversation_name,
};
use tokio_postgres::Transaction;

use crate::conversation_history_devices::attach_conversation_sender_chains;
use crate::conversation_read::conversation_read_state;
use crate::error::Error;
use crate::store::Store;

/// Maximum joined conversations per user.
pub const MAX_JOINED_CONVERSATIONS: i64 = 64;

/// Maximum total pending conversation invitations per user.
pub const MAX_PENDING_INVITES: i64 = 64;

/// Maximum pending invitations from one owner to one target user.
pub const MAX_PENDING_INVITES_PER_OWNER: i64 = 8;

/// Response payload delivered by [`Store::with_conversations`] (mirrors Go's
/// `netproto.ConversationResult`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConversationResult {
    pub action: String,
    pub conversations: Vec<Conversation>,
    pub messages: Vec<ConversationMessage>,
}

/// Locks a conversation parent row (`FOR UPDATE` when `write`, else `FOR SHARE`)
/// and reads its membership in canonical `unique_id` order.
pub(crate) async fn lock_conversation(
    tx: &Transaction<'_>,
    id: &str,
    write: bool,
) -> Result<Conversation, Error> {
    let lock = if write { " FOR UPDATE" } else { " FOR SHARE" };
    let query = format!(
        "SELECT id::text, name, owner_uid, revision, epoch \
         FROM private_conversations WHERE id = $1::text::uuid{lock}"
    );
    let row = tx
        .query_opt(&query, &[&id])
        .await
        .map_err(|e| Error::database("locking conversation", e))?;
    let Some(row) = row else {
        return Err(Error::NotFound);
    };
    let mut c = Conversation {
        id: row.get(0),
        name: row.get(1),
        owner: row.get(2),
        revision: row.get(3),
        epoch: row.get(4),
        members: Vec::new(),
        ..Conversation::default()
    };
    let rows = tx
        .query(
            "SELECT unique_id, pending, joined_epoch, seen_message_id \
             FROM private_conversation_members WHERE conversation_id = $1::text::uuid \
             ORDER BY unique_id",
            &[&id],
        )
        .await
        .map_err(|e| Error::database("loading conversation members", e))?;
    for row in rows {
        c.members.push(ConversationMember {
            unique_id: row.get(0),
            pending: row.get(1),
            joined_epoch: row.get(2),
            seen_message_id: row.get(3),
        });
    }
    Ok(c)
}

async fn lock_conversation_user(tx: &Transaction<'_>, uid: &str) -> Result<(), Error> {
    let row = tx
        .query_opt(
            "SELECT id FROM users WHERE unique_id = $1 FOR NO KEY UPDATE",
            &[&uid],
        )
        .await
        .map_err(|e| Error::database("locking conversation user", e))?;
    if row.is_none() {
        return Err(ConversationError::Denied.into());
    }
    Ok(())
}

async fn conversation_quota(tx: &Transaction<'_>, uid: &str) -> Result<(), Error> {
    lock_conversation_user(tx, uid).await?;
    let count: i64 = tx
        .query_one(
            "SELECT count(*) FROM private_conversation_members \
             WHERE unique_id = $1 AND NOT pending",
            &[&uid],
        )
        .await
        .map_err(|e| Error::database("counting joined conversations", e))?
        .get(0);
    if count >= MAX_JOINED_CONVERSATIONS {
        return Err(ConversationError::Invalid.into());
    }
    Ok(())
}

async fn transferred_invite_quota(
    tx: &Transaction<'_>,
    target: &str,
    new_owner: &str,
    id: &str,
) -> Result<(), Error> {
    lock_conversation_user(tx, target).await?;
    let from_owner: i64 = tx
        .query_one(
            "SELECT count(*) \
             FROM private_conversation_members m JOIN private_conversations c ON c.id = m.conversation_id \
             WHERE m.unique_id = $1 AND m.pending AND c.owner_uid = $2 AND c.id::text <> $3",
            &[&target, &new_owner, &id],
        )
        .await
        .map_err(|e| Error::database("counting transferred invites", e))?
        .get(0);
    if from_owner >= MAX_PENDING_INVITES_PER_OWNER {
        return Err(ConversationError::Invalid.into());
    }
    Ok(())
}

async fn invite_quota(tx: &Transaction<'_>, target: &str, owner: &str) -> Result<(), Error> {
    lock_conversation_user(tx, target).await?;
    let row = tx
        .query_one(
            "SELECT count(*), count(*) FILTER (WHERE c.owner_uid = $2) \
             FROM private_conversation_members m JOIN private_conversations c ON c.id = m.conversation_id \
             WHERE m.unique_id = $1 AND m.pending",
            &[&target, &owner],
        )
        .await
        .map_err(|e| Error::database("counting pending invites", e))?;
    let total: i64 = row.get(0);
    let from_owner: i64 = row.get(1);
    if total >= MAX_PENDING_INVITES || from_owner >= MAX_PENDING_INVITES_PER_OWNER {
        return Err(ConversationError::Invalid.into());
    }
    Ok(())
}

impl Store {
    /// Creates a new private conversation owned by `uid`.
    pub async fn create_conversation(&self, uid: &str, name: &str) -> Result<Conversation, Error> {
        if uid.is_empty() || !valid_conversation_name(name) {
            return Err(ConversationError::Invalid.into());
        }
        let mut client = self.get_client("creating conversation").await?;
        let tx = client
            .transaction()
            .await
            .map_err(|e| Error::database("creating conversation", e))?;

        let body_res: Result<Conversation, Error> = async {
            conversation_quota(&tx, uid).await?;
            let trimmed = name.trim().to_owned();
            let id: String = tx
                .query_one(
                    "INSERT INTO private_conversations(name, owner_uid) VALUES($1, $2) RETURNING id::text",
                    &[&trimmed, &uid],
                )
                .await
                .map_err(|e| Error::database("inserting conversation", e))?
                .get(0);
            tx.execute(
                "INSERT INTO private_conversation_members(conversation_id, unique_id, pending, joined_epoch) \
                 VALUES($1::text::uuid, $2, FALSE, 1)",
                &[&id, &uid],
            )
            .await
            .map_err(|e| Error::database("inserting conversation creator", e))?;
            Ok(Conversation {
                id,
                name: trimmed,
                owner: uid.to_owned(),
                revision: 1,
                epoch: 1,
                members: vec![ConversationMember {
                    unique_id: uid.to_owned(),
                    pending: false,
                    joined_epoch: 1,
                    seen_message_id: 0,
                }],
                ..Conversation::default()
            })
        }
        .await;

        let conv = match body_res {
            Ok(c) => c,
            Err(err) => {
                let _ = tx.rollback().await;
                return Err(err);
            }
        };
        tx.commit()
            .await
            .map_err(|e| Error::database("committing conversation creation", e))?;
        Ok(conv)
    }

    /// Applies one membership or metadata change. Returns `(recipients, deleted)`.
    pub async fn change_conversation(
        &self,
        uid: &str,
        request: &ConversationRequest,
    ) -> Result<(Vec<String>, bool), Error> {
        let mut client = self.get_client("changing conversation").await?;
        let tx = client
            .transaction()
            .await
            .map_err(|e| Error::database("changing conversation", e))?;

        let body_res: Result<(Vec<String>, bool), Error> = async {
            let current = lock_conversation(&tx, &request.id, true).await?;
            let next = change_conversation(&current, uid, request)?;

            if request.action == "delete_message" {
                let row = tx
                    .query_opt(
                        "SELECT id FROM private_conversation_messages \
                         WHERE conversation_id = $1::text::uuid AND id = $2",
                        &[&current.id, &request.message_id],
                    )
                    .await
                    .map_err(|e| Error::database("checking conversation message", e))?;
                let Some(row) = row else {
                    return Err(ConversationError::Invalid.into());
                };
                let message_id: i64 = row.get(0);
                tx.execute(
                    "DELETE FROM private_conversation_envelopes WHERE message_id = $1",
                    &[&message_id],
                )
                .await
                .map_err(|e| Error::database("deleting conversation envelopes", e))?;
                tx.execute(
                    "DELETE FROM private_conversation_device_envelopes WHERE message_id = $1",
                    &[&message_id],
                )
                .await
                .map_err(|e| Error::database("deleting conversation device envelopes", e))?;
            }

            match request.action.as_str() {
                "invite" => {
                    invite_quota(&tx, &request.target, &current.owner).await?;
                }
                "accept" => {
                    conversation_quota(&tx, uid).await?;
                }
                "transfer" => {
                    for member in &current.members {
                        if member.pending {
                            transferred_invite_quota(
                                &tx,
                                &member.unique_id,
                                &request.target,
                                &current.id,
                            )
                            .await?;
                        }
                    }
                }
                _ => {}
            }

            let mut recipients = Vec::with_capacity(current.members.len() + 1);
            for member in &current.members {
                recipients.push(member.unique_id.clone());
            }
            if request.action == "invite" {
                recipients.push(request.target.clone());
            }

            let deleted = next.members.is_empty();
            if deleted {
                tx.execute(
                    "DELETE FROM private_conversations WHERE id = $1::text::uuid",
                    &[&current.id],
                )
                .await
                .map_err(|e| Error::database("deleting conversation", e))?;
            } else {
                tx.execute(
                    "UPDATE private_conversations SET name = $2, owner_uid = $3, revision = $4, epoch = $5 \
                     WHERE id = $1::text::uuid",
                    &[&next.id, &next.name, &next.owner, &next.revision, &next.epoch],
                )
                .await
                .map_err(|e| Error::database("updating conversation", e))?;

                for member in &current.members {
                    if next.member(&member.unique_id).is_some() {
                        continue;
                    }
                    tx.execute(
                        "DELETE FROM private_conversation_members \
                         WHERE conversation_id = $1::text::uuid AND unique_id = $2",
                        &[&next.id, &member.unique_id],
                    )
                    .await
                    .map_err(|e| Error::database("removing conversation member", e))?;
                }
                for member in &next.members {
                    tx.execute(
                        "INSERT INTO private_conversation_members(conversation_id, unique_id, pending, joined_epoch) \
                         VALUES($1::text::uuid, $2, $3, $4) \
                         ON CONFLICT(conversation_id, unique_id) DO UPDATE \
                         SET pending = EXCLUDED.pending, joined_epoch = EXCLUDED.joined_epoch",
                        &[&next.id, &member.unique_id, &member.pending, &member.joined_epoch],
                    )
                    .await
                    .map_err(|e| Error::database("upserting conversation member", e))?;
                }
            }
            Ok((recipients, deleted))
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
            .map_err(|e| Error::database("committing conversation change", e))?;
        Ok(out)
    }

    /// Holds `FOR SHARE` membership locks until `deliver` finishes, preventing
    /// a concurrent leave/remove from racing ahead of a stale history page.
    pub async fn with_conversations<F, Fut>(
        &self,
        uid: &str,
        request: &ConversationRequest,
        deliver: F,
    ) -> Result<(), Error>
    where
        F: FnOnce(ConversationResult) -> Fut,
        Fut: Future<Output = Result<(), Error>>,
    {
        let mut client = self.get_client("reading conversations").await?;
        let tx = client
            .transaction()
            .await
            .map_err(|e| Error::database("reading conversations", e))?;

        let body_res: Result<(), Error> = async {
            let mut ids: Vec<String> = if request.action == "list" {
                let limit = MAX_JOINED_CONVERSATIONS + MAX_PENDING_INVITES;
                let rows = tx
                    .query(
                        "SELECT conversation_id::text FROM private_conversation_members \
                         WHERE unique_id = $1 ORDER BY conversation_id LIMIT $2",
                        &[&uid, &limit],
                    )
                    .await
                    .map_err(|e| Error::database("listing conversation ids", e))?;
                rows.into_iter().map(|r| r.get(0)).collect()
            } else {
                vec![request.id.clone()]
            };

            let mut result = ConversationResult {
                action: request.action.clone(),
                conversations: Vec::new(),
                messages: Vec::new(),
            };

            if request.action == "list" && !ids.is_empty() {
                let rows = tx
                    .query(
                        "SELECT id::text, name, owner_uid, revision, epoch \
                         FROM private_conversations \
                         WHERE id = ANY($1::text[]::uuid[]) ORDER BY id FOR SHARE",
                        &[&ids],
                    )
                    .await
                    .map_err(|e| Error::database("locking conversations", e))?;
                let mut ordered = Vec::with_capacity(rows.len());
                let mut locked_ids = Vec::with_capacity(rows.len());
                for row in rows {
                    let c = Conversation {
                        id: row.get(0),
                        name: row.get(1),
                        owner: row.get(2),
                        revision: row.get(3),
                        epoch: row.get(4),
                        members: Vec::new(),
                        ..Conversation::default()
                    };
                    locked_ids.push(c.id.clone());
                    ordered.push(c);
                }

                let mut index_by_id: HashMap<String, usize> = HashMap::with_capacity(ordered.len());
                for (i, c) in ordered.iter().enumerate() {
                    index_by_id.insert(c.id.clone(), i);
                }

                if !locked_ids.is_empty() {
                    let m_rows = tx
                        .query(
                            "SELECT conversation_id::text, unique_id, pending, joined_epoch, seen_message_id, read_message_id \
                             FROM private_conversation_members \
                             WHERE conversation_id = ANY($1::text[]::uuid[]) \
                             ORDER BY conversation_id, unique_id",
                            &[&locked_ids],
                        )
                        .await
                        .map_err(|e| Error::database("loading conversation members", e))?;
                    for row in m_rows {
                        let cid: String = row.get(0);
                        let member = ConversationMember {
                            unique_id: row.get(1),
                            pending: row.get(2),
                            joined_epoch: row.get(3),
                            seen_message_id: row.get(4),
                        };
                        let read_id: i64 = row.get(5);
                        if let Some(&idx) = index_by_id.get(&cid) {
                            if member.unique_id == uid {
                                ordered[idx].read_message_id = read_id;
                            }
                            ordered[idx].members.push(member);
                        }
                    }

                    let s_rows = tx
                        .query(
                            "SELECT m.conversation_id::text, COALESCE(max(m.id), 0), \
                                    count(*) FILTER (WHERE m.id > pm.read_message_id AND m.from_uid <> $2) \
                             FROM private_conversation_members pm \
                             JOIN private_conversation_messages m \
                               ON m.conversation_id = pm.conversation_id AND m.epoch >= pm.joined_epoch \
                             JOIN private_conversation_envelopes e \
                               ON e.message_id = m.id AND e.recipient_uid = $2 \
                             WHERE pm.conversation_id = ANY($1::text[]::uuid[]) AND pm.unique_id = $2 AND NOT pm.pending \
                             GROUP BY m.conversation_id",
                            &[&locked_ids, &uid],
                        )
                        .await
                        .map_err(|e| Error::database("loading conversation unread counts", e))?;
                    for row in s_rows {
                        let cid: String = row.get(0);
                        let latest_id: i64 = row.get(1);
                        let unread: i64 = row.get(2);
                        if let Some(&idx) = index_by_id.get(&cid) {
                            ordered[idx].latest_message_id = latest_id;
                            ordered[idx].unread_count = unread;
                        }
                    }

                    for mut c in ordered {
                        let Some(member) = c.member(uid) else {
                            continue;
                        };
                        if member.pending {
                            for m in &mut c.members {
                                m.seen_message_id = 0;
                            }
                            c.read_message_id = 0;
                        }
                        result.conversations.push(c);
                    }
                }
                ids.clear();
            }

            for id in ids {
                let mut c = match lock_conversation(&tx, &id, false).await {
                    Ok(c) => c,
                    Err(Error::NotFound) if request.action == "list" => continue,
                    Err(err) => return Err(err),
                };
                let (pending, joined_epoch) = match c.member(uid) {
                    Some(m) => (m.pending, m.joined_epoch),
                    None => {
                        if request.action == "list" {
                            continue;
                        }
                        return Err(ConversationError::Denied.into());
                    }
                };
                if !pending {
                    conversation_read_state(&tx, &mut c, uid, joined_epoch).await?;
                } else {
                    for m in &mut c.members {
                        m.seen_message_id = 0;
                    }
                }
                result.conversations.push(c);

                if request.action != "history" {
                    continue;
                }
                if pending {
                    return Err(ConversationError::Denied.into());
                }

                let rows = tx
                    .query(
                        "SELECT m.id, m.epoch, m.from_uid, m.client_reference, \
                                COALESCE(d.ciphertext, e.ciphertext), d.ciphertext IS NOT NULL, \
                                m.sender_device_id, COALESCE(sd.x25519_public, ''), \
                                extract(epoch FROM m.created_at)::bigint \
                         FROM private_conversation_messages m \
                         JOIN private_conversation_envelopes e ON e.message_id = m.id AND e.recipient_uid = $2 \
                         LEFT JOIN private_conversation_device_envelopes d \
                           ON d.message_id = m.id AND d.recipient_uid = $2 AND d.device_id = $5 AND $5 <> '' \
                         LEFT JOIN user_devices sd \
                           ON sd.device_id = m.sender_device_id AND m.sender_device_id <> '' AND sd.principal = m.from_uid \
                         WHERE m.conversation_id = $1::text::uuid AND m.epoch >= $3 \
                           AND ($4::bigint = 0 OR m.id < $4) \
                         ORDER BY m.id DESC LIMIT 25",
                        &[&id, &uid, &joined_epoch, &request.before_id, &request.device_id],
                    )
                    .await
                    .map_err(|e| Error::database("loading conversation history", e))?;
                for row in rows {
                    result.messages.push(ConversationMessage {
                        id: row.get(0),
                        conversation_id: id.clone(),
                        epoch: row.get(1),
                        from_unique_id: row.get(2),
                        reference: row.get(3),
                        body: row.get(4),
                        device_envelope: row.get(5),
                        sender_device_id: row.get(6),
                        sender_device_key: row.get(7),
                        created_at: row.get(8),
                        enc_verified: false,
                        sender_device_chain: Vec::new(),
                    });
                }
            }

            attach_conversation_sender_chains(&tx, &mut result).await?;
            deliver(result).await?;
            Ok(())
        }
        .await;

        if let Err(err) = body_res {
            let _ = tx.rollback().await;
            return Err(err);
        }
        tx.commit()
            .await
            .map_err(|e| Error::database("committing conversation read", e))?;
        Ok(())
    }

    /// Stores an encrypted private conversation message and its per-member and
    /// per-device envelopes. Returns `(message_id, recipients)`.
    pub async fn send_conversation(
        &self,
        uid: &str,
        request: &ConversationRequest,
    ) -> Result<(i64, Vec<String>), Error> {
        let Some(message) = request.message.as_ref() else {
            return Err(ConversationError::Invalid.into());
        };
        let mut client = self.get_client("sending conversation message").await?;
        let tx = client
            .transaction()
            .await
            .map_err(|e| Error::database("sending conversation message", e))?;

        let body_res: Result<(i64, Vec<String>), Error> = async {
            let c = lock_conversation(&tx, &request.id, true).await?;
            let Some(member) = c.member(uid) else {
                return Err(ConversationError::Denied.into());
            };
            if member.pending {
                return Err(ConversationError::Denied.into());
            }
            if request.revision != c.revision {
                return Err(ConversationError::Conflict.into());
            }
            message.validate(&c, uid)?;

            let inserted_row = tx
                .query_opt(
                    "INSERT INTO private_conversation_messages\
                     (conversation_id, epoch, from_uid, client_reference, sender_device_id) \
                     VALUES($1::text::uuid, $2, $3, $4, $5) \
                     ON CONFLICT(conversation_id, from_uid, client_reference) DO NOTHING \
                     RETURNING id",
                    &[&c.id, &c.epoch, &uid, &message.reference, &request.device_id],
                )
                .await
                .map_err(|e| Error::database("inserting conversation message", e))?;

            let (id, inserted) = match inserted_row {
                Some(row) => (row.get::<_, i64>(0), true),
                None => {
                    let row = tx
                        .query_one(
                            "SELECT id FROM private_conversation_messages \
                             WHERE conversation_id = $1::text::uuid AND from_uid = $2 AND client_reference = $3",
                            &[&c.id, &uid, &message.reference],
                        )
                        .await
                        .map_err(|e| Error::database("loading idempotent conversation message", e))?;
                    (row.get::<_, i64>(0), false)
                }
            };

            let mut recipients = Vec::with_capacity(message.envelopes.len());
            for member in &c.members {
                if member.pending {
                    continue;
                }
                recipients.push(member.unique_id.clone());
                if inserted {
                    let body = message
                        .envelopes
                        .get(&member.unique_id)
                        .ok_or_else(|| Error::from(ConversationError::Invalid))?;
                    tx.execute(
                        "INSERT INTO private_conversation_envelopes(message_id, recipient_uid, ciphertext) \
                         VALUES($1, $2, $3)",
                        &[&id, &member.unique_id, body],
                    )
                    .await
                    .map_err(|e| Error::database("inserting conversation envelope", e))?;
                }
            }
            if inserted {
                for (key, body) in &message.device_envelopes {
                    if let Some((recipient, device)) = key.split_once('/') {
                        tx.execute(
                            "INSERT INTO private_conversation_device_envelopes\
                             (message_id, recipient_uid, device_id, ciphertext) \
                             VALUES($1, $2, $3, $4)",
                            &[&id, &recipient, &device, body],
                        )
                        .await
                        .map_err(|e| Error::database("inserting conversation device envelope", e))?;
                    }
                }
            }
            Ok((id, recipients))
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
            .map_err(|e| Error::database("committing conversation send", e))?;
        Ok(out)
    }
}
