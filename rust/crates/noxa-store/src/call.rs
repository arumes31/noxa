//! Private direct and group call history persistence (port of
//! `internal/store/call.go`).

use noxa_netproto::{CallParticipant, CallSession, Conversation, ConversationError};
use serde::{Deserialize, Serialize};
use tokio_postgres::GenericClient;

use crate::conversation::lock_conversation;
use crate::error::Error;
use crate::store::Store;

fn null_as_default<'de, D, T>(d: D) -> Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Default + Deserialize<'de>,
{
    Ok(Option::<T>::deserialize(d)?.unwrap_or_default())
}

#[derive(Serialize, Deserialize)]
struct CallParticipantWire {
    #[serde(default, deserialize_with = "null_as_default")]
    unique_id: String,
    #[serde(default, deserialize_with = "null_as_default")]
    client_id: String,
    #[serde(default, deserialize_with = "null_as_default")]
    state: String,
    #[serde(
        default,
        deserialize_with = "null_as_default",
        skip_serializing_if = "String::is_empty"
    )]
    public_key: String,
    #[serde(
        default,
        deserialize_with = "null_as_default",
        skip_serializing_if = "String::is_empty"
    )]
    device_id: String,
}

#[derive(Serialize, Deserialize)]
struct CallSessionWire {
    #[serde(default, deserialize_with = "null_as_default")]
    id: String,
    #[serde(
        default,
        deserialize_with = "null_as_default",
        skip_serializing_if = "String::is_empty"
    )]
    conversation_id: String,
    #[serde(default, deserialize_with = "null_as_default")]
    caller: String,
    #[serde(default, deserialize_with = "null_as_default")]
    created_at: i64,
    #[serde(default, deserialize_with = "null_as_default")]
    ring_until: i64,
    #[serde(
        default,
        deserialize_with = "null_as_default",
        skip_serializing_if = "is_zero"
    )]
    ended_at: i64,
    #[serde(default, deserialize_with = "null_as_default")]
    revision: i64,
    #[serde(
        default,
        deserialize_with = "null_as_default",
        skip_serializing_if = "is_false"
    )]
    key_binding: bool,
    #[serde(default, deserialize_with = "null_as_default")]
    participants: Vec<CallParticipantWire>,
}

fn is_zero(v: &i64) -> bool {
    *v == 0
}

fn is_false(v: &bool) -> bool {
    !*v
}

impl From<&CallSession> for CallSessionWire {
    fn from(c: &CallSession) -> Self {
        Self {
            id: c.id.clone(),
            conversation_id: c.conversation_id.clone(),
            caller: c.caller.clone(),
            created_at: c.created_at,
            ring_until: c.ring_until,
            ended_at: c.ended_at,
            revision: c.revision,
            key_binding: c.key_binding,
            participants: c
                .participants
                .iter()
                .map(|p| CallParticipantWire {
                    unique_id: p.unique_id.clone(),
                    client_id: p.client_id.clone(),
                    state: p.state.clone(),
                    public_key: p.public_key.clone(),
                    device_id: p.device_id.clone(),
                })
                .collect(),
        }
    }
}

impl From<CallSessionWire> for CallSession {
    fn from(w: CallSessionWire) -> Self {
        Self {
            id: w.id,
            conversation_id: w.conversation_id,
            caller: w.caller,
            created_at: w.created_at,
            ring_until: w.ring_until,
            ended_at: w.ended_at,
            revision: w.revision,
            key_binding: w.key_binding,
            participants: w
                .participants
                .into_iter()
                .map(|p| CallParticipant {
                    unique_id: p.unique_id,
                    client_id: p.client_id,
                    state: p.state,
                    public_key: p.public_key,
                    device_id: p.device_id,
                })
                .collect(),
        }
    }
}

/// Encodes a [`CallSession`] using Go's `netproto.CallSession` JSON schema.
pub(crate) fn encode_call_session(call: &CallSession) -> Result<String, Error> {
    serde_json::to_string(&CallSessionWire::from(call))
        .map_err(|e| Error::message(format!("encoding private call session: {e}")))
}

/// Decodes a [`CallSession`] from Go's `netproto.CallSession` JSON schema.
pub(crate) fn decode_call_session(raw: &str) -> Result<CallSession, Error> {
    let wire: CallSessionWire = serde_json::from_str(raw)
        .map_err(|e| Error::message(format!("decoding private call session: {e}")))?;
    Ok(wire.into())
}

async fn save_private_call_on<C: GenericClient>(
    client: &C,
    call: &CallSession,
) -> Result<(), Error> {
    let data = encode_call_session(call)?;
    let uids: Vec<String> = call
        .participants
        .iter()
        .map(|p| p.unique_id.clone())
        .collect();
    let rows = client
        .execute(
            "INSERT INTO private_call_history(call_id, revision, created_at, ended_at, participant_uids, state) \
             VALUES($1::text::uuid, $2, $3, $4, $5, $6::text::jsonb) \
             ON CONFLICT(call_id) DO UPDATE \
             SET revision = excluded.revision, ended_at = excluded.ended_at, state = excluded.state \
             WHERE private_call_history.revision < excluded.revision",
            &[
                &call.id,
                &call.revision,
                &call.created_at,
                &call.ended_at,
                &uids,
                &data,
            ],
        )
        .await
        .map_err(|e| Error::database("saving private call", e))?;
    if rows == 0
        && let Some(existing) = client
            .query_opt(
                "SELECT revision, state::text FROM private_call_history WHERE call_id = $1::text::uuid",
                &[&call.id],
            )
            .await
            .map_err(|e| Error::database("verifying private call revision", e))?
    {
        let stored_rev: i64 = existing.get(0);
        let stored_state: String = existing.get(1);
        if stored_rev == call.revision {
            let stored_call = decode_call_session(&stored_state)?;
            if stored_call != *call {
                return Err(Error::message("private call revision conflict"));
            }
        }
    }
    Ok(())
}

impl Store {
    /// Persists or monotonically advances a private call record by revision.
    pub async fn save_private_call(&self, call: &CallSession) -> Result<(), Error> {
        let client = self.get_client("saving private call").await?;
        client
            .answered(save_private_call_on(&***client.object(), call))
            .await
    }

    /// Locks `group_id` `FOR SHARE`, checks that `uid` is an accepted member,
    /// invokes `build` with the locked conversation snapshot, and persists the
    /// resulting call in the same transaction.
    pub async fn start_private_group_call<F>(
        &self,
        uid: &str,
        group_id: &str,
        build: F,
    ) -> Result<CallSession, Error>
    where
        F: FnOnce(&Conversation) -> Result<CallSession, Error>,
    {
        self.start_private_group_call_async(
            uid,
            group_id,
            move |group| async move { build(&group) },
        )
        .await
    }

    /// Native-async variant of [`Self::start_private_group_call`] whose builder
    /// runs directly on the caller's Tokio task without spawning or blocking
    /// threads.
    pub async fn start_private_group_call_async<F, Fut>(
        &self,
        uid: &str,
        group_id: &str,
        build: F,
    ) -> Result<CallSession, Error>
    where
        F: FnOnce(Conversation) -> Fut,
        Fut: std::future::Future<Output = Result<CallSession, Error>>,
    {
        let mut client = self.get_client("starting private group call").await?;
        let tx = client
            .transaction()
            .await
            .map_err(|e| Error::database("starting private group call", e))?;

        let body_res: Result<CallSession, Error> = async {
            let group = lock_conversation(&tx, group_id, false).await?;
            let Some(member) = group.member(uid) else {
                return Err(ConversationError::Denied.into());
            };
            if member.pending {
                return Err(ConversationError::Denied.into());
            }
            let call = build(group).await?;
            save_private_call_on(&**tx, &call).await?;
            Ok(call)
        }
        .await;

        let call = match body_res {
            Ok(c) => c,
            Err(err) => {
                let _ = tx.rollback().await;
                return Err(err);
            }
        };
        tx.commit()
            .await
            .map_err(|e| Error::database("committing private group call", e))?;
        Ok(call)
    }

    /// Lists up to 50 recent private calls involving `uid`.
    pub async fn private_call_history(&self, uid: &str) -> Result<Vec<CallSession>, Error> {
        self.private_call_history_before(uid, "").await
    }

    /// Lists up to 50 private calls involving `uid` strictly before `before_id`
    /// (in `(created_at DESC, call_id DESC)` order). Both the cursor and
    /// returned rows must belong to `uid`.
    pub async fn private_call_history_before(
        &self,
        uid: &str,
        before_id: &str,
    ) -> Result<Vec<CallSession>, Error> {
        let client = self.get_client("loading private call history").await?;
        let rows = client
            .query(
                "SELECT state::text FROM private_call_history \
                 WHERE participant_uids @> ARRAY[$1]::text[] \
                   AND ($2 = '' OR (created_at, call_id) < (\
                       SELECT created_at, call_id FROM private_call_history \
                       WHERE call_id = NULLIF($2, '')::uuid AND participant_uids @> ARRAY[$1]::text[]\
                   )) \
                 ORDER BY created_at DESC, call_id DESC LIMIT 50",
                &[&uid, &before_id],
            )
            .await
            .map_err(|e| Error::database("loading private call history", e))?;

        let mut result = Vec::with_capacity(rows.len());
        for row in rows {
            let raw: String = row.get(0);
            result.push(decode_call_session(&raw)?);
        }
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decode_call_session_accepts_go_null_participants_and_null_scalars() {
        let session = decode_call_session(r#"{"id":"c1","participants":null}"#).unwrap();
        assert_eq!(session.id, "c1");
        assert!(session.participants.is_empty());

        let with_null_scalars = decode_call_session(
            r#"{"id":"c2","conversation_id":null,"caller":null,"created_at":null,"ring_until":null,"ended_at":null,"revision":null,"key_binding":null,"participants":[{"unique_id":null,"client_id":null,"state":"ringing","public_key":null,"device_id":null}]}"#,
        )
        .unwrap();
        assert_eq!(with_null_scalars.id, "c2");
        assert_eq!(with_null_scalars.caller, "");
        assert_eq!(with_null_scalars.created_at, 0);
        assert!(!with_null_scalars.key_binding);
        assert_eq!(with_null_scalars.participants.len(), 1);
        assert_eq!(with_null_scalars.participants[0].unique_id, "");
        assert_eq!(with_null_scalars.participants[0].state, "ringing");
    }
}
