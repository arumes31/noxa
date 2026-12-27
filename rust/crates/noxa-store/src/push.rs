//! Web Push subscription and preference persistence (port of
//! `internal/store/push.go`).

use std::borrow::Cow;

use time::OffsetDateTime;

use crate::error::Error;
use crate::store::Store;

/// Exact raw length of an unencrypted Web Push auth secret (16 bytes).
pub const PUSH_AUTH_LEN: usize = 16;

const PUSH_COLUMNS: &str = "device_id, principal, endpoint, p256dh, auth_secret, hide_details, \
    always_notify, filters::text, created_at, updated_at, failures";

/// A web device's Web Push subscription and notification preferences.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PushSubscription {
    pub device_id: String,
    pub principal: String,
    pub endpoint: String,
    pub p256dh: Vec<u8>,
    pub auth: Vec<u8>,
    pub hide_details: bool,
    pub always_notify: bool,
    /// `netproto.PushFilters` JSON (`"{}"` when unset).
    pub filters: Vec<u8>,
    pub created_at: OffsetDateTime,
    pub updated_at: OffsetDateTime,
    pub failures: i32,
}

/// An account with an active Web Push subscription.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PushAccount {
    pub principal: String,
    pub nickname: String,
    pub user_id: i64,
}

/// Builds the AES-GCM associated data binding a sealed push auth secret to its
/// device (`voicx:push:<device_id>:auth`).
#[must_use]
pub fn push_auth_aad(device_id: &str) -> Vec<u8> {
    format!("voicx:push:{device_id}:auth").into_bytes()
}

impl Store {
    fn scan_push(&self, row: &tokio_postgres::Row) -> Result<PushSubscription, Error> {
        let filters_json: String = row.get(7);
        let mut p = PushSubscription {
            device_id: row.get(0),
            principal: row.get(1),
            endpoint: row.get(2),
            p256dh: row.get(3),
            auth: row.get(4),
            hide_details: row.get(5),
            always_notify: row.get(6),
            filters: filters_json.into_bytes(),
            created_at: row.get(8),
            updated_at: row.get(9),
            failures: row.get(10),
        };
        if p.auth.len() != PUSH_AUTH_LEN {
            let Some(cipher) = self.pii_cipher() else {
                return Err(Error::message(
                    "push auth secret is encrypted but the PII cipher is not configured",
                ));
            };
            p.auth = cipher
                .open_bytes(&p.auth, &push_auth_aad(&p.device_id))
                .map_err(|e| Error::message(format!("decrypting push auth secret: {e}")))?;
        }
        Ok(p)
    }

    /// Stores or replaces the Web Push subscription of an active web device.
    /// An endpoint moves to the newest device that reports it.
    pub async fn save_push_subscription(&self, p: &PushSubscription) -> Result<(), Error> {
        let auth_stored: Cow<'_, [u8]> = if let Some(cipher) = self.pii_cipher() {
            Cow::Owned(
                cipher
                    .seal_bytes(&p.auth, &push_auth_aad(&p.device_id))
                    .map_err(|e| Error::message(format!("encrypting push auth secret: {e}")))?,
            )
        } else {
            Cow::Borrowed(p.auth.as_slice())
        };

        let mut client = self.get_client("saving push subscription").await?;
        let tx = client
            .transaction()
            .await
            .map_err(|e| Error::database("saving push subscription", e))?;

        let body_res: Result<(), Error> = async {
            let active: bool = tx
                .query_one(
                    "SELECT EXISTS (SELECT 1 FROM user_devices \
                     WHERE device_id = $1 AND principal = $2 AND kind = 'web' AND revoked_at IS NULL FOR SHARE)",
                    &[&p.device_id, &p.principal],
                )
                .await
                .map_err(|e| Error::database("saving push subscription", e))?
                .get(0);
            if !active {
                return Err(Error::DeviceNotFound);
            }

            tx.execute(
                "DELETE FROM push_subscriptions WHERE endpoint = $1 AND device_id <> $2",
                &[&p.endpoint, &p.device_id],
            )
            .await
            .map_err(|e| Error::database("saving push subscription", e))?;

            let p256dh = p.p256dh.as_slice();
            let auth_slice = auth_stored.as_ref();
            let affected = tx
                .execute(
                    "INSERT INTO push_subscriptions \
                     (device_id, principal, endpoint, p256dh, auth_secret, hide_details, always_notify) \
                     SELECT $1, $2, $3, $4, $5, $6, $7 FROM user_devices \
                     WHERE device_id = $1 AND principal = $2 AND kind = 'web' AND revoked_at IS NULL \
                     ON CONFLICT (device_id) DO UPDATE SET \
                         endpoint = EXCLUDED.endpoint, p256dh = EXCLUDED.p256dh, \
                         auth_secret = EXCLUDED.auth_secret, hide_details = EXCLUDED.hide_details, \
                         always_notify = EXCLUDED.always_notify, updated_at = now(), failures = 0",
                    &[
                        &p.device_id,
                        &p.principal,
                        &p.endpoint,
                        &p256dh,
                        &auth_slice,
                        &p.hide_details,
                        &p.always_notify,
                    ],
                )
                .await
                .map_err(|e| Error::database("saving push subscription", e))?;
            if affected != 1 {
                return Err(Error::DeviceNotFound);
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
            .map_err(|e| Error::database("saving push subscription", e))?;
        Ok(())
    }

    /// Updates the notification preferences of a device's push subscription.
    pub async fn set_push_preferences(
        &self,
        principal: &str,
        device_id: &str,
        hide_details: bool,
        always_notify: bool,
    ) -> Result<(), Error> {
        let client = self.get_client("updating push preferences").await?;
        let affected = client
            .execute(
                "UPDATE push_subscriptions SET hide_details = $3, always_notify = $4, updated_at = now() \
                 WHERE principal = $1 AND device_id = $2",
                &[&principal, &device_id, &hide_details, &always_notify],
            )
            .await
            .map_err(|e| Error::database("updating push preferences", e))?;
        if affected != 1 {
            return Err(Error::DeviceNotFound);
        }
        Ok(())
    }

    /// Replaces the push filters JSON of a device's subscription.
    pub async fn set_push_filters(
        &self,
        principal: &str,
        device_id: &str,
        filters: &[u8],
    ) -> Result<(), Error> {
        let filters_str = if filters.is_empty() {
            "{}"
        } else {
            std::str::from_utf8(filters).map_err(|e| {
                Error::message(format!("updating push filters: invalid UTF-8 JSON: {e}"))
            })?
        };
        let client = self.get_client("updating push filters").await?;
        let affected = client
            .execute(
                "UPDATE push_subscriptions SET filters = $3::text::jsonb, updated_at = now() \
                 WHERE principal = $1 AND device_id = $2",
                &[&principal, &device_id, &filters_str],
            )
            .await
            .map_err(|e| Error::database("updating push filters", e))?;
        if affected != 1 {
            return Err(Error::DeviceNotFound);
        }
        Ok(())
    }

    /// Returns the push subscription for `(principal, device_id)`.
    pub async fn push_subscription_for_device(
        &self,
        principal: &str,
        device_id: &str,
    ) -> Result<PushSubscription, Error> {
        let client = self.get_client("loading push subscription").await?;
        let q = format!(
            "SELECT {PUSH_COLUMNS} FROM push_subscriptions WHERE principal = $1 AND device_id = $2"
        );
        let row = client
            .query_opt(&q, &[&principal, &device_id])
            .await
            .map_err(|e| Error::database("loading push subscription", e))?;
        let Some(row) = row else {
            return Err(Error::DeviceNotFound);
        };
        self.scan_push(&row)
    }

    /// Lists all active-device push subscriptions for `principal`, oldest first.
    pub async fn push_subscriptions(
        &self,
        principal: &str,
    ) -> Result<Vec<PushSubscription>, Error> {
        let client = self.get_client("listing push subscriptions").await?;
        let q = format!(
            "SELECT {PUSH_COLUMNS} FROM push_subscriptions p \
             WHERE p.principal = $1 \
               AND EXISTS (SELECT 1 FROM user_devices d WHERE d.device_id = p.device_id AND d.revoked_at IS NULL) \
             ORDER BY p.created_at"
        );
        let rows = client
            .query(&q, &[&principal])
            .await
            .map_err(|e| Error::database("listing push subscriptions", e))?;
        let mut out = Vec::with_capacity(rows.len());
        for row in &rows {
            out.push(self.scan_push(row)?);
        }
        Ok(out)
    }

    /// Lists accounts with at least one push subscription on an active device.
    pub async fn push_accounts(&self) -> Result<Vec<PushAccount>, Error> {
        let client = self.get_client("listing push accounts").await?;
        let rows = client
            .query(
                "SELECT DISTINCT u.unique_id, COALESCE(NULLIF(u.identity_display_name, ''), u.nickname, ''), u.id \
                 FROM push_subscriptions p \
                 JOIN user_devices d ON d.device_id = p.device_id AND d.revoked_at IS NULL \
                 JOIN users u ON u.unique_id = p.principal",
                &[],
            )
            .await
            .map_err(|e| Error::database("listing push accounts", e))?;
        Ok(rows
            .into_iter()
            .map(|r| PushAccount {
                principal: r.get(0),
                nickname: r.get(1),
                user_id: r.get(2),
            })
            .collect())
    }

    /// Deletes a device's push subscription.
    pub async fn delete_push_subscription(
        &self,
        principal: &str,
        device_id: &str,
    ) -> Result<(), Error> {
        let client = self.get_client("deleting push subscription").await?;
        client
            .execute(
                "DELETE FROM push_subscriptions WHERE principal = $1 AND device_id = $2",
                &[&principal, &device_id],
            )
            .await
            .map_err(|e| Error::database("deleting push subscription", e))?;
        Ok(())
    }

    /// Deletes a subscription whose endpoint the push service reported gone.
    pub async fn delete_push_endpoint(&self, endpoint: &str) -> Result<(), Error> {
        let client = self.get_client("deleting push endpoint").await?;
        client
            .execute(
                "DELETE FROM push_subscriptions WHERE endpoint = $1",
                &[&endpoint],
            )
            .await
            .map_err(|e| Error::database("deleting push endpoint", e))?;
        Ok(())
    }

    /// Resets or increments an endpoint's consecutive failure count and drops
    /// it once `failures >= max_failures`.
    pub async fn record_push_result(
        &self,
        endpoint: &str,
        ok: bool,
        max_failures: i32,
    ) -> Result<(), Error> {
        let client = self.get_client("recording push result").await?;
        if ok {
            client
                .execute(
                    "UPDATE push_subscriptions SET failures = 0 WHERE endpoint = $1 AND failures <> 0",
                    &[&endpoint],
                )
                .await
                .map_err(|e| Error::database("recording push success", e))?;
            return Ok(());
        }
        let row = client
            .query_opt(
                "UPDATE push_subscriptions SET failures = failures + 1 \
                 WHERE endpoint = $1 RETURNING failures",
                &[&endpoint],
            )
            .await
            .map_err(|e| Error::database("recording push failure", e))?;
        let Some(row) = row else {
            return Ok(());
        };
        let failures: i32 = row.get(0);
        if failures >= max_failures {
            client
                .execute(
                    "DELETE FROM push_subscriptions WHERE endpoint = $1 AND failures >= $2",
                    &[&endpoint, &max_failures],
                )
                .await
                .map_err(|e| Error::database("deleting push endpoint", e))?;
        }
        Ok(())
    }
}
