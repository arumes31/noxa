//! Chat poll creation, repeatable-read tallying, voting, and closing (port of
//! `internal/store/poll.go`).

use noxa_netproto::{PollDefinition, PollError, PollState};
use time::OffsetDateTime;
use tokio_postgres::{IsolationLevel, Transaction};

use crate::error::Error;
use crate::store::Store;

async fn read_poll_tx(
    tx: &Transaction<'_>,
    message_id: i64,
    unique_id: &str,
) -> Result<PollState, Error> {
    let row = tx
        .query_opt(
            "SELECT p.option_count, p.closed OR p.closes_at <= clock_timestamp(), \
                    extract(epoch FROM p.closes_at)::bigint, p.version \
             FROM chat_polls p JOIN chat_messages m ON m.id = p.message_id \
             WHERE p.message_id = $1 AND m.deleted_at IS NULL",
            &[&message_id],
        )
        .await
        .map_err(|e| Error::database("reading poll", e))?;
    let Some(row) = row else {
        return Err(Error::NotFound);
    };
    let option_count: i16 = row.get(0);
    let closed: bool = row.get(1);
    let closes_at: i64 = row.get(2);
    let version_raw: i64 = row.get(3);
    let version = u64::try_from(version_raw).map_err(|_| {
        Error::message(format!(
            "poll {message_id} has negative version {version_raw}"
        ))
    })?;
    let count = usize::try_from(option_count).map_err(|_| {
        Error::message(format!(
            "poll {message_id} has invalid option count {option_count}"
        ))
    })?;

    let mut state = PollState {
        action: String::new(),
        message_id,
        counts: vec![0; count],
        choices: Vec::new(),
        total_voters: 0,
        closed,
        closes_at,
        version,
    };

    let rows = tx
        .query(
            "SELECT choice, count(*) FROM chat_poll_votes v \
             CROSS JOIN unnest(v.choices) choice \
             WHERE message_id = $1 GROUP BY choice",
            &[&message_id],
        )
        .await
        .map_err(|e| Error::database("tallying poll votes", e))?;
    for row in rows {
        let choice: i32 = row.get(0);
        let votes: i64 = row.get(1);
        if let Ok(idx) = usize::try_from(choice)
            && idx < count
        {
            state.counts[idx] = votes;
        }
    }

    state.total_voters = tx
        .query_one(
            "SELECT count(*) FROM chat_poll_votes WHERE message_id = $1",
            &[&message_id],
        )
        .await
        .map_err(|e| Error::database("counting poll voters", e))?
        .get(0);

    if let Some(vote_row) = tx
        .query_opt(
            "SELECT choices FROM chat_poll_votes WHERE message_id = $1 AND unique_id = $2",
            &[&message_id, &unique_id],
        )
        .await
        .map_err(|e| Error::database("reading voter poll choices", e))?
    {
        let choices: Vec<i32> = vote_row.get(0);
        state.choices = choices.into_iter().map(i64::from).collect();
    }

    Ok(state)
}

impl Store {
    /// Stores a poll chat message and its poll metadata row in one transaction.
    /// Returns `(message_id, inserted)`.
    #[allow(clippy::too_many_arguments)]
    pub async fn store_chat_poll(
        &self,
        channel_id: i64,
        from_uid: &str,
        from_nickname: &str,
        body_enc: &str,
        key_id: u32,
        client_msg_id: &str,
        poll: &PollDefinition,
    ) -> Result<(i64, bool), Error> {
        poll.validate(OffsetDateTime::now_utc().unix_timestamp())?;
        let closes_at = OffsetDateTime::from_unix_timestamp(poll.closes_at)
            .map_err(|_| Error::from(PollError::Invalid))?;
        let option_count =
            i16::try_from(poll.options.len()).map_err(|_| Error::from(PollError::Invalid))?;
        let scope: i16 = if channel_id == 0 { 0 } else { 1 };
        let key_id_i64 = i64::from(key_id);

        let mut client = self.get_client("storing chat poll").await?;
        let tx = client
            .transaction()
            .await
            .map_err(|e| Error::database("storing chat poll", e))?;

        let body_res: Result<(i64, bool), Error> = async {
            let inserted_row = tx
                .query_opt(
                    "INSERT INTO chat_messages(scope, channel_id, from_unique_id, from_nickname, body_enc, key_id, client_msg_id) \
                     VALUES($1, $2, $3, $4, $5, $6, NULLIF($7, '')) \
                     ON CONFLICT(channel_id, from_unique_id, client_msg_id) \
                     WHERE client_msg_id IS NOT NULL AND client_msg_id <> '' \
                     DO NOTHING RETURNING id",
                    &[
                        &scope,
                        &channel_id,
                        &from_uid,
                        &from_nickname,
                        &body_enc,
                        &key_id_i64,
                        &client_msg_id,
                    ],
                )
                .await
                .map_err(|e| Error::database("inserting poll chat message", e))?;

            let (id, inserted) = match inserted_row {
                Some(row) => (row.get::<_, i64>(0), true),
                None if !client_msg_id.is_empty() => {
                    let row = tx
                        .query_opt(
                            "SELECT m.id FROM chat_messages m JOIN chat_polls p ON p.message_id = m.id \
                             WHERE m.channel_id = $1 AND m.from_unique_id = $2 \
                               AND m.client_msg_id = $3 AND m.deleted_at IS NULL",
                            &[&channel_id, &from_uid, &client_msg_id],
                        )
                        .await
                        .map_err(|e| Error::database("loading idempotent poll message", e))?;
                    let Some(row) = row else {
                        return Err(Error::NotFound);
                    };
                    (row.get::<_, i64>(0), false)
                }
                None => return Err(Error::NotFound),
            };

            if inserted {
                tx.execute(
                    "INSERT INTO chat_polls(message_id, option_count, multiple, closes_at) \
                     VALUES($1, $2, $3, $4)",
                    &[&id, &option_count, &poll.multiple, &closes_at],
                )
                .await
                .map_err(|e| Error::database("inserting chat poll", e))?;
            }
            Ok((id, inserted))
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
            .map_err(|e| Error::database("committing chat poll", e))?;
        Ok(out)
    }

    /// Reads poll counts, closure status, and `unique_id`'s ballot under a
    /// `REPEATABLE READ` read-only snapshot.
    pub async fn read_poll(&self, message_id: i64, unique_id: &str) -> Result<PollState, Error> {
        let mut client = self.get_client("reading poll").await?;
        let tx = client
            .build_transaction()
            .isolation_level(IsolationLevel::RepeatableRead)
            .read_only(true)
            .start()
            .await
            .map_err(|e| Error::database("starting poll read transaction", e))?;

        let state = match read_poll_tx(&tx, message_id, unique_id).await {
            Ok(s) => s,
            Err(err) => {
                let _ = tx.rollback().await;
                return Err(err);
            }
        };
        tx.commit()
            .await
            .map_err(|e| Error::database("committing poll read", e))?;
        Ok(state)
    }

    /// Serializes ballot updates and closure on the poll row while locking the
    /// parent chat message `FOR SHARE` to prevent voting on a concurrent deletion.
    pub async fn change_poll(
        &self,
        message_id: i64,
        unique_id: &str,
        choices: &[i64],
        close_poll: bool,
    ) -> Result<PollState, Error> {
        if unique_id.is_empty() || choices.len() > 10 {
            return Err(PollError::Invalid.into());
        }
        let mut client = self.get_client("changing poll").await?;
        let tx = client
            .transaction()
            .await
            .map_err(|e| Error::database("changing poll", e))?;

        let body_res: Result<PollState, Error> = async {
            let msg_row = tx
                .query_opt(
                    "SELECT id FROM chat_messages WHERE id = $1 AND deleted_at IS NULL FOR SHARE",
                    &[&message_id],
                )
                .await
                .map_err(|e| Error::database("locking poll message", e))?;
            if msg_row.is_none() {
                return Err(Error::NotFound);
            }

            let poll_row = tx
                .query_opt(
                    "SELECT option_count, multiple, closed, closes_at <= clock_timestamp() \
                     FROM chat_polls WHERE message_id = $1 FOR UPDATE",
                    &[&message_id],
                )
                .await
                .map_err(|e| Error::database("locking poll", e))?;
            let Some(poll_row) = poll_row else {
                return Err(Error::NotFound);
            };
            let count: i16 = poll_row.get(0);
            let multiple: bool = poll_row.get(1);
            let closed: bool = poll_row.get(2);
            let expired: bool = poll_row.get(3);

            if close_poll {
                if !closed {
                    tx.execute(
                        "UPDATE chat_polls SET closed = TRUE, version = version + 1 WHERE message_id = $1",
                        &[&message_id],
                    )
                    .await
                    .map_err(|e| Error::database("closing poll", e))?;
                }
            } else {
                if closed || expired {
                    return Err(PollError::Closed.into());
                }
                if !multiple && choices.len() > 1 {
                    return Err(PollError::Invalid.into());
                }
                let mut sorted: Vec<i32> = Vec::with_capacity(choices.len());
                for &c in choices {
                    if c < 0 || c >= i64::from(count) {
                        return Err(PollError::Invalid.into());
                    }
                    sorted.push(c as i32);
                }
                sorted.sort_unstable();
                for w in sorted.windows(2) {
                    if w[0] == w[1] {
                        return Err(PollError::Invalid.into());
                    }
                }
                if sorted.is_empty() {
                    tx.execute(
                        "DELETE FROM chat_poll_votes WHERE message_id = $1 AND unique_id = $2",
                        &[&message_id, &unique_id],
                    )
                    .await
                    .map_err(|e| Error::database("removing poll vote", e))?;
                } else {
                    tx.execute(
                        "INSERT INTO chat_poll_votes(message_id, unique_id, choices) \
                         VALUES($1, $2, $3) \
                         ON CONFLICT(message_id, unique_id) DO UPDATE SET choices = EXCLUDED.choices",
                        &[&message_id, &unique_id, &sorted],
                    )
                    .await
                    .map_err(|e| Error::database("recording poll vote", e))?;
                }
                tx.execute(
                    "UPDATE chat_polls SET version = version + 1 WHERE message_id = $1",
                    &[&message_id],
                )
                .await
                .map_err(|e| Error::database("bumping poll version", e))?;
            }

            read_poll_tx(&tx, message_id, unique_id).await
        }
        .await;

        let state = match body_res {
            Ok(s) => s,
            Err(err) => {
                let _ = tx.rollback().await;
                return Err(err);
            }
        };
        tx.commit()
            .await
            .map_err(|e| Error::database("committing poll change", e))?;
        Ok(state)
    }
}
