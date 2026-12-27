//! X3DH signed prekey bundle and one-time prekey persistence (port of
//! `internal/store/prekeys.go`).

use noxa_e2ee::{PreKeyBundle as E2eePreKeyBundle, verify_pre_key_bundle};
use noxa_safecast::i64_to_u32;
use tokio_postgres::Transaction;
use tokio_postgres::types::ToSql;

use crate::error::Error;
use crate::store::Store;

/// Maximum prekeys accepted in a single publish call.
pub const MAX_PREKEYS_PER_PUBLISH: usize = 200;

/// Maximum unconsumed one-time prekeys retained per user.
pub const MAX_STORED_ONE_TIME_PREKEYS: i64 = 1000;

/// One X3DH prekey row.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PreKey {
    pub key_id: u32,
    pub public_key: Vec<u8>,
    pub signature: Vec<u8>,
    pub one_time: bool,
}

/// Signed X3DH prekey bundle with an optional consumed one-time prekey.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PreKeyBundle {
    pub identity_dh: Vec<u8>,
    pub signing_public: Vec<u8>,
    pub signed_prekey_id: u32,
    pub signed_prekey: Vec<u8>,
    pub signature: Vec<u8>,
    pub one_time_prekey: Option<PreKey>,
}

fn validate_prekeys(keys: &[PreKey]) -> Result<(), Error> {
    for key in keys {
        if key.public_key.len() != 32 {
            return Err(Error::message(format!(
                "prekey {} has {} bytes, want 32",
                key.key_id,
                key.public_key.len()
            )));
        }
    }
    Ok(())
}

async fn check_stored_prekeys(tx: &Transaction<'_>, user_id: i64) -> Result<(), Error> {
    let lock_key = format!("e2ee-prekeys:{user_id}");
    tx.execute(
        "SELECT pg_advisory_xact_lock(hashtextextended($1, 0))",
        &[&lock_key],
    )
    .await
    .map_err(|e| Error::database("locking stored prekeys", e))?;
    let stored: i64 = tx
        .query_one(
            "SELECT count(*) FROM e2ee_prekeys WHERE user_id = $1 AND one_time AND consumed_at IS NULL",
            &[&user_id],
        )
        .await
        .map_err(|e| Error::database("counting stored prekeys", e))?
        .get(0);
    if stored > MAX_STORED_ONE_TIME_PREKEYS {
        return Err(Error::message(format!(
            "too many stored one-time prekeys: {stored} (max {MAX_STORED_ONE_TIME_PREKEYS})"
        )));
    }
    Ok(())
}

async fn upsert_prekeys(tx: &Transaction<'_>, user_id: i64, keys: &[PreKey]) -> Result<(), Error> {
    if keys.is_empty() {
        return Ok(());
    }
    let key_ids: Vec<i64> = keys.iter().map(|k| i64::from(k.key_id)).collect();
    let mut values = Vec::with_capacity(keys.len());
    let mut params: Vec<&(dyn ToSql + Sync)> = Vec::with_capacity(1 + keys.len() * 4);
    params.push(&user_id);
    for (i, key) in keys.iter().enumerate() {
        let base = 2 + i * 4;
        values.push(format!(
            "($1, ${}, ${}, ${}, ${})",
            base,
            base + 1,
            base + 2,
            base + 3
        ));
        params.push(&key_ids[i]);
        params.push(&key.public_key);
        params.push(&key.signature);
        params.push(&key.one_time);
    }
    let q = format!(
        "INSERT INTO e2ee_prekeys (user_id, key_id, public_key, signature, one_time) VALUES {} \
         ON CONFLICT (user_id, key_id) DO UPDATE SET \
         public_key = EXCLUDED.public_key, signature = EXCLUDED.signature, \
         one_time = EXCLUDED.one_time \
         WHERE e2ee_prekeys.consumed_at IS NULL",
        values.join(",")
    );
    tx.execute(&q, &params)
        .await
        .map_err(|e| Error::database("upserting prekeys", e))?;
    Ok(())
}

impl Store {
    /// Atomically replaces the user's signed prekey bundle and replenishes its
    /// one-time prekeys.
    pub async fn publish_prekey_bundle(
        &self,
        user_id: i64,
        bundle: &PreKeyBundle,
        one_time: &[PreKey],
    ) -> Result<(), Error> {
        let verified = verify_pre_key_bundle(&E2eePreKeyBundle {
            identity_dh: bundle.identity_dh.clone(),
            signing_public: bundle.signing_public.clone(),
            signed_pre_key_id: bundle.signed_prekey_id,
            signed_pre_key: bundle.signed_prekey.clone(),
            signature: bundle.signature.clone(),
            one_time_pre_key_id: 0,
            one_time_pre_key: Vec::new(),
        });
        if !verified {
            return Err(Error::message("invalid signed prekey bundle"));
        }
        if one_time.len() > MAX_PREKEYS_PER_PUBLISH {
            return Err(Error::message(format!(
                "too many one-time prekeys: {} (max {MAX_PREKEYS_PER_PUBLISH})",
                one_time.len()
            )));
        }
        let mut otks: Vec<PreKey> = one_time.to_vec();
        for key in &mut otks {
            key.one_time = true;
        }
        validate_prekeys(&otks)?;

        let mut client = self.get_client("publishing prekey bundle").await?;
        let tx = client
            .transaction()
            .await
            .map_err(|e| Error::database("publishing prekey bundle", e))?;

        let body_res: Result<(), Error> = async {
            let signed_id = i64::from(bundle.signed_prekey_id);
            tx.execute(
                "INSERT INTO e2ee_prekey_bundles \
                 (user_id, identity_dh, signing_public, signed_prekey_id, signed_prekey, signature) \
                 VALUES ($1, $2, $3, $4, $5, $6) \
                 ON CONFLICT (user_id) DO UPDATE SET \
                 identity_dh = EXCLUDED.identity_dh, \
                 signing_public = EXCLUDED.signing_public, \
                 signed_prekey_id = EXCLUDED.signed_prekey_id, \
                 signed_prekey = EXCLUDED.signed_prekey, \
                 signature = EXCLUDED.signature, \
                 updated_at = NOW()",
                &[
                    &user_id,
                    &bundle.identity_dh,
                    &bundle.signing_public,
                    &signed_id,
                    &bundle.signed_prekey,
                    &bundle.signature,
                ],
            )
            .await
            .map_err(|e| Error::database("publishing prekey bundle", e))?;

            upsert_prekeys(&tx, user_id, &otks)
                .await
                .map_err(|e| Error::message(format!("publishing one-time prekeys: {e}")))?;
            check_stored_prekeys(&tx, user_id).await?;
            Ok(())
        }
        .await;

        if let Err(err) = body_res {
            let _ = tx.rollback().await;
            return Err(err);
        }
        tx.commit()
            .await
            .map_err(|e| Error::database("committing prekey bundle", e))?;
        Ok(())
    }

    /// Returns the identity DH key stored in the signed bundle without
    /// consuming a one-time prekey.
    pub async fn prekey_identity(&self, user_id: i64) -> Result<Vec<u8>, Error> {
        let client = self.get_client("loading prekey identity").await?;
        let row = client
            .query_opt(
                "SELECT identity_dh FROM e2ee_prekey_bundles WHERE user_id = $1",
                &[&user_id],
            )
            .await
            .map_err(|e| Error::database("loading prekey identity", e))?;
        let Some(row) = row else {
            return Err(Error::NoPreKeyBundle);
        };
        Ok(row.get(0))
    }

    /// Returns the current signed bundle and atomically consumes at most one
    /// one-time prekey.
    pub async fn consume_prekey_bundle(&self, user_id: i64) -> Result<PreKeyBundle, Error> {
        let mut client = self.get_client("loading prekey bundle").await?;
        let tx = client
            .transaction()
            .await
            .map_err(|e| Error::database("loading prekey bundle", e))?;

        let body_res: Result<PreKeyBundle, Error> = async {
            let row = tx
                .query_opt(
                    "SELECT identity_dh, signing_public, signed_prekey_id, signed_prekey, signature \
                     FROM e2ee_prekey_bundles WHERE user_id = $1 FOR SHARE",
                    &[&user_id],
                )
                .await
                .map_err(|e| Error::database("loading prekey bundle", e))?;
            let Some(row) = row else {
                return Err(Error::NoPreKeyBundle);
            };
            let signed_id_raw: i64 = row.get(2);
            let signed_prekey_id = i64_to_u32(signed_id_raw).map_err(|err| {
                Error::message(format!(
                    "loading prekey bundle returned invalid signed prekey id {signed_id_raw}: {err}"
                ))
            })?;
            let mut bundle = PreKeyBundle {
                identity_dh: row.get(0),
                signing_public: row.get(1),
                signed_prekey_id,
                signed_prekey: row.get(3),
                signature: row.get(4),
                one_time_prekey: None,
            };

            let otk_row = tx
                .query_opt(
                    "SELECT key_id, public_key, COALESCE(signature, ''::bytea) \
                     FROM e2ee_prekeys WHERE user_id = $1 AND one_time AND consumed_at IS NULL \
                     ORDER BY key_id LIMIT 1 FOR UPDATE SKIP LOCKED",
                    &[&user_id],
                )
                .await
                .map_err(|e| Error::database("loading one-time prekey", e))?;
            if let Some(otk_row) = otk_row {
                let key_id_raw: i64 = otk_row.get(0);
                let key_id = i64_to_u32(key_id_raw).map_err(|err| {
                    Error::message(format!(
                        "loading one-time prekey returned invalid key id {key_id_raw}: {err}"
                    ))
                })?;
                tx.execute(
                    "UPDATE e2ee_prekeys SET consumed_at = NOW() WHERE user_id = $1 AND key_id = $2",
                    &[&user_id, &key_id_raw],
                )
                .await
                .map_err(|e| Error::database("consuming one-time prekey", e))?;
                bundle.one_time_prekey = Some(PreKey {
                    key_id,
                    public_key: otk_row.get(1),
                    signature: otk_row.get(2),
                    one_time: true,
                });
            }
            Ok(bundle)
        }
        .await;

        let bundle = match body_res {
            Ok(b) => b,
            Err(err) => {
                let _ = tx.rollback().await;
                return Err(err);
            }
        };
        tx.commit()
            .await
            .map_err(|e| Error::database("committing prekey bundle consumption", e))?;
        Ok(bundle)
    }

    /// Publishes up to [`MAX_PREKEYS_PER_PUBLISH`] prekeys under the account's
    /// unconsumed one-time quota.
    pub async fn publish_prekeys(&self, user_id: i64, keys: &[PreKey]) -> Result<(), Error> {
        if keys.len() > MAX_PREKEYS_PER_PUBLISH {
            return Err(Error::message(format!(
                "too many prekeys: {} (max {MAX_PREKEYS_PER_PUBLISH})",
                keys.len()
            )));
        }
        validate_prekeys(keys)?;

        let mut client = self.get_client("publishing prekeys").await?;
        let tx = client
            .transaction()
            .await
            .map_err(|e| Error::database("publishing prekeys", e))?;

        let body_res: Result<(), Error> = async {
            upsert_prekeys(&tx, user_id, keys)
                .await
                .map_err(|e| Error::message(format!("publishing prekeys: {e}")))?;
            check_stored_prekeys(&tx, user_id).await?;
            Ok(())
        }
        .await;

        if let Err(err) = body_res {
            let _ = tx.rollback().await;
            return Err(err);
        }
        tx.commit()
            .await
            .map_err(|e| Error::database("committing prekeys", e))?;
        Ok(())
    }

    /// Locks and consumes one one-time prekey for `user_id` exactly once.
    pub async fn consume_prekey(&self, user_id: i64) -> Result<PreKey, Error> {
        let mut client = self.get_client("consuming prekey").await?;
        let tx = client
            .transaction()
            .await
            .map_err(|e| Error::database("consuming prekey", e))?;

        let body_res: Result<PreKey, Error> = async {
            let row = tx
                .query_opt(
                    "SELECT key_id, public_key, COALESCE(signature, ''::bytea) \
                     FROM e2ee_prekeys WHERE user_id = $1 AND one_time AND consumed_at IS NULL \
                     ORDER BY key_id LIMIT 1 FOR UPDATE SKIP LOCKED",
                    &[&user_id],
                )
                .await
                .map_err(|e| Error::database("loading prekey", e))?;
            let Some(row) = row else {
                return Err(Error::NoPreKeyBundle);
            };
            let key_id_raw: i64 = row.get(0);
            let key_id = i64_to_u32(key_id_raw).map_err(|err| {
                Error::message(format!(
                    "loading prekey returned invalid key id {key_id_raw}: {err}"
                ))
            })?;
            tx.execute(
                "UPDATE e2ee_prekeys SET consumed_at = NOW() WHERE user_id = $1 AND key_id = $2",
                &[&user_id, &key_id_raw],
            )
            .await
            .map_err(|e| Error::database("consuming prekey", e))?;
            Ok(PreKey {
                key_id,
                public_key: row.get(1),
                signature: row.get(2),
                one_time: true,
            })
        }
        .await;

        let key = match body_res {
            Ok(k) => k,
            Err(err) => {
                let _ = tx.rollback().await;
                return Err(err);
            }
        };
        tx.commit()
            .await
            .map_err(|e| Error::database("committing prekey consumption", e))?;
        Ok(key)
    }
}
