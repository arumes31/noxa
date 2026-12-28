//! Incoming channel webhook CRUD, token authentication, and rate-limited
//! delivery (port of `internal/store/webhook.go`).

use std::time::Duration;

use noxa_netproto::{WebhookEntry, WebhookRequest, WebhookResult};
use subtle::ConstantTimeEq;
use time::OffsetDateTime;

use crate::error::Error;
use crate::store::Store;

/// Maximum deliveries allowed per webhook within each [`WEBHOOK_RATE_WINDOW`].
pub const WEBHOOK_RATE_LIMIT: i32 = 5;

/// Fixed rate-limit window per incoming webhook (3 seconds).
pub const WEBHOOK_RATE_WINDOW: Duration = Duration::from_secs(3);

/// Authenticated webhook metadata and post-delivery rate-limit state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebhookIdentity {
    pub id: i64,
    pub channel_id: i64,
    pub creator_id: i64,
    pub creator_uid: String,
    pub name: String,
    pub rate_remaining: i32,
    pub rate_reset: OffsetDateTime,
}

impl Store {
    /// Creates, revokes, or lists incoming webhooks for a channel (capped at
    /// 20 per channel).
    pub async fn manage_webhook(
        &self,
        r: &WebhookRequest,
        creator: i64,
        hash: &[u8],
    ) -> Result<WebhookResult, Error> {
        if !r.valid() {
            return Err(Error::WebhookDenied);
        }
        let mut out = WebhookResult {
            action: r.action.clone(),
            channel_id: r.channel_id,
            hooks: Vec::new(),
            id: 0,
            token: String::new(),
            health_port: 0,
        };

        let mut client = self.get_client("managing webhook").await?;
        let tx = client
            .transaction()
            .await
            .map_err(|e| Error::database("managing webhook", e))?;

        let body_res: Result<WebhookResult, Error> = async {
            match r.action.as_str() {
                "create" => {
                    let row = tx
                        .query_opt(
                            "SELECT id FROM channels WHERE id = $1 FOR UPDATE",
                            &[&r.channel_id],
                        )
                        .await
                        .map_err(|e| Error::database("locking webhook channel", e))?;
                    if row.is_none() {
                        return Err(Error::NotFound);
                    }
                    let count: i64 = tx
                        .query_one(
                            "SELECT count(*) FROM incoming_webhooks WHERE channel_id = $1",
                            &[&r.channel_id],
                        )
                        .await
                        .map_err(|e| Error::database("counting webhooks", e))?
                        .get(0);
                    if count >= 20 || hash.len() != 32 {
                        return Err(Error::WebhookDenied);
                    }
                    out.id = tx
                        .query_one(
                            "INSERT INTO incoming_webhooks(channel_id, creator_id, name, token_hash) \
                             VALUES($1, $2, $3, $4) RETURNING id",
                            &[&r.channel_id, &creator, &r.name, &hash],
                        )
                        .await
                        .map_err(|e| Error::database("creating webhook", e))?
                        .get(0);
                }
                "revoke" => {
                    tx.execute(
                        "DELETE FROM incoming_webhooks WHERE id = $1 AND channel_id = $2",
                        &[&r.id, &r.channel_id],
                    )
                    .await
                    .map_err(|e| Error::database("revoking webhook", e))?;
                }
                _ => {}
            }

            let rows = tx
                .query(
                    "SELECT id, channel_id, name, extract(epoch FROM created_at)::bigint \
                     FROM incoming_webhooks WHERE channel_id = $1 ORDER BY id DESC LIMIT 20",
                    &[&r.channel_id],
                )
                .await
                .map_err(|e| Error::database("listing webhooks", e))?;
            for row in rows {
                out.hooks.push(WebhookEntry {
                    id: row.get(0),
                    channel_id: row.get(1),
                    name: row.get(2),
                    created_at: row.get(3),
                });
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
            .map_err(|e| Error::database("committing webhook change", e))?;
        Ok(out)
    }

    /// Constant-time checks a webhook's 32-byte token hash without taking a
    /// row lock.
    pub async fn authenticate_webhook(&self, id: i64, hash: &[u8]) -> Result<bool, Error> {
        Ok(self.lookup_webhook(id, hash).await?.is_some())
    }

    /// Constant-time checks a webhook's 32-byte token hash without taking a
    /// row lock and returns its current identity/rate metadata when valid.
    pub async fn lookup_webhook(
        &self,
        id: i64,
        hash: &[u8],
    ) -> Result<Option<WebhookIdentity>, Error> {
        let client = self.get_client("authenticating webhook").await?;
        let row = client
            .query_opt(
                "SELECT h.id, h.channel_id, h.creator_id, u.unique_id, h.name, \
                        h.token_hash, h.rate_reset, h.rate_count \
                 FROM incoming_webhooks h JOIN users u ON u.id = h.creator_id \
                 WHERE h.id = $1",
                &[&id],
            )
            .await
            .map_err(|e| Error::database("authenticating webhook", e))?;
        let Some(row) = row else {
            return Ok(None);
        };
        let stored: Vec<u8> = row.get(5);
        if stored.len() != hash.len() || !bool::from(stored.ct_eq(hash)) {
            return Ok(None);
        }
        let mut reset: OffsetDateTime = row.get(6);
        let mut count: i32 = row.get(7);
        let now = OffsetDateTime::now_utc();
        let window = time::Duration::seconds(WEBHOOK_RATE_WINDOW.as_secs() as i64);
        if now > reset || reset > now + window {
            count = 0;
            reset = now + window;
        }
        Ok(Some(WebhookIdentity {
            id: row.get(0),
            channel_id: row.get(1),
            creator_id: row.get(2),
            creator_uid: row.get(3),
            name: row.get(4),
            rate_remaining: (WEBHOOK_RATE_LIMIT - count).max(0),
            rate_reset: reset,
        }))
    }

    /// Serializes post/revoke and rate consumption on the webhook row, runs
    /// `authorize` to produce `(body_enc, key_id)`, and inserts the chat
    /// message in the same transaction. Even if `authorize` rejects the
    /// delivery, the rate-limit unit is committed.
    pub async fn deliver_webhook<F>(
        &self,
        id: i64,
        hash: &[u8],
        authorize: F,
    ) -> Result<(WebhookIdentity, i64, String, u32), Error>
    where
        F: FnOnce(&WebhookIdentity) -> Result<(String, u32), Error>,
    {
        self.deliver_webhook_with_rate(id, hash, authorize)
            .await
            .map_err(|b| b.0)
    }

    /// Like [`Self::deliver_webhook`], but also returns the loaded
    /// [`WebhookIdentity`] alongside rate-limit / authorization errors so HTTP
    /// callers can always emit `X-RateLimit-*` and `Retry-After` headers.
    pub async fn deliver_webhook_with_rate<F>(
        &self,
        id: i64,
        hash: &[u8],
        authorize: F,
    ) -> Result<(WebhookIdentity, i64, String, u32), Box<(Error, Option<WebhookIdentity>)>>
    where
        F: FnOnce(&WebhookIdentity) -> Result<(String, u32), Error>,
    {
        let mut client = self
            .get_client("delivering webhook")
            .await
            .map_err(|e| Box::new((e, None)))?;
        let tx = client
            .transaction()
            .await
            .map_err(|e| Box::new((Error::database("delivering webhook", e), None)))?;

        let row_res = tx
            .query_opt(
                "SELECT h.id, h.channel_id, h.creator_id, u.unique_id, h.name, \
                        h.token_hash, h.rate_reset, h.rate_count \
                 FROM incoming_webhooks h JOIN users u ON u.id = h.creator_id \
                 WHERE h.id = $1 AND h.token_hash = $2 FOR UPDATE OF h",
                &[&id, &hash],
            )
            .await
            .map_err(|e| Error::database("loading webhook for delivery", e));

        let row = match row_res {
            Ok(Some(row)) => row,
            Ok(None) => {
                let _ = tx.rollback().await;
                return Err(Box::new((Error::WebhookDenied, None)));
            }
            Err(err) => {
                let _ = tx.rollback().await;
                return Err(Box::new((err, None)));
            }
        };

        let stored_hash: Vec<u8> = row.get(5);
        if stored_hash.len() != hash.len() || !bool::from(stored_hash.ct_eq(hash)) {
            let _ = tx.rollback().await;
            return Err(Box::new((Error::WebhookDenied, None)));
        }

        let mut reset: OffsetDateTime = row.get(6);
        let mut count: i32 = row.get(7);
        let now = OffsetDateTime::now_utc();
        let window = time::Duration::seconds(WEBHOOK_RATE_WINDOW.as_secs() as i64);
        if now > reset || reset > now + window {
            count = 0;
            reset = now + window;
        }

        let mut hook = WebhookIdentity {
            id: row.get(0),
            channel_id: row.get(1),
            creator_id: row.get(2),
            creator_uid: row.get(3),
            name: row.get(4),
            rate_remaining: 0,
            rate_reset: reset,
        };

        if count >= WEBHOOK_RATE_LIMIT {
            let _ = tx.rollback().await;
            return Err(Box::new((Error::WebhookRate, Some(hook))));
        }
        hook.rate_remaining = WEBHOOK_RATE_LIMIT - count - 1;

        let next_count = count + 1;
        if let Err(err) = tx
            .execute(
                "UPDATE incoming_webhooks SET rate_reset = $2, rate_count = $3 WHERE id = $1",
                &[&id, &reset, &next_count],
            )
            .await
            .map_err(|e| Error::database("updating webhook rate counter", e))
        {
            let _ = tx.rollback().await;
            return Err(Box::new((err, Some(hook))));
        }

        let auth_res = match authorize(&hook) {
            Ok((body, key_id)) if !body.is_empty() && key_id != 0 => Ok((body, key_id)),
            Ok(_) => Err(Error::WebhookDenied),
            Err(err) => Err(err),
        };

        let (body, key_id) = match auth_res {
            Ok(v) => v,
            Err(err) => {
                if let Err(commit_err) = tx
                    .commit()
                    .await
                    .map_err(|e| Error::database("committing webhook rate consumption", e))
                {
                    return Err(Box::new((
                        Error::join(Some(err), Some(commit_err)).expect("non-empty join"),
                        Some(hook),
                    )));
                }
                return Err(Box::new((err, Some(hook))));
            }
        };

        let from_uid = format!("webhook:{}", hook.id);
        let from_nick = format!("{} [Webhook]", hook.name);
        let key_id_i64 = i64::from(key_id);
        let msg_row = tx
            .query_one(
                "INSERT INTO chat_messages(scope, channel_id, from_unique_id, from_nickname, body_enc, key_id) \
                 VALUES(1, $1, $2, $3, $4, $5) RETURNING id",
                &[&hook.channel_id, &from_uid, &from_nick, &body, &key_id_i64],
            )
            .await
            .map_err(|e| Error::database("inserting webhook message", e));

        let message_id: i64 = match msg_row {
            Ok(r) => r.get(0),
            Err(err) => {
                let _ = tx.rollback().await;
                return Err(Box::new((err, Some(hook))));
            }
        };

        tx.commit().await.map_err(|e| {
            Box::new((
                Error::database("committing webhook delivery", e),
                Some(hook.clone()),
            ))
        })?;
        Ok((hook, message_id, body, key_id))
    }
}
